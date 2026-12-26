<div align="center">
  <img src="assets/banner.svg" alt="usbflow — USB over IP yang terasa native" width="100%">

  <br>

  ![License](https://img.shields.io/badge/license-MIT-22D3EE?style=flat-square)
  ![Rust](https://img.shields.io/badge/Rust-1.75%2B-818CF8?style=flat-square&logo=rust&logoColor=white)
  ![Linux](https://img.shields.io/badge/Linux-usbip--host%20%2B%20vhci--hcd-0EA5E9?style=flat-square&logo=linux&logoColor=white)
  ![USB/IP](https://img.shields.io/badge/USB%2FIP-v1.1.1-C084FC?style=flat-square)
  ![Tests](https://img.shields.io/badge/tests-83%20passing-22C55E?style=flat-square)

  <h3>Forward USB device antar mesin Linux secara realtime — seolah dicolok langsung.</h3>

  <p>
    Control plane ditulis penuh di <strong>Rust</strong>, data plane di <strong>kernel Linux</strong>
    (<code>usbip-host</code> + <code>vhci-hcd</code>).<br>
    Setiap instance adalah peer dua arah: bisa mengirim, menerima, atau keduanya sekaligus.
  </p>
</div>

---

**usbflow** menghadirkan kembali device USB Anda di mesin Linux lain sebagai device native — lengkap dengan driver aslinya (`usbhid`, `ftdi_sio`, `uvcvideo`, dan lainnya). Aplikasi apa pun dapat memakainya tanpa tahu bahwa device tersebut berada di mesin yang berbeda.

> **Singkatnya:** satu binary, satu file config, satu dashboard, dua arah.

## Arsitektur

<div align="center">
  <img src="assets/architecture.svg" alt="Arsitektur usbflow: dua peer simetris dengan control plane Rust dan kernel data plane" width="100%">
</div>

Satu proses `usbflow` menjalankan kedua sisi sekaligus:

| Sisi | Yang dilakukan |
| :--- | :--- |
| **Kirim** | Meng-enumerasi port USB fisik lokal, meng-*arm* port terpilih di `usbip-host`, lalu menerbitkannya ke peer tujuan melalui koneksi kontrol keluar yang NAT-friendly. |
| **Terima** | Membuka listener kontrol untuk peer lain, melakukan approval, lalu meng-attach port remote yang aktif ke `vhci-hcd`. Setiap port remote mendapat vhci port sendiri. |

- **Satu `peer.toml` untuk kedua arah**, satu dashboard web, satu TUI, dan satu binary `usbflow`.
- **Semua pengaturan tersedia di TUI.** Tekan `s` di layar Pengaturan untuk validasi dan menyimpan perubahan secara atomik dengan mode `0600`. Jika config belum ada, `usbflow tui` langsung membuka layar Pengaturan.
- **Multi-device dan multi-peer.** Satu peer dapat mengirim banyak port fisik sekaligus dan menerima banyak port dari banyak peer. Handshake jaringan berjalan paralel per port; hanya langkah attach lokal yang diserialkan.
- **Tahan replug dan mode switch.** Port tetap di-*arm* di `usbip-host/match_busid` walaupun sedang kosong. Saat device dicabut, di-replug, atau berganti mode, port tetap milik usbflow dan device baru langsung diekspor ulang.
- **Simetris tanpa saling kunci.** Peer menolak koneksi kontrol yang membawa `peer_id`-nya sendiri, jadi salah konfigurasi endpoint diri tidak akan membuat device ter-attach balik ke mesin asal. Untuk saling kirim, daftarkan endpoint kontrol satu sama lain di `peers`; peer yang hanya menerima cukup tidak mengisi `peers`, dan peer yang hanya mengirim cukup tidak perlu didaftarkan di peer lain.

## Fitur

| | |
| :--- | :--- |
| **Peer dua arah** | Setiap instance bisa mengirim port lokal dan menerima port remote sekaligus. |
| **USB/IP v1.1.1** | Wire-compatible dengan `usbip` Linux; socket diserahkan ke kernel `usbip-host` + `vhci-hcd`. |
| **Ekspor per port fisik** | Pre-arm `match_busid`, auto-klaim saat device muncul, tetap siap saat replug, driver asli dipulihkan saat port dinonaktifkan. |
| **Konfigurasi dari TUI** | Semua field `peer.toml` dapat diubah dan disimpan dari terminal dengan validasi sebelum menulis file. TUI juga bisa start/restart/stop service `usbflow-peer`, generate token file acak mode `0600`, dan menyalin token ke clipboard terminal. |
| **Dashboard gabungan** | Halaman Kirim dan Terima dalam satu endpoint HTTP, dengan API `/send/api/...` dan `/receive/api/...`. |
| **Protokol kontrol** | Newline-delimited JSON di atas TCP, token yang sama dengan USB/IP, push state agar reattach tidak menunggu polling. |
| **Deteksi cepat** | Uevent netlink dengan polling fallback, ditambah deteksi vhci mati dan attach ulang otomatis setelah peer restart atau sesi USB/IP putus. |
| **Persistent state** | `local.json` dan `remote.json` di `state_dir`. |
| **Hardening** | Validasi busid anti path-traversal, penolakan hub/virtual device, atomic config/state write, serta dashboard dengan pengecekan Host/Origin, batas koneksi, escaping output, dan header keamanan. |
| **Test** | Test unit + integrasi TCP untuk auth, protokol USB/IP, config, TUI HTTP/config editor, dan routing API peer. |

---

## Mulai cepat

### 1. Yang harus di-install

`usbflow` membutuhkan **Linux dan modul kernel USB/IP**. Paket/CLI `usbip`
**tidak diperlukan** karena `usbflow` bekerja langsung lewat sysfs.

| Kebutuhan | Wajib? | Keterangan |
| :--- | :--- | :--- |
| Modul kernel `usbip-core`, `usbip-host`, `vhci-hcd` | Wajib di **kedua mesin** | Untuk mengekspor port (Kirim) dan meng-attach device virtual (Terima). Cek dengan `modinfo usbip-host vhci-hcd`. |
| Root (`sudo`) | Wajib | Menulis sysfs, bind `usbip-host`, attach `vhci-hcd`, dan mengelola service. |
| `git`, `make`, linker C, Rust 1.75+ (`rustc` + `cargo`) | Wajib jika build dari source | Linker C: `build-essential` (Debian/Ubuntu) atau `gcc` (Fedora). |
| systemd | Disarankan | Untuk service `usbflow-peer`; menjalankan di foreground tetap bisa tanpa systemd. |
| `usbguard` | Opsional | Hanya untuk mengekspor HP Android dengan ADB/USB debugging di mesin pengirim; lihat [Android ADB](#android-adb-usb-debugging). |
| `openssl` | Opsional | Hanya untuk membuat token manual di luar TUI (`openssl rand -hex 32`). TUI bisa membuat token sendiri. |
| WireGuard (`wg`) / Tailscale | Sangat disarankan | Enkripsi transport. USB/IP tidak mengenkripsi data; jangan lewat internet tanpa VPN. |

Cek dan muat modul di **kedua mesin**:

```bash
modinfo usbip-host vhci-hcd
sudo modprobe usbip-host vhci-hcd
ls /sys/bus/usb/drivers/usbip-host /sys/bus/usb/drivers/vhci_hcd >/dev/null && echo "modul USB/IP siap"
```

Jika `modinfo` atau `modprobe` gagal karena modul tidak tersedia, pasang paket
modul kernel yang sesuai dengan kernel yang sedang berjalan. Nama paketnya
tergantung distro/kernel; contoh di bawah hanya perlu dijalankan bila modul
memang belum ada:

```bash
# Debian / Ubuntu
sudo apt update
sudo apt install "linux-modules-extra-$(uname -r)"

# Fedora
sudo dnf install kernel-modules-extra
```

Jika paket untuk kernel tersebut tidak ditemukan, cek paket kernel yang
tersedia di repo distro Anda (misalnya `apt-cache search linux-modules-extra`
atau `dnf search kernel-modules-extra`), lalu pasang yang cocok dengan
`uname -r`.

Paket `usbip`/`linux-tools-generic` (bila tersedia di repo Anda) hanya berisi
utilitas CLI `usbip` dan **tidak dipakai** oleh `usbflow`. Jika modul kernel
sudah tersedia (built-in atau terpasang lewat paket kernel), tidak perlu
install paket apa pun untuk USB/IP.

Pasang Rust 1.75+ (pilih salah satu):

```bash
# Cara yang disarankan: rustup
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"

# Alternatif: paket distro, pastikan `rustc --version` >= 1.75
# sudo apt install cargo rustc
```

Pasang alat build dasar:

```bash
# Debian / Ubuntu
sudo apt install -y git make build-essential curl

# Fedora
sudo dnf install -y git make gcc curl
```

Untuk Android ADB (opsional, hanya di mesin yang mengekspor HP):

```bash
sudo apt install usbguard   # Fedora: sudo dnf install usbguard
```

### 2. Build & install

#### Instalasi satu perintah

```bash
curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh | bash
```

Script akan memeriksa/memasang alat build dan paket modul kernel bila perlu, memuat `usbip-host`/`vhci-hcd`, memasang Rust 1.75+ lewat rustup bila belum ada, clone dan build dari source, menjalankan test, lalu memasang `/usr/local/bin/usbflow` serta unit `usbflow-peer.service`. Jika `/etc/usbflow/peer.toml` sudah ada, script meng-*enable* dan me-restart service agar binary baru langsung dipakai; config dan token yang sudah ada tidak pernah ditimpa. Script memakai `sudo` bila dijalankan sebagai user biasa.

Untuk melihat script sebelum menjalankan:

```bash
curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh -o install.sh
less install.sh
bash install.sh
```

Opsi tambahan (lewat `bash -s --`):

```bash
# Pasang USBGuard + aturan ADB bila rules.conf belum ada
curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh | bash -s -- --with-usbguard

# Lebih cepat / tanpa start service
curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh | bash -s -- --skip-tests --no-start

# Build dari checkout lokal / ref tertentu
bash install.sh --src /path/ke/usbflow --skip-tests
bash install.sh --ref v0.1.0
```

Dukungan package manager untuk instalasi dependensi otomatis: `apt` (Debian/Ubuntu), `dnf` (Fedora), dan `pacman` (Arch). Di distro lain, pasang kebutuhan pada bagian prasyarat di atas terlebih dahulu; script tetap bisa build bila alat dan modul kernel sudah tersedia.

#### Build manual

Build dan uji sebagai user biasa:

```bash
git clone https://github.com/unthenamed/usbflow.git
cd usbflow
cargo build --release
cargo test --workspace
```

Lalu pasang binary dan unit service:

```bash
sudo install -m 0755 target/release/usbflow /usr/local/bin/usbflow
sudo install -m 0644 deploy/usbflow-peer.service /etc/systemd/system/usbflow-peer.service
sudo systemctl daemon-reload
```

Perintah di atas sama dengan isi `make install` (`sudo make install` juga bisa dipakai jika `cargo` tersedia di `PATH` root). `daemon-reload` diperlukan agar systemd membaca unit yang baru dipasang. File config tidak dibuat otomatis — buat melalui `sudo usbflow tui` lalu simpan dari layar Pengaturan.

### 3. Siapkan token

Semua peer wajib memakai token yang sama. Pilih salah satu:

- **Lewat TUI (disarankan):** isi `Auth token file` (default `/etc/usbflow/token`), lalu di layar Pengaturan tekan `g` untuk membuat token acak 64 karakter mode `0600`. Tekan `c` untuk menyalin token ke clipboard terminal (OSC 52) agar bisa ditempel ke peer lain. Jika file token sudah ada, `g` meminta konfirmasi dengan menekan `g` sekali lagi sebelum menimpa.
- **Manual:** buat file token dengan permission ketat:

```bash
sudo install -d -m0750 /etc/usbflow
openssl rand -hex 32 | sudo tee /etc/usbflow/token >/dev/null
sudo chmod 600 /etc/usbflow/token
```

Jika memilih `Auth token` inline (tanpa file), isi token panjang yang sama di semua peer lewat field `Auth token`.

### 4. Konfigurasi lewat TUI

Misalkan VPS berada di `10.8.0.1` dan laptop di `10.8.0.3` (contoh alamat WireGuard; sesuaikan dengan jaringan Anda):

```bash
sudo usbflow tui
```

1. Jika `/etc/usbflow/peer.toml` belum ada, TUI langsung terbuka di layar **Pengaturan** (tab `[3] Atur`).
2. Pilih baris dengan `↑`/`↓` atau `j`/`k`, tekan `Enter`/`Space` untuk mengubah:
   - `Peer ID`, `Nama`, `USB/IP listen`, `Advertise`, `Control listen`, `Peer tujuan`, `Web listen`, `State dir`
   - `Auto-approve`, `Auto-attach`, `Offline grace`, `Retry`, `Handshake timeout`, `Max sessions`, `Poll sesi`, `Modprobe`, `Auto-authorize (USBGuard)`, `Log level`
   - `Auth wajib`, `Auth token`, `Auth token file`, `Token min len`
3. Tekan `s` untuk validasi dan menyimpan ke `peer.toml` (mode `0600`). Untuk config default `/etc/usbflow/peer.toml`, TUI otomatis meng-*enable* lalu start/restart service `usbflow-peer` sehingga perubahan langsung berlaku. Jika config belum valid (mis. file token belum ada), config tetap tersimpan tetapi daemon tidak dijalankan dan errornya ditampilkan di TUI.
4. Di layar Pengaturan, `p` menjalankan ulang/start service, `x` menghentikan service, `g` membuat token file acak, dan `c` menyalin token ke clipboard terminal. `p`/`x` hanya mengelola config default `/etc/usbflow/peer.toml`; simpan perubahan dengan `s` sebelum menekan `p`.
5. Keluar dengan `q`.

Contoh config untuk laptop (`10.8.0.3`) yang bertukar port dua arah dengan VPS (`10.8.0.1`):

```toml
peer_id = "laptop-rumah"
name = "Laptop Rumah"
usbip_listen = "10.8.0.3:3240"
control_listen = "10.8.0.3:3241"
peers = ["10.8.0.1:3241"]
web_listen = "127.0.0.1:8080"
state_dir = "/var/lib/usbflow"
auto_approve = true
auto_attach = true

[auth]
required = true
token_file = "/etc/usbflow/token"
```

Di VPS, tukar alamatnya (`10.8.0.1` sebagai listen dan `10.8.0.3:3241` di `peers`) dengan token yang sama. Referensi lengkap tersedia di [`deploy/peer.toml.example`](deploy/peer.toml.example).

### 5. Jalankan daemon

TUI sudah otomatis meng-*enable* dan menjalankan service saat config default disimpan, dan layar Pengaturan punya tombol keyboard `p` (start/restart) serta `x` (stop). Untuk menjalankan atau memeriksa secara manual:

```bash
# Sebagai service
sudo systemctl enable --now usbflow-peer
sudo systemctl status usbflow-peer

# Atau foreground
sudo usbflow --config /etc/usbflow/peer.toml
```

Buka dashboard melalui SSH tunnel:

```bash
ssh -L 8080:127.0.0.1:8080 10.8.0.1
# lalu buka http://127.0.0.1:8080
```

Di dashboard atau TUI:

- **Kirim** — aktifkan port fisik lokal yang ingin diekspor dan tambahkan endpoint kontrol peer tujuan.
- **Terima** — peer yang mendial masuk akan muncul; setujui (atau biarkan `auto_approve = true`), lalu aktifkan port yang ingin di-attach. Port aktif di peer pengirim langsung muncul otomatis.

---

## Referensi CLI

```bash
usbflow                    # jalankan daemon peer dua arah (default)
usbflow tui                # TUI: pengaturan, status, dan kontrol
usbflow check              # validasi config + lingkungan kernel
usbflow ports              # tampilkan port USB lokal dan status kirim
usbflow ports --json
```

Semua perintah menerima `--config <path>` (default `/etc/usbflow/peer.toml`, env `USBFLOW_CONFIG`).

## TUI

`usbflow tui` adalah **client HTTP** ke dashboard peer (`/send/api/...` dan `/receive/api/...`) sekaligus editor config lokal. Tampilannya ringkas dalam tiga layar — **Kirim**, **Terima**, dan **Atur** — dengan tabel status yang diringkas dan semua setelan tetap bisa diubah. Untuk config default `/etc/usbflow/peer.toml`, TUI juga mengontrol service systemd `usbflow-peer`; TUI sendiri tidak menulis sysfs secara langsung.

```bash
sudo usbflow tui                         # config default /etc/usbflow/peer.toml
sudo usbflow tui --config /path/peer.toml
usbflow tui --url http://127.0.0.1:8080  # dashboard lewat SSH tunnel/VPN
usbflow tui --refresh-ms 300
```

| Layar / panel | Tombol | Aksi |
| :--- | :--- | :--- |
| Global | `1` / `2` / `3` | Pindah layar Kirim / Terima / Pengaturan |
| Global | `s` | Validasi dan simpan setelan ke file config; untuk config default otomatis enable + start/restart `usbflow-peer` |
| Pengaturan | `p` | Start/restart service `usbflow-peer` (config default, setelah perubahan disimpan) |
| Pengaturan | `x` | Stop service `usbflow-peer` (service tetap enabled) |
| Pengaturan | `g` | Generate token acak ke `Auth token file` (mode `0600`); jika file sudah ada, tekan `g` sekali lagi untuk konfirmasi |
| Pengaturan | `c` | Salin token aktif ke clipboard terminal lewat OSC 52 (tanpa menampilkan token di layar) |
| Global | `Tab` / `Shift-Tab` | Pindah fokus panel (layar Kirim/Terima) |
| Global | `↑` `↓` atau `j` `k` | Pindah pilihan |
| Global | `r` | Segarkan sekarang (polling latar juga berjalan) |
| Global | `?` | Bantuan; `q` / `Ctrl-C` keluar |
| Pengaturan | `Enter` / `Space` | Ubah setelan atau toggle on/off |
| Pengaturan | `↑` `↓` / `j` `k` | Pindah baris setelan |
| Kirim · Port USB | `Space` / `Enter` | Aktif/nonaktifkan ekspor port fisik |
| Kirim · Peer tujuan | `a` / `d` | Tambah endpoint peer tujuan / hapus endpoint terpilih |
| Terima · Peer | `a` / `x` | Setujui / tolak peer |
| Terima · Peer | `Space` / `e` | Aktif/nonaktifkan peer |
| Terima · Peer | `d` | Detach semua device milik peer |
| Terima · Port | `Space` / `Enter` | Aktif/nonaktifkan auto-attach port |

Header menampilkan status `online`/`offline` kedua sisi; `[3] Atur*` berarti ada perubahan config yang belum disimpan. Baris ringkasan Pengaturan menampilkan status service (`active`/`inactive` dan `enabled`/`disabled`). Jika salah satu endpoint tidak dapat dihubungi, layar itu menampilkan error dan terus mencoba ulang; layar Pengaturan tetap bisa dipakai.

`g` hanya berlaku saat mode token file aktif (`Auth token file` terisi dan `Auth token` kosong). Token yang dihasilkan 64 karakter hex (atau lebih jika `Token min len` lebih besar), ditulis atomik dengan mode `0600`, dan tidak pernah ditampilkan di layar. `c` memakai clipboard terminal via OSC 52; sebagian terminal atau multiplexer perlu mengaktifkan dukungan OSC 52/clipboard.

## Perilaku yang perlu diketahui

- Peer **tidak** melepas device saat peer lain putus. Port tetap diekspor agar mode berikutnya bisa langsung diambil. Ini disengaja.
- Menonaktifkan port di sisi Kirim adalah jalur normal yang melepas `usbip-host` dan mengembalikan driver asli. Saat peer dimatikan, port yang sedang berisi device juga di-restore.
- Port kosong yang dinonaktifkan masih tercatat di `match_busid` (batasan kernel: `del` tidak menghapus entri `ADDED`, dan `rebind` tidak aman tanpa device). Begitu device muncul di port itu, peer langsung melepasnya dan mengembalikan driver lokal; peer remote tidak pernah melihatnya.
- Selama peer **mati**, device yang muncul di port kosong yang masih ter-arm bisa tertahan di `usbip-host` sampai peer dijalankan lagi (lalu langsung dilepas bila port tidak aktif). Karena itu, nonaktifkan port atau pastikan peer hidup saat mencolok device baru.
- Tabel `match_busid` kernel hanya punya **16 slot** (`MAX_BUSID`). Jangan memilih lebih dari 16 busid berbeda; port nonaktif yang kosong tetap memakai slot sampai device pernah dilepas lewat `rebind`.
- Peer menganggap dirinya pemilik `usbip-host` di mesin itu; jangan jalankan `usbip bind` manual untuk port yang sama saat peer aktif.
- Satu port fisik hanya bisa dipakai satu peer penerima pada satu waktu (batasan USB).
- Satu peer boleh menerima dari banyak peer sekaligus; setiap port mendapat vhci port sendiri. Attachment vhci dicatat di `remote.json` dan sisa attachment miliknya dibersihkan saat start ulang.
- Kontrol dan USB/IP memakai token yang sama; tetap jalankan di WireGuard/Tailscale karena data USB tidak dienkripsi userspace.

---

## Keamanan

> [!WARNING]
> USB/IP **tidak punya autentikasi maupun enkripsi** di protokolnya. usbflow menambahkan token sebelum handshake, tetapi setelah handshake socket diserahkan ke kernel dan **data USB tetap plaintext di jaringan**.

Aturan praktis:

1. **Wajib** jalankan di atas WireGuard/Tailscale/SSH tunnel bila melewati jaringan publik.
2. Bind listener ke IP privat WireGuard, mis. `usbip_listen = "10.8.0.3:3240"` di laptop dan `usbip_listen = "10.8.0.1:3240"` di VPS, serta `control_listen` ke IP WireGuard masing-masing.
3. Firewall port USB/IP dan kontrol hanya di interface VPN.
4. Dashboard web default `127.0.0.1:8080` dan tidak punya autentikasi HTTP; akses lewat SSH tunnel atau lindungi dengan firewall.
5. Jangan export keyboard/mouse/input device yang sedang dipakai tanpa sadar — device akan lepas dari mesin asal.
6. Token bukan pengganti enkripsi. Simpan di file mode `0600` (`/etc/usbflow/token`) atau isi `auth.token` lewat TUI; file config ditulis mode `0600`. Tombol `c` di TUI mengirim token ke clipboard terminal lewat OSC 52 — hanya lakukan di sesi terminal yang tepercaya, dan bersihkan clipboard setelah selesai membagikannya.
7. Satu device hanya untuk satu peer penerima pada satu waktu. Ini batasan USB, bukan bug.

Contoh WireGuard di laptop (`10.8.0.3`):

```ini
[Interface]
Address = 10.8.0.3/24
ListenPort = 51820
PrivateKey = ...

[Peer]
# VPS 10.8.0.1
PublicKey = ...
AllowedIPs = 10.8.0.1/32
Endpoint = <IP-publik-VPS>:51820
PersistentKeepalive = 25
```

Di VPS (`10.8.0.1`), `Address = 10.8.0.1/24` dan `AllowedIPs = 10.8.0.3/32` untuk peer laptop. Tambahkan `Endpoint`/`PersistentKeepalive` di sisi yang berada di belakang NAT.

## Troubleshooting

```bash
sudo usbflow check --config /etc/usbflow/peer.toml
sudo usbflow tui --config /etc/usbflow/peer.toml
sudo usbflow ports --config /etc/usbflow/peer.toml
```

| Gejala | Penyebab / solusi |
| :--- | :--- |
| `config ... belum ada` | Jalankan `sudo usbflow tui`, isi layar Pengaturan (`3`), tekan `s`, baru jalankan `usbflow`. |
| `vhci-hcd is not available` | `sudo modprobe vhci-hcd`; jika modul tidak ada pasang paket modul kernel (`linux-modules-extra-$(uname -r)` di Debian/Ubuntu, `kernel-modules-extra` di Fedora). Paket CLI `usbip` tidak diperlukan. |
| `usbip-host is not available` | `sudo modprobe usbip-host`; cek `ls /sys/bus/usb/drivers/usbip-host`. Jika modul tidak ada, pasang paket modul kernel seperti di atas. |
| Peer di dashboard/TUI `offline` atau log `connection timed out` | Cek VPN dulu: `sudo wg show` (harus ada handshake baru) atau status Tailscale. Pastikan firewall mengizinkan TCP `3240` dan `3241` dari subnet VPN, lalu cek `systemctl status usbflow-peer` dan `sudo usbflow check` di peer tujuan. |
| Android ADB tetap `present`/`exported` lalu hilang | Pastikan `usbguard` terpasang/aktif dan aturan `block with-interface one-of { ff:42:01 }` berada sebelum `allow`; `auto_authorize` di config harus `true`. Lihat [Android ADB](#android-adb-usb-debugging). |
| `auth token is too short` / token error | Di layar Pengaturan pilih `Auth token file` lalu tekan `g` untuk generate token, atau buat manual (`openssl rand -hex 32`); samakan token di semua peer. |
| `c` tidak menyalin token | Terminal/multiplexer belum mendukung OSC 52. Aktifkan dukungan clipboard terminal, atau salin token file secara lokal (mis. `wl-copy`/`xclip`); jangan tempel token ke chat/log. |
| `Connection refused` | Daemon belum jalan, bind ke IP VPN yang salah, atau firewall. |
| Peer tidak muncul di Terima | Peer pengirim harus mendial `control_listen` peer penerima; cek `peers` di layar Pengaturan dan `journalctl -u usbflow-peer -f`. |
| Device tidak muncul setelah attach | Cek `dmesg`, `usbflow tui` layar Terima, dan `usbip_status`. |
| Attach sukses tapi device lambat/putus | Latensi/bandwidth; USB/IP tidak cocok untuk isochronous berat di link jauh. |
| `no free vhci port` | Tambah controller vhci atau kurangi attachment aktif; lihat `vhci/status`. |
| Port HP Android/ADB terus `present`/`exported` lalu hilang | Lihat [Android ADB (USB debugging)](#android-adb-usb-debugging) di bawah. |

### Android ADB (USB debugging)

Jika port terus-menerus `present`/`exported` lalu hilang saat HP Android dengan
USB debugging diekspor, ini bukan bug protokol USB/IP atau `vhci-hcd`. Saat
device sudah dikonfigurasi driver `usb` generik, `usbip-host` melepas driver itu
lebih dulu; `usb_generic_driver_disconnect()` memanggil
`usb_set_configuration(udev, -1)` dan gadget ADB/composite Android langsung
reset atau disconnect. Akibatnya sesi USB/IP putus saat enumerasi dan port
terlihat hidup-mati.

Pilihan solusi:

- **ADB lewat jaringan (paling sederhana):** biarkan HP terpasang ke laptop dan
  bagikan ADB server lewat WireGuard, mis. jalankan `adb -a -P 5037 nodaemon
  server` di laptop lalu arahkan klien di VPS dengan
  `ADB_SERVER_SOCKET=tcp:10.8.0.3:5037 adb devices` (batasi akses firewall).
  Alternatifnya aktifkan Wireless Debugging di HP.
- **USBGuard (didukung otomatis oleh usbflow):** blokir interface ADB agar
  device tidak dikonfigurasi driver generik sebelum `usbip-host` melakukan
  bind. Setelah bind berhasil, usbflow otomatis memanggil
  `usbguard allow-device via-port "<busid>"`; bila CLI/daemon USBGuard tidak
  tersedia, usbflow menulis `authorized=1` ke sysfs lalu memverifikasinya.
  Hanya device pada port yang di-enable di usbflow yang diotorisasi. Perilaku
  ini bisa dimatikan lewat setelan `Auto-authorize (USBGuard)` di layar
  **Atur** TUI (atau `auto_authorize = false` di `peer.toml`) bila Anda ingin
  mengatur otorisasi sepenuhnya sendiri.

  Contoh aturan di `/etc/usbguard/rules.conf` (gabungkan dengan aturan yang
  sudah ada; jangan menimpa kebijakan yang sedang dipakai):

  ```text
  block with-interface one-of { ff:42:01 }
  allow
  ```

  ```bash
  sudo apt install usbguard
  sudo chmod 0600 /etc/usbguard/rules.conf
  sudo systemctl enable --now usbguard
  ```

  Urutan aturan penting: aturan `block` harus sebelum `allow`. Untuk HP yang
  sudah tercolok saat boot, tambahkan `usbcore.authorized_default=0` pada
  kernel command line agar device tidak sempat dikonfigurasi driver generik
  sebelum USBGuard dan usbflow siap. Unit `usbflow-peer.service` juga sudah
  diurutkan setelah `usbguard.service` bila layanan itu aktif.
- **Patch kernel `usbip-host`:** tambahkan callback `.match` pada
  `struct usb_device_driver stub_driver` yang memakai tabel `match_busid`.
  Dengan begitu `usbip-host` mengambil alih device pada enumerasi pertama
  sebelum driver generik mengonfigurasinya. Patch perlu dibangun ulang untuk
  kernel yang dipakai dan biasanya belum ditandatangani.
- **Mode non-ADB:** MTP atau mode USB lain umumnya tidak memicu reset karena
  tidak ada gadget debugging yang bereaksi terhadap unconfigure.

Log daemon:

```bash
journalctl -u usbflow-peer -f
# foreground dengan log detail:
sudo usbflow --config /etc/usbflow/peer.toml --log-level debug
```

## Struktur proyek

```text
usbflow/
├── assets/
│   ├── logo.svg                 # logo utama
│   ├── banner.svg               # banner README
│   └── architecture.svg         # diagram arsitektur
├── Cargo.toml                   # workspace
├── Makefile                     # build / test / install unit peer
├── crates/
│   ├── usbip-proto/             # codec USB/IP v1.1.1, zero dependency
│   └── usbflow/
│       ├── src/
│       │   ├── auth.rs          # token preamble
│       │   ├── peer.rs          # daemon peer simetris (kirim + terima)
│       │   ├── peer_config.rs   # config peer.toml + validasi + save
│       │   ├── node.rs          # sisi kirim: PortManager + USB/IP server
│       │   ├── node_config.rs   # mapping config internal sisi kirim
│       │   ├── client_daemon.rs # sisi terima: kontrol + attach vhci
│       │   ├── client_config.rs # mapping config internal sisi terima
│       │   ├── client.rs        # handshake/import USB/IP + attach vhci
│       │   ├── control.rs       # protokol kontrol peer↔peer
│       │   ├── ports.rs         # arming/sync/restore port fisik
│       │   ├── daemon_state.rs  # local.json / remote.json
│       │   ├── tui.rs           # TUI + editor semua setelan
│       │   ├── web.rs           # HTTP server minimal + hardening
│       │   ├── sysfs.rs         # enumerasi USB dari sysfs
│       │   ├── vhci.rs          # parser status + attach/detach vhci
│       │   ├── export.rs        # bind/unbind usbip-host, restore driver
│       │   └── bin/usbflow.rs   # CLI: daemon default, tui, check, ports
│       ├── web/peer.html        # dashboard gabungan Kirim/Terima
│       └── tests/handshake.rs   # integrasi TCP
├── deploy/
│   ├── peer.toml.example
│   └── usbflow-peer.service
└── docs/ARCHITECTURE.md
```

## Aset visual

<div align="center">
  <img src="assets/logo.svg" alt="Logo usbflow" width="120">
</div>

- [`assets/logo.svg`](assets/logo.svg) — logo utama usbflow.
- [`assets/banner.svg`](assets/banner.svg) — banner hero untuk README.
- [`assets/architecture.svg`](assets/architecture.svg) — diagram arsitektur peer simetris.

## Lisensi

MIT. Lihat [`LICENSE`](LICENSE).

usbflow adalah implementasi independen. Protokol dan nama sysfs mengikuti USB/IP di kernel Linux (GPL-2.0); tidak ada kode kernel yang disalin.
