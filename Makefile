# Developer shortcuts. Needs GNU make; release and docker-* need docker.
SHELL := /bin/sh
.DEFAULT_GOAL := help

CARGO ?= cargo
DOCKER ?= docker
# Arguments for `make run` and `make install`.
ARGS ?=
# Where the docker-* targets put the binary.
OUT ?= dist/out
# What `make release` builds: any of linux-x86_64 linux-aarch64
# windows-x86_64 windows-aarch64, or linux, windows, x86_64, aarch64 for two
# of them. Empty builds all four.
TARGETS ?=
# The languages `make demo-gif` films: en writes docs/demo.gif, ko
# docs/demo.ko.gif.
DEMO_LANGS ?= en ko
# The commit the info window shows for the docker-* targets.
COMMIT := $(shell git rev-parse --short HEAD 2>/dev/null || echo unknown)

DOCKER_TARGETS := docker-linux-x86_64 docker-linux-aarch64 \
	docker-windows-x86_64 docker-windows-aarch64

.PHONY: help build test check fmt run install release release-linux \
	release-windows $(DOCKER_TARGETS) docker-linux docker-windows icons \
	demo-gif clean

help:
	@echo "usage: make [target] [ARGS=...] [TARGETS=...]"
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
	@echo "  release          the Linux and Windows archives for x86_64 and"
	@echo "                   aarch64 in dist/ (docker); TARGETS=... picks"
	@echo "                   some (e.g. make release TARGETS=linux-aarch64)"
	@echo "  release-linux    the two Linux archives only"
	@echo "  release-windows  the two Windows archives only"
	@echo "  docker-linux-x86_64, docker-linux-aarch64,"
	@echo "  docker-windows-x86_64, docker-windows-aarch64"
	@echo "                   only that binary, into $(OUT)/ (docker)"
	@echo "  docker-linux     same as docker-linux-x86_64"
	@echo "  docker-windows   same as docker-windows-x86_64"
	@echo "  icons            redraw contrib/synergy-middle.ico"
	@echo "  demo-gif         build, then film docs/demo.gif (English) and"
	@echo "                   docs/demo.ko.gif (Korean) in a throwaway"
	@echo "                   Ubuntu 26.04 GNOME container (docker);"
	@echo "                   DEMO_LANGS=ko films that one only"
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
	./scripts/build-release.sh $(TARGETS)

release-linux:
	./scripts/build-release.sh linux

release-windows:
	./scripts/build-release.sh windows

$(DOCKER_TARGETS):
	$(DOCKER) build --build-arg SYNERGY_MIDDLE_COMMIT=$(COMMIT) --target $(@:docker-%=%) -o $(OUT) .

docker-linux: docker-linux-x86_64

docker-windows: docker-windows-x86_64

icons:
	$(CARGO) run --example make_icons -- contrib/synergy-middle.ico

demo-gif: build
	for l in $(DEMO_LANGS); do \
		gif=docs/demo.gif; [ "$$l" = en ] || gif=docs/demo.$$l.gif; \
		DEMO_LANG=$$l scripts/demo-gif/record.sh target/release/synergy-middle "$$gif" || exit 1; \
	done

clean:
	$(CARGO) clean
