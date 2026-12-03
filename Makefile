.PHONY: check check-strict audit fmt fmt-check clippy build test run-help m2 m2-banner m2-oracle m2-oracle-docker m2-oracle-finch parity-builders release release-musl release-musl-arm64 musl-preflight dist installer-test

# The local CI-equivalent: everything must pass before a commit lands on main.
check: fmt-check clippy build test

# `check`, but a test whose upstream fixtures or external tools (python3 + PyYAML /
# setuptools / pip, npm, ...) are missing fails instead of printing SKIP. Run before every
# merge to main. Fixtures come from SAM_UPSTREAM_DIR or an ancestor `upstream/` directory.
check-strict:
	SAM_RS_STRICT=1 $(MAKE) check
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

# Dependency gate (r24 F16): RustSec advisories, licenses, sources and bans with cargo-deny
# (deny.toml), then cargo audit (vulnerabilities, unmaintained, yanked). Both fetch the RustSec
# database into cargo's home. The --ignore is deny.toml's chrono exception (keep them in step).
# Needs `cargo install --locked cargo-deny cargo-audit`.
audit:
	cargo deny --locked check advisories bans licenses sources
	cargo audit --deny warnings --ignore RUSTSEC-2026-0543

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

clippy:
	cargo clippy --workspace --all-targets --locked -- -D warnings
	cargo clippy -p sam-local --no-default-features --all-targets --locked -- -D warnings
# The optional allocator the musl release builds turn on (`make release-musl*`).
	cargo clippy -p sam-cli --features mimalloc --bins --locked -- -D warnings

build:
	cargo build --workspace --locked

test:
	cargo test --workspace --locked
	cargo test -p sam-local --no-default-features --lib --locked

run-help:
	cargo run -q -p sam-cli -- --help

# M2: run every per-command case (crates/sam-cli/tests/m2/cases: the author's, the
# reviewer's probes and the fix cases) against the sam-rs binary and print both readings,
# COMMANDS WORKING (strict) n / 37 and COMMANDS CORE PATH m / 37, plus HELP TEXT (see
# harness::report; help cases also gate strict). Docker cases need Docker; without it they
# are skipped and their commands are not counted, or fail under SAM_RS_STRICT=1 (as Finch
# cases do). The RIE is the binary's embedded copy (sam-local feature `bundled-rie`, on
# by default); SAM_RS_RIE_DIR, when set, overrides it (still hash-checked).
# Finch cases (r11) run when finch-daemon answers at /run/finch.sock; otherwise they are
# skipped, or fail under SAM_RS_STRICT=1.
# r16: Docker and Finch cases run one at a time in case order, beside M2_JOBS workers for
# the rest (default min(8, nproc); M2_JOBS=1 runs every case serially). The report is in case
# order; timings and the per-case verdict list go to <M2_RECORD_PREFIX>-timings.tsv,
# -verdicts.txt and -details.txt (default target/debug/m2-run-*).
# r16 F5: the run starts with the head and `git status --porcelain` in full (m2-banner), so
# a run on a dirty tree says so.
m2: m2-banner
	cargo build -q --locked -p sam-cli --bins --examples
	@FINCH=""; \
	if curl -sf --unix-socket /run/finch.sock http://finch/_ping >/dev/null 2>&1; then \
		FINCH=--finch; \
	else \
		echo "m2: Finch (/run/finch.sock) unavailable, Finch cases not run"; \
	fi; \
	if docker info >/dev/null 2>&1; then \
		$${CARGO_TARGET_DIR:-target}/debug/examples/m2 check --docker $$FINCH; \
	else \
		echo "m2: Docker unavailable, Docker cases skipped"; \
		$${CARGO_TARGET_DIR:-target}/debug/examples/m2 check $$FINCH; \
	fi

m2-banner:
	@st=$$(git status --porcelain 2>&1); \
	if [ -z "$$st" ]; then n=clean; else n="$$(printf '%s\n' "$$st" | wc -l) entries:"; fi; \
	echo "m2: HEAD $$(git rev-parse --short HEAD 2>&1), git status --porcelain: $$n"; \
	if [ -n "$$st" ]; then printf '%s\n' "$$st" | sed 's/^/m2:   /'; fi

# Re-record the cases' expected.json from Python sam 1.174.1 under `unshare -rn`
# (needs SAM_UPSTREAM_DIR).
m2-oracle:
	crates/sam-cli/tests/m2/oracle.sh

# Re-record only the Docker cases (start-api, start-lambda, local invoke) from Python sam
# 1.174.1. Docker does not work inside the netns, so this runs outside it; the harness points
# Python sam's AWS endpoint at the 127.0.0.1 fake (needs SAM_UPSTREAM_DIR, Docker).
m2-oracle-docker:
	crates/sam-cli/tests/m2/oracle_docker.sh $(FILTER)

# Re-record the Finch cases (r11) on the real finch-daemon (/run/finch.sock).
m2-oracle-finch:
	crates/sam-cli/tests/m2/oracle_docker.sh --finch $(FILTER)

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

# Release builds ([profile.release] in Cargo.toml: fat LTO, 1 codegen unit, stripped).
# `release`: glibc, dynamically linked -> $(CARGO_TARGET_DIR or target)/release/sam.
# `release-musl` / `release-musl-arm64`: static musl binaries ->
# <target dir>/{x86_64,aarch64}-unknown-linux-musl/release/sam. The C deps (aws-lc-sys, ring,
# bzip2-sys, libz-sys, libmimalloc-sys) are compiled and linked by `zig cc` through
# cargo-zigbuild (no musl-gcc needed); needs `zig` (0.14, e.g. via mise) and
# `cargo install cargo-zigbuild`, plus `rustup target add <target>`.
# MUSL_FEATURES=mimalloc (default) makes mimalloc the global allocator; MUSL_FEATURES= keeps
# musl's malloc.
MUSL_FEATURES ?= mimalloc
# The release builds keep the build user's home out of the binary: panic locations of std
# (rustup's rust-src) and of registry crates, and the __FILE__ strings of the C deps
# (aws-lc), name ~, /rustup/... and /cargo/... instead of absolute home paths. Each prefix is
# mapped as spelled and canonicalized (a symlinked $(HOME) shows up both ways). rustc and the
# C compilers apply the last matching prefix, so $(HOME) goes first. These flags go to the
# release targets only; dev and test builds are unchanged.
RUSTUP_DIR = $(or $(RUSTUP_HOME),$(HOME)/.rustup)
CARGO_DIR = $(or $(CARGO_HOME),$(HOME)/.cargo)
remap = $(foreach d,$(sort $(2) $(realpath $(2))),$(1)$(d)=$(3))
release_remap = $(call remap,$(1),$(HOME),~) $(call remap,$(1),$(RUSTUP_DIR),/rustup) \
	$(call remap,$(1),$(CARGO_DIR),/cargo)
RELEASE_ENV = RUSTFLAGS="$(strip $(RUSTFLAGS) $(call release_remap,--remap-path-prefix=))" \
	CFLAGS="$(strip $(CFLAGS) $(call release_remap,-ffile-prefix-map=))"

release:
	$(RELEASE_ENV) \
		cargo build --release --locked -p sam-cli --bin sam

# The musl builds are pinned to zig 0.14.x (the version they were verified with); the
# preflight stops on any other zig and prints cargo-zigbuild's version into the build log.
musl-preflight:
	@v="$$(zig version 2>/dev/null)"; \
	case "$$v" in \
	0.14.*) ;; \
	"") echo "release-musl: zig not found on PATH; install zig 0.14.x (e.g. via mise)" >&2; exit 1 ;; \
	*) echo "release-musl: found zig $$v, but the musl builds are pinned to zig 0.14.x" >&2; exit 1 ;; \
	esac; \
	zb="$$(cargo-zigbuild --version 2>/dev/null)" || { \
		echo "release-musl: cargo-zigbuild not found; run 'cargo install cargo-zigbuild'" >&2; exit 1; }; \
	echo "musl toolchain: zig $$v, $$zb"

release-musl: musl-preflight
	$(RELEASE_ENV) \
		cargo zigbuild --release --locked -p sam-cli --bin sam --target x86_64-unknown-linux-musl \
		$(if $(MUSL_FEATURES),--features $(MUSL_FEATURES))

release-musl-arm64: musl-preflight
	$(RELEASE_ENV) \
		cargo zigbuild --release --locked -p sam-cli --bin sam --target aarch64-unknown-linux-musl \
		$(if $(MUSL_FEATURES),--features $(MUSL_FEATURES))

# Release assets for install.sh -> dist/<version>/ (git-ignored): sam-rs-<target>.tar.gz for the
# static musl builds (aarch64 only when `rustup target add aarch64-unknown-linux-musl` is done;
# it is skipped otherwise), install.sh and SHA256SUMS, plus links that lay dist/ out like GitHub
# Releases (latest/download/, download/sam-rs-v<version>/). Publishing is a separate, manual
# step: see docs/install.md.
dist: musl-preflight
	scripts/dist.sh clean
	$(MAKE) release-musl
	MUSL_FEATURES="$(MUSL_FEATURES)" scripts/dist.sh pack x86_64-unknown-linux-musl
	@if rustup target list --installed 2>/dev/null | grep -qx aarch64-unknown-linux-musl; then \
		$(MAKE) release-musl-arm64 && \
		MUSL_FEATURES="$(MUSL_FEATURES)" scripts/dist.sh pack aarch64-unknown-linux-musl; \
	else \
		echo "dist: rustup target aarch64-unknown-linux-musl not installed, skipping aarch64"; \
	fi
	@echo "dist: the macOS (x86_64/aarch64-apple-darwin) archives are not built here;" \
		".github/workflows/sam-rs-release.yml builds them on a macOS runner. Windows is not released yet."
	scripts/dist.sh finish

# install.sh end to end against dist/ on a 127.0.0.1-only http server (tests/installer/run.sh).
installer-test: dist
	@if command -v shellcheck >/dev/null 2>&1; then \
		shellcheck install.sh tests/installer/run.sh tests/installer/https-cases.sh scripts/dist.sh && echo "shellcheck: clean"; \
	else \
		echo "installer-test: shellcheck not found, not run"; \
	fi
	python3 scripts/test_third_party_licenses.py
	tests/installer/run.sh
