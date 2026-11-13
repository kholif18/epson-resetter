use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

use epson_resetter::d4;
use epson_resetter::printer::{self, Op, SessionKind};
use epson_resetter::profiles;
use epson_resetter::transport::{self, TransportKind};

#[derive(Parser)]
#[command(
    name = "epson-resetter",
    version,
    about = "Resetter waste ink pad & perawatan printer Epson L-series untuk GNU/Linux",
    after_help = "Contoh:\n  epson-resetter list\n  epson-resetter --model l3110 status\n  epson-resetter --model l3110 reset\n  epson-resetter --model l3110 reset --dry-run\n\nAkses USB biasanya butuh root atau udev rule: SUBSYSTEM==\"usb\", ATTRS{idVendor}==\"04b8\", MODE=\"0660\", GROUP=\"lp\"\nGUI tersedia pada binary terpisah: epson-resetter-gui"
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
    Reset,
    /// Head cleaning.
    Clean,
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

    match cli.command {
        Command::List => {
            let mut log = |s: String| println!("{s}");
            return printer::list(&mut log);
        }
        Command::Raw { ref data } => {
            let bytes = parse_hex(data)?;
            let mut t = transport::open_transport(
                cli.transport.into(),
                cli.device.as_ref(),
                usb_addr,
            )?;
            t.write_timeout(&bytes, 5000)?;
            println!("terkirim {} byte.", bytes.len());
            return Ok(());
        }
        _ => {}
    }

    let profile = profiles::select_profile(cli.model.as_deref())?;
    let op = match cli.command {
        Command::Status => Op::Status,
        Command::Reset => Op::Reset,
        Command::Clean => Op::Clean,
        _ => unreachable!(),
    };

    println!("Profil    : {}", profile.display);
    println!("Operasi   : {op}");

    if cli.dry_run {
        print_dry_run(profile, op);
        return Ok(());
    }

    let mut t = transport::open_transport(
        cli.transport.into(),
        cli.device.as_ref(),
        usb_addr,
    )?;
    println!("Transport : {}", t.name());
    let mut log = |s: String| println!("{s}");
    match cli
        .session
        .map(SessionKind::from)
        .unwrap_or(SessionKind::D4)
    {
        SessionKind::D4 => printer::run_d4_session(t.as_mut(), profile, op, cli.verbose, &mut log)?,
        SessionKind::Raw => {
            printer::run_raw_session(t.as_mut(), profile, op, cli.verbose, &mut log)?
        }
    }
    Ok(())
}

fn print_dry_run(profile: &profiles::ModelProfile, op: Op) {
    let frame = match op {
        Op::Status => profile.status_cmd.frame(),
        Op::Reset => profile.reset_cmd.frame(),
        Op::Clean => profile.clean_cmd.frame(),
    };
    println!("Transport : (dry-run — tidak ada data terkirim)");
    println!(
        "Paket negosiasi D4 ({} byte):",
        d4::NEGOTIATION_PACKET.len()
    );
    print!("{}", d4::hexdump(&d4::NEGOTIATION_PACKET));
    println!("Paket sesi D4 ({} byte):", d4::SESSION_CTRL_PACKET.len());
    print!("{}", d4::hexdump(&d4::SESSION_CTRL_PACKET));
    println!("Paket tutup channel ctrl:");
    print!(
        "{}",
        d4::hexdump(&d4::close_channel_packet(d4::CHANNEL_CTRL))
    );
    println!("Frame ESC/P-R:");
    print!("{}", d4::hexdump(&frame));
    println!("Urutan: ESC @ → ESC ( R \"REMOTE1\" → frame di atas → ESC @");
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
