use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::d4;
use crate::escpr;
use crate::profiles::ModelProfile;
use crate::transport::{read_packet, Transport};

/// Jumlah percobaan wake + query sebelum give up.
const MAX_RETRIES: usize = 3;
/// Delay awal antar percobaan (ms), dikalikan 2 setiap retry.
const BASE_RETRY_DELAY_MS: u64 = 500;

/// Bangunkan printer sleep dengan sekuens `ESC @` (init) berulang.
/// Beberapa printer Epson (terutama L1210/L3110 keluarga) masuk mode sleep
/// setelah idle dan butuh init berulang sebelum merespons perintah status.
fn wake_printer(t: &mut dyn Transport, log: Logger) -> Result<()> {
    for i in 0..3 {
        let _ = t.write_timeout(escpr::INIT, 1000);
        log(format!(">> wake ESC @ ({}/3)", i + 1));
        std::thread::sleep(Duration::from_millis(300));
    }
    // Kirim ENTER_REMOTE sekali setelah init berulang (mirip AdjProg).
    let _ = t.write_timeout(escpr::ENTER_REMOTE, 1000);
    log(">> wake ESC ( R REMOTE1".into());
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}

const IO_TIMEOUT_MS: u64 = 5000;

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

/// Sesi D4 di atas transport byte, meniru alur `ADD4*` pada `CApdadrv`:
/// negosiasi → kontrol sesi → pertukaran terframing di channel 0x40.
pub struct D4Session<'a> {
    t: &'a mut dyn Transport,
    seq: u8,
    pub verbose: bool,
    log: Logger<'a>,
    /// Paket status BDC yang mungkin diterima saat handshake
    pub bdc_status: Option<Vec<u8>>,
}

impl<'a> D4Session<'a> {
    pub fn open(t: &'a mut dyn Transport, verbose: bool, log: Logger<'a>) -> Result<Self> {
        let mut s = D4Session {
            t,
            seq: 0x00,
            verbose,
            log,
            bdc_status: None,
        };
        s.negotiate()?;
        Ok(s)
    }

    fn say(&mut self, line: String) {
        (self.log)(line);
    }

    fn tx(&mut self, data: &[u8]) -> Result<()> {
        let n = self.t.write_timeout(data, IO_TIMEOUT_MS)?;
        if n != data.len() {
            bail!("kirim tidak lengkap: {n}/{} byte", data.len());
        }
        if self.verbose {
            self.say(format!(
                ">> kirim {} byte:\n{}",
                data.len(),
                d4::hexdump(data)
            ));
        }
        Ok(())
    }

    fn rx(&mut self) -> Result<Vec<u8>> {
        let pkt = read_packet(self.t, IO_TIMEOUT_MS)
            .context("tidak ada respons dari printer (timeout 5s)")?;
        if self.verbose {
            self.say(format!(
                "<< terima {} byte:\n{}",
                pkt.len(),
                d4::hexdump(&pkt)
            ));
        }
        // Deteksi paket BDC status (@BDC ST2)
        if pkt.len() >= 10 && (&pkt[..8] == b"@BDC ST2" || &pkt[..9] == b"@BDC ST2\r") {
            self.bdc_status = Some(pkt.clone());
            if self.verbose {
                self.say("<< BDC status packet diterima".into());
            }
            return Ok(pkt);
        }
        Ok(pkt)
    }

    fn negotiate(&mut self) -> Result<()> {
        // 1) Paket negosiasi IEEE 1284.4 / EJL (diekstrak verbatim).
        self.tx(&d4::NEGOTIATION_PACKET)?;
        let resp = self.rx()?;
        if let Some(&b) = resp.get(7) {
            if !d4::status_ok(b) {
                self.say(format!(
                    "peringatan: status negosiasi D4 tidak standar: {b:#04x} (lanjut)"
                ));
            }
        } else if self.verbose {
            self.say("peringatan: respons negosiasi < 8 byte (lanjut)".into());
        }

        // 2) Paket kontrol sesi (diekstrak verbatim).
        self.tx(&d4::SESSION_CTRL_PACKET)?;
        let resp = self.rx()?;
        if let Some(&b) = resp.get(7) {
            if !d4::status_ok(b) {
                self.say(format!(
                    "peringatan: status sesi D4 tidak standar: {b:#04x} (lanjut)"
                ));
            }
        }

        // 3) Aturan ACK: byte 6 respons = byte 6 permintaan + 0x80.
        if d4::ack_matches(&d4::SESSION_CTRL_PACKET, &resp) {
            self.seq = resp[6];
        }
        Ok(())
    }

    /// Kirim satu paket kontrol terframing, kembalikan responsnya.
    pub fn send_ctrl(&mut self, cmd: u8, payload: &[u8]) -> Result<Vec<u8>> {
        let seq = self.seq.wrapping_add(0x80);
        let req = d4::build_packet(seq, cmd, payload);
        self.tx(&req)?;
        let resp = self.rx()?;
        if d4::ack_matches(&req, &resp) {
            self.seq = resp[6];
        } else if self.verbose {
            self.say(format!(
                "peringatan: ACK tidak cocok (req[6]={:#04x} resp[6]={:#04x})",
                req[6],
                resp.get(6).copied().unwrap_or(0)
            ));
        }
        Ok(resp)
    }

    /// Tutup channel D4 (paket 10 byte, layout hasil ekstraksi).
    pub fn close_channel(&mut self, ch: u8) -> Result<()> {
        let pkt = d4::close_channel_packet(ch);
        self.tx(&pkt)?;
        let _ = self.rx();
        Ok(())
    }

    /// Kirim payload di channel data dalam paket terframing ≤240 byte.
    pub fn send_data(&mut self, payload: &[u8]) -> Result<()> {
        for chunk in payload.chunks(240) {
            self.send_ctrl(d4::CHANNEL_DATA, chunk)?;
        }
        Ok(())
    }

    /// Kirim perintah ESC/P-R remote (II, EI, CL, dll) via control channel (0x02).
    /// Menggunakan format paket kontrol D4 dengan cmd=0x10 (execute remote command).
    pub fn send_ctrl_remote(&mut self, escpr_cmd: &[u8]) -> Result<Vec<u8>> {
        // 0x10 = execute remote command (berdasarkan analisis apdadrv.dll ADD4SendAndReceiveCtrlCh)
        let resp = self.send_ctrl(0x10, escpr_cmd)?;
        Ok(resp)
    }

    /// Baca payload satu paket channel data.
    pub fn recv_data(&mut self) -> Result<Vec<u8>> {
        let pkt = self.rx()?;
        Ok(pkt.iter().skip(7).copied().collect())
    }

    pub fn close(&mut self) {
        let _ = self.close_channel(d4::CHANNEL_DATA);
        let _ = self.close_channel(d4::CHANNEL_CTRL);
    }
}

fn enter_remote(t: &mut dyn Transport) -> Result<()> {
    t.write_timeout(escpr::INIT, IO_TIMEOUT_MS)
        .context("kirim ESC @")?;
    t.write_timeout(escpr::ENTER_REMOTE, IO_TIMEOUT_MS)
        .context("kirim ESC ( R REMOTE1")?;
    Ok(())
}

fn frame_for(profile: &ModelProfile, op: Op) -> Vec<u8> {
    match op {
        Op::Status => profile.status_cmd.frame(),
        Op::Reset => profile.reset_cmd.frame(),
        Op::Clean => profile.clean_cmd.frame(),
        Op::NozzleCheck => escpr::NOZZLE_CHECK.to_vec(),
        Op::HeadAlignAuto => escpr::head_alignment_auto(),
        Op::HeadAlignManual => escpr::head_alignment_manual(),
    }
}

/// Parsed printer status information from `II` command response.
#[derive(Debug, Clone, Default)]
pub struct PrinterStatus {
    /// Main waste ink pad counter (raw points, max ~20800 from Adjustment Program).
    pub main_pad: Option<u16>,
    /// Platen/borderless waste ink pad counter (raw points, max ~41000 from Adjustment Program).
    pub platen_pad: Option<u16>,
    /// Total printed pages (approx).
    pub total_prints: Option<u32>,
    /// Maintenance/flushing box counter.
    pub maintenance_counter: Option<u16>,
    /// Raw response bytes for debugging.
    pub raw: Vec<u8>,
}

// Max values extracted from Epson Adjustment Program L120/L3110/L1210 family
pub const MAIN_PAD_MAX: u16 = 20800;
pub const PLATEN_PAD_MAX: u16 = 41000;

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

impl PrinterStatus {
    /// Parse status from `II` command response.
    /// Response format based on Epson service manual / adjustment program analysis.
    /// The `II` command with 4 zero params returns a structured data block.
    pub fn parse(data: &[u8]) -> Self {
        let mut s = Self {
            raw: data.to_vec(),
            ..Default::default()
        };
        if data.len() < 8 {
            return s;
        }

        // 1) Format @BDC ST2 (Epson Bi-Directional Communication Status packet)
        // Header: "@BDC ST2\r\n"
        if data.starts_with(b"@BDC ST2\r\n") || (data.len() > 10 && &data[..8] == b"@BDC ST2") {
            // Tag-length-value / binary fields after header (offset 10)
            // Di dump teramati:
            // Offset 73 (0x49): Serial number "@.XAJZ018347GM"
            // Counter fields disimpan di block TLV BDC.
            // Tag 0x36 / 0x37 atau offset fixed:
            // Coba scan field counter di payload BDC:
            // Offset ~74-88: serial
            // Points counter biasanya disimpan sebagai 16-bit BE di field khusus.
            // Simpan raw dan coba ekstrak nilai yang ada
            for i in 10..data.len().saturating_sub(4) {
                // Cari signature field pad counter jika ada
                if data[i] == 0x36 && i + 32 < data.len() {
                    // Blok status counter
                    let m = u16::from_be_bytes([data[i + 8], data[i + 9]]);
                    let p = u16::from_be_bytes([data[i + 12], data[i + 13]]);
                    if m > 0 && m <= MAIN_PAD_MAX {
                        s.main_pad = Some(m);
                    }
                    if p <= PLATEN_PAD_MAX {
                        s.platen_pad = Some(p);
                    }
                }
            }
            return s;
        }

        // 2) Big-endian 16-bit values at known offsets (dari respons II langsung / AdjProg).
        // Offset 0-1: Main waste ink pad counter (points)
        // Offset 2-3: Platen/borderless waste ink pad counter (points)
        // Offset 4-7: Total prints (32-bit BE)
        // Offset 8-9: Maintenance/flushing box counter
        s.main_pad = Some(u16::from_be_bytes([data[0], data[1]]));
        s.platen_pad = Some(u16::from_be_bytes([data[2], data[3]]));
        if data.len() >= 8 {
            s.total_prints = Some(u32::from_be_bytes([data[4], data[5], data[6], data[7]]));
        }
        if data.len() >= 10 {
            s.maintenance_counter = Some(u16::from_be_bytes([data[8], data[9]]));
        }
        s
    }

    /// Persentase keterisian main pad terhadap maksimum AdjProg.
    pub fn main_pct(&self) -> Option<f32> {
        self.main_pad
            .map(|v| (v as f32 / MAIN_PAD_MAX as f32 * 100.0).min(100.0))
    }

    /// Persentase keterisian platen pad terhadap maksimum AdjProg.
    pub fn platen_pct(&self) -> Option<f32> {
        self.platen_pad
            .map(|v| (v as f32 / PLATEN_PAD_MAX as f32 * 100.0).min(100.0))
    }

    /// Ringkasan satu baris untuk status bar GUI/CLI.
    pub fn summary_line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(v) = self.main_pad {
            let pct = self.main_pct().unwrap_or(0.0);
            parts.push(format!(
                "Main pad {v}/{MAIN_PAD_MAX} point ({pct:.1}%, {})",
                Level::from_pct(pct).label()
            ));
        }
        if let Some(v) = self.platen_pad {
            let pct = self.platen_pct().unwrap_or(0.0);
            parts.push(format!(
                "Platen pad {v}/{PLATEN_PAD_MAX} point ({pct:.1}%, {})",
                Level::from_pct(pct).label()
            ));
        }
        if parts.is_empty() {
            format!("respons {} byte (belum terparse)", self.raw.len())
        } else {
            parts.join(" · ")
        }
    }

    /// Format as human-readable Indonesian string, matching Adjustment Program style.
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        out.push_str("=== STATUS PRINTER (Waste Ink Pad Counter) ===\n");
        if let Some(v) = self.main_pad {
            let pct = self.main_pct().unwrap_or(0.0);
            out.push_str(&format!(
                "Main pad counter : {} point  ({:.1}%, Max {} point) — {}\n",
                v,
                pct,
                MAIN_PAD_MAX,
                Level::from_pct(pct).label()
            ));
        }
        if let Some(v) = self.platen_pad {
            let pct = self.platen_pct().unwrap_or(0.0);
            out.push_str(&format!(
                "Platen pad counter: {} point  ({:.1}%, Max {} point) — {}\n",
                v,
                pct,
                PLATEN_PAD_MAX,
                Level::from_pct(pct).label()
            ));
        }
        if let Some(v) = self.total_prints {
            out.push_str(&format!("Page counter      : {}\n", v));
        }
        if let Some(v) = self.maintenance_counter {
            out.push_str(&format!("Maintenance counter: {}\n", v));
        }
        out.push_str(&format!("Raw response: {} byte", self.raw.len()));
        out
    }
}

fn dump_response(log: &mut dyn FnMut(String), label: &str, data: &[u8]) {
    let ascii: String = data
        .iter()
        .map(|&b| {
            if (0x20..0x7f).contains(&b) {
                b as char
            } else {
                '.'
            }
        })
        .collect();
    log(format!(
        "{label}: {} byte\n{}  teks: {ascii:?}",
        data.len(),
        d4::hexdump(data)
    ));
    // If this looks like a status response (II command), also show parsed.
    if data.len() >= 8 {
        let status = PrinterStatus::parse(data);
        log(status.format_human());
    }
}

/// Pertukaran ESC/P-R polos (gaya escputil, tanpa framing D4).
/// Mengembalikan byte respons mentah dari printer.
pub fn run_raw_session(
    t: &mut dyn Transport,
    profile: &ModelProfile,
    op: Op,
    verbose: bool,
    log: Logger,
) -> Result<Vec<u8>> {
    let mut delay_ms = BASE_RETRY_DELAY_MS;
    for attempt in 1..=MAX_RETRIES {
        if attempt > 1 {
            log(format!("--- Retry {}/{} (delay {} ms) ---", attempt, MAX_RETRIES, delay_ms));
            let _ = wake_printer(t, log);
            std::thread::sleep(Duration::from_millis(delay_ms));
            delay_ms *= 2;
        }

        enter_remote(t)?;
        let frame = frame_for(profile, op);
        if verbose {
            log(format!(">> frame ESC/P-R:\n{}", d4::hexdump(&frame)));
        }
        t.write_timeout(&frame, IO_TIMEOUT_MS)?;
        std::thread::sleep(Duration::from_millis(500));
        let mut buf = [0u8; 4096];
        let mut got = Vec::new();
        // Kumpulkan semua yang dikirim printer dalam jendela respons.
        loop {
            match t.read_timeout(&mut buf, 1500) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) => return Err(e),
            }
        }
        dump_response(log, "respons printer", &got);
        let _ = t.write_timeout(escpr::INIT, IO_TIMEOUT_MS);

        if op == Op::Status && got.len() < 8 && attempt < MAX_RETRIES {
            log(format!(
                "peringatan: respons status {} byte (butuh ≥8), coba wake ulang...",
                got.len()
            ));
            continue;
        }

        return Ok(got);
    }
    bail!(
        "respons status kosong setelah {} percobaan — printer mungkin dalam deep sleep; \
         bangunkan fisik (tekan tombol / buka tutup scanner) lalu coba lagi",
        MAX_RETRIES
    )
}

/// Cek status khusus untuk printer yang mengembalikan stream @BDC ST2 (seperti L3110).
pub fn query_bdc_status(t: &mut dyn Transport, log: Logger) -> Result<PrinterStatus> {
    // 1) Kirim negosiasi EJL untuk memicu semburan @BDC ST2 dari printer
    t.write_timeout(&d4::NEGOTIATION_PACKET, IO_TIMEOUT_MS)?;
    let mut buf = vec![0u8; 4096];
    let start = std::time::Instant::now();
    let mut all_data = Vec::new();

    while start.elapsed() < Duration::from_millis(3000) {
        match t.read_timeout(&mut buf, 800) {
            Ok(0) => continue,
            Ok(n) => {
                all_data.extend_from_slice(&buf[..n]);
                if all_data.len() >= 100 {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    if all_data.is_empty() {
        bail!("respons printer kosong");
    }

    dump_response(log, "respons printer (BDC stream)", &all_data);
    Ok(PrinterStatus::parse(&all_data))
}

/// Pertukaran terframing D4 (jalur adjustment program).
/// Mengembalikan payload data respons dari printer.
pub fn run_d4_session(
    t: &mut dyn Transport,
    profile: &ModelProfile,
    op: Op,
    verbose: bool,
    log: Logger,
) -> Result<Vec<u8>> {
    let mut delay_ms = BASE_RETRY_DELAY_MS;
    for attempt in 1..=MAX_RETRIES {
        if attempt > 1 {
            log(format!("--- Retry {}/{} (delay {} ms) ---", attempt, MAX_RETRIES, delay_ms));
            let _ = wake_printer(t, log);
            std::thread::sleep(Duration::from_millis(delay_ms));
            delay_ms *= 2;
        }

        // Coba query BDC status langsung untuk operasi Status
        // L3110/L3210 sering mengembalikan @BDC ST2 langsung setelah negosiasi EJL
        if op == Op::Status {
            // Cek apakah printer merespons BDC stream
            if let Ok(bdc_status) = query_bdc_status(t, log) {
                dump_response(log, "BDC status (fallback)", &bdc_status.raw);
                return Ok(bdc_status.raw);
            }
        }

        let mut s = match D4Session::open(t, verbose, log) {
            Ok(s) => s,
            Err(e) if attempt < MAX_RETRIES => {
                log(format!("peringatan: negosiasi D4 gagal ({e:#}), coba wake ulang..."));
                continue;
            }
            Err(e) => return Err(e),
        };

        // Cek apakah BDC status sudah diterima saat handshake
        if let Some(bdc) = &s.bdc_status {
            if op == Op::Status {
                dump_response(log, "BDC status dari handshake", bdc);
                return Ok(bdc.clone());
            }
        }

        // ===== Buka channel kontrol (0x02) =====
        let open_ctrl = d4::open_channel_packet(d4::CHANNEL_CTRL, 0x100, 0x100);
        s.tx(&open_ctrl)?;
        let resp = s.rx()?;
        if verbose { s.say(format!("<< open ctrl resp:\n{}", d4::hexdump(&resp))); }
        if resp.len() < 8 || !d4::status_ok(resp[7]) {
            bail!("open ctrl channel gagal: status={:#04x}", resp.get(7).copied().unwrap_or(0));
        }
        // ===== Kirim INIT+REMOTE1 via control channel (wajib sebelum perintah remote) =====
        let mut remote = Vec::new();
        remote.extend_from_slice(escpr::INIT);
        remote.extend_from_slice(escpr::ENTER_REMOTE);
        let frame_remote = d4::data_frame(d4::CHANNEL_CTRL, &remote);
        s.tx(&frame_remote)?;
        let _ = s.rx()?; // ACK/credit flow untuk REMOTE1

        let frame = frame_for(profile, op);
        if verbose {
            (s.log)(format!(
                ">> frame ESC/P-R (via ctrl ch):\n{}",
                d4::hexdump(&frame)
            ));
        }
        // Kirim perintah remote (II/EI/CL) via CONTROL CHANNEL (0x02), bukan data channel
        let resp = s.send_ctrl_remote(&frame)?;
        dump_response(s.log, "respons printer (ctrl ch remote)", &resp);
        s.close();

        // Untuk status: respons bisa berupa data counter atau ACK
        // Untuk reset/clean: ACK saja sudah cukup
        if op == Op::Status && resp.len() < 8 && attempt < MAX_RETRIES {
            (s.log)(format!(
                "peringatan: respons status {} byte (butuh ≥8), coba wake ulang...",
                resp.len()
            ));
            continue;
        }

        return Ok(resp);
    }
    bail!(
        "respons status kosong setelah {} percobaan — printer mungkin dalam deep sleep; \
         bangunkan fisik (tekan tombol / buka tutup scanner) lalu coba lagi",
        MAX_RETRIES
    )
}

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

    #[test]
    fn printer_status_parse_minimal() {
        // 8 bytes: main=0x1234, platen=0x5678, prints=0x00000000
        let data = [0x12, 0x34, 0x56, 0x78, 0x00, 0x00, 0x00, 0x00];
        let s = PrinterStatus::parse(&data);
        assert_eq!(s.main_pad, Some(0x1234));
        assert_eq!(s.platen_pad, Some(0x5678));
        assert_eq!(s.total_prints, Some(0));
        assert_eq!(s.maintenance_counter, None);
    }

    #[test]
    fn printer_status_parse_with_maintenance() {
        // 10 bytes: + maintenance=0x9ABC
        let data = [0x12, 0x34, 0x56, 0x78, 0x00, 0x00, 0x00, 0x00, 0x9A, 0xBC];
        let s = PrinterStatus::parse(&data);
        assert_eq!(s.maintenance_counter, Some(0x9ABC));
    }

    #[test]
    fn printer_status_parse_short_response() {
        // < 8 bytes → all None except raw
        let data = [0x12, 0x34];
        let s = PrinterStatus::parse(&data);
        assert_eq!(s.main_pad, None);
        assert_eq!(s.raw, vec![0x12, 0x34]);
    }

    #[test]
    fn printer_status_format_human_contains_key_fields() {
        let data = [
            0x00, 0x64, // main = 100
            0x00, 0x32, // platen = 50
            0x00, 0x00, 0x01, 0xF4, // prints = 500
            0x00, 0x0A, // maintenance = 10
        ];
        let s = PrinterStatus::parse(&data);
        let out = s.format_human();
        assert!(out.contains("Main pad counter"));
        assert!(out.contains("100"));
        assert!(out.contains("Platen pad counter"));
        assert!(out.contains("50"));
        assert!(out.contains("Page counter"));
        assert!(out.contains("500"));
        assert!(out.contains("Maintenance counter"));
        assert!(out.contains("10"));
        assert!(out.contains("Raw response"));
    }

    #[test]
    fn printer_status_percentages_match_adjustment_program_max() {
        // Main pad at max
        let data = [
            0x51, 0x40, // 20800 = MAIN_PAD_MAX
            0x00, 0x00, // platen = 0
            0x00, 0x00, 0x00, 0x00, // prints = 0
        ];
        let s = PrinterStatus::parse(&data);
        assert_eq!(s.main_pct(), Some(100.0));

        // Platen pad at max
        let data = [
            0x00, 0x00, // main = 0
            0xA0, 0x28, // 41000 = PLATEN_PAD_MAX
            0x00, 0x00, 0x00, 0x00, // prints = 0
        ];
        let s = PrinterStatus::parse(&data);
        assert_eq!(s.platen_pct(), Some(100.0));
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
    fn summary_line_shows_pads_with_levels() {
        // main = 20800 (100% → Penuh), platen = 0 (0% → Aman)
        let data = [0x51, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let s = PrinterStatus::parse(&data);
        let line = s.summary_line();
        assert!(line.contains("Main pad 20800/20800 point (100.0%, Penuh)"), "line={line}");
        assert!(line.contains("Platen pad 0/41000 point (0.0%, Aman)"), "line={line}");
        assert!(line.contains('·'), "line={line}");
    }

    #[test]
    fn summary_line_short_response_mentions_byte_count() {
        let s = PrinterStatus::parse(&[0x01, 0x02]);
        assert_eq!(s.summary_line(), "respons 2 byte (belum terparse)");
    }
}
