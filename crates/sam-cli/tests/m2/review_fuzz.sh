#!/usr/bin/env bash
# Reviewer probe (r6/cli-wave1): odd user input to the offline commands (validate, build,
# local invoke) looking for panics. Run it under `unshare -rn` so nothing can reach a network:
#   unshare -rn crates/sam-cli/tests/m2/review_fuzz.sh target/debug/sam
# AWS-calling commands (package, deploy, delete) are deliberately not run here.
set -u
B="$(realpath "$1")"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
HERE="$(cd "$(dirname "$0")" && pwd)"
mkdir -p "$T/hello"
cp "$HERE/cases/build/python-hello/input/hello/app.py" "$T/hello/"
cd "$T"
run() {
  out=$(env -i PATH="$PATH" HOME="$T" timeout 60 "$B" "$@" 2>&1 </dev/null)
  rc=$?
  if echo "$out" | grep -q panicked; then
    echo "PANIC rc=$rc: $*"
    echo "$out" | grep -A2 panicked | head -3
  else
    echo "ok rc=$rc: $* :: $(echo "$out" | tail -1 | cut -c1-160)"
  fi
}
t() { printf '%s\n' "$1" > template.yaml; }
FN='Resources: {F: {Type: AWS::Serverless::Function, Properties: {CodeUri: hello, Handler: a.b, Runtime: python3.12'
t 'Resources: null'; run validate; run build
t 'Resources: {F: {Type: AWS::Serverless::Function, Properties: {CodeUri: {Bucket: b, Key: k}, Handler: a.b, Runtime: python3.12}}}'; run build; run validate
t 'Parameters: {P: {Type: String, Default: hello}}
Resources: {F: {Type: AWS::Serverless::Function, Properties: {CodeUri: !Ref P, Handler: a.b, Runtime: python3.12}}}'; run build
t 'Resources: {F: {Type: AWS::Serverless::Function, Properties: {CodeUri: hello, Handler: a.b, Runtime: [python3.12]}}}'; run build
t "$FN, Architectures: [arm64, x86_64]}}}"; run build
t "$FN, Architectures: [sparc]}}}"; run build
t 'Resources: {F: {Type: AWS::Serverless::Function, Properties: {CodeUri: hello, Handler: a.b, Runtime: provided.al2023}, Metadata: {BuildMethod: 7}}}'; run build
t "$FN}}}"
run build --parameter-overrides 'ParameterKey=A'
run build --parameter-overrides '{"a":1}'
run build -b /
run build -b .
run build -b hello
run build --manifest nope.txt
run local invoke F -e -
run local invoke --debug-port 99999 F
run local invoke --add-host bad F
run local invoke F --env-vars nope.json
run local invoke F --container-env-vars nope.json
run validate -t /
run validate -t hello
run build -t hello
printf '\xff\xfe' > bin.yaml
run validate -t bin.yaml
run build -t bin.yaml
