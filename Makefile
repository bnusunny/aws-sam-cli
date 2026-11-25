.PHONY: check fmt fmt-check clippy build test run-help

# The local CI-equivalent: everything must pass before a commit lands on main.
check: fmt-check clippy build test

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
