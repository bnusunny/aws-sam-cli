#!/usr/bin/env bash
# Records every M2 case's expected.json from Python sam 1.174.1 (sam_oracle.py), inside a
# fresh network namespace (`unshare -rn`, loopback only): Python sam can reach nothing but
# the in-process AWS fake on 127.0.0.1. Dummy credentials are set inside sam_oracle.py.
#
# Usage: SAM_UPSTREAM_DIR=<dir with aws-sam-cli> crates/sam-cli/tests/m2/oracle.sh [FILTER]
# M2_ORACLE_MODE=show-py prints Python's results (stderr included) and writes no expected.json.
# Docker cases are skipped (their expected.json is hand-recorded; see each case.json).
# M2_CARGO_PROFILE=<custom profile> builds and runs from target/<profile> (a worktree that
# shares CARGO_TARGET_DIR with others keeps its own artifacts; define the profile with
# CARGO_PROFILE_<NAME>_INHERITS=dev).
set -euo pipefail
PROFILE="${M2_CARGO_PROFILE:-dev}"
PROFILE_DIR="$([ "$PROFILE" = dev ] && echo debug || echo "$PROFILE")"
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../../.." && pwd)"
: "${SAM_UPSTREAM_DIR:?set SAM_UPSTREAM_DIR to the directory holding the aws-sam-cli checkout}"
(cd "$REPO" && cargo build -q --offline --profile "$PROFILE" -p sam-cli --example m2)
MODE="${M2_ORACLE_MODE:-record}"
case "$MODE" in record | show-py) ;; *) echo "M2_ORACLE_MODE must be record or show-py" >&2; exit 2 ;; esac
exec unshare -rn sh -c '/usr/sbin/ip link set lo up && exec "$0" "$@"' \
  "${CARGO_TARGET_DIR:-$REPO/target}/$PROFILE_DIR/examples/m2" "$MODE" "$@"
