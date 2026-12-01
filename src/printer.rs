//! Sesi D4 (IEEE 1284.4) + operasi EPSON-CTRL: status counter, reset
//! EEPROM, dan head cleaning.
//!
//! Model sesi & kredit diimplementasikan ulang (clean-room) dari hasil probe
//! live L3110 (`examples/probe7`–`probe11`) dan silang-divalidasi terhadap
//! analisis `apdadrv.dll` (frame builder @0x10001410,
//! `ADD4SendAndReceiveCtrlCh` @0x10001e30) serta dua implementasi
//! open-source protokol yang sama (reinkpy, Epson-Waste-Reset):
//!
//! ```text
//! Header paket : PSID SSID Length(>BE16) Credit Control   (6 byte)
//! Transaksi    : PSID = SSID = 0x00   (credit/ACK/error)
//! Data         : PSID = SSID = socket (0x02 = EPSON-CTRL)
//!
//! Urutan per pesan:
//!   CreditGrant  (CMD03, +1) → printer boleh membalas
//!   CreditRequest(CMD04, FFFF) → kita boleh kirim 1 frame
//!   data frame  (credit byte = 0)
//!   baca respons (data frame dari printer)
//! ```
//!
//! Balasan error `7f 02 02 81` = "packet received for which no credit had
//! been granted" — itulah sebabnya setiap frame data wajib didahului
//! credit request.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};

use crate::ctrl::{self, St2Info};
use crate::d4;
use crate::escpr;
use crate::profiles::ModelProfile;
use crate::transport::Transport;

/// Jumlah percobaan wake + query sebelum give up.
const MAX_RETRIES: usize = 3;
/// Delay awal antar percobaan (ms), dikalikan 2 setiap retry.
const BASE_RETRY_DELAY_MS: u64 = 500;
const IO_TIMEOUT_MS: u64 = 5000;
/// Batas menunggu balasan satu pesan data.
const XACT_TIMEOUT: Duration = Duration::from_millis(2500);
/// Batas menunggu balasan transaksi credit.
const CREDIT_TIMEOUT: Duration = Duration::from_millis(1200);

/// Log sink untuk CLI (stdout) maupun GUI (panel log).
pub type Logger<'a> = &'a mut dyn FnMut(String);

/// Mode sesi: framing D4 (jalur adjustment program) atau ESC/P-R langsung.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    D4,
    Raw,
}

/// Operasi printer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Status,
    Reset,
    Clean,
    NozzleCheck,
    HeadAlignAuto,
    HeadAlignManual,
}

impl std::fmt::Display for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Op::Status => write!(f, "Status"),
            Op::Reset => write!(f, "Reset Counter"),
            Op::Clean => write!(f, "Head Cleaning"),
            Op::NozzleCheck => write!(f, "Nozzle Check"),
            Op::HeadAlignAuto => write!(f, "Head Alignment (Auto)"),
            Op::HeadAlignManual => write!(f, "Head Alignment (Manual)"),
        }
    }
}

/// Opsi operasi (seleksi pad group saat reset).
#[derive(Debug, Clone, Copy)]
pub struct RunOpts {
    pub reset_main: bool,
    pub reset_platen: bool,
}

impl Default for RunOpts {
    fn default() -> Self {
        RunOpts {
            reset_main: true,
            reset_platen: true,
        }
    }
}

/// Hasil operasi: status terparse, atau ringkasan operasi lain.
#[derive(Debug)]
pub enum OpOutcome {
    Status(PrinterStatus),
    Done { summary: String, raw: Vec<u8> },
}

/// Level keterisian waste ink pad — padanan indikator "Near end"/"Full"
/// pada dialog *Check && Initialization* AdjProg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Aman,
    NearEnd,
    Full,
}

impl Level {
    /// Ambil level dari persentase keterisian (≥90% = menuju penuh, ≥100% = penuh).
    pub fn from_pct(pct: f32) -> Self {
        if pct >= 100.0 {
            Level::Full
        } else if pct >= 90.0 {
            Level::NearEnd
        } else {
            Level::Aman
        }
    }

    /// Label manusiawi.
    pub fn label(self) -> &'static str {
        match self {
            Level::Aman => "Aman",
            Level::NearEnd => "Menuju penuh",
            Level::Full => "Penuh",
        }
    }

    /// Warna RGB untuk penampilan (hijau/kuning-merah/merah).
    pub fn color(self) -> (u8, u8, u8) {
        match self {
            Level::Aman => (0x8e, 0xd1, 0x8e),
            Level::NearEnd => (0xff, 0xd1, 0x66),
            Level::Full => (0xff, 0x6b, 0x6b),
        }
    }
}

// ── Session D4 ───────────────────────────────────────────────────────────────

/// Satu paket D4 yang sudah terframe (header 6 byte dipisahkan).
#[derive(Debug, Clone)]
struct D4Packet {
    psid: u8,
    ssid: u8,
    #[allow(dead_code)]
    control: u8,
    payload: Vec<u8>,
}

impl D4Packet {
    fn is_transaction(&self) -> bool {
        self.psid == 0x00 && self.ssid == 0x00
    }
}

/// Sesi D4 di atas transport byte: negosiasi EJL → Init → OpenChannel,
/// lalu pertukaran data di channel EPSON-CTRL (socket well-known 0x02 —
/// tanpa GetSocketID, sama dengan apdadrv dan probe11).
pub struct D4Session<'a> {
    t: &'a mut dyn Transport,
    pub verbose: bool,
    log: Logger<'a>,
    socket: u8,
    /// Buffer framer — sisa byte antar bacaan transport.
    buf: Vec<u8>,
    /// Balasan data yang sudah diterima tapi belum dikonsumsi.
    pending: VecDeque<Vec<u8>>,
}

impl<'a> D4Session<'a> {
    pub fn open(t: &'a mut dyn Transport, verbose: bool, log: Logger<'a>) -> Result<Self> {
        let mut s = D4Session {
            t,
            verbose,
            log,
            socket: d4::CHANNEL_CTRL,
            buf: Vec::new(),
            pending: VecDeque::new(),
        };
        s.negotiate()?;
        Ok(s)
    }

    fn tx(&mut self, data: &[u8]) -> Result<()> {
        let n = self.t.write_timeout(data, IO_TIMEOUT_MS)?;
        if n != data.len() {
            bail!("kirim tidak lengkap: {n}/{} byte", data.len());
        }
        if self.verbose {
            (self.log)(format!(
                ">> kirim {} byte:\n{}",
                data.len(),
                d4::hexdump(data)
            ));
        }
        Ok(())
    }

    /// Ambil paket berikutnya dari buffer/transport, `None` bila timeout.
    fn next_packet(&mut self, timeout: Duration) -> Result<Option<D4Packet>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pkt) = self.take_buffered() {
                return Ok(Some(pkt));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let rem = (deadline - now).as_millis().min(u128::from(u64::MAX)) as u64;
            let mut buf = [0u8; 4096];
            match self.t.read_timeout(&mut buf, rem) {
                Ok(0) => continue, // slice timeout — cek deadline di iterasi berikutnya
                Ok(n) => {
                    if self.verbose {
                        (self.log)(format!("<< terima {n} byte:\n{}", d4::hexdump(&buf[..n])));
                    }
                    self.buf.extend_from_slice(&buf[..n]);
                }
                Err(e) if self.buf.is_empty() => return Err(e),
                Err(e) => return Err(e.context("transport error saat respons sebagian")),
            }
        }
    }

    /// Coba ambil satu paket lengkap dari buffer (resync ala EWR: kandidat
    /// header = dua byte pertama sama + panjang ≥ 6).
    fn take_buffered(&mut self) -> Option<D4Packet> {
        if self.buf.len() < 4 {
            return None;
        }
        let mut found: Option<(usize, usize)> = None;
        for i in 0..=self.buf.len() - 4 {
            if self.buf[i] != self.buf[i + 1] {
                continue;
            }
            let total = ((self.buf[i + 2] as usize) << 8) | usize::from(self.buf[i + 3]);
            // Panjang wajar: header 6 byte s/d 16 KiB (anti-jam dari byte acak).
            if (6..=16384).contains(&total) {
                found = Some((i, total));
                break;
            }
        }
        let (start, total) = match found {
            Some(x) => x,
            None => {
                // Tidak ada kandidat — sisakan 3 byte terakhir (header parsial).
                let keep = self.buf.len().min(3);
                let drop = self.buf.len() - keep;
                if drop > 0 && self.verbose {
                    (self.log)(format!(
                        "  ! D4 resync: buang {drop} byte yang bukan awal paket"
                    ));
                    self.buf.drain(..drop);
                }
                return None;
            }
        };
        if start > 0 {
            if self.verbose {
                (self.log)(format!("  ! D4 resync: buang {start} byte di depan paket"));
            }
            self.buf.drain(..start);
        }
        if self.buf.len() < total {
            return None; // tunggu byte berikutnya
        }
        let raw: Vec<u8> = self.buf.drain(..total).collect();
        Some(D4Packet {
            psid: raw[0],
            ssid: raw[1],
            control: raw[5],
            payload: raw[6..].to_vec(),
        })
    }

    /// Serap paket yang bukan target tunggu saat ini: data → antrean balasan,
    /// transaksi → log verbose (kredit tidak dilacak — channel ctrl selalu
    /// meminta kredit baru per pesan, persis ADD4SendAndReceiveCtrlCh).
    fn absorb(&mut self, pkt: &D4Packet) {
        if !pkt.is_transaction() {
            self.pending.push_back(pkt.payload.clone());
        } else if self.verbose {
            (self.log)(format!(
                "  i transaksi {:02x}: {}",
                pkt.payload.first().copied().unwrap_or(0),
                ascii_line(&pkt.payload)
            ));
        }
    }

    /// Tunggu balasan transaksi dengan `cmd` tertentu (absorb sisanya).
    fn wait_cmd(&mut self, cmd: u8, timeout: Duration) -> Result<D4Packet> {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                bail!("timeout menunggu balasan transaksi {cmd:#04x} dari printer");
            }
            match self.next_packet(rem)? {
                Some(pkt) => {
                    if pkt.is_transaction() {
                        match pkt.payload.first().copied().unwrap_or(0) {
                            c if c == cmd => return Ok(pkt),
                            d4::CMD_ERROR => {
                                let code = pkt.payload.get(3).copied().unwrap_or(0xff);
                                bail!(
                                    "printer mengirim error D4 {code:#04x} ({})",
                                    describe_d4_error(code)
                                );
                            }
                            _ => self.absorb(&pkt),
                        }
                    } else {
                        self.absorb(&pkt);
                    }
                }
                None => continue,
            }
        }
    }

    /// Satu transaksi pesan ctrl — urutan persis `ADD4SendAndReceiveCtrlCh`
    /// (@0x10001e30, terverifikasi disassembly + probe11 live):
    ///
    /// ```text
    /// 1. CreditRequest CMD04(0xffff) → balasan 0x84 (result=0, addCredit≥1)
    /// 2. data frame (payload ctrl)
    /// 3. Credit CMD03(+1) — printer baru boleh membalas
    /// 4. baca balasan data (psid=ssid=0x02), transaksi lain diserap
    /// ```
    ///
    /// Kredit tidak diakumulasi antar pesan: driver asli meminta kredit baru
    /// untuk SETIAP frame data (tanpa state) — dan printer hanya memberi 1
    /// kredit per CreditRequest (teramati live, error `7f…81` bila tanpa).
    pub fn xact(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        // 1) CreditRequest — izin mengirim satu frame data.
        self.tx(&d4::cmd04_packet(self.socket, 0xffff))?;
        let pkt = self
            .wait_cmd(d4::CMD04_REPLY, CREDIT_TIMEOUT)
            .context("printer tidak menjawab CreditRequest (CMD04)")?;
        let result = pkt.payload.get(1).copied().unwrap_or(0xff);
        if result != 0 {
            bail!("CreditRequest ditolak printer (result {result:#04x})");
        }
        let granted = if pkt.payload.len() >= 6 {
            u16::from_be_bytes([pkt.payload[4], pkt.payload[5]])
        } else {
            0
        };
        if granted == 0 {
            bail!("printer memberi kredit kirim 0 — coba ulangi");
        }
        if self.verbose {
            (self.log)(format!("  i credit kirim +{granted}"));
        }

        // 2) Frame data.
        self.tx(&d4::data_frame(self.socket, payload))?;

        // 3) Credit ke printer — balasan 0x83 diserap wait_data.
        self.tx(&d4::cmd03_packet(self.socket, 1))?;

        // 4) Balasan data.
        self.wait_data(XACT_TIMEOUT)
    }

    fn wait_data(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        if let Some(p) = self.pending.pop_front() {
            return Ok(p);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                bail!("tidak ada balasan data dari printer (timeout)");
            }
            match self.next_packet(rem)? {
                Some(pkt) => {
                    if !pkt.is_transaction() {
                        self.absorb(&pkt);
                        if let Some(p) = self.pending.pop_front() {
                            return Ok(p);
                        }
                        continue;
                    }
                    match pkt.payload.first().copied().unwrap_or(0) {
                        d4::CMD_ERROR => {
                            let code = pkt.payload.get(3).copied().unwrap_or(0xff);
                            bail!(
                                "printer mengirim error D4 {code:#04x} ({})",
                                describe_d4_error(code)
                            );
                        }
                        _ => self.absorb(&pkt),
                    }
                }
                None => continue,
            }
        }
    }

    /// Negosiasi: EJL → Init → OpenChannel + drain balasan lama.
    ///
    /// Tanpa GetSocketID: socket 0x02 (EPSON-CTRL) adalah well-known —
    /// apdadrv langsung membuka channel 0x02, begitu pula probe11 dan
    /// reinkpy (`get_channel('EPSON-CTRL', (0x02, 0x02))`).
    fn negotiate(&mut self) -> Result<()> {
        // 1) EJL enter (packet diekstrak verbatim dari ADD4Negotiation);
        //    balasan `00 00 00 08 01 00 C5 00`. Toleran bila tidak menjawab.
        self.tx(&d4::NEGOTIATION_PACKET)?;
        match self.wait_cmd(d4::CMD_EJL_REPLY, Duration::from_millis(800)) {
            Ok(_) => {}
            Err(e) => {
                (self.log)(format!(
                    "  ! balasan EJL tidak terdeteksi ({e:#}) — lanjut"
                ));
            }
        }

        // 2) Init D4 (paket sesi verbatim, revisi 0x10).
        self.tx(&d4::SESSION_CTRL_PACKET)?;
        let init = self
            .wait_cmd(d4::CMD_INIT_REPLY, Duration::from_millis(2000))
            .context("printer tidak menjawab Init D4")?;
        if init.payload.get(1).copied().unwrap_or(0xff) != 0 {
            bail!(
                "Init D4 ditolak (result {:02x})",
                init.payload.get(1).copied().unwrap_or(0xff)
            );
        }

        // 3) OpenChannel ctrl (MTU 256/256, initial credit 0). Kredit awal
        //    TIDAK dibaca dari balasan: apdadrv tidak mem-parse-nya untuk
        //    channel ctrl (hanya `response[7]` = result), dan reinkpy mulai
        //    dari 0 — aman berarti CreditRequest selalu dikirim per pesan.
        let open = d4::open_channel_packet(self.socket, 0x100, 0x100);
        self.tx(&open)?;
        let reply = self
            .wait_cmd(d4::CMD_OPEN_CH_REPLY, Duration::from_millis(2000))
            .context("printer tidak menjawab OpenChannel")?;
        let result = reply.payload.get(1).copied().unwrap_or(0xff);
        if result != 0 {
            bail!("OpenChannel ditolak (result {result:#04x})");
        }

        // 4) Grant kredit pertama: balasan lama dari sesi sebelumnya baru
        //    keluar saat printer diberi kredit (EWR DiscardHeldReplies) dan
        //    bisa salah terbaca sebagai balasan query pertama — buang semua.
        self.tx(&d4::cmd03_packet(self.socket, 1))?;
        if let Err(e) = self.wait_cmd(d4::CMD03_REPLY, Duration::from_millis(700)) {
            (self.log)(format!("  ! ACK credit awal tidak terdeteksi ({e:#}) — lanjut"));
        }
        let drain_deadline = Instant::now() + Duration::from_millis(300);
        while let Ok(Some(pkt)) = self.next_packet(drain_deadline.saturating_duration_since(Instant::now())) {
            self.absorb(&pkt);
        }
        if !self.pending.is_empty() && self.verbose {
            (self.log)(format!(
                "  i buang {} balasan lama dari sesi sebelumnya",
                self.pending.len()
            ));
        }
        self.pending.clear();

        if self.verbose {
            (self.log)(format!("  i channel ctrl {} terbuka (MTU 256/256)", self.socket));
        }
        Ok(())
    }

    /// Tutup channel, keluar dari sesi 1284.4 (best-effort), buang sisa bacaan.
    ///
    /// Transaksi `Exit` (0x08 → balasan 0x88) membuat printer kembali ke mode
    /// kompatibilitas — tanpa ini byte ESC/P-R mentah pada sesi berikutnya
    /// (nozzle check dsb.) masuk ke stream packet dan merusak link sampai
    /// printer self-recover.
    pub fn close(&mut self) {
        let _ = self.tx(&d4::close_channel_packet(self.socket));
        let _ = self.tx(&d4::exit_packet());
        match self.wait_cmd(d4::CMD_EXIT_REPLY, Duration::from_millis(400)) {
            Ok(_) => {
                if self.verbose {
                    (self.log)("  i Exit diterima — link kembali ke mode kompatibilitas".into());
                }
            }
            Err(e) => {
                if self.verbose {
                    (self.log)(format!("  ! balasan Exit tidak terdeteksi ({e:#}) — lanjut"));
                }
            }
        }
        let deadline = Instant::now() + Duration::from_millis(150);
        while let Ok(Some(pkt)) = self.next_packet(deadline.saturating_duration_since(Instant::now())) {
            let _ = pkt;
        }
    }
}

fn describe_d4_error(code: u8) -> &'static str {
    // Katalog error IEEE 1284.4 (reinkpy d4.py ERRORS + decoder apdadrv
    // @0x10001280: err = byte terakhir − 0x80).
    match code {
        0x80 => "paket cacat — semua field diabaikan",
        0x81 => "paket diterima tanpa kredit yang diberikan",
        0x82 => "balasan 1284.4 tidak cocok dengan perintah yang tertunda",
        0x83 => "data lebih besar dari ukuran maksimum socket",
        0x84 => "paket data untuk channel yang belum terbuka",
        0x85 => "balasan dengan Result tidak dikenal",
        0x86 => "kredit piggyback menyebabkan overflow kredit channel",
        0x87 => "perintah IEEE 1284.4 reserved/deprecated",
        0x01 => "paket tidak valid / tidak didukung",
        0x02 => "channel belum terbuka",
        0x03 => "kredit tidak tersedia",
        0x04 => "resource tidak tersedia",
        _ => "tidak dikenal",
    }
}

/// Satu baris ASCII aman untuk log (printable saja).
fn ascii_line(data: &[u8]) -> String {
    data.iter()
        .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
        .collect()
}

// ── PrinterStatus ────────────────────────────────────────────────────────────

/// Hasil pembacaan counter & status printer.
#[derive(Debug, Clone, Default)]
pub struct PrinterStatus {
    /// Main waste ink pad (point, skala 0..main_max).
    pub main_pad: Option<u16>,
    /// Platen/borderless waste ink pad (point, 0..platen_max).
    pub platen_pad: Option<u16>,
    /// Counter ketiga (hanya keluarga L1210).
    pub third_pad: Option<u16>,
    pub main_max: u16,
    pub platen_max: u16,
    pub third_max: u16,
    /// Kode keadaan dari `@BDC ST2` (0x04 = IDLE, 0x07 = CLEANING, …).
    pub state: Option<u8>,
    /// Kode error dari `@BDC ST2` (0 = tidak ada error log).
    pub error: Option<u8>,
    pub serial: Option<String>,
    pub cleaning_secs: Option<u16>,
    /// ID printer dari perintah `di` (`@EJL ID\r\nMFG:…;MDL:…`).
    pub device_id: Option<String>,
    /// Byte EEPROM mentah yang berhasil dibaca (addr → value).
    pub eeprom: BTreeMap<u8, u8>,
    /// Payload mentah `@BDC ST2` untuk debug.
    pub raw: Vec<u8>,
}

impl PrinterStatus {
    /// Bangun status dari peta baca EEPROM sesuai profil model.
    pub fn from_eeprom(profile: &ModelProfile, eeprom: &BTreeMap<u8, u8>) -> Self {
        let mut s = Self {
            eeprom: eeprom.clone(),
            ..Default::default()
        };
        if let Some(c) = profile.counters.first() {
            s.main_max = c.max;
            s.main_pad = c.value(eeprom).map(|v| v.min(u16::MAX as u32) as u16);
        }
        if let Some(c) = profile.counters.get(1) {
            s.platen_max = c.max;
            s.platen_pad = c.value(eeprom).map(|v| v.min(u16::MAX as u32) as u16);
        }
        if let Some(c) = profile.counters.get(2) {
            s.third_max = c.max;
            s.third_pad = c.value(eeprom).map(|v| v.min(u16::MAX as u32) as u16);
        }
        s
    }

    /// Terapkan field `@BDC ST2` (keadaan/error/serial/lama cleaning).
    pub fn apply_st2(&mut self, info: &St2Info) {
        self.state = info.state;
        self.error = info.error;
        self.serial = info.serial.clone();
        self.cleaning_secs = info.cleaning_secs;
    }

    fn pct(value: Option<u16>, max: u16) -> Option<f32> {
        let v = value?;
        if max == 0 {
            return None;
        }
        Some((f32::from(v) / f32::from(max) * 100.0).min(100.0))
    }

    /// Persentase keterisian main pad (0..100).
    pub fn main_pct(&self) -> Option<f32> {
        Self::pct(self.main_pad, self.main_max)
    }

    /// Persentase keterisian platen pad.
    pub fn platen_pct(&self) -> Option<f32> {
        Self::pct(self.platen_pad, self.platen_max)
    }

    /// Ringkasan satu baris untuk status bar GUI/CLI.
    pub fn summary_line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(v) = self.main_pad {
            let pct = self.main_pct().unwrap_or(0.0);
            parts.push(format!(
                "Main pad {v}/{} point ({pct:.1}%, {})",
                self.main_max,
                Level::from_pct(pct).label()
            ));
        }
        if let Some(v) = self.platen_pad {
            let pct = self.platen_pct().unwrap_or(0.0);
            parts.push(format!(
                "Platen pad {v}/{} point ({pct:.1}%, {})",
                self.platen_max,
                Level::from_pct(pct).label()
            ));
        }
        if parts.is_empty() {
            if let Some(st) = self.state {
                let mut s = format!("Status: {}", ctrl::state_name(st));
                if let Some(err) = self.error {
                    s.push_str(&format!(" · error: {}", ctrl::error_name(err)));
                }
                return s;
            }
            return format!("respons {} byte (belum terparse)", self.raw.len());
        }
        parts.join(" · ")
    }

    /// Format as human-readable Indonesian string, matching Adjustment Program style.
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str("=== STATUS PRINTER (Waste Ink Pad Counter) ===\n");
        if let Some(st) = self.state {
            out.push_str(&format!(
                "Status printer   : {} ({st:#04x})\n",
                ctrl::state_name(st)
            ));
        }
        if let Some(err) = self.error {
            out.push_str(&format!(
                "Error            : {} ({err:#04x})\n",
                ctrl::error_name(err)
            ));
        }
        if let Some(s) = &self.serial {
            out.push_str(&format!("Serial           : {s}\n"));
        }
        if let Some(v) = self.main_pad {
            let pct = self.main_pct().unwrap_or(0.0);
            out.push_str(&format!(
                "Main pad counter : {} point  ({:.1}%, Max {} point) — {}\n",
                v,
                pct,
                self.main_max,
                Level::from_pct(pct).label()
            ));
        }
        if let Some(v) = self.platen_pad {
            let pct = self.platen_pct().unwrap_or(0.0);
            out.push_str(&format!(
                "Platen pad counter: {} point  ({:.1}%, Max {} point) — {}\n",
                v,
                pct,
                self.platen_max,
                Level::from_pct(pct).label()
            ));
        }
        if let (Some(v), max) = (self.third_pad, self.third_max) {
            let pct = if max > 0 {
                (f32::from(v) / f32::from(max) * 100.0).min(100.0)
            } else {
                0.0
            };
            out.push_str(&format!(
                "Waste counter 3  : {v} point  ({pct:.1}%, Max {max} point) — {}\n",
                Level::from_pct(pct).label()
            ));
        }
        if let Some(id) = &self.device_id {
            out.push_str(&format!("Device ID        : {id}\n"));
        }
        out.push_str(&format!(
            "Byte EEPROM terbaca: {} alamat\n",
            self.eeprom.len()
        ));
        out.push_str(&format!("Raw response: {} byte", self.raw.len()));
        out
    }
}

fn dump_response(log: &mut dyn FnMut(String), label: &str, data: &[u8]) {
    log(format!(
        "{label}: {} byte\n{}  teks: {:?}",
        data.len(),
        d4::hexdump(data),
        ascii_line(data)
    ));
}

// ── Operasi D4 ───────────────────────────────────────────────────────────────

/// Pastikan printer keluar dari mode packet IEEE 1284.4 sebelum byte ESC/P-R
/// mentah ditulis (best-effort, ~400 ms max).
///
/// Sesi D4 sebelumnya (status/reset) meninggalkan printer di mode packet;
/// byte mentah yang masuk di-parse sebagai paket D4 → error `0x80` dan semua
/// sesi berikutnya gagal. Transaksi `Exit` (0x08 → 0x88) mengembalikan
/// interface ke mode kompatibilitas. Printer yang sudah berada di mode
/// kompatibilitas tidak akan menjawab — anggap sukses.
fn leave_packet_mode(t: &mut dyn Transport) {
    if t.write_timeout(&d4::exit_packet(), 1000).is_err() {
        return;
    }
    let deadline = Instant::now() + Duration::from_millis(400);
    let mut buf = [0u8; 512];
    while Instant::now() < deadline {
        match t.read_timeout(&mut buf, 200) {
            Ok(0) => break,
            Ok(_) => continue, // serap apa pun (balasan Exit / sampah)
            Err(_) => break,   // tidak ada yang mengalir — kemungkinan kompat
        }
    }
}

/// Bangunkan printer sleep dengan sekuens `ESC @` (init) berulang.
fn wake_printer(t: &mut dyn Transport, log: Logger) -> Result<()> {
    // Keluar dari mode packet dulu — ESC @ mentah ke link packet merusak link.
    leave_packet_mode(t);
    for i in 0..3 {
        let _ = t.write_timeout(escpr::INIT, 1000);
        log(format!(">> wake ESC @ ({}/3)", i + 1));
        std::thread::sleep(Duration::from_millis(300));
    }
    let _ = t.write_timeout(escpr::ENTER_REMOTE, 1000);
    log(">> wake ESC ( R REMOTE1".into());
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}

fn enter_remote(t: &mut dyn Transport) -> Result<()> {
    t.write_timeout(escpr::INIT, IO_TIMEOUT_MS).context("kirim ESC @")?;
    t.write_timeout(escpr::ENTER_REMOTE, IO_TIMEOUT_MS)
        .context("kirim ESC ( R REMOTE1")?;
    Ok(())
}

/// Pertukaran terframing D4 (jalur adjustment program) dengan retry + wake.
pub fn run_d4_session(
    t: &mut dyn Transport,
    profile: &ModelProfile,
    op: Op,
    opts: RunOpts,
    verbose: bool,
    log: Logger,
) -> Result<OpOutcome> {
    // Operasi cetak tetap ESC/P-R polos — tidak memakai D4.
    if matches!(
        op,
        Op::NozzleCheck | Op::HeadAlignAuto | Op::HeadAlignManual
    ) {
        return run_print_job(t, op, verbose, log);
    }

    let mut delay_ms = BASE_RETRY_DELAY_MS;
    let mut last_err = None;
    for attempt in 1..=MAX_RETRIES {
        if attempt > 1 {
            log(format!(
                "--- Retry {attempt}/{MAX_RETRIES} (delay {delay_ms} ms) ---"
            ));
            let _ = wake_printer(t, log);
            std::thread::sleep(Duration::from_millis(delay_ms));
            delay_ms *= 2;
        }
        match d4_op(t, profile, op, opts, verbose, log) {
            Ok(outcome) => return Ok(outcome),
            Err(e) => {
                log(format!("peringatan: percobaan {attempt} gagal — {e:#}"));
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("gagal"))).context(format!(
        "gagal setelah {MAX_RETRIES} percobaan — printer mungkin sleep; \
         bangunkan fisik (tekan tombol / buka tutup scanner) lalu coba lagi"
    ))
}

fn d4_op(
    t: &mut dyn Transport,
    profile: &ModelProfile,
    op: Op,
    opts: RunOpts,
    verbose: bool,
    log: Logger,
) -> Result<OpOutcome> {
    let mut s = D4Session::open(t, verbose, log)?;
    let result = match op {
        Op::Status => d4_status(&mut s, profile),
        Op::Reset => d4_reset(&mut s, profile, opts),
        Op::Clean => d4_clean(&mut s, profile),
        _ => unreachable!("operasi cetak ditangani sebelum sesi D4"),
    };
    s.close();
    result
}

/// Baca status `st` → `@BDC ST2`, ID `di`, lalu semua alamat EEPROM pad.
fn d4_status(s: &mut D4Session, profile: &ModelProfile) -> Result<OpOutcome> {
    // 1) Status penuh (@BDC ST2): keadaan, error, serial, lama cleaning.
    let st2_raw = s
        .xact(&ctrl::status_query())
        .context("query status 'st' gagal")?;
    if s.verbose {
        (s.log)(format!("<< status ST2 ({} byte)", st2_raw.len()));
    }
    let st2: Option<St2Info> = ctrl::parse_st2(&st2_raw);

    // 2) ID printer (best-effort — bukan bagian kritis counter).
    let device_id = match s.xact(&ctrl::device_id_query()) {
        Ok(r) => {
            let text = String::from_utf8_lossy(&r).to_string();
            if s.verbose {
                (s.log)(format!("<< ID: {}", ascii_line(&r)));
            }
            Some(text)
        }
        Err(e) => {
            (s.log)(format!("  ! query ID 'di' dilewati ({e:#})"));
            None
        }
    };

    // 3) Baca semua alamat EEPROM yang dibutuhkan profil (2 percobaan).
    let addrs = profile.read_addresses();
    let mut eeprom = BTreeMap::new();
    for &addr in &addrs {
        let mut got = None;
        for attempt in 1..=2 {
            match eeprom_read_byte(s, profile, addr) {
                Ok(v) => {
                    got = Some(v);
                    break;
                }
                Err(e) => {
                    if attempt == 2 {
                        return Err(e);
                    }
                    (s.log)(format!("  ! baca {addr:#04x} gagal ({e:#}), ulangi…"));
                }
            }
        }
        let v = got.with_context(|| format!("EEPROM {addr:#04x} tidak terbaca setelah 2 percobaan"))?;
        if s.verbose {
            (s.log)(format!("  ✓ EEPROM {addr:#04x} = {v:#04x} ({v})"));
        }
        eeprom.insert(addr, v);
    }

    let mut status = PrinterStatus::from_eeprom(profile, &eeprom);
    if let Some(info) = st2 {
        status.apply_st2(&info);
    }
    status.raw = st2_raw;
    status.device_id = device_id;
    Ok(OpOutcome::Status(status))
}

/// Reset counter: tulis ulang pad group terpilih, lalu verifikasi baca-balik.
fn d4_reset(s: &mut D4Session, profile: &ModelProfile, opts: RunOpts) -> Result<OpOutcome> {
    let writes = profile.reset_writes(opts.reset_main, opts.reset_platen);
    if writes.is_empty() {
        bail!("tidak ada counter yang terpilih untuk direset");
    }
    (s.log)(format!(
        "→ reset {} byte EEPROM (rkey {:#06x})…",
        writes.len(),
        profile.rkey
    ));

    // 0) Preflight: baca nilai asli dulu (bukti jalur baca bekerja sebelum
    //    menulis apa pun, dan cadangan untuk pemulihan bila tulis gagal —
    //    ala mode `atomic` reinkpy & backup EWR).
    let mut originals: BTreeMap<u8, u8> = BTreeMap::new();
    for (addr, _) in &writes {
        let v = eeprom_read_byte(s, profile, *addr)
            .with_context(|| format!("preflight baca {addr:#04x} gagal — tulis dibatalkan"))?;
        originals.insert(*addr, v);
    }
    if s.verbose {
        (s.log)(format!(
            "  i nilai asli: {}",
            originals
                .iter()
                .map(|(a, v)| format!("{a:#04x}={v:#04x}"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }

    // 1) Tulis setiap byte: keyword utama, lalu cadangan bila NG/NA.
    let mut used_key: BTreeMap<u8, &'static str> = BTreeMap::new();
    for (addr, val) in &writes {
        let key = eeprom_write_byte(s, profile, *addr, *val, None)
            .with_context(|| format!("tulis EEPROM {addr:#04x} gagal"))?;
        used_key.insert(*addr, key);
    }

    // 2) Verifikasi baca-balik.
    let mut bad = verify_writes(s, profile, &writes);
    if !bad.is_empty() {
        // 3) Keyword ditolak diam-diam (beberapa printer menjawab `:42:OK;`
        //    untuk key apa pun tapi menyimpan nilai lama — EWR #63/#133):
        //    tulis ulang byte yang tidak cocok dengan keyword cadangan.
        (s.log)(format!(
            "  ! {} byte tidak cocok setelah tulis — coba keyword cadangan…",
            bad.len()
        ));
        for (addr, val) in &writes {
            if bad.iter().any(|b| b.addr == *addr) {
                let key = eeprom_write_byte(s, profile, *addr, *val, Some(profile.wkey1))
                    .with_context(|| format!("tulis ulang {addr:#04x} dengan wkey1 gagal"))?;
                used_key.insert(*addr, key);
            }
        }
        bad = verify_writes(s, profile, &writes);
    }
    if !bad.is_empty() {
        let detail = bad
            .iter()
            .map(|b| b.describe())
            .collect::<Vec<_>>()
            .join("; ");
        // 4) Pemulihan best-effort ke nilai asli.
        (s.log)("  ! memulihkan nilai asli (best-effort)…".into());
        for (addr, _) in &writes {
            let orig = originals.get(addr).copied().unwrap_or(0);
            let _ = eeprom_write_byte(s, profile, *addr, orig, None);
        }
        bail!("verifikasi baca-balik gagal — {detail}");
    }

    // 5) Commit pasca-reset (opsi `close` database EWR; hanya keluarga
    //    L1210): baca flag byte, AND, tulis balik.
    for op_close in profile.close_ops {
        let cur = eeprom_read_byte(s, profile, op_close.addr as u8).with_context(|| {
            format!("commit baca {:#06x} gagal", op_close.addr)
        })?;
        let newv = cur & op_close.mask_and;
        if newv != cur {
            (s.log)(format!(
                "→ commit {:#06x}: {cur:#04x} & {:02x} → {newv:#04x}",
                op_close.addr, op_close.mask_and
            ));
            eeprom_write_byte(s, profile, op_close.addr as u8, newv, None)
                .with_context(|| format!("commit tulis {:#06x} gagal", op_close.addr))?;
        }
    }

    let n = writes.len();
    Ok(OpOutcome::Done {
        summary: format!(
            "✓ Reset counter: {n} byte EEPROM ditulis dan terverifikasi (baca-balik cocok{}). \
             Matikan printer (power cycle) lalu cek status lagi.",
            if profile.close_ops.is_empty() {
                String::new()
            } else {
                format!(" + {} commit flag", profile.close_ops.len())
            }
        ),
        raw: Vec::new(),
    })
}

/// Baca satu byte EEPROM dengan parser + pengecekan echo alamat.
fn eeprom_read_byte(s: &mut D4Session, profile: &ModelProfile, addr: u8) -> Result<u8> {
    let reply = s
        .xact(&ctrl::eeprom_read(profile.rkey, u16::from(addr)))
        .with_context(|| format!("baca EEPROM {addr:#04x} gagal"))?;
    match ctrl::parse_read_reply(&reply) {
        Some((echo, value)) => {
            if echo.map(|e| e == u16::from(addr)).unwrap_or(true) {
                Ok(value)
            } else {
                bail!(
                    "baca {addr:#04x}: echo alamat {:?} tidak cocok",
                    echo.map(|e| format!("{e:#06x}"))
                );
            }
        }
        None => bail!(
            "baca {addr:#04x}: balasan tidak dikenal ({:?})",
            ascii_line(&reply)
        ),
    }
}

/// Tulis satu byte EEPROM: keyword utama → cadangan bila NG/NA.
/// `force_key` memaksa keyword tertentu (untuk percobaan ulang wkey1).
/// Mengembalikan keyword yang diterima printer.
fn eeprom_write_byte(
    s: &mut D4Session,
    profile: &ModelProfile,
    addr: u8,
    val: u8,
    force_key: Option<&'static str>,
) -> Result<&'static str> {
    let keys: &[&'static str] = match force_key {
        Some(k) => &[k],
        None => &[profile.wkey, profile.wkey1],
    };
    for key in keys {
        let payload = ctrl::eeprom_write(profile.rkey, u16::from(addr), val, key);
        let reply = s
            .xact(&payload)
            .with_context(|| format!("tulis EEPROM {addr:#04x} gagal"))?;
        match ctrl::parse_write_reply(&reply) {
            ctrl::WriteReply::Ok => {
                if s.verbose {
                    (s.log)(format!("  ✓ {addr:#04x} ← {val:#04x} (keyword {key})"));
                }
                return Ok(key);
            }
            ctrl::WriteReply::Ng | ctrl::WriteReply::Na => {
                (s.log)(format!(
                    "  ! {addr:#04x} ditolak dengan keyword {key} — coba keyword cadangan"
                ));
            }
            ctrl::WriteReply::Unknown => {
                bail!(
                    "balasan tulis {addr:#04x} tidak dikenal: {:?}",
                    ascii_line(&reply)
                );
            }
        }
    }
    bail!("printer menolak tulis {addr:#04x} dengan {} keyword", keys.len())
}

/// Hasil verifikasi satu alamat.
struct VerifyBad {
    addr: u8,
    want: u8,
    got: Option<u8>,
}

impl VerifyBad {
    fn describe(&self) -> String {
        match self.got {
            Some(g) => format!(
                "{:#04x}: harap {:#04x}, dapat {:#04x}",
                self.addr, self.want, g
            ),
            None => format!("{:#04x}: balasan tidak terparse", self.addr),
        }
    }
}

/// Baca balik seluruh pasangan (addr, want); kembalikan daftar ketidakcocokan.
fn verify_writes(
    s: &mut D4Session,
    profile: &ModelProfile,
    writes: &[(u8, u8)],
) -> Vec<VerifyBad> {
    let mut bad = Vec::new();
    for (addr, want) in writes {
        match eeprom_read_byte(s, profile, *addr) {
            Ok(got) if got == *want => {}
            Ok(got) => bad.push(VerifyBad {
                addr: *addr,
                want: *want,
                got: Some(got),
            }),
            Err(_) => bad.push(VerifyBad {
                addr: *addr,
                want: *want,
                got: None,
            }),
        }
    }
    bad
}

/// Head cleaning via factory command 0x84 (level normal), lalu pantau
/// status `@BDC ST2` sampai printer kembali IDLE.
fn d4_clean(s: &mut D4Session, profile: &ModelProfile) -> Result<OpOutcome> {
    let payload = ctrl::clean(profile.rkey, profile.clean_normal);
    (s.log)(format!(
        "→ head cleaning (factory 0x84, level {})…",
        profile.clean_normal
    ));
    let reply = s
        .xact(&payload)
        .context("perintah cleaning gagal dikirim")?;
    if s.verbose {
        (s.log)(format!("<< balasan cleaning: {:?}", ascii_line(&reply)));
    }
    // Semantik balasan (EWR maintenance.cpp): `:84:OK` = jalan; `:84:NA` =
    // penolakan polos yang di sebagian model tetap dieksekusi (L1800/L3060)
    // — status final ditentukan polling; `:84:NG` / lainnya = penolakan
    // sungguhan (keyword salah / perintah tidak dikenal).
    let text = String::from_utf8_lossy(&reply);
    if text.contains(":84:OK") {
        (s.log)("  printer menerima perintah cleaning (…:84:OK)".into());
    } else if text.contains(":84:NG") {
        bail!("printer menolak cleaning factory (NG — {})", ascii_line(&reply));
    } else {
        (s.log)(format!(
            "  ! balasan cleaning bukan OK ({}) — kemungkinan tetap jalan; \
             status dipantau di bawah",
            ascii_line(&reply)
        ));
    }

    // Pantau status: cleaning normal butuh puluhan detik.
    let start = Instant::now();
    let mut last_state = None;
    loop {
        std::thread::sleep(Duration::from_millis(2000));
        match s.xact(&ctrl::status_query()) {
            Ok(raw) => {
                if let Some(info) = ctrl::parse_st2(&raw) {
                    if let Some(err) = info.error.filter(|&e| e != 0) {
                        bail!(
                            "printer melaporkan error saat cleaning: {} ({err:#04x})",
                            ctrl::error_name(err)
                        );
                    }
                    if let Some(st) = info.state {
                        last_state = Some(st);
                        (s.log)(format!(
                            "  status: {} ({} dtk)",
                            ctrl::state_name(st),
                            start.elapsed().as_secs()
                        ));
                        if st == 0x04 {
                            // IDLE — selesai (atau tidak jalan).
                            let secs = start.elapsed().as_secs();
                            let seen = matches!(last_state, Some(0x07 | 0x02 | 0x11));
                            let summary = if seen {
                                format!("✓ Head cleaning selesai (~{secs} dtk).")
                            } else {
                                format!(
                                    "Head cleaning diterima; tidak teramati state CLEANING \
                                     (mungkin sudah selesai sangat cepat). Balasan: {}",
                                    ascii_line(&reply)
                                )
                            };
                            return Ok(OpOutcome::Done {
                                summary,
                                raw: reply,
                            });
                        }
                    }
                }
            }
            Err(e) => {
                (s.log)(format!("  ! polling status gagal ({e:#}) — ulangi"));
            }
        }
        if start.elapsed() > Duration::from_secs(180) {
            let name = last_state
                .map(ctrl::state_name)
                .unwrap_or("(tidak diketahui)");
            bail!("cleaning tidak selesai dalam 180 dtk — status terakhir: {name}");
        }
    }
}

// ── Sesi raw (legacy) & operasi cetak ────────────────────────────────────────

/// Pertukaran ESC/P-R polos (tanpa framing D4).
///
/// * Cetak pola (nozzle check / alignment) — memang jalur ESC/P-R.
/// * Status — membaca stream `@BDC ST2` setelah negosiasi EJL (tanpa
///   akses EEPROM: counter tidak tersedia di mode raw).
/// * Reset/clean — hanya didukung lewat sesi D4.
pub fn run_raw_session(
    t: &mut dyn Transport,
    profile: &ModelProfile,
    op: Op,
    _opts: RunOpts,
    verbose: bool,
    log: Logger,
) -> Result<OpOutcome> {
    match op {
        Op::NozzleCheck | Op::HeadAlignAuto | Op::HeadAlignManual => {
            run_print_job(t, op, verbose, log)
        }
        Op::Status => {
            let _ = profile;
            t.write_timeout(&d4::NEGOTIATION_PACKET, IO_TIMEOUT_MS)?;
            let mut all = Vec::new();
            let start = Instant::now();
            let mut buf = vec![0u8; 4096];
            while start.elapsed() < Duration::from_millis(3000) {
                match t.read_timeout(&mut buf, 800) {
                    Ok(0) => continue,
                    Ok(n) => {
                        all.extend_from_slice(&buf[..n]);
                        if all.len() >= 204 {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            if all.is_empty() {
                bail!("respons printer kosong");
            }
            dump_response(log, "respons printer (stream @BDC ST2)", &all);
            let st2 = ctrl::parse_st2(&all);
            let mut status = PrinterStatus {
                raw: all,
                ..Default::default()
            };
            if let Some(info) = st2 {
                status.apply_st2(&info);
            }
            log("catatan: mode raw tidak membaca EEPROM — counter hanya ada di sesi D4".into());
            Ok(OpOutcome::Status(status))
        }
        Op::Reset | Op::Clean => bail!(
            "reset & head cleaning membutuhkan sesi D4 (default) — jalankan tanpa `--session raw`"
        ),
    }
}

/// Cetak pola ESC/P-R (nozzle check / head alignment) — selalu jalur raw.
fn run_print_job(t: &mut dyn Transport, op: Op, verbose: bool, log: Logger) -> Result<OpOutcome> {
    let frame = match op {
        Op::NozzleCheck => escpr::NOZZLE_CHECK.to_vec(),
        Op::HeadAlignAuto => escpr::head_alignment_auto(),
        Op::HeadAlignManual => escpr::head_alignment_manual(),
        _ => unreachable!("run_print_job hanya untuk operasi cetak"),
    };
    // Sesi D4 sebelumnya bisa meninggalkan printer di mode packet — keluar
    // dulu supaya byte mentah di bawah tidak merusak link (lihat Exit 0x08).
    leave_packet_mode(t);
    enter_remote(t)?;
    if verbose {
        log(format!(">> frame ESC/P-R:\n{}", d4::hexdump(&frame)));
    }
    t.write_timeout(&frame, IO_TIMEOUT_MS)?;
    std::thread::sleep(Duration::from_millis(300));
    // Tutup remote mode dengan benar sebelum ESC @.
    let _ = t.write_timeout(escpr::TERMINATE_REMOTE, IO_TIMEOUT_MS);
    let _ = t.write_timeout(escpr::INIT, IO_TIMEOUT_MS);
    Ok(OpOutcome::Done {
        summary: format!("{op}: frame remote ESC/P-R terkirim ({} byte).", frame.len()),
        raw: frame,
    })
}

// ── Dry-run ──────────────────────────────────────────────────────────────────

/// Baris keluaran mode `--dry-run` (dipakai CLI dan GUI agar identik).
///
/// `session` menentukan apakah paket yang ditampilkan adalah jalur D4
/// (framing adjustment program) atau sesi raw (ESC/P-R + stream ST2).
pub fn dry_run_lines(
    profile: &ModelProfile,
    op: Op,
    opts: RunOpts,
    session: SessionKind,
) -> Vec<String> {
    let banner = "Transport : (dry-run — tidak ada data terkirim)".to_string();
    let mut lines = vec![banner];

    match op {
        Op::NozzleCheck | Op::HeadAlignAuto | Op::HeadAlignManual => {
            let frame = match op {
                Op::NozzleCheck => escpr::NOZZLE_CHECK.to_vec(),
                Op::HeadAlignAuto => escpr::head_alignment_auto(),
                _ => escpr::head_alignment_manual(),
            };
            lines.push(format!("Frame ESC/P-R:\n{}", d4::hexdump(&frame)));
            lines.push(
                "Urutan: ESC @ → ESC ( R \"REMOTE1\" → frame di atas → \
                 ESC 00 00 00 (terminate remote) → ESC @"
                    .to_string(),
            );
            lines.push(
                "Catatan: sebelum sekuens di atas dikirim, sesi D4 sebelumnya \
                 diakhiri transaksi Exit (0x08) agar printer keluar dari mode \
                 packet IEEE 1284.4."
                    .to_string(),
            );
        }
        Op::Status | Op::Reset | Op::Clean => {
            if session == SessionKind::Raw {
                // Sesi raw: tanpa framing D4 — hanya stream @BDC ST2.
                lines.push(format!(
                    "Paket negosiasi D4 ({} byte):\n{}",
                    d4::NEGOTIATION_PACKET.len(),
                    d4::hexdump(&d4::NEGOTIATION_PACKET)
                ));
                lines.push(
                    "Urutan: EJL enter → baca stream @BDC ST2 (tanpa framing D4; \
                     counter EEPROM tidak dibaca di sesi raw)"
                        .to_string(),
                );
                if op != Op::Status {
                    lines.push(
                        "Catatan: reset & head cleaning hanya didukung sesi D4 \
                         (default) — jalankan tanpa `--session raw`."
                            .to_string(),
                    );
                }
                return lines;
            }
            lines.push(format!(
                "Paket negosiasi D4 ({} byte):\n{}",
                d4::NEGOTIATION_PACKET.len(),
                d4::hexdump(&d4::NEGOTIATION_PACKET)
            ));
            lines.push(format!(
                "Paket sesi D4:\n{}",
                d4::hexdump(&d4::SESSION_CTRL_PACKET)
            ));
            lines.push(format!(
                "Paket buka channel ctrl:\n{}",
                d4::hexdump(&d4::open_channel_packet(d4::CHANNEL_CTRL, 0x100, 0x100))
            ));
            lines.push(format!(
                "Paket tutup channel ctrl:\n{}",
                d4::hexdump(&d4::close_channel_packet(d4::CHANNEL_CTRL))
            ));

            let (frames, note) = match op {
                Op::Status => {
                    let mut dump = d4::hexdump(&ctrl::status_query());
                    dump.push_str(&d4::hexdump(&ctrl::device_id_query()));
                    let addrs = profile.read_addresses();
                    for &a in addrs.iter().take(2) {
                        dump.push_str(&d4::hexdump(&ctrl::eeprom_read(
                            profile.rkey,
                            u16::from(a),
                        )));
                    }
                    (
                        dump,
                        format!(
                            "… + {} paket baca EEPROM lain (satu per alamat: {:?})",
                            addrs.len().saturating_sub(2),
                            addrs
                        ),
                    )
                }
                Op::Reset => {
                    let writes = profile.reset_writes(opts.reset_main, opts.reset_platen);
                    let mut dump = String::new();
                    for (addr, val) in &writes {
                        dump.push_str(&format!(
                            "  {addr:#04x} ← {val:#04x}:\n{}",
                            d4::hexdump(&ctrl::eeprom_write(
                                profile.rkey,
                                u16::from(*addr),
                                *val,
                                profile.wkey
                            ))
                        ));
                    }
                    let mut note = format!(
                        "{} paket tulis EEPROM (wkey {}), lalu verifikasi baca-balik",
                        writes.len(),
                        profile.wkey
                    );
                    if !profile.close_ops.is_empty() {
                        note.push_str(&format!(
                            " + {} commit flag (baca→AND→tulis balik)",
                            profile.close_ops.len()
                        ));
                    }
                    (dump, note)
                }
                Op::Clean => (
                    d4::hexdump(&ctrl::clean(profile.rkey, profile.clean_normal)),
                    "1 paket cleaning factory 0x84".to_string(),
                ),
                _ => unreachable!(),
            };
            lines.push(format!("Frame data EPSON-CTRL:\n{frames}  {note}"));
            lines.push(
                "Urutan per pesan: EJL → Init → OpenChannel → CreditRequest(CMD04) \
                 → data frame → Credit(CMD03) → baca balasan (ala ADD4SendAndReceiveCtrlCh)"
                    .to_string(),
            );
        }
    }
    lines
}

// ── Deteksi perangkat ────────────────────────────────────────────────────────

/// Laporan deteksi perangkat untuk CLI dan GUI.
pub fn list(log: Logger) -> Result<()> {
    let usb = crate::transport::libusb_transport::discover().unwrap_or_default();
    let lp = crate::transport::scan_usblp_nodes();
    if usb.is_empty() && lp.is_empty() {
        log("Tidak ada printer Epson (VID 04b8) terdeteksi.".into());
        log("Periksa kabel USB, lalu `lsusb` untuk verifikasi.".into());
        return Ok(());
    }
    if !usb.is_empty() {
        log("Perangkat USB Epson dengan interface printer:".into());
        for d in &usb {
            let m = crate::profiles::match_profile(&d.product, None);
            let model = m.map(|p| p.display).unwrap_or("(model tidak dikenali)");
            log(format!("  {d}  →  {model}"));
        }
    }
    if !lp.is_empty() {
        log("Node usblp:".into());
        for d in &lp {
            log(format!("  {d}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_status() -> PrinterStatus {
        // Nilai teramati langsung di L3110 (probe11).
        let mut e = BTreeMap::new();
        for (a, v) in [
            (0x2fu8, 0x00u8),
            (0x30, 0x72),
            (0x31, 0x05),
            (0x32, 0x00),
            (0x33, 0x00),
        ] {
            e.insert(a, v);
        }
        PrinterStatus::from_eeprom(&crate::profiles::L3110, &e)
    }

    #[test]
    fn printer_status_from_eeprom_computes_points() {
        let s = sample_status();
        assert_eq!(s.main_pad, Some(1394));
        assert_eq!(s.platen_pad, Some(0));
        assert_eq!(s.main_max, 6346);
        assert_eq!(s.platen_max, 3416);
        // 1394 / 6346 = 21.97% → Aman.
        let pct = s.main_pct().expect("pct");
        assert!((pct - 21.97).abs() < 0.1, "pct={pct}");
        assert_eq!(Level::from_pct(pct), Level::Aman);
        assert_eq!(s.platen_pct(), Some(0.0));
        assert!(s.third_pad.is_none(), "L3110 tidak punya counter ketiga");
    }

    #[test]
    fn printer_status_percentages_at_max() {
        let mut e = BTreeMap::new();
        // main = 6346 penuh: 0x31 = 24 (0x18), 0x30 = 202 (0xCA) → 0x18CA = 6346.
        for (a, v) in [
            (0x2fu8, 0x00u8),
            (0x30, 0xca),
            (0x31, 0x18),
            (0x32, 0xa8),
            (0x33, 0x0d),
        ] {
            e.insert(a, v);
        }
        let s = PrinterStatus::from_eeprom(&crate::profiles::L3110, &e);
        assert_eq!(s.main_pad, Some(6346));
        assert_eq!(s.main_pct(), Some(100.0));
        // platen = 0x0da8 = 3496 > 3416 → clamp 100.
        assert_eq!(s.platen_pct(), Some(100.0));
        assert_eq!(Level::from_pct(s.main_pct().unwrap()), Level::Full);
    }

    #[test]
    fn printer_status_without_eeprom_has_no_counters() {
        let s = PrinterStatus::default();
        assert_eq!(s.main_pad, None);
        assert_eq!(s.main_pct(), None);
        assert_eq!(s.summary_line(), "respons 0 byte (belum terparse)");
    }

    #[test]
    fn summary_line_shows_pads_with_levels() {
        let s = sample_status();
        let line = s.summary_line();
        // 1394/6346 = 21.97% → {:.1} membulatkan ke 22.0.
        assert!(line.contains("Main pad 1394/6346 point (22.0%, Aman)"), "line={line}");
        assert!(line.contains("Platen pad 0/3416 point (0.0%, Aman)"), "line={line}");
        assert!(line.contains('·'), "line={line}");
    }

    #[test]
    fn summary_line_falls_back_to_state() {
        let s = PrinterStatus {
            state: Some(0x04),
            error: Some(0x22),
            ..Default::default()
        };
        assert_eq!(s.summary_line(), "Status: IDLE · error: NO MAINTENANCE BOX");
    }

    #[test]
    fn format_human_contains_key_fields() {
        let mut s = sample_status();
        s.apply_st2(&St2Info {
            state: Some(0x04),
            error: Some(0x22),
            serial: Some("X123".into()),
            cleaning_secs: None,
        });
        s.device_id = Some("MFG:EPSON;MDL:L3110 Series;".into());
        let out = s.format_human();
        assert!(out.contains("Main pad counter"));
        assert!(out.contains("1394"));
        assert!(out.contains("6346"));
        assert!(out.contains("Platen pad counter"));
        assert!(out.contains("Status printer   : IDLE"));
        assert!(out.contains("NO MAINTENANCE BOX"));
        assert!(out.contains("Serial           : X123"));
        assert!(out.contains("MDL:L3110 Series"));
        assert!(out.contains("Raw response"));
    }

    #[test]
    fn level_from_pct_thresholds() {
        assert_eq!(Level::from_pct(0.0), Level::Aman);
        assert_eq!(Level::from_pct(89.9), Level::Aman);
        assert_eq!(Level::from_pct(90.0), Level::NearEnd);
        assert_eq!(Level::from_pct(99.9), Level::NearEnd);
        assert_eq!(Level::from_pct(100.0), Level::Full);
        assert_eq!(Level::from_pct(150.0), Level::Full);
        assert_eq!(Level::Aman.label(), "Aman");
        assert_eq!(Level::NearEnd.label(), "Menuju penuh");
        assert_eq!(Level::Full.label(), "Penuh");
    }

    #[test]
    fn framer_reassembles_split_packets() {
        // Simulasi: dua paket transaksi datang terpecah di tengah.
        let p1 = d4::build_packet(0x00, d4::CMD03_REPLY, &[0x00, 0x00]);
        let p2 = d4::data_frame(0x02, b"@BDC ST2\r\nXX");
        let mut stream = p1.clone();
        stream.extend_from_slice(&p2);

        // Baca per 5 byte (bukan kelipatan panjang paket).
        let mut s = D4Session {
            t: &mut NeverTransport,
            verbose: false,
            log: &mut |_s: String| {},
            socket: 0x02,
            buf: Vec::new(),
            pending: VecDeque::new(),
        };
        for chunk in stream.chunks(5) {
            s.buf.extend_from_slice(chunk);
            while let Some(pkt) = s.take_buffered() {
                s.absorb(&pkt);
            }
        }
        assert_eq!(s.pending.len(), 1);
        assert_eq!(s.pending[0], p2[6..].to_vec());
        // Paket transaksi tidak masuk pending.
        assert!(s.buf.is_empty() || s.buf.len() < 4);
    }

    #[test]
    fn framer_resyncs_on_leading_garbage() {
        let pkt = d4::build_packet(0x00, d4::CMD03_REPLY, &[0x00, 0x00]);
        let mut s = D4Session {
            t: &mut NeverTransport,
            verbose: false,
            log: &mut |_s: String| {},
            socket: 0x02,
            buf: Vec::new(),
            pending: VecDeque::new(),
        };
        s.buf.extend_from_slice(&[0xaa, 0xbb, 0xcc]);
        s.buf.extend_from_slice(&pkt);
        // 0xaa != 0xbb → bukan kandidat; 0xbb,0xcc tidak sama; di awal paket
        // yang valid framer menemukan header dan membuang sampah.
        let got = s.take_buffered();
        assert!(got.is_some(), "paket valid harus terambil setelah resync");
    }

    #[test]
    fn dry_run_lines_cover_all_ops() {
        let profile = &crate::profiles::L3110;
        let opts = RunOpts::default();
        for op in [
            Op::Status,
            Op::Reset,
            Op::Clean,
            Op::NozzleCheck,
            Op::HeadAlignAuto,
            Op::HeadAlignManual,
        ] {
            let lines = dry_run_lines(profile, op, opts, SessionKind::D4);
            let text = lines.join("\n");
            assert!(
                text.contains("(dry-run — tidak ada data terkirim)"),
                "op={op:?}"
            );
            match op {
                Op::NozzleCheck | Op::HeadAlignAuto | Op::HeadAlignManual => {
                    assert!(text.contains("Frame ESC/P-R"), "op={op:?}");
                    assert!(text.contains("Urutan: ESC @"), "op={op:?}");
                }
                _ => {
                    assert!(text.contains("Paket negosiasi D4"), "op={op:?}");
                    assert!(text.contains("Paket sesi D4"), "op={op:?}");
                    assert!(text.contains("Frame data EPSON-CTRL"), "op={op:?}");
                    assert!(text.contains("CreditRequest"), "op={op:?}");
                }
            }
        }
    }

    #[test]
    fn dry_run_reset_lists_selected_writes() {
        let profile = &crate::profiles::L3110;
        let text = dry_run_lines(profile, Op::Reset, RunOpts::default(), SessionKind::D4)
            .join("\n");
        assert!(text.contains("10 paket tulis EEPROM"), "text={text}");
        assert!(text.contains("0x36"), "platen 0x5E harus tercantum");
        let only_main = dry_run_lines(
            profile,
            Op::Reset,
            RunOpts {
                reset_main: true,
                reset_platen: false,
            },
            SessionKind::D4,
        )
        .join("\n");
        assert!(only_main.contains("5 paket tulis EEPROM"), "text={only_main}");
    }

    /// Transport yang selalu gagal — dipakai test framer (tidak ada I/O).
    struct NeverTransport;
    impl Transport for NeverTransport {
        fn name(&self) -> String {
            "never".into()
        }
        fn write_timeout(&mut self, _d: &[u8], _t: u64) -> Result<usize> {
            bail!("tidak dipakai")
        }
        fn read_timeout(&mut self, _b: &mut [u8], _t: u64) -> Result<usize> {
            bail!("tidak dipakai")
        }
    }
}
