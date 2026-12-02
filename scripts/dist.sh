#!/bin/sh
# Packs sam-rs release assets into $DIST_DIR/<version>/ (default dist/, git-ignored).
#
#   scripts/dist.sh clean              remove this version's assets
#   scripts/dist.sh pack <target>      <target dir>/<target>/release/sam[.exe] ->
#                                      sam-rs-<target>.tar.gz (Linux, macOS) or .zip (Windows)
#   scripts/dist.sh finish             copy install.sh, write SHA256SUMS over every archive in
#                                      <version>/ and install.sh, and the layout links
#
# shortcut: install.ps1 is not a release asset until the Windows port lands (its zips would
# 404); `pack` still writes .zip archives for *-windows-* targets for that port.
#
# Each archive holds sam-rs-<target>/{sam (sam.exe on Windows), VERSION, LICENSE, NOTICE,
# THIRD-PARTY-LICENSES, aws-lambda-rie/{LICENSE,NOTICE,...}, toolchain/}. Asset names carry no version (GitHub's
# releases/latest/download URLs need fixed names); the release tag is sam-rs-v<version>.
# `finish` also links $DIST_DIR/latest/download and $DIST_DIR/download/sam-rs-v<version> to
# <version>/, so serving $DIST_DIR gives the GitHub Releases URL layout the installers expect.
# Archives are reproducible for a given binary: sorted names, fixed owner and modes, and
# SOURCE_DATE_EPOCH (default: the HEAD commit time) as mtime (GNU tar + gzip -n, or
# scripts/dist-zip.py for the Windows zips).
# MUSL_FEATURES (default mimalloc) must match the features the musl binaries were built with;
# it selects the crate set the licence list is generated for. PYTHON defaults to python3.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
DIST_DIR="${DIST_DIR:-dist}"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
PYTHON="${PYTHON:-python3}"
VERSION="$(cargo pkgid --offline -p sam-cli)"
VERSION="${VERSION##*[#@]}"
OUT="$DIST_DIR/$VERSION"

die() {
    printf 'dist: %s\n' "$1" >&2
    exit 1
}

gap() {
    printf 'dist: licence gap: %s\n' "$1" >&2
}

gnu_tar() {
    for t in gtar tar; do
        if command -v "$t" >/dev/null 2>&1 && "$t" --version 2>/dev/null | grep -q 'GNU tar'; then
            echo "$t"
            return 0
        fi
    done
    die "GNU tar not found (needed for reproducible tarballs; on macOS: brew install gnu-tar)"
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}

pack() {
    target="$1"
    case "$target" in
        *-windows-*) exe=sam.exe ;;
        *) exe=sam ;;
    esac
    bin="$TARGET_DIR/$target/release/$exe"
    [ -f "$bin" ] || die "$bin not found; build it first"
    # install.sh upgrades a `sam` only when it finds this marker (crates/sam-cli/src/main.rs).
    LC_ALL=C grep -a -q -F -e 'sam-rs:install-marker:1' "$bin" ||
        die "$bin lacks the sam-rs install marker; install.sh could not upgrade it later"
    stage="$OUT/.stage"
    name="sam-rs-$target"
    rm -rf "${stage:?}/$name"
    mkdir -p "$stage/$name/aws-lambda-rie" "$stage/$name/toolchain"
    d="$stage/$name"

    cp "$bin" "$d/$exe"
    printf '%s\n' "$VERSION" >"$d/VERSION"
    cp LICENSE NOTICE "$d/"
    cp third_party/aws-lambda-rie/LICENSE third_party/aws-lambda-rie/NOTICE \
        third_party/aws-lambda-rie/THIRD-PARTY-LICENSES third_party/aws-lambda-rie/README.md \
        "$d/aws-lambda-rie/"

    features=""
    case "$target" in
        *-musl) features="${MUSL_FEATURES-mimalloc}" ;;
    esac
    # The licence script runs `cargo metadata --offline`, which needs every package in
    # Cargo.lock (all targets, all workspace members) in the local cache; a build downloads only
    # what it compiles. Fetch the rest first; with a warm cache this makes no request.
    cargo fetch --locked
    # Fails on any licence gap (a crate or Go module without its text), so nothing ships one.
    "$PYTHON" scripts/third-party-licenses.py --target "$target" \
        ${features:+--features "sam-cli/$features"} \
        --rie third_party/aws-lambda-rie/THIRD-PARTY-LICENSES --out "$d/THIRD-PARTY-LICENSES"

    # The toolchain parts linked into the binary, with the licence texts the toolchains ship.
    sysroot="$(rustc --print sysroot)"
    if command -v cygpath >/dev/null 2>&1; then
        sysroot="$(cygpath -u "$sysroot")"
    fi
    if [ -f "$sysroot/share/doc/rust/COPYRIGHT-library.html" ]; then
        cp "$sysroot/share/doc/rust/COPYRIGHT-library.html" "$d/toolchain/rust-std-COPYRIGHT-library.html"
    else
        gap "Rust standard library notices ($sysroot/share/doc/rust/COPYRIGHT-library.html missing)"
    fi
    case "$target" in
        *-musl)
            # cargo-zigbuild links with zig: musl libc and zig's compiler_rt come from zig's lib
            # dir, libunwind (LLVM) from Rust's self-contained musl objects.
            zig_lib="$(zig env | sed -n 's/^ *"lib_dir": *"\(.*\)",*$/\1/p')"
            [ -n "$zig_lib" ] || die "could not find zig's lib_dir"
            cp "$zig_lib/libc/musl/COPYRIGHT" "$d/toolchain/musl-COPYRIGHT"
            cp "$zig_lib/libunwind/LICENSE.TXT" "$d/toolchain/llvm-libunwind-LICENSE.TXT"
            cp "$zig_lib/../LICENSE" "$d/toolchain/zig-LICENSE"
            ;;
    esac

    find "$d" -type d -exec chmod 755 {} +
    find "$d" -type f -exec chmod 644 {} +
    chmod 755 "$d/$exe"
    epoch="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}"
    case "$target" in
        *-windows-*)
            asset="$OUT/$name.zip"
            "$PYTHON" scripts/dist-zip.py "$stage" "$name" "$asset" "$epoch"
            ;;
        *)
            asset="$OUT/$name.tar.gz"
            tar_cmd="$(gnu_tar)"
            "$tar_cmd" --sort=name --mtime="@$epoch" --owner=0 --group=0 --numeric-owner \
                -C "$stage" -cf - "$name" | gzip -n -9 >"$asset"
            ;;
    esac
    rm -rf "${stage:?}/$name"
    rmdir "$stage" 2>/dev/null || true
    printf 'dist: %s\n' "$asset"
}

finish() {
    [ -d "$OUT" ] || die "$OUT not found; pack a target first"
    cp install.sh "$OUT/"
    chmod 644 "$OUT/install.sh"
    (
        cd "$OUT"
        set --
        for f in sam-rs-*.tar.gz sam-rs-*.zip; do
            if [ -f "$f" ]; then set -- "$@" "$f"; fi
        done
        [ $# -gt 0 ] || die "no archives in $OUT"
        sha256 "$@" install.sh >SHA256SUMS
    )
    mkdir -p "$DIST_DIR/latest" "$DIST_DIR/download"
    ln -sfn "../$VERSION" "$DIST_DIR/latest/download"
    ln -sfn "../$VERSION" "$DIST_DIR/download/sam-rs-v$VERSION"
    printf 'dist: %s (tag sam-rs-v%s)\n' "$OUT" "$VERSION"
    cat "$OUT/SHA256SUMS"
}

case "${1:-}" in
    clean)
        rm -f "$OUT"/sam-rs-*.tar.gz "$OUT"/sam-rs-*.zip "$OUT/SHA256SUMS" "$OUT/install.sh" \
            "$OUT/install.ps1"
        rm -rf "${OUT:?}/.stage"
        ;;
    pack)
        [ -n "${2:-}" ] || die "usage: $0 pack <target>"
        mkdir -p "$OUT"
        pack "$2"
        ;;
    finish) finish ;;
    version) printf '%s\n' "$VERSION" ;;
    *) die "usage: $0 clean | pack <target> | finish | version" ;;
esac
