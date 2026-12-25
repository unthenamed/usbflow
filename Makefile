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
	install -d -m 0755 "$(CONFDIR)"
	@echo
	@echo "Installed. Next:"
	@echo "  1. sudo usbflow tui   (layar Pengaturan, isi semua setelan, tekan s untuk menyimpan $(CONFDIR)/peer.toml)"
	@echo "     Config default: TUI otomatis enable + start/restart service usbflow-peer setelah disimpan."
	@echo "     Di layar Pengaturan: p start/restart, x stop, g generate token file, c salin token (OSC 52)."
	@echo "  2. jika memakai auth.token_file: tekan g di TUI, atau manual: openssl rand -hex 32 | sudo tee $(CONFDIR)/token >/dev/null && sudo chmod 600 $(CONFDIR)/token"
	@echo "  3. sudo systemctl daemon-reload"
	@echo "  4. manual (opsional): sudo systemctl enable --now usbflow-peer"
	@echo "     (foreground: sudo usbflow --config $(CONFDIR)/peer.toml)"

uninstall:
	rm -f "$(BINDIR)/usbflow" "$(BINDIR)/usbflowd" \
		"$(BINDIR)/usbflow-node" "$(BINDIR)/usbflow-client"
	rm -f "$(UNITDIR)/usbflow-peer.service" "$(UNITDIR)/usbflowd.service" \
		"$(UNITDIR)/usbflow-node.service" "$(UNITDIR)/usbflow-client.service" \
		"$(UNITDIR)/usbflow-both.service"
	@echo "Config kept in $(CONFDIR) (remove manually if desired)."

clean:
	cargo clean
