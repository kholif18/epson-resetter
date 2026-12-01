use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

use epson_resetter::printer::{self, Op, OpOutcome, RunOpts, SessionKind};
use epson_resetter::profiles;
use epson_resetter::transport::{self, TransportKind};

#[derive(Parser)]
#[command(
    name = "epson-resetter",
    version,
    about = "Resetter waste ink pad & perawatan printer Epson L-series untuk GNU/Linux",
    after_help = "Contoh:\n  epson-resetter list\n  epson-resetter --model l3110 status\n  epson-resetter --model l3110 reset --dry-run\n  epson-resetter --model l3110 reset            (tanya konfirmasi dulu)\n  epson-resetter --model l3110 reset --yes      (tanpa konfirmasi, untuk script)\n\nAkses USB biasanya butuh root atau udev rule: SUBSYSTEM==\"usb\", ATTRS{idVendor}==\"04b8\", MODE=\"0660\", GROUP=\"lp\"\nGUI tersedia pada binary terpisah: epson-resetter-gui"
)]
struct Cli {
    /// Model printer (id profile: l3110, l1210). Kosongkan untuk auto-match dari product string.
    #[arg(short, long, global = true)]
    model: Option<String>,

    /// Transport: libusb (langsung ke endpoint bulk) atau usblp (/dev/usb/lpN).
    #[arg(short, long, value_enum, default_value_t = TransportKindArg::LibUsb, global = true)]
    transport: TransportKindArg,

    /// Device usblp, mis. /dev/usb/lp0 (wajib untuk --transport usblp).
    #[arg(long, global = true)]
    device: Option<PathBuf>,

    /// Alamat USB bus:address, mis. 001:007 (libusb; default: perangkat pertama yang cocok).
    #[arg(long, global = true)]
    usb: Option<String>,

    /// Tampilkan seluruh paket dalam hex (verifikasi protokol).
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Cetak paket tanpa benar-benar mengirim ke printer.
    #[arg(long, global = true)]
    dry_run: bool,

    /// Paksa mode sesi: d4 (framing service) atau raw (ESC/P-R langsung).
    #[arg(long, value_enum, global = true)]
    session: Option<SessionKindArg>,

    #[command(subcommand)]
    command: Command,
}

#[derive(ValueEnum, Clone, Copy)]
enum TransportKindArg {
    LibUsb,
    Usblp,
}

impl From<TransportKindArg> for TransportKind {
    fn from(v: TransportKindArg) -> Self {
        match v {
            TransportKindArg::LibUsb => TransportKind::LibUsb,
            TransportKindArg::Usblp => TransportKind::UsbLp,
        }
    }
}

#[derive(ValueEnum, Clone, Copy)]
enum SessionKindArg {
    D4,
    Raw,
}

impl From<SessionKindArg> for SessionKind {
    fn from(v: SessionKindArg) -> Self {
        match v {
            SessionKindArg::D4 => SessionKind::D4,
            SessionKindArg::Raw => SessionKind::Raw,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Daftar printer Epson yang terdeteksi.
    List,
    /// Baca info printer / waste ink counter.
    Status,
    /// Reset waste ink pad counter.
    Reset {
        /// Lewati konfirmasi interaktif (untuk script/otomasi).
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Head cleaning.
    Clean,
    /// Nozzle check pattern print.
    NozzleCheck,
    /// Print head alignment (auto).
    AlignAuto,
    /// Print head alignment (manual pattern).
    AlignManual,
    /// Kirim byte hex mentah, mis. --data "1b 40" (mode debug).
    Raw {
        #[arg(short, long)]
        data: String,
    },
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn parse_usb_addr(spec: &str) -> Result<(u8, u8)> {
    let (b, a) = spec
        .split_once(':')
        .context("format --usb harus bus:address, mis. 001:007")?;
    let bus: u8 = b.parse().context("bus tidak valid")?;
    let addr: u8 = a.parse().context("address tidak valid")?;
    Ok((bus, addr))
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    // Validasi format --usb lebih awal sebelum operasi lain (mis. seleksi model
    // dari product string) supaya format yang salah langsung dilaporkan.
    let usb_addr = cli.usb.as_deref().map(parse_usb_addr).transpose()?;

    match &cli.command {
        Command::List => {
            let mut log = |s: String| println!("{s}");
            return printer::list(&mut log);
        }
        Command::Raw { data } => {
            let bytes = parse_hex(data)?;
            let mut t =
                transport::open_transport(cli.transport.into(), cli.device.as_ref(), usb_addr)?;
            t.write_timeout(&bytes, 5000)?;
            println!("terkirim {} byte.", bytes.len());
            return Ok(());
        }
        _ => {}
    }

    let profile = profiles::select_profile(cli.model.as_deref())?;
    let (op, reset_yes) = match &cli.command {
        Command::Status => (Op::Status, false),
        Command::Reset { yes } => (Op::Reset, *yes),
        Command::Clean => (Op::Clean, false),
        Command::NozzleCheck => (Op::NozzleCheck, false),
        Command::AlignAuto => (Op::HeadAlignAuto, false),
        Command::AlignManual => (Op::HeadAlignManual, false),
        _ => unreachable!(),
    };
    let session = cli.session.map(SessionKind::from).unwrap_or(SessionKind::D4);
    let opts = RunOpts::default();

    println!("Profil    : {}", profile.display);
    println!("Operasi   : {op}");

    if cli.dry_run {
        for line in printer::dry_run_lines(profile, op, opts, session) {
            println!("{line}");
        }
        return Ok(());
    }

    // Reset mengubah EEPROM — konfirmasi interaktif kecuali --yes.
    if op == Op::Reset && !reset_yes {
        confirm_reset(profile)?;
    }

    let mut t = transport::open_transport(cli.transport.into(), cli.device.as_ref(), usb_addr)?;
    println!("Transport : {}", t.name());
    let mut log = |s: String| println!("{s}");
    let outcome = match session {
        SessionKind::D4 => {
            printer::run_d4_session(t.as_mut(), profile, op, opts, cli.verbose, &mut log)?
        }
        SessionKind::Raw => {
            printer::run_raw_session(t.as_mut(), profile, op, opts, cli.verbose, &mut log)?
        }
    };
    match outcome {
        OpOutcome::Status(st) => {
            println!("{}", st.format_human());
        }
        OpOutcome::Done { summary, .. } => {
            println!("{summary}");
        }
    }
    Ok(())
}

/// Minta konfirmasi reset pada stdin (dibatalkan bila bukan `y`/`ya`/`yes`).
fn confirm_reset(profile: &profiles::ModelProfile) -> Result<()> {
    eprintln!("PERINGATAN: reset menulis EEPROM counter pada {}.", profile.display);
    eprintln!(
        "Hanya lakukan bila printer milik sendiri DAN wadah tinta limbah \
         (waste ink pad) sudah benar-benar dibersihkan/diganti."
    );
    eprint!("Ketik \"y\" untuk melanjutkan: ");
    io::stderr().flush().ok();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    let answer = line.trim().to_ascii_lowercase();
    if answer == "y" || answer == "ya" || answer == "yes" {
        return Ok(());
    }
    bail!("dibatalkan oleh pengguna (jawaban: {:?})", line.trim());
}

fn parse_hex(s: &str) -> Result<Vec<u8>> {
    let cleaned: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if cleaned.is_empty() {
        bail!("--data kosong; contoh: \"1b 40\" atau \"1B2852\"");
    }
    if cleaned.len() % 2 != 0 {
        bail!("jumlah digit hex harus genap");
    }
    (0..cleaned.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&cleaned[i..i + 2], 16).map_err(Into::into))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use epson_resetter::printer::Op;
    use epson_resetter::profiles;

    // ── parse_usb_addr ───────────────────────────────────────────────────────

    #[test]
    fn parse_usb_addr_valid() {
        assert_eq!(parse_usb_addr("001:007").unwrap(), (1u8, 7u8));
        assert_eq!(parse_usb_addr("1:7").unwrap(), (1u8, 7u8));
        assert_eq!(parse_usb_addr("0:0").unwrap(), (0u8, 0u8));
        assert_eq!(parse_usb_addr("255:255").unwrap(), (255u8, 255u8));
    }

    #[test]
    fn parse_usb_addr_missing_colon() {
        let err = parse_usb_addr("001007").unwrap_err();
        assert!(
            format!("{err:#}").contains("format --usb harus bus:address"),
            "got: {err:#}"
        );
    }

    #[test]
    fn parse_usb_addr_invalid_bus() {
        for spec in &["abc:007", "256:007", ":007"] {
            let err = parse_usb_addr(spec).unwrap_err();
            assert!(
                format!("{err:#}").contains("bus tidak valid"),
                "spec={spec} got: {err:#}"
            );
        }
    }

    #[test]
    fn parse_usb_addr_invalid_address() {
        for spec in &["001:xyz", "001:256", "001:"] {
            let err = parse_usb_addr(spec).unwrap_err();
            assert!(
                format!("{err:#}").contains("address tidak valid"),
                "spec={spec} got: {err:#}"
            );
        }
    }

    // ── parse_hex ────────────────────────────────────────────────────────────

    #[test]
    fn parse_hex_valid_spaced() {
        assert_eq!(parse_hex("1b 40").unwrap(), vec![0x1b, 0x40]);
    }

    #[test]
    fn parse_hex_valid_no_spaces() {
        assert_eq!(parse_hex("1B2852").unwrap(), vec![0x1b, 0x28, 0x52]);
    }

    #[test]
    fn parse_hex_valid_mixed_case_spaces() {
        assert_eq!(
            parse_hex("De aD Be eF").unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
    }

    #[test]
    fn parse_hex_empty_rejected() {
        let err = parse_hex("").unwrap_err();
        assert!(format!("{err:#}").contains("--data kosong"), "got: {err:#}");
    }

    #[test]
    fn parse_hex_only_spaces_rejected() {
        let err = parse_hex("   ").unwrap_err();
        assert!(format!("{err:#}").contains("--data kosong"), "got: {err:#}");
    }

    #[test]
    fn parse_hex_odd_digits_rejected() {
        let err = parse_hex("1b4").unwrap_err();
        assert!(
            format!("{err:#}").contains("jumlah digit hex harus genap"),
            "got: {err:#}"
        );
    }

    // ── dry_run_lines ────────────────────────────────────────────────────────

    // Cetak keluaran dry-run dilakukan oleh printer::dry_run_lines (dipakai
    // CLI & GUI); test di sini memastikan setiap op menghasilkan paket yang
    // benar untuk kedua profil.

    #[test]
    fn dry_run_lines_covers_all_ops_d4() {
        let opts = RunOpts::default();
        for model_id in &["l3110", "l1210"] {
            let profile = profiles::select_profile(Some(model_id)).unwrap();
            for op in [
                Op::Status,
                Op::Reset,
                Op::Clean,
                Op::NozzleCheck,
                Op::HeadAlignAuto,
                Op::HeadAlignManual,
            ] {
                let lines = printer::dry_run_lines(profile, op, opts, SessionKind::D4);
                let joined = lines.join("\n");
                assert!(!joined.is_empty(), "model={model_id} op={op:?} kosong");
                assert!(
                    joined.contains("tidak ada data terkirim"),
                    "model={model_id} op={op:?} tanpa banner dry-run:\n{joined}"
                );
                if matches!(op, Op::Status | Op::Reset | Op::Clean) {
                    assert!(
                        joined.contains("Frame data EPSON-CTRL"),
                        "model={model_id} op={op:?} tanpa frame ctrl:\n{joined}"
                    );
                } else {
                    assert!(
                        joined.contains("Frame ESC/P-R"),
                        "model={model_id} op={op:?} tanpa frame ESC/P-R:\n{joined}"
                    );
                }
            }
        }
    }

    #[test]
    fn dry_run_reset_lists_eeprom_writes() {
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        let joined =
            printer::dry_run_lines(profile, Op::Reset, RunOpts::default(), SessionKind::D4)
                .join("\n");
        assert!(
            joined.contains("paket tulis EEPROM"),
            "reset dry-run harus menyebut paket tulis EEPROM:\n{joined}"
        );
        assert!(
            joined.contains("baca-balik"),
            "reset dry-run harus menyebut verifikasi baca-balik:\n{joined}"
        );
    }

    #[test]
    fn dry_run_raw_session_status_skips_eeprom() {
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        let joined =
            printer::dry_run_lines(profile, Op::Status, RunOpts::default(), SessionKind::Raw)
                .join("\n");
        assert!(
            joined.contains("@BDC ST2"),
            "sesi raw harus menyebut stream ST2:\n{joined}"
        );
        assert!(
            !joined.contains("Frame data EPSON-CTRL"),
            "sesi raw tidak boleh menampilkan frame D4:\n{joined}"
        );
    }

    #[test]
    fn dry_run_l1210_reset_mentions_commit_flag() {
        let profile = profiles::select_profile(Some("l1210")).unwrap();
        let joined =
            printer::dry_run_lines(profile, Op::Reset, RunOpts::default(), SessionKind::D4)
                .join("\n");
        assert!(
            joined.contains("commit flag"),
            "reset L1210 harus menyebut commit flag close-op:\n{joined}"
        );
    }

    #[test]
    fn dry_run_frame_cross_profile() {
        for model_id in &["l3110", "l1210"] {
            let profile = profiles::select_profile(Some(model_id)).unwrap();
            for op in [
                Op::Status,
                Op::Reset,
                Op::Clean,
                Op::NozzleCheck,
                Op::HeadAlignAuto,
                Op::HeadAlignManual,
            ] {
                let joined =
                    printer::dry_run_lines(profile, op, RunOpts::default(), SessionKind::D4)
                        .join("\n");
                assert!(!joined.is_empty(), "model={model_id} op={op:?} kosong");
            }
        }
    }
}
