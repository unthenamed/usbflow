# usbflow

**Forward USB device dari satu mesin Linux ke mesin Linux lain secara realtime — seolah-olah dicolok langsung.**

usbflow adalah manajer USB-over-IP dengan **control plane ditulis penuh di Rust** dan **data plane di kernel Linux** (`usbip-host` + `vhci-hcd`). Device yang di-forward muncul sebagai USB device native di mesin tujuan, lengkap dengan driver aslinya (`usbhid`, `ftdi_sio`, `uvcvideo`, dsb). Aplikasi apa pun bisa memakainya tanpa tahu bahwa device itu ada di mesin lain.

```
Peer A (laptop rumah)                       Peer B (VPS)
┌──────────────────────────┐               ┌──────────────────────────┐
│  USB device 1-2          │               │  /dev/bus/usb/003/002    │
│      │                   │               │      ▲                   │
│  usbip-host (kernel)     │  USB/IP/TCP   │  vhci-hcd (kernel)       │
│      ▲                   │◄─────────────►│      ▲                   │
│  usbflow (Rust)          │  WireGuard    │  usbflow (Rust)          │
└──────────────────────────┘               └──────────────────────────┘
        └──────── kontrol + port lokal A ◄──► kontrol + port lokal B ───┘
```

Tidak ada peran terpisah "node" dan "client": **setiap instance adalah peer dua arah** yang bisa mengirim port USB lokal, menerima port dari peer lain, atau melakukan keduanya sekaligus.

---

## Cara kerja

Satu binary `usbflow` menjalankan dua sisi dalam satu proses:

| Sisi | Fungsi |
|---|---|
| **Kirim** | Meng-enumerasi port USB fisik lokal, meng-*arm* port yang dipilih di `usbip-host`, lalu menerbitkannya ke peer tujuan lewat koneksi kontrol keluar (NAT-friendly). |
| **Terima** | Membuka listener kontrol untuk peer lain, melakukan approval, lalu meng-attach port remote yang aktif ke `vhci-hcd`; tiap port mendapat vhci port sendiri. |

- Satu config `peer.toml` untuk kedua arah, satu dashboard web, satu TUI.
- **Semua pengaturan dibuat di TUI lalu disimpan ke file config** (`s` di layar Pengaturan). Jika config belum ada, `usbflow tui` langsung membuka layar Pengaturan.
- **Multidevice**: satu peer bisa mengirim banyak port fisik sekaligus dan menerima banyak port dari banyak peer. Handshake jaringan berjalan paralel per port; hanya langkah attach lokal yang diserialkan.
- Port tetap di-*arm* di `usbip-host/match_busid` walaupun kosong. Saat device dicabut, di-replug, atau berganti mode, port tetap milik usbflow dan device baru langsung diekspor ulang. Driver asli baru dipulihkan saat port dinonaktifkan atau peer dimatikan.
- Peer menolak koneksi kontrol yang membawa `peer_id`-nya sendiri, jadi salah konfigurasi endpoint diri tidak membuat device ter-attach balik ke mesin asal.
- Untuk dua arah saling kirim, daftarkan endpoint kontrol satu sama lain di `peers`. Peer yang hanya menerima cukup tidak mengisi `peers`; peer yang hanya mengirim cukup tidak didaftarkan di peer lain.

### Perintah

```bash
usbflow                    # jalankan daemon peer dua arah (default)
usbflow tui                # TUI: pengaturan, status, dan kontrol
usbflow check              # validasi config + lingkungan kernel
usbflow ports              # tampilkan port USB lokal dan status kirim
usbflow ports --json
```

Semua perintah menerima `--config <path>` (default `/etc/usbflow/peer.toml`, env `USBFLOW_CONFIG`).

---

## Mulai cepat (konfigurasi lewat TUI dulu)

Di kedua mesin (mis. laptop `10.8.0.1` dan VPS `10.8.0.2` di WireGuard). Buat token yang sama lebih dulu jika memakai `token_file` (default `/etc/usbflow/token`):

```bash
sudo install -d -m0750 /etc/usbflow
openssl rand -hex 32 | sudo tee /etc/usbflow/token >/dev/null
sudo chmod 600 /etc/usbflow/token
```

Lalu buka TUI dan isi semua setelan di layar **Pengaturan**:

```bash
sudo usbflow tui
```

1. Jika `/etc/usbflow/peer.toml` belum ada, TUI langsung terbuka di layar **Pengaturan** (tab `[3] Atur`).
2. Pilih baris setelan dengan `↑`/`↓` (atau `j`/`k`), tekan `Enter`/`Space` untuk mengubah:
   - `Peer ID`, `Nama`, `USB/IP listen`, `Advertise`, `Kontrol listen`, `Peer tujuan`, `Web listen`, `State dir`
   - `Auto-approve`, `Auto-attach`, `Offline grace`, `Retry`, `Handshake timeout`, `Max sessions`, `Poll sesi`, `modprobe`, `Log level`
   - `Auth wajib`, `Auth token`, `Auth token file`, `Token min len`
3. Tekan `s` untuk validasi dan menyimpan ke `peer.toml` (mode file `0600`). Perubahan config berlaku setelah daemon di-restart.
4. Keluar dengan `q`.

Contoh isi yang dihasilkan untuk laptop (`10.8.0.1`) yang bertukar port dua arah dengan VPS (`10.8.0.2`):

```toml
peer_id = "laptop-rumah"
name = "Laptop Rumah"
usbip_listen = "10.8.0.1:3240"
control_listen = "10.8.0.1:3241"
peers = ["10.8.0.2:3241"]
web_listen = "127.0.0.1:8080"
state_dir = "/var/lib/usbflow"
auto_approve = true
auto_attach = true

[auth]
required = true
token_file = "/etc/usbflow/token"
```

Di VPS, tukar alamatnya (`10.8.0.2` sebagai listen dan `10.8.0.1:3241` di `peers`), dengan token yang sama. Semua nilai itu bisa diisi dari TUI; file contoh referensi juga tersedia di `deploy/peer.toml.example`.

Jalankan daemon (foreground):

```bash
sudo usbflow --config /etc/usbflow/peer.toml
```

Atau lewat systemd setelah `sudo make install`:

```bash
sudo systemctl enable --now usbflow-peer
```

Buka dashboard lewat SSH tunnel:

```bash
ssh -L 8080:127.0.0.1:8080 10.8.0.1
# lalu buka http://127.0.0.1:8080
```

Di dashboard/TUI:

- **Kirim** — aktifkan port fisik lokal yang ingin diekspor dan tambahkan endpoint kontrol peer tujuan.
- **Terima** — peer yang mendial masuk akan muncul; setujui (atau biarkan `auto_approve = true`), lalu aktifkan port yang ingin di-attach. Port aktif di peer pengirim langsung muncul otomatis.

### TUI

`usbflow tui` adalah **client HTTP** ke dashboard peer (`/send/api/...` dan `/receive/api/...`) sekaligus editor config lokal. TUI tidak menjalankan daemon dan tidak menyentuh sysfs langsung.

```bash
sudo usbflow tui                         # config default /etc/usbflow/peer.toml
sudo usbflow tui --config /path/peer.toml
usbflow tui --url http://127.0.0.1:8080  # dashboard lewat SSH tunnel/VPN
usbflow tui --refresh-ms 300
```

| Layar / panel | Tombol | Aksi |
|---|---|---|
| Global | `1` / `2` / `3` | pindah layar Kirim / Terima / Pengaturan |
| Global | `s` | validasi dan simpan semua setelan ke file config |
| Global | `Tab` / `Shift-Tab` | pindah fokus panel (layar Kirim/Terima) |
| Global | `↑` `↓` atau `j` `k` | pindah pilihan |
| Global | `r` | segarkan sekarang (polling latar juga berjalan) |
| Global | `t` | toggle `auto_approve` peer |
| Global | `?` | bantuan; `q` / `Ctrl-C` keluar |
| Pengaturan | `Enter` / `Space` | ubah setelan atau toggle on/off |
| Kirim · Port USB | `Space` / `Enter` | aktif/nonaktifkan ekspor port fisik |
| Kirim · Peer tujuan | `a` / `d` | tambah endpoint peer tujuan / hapus endpoint terpilih |
| Terima · Peer | `a` / `x` | setujui / tolak peer |
| Terima · Peer | `Space` / `e` | aktif/nonaktifkan peer |
| Terima · Peer | `d` | detach semua device milik peer |
| Terima · Port | `Space` / `Enter` | aktif/nonaktifkan auto-attach port |

Header menampilkan status `online`/`offline` kedua sisi; `[3] Atur*` berarti ada perubahan config yang belum disimpan. Kalau salah satu endpoint tidak dapat dihubungi, layar itu menampilkan error dan terus mencoba ulang; layar Pengaturan tetap bisa dipakai.

### Perilaku yang perlu diketahui

- Peer **tidak** melepas device saat peer lain putus. Port tetap diekspor agar mode berikutnya bisa langsung diambil. Ini disengaja.
- Menonaktifkan port di sisi Kirim adalah jalur normal yang melepas `usbip-host` dan mengembalikan driver asli. Saat peer dimatikan, port yang sedang berisi device juga di-restore.
- Port kosong yang dinonaktifkan masih tercatat di `match_busid` (batasan kernel: `del` tidak menghapus entri `ADDED`, dan `rebind` tidak aman tanpa device). Begitu device muncul di port itu, peer langsung melepasnya dan mengembalikan driver lokal; peer remote tidak pernah melihatnya.
- Selama peer **mati**, device yang muncul di port kosong yang masih ter-arm bisa tertahan di `usbip-host` sampai peer dijalankan lagi (lalu langsung dilepas bila port tidak aktif). Karena itu, nonaktifkan port atau pastikan peer hidup saat mencolok device baru.
- Tabel `match_busid` kernel hanya punya **16 slot** (`MAX_BUSID`). Jangan memilih lebih dari 16 busid berbeda; port nonaktif yang kosong tetap memakai slot sampai device pernah dilepas lewat `rebind`.
- Peer menganggap dirinya pemilik `usbip-host` di mesin itu; jangan jalankan `usbip bind` manual untuk port yang sama saat peer aktif.
- Satu port fisik bisa dipakai satu peer penerima pada satu waktu (batasan USB).
- Satu peer boleh menerima dari banyak peer sekaligus; setiap port mendapat vhci port sendiri. Attachment vhci dicatat di `remote.json` dan sisa attachment miliknya dibersihkan saat start ulang.
- Kontrol dan USB/IP memakai token yang sama; tetap jalankan di WireGuard/Tailscale karena data USB tidak dienkripsi userspace.

---

## Kebutuhan

Kedua sisi:

- Linux dengan kernel yang punya `CONFIG_USBIP_CORE`, `CONFIG_USBIP_HOST`, `CONFIG_USBIP_VHCI_HCD`.
- Root (untuk menulis sysfs, bind `usbip-host`, dan attach `vhci-hcd`).
- Rust 1.75+ untuk build.

Debian/Ubuntu:

```bash
sudo apt install usbip linux-tools-generic
sudo modprobe usbip-host vhci-hcd
```

Fedora:

```bash
sudo dnf install usbip
sudo modprobe usbip-host vhci-hcd
```

---

## Build & install

```bash
git clone <repo> && cd usbflow
cargo build --release
cargo test --workspace
sudo make install
```

`make install` memasang binary `/usr/local/bin/usbflow` dan unit `usbflow-peer.service`. File config tidak dibuat otomatis; buat lewat `sudo usbflow tui` lalu simpan dari layar Pengaturan.

Binary `target/release/usbflow` menyediakan:

- `usbflow` — daemon peer simetris (kirim + terima)
- `usbflow tui` — TUI pengaturan, status, dan kontrol
- `usbflow check` — validasi config dan modul kernel
- `usbflow ports` — daftar port USB lokal (`--json` opsional)

---

## Fitur

- **Peer dua arah**: setiap instance bisa mengirim port lokal dan menerima port remote sekaligus.
- **Multidevice**: banyak port fisik per peer, banyak peer, worker attach paralel per port.
- **Ekspor per port fisik**: pre-arm `match_busid`, auto-klaim saat device muncul, tetap siap saat replug/mode switch, driver asli dipulihkan saat port dinonaktifkan.
- **Konfigurasi lewat TUI**: semua field `peer.toml` bisa diubah dan disimpan dari terminal, dengan validasi sebelum menulis file.
- **Dashboard gabungan**: halaman Kirim dan Terima dalam satu endpoint HTTP, API `/send/api/...` dan `/receive/api/...`.
- **USB/IP v1.1.1**: wire-compatible dengan `usbip` Linux; data plane di kernel `usbip-host` + `vhci-hcd`.
- **Protokol kontrol peer↔peer**: newline-delimited JSON di atas TCP, token yang sama dengan USB/IP, push state sehingga reattach tidak menunggu polling.
- **Uevent netlink + polling fallback** untuk mendeteksi device baru secepat kernel memberi tahu.
- **Deteksi vhci mati** dan attach ulang otomatis setelah peer restart atau sesi USB/IP putus.
- **Persistent state** `local.json` dan `remote.json` di `state_dir`.
- **Validasi busid** anti path-traversal; hub dan root hub tidak pernah diexport.
- **Test unit + integrasi TCP** untuk auth, protokol USB/IP, config, TUI HTTP/config editor, dan routing API peer.

---

## Keamanan

USB/IP **tidak punya autentikasi maupun enkripsi** di protokolnya. usbflow menambahkan token sebelum handshake, tetapi setelah handshake socket diserahkan ke kernel dan **data USB tetap plaintext di jaringan**.

Aturan praktis:

1. **Wajib** jalankan di atas WireGuard/Tailscale/SSH tunnel bila melewati jaringan publik.
2. Bind listener ke IP privat WireGuard, mis. `usbip_listen = "10.8.0.1:3240"` dan `control_listen = "10.8.0.1:3241"`.
3. Firewall port USB/IP dan kontrol hanya di interface VPN.
4. Dashboard web default `127.0.0.1:8080` dan tidak punya autentikasi HTTP; akses lewat SSH tunnel atau lindungi dengan firewall.
5. Jangan export keyboard/mouse/input device yang sedang dipakai tanpa sadar — device akan lepas dari mesin asal.
6. Token bukan pengganti enkripsi. Simpan di file mode `0600` (`/etc/usbflow/token`) atau isi `auth.token` lewat TUI; file config ditulis mode `0600`.
7. Satu device hanya untuk satu peer penerima pada satu waktu. Ini batasan USB, bukan bug.

Contoh WireGuard di laptop:

```ini
[Interface]
Address = 10.8.0.1/24
ListenPort = 51820
PrivateKey = ...

[Peer]
PublicKey = ...
AllowedIPs = 10.8.0.2/32
```

Di VPS, sesuaikan `Address`/`AllowedIPs`, dan tambahkan `PersistentKeepalive = 25` di sisi yang berada di belakang NAT.

---

## Troubleshooting

```bash
sudo usbflow check --config /etc/usbflow/peer.toml
sudo usbflow tui --config /etc/usbflow/peer.toml
sudo usbflow ports --config /etc/usbflow/peer.toml
```

| Gejala | Penyebab / solusi |
|---|---|
| `config ... belum ada` | Jalankan `sudo usbflow tui`, isi layar Pengaturan (`3`), tekan `s`, baru jalankan `usbflow`. |
| `vhci-hcd is not available` | `sudo modprobe vhci-hcd`; install paket usbip. |
| `usbip-host is not available` | `sudo modprobe usbip-host`; cek `ls /sys/bus/usb/drivers/usbip-host`. |
| `auth token is too short` / token error | Buat token 32+ byte (`openssl rand -hex 32`), samakan di semua peer, atur di layar Pengaturan. |
| `Connection refused` | Daemon belum jalan, bind ke IP VPN yang salah, atau firewall. |
| Peer tidak muncul di Terima | Peer pengirim harus mendial `control_listen` peer penerima; cek `peers` di layar Pengaturan dan `journalctl -u usbflow-peer -f`. |
| Device tidak muncul setelah attach | Cek `dmesg`, `usbflow tui` layar Terima, dan `usbip_status`. |
| Attach sukses tapi device lambat/putus | Latensi/bandwidth; USB/IP tidak cocok untuk isochronous berat di link jauh. |
| `no free vhci port` | Tambah controller vhci atau kurangi attachment aktif; lihat `vhci/status`. |

Log daemon:

```bash
journalctl -u usbflow-peer -f
# foreground dengan log detail:
sudo usbflow --config /etc/usbflow/peer.toml --log-level debug
```

---

## Struktur proyek

```
usbflow/
├── Cargo.toml                 # workspace
├── Makefile                   # build/test/install unit peer
├── crates/
│   ├── usbip-proto/           # codec USB/IP v1.1.1, zero dependency
│   └── usbflow/
│       ├── src/
│       │   ├── auth.rs        # token preamble
│       │   ├── peer.rs        # daemon peer simetris (kirim + terima)
│       │   ├── peer_config.rs # config peer.toml + validasi + save
│       │   ├── node.rs        # sisi kirim: PortManager + USB/IP server
│       │   ├── node_config.rs # mapping config internal sisi kirim
│       │   ├── client_daemon.rs # sisi terima: kontrol + attach vhci
│       │   ├── client_config.rs # mapping config internal sisi terima
│       │   ├── client.rs      # handshake/import USB/IP + attach vhci
│       │   ├── control.rs     # protokol kontrol peer↔peer
│       │   ├── ports.rs       # arming/sync/restore port fisik
│       │   ├── daemon_state.rs # local.json / remote.json
│       │   ├── tui.rs         # TUI + editor semua setelan
│       │   ├── web.rs         # HTTP server minimal
│       │   ├── sysfs.rs       # enumerasi USB dari sysfs
│       │   ├── vhci.rs        # parser status + attach/detach vhci
│       │   ├── export.rs      # bind/unbind usbip-host, restore driver
│       │   └── bin/usbflow.rs # CLI: daemon default, tui, check, ports
│       ├── web/peer.html      # dashboard gabungan Kirim/Terima
│       └── tests/handshake.rs # integrasi TCP
├── deploy/
│   ├── peer.toml.example
│   └── usbflow-peer.service
└── docs/ARCHITECTURE.md
```

---

## Lisensi

MIT. Lihat `LICENSE`.

usbflow adalah implementasi independen. Protokol dan nama sysfs mengikuti USB/IP di kernel Linux (GPL-2.0); tidak ada kode kernel yang disalin.
