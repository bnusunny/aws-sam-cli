# sam-rs

A Rust rewrite of the [AWS SAM CLI](https://github.com/aws/aws-sam-cli) together with its
SAM-specific dependencies, [aws-sam-translator](https://github.com/aws/serverless-application-model)
and [aws-lambda-builders](https://github.com/aws/aws-lambda-builders). It ships one static
binary, `sam`, with the same command tree and flags as upstream.

Status: **scaffold**. Every command parses its arguments and exits with
"not yet implemented". See [docs/PROGRESS.md](docs/PROGRESS.md) for the per-command checklist
and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the design.

## Build

```sh
make check      # fmt --check, clippy -D warnings, build, test
cargo run -p sam-cli -- --help
```

Requires the stable Rust toolchain (pinned by `rust-toolchain.toml`).

## License

Apache-2.0, matching upstream. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
