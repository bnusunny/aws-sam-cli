.PHONY: check check-strict fmt fmt-check clippy build test run-help m2 m2-oracle m2-oracle-docker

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

# M2: run every per-command case (crates/sam-cli/tests/m2/cases) against the sam-rs binary
# and print COMMANDS WORKING n / 37. Docker cases need Docker and SAM_RS_RIE_DIR; without
# them they are skipped and their commands are not counted.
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
