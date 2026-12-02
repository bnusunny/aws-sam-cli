#!/usr/bin/env bash
# Runs bench/run.py <section> [options] in a fresh network namespace (`unshare -rn`, loopback
# only), as crates/sam-cli/tests/m2/oracle.sh runs the M2 oracle: neither sam-rs nor Python
# sam can reach anything but 127.0.0.1. Credentials and HOME are isolated inside run.py.
#
# Usage: bench/run.sh host|startup|build|translator|cold [--warmup N] [--runs N] [--only CASE...]
# Needs: make release-musl (target/x86_64-unknown-linux-musl/release/sam) and, for `translator`,
#   cargo build --release -p sam-translator --example translate_bench
# (CARGO_TARGET_DIR, when set, is used for both).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
# 01:25-01:45 UTC is the host's backup window: do not start a run in or just before it.
m=$((10#$(date -u +%H) * 60 + 10#$(date -u +%M)))
if [ "$m" -ge 70 ] && [ "$m" -le 105 ]; then
  echo "run.sh: $(date -u +%H:%M) UTC is in or within 15 min of the 01:25-01:45 backup window" >&2
  exit 1
fi
exec unshare -rn sh -c '/usr/sbin/ip link set lo up && exec "$0" "$@"' \
  python3 "$HERE/run.py" "$@"
