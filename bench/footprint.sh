#!/usr/bin/env bash
# r19 section D: install footprint. sam-rs: the static musl binary and its release archive
# (scripts/dist.sh pack). Python sam: `pip install aws-sam-cli==1.174.1` into a fresh venv
# (target/r19-venv; needs PyPI, so this runs outside the netns; nothing here runs sam).
#
# Usage: bench/footprint.sh <data dir>      (after make release-musl)
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/.." && pwd)"
DATA="${1:?usage: footprint.sh <data dir>}"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO/target}"
BIN="$TARGET_DIR/x86_64-unknown-linux-musl/release/sam"
VENV="$TARGET_DIR/r19-venv"
DIST="$TARGET_DIR/r19-dist"
mkdir -p "$DATA"
out="$DATA/footprint.txt"
: >"$out"
log() { printf '%s\n' "$*" | tee -a "$out"; }

log "== sam-rs binary"
log "bytes $(stat -c %s "$BIN") $BIN"
log "du $(du -sh "$BIN" | cut -f1)"

log "== sam-rs release archive (scripts/dist.sh pack x86_64-unknown-linux-musl)"
(cd "$REPO" && DIST_DIR="$DIST" CARGO_TARGET_DIR="$TARGET_DIR" scripts/dist.sh pack x86_64-unknown-linux-musl) >"$DATA/footprint-dist.log" 2>&1
archive="$(find "$DIST" -name 'sam-rs-x86_64-unknown-linux-musl.tar.gz' | head -n1)"
log "archive bytes $(stat -c %s "$archive") $(basename "$archive")"
unpacked="$DIST/unpacked"
rm -rf "$unpacked" && mkdir -p "$unpacked" && tar -xzf "$archive" -C "$unpacked"
log "archive unpacked: $(du -sb "$unpacked" | cut -f1) bytes, $(find "$unpacked" -type f | wc -l) files"

log "== Python sam 1.174.1 in a fresh venv ($(python3 --version))"
rm -rf "$VENV"
python3 -m venv "$VENV"
"$VENV/bin/python" -m pip install --disable-pip-version-check -q aws-sam-cli==1.174.1 >"$DATA/footprint-pip.log" 2>&1
"$VENV/bin/python" -m pip freeze --all >"$DATA/footprint-pip-freeze.txt"
site="$("$VENV/bin/python" -c 'import sysconfig; print(sysconfig.get_paths()["purelib"])')"
log "packages (pip freeze --all): $(wc -l <"$DATA/footprint-pip-freeze.txt")"
log "site-packages: $(du -sb "$site" | cut -f1) bytes ($(du -sh "$site" | cut -f1)), $(find "$site" -type f | wc -l) files"
# A Python 3.12 venv is seeded with pip only (setuptools here is a dependency of the closure);
# the closure alone excludes pip.
read -r seed seedf < <("$VENV/bin/python" - "$site" <<'PY'
import os, sys, glob
site = sys.argv[1]
size = files = 0
for pat in ("pip", "pip-*.dist-info"):
    for d in glob.glob(os.path.join(site, pat)):
        for dp, _, fs in os.walk(d):
            for f in fs:
                size += os.lstat(os.path.join(dp, f)).st_size
                files += 1
print(size, files)
PY
)
log "pip (venv seed): $seed bytes (apparent), $seedf files"
log "site-packages without pip: $(( $(du -sb "$site" | cut -f1) - seed )) bytes (approx.), $(( $(find "$site" -type f | wc -l) - seedf )) files"
log "whole venv: $(du -sb "$VENV" | cut -f1) bytes ($(du -sh "$VENV" | cut -f1)), $(find "$VENV" -type f | wc -l) files (interpreter symlinked, not copied)"
log "samcli alone: $(du -sb "$site/samcli" | cut -f1) bytes, $(find "$site/samcli" -type f | wc -l) files"
log "largest packages:"
du -sb "$site"/* | sort -rn | sed -n "1,10p" | sed "s|$site/||" | tee -a "$out"
py_base="$("$VENV/bin/python" -c 'import sys; print(sys.base_prefix)')"
log "the interpreter the venv links to ($py_base), without its site-packages: $(du -sb --exclude=site-packages "$py_base" | cut -f1) bytes, $(find "$py_base" -path '*/site-packages' -prune -o -type f -print | wc -l) files"

# The official Linux installer (a PyInstaller bundle with its own interpreter), from the
# v1.174.1 GitHub release: downloaded (97 MB) and unpacked only, never run.
if [ "${1:-}" != "" ] && [ "${2:-}" = "--installer" ]; then
  inst="$TARGET_DIR/r19-installer"
  rm -rf "$inst" && mkdir -p "$inst"
  curl -sL --max-time 300 -o "$inst/sam-installer.zip" \
    https://github.com/aws/aws-sam-cli/releases/download/v1.174.1/aws-sam-cli-linux-x86_64.zip
  unzip -q "$inst/sam-installer.zip" -d "$inst/unpacked"
  log "== official installer aws-sam-cli-linux-x86_64.zip (v1.174.1)"
  log "zip bytes $(stat -c %s "$inst/sam-installer.zip"), sha256 $(sha256sum "$inst/sam-installer.zip" | cut -d' ' -f1)"
  log "unpacked: $(du -sb "$inst/unpacked" | cut -f1) bytes, $(find "$inst/unpacked" -type f | wc -l) files"
  log "unpacked dist/ (what install copies): $(du -sb "$inst/unpacked/dist" | cut -f1) bytes, $(find "$inst/unpacked/dist" -type f | wc -l) files"
fi
