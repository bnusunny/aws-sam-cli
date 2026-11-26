#!/bin/bash
# Review r9/langext-build: re-record a Docker M2 case the way oracle_docker.sh does (the m2
# example's `record --docker`, M2_DOCKER_ORACLE=1), under strace -f, with an empty
# environment (no AWS_*) and a fake HOME holding SENTINEL ~/.aws files. Reports every open
# of a `.aws` path and every inet connect() that is not loopback. Adapted from
# analysis/review-r3-deploy-assets/tools/trace_oracles.sh (that one runs in a netns; Docker
# cases cannot, so here the evidence is the connect() list instead).
#
# Usage: SAM_UPSTREAM_DIR=<dir> review_r9_trace_docker_oracle.sh <out dir on disk> [FILTER]
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../../.." && pwd)"
OUT=$1; FILTER=${2:-langext-docker-foreach}
: "${SAM_UPSTREAM_DIR:?}"
M2="${CARGO_TARGET_DIR:-$REPO/target}/debug/examples/m2"
PY="$(dirname "$(command -v python3)")"
rm -rf "$OUT"; mkdir -p "$OUT/home/.aws" "$OUT/tmp"
printf '[default]\nregion = eu-west-3\n' > "$OUT/home/.aws/config"
printf '[default]\naws_access_key_id = SENTINELKEYID\naws_secret_access_key = SENTINELSECRET\n' \
  > "$OUT/home/.aws/credentials"
env -i PATH="$PY:/usr/bin:/bin" HOME="$OUT/home" LANG=C.UTF-8 TMPDIR="$OUT/tmp" \
  SAM_UPSTREAM_DIR="$SAM_UPSTREAM_DIR" M2_DOCKER_ORACLE=1 \
  strace -f -qq -e trace=openat,open,connect -o "$OUT/trace.strace" \
  "$M2" record --docker "$FILTER" > "$OUT/record.out" 2>&1
echo "record rc=$?"; cat "$OUT/record.out"
echo ".aws opens:"; grep -E '\.aws/' "$OUT/trace.strace" | grep -v ENOENT | sed -E 's/^[0-9]+ +//' | sort -u | sed 's/^/  /'
echo ".aws opens (incl. ENOENT):"; grep -cE '\.aws/' "$OUT/trace.strace"
echo "inet connect():"; grep -E 'connect\(.*AF_INET' "$OUT/trace.strace" | sed -E 's/^[0-9]+ +//' \
  | grep -oE 'sin6?_port=htons\([0-9]+\), (sin_addr=inet_addr\("[^"]+"\)|inet_pton\(AF_INET6, "[^"]+")' | sort | uniq -c | sed 's/^/  /'
echo "non-loopback inet connect():"; grep -E 'connect\(.*AF_INET' "$OUT/trace.strace" \
  | grep -vE '127\.0\.0\.1|"::1"' | sed -E 's/^[0-9]+ +//' | sed 's/^/  /' | head -20
echo "unix connect():"; grep -E 'connect\(.*AF_UNIX' "$OUT/trace.strace" | grep -oE 'sun_path="[^"]+"' | sort | uniq -c | sed 's/^/  /'
