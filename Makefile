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
	install -m 0644 deploy/usbflow-peer.service "$(UNITDIR)/"
	install -d -m 0750 "$(CONFDIR)"
	@echo
	@echo "Installed. Next:"
	@echo "  1. sudo usbflow tui   (layar Atur, isi setelan, tekan s untuk menyimpan $(CONFDIR)/usbflow)"
	@echo "     Config default: TUI otomatis enable + start/restart service usbflow-peer setelah disimpan."
	@echo "     Layar Sistem: Space start/stop, e enable/disable, p restart."
	@echo "  2. sudo systemctl daemon-reload"
	@echo "  3. manual (opsional): sudo systemctl enable --now usbflow-peer"
	@echo "     (foreground: sudo usbflow --config $(CONFDIR)/usbflow)"

uninstall:
	rm -f "$(BINDIR)/usbflow" "$(BINDIR)/usbflowd" \
		"$(BINDIR)/usbflow-node" "$(BINDIR)/usbflow-client"
	rm -f "$(UNITDIR)/usbflow-peer.service" "$(UNITDIR)/usbflowd.service" \
		"$(UNITDIR)/usbflow-node.service" "$(UNITDIR)/usbflow-client.service" \
		"$(UNITDIR)/usbflow-both.service"
	@echo "Config kept in $(CONFDIR) (remove manually if desired)."

clean:
	cargo clean
