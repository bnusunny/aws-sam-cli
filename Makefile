.PHONY: check check-strict fmt fmt-check clippy build test run-help parity-builders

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
