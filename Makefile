ADDR ?= 127.0.0.1:8097

.PHONY: run run-accounts test check lint fmt help

help:
	@echo "make run   - run locally on $(ADDR), with nobody signed in"
	@echo "make run-accounts - the same, signing in with 'make run' in the accounts repo"
	@echo "make check - everything CI runs: rustfmt, clippy, tests"
	@echo "make lint  - cargo clippy, warnings as errors"
	@echo "make test  - cargo test"
	@echo "make fmt   - cargo fmt"

run:
	cargo run -- --addr $(ADDR) --no-accounts

# The token is the one the accounts repo's dev-apps.json has the hash of.
run-accounts:
	mkdir -p target/dev && printf warmups-dev-token > target/dev/accounts-token
	PUBLIC_URL=http://localhost:8097 ACCOUNTS_URL=http://localhost:8098 \
	ACCOUNTS_API_URL=http://127.0.0.1:8099 ACCOUNTS_TOKEN_FILE=target/dev/accounts-token \
		cargo run -- --addr 127.0.0.1:8097 --pprof-addr 127.0.0.1:6061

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
