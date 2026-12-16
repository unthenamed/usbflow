# usbflow

**Forward USB device dari satu mesin Linux ke mesin Linux lain secara realtime — seolah-olah dicolok langsung.**

usbflow adalah manajer USB-over-IP dengan **control plane ditulis penuh di Rust** dan **data plane di kernel Linux** (`usbip-host` + `vhci-hcd`). Hasilnya bukan sekadar "sharing file" atau remote desktop: device yang di-forward benar-benar muncul sebagai USB device native di mesin tujuan, lengkap dengan driver aslinya (`usbhid`, `ftdi_sio`, `uvcvideo`, dsb). Aplikasi apa pun bisa memakainya tanpa tahu bahwa device itu ada di mesin lain.

```
Laptop rumah (server)                       VPS (client)
┌──────────────────────────┐               ┌──────────────────────────┐
│  USB device 1-2          │               │  /dev/bus/usb/003/002    │
│      │                   │               │      ▲                   │
│  usbip-host (kernel)     │  USB/IP/TCP   │  vhci-hcd (kernel)       │
│      ▲                   │◄─────────────►│      ▲                   │
│  usbflowd (Rust)         │  WireGuard    │  usbflow (Rust)          │
└──────────────────────────┘               └──────────────────────────┘
```

Arah sebaliknya juga sama: jalankan `usbflowd` di VPS, lalu `usbflow attach` dari laptop.

---

## Jawaban singkat: bisa?

**Bisa, dan proyek ini sudah jalan end-to-end.** Diuji di Linux 7.0 (aarch64, QEMU) dengan device USB nyata: export `1-1` → attach di mesin yang sama lewat vhci → device muncul sebagai `3-1`, driver `usbhid` aktif, `/dev/input/event*` terbentuk, lalu detach → device asli kembali ke driver semula.

Yang **tidak** bisa dilakukan adalah membuat USB device virtual 100% dari userspace Rust tanpa bantuan kernel. Linux sudah menyediakan dua modul kernel yang tepat untuk ini:

| Komponen | Peran |
|---|---|
| `usbip-host` | Di sisi server: melepas device dari driver normal, lalu melayani URB USB/IP dari kernel. |
| `vhci-hcd` | Di sisi client: membuat host controller virtual; device yang di-attach muncul sebagai USB device biasa. |

Rust menangani semuanya yang bisa dan layak ditangani di userspace: protokol USB/IP v1.1.1, autentikasi, ACL, lifecycle export/import, sysfs handoff, monitoring sesi, state, CLI, daemon, systemd. Data plane tetap di kernel supaya cepat, mendukung isochronous/interrupt/bulk transfer, dan kompatibel dengan semua driver USB Linux.

> Catatan penting: setelah handshake, socket TCP diserahkan ke kernel. Karena itu **TLS tidak bisa disisipkan di userspace**. Enkripsi harus di lapisan jaringan: **WireGuard/Tailscale/SSH tunnel**. Token usbflow hanya menggerbangi handshake, bukan mengenkripsi data USB.

---

## Fitur

### Sudah ada

- **USB/IP v1.1.1** — `OP_REQ_DEVLIST`, `OP_REP_DEVLIST`, `OP_REQ_IMPORT`, `OP_REP_IMPORT`, big-endian, struct wire-compatible dengan `usbip` Linux.
- **Server daemon** (`usbflowd`) dengan listener TCP, thread per koneksi, graceful shutdown.
- **Client CLI** (`usbflow`): `list`, `attach`, `detach`, `status`, `local`, `bind`, `unbind`, `doctor`.
- **ACL** wildcard untuk busid dan `vid:pid` (contoh `1-*`, `046d:*`, `*`), plus deny list.
- **Token auth opsional** sebelum handshake USB/IP, perbandingan constant-time. Client mendukung `--token`, `--token-file`, dan env `USBFLOW_TOKEN`.
- **Auto-bind on import** dan **auto-unbind on disconnect** (dapat dimatikan).
- **Restore driver asli** setelah device dilepas (`reboot`/`rebind` lewat USB core).
- **Preload export** (`export = ["1-2"]`) saat daemon start.
- **Persistent state** (`/run/usbflow/state.json`) untuk tahu device mana yang dikelola usbflow, sehingga shutdown bersih bisa mengembalikan driver.
- **Monitor sesi** berbasis `usbip_status`; tidak perlu menebak kapan client putus.
- **Proteksi race**: import bersamaan diserialisasi; monitor sesi lama tidak akan meng-unbind sesi baru.
- **Validasi busid** anti path-traversal; hub dan root hub tidak pernah diexport.
- **JSON output** untuk `list`, `local`, `status`.
- **`doctor` / `check`** dengan hint actionable (modul, root, token permission, port).
- **systemd unit** dan contoh konfigurasi.
- **33 test** (unit + integrasi TCP) — protokol, ACL, auth, parsing sysfs/vhci, client/server handshake.

### Roadmap (belum ada)

- Web UI / dashboard dan metrik Prometheus.
- Hotplug watcher (saat ini `export = [...]` dibaca saat start; device baru tetap terlihat di `list` dan bisa di-import bila `auto_bind = true`).
- Statistik bandwidth/latency per device.
- Data plane userspace (usbfs) untuk sistem tanpa modul USB/IP.
- Dukungan penuh SuperSpeed+ di `vhci` (saat ini di-attach sebagai SuperSpeed).
- Lease/mutex multi-client (saat ini satu device = satu client, sesuai perilaku USB).

---

## Kebutuhan

Kedua sisi:

- Linux dengan kernel yang punya `CONFIG_USBIP_CORE`, `CONFIG_USBIP_HOST`, `CONFIG_USBIP_VHCI_HCD`.
- Root (untuk menulis sysfs dan bind driver).
- Rust 1.75+ untuk build.

Debian/Ubuntu:

```bash
sudo apt install usbip linux-tools-generic
sudo modprobe usbip-host
sudo modprobe vhci-hcd
```

Fedora:

```bash
sudo dnf install usbip
sudo modprobe usbip-host vhci-hcd
```

Cek:

```bash
usbflow doctor
```

---

## Build

```bash
git clone <repo> && cd usbflow
cargo build --release
cargo test --workspace
```

Binary:

- `target/release/usbflowd` — server
- `target/release/usbflow` — client/manager

Install:

```bash
sudo make install          # ke /usr/local/bin + systemd unit + config contoh
```

atau manual:

```bash
sudo install -m 0755 target/release/usbflowd target/release/usbflow /usr/local/bin/
```

---

## Server: laptop rumah

### 1. Konfigurasi

```bash
sudo install -d -m 0750 /etc/usbflow
sudo cp deploy/usbflowd.toml.example /etc/usbflow/usbflowd.toml
openssl rand -hex 32 | sudo tee /etc/usbflow/token >/dev/null
sudo chmod 600 /etc/usbflow/token
sudo editor /etc/usbflow/usbflowd.toml
```

Contoh:

```toml
listen = "10.8.0.1:3240"          # IP WireGuard, JANGAN 0.0.0.0 ke internet
allow  = ["1-2", "046d:*"]        # busid dan/atau vid:pid
deny   = ["1-2.4"]                # opsional; deny selalu menang
export = []                       # device yang di-bind saat start
auto_bind   = true                # bind on demand saat client import
auto_unbind = true                # lepas + restore driver saat client putus
state_file  = "/run/usbflow/state.json"

[auth]
required   = true
token_file = "/etc/usbflow/token"
```

`allow` kosong **ditolak** — default aman: tidak mengekspor apa pun.

### 2. Jalankan

```bash
sudo usbflowd run --config /etc/usbflow/usbflowd.toml
# atau
sudo systemctl enable --now usbflowd
```

Cek device lokal:

```bash
sudo usbflowd devices
sudo usbflow local          # sama, dari binary client
```

Contoh output:

```
BUSID  VID:PID    SPEED       DRIVER      USBIP      PRODUCT
1-1    0627:0001  high-speed  usb         -          QEMU USB Tablet
1-3    0627:0001  high-speed  usbip-host  available  QEMU USB Mouse
```

### 3. Export manual (opsional)

```bash
sudo usbflow bind 1-3       # unbind driver saat ini, bind ke usbip-host
sudo usbflow unbind 1-3     # lepas dan reprobe driver normal
```

`auto_bind = true` biasanya lebih nyaman: device di-bind otomatis saat pertama kali di-import dan dilepas lagi saat client disconnect.

> Saat device diexport, device itu **tidak bisa dipakai di mesin asal** (USB hanya punya satu master). Ini normal dan sama seperti `usbip` pada umumnya.

---

## Client: VPS

```bash
export USBFLOW_TOKEN="$(sudo cat /etc/usbflow/token)"   # token yang sama
usbflow list 10.8.0.1:3240
usbflow attach 10.8.0.1:3240 1-3
usbflow status
usbflow detach 0
```

Contoh:

```
$ usbflow attach 10.8.0.1:3240 1-3
attached 1-3 (0627:0001, high-speed) to vhci port 0
state: attached
detach with: usbflow detach 0
```

Sekarang device tersebut adalah USB device native di VPS:

```bash
lsusb
ls /dev/input/by-id/
dmesg | tail
```

Device otomatis muncul sebagai `3-1` (bus vhci) dan driver aslinya (`usbhid`, `ftdi_sio`, ...) akan probe seperti biasa.

Opsi berguna:

```bash
# token dari file / env
usbflow attach vps:3240 1-3 --token-file /etc/usbflow/token
USBFLOW_TOKEN=... usbflow attach vps 1-3

# port vhci tertentu
usbflow attach vps 1-3 --port 2

# tunggu device muncul (mis. server baru boot)
usbflow attach vps 1-3 --retry 60

# JSON
usbflow list vps --json
usbflow status --json
usbflow local --json
```

Detach juga bisa dilakukan dengan menulis langsung ke sysfs:

```bash
echo 0 | sudo tee /sys/devices/platform/vhci_hcd.0/detach
```

---

## Arah sebaliknya (VPS → laptop)

Tidak ada perbedaan kode. Cukup tukar peran:

```bash
# di VPS
sudo usbflowd run -c /etc/usbflow/usbflowd.toml

# di laptop
usbflow list <ip-wireguard-vps>:3240
usbflow attach <ip-wireguard-vps>:3240 1-2
```

Laptop di belakang NAT tetap bisa dijangkau VPS lewat WireGuard (aktifkan `PersistentKeepalive`).

---

## Keamanan

USB/IP **tidak punya autentikasi maupun enkripsi** di protokolnya. usbflow menambahkan token sebelum handshake, tetapi setelah handshake socket diserahkan ke kernel dan **data USB tetap plaintext di jaringan**.

Aturan praktis:

1. **Wajib** jalankan di atas WireGuard/Tailscale/SSH tunnel bila melewati jaringan publik.
2. Bind listener ke IP privat:

   ```toml
   listen = "10.8.0.1:3240"
   ```

3. Firewall port 3240 hanya di interface VPN.
4. Jangan export keyboard/mouse/input device yang sedang dipakai tanpa sadar — device akan lepas dari mesin asal.
5. Token bukan pengganti enkripsi. Simpan di file mode `0600`, jangan di argumen CLI (terlihat di `ps`); gunakan `--token-file` atau `USBFLOW_TOKEN`.
6. Satu device hanya untuk satu client pada satu waktu. Ini batasan USB, bukan bug.

Contoh WireGuard di server:

```ini
[Interface]
Address = 10.8.0.1/24
ListenPort = 51820
PrivateKey = ...

[Peer]
PublicKey = ...
AllowedIPs = 10.8.0.2/32
```

Client:

```ini
[Peer]
PublicKey = ...
Endpoint = rumah.example.com:51820
AllowedIPs = 10.8.0.0/24
PersistentKeepalive = 25
```

Firewall (nftables/ufw) cukup izinkan `10.8.0.0/24` ke port 3240.

---

## Troubleshooting

```bash
sudo usbflow doctor
sudo usbflowd check -c /etc/usbflow/usbflowd.toml
```

| Gejala | Penyebab / solusi |
|---|---|
| `vhci-hcd is not available` | `sudo modprobe vhci-hcd`; install paket usbip. |
| `usbip-host is not available` | `sudo modprobe usbip-host`; cek `ls /sys/bus/usb/drivers/usbip-host`. |
| `device is not exported` | Server `auto_bind = false`; jalankan `usbflow bind <busid>` di server atau set `auto_bind = true`. |
| `device is already in use` | Sudah ada client lain; detach dulu. |
| `no free vhci port` | `usbflow status --all`, lalu `usbflow detach <port>`; atau tambah controller vhci. |
| `server refused the device list (does it require a token?)` | Token salah/tidak dikirim. |
| `Connection refused` | Daemon tidak jalan, bind ke IP VPN yang salah, atau firewall. |
| Device tidak muncul setelah attach | Cek `dmesg`, `usbflow status --all`, dan `usbip_status`. |
| Attach sukses tapi device lambat/putus | Latensi/bandwidth; USB/IP tidak cocok untuk isochronous berat di link jauh. |

Log daemon:

```bash
journalctl -u usbflowd -f
# atau foreground
sudo usbflowd run -c ... --log-level debug
```

---

## Struktur proyek

```
usbflow/
├── Cargo.toml                 # workspace
├── crates/
│   ├── usbip-proto/           # codec USB/IP v1.1.1, zero dependency
│   └── usbflow/
│       ├── src/
│       │   ├── auth.rs        # token preamble
│       │   ├── client.rs      # remote list/import + vhci attach
│       │   ├── config.rs      # TOML + validasi
│       │   ├── export.rs      # bind/unbind usbip-host, restore driver
│       │   ├── patterns.rs    # wildcard ACL
│       │   ├── server.rs      # daemon, ACL, handoff, monitor sesi
│       │   ├── state.rs       # persistent state
│       │   ├── sysfs.rs       # enumerasi USB dari sysfs
│       │   ├── system.rs      # root/modprobe/sysfs helper
│       │   ├── vhci.rs        # parser status + attach/detach vhci
│       │   ├── bin/usbflowd.rs
│       │   └── bin/usbflow.rs
│       └── tests/handshake.rs # integrasi TCP
├── deploy/                    # systemd unit + contoh config
└── docs/ARCHITECTURE.md
```

---

## Lisensi

MIT. Lihat `LICENSE`.

usbflow adalah implementasi independen. Protokol dan nama sysfs mengikuti USB/IP di kernel Linux (GPL-2.0); tidak ada kode kernel yang disalin.
