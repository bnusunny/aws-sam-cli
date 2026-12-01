#!/bin/sh
# End-to-end tests of install.sh against the `make dist` output, served on loopback only.
#
#   tests/installer/run.sh [dist dir]      (default: dist; `make installer-test` builds it first)
#
# A `python3 -m http.server --bind 127.0.0.1` serves copies of the dist tree (good, tampered
# and incomplete releases). Every installer run gets `env -i` with a temporary HOME and
# TMPDIR; the only network the installer reaches is that loopback server (or fake curl/wget
# scripts that record their arguments and fetch nothing). After the good install the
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
mkdir -p "$WORK/fake-curl" "$WORK/fake-wget-redirect"
cat >"$WORK/fake-curl/curl" <<EOF
#!/bin/sh
printf 'curl %s\n' "\$*" >>"$WORK/calls.log"
exit 22
EOF
cat >"$WORK/fake-wget-redirect/wget" <<EOF
#!/bin/sh
printf 'wget %s\n' "\$*" >>"$WORK/calls.log"
log=""; out=""
while [ \$# -gt 0 ]; do
    case "\$1" in
        -o) log="\$2"; shift ;;
        -O) out="\$2"; shift ;;
    esac
    shift
done
printf '%s\n' '--2026-01-01 00:00:00--  https://github.com/x' 'Location: http://example.com/x [following]' '--2026-01-01 00:00:01--  http://example.com/x' >"\$log"
printf 'data\n' >"\$out"
exit 0
EOF
chmod 755 "$WORK/fake-curl/curl" "$WORK/fake-wget-redirect/wget"

# fake_uname <dir> <os> <arch>
fake_uname() {
    mkdir -p "$1"
    printf '#!/bin/sh\ncase "$1" in -s) echo %s ;; -m) echo %s ;; *) echo %s ;; esac\n' \
        "$2" "$3" "$2" >"$1/uname"
    chmod 755 "$1/uname"
}

# A PATH without curl (and optionally with a fake wget), for the wget paths.
farm() {
    mkdir -p "$1"
    for c in sh uname mktemp tar gzip awk grep tr mkdir cp chmod mv rm sha256sum cat sed; do
        ln -s "$(command -v "$c")" "$1/$c"
    done
}
farm "$WORK/nocurl"
ln -s "$(command -v wget)" "$WORK/nocurl/wget"
farm "$WORK/nocurl-fakewget"
ln -s "$WORK/fake-wget-redirect/wget" "$WORK/nocurl-fakewget/wget"

# --- server -----------------------------------------------------------------------------
PORT="$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')"
python3 -m http.server "$PORT" --bind 127.0.0.1 --directory "$www" >"$WORK/server.log" 2>&1 &
SERVER_PID=$!
i=0
until curl -fsS -o /dev/null "http://127.0.0.1:$PORT/good/latest/download/SHA256SUMS" 2>/dev/null; do
    i=$((i + 1))
    [ "$i" -lt 50 ] || { echo "installer-test: http server did not start" >&2; cat "$WORK/server.log" >&2; exit 1; }
    sleep 0.2
done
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
    grep -qx "curl --proto =https --proto-redir =https --tlsv1.2 -fsSL -o $T/sam-rs-install\.[A-Za-z0-9]*/SHA256SUMS $gh/latest/download/SHA256SUMS" "$WORK/calls.log"; then
    ok "default: $gh/latest/download/SHA256SUMS over HTTPS-only curl, redirects HTTPS-only"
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
expect_refused "wget redirect to plain http:// refused" "was redirected to plain http://; refusing it"
if grep -q -e "^wget --https-only --secure-protocol=TLSv1_2 -o .* $gh/latest/download/SHA256SUMS\$" "$WORK/calls.log"; then
    ok "wget runs with --https-only --secure-protocol=TLSv1_2"
else
    bad "wget arguments" "$WORK/calls.log"
fi

# --- platforms (fake uname) -------------------------------------------------------------
for p in "FreeBSD x86_64" "Linux riscv64" "Darwin ppc" "MINGW64_NT-10.0 x86_64"; do
    # shellcheck disable=SC2086 # split "<os> <arch> [target]" on purpose
    set -- $p
    fake_uname "$WORK/uname-$1-$2" "$1" "$2"
    run_installer "$WORK/uname-$1-$2:$WORK/fake-curl:$SYS_PATH" SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 SAM_RS_DIST_URL="$BASE/good"
    expect_refused "unsupported platform refused: $1 $2" "unsupported platform: OS '$1', architecture '$2'"
done
for p in "Linux x86_64 x86_64-unknown-linux-musl" "Linux amd64 x86_64-unknown-linux-musl" \
    "Linux aarch64 aarch64-unknown-linux-musl" "Linux arm64 aarch64-unknown-linux-musl" \
    "Darwin x86_64 x86_64-apple-darwin" "Darwin arm64 aarch64-apple-darwin"; do
    # shellcheck disable=SC2086 # split "<os> <arch> [target]" on purpose
    set -- $p
    fake_uname "$WORK/uname-$1-$2" "$1" "$2"
    run_installer "$WORK/uname-$1-$2:$WORK/fake-curl:$SYS_PATH"
    if has "installing the latest sam-rs ($3)"; then ok "target mapping: $1 $2 -> $3"; else bad "target mapping $1 $2" "$OUT"; fi
done

# --- re-install / upgrade in place ------------------------------------------------------
N=$((N + 1))
H="$WORK/home$N"
mkdir -p "$H/.local/bin"
printf '#!/bin/sh\necho old\n' >"$H/.local/bin/sam"
chmod 755 "$H/.local/bin/sam"
inode_before="$(ls -i "$H/.local/bin/sam" | awk '{ print $1 }')"
for round in 1 2; do
    T="$WORK/tmp$N-$round"
    OUT="$WORK/out$N-$round"
    mkdir -p "$T"
    RC=0
    env -i HOME="$H" TMPDIR="$T" PATH="$H/.local/bin:$SYS_PATH" SAM_RS_DIST_URL="$BASE/good" \
        SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1 sh "$ROOT/install.sh" >"$OUT" 2>&1 || RC=$?
    inode_after="$(ls -i "$H/.local/bin/sam" | awk '{ print $1 }')"
    if [ "$RC" -eq 0 ] && cmp -s "$REF_BIN" "$H/.local/bin/sam" && [ "$inode_after" != "$inode_before" ] &&
        only_file_in_home "$H" .local/bin/sam && ! has "is not on PATH" && tmp_clean; then
        ok "re-install $round replaces the existing binary by rename, no leftovers, no PATH hint"
    else
        bad "re-install $round (rc=$RC)" "$OUT"
    fi
    inode_before="$inode_after"
done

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
