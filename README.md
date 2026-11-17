# epson-resetter

Resetter waste ink pad & alat perawatan printer **Epson L-series** untuk
GNU/Linux, ditulis dalam Rust. Dibangun melalui reverse engineering paket
`Epson L3110 Resetter` / `Resetter EPSON L1210...` (Windows) — lapisan
transport protokolnya diekstrak dari driver asli dan diimplementasikan ulang
secara bersih (clean-room) untuk Linux.

Model: **L3110** dan keluarga **L1210** (L1210/L1211/L1216/L1250/L1251/L1256/
L3210/L3211/L3216/L3250/L3251/L3256/L5290/L5296).

> Aplikasi ini hanya berkomunikasi dengan printer Anda sendiri via USB.
> Reset waste ink pad adalah prosedur servis resmi yang biasanya dilakukan
> teknisi; lakukan jika pemadaman tinta (ink pad) sudah benar-benar penuh
> dan wadah/penyaring tinta limbah fisik sudah dibersihkan.

## Fitur

Dua binary:

- **`epson-resetter`** — CLI
- **`epson-resetter-gui`** — antarmuka grafis (egui/eframe), padanan AdjProg:
  langkah berurutan **(1) Deteksi Printer → (2) Cek Status Counter →
  (3) Reset** (dengan konfirmasi). Deteksi mengisi otomatis dropdown
  *Printer*, transport, device (`usb bus:addr` / `/dev/usb/lpN`) dan model
  dari string produk USB. Hasil status tampil sebagai kartu
  *Waste Ink Pad Counter* gaya AdjProg (poin, max 20800/41000, progress bar,
  level Aman/Menuju penuh/Penuh) plus panel log hexdump.

CLI:

- `list` — daftar printer Epson USB yang terdeteksi
- `status` — kirim perintah baca info/counter dan tampilkan respons printer
- `reset` — reset waste ink pad counter (framing D4, jalur adjustment)
- `clean` — head cleaning
- `raw` — kirim byte hex mentah (mode debug/eksperimen protokol)
- `--dry-run` — tampilkan seluruh paket tanpa mengirim
- `--verbose` — hexdump semua paket bolak-balik (verifikasi protokol)
- Dua sesi: `--session d4` (framing service Epson, seperti AdjProg asli)
  atau `--session raw` (ESC/P-R langsung, gaya escputil)

## Hasil reverse engineering (dasar implementasi)

Target statis: `apdadrv.dll`
(sha256 `f2277c9f1f477a6bd06b4645bd818e241ce8352395b4d67bab87583aaebd36fd`),
kelas C++ `CApdadrv`. Disassembly: objdump pei-i386. Temuan yang
diimplementasikan di `src/d4.rs`:

| Temuan | Bukti |
|---|---|
| Protokol bernama `D4`, device ID printer wajib berisi `CMD:` … `D4` | string `.rdata` @0x100101b8 + `strstr` di `ADD4Negotiation` @0x10002030 |
| Paket negosiasi 27 byte `00 00 00 1B 01 40` + `EJL 1284.4\n@EJL\n@EJL\n` | konstruksi paket di stack @0x10001690 |
| Paket kontrol sesi 8 byte `00 00 00 08 01 00 00 10` | @0x100017a0 |
| Header paket `00 00 00 LEN TYPE SEQ CMD` + payload | paket tutup-channel 10 byte `00 00 00 0A 01 00 02 <ch>×3` @0x10001b20 |
| ACK: `resp[6] == req[6] + 0x80` | pemeriksaan retry @0x10001620 |
| Status respons valid `{0,1,2,4}` | jump table @0x10001878 |
| Channel kontrol `0x02`, channel data `0x40` | `ADD4Close{Ctrl,Data}Channel` @0x100020f0/0x10002100 |
| Enumerasi USB vendor Epson `vid_04b8` | string + `SetupDi*` di driver |

Batasan jujur: kedua EXE adjustment program (`Adjprog.exe` sha256
`8dffa060…`, `AdjProg.exe`) terlindungi Themida/WinLicense, sehingga byte
payload perintah per model tidak dapat diekstrak secara statis. Payload
perintah di `src/profiles/` mengikuti set perintah remote ESC/P-R standar
yang dipakai adjustment program Epson (`II` baca info, `EI` reset counter,
`CL` cleaning). Respons printer selalu di-hexdump, dan subperintah `raw`
memungkinkan pengiriman payload kustom — verifikasi akhir dilakukan pada
printer nyata dengan `--verbose`.

## Build & instalasi (CachyOS / Arch)

```bash
sudo pacman -S rust libusb
cargo build --release                    # CLI
cargo build --release --features gui     # CLI + GUI (butuh libGL/Wayland/X11 desktop)
sudo cp target/release/epson-resetter target/release/epson-resetter-gui /usr/local/bin/
```

Jalankan GUI: `epson-resetter-gui` (atau dari launcher). GUI menguji
framing yang sama dengan CLI; opsi identik tersedia di panel kiri.

**Launcher desktop (opsional):** file desktop disediakan di
`packaging/epson-resetter.desktop`. Untuk memunculkannya di menu aplikasi:

```bash
# per-user (tanpa sudo)
mkdir -p ~/.local/share/applications
cp packaging/epson-resetter.desktop ~/.local/share/applications/

# atau system-wide
sudo cp packaging/epson-resetter.desktop /usr/share/applications/
```

Launcher menjalankan `epson-resetter-gui` dan memakai ikon `printer`
bawaan tema.

### Portabel — satu file untuk distro Linux lain

`--features vendored-usb` membundel libusb ke dalam binary (terverifikasi:
`ldd` tidak lagi menunjuk `libusb-1.0`), sehingga cukup disalin:

```bash
cargo build --release --features vendored-usb
cp target/release/epson-resetter /path/flasdisk/
# di distro lain (Debian/Ubuntu/Fedora/openSUSE dst.):
./epson-resetter list
```

Binary statis penuh (termasuk libc, untuk distro apa pun tanpa kecocokan
glibc):

```bash
rustup target add x86_64-unknown-linux-musl
sudo pacman -S musl
cargo build --release --target x86_64-unknown-linux-musl --features vendored-usb
```

Catatan: build GUI tidak dibundel statis — ia butuh pustaka desktop
(OpenGL/X11/Wayland) yang sudah ada pada distro desktop mana pun.

### Izin USB (tanpa sudo)

Buat `/etc/udev/rules.d/99-epson-printer.rules`:

```
SUBSYSTEM=="usb", ATTRS{idVendor}=="04b8", MODE="0660", GROUP="lp"
```

lalu:

```bash
sudo udevadm control --reload && sudo udevadm trigger
```

Jika interface printer dipegang kernel `usblp`, mode libusb akan melepasnya
otomatis (`set_auto_detach_kernel_driver`). Alternatif tanpa libusb:

```bash
sudo modprobe usblp
epson-resetter --transport usblp --device /dev/usb/lp0 status
```

## Pemakaian

```bash
epson-resetter list                      # deteksi printer
epson-resetter --model l3110 status      # baca info/counter (hexdump)
epson-resetter --model l3110 clean       # head cleaning
epson-resetter --model l3110 reset       # reset waste ink counter
epson-resetter --model l3110 reset -v    # sama, dengan trace paket penuh
epson-resetter --model l3110 reset --dry-run
epson-resetter --usb 001:007 status      # pilih perangkat tertentu
epson-resetter raw --data "1b 28 52 08 00 00 52 45 4D 4F 54 45 31"
```

Alur verifikasi yang disarankan sebelum `reset`:

1. `list` — pastikan printer terdeteksi dan model cocok.
2. `status -v` — periksa handshake D4 dan respons nyata printer.
3. `reset -v` — baca setiap respons; printer akan membalas per frame D4.

## Struktur kode

```
src/
├── lib.rs                     library bersama CLI & GUI
├── main.rs                    CLI (clap)
├── gui.rs                     GUI egui/eframe (binary epson-resetter-gui)
├── d4.rs                      framing D4 (hasil ekstraksi, + unit test)
├── escpr.rs                   ESC/P-R: ESC @, ESC ( R "REMOTE1"
├── printer.rs                 sesi D4 + operasi status/reset/clean
├── profiles/
│   └── mod.rs                 registry model (L3110, keluarga L1210)
└── transport/
    ├── mod.rs                 trait Transport + TransportKind + open_transport
    ├── libusb_transport.rs    rusb: claim interface printer, bulk out/in
    └── usblp_transport.rs     jalur /dev/usb/lpN
```

## Batasan

- Payload `II`/`EI`/`CL` adalah envelope standar; firmware tertentu bisa
  memakai parameter tambahan — gunakan `raw`/`--verbose` untuk penyetelan,
  dan laporkan hexdump respons jika perlu penyesuaian.
- Driver printer CUPS tidak diperlukan; alat ini bekerja langsung di atas USB.
- Tes unit mencakup framing D4 (paket diekstrak dianggap konstanta tetap).

Lisensi: MIT.
