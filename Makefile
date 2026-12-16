PREFIX ?= /usr/local
BINDIR := $(DESTDIR)$(PREFIX)/bin
UNITDIR := $(DESTDIR)/etc/systemd/system
CONFDIR := $(DESTDIR)/etc/usbflow

.PHONY: all build test check install uninstall clean fmt clippy

all: build

build:
	cargo build --release

test:
	cargo test --workspace

check:
	cargo check --all-targets

fmt:
	cargo fmt --all

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

install: build
	install -d "$(BINDIR)"
	install -m 0755 target/release/usbflow target/release/usbflowd "$(BINDIR)/"
	install -d "$(UNITDIR)"
	install -m 0644 deploy/usbflowd.service "$(UNITDIR)/usbflowd.service"
	install -d -m 0755 "$(CONFDIR)"
	if [ ! -e "$(CONFDIR)/usbflowd.toml" ]; then \
		install -m 0640 deploy/usbflowd.toml.example "$(CONFDIR)/usbflowd.toml"; \
	fi
	@echo
	@echo "Installed. Next:"
	@echo "  1. edit $(CONFDIR)/usbflowd.toml"
	@echo "  2. openssl rand -hex 32 | sudo tee $(CONFDIR)/token >/dev/null"
	@echo "  3. chmod 600 $(CONFDIR)/token"
	@echo "  4. systemctl daemon-reload && systemctl enable --now usbflowd"

uninstall:
	rm -f "$(BINDIR)/usbflow" "$(BINDIR)/usbflowd"
	rm -f "$(UNITDIR)/usbflowd.service"
	@echo "Config kept in $(CONFDIR) (remove manually if desired)."

clean:
	cargo clean
