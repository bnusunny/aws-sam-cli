#!/usr/bin/env bash
# Runs the M2 cases (sam-rs side, outside any netns) under strace and lists every connect()
# that is not to loopback (127.0.0.1, the 127.53.53.53 stub resolver, ::1) or a local socket,
# with the program that made it. The sam-rs binary itself must show none.
#
# Usage: crates/sam-cli/tests/m2/trace_connects.sh [FILTER]   (after `make m2` built the binaries)
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../../.." && pwd)"
OUT="$(mktemp -d)"
strace -f -qq -e trace=connect,execve -o "$OUT/trace" "$REPO/target/debug/examples/m2" check "$@" > "$OUT/report" 2>&1
echo "m2: $(grep 'COMMANDS WORKING' "$OUT/report")"
echo "connects traced: $(grep -c ' connect(' "$OUT/trace")"
grep ' connect(' "$OUT/trace" \
  | grep -v -E 'AF_UNIX|AF_NETLINK|AF_UNSPEC|inet_addr\("127\.|inet_pton\(AF_INET6, "::1"' > "$OUT/bad" || true
echo "non-loopback connects: $(wc -l < "$OUT/bad")"
for pid in $(awk '{print $1}' "$OUT/bad" | sort -u); do
  exe=$(grep "^$pid execve(" "$OUT/trace" | tail -1 | sed -E 's/^[0-9]+ execve\("([^"]*)", \[([^]]{0,120}).*/\1 [\2]/')
  echo "  pid $pid ($(grep -c "^$pid " "$OUT/bad") connects): ${exe:-<thread of a traced process>}"
done
rm -rf "$OUT"
