# Modified in OxMCP.
CARGO ?= cargo
UNAME := $(shell uname -s)
.PHONY: fmt lint test test-live preflight kani build-release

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

RELEASE_PACKAGES = $(shell cat scripts/release-packages)
RELEASE_FLAGS = --locked
build-release:
ifeq ($(UNAME),Darwin)
	$(CARGO) build --release $(RELEASE_FLAGS) $(addprefix -p ,$(filter-out oxmcp-tool,$(RELEASE_PACKAGES)))
	# Remove unused TLS frameworks from the short-lived helper only.
	CARGO_PROFILE_RELEASE_LTO=thin $(CARGO) rustc --release $(RELEASE_FLAGS) -p oxmcp-tool --bin oxmcp-tool -- -C link-arg=-Wl,-dead_strip_dylibs
else
	$(CARGO) build --release $(RELEASE_FLAGS) $(addprefix -p ,$(RELEASE_PACKAGES))
endif
