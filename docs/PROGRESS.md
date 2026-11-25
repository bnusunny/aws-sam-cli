# sam-rs progress

Legend: `[x]` done · `[~]` partial (stub/skeleton) · `[ ]` not started.
"Parsed" means the clap command exists and its shared options parse; "ported" means behaviour
matches upstream. Phase numbers refer to `docs/ARCHITECTURE.md` §7.

## Foundation

- [x] Cargo workspace, 7 crates, `make check` (fmt, clippy `-D warnings`, build, test)
- [x] `sam --help` lists the upstream command tree (15 top-level commands, 37 leaf commands)
- [~] `sam-common::Error` + exit codes (1 user, 2 not implemented, 255 unexpected)
- [~] `samconfig.toml` read + `<env>.<command>.parameters` / `global` precedence (phase 1: wire into every command; phase 5: `toml_edit` write)
- [x] Telemetry: no-op (deliberate; see ARCHITECTURE §Non-goals)
- [ ] `--info` output matching upstream shape (currently version + OS/arch only)
- [ ] Full upstream option set per command (M2: 518 options)
- [x] `third_party/UPSTREAM.lock` pinning the three upstream SHAs

## sam-template (phase 1)

- [x] `Template` / `Resource` model (JSON and YAML via `Template::parse`)
- [x] Intrinsic AST: every CFN intrinsic, typed GetAtt/Sub/If views, long-form builders
- [x] YAML 1.1 loader with CFN short-form tags (translator mode and CLI timestamp mode); 905/905 inputs match PyYAML
- [x] YAML/JSON emitter (YAML round-trips 905/905; JSON via `pyjson`)
- [x] Python-compatible JSON (`pyjson`) + SHA-1 `LogicalIdGenerator`
- [x] py27hash port (Python 2.7 dict order)
- [x] `sam-common::aws`: AwsContext, partition/ARN, IAM managed policies, SAR (traits + fakes)
- [ ] `resolve::passthrough` (translator)
- [ ] `resolve::evaluate` (local/build)
- [ ] Providers: functions, layers, APIs, nested stacks
- [ ] CFN Language Extensions (`Fn::ForEach`, `Fn::Length`, `Fn::ToJsonString`)

## sam-translator (phase 2)

- [x] Conformance runner (`cargo test -p sam-translator --test conformance`), pass count per family: PASS 0 / 2064
- [~] Pass-through of non-SAM templates (strips `Transform`/`Globals`)
- [ ] Plugins: Globals, implicit REST/HTTP API, default definition body, policy templates, SAR application
- [ ] `AWS::Serverless::Function` (+ alias/version, DeploymentPreference, FunctionUrl, SnapStart)
- [ ] Event sources: Api, HttpApi, S3, SNS, SQS, Kinesis, DynamoDB, MSK, MQ, SelfManagedKafka, DocumentDB, EventBridgeRule, CloudWatchEvent, Schedule, ScheduleV2, CloudWatchLogs, IoTRule, AlexaSkill, Cognito
- [ ] `AWS::Serverless::Api` (+ auth, CORS, domains, usage plans, OpenAPI/Swagger editor)
- [ ] `AWS::Serverless::HttpApi`
- [ ] `AWS::Serverless::StateMachine`
- [ ] `AWS::Serverless::SimpleTable`
- [ ] `AWS::Serverless::LayerVersion`
- [ ] `AWS::Serverless::Application`
- [ ] `AWS::Serverless::Connector`
- [ ] `AWS::Serverless::GraphQLApi`
- [ ] Newer resource types (capacity provider, microVM image, network connector)
- [ ] Partitions aws / aws-cn / aws-us-gov
- [ ] Exact error messages (321 `error_*` fixtures)

## lambda-builders (phase 3, rest in phase 6)

- [~] `Capability` table (11 upstream capabilities), `Workflow` trait
- [ ] `LambdaBuilder` + actions framework + binary resolvers/validators
- [ ] python / pip
- [ ] python / uv
- [ ] nodejs / npm
- [ ] nodejs / npm-esbuild
- [ ] provided (custom make)
- [ ] ruby / bundler
- [ ] java / gradle
- [ ] java / maven
- [ ] dotnet / cli-package
- [ ] go / modules
- [ ] rust / cargo
- [ ] JSON-RPC 0.3 client (container builds) and optional server bin

## Commands

| Command | Parsed | Ported | Phase |
|---|---|---|---|
| `sam init` | [x] | [ ] | 6 |
| `sam validate` | [x] | [ ] | 3 |
| `sam build` | [x] | [ ] | 3 |
| `sam local invoke` | [x] | [ ] | 4 |
| `sam local start-api` | [x] | [ ] | 4 |
| `sam local start-lambda` | [x] | [ ] | 4 |
| `sam local generate-event` | [x] | [ ] | 4 |
| `sam local execution get / history / stop` | [x] | [ ] | 6 |
| `sam local callback succeed / fail / heartbeat` | [x] | [ ] | 6 |
| `sam package` | [x] | [ ] | 5 |
| `sam deploy` | [x] | [ ] | 5 |
| `sam delete` | [x] | [ ] | 5 |
| `sam logs` | [x] | [ ] | 5 |
| `sam traces` | [x] | [ ] | 5 |
| `sam list resources / stack-outputs / endpoints` | [x] | [ ] | 5 |
| `sam sync` | [x] | [ ] | 6 |
| `sam publish` | [x] | [ ] | 6 |
| `sam pipeline init / bootstrap` | [x] | [ ] | 6 |
| `sam remote invoke` | [x] | [ ] | 6 |
| `sam remote test-event delete / get / list / put` | [x] | [ ] | 6 |
| `sam remote execution get / history / stop` | [x] | [ ] | 6 |
| `sam remote callback succeed / fail / heartbeat` | [x] | [ ] | 6 |
| `sam docs` | [x] | [ ] | 6 |

## Cross-cutting

- [ ] Docker via bollard (DOCKER_HOST, Finch/Podman later)
- [ ] RIE overlay images and runtime image map
- [ ] Layer download cache (`~/.aws-sam/layers-pkg`)
- [ ] Warm containers, debug ports
- [ ] `build.toml` cache + `--cached`, `--parallel`
- [ ] `--use-container`
- [ ] Terraform hook packages
- [ ] Windows paths
