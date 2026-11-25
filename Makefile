.PHONY: check check-strict fmt fmt-check clippy build test run-help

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
