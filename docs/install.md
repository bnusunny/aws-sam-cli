# Installing sam-rs

Linux and macOS:

```sh
curl -sSfL https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.sh | sh
```

**Windows: not yet.** sam-rs does not build for Windows yet, so there is no Windows release and no
Windows installer. `install.sh` run from Git Bash, MSYS2 or Cygwin stops with a message saying
so. (`install.ps1` in this repository is the future Windows installer; it is tested but not
released.)

`install.sh` detects the platform, downloads the matching archive and `SHA256SUMS` from the
GitHub release, checks the archive's SHA-256 before unpacking it, and installs the `sam`
binary to `~/.local/bin`. It needs no sudo, edits no shell rc file (it prints a PATH hint when
the directory is not on `PATH`), sends no telemetry and makes no other network calls. Its own
downloads are HTTPS only, redirects included:
`curl -q --proto '=https' --proto-redir '=https' --tlsv1.2`. Without curl it uses GNU Wget 1.x,
which follows no redirect by itself: `install.sh` follows each one and refuses any URL that is
not `https://` before wget requests it. `curl -q` and `wget --no-config` ignore `~/.curlrc`,
`$CURL_HOME`, `~/.wgetrc`, `/etc/wgetrc` and `$WGETRC`, so no configuration file can loosen
these checks. Proxies set in the environment (`https_proxy` and the like) are used; the
download goes through them as a TLS tunnel to the release host. The `curl ... | sh` line above
fetches `install.sh` itself with your curl defaults; everything `install.sh` downloads after
that is held to HTTPS as described. The script runs from a function called on its last line,
so a truncated download runs nothing. Running it again upgrades in place.

| Platform | Release target | Asset |
|---|---|---|
| Linux x86_64 | `x86_64-unknown-linux-musl` (static) | `sam-rs-x86_64-unknown-linux-musl.tar.gz` |
| Linux aarch64 / arm64 | `aarch64-unknown-linux-musl` (static) | `sam-rs-aarch64-unknown-linux-musl.tar.gz` |
| macOS x86_64 | `x86_64-apple-darwin` | `sam-rs-x86_64-apple-darwin.tar.gz` |
| macOS arm64 (also an x86_64 shell under Rosetta) | `aarch64-apple-darwin` | `sam-rs-aarch64-apple-darwin.tar.gz` |

`install.sh` reads `uname -s` / `uname -m` (and `sysctl -n sysctl.proc_translated` on macOS).
Anything else stops with an error naming the detected OS and architecture.

## Options

| Variable | Default | Meaning |
|---|---|---|
| `SAM_RS_VERSION` | latest release | Install this version, e.g. `0.1.3` (release tag `sam-rs-v0.1.3`). |
| `SAM_RS_INSTALL_DIR` | `$HOME/.local/bin` | Install directory. |
| `SAM_RS_DIST_URL` | `https://github.com/bnusunny/aws-sam-cli/releases` | Base URL laid out like GitHub Releases: `<base>/latest/download/<asset>` and `<base>/download/sam-rs-v<version>/<asset>`. Must be `https://`. |
| `SAM_RS_INSTALL_FORCE` | unset | `1` replaces a `sam` in the install directory that is not sam-rs (see below). |
| `SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP` | unset | Testing only: `1` also accepts a plain `http://127.0.0.1:<port>` base URL. |

Example:

```sh
curl -sSfL https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.sh | SAM_RS_VERSION=0.1.3 SAM_RS_INSTALL_DIR="$HOME/bin" sh
```

The binary is `sam`, because sam-rs is a drop-in replacement for the Python AWS SAM CLI.

`pip install --user aws-sam-cli` and `pipx install aws-sam-cli` also put a `sam` in
`~/.local/bin`, the default install directory. The installer never replaces another program's
`sam` there without being told to. It recognises a sam-rs binary by a marker string built into
it (it reads the file and never runs it), so upgrading sam-rs needs no flag. Anything else at
`<install dir>/sam` (a script such as pip's or pipx's entry point, a symlink, or another binary)
stops the install before any download, with a message naming the file. Then either:

- install sam-rs elsewhere, e.g. `SAM_RS_INSTALL_DIR="$HOME/bin"`, and keep the other `sam`; or
- replace it with `SAM_RS_INSTALL_FORCE=1`. To get the Python AWS SAM CLI's `sam` back later,
  run `pip install --user --force-reinstall aws-sam-cli` or `pipx reinstall aws-sam-cli`.

A directory at `<install dir>/sam` always stops the install.

If another `sam` is elsewhere on `PATH`, the installer warns and names both paths. The warning
says one of three things:

- the other `sam` comes first, so it still runs;
- sam-rs now takes over from it;
- the install directory is not on `PATH` yet, so sam-rs takes over only once that directory
  comes first.

It installs either way.

## Uninstall

`rm ~/.local/bin/sam` (or `$SAM_RS_INSTALL_DIR/sam`). The installer creates no other files. If
you installed with `SAM_RS_INSTALL_FORCE=1` over the Python AWS SAM CLI's `sam`, reinstall
that as shown above.

## Release assets

A release has one archive per target in the table above, plus `install.sh` and one
`SHA256SUMS` covering all of them. `make dist` builds the static Linux musl binaries (aarch64
when the `aarch64-unknown-linux-musl` rustup target is installed) and writes their assets to
`dist/<version>/`. The macOS archives are built only by `.github/workflows/sam-rs-release.yml`,
on a macOS runner.

Each `sam-rs-<target>.tar.gz` holds a `sam-rs-<target>/` directory with:

- the `sam` binary and `VERSION`;
- `LICENSE` and `NOTICE`;
- `THIRD-PARTY-LICENSES`: the Rust crates and the code sam-rs ports;
- `aws-lambda-rie/`: the embedded Lambda Runtime Interface Emulator's LICENSE and NOTICE, and
  the licences of its Go standard library and modules;
- `toolchain/`: the Rust standard library notices, plus musl, LLVM libunwind and zig's
  compiler_rt for the musl builds.

`make dist` stops when a licence text is missing. `scripts/third-party-licenses.py` fails when
a crate or Go module has no licence text, or when a licence file points at a file that is not
shipped. Texts that the dependencies do not ship themselves are fetched by
`third_party/licenses/fetch.py`. It records each URL and sha256 in
`third_party/licenses/SOURCES`, and `fetch.py --check` re-verifies them.

`make dist` also links `dist/latest/download` and `dist/download/sam-rs-v<version>` to
`dist/<version>`, so `dist/` served over HTTP has the layout `SAM_RS_DIST_URL` expects.
`make installer-test` runs `tests/installer/run.sh` against it on a server bound to 127.0.0.1
only. The future `install.ps1` is tested too when `pwsh` is on `PATH` or `PWSH` names it.

Publishing is manual. Pushing a `sam-rs-v<version>` tag runs the release workflow, which
builds the 4 targets and creates the release. A manual run (`workflow_dispatch`) defaults to
`dry_run: true`, which builds and uploads workflow artifacts only. Every job of the workflow
runs only when the repository owner is `bnusunny`, so a fork of this repository never builds
or publishes a release.
