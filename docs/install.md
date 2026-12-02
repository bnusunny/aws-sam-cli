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
| Windows x64 (AMD64) | `x86_64-pc-windows-msvc` | `sam-rs-x86_64-pc-windows-msvc.zip` | `%LOCALAPPDATA%\sam-rs\bin\sam.exe` |
| Windows ARM64 | `aarch64-pc-windows-msvc` | `sam-rs-aarch64-pc-windows-msvc.zip` | `%LOCALAPPDATA%\sam-rs\bin\sam.exe` |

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

The binary is `sam` on every OS (`sam.exe` on Windows): sam-rs is a drop-in replacement for
the Python AWS SAM CLI. When another `sam` is on `PATH` (on Windows also `sam.cmd`, `sam.bat`
and the rest of `PATHEXT`, as the AWS SAM CLI installer creates `sam.cmd`), the installer warns
and names both paths: whether that one still runs because it comes first, whether sam-rs now
takes over from it, or, when the install directory is not on `PATH` yet, that sam-rs takes
over only once its directory comes first. It installs either way.

## Uninstall

The installers create no other files.

- Linux and macOS: `rm ~/.local/bin/sam` (or `$SAM_RS_INSTALL_DIR/sam`).
- Windows: `Remove-Item "$env:LOCALAPPDATA\sam-rs" -Recurse` (or delete `sam.exe` from
  `$env:SAM_RS_INSTALL_DIR`), then remove that directory from your user `Path` if you added it.

## Release assets

`make dist` builds the static Linux musl binaries (aarch64 when the `aarch64-unknown-linux-musl`
rustup target is installed) and writes the assets to `dist/<version>/`. The macOS and Windows
archives are built only by `.github/workflows/sam-rs-release.yml` on native runners.

- `sam-rs-<target>.tar.gz` / `.zip`: `sam-rs-<target>/` with the binary (`sam`, or
  `sam.exe` on Windows), `VERSION`, `LICENSE`, `NOTICE`, `THIRD-PARTY-LICENSES` (the Rust
  crates and the code sam-rs ports), `aws-lambda-rie/` (the embedded Lambda Runtime Interface
  Emulator's LICENSE, NOTICE and its Go standard library and modules' licences) and `toolchain/` (Rust standard library; for musl also musl, LLVM libunwind and
  zig's compiler_rt).
- `install.sh`, `install.ps1` and one `SHA256SUMS` covering every asset.

`make dist` stops when a licence text is missing: `scripts/third-party-licenses.py` fails for a
crate or Go module without its text, or a licence file pointing at one that is not shipped.
Texts the dependencies do not ship are fetched by `third_party/licenses/fetch.py`, which records
each URL and sha256 in `third_party/licenses/SOURCES` (`fetch.py --check` re-verifies them).

It also links `dist/latest/download` and `dist/download/sam-rs-v<version>` to `dist/<version>`,
so `dist/` served over HTTP has the layout `SAM_RS_DIST_URL` expects. `make installer-test` runs
`tests/installer/run.sh` against it on a 127.0.0.1-only server (`install.ps1` too when `pwsh`
is on `PATH` or `PWSH` names it).

Publishing is manual: pushing a `sam-rs-v<version>` tag runs the release workflow, which builds
the 6 targets and creates the release; a manual run (`workflow_dispatch`) defaults to
`dry_run: true`, which builds and uploads workflow artifacts only.
