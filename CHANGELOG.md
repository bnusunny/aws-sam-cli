# Changelog

Release tags are `sam-rs-v<version>`; assets are on the repository's GitHub Releases page.

## 0.1.4

Compatibility targets are unchanged: aws-sam-cli 1.174.1, aws-sam-translator 1.118.0 and
aws-lambda-builders 1.71.0. This release makes the translator faster for templates with many
API events, and updates serde_json for three RustSec advisories (see Dependencies). The
translator's output is unchanged: on the release commit M1 is 2064 / 2064, and the output
bytes of all 2,064 records are identical to 0.1.3's (sha256 `66f27867…`). M2 is 37 / 37 with
help text 70 / 70 and every case verdict unchanged (1388 cases), M3 11 / 11 (138 / 138
projects), M4 6 / 6 against Python sam 1.174.1, and `make check-strict` 1498 passed, 0
failed, 6 ignored. `cargo audit` reports 0 vulnerabilities and 0 yanked crates.

### Changed

- **Translator: large APIs translate faster, with the same output.** For a REST API, each
  `Api` event no longer converts the API's whole definition between the translator's two
  in-memory forms; only the parts that changed are updated. `HttpApi` events now edit the
  OpenAPI definition in place instead of copying the whole definition several times per
  event. Translate time for a template with 1,000 functions and one API event each (the
  translator alone, median of 5 runs on one host):

  | template | 0.1.3 | 0.1.4 |
  |---|---:|---:|
  | implicit REST API (`Api` events) | 3.09 s | 1.17 s |
  | explicit `AWS::Serverless::Api` with an authorizer | 3.10 s | 1.20 s |
  | implicit HTTP API (`HttpApi` events) | 2.97 s | 0.077 s |

  The translated templates of these timing tests (24 in all, 10 to 1,000 functions) are
  identical to aws-sam-translator 1.118.0's. For REST APIs the time still grows faster than
  the number of events (about N^1.7 from N = 100 to 1,000); for HTTP APIs it now grows about
  linearly.

### Dependencies

- serde_json 1.0.154 -> 1.0.157, for RUSTSEC-2026-0649 (deserializing a `RawValue` from a map
  skipped JSON validation), RUSTSEC-2026-0650 (parsing a `Value` from untrusted input could
  overflow the stack) and RUSTSEC-2026-0659 (a `bool` map key could produce an error message
  that is not valid UTF-8).
- serde, serde_core and serde_derive 1.0.229 -> 1.0.230, and ecdsa 0.17.0 -> 0.17.1 (used by
  the AWS SDK's request signing): the old versions were yanked.

Only `Cargo.lock` changed; the version requirements in `Cargo.toml` are the same.

## 0.1.3

Compatibility targets are unchanged: aws-sam-cli 1.174.1, aws-sam-translator 1.118.0 and
aws-lambda-builders 1.71.0. This release makes the translator process a template's resources
and API dicts in the same order as aws-sam-translator 1.118.0, so more templates translate
exactly as Python does. For some templates a redeploy replaces the API Gateway Deployment
(see below). On the release commit M1 is 2064 / 2064 (sha256 `66f27867…`); its output bytes
differ from 0.1.2's in 36 of the 2,064 records (12 templates x 3 partitions): 18 now equal
Python's output where 0.1.2's did not (the OpenAPI `tags` order of 6 HttpApi templates) and
18 differ only in key order. M2 is 37 / 37 with help text 70 / 70 and every case verdict
unchanged (1388 cases), M3 11 / 11 (138 / 138 projects), M4 6 / 6 against Python sam
1.174.1, and `make check-strict` 1492 passed, 0 failed, 6 ignored. `cargo audit` reports 0
vulnerabilities and 0 yanked crates. Two test-only fixes are included: a `Text file busy`
race in the lambda-builders tests and an M2 harness time-format check.

### Fixed

- **Translator: resources and API dicts are processed in the same order as
  aws-sam-translator 1.118.0.** Upstream puts a template's `Resources`, function `Events` and
  `AWS::Serverless::Api` / `AWS::Serverless::HttpApi` properties into Python 2.7 dict order
  when the template has an `AWS::Serverless::Api`, a function or state machine with an `Api`
  event, or an `AWS::Serverless::HttpApi` with a `DefaultAuthorizer`. sam-rs 0.1.2 lost that
  order when the implicit `ServerlessHttpApi` was added and removed, when embedded
  `Connectors` were added, before the Serverless Application Repository plugin ran, in
  HttpApi properties, and when a user-defined `ServerlessRestApi` / `ServerlessHttpApi` was
  put back.

  **A redeploy may replace the API Gateway Deployment.** After upgrading from 0.1.2, the
  `AWS::ApiGateway::Deployment` logical id (`<Api>Deployment<hash>`, and the stage's
  `DeploymentId`) changes to the one SAM CLI (Python) generates for these templates:
  - a REST API (the implicit `ServerlessRestApi` or an explicit `AWS::Serverless::Api`) that
    receives `Api` events from two or more functions or state machines whose events add
    different API-level parts to its definition, for example `Auth: {Authorizer: AWS_IAM}`
    on one event and `Auth: {ResourcePolicy: ...}` on another, or different `ResourcePolicy`
    statements. Only some such templates change: it depends on the logical ids and on the
    number of resources (and of embedded `Connectors`);
  - a template that defines its own `ServerlessRestApi` (`AWS::Serverless::Api`) with no
    implicit `Api` event using it.
  On the next `sam deploy`, CloudFormation creates the new Deployment, points the stage at
  it and deletes the old one; the API's routes and settings are unchanged. Use
  `sam deploy --no-execute-changeset` to see whether a stack is affected. Stacks deployed with
  Python SAM CLI already have these ids.

  Without a replacement, these also change to what Python generates: the order of the
  OpenAPI `tags` list of an `AWS::Serverless::HttpApi` in such templates, the tags the
  implicit `ServerlessHttpApi` gets from several `PropagateTags` functions (the stage's
  `Tags` value can change), and, for invalid templates, which resource, property, Cors key
  or authorizer an error names and the order of the errors.
- **`sam deploy`:** the "<function> has no authentication." lines, and guided deploy's
  authentication prompts, come in template order, as in SAM CLI 1.174.1 (0.1.2 used Python
  2.7 dict order).

## 0.1.2

Compatibility targets are unchanged: aws-sam-cli 1.174.1, aws-sam-translator 1.118.0 and
aws-lambda-builders 1.71.0. This release has the fixes from a security review of 0.1.1
(finding ids F01-F25 below) and an internal crate refactor. On the release code (`651c71b`)
M1 is 2064 / 2064 and byte-identical to 0.1.1 (sha256 `36bc1189…`), M2 37 / 37 with help
text 70 / 70 and every case verdict unchanged (1388 cases), M3 11 / 11 (138 / 138 projects),
M4 6 / 6 against Python sam 1.174.1, and `make check-strict` 1476 passed, 0 failed, 6 ignored.
`cargo audit` reports 0 vulnerabilities and 0 yanked crates.

### Security fixes

- **F01** `sam build --use-container`: copying the artifacts out of the build container now
  refuses symlinks with an absolute target or a target outside the artifact directory, and
  special files, and drops setuid/setgid bits, as Python sam does (`tarfile` with
  `filter="data"`). The error text is Python's, e.g. `'artifacts/creds' is a link to an
  absolute path`. `--mount-symlinks` keeps the unfiltered copy, as upstream.
- **F02** Builders that unpack tar archives (npm pack, pip sdists) apply the same filter,
  checked against what is already on disk, so a chain of links can no longer point outside
  the unpack directory.
- **F03** `SAM_LOG` can no longer raise bollard, hyper, hyper_util, reqwest, h2,
  aws_smithy_*, aws_sigv4, aws_config or aws_runtime above INFO, module-level directives
  included. In 0.1.1, `SAM_LOG=warn,bollard::docker=debug` turned on bollard's debug log of
  the container environment, which holds the credentials passed to the function.
- **F04** The log redactor also masks STS/SSO XML credential elements (`<AccessKeyId>`,
  `<SecretAccessKey>`, `<SessionToken>`), JSON `accessToken`, `refreshToken` and
  `clientSecret`, `Authorization: Bearer` values, `secret` and `session_token` in Debug output,
  and environment-style `*PASSWORD*`, `*SECRET*`, `*TOKEN*` and `*KEY*` values. The rest of
  the line is kept.
- **F05** Types that hold credentials or container environments print `*****` for key ids,
  secrets and tokens, and environment variable names only, when Debug-formatted. Nothing
  printed them in 0.1.1; this keeps a future log line from doing so.
- **F07** Layer downloads time out after 100 s (connect and TLS handshake, response head, each
  body chunk) instead of hanging, with requests-style messages (`Connection to <host> timed
  out. (connect timeout=100)`, `Read timed out. (read timeout=100)`). 100 s is the timeout
  `sam init` downloads use; Python sam sets none for layers.
- **F15** `zip` 2.6.1 -> 9.9.0, which clears its 6 RustSec advisories (RUSTSEC-2026-0367,
  -0368, -0369, -0429, -0545, -0548; sam-rs did not call the affected APIs). The yanked
  `sha2` 0.11.2 and `pin-project-lite` 0.2.18 are now 0.11.3 and 0.2.19. Zip entry names are
  still decoded as Python `zipfile` does (cp437 unless the UTF-8 flag is set), and
  `sam package` zips are unchanged. The remaining advisory, `chrono` 0.4.45 unmaintained
  (RUSTSEC-2026-0543), has no fixed release; it is an exception with its reason in
  `deny.toml`.
- **F16** Dependency gate: `deny.toml` and `make audit` (cargo-deny advisories, bans,
  licenses and sources, then `cargo audit --deny warnings`), run by the new
  `sam-rs-audit.yml` workflow on pushes to `sam-rs-main`, pull requests, weekly and on
  demand. Release assets are still checksummed but not signed.
- **F17** `sam package` and `sam deploy`: the directory walk (a port of Python's
  `os.walk(followlinks=True)`) no longer goes back into a directory it is already inside
  through a symlink, so a self-referencing link cannot blow up the walk. Trees without such a
  loop zip as before. Python sam differs here only for such links: it zips duplicate copies
  until the OS refuses the path.
- **F18** UUIDs, including `sam sync`'s `installationId` and the Kinesis `PartitionKey` of
  `sam remote invoke`, come from one OS-random generator with no time or pid fallback, like
  Python's `uuid.uuid4()`. In 0.1.1 some were derived from the clock and the process id.
- **F20** `sam init` (app templates), `sam pipeline init` and cookiecutter's git clone pass
  `--` before the URL, so a URL starting with `-` cannot be read as a git option.
- **F25** `.gitleaks.toml` allowlists the one fake AKIA-shaped key id in the M2 test fixtures,
  so secret scanners do not flag it. No code change.

Not changed in this release: F06, F08-F14, F19 and F21-F24.

### Crate refactor

Internal refactor of the crate layout. No behaviour change: on `b2a944d` M1 is 2064 / 2064
and byte-identical to 0.1.1 (sha256 `36bc1189…` on both builds), M2 37 / 37 with help text
70 / 70 and every case verdict unchanged (1388 cases), M3 11 / 11 (138 / 138 projects), M4
6 / 6 against Python sam 1.174.1, and the sam-deploy oracles 9 / 9, 101 / 101, 112 / 124 (the
same 12 known differences as before) and 124 / 124.

- **New crate `sam-providers`**: the stack, function and layer providers, the `Globals` merge,
  the CLI-side intrinsic resolver and `auth_utils`, moved out of `sam-local`. `sam-deploy` no
  longer depends on `sam-local`.
- `sam validate`'s language-extensions prelude moved from `sam-translator` to
  `cfn-language-extensions`; the translator no longer depends on it.
- The PyYAML dumper moved from `sam-deploy` to `sam-template` (`sam_template::pyyaml::dump`),
  and `Console` and `py_oserror` from `sam-deploy` to `sam-common`.
- `sam-cli` has no AWS SDK dependency: its STS, Lambda, CloudFormation, IAM, Secrets Manager
  and EventBridge Schemas calls moved to `sam_deploy::sdk` (8 AWS crates in `sam-cli`'s
  `Cargo.toml` before, 0 after).
- `cargo doc` warnings: 17 before, 0 after; `make check-strict` now runs `cargo doc` with
  `-D warnings`. `cargo build`, `cargo test --no-run` and `cargo clippy --all-features`
  printed no warnings before or after.
- A clean `cargo build --release -p sam-cli --bin sam` took 480.0 s before and 481.4 s after
  (one run each, `--timings`); the fat-LTO link of `sam` is about 355 s of it either way.
- `make check-strict` counts 1454 passed instead of 1465: the Makefile runs `sam-local`'s
  unit tests twice (default and no-default features), and 11 of them moved to
  `sam-providers`, where they run once. The security fixes' 18 new tests bring it to 1476.

## 0.1.1

Compatibility targets are unchanged: aws-sam-cli 1.174.1, aws-sam-translator 1.118.0 and
aws-lambda-builders 1.71.0. `sam --version` still prints the upstream version
(`SAM CLI, version 1.174.1`); `sam --info` reports the sam-rs version.

- **Faster translation of large REST APIs.** The Swagger editor's deep copies now share the
  subtrees a copy would not change, instead of cloning the whole document each time. For a
  template with an implicit API and 1,000 functions, a translate takes 3.1 s, against 19.5 s
  in 0.1.0 and 80 s in Python aws-sam-translator 1.118.0 (median of the `bench/deepcopy`
  runs; Python is a single run). Output is byte-identical to 0.1.0 on all 2,064 upstream
  translator cases (581 success templates x 3 partitions, plus 321 error templates).
  Peak memory at N = 1,000 (implicit API, one process): 34.8 MiB, against 49.3 MiB in 0.1.0
  and 103.3 MiB in Python (median peak RSS of 5 runs, `bench/deepcopy/run.sh rss`). Over the
  whole 2,064-case suite in one process: 65.6 MiB, against 65.1 MiB in 0.1.0.
- **Parity checks pin their Python reference.** The M2 (commands), M3 (build workflows) and
  M4 (local invoke) oracles now load aws-sam-cli 1.174.1, aws-sam-translator 1.118.0 and
  aws-lambda-builders 1.71.0 from the upstream checkouts and fail unless each reports that
  version (`scripts/upstream_pins.py`). Before, M2 ran against translator 1.113.0 from
  site-packages, M4 against sam 1.166.2, and M3's lambda-builders version was not checked.
  The M2 cases were re-recorded from the pinned oracle; no verdict changed (M2 37/37, M3 11/11,
  M4 6/6, as before).
- **Benchmark harness** in `bench/`: startup, `sam build`, memory, footprint and translator
  timings against Python sam 1.174.1, plus `bench/deepcopy` for translation time and peak
  memory against the number of functions. Measurement only; nothing in `bench/` ships.

## 0.1.0

First release. Rust port of aws-sam-cli 1.174.1 (aws-sam-translator 1.118.0,
aws-lambda-builders 1.71.0) for Linux (x86_64, arm64, static musl) and macOS (x86_64, arm64).
