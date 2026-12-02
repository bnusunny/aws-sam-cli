#!/bin/sh
# End-to-end tests of install.sh against the `make dist` output, served on loopback only.
#
#   tests/installer/run.sh [dist dir]      (default: dist; `make installer-test` builds it first)
#
# A `python3 -m http.server --bind 127.0.0.1` serves copies of the dist tree (good, tampered
# and incomplete releases). Every installer run gets `env -i` with a temporary HOME and
# TMPDIR; the only network the installer reaches is that loopback server (or fake curl/wget
# scripts that record their arguments and fetch nothing). tests/installer/https-cases.sh runs
# the real wget and curl over HTTPS with redirects inside `unshare -rmn`, where the only network
# is that namespace's own loopback. After the good install the
# installed binary runs `--version` only, under `env -i ... unshare -rn`. The real HOME's
# ~/.local/bin and shell rc files are compared before and after. The server is stopped at the
# end and `ss -ltnp` must show nothing on its port.
set -eu

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DIST="$(cd "${1:-$ROOT/dist}" && pwd)"
REAL_HOME="${HOME:?}"
SYS_PATH=/usr/bin:/bin

case "$(uname -m)" in
    x86_64) HOST_TARGET=x86_64-unknown-linux-musl ;;
    aarch64) HOST_TARGET=aarch64-unknown-linux-musl ;;
    *) echo "installer-test: unsupported host $(uname -m)" >&2; exit 1 ;;
esac
[ "$(uname -s)" = Linux ] || { echo "installer-test: Linux only" >&2; exit 1; }

VERSION="$(basename "$(readlink "$DIST/latest/download")")"
REL="$DIST/$VERSION"
[ -f "$REL/sam-rs-$HOST_TARGET.tar.gz" ] || {
    echo "installer-test: $REL/sam-rs-$HOST_TARGET.tar.gz missing; run make dist" >&2
    exit 1
}

WORK="$(mktemp -d "${TMPDIR:-/tmp}/sam-rs-installer-test.XXXXXX")"
SERVER_PID=""
PORT=""
PASS=0
FAIL=0

stop_server() {
    if [ -n "$SERVER_PID" ]; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
        SERVER_PID=""
    fi
}
cleanup() {
    stop_server
    rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

ok() {
    PASS=$((PASS + 1))
    printf 'ok   %s\n' "$1"
}
bad() {
    FAIL=$((FAIL + 1))
    printf 'FAIL %s\n' "$1"
    if [ -n "${2:-}" ] && [ -f "$2" ]; then
        sed 's/^/     | /' "$2"
    fi
}

# What the installer may never touch in the real HOME.
snapshot_real_home() {
    for f in .local/bin .profile .bashrc .bash_profile .bash_login .zshrc .zprofile .zshenv \
        .kshrc .cshrc .tcshrc .config/fish/config.fish; do
        p="$REAL_HOME/$f"
        if [ -d "$p" ]; then
            ls -la --time-style=full-iso "$p"
        elif [ -e "$p" ]; then
            ls -l --time-style=full-iso "$p"
            cksum <"$p"
        else
            echo "absent $f"
        fi
    done
}
snapshot_real_home >"$WORK/home.before"

# --- release contents: the Linux/macOS archives built here, install.sh, SHA256SUMS --------
want="$(cd "$REL" && { find . -maxdepth 1 -name 'sam-rs-*.tar.gz' | sed 's|^\./||' | sort; echo install.sh; })"
all="$(cd "$REL" && find . -maxdepth 1 -type f | sed 's|^\./||' | sort)"
if [ "$(awk '{ print $2 }' "$REL/SHA256SUMS")" = "$want" ] &&
    [ "$all" = "$(printf '%s\nSHA256SUMS\n' "$want" | sort)" ] &&
    (cd "$REL" && sha256sum -c --quiet SHA256SUMS); then
    ok "release has only $(printf '%s' "$want" | tr '\n' ' ') and SHA256SUMS (no install.ps1, no zip); sums match"
else
    bad "release contents"
    printf '%s\n' "$all"
    cat "$REL/SHA256SUMS"
fi

# --- fixtures ---------------------------------------------------------------------------
www="$WORK/www"
mkdir -p "$www" "$WORK/ref"
tar -xzf "$REL/sam-rs-$HOST_TARGET.tar.gz" -C "$WORK/ref"
REF_BIN="$WORK/ref/sam-rs-$HOST_TARGET/sam"

# site <name>: a copy of the release laid out like GitHub Releases.
site() {
    mkdir -p "$www/$1/latest/download" "$www/$1/download/sam-rs-v$VERSION"
    cp "$REL"/* "$www/$1/latest/download/"
    cp "$REL"/* "$www/$1/download/sam-rs-v$VERSION/"
}
site good
site badsum
printf 'x' >>"$www/badsum/latest/download/sam-rs-$HOST_TARGET.tar.gz"
site nosum
grep -v " sam-rs-$HOST_TARGET.tar.gz\$" "$REL/SHA256SUMS" >"$www/nosum/latest/download/SHA256SUMS"

# Fake programs: they record their arguments in $WORK/calls.log and fetch nothing.
mkdir -p "$WORK/fake-curl" "$WORK/fake-wget" "$WORK/fake-busybox-wget"
cat >"$WORK/fake-curl/curl" <<EOF
#!/bin/sh
printf 'curl %s\n' "\$*" >>"$WORK/calls.log"
exit 22
EOF
# A GNU-looking wget that records its arguments, writes an empty log and fails (as on a 404).
cat >"$WORK/fake-wget/wget" <<EOF
#!/bin/sh
[ "\$1" = --version ] && { echo 'GNU Wget 1.21.3 built on linux-gnu.'; exit 0; }
printf 'wget %s\n' "\$*" >>"$WORK/calls.log"
exit 8
EOF
# BusyBox's wget: no --version, a BusyBox banner in its help.
cat >"$WORK/fake-busybox-wget/wget" <<EOF
#!/bin/sh
[ "\$1" = --version ] && { echo 'wget: unrecognized option: version' >&2; echo 'BusyBox v1.36.1 (2024-06-10 07:11:47 UTC) multi-call binary.' >&2; exit 1; }
printf 'wget %s\n' "\$*" >>"$WORK/calls.log"
exit 1
EOF
chmod 755 "$WORK/fake-curl/curl" "$WORK/fake-wget/wget" "$WORK/fake-busybox-wget/wget"

# fake_uname <dir> <os> <arch>
fake_uname() {
    mkdir -p "$1"
    # shellcheck disable=SC2016 # $1 belongs to the generated script
    printf '#!/bin/sh\ncase "$1" in -s) echo %s ;; -m) echo %s ;; *) echo %s ;; esac\n' \
        "$2" "$3" "$2" >"$1/uname"
    chmod 755 "$1/uname"
}

# A PATH without curl (and optionally with a fake wget), for the wget paths.
farm() {
    mkdir -p "$1"
    for c in sh uname mktemp tar gzip awk grep tr head cut mkdir cp chmod mv rm sha256sum cat sed; do
        ln -s "$(command -v "$c")" "$1/$c"
    done
}
farm "$WORK/nocurl"
ln -s "$(command -v wget)" "$WORK/nocurl/wget"
farm "$WORK/nocurl-fakewget"
ln -s "$WORK/fake-wget/wget" "$WORK/nocurl-fakewget/wget"
farm "$WORK/nocurl-busybox"
ln -s "$WORK/fake-busybox-wget/wget" "$WORK/nocurl-busybox/wget"

# --- server -----------------------------------------------------------------------------
# Port 0: the server binds a free port itself and prints it ("Serving HTTP on 127.0.0.1 port
# <n> ..."), so no other process can take the port between choosing and binding it.
python3 -u -m http.server 0 --bind 127.0.0.1 --directory "$www" >"$WORK/server.log" 2>&1 &
SERVER_PID=$!
i=0
until PORT="$(sed -n 's/^Serving HTTP on 127\.0\.0\.1 port \([0-9][0-9]*\) .*/\1/p' "$WORK/server.log")" &&
    [ -n "$PORT" ]; do
    i=$((i + 1))
    [ "$i" -lt 50 ] || { echo "installer-test: http server did not start" >&2; cat "$WORK/server.log" >&2; exit 1; }
    sleep 0.2
done
curl -q -fsS -o /dev/null "http://127.0.0.1:$PORT/good/latest/download/SHA256SUMS" || {
    echo "installer-test: http server on port $PORT does not serve the test site" >&2
    exit 1
}
listen="$(ss -ltnH "sport = :$PORT" | awk '{ print $4 }')"
if [ "$listen" = "127.0.0.1:$PORT" ]; then ok "server listens on 127.0.0.1:$PORT only"; else bad "server listens on '$listen'"; fi
BASE="http://127.0.0.1:$PORT"

# --- helpers ----------------------------------------------------------------------------
N=0
# run_installer <path> [VAR=value...]: runs install.sh with env -i, a fresh HOME and TMPDIR.
# Sets H (the temp HOME), T (TMPDIR), OUT (combined output file) and RC.
run_installer() {
    N=$((N + 1))
    H="$WORK/home$N"
    T="$WORK/tmp$N"
    OUT="$WORK/out$N"
    mkdir -p "$H" "$T"
    _path="$1"
    shift
    RC=0
    env -i HOME="$H" TMPDIR="$T" PATH="$_path" "$@" sh "$ROOT/install.sh" >"$OUT" 2>&1 || RC=$?
}
loopback() {
    run_installer "$SYS_PATH" SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 "$@"
}
has() {
    grep -q -e "$1" "$OUT"
}
tmp_clean() {
    [ -z "$(ls -A "$T")" ]
}
# expect_refused <name> <message pattern>: non-zero exit, message, nothing installed, TMPDIR clean.
expect_refused() {
    if [ "$RC" -ne 0 ] && has "$2" && [ ! -e "$H/.local/bin/sam" ] && tmp_clean; then
        ok "$1"
    else
        bad "$1 (rc=$RC)" "$OUT"
    fi
}
# only_file_in_home <home> <relative path>: the install created nothing else under HOME.
only_file_in_home() {
    [ "$(cd "$1" && find . -type f -o -type l)" = "./$2" ]
}

# --- good install, the one-liner shape: curl | sh ---------------------------------------
N=$((N + 1))
H="$WORK/home$N"
T="$WORK/tmp$N"
OUT="$WORK/out$N"
mkdir -p "$H" "$T"
RC=0
curl --proto '=http' -fsS "$BASE/good/latest/download/install.sh" |
    env -i HOME="$H" TMPDIR="$T" PATH="$SYS_PATH" SAM_RS_DIST_URL="$BASE/good" \
        SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 sh >"$OUT" 2>&1 || RC=$?
if [ "$RC" -eq 0 ] && [ -x "$H/.local/bin/sam" ] && cmp -s "$REF_BIN" "$H/.local/bin/sam" &&
    has "installed sam-rs $VERSION to $H/.local/bin/sam" && tmp_clean &&
    only_file_in_home "$H" .local/bin/sam; then
    ok "good install via curl | sh (latest) into a temp HOME, no rc files, TMPDIR cleaned"
else
    bad "good install via curl | sh (rc=$RC)" "$OUT"
fi
if has "is not on PATH" && has "export PATH=\"$H/.local/bin:\$PATH\""; then
    ok "PATH hint printed"
else
    bad "PATH hint" "$OUT"
fi
GOOD_BIN="$H/.local/bin/sam"
ver_out="$(env -i HOME="$H" PATH="$SYS_PATH" unshare -rn "$GOOD_BIN" --version 2>&1)" || true
if [ "$ver_out" = "SAM CLI, version 1.174.1" ]; then
    ok "installed binary --version: $ver_out"
else
    bad "installed binary --version: '$ver_out'"
fi

# --- pinned version ---------------------------------------------------------------------
loopback SAM_RS_DIST_URL="$BASE/good/" SAM_RS_VERSION="$VERSION"
if [ "$RC" -eq 0 ] && cmp -s "$REF_BIN" "$H/.local/bin/sam" &&
    has "from $BASE/good/download/sam-rs-v$VERSION"; then
    ok "pinned SAM_RS_VERSION=$VERSION uses download/sam-rs-v$VERSION"
else
    bad "pinned version" "$OUT"
fi
loopback SAM_RS_DIST_URL="$BASE/good" SAM_RS_VERSION=99.0.0
expect_refused "unknown SAM_RS_VERSION fails (404), nothing installed" "could not download $BASE/good/download/sam-rs-v99.0.0/SHA256SUMS"
loopback SAM_RS_DIST_URL="$BASE/good" SAM_RS_VERSION=../good
expect_refused "SAM_RS_VERSION with a path is refused" "invalid SAM_RS_VERSION"

# --- other shells -----------------------------------------------------------------------
for shell in ksh zsh; do
    if command -v "$shell" >/dev/null 2>&1; then
        N=$((N + 1))
        H="$WORK/home$N"
        T="$WORK/tmp$N"
        OUT="$WORK/out$N"
        mkdir -p "$H" "$T"
        RC=0
        if [ "$shell" = zsh ]; then set -- zsh --emulate sh; else set -- "$shell"; fi
        env -i HOME="$H" TMPDIR="$T" PATH="$SYS_PATH" SAM_RS_DIST_URL="$BASE/good" \
            SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 "$@" "$ROOT/install.sh" >"$OUT" 2>&1 || RC=$?
        if [ "$RC" -eq 0 ] && cmp -s "$REF_BIN" "$H/.local/bin/sam" && tmp_clean; then
            ok "good install under $*"
        else
            bad "good install under $* (rc=$RC)" "$OUT"
        fi
    else
        printf 'skip good install under %s (not installed)\n' "$shell"
    fi
done

# --- SAM_RS_INSTALL_DIR -----------------------------------------------------------------
loopback SAM_RS_DIST_URL="$BASE/good" SAM_RS_INSTALL_DIR="$WORK/custom/bin"
if [ "$RC" -eq 0 ] && cmp -s "$REF_BIN" "$WORK/custom/bin/sam" && [ -z "$(ls -A "$H")" ]; then
    ok "SAM_RS_INSTALL_DIR installs there and leaves HOME empty"
else
    bad "SAM_RS_INSTALL_DIR (rc=$RC)" "$OUT"
fi

# --- a TMPDIR whose path holds a backslash: the hash is still read right ------------------
N=$((N + 1))
H="$WORK/home$N"
T="$WORK/tmp$N/back\\slash"
OUT="$WORK/out$N"
mkdir -p "$H" "$T"
RC=0
env -i HOME="$H" TMPDIR="$T" PATH="$SYS_PATH" SAM_RS_DIST_URL="$BASE/good" \
    SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 sh "$ROOT/install.sh" >"$OUT" 2>&1 || RC=$?
if [ "$RC" -eq 0 ] && cmp -s "$REF_BIN" "$H/.local/bin/sam" && tmp_clean; then
    ok "TMPDIR with a backslash in its path installs (checksum read from stdin)"
else
    bad "TMPDIR with a backslash (rc=$RC)" "$OUT"
fi

# --- checksums --------------------------------------------------------------------------
loopback SAM_RS_DIST_URL="$BASE/badsum"
expect_refused "checksum mismatch refused" "checksum mismatch for sam-rs-$HOST_TARGET.tar.gz"
loopback SAM_RS_DIST_URL="$BASE/nosum"
expect_refused "missing SHA256SUMS entry refused" "SHA256SUMS has no entry for sam-rs-$HOST_TARGET.tar.gz"

# --- URLs that are not HTTPS: refused before any download (fake curl records calls) -----
: >"$WORK/calls.log"
for url in "http://example.com/sam-rs" "http://127.0.0.1.example.com:80/x" \
    "http://127.0.0.1:80@example.com/x" "http://127.0.0.1/x" "ftp://127.0.0.1:21/x" "file:///etc"; do
    run_installer "$WORK/fake-curl:$SYS_PATH" SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$url"
    expect_refused "non-HTTPS URL refused: $url" "refusing download URL '$url': only https:// is allowed"
done
run_installer "$WORK/fake-curl:$SYS_PATH" SAM_RS_DIST_URL="$BASE/good"
expect_refused "loopback http refused without SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1" "only https:// is allowed"
if [ ! -s "$WORK/calls.log" ]; then ok "no download attempted for refused URLs"; else bad "downloads attempted" "$WORK/calls.log"; fi

# --- default download location (GitHub Releases), fake curl: no network -----------------
: >"$WORK/calls.log"
run_installer "$WORK/fake-curl:$SYS_PATH"
gh=https://github.com/bnusunny/aws-sam-cli/releases
if [ "$RC" -ne 0 ] && [ "$(wc -l <"$WORK/calls.log")" -eq 1 ] &&
    grep -qx "curl -q --proto =https --proto-redir =https --tlsv1.2 -fsSL -o $T/sam-rs-install\.[A-Za-z0-9]*/SHA256SUMS $gh/latest/download/SHA256SUMS" "$WORK/calls.log"; then
    ok "default: $gh/latest/download/SHA256SUMS over HTTPS-only curl (-q: no curlrc), redirects HTTPS-only"
else
    bad "default URL (rc=$RC)" "$WORK/calls.log"
fi
if tmp_clean; then ok "TMPDIR cleaned after a failed download"; else bad "TMPDIR not cleaned" "$OUT"; fi
: >"$WORK/calls.log"
run_installer "$WORK/fake-curl:$SYS_PATH" SAM_RS_VERSION=1.2.3
if grep -q " $gh/download/sam-rs-v1.2.3/SHA256SUMS\$" "$WORK/calls.log"; then
    ok "default pinned: $gh/download/sam-rs-v1.2.3/SHA256SUMS"
else
    bad "default pinned URL" "$WORK/calls.log"
fi

# --- wget -------------------------------------------------------------------------------
run_installer "$WORK/nocurl" SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/good"
if [ "$RC" -eq 0 ] && cmp -s "$REF_BIN" "$H/.local/bin/sam" && tmp_clean; then
    ok "wget fallback (no curl on PATH) installs"
else
    bad "wget fallback (rc=$RC)" "$OUT"
fi
: >"$WORK/calls.log"
run_installer "$WORK/nocurl-fakewget"
expect_refused "wget: a failed request fails the install" "download failed: $gh/latest/download/SHA256SUMS"
if [ "$(wc -l <"$WORK/calls.log")" -eq 1 ] &&
    grep -qx -e "wget --no-config --no-hsts --https-only --secure-protocol=TLSv1_2 --max-redirect=0 -S -o $T/sam-rs-install\.[A-Za-z0-9]*/wget\.log -O $T/sam-rs-install\.[A-Za-z0-9]*/SHA256SUMS $gh/latest/download/SHA256SUMS" "$WORK/calls.log"; then
    ok "wget runs with --no-config --no-hsts --https-only --secure-protocol=TLSv1_2 --max-redirect=0 -S"
else
    bad "wget arguments" "$WORK/calls.log"
fi
: >"$WORK/calls.log"
run_installer "$WORK/nocurl-busybox"
if [ "$RC" -ne 0 ] && has "this wget is not GNU Wget 1.x" && has "install curl" && [ ! -s "$WORK/calls.log" ] && tmp_clean; then
    ok "BusyBox wget: refused before any download, says to install curl"
else
    bad "BusyBox wget (rc=$RC)" "$OUT"
fi

# --- real wget and real curl over HTTPS with redirects, in a private namespace -----------
if unshare -rmn true 2>/dev/null; then
    RC=0
    unshare -rmn "$ROOT/tests/installer/https-cases.sh" "$ROOT/install.sh" "$REL" "$HOST_TARGET" \
        "$WORK/https" "$REF_BIN" >"$WORK/https.out" 2>&1 || RC=$?
    cat "$WORK/https.out"
    _ok="$(grep -c '^ok ' "$WORK/https.out" || true)"
    _bad="$(grep -c '^FAIL ' "$WORK/https.out" || true)"
    PASS=$((PASS + _ok))
    FAIL=$((FAIL + _bad))
    if [ "$RC" -ne 0 ] || [ "$_ok" -eq 0 ]; then
        bad "https-cases.sh exited $RC with $_ok passed"
    fi
else
    printf 'skip real wget/curl HTTPS cases (unshare -rmn not permitted here)\n'
fi

# --- platforms (fake uname) -------------------------------------------------------------
for p in "FreeBSD x86_64" "Linux riscv64" "Darwin ppc" "SunOS i86pc"; do
    # shellcheck disable=SC2086 # split "<os> <arch>" on purpose
    set -- $p
    fake_uname "$WORK/uname-$1-$2" "$1" "$2"
    run_installer "$WORK/uname-$1-$2:$WORK/fake-curl:$SYS_PATH" SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/good"
    expect_refused "unsupported platform refused: $1 $2" "unsupported platform: OS '$1', architecture '$2'"
done
for p in "MINGW64_NT-10.0-19045 x86_64" "MSYS_NT-10.0-19045 x86_64" "CYGWIN_NT-10.0 x86_64"; do
    # shellcheck disable=SC2086 # split "<os> <arch>" on purpose
    set -- $p
    fake_uname "$WORK/uname-$1-$2" "$1" "$2"
    run_installer "$WORK/uname-$1-$2:$WORK/fake-curl:$SYS_PATH"
    expect_refused "Windows shell $1: Windows is not supported yet" "this is Windows ($1); sam-rs does not support Windows yet"
done
# Fake sysctl for the Rosetta check: prints $2 for sysctl.proc_translated.
fake_sysctl() {
    mkdir -p "$1"
    # shellcheck disable=SC2016 # $2 belongs to the generated script
    printf '#!/bin/sh\n[ "$2" = sysctl.proc_translated ] && echo %s\n' "$2" >"$1/sysctl"
    chmod 755 "$1/sysctl"
}
fake_sysctl "$WORK/sysctl-rosetta" 1
fake_sysctl "$WORK/sysctl-native" 0
# The picked asset: fake curl serves an empty SHA256SUMS, so the tarball URL gets requested.
mkdir -p "$WORK/fake-curl-sums"
cat >"$WORK/fake-curl-sums/curl" <<EOF
#!/bin/sh
printf 'curl %s\n' "\$*" >>"$WORK/calls.log"
case "\$*" in
    *SHA256SUMS) ;;
    *) exit 22 ;;
esac
while [ \$# -gt 1 ]; do
    if [ "\$1" = -o ]; then : >"\$2"; exit 0; fi
    shift
done
exit 22
EOF
chmod 755 "$WORK/fake-curl-sums/curl"
for p in "Linux x86_64 - x86_64-unknown-linux-musl" "Linux amd64 - x86_64-unknown-linux-musl" \
    "Linux aarch64 - aarch64-unknown-linux-musl" "Linux arm64 - aarch64-unknown-linux-musl" \
    "Darwin x86_64 - x86_64-apple-darwin" "Darwin x86_64 native x86_64-apple-darwin" \
    "Darwin x86_64 rosetta aarch64-apple-darwin" "Darwin arm64 - aarch64-apple-darwin" \
    "Darwin arm64 rosetta aarch64-apple-darwin"; do
    # shellcheck disable=SC2086 # split "<os> <arch> <sysctl> <target>" on purpose
    set -- $p
    fake_uname "$WORK/uname-$1-$2" "$1" "$2"
    path="$WORK/uname-$1-$2:$WORK/fake-curl-sums:$SYS_PATH"
    if [ "$3" != - ]; then path="$WORK/sysctl-$3:$path"; fi
    : >"$WORK/calls.log"
    run_installer "$path"
    if has "installing the latest sam-rs ($4)" &&
        grep -q " https://github.com/bnusunny/aws-sam-cli/releases/latest/download/sam-rs-$4.tar.gz\$" "$WORK/calls.log"; then
        ok "target mapping: $1 $2 (sysctl: $3) -> sam-rs-$4.tar.gz"
    else
        bad "target mapping $1 $2 (sysctl: $3)" "$WORK/calls.log"
    fi
done

# --- another program's `sam` in the install dir: refused unless SAM_RS_INSTALL_FORCE=1 -------
if LC_ALL=C grep -a -q -F -e 'sam-rs:install-marker:1' "$REF_BIN"; then
    ok "the release binary carries the sam-rs install marker"
else
    bad "the release binary lacks the sam-rs install marker"
fi
# What pip/pipx install as the AWS SAM CLI's entry point.
mkdir -p "$WORK/not-sam-rs"
printf '#!/usr/bin/python3\n# -*- coding: utf-8 -*-\nimport sys\nfrom samcli.cli.main import cli\nif __name__ == "__main__":\n    sys.exit(cli())\n' >"$WORK/not-sam-rs/pip-sam"
cp /bin/true "$WORK/not-sam-rs/binary-sam"
ln -s "$WORK/not-sam-rs/pip-sam" "$WORK/not-sam-rs/link-sam"
# Both of these hold the marker, so only check_replace's `#!` and `! -L` tests refuse them.
printf '#!/bin/sh\n# sam-rs:install-marker:1\nexit 0\n' >"$WORK/not-sam-rs/marker-script-sam"
ln -s "$REF_BIN" "$WORK/not-sam-rs/samrs-link-sam"
for p in "pip-sam a script (#!/usr/bin/python3)" "binary-sam a file without the sam-rs marker" "link-sam a symlink" \
    "marker-script-sam a script (#!/bin/sh)" "samrs-link-sam a symlink"; do
    # shellcheck disable=SC2086 # split "<fixture> <description>" on purpose
    set -- $p
    f="$1"
    shift
    d="$WORK/other-$f"
    mkdir -p "$d"
    cp -P "$WORK/not-sam-rs/$f" "$d/sam"
    : >"$WORK/calls.log"
    loopback SAM_RS_DIST_URL="$BASE/good" SAM_RS_INSTALL_DIR="$d"
    if [ "$RC" -ne 0 ] && grep -qF -e "$d/sam is $*, not sam-rs" "$OUT" && has "SAM_RS_INSTALL_DIR=<dir>" &&
        has "SAM_RS_INSTALL_FORCE=1" && ! has "installing the latest" && [ "$(ls -A "$d")" = sam ] &&
        if [ -L "$WORK/not-sam-rs/$f" ]; then [ -L "$d/sam" ]; else cmp -s "$WORK/not-sam-rs/$f" "$d/sam"; fi &&
        tmp_clean; then
        ok "other program's sam ($f: $*) refused before any download, left as it was"
    else
        bad "other program's sam ($f: $*) (rc=$RC)" "$OUT"
    fi
    loopback SAM_RS_DIST_URL="$BASE/good" SAM_RS_INSTALL_DIR="$d" SAM_RS_INSTALL_FORCE=1
    if [ "$RC" -eq 0 ] && [ ! -L "$d/sam" ] && cmp -s "$REF_BIN" "$d/sam" &&
        grep -qF -e "warning: replacing $d/sam, $* that is not sam-rs (SAM_RS_INSTALL_FORCE=1)" "$OUT" &&
        [ "$(ls -A "$d")" = sam ] && tmp_clean; then
        ok "SAM_RS_INSTALL_FORCE=1 replaces the other sam ($f: $*) with a warning"
    else
        bad "SAM_RS_INSTALL_FORCE=1 over $f: $* (rc=$RC)" "$OUT"
    fi
done

# --- re-install / upgrade in place over sam-rs, without SAM_RS_INSTALL_FORCE ------------------
N=$((N + 1))
H="$WORK/home$N"
mkdir -p "$H/.local/bin"
cp "$REF_BIN" "$H/.local/bin/sam"
chmod 755 "$H/.local/bin/sam"
inode_before="$(stat -c %i "$H/.local/bin/sam")"
for round in 1 2; do
    T="$WORK/tmp$N-$round"
    OUT="$WORK/out$N-$round"
    mkdir -p "$T"
    RC=0
    env -i HOME="$H" TMPDIR="$T" PATH="$H/.local/bin:$SYS_PATH" SAM_RS_DIST_URL="$BASE/good" \
        SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 sh "$ROOT/install.sh" >"$OUT" 2>&1 || RC=$?
    inode_after="$(stat -c %i "$H/.local/bin/sam")"
    if [ "$RC" -eq 0 ] && cmp -s "$REF_BIN" "$H/.local/bin/sam" && [ "$inode_after" != "$inode_before" ] &&
        only_file_in_home "$H" .local/bin/sam && ! has "is not on PATH" && ! has "warning:" && tmp_clean; then
        ok "re-install $round over sam-rs replaces it by rename, no flag, no warning, no leftovers"
    else
        bad "re-install $round (rc=$RC)" "$OUT"
    fi
    inode_before="$inode_after"
done

# --- TERM between the copy and the rename: the staged .sam.new.* is removed too ------------
mkdir -p "$WORK/term-chmod" "$WORK/term-dir"
cat >"$WORK/term-chmod/chmod" <<'EOF'
#!/bin/sh
case "$2" in */.sam.new.*) kill -TERM "$PPID" ;; esac
exec /bin/chmod "$@"
EOF
/bin/chmod 755 "$WORK/term-chmod/chmod"
loopback SAM_RS_DIST_URL="$BASE/good" SAM_RS_INSTALL_DIR="$WORK/term-dir" PATH="$WORK/term-chmod:$SYS_PATH"
if [ "$RC" -ne 0 ] && [ -z "$(ls -A "$WORK/term-dir")" ] && tmp_clean; then
    ok "TERM while installing leaves nothing in the install dir (no .sam.new.*) and cleans TMPDIR"
else
    bad "TERM while installing (rc=$RC): $(find "$WORK/term-dir" -mindepth 1 | tr "\n" " ")" "$OUT"
fi

# --- a directory (or a symlink to one) at <install dir>/sam: refused, nothing moved into it ---
mkdir -p "$WORK/dir-at-sam/bin/sam/olddir" "$WORK/dir-at-sam/real/olddir" "$WORK/link-at-sam/bin"
ln -s "$WORK/dir-at-sam/real" "$WORK/link-at-sam/bin/sam"
for d in "$WORK/dir-at-sam/bin" "$WORK/link-at-sam/bin"; do
    loopback SAM_RS_DIST_URL="$BASE/good" SAM_RS_INSTALL_DIR="$d"
    if [ "$RC" -ne 0 ] && has "$d/sam is a directory; remove it, or install elsewhere with SAM_RS_INSTALL_DIR" &&
        [ "$(ls -A "$d/sam/")" = olddir ] && ! has "installed sam-rs" && tmp_clean; then
        ok "directory at $(basename "$(dirname "$d")")/bin/sam refused, nothing moved into it"
    else
        bad "directory at $d/sam (rc=$RC)" "$OUT"
    fi
done

# --- install.ps1 (PowerShell 7 on this host; Windows is faked with PROCESSOR_ARCHITECTURE) --
# --- another `sam` on PATH (e.g. Python AWS SAM CLI): warn, naming both paths ------------
mkdir -p "$WORK/other-sam" "$WORK/sam-dir"
printf '#!/bin/sh\necho python sam\n' >"$WORK/other-sam/sam"
chmod 755 "$WORK/other-sam/sam"
SD="$WORK/sam-dir"
# sam_case <name> <PATH> <pattern>: install into $SD with PATH, expect the warning, rc 0.
sam_case() {
    loopback SAM_RS_DIST_URL="$BASE/good" SAM_RS_INSTALL_DIR="$SD/" PATH="$2"
    if [ "$RC" -eq 0 ] && cmp -s "$REF_BIN" "$SD/sam" && grep -qF -e "$3" "$OUT" &&
        [ "$(grep -c 'warning:' "$OUT")" -eq 1 ]; then
        ok "other sam on PATH, $1: warning names both paths"
    else
        bad "other sam on PATH, $1 (rc=$RC)" "$OUT"
    fi
}
sam_case "before the install dir" "$WORK/other-sam:$SD:$SYS_PATH" \
    "warning: $WORK/other-sam/sam comes before $SD/sam on PATH, so 'sam' still runs $WORK/other-sam/sam"
sam_case "after the install dir" "$SD/:$SYS_PATH:$WORK/other-sam" \
    "warning: 'sam' now runs $SD/sam instead of $WORK/other-sam/sam (later on PATH)"
sam_case "install dir not on PATH" "$SYS_PATH:$WORK/other-sam" \
    "warning: 'sam' runs $WORK/other-sam/sam; $SD/sam replaces it only if $SD comes first on PATH"
if has "$SD is not on PATH"; then ok "install dir not on PATH: PATH hint too"; else bad "PATH hint with other sam" "$OUT"; fi
loopback SAM_RS_DIST_URL="$BASE/good" SAM_RS_INSTALL_DIR="$SD" PATH="$SD:$SYS_PATH"
if [ "$RC" -eq 0 ] && ! has "warning:" && ! has "is not on PATH"; then
    ok "no other sam on PATH: no warning"
else
    bad "no other sam: unexpected warning" "$OUT"
fi

# Windows binaries are not built here, so the zips hold a stand-in sam.exe; what is tested is
# install.ps1's download, checksum, unpack and install. Set PWSH to a pwsh binary or wrapper.
PWSH="${PWSH:-$(command -v pwsh || true)}"
if [ -n "$PWSH" ]; then
    # win site: the release plus install.ps1 (not a release asset until the Windows port) and a
    # zip per Windows target, packed like scripts/dist.sh does.
    site win
    for d in latest/download "download/sam-rs-v$VERSION"; do
        cp "$ROOT/install.ps1" "$www/win/$d/"
    done
    for t in x86_64-pc-windows-msvc aarch64-pc-windows-msvc; do
        mkdir -p "$WORK/winstage/sam-rs-$t"
        printf 'stand-in sam.exe for %s\n' "$t" >"$WORK/winstage/sam-rs-$t/sam.exe"
        printf '%s\n' "$VERSION" >"$WORK/winstage/sam-rs-$t/VERSION"
        python3 "$ROOT/scripts/dist-zip.py" "$WORK/winstage" "sam-rs-$t" "$WORK/sam-rs-$t.zip" 0
        for d in latest/download "download/sam-rs-v$VERSION"; do
            cp "$WORK/sam-rs-$t.zip" "$www/win/$d/"
            (cd "$www/win/$d" && sha256sum "sam-rs-$t.zip" >>SHA256SUMS)
        done
    done
    mkdir -p "$www/winbad/latest/download" "$www/winnosum/latest/download"
    cp "$www/win/latest/download/"* "$www/winbad/latest/download/"
    printf 'x' >>"$www/winbad/latest/download/sam-rs-x86_64-pc-windows-msvc.zip"
    cp "$www/win/latest/download/"* "$www/winnosum/latest/download/"
    grep -v ' sam-rs-x86_64-pc-windows-msvc.zip$' "$www/win/latest/download/SHA256SUMS" \
        >"$www/winnosum/latest/download/SHA256SUMS"

    # run_ps [VAR=value...]: `irm <install.ps1> | iex` in pwsh under env -i with a temp HOME,
    # TMPDIR and LOCALAPPDATA. Sets H, T, OUT, RC and DEST (the default install path).
    run_ps() {
        N=$((N + 1))
        H="$WORK/home$N"
        T="$WORK/tmp$N"
        OUT="$WORK/out$N"
        mkdir -p "$H" "$T"
        DEST="$H/AppData/Local/sam-rs/bin/sam.exe"
        RC=0
        env -i HOME="$H" TMPDIR="$T" PATH="$SYS_PATH" LOCALAPPDATA="$H/AppData/Local" "$@" \
            "$PWSH" -NoProfile -NonInteractive -Command \
            "irm '$BASE/win/latest/download/install.ps1' | iex" >"$OUT" 2>&1 || RC=$?
    }
    ps_refused() {
        if [ "$RC" -ne 0 ] && has "$2" && [ ! -e "$DEST" ] && tmp_clean; then
            ok "install.ps1: $1"
        else
            bad "install.ps1: $1 (rc=$RC)" "$OUT"
        fi
    }
    for p in "AMD64 x86_64-pc-windows-msvc" "ARM64 aarch64-pc-windows-msvc"; do
        # shellcheck disable=SC2086 # split "<arch> <target>" on purpose
        set -- $p
        run_ps PROCESSOR_ARCHITECTURE="$1" SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/win"
        if [ "$RC" -eq 0 ] && cmp -s "$WORK/winstage/sam-rs-$2/sam.exe" "$DEST" &&
            has "installing the latest sam-rs ($2)" && has "installed sam-rs $VERSION to $DEST" &&
            has "SetEnvironmentVariable('Path', '$H/AppData/Local/sam-rs/bin;'" && tmp_clean; then
            ok "install.ps1: irm | iex installs sam-rs-$2.zip for PROCESSOR_ARCHITECTURE=$1, PATH command printed"
        else
            bad "install.ps1: $1 install (rc=$RC)" "$OUT"
        fi
    done
    run_ps PROCESSOR_ARCHITECTURE=x86 PROCESSOR_ARCHITEW6432=ARM64 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/win"
    if [ "$RC" -eq 0 ] && cmp -s "$WORK/winstage/sam-rs-aarch64-pc-windows-msvc/sam.exe" "$DEST"; then
        ok "install.ps1: PROCESSOR_ARCHITEW6432 wins over PROCESSOR_ARCHITECTURE"
    else
        bad "install.ps1: PROCESSOR_ARCHITEW6432 (rc=$RC)" "$OUT"
    fi
    run_ps PROCESSOR_ARCHITECTURE=AMD64 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/win" \
        SAM_RS_VERSION="$VERSION" SAM_RS_INSTALL_DIR="$WORK/ps-custom" PATH="$WORK/ps-custom:$SYS_PATH"
    if [ "$RC" -eq 0 ] && cmp -s "$WORK/winstage/sam-rs-x86_64-pc-windows-msvc/sam.exe" "$WORK/ps-custom/sam.exe" &&
        has "from $BASE/win/download/sam-rs-v$VERSION" && ! has "is not on PATH" && [ ! -e "$DEST" ]; then
        ok "install.ps1: SAM_RS_VERSION and SAM_RS_INSTALL_DIR (on PATH: no hint)"
    else
        bad "install.ps1: pinned + install dir (rc=$RC)" "$OUT"
    fi
    printf 'old\n' >"$WORK/ps-custom/sam.exe"
    run_ps PROCESSOR_ARCHITECTURE=AMD64 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/win" \
        SAM_RS_INSTALL_DIR="$WORK/ps-custom"
    if [ "$RC" -eq 0 ] && cmp -s "$WORK/winstage/sam-rs-x86_64-pc-windows-msvc/sam.exe" "$WORK/ps-custom/sam.exe" &&
        [ "$(ls -A "$WORK/ps-custom")" = sam.exe ]; then
        ok "install.ps1: re-install replaces sam.exe, no leftovers"
    else
        bad "install.ps1: re-install (rc=$RC)" "$OUT"
        ls -A "$WORK/ps-custom"
    fi
    # Another `sam` on PATH: sam.cmd (as the Python AWS SAM CLI installs) found through PATHEXT.
    mkdir -p "$WORK/ps-other" "$WORK/ps-dir"
    printf '@echo python sam\r\n' >"$WORK/ps-other/sam.cmd"
    PD="$WORK/ps-dir"
    ps_sam_case() {
        run_ps PROCESSOR_ARCHITECTURE=AMD64 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/win" \
            SAM_RS_INSTALL_DIR="$PD" PATHEXT='.COM;.EXE;.BAT;.CMD' PATH="$2"
        if [ "$RC" -eq 0 ] && [ -f "$PD/sam.exe" ] && grep -qF -e "$3" "$OUT" &&
            [ "$(grep -c 'warning:' "$OUT")" -eq 1 ]; then
            ok "install.ps1: other sam on PATH, $1: warning names both paths"
        else
            bad "install.ps1: other sam on PATH, $1 (rc=$RC)" "$OUT"
        fi
    }
    ps_sam_case "before the install dir" "$WORK/ps-other:$PD:$SYS_PATH" \
        "warning: $WORK/ps-other/sam.cmd comes before $PD/sam.exe on PATH, so 'sam' still runs $WORK/ps-other/sam.cmd"
    ps_sam_case "after the install dir" "$PD:$SYS_PATH:$WORK/ps-other" \
        "warning: 'sam' now runs $PD/sam.exe instead of $WORK/ps-other/sam.cmd (later on PATH)"
    ps_sam_case "install dir not on PATH" "$SYS_PATH:$WORK/ps-other" \
        "warning: 'sam' runs $WORK/ps-other/sam.cmd; $PD/sam.exe replaces it only if $PD comes first on PATH"
    run_ps PROCESSOR_ARCHITECTURE=AMD64 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/win" \
        SAM_RS_INSTALL_DIR="$PD" PATH="$PD:$SYS_PATH"
    if [ "$RC" -eq 0 ] && ! has "warning:" && ! has "is not on PATH"; then
        ok "install.ps1: no other sam on PATH: no warning"
    else
        bad "install.ps1: no other sam: unexpected warning" "$OUT"
    fi
    run_ps PROCESSOR_ARCHITECTURE=AMD64 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/winbad"
    ps_refused "checksum mismatch refused" "checksum mismatch for sam-rs-x86_64-pc-windows-msvc.zip"
    run_ps PROCESSOR_ARCHITECTURE=AMD64 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/winnosum"
    ps_refused "missing SHA256SUMS entry refused" "SHA256SUMS has no entry for sam-rs-x86_64-pc-windows-msvc.zip"
    for url in "http://example.com/x" "http://127.0.0.1:80@example.com/x" "ftp://127.0.0.1:21/x"; do
        run_ps PROCESSOR_ARCHITECTURE=AMD64 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$url"
        ps_refused "non-HTTPS URL refused: $url" "refusing download URL '$url': only https:// is allowed"
    done
    run_ps PROCESSOR_ARCHITECTURE=AMD64 SAM_RS_DIST_URL="$BASE/win"
    ps_refused "loopback http refused without the opt-in" "only https:// is allowed"
    run_ps PROCESSOR_ARCHITECTURE=x86 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/win"
    ps_refused "unsupported architecture refused: x86" "unsupported architecture 'x86'"
    run_ps SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/win"
    ps_refused "no PROCESSOR_ARCHITECTURE: not Windows, points at install.sh" "this is not Windows; on Linux and macOS use: curl -sSfL"
    run_ps PROCESSOR_ARCHITECTURE=AMD64 SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/win" SAM_RS_VERSION='1;x'
    ps_refused "invalid SAM_RS_VERSION refused" "invalid SAM_RS_VERSION"

    # PSScriptAnalyzer, when the module is on PSModulePath: default rules plus the 5.1 / 7 syntax
    # and command compatibility rules.
    # pwsh writes caches under HOME: give it a temporary one.
    mkdir -p "$WORK/pshome"
    if HOME="$WORK/pshome" "$PWSH" -NoProfile -NonInteractive -Command 'if (Get-Module -ListAvailable PSScriptAnalyzer) { exit 0 } else { exit 1 }' >/dev/null 2>&1; then
        pssa="$(HOME="$WORK/pshome" "$PWSH" -NoProfile -NonInteractive -Command "
            \$p = @('win-8_x64_10.0.17763.0_5.1.17763.316_x64_4.0.30319.42000_framework', 'win-8_x64_10.0.17763.0_7.0.0_x64_3.1.2_core')
            \$s = @{ IncludeDefaultRules = \$true; Severity = @('Error', 'Warning', 'Information'); Rules = @{
                PSUseCompatibleSyntax = @{ Enable = \$true; TargetVersions = @('5.1', '7.0') }
                PSUseCompatibleCommands = @{ Enable = \$true; TargetProfiles = \$p }
                PSUseCompatibleTypes = @{ Enable = \$true; TargetProfiles = \$p } } }
            Invoke-ScriptAnalyzer -Path '$ROOT/install.ps1' -Settings \$s | ForEach-Object { \"\$(\$_.RuleName) line \$(\$_.Line): \$(\$_.Message)\" }" 2>&1)" || true
        if [ -z "$pssa" ]; then
            ok "install.ps1: PSScriptAnalyzer (default, 5.1/7 compatibility rules) reports nothing"
        else
            bad "install.ps1: PSScriptAnalyzer"
            printf '%s\n' "$pssa" | sed 's/^/     | /'
        fi
    else
        printf 'skip PSScriptAnalyzer (module not on PSModulePath)\n'
    fi
else
    printf 'skip install.ps1 tests (no pwsh; set PWSH)\n'
fi

# --- teardown ---------------------------------------------------------------------------
stop_server
if ss -ltnp | grep -q ":$PORT "; then
    bad "something still listens on port $PORT"
    ss -ltnp | grep ":$PORT "
else
    ok "http server stopped: ss -ltnp shows nothing on port $PORT"
fi
snapshot_real_home >"$WORK/home.after"
if cmp -s "$WORK/home.before" "$WORK/home.after"; then
    ok "real HOME untouched (~/.local/bin and shell rc files unchanged)"
else
    bad "real HOME changed"
    diff "$WORK/home.before" "$WORK/home.after" || true
fi

printf '\ninstaller-test: %d passed, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
