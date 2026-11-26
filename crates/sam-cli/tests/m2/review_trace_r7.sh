#!/usr/bin/env bash
# Review tool (r7/cli-cloud): runs the M2 cases of FILTERs on BOTH sides under strace and
# reports (1) every connect() that is not loopback / a local socket, (2) every open of a
# `.aws` or `.ssh` path and (3) every open attempt under the outer HOME's `.aws-sam` (the
# real GlobalConfig dir; each case runs with its own temp HOME / __SAM_CLI_APP_DIR), per side. Adapted from analysis/review-r3-deploy-assets/tools/
# trace_oracles.sh for the M2 harness.
#
#   Python side: `m2 record` (re-records expected.json; check `git status` afterwards) inside
#                `unshare -rn` (loopback only), the outer HOME a sentinel dir with a
#                SENTINEL ~/.aws, no AWS_* in the environment.
#   sam-rs side: `m2 check`, outside a netns, same sentinel HOME.
#
# Usage: SAM_UPSTREAM_DIR=... review_trace_r7.sh OUTDIR FILTER...   (after `make m2` built it)
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../../.." && pwd)"
OUT="$1"; shift
: "${SAM_UPSTREAM_DIR:?}"
mkdir -p "$OUT/home/.aws"
printf '[default]\nregion = eu-west-3\n' > "$OUT/home/.aws/config"
printf '[default]\naws_access_key_id = SENTINELKEYID\naws_secret_access_key = SENTINELSECRET\n' > "$OUT/home/.aws/credentials"
mkdir -p "$OUT/home/.aws-sam"
printf '{"installationId": "SENTINEL-INSTALLATION-ID"}' > "$OUT/home/.aws-sam/metadata.json"
M2="$REPO/target/debug/examples/m2"
base_env=(env -i PATH="$PATH" HOME="$OUT/home" LANG=C.UTF-8 SAM_UPSTREAM_DIR="$SAM_UPSTREAM_DIR")
[ -n "${M2_CASES_DIR:-}" ] && base_env+=(M2_CASES_DIR="$M2_CASES_DIR")
[ -n "${TMPDIR:-}" ] && base_env+=(TMPDIR="$TMPDIR")
report() {  # report <side>
  local t="$OUT/$1.trace"
  echo "== $1: $(grep -E 'COMMANDS WORKING|recorded|CORE PATH' "$OUT/$1.out" | tr '\n' ' ')"
  echo "   connects: $(grep -c ' connect(' "$t")"
  grep ' connect(' "$t" | grep -v -E 'AF_UNIX|AF_NETLINK|AF_UNSPEC|inet_addr\("127\.|inet_pton\(AF_INET6, "::1"' > "$OUT/$1.bad" || true
  echo "   non-loopback connects: $(wc -l < "$OUT/$1.bad")"
  sed -E 's/^[0-9]+ +//' "$OUT/$1.bad" | sort | uniq -c | head -5
  grep -E 'open(at)?\(.*/\.(aws|ssh)(/|")' "$t" | grep -v ENOENT > "$OUT/$1.aws" || true
  echo "   successful .aws/.ssh opens: $(wc -l < "$OUT/$1.aws")"
  sed -E 's/^[0-9]+ +//' "$OUT/$1.aws" | sort -u | head -5
  echo "   SENTINEL key in outputs: $(grep -rl SENTINELKEYID "$OUT/$1.out" 2>/dev/null | wc -l)"
  grep -F "\"$OUT/home/.aws-sam" "$t" > "$OUT/$1.awssam" || true
  echo "   opens under the outer ~/.aws-sam (any result): $(wc -l < "$OUT/$1.awssam")"
  sed -E 's/^[0-9]+ +//' "$OUT/$1.awssam" | sort -u | head -5
  echo "   SENTINEL installation id in outputs: $(grep -rl SENTINEL-INSTALLATION-ID "$OUT/$1.out" 2>/dev/null | wc -l)"
}
"${base_env[@]}" strace -f -qq -e trace=connect,openat,open -o "$OUT/python.trace" \
  unshare -rn sh -c '/usr/sbin/ip link set lo up && exec "$0" record "$@"' "$M2" "$@" > "$OUT/python.out" 2>&1
report python
"${base_env[@]}" strace -f -qq -e trace=connect,openat,open -o "$OUT/sam-rs.trace" \
  "$M2" check "$@" > "$OUT/sam-rs.out" 2>&1
report sam-rs
