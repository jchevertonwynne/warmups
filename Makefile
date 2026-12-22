ADDR ?= 0.0.0.0:8097

.PHONY: run test check lint fmt help

help:
	@echo "make run   - run locally on $(ADDR)"
	@echo "make check - everything CI runs: rustfmt, clippy, tests"
	@echo "make lint  - cargo clippy, warnings as errors"
	@echo "make test  - cargo test"
	@echo "make fmt   - cargo fmt"

run:
	cargo run -- --addr $(ADDR) --dev-user dev@localhost

test:
	cargo test --locked

# Mirrors the CI workflow, so a green 'make check' locally means a green CI.
check:
	cargo fmt --check
	$(MAKE) lint
	$(MAKE) test

fmt:
	cargo fmt

lint:
	cargo clippy --locked --all-targets -- -D warnings
