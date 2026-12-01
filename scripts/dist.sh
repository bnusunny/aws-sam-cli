#!/bin/sh
# Packs sam-rs release assets into $DIST_DIR/<version>/ (default dist/, git-ignored).
#
#   scripts/dist.sh clean              remove this version's assets
#   scripts/dist.sh pack <target>      <target dir>/<target>/release/sam -> sam-rs-<target>.tar.gz
#   scripts/dist.sh finish             copy install.sh, write SHA256SUMS and the layout links
#
# Each tarball holds sam-rs-<target>/{sam, VERSION, LICENSE, NOTICE, THIRD-PARTY-LICENSES,
# aws-lambda-rie/, toolchain/}. Asset names carry no version (GitHub's releases/latest/download
# URLs need fixed names); the release tag is sam-rs-v<version>. `finish` also links
# $DIST_DIR/latest/download and $DIST_DIR/download/sam-rs-v<version> to <version>/, so serving
# $DIST_DIR gives the GitHub Releases URL layout install.sh expects.
# Tarballs are reproducible for a given binary: GNU tar with sorted names, fixed owner and
# SOURCE_DATE_EPOCH (default: the HEAD commit time) as mtime, and gzip -n.
# MUSL_FEATURES (default mimalloc) must match the features the musl binaries were built with;
# it selects the crate set the licence list is generated for.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
DIST_DIR="${DIST_DIR:-dist}"
TARGET_DIR="${CARGO_TARGET_DIR:-target}"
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
    bin="$TARGET_DIR/$target/release/sam"
    [ -f "$bin" ] || die "$bin not found; build it first"
    tar_cmd="$(gnu_tar)"
    stage="$OUT/.stage"
    name="sam-rs-$target"
    rm -rf "${stage:?}/$name"
    mkdir -p "$stage/$name/aws-lambda-rie" "$stage/$name/toolchain"
    d="$stage/$name"

    cp "$bin" "$d/sam"
    printf '%s\n' "$VERSION" >"$d/VERSION"
    cp LICENSE NOTICE "$d/"
    cp third_party/aws-lambda-rie/LICENSE third_party/aws-lambda-rie/THIRD-PARTY-LICENSES \
        third_party/aws-lambda-rie/README.md "$d/aws-lambda-rie/"

    features=""
    case "$target" in
        *-musl) features="${MUSL_FEATURES-mimalloc}" ;;
    esac
    python3 scripts/third-party-licenses.py --target "$target" \
        ${features:+--features "sam-cli/$features"} --out "$d/THIRD-PARTY-LICENSES"

    # The toolchain parts linked into the binary, with the licence texts the toolchains ship.
    sysroot="$(rustc --print sysroot)"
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
    chmod 755 "$d/sam"
    epoch="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}"
    "$tar_cmd" --sort=name --mtime="@$epoch" --owner=0 --group=0 --numeric-owner \
        -C "$stage" -cf - "$name" | gzip -n -9 >"$OUT/$name.tar.gz"
    rm -rf "${stage:?}/$name"
    rmdir "$stage" 2>/dev/null || true
    printf 'dist: %s\n' "$OUT/$name.tar.gz"
}

finish() {
    [ -d "$OUT" ] || die "$OUT not found; pack a target first"
    cp install.sh "$OUT/install.sh"
    chmod 644 "$OUT/install.sh"
    (
        cd "$OUT"
        set -- sam-rs-*.tar.gz
        [ -f "$1" ] || die "no tarballs in $OUT"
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
        rm -f "$OUT"/sam-rs-*.tar.gz "$OUT/SHA256SUMS" "$OUT/install.sh"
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
