#!/usr/bin/env bash
# Runs bench/deepcopy/scale.py <section> <label> [options] in a fresh network namespace
# (`unshare -rn`, loopback only), as bench/run.sh does. Needs
#   cargo build --release -p sam-translator --example translate_bench
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
# 01:25-01:45 UTC is the host's backup window: do not start a run in or just before it.
m=$((10#$(date -u +%H) * 60 + 10#$(date -u +%M)))
if [ "$m" -ge 70 ] && [ "$m" -le 105 ]; then
  echo "run.sh: $(date -u +%H:%M) UTC is in or within 15 min of the 01:25-01:45 backup window" >&2
  exit 1
fi
exec unshare -rn sh -c '/usr/sbin/ip link set lo up && exec "$0" "$@"' \
  python3 "$HERE/scale.py" "$@"
