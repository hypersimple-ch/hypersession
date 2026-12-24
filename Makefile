PREFIX ?= $(HOME)/.local
BINDIR ?= $(PREFIX)/bin
BINARY := hypersession

.PHONY: build install update

build:
	cargo build --release -p hypersession-cli

install: build
	mkdir -p "$(BINDIR)"
	install -m 0755 target/release/$(BINARY) "$(BINDIR)/$(BINARY).tmp"
	mv -f "$(BINDIR)/$(BINARY).tmp" "$(BINDIR)/$(BINARY)"

update: install
