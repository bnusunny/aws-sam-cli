#!/usr/bin/env bash
# M4 harness: for each runtime, build the hello-world app with the installed Python `sam build`,
# then `sam local invoke` it with Python sam and with sam-rs's library API
# (`cargo run -p sam-local --example local_invoke`) on the same build dir and event, and compare
# stdout byte for byte. Prints `RUNTIMES MATCHED n / 6`.
#
# Needs: Docker, Python `sam` on PATH, upstream's RIE binaries (SAM_RS_RIE_DIR, default: the
# upstream clone next to the repo; must be set explicitly under SAM_RS_STRICT=1). Python sam and
# sam-rs run with dummy AWS credentials only (no profile, IMDS or config files). Toolchains: python3.13 + go via mise, maven + JDK 21,
# node/npm; ruby3.4 and dotnet8 build in containers (--use-container).
# Usage: run.sh [runtime ...]   (default: all six). Work dir: $M4_WORK or $KIROCREW_SCRATCH/m4.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../../.." && pwd)"
APPS="$HERE/apps"
EVENT="$HERE/event.json"
WORK="${M4_WORK:-${KIROCREW_SCRATCH:-/tmp}/m4}"
if [ -z "${SAM_RS_RIE_DIR:-}" ] && [ "${SAM_RS_STRICT:-}" = 1 ]; then
  echo "SAM_RS_STRICT=1 and SAM_RS_RIE_DIR is not set; M4 cannot run." >&2
  exit 2
fi
if [ -z "${SAM_RS_RIE_DIR:-}" ]; then
  # The upstream clone sits next to the main checkout (sam-rs/) or two levels up from a
  # worktree (sam-rs-wt/<name>/).
  for c in "$REPO/../upstream" "$REPO/../../upstream"; do
    [ -d "$c/aws-sam-cli/samcli/local/rapid" ] && SAM_RS_RIE_DIR="$(cd "$c/aws-sam-cli/samcli/local/rapid" && pwd)" && break
  done
fi
if [ ! -f "${SAM_RS_RIE_DIR:-}/aws-lambda-rie-x86_64" ]; then
  echo "upstream RIE binaries not found (SAM_RS_RIE_DIR=${SAM_RS_RIE_DIR:-unset}); M4 cannot run." >&2
  exit 2
fi
export SAM_RS_RIE_DIR
export SAM_CLI_TELEMETRY=0
# Never reach a real AWS account. Both sides pass these to the container, so the comparison
# is unaffected.
unset AWS_PROFILE AWS_DEFAULT_PROFILE AWS_SESSION_TOKEN AWS_SECURITY_TOKEN AWS_ROLE_ARN \
  AWS_WEB_IDENTITY_TOKEN_FILE AWS_CONTAINER_CREDENTIALS_FULL_URI AWS_CONTAINER_CREDENTIALS_RELATIVE_URI
export AWS_ACCESS_KEY_ID=testing AWS_SECRET_ACCESS_KEY=testing AWS_EC2_METADATA_DISABLED=true \
  AWS_CONFIG_FILE=/dev/null AWS_SHARED_CREDENTIALS_FILE=/dev/null
SAM="$(command -v sam)"
RUNTIMES=("$@")
[ ${#RUNTIMES[@]} -eq 0 ] && RUNTIMES=(python3.13 nodejs22.x java21 dotnet8 ruby3.4 provided.al2023)

if ! docker info >/dev/null 2>&1; then
  echo "Docker is not available on this host; M4 cannot run."
  exit 2
fi
echo "python sam: $("$SAM" --version)"

(cd "$REPO" && cargo build -q -p sam-local --example local_invoke) || exit 1
BIN="$REPO/target/debug/examples/local_invoke"

build() {
  local rt="$1" out="$2"
  case "$rt" in
    python3.13) mise exec python@3.13 -- "$SAM" build -b "$out" ;;
    provided.al2023) GOPROXY=direct mise exec go@1.25 -- "$SAM" build -b "$out" ;;
    ruby3.4) "$SAM" build --use-container -b "$out" ;;
    dotnet8) "$SAM" build --use-container --mount-with WRITE -b "$out" ;;
    *) "$SAM" build -b "$out" ;;
  esac
}

# r12: M4_LOCAL_INVOKE_BIN runs another build of the local_invoke example (e.g. a static musl
# release build) instead of the debug one built above.
if [ -n "${M4_LOCAL_INVOKE_BIN:-}" ]; then BIN="$M4_LOCAL_INVOKE_BIN"; fi
echo "sam-rs local_invoke: $BIN"

matched=0
for rt in "${RUNTIMES[@]}"; do
  d="$WORK/$rt"
  rm -rf "$d" && mkdir -p "$d"
  # Build from a copy: some builders (dotnet in a container) write into the source dir.
  cp -r "$APPS/$rt" "$d/src"
  if ! (cd "$d/src" && build "$rt" "$d/build") >"$d/build.log" 2>&1; then
    echo "$rt: BUILD FAILED (see $d/build.log)"
    tail -5 "$d/build.log" | sed 's/^/    /'
    continue
  fi
  (cd "$d" && "$SAM" local invoke -t build/template.yaml HelloFunction -e "$EVENT" --skip-pull-image >py.out 2>py.err)
  py_rc=$?
  # --force-image-build: the rapid overlay is rebuilt by sam-rs, not reused from Python sam.
  (cd "$d" && "$BIN" -t build/template.yaml -e "$EVENT" --skip-pull-image --force-image-build HelloFunction >rs.out 2>rs.err)
  rs_rc=$?
  if [ $py_rc -eq 0 ] && [ $rs_rc -eq 0 ] && [ -s "$d/py.out" ] && cmp -s "$d/py.out" "$d/rs.out"; then
    matched=$((matched + 1))
    echo "$rt: MATCH $(cat "$d/rs.out")"
  else
    echo "$rt: MISMATCH (python rc=$py_rc, rust rc=$rs_rc)"
    echo "    python: $(head -c 400 "$d/py.out")"
    echo "    rust:   $(head -c 400 "$d/rs.out")"
    tail -3 "$d/rs.err" | sed 's/^/    rs.err: /'
  fi
done
echo "RUNTIMES MATCHED $matched / ${#RUNTIMES[@]}"
