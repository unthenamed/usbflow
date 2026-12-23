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
	install -m 0755 target/release/usbflow "$(BINDIR)/"
	install -d "$(UNITDIR)"
	install -m 0644 deploy/usbflow-peer.service deploy/usbflowd.service \
		deploy/usbflow-node.service deploy/usbflow-client.service \
		deploy/usbflow-both.service "$(UNITDIR)/"
	install -d -m 0755 "$(CONFDIR)"
	if [ ! -e "$(CONFDIR)/peer.toml" ]; then \
		install -m 0640 deploy/peer.toml.example "$(CONFDIR)/peer.toml"; \
	fi
	if [ ! -e "$(CONFDIR)/usbflowd.toml" ]; then \
		install -m 0640 deploy/usbflowd.toml.example "$(CONFDIR)/usbflowd.toml"; \
	fi
	if [ ! -e "$(CONFDIR)/node.toml" ]; then \
		install -m 0640 deploy/node.toml.example "$(CONFDIR)/node.toml"; \
	fi
	if [ ! -e "$(CONFDIR)/client.toml" ]; then \
		install -m 0640 deploy/client.toml.example "$(CONFDIR)/client.toml"; \
	fi
	@echo
	@echo "Installed. Next:"
	@echo "  1. edit $(CONFDIR)/peer.toml (primary symmetric mode)"
	@echo "  2. openssl rand -hex 32 | sudo tee $(CONFDIR)/token >/dev/null"
	@echo "  3. chmod 600 $(CONFDIR)/token"
	@echo "  4. systemctl daemon-reload"
	@echo "  5. systemctl enable --now usbflow-peer"
	@echo "     legacy separate roles: usbflow-node / usbflow-client / usbflow-both"

uninstall:
	rm -f "$(BINDIR)/usbflow" "$(BINDIR)/usbflowd" \
		"$(BINDIR)/usbflow-node" "$(BINDIR)/usbflow-client"
	rm -f "$(UNITDIR)/usbflow-peer.service" "$(UNITDIR)/usbflowd.service" \
		"$(UNITDIR)/usbflow-node.service" "$(UNITDIR)/usbflow-client.service" \
		"$(UNITDIR)/usbflow-both.service"
	@echo "Config kept in $(CONFDIR) (remove manually if desired)."

clean:
	cargo clean
