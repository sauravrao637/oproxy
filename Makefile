.PHONY: help setup fmt build build-release ui check-dist audit test test-rust test-ui test-qa test-clients fuzz mutants lint check clean soak-test

# ── Defaults ──────────────────────────────────────────────────────────────────

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) \
		| awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2}'

# ── Dev setup ─────────────────────────────────────────────────────────────────

setup: ## Verify required tooling, then install git hooks (pre-commit: cargo fmt --all)
	cargo xtask setup

# ── Formatting ────────────────────────────────────────────────────────────────

fmt: ## Format all Rust code (cargo fmt --all)
	cargo fmt --all

# ── Build ─────────────────────────────────────────────────────────────────────

build: ## Debug build
	cargo build

build-release: ## Release build (includes UI assets)
	cargo build --release

ui: ## Build the React UI assets (requires Node.js)
	cargo xtask build-ui

check-dist: ## Verify src/design/dist exists and has no dev-only/CDN leakage
	cargo xtask check-dist

audit:
	cargo audit

# ── Quality ───────────────────────────────────────────────────────────────────

test: test-rust test-ui ## Run all tests (Rust + Playwright browser tests)

test-qa:
	python tests/qa_runner.py all

test-rust: export RUSTFLAGS := -D warnings
test-rust: ## Run Rust unit/integration tests
	cargo test --all-features

test-ui: ## Run Playwright browser tests (builds debug binary first)
	@echo "Building debug binary for browser tests..."
	cargo build
	@echo "Running Playwright tests..."
	npm --prefix tests/browser ci
	npm --prefix tests/browser test

test-clients: ## Send traffic with curl, Python, Node, Java, Go and browsers (Linux)
	cargo build
	python tests/client_tests.py

FUZZ_SECONDS ?= 60
fuzz: ## Fuzz the parsers for FUZZ_SECONDS each (Linux; needs nightly Rust and cargo-fuzz)
	mkdir -p fuzz/corpus
	cp -r fuzz/seeds/. fuzz/corpus
	cargo +nightly fuzz build
	cargo +nightly fuzz list | xargs -P 4 -I{} cargo +nightly fuzz run {} -- -max_total_time=$(FUZZ_SECONDS) -timeout=10

BASE ?= origin/master
# Some changes make data endless. On Linux, tests that collect it fail at 4 GB.
mutants: export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER = prlimit --as=4294967296
mutants: ## Break the code changed since BASE, and list what no test notices (needs cargo-mutants)
	mkdir -p target
	git diff $(BASE)... > target/changes.diff
	cargo mutants --in-diff target/changes.diff -o target

lint: ## Run Clippy (warnings as errors) and compile the fuzz targets
	cargo clippy --all-targets --all-features -- -D warnings
	cargo check --manifest-path fuzz/Cargo.toml

check: fmt lint test audit ## fmt + lint + test + audit (full pre-release check)

soak-test: build-release ## Baseline latency + sustained-load/memory-ceiling check (see docs/performance.md)
	bash scripts/soak-test.sh

# ── Housekeeping ──────────────────────────────────────────────────────────────

clean: ## Remove build artifacts
	cargo clean
