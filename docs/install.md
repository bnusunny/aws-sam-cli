# Installing sam-rs

```sh
curl -sSfL https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.sh | sh
```

`install.sh` detects the platform, downloads `sam-rs-<target>.tar.gz` and `SHA256SUMS` from the
GitHub release, checks the tarball's SHA-256 and installs the `sam` binary to `~/.local/bin`.
It needs no sudo, edits no shell rc file (it prints a PATH hint when the directory is not on
`PATH`), sends no telemetry and makes no other network calls. Its own downloads are HTTPS only,
redirects included (`curl --proto '=https' --proto-redir '=https' --tlsv1.2`; with wget, a
redirect to `http://` fails the download). The whole script runs from a function called on its
last line, so a truncated download runs nothing. Running it again upgrades in place.

| Platform | Release target |
|---|---|
| Linux x86_64 | `x86_64-unknown-linux-musl` (static) |
| Linux aarch64 / arm64 | `aarch64-unknown-linux-musl` (static) |
| macOS x86_64 | `x86_64-apple-darwin` |
| macOS arm64 | `aarch64-apple-darwin` |

Anything else stops with an error naming the detected OS and architecture.

## Options

| Variable | Default | Meaning |
|---|---|---|
| `SAM_RS_VERSION` | latest release | Install this version, e.g. `0.1.0` (release tag `sam-rs-v0.1.0`). |
| `SAM_RS_INSTALL_DIR` | `$HOME/.local/bin` | Install directory. |
| `SAM_RS_DIST_URL` | `https://github.com/bnusunny/aws-sam-cli/releases` | Base URL laid out like GitHub Releases: `<base>/latest/download/<asset>` and `<base>/download/sam-rs-v<version>/<asset>`. Must be `https://`. |
| `SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP` | unset | Testing only: `1` also accepts a plain `http://127.0.0.1:<port>` base URL. |

Pass them to `sh`, for example:

```sh
curl -sSfL https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.sh | SAM_RS_VERSION=0.1.0 SAM_RS_INSTALL_DIR="$HOME/bin" sh
```

The binary is called `sam`. If another `sam` (such as the Python AWS SAM CLI) comes earlier on
`PATH`, the installer says so.

## Uninstall

Delete the binary:

```sh
rm ~/.local/bin/sam
```

(or `$SAM_RS_INSTALL_DIR/sam`). The installer creates no other files.

## Release assets

`make dist` builds the static musl binaries (aarch64 when the `aarch64-unknown-linux-musl` rustup
target is installed) and writes the assets to `dist/<version>/`:

- `sam-rs-<target>.tar.gz`: `sam-rs-<target>/` with `sam`, `VERSION`, `LICENSE`, `NOTICE`,
  `THIRD-PARTY-LICENSES` (the Rust crates), `aws-lambda-rie/` (the embedded Lambda Runtime
  Interface Emulator's licence and its Go modules) and `toolchain/` (Rust standard library, musl,
  LLVM libunwind, zig compiler_rt).
- `install.sh` and `SHA256SUMS`.

It also links `dist/latest/download` and `dist/download/sam-rs-v<version>` to `dist/<version>`,
so `dist/` served over HTTP has the layout `SAM_RS_DIST_URL` expects. `make installer-test` runs
`tests/installer/run.sh` against it on a 127.0.0.1-only server.

Publishing is manual. `.github/workflows/sam-rs-release.yml` builds and uploads the assets when
a `sam-rs-v<version>` tag is pushed; alternatively, upload `dist/<version>/*` with
`gh release create sam-rs-v<version> --repo bnusunny/aws-sam-cli`.
