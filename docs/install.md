# Installing sam-rs

Linux and macOS:

```sh
curl -sSfL https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.sh | sh
```

Windows (PowerShell 5.1 or 7):

```powershell
irm https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.ps1 | iex
```

Both installers detect the platform, download the matching archive and `SHA256SUMS` from the
GitHub release, check the archive's SHA-256 before unpacking it, and install one binary. They
need no sudo or admin rights, edit no shell rc file or PATH (they print what to add when the
directory is not on `PATH`), send no telemetry and make no other network calls. Their own
downloads are HTTPS only, redirects included: `install.sh` runs
`curl --proto '=https' --proto-redir '=https' --tlsv1.2` (with wget, a redirect to `http://`
fails the download), and `install.ps1` follows each redirect itself and refuses any hop that is
not `https://` (TLS 1.2 or later on Windows PowerShell 5.1). Each script runs from a function
called on its last line, so a truncated download runs nothing. Running one again upgrades in
place.

| Platform | Release target | Asset | Installed as |
|---|---|---|---|
| Linux x86_64 | `x86_64-unknown-linux-musl` (static) | `sam-rs-x86_64-unknown-linux-musl.tar.gz` | `~/.local/bin/sam` |
| Linux aarch64 / arm64 | `aarch64-unknown-linux-musl` (static) | `sam-rs-aarch64-unknown-linux-musl.tar.gz` | `~/.local/bin/sam` |
| macOS x86_64 | `x86_64-apple-darwin` | `sam-rs-x86_64-apple-darwin.tar.gz` | `~/.local/bin/sam` |
| macOS arm64 (also an x86_64 shell under Rosetta) | `aarch64-apple-darwin` | `sam-rs-aarch64-apple-darwin.tar.gz` | `~/.local/bin/sam` |
| Windows x64 (AMD64) | `x86_64-pc-windows-msvc` | `sam-rs-x86_64-pc-windows-msvc.zip` | `%LOCALAPPDATA%\sam-rs\bin\sam-rs.exe` |
| Windows ARM64 | `aarch64-pc-windows-msvc` | `sam-rs-aarch64-pc-windows-msvc.zip` | `%LOCALAPPDATA%\sam-rs\bin\sam-rs.exe` |

`install.sh` reads `uname -s` / `uname -m` (and `sysctl -n sysctl.proc_translated` on macOS);
`install.ps1` reads `PROCESSOR_ARCHITEW6432`, then `PROCESSOR_ARCHITECTURE`. Anything else
stops with an error naming what was detected; `install.sh` run from Git Bash, MSYS2 or Cygwin
points at the PowerShell one-liner.

## Options

Both installers read the same environment variables:

| Variable | Default | Meaning |
|---|---|---|
| `SAM_RS_VERSION` | latest release | Install this version, e.g. `0.1.0` (release tag `sam-rs-v0.1.0`). |
| `SAM_RS_INSTALL_DIR` | `$HOME/.local/bin`; Windows: `$env:LOCALAPPDATA\sam-rs\bin` | Install directory. |
| `SAM_RS_DIST_URL` | `https://github.com/bnusunny/aws-sam-cli/releases` | Base URL laid out like GitHub Releases: `<base>/latest/download/<asset>` and `<base>/download/sam-rs-v<version>/<asset>`. Must be `https://`. |
| `SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP` | unset | Testing only: `1` also accepts a plain `http://127.0.0.1:<port>` base URL. |

Examples:

```sh
curl -sSfL https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.sh | SAM_RS_VERSION=0.1.0 SAM_RS_INSTALL_DIR="$HOME/bin" sh
```

```powershell
$env:SAM_RS_VERSION = '0.1.0'; irm https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.ps1 | iex
```

On Linux and macOS the binary is called `sam`; if another `sam` (such as the Python AWS SAM
CLI) comes earlier on `PATH`, the installer says so. On Windows it is `sam-rs.exe`.

## Uninstall

The installers create no other files.

- Linux and macOS: `rm ~/.local/bin/sam` (or `$SAM_RS_INSTALL_DIR/sam`).
- Windows: `Remove-Item "$env:LOCALAPPDATA\sam-rs" -Recurse` (or delete `sam-rs.exe` from
  `$env:SAM_RS_INSTALL_DIR`), then remove that directory from your user `Path` if you added it.

## Release assets

`make dist` builds the static Linux musl binaries (aarch64 when the `aarch64-unknown-linux-musl`
rustup target is installed) and writes the assets to `dist/<version>/`. The macOS and Windows
archives are built only by `.github/workflows/sam-rs-release.yml` on native runners.

- `sam-rs-<target>.tar.gz` / `.zip`: `sam-rs-<target>/` with the binary (`sam`, or
  `sam-rs.exe` on Windows), `VERSION`, `LICENSE`, `NOTICE`, `THIRD-PARTY-LICENSES` (the Rust
  crates), `aws-lambda-rie/` (the embedded Lambda Runtime Interface Emulator's licence and its
  Go modules) and `toolchain/` (Rust standard library; for musl also musl, LLVM libunwind and
  zig's compiler_rt).
- `install.sh`, `install.ps1` and one `SHA256SUMS` covering every asset.

It also links `dist/latest/download` and `dist/download/sam-rs-v<version>` to `dist/<version>`,
so `dist/` served over HTTP has the layout `SAM_RS_DIST_URL` expects. `make installer-test` runs
`tests/installer/run.sh` against it on a 127.0.0.1-only server (`install.ps1` too when `pwsh`
is on `PATH` or `PWSH` names it).

Publishing is manual: pushing a `sam-rs-v<version>` tag runs the release workflow, which builds
the 6 targets and creates the release; a manual run (`workflow_dispatch`) defaults to
`dry_run: true`, which builds and uploads workflow artifacts only.
