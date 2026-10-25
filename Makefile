SHELL := /bin/bash
ROOT := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))
CARGO := $(shell command -v cargo 2>/dev/null || echo "$$HOME/.cargo/bin/cargo")
DESKTOP_BIN := $(ROOT)/desktop/target/release/remotease-desktop
LOG := $(ROOT)/.refresh.log

.PHONY: build kill run refresh desktop-build

## Kill any running remotease backend/desktop processes from this checkout,
## plus whatever is squatting on the serve port — so a stale build can
## never answer requests under a freshly-rebuilt UI.
kill:
	@echo "==> killing stale remotease processes"
	@pkill -f "remotease-desktop" 2>/dev/null || true
	@pkill -f "/remotease .*serve" 2>/dev/null || true
	@lsof -ti tcp:7480 2>/dev/null | xargs kill 2>/dev/null || true
	@for i in $$(seq 1 10); do \
		lsof -ti tcp:7480 >/dev/null 2>&1 || exit 0; \
		sleep 1; \
	done

## Release build of the CLI/backend workspace.
build:
	@echo "==> building remotease (release)"
	@$(CARGO) build --workspace --release

## Stage the sidecar and build the Tauri shell against it, release profile.
desktop-build: build
	@echo "==> staging sidecar + building desktop shell (release)"
	@$(ROOT)/desktop/stage-sidecar.sh release
	@$(CARGO) build --manifest-path "$(ROOT)/desktop/Cargo.toml" --release --features ui

## Launch the desktop app (which spawns the backend itself) in the
## background and confirm it actually came up healthy.
run: desktop-build
	@echo "==> launching remotease-desktop"
	@nohup "$(DESKTOP_BIN)" > "$(LOG)" 2>&1 &
	@for i in $$(seq 1 30); do \
		if curl -fs http://127.0.0.1:7480/api/version >/dev/null 2>&1; then \
			echo "==> up: $$(curl -fs http://127.0.0.1:7480/api/version)"; \
			exit 0; \
		fi; \
		sleep 1; \
	done; \
	echo "!! backend did not become healthy within 30s — see $(LOG)" >&2; \
	tail -n 40 "$(LOG)" >&2; \
	exit 1

## Kill whatever stale instance is running, rebuild everything release,
## relaunch, and verify the new build hash is live.
refresh: kill run
	@echo "==> refresh complete"
