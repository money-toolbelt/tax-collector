BIN := taxc
CARGO ?= cargo

.PHONY: verify fmt fmt-check clippy lint test build release install smoke clean

# The CI gate (.github/workflows/ci.yml runs `make verify`).
verify: fmt-check clippy test smoke

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

clippy lint:
	$(CARGO) clippy --all-targets --locked -- -D warnings

test:
	$(CARGO) test --all --locked

# Where cargo puts binaries: `target/` unless CARGO_TARGET_DIR says otherwise.
TARGET_DIR = $${CARGO_TARGET_DIR:-target}

build: SIGN_TARGET = $(TARGET_DIR)/debug/$(BIN)
build:
	$(CARGO) build --locked
	@$(SIGN)

release: SIGN_TARGET = $(TARGET_DIR)/release/$(BIN)
release:
	$(CARGO) build --release --locked
	@$(SIGN)

install: SIGN_TARGET = $${CARGO_INSTALL_ROOT:-$$HOME/.cargo}/bin/$(BIN)
install:
	$(CARGO) install --path . --force --locked
	@$(SIGN)

# The built binary answers the commands that read no Keychain and reach no
# network, in a home of its own inside the target folder, with a Keychain
# service no real sign-in uses.
SMOKE_ENV = HOME=$(TARGET_DIR)/smoke-home XDG_CONFIG_HOME=$(TARGET_DIR)/smoke-home/config \
	TAXC_KEYCHAIN_SERVICE=piekstra.taxc.hermetic-tests TAXC_KEYCHAIN_WAIT=0
smoke:
	$(CARGO) build --locked
	mkdir -p $(TARGET_DIR)/smoke-home
	$(SMOKE_ENV) $(TARGET_DIR)/debug/$(BIN) info --json >/dev/null
	$(SMOKE_ENV) $(TARGET_DIR)/debug/$(BIN) --json drive profiles list >/dev/null
	@echo "smoke: ok"

clean:
	$(CARGO) clean -p tax-collector

# A stable code signature, so a Keychain "Always Allow" is asked once per
# build rather than on every run (cli-common scripts/dev-sign.sh).
define SIGN
if [ -x "$$HOME/Dev/cli-common/scripts/dev-sign.sh" ]; then \
	"$$HOME/Dev/cli-common/scripts/dev-sign.sh" "$(SIGN_TARGET)"; \
else echo "cli-common/scripts/dev-sign.sh not found: $(SIGN_TARGET) left ad-hoc signed"; fi
endef
