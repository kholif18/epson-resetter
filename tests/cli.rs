//! Integration tests untuk binary CLI `epson-resetter`.
//!
//! Semua test di sini bebas hardware: tidak membuka transport USB,
//! hanya memeriksa parsing argumen clap dan keluaran mode `--dry-run`.

use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_epson-resetter"))
}

/// Jalankan binary, kembalikan (status_code, stdout, stderr).
fn run(args: &[&str]) -> (Option<i32>, String, String) {
    let out = bin()
        .args(args)
        .output()
        .expect("gagal menjalankan epson-resetter");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

// ── Pemrosesan argumen clap ──────────────────────────────────────

#[test]
fn help_exits_zero_and_shows_usage() {
    let (code, stdout, _) = run(&["--help"]);
    assert_eq!(code, Some(0), "--help harus exit 0");
    assert!(
        stdout.contains("epson-resetter"),
        "usage harus menyebut nama binary"
    );
    assert!(
        stdout.contains("dry-run"),
        "help harus mendokumentasikan --dry-run"
    );
    assert!(
        stdout.contains("list"),
        "help harus mencantumkan subcommand list"
    );
}

#[test]
fn unknown_flag_exits_nonzero() {
    let (code, _, stderr) = run(&["--definitely-not-a-flag"]);
    assert_ne!(code, Some(0), "flag tak dikenal harus gagal");
    assert!(!stderr.is_empty(), "harus ada pesan error di stderr");
}

#[test]
fn unknown_subcommand_exits_nonzero() {
    let (code, _, stderr) = run(&["frobnicate"]);
    assert_ne!(code, Some(0), "subcommand tak dikenal harus gagal");
    assert!(!stderr.is_empty(), "harus ada pesan error di stderr");
}

// ── Mode --dry-run (tanpa hardware) ──────────────────────────────

#[test]
fn dry_run_status_prints_d4_packets_without_usb() {
    let (code, stdout, stderr) = run(&["--model", "l3110", "status", "--dry-run"]);
    assert_eq!(
        code,
        Some(0),
        "dry-run status harus sukses; stderr={stderr}"
    );
    assert!(
        stdout.contains("(dry-run — tidak ada data terkirim)"),
        "harus mencantumkan banner dry-run:\n{stdout}"
    );
    assert!(
        stdout.contains("Paket negosiasi D4"),
        "harus mencetak paket negosiasi D4:\n{stdout}"
    );
    assert!(
        stdout.contains("Paket sesi D4"),
        "harus mencetak paket sesi D4:\n{stdout}"
    );
    assert!(
        stdout.contains("Frame data EPSON-CTRL"),
        "harus mencetak frame data EPSON-CTRL (query 'st' + baca EEPROM):\n{stdout}"
    );
}

#[test]
fn dry_run_reset_uses_reset_frame() {
    let (code, stdout, stderr) = run(&["--model", "l3110", "reset", "--dry-run"]);
    assert_eq!(code, Some(0), "dry-run reset harus sukses; stderr={stderr}");
    assert!(
        stdout.to_lowercase().contains("operasi   : reset"),
        "harus menyebut operasi reset:\n{stdout}"
    );
    assert!(
        stdout.contains("Frame data EPSON-CTRL"),
        "harus mencetak frame data EPSON-CTRL untuk reset:\n{stdout}"
    );
    assert!(
        stdout.contains("paket tulis EEPROM"),
        "harus menyebut paket tulis EEPROM:\n{stdout}"
    );
    assert!(
        stdout.contains("baca-balik"),
        "harus menyebut verifikasi baca-balik:\n{stdout}"
    );
}

#[test]
fn dry_run_clean_succeeds() {
    let (code, stdout, stderr) = run(&["--model", "l3110", "clean", "--dry-run"]);
    assert_eq!(code, Some(0), "dry-run clean harus sukses; stderr={stderr}");
    assert!(
        stdout.contains("Urutan per pesan"),
        "harus mencetak urutan sesi D4:\n{stdout}"
    );
    assert!(
        stdout.contains("cleaning factory"),
        "harus menyebut paket cleaning factory:\n{stdout}"
    );
}

#[test]
fn dry_run_l1210_profile_succeeds() {
    let (code, stdout, stderr) = run(&["--model", "l1210", "status", "--dry-run"]);
    assert_eq!(code, Some(0), "dry-run l1210 harus sukses; stderr={stderr}");
    assert!(
        stdout.contains("Profil"),
        "harus mencetak profil model:\n{stdout}"
    );
}

// ── Galat profile / hex sebelum transport dibuka ─────────────────

#[test]
fn unknown_model_exits_nonzero_without_usb() {
    // select_profile gagal sebelum open_transport — aman tanpa printer.
    let (code, _, stderr) = run(&["--model", "does-not-exist", "status", "--dry-run"]);
    assert_ne!(code, Some(0), "model tak dikenal harus gagal");
    assert!(!stderr.is_empty(), "harus ada pesan error di stderr");
}

#[test]
fn odd_length_hex_data_is_rejected() {
    // parse_hex dipanggil sebelum open_transport pada subcommand raw.
    let (code, _, stderr) = run(&["raw", "--data", "1b4"]);
    assert_ne!(code, Some(0), "jumlah digit hex ganjil harus ditolak");
    assert!(
        stderr.contains("genap") || !stderr.is_empty(),
        "harus ada pesan error hex:\n{stderr}"
    );
}

#[test]
fn empty_hex_data_is_rejected() {
    let (code, _, stderr) = run(&["--usb", "001:008", "--model", "l3110", "raw", "--data", ""]);
    assert_ne!(code, Some(0), "data kosong harus ditolak\n{stderr}");
    assert!(
        stderr.contains("--data kosong"),
        "pesan galat kosong tidak muncul:\n{stderr}"
    );
}

// ── Mode --session raw --dry-run (tanpa hardware) ────────────────
#[test]
fn session_raw_dry_run_shows_st2_stream() {
    let (code, stdout, stderr) = run(&[
        "--session",
        "raw",
        "--model",
        "l3110",
        "status",
        "--dry-run",
        "-v",
    ]);
    assert_eq!(code, Some(0), "dry-run sesi raw harus sukses\n{stderr}");
    assert!(
        stdout.contains("Urutan: EJL enter"),
        "urutan sesi raw tidak dicetak:\n{stdout}"
    );
    assert!(
        stdout.contains("@BDC ST2"),
        "harus menyebut stream @BDC ST2:\n{stdout}"
    );
    assert!(
        stdout.contains("tidak ada data terkirim"),
        "penanda dry-run tidak dicetak:\n{stdout}"
    );
    assert!(
        !stdout.contains("Frame data EPSON-CTRL"),
        "sesi raw tidak boleh menampilkan frame D4:\n{stdout}"
    );
}

#[test]
fn session_raw_dry_run_reset_warns_unsupported() {
    let (code, stdout, stderr) = run(&[
        "--session",
        "raw",
        "--model",
        "l3110",
        "reset",
        "--dry-run",
    ]);
    assert_eq!(code, Some(0), "dry-run sesi raw reset harus sukses\n{stderr}");
    assert!(
        stdout.contains("hanya didukung sesi D4"),
        "harus memperingatkan reset butuh sesi D4:\n{stdout}"
    );
}

#[test]
fn reset_without_yes_is_prompted_and_cancelled_on_eof() {
    // Tanpa --yes dan stdin tertutup (EOF) → konfirmasi dibatalkan, exit ≠ 0,
    // dan transport TIDAK dibuka (prompt sebelum open_transport).
    let (code, _, stderr) = run(&["--model", "l3110", "reset"]);
    assert_ne!(code, Some(0), "reset tanpa konfirmasi harus dibatalkan");
    assert!(
        stderr.contains("PERINGATAN") && stderr.contains("dibatalkan"),
        "harus ada pesan PERINGATAN + pembatalan:\n{stderr}"
    );
}

#[test]
fn invalid_usb_format_is_rejected() {
    let (code, _, stderr) = run(&["--usb", "badformat", "status", "--dry-run"]);
    assert_ne!(code, Some(0), "format --usb rusak harus ditolak\n{stderr}");
    assert!(
        stderr.contains("format --usb harus bus:address"),
        "pesan galat format tidak muncul:\n{stderr}"
    );
}
