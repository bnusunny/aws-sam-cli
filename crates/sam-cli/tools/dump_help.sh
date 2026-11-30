#!/usr/bin/env bash
# Dumps upstream sam 1.174.1's --help rendering (dump_help.py) into src/help_data.json and
# tests/fixtures/help-rendered-1.174.1.json. Python runs with a cleared environment, a
# throwaway HOME (never the real ~/.aws or ~/.aws-sam) and no network (`unshare -rn`).
#
# Usage: SAM_UPSTREAM_DIR=<dir with aws-sam-cli> crates/sam-cli/tools/dump_help.sh
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
CRATE="$(cd "$HERE/.." && pwd)"
: "${SAM_UPSTREAM_DIR:?set SAM_UPSTREAM_DIR to the directory holding the aws-sam-cli checkout}"
PY="$(dirname "$(command -v python3)")"
T="$(mktemp -d "$CRATE/target-dump-help.XXXXXX")"
trap 'rm -rf "$T"' EXIT
mkdir -p "$T/home" "$T/tmp"
env -i PATH="$PY:/usr/bin:/bin" HOME="$T/home" __SAM_CLI_APP_DIR="$T/home/.aws-sam" \
  TMPDIR="$T/tmp" LANG=C.UTF-8 PYTHONPATH="$SAM_UPSTREAM_DIR/aws-sam-cli" \
  unshare -rn python3 "$HERE/dump_help.py" "$T/ops.json" "$T/rendered.json"
# Nothing may write into the throwaway HOME: fail before replacing the outputs.
if [ -n "$(ls -A "$T/home")" ]; then
  echo "dump_help: something wrote into HOME: $(ls -A "$T/home")" >&2
  exit 1
fi
mv "$T/ops.json" "$CRATE/src/help_data.json"
mv "$T/rendered.json" "$CRATE/tests/fixtures/help-rendered-1.174.1.json"
