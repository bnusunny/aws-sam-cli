#!/usr/bin/env bash
# Records the Docker M2 cases' expected.json from Python sam 1.174.1 (sam_oracle.py).
#
# Python sam needs the host Docker daemon for these (start-api, start-lambda, local invoke,
# durable emulator, build --use-container, Image builds, image push), so this runs OUTSIDE
# the network namespace that oracle.sh uses.
# Isolation still holds:
# - sam_oracle.py drops every inherited AWS_* and sets static dummy credentials, /dev/null
#   config and credentials files and instance metadata off, before botocore is imported;
# - every AWS client points at the 127.0.0.1 fake (a case without the fake gets a closed
#   loopback port, http://127.0.0.1:9), so no request can reach real AWS;
# - image pushes go to the case's local registry on 127.0.0.1 (see harness `registry`).
# - sam_oracle.py turns off upstream's pypi.org version check (check_newer_version).
# Not isolated: the Docker daemon itself (image pulls, unless --skip-pull-image).
#
# Usage: SAM_UPSTREAM_DIR=<dir with aws-sam-cli> crates/sam-cli/tests/m2/oracle_docker.sh [FILTER]
# M2_CARGO_PROFILE=<custom profile> builds and runs from target/<profile> (a worktree that
# shares CARGO_TARGET_DIR with others keeps its own artifacts; define the profile with
# CARGO_PROFILE_<NAME>_INHERITS=dev).
set -euo pipefail
PROFILE="${M2_CARGO_PROFILE:-dev}"
PROFILE_DIR="$([ "$PROFILE" = dev ] && echo debug || echo "$PROFILE")"
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../../.." && pwd)"
: "${SAM_UPSTREAM_DIR:?set SAM_UPSTREAM_DIR to the directory holding the aws-sam-cli checkout}"
TARGET="${CARGO_TARGET_DIR:-$REPO/target}"
(cd "$REPO" && cargo build -q --offline --profile "$PROFILE" -p sam-cli --example m2)
M2_DOCKER_ORACLE=1 exec "$TARGET/$PROFILE_DIR/examples/m2" record --docker "$@"
