lint:: lint-rust fmt-rust lint-hakari
clean:: clean-rust clean-node clean-report
build:: build-rust

CARGO_BIN_DIR ?= .bin
NEXTEST_BIN = $(CARGO_BIN_DIR)/cargo-nextest
NEXTEST_VERSION ?= 0.9.133
GRCOV_VERSION ?= v0.10.7
GRCOV_BIN = $(CARGO_BIN_DIR)/grcov
HAKARI_VERSION ?= 0.9.39
HAKARI_SHA256_LINUX_AMD64 ?= 699a3193a9bd1a8d914b970d3f50f3385f24fbd8b1294d0c0ff31fbe7c2c9f48
HAKARI_SHA256_LINUX_ARM64 ?= c92f6c556e84f00da1ea0a26217eea5be3d701f1ee9d24a04066a46b65886fbc
HAKARI_SHA256_DARWIN ?= c1f84026b805cc7fb31c271e8b0720abadb8d9416d126c76d6fc50a2a147d7f9
HAKARI_BIN = $(CARGO_BIN_DIR)/cargo-hakari-$(HAKARI_VERSION)-$(if $(filter true,$(ENABLE_DOCKER)),docker,native)
HAKARI = $(if $(filter true,$(AURA_AUTO_DOWNLOAD)),$(HAKARI_BIN),cargo hakari)
CARGO_HACK_VERSION ?= 0.6.47
CARGO_HACK_SHA256_LINUX_AMD64 ?= 945daf11612057cb33e855aaabc1ff45a7096e2f25789fe8cea1f50c5881855f
CARGO_HACK_SHA256_LINUX_ARM64 ?= 35689a4b7a8ef4ac0d7ff2db7e18e2b14ce8a502fc392da419c9b1a7caed97e3
CARGO_HACK_SHA256_DARWIN ?= d47047052faa6fc7c8d1673e5206e548aa495d48226a9ebdd2bc498854958f33
CARGO_HACK_BIN = $(CARGO_BIN_DIR)/cargo-hack-$(CARGO_HACK_VERSION)-$(if $(filter true,$(ENABLE_DOCKER)),docker,native)
CARGO_HACK = $(if $(filter true,$(AURA_AUTO_DOWNLOAD)),$(CARGO_HACK_BIN) hack,cargo hack)
PATH := $(CARGO_BIN_DIR):$(PATH)
AURA_RELEASE :=

$(CARGO_BIN_DIR):
	@mkdir -p $(@)

$(REPORT_DIR):
	@mkdir -p $(@)

.PHONY:build-rust
build-rust: $(DOCKER_ENV) ## Build all rust targets
	$(RUN) cargo build --workspace $(if $(AURA_RELEASE),--release,) $(if $(IS_CI),--quiet,)

COVERAGE_RUSTFLAGS := --allow=warnings -Cinstrument-coverage
NEXTEST_ARGS := --workspace --all-targets --features integration

.PHONY:build-coverage
build-coverage: $(DOCKER_ENV) $(NEXTEST_BIN) $(REPORT_DIR) ## Build every target with coverage instrumentation
	@# Built through nextest itself rather than cargo build: cargo build
	@# compiles a workspace proc-macro as a root target with debuginfo, while
	@# the test build nextest runs needs it only as a dependency, built
	@# without, so the two disagree on aura-telemetry-derive and everything
	@# depending on it. Flags and features match the cook-debug recipe.
	@# Instrumented proc-macros and build scripts write profiles while rustc
	@# runs them; those go to a bounded pool under the target dir, not into
	@# the coverage report.
	@date +'build-coverage started %T'
	RUSTFLAGS="$(COVERAGE_RUSTFLAGS)" \
		LLVM_PROFILE_FILE=$(abspath $(TARGET_DIR))/build-profraw/build-%4m.profraw \
		cargo nextest run $(NEXTEST_ARGS) --no-run --frozen

.PHONY:coverage
coverage: $(DOCKER_ENV) $(REPORT_DIR) $(GRCOV_BIN) ## Run the local test suite with code coverage
	@date +'coverage started %T'
	-$(MAKE) debug-PROJECT_ROOT
	$(MAKE) build-coverage
	@# nextest runs every test in its own process; %8m merges the processes
	@# of one test binary into at most eight profiles instead of one each.
	export RUSTFLAGS="$(COVERAGE_RUSTFLAGS)"; \
		export LLVM_PROFILE_FILE=$(PROJECT_ROOT)/$(COVERAGE_DIR)/profile-%8m.profraw; \
		$(MAKE) nextest || touch $(TARGET_DIR)/.nextest-failed
	@echo "Coverage input: $$(ls $(COVERAGE_DIR)/*.profraw 2>/dev/null | wc -l) profraw files, $$(du -ch $(COVERAGE_DIR)/*.profraw 2>/dev/null | tail -1 | cut -f1)"
	started=$$(date +%s); \
	$(RUN) grcov $(COVERAGE_DIR) . \
		--binary-path $(TARGET_DIR)/debug \
		--ignore-not-existing \
		--keep-only 'crates/**' \
		--ignore '/*' \
		--ignore '/usr/local/cargo/**' \
		--ignore '*_test.rs' \
		--output-types cobertura,html \
		--output-path $(REPORT_DIR) \
		--llvm \
		--branch \
		--source-dir . \
		|| touch $(TARGET_DIR)/.grcov-failed; \
	echo "grcov took $$(( $$(date +%s) - started ))s"

	@# Hit/miss/non-cacheable counters land in the lane log when the
	@# coverage compile ran through sccache.
	-@if [ -n "$(RUSTC_WORKSPACE_WRAPPER)" ] || [ -n "$(RUSTC_WRAPPER)" ]; then \
		sccache --show-stats || true; \
	fi
	@if [ -f $(TARGET_DIR)/.nextest-failed ] || [ -f $(TARGET_DIR)/.grcov-failed ]; then \
		rm -f $(TARGET_DIR)/.nextest-failed $(TARGET_DIR)/.grcov-failed; \
		exit 1; \
	fi

.PHONY:nextest
nextest: $(DOCKER_ENV) $(NEXTEST_BIN) $(REPORT_DIR)
	$(RUN) cargo nextest run $(NEXTEST_ARGS) $(if $(IS_CI),-P ci,)

.PHONY:test-loom
test-loom: $(DOCKER_ENV) ## Run the loom interleaving models (not part of `test`; they explore, so they are slow)
	$(RUN) env RUSTFLAGS="--cfg aura_loom" cargo test -p aura-web-server --lib loom_

.PHONY:lint-rust
lint-rust: | $(DOCKER_ENV) $(REPORT_DIR)  ## lint rust code via clippy
	$(RUN) cargo clippy $(if $(IS_CI),-q,) --all-targets --all-features $(if $(IS_CI),--message-format=json,) -- -D warnings $(if $(IS_CI),> $(REPORT_DIR)/clippy.json,)

.PHONY:build-rust-ci
build-rust-ci: ## Build every target inside the CI test container (needs `make test-integration-up` first)
	@# Paired with the in-container timestamps, this shows how long the
	@# exec and make startup take before cargo runs.
	@date +'build-rust-ci exec at %T'
	$(TEST_CI_EXEC) make build-coverage

.PHONY:lint-rust-ci
lint-rust-ci: | $(REPORT_DIR)  ## lint rust code via clippy inside the CI test container (needs `make test-integration-up` first)
	@# The image's RUSTFLAGS and the build's feature set keep the build
	@# scripts and proc-macros shared with build-rust-ci.
	$(TEST_CI_EXEC) cargo clippy -q --workspace --all-targets --features integration --message-format=json -- -D warnings > $(REPORT_DIR)/clippy.json

.PHONY: check-cli-http-only
check-cli-http-only: $(DOCKER_ENV) ## Verify the HTTP-only (no-default-features) aura-cli still builds
	$(RUN) cargo clippy -p aura-cli --no-default-features --all-targets -- -D warnings
	$(RUN) cargo test -p aura-cli --no-default-features

# Test-suite switches, not code paths: every one only gates test files.
FEATURE_CHECK_SKIP := integration integration-stdio integration-a2a \
	integration-streaming integration-header-forwarding integration-mcp \
	integration-events integration-cancellation integration-progress \
	integration-vector integration-orchestration integration-orchestration-sre \
	integration-scratchpad integration-session-store \
	integration-hitl-header-forwarding

# Runs on a copy of the tree (scripts/check-features.sh): --no-dev-deps
# rewrites each Cargo.toml while it runs.
.PHONY: check-features
check-features: $(DOCKER_ENV) $(CARGO_HACK_BIN) ## Check every package builds under each combination of its features
	$(RUN) scripts/check-features.sh $(TARGET_DIR)/check-features \
		$(CARGO_HACK) check --workspace --feature-powerset --no-dev-deps \
		--exclude-features "$(FEATURE_CHECK_SKIP)"

.PHONY: update-lockfile
# cargo update only re-resolves Cargo.lock and never compiles, so strip any
# sccache wrapper the CI env injects: the S3-backed cache would demand AWS
# creds this step lacks and time out on the IMDS fallback.
update-lockfile: $(DOCKER_ENV) ## Regenerate Cargo.lock after version changes
	$(RUN) env -u RUSTC_WRAPPER -u RUSTC_WORKSPACE_WRAPPER cargo update --quiet --workspace

# hakari reads the dependency graph and never compiles, so it strips the
# sccache wrapper for the same reason as update-lockfile.
.PHONY:hakari
hakari: $(DOCKER_ENV) $(HAKARI_BIN) ## Regenerate crates/workspace-hack after a dependency or feature change
	$(RUN) env -u RUSTC_WRAPPER -u RUSTC_WORKSPACE_WRAPPER $(HAKARI) generate
	$(RUN) env -u RUSTC_WRAPPER -u RUSTC_WORKSPACE_WRAPPER $(HAKARI) manage-deps --yes

.PHONY:lint-hakari
lint-hakari: $(DOCKER_ENV) $(HAKARI_BIN) ## Fail when crates/workspace-hack is out of date
	@# hakari's own metadata call would rewrite a stale Cargo.lock, so the
	@# lock is checked first.
	$(RUN) env -u RUSTC_WRAPPER -u RUSTC_WORKSPACE_WRAPPER cargo metadata --locked --format-version 1 > /dev/null
	$(RUN) env -u RUSTC_WRAPPER -u RUSTC_WORKSPACE_WRAPPER $(HAKARI) generate --diff
	$(RUN) env -u RUSTC_WRAPPER -u RUSTC_WORKSPACE_WRAPPER $(HAKARI) manage-deps --dry-run

.PHONY:clean-rust
clean-rust: ## Clean up rust build artifacts
	$(RUN_NO_ENV) cargo clean

clean:: clean-toolchain-cache
.PHONY:clean-toolchain-cache
clean-toolchain-cache: ## Remove the workspace-scoped cargo and rustup homes
	$(RUN_NO_ENV) rm -rf .cargo .rustup

.PHONY:clean-report
clean-report:  ## Clear out the report directory
	$(RUN_NO_ENV) rm  -rf $(COVERAGE_DIR)/*

.PHONY:clean-profile
clean-profile: ## Clean artifacts left over from profiling
	$(RUN_NO_ENV) rm -rf $(COVERAGE_DIR)/*.profraw

.PHONY:clean-bin
clean-bin: $(DOCKER_ENV) ## Cleanup the binaries added by aura
	$(RUN_NO_ENV) rm -f $(NEXTEST_BIN) $(GRCOV_BIN) $(CARGO_BIN_DIR)/cargo-hakari-* $(CARGO_BIN_DIR)/cargo-hack-*

.PHONY:fmt-rust
fmt-rust:: $(REPORT_DIR)                 ## Format code with rustfmt
	$(RUN_NO_ENV) cargo +nightly fmt --all $(if $(IS_CI),-- --emit checkstyle > $(REPORT_DIR)/fmt.tmp,)
	@if [ "$(IS_CI)" ]; then \
		REPO_ROOT=$$($(RUN_NO_ENV) pwd); \
		echo '<?xml version="1.0" encoding="utf-8"?><checkstyle version="4.3">' > $(REPORT_DIR)/rustfmt.xml; \
		sed 's/></>\n</g' $(REPORT_DIR)/fmt.tmp | grep -E '^<(file|error|/file)' >> $(REPORT_DIR)/rustfmt.xml || true; \
		echo '</checkstyle>' >> $(REPORT_DIR)/rustfmt.xml; \
		sed -i.bak "s|name=\"$$REPO_ROOT/|name=\"|g" $(REPORT_DIR)/rustfmt.xml; \
		rm -f $(REPORT_DIR)/rustfmt.xml.bak; \
	fi

$(DIST_DIR):
	@mkdir -p $(@)

# Cargo build profile for the packaged binaries: "release" or "debug". Selects
# both the cargo flag and the target/ output subdirectory cargo writes to.
PROFILE ?= release
ifeq ($(filter $(PROFILE),release debug),)
$(error PROFILE must be 'release' or 'debug' (got '$(PROFILE)'))
endif
CARGO_PROFILE_FLAG := $(if $(filter release,$(PROFILE)),--release,)

# Shell snippet that aborts unless the build host matches $(1)=uname -s and
# $(2)=uname -m ($(2) empty = any arch). Inlined into a build's bash -c so the
# check runs against the same context that compiles.
require_host = os=\$$(uname -s); arch=\$$(uname -m); if [ \$$os != $(1) ]$(if $(2), || [ \$$arch != $(2) ],); then echo error: $@ must be built on $(1)$(if $(2), $(2),), build host is \$$os \$$arch >&2; exit 1; fi;

# Linux target triples. cargo-zigbuild links these with zig, so both build from
# any Linux host arch — no matching cross-gcc toolchain required.
LINUX_AMD64_TARGET := x86_64-unknown-linux-gnu
LINUX_ARM64_TARGET := aarch64-unknown-linux-gnu

.PHONY: build-binary-linux-amd64
build-binary-linux-amd64: $(DIST_DIR) $(DOCKER_ENV) ## Build binaries for linux/amd64 (PROFILE=release|debug)
	$(RUN) bash -c "\
		$(call require_host,Linux,) \
		rustup target add $(LINUX_AMD64_TARGET) 2>/dev/null; \
		cargo zigbuild $(CARGO_PROFILE_FLAG) --target $(LINUX_AMD64_TARGET) --bin aura-web-server && \
		cargo zigbuild $(CARGO_PROFILE_FLAG) --target $(LINUX_AMD64_TARGET) -p aura-cli --bin aura; \
		rc=\$$?; \
		if [ -n \"\$$RUSTC_WRAPPER\" ]; then sccache --show-stats || true; fi; \
		exit \$$rc"
	cp target/$(LINUX_AMD64_TARGET)/$(PROFILE)/aura-web-server $(DIST_DIR)/aura-web-server-linux-amd64
	cp target/$(LINUX_AMD64_TARGET)/$(PROFILE)/aura $(DIST_DIR)/aura-linux-amd64

.PHONY: build-binary-linux-arm64
build-binary-linux-arm64: $(DIST_DIR) $(DOCKER_ENV) ## Build binaries for linux/arm64 (PROFILE=release|debug)
	$(RUN) bash -c "\
		$(call require_host,Linux,) \
		rustup target add $(LINUX_ARM64_TARGET) 2>/dev/null; \
		cargo zigbuild $(CARGO_PROFILE_FLAG) --target $(LINUX_ARM64_TARGET) --bin aura-web-server && \
		cargo zigbuild $(CARGO_PROFILE_FLAG) --target $(LINUX_ARM64_TARGET) -p aura-cli --bin aura; \
		rc=\$$?; \
		if [ -n \"\$$RUSTC_WRAPPER\" ]; then sccache --show-stats || true; fi; \
		exit \$$rc"
	cp target/$(LINUX_ARM64_TARGET)/$(PROFILE)/aura-web-server $(DIST_DIR)/aura-web-server-linux-arm64
	cp target/$(LINUX_ARM64_TARGET)/$(PROFILE)/aura $(DIST_DIR)/aura-linux-arm64

.PHONY: build-binary-darwin-amd64
build-binary-darwin-amd64: $(DIST_DIR) $(DOCKER_ENV) ## Build binaries for darwin/amd64 (PROFILE=release|debug)
	$(RUN) bash -c "\
		$(call require_host,Darwin,) \
		rustup target add x86_64-apple-darwin 2>/dev/null; \
		cargo build $(CARGO_PROFILE_FLAG) --target x86_64-apple-darwin --bin aura-web-server && \
		cargo build $(CARGO_PROFILE_FLAG) --target x86_64-apple-darwin -p aura-cli --bin aura; \
		rc=\$$?; \
		if [ -n \"\$$RUSTC_WRAPPER\" ]; then sccache --show-stats || true; fi; \
		exit \$$rc"
	cp target/x86_64-apple-darwin/$(PROFILE)/aura-web-server $(DIST_DIR)/aura-web-server-darwin-amd64
	cp target/x86_64-apple-darwin/$(PROFILE)/aura $(DIST_DIR)/aura-darwin-amd64

.PHONY: build-binary-darwin-arm64
build-binary-darwin-arm64: $(DIST_DIR) $(DOCKER_ENV) ## Build binaries for darwin/arm64 (PROFILE=release|debug)
	$(RUN) bash -c "\
		$(call require_host,Darwin,) \
		rustup target add aarch64-apple-darwin 2>/dev/null; \
		cargo build $(CARGO_PROFILE_FLAG) --target aarch64-apple-darwin --bin aura-web-server && \
		cargo build $(CARGO_PROFILE_FLAG) --target aarch64-apple-darwin -p aura-cli --bin aura; \
		rc=\$$?; \
		if [ -n \"\$$RUSTC_WRAPPER\" ]; then sccache --show-stats || true; fi; \
		exit \$$rc"
	cp target/aarch64-apple-darwin/$(PROFILE)/aura-web-server $(DIST_DIR)/aura-web-server-darwin-arm64
	cp target/aarch64-apple-darwin/$(PROFILE)/aura $(DIST_DIR)/aura-darwin-arm64

.PHONY: build-binaries-linux
build-binaries-linux: ## Build binaries for linux (amd64 + arm64, PROFILE=release|debug)
	$(MAKE) build-binary-linux-amd64 build-binary-linux-arm64

.PHONY: build-binaries-darwin
build-binaries-darwin: ## Build binaries for darwin (amd64 + arm64, PROFILE=release|debug)
	$(MAKE) build-binary-darwin-amd64 build-binary-darwin-arm64

# Signing identity and notarytool credentials for the darwin binaries.
# Supply on the make command line or via the environment. CODESIGN_IDENTITY is
# the SHA-1 hash of the Developer ID Application certificate in the keychain.
CODESIGN_IDENTITY ?=
NOTARY_APPLE_ID ?=
NOTARY_PASSWORD ?=
NOTARY_TEAM_ID ?=

# The darwin binaries produced by build-release-binaries-darwin.
DARWIN_RELEASE_BINARIES := \
	aura-darwin-amd64 aura-web-server-darwin-amd64 \
	aura-darwin-arm64 aura-web-server-darwin-arm64

.PHONY: sign-release-binaries-darwin
sign-release-binaries-darwin: $(DIST_DIR) $(DOCKER_ENV) ## Codesign and notarize the darwin release binaries (requires CODESIGN_IDENTITY, NOTARY_APPLE_ID, NOTARY_PASSWORD, NOTARY_TEAM_ID)
	@[ -n "$(CODESIGN_IDENTITY)" ] || { echo "error: CODESIGN_IDENTITY is required" >&2; exit 1; }
	@[ -n "$(NOTARY_APPLE_ID)" ] || { echo "error: NOTARY_APPLE_ID is required" >&2; exit 1; }
	@[ -n "$(NOTARY_PASSWORD)" ] || { echo "error: NOTARY_PASSWORD is required" >&2; exit 1; }
	@[ -n "$(NOTARY_TEAM_ID)" ] || { echo "error: NOTARY_TEAM_ID is required" >&2; exit 1; }
	$(RUN) bash -c "\
		$(call require_host,Darwin,) \
		set -eo pipefail; \
		cd $(DIST_DIR) && for bin in $(DARWIN_RELEASE_BINARIES); do \
			echo signing \$$bin; \
			codesign --force --timestamp --options runtime --sign '$(CODESIGN_IDENTITY)' \$$bin; \
			echo notarizing \$$bin; \
			ditto -c -k \$$bin \$$bin.zip; \
			xcrun notarytool submit \$$bin.zip --apple-id '$(NOTARY_APPLE_ID)' --password '$(NOTARY_PASSWORD)' --team-id '$(NOTARY_TEAM_ID)' --wait 2>&1 | tee \$$bin.notary.log; \
			grep -q 'status: Accepted' \$$bin.notary.log || { echo error: notarization not accepted for \$$bin >&2; exit 1; }; \
			rm -f \$$bin.zip \$$bin.notary.log; \
		done"

.PHONY: build-checksums
build-checksums: ## Write sha256 checksums for the release artifacts (binaries + any packages) in dist
	@# The *.deb/*.rpm globs overlap aura-* (nfpm's rpm and web-server package
	@# names also start with "aura-"), so sort -u is load-bearing: it collapses
	@# the duplicate matches before hashing.
	@cd $(DIST_DIR) && \
		files=$$(ls aura-* *.deb *.rpm 2>/dev/null | sort -u); \
		[ -n "$$files" ] || { echo "error: no release artifacts found in $(DIST_DIR)" >&2; exit 1; }; \
		printf '%s\n' "$$files" | xargs sha256sum > checksums.txt

# ARCHS and PACKAGERS reach the script through env, which $(RUN) does not carry
# into the container on its own.
.PHONY: build-packages
build-packages: $(DIST_DIR) $(DOCKER_ENV) ## Build .deb/.rpm packages from the linux binaries in dist (PACKAGE_VERSION overrides the version)
	$(RUN) env ARCHS="$(ARCHS)" PACKAGERS="$(PACKAGERS)" ./scripts/build-packages.sh $(PACKAGE_VERSION)

.PHONY: publish-packages
publish-packages: $(DOCKER_ENV) ## Publish the .deb/.rpm packages in dist to Cloudsmith (requires CLOUDSMITH_API_KEY)
	$(RUN) env PACKAGERS="$(PACKAGERS)" ./scripts/publish-packages.sh

# Every binary a complete release must contain, across all platforms.
EXPECTED_BINARIES := \
	aura-linux-amd64 aura-web-server-linux-amd64 \
	aura-linux-arm64 aura-web-server-linux-arm64 \
	aura-darwin-amd64 aura-web-server-darwin-amd64 \
	aura-darwin-arm64 aura-web-server-darwin-arm64

.PHONY: verify-binaries
verify-binaries: $(DOCKER_ENV) ## Verify every expected binary is present, then smoke-test the runnable pair
	@cd $(DIST_DIR) && \
	for f in $(EXPECTED_BINARIES); do \
		[ -f "$$f" ] || { echo "error: missing binary: $$f" >&2; exit 1; }; \
	done
	@# Execution smoke for the pair the runner container can actually run;
	@# cross-arch artifacts are covered by presence only. The chmod restores
	@# the executable bit, which stash/unstash can drop.
	@if [ "$(ENABLE_DOCKER)" = "true" ]; then \
		chmod +x $(DIST_DIR)/aura-linux-amd64 $(DIST_DIR)/aura-web-server-linux-amd64 && \
		$(RUN) ./dist/aura-linux-amd64 --version && \
		$(RUN) ./dist/aura-web-server-linux-amd64 --version; \
	else \
		echo "skipping execution smoke: runner container disabled"; \
	fi

.PHONY: release-artifacts
release-artifacts: ## Assemble a complete release in dist/: verify binaries, build packages, write checksums
	$(MAKE) verify-binaries
	$(MAKE) build-packages
	$(MAKE) build-checksums

clean:: clean-dist

.PHONY: clean-dist
clean-dist:
	rm -rf $(DIST_DIR)

$(NEXTEST_BIN): $(CARGO_BIN_DIR)
	@if [ "$(AURA_AUTO_DOWNLOAD)" != "true" ]; then \
		exit 0; \
	fi; \
	echo "Setting up cargo-nextest in $(CARGO_BIN_DIR)"; \
	case "$$(uname -s)" in \
		Darwin) plat="mac";; \
		Linux) \
			case "$$(uname -m)" in \
				aarch64|arm64) plat="linux-arm";; \
				*) plat="linux";; \
			esac;; \
		*) echo "Unsupported platform"; exit 1;; \
	esac; \
	echo "Downloading for $$plat"; \
	curl -LsSf "https://get.nexte.st/$(NEXTEST_VERSION)/$$plat" | tar zxf - -C $(CARGO_BIN_DIR); \
	chmod +x $@; \
	touch $@

$(GRCOV_BIN): | $(CARGO_BIN_DIR)
	@if [ "$(AURA_AUTO_DOWNLOAD)" != "true" ]; then \
		exit 0; \
	fi; \
	echo "Setting up grcov"; \
	case "$$(uname -s)" in \
		Darwin) \
			case "$$(uname -m)" in \
				aarch64|arm64) target="aarch64-apple-darwin";; \
				x86_64) target="x86_64-apple-darwin";; \
				*) target="x86_64-apple-darwin";; \
			esac;; \
		Linux) \
			case "$$(uname -m)" in \
				aarch64|arm64) target="aarch64-unknown-linux-gnu";; \
				x86_64) \
					if ldd $$(which ls) | grep -q musl; then \
						target="x86_64-unknown-linux-musl"; \
					else \
						target="x86_64-unknown-linux-gnu"; \
					fi;; \
				*) target="x86_64-unknown-linux-gnu";; \
			esac;; \
		*) echo "Unsupported platform"; exit 1;; \
	esac; \
	echo "Downloading for $$target"; \
	curl -LsSf "https://github.com/mozilla/grcov/releases/download/$(GRCOV_VERSION)/grcov-$$target.tar.bz2" | tar xjf - -C $(CARGO_BIN_DIR); \
	chmod +x "$@"; \
	touch "$@"

# The install runs where the binary will run, through $(RUN_NO_ENV), and the
# file name separates native from container binaries.
$(HAKARI_BIN): | $(CARGO_BIN_DIR)
	@if [ "$(AURA_AUTO_DOWNLOAD)" = "true" ]; then \
		$(RUN_NO_ENV) sh scripts/install-cargo-tool.sh cargo-hakari \
			"https://github.com/guppy-rs/guppy/releases/download/cargo-hakari-$(HAKARI_VERSION)/cargo-hakari-$(HAKARI_VERSION)-{target}.tar.gz" $@ \
			$(HAKARI_SHA256_LINUX_AMD64) $(HAKARI_SHA256_LINUX_ARM64) $(HAKARI_SHA256_DARWIN); \
	fi

$(CARGO_HACK_BIN): | $(CARGO_BIN_DIR)
	@if [ "$(AURA_AUTO_DOWNLOAD)" = "true" ]; then \
		$(RUN_NO_ENV) sh scripts/install-cargo-tool.sh cargo-hack \
			"https://github.com/taiki-e/cargo-hack/releases/download/v$(CARGO_HACK_VERSION)/cargo-hack-{target}.tar.gz" $@ \
			$(CARGO_HACK_SHA256_LINUX_AMD64) $(CARGO_HACK_SHA256_LINUX_ARM64) $(CARGO_HACK_SHA256_DARWIN); \
	fi
