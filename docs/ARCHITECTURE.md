# Arsitektur usbflow

Dokumen ini menjelaskan keputusan desain, alur protokol, dan batas keamanan.

## 1. Pembagian control plane dan data plane

```
┌────────────────────────────── Rust (userspace) ──────────────────────────────┐
│  CLI / daemon                                                                │
│  • enumerasi sysfs          • router protokol port tunggal                   │
│  • bind/unbind driver       • handshake USB/IP v1.1.1                        │
│  • attach/detach vhci       • session monitor + state                        │
└───────────────────────────────────┬──────────────────────────────────────────┘
                                    │ tulis fd / atribut sysfs
┌───────────────────────────────────▼──────────────────────────────────────────┐
│  Kernel Linux                                                                │
│  • usbip-host: baca/tulis URB, iso/interrupt/bulk/control                    │
│  • vhci-hcd: host controller virtual, enumerate device, probe driver         │
└──────────────────────────────────────────────────────────────────────────────┘
```

Alasan tidak membuat semuanya di Rust:

1. **Membuat USB device virtual butuh host controller.** Userspace tidak bisa membuat device yang bisa di-probe oleh driver USB kernel. `vhci-hcd` memang disediakan untuk itu.
2. **Data plane kernel sudah benar dan cepat.** Ia menangani URB, isochronous, unlink, reset, error recovery, dan semua quirk USB. Menulis ulang di userspace berarti kehilangan kompatibilitas dan performa.
3. **TLS tidak mungkin setelah handoff.** `usbip_sockfd`/`vhci attach` mengambil referensi ke socket TCP mentah. Setiap byte setelah handshake harus berupa PDU USB/IP. Karena itu enkripsi dilakukan di layer bawah (WireGuard).

Ini juga arsitektur yang dipakai `usbipd`/`usbip` referensi; usbflow menggantikan control plane-nya dengan Rust dan menambahkan manajemen, ACL, state, dashboard, dan UX. HTTP dashboard, kontrol peer, dan USB/IP berbagi satu listener TCP tanpa autentikasi bawaan; lindungi dengan WireGuard/firewall.

## 2. Alur handshake

```
Peer receive side                                   Peer send side
      │                                                   │
      │ TCP connect ke port bersama ──────────────────────►│  peek byte pertama untuk routing
      │                                                   │  HTTP / kontrol / USB/IP
      │                                                   │  cek max_sessions
      │                                                   │
      │ OP_REQ_DEVLIST (0x8005) ──────────────────────────►│  enumerasi sysfs + ACL
      │ ◄──────────── OP_REP_DEVLIST + ndev + devices      │
      │                                                   │
      │ OP_REQ_IMPORT (0x8003) + busid ───────────────────►│  ACL + status + auto_bind
      │                                                   │  echo add > match_busid
      │                                                   │  echo busid > bind
      │                                                   │  echo <fd> > usbip_sockfd
      │                                                   │  (kernel mengambil socket)
      │ ◄──────── OP_REP_IMPORT + device descriptor       │  userspace masih menulis
      │                                                   │  reply di socket yang sama
      │ tulis fd > vhci attach                            │
      │ (kernel vhci mulai kirim URB)                     │
      │ ◄══════════════ data plane USB/IP ═══════════════►│  (kernel usbip-host)
```

Detail penting:

- Server melakukan **handoff ke kernel sebelum mengirim reply**, sama seperti `usbipd`. Kernel hanya mulai mengirim data setelah menerima `USBIP_CMD_SUBMIT` pertama dari client, jadi reply userspace tidak balapan dengan data plane.
- Client melakukan handshake di userspace, lalu menulis fd ke `vhci_hcd.0/attach`. Setelah itu client boleh exit; kernel memegang referensi socket sendiri.
- Jika pengiriman reply gagal setelah handoff, server menulis `-1` ke `usbip_sockfd` untuk membatalkan sesi.

## 3. Wire protocol

`crates/usbip-proto` mengimplementasikan:

```text
op_common (8 byte, big-endian):
  u16 version = 0x0111
  u16 code
  u32 status

usbip_usb_device (312 byte, packed):
  char path[256]
  char busid[32]
  u32 busnum, devnum, speed
  u16 idVendor, idProduct, bcdDevice
  u8  bDeviceClass, bDeviceSubClass, bDeviceProtocol
  u8  bConfigurationValue, bNumConfigurations, bNumInterfaces

usbip_usb_interface (4 byte):
  u8 bInterfaceClass, bInterfaceSubClass, bInterfaceProtocol, padding
```

Kode operasi:

| Code | Arti |
|---|---|
| `0x8005` | `OP_REQ_DEVLIST` |
| `0x0005` | `OP_REP_DEVLIST` (header + `u32 ndev` + device/interface) |
| `0x8003` | `OP_REQ_IMPORT` (header + `busid[32]`) |
| `0x0003` | `OP_REP_IMPORT` (header + device) |

Status: `0` OK, `1` NA, `2` busy, `3` device error, `4` no device, `5` server error.

Semua field integer big-endian. String di-NUL-terminate dan dipotong ke panjang field.

## 4. Export: bind ke `usbip-host`

Urutan sysfs (mengikuti `tools/usb/usbip/src/usbip_bind.c`):

```bash
# 1. lepas driver device-level saat ini (biasanya "usb" / usb_generic_driver)
echo "$BUSID" > /sys/bus/usb/drivers/$CURRENT_DRIVER/unbind

# 2. daftarkan busid agar stub_probe mau mengklaim device
echo "add $BUSID" > /sys/bus/usb/drivers/usbip-host/match_busid

# 3. bind
echo "$BUSID" > /sys/bus/usb/drivers/usbip-host/bind
```

`bind` saja tidak cukup: `stub_probe()` akan menolak device yang tidak ada di tabel `match_busid`.

Unbind:

```bash
echo "-1" > /sys/bus/usb/devices/$BUSID/usbip_sockfd   # jika sedang USED
echo "$BUSID" > /sys/bus/usb/drivers/usbip-host/unbind
echo "del $BUSID" > /sys/bus/usb/drivers/usbip-host/match_busid
echo "$BUSID" > /sys/bus/usb/drivers/usbip-host/rebind  # reprobe usb_generic + usbhid
```

`rebind` memicu `device_attach()`; USB core akan memilih `usb_generic_driver` dan mem-probe ulang interface driver (`usbhid`, `ftdi_sio`, ...). Fallback terakhir adalah `/sys/bus/usb/drivers_probe`.

State `managed` membedakan device yang **dibind oleh usbflow** dari device yang sudah diexport admin. usbflow hanya meng-unbind device yang ia bind sendiri.

### 4.1 USBGuard dinamis untuk ADB/MTP

Android mereset gadget USB ketika host mengonfigurasi lalu melepas driver
generik (misalnya saat `usbip-host` mengambil alih atau saat mode ADB+MTP
berganti). Selama port aktif, `PortManager` bersama modul `usbguard.rs`
mengelola aturan **temporary** USBGuard di posisi teratas rule set:

```text
block via-port "<busid>" label "usbflow"
```

Aturan hanya berlaku untuk busid port yang sedang di-enable dan membuat device
baru tetap unauthorized sampai `usbip-host` bind. Setelah bind, `export::ensure_authorized` memanggil
`usbguard allow-device via-port "<busid>"` (fallback sysfs `authorized=1` bila
CLI/daemon tidak tersedia). Saat port dinonaktifkan/shutdown, aturan dihapus
dan device diotorisasi lagi agar driver lokal bisa probe. Saat startup,
reconcile membersihkan sisa aturan berlabel `usbflow` (mis. setelah crash) dan
memasang ulang aturan untuk port yang tersimpan aktif. Bila `auto_authorize`
false, semua aturan berlabel `usbflow` dibersihkan dan tidak ada aturan baru.
Aturan ditambahkan dengan `append-rule --temporary`, sehingga usbflow tidak
pernah mengubah aturan lain. Perlu dicatat, `usbguard remove-rule` menyimpan
rule set aktif ke `rules.conf`; karena itu semua aturan usbflow berlabel
`usbflow` dan leftover-nya dibersihkan saat startup. Akses ke CLI dibatasi
timeout 1,5 detik dan hasil gagal tidak menghentikan export.

### 4.2 Manajemen USBGuard penuh

Selain perlindungan port otomatis, `usbguard.rs` membungkus CLI USBGuard untuk
operasi manajemen penuh yang independen dari kode GPL USBGuard (hanya memanggil
program `usbguard` sebagai proses eksternal):

- `snapshot` menggabungkan `list-devices`, `list-rules`, dan `get-parameter`
  (`ImplicitPolicyTarget`, `InsertedDevicePolicy`) menjadi JSON
  `UsbguardSnapshot`; parser menyimpan ID, target, rule mentah, nama, serial,
  VID:PID, via-port, dan label, serta membersihkan karakter kontrol.
- `apply_device` menjalankan `allow-device`/`block-device`/`reject-device`
  untuk device ID numerik, dengan `--permanent` opsional. `PortManager`
  mengingat block/reject manual per busid agar loop export tidak langsung
  mengotorisasi ulang device; aksi allow atau toggle ulang port membersihkan
  override tersebut.
- `append_rule` memvalidasi panjang, karakter kontrol, dan target awal
  (`allow`/`block`/`reject`/`match`) lalu memanggil `append-rule` dengan
  `--after` dan `--temporary` opsional. `remove_rule` memanggil `remove-rule`.
  Semua aturan sementara usbflow berlabel `usbflow` tetap direkonsiliasi oleh
  `reconcile`; penghapusan manual aturan tersebut akan dipulihkan pada siklus
  rekonsiliasi berikutnya bila port masih aktif.
- `set_parameter` memvalidasi nama dan nilai yang diizinkan sebelum
  `set-parameter`.

CLI diserialisasi dengan mutex agar snapshot, aksi UI, dan reconcile tidak
saling tumpang tindih, dan setiap pemanggilan dibatasi timeout 1,5 detik.
Endpoint sisi kirim:

| Method | Path | Body | Fungsi |
| :--- | :--- | :--- | :--- |
| `GET` | `/api/usbguard` | — | snapshot `{available, error, auto_authorize, devices, rules, parameters}` |
| `POST` | `/api/usbguard/devices` | `{id, target, permanent?}` | allow/block/reject device |
| `POST` | `/api/usbguard/rules` | `{action:"append", rule, after?, temporary?}` atau `{action:"remove", id}` | tambah/hapus aturan |
| `POST` | `/api/usbguard/parameters` | `{name, value}` | ubah parameter daemon |

Rute yang sama tersedia di bawah `/send/api/usbguard...` pada peer simetris, dan
alias `/api/usbguard...` di root peer diteruskan ke sisi kirim.
Bila CLI/daemon USBGuard tidak tersedia, `GET` mengembalikan `available: false`
dengan pesan error dan `POST` mengembalikan HTTP 400; tidak ada state usbflow
yang rusak. Dashboard `peer.html`/`node.html` menambahkan panel USBGuard dengan
mode runtime/permanen, dan TUI layar `5` menyediakan panel Perangkat, Aturan,
dan Parameter dengan poller terpisah (`GET /api/usbguard` lewat endpoint kirim).

## 5. Client: attach ke `vhci-hcd`

Status controller dibaca dari:

```
/sys/devices/platform/vhci_hcd.0/status
/sys/devices/platform/vhci_hcd.0/status.1   (jika ada controller kedua)
```

Format baris:

```
hub port sta spd dev      sockfd local_busid
hs  0000 004 000 00000000 000000 0-0
hs  0001 006 003 00010002 000012 1-2
```

- `sta = 4` (`VDEV_ST_NULL`) → port bebas.
- `sta = 6` (`VDEV_ST_USED`) → terpakai.
- Port `ss` (index 8..15) dipakai untuk SuperSpeed; `hs` untuk low/full/high.
- `devid = (busnum << 16) | devnum`.

Attach:

```bash
echo "$PORT $SOCKFD $DEVID $SPEED" > /sys/devices/platform/vhci_hcd.0/attach
```

Linux 6.1 memakai format numerik `devid`. Beberapa kernel lebih baru menerima busid; karena itu klien mencoba format `devid` lebih dulu lalu fallback ke:

```bash
echo "$PORT $SOCKFD $BUSID $SPEED" > .../attach
```

Detach:

```bash
echo "$PORT" > /sys/devices/platform/vhci_hcd.0/detach
```

## 6. Server: threading dan lifecycle

```
main thread
  └─ accept loop (nonblocking, 100 ms poll, cek shutdown flag)
       └─ thread per koneksi
            ├─ handshake USB/IP (tanpa auth)
            ├─ devlist / import
            └─ import sukses → spawn session monitor

session monitor (per device)
  └─ poll usbip_status tiap session_poll_secs
       ├─ status != USED → sesi selesai
       ├─ remove session hanya jika session id masih cocok
       └─ auto_unbind && managed → unbind + restore + hapus state
```

Lock:

- `device_ops` — menyerialkan bind/unbind/handoff. Mencegah dua import menulis `usbip_sockfd` bersamaan.
- `sessions` — map `busid -> Session { id, peer, started }`.
- `state` — `StateStore` untuk persistensi.
- `stats` — atomik.

`session id` penting: jika client lama putus lalu client baru langsung import device yang sama, monitor client lama tidak boleh meng-unbind device yang sekarang dipakai client baru. Monitor hanya bertindak jika id-nya masih yang terdaftar.

Shutdown (SIGINT/SIGTERM):

1. set flag;
2. accept loop berhenti;
3. `shutdown_all()` meng-unbind semua device `managed` (jika `auto_unbind`);
4. state disimpan kosong; driver asli dipulihkan.

Jika daemon crash setelah handoff, kernel tetap memegang socket dan sesi USB/IP bisa bertahan. Device tetap tercatat di state; saat daemon start lagi, state direkonsiliasi. Monitor sesi baru tidak otomatis dibuat untuk sesi lama — lepaskan lewat TUI/dashboard atau restart sesi USB/IP. (Roadmap: adopsi sesi lama.)

## 7. Port tunggal tanpa autentikasi

Untuk sementara autentikasi dihapus; keamanan bersandar pada LAN tepercaya atau WireGuard/Tailscale dan firewall. Satu listener TCP (`listen`, default `0.0.0.0:3240`) melayani semua layanan. Setiap koneksi masuk diklasifikasikan dari byte pertama dengan `TcpStream::peek` agar byte tersebut tidak dikonsumsi sebelum handler yang tepat mengambil alih:

- byte pertama `0x01` (high byte versi USB/IP `0x0111`) → USB/IP server, termasuk handoff socket ke kernel;
- byte pertama `{` → kontrol peer newline-JSON;
- huruf ASCII besar (method HTTP) → HTTP dashboard/API;
- byte lain ditolak tanpa diproses.

Handler USB/IP membaca penuh header dari socket yang sama; karena hanya `peek` yang dipakai saat routing, kernel tetap menerima stream USB/IP utuh. Batas koneksi diterapkan di dispatcher, web, kontrol, dan server. Karena USB/IP dan HTTP tidak punya autentikasi bawaan dan data USB plaintext, jangan ekspos port ini ke jaringan publik. Lihat README bagian Keamanan.

## 8. ACL

`allow`/`deny` adalah daftar pola case-insensitive dengan wildcard `*`:

```toml
allow = ["1-*", "046d:*"]
deny  = ["1-9"]
```

Device cocok jika **busid** atau **vid:pid** cocok dengan salah satu pola. `deny` dicek lebih dulu. `allow` kosong = tolak semua (daemon menolak start).

Hub (`bDeviceClass = 0x09`) selalu ditolak untuk mencegah loop dan rekursi.

## 9. Persistensi

`state_file` (default `/run/usbflow/state.json`) menyimpan:

```json
{
  "exports": {
    "1-2": {
      "original_driver": "usb",
      "managed": true,
      "exported_at": 1797388182
    }
  }
}
```

Ditulis atomik (`tmp` + `rename`, mode `0600`). Karena berada di `/run`, state hilang saat reboot — sesuai karena binding driver juga tidak bertahan reboot.

## 10. Kompatibilitas dan batasan

- Server dan client sama-sama Linux.
- Diuji pada kernel 7.0.0 (aarch64) dengan modul USB/IP 6.1-style.
- `vhci-hcd` 6.1 menolak `USB_SPEED_SUPER_PLUS`; usbflow men-attach device 10/20 Gbps sebagai SuperSpeed (5 Gbps). Device tetap enumerate; throughput dibatasi controller.
- Device dengan banyak konfigurasi: hanya konfigurasi aktif yang dibaca dari sysfs.
- Saat device diexport, interface sysfs-nya hilang, sehingga devlist bisa menampilkan `bNumInterfaces = 0`. Ini tidak memengaruhi data plane karena descriptor asli dikirim lewat URB.
- USB/IP tidak cocok untuk device isochronous berat (webcam/audio) di link berlatensi tinggi.
- Satu device tidak bisa dipakai dua host sekaligus.

## 11. Alternatif yang dipertimbangkan

| Pendekatan | Kenapa tidak dipilih |
|---|---|
| Implementasi penuh USB/IP data plane di userspace (usbfs + `USBDEVFS_SUBMITURB`) | Besar, rawan bug, kehilangan dukungan isochronous/quirk; tetap butuh `vhci-hcd` di client. Cocok sebagai fallback untuk server tanpa `usbip-host`. |
| TLS di userspace | Tidak bisa: kernel butuh socket mentah setelah handoff. |
| Virtual USB via gadget/configfs | Butuh UDC hardware; tidak berlaku untuk laptop biasa. |
| WebSocket/HTTP tunnel | Bukan USB/IP; tidak kompatibel dengan `vhci-hcd`. |

## 12. Ide pengembangan

1. **Adopsi sesi lama** setelah daemon restart (baca `usbip_status` + `vhci` peer).
2. **Hotplug watcher** (netlink udev) untuk auto-export device baru.
3. **Web UI** (Axum + HTMX) untuk daftar device, port, sesi, tombol attach/detach.
4. **Metrik** Prometheus: sesi aktif, byte URB dari `/sys/.../urbnum`, error.
5. **Fallback userspace** untuk server tanpa modul `usbip-host`.
6. **Peningkatan UX**: system tray, notifikasi desktop, profile per device.

## 10. Mode v2: peer simetris dan identitas port fisik

Mode klasik (bagian 1–9) memilih **device** lewat busid saat import. Mode v2 memindahkan keputusan ke **port fisik** supaya device yang dicabut/colok atau berganti mode tetap tertangkap. Satu-satunya mode operasional sekarang adalah **peer simetris**: menjalankan `usbflow` tanpa subcommand akan langsung menyalakan sisi kirim (port manager + USB/IP server + link kontrol keluar) dan sisi terima (listener kontrol + approval + attach vhci) dalam satu proses, satu config `peer.toml`, satu state directory, dan satu dashboard/TUI. Subcommand lama (`node`, `client`, `both`, `server`, dan CLI klasik) sudah dihapus; istilah "node" dan "client" di bagian ini hanya nama internal dua sisi peer.

### 10.0 Peer simetris

`PeerDaemon` membungkus `NodeDaemon` dan `ClientDaemon` dengan listener internal dimatikan (`new_embedded`), lalu memiliki satu listener TCP di `listen` yang melayani HTTP, kontrol, dan USB/IP sekaligus. Dispatcher mengintip byte pertama (`peek`) lalu meneruskan stream ke handler web, kontrol, atau USB/IP:

- `GET /api/state` mengembalikan `{peer, local, remote}`; `local` adalah snapshot sisi kirim, `remote` snapshot sisi terima.
- `/send/api/...` diteruskan ke handler sisi kirim; `/receive/api/...` ke sisi terima. Prefiks hanya cocok pada batas path (`/send/api/state`, bukan `/sender/...`). Manajemen USBGuard ada di `/send/api/usbguard...` karena berjalan di sisi fisik USB.
- Path state dipisah: `local.json` untuk port terpilih + daftar peer tujuan (tanpa perlu mengubah `peer.toml` dari dashboard), `remote.json` untuk approval, toggle port, dan attachment vhci.
- `peer_id` yang sama dengan identitas koneksi kontrol masuk ditolak, sehingga peer tidak pernah attach port-nya sendiri bila endpoint diri salah didaftarkan di `peers`.
- Untuk pertukaran dua arah, kedua peer saling mencantumkan endpoint port bersama satu sama lain di `peers`; peer yang hanya menerima tidak perlu mengisi `peers`, dan peer yang hanya mengirim cukup tidak didaftarkan di peer lain. Tidak ada autentikasi bawaan; lindungi port bersama lewat WireGuard/firewall/LAN tepercaya.
- Multidevice tetap per port: banyak port lokal dapat di-arm bersamaan, dan setiap port remote dari banyak peer mendapat slot vhci sendiri. Worker attach paralel per port, sementara langkah lokal pemilihan vhci + tulis `attach` diserialkan dengan mutex.
- Bila salah satu thread (kirim atau terima) berhenti atau menerima signal, `PeerDaemon` menghentikan keduanya agar driver lokal di-restore dan attachment vhci miliknya di-detach.

### 10.1 Port sebagai unit ekspor

Port root hub selalu ada, bahkan saat kosong:

```
/sys/bus/usb/devices/usb1/1-0:1.0/usb1-port3   -> busid 1-3
```

Sisi kirim peer meng-enumerasi direktori `usb<N>-port<M>` (butuh `-L`/canonicalize karena entri `/sys/bus/usb/devices` adalah symlink) dan menampilkan port kosong di dashboard. Saat user mencentang port:

```bash
echo "add 1-3" > /sys/bus/usb/drivers/usbip-host/match_busid
```

Entri `match_busid` dipertahankan selama port aktif. `stub_probe()` di kernel akan mengklaim device apa pun yang muncul di `1-3` **saat enumerasi**, sebelum udev atau daemon Rust sempat bereaksi. Inilah jalur cepat untuk mode transien. Daemon tetap menjalankan `sync()` setiap uevent/200 ms sebagai jaring pengaman:
- bila entri hilang, `arm()` mengembalikannya;
- bila device ada tetapi driver bukan `usbip-host`, `bind()` dipanggil;
- hub dan device di `vhci_hcd` tidak pernah diklaim.

Menonaktifkan port menghapusnya dari set aktif **sebelum** memanggil `unbind`, lalu `export::unbind()` melepas sesi (`usbip_sockfd = -1`), unbind `usbip-host`, `del match_busid`, dan `rebind` agar driver normal (`usb`, `usbhid`, ...) kembali. Urutan state-dulu ini penting: monitor thread tidak boleh meng-arm ulang port di antara restore dan update state. `export::unbind()` juga menolak menghapus entri `match_busid` bila device masih terikat: `del` pada entri yang terikat membuat status kernel `REMOV` dan `stub_disconnect()` berikutnya menabrak `BUG()`.

Satu batasan kernel: `del` hanya benar-benar menghapus entri berstatus `OTHER` (yang diset oleh atribut `rebind`), dan `rebind` langsung men-dereference `busid_priv->udev` sehingga tidak aman dipanggil saat port kosong. Port kosong yang di-disarm tetap tercantum di `match_busid` dengan status `ADDED`. Node menanganinya lewat `sync()`: setiap busid yang ter-arm tetapi tidak ada di selection dilepas segera setelah device muncul (`release_stale()`), sehingga driver lokal kembali dan client tidak pernah melihat port itu. Konsekuensinya, bila node sedang **mati**, device yang muncul di port kosong yang masih ter-arm bisa sempat diklaim `usbip-host`; saat node hidup lagi `sync()` melepasnya (bila port tidak diaktifkan). `sync()` memproses port aktif lebih dulu, baru melepas entri stale, agar `unbind()` yang lambat pada port nonaktif tidak menunda device baru di port aktif.

Tabel `match_busid` kernel dibatasi `MAX_BUSID = 16` entri. Setiap busid yang pernah di-arm dan belum pernah di-rebind memakai satu slot, termasuk port kosong yang sudah dinonaktifkan. Jangan mengaktifkan lebih dari 16 busid berbeda dalam masa hidup modul `usbip-host` yang sama.

Klaim device memakai retry adaptif: percobaan pertama langsung, lalu 100 ms / 250 ms / 500 ms. Ini menangkap mode yang hanya hidup singkat tanpa membanjiri log bila `bind()` gagal permanen.

Node sengaja **tidak** meng-unbind saat client putus (`auto_unbind = false`). Port tetap siap untuk device/mode berikutnya.

### 10.2 Kontrol node → client

Node mendial client (NAT-friendly), bukan sebaliknya:

```
node                                          client
  │ TCP connect ke client.listen ──────────────►│  dispatcher cek byte '{'
  │ {"type":"hello", node_id, usbip_port, ...} ►│  daftar node + port
  │ ◄────────── {"type":"welcome","approved":…} │  approve/pending/reject
  │ {"type":"ping"} / {"type":"state"} ────────►│  push perubahan
  │ ◄──────────────────────────── {"type":"pong"}│
```

Pesan adalah satu baris JSON (`serde` tagged enum). Batas satu baris 256 KiB. `state` dikirim hanya ketika snapshot port berubah (snapshot kontrol tidak menyertakan `updated_at`, jadi tidak ada version churn tiap tick), sehingga client tidak perlu polling untuk melihat device baru. Node mengirim `ping` tiap 2 detik dan client menjawab `pong`; kedua sisi memutus koneksi yang tidak menerima pesan selama 6–10 detik supaya TCP half-open tidak membuat node tampak online selamanya.

`welcome.approved = false` berarti node terdaftar tetapi port belum boleh dipakai. Client dapat menyetujui/menolak kapan saja; keputusan disimpan di `remote.json` dan dikirim ulang lewat `welcome`.

### 10.3 Client: rekonsiliasi attach

Setiap 100 ms client membandingkan keinginan dengan kenyataan:

1. **Keinginan**: node `approved && enabled && connected`, port `client_enabled && present && exported && !hub && (!in_use || sudah kita attach)`, dan device punya identitas. Gate `exported` mencegah import sebelum node selesai mem-bind device ke `usbip-host`.
2. **Kenyataan**: entri `Slot` di memori berisi vhci port, `busid`, `devid`, `sockfd`, `device_key`, status, dan waktu retry. `devid` + `sockfd` diverifikasi terhadap `vhci/status` sebelum detach agar nomor vhci yang dipakai ulang attachment lain tidak salah dilepas.
3. Bila `device_key` berubah (devnum, busid, speed, atau vid:pid berubah), vhci lama di-detach lalu device baru di-import dan di-attach ke port yang sama bila memungkinkan.
4. Bila vhci port hilang dari `status` (node restart, sesi USB/IP putus), slot ditandai error dan di-attach ulang pada tick berikutnya.
5. Bila port hilang sebentar (mode switch), vhci dibiarkan sampai `ABSENT_GRACE = 300 ms`; setelah itu di-detach.
6. Bila node putus, device dipertahankan selama `offline_grace_secs`; lewat itu semua slot node di-detach.

`device_key` dibentuk dari `busid:vid:pid:devnum:busnum:speed`. `devnum` berubah setiap re-enumerasi, jadi mode switch selalu terdeteksi walaupun busid tetap.

Setiap attach berjalan di worker thread sendiri: handshake jaringan (`client::prepare_import`) paralel tanpa lock, sedangkan langkah lokal `client::attach_imported` (pilih vhci port + tulis `attach`) diserialkan dengan satu mutex. Jadi node yang lambat/tidak terjangkau tidak menunda attach port lain. Attachment yang berhasil dicatat di `remote.json`; saat daemon start, hanya attachment yang tercatat dan cocok identitasnya (`devid`/`sockfd`/`busid`) yang di-detach, sehingga sisa run sebelumnya dibersihkan tanpa mengganggu port vhci milik proses lain.

### 10.4 Dashboard

HTTP/1.1 minimal (tanpa framework, tanpa TLS) dilayani oleh listener bersama `PeerDaemon` di `listen` untuk kedua sisi:

| Endpoint | Node | Client |
|---|---|---|
| `GET /` | dashboard port + client | dashboard node + port |
| `GET /api/state` | snapshot JSON | snapshot JSON |
| `POST /api/ports` | aktif/nonaktifkan port | aktif/nonaktifkan attach port |
| `POST /api/clients` | tambah/hapus endpoint client | — |
| `POST /api/nodes` | — | approve/reject/enable/disable/detach |
| `POST /api/settings` | — | toggle auto-approve |

Karena listener yang sama juga menerima peer remote, alamat bind diatur oleh `listen` (default `0.0.0.0:3240`, disarankan IP privat VPN). Dashboard tidak punya autentikasi HTTP; lindungi dengan firewall/VPN atau SSH tunnel.

Peer simetris menyajikan kedua tabel di atas dalam satu listener: dashboard utama di `/`, state gabungan di `/api/state`, dan rute peran di bawah `/send` (sisi kirim) serta `/receive` (sisi terima).

### 10.5 TUI dan editor config

`usbflow tui` adalah program terminal (ratatui + crossterm) yang menjadi **client HTTP** dari endpoint dashboard di atas sekaligus editor lokal untuk `peer.toml`. URL default diturunkan dari `listen` di `peer.toml` (alamat unspecified `0.0.0.0`/`::` dipetakan ke loopback). TUI memetakan satu URL dasar menjadi `.../send` dan `.../receive`, dan bisa dioverride dengan `--url` (mis. lewat SSH tunnel/VPN).

Layar `Sistem` (`3`) menampilkan status `systemctl is-active`/`is-enabled` serta kontrol start/stop (`Space`/`Enter`), enable/disable (`e`), dan restart (`p`) untuk `usbflow-peer.service` dan `usbguard.service`; unit yang belum terpasang ditangani tanpa crash. Layar `USBGuard` (`5`) menampilkan snapshot daemon dan meneruskan aksi allow/block/reject device, append/remove aturan, serta ganti parameter lewat API sisi kirim; mode aksi default sementara dan bisa diganti permanen dengan `p`. Bila USBGuard tidak tersedia, layar menampilkan status kosong yang jelas tanpa mengganggu layar lain. Layar `Atur` (`4`) memuat `PeerConfig` draft dari file (atau `PeerConfig::default()` bila file belum ada). Semua field dapat diubah: identitas, `listen` (satu port bersama), advertise, `peers`, state dir, dan seluruh knob runtime (`auto_approve`, `auto_attach`, grace/retry/timeout/max sessions/poll, `modprobe`, `auto_authorize`, log level). Field boolean di-toggle dengan `Space`/`Enter`; field teks/angka/list dibuka sebagai input overlay. `s` memvalidasi struktur (`PeerConfig::validate_structure`, termasuk validasi endpoint/angka) lalu menulis file secara atomik dengan mode `0600` lewat `PeerConfig::save`. Bila file belum ada, layar Atur menjadi layar awal. Perubahan file berlaku setelah daemon di-restart; TUI tidak menulis sysfs dan tetap bergantung pada API dashboard untuk aksi runtime.

Desainnya sengaja tidak menyentuh sysfs atau USB/IP langsung:

- Tiga thread poller mengambil `GET /api/state` untuk node dan client serta `GET /api/usbguard` untuk USBGuard secara periodik; TUI tidak pernah terblokir saat salah satu endpoint mati karena request memakai timeout dan hasilnya dikirim lewat channel.
- Satu action worker mengeksekusi `POST` berurutan dan melaporkan hasilnya ke event loop; setelah aksi berhasil, kedua poller dipaksa segera refresh.
- Snapshot terakhir dipertahankan saat polling gagal, sehingga tabel tetap terlihat dengan indikator `offline` dan pesan error; bila belum ada snapshot sama sekali, layar menampilkan panel error dan panduan.
- Semua keputusan tetap dijalankan daemon (pre-arm `match_busid`, sync, attach/detach vhci, approval), jadi TUI tidak menduplikasi state atau aturan keamanan.

Karena memakai API HTTP yang sama, TUI tidak menambah autentikasi baru: jangan ekspos dashboard ke jaringan yang tidak tepercaya.

### 10.6 Batas dan keamanan

- Tidak ada autentikasi bawaan untuk HTTP, kontrol, maupun USB/IP; tetap bukan enkripsi data. Jalankan hanya di LAN tepercaya/WireGuard dan batasi firewall.
- Node dan client berjalan sebagai root karena menulis sysfs; port bersama tidak boleh diekspos ke internet.
- Satu port fisik hanya bisa dipakai satu client pada satu waktu.
- Mode device yang lebih pendek dari waktu enumerasi + import tetap bisa terlewat; pre-arm memperkecil jendela, bukan menghilangkannya.
- Restart daemon akan menutup sesi kernel; client akan attach ulang otomatis.
