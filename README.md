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
│  usbflow node (Rust)     │  WireGuard    │  usbflow client (Rust)   │
└──────────────────────────┘               └──────────────────────────┘
```

Arah sebaliknya juga sama: jalankan `usbflow server` di VPS, lalu `usbflow attach` dari laptop.

---

## Dua mode pemakaian

usbflow punya dua lapisan yang bisa dipakai terpisah atau bersamaan:

| Mode | Perintah | Model |
|---|---|---|
| **CLI klasik (v1)** | `usbflow server` + `usbflow list/attach` | Satu server mengekspor device; client memilih dan meng-attach manual. |
| **Node/client (v2)** | `usbflow node` + `usbflow client` | Node mengekspor **port fisik** dan mendaftar ke client; client menyetujui node lalu meng-attach port secara otomatis. |
| **Gabungan** | `usbflow both` | Node dan client berjalan sekaligus dalam satu proses. |

Semua peran ada dalam **satu binary** `usbflow`; pilih lewat subcommand. Mode v2 adalah yang ditujukan untuk "colok apa saja, langsung muncul di VPS". Mode v1 tetap tersedia untuk kontrol manual.

### Node = port fisik, bukan device

Node memilih **busid port** (mis. `1-2`), bukan device tertentu:

- Port tetap di-*arm* di `usbip-host/match_busid` walaupun kosong.
- Saat device muncul, kernel langsung mengklaimnya tanpa menunggu udev/userspace.
- Saat device dicabut, berganti mode, atau di-replug, port tetap menjadi milik usbflow dan device baru langsung diekspor ulang.
- Driver asli hanya dipulihkan ketika port dinonaktifkan dari dashboard atau node dimatikan.

Ini yang membuat device dengan mode singkat (DFU/bootloader, serial↔storage) tetap tertangkap. Batas fisiknya tetap ada: mode yang hidup lebih pendek dari waktu enumerasi USB tidak bisa dijamin.

### Client = banyak node, attach otomatis

Client:

- Menerima koneksi kontrol dari banyak node (node mendial keluar, jadi NAT-friendly).
- Menyimpan daftar node yang disetujui dan port yang diaktifkan di `/var/lib/usbflow/client.json`.
- Meng-attach port yang aktif ke `vhci-hcd`, dan **melepas + attach ulang** ketika node melaporkan device baru (devnum/deskriptor berubah).
- Mendeteksi vhci yang mati (mis. node restart) dan attach ulang otomatis.
- Memberi jeda `offline_grace_secs` sebelum melepas device saat koneksi kontrol putus sebentar.

### Cepat mulai

Di mesin yang punya USB (node):

```bash
sudo install -d -m0750 /etc/usbflow
sudo cp deploy/node.toml.example /etc/usbflow/node.toml
sudo editor /etc/usbflow/node.toml        # isi node_id, usbip_listen, clients
openssl rand -hex 32 | sudo tee /etc/usbflow/token >/dev/null
sudo chmod 600 /etc/usbflow/token
sudo usbflow node run -c /etc/usbflow/node.toml
```

Buka dashboard node lewat SSH tunnel:

```bash
ssh -L 8080:127.0.0.1:8080 rumah
# lalu buka http://127.0.0.1:8080
```

Centang port yang ingin dijadikan node dan tambahkan endpoint client (`10.8.0.2:3241`).

Di VPS/client:

```bash
sudo cp deploy/client.toml.example /etc/usbflow/client.toml
sudo editor /etc/usbflow/client.toml      # listen di IP WireGuard
sudo cp /path/ke/token /etc/usbflow/token # token yang sama
sudo chmod 600 /etc/usbflow/token
sudo usbflow client run -c /etc/usbflow/client.toml
```

Buka `http://127.0.0.1:8081` (SSH tunnel) untuk menyetujui node dan memilih port. Dengan `auto_approve = true` node bertoken valid langsung disetujui.

```bash
sudo usbflow node ports            # daftar port + status
sudo usbflow client status         # port vhci lokal
sudo usbflow client status --json
```

Kalau satu mesin berfungsi sebagai node sekaligus client, jalankan keduanya dalam satu proses:

```bash
sudo usbflow both -n /etc/usbflow/node.toml -c /etc/usbflow/client.toml
```

Pastikan port web/kontrol tidak bentrok (default node web `8080` dan USB/IP `3240`, client kontrol `3241` dan web `8081`) dan `clients` di `node.toml` menunjuk endpoint kontrol client (mis. `127.0.0.1:3241` untuk loopback).

### TUI (terminal)

Selain dashboard web, ada TUI interaktif untuk memantau dan mengontrol node/client tanpa browser:

```bash
sudo usbflow tui                     # URL diambil dari web_listen di node.toml/client.toml
usbflow tui --node-url http://127.0.0.1:8080 --client-url http://127.0.0.1:8081
usbflow tui -n /path/node.toml -c /path/client.toml --refresh-ms 300
```

`usbflow tui` adalah **client HTTP** ke API dashboard yang sama (`GET /api/state`, `POST /api/ports`, `/api/clients`, `/api/nodes`, `/api/settings`). Jalankan daemon `usbflow node` / `usbflow client` / `usbflow both` seperti biasa; TUI tidak memerlukan root dan tidak menjalankan daemon sendiri. Kalau dashboard di-bind ke host lain, arahkan URL ke SSH tunnel atau IP VPN.

| Layar / panel | Tombol | Aksi |
|---|---|---|
| Global | `1` / `2` | pindah layar Node / Client |
| Global | `Tab` / `Shift-Tab` | pindah fokus panel |
| Global | `↑` `↓` atau `j` `k` | pindah pilihan |
| Global | `r` | segarkan sekarang (polling latar juga berjalan) |
| Global | `t` | toggle `auto_approve` client |
| Global | `?` | bantuan; `q` / `Ctrl-C` keluar |
| Node · Port USB | `Space` / `Enter` | aktif/nonaktifkan ekspor port fisik |
| Node · Client | `a` / `d` | tambah endpoint client / hapus endpoint terpilih |
| Client · Node | `a` / `x` | setujui / tolak node |
| Client · Node | `Space` / `e` | aktif/nonaktifkan node |
| Client · Node | `d` | detach semua device milik node |
| Client · Port | `Space` / `Enter` | aktif/nonaktifkan auto-attach port |

Header menampilkan status koneksi ke daemon (`online`/`offline`). Kalau salah satu URL tidak dapat dihubungi, layar peran itu menampilkan error dan terus mencoba ulang; peran lain tetap bisa dipakai. Semua aksi dikirim ke daemon lewat API HTTP, jadi hasil akhirnya tetap diproses oleh daemon (termasuk pre-arm `match_busid` dan attach/detach vhci).

### Perilaku yang perlu diketahui

- Node **tidak** melepas device saat client putus. Port tetap diekspor agar mode berikutnya bisa langsung diambil. Ini disengaja.
- Menonaktifkan port di dashboard node adalah jalur normal yang melepas `usbip-host` dan mengembalikan driver asli. Saat node dimatikan, port yang sedang berisi device juga di-restore.
- Port kosong yang dinonaktifkan masih tercatat di `match_busid` (batasan kernel: `del` tidak menghapus entri `ADDED`, dan `rebind` tidak aman tanpa device). Begitu device muncul di port itu, node langsung melepasnya dan mengembalikan driver lokal; client tidak pernah melihatnya. Selama node **mati**, device yang muncul di port kosong yang masih ter-arm bisa tertahan di `usbip-host` sampai node dijalankan lagi (lalu langsung dilepas bila port tidak aktif). Karena itu, nonaktifkan port atau pastikan node hidup saat mencolok device baru.
- Tabel `match_busid` kernel hanya punya **16 slot** (`MAX_BUSID`). Jangan memilih lebih dari 16 busid berbeda; port nonaktif yang kosong tetap memakai slot sampai device pernah dilepas lewat `rebind`.
- Node menganggap dirinya pemilik `usbip-host` di mesin itu; jangan jalankan `usbip bind` manual untuk port yang sama saat node aktif.
- Satu port fisik = satu client pada satu waktu (batasan USB).
- Client boleh memakai banyak node sekaligus; setiap port mendapat vhci port sendiri. Attach berjalan paralel per port, jadi satu node yang lambat tidak menunda port lain. Client juga mencatat attachment vhci di `client.json` dan membersihkan sisa attachment miliknya saat start ulang.
- Kontrol dan USB/IP memakai token yang sama; tetap jalankan di WireGuard/Tailscale karena data USB tidak dienkripsi userspace.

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
- **Server daemon** (`usbflow server`) dengan listener TCP, thread per koneksi, graceful shutdown.
- **Client CLI** (`usbflow`): `list`, `attach`, `detach`, `status`, `local`, `bind`, `unbind`, `doctor`.
- **Node daemon** (`usbflow node`): ekspor per port fisik, pre-arm `match_busid`, auto-klaim saat device muncul, dashboard web, multi-client.
- **Client daemon** (`usbflow client`): kontrol listener, persetujuan node, multi-node, auto attach/reattach ke vhci, dashboard web.
- **Mode gabungan** (`usbflow both`): menjalankan node dan client dalam satu proses; berhenti bersih jika salah satunya exit atau menerima signal.
- **TUI** (`usbflow tui`): kontrol dan status node/client dari terminal, terhubung ke API dashboard dengan polling latar dan aksi asinkron.
- **Protokol kontrol node↔client**: newline-delimited JSON di atas TCP, token yang sama dengan USB/IP, push state sehingga reattach tidak menunggu polling.
- **Uevent netlink + polling fallback** untuk mendeteksi device baru secepat kernel memberi tahu.
- **Deteksi vhci mati** dan attach ulang otomatis setelah node restart atau sesi USB/IP putus.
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
- **49 test** (unit + integrasi TCP) — protokol, ACL, auth, parsing sysfs/vhci, kontrol node/client, client/server handshake.

### Roadmap (belum ada)

- Metrik Prometheus dan grafik bandwidth/latency per port.
- Adopsi sesi kernel lama setelah daemon crash (saat ini sisa attachment dibersihkan lalu di-attach ulang otomatis).
- Kontrol daya port (power cycle) dari dashboard.
- Lease/mutex antar-client yang lebih eksplisit untuk satu port.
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

- `target/release/usbflow` — satu binary untuk semua peran:
  - `usbflow node` — node daemon (port exporter)
  - `usbflow client` — client daemon (port consumer)
  - `usbflow both` — node + client dalam satu proses
  - `usbflow tui` — TUI kontrol/status node & client
  - `usbflow server` — server USB/IP klasik (dulu `usbflowd`)
  - `usbflow list/attach/detach/status/local/bind/unbind/doctor` — CLI klasik

Install:

```bash
sudo make install          # ke /usr/local/bin + systemd unit + config contoh
```

atau manual:

```bash
sudo install -m 0755 target/release/usbflow /usr/local/bin/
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
sudo usbflow server run --config /etc/usbflow/usbflowd.toml
# atau (unit systemd usbflowd.service memanggil perintah yang sama)
sudo systemctl enable --now usbflowd
```

Cek device lokal:

```bash
sudo usbflow server devices
sudo usbflow local          # sama, lewat CLI lokal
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
sudo usbflow server run -c /etc/usbflow/usbflowd.toml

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
sudo usbflow server check -c /etc/usbflow/usbflowd.toml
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
sudo usbflow server run -c ... --log-level debug
# node/client/both: journalctl -u usbflow-node / usbflow-client / usbflow-both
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
│       │   ├── tui.rs         # TUI kontrol/status via API dashboard
│       │   ├── vhci.rs        # parser status + attach/detach vhci
│       │   └── bin/usbflow.rs  # satu binary: node/client/both/server + CLI
│       └── tests/handshake.rs # integrasi TCP
├── deploy/                    # systemd unit + contoh config
└── docs/ARCHITECTURE.md
```

---

## Lisensi

MIT. Lihat `LICENSE`.

usbflow adalah implementasi independen. Protokol dan nama sysfs mengikuti USB/IP di kernel Linux (GPL-2.0); tidak ada kode kernel yang disalin.
