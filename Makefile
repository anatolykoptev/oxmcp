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
MACOS_HELPER = $(filter oxmcp-tool,$(RELEASE_PACKAGES))
RELEASE_FLAGS = --locked
build-release:
ifeq ($(UNAME),Darwin)
	$(if $(MACOS_HELPER),,$(error scripts/release-packages must include oxmcp-tool))
	$(CARGO) build --release $(RELEASE_FLAGS) $(addprefix -p ,$(filter-out $(MACOS_HELPER),$(RELEASE_PACKAGES)))
	# Remove unused TLS frameworks from the short-lived helper only.
	CARGO_PROFILE_RELEASE_LTO=thin $(CARGO) rustc --release $(RELEASE_FLAGS) -p $(MACOS_HELPER) --bin $(MACOS_HELPER) -- -C link-arg=-Wl,-dead_strip_dylibs
else
	$(CARGO) build --release $(RELEASE_FLAGS) $(addprefix -p ,$(RELEASE_PACKAGES))
endif
