VERSION ?= dev
DIST_DIR ?= dist
BIN_DIR := $(DIST_DIR)/bin
STAGE_DIR := $(DIST_DIR)/stage
ARCHIVE := glkvm-mcp-suite-$(VERSION)-aarch64.tar.gz

.PHONY: test lint dist-tarball clean

test:
	cargo test --workspace

lint:
	cargo fmt --all -- --check
	cargo clippy --workspace --all-targets -- -D warnings

dist-tarball:
	@test -d "$(BIN_DIR)" || (echo "Missing $(BIN_DIR); cross-compile binaries first" && exit 1)
	rm -rf "$(STAGE_DIR)"
	mkdir -p "$(STAGE_DIR)/bin"
	cp "$(BIN_DIR)"/* "$(STAGE_DIR)/bin/"
	chmod +x "$(STAGE_DIR)/bin/"*
	@if [ -d deploy ]; then mkdir -p "$(STAGE_DIR)/deploy" && cp -r deploy/. "$(STAGE_DIR)/deploy/"; fi
	@if [ -d models ]; then mkdir -p "$(STAGE_DIR)/models" && cp -r models/. "$(STAGE_DIR)/models/"; fi
	@if [ -f tests/device-smoke.sh ]; then mkdir -p "$(STAGE_DIR)/tests" && cp tests/device-smoke.sh "$(STAGE_DIR)/tests/"; fi
	tar -C "$(STAGE_DIR)" -czf "$(DIST_DIR)/$(ARCHIVE)" .
	(cd "$(DIST_DIR)" && sha256sum "$(ARCHIVE)" > SHA256SUMS)
	rm -rf "$(STAGE_DIR)"

clean:
	rm -rf "$(DIST_DIR)"
