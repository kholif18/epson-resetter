use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::d4;
use crate::escpr;
use crate::profiles::ModelProfile;
use crate::transport::{read_packet, Transport};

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
}

impl std::fmt::Display for Op {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Op::Status => write!(f, "Status"),
            Op::Reset => write!(f, "Reset Counter"),
            Op::Clean => write!(f, "Head Cleaning"),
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
}

impl<'a> D4Session<'a> {
    pub fn open(t: &'a mut dyn Transport, verbose: bool, log: Logger<'a>) -> Result<Self> {
        let mut s = D4Session {
            t,
            seq: 0x00,
            verbose,
            log,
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
}

/// Pertukaran ESC/P-R polos (gaya escputil, tanpa framing D4).
pub fn run_raw_session(
    t: &mut dyn Transport,
    profile: &ModelProfile,
    op: Op,
    verbose: bool,
    log: Logger,
) -> Result<()> {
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
    Ok(())
}

/// Pertukaran terframing D4 (jalur adjustment program).
pub fn run_d4_session(
    t: &mut dyn Transport,
    profile: &ModelProfile,
    op: Op,
    verbose: bool,
    log: Logger,
) -> Result<()> {
    let mut s = D4Session::open(t, verbose, log)?;
    let frame = frame_for(profile, op);
    if verbose {
        (s.log)(format!(
            ">> frame ESC/P-R (di dalam D4):\n{}",
            d4::hexdump(&frame)
        ));
    }
    s.send_data(&frame)?;
    let resp = s.recv_data().unwrap_or_default();
    dump_response(s.log, "respons printer (data channel)", &resp);
    s.close();
    Ok(())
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
