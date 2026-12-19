# Modified in OxMCP.
CARGO ?= cargo
UNAME := $(shell uname -s)
.PHONY: fmt lint test test-live preflight kani

fmt: ; $(CARGO) fmt --all -- --check
lint: ; $(CARGO) clippy --workspace --all-targets --locked -- -D warnings
test: ; $(CARGO) test --workspace --locked
kani:
	$(CARGO) kani -p oxmcp-ioctl --lib --harness protocol::proofs
	$(CARGO) kani -p oxmcp-vfs --lib --harness supervisor::proofs
test-live:
ifeq ($(UNAME),Linux)
	$(CARGO) test --locked -p oxmcp --test linux_mount -- --ignored
else ifeq ($(UNAME),Darwin)
	$(CARGO) test --locked -p oxmcp --test macos_mount -- --ignored
endif
preflight: fmt lint test test-live
