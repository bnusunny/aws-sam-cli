#!/usr/bin/env bash
# Run `sam build` for one project with sam-rs and Python sam 1.174.1 on fresh copies.
# No AWS_* variables are set here; HOME is a fresh temp dir on both sides.
# Reviewer tool (review r6/cli-wave1): projects live in tests/m2/review-projects; results go
# to /tmp/rcli1-run/<name>/{py,rs}.{rc,out,err,files}. Host paths below are this dev box's
# (see analysis/fix-r4-builders.md); RS_BIN defaults to the trial-merge worktree's binary.
# Usage: review_real_projects.sh <project-name> [extra sam build args...]
set -u
name=$1; shift
WS=/local/home/sunhua/.kiro/crew/workspace-member-sam-rs
RH=/local/home/sunhua
HERE="$(cd "$(dirname "$0")" && pwd)"
RS_BIN=${RS_BIN:-$WS/sam-rs-wt/cli-wave1/target/debug/sam}
ORACLE=$HERE/sam_oracle.py
MI=$RH/.local/share/mise/installs
DOTNET_MULTI=$RH/.local/opt/dotnet-multi
TP="$DOTNET_MULTI:$RH/.dotnet/tools:$MI/ruby/3.2.11/bin:$MI/go/1.25.14/bin:$RH/.local/bin:$MI/python/3.12.14/bin:$MI/maven/3.10.2/apache-maven-3.10.2/bin:$MI/node/24.21.0/bin:$RH/.cargo/bin:$MI/zig/0.14.1:/usr/local/bin:/usr/bin:/bin"
OUT=/tmp/rcli1-run/$name
rm -rf "$OUT"; mkdir -p "$OUT"
for side in rs py; do
  # Both sides build at the same path ($OUT/w, moved aside afterwards): compiled artifacts
  # embed it (go DWARF), and a py/rs path difference changes their size even Python vs Python.
  W="$OUT/w"
  cp -r "$HERE/review-projects/$name" "$W"
  mkdir -p "$OUT/home-$side"
  common=(PATH="$TP" HOME="$OUT/home-$side" LANG=C.UTF-8 SAM_CLI_TELEMETRY=0
    DOTNET_ROOT="$DOTNET_MULTI" DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1
    NUGET_PACKAGES="$RH/.nuget/packages" GOPATH="$RH/go" GOCACHE="$RH/.cache/go-build"
    GOPROXY=direct GOSUMDB=off TMPDIR=/tmp RUSTUP_HOME="$RH/.rustup" CARGO_HOME="$RH/.cargo")
  if [ $side = rs ]; then
    (cd "$W" && env -i "${common[@]}" "$RS_BIN" build "$@" >"$OUT/$side.out" 2>"$OUT/$side.err"; echo $? >"$OUT/$side.rc")
  else
    (cd "$W" && env -i "${common[@]}" PYTHONPATH="$WS/upstream/aws-sam-cli" python3 "$ORACLE" -- build "$@" >"$OUT/$side.out" 2>"$OUT/$side.err"; echo $? >"$OUT/$side.rc")
  fi
  # Normalized on both sides: the case and home dirs, mkdtemp scratch names, and dotnet's
  # restore timing. dotnet-lambda's chmod / zip lines follow the publish dir's enumeration
  # order, which differs between two Python runs too, so that block is compared sorted.
  mv "$W" "$OUT/$side"
  sed -i -E "s#$W#<CASE>#g; s#$OUT/home-$side#<HOME>#g; s#/tmp/tmp[A-Za-z0-9_]{8}#<TMP>#g; s#\(in [0-9]+ ms\)#(in <MS> ms)#g" "$OUT/$side.out" "$OUT/$side.err"
  { grep -Ev '^(Changed permissions on published file|\.\.\. zipping:   adding:)' "$OUT/$side.err"
    grep -E '^(Changed permissions on published file|\.\.\. zipping:   adding:)' "$OUT/$side.err" | sort; } >"$OUT/$side.err.cmp"
  mv "$OUT/$side.err.cmp" "$OUT/$side.err"
  (cd "$OUT/$side/.aws-sam/build" 2>/dev/null && find . -type f | sort | while read -r f; do
     if file -b "$f" | grep -q text; then echo "$f $(sed "s#$W#<CASE>#g" "$f" | sha256sum | cut -c1-16)"; else echo "$f BIN $(stat -c %s "$f") $(sha256sum <"$f" | cut -c1-16)"; fi
   done) >"$OUT/$side.files"
done
res=MATCH
for k in rc out err files; do
  if ! cmp -s "$OUT/rs.$k" "$OUT/py.$k"; then res=DIFF; echo "--- $k differs:"; diff "$OUT/py.$k" "$OUT/rs.$k" | head -15; fi
done
echo "$name: $res (rc py=$(cat $OUT/py.rc) rs=$(cat $OUT/rs.rc))"
