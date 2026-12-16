# Arsitektur usbflow

Dokumen ini menjelaskan keputusan desain, alur protokol, dan batas keamanan.

## 1. Pembagian control plane dan data plane

```
┌────────────────────────────── Rust (userspace) ──────────────────────────────┐
│  CLI / daemon                                                                │
│  • enumerasi sysfs          • ACL + token                                    │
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

Ini juga arsitektur yang dipakai `usbipd`/`usbip` referensi; usbflow menggantikan control plane-nya dengan Rust dan menambahkan manajemen, ACL, auth, state, dan UX.

## 2. Alur handshake

```
Client (usbflow)                                   Server (usbflowd)
      │                                                   │
      │ TCP connect ─────────────────────────────────────►│
      │                                                   │  cek max_sessions
      │ [opsional] "USBFLOW/1 AUTH <token>\n" ───────────►│  constant-time compare
      │ ◄──────────────────────────── "USBFLOW/1 OK\n"    │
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
            ├─ auth + handshake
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

Jika daemon crash setelah handoff, kernel tetap memegang socket dan sesi USB/IP bisa bertahan. Device tetap tercatat di state; saat daemon start lagi, state direkonsiliasi. Monitor sesi baru tidak otomatis dibuat untuk sesi lama — jalankan `usbflow unbind <busid>` bila perlu. (Roadmap: adopsi sesi lama.)

## 7. Autentikasi

Preamble dilakukan **sebelum** PDU USB/IP:

```
C: USBFLOW/1 AUTH <token>\n
S: USBFLOW/1 OK\n
```

- Server membaca 8 byte pertama. Jika sama dengan `USBFLOW/`, ia membaca sisa baris (maks 1024 byte).
- Jika bukan preamble, byte tersebut diperlakukan sebagai header USB/IP. Bila `auth.required = true`, server mengirim reply dengan status `ST_NA` lalu menutup koneksi.
- Perbandingan token constant-time terhadap panjang maksimum.
- Token tidak pernah dicetak di log; `Debug` untuk `AuthConfig` meredaksinya.

Batas keamanan: token melindungi **handshake**, bukan **data**. Data USB tetap plaintext. Lihat README bagian Keamanan.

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
