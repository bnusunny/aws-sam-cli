#!/bin/sh
# sam-rs installer: downloads a prebuilt `sam` binary from a sam-rs release, checks its
# SHA-256 and installs it to ${SAM_RS_INSTALL_DIR:-$HOME/.local/bin}. No sudo, no shell rc
# edits, no telemetry, no network calls other than the three downloads below.
#
#   curl -sSfL https://github.com/bnusunny/aws-sam-cli/releases/latest/download/install.sh | sh
#
# Linux and macOS (x86_64, aarch64/arm64). Windows is not supported yet.
#
# Environment:
#   SAM_RS_VERSION       version to install, e.g. 0.1.1 (default: the latest release)
#   SAM_RS_INSTALL_DIR   install directory (default: $HOME/.local/bin)
#   SAM_RS_DIST_URL      base URL laid out like GitHub Releases (default: SAM_RS_DIST_URL_DEFAULT)
#   SAM_RS_INSTALL_FORCE=1
#                        replace a `sam` in the install dir that is not sam-rs (by default
#                        install.sh refuses, e.g. for the Python AWS SAM CLI's `sam`)
#   SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP=1
#                        testing only: also accept a plain http://127.0.0.1:<port> base URL
#
# Asset URLs (the GitHub Releases layout; `make dist` mirrors it under dist/):
#   latest:  <base>/latest/download/<asset>
#   pinned:  <base>/download/sam-rs-v<version>/<asset>
# Assets: SHA256SUMS and sam-rs-<target>.tar.gz (holding sam-rs-<target>/sam).
#
# Everything below runs from `main` on the last line, so a truncated download runs nothing.

SAM_RS_DIST_URL_DEFAULT='https://github.com/bnusunny/aws-sam-cli/releases'
# Bytes every sam-rs `sam` binary carries (crates/sam-cli/src/main.rs); see check_replace.
SAM_RS_MARKER='sam-rs:install-marker:1'

say() {
    printf 'sam-rs-install: %s\n' "$1"
}

err() {
    printf 'sam-rs-install: error: %s\n' "$1" >&2
}

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        err "required command not found: $1"
        return 1
    fi
}

# Maps `uname -s` / `uname -m` to a release target name.
detect_target() {
    _os="$(uname -s)" || return 1
    _arch="$(uname -m)" || return 1
    case "$_arch" in
        x86_64 | amd64) _cpu=x86_64 ;;
        aarch64 | arm64) _cpu=aarch64 ;;
        *) _cpu="" ;;
    esac
    case "$_os" in
        Linux) _sys=unknown-linux-musl ;;
        Darwin)
            _sys=apple-darwin
            # An x86_64 shell under Rosetta 2 on Apple silicon: take the native arm64 build.
            if [ "$_cpu" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null)" = 1 ]; then
                _cpu=aarch64
            fi
            ;;
        MINGW* | MSYS* | CYGWIN* | Windows_NT)
            err "this is Windows ($_os); sam-rs does not support Windows yet (Linux and macOS only)"
            return 1
            ;;
        *) _sys="" ;;
    esac
    if [ -z "$_cpu" ] || [ -z "$_sys" ]; then
        err "unsupported platform: OS '$_os', architecture '$_arch' (sam-rs builds exist for Linux and macOS on x86_64 and aarch64/arm64)"
        return 1
    fi
    TARGET="$_cpu-$_sys"
}

# Sets LOOPBACK=1 for an allowed http://127.0.0.1:<port> URL, 0 for https://; refuses the rest.
check_url() {
    case "$1" in
        https://?*)
            LOOPBACK=0
            return 0
            ;;
        http://127.0.0.1:*)
            if [ "${SAM_RS_INSTALL_ALLOW_LOOPBACK_HTTP:-}" = 1 ]; then
                _rest="${1#http://127.0.0.1:}"
                _port="${_rest%%/*}"
                case "$_port" in
                    '' | *[!0-9]*) ;;
                    *)
                        LOOPBACK=1
                        return 0
                        ;;
                esac
            fi
            ;;
    esac
    err "refusing download URL '$1': only https:// is allowed"
    return 1
}

# fetch <url> <output file>. HTTPS only (TLS 1.2+), redirects included; the one exception is
# the opted-in loopback test URL, which follows no redirects. curl's -q (first argument) and
# wget's --no-config skip ~/.curlrc, $CURL_HOME, ~/.wgetrc, /etc/wgetrc and $WGETRC, so no user
# or system configuration can loosen these flags. Proxies from the environment still apply;
# an https:// fetch goes through them as a TLS tunnel to the release host.
fetch() {
    if [ "$LOOPBACK" = 1 ]; then
        if command -v curl >/dev/null 2>&1; then
            curl -q --proto '=http' -fsS -o "$2" "$1"
        elif command -v wget >/dev/null 2>&1; then
            wget --no-config -q --max-redirect=0 -O "$2" "$1"
        else
            err "need curl or wget to download"
            return 1
        fi
    elif command -v curl >/dev/null 2>&1; then
        curl -q --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget_fetch "$1" "$2"
    else
        err "need curl or wget to download"
        return 1
    fi
}

# wget_fetch <url> <output file>. wget has no --proto-redir (it follows a redirect to http://
# or ftp:// even with --https-only), so wget follows no redirect here (--max-redirect=0): this
# function follows each one itself, and checks that every URL is https:// before wget requests
# it. That check does not depend on what wget logs. The log (-S, server headers) is read only
# to find the next Location; when it cannot be read, the download fails.
wget_fetch() {
    if ! wget --version 2>/dev/null | grep -q '^GNU Wget 1\.'; then
        err "this wget is not GNU Wget 1.x (BusyBox's, for one, lacks the options needed to keep every download on https://); install curl, e.g. 'apk add curl'"
        return 1
    fi
    _url="$1"
    _hops=0
    while :; do
        case "$_url" in
            https://?*) ;;
            *)
                err "download of $1 was redirected to '$_url': only https:// is allowed; refusing it"
                return 1
                ;;
        esac
        if wget --no-config --no-hsts --https-only --secure-protocol=TLSv1_2 --max-redirect=0 \
            -S -o "$TMP_DIR/wget.log" -O "$2" "$_url"; then
            return 0
        fi
        # The last response's status and Location header, from the -S lines ("  HTTP/1.1 302",
        # "  Location: <url>").
        _loc="$(awk '/^  HTTP\// { st = $2; loc = "" } /^  / && tolower($1) == "location:" { loc = $2 } END { if (st ~ /^3[0-9][0-9]$/) print loc }' "$TMP_DIR/wget.log")"
        if [ -z "$_loc" ]; then
            err "download failed: $_url"
            return 1
        fi
        _hops=$((_hops + 1))
        if [ "$_hops" -gt 10 ]; then
            err "download of $1: more than 10 redirects; refusing it"
            return 1
        fi
        case "$_loc" in
            //*) _url="https:$_loc" ;;
            /*)
                _host="${_url#https://}"
                _url="https://${_host%%/*}$_loc"
                ;;
            *) _url="$_loc" ;;
        esac
    done
}

# From stdin: with a file name holding a backslash or newline, sha256sum escapes the name and
# puts a backslash before the hash.
sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum <"$1" | awk '{ print $1 }'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 <"$1" | awk '{ print $1 }'
    else
        err "need sha256sum or shasum to verify the download"
        return 1
    fi
}

valid_version() {
    case "$1" in
        [0-9]*)
            case "$1" in
                *[!0-9A-Za-z.+_-]*) return 1 ;;
                *) return 0 ;;
            esac
            ;;
    esac
    return 1
}

# check_replace <path>: succeeds when nothing is at <path> or it is a sam-rs binary (a regular
# file holding SAM_RS_MARKER, which every sam-rs `sam` carries). Anything else, such as the
# Python AWS SAM CLI's `sam` script from pip or pipx (both use ~/.local/bin) or a symlink, is
# replaced only with SAM_RS_INSTALL_FORCE=1. The file is read, never run.
check_replace() {
    if [ ! -e "$1" ] && [ ! -L "$1" ]; then
        return 0
    fi
    if [ -f "$1" ] && [ ! -L "$1" ] && [ "$(head -c 2 "$1" 2>/dev/null)" != '#!' ] &&
        LC_ALL=C grep -a -q -F -e "$SAM_RS_MARKER" "$1" 2>/dev/null; then
        return 0
    fi
    if [ -L "$1" ]; then
        _what="a symlink"
    elif [ -f "$1" ] && [ "$(head -c 2 "$1" 2>/dev/null)" = '#!' ]; then
        _what="a script ($(head -n 1 "$1" | tr -cd '[:print:]' | cut -c 1-80))"
    else
        _what="a file without the sam-rs marker"
    fi
    if [ "${SAM_RS_INSTALL_FORCE:-}" = 1 ]; then
        say "warning: replacing $1, $_what that is not sam-rs (SAM_RS_INSTALL_FORCE=1)"
        return 0
    fi
    err "$1 is $_what, not sam-rs (perhaps the AWS SAM CLI from pip or pipx); refusing to replace it. Install elsewhere with SAM_RS_INSTALL_DIR=<dir>, or replace it with SAM_RS_INSTALL_FORCE=1"
    return 1
}

cleanup() {
    if [ -n "${TMP_DIR:-}" ]; then
        rm -rf "$TMP_DIR"
    fi
    if [ -n "${NEW_FILE:-}" ]; then
        rm -f "$NEW_FILE"
    fi
}

main() {
    for _c in uname mktemp tar gzip awk grep tr head cut mkdir cp chmod mv rm; do
        need_cmd "$_c" || return 1
    done

    _base="${SAM_RS_DIST_URL:-$SAM_RS_DIST_URL_DEFAULT}"
    while :; do
        case "$_base" in
            */) _base="${_base%/}" ;;
            *) break ;;
        esac
    done
    check_url "$_base" || return 1
    detect_target || return 1

    if [ -n "${SAM_RS_VERSION:-}" ]; then
        valid_version "$SAM_RS_VERSION" || {
            err "invalid SAM_RS_VERSION '$SAM_RS_VERSION'"
            return 1
        }
        _release="$_base/download/sam-rs-v$SAM_RS_VERSION"
        _what="sam-rs $SAM_RS_VERSION"
    else
        _release="$_base/latest/download"
        _what="the latest sam-rs"
    fi

    _dir="${SAM_RS_INSTALL_DIR:-${HOME:?HOME is not set; set SAM_RS_INSTALL_DIR}/.local/bin}"
    # mv onto a directory (or a symlink to one) would move the binary into it.
    if [ -d "$_dir/sam" ]; then
        err "$_dir/sam is a directory; remove it, or install elsewhere with SAM_RS_INSTALL_DIR=<dir>"
        return 1
    fi
    check_replace "$_dir/sam" || return 1

    NEW_FILE=""
    TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/sam-rs-install.XXXXXX")" || {
        err "could not create a temporary directory"
        return 1
    }
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM

    _name="sam-rs-$TARGET"
    _tarball="$_name.tar.gz"
    say "installing $_what ($TARGET) from $_release"
    fetch "$_release/SHA256SUMS" "$TMP_DIR/SHA256SUMS" || {
        err "could not download $_release/SHA256SUMS"
        return 1
    }
    fetch "$_release/$_tarball" "$TMP_DIR/$_tarball" || {
        err "could not download $_release/$_tarball (is there a build for $TARGET?)"
        return 1
    }

    _expected="$(awk -v f="$_tarball" '$2 == f || $2 == "*" f { print $1; exit }' "$TMP_DIR/SHA256SUMS" | tr 'A-F' 'a-f')"
    case "$_expected" in
        '')
            err "SHA256SUMS has no entry for $_tarball; refusing to install"
            return 1
            ;;
        *[!0-9a-f]*)
            err "SHA256SUMS entry for $_tarball is not a SHA-256; refusing to install"
            return 1
            ;;
    esac
    if [ "${#_expected}" -ne 64 ]; then
        err "SHA256SUMS entry for $_tarball is not a SHA-256; refusing to install"
        return 1
    fi
    _actual="$(sha256_of "$TMP_DIR/$_tarball")" || return 1
    if [ "$_actual" != "$_expected" ]; then
        err "checksum mismatch for $_tarball (expected $_expected, got $_actual); refusing to install"
        return 1
    fi

    mkdir "$TMP_DIR/x" || return 1
    tar -xzf "$TMP_DIR/$_tarball" -C "$TMP_DIR/x" || {
        err "could not unpack $_tarball"
        return 1
    }
    _bin="$TMP_DIR/x/$_name/sam"
    if [ ! -f "$_bin" ] || [ -L "$_bin" ]; then
        err "$_tarball does not contain $_name/sam"
        return 1
    fi
    _version=""
    if [ -f "$TMP_DIR/x/$_name/VERSION" ]; then
        _version="$(tr -d ' \t\r\n' <"$TMP_DIR/x/$_name/VERSION")"
    fi
    if [ -n "${SAM_RS_VERSION:-}" ] && [ "$_version" != "$SAM_RS_VERSION" ]; then
        err "$_tarball is version '$_version', not $SAM_RS_VERSION; refusing to install"
        return 1
    fi

    mkdir -p "$_dir" || {
        err "could not create $_dir"
        return 1
    }
    # Copy next to the target, then rename over it: an upgrade replaces the old binary in one
    # step, even while it is running.
    # mktemp: a fresh name nobody can have planted; cleanup removes it if a signal comes first.
    NEW_FILE="$(mktemp "$_dir/.sam.new.XXXXXX")" || {
        err "could not create a file in $_dir"
        return 1
    }
    _new="$NEW_FILE"
    if ! { cp "$_bin" "$_new" && chmod 755 "$_new" && mv -f "$_new" "$_dir/sam"; }; then
        rm -f "$_new"
        err "could not install $_dir/sam"
        return 1
    fi
    NEW_FILE=""
    say "installed sam-rs ${_version:-(unknown version)} to $_dir/sam"

    path_report "$_dir"
}

# Warns about any other `sam` on PATH (such as the Python AWS SAM CLI), naming both paths and
# which one `sam` runs; prints the PATH hint when the install dir is not on PATH.
path_report() {
    _d="$1"
    while :; do
        case "$_d" in
            ?*/) _d="${_d%/}" ;;
            *) break ;;
        esac
    done
    _on_path=0
    _before=""
    _after=""
    _rest="${PATH:-}:"
    while [ -n "$_rest" ]; do
        _entry="${_rest%%:*}"
        _rest="${_rest#*:}"
        _entry="${_entry:-.}"
        while :; do
            case "$_entry" in
                ?*/) _entry="${_entry%/}" ;;
                *) break ;;
            esac
        done
        if [ "$_entry" = "$_d" ]; then
            _on_path=1
        elif [ -f "$_entry/sam" ] && [ -x "$_entry/sam" ]; then
            if [ "$_on_path" = 0 ] && [ -z "$_before" ]; then
                _before="$_entry/sam"
            elif [ "$_on_path" = 1 ] && [ -z "$_after" ]; then
                _after="$_entry/sam"
            fi
        fi
    done
    if [ "$_on_path" = 1 ]; then
        if [ -n "$_before" ]; then
            say "warning: $_before comes before $_d/sam on PATH, so 'sam' still runs $_before"
        elif [ -n "$_after" ]; then
            say "warning: 'sam' now runs $_d/sam instead of $_after (later on PATH)"
        fi
    else
        if [ -n "$_before" ]; then
            say "warning: 'sam' runs $_before; $_d/sam replaces it only if $_d comes first on PATH"
        fi
        say "$_d is not on PATH; add it, e.g. in your shell profile:"
        say "    export PATH=\"$_d:\$PATH\""
    fi
}

main "$@" || exit 1
