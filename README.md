<div align="center">
  <img src="assets/banner.svg" alt="usbflow — USB over IP yang terasa native" width="100%">

  <br>

  ![License](https://img.shields.io/badge/license-MIT-22D3EE?style=flat-square)
  ![Rust](https://img.shields.io/badge/Rust-1.75%2B-818CF8?style=flat-square&logo=rust&logoColor=white)
  ![Linux](https://img.shields.io/badge/Linux-usbip--host%20%2B%20vhci--hcd-0EA5E9?style=flat-square&logo=linux&logoColor=white)
  ![USB/IP](https://img.shields.io/badge/USB%2FIP-v1.1.1-C084FC?style=flat-square)
  ![Tests](https://img.shields.io/badge/tests-78%20passing-22C55E?style=flat-square)

  <h3>Forward USB device antar mesin Linux secara realtime — seolah dicolok langsung.</h3>

  <p>
    Control plane ditulis penuh di <strong>Rust</strong>, data plane di <strong>kernel Linux</strong>
    (<code>usbip-host</code> + <code>vhci-hcd</code>).<br>
    Setiap instance adalah peer dua arah: bisa mengirim, menerima, atau keduanya sekaligus.
  </p>
</div>

---

**usbflow** menghadirkan kembali device USB Anda di mesin Linux lain sebagai device native — lengkap dengan driver aslinya (`usbhid`, `ftdi_sio`, `uvcvideo`, dan lainnya). Aplikasi apa pun dapat memakainya tanpa tahu bahwa device tersebut berada di mesin yang berbeda.

> **Singkatnya:** satu binary, satu file config `/etc/usbflow/usbflow`, satu port bersama (HTTP, kontrol, USB/IP), FlowGuard selalu aktif, dua arah.

## Arsitektur

<div align="center">
  <img src="assets/architecture.svg" alt="Arsitektur usbflow: dua peer simetris dengan control plane Rust dan kernel data plane" width="100%">
</div>

Satu proses `usbflow` menjalankan kedua sisi sekaligus:

| Sisi | Yang dilakukan |
| :--- | :--- |
| **Kirim** | Meng-enumerasi port USB fisik lokal, meng-*arm* port terpilih di `usbip-host`, lalu menerbitkannya ke peer tujuan melalui koneksi kontrol keluar yang NAT-friendly. |
| **Terima** | Menerima koneksi kontrol di port bersama, melakukan approval, lalu meng-attach port remote yang aktif ke `vhci-hcd`. Setiap port remote mendapat vhci port sendiri. |

- **Satu file `usbflow` dan satu port untuk kedua arah.** HTTP dashboard, kontrol peer, dan USB/IP berbagi listener TCP yang sama; satu dashboard web, satu TUI, dan satu binary `usbflow`. File config berada di `/etc/usbflow/usbflow`.
- **FlowGuard menyatu dan selalu aktif per port.** Tidak ada opsi on/off dan tidak ada paket, daemon, CLI, atau file config terpisah. Port yang sedang dipakai untuk ekspor dikunci di level controller/device, lalu device diotorisasi setelah `usbip-host` mengambil alih; port yang tidak dipakai tetap bebas untuk driver lokal. Default asli controller disimpan di `guard.json` dan dikembalikan saat port terakhir di controller itu dinonaktifkan atau daemon berhenti.
- **Semua pengaturan di TUI.** Hanya sepuluh field ringkas; tekan `s` di layar **Atur** (`4`) untuk validasi dan menyimpan perubahan secara atomik dengan mode `0600`. Jika config belum ada, `usbflow tui` langsung membuka layar Atur. Setiap baris menampilkan petunjuk singkat saat dipilih.
- **Multi-device dan multi-peer.** Satu peer dapat mengirim banyak port fisik sekaligus dan menerima banyak port dari banyak peer. Handshake jaringan berjalan paralel per port; hanya langkah attach lokal yang diserialkan.
- **Tahan replug dan mode switch.** Port tetap di-*arm* di `usbip-host/match_busid` walaupun sedang kosong. Saat device dicabut, di-replug, atau berganti mode, port tetap milik usbflow dan device baru langsung diekspor ulang.
- **Simetris tanpa saling kunci.** Peer menolak koneksi kontrol yang membawa `peer_id`-nya sendiri, jadi salah konfigurasi endpoint diri tidak akan membuat device ter-attach balik ke mesin asal. Untuk saling kirim, daftarkan endpoint port bersama satu sama lain di `peers`.

## Fitur

| | |
| :--- | :--- |
| **Peer dua arah** | Setiap instance bisa mengirim port lokal dan menerima port remote sekaligus. |
| **USB/IP v1.1.1** | Wire-compatible dengan `usbip` Linux; socket diserahkan ke kernel `usbip-host` + `vhci-hcd`. |
| **Ekspor per port fisik** | Pre-arm `match_busid`, auto-klaim saat device muncul, tetap siap saat replug, driver asli dipulihkan saat port dinonaktifkan. |
| **FlowGuard bawaan** | Kebijakan otorisasi per port langsung lewat sysfs kernel, tanpa dependensi eksternal; default controller dipulihkan otomatis. |
| **TUI empat layar** | **Kirim**, **Terima**, **Sistem**, **Atur** dengan navigasi keyboard cepat, panel responsif, dan petunjuk per field. |
| **Dashboard gabungan** | Halaman Kirim dan Terima dalam satu endpoint HTTP, dengan API `/send/api/...` dan `/receive/api/...` serta status FlowGuard. |
| **Protokol kontrol** | Newline-delimited JSON di atas TCP pada port bersama yang sama dengan USB/IP dan HTTP, push state agar reattach tidak menunggu polling. |
| **Deteksi cepat** | Uevent netlink dengan polling fallback, ditambah deteksi vhci mati dan attach ulang otomatis setelah peer restart atau sesi USB/IP putus. |
| **Persistent state** | `local.json`, `remote.json`, dan `guard.json` di `state_dir`. |
| **Hardening** | Validasi busid anti path-traversal, penolakan hub/virtual device, atomic config/state write, serta dashboard dengan pengecekan Host/Origin, batas koneksi, escaping output, dan header keamanan. |
| **Test** | Test unit + integrasi TCP untuk protokol USB/IP, config, FlowGuard per-port, TUI HTTP/config editor, router API peer, dan klasifikasi protokol port bersama. |

---

## Mulai cepat

### 1. Yang perlu disiapkan

`usbflow` hanya membutuhkan **Linux dan modul kernel USB/IP**. Paket/CLI `usbip` dan paket kebijakan USB eksternal **tidak diperlukan** karena semuanya bekerja langsung lewat sysfs.

| Kebutuhan | Wajib? | Keterangan |
| :--- | :--- | :--- |
| Modul kernel `usbip-core`, `usbip-host`, `vhci-hcd` | Wajib di **kedua mesin** | Untuk mengekspor port (Kirim) dan meng-attach device virtual (Terima). Cek dengan `modinfo usbip-host vhci-hcd`. |
| Root (`sudo`) | Wajib | Menulis sysfs, bind `usbip-host`, attach `vhci-hcd`, dan mengelola service. |
| `git`, `make`, linker C, Rust 1.75+ (`rustc` + `cargo`) | Wajib jika build dari source | Linker C: `build-essential` (Debian/Ubuntu) atau `gcc` (Fedora). |
| systemd | Disarankan | Untuk service `usbflow-peer`; menjalankan di foreground tetap bisa tanpa systemd. |
| WireGuard (`wg`) / Tailscale | Wajib bila lewat jaringan tidak tepercaya | Enkripsi transport. USB/IP dan kontrol tidak punya autentikasi bawaan serta data USB plaintext; jangan lewat internet tanpa VPN. |

Cek dan muat modul di **kedua mesin**:

```bash
modinfo usbip-host vhci-hcd
sudo modprobe usbip-host vhci-hcd
ls /sys/bus/usb/drivers/usbip-host /sys/devices/platform/vhci_hcd.0/status >/dev/null && echo "modul USB/IP siap"
```

Jika `modinfo` atau `modprobe` gagal karena modul tidak tersedia, pasang paket modul kernel yang sesuai dengan kernel yang sedang berjalan:

```bash
# Debian / Ubuntu
sudo apt update
sudo apt install "linux-modules-extra-$(uname -r)"

# Fedora
sudo dnf install kernel-modules-extra
```

Pasang Rust 1.75+ (pilih salah satu):

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"
```

Pasang alat build dasar:

```bash
# Debian / Ubuntu
sudo apt install -y git make build-essential curl

# Fedora
sudo dnf install -y git make gcc curl
```

### 2. Build & install

#### Instalasi satu perintah

```bash
curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh | bash
```

Script akan memeriksa/memasang alat build dan paket modul kernel bila perlu, memuat `usbip-host`/`vhci-hcd`, memasang Rust 1.75+ lewat rustup bila belum ada, clone dan build dari source, menjalankan test, lalu memasang `/usr/local/bin/usbflow` serta unit `usbflow-peer.service`. Jika `/etc/usbflow/usbflow` sudah ada, script meng-*enable* dan me-restart service agar binary baru langsung dipakai; config yang sudah ada tidak pernah ditimpa.

Opsi tambahan (lewat `bash -s --`):

```bash
# Lebih cepat / tanpa start service
curl -fsSL https://raw.githubusercontent.com/unthenamed/usbflow/main/install.sh | bash -s -- --skip-tests --no-start

# Build dari checkout lokal / ref tertentu
bash install.sh --src /path/ke/usbflow --skip-tests
bash install.sh --ref v0.1.0
```

Dukungan package manager untuk instalasi dependensi otomatis: `apt` (Debian/Ubuntu), `dnf` (Fedora), dan `pacman` (Arch).

#### Build manual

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

Perintah di atas sama dengan isi `make install` (`sudo make install` juga bisa dipakai jika `cargo` tersedia di `PATH` root). File config tidak dibuat otomatis — buat melalui `sudo usbflow tui` lalu simpan dari layar Atur.

> [!NOTE]
> Config lama dengan field seperti `auto_authorize`, `retry_ms`, `modprobe`, `[auth]`, atau `usbip_listen` tidak lagi dibaca. Semua pengaturan kini berada di `/etc/usbflow/usbflow` dengan field yang lebih ringkas (lihat [`deploy/usbflow.example`](deploy/usbflow.example)).

### 3. Siapkan jaringan tepercaya

usbflow saat ini **belum memiliki autentikasi bawaan**. Satu port melayani dashboard HTTP, kontrol peer, dan USB/IP sekaligus, jadi jalankan hanya di LAN tepercaya atau di atas WireGuard/Tailscale dan batasi port tersebut lewat firewall. Jangan mengekspos port ke internet publik; data USB tetap plaintext di jaringan meski berada di atas VPN.

Default port bersama adalah `3240`. Bind ke alamat VPN privat, mis. `listen = "10.8.0.3:3240"` di laptop dan `listen = "10.8.0.1:3240"` di VPS.

### 4. Konfigurasi lewat TUI

```bash
sudo usbflow tui
```

1. Jika `/etc/usbflow/usbflow` belum ada, TUI langsung terbuka di layar **Atur** (tab `4`).
2. Hanya ada sepuluh setelan ringkas:
   - `Peer ID`, `Nama`, `Listen`, `Advertise`, `Peer tujuan`, `State dir`
   - `Auto-approve`, `Auto-attach`, `Offline grace`, `Log level`
3. Pilih baris dengan `↑`/`↓` atau `j`/`k`. Petunjuk singkat untuk baris terpilih muncul di bawah ringkasan config.
4. Tekan `Enter`/`Space` untuk mengubah field teks atau toggle on/off. Tekan `s` untuk validasi dan menyimpan ke `/etc/usbflow/usbflow` (mode `0600`). Untuk config default, TUI otomatis meng-*enable* lalu start/restart service `usbflow-peer`.
5. Layar **Sistem** (`3`) menampilkan status `usbflow-peer` dan FlowGuard. `Space`/`Enter` aktif/nonaktif service, `e` enable/disable saat boot, `p` restart. FlowGuard tidak punya saklar karena selalu aktif.
6. Keluar dengan `q`.

Contoh config untuk laptop (`10.8.0.3`) yang bertukar port dua arah dengan VPS (`10.8.0.1`):

```toml
peer_id = "laptop-rumah"
name = "Laptop Rumah"
listen = "10.8.0.3:3240"
peers = ["10.8.0.1:3240"]
state_dir = "/var/lib/usbflow"
auto_approve = true
auto_attach = true
```

Di VPS, tukar alamatnya (`listen = "10.8.0.1:3240"` dan `peers = ["10.8.0.3:3240"]`). Referensi lengkap tersedia di [`deploy/usbflow.example`](deploy/usbflow.example).

### 5. Jalankan daemon

```bash
# Sebagai service
sudo systemctl enable --now usbflow-peer
sudo systemctl status usbflow-peer

# Atau foreground
sudo usbflow --config /etc/usbflow/usbflow
```

Buka dashboard di port bersama, mis. `http://10.8.0.1:3240/` lewat VPN. Bila perlu lewat SSH tunnel:

```bash
ssh -L 8080:10.8.0.1:3240 10.8.0.1
# lalu buka http://127.0.0.1:8080
```

Di dashboard atau TUI:

- **Kirim** — aktifkan port fisik lokal yang ingin diekspor dan tambahkan endpoint port bersama peer tujuan.
- **Terima** — peer yang mendial masuk akan muncul; setujui (atau biarkan `auto_approve = true`), lalu aktifkan port yang ingin di-attach.
- **FlowGuard** — status per port tampil di strip status dan layar Sistem/dashboard. Port aktif dikunci sampai `usbip-host` mengambil alih; port nonaktif dan hub tetap bebas.

---

## Referensi CLI

```bash
usbflow                    # jalankan daemon peer dua arah (default)
usbflow tui                # TUI: pengaturan, status, dan kontrol
usbflow check              # validasi config + lingkungan kernel
usbflow ports              # tampilkan port USB lokal dan status kirim
usbflow ports --json
```

Semua perintah menerima `--config <path>` (default `/etc/usbflow/usbflow`, env `USBFLOW_CONFIG`). Daemon, `check`, dan pengelolaan service lewat TUI memerlukan root (`sudo`); `ports` dapat dijalankan sebagai user biasa.

## TUI

`usbflow tui` adalah **client HTTP** ke dashboard peer (`/send/api/...` dan `/receive/api/...`) sekaligus editor config lokal. Tampilannya ringkas dalam empat layar — **Kirim**, **Terima**, **Sistem**, **Atur** — dengan strip status untuk kirim, terima, `service`, dan `flowguard`.

```bash
sudo usbflow tui                         # config default /etc/usbflow/usbflow
sudo usbflow tui --config /path/usbflow
usbflow tui --url http://10.8.0.1:3240   # dashboard lewat VPN
usbflow tui --url http://127.0.0.1:8080  # dashboard lewat SSH tunnel
usbflow tui --refresh-ms 300
```

| Layar / panel | Tombol | Aksi |
| :--- | :--- | :--- |
| Global | `1` / `2` / `3` / `4` | Pindah layar Kirim / Terima / Sistem / Atur |
| Global | `s` | Validasi dan simpan setelan ke file config; untuk config default otomatis enable + start/restart `usbflow-peer` |
| Global | `Tab` / `Shift-Tab` | Pindah fokus panel (Kirim/Terima) |
| Global | `↑` `↓` atau `j` `k` | Pindah pilihan |
| Global | `r` | Segarkan sekarang (polling latar juga berjalan) |
| Global | `?` | Bantuan; `q` / `Ctrl-C` keluar |
| Sistem | `Space` / `Enter` | Aktifkan atau hentikan `usbflow-peer` |
| Sistem | `e` | Enable/disable `usbflow-peer` saat boot |
| Sistem | `p` | Restart `usbflow-peer` |
| Atur | `Enter` / `Space` | Ubah setelan atau toggle on/off |
| Atur | `↑` `↓` / `j` `k` | Pindah baris setelan (petunjuk tampil di bawah ringkasan) |
| Kirim · Port USB | `Space` / `Enter` | Aktif/nonaktifkan ekspor port fisik |
| Kirim · Peer tujuan | `a` / `d` | Tambah endpoint peer tujuan / hapus endpoint terpilih |
| Terima · Peer | `a` / `x` | Setujui / tolak peer |
| Terima · Peer | `Space` / `e` | Aktif/nonaktifkan peer |
| Terima · Peer | `d` | Detach semua device milik peer |
| Terima · Port | `Space` / `Enter` | Aktif/nonaktifkan auto-attach port |

Strip status di bawah tab menampilkan status `online`/`offline` kirim dan terima, state `service`, serta FlowGuard (`aktif`, `siaga`, `gangguan`, dan jumlah port terkunci). Tab `4 Atur●` berarti ada perubahan config yang belum disimpan. Jika salah satu endpoint tidak dapat dihubungi, layar itu menampilkan error dan terus mencoba ulang; layar Atur tetap bisa dipakai.

## Perilaku yang perlu diketahui

- **FlowGuard selalu aktif.** Tidak ada opsi untuk mematikannya. Untuk setiap controller yang memiliki port aktif, `authorized_default` disimpan lalu di-set `0`; device di port aktif tetap unauthorized sampai `usbip-host` bind, lalu diotorisasi. Device di port nonaktif, hub, dan device virtual tidak dikunci. Saat port terakhir di controller dinonaktifkan atau daemon shutdown, nilai default asli dipulihkan. State `guard.json` membuat pemulihan tetap berjalan setelah crash/restart.
- **Tidak mengganggu port lain.** FlowGuard hanya menyentuh controller/device yang terkait port aktif; controller tanpa port aktif tidak diubah.
- Peer **tidak** melepas device saat peer lain putus. Port tetap diekspor agar mode berikutnya bisa langsung diambil.
- Menonaktifkan port di sisi Kirim adalah jalur normal yang melepas `usbip-host` dan mengembalikan driver asli. Saat peer dimatikan, port yang sedang berisi device juga di-restore.
- Port kosong yang dinonaktifkan masih tercatat di `match_busid` (batasan kernel: `del` tidak menghapus entri `ADDED`, dan `rebind` tidak aman tanpa device). Begitu device muncul di port itu, peer langsung melepasnya dan mengembalikan driver lokal; peer remote tidak pernah melihatnya.
- Selama peer **mati**, device yang muncul di port kosong yang masih ter-arm bisa tertahan di `usbip-host` sampai peer dijalankan lagi. Karena itu, nonaktifkan port atau pastikan peer hidup saat mencolok device baru.
- Tabel `match_busid` kernel hanya punya **16 slot** (`MAX_BUSID`). Jangan memilih lebih dari 16 busid berbeda.
- Peer menganggap dirinya pemilik `usbip-host` di mesin itu; jangan jalankan `usbip bind` manual untuk port yang sama saat peer aktif.
- Satu port fisik hanya bisa dipakai satu peer penerima pada satu waktu (batasan USB).
- Satu peer boleh menerima dari banyak peer sekaligus; setiap port mendapat vhci port sendiri. Attachment vhci dicatat di `remote.json` dan sisa attachment miliknya dibersihkan saat start ulang.
- HTTP dashboard, kontrol, dan USB/IP berbagi satu port; tetap jalankan di WireGuard/Tailscale atau LAN tepercaya.

---

## Keamanan

> [!WARNING]
> usbflow **belum memiliki autentikasi maupun enkripsi** bawaan. Satu port melayani dashboard HTTP, kontrol peer, dan **USB/IP yang plaintext** di protokolnya. Setelah handshake, socket diserahkan ke kernel sehingga data USB tetap tidak terenkripsi oleh userspace.

Aturan praktis:

1. **Wajib** jalankan hanya di LAN tepercaya atau di atas WireGuard/Tailscale/SSH tunnel bila melewati jaringan publik.
2. Bind listener ke IP privat WireGuard, mis. `listen = "10.8.0.3:3240"` di laptop dan `listen = "10.8.0.1:3240"` di VPS.
3. Firewall port bersama `3240` hanya di interface VPN/terpercaya; jangan buka ke internet publik.
4. Dashboard web berbagi port `3240` dan tidak punya autentikasi HTTP; batasi dengan firewall, izin WireGuard, atau SSH tunnel.
5. Jangan export keyboard/mouse/input device yang sedang dipakai tanpa sadar — device akan lepas dari mesin asal.
6. Autentikasi sengaja dihapus untuk sementara dan akan ditinjau lagi nanti; jangan anggap port ini aman diekspos tanpa lapisan jaringan tepercaya.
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
sudo usbflow check --config /etc/usbflow/usbflow
sudo usbflow tui --config /etc/usbflow/usbflow
sudo usbflow ports --config /etc/usbflow/usbflow
```

| Gejala | Penyebab / solusi |
| :--- | :--- |
| `config ... belum ada` | Jalankan `sudo usbflow tui`, isi layar Atur (`4`), tekan `s`. Untuk config default, TUI otomatis enable dan start service `usbflow-peer`; untuk foreground/custom jalankan `sudo usbflow --config <path>`. |
| `vhci-hcd is not available` | `sudo modprobe vhci-hcd`; jika modul tidak ada pasang paket modul kernel (`linux-modules-extra-$(uname -r)` di Debian/Ubuntu, `kernel-modules-extra` di Fedora). Paket CLI `usbip` tidak diperlukan. |
| `usbip-host is not available` | `sudo modprobe usbip-host`; cek `ls /sys/bus/usb/drivers/usbip-host`. Jika modul tidak ada, pasang paket modul kernel seperti di atas. |
| Peer di dashboard/TUI `offline` atau log `connection timed out` | Cek VPN dulu: `sudo wg show` (harus ada handshake baru) atau status Tailscale. Pastikan firewall mengizinkan TCP `3240` (port bersama) dari subnet VPN, lalu cek `systemctl status usbflow-peer` dan `sudo usbflow check` di peer tujuan. |
| Android ADB tetap `present`/`exported` lalu hilang | Pastikan layar Sistem menunjukkan FlowGuard `aktif`. FlowGuard otomatis mengunci port aktif dan mengotorisasi device setelah `usbip-host` bind. Lihat [Android ADB](#android-adb-usb-debugging). |
| `adb devices` di mesin penerima: `no permissions` | Pasang `android-udev-rules` (biasanya terbawa paket `adb`), tambahkan user ke grup `plugdev` (`sudo usermod -aG plugdev $USER`), restart `adb` server, lalu login ulang atau jalankan ulang sesi. Pastikan device muncul sebagai `root:plugdev` dengan mode `0660`. |
| `adb devices` menampilkan `unauthorized` | Buka kunci layar HP dan setujui prompt **Allow USB debugging** untuk kunci ADB mesin penerima. |
| `Connection refused` | Daemon belum jalan, bind ke IP VPN yang salah, atau firewall. |
| Peer tidak muncul di Terima | Peer pengirim harus mendial `listen` peer penerima; cek `peers` di layar Atur dan `journalctl -u usbflow-peer -f`. |
| Device tidak muncul setelah attach | Cek `dmesg`, `usbflow tui` layar Terima, dan `usbip_status`. |
| Attach sukses tapi device lambat/putus | Latensi/bandwidth; USB/IP tidak cocok untuk isochronous berat di link jauh. |
| `no free vhci port` | Tambah controller vhci atau kurangi attachment aktif; lihat `vhci/status`. |
| FlowGuard menampilkan `gangguan` | Cek pesan di layar Sistem/dashboard. Pastikan daemon berjalan sebagai root dan `/sys/bus/usb` dapat ditulis. Nilai default controller tetap tersimpan di `guard.json` sampai pemulihan berhasil. |

### Android ADB (USB debugging)

Jika port terus-menerus `present`/`exported` lalu hilang saat HP Android dengan
USB debugging diekspor, ini bukan bug protokol USB/IP atau `vhci-hcd`. Saat
device sudah dikonfigurasi driver `usb` generik, `usbip-host` melepas driver itu
lebih dulu; `usb_generic_driver_disconnect()` memanggil
`usb_set_configuration(udev, -1)` dan gadget ADB/composite Android langsung
reset atau disconnect. Akibatnya sesi USB/IP putus saat enumerasi dan port
terlihat hidup-mati.

FlowGuard menangani ini secara otomatis untuk setiap port yang sedang dipakai:
controller default dikunci (`authorized_default = 0`) dan device di port aktif
dibiarkan unauthorized sampai `usbip-host` memilikinya, lalu diotorisasi lewat
sysfs. Port yang tidak dipakai tidak disentuh dan tetap bebas untuk driver
lokal. Tidak ada aturan global yang memblokir semua port, tidak ada file
kebijakan terpisah, dan tidak ada daemon tambahan yang perlu dipasang.

- **ADB lewat jaringan (alternatif):** bagikan ADB server lewat WireGuard, mis.
  jalankan `adb -a -P 5037 nodaemon server` di laptop lalu arahkan klien di VPS
  dengan `ADB_SERVER_SOCKET=tcp:10.8.0.3:5037 adb devices`.
- **Mode non-ADB:** MTP atau mode USB lain umumnya tidak memicu reset karena
  tidak ada gadget debugging yang bereaksi terhadap unconfigure.

Log daemon:

```bash
journalctl -u usbflow-peer -f
# foreground dengan log detail:
sudo usbflow --config /etc/usbflow/usbflow --log-level debug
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
│       │   ├── peer.rs          # daemon peer simetris (kirim + terima)
│       │   ├── peer_config.rs   # config /etc/usbflow/usbflow + validasi
│       │   ├── node.rs          # sisi kirim: PortManager + USB/IP server
│       │   ├── node_config.rs   # mapping config internal sisi kirim
│       │   ├── client_daemon.rs # sisi terima: kontrol + attach vhci
│       │   ├── client_config.rs # mapping config internal sisi terima
│       │   ├── client.rs        # handshake/import USB/IP + attach vhci
│       │   ├── control.rs       # protokol kontrol peer↔peer
│       │   ├── ports.rs         # arming/sync/restore port fisik
│       │   ├── guard.rs         # FlowGuard: kebijakan otorisasi per port
│       │   ├── daemon_state.rs  # local.json / remote.json
│       │   ├── tui.rs           # TUI empat layar + editor setelan
│       │   ├── web.rs           # HTTP server minimal + hardening
│       │   ├── sysfs.rs         # enumerasi USB dari sysfs
│       │   ├── vhci.rs          # parser status + attach/detach vhci
│       │   ├── export.rs        # bind/unbind usbip-host, restore driver
│       │   └── bin/usbflow.rs   # CLI: daemon default, tui, check, ports
│       ├── web/peer.html        # dashboard gabungan Kirim/Terima + FlowGuard
│       ├── web/node.html        # dashboard node + FlowGuard
│       └── tests/handshake.rs   # integrasi TCP
├── deploy/
│   ├── usbflow.example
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

usbflow adalah implementasi independen. Protokol dan nama sysfs mengikuti USB/IP di kernel Linux (GPL-2.0); tidak ada kode kernel yang disalin. FlowGuard ditulis ulang dari nol di Rust memakai antarmuka sysfs kernel dan tidak menyalin kode pihak lain.
