# Developer shortcuts. Needs GNU make; release and docker-* need docker.
SHELL := /bin/sh
.DEFAULT_GOAL := help

CARGO ?= cargo
DOCKER ?= docker
# Arguments for `make run` and `make install`.
ARGS ?=
# Where docker-linux and docker-windows put the binary.
OUT ?= dist/out
# The commit the info window shows for docker-linux and docker-windows.
COMMIT := $(shell git rev-parse --short HEAD 2>/dev/null || echo unknown)

.PHONY: help build test check fmt run install release release-linux \
	release-windows docker-linux docker-windows icons clean

help:
	@echo "usage: make [target] [ARGS=...]"
	@echo
	@echo "  help             this list (default)"
	@echo "  build            cargo build --release"
	@echo "  test             cargo test"
	@echo "  check            cargo fmt --check, a build without warnings, and"
	@echo "                   clippy -D warnings when clippy is installed"
	@echo "  fmt              cargo fmt"
	@echo "  run              cargo run --release -- \$$ARGS"
	@echo "                   (e.g. make run ARGS=--settings)"
	@echo "  install          build, then ./install.sh \$$ARGS"
	@echo "                   (e.g. make install ARGS=--systemd)"
	@echo "  release          Linux and Windows archives in dist/ (docker)"
	@echo "  release-linux    the Linux archive only"
	@echo "  release-windows  the Windows archive only"
	@echo "  docker-linux     only the Linux binary, into $(OUT)/ (docker)"
	@echo "  docker-windows   only the Windows binary, into $(OUT)/ (docker)"
	@echo "  icons            redraw contrib/synergy-middle.ico"
	@echo "  clean            cargo clean (dist/ is kept)"

build:
	$(CARGO) build --release

test:
	$(CARGO) test

check:
	$(CARGO) fmt --check
	@echo "$(CARGO) build --all-targets"
	@out=$$($(CARGO) build --all-targets --color never 2>&1); status=$$?; \
	printf '%s\n' "$$out"; \
	if [ "$$status" -ne 0 ]; then exit "$$status"; fi; \
	if printf '%s\n' "$$out" | grep -q '^warning'; then \
		echo "check: the build printed warnings" >&2; exit 1; \
	fi
	@if $(CARGO) clippy --version >/dev/null 2>&1; then \
		echo "$(CARGO) clippy --all-targets -- -D warnings"; \
		$(CARGO) clippy --all-targets -- -D warnings; \
	else \
		echo "check: clippy is not installed, skipped"; \
	fi

fmt:
	$(CARGO) fmt

run:
	$(CARGO) run --release -- $(ARGS)

install: build
	./install.sh $(ARGS)

release:
	./scripts/build-release.sh

release-linux:
	./scripts/build-release.sh linux

release-windows:
	./scripts/build-release.sh windows

docker-linux:
	$(DOCKER) build --build-arg SYNERGY_MIDDLE_COMMIT=$(COMMIT) --target linux -o $(OUT) .

docker-windows:
	$(DOCKER) build --build-arg SYNERGY_MIDDLE_COMMIT=$(COMMIT) --target windows -o $(OUT) .

icons:
	$(CARGO) run --example make_icons -- contrib/synergy-middle.ico

clean:
	$(CARGO) clean
