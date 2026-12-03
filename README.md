# sam-rs

A Rust rewrite of the [AWS SAM CLI](https://github.com/aws/aws-sam-cli) together with its
SAM-specific dependencies, [aws-sam-translator](https://github.com/aws/serverless-application-model)
and [aws-lambda-builders](https://github.com/aws/aws-lambda-builders). It ships one static
binary, `sam`, with the same command tree and flags as upstream.

Status (r23, `b2a944d`): the translator reproduces upstream's 2,064 translator cases, all 37
commands pass the M2 parity cases against Python sam 1.174.1, 11 of 11 build workflows match
the Python builders, and build + local invoke gives Python's response on 6 of 6 runtimes. See
[docs/PROGRESS.md](docs/PROGRESS.md) and [CHANGELOG.md](CHANGELOG.md).

## Crates

Ten crates; [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) §1 has the dependency graph and the
layering rules.

| Crate | What it holds |
|---|---|
| `sam-cli` | the `sam` binary: command tree, samconfig, `sam build` / `sam init` flows |
| `sam-common` | errors and exit codes, samconfig files, AWS traits, `Console` |
| `sam-template` | template model, CFN YAML loader, PyYAML checks and dumper, Python-compatible JSON |
| `sam-translator` | the SAM transform (aws-sam-translator) |
| `cfn-language-extensions` | local `AWS::LanguageExtensions` expansion |
| `lambda-builders` | the build workflows (aws-lambda-builders) |
| `sam-hook-terraform` | the Terraform prepare hook |
| `sam-providers` | stacks, functions and layers from templates; the CLI intrinsic resolver |
| `sam-local` | `sam local *`: containers, RIE, local API Gateway and Lambda endpoints |
| `sam-deploy` | everything that calls AWS; the only crate with AWS SDK dependencies |

## Build

```sh
make check         # fmt --check, clippy -D warnings, build, test
make check-strict  # check with missing fixtures failing instead of skipping, then cargo doc -D warnings
cargo run -p sam-cli -- --help
```

Requires the stable Rust toolchain (pinned by `rust-toolchain.toml`).

`make release` builds a stripped glibc binary; `make release-musl` and `make release-musl-arm64`
build static musl binaries with zig 0.14.x and cargo-zigbuild (see the Makefile). The musl
builds use mimalloc for Rust allocations only (no `override` feature): the C dependencies
(aws-lc, zlib, bzip2) still use musl's malloc.

## License

Apache-2.0, matching upstream. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
