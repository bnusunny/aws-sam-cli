#!/usr/bin/env bash
# M4 harness: for each runtime, build the hello-world app with the installed Python `sam build`,
# then `sam local invoke` it with Python sam and with sam-rs's library API
# (`cargo run -p sam-local --example local_invoke`) on the same build dir and event, and compare
# stdout byte for byte. Prints `RUNTIMES MATCHED n / 6`.
#
# Needs: Docker, python3 with samcli 1.174.1's dependencies, the upstream checkouts. RIE: sam-rs's embedded copy, or SAM_RS_RIE_DIR. Python sam and
# sam-rs run with dummy AWS credentials only (no profile, IMDS or config files). Toolchains: python3.13 + go via mise, maven + JDK 21,
# node/npm; ruby3.4 and dotnet8 build in containers (--use-container).
# Usage: run.sh [runtime ...]   (default: all six). Work dir: $M4_WORK or $KIROCREW_SCRATCH/m4.
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../../.." && pwd)"
APPS="$HERE/apps"
EVENT="$HERE/event.json"
WORK="${M4_WORK:-${KIROCREW_SCRATCH:-/tmp}/m4}"
# SAM_RS_RIE_DIR is optional: unset, sam-rs uses its embedded RIE (sam-local feature
# `bundled-rie`, on by default); set, it overrides that copy and must hold the binaries.
if [ -n "${SAM_RS_RIE_DIR:-}" ]; then
  if [ ! -f "$SAM_RS_RIE_DIR/aws-lambda-rie-x86_64" ]; then
    echo "SAM_RS_RIE_DIR=$SAM_RS_RIE_DIR has no aws-lambda-rie-x86_64; M4 cannot run." >&2
    exit 2
  fi
  export SAM_RS_RIE_DIR
  echo "rie: SAM_RS_RIE_DIR=$SAM_RS_RIE_DIR"
else
  echo "rie: embedded (SAM_RS_RIE_DIR unset)"
fi
# Both sides' app dir (metadata.json, the layer cache) lives in the work dir, never in the
# real ~/.aws-sam.
export __SAM_CLI_APP_DIR="$WORK/app-dir"
export SAM_CLI_TELEMETRY=0
# Never reach a real AWS account. Both sides pass these to the container, so the comparison
# is unaffected.
unset AWS_PROFILE AWS_DEFAULT_PROFILE AWS_SESSION_TOKEN AWS_SECURITY_TOKEN AWS_ROLE_ARN \
  AWS_WEB_IDENTITY_TOKEN_FILE AWS_CONTAINER_CREDENTIALS_FULL_URI AWS_CONTAINER_CREDENTIALS_RELATIVE_URI
export AWS_ACCESS_KEY_ID=testing AWS_SECRET_ACCESS_KEY=testing AWS_EC2_METADATA_DISABLED=true \
  AWS_CONFIG_FILE=/dev/null AWS_SHARED_CREDENTIALS_FILE=/dev/null
# Python sam 1.174.1 from the upstream checkouts (sam_py.py pins samcli, samtranslator and
# aws_lambda_builders and exits on any other version), on the python3 that has samcli's
# dependencies ($M4_PYTHON, else the one on PATH now, before `mise exec` changes PATH).
# The `sam` console script on PATH imported whatever site-packages held.
PY="${M4_PYTHON:-$(command -v python3)}"
[ -x "$PY" ] || { echo "M4 needs python3 (or M4_PYTHON); M4 cannot run." >&2; exit 2; }
SAM=("$PY" "$HERE/sam_py.py")
RUNTIMES=("$@")
[ ${#RUNTIMES[@]} -eq 0 ] && RUNTIMES=(python3.13 nodejs22.x java21 dotnet8 ruby3.4 provided.al2023)

if ! docker info >/dev/null 2>&1; then
  echo "Docker is not available on this host; M4 cannot run."
  exit 2
fi
# --skip-pull-image skips the pull only for an image that is already local; upstream (and a
# rapid build's FROM) pulls an absent one regardless. So every image the selected runtimes
# need must be local, or M4 fails here instead of asking a registry.
images() {
  case "$1" in
    python3.13) echo public.ecr.aws/lambda/python:3.13-x86_64 ;;
    nodejs22.x) echo public.ecr.aws/lambda/nodejs:22-x86_64 ;;
    java21) echo public.ecr.aws/lambda/java:21-x86_64 ;;
    dotnet8) echo public.ecr.aws/lambda/dotnet:8-x86_64 public.ecr.aws/sam/build-dotnet8:latest-x86_64 ;;
    ruby3.4) echo public.ecr.aws/lambda/ruby:3.4-x86_64 public.ecr.aws/sam/build-ruby3.4:latest-x86_64 ;;
    provided.al2023) echo public.ecr.aws/lambda/provided:al2023-x86_64 ;;
  esac
}
missing=()
for rt in "${RUNTIMES[@]}"; do
  for img in $(images "$rt"); do
    docker image inspect "$img" >/dev/null 2>&1 || missing+=("$img")
  done
done
if [ ${#missing[@]} -gt 0 ]; then
  echo "M4 needs these images locally and never pulls them: ${missing[*]}; M4 cannot run." >&2
  exit 2
fi
echo "python sam: $("${SAM[@]}" --version)"

# r12: M4_LOCAL_INVOKE_BIN runs another build of the local_invoke example (e.g. a static musl
# release build) instead of the debug one, which is then not built. The value is resolved to
# an absolute path here, because each runtime later runs from its own directory.
if [ -n "${M4_LOCAL_INVOKE_BIN:-}" ]; then
  BIN="$(realpath -e -- "$M4_LOCAL_INVOKE_BIN" 2>/dev/null)" || BIN=""
  if [ -z "$BIN" ] || [ ! -f "$BIN" ] || [ ! -x "$BIN" ]; then
    echo "M4_LOCAL_INVOKE_BIN=$M4_LOCAL_INVOKE_BIN is not an existing executable file; M4 cannot run." >&2
    exit 2
  fi
  echo "sam-rs local_invoke: $BIN (M4_LOCAL_INVOKE_BIN override)"
else
  (cd "$REPO" && cargo build -q -p sam-local --example local_invoke) || exit 1
  BIN="${CARGO_TARGET_DIR:-$REPO/target}/debug/examples/local_invoke"
  echo "sam-rs local_invoke: $BIN"
fi

build() {
  local rt="$1" out="$2"
  case "$rt" in
    python3.13) mise exec python@3.13 -- "${SAM[@]}" build -b "$out" ;;
    provided.al2023) GOPROXY=direct mise exec go@1.25 -- "${SAM[@]}" build -b "$out" ;;
    # --skip-pull-image: the build images are local (checked above); never ask a registry.
    ruby3.4) "${SAM[@]}" build --use-container --skip-pull-image -b "$out" ;;
    dotnet8) "${SAM[@]}" build --use-container --skip-pull-image --mount-with WRITE -b "$out" ;;
    *) "${SAM[@]}" build -b "$out" ;;
  esac
}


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
  (cd "$d" && "${SAM[@]}" local invoke -t build/template.yaml HelloFunction -e "$EVENT" --skip-pull-image >py.out 2>py.err)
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
