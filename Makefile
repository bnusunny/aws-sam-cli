.PHONY: check check-strict fmt fmt-check clippy build test run-help m2 m2-oracle m2-oracle-docker parity-builders

# The local CI-equivalent: everything must pass before a commit lands on main.
check: fmt-check clippy build test

# `check`, but a test whose upstream fixtures or external tools (python3 + PyYAML /
# setuptools / pip, npm, ...) are missing fails instead of printing SKIP. Run before every
# merge to main. Fixtures come from SAM_UPSTREAM_DIR or an ancestor `upstream/` directory.
check-strict:
	SAM_RS_STRICT=1 $(MAKE) check

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

clippy:
	cargo clippy --workspace --all-targets --locked -- -D warnings

build:
	cargo build --workspace --locked

test:
	cargo test --workspace --locked

run-help:
	cargo run -q -p sam-cli -- --help

# M2: run every per-command case (crates/sam-cli/tests/m2/cases: the author's, the
# reviewer's probes and the fix cases) against the sam-rs binary and print both readings,
# COMMANDS WORKING (strict) n / 37 and COMMANDS CORE PATH m / 37, plus help separately (see
# harness::report). Docker cases need Docker and SAM_RS_RIE_DIR; without them they are
# skipped and their commands are not counted.
m2:
	cargo build -q --locked -p sam-cli --bins --examples
	@if [ -n "$$SAM_RS_RIE_DIR" ] && docker info >/dev/null 2>&1; then \
		target/debug/examples/m2 check --docker; \
	else \
		echo "m2: Docker or SAM_RS_RIE_DIR unavailable, Docker cases skipped"; \
		target/debug/examples/m2 check; \
	fi

# Re-record the cases' expected.json from Python sam 1.174.1 under `unshare -rn`
# (needs SAM_UPSTREAM_DIR).
m2-oracle:
	crates/sam-cli/tests/m2/oracle.sh

# Re-record only the Docker cases (start-api, start-lambda, local invoke) from Python sam
# 1.174.1. Docker does not work inside the netns, so this runs outside it; the harness points
# Python sam's AWS endpoint at the 127.0.0.1 fake (needs SAM_UPSTREAM_DIR, Docker).
m2-oracle-docker:
	cargo build -q --locked -p sam-cli --example m2
	target/debug/examples/m2 record --docker $(FILTER)

# M3: lambda-builders parity against the Python reference (needs network for npm, pip, go,
# maven, gradle and nuget). Toolchains, all user-local so nothing is reclaimed with a session:
# one .NET root holding SDKs 8.0.428 + 10.0.404 (DOTNET_MULTI), Ruby 3.2.11 with headers and
# Go 1.25.14 (mise), the Python reference `lambda-builders` (mise python 3.12.14), and uv,
# esbuild, mvn, gradle, dotnet-lambda on PATH. Override any variable on the command line;
# PARITY_ARGS="--only DotnetCliPackageBuilder" runs one workflow.
SAM_UPSTREAM_DIR ?= $(abspath $(CURDIR)/../upstream)
DOTNET_MULTI ?= $(HOME)/.local/opt/dotnet-multi
MISE_INSTALLS ?= $(HOME)/.local/share/mise/installs
PARITY_PATH ?= $(DOTNET_MULTI):$(HOME)/.dotnet/tools:$(MISE_INSTALLS)/ruby/3.2.11/bin:$(MISE_INSTALLS)/go/1.25.14/bin:$(HOME)/.local/bin:$(MISE_INSTALLS)/python/3.12.14/bin
PARITY_ARGS ?= --exact

parity-builders:
	PATH="$(PARITY_PATH):$$PATH" DOTNET_ROOT="$(DOTNET_MULTI)" GOPROXY=direct GOSUMDB=off \
		cargo run -q --locked -p lambda-builders --bin lambda-builders-parity -- \
		--upstream "$(SAM_UPSTREAM_DIR)/aws-lambda-builders" $(PARITY_ARGS)
