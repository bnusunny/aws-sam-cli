# sam-rs architecture

sam-rs is a Rust port of three upstream Python projects, shipped as one `sam` binary:

| Upstream | Version surveyed | What it is |
|---|---|---|
| [aws-sam-cli](https://github.com/aws/aws-sam-cli) | 1.174.1 | The `sam` CLI |
| [serverless-application-model](https://github.com/aws/serverless-application-model) (`aws-sam-translator`) | 1.118.0 | The SAM transform: SAM template to plain CloudFormation |
| [aws-lambda-builders](https://github.com/aws/aws-lambda-builders) | 1.71.0 | Per-runtime build workflows |

**Goals.** Same command tree, flags, `samconfig.toml` schema, exit codes and stdout shapes as
upstream, so existing scripts and CI keep working. The translator reproduces upstream's
checked-in fixture output. One static binary, no Python on the host.

**Non-goals (for now).** Telemetry (upstream sends usage data to AWS; sam-rs keeps the
`SAM_CLI_TELEMETRY` env var as a no-op), `cfn-lint` (`sam validate --lint` has no Rust
equivalent; shell out to an installed `cfn-lint` later), reading Python-written build caches
(sam-rs uses its own cache namespace), rewriting the Lambda Runtime Interface Emulator (RIE).

Design inputs: the Round-1 analysis reports in `../analysis/` (`sam-translator.md`,
`lambda-builders.md`, `plan-review.md`, `milestones.md`). Where this document makes a
decision, it says which risk from those reports it answers.

---

## 1. Crate map

Ten crates. The internal dependency graph (normal dependencies, `cargo tree -p <crate>
--depth 1 -e normal`, workspace crates only; r23):

```
sam-common     -> (none)
sam-template   -> (none)
sam-translator -> sam-common, sam-template
cfn-language-extensions -> sam-template
lambda-builders -> (none)
sam-hook-terraform -> sam-common, sam-template
sam-providers  -> cfn-language-extensions, sam-common, sam-template, sam-translator
sam-local      -> sam-common, sam-providers, sam-template
sam-deploy     -> cfn-language-extensions, sam-common, sam-providers, sam-template
sam-cli        -> cfn-language-extensions, lambda-builders, sam-common, sam-deploy,
                  sam-hook-terraform, sam-local, sam-providers, sam-template, sam-translator
```

`sam build` orchestration (build graph, `build.toml` cache) lives in `sam-cli`.

| Crate | Kind | Responsibility |
|---|---|---|
| `sam-cli` | bin `sam` | clap command tree, option/`samconfig.toml` precedence, logging, exit codes, the `sam build` and `sam init` flows, dispatch to the libraries. No AWS SDK crate: every AWS call goes through `sam-deploy` (`sam_deploy::sdk`). |
| `sam-common` | lib | User-facing `Error` + exit codes, `py_oserror` (Python's `OSError` text); `samconfig.toml` / YAML samconfig read and write; the `AwsContext` and service traits with fakes; the terminal `Console` (click's `echo` / `confirm`); telemetry no-op. |
| `sam-template` | lib | Template document model (`serde_json::Value` with `preserve_order`), CFN YAML loader, PyYAML's syntax checks and its dumper (`sam_template::pyyaml::dump`, `samcli.yamlhelper.yaml_dump`), **Python-compatible canonical JSON + SHA-1**, intrinsic AST, py27hash. |
| `sam-translator` | lib | Port of `samtranslator`: parser, plugins, `AWS::Serverless::*` → CFN resource generation, OpenAPI/Swagger editors, policy templates, connectors, logical-ID generation. Pure: AWS lookups (managed policies, SAR) come in through traits. Does not expand language extensions. |
| `cfn-language-extensions` | lib | Port of `samcli/lib/cfn_language_extensions`: local `AWS::LanguageExtensions` expansion and the prelude `sam validate` runs before the transform (`sam_integration::expand_before_transform`). Depends on `sam-template` only; see §8 #10. |
| `lambda-builders` | lib + bins | Port of `aws_lambda_builders`: `Capability` registry, `Workflow`/`Action` traits, 11 workflows, the protocol-0.3 JSON-RPC types, the `lambda-builders` and `lambda-builders-parity` binaries. No dependency on other sam-rs crates, matching upstream's standalone shape. |
| `sam-hook-terraform` | lib | `hook_packages/terraform`: the Terraform hook's prepare step. |
| `sam-providers` | lib | `samcli/lib/providers` and `samcli/lib/intrinsic_resolver`: stacks, functions and layers from raw templates (`Globals` merge, CLI-side intrinsic resolver, language-extension expansion for build/local), and `auth_utils` (functions exposed without authentication). Shared by `sam-local`, `sam-deploy` and `sam-cli`. |
| `sam-local` | lib | `sam local *`: container lifecycle (bollard), RIE overlay images, local API Gateway and Lambda endpoints, layer cache, `generate-event` templates, durable-execution emulation. Never calls AWS itself; the layer download URL comes from the caller (`LayerFetcher`). |
| `sam-deploy` | lib | Everything that calls AWS for the user: `package`, `deploy`, `delete`, `sync`, `publish`, `list`, `logs`, `traces`, `remote *`, the managed bootstrap stack, and the SDK calls of the other commands (`sdk`: STS, Lambda layers, the pipeline bootstrap stage stack, EventBridge Schemas). The only crate with AWS SDK dependencies. |

**Layering rules.** These hold for normal dependencies; `cargo tree -p <crate> -e normal`
shows them.

- `sam-common` and `sam-template` depend on no other sam-rs crate; `lambda-builders` neither.
- `cfn-language-extensions` depends on `sam-template` only, and `sam-hook-terraform` on
  `sam-common` (its OS-random `uuid4`, r25) and `sam-template`; neither on the translator or a
  command crate.
- `sam-translator` depends on `sam-common` and `sam-template` only (not on
  `cfn-language-extensions`: the transform never expands language extensions).
- `sam-providers` sits above the translator and the language extensions and below every
  command crate. Template readers that both `sam local` and `sam deploy` / `sam sync` need
  live here, not in either of them.
- `sam-local` and `sam-deploy` do not depend on each other.
- AWS SDK crates (`aws-config`, `aws-credential-types`, `aws-sdk-*`) are dependencies of
  `sam-deploy` only. `sam-cli` reaches AWS through `sam_deploy::sdk`; `sam-local` takes what
  it needs (credentials, layer URLs) from the caller.

**Why this split.**

- *One crate per command:* rejected; commands share almost everything (providers, AWS
  clients, packaging) and would just re-export each other.
- *Separate `sam-aws` crate for SDK clients:* not needed so far. `sam-deploy` already owns
  the SDK clients and the CLI's config loading (`sam_deploy::sdk::load_config`), and the
  translator, providers and local emulation only see traits or plain values.
- `sam-template` is deliberately *below* the translator, not inside it: the CLI, local
  emulation and deploy all parse templates, and the analysis flagged "every consumer invents
  its own Value type" as the main collision risk.

**Ownership rule.** `[workspace.dependencies]` in the root `Cargo.toml` is owned by the
integrator. Crate authors request a dependency; they do not edit that table on a branch
(the most certain merge conflict in a parallel plan — `plan-review.md` §5).

---

## 2. Upstream module → crate mapping

### aws-sam-cli (`samcli/`)

| Upstream | sam-rs |
|---|---|
| `cli/main.py`, `cli/command.py`, `cli/lazy_group.py`, `cli/types.py`, `cli/options.py`, `commands/_utils/options.py` | `sam-cli::cli` |
| `cli/cli_config_file.py`, `lib/config/samconfig.py` | `sam-common::config` (read), `sam-cli` (precedence merge) |
| `commands/exceptions.py`, `lib/utils/...` errors | `sam-common::error` |
| `lib/telemetry/*` | `sam-common::telemetry` (no-op) |
| `commands/init`, `lib/init`, `lib/cookiecutter` | `sam-cli::cmd::init` (+ `minijinja`, `git2`) |
| `commands/validate`, `lib/translate` | `sam-cli::cmd::validate` → `sam-translator` |
| `commands/build`, `lib/build/*` (app_builder, build_graph, build_strategy, dependency_hash_generator) | `sam-cli::cmd::build` → later `sam-build`; calls `lambda-builders` in-process |
| `local/docker/lambda_build_container.py` | `sam-local::docker::build_container` (JSON-RPC client to the Python builders inside `public.ecr.aws/sam/build-*`) |
| `lib/providers/*` (SamFunctionProvider, layers, APIs, stacks) | `sam-providers` (`sam-local::apigw::provider` for APIs) |
| `lib/intrinsic_resolver/*` | `sam-providers::intrinsics` |
| `lib/cfn_language_extensions/*` | `cfn-language-extensions` |
| `yamlhelper.py` | `sam-template::yaml` (load; CLI mode: timestamps stay strings), `sam-template::pyyaml::dump` (`yaml_dump`) |
| `lib/samlib/*` (wrapper around the translator) | `sam-cli` glue → `sam-translator` |
| `commands/local/*`, `local/lambdafn`, `local/docker`, `local/rapid`, `local/layers` | `sam-local::{runtime,docker,rapid,layers}` |
| `local/apigw/*` (Flask) | `sam-local::apigw` (axum) |
| `local/lambda_service/*` (Flask) | `sam-local::lambda_service` (axum) |
| `local/events`, `lib/generated_sample_events` | `sam-local::events` (event JSON embedded with `include_str!`) |
| `commands/local/{execution,callback}` | `sam-local::durable` |
| `commands/package`, `lib/package/*` | `sam-deploy::package` |
| `commands/deploy`, `lib/deploy/*` | `sam-deploy::deploy` |
| `lib/bootstrap/*` | `sam-deploy::bootstrap` |
| `commands/delete`, `lib/delete/*` | `sam-deploy::delete` |
| `commands/sync`, `lib/sync/*` | `sam-deploy::sync` (+ `notify` for `--watch`) |
| `commands/publish` | `sam-deploy::publish` |
| `commands/list`, `lib/list/*` | `sam-deploy::list` |
| `commands/logs`, `commands/traces`, `lib/observability/*` | `sam-deploy::observability` |
| `commands/remote`, `lib/remote_invoke/*` | `sam-deploy::remote` |
| `commands/pipeline`, `lib/pipeline/*` | `sam-deploy::pipeline` (bootstrap) + `sam-cli::cmd::pipeline` (init templates) |
| `commands/docs`, `lib/docs` | `sam-cli::cmd::docs` (`open` crate) |
| `hook_packages/terraform` | out of scope until phase 6 |

### aws-sam-translator (`samtranslator/`)

| Upstream | sam-rs (`sam-translator::…`) |
|---|---|
| `translator/translator.py`, `parser/` | `translator`, `parser` |
| `plugins/` (globals, api/implicit_*, policies, application) | `plugins::{globals,implicit_api,policy_templates,serverless_app}` |
| `model/sam_resources.py`, `model/*.py` (CFN resources) | `model::sam::*` (one module per SAM type), `model::cfn::*` |
| `model/eventsources/*` | `model::eventsources::*` |
| `model/api/*`, `swagger/`, `open_api/` | `api::{rest,http,websocket}`, `openapi::{swagger,v3}` |
| `model/connector/*`, `model/connector_profiles/profiles.json` | `connectors` (JSON embedded) |
| `policy_template_processor/`, `policy_templates_data/` | `policy_templates` (JSON embedded) |
| `intrinsics/` | `sam-template::resolve::passthrough` (shared), translator-specific actions in `intrinsics` |
| `translator/logical_id_generator.py`, `translator/arn_generator.py`, `region_configuration.py` | `sam-template::logical_id` (uses `sam-template::pyjson`), `sam-common::aws::partition` |
| `translator/managed_policy_translator.py`, `plugins/application/serverless_app_plugin.py` | traits `ManagedPolicyMap`, `SarClient` (fakes for tests; SDK impls behind feature `aws`) |
| `feature_toggle/` | `feature_toggle` (trait; default all-off) |
| `schema/`, `internal/schema_source` (pydantic) | `schema` (serde structs, `serde_path_to_error` for paths) |
| `utils/py27hash_fix.py`, `third_party/py27hash` | `sam-template::py27` (faithful port, §8 #2) |
| `validator/` | `validator` (`jsonschema` crate) |

### aws-lambda-builders (`aws_lambda_builders/`)

| Upstream | sam-rs (`lambda-builders::…`) |
|---|---|
| `builder.py` | `LambdaBuilder` |
| `workflow.py`, `registry.py` | `workflow` (`Workflow` trait, `Capability`, static registry — no dynamic import) |
| `actions.py` | `action` (`Action` trait + copy/move/clean/link actions) |
| `path_resolver.py`, `binary_path.py`, `validator.py` | `resolver` (`which` crate), `validator` |
| `__main__.py` (JSON-RPC 0.3 server) | `rpc` types now; `bin/lambda-builders` later (parity testing) |
| `workflows/<name>/` | `workflows::<name>` (11 modules) |

---

## 3. Python dependency → Rust crate mapping

| Python | Used for | Rust | Notes |
|---|---|---|---|
| click | CLI | `clap` 4 (derive) | Option names and short flags mirror upstream exactly. |
| boto3 / botocore | AWS APIs | `aws-sdk-rust` (`aws-config`, `aws-sdk-cloudformation`, `-s3`, `-ecr`, `-lambda`, `-iam`, `-sts`, `-cloudwatchlogs`, `-xray`, `-sfn`, `-sqs`, `-kinesis`, `-schemas`, `-serverlessapplicationrepository`, …) | Added per service as each command lands. |
| docker (docker-py) | containers | `bollard` | Honour `DOCKER_HOST`; Finch/Podman sockets later. |
| Flask | local API GW / Lambda endpoint | `axum` on `hyper`/`tokio` | Bind `127.0.0.1` by default, as upstream. |
| requests | HTTP (layer download, templates) | `reqwest` (rustls) | |
| PyYAML, ruamel_yaml | template IO | `saphyr-parser` (events) + own YAML 1.1 resolver and CFN tag constructor in `sam-template::yaml` (§8 #1) | `serde_yaml` is archived. Two loader modes (translator vs CLI timestamps). No comment-preserving writer exists in Rust; `package`/`deploy` output loses comments (documented difference). |
| json | everything | `serde_json` (`preserve_order`) + own `sam-template::pyjson` writer | Logical IDs hash Python `json.dumps` bytes (`ensure_ascii`, float format, key sort). |
| tomlkit | samconfig.toml round trip | `toml_edit` (write), `toml` (read) | `toml_edit` replaces `toml` when guided deploy starts writing config. |
| cookiecutter, chevron (Jinja/mustache) | `sam init`, pipeline templates | `minijinja`, `git2` (clone `aws-sam-cli-app-templates`) | Cookiecutter hooks/prompts re-implemented. |
| jmespath | `--query`-like filters | `jmespath` | |
| jsonschema | translator validation, policy-template params | `jsonschema` | |
| pydantic | translator schema | `serde` structs (+ `serde_path_to_error`) | |
| watchdog | `sync --watch` | `notify` | |
| rich | console output | `console` / `indicatif` | |
| dateparser, tzlocal | `logs --start-time` | `chrono` + small relative-time parser | |
| python-dotenv | `--dotenv` | `dotenvy` | |
| regex | misc | `regex` | |
| hashlib | logical IDs, cache hashes | `sha1`, `sha2`, `hex` | |
| zipfile, tarfile, shutil | packaging, builders | `zip`, `tar` + `flate2`, `walkdir`, `globset`, `tempfile` | Keep upstream's path-traversal guards. |
| subprocess | builders | `std::process::Command` | `tokio::process` only for parallel builds. |
| logging | logs | `tracing`, `tracing-subscriber` | `--debug` / `SAM_DEBUG`, `SAM_LOG` filter. |
| cfn-lint | `validate --lint` | none | Shell out if installed; otherwise a clear error. |
| pyopenssl | TLS for local API | `rustls` via axum-server | |
| typing_extensions, boto3-stubs | typing | — | Not needed. |

---

## 4. Async model

- **One tokio multi-thread runtime**, created by `#[tokio::main]` in `sam-cli`. Library crates
  expose `async fn` where they do I/O against AWS, Docker or HTTP (`sam-deploy`, `sam-local`)
  and plain sync functions where they compute (`sam-template`, `sam-translator`).
- **`sam-translator` and `sam-template` are synchronous and runtime-free.** The translator's
  AWS lookups are trait methods; the CLI pre-fetches (managed policy map, SAR templates) before
  calling `translate`, so the transform stays pure and the fixture harness needs no runtime.
- **`lambda-builders` is synchronous** (it runs external toolchains). `sam build --parallel`
  runs workflows on `tokio::task::spawn_blocking`, bounded by a semaphore.
- **Local servers** (`start-api`, `start-lambda`) are axum apps; each request drives a bollard
  container invocation. Warm containers are a pool keyed by function ID behind a
  `tokio::sync::Mutex`.
- **Cancellation**: Ctrl-C is handled with `tokio::signal::ctrl_c`, which stops containers and
  servers before exit (upstream leaks containers on some paths; sam-rs must not).
- Blocking file-system work inside async code goes through `spawn_blocking`.

---

## 5. Core design decisions

### 5.1 Template value model
`serde_json::Value` with `preserve_order` (IndexMap-backed), wrapped by typed views
(`Template`, `Resource`). Short-form YAML tags are normalised to long form at load (`!Ref x` →
`{"Ref": "x"}`, `!GetAtt a.b` → `{"Fn::GetAtt": ["a","b"]}`), exactly as `yaml_helper.py`.
The translator mutates a template in place (it edits other resources — S3 notifications,
implicit APIs), so the model is mutable, not a persistent tree.

### 5.2 Canonical JSON (shared primitive)
`sam-template::pyjson` reproduces Python `json.dumps(..., sort_keys=True,
separators=…)` byte for byte (`ensure_ascii` `\uXXXX` escapes, Python float repr, code-point
key order). Logical IDs (`ServerlessRestApiDeployment<sha1>`, function `Version<sha1>`,
connector and state-machine IDs) hash these bytes. Every API/versioned fixture depends on it,
so it is built and tested first.

### 5.3 Two intrinsic resolvers
- `resolve::passthrough` — what the translator does: resolve only `Ref` to parameters and
  selected `Fn::Sub`/`Fn::If` sites, leave everything else verbatim.
- `resolve::evaluate` — what SAM CLI does for `local`/`build`: evaluate `Fn::Join`, `Split`,
  `Sub`, `Select`, `FindInMap`, `GetAZs`, `GetAtt`, `ImportValue`, `If`, `Base64`, … against
  parameters and pseudo-parameters. Implemented as `sam-providers::intrinsics`
  (`samcli/lib/intrinsic_resolver`), next to the providers that call it.
They have different contracts and separate test suites; they share only the `Intrinsic` AST.

### 5.4 Error handling
- Each library crate has its own `thiserror` enum (`TemplateError`, `TransformError`,
  `BuildError`, …) with the upstream exception names as variants.
- `sam-common::Error` is the user-facing type; `sam-cli` converts library errors into it at
  the command boundary and maps it to an exit code: `1` user error (upstream `UserException`),
  `2` not yet implemented, `255` unexpected.
- Translator errors keep upstream's **exact message text** (`InvalidDocumentException`),
  because 321 error fixtures compare it. The library joins causes' `.message` in raise
  order (the order `sam validate` prints them in; sam-cli's own text is the exception-args
  repr, see `InvalidDocument::joined_message`); only the conformance harness sorts them by
  logical ID, as upstream's test does.
- `anyhow` is allowed only in tests, `xtask`, and `main` glue — never in a library API.
- No `unwrap`/`expect` on user input; `unsafe_code = "forbid"` workspace-wide.

### 5.5 Configuration precedence
CLI flag > `samconfig.toml` `<env>.<command>.parameters` > `<env>.global.parameters` > default,
where `<command>` is the command path with `-`→`_` (`local_start_api`). Implemented in
`sam-common::config::SamConfig::parameters`; `sam-cli` applies it per command.

### 5.6 Local emulation
Keep upstream's design: build a `rapid` overlay on `public.ecr.aws/lambda/<runtime>` /
`public.ecr.aws/sam/emulation-*` with the RIE binary, then invoke over HTTP. sam-rs uses
upstream's **prebuilt** `aws-lambda-rie-{x86_64,arm64}` (`samcli/local/rapid/`) unchanged; it
never rebuilds or rewrites RIE (§8 #8).

### 5.7 Container builds
`sam build --use-container` keeps talking JSON-RPC protocol 0.3 to the **Python**
`lambda-builders` already inside `public.ecr.aws/sam/build-*` images (we do not control those
images). Local builds call the Rust `lambda-builders` in-process.

### 5.8 Security defaults
Local servers bind `127.0.0.1` unless `--host` is given. No credentials are read except via
`aws-config`'s default chain. Tests never touch a real AWS account (§6).

---

## 6. Testing strategy

| Layer | What | Oracle |
|---|---|---|
| Unit | Each module, `#[cfg(test)]` next to code | Ported upstream unit tests where they exist (`tests/unit/...`) |
| **Translator conformance** | `cargo test -p sam-translator --test conformance -- --nocapture`: enumerates upstream `tests/translator/input/*.yaml` at the pinned SHA, runs each success case in partitions aws / aws-cn / aws-us-gov and each `error_*` case once; prints `PASS n / 2064` | Upstream checked-in `output/**/*.json` |
| Template IO | `sam-template/tests/corpus.rs`: every one of the 905 inputs round-trips load → emit → load, and loads byte-identical to PyYAML (`json.dumps`) | PyYAML 6 `safe_load` + upstream tag constructor |
| CLI surface | Snapshot `sam <leaf> --help` option sets against upstream's (`--help` from the pinned Python `sam`) | Option names/short flags/defaults |
| lambda-builders | Port upstream workflow unit tests (action lists); integration: build the `sam init` hello-world per runtime and diff the artifact tree | Python `lambda-builders` via JSON-RPC on the same request |
| Local | `local invoke` hello-world (python, node) in Docker; response JSON and stdout/stderr split | Upstream `sam local invoke` on the same template |
| AWS commands | `package`/`deploy`/`delete`/`sync`/`logs` against recorded SDK responses (`aws-smithy-mocks`) | Recorded upstream request sequences |

**Golden-file conformance rules** (from `sam-translator.md` §4):
- Fixtures are read in place from an upstream checkout: `SAM_UPSTREAM_DIR` (the directory
  holding the three clones), else the first ancestor directory with `upstream/`; pinned in
  `third_party/UPSTREAM.lock` (repo + SHA). Without a checkout the corpus tests print SKIP. Copying fixtures into the repo, if ever needed,
  goes under `third_party/<repo>/` with upstream LICENSE/NOTICE.
- The harness mirrors upstream `test_translator.py`: `parameter_values =
  {param1: value1, param2: value2}`; fixed managed-policy map; SAR fake keyed on
  `ApplicationId`; feature toggles off (`feature_toggle_*` cases are outside the 2064, as
  upstream runs them in a separate test); `deep_sort_lists` comparison with Python `==`
  semantics (every list is sorted: upstream declares `DO_NOT_SORT = ["Layers"]` but never
  uses it); error cases compare the cause-sorted joined message to `errorMessage` exactly.
- The list sort reproduces CPython's `list.sort` (count_run + binary insertion) because the
  comparator is not a total order on mixed types; checked byte-identical against upstream's
  Python on all 908 expected outputs. Lists of 64+ items use a stable merge sort (shortcut).
- `CONFORMANCE_VERBOSE=1` names every failing case. Ratchet:
  `crates/sam-translator/tests/conformance-passing.txt` lists case IDs that must pass; the run
  fails on a **regression and on an unlisted pass**, so the list only grows. The pass count is
  the KPI (`milestones.md` M1).
- Skipped, panicking or timed-out cases count as failures.

**Local CI**: `make check` = `cargo fmt --check`, `cargo clippy --workspace --all-targets
-D warnings`, `cargo build --workspace`, `cargo test --workspace` (all `--locked`). It must be
green on every commit to `main`. Docker- and network-dependent tests are `#[ignore]` and run by
`make check-integration` (added in phase 4).

---

## 7. Phased implementation order

Each phase ends with `make check` green and a measurable number from `milestones.md`.

| Phase | Scope | Exit criterion |
|---|---|---|
| **0 — Scaffold** (this commit series) | Workspace, crate skeletons, clap tree with all 37 leaf commands as stubs, docs | `sam --help` lists the tree; `make check` green |
| **1 — Contracts** (serial, one owner) | `sam-template`: YAML 1.1 loader with CFN tags + both timestamp modes, emitter, canonical JSON + SHA-1, intrinsic AST. `sam-common`: `AwsContext` + service traits with fakes. Translator conformance runner reporting 0/N. | Round-trip over all 905 inputs; logical-ID unit tests ported; runner prints denominator matching `milestones.md` |
| **2 — Translator** (parallel by family) | T1 core/plugins/globals/policies/IAM; T2 Function + event sources + DeploymentPreference; T3 Api/HttpApi/OpenAPI; T4 StateMachine, Connectors, SimpleTable, LayerVersion, Application, GraphQLApi | ≥80% of success fixtures (aws partition), ≥90% error fixtures error |
| **3 — Build** | `lambda-builders` framework + python_pip, nodejs_npm, nodejs_npm_esbuild, custom_make; providers + `evaluate` resolver; `sam validate`, `sam build` (no container) | hello-world python/node build trees match upstream |
| **4 — Local** | bollard + RIE overlay; `local invoke`, `generate-event`; then `start-lambda`, `start-api` | `local invoke` python hello-world response identical |
| **5 — Deploy** | `package`, `deploy` (incl. guided + samconfig write via `toml_edit`), `delete`, `list`, `logs`, `traces`, managed bootstrap stack | Recorded-fixture tests pass |
| **6 — Rest** | `init`, `sync` (+watch), `remote *`, `pipeline`, `publish`, `docs`, durable execution/callback, remaining builders (java, dotnet, go, ruby, rust, uv), `--use-container`, language extensions, Terraform hooks | Per-command checklist in `PROGRESS.md` |

Dependencies: phase 2 and 3 both need phase 1; 4 needs 3's providers; 5 needs 2 (deploy
translates) only for SAM templates. Phases 2–3 can run in parallel once phase 1 freezes the
`sam-template` API; after that, `sam-template` changes go through one owner.

---

## 8. Decisions (phase 1)

Recorded 2026-11-25 by the contracts phase; each was an open question in `plan-review.md` §7.

| # | Decision | Outcome and evidence |
|---|---|---|
| 1 | YAML crate and YAML 1.1 semantics | **`saphyr-parser` 0.4** (event API) with sam-rs's own YAML 1.1 resolver, constructors and CFN tag constructor (`sam-template::yaml`). Both candidates were run through the same loader over the 905 translator inputs: `saphyr-parser` and `yaml-rust2` 0.13 each round-trip 905/905 and match PyYAML 905/905 byte for byte. On 40 hand-written edge cases `yaml-rust2` keeps a leading BOM in the first key (`"\ufeffa"`, PyYAML strips it) and reports worse error positions; `saphyr-parser` matches PyYAML on all representable cases. Known gaps (load errors instead of values): `.inf`/`.nan`, integers beyond 64 bits, `!!binary`/`!!set`; integer/bool/null mapping keys are coerced to strings at load the way `json.dumps` does. |
| 2 | Port `py27hash` order emulation faithfully? | **Yes**, `sam-template::py27`: CPython 2.7 string/tuple/float hash, `Py27Keys` open addressing with resize/merge/copy/deepcopy, `Py27Dict`, and the `to_py27_compatible_template` predicates. Upstream's iteration-order tests 01–07 pass. `Py27Dict::clone` is `copy.deepcopy` (it can reorder). |
| 3 | Upstream pin | `third_party/UPSTREAM.lock`: aws-sam-cli v1.174.1 `1c7f80ac`, serverless-application-model v1.118.0 `961adecb`, aws-lambda-builders v1.71.0 `1b0cb16d`. Re-pin only as a deliberate item. |
| 4 | Translator value model | The translator works on **order-preserving `serde_json::Value`** (`preserve_order`), as upstream works on dicts. Schema-generated serde types are used **only for validation** (deserialize, map errors to upstream's messages), never as the working model. |
| 5 | samconfig.toml writes | **`toml_edit`** (format- and comment-preserving round trip, like `tomlkit`); `toml` stays for plain reads until then. |
| 6 | Telemetry | **None.** No usage data is collected or sent; `SAM_CLI_TELEMETRY` and `--no-telemetry`-style switches are accepted and ignored. |
| 7 | Deploy conformance | **Recorded SDK responses** (`aws-smithy-mocks` / replayed fixtures). Tests never use a real AWS account or credentials; LocalStack is not used either. |
| 8 | Lambda RIE | **Keep upstream's prebuilt RIE binaries** (`aws-lambda-rie-x86_64`, `-arm64` from `samcli/local/rapid/`), unchanged, for the `rapid` overlay image. No rewrite, no rebuild. |
| 9 | Rust `lambda-builders` RPC server | Library first; add the bin for Python-vs-Rust parity tests after phase 3 (unchanged). |
| 10 | Language Extensions placement | **Its own crate, `cfn-language-extensions`**, depending on `sam-template` only (never on `sam-translator`, `sam-deploy`, `sam-local` or `sam-cli`). Callers depend on it and keep their hooks thin and behind `--language-extensions` / `SAM_CLI_ENABLE_LANGUAGE_EXTENSIONS`, as upstream: `cfn_language_extensions::sam_integration::expand_before_transform` (validate's prelude, moved out of `sam-translator` in r23), `sam-providers::get_stacks_with_language_extensions` (build/local/deploy), `sam-deploy::lang_ext` (package: expand, export, merge URIs back into `Fn::ForEach`, generated `SAM<Prop><Loop>` mappings), `cfn_language_extensions::build` (build: built artifact paths merged back into `Fn::ForEach`, the same mappings; `analysis/r9-langext-build.md`). Upstream keeps it a separate package too (`samcli/lib/cfn_language_extensions`, internal CFNLanguageExtensions), and the SAM transform never expands it. Parity: `analysis/r6-language-extensions.md`. |
