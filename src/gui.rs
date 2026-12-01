//! GUI `epson-resetter-gui` — padanan antarmuka AdjProg untuk Linux,
//! dibangun dengan egui/eframe. Dibangun dengan: `cargo build --release --features gui`

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};

use eframe::egui;

use epson_resetter::ctrl;
use epson_resetter::printer::{self, Op, OpOutcome, RunOpts, SessionKind};
use epson_resetter::profiles;
use epson_resetter::transport::{self, TransportKind};

/// Printer yang ditemukan saat deteksi — dipakai untuk mengisi field otomatis.
#[derive(Debug, Clone)]
struct DetectedPrinter {
    /// Label untuk dropdown, mis. `usb 001:007 — Epson L3110`.
    label: String,
    transport: TransportKind,
    device: Option<PathBuf>,
    usb: Option<(u8, u8)>,
    /// Indeks model pada `profiles::profiles()` (0 = tidak dikenal).
    model_idx: usize,
}

enum GuiMsg {
    Log(String),
    Ok(String),
    Fail(String),
    Detected(Vec<DetectedPrinter>),
    Status(printer::PrinterStatus),
    /// Reset counter selesai — panel status lama tidak berlaku lagi.
    ResetDone,
    Done,
}

struct App {
    tx: Sender<GuiMsg>,
    rx: Receiver<GuiMsg>,
    busy: bool,
    log_text: String,
    model_idx: usize, // 0 = auto
    transport: TransportKind,
    device: String,
    usb: String,
    session: SessionKind,
    verbose: bool,
    dry_run: bool,
    confirm_reset: bool,
    /// Pemilihan counter untuk reset (gaya dialog AdjProg "Check & Initialization").
    main_sel: bool,
    platen_sel: bool,
    status_line: String,
    /// Hasil parse status counter terakhir (panel human-readable).
    status_info: Option<printer::PrinterStatus>,
    /// Printer terdeteksi + indeks terpilih (0 = auto/perangkat pertama).
    detected: Vec<DetectedPrinter>,
    detected_idx: usize,
    /// Dialog pop-up instruksi power cycle setelah reset berhasil (gaya Windows).
    show_power_cycle_dialog: bool,
}

impl App {
    fn new() -> Self {
        let (tx, rx) = channel();
        App {
            tx,
            rx,
            busy: false,
            log_text: "Epson Resetter (Linux, clean-room Rust) — L3110 / keluarga L1210.\n\
                Langkah cepat: (1) Deteksi Printer → (2) Cek Status Counter → (3) Reset bila perlu.\n\
                Setelah deteksi, printer & model terisi otomatis.\n"
                .into(),
            model_idx: 0,
            transport: TransportKind::LibUsb,
            device: String::new(),
            usb: String::new(),
            session: SessionKind::D4,
            verbose: true,
            dry_run: false,
            confirm_reset: false,
            main_sel: true,
            platen_sel: true,
            status_line: String::new(),
            status_info: None,
            detected: Vec::new(),
            detected_idx: 0,
            show_power_cycle_dialog: false,
        }
    }

    fn log(&mut self, s: String) {
        self.log_text.push_str(&s);
        self.log_text.push('\n');
    }

    /// Terapkan pesan dari thread kerja (dipisah dari `update` agar bisa dites).
    fn apply_msg(&mut self, msg: GuiMsg) {
        match msg {
            GuiMsg::Log(s) => self.log(s),
            GuiMsg::Ok(s) => self.status_line = format!("✓ {s}"),
            GuiMsg::Fail(s) => self.status_line = format!("✗ {s}"),
            GuiMsg::Detected(list) => {
                if list.is_empty() {
                    self.detected.clear();
                    self.detected_idx = 0;
                } else {
                    self.log(format!(
                        "{} printer ditemukan — yang pertama dipilih otomatis.",
                        list.len()
                    ));
                    self.detected = list;
                    self.apply_selection(1);
                }
            }
            GuiMsg::Status(st) => {
                self.status_line = format!("✓ {}", st.summary_line());
                self.status_info = Some(st);
            }
            GuiMsg::ResetDone => {
                self.status_info = None;
                self.status_line =
                    "✓ Counter direset — jalankan 'Cek Status Counter' untuk verifikasi.".into();
                // Tampilkan dialog power cycle (gaya Windows AdjProg).
                self.show_power_cycle_dialog = true;
                // Kembalikan state konfirmasi & seleksi ke kondisi awal.
                self.confirm_reset = false;
                self.main_sel = true;
                self.platen_sel = true;
            }
            GuiMsg::Done => self.busy = false,
        }
    }

    /// Terapkan pilihan printer terdeteksi ke field transport/device/model.
    fn apply_selection(&mut self, idx: usize) {
        self.detected_idx = idx;
        if idx == 0 {
            // Auto: field dikosongkan → memakai perangkat pertama.
            self.device.clear();
            self.usb.clear();
            return;
        }
        let Some(d) = self.detected.get(idx - 1).cloned() else {
            return;
        };
        self.transport = d.transport;
        self.device = d
            .device
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.usb = d
            .usb
            .map(|(b, a)| format!("{b:03}:{a:03}"))
            .unwrap_or_default();
        if d.model_idx > 0 {
            self.model_idx = d.model_idx;
        }
        self.log(format!(
            "Terpilih: {} → model {}",
            d.label,
            model_label(self.model_idx)
        ));
    }

    fn spawn<F>(&mut self, f: F)
    where
        F: FnOnce(Sender<GuiMsg>) + Send + 'static,
    {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status_line.clear();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            f(tx.clone());
            let _ = tx.send(GuiMsg::Done);
        });
    }

    fn run_op(&mut self, op: Op) {
        let model =
            (self.model_idx > 0).then(|| profiles::profiles()[self.model_idx - 1].id.to_string());
        let tkind = self.transport;
        let device = (!self.device.trim().is_empty()).then(|| PathBuf::from(self.device.trim()));
        let usb = if self.usb.trim().is_empty() {
            None
        } else {
            match parse_usb(self.usb.trim()) {
                Ok(x) => Some(x),
                Err(e) => {
                    self.status_line = e;
                    return;
                }
            }
        };
        let session = self.session;
        let verbose = self.verbose;
        let dry_run = self.dry_run;
        let opts = RunOpts {
            reset_main: self.main_sel,
            reset_platen: self.platen_sel,
        };

        self.spawn(move |tx| {
            let _ = tx.send(GuiMsg::Log(format!("=== {op} ===")));
            let run = || -> anyhow::Result<OpOutcome> {
                let profile = profiles::select_profile(model.as_deref())?;
                let _ = tx.send(GuiMsg::Log(format!("Profil    : {}", profile.display)));
                if dry_run {
                    for line in printer::dry_run_lines(profile, op, opts, session) {
                        let _ = tx.send(GuiMsg::Log(line));
                    }
                    return Ok(OpOutcome::Done {
                        summary: format!("{op} selesai (dry-run)."),
                        raw: Vec::new(),
                    });
                }
                let mut t = transport::open_transport(tkind, device.as_ref(), usb)?;
                let _ = tx.send(GuiMsg::Log(format!("Transport : {}", t.name())));
                let mut logger = |s: String| {
                    let _ = tx.send(GuiMsg::Log(s));
                };
                match session {
                    SessionKind::D4 => {
                        printer::run_d4_session(t.as_mut(), profile, op, opts, verbose, &mut logger)
                    }
                    SessionKind::Raw => {
                        printer::run_raw_session(t.as_mut(), profile, op, opts, verbose, &mut logger)
                    }
                }
            };
            match run() {
                Ok(OpOutcome::Status(st)) => {
                    let _ = tx.send(GuiMsg::Status(st));
                }
                Ok(OpOutcome::Done { summary, .. }) => {
                    if op == Op::Reset && !dry_run {
                        let _ = tx.send(GuiMsg::Log(summary));
                        let _ = tx.send(GuiMsg::ResetDone);
                    } else {
                        let _ = tx.send(GuiMsg::Ok(summary));
                    }
                }
                Err(e) => {
                    let _ = tx.send(GuiMsg::Fail(format!("error: {e:#}")));
                }
            }
        });
    }

    /// Deteksi printer USB + usblp, lalu kirim daftarnya untuk diisi otomatis.
    fn detect(&mut self) {
        self.spawn(|tx| {
            let log = |s: String| {
                let _ = tx.send(GuiMsg::Log(s));
            };
            let usb = transport::libusb_transport::discover().unwrap_or_default();
            let lp = transport::scan_usblp_nodes();
            let mut found: Vec<DetectedPrinter> = Vec::new();
            if usb.is_empty() && lp.is_empty() {
                log("Tidak ada printer Epson (VID 04b8) terdeteksi.".into());
                log("Periksa kabel USB, lalu `lsusb` untuk verifikasi.".into());
                log(
                    "Tips: bangunkan printer (tekan tombol / buka tutup scanner) bila sedang sleep."
                        .into(),
                );
            } else {
                if !usb.is_empty() {
                    log("Perangkat USB Epson (interface printer):".into());
                    for d in &usb {
                        let model_idx = model_idx_for(&d.product);
                        log(format!(
                            "  usb {:03}:{:03}  —  {}",
                            d.bus,
                            d.address,
                            device_name(&d.product, model_idx)
                        ));
                        found.push(DetectedPrinter {
                            label: format!(
                                "usb {:03}:{:03} — {}",
                                d.bus,
                                d.address,
                                device_name(&d.product, model_idx)
                            ),
                            transport: TransportKind::LibUsb,
                            device: None,
                            usb: Some((d.bus, d.address)),
                            model_idx,
                        });
                    }
                }
                if !lp.is_empty() {
                    log("Node usblp (/dev/usb/lpN):".into());
                    for d in &lp {
                        let model_idx = model_idx_for(&d.product);
                        log(format!(
                            "  {}  —  {}",
                            d.node.display(),
                            device_name(&d.product, model_idx)
                        ));
                        found.push(DetectedPrinter {
                            label: format!(
                                "{} — {}",
                                d.node.display(),
                                device_name(&d.product, model_idx)
                            ),
                            transport: TransportKind::UsbLp,
                            device: Some(d.node.clone()),
                            usb: None,
                            model_idx,
                        });
                    }
                }
            }
            let _ = tx.send(GuiMsg::Detected(found));
        });
    }

    /// Kartu "Waste Ink Pad Counter" — meniru dialog *Check & Initialization*
    /// Adjustment Program: checkbox seleksi, kotak nilai, `point`, `Max : …`,
    /// persentase berwarna, lalu baris konfirmasi **Cek** & **Reset**.
    fn render_status_card(&mut self, ui: &mut egui::Ui) {
        let main_v = self.status_info.as_ref().and_then(|s| s.main_pad);
        let platen_v = self.status_info.as_ref().and_then(|s| s.platen_pad);
        let main_pct = self.status_info.as_ref().and_then(|s| s.main_pct());
        let platen_pct = self.status_info.as_ref().and_then(|s| s.platen_pct());
        // Max counter: dari hasil baca terakhir bila ada, else dari profil terpilih.
        let (main_max, platen_max) = self.pad_maxes();
        let busy = self.busy;
        let mut do_check = false;
        let mut do_reset = false;
        let mut do_confirm = false;
        let mut do_cancel = false;

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Waste Ink Pad Counter");
                ui.label(
                    egui::RichText::new("hasil pembacaan terakhir — gaya Adjustment Program")
                        .italics()
                        .weak(),
                );
            });
            ui.add_space(4.0);
            ui.separator();
            ui.add_space(2.0);
            ui.label(egui::RichText::new("Cek & Inisialisasi").strong());
            ui.add_space(4.0);

            egui::Grid::new("pad_grid")
                .num_columns(4)
                .spacing([10.0, 6.0])
                .show(ui, |ui| {
                    pad_value_row(
                        ui,
                        &mut self.main_sel,
                        "Main pad counter",
                        main_v,
                        main_max,
                    );
                    pad_pct_row(ui, main_v, main_pct);
                    pad_value_row(
                        ui,
                        &mut self.platen_sel,
                        "Platen pad counter",
                        platen_v,
                        platen_max,
                    );
                    pad_pct_row(ui, platen_v, platen_pct);
                });

            self.show_pad_extra(ui);

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            // Baris 1: konfirmasi pembacaan + tombol Cek (padanan "Check").
            ui.horizontal(|ui| {
                ui.label("Nilai counter saat ini sudah dikonfirmasi. →");
                if ui
                    .add_enabled(!busy, egui::Button::new("Cek"))
                    .on_hover_text("Baca ulang waste ink pad counter")
                    .clicked()
                {
                    do_check = true;
                }
            });

            // Baris 2: peringatan reset biru + tombol Reset (padanan "Initialization").
            if !self.confirm_reset {
                let any_sel = self.main_sel || self.platen_sel;
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Reset akan mengosongkan counter terpilih di atas. →")
                            .color(egui::Color32::from_rgb(0x7a, 0xb8, 0xff)),
                    );
                    if ui
                        .add_enabled(!busy && any_sel, egui::Button::new("Reset…"))
                        .on_hover_text(
                            "Tulis ulang counter EEPROM factory — hanya setelah wadah \
                             tinta limbah dibersihkan",
                        )
                        .clicked()
                    {
                        do_reset = true;
                    }
                });
                if !any_sel {
                    ui.label(
                        egui::RichText::new("Pilih minimal satu counter untuk direset.").weak(),
                    );
                }
            } else {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(
                            "⚠ Reset akan mengosongkan counter terpilih. Lanjutkan?",
                        )
                        .color(egui::Color32::from_rgb(0xff, 0xd1, 0x66)),
                    );
                    if ui
                        .add_enabled(!busy, egui::Button::new("YA, RESET"))
                        .clicked()
                    {
                        do_confirm = true;
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Batal")).clicked() {
                        do_cancel = true;
                    }
                });
                ui.label(
                    egui::RichText::new(
                        "Hanya untuk printer milik sendiri — bersihkan wadah tinta limbah dulu.",
                    )
                    .weak(),
                );
            }
        });

        // Aksi ditunda agar pinjaman &mut self tidak bentrok dengan render.
        if do_check {
            self.run_op(Op::Status);
        } else if do_reset {
            self.confirm_reset = true;
            self.log(
                "Peringatan: reset hanya untuk printer milik sendiri dan wadah tinta limbah \
                 yang sudah dibersihkan."
                    .into(),
            );
            self.status_line = "Konfirmasi: tekan «Reset…» lalu «YA, RESET» pada kartu.".into();
        } else if do_confirm {
            self.confirm_reset = false;
            self.run_op(Op::Reset);
        } else if do_cancel {
            self.confirm_reset = false;
        }
    }

    /// Max counter (main, platen): dari status terakhir bila sudah terbaca,
    /// kalau belum — dari profil model terpilih (auto = profil pertama).
    fn pad_maxes(&self) -> (u16, u16) {
        if let Some(st) = &self.status_info {
            if st.main_max > 0 || st.platen_max > 0 {
                return (st.main_max, st.platen_max);
            }
        }
        let p = if self.model_idx > 0 {
            &profiles::profiles()[self.model_idx - 1]
        } else {
            &profiles::profiles()[0]
        };
        (
            p.counters.first().map(|c| c.max).unwrap_or(0),
            p.counters.get(1).map(|c| c.max).unwrap_or(0),
        )
    }

    /// Info tambahan di bawah grid: keadaan/error/serial dari `@BDC ST2`.
    fn show_pad_extra(&self, ui: &mut egui::Ui) {
        if let Some(st) = &self.status_info {
            if let Some(state) = st.state {
                ui.label(
                    egui::RichText::new(format!("Status: {}", ctrl::state_name(state))).weak(),
                );
            }
            if let Some(err) = st.error.filter(|&e| e != 0) {
                ui.label(
                    egui::RichText::new(format!("Error: {}", ctrl::error_name(err)))
                        .color(egui::Color32::from_rgb(0xff, 0x6b, 0x6b)),
                );
            }
            if let Some(serial) = &st.serial {
                ui.label(egui::RichText::new(format!("Serial: {serial}")).weak());
            }
            if let Some(id) = &st.device_id {
                ui.label(egui::RichText::new(format!("Device ID: {id}")).weak());
            }
        }
    }
}

fn parse_usb(spec: &str) -> Result<(u8, u8), String> {
    let (b, a) = spec
        .split_once(':')
        .ok_or("format harus bus:address, mis. 001:007")?;
    let bus: u8 = b.parse().map_err(|_| "bus tidak valid".to_string())?;
    let addr: u8 = a.parse().map_err(|_| "address tidak valid".to_string())?;
    Ok((bus, addr))
}

/// Indeks model dari string produk USB (0 = tidak dikenal).
fn model_idx_for(product: &str) -> usize {
    profiles::match_profile(product, None)
        .and_then(|mp| profiles::profiles().iter().position(|p| p.id == mp.id))
        .map(|i| i + 1)
        .unwrap_or(0)
}

/// Label model pendek untuk dropdown (mis. `L3110`, `L1210`).
fn model_label(idx: usize) -> String {
    if idx == 0 {
        "auto (dari printer)".into()
    } else {
        profiles::profiles()[idx - 1].id.to_uppercase()
    }
}

/// Nama perangkat untuk daftar deteksi: string produk bila ada, else nama model.
fn device_name(product: &str, model_idx: usize) -> String {
    let prod = product.trim();
    if !prod.is_empty() {
        prod.to_string()
    } else if model_idx > 0 {
        model_label(model_idx)
    } else {
        "(model tidak dikenali)".into()
    }
}

/// Teks nilai counter untuk kolom value (atau placeholder bila belum terbaca).
fn value_text(v: Option<u16>) -> String {
    v.map(|x| x.to_string()).unwrap_or_else(|| "—".into())
}

/// Warna (teks, latar) banner status — dipakai kotak pesan ala AdjProg.
fn banner_colors(status: &str) -> (egui::Color32, egui::Color32) {
    if status.starts_with('✗') {
        (
            egui::Color32::from_rgb(0xff, 0x6b, 0x6b),
            egui::Color32::from_rgb(0x40, 0x18, 0x18),
        )
    } else if status.starts_with('✓') {
        (
            egui::Color32::from_rgb(0x8e, 0xd1, 0x8e),
            egui::Color32::from_rgb(0x18, 0x38, 0x1c),
        )
    } else {
        (
            egui::Color32::from_rgb(0xff, 0xd1, 0x66),
            egui::Color32::from_rgb(0x3a, 0x30, 0x14),
        )
    }
}

/// Baris nilai: checkbox · nama · kotak nilai · "point" · "Max : N point".
fn pad_value_row(ui: &mut egui::Ui, sel: &mut bool, name: &str, val: Option<u16>, max: u16) {
    ui.checkbox(sel, "");
    ui.label(egui::RichText::new(name).strong());
    let txt = value_text(val);
    egui::Frame::group(ui.style())
        .inner_margin(egui::Margin::symmetric(8.0, 2.0))
        .show(ui, |ui| {
            ui.set_min_width(64.0);
            ui.label(egui::RichText::new(&txt).monospace().strong());
        });
    ui.horizontal(|ui| {
        ui.label("point");
        ui.label(egui::RichText::new(format!("Max : {max} point")).weak());
    });
    ui.end_row();
}

/// Baris persentase (di bawah nilai): progress bar · "N %" · chip level.
fn pad_pct_row(ui: &mut egui::Ui, val: Option<u16>, pct: Option<f32>) {
    ui.label("");
    ui.label("");
    if val.is_some() && pct.is_some() {
        let p = pct.unwrap_or(0.0);
        let level = printer::Level::from_pct(p);
        let (r, g, b) = level.color();
        ui.horizontal(|ui| {
            ui.add(
                egui::ProgressBar::new((p / 100.0).clamp(0.0, 1.0))
                    .fill(egui::Color32::from_rgb(r, g, b))
                    .desired_width(150.0)
                    .text(format!("{p:.0} %")),
            );
        });
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(level.label())
                    .color(egui::Color32::from_rgb(r, g, b))
                    .strong(),
            );
        });
    } else {
        ui.label(egui::RichText::new("—").weak());
        ui.label("");
    }
    ui.end_row();
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Drain pesan dari thread kerja.
        while let Ok(msg) = self.rx.try_recv() {
            self.apply_msg(msg);
        }

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("Epson Resetter — Waste Ink Pad Counter");
                ui.label(
                    egui::RichText::new("L3110 / keluarga L1210 · clean-room Rust")
                        .weak()
                        .italics(),
                );
            });
            ui.add_space(2.0);
        });

        // Baris bawah: status kerja + kredit (pesan utama pindah ke banner di tengah).
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if self.busy {
                    ui.spinner();
                    ui.label("Bekerja… menunggu printer.");
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new("D4 transport hasil RE apdadrv.dll · payload ESC/P-R")
                            .weak(),
                    );
                });
            });
            ui.add_space(4.0);
        });

        egui::SidePanel::left("controls")
            .resizable(true)
            .default_width(250.0)
            .show(ctx, |ui| {
                ui.add_space(6.0);
                ui.label(egui::RichText::new("Langkah Kerja").strong());
                ui.label(
                    egui::RichText::new("1 Deteksi → 2 Cek Status → 3 Reset (kartu di kanan)")
                        .weak(),
                );
                ui.add_space(6.0);

                if ui
                    .add_enabled(!self.busy, egui::Button::new("1. Deteksi Printer"))
                    .on_hover_text("Scan USB + /dev/usb/lpN, lalu isi model & device otomatis")
                    .clicked()
                {
                    self.detect();
                }

                if ui
                    .add_enabled(!self.busy, egui::Button::new("2. Cek Status Counter"))
                    .on_hover_text("Baca waste ink pad counter (query 'st' + EEPROM factory)")
                    .clicked()
                {
                    self.run_op(Op::Status);
                }

                if ui
                    .add_enabled(!self.busy, egui::Button::new("Head Cleaning"))
                    .clicked()
                {
                    self.confirm_reset = false;
                    self.run_op(Op::Clean);
                }

                if ui
                    .add_enabled(!self.busy, egui::Button::new("Nozzle Check"))
                    .on_hover_text("Cetak pola nozzle check (remote mode NC)")
                    .clicked()
                {
                    self.run_op(Op::NozzleCheck);
                }

                if ui
                    .add_enabled(!self.busy, egui::Button::new("Head Alignment (Auto)"))
                    .on_hover_text("Perataan kepala cetak otomatis (ESC ( c auto)")
                    .clicked()
                {
                    self.run_op(Op::HeadAlignAuto);
                }

                if ui
                    .add_enabled(!self.busy, egui::Button::new("Head Alignment (Manual)"))
                    .on_hover_text(
                        "Perataan kepala cetak manual - cetak pola & pilih (ESC ( c manual)",
                    )
                    .clicked()
                {
                    self.run_op(Op::HeadAlignManual);
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                if ui
                    .add_enabled(!self.busy, egui::Button::new("3. Reset Waste Ink Counter…"))
                    .on_hover_text(
                        "Tulis counter EEPROM factory — konfirmasi tampil pada kartu di sebelah \
                         kanan",
                    )
                    .clicked()
                {
                    self.confirm_reset = true;
                    self.status_line =
                        "Konfirmasi: tekan «Reset…» lalu «YA, RESET» pada kartu.".into();
                    self.log(
                        "Peringatan: reset hanya untuk printer milik sendiri dan wadah \
                         tinta limbah yang sudah dibersihkan."
                            .into(),
                    );
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                // Pengaturan teknis dilipat agar fokus user pada alur utama.
                egui::CollapsingHeader::new("Pengaturan")
                    .default_open(true)
                    .show(ui, |ui| {
                        egui::Grid::new("opts")
                            .num_columns(2)
                            .spacing([8.0, 6.0])
                            .show(ui, |ui| {
                                ui.label("Printer:");
                                let mut sel = self.detected_idx;
                                let selected = if sel == 0 {
                                    "Auto (perangkat pertama)".to_string()
                                } else {
                                    self.detected
                                        .get(sel - 1)
                                        .map(|d| d.label.clone())
                                        .unwrap_or_else(|| "Auto".into())
                                };
                                egui::ComboBox::from_id_salt("printer")
                                    .selected_text(selected)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut sel,
                                            0,
                                            "Auto (perangkat pertama)",
                                        );
                                        for (i, d) in self.detected.iter().enumerate() {
                                            ui.selectable_value(&mut sel, i + 1, &d.label);
                                        }
                                    });
                                if sel != self.detected_idx {
                                    self.apply_selection(sel);
                                }
                                ui.end_row();

                                ui.label("Model:");
                                egui::ComboBox::from_id_salt("model")
                                    .selected_text(model_label(self.model_idx))
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.model_idx,
                                            0,
                                            "auto (dari printer)",
                                        );
                                        for (i, p) in profiles::profiles().iter().enumerate() {
                                            ui.selectable_value(
                                                &mut self.model_idx,
                                                i + 1,
                                                p.id.to_uppercase(),
                                            );
                                        }
                                    });
                                ui.end_row();

                                ui.label("Transport:");
                                egui::ComboBox::from_id_salt("transport")
                                    .selected_text(match self.transport {
                                        TransportKind::LibUsb => {
                                            "libusb (bulk langsung)".to_string()
                                        }
                                        TransportKind::UsbLp => "/dev/usb/lpN (usblp)".to_string(),
                                    })
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.transport,
                                            TransportKind::LibUsb,
                                            "libusb (bulk langsung)",
                                        );
                                        ui.selectable_value(
                                            &mut self.transport,
                                            TransportKind::UsbLp,
                                            "/dev/usb/lpN (usblp)",
                                        );
                                    });
                                ui.end_row();

                                if self.transport == TransportKind::UsbLp {
                                    ui.label("Device:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.device)
                                            .hint_text("/dev/usb/lp0"),
                                    );
                                    ui.end_row();
                                } else {
                                    ui.label("USB bus:addr:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.usb)
                                            .hint_text("001:007 (kosong = pertama)"),
                                    );
                                    ui.end_row();
                                }

                                ui.label("Sesi:");
                                egui::ComboBox::from_id_salt("session")
                                    .selected_text(match self.session {
                                        SessionKind::D4 => "D4 (framing adjustment)".to_string(),
                                        SessionKind::Raw => "Raw (ESC/P-R langsung)".to_string(),
                                    })
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.session,
                                            SessionKind::D4,
                                            "D4 (framing adjustment)",
                                        );
                                        ui.selectable_value(
                                            &mut self.session,
                                            SessionKind::Raw,
                                            "Raw (ESC/P-R langsung)",
                                        );
                                    });
                                ui.end_row();
                            });

                        ui.checkbox(&mut self.verbose, "Tampilkan paket (hex)");
                        ui.checkbox(&mut self.dry_run, "Dry-run (tanpa kirim)");
                    });

                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(
                        "Sumber: Adjustment Program (clean-room) · tanpa bypass proteksi",
                    )
                    .weak(),
                );
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            // Kotak pesan ala AdjProg (area ungu pada dialog Windows).
            if self.status_line.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "Mulai dari «1. Deteksi Printer» di kiri, lalu «2. Cek Status Counter».",
                    )
                    .weak(),
                );
            } else {
                let (fg, bg) = banner_colors(&self.status_line);
                egui::Frame::group(ui.style()).fill(bg).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.colored_label(fg, &self.status_line);
                });
            }
            ui.add_space(6.0);

            // Kartu status selalu tampil — gaya dialog "Check & Initialization".
            self.render_status_card(ui);

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(2.0);

            egui::CollapsingHeader::new("Log aktivitas (detail teknis)")
                .default_open(true)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut self.log_text)
                                    .interactive(false)
                                    .font(egui::TextStyle::Monospace)
                                    .desired_width(ui.available_width())
                                    .desired_rows(14),
                            );
                        });
                });

            if self.busy {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        });

        // Dialog modal Power Cycle (gaya Windows AdjProg) — tampil setelah reset berhasil.
        if self.show_power_cycle_dialog {
            egui::Window::new("Reset Selesai — Power Cycle Diperlukan")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new("✓ Waste ink pad counter berhasil direset.")
                            .size(16.0)
                            .color(egui::Color32::from_rgb(0x8e, 0xd1, 0x8e))
                            .strong(),
                    );
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new("⚠ LANGKAH WAJIB — Mirip Adjustment Program Windows:")
                            .size(14.0)
                            .color(egui::Color32::from_rgb(0xff, 0xd1, 0x66))
                            .strong(),
                    );
                    ui.add_space(6.0);
                    ui.label("1. Matikan printer lewat tombol Power (tunggu 5–10 detik hingga LED padam).");
                    ui.add_space(4.0);
                    ui.label("2. Nyalakan lagi printer lewat tombol Power.");
                    ui.add_space(4.0);
                    ui.label("3. Tunggu LED hijau stabil (printer siap).");
                    ui.add_space(4.0);
                    ui.label("4. Klik «Cek Status Counter» di kartu kanan untuk verifikasi counter = 0.");
                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new("Saya Sudah Power Cycle → Cek Status"))
                            .clicked()
                        {
                            self.show_power_cycle_dialog = false;
                            self.run_op(Op::Status);
                        }
                        if ui.add(egui::Button::new("Tutup")).clicked() {
                            self.show_power_cycle_dialog = false;
                        }
                    });
                    ui.add_space(10.0);
                });
        }
    }
}

/// Pasang DejaVu Sans sebagai fallback glyph — font bawaan egui (Ubuntu-Light)
/// tidak punya `→`/`⚠`/`✓` sehingga bisa muncul kotak (tofu) di UI.
fn install_font_fallback(ctx: &egui::Context) {
    const CANDIDATES: [&str; 2] = [
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/home/seira/.fonts/DejaVuSans.ttf",
    ];
    for path in CANDIDATES {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut fonts = egui::FontDefinitions::default();
        fonts
            .font_data
            .insert("dejavu".into(), egui::FontData::from_owned(bytes));
        for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            if let Some(list) = fonts.families.get_mut(&fam) {
                if !list.iter().any(|n| n == "dejavu") {
                    list.push("dejavu".into());
                }
            }
        }
        ctx.set_fonts(fonts);
        return;
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([880.0, 640.0])
            .with_min_inner_size([720.0, 520.0])
            .with_title("Epson Resetter (L3110 / L1210) — Linux"),
        ..Default::default()
    };
    eframe::run_native(
        "Epson Resetter",
        options,
        Box::new(|cc| {
            install_font_fallback(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use epson_resetter::printer::Op;
    use epson_resetter::profiles;

    // ── parse_usb ────────────────────────────────────────────────────────────

    #[test]
    fn parse_usb_accepts_bus_colon_address() {
        assert_eq!(parse_usb("001:007"), Ok((1u8, 7u8)));
        assert_eq!(parse_usb("1:7"), Ok((1u8, 7u8)));
        assert_eq!(parse_usb("0:0"), Ok((0u8, 0u8)));
        assert_eq!(parse_usb("12:34"), Ok((12u8, 34u8)));
        assert_eq!(parse_usb("255:255"), Ok((255u8, 255u8)));
    }

    #[test]
    fn parse_usb_rejects_missing_colon() {
        assert_eq!(
            parse_usb("001007"),
            Err("format harus bus:address, mis. 001:007".to_string())
        );
    }

    #[test]
    fn parse_usb_rejects_invalid_bus() {
        for spec in &["abc:007", "256:007", ":007"] {
            assert_eq!(
                parse_usb(spec),
                Err("bus tidak valid".to_string()),
                "spec={spec}"
            );
        }
    }

    #[test]
    fn parse_usb_rejects_invalid_address() {
        for spec in &["001:xyz", "001:256", "001:"] {
            assert_eq!(
                parse_usb(spec),
                Err("address tidak valid".to_string()),
                "spec={spec}"
            );
        }
    }

    // ── dry_run_lines (bersama dengan CLI) ──────────────────────────────────

    fn dry_run_logs(profile: &profiles::ModelProfile, op: Op) -> Vec<String> {
        printer::dry_run_lines(profile, op, RunOpts::default(), SessionKind::D4)
    }

    fn joined(logs: &[String]) -> String {
        logs.join("\n")
    }

    // ── dry_run_lines: struktur umum ────────────────────────────────────────

    #[test]
    fn dry_run_contains_common_sections_for_all_ops() {
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        for op in [Op::Status, Op::Reset, Op::Clean] {
            let text = joined(&dry_run_logs(profile, op));
            assert!(
                text.contains("Transport : (dry-run — tidak ada data terkirim)"),
                "op={op:?}"
            );
            assert!(text.contains("Paket negosiasi D4"), "op={op:?}");
            assert!(text.contains("Paket sesi D4"), "op={op:?}");
            assert!(text.contains("Paket tutup channel ctrl"), "op={op:?}");
            assert!(text.contains("Frame data EPSON-CTRL"), "op={op:?}");
            assert!(text.contains("Urutan per pesan"), "op={op:?}");
        }
    }

    #[test]
    fn dry_run_lines_count_is_stable() {
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        for op in [Op::Status, Op::Reset, Op::Clean] {
            let logs = dry_run_logs(profile, op);
            assert_eq!(
                logs.len(),
                7,
                "op={op:?} expected 7 baris, got {}",
                logs.len()
            );
        }
        // Operasi cetak: banner + frame + urutan + catatan Exit.
        let logs = dry_run_logs(profile, Op::NozzleCheck);
        assert_eq!(logs.len(), 4, "nozzle check expected 4 baris");
        assert!(joined(&logs).contains("Frame ESC/P-R"));
        assert!(joined(&logs).contains("Exit (0x08)"));
    }

    // ── dry_run_lines: frame per op ─────────────────────────────────────────

    #[test]
    fn dry_run_status_contains_status_and_read_frames() {
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        let text = joined(&dry_run_logs(profile, Op::Status));
        let st = epson_resetter::d4::hexdump(&epson_resetter::ctrl::status_query());
        assert!(
            text.contains(&st),
            "status query 'st' tidak ada di dry-run"
        );
        let first = profile.read_addresses()[0];
        let rd = epson_resetter::d4::hexdump(&epson_resetter::ctrl::eeprom_read(
            profile.rkey,
            u16::from(first),
        ));
        assert!(text.contains(&rd), "frame baca EEPROM tidak ada");
    }

    #[test]
    fn dry_run_reset_contains_write_frames() {
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        let text = joined(&dry_run_logs(profile, Op::Reset));
        assert!(text.contains("paket tulis EEPROM"));
        let (addr, val) = profile.reset_writes(true, true)[0];
        let wr = epson_resetter::d4::hexdump(&epson_resetter::ctrl::eeprom_write(
            profile.rkey,
            u16::from(addr),
            val,
            profile.wkey,
        ));
        assert!(text.contains(&wr), "frame tulis EEPROM tidak ada");
    }

    #[test]
    fn dry_run_clean_contains_clean_frame() {
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        let text = joined(&dry_run_logs(profile, Op::Clean));
        let cf = epson_resetter::d4::hexdump(&epson_resetter::ctrl::clean(
            profile.rkey,
            profile.clean_normal,
        ));
        assert!(text.contains(&cf), "frame cleaning factory tidak ada");
    }

    // ── dry_run_lines: silang profil ────────────────────────────────────────

    #[test]
    fn dry_run_cross_profile_frame_matches() {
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
                let text = joined(&dry_run_logs(profile, op));
                assert!(!text.is_empty(), "model={model_id} op={op:?} kosong");
                assert!(
                    text.contains("tidak ada data terkirim"),
                    "model={model_id} op={op:?} tanpa banner"
                );
            }
        }
    }

    // ── deteksi mudah: model/device auto-fill ────────────────────────────────

    #[test]
    fn model_idx_for_matches_profile_positions() {
        assert_eq!(model_idx_for("Epson L3110"), 1);
        assert_eq!(model_idx_for("EPSON L3210 Series"), 2);
        assert_eq!(model_idx_for("Unknown Printer XYZ"), 0);
        assert_eq!(model_idx_for(""), 0);
    }

    #[test]
    fn model_label_is_short_and_uppercase() {
        assert_eq!(model_label(0), "auto (dari printer)");
        assert_eq!(model_label(1), "L3110");
        assert_eq!(model_label(2), "L1210");
    }

    #[test]
    fn device_name_prefers_product_string() {
        assert_eq!(device_name("Epson L3110", 1), "Epson L3110");
        assert_eq!(device_name("", 1), "L3110");
        assert_eq!(device_name("  ", 0), "(model tidak dikenali)");
    }

    #[test]
    fn apply_selection_fills_transport_usb_and_model() {
        let mut app = App::new();
        app.detected = vec![DetectedPrinter {
            label: "usb 001:007 — Epson L3110".into(),
            transport: TransportKind::LibUsb,
            device: None,
            usb: Some((1, 7)),
            model_idx: 1,
        }];
        app.apply_selection(1);
        assert_eq!(app.detected_idx, 1);
        assert_eq!(app.transport, TransportKind::LibUsb);
        assert_eq!(app.usb, "001:007");
        assert!(app.device.is_empty());
        assert_eq!(app.model_idx, 1);

        // Kembali ke auto → field dikosongkan.
        app.apply_selection(0);
        assert_eq!(app.detected_idx, 0);
        assert!(app.usb.is_empty());
        assert!(app.device.is_empty());
    }

    #[test]
    fn apply_selection_usblp_fills_device_node() {
        let mut app = App::new();
        app.model_idx = 0;
        app.detected = vec![DetectedPrinter {
            label: "/dev/usb/lp1 — Epson L3110".into(),
            transport: TransportKind::UsbLp,
            device: Some(PathBuf::from("/dev/usb/lp1")),
            usb: None,
            model_idx: 1,
        }];
        app.apply_selection(1);
        assert_eq!(app.transport, TransportKind::UsbLp);
        assert_eq!(app.device, "/dev/usb/lp1");
        assert!(app.usb.is_empty());
        assert_eq!(app.model_idx, 1);
    }

    // ── pesan status: panel human-readable + status bar ─────────────────────

    /// Peta EEPROM contoh (hasil baca live L3110): main 1394/6346, platen 0.
    fn sample_eeprom() -> std::collections::BTreeMap<u8, u8> {
        let mut m = std::collections::BTreeMap::new();
        m.insert(0x2f, 0x00u8);
        m.insert(0x30, 72u8); // LE16 = 0x0548 = 1352
        m.insert(0x31, 5u8);
        m.insert(0x32, 0x00u8);
        m.insert(0x33, 0x00u8);
        m
    }

    #[test]
    fn apply_msg_status_sets_panel_and_status_line() {
        let mut app = App::new();
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        let st = printer::PrinterStatus::from_eeprom(profile, &sample_eeprom());
        assert_eq!(st.main_pad, Some(1352));
        assert_eq!(st.main_max, 6346);
        assert_eq!(st.platen_pad, Some(0));
        app.apply_msg(GuiMsg::Status(st));
        let info = app.status_info.as_ref().expect("status_info harus terisi");
        assert_eq!(info.main_pad, Some(1352));
        assert!(app.status_line.starts_with('✓'));
        assert!(app.status_line.contains("Main pad"));
        assert!(app.status_line.contains("Aman"));
    }

    #[test]
    fn apply_msg_status_full_pad_reports_penuh() {
        let mut app = App::new();
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        // 0x18FF = 6399 ≥ max 6346 → penuh.
        let mut m = sample_eeprom();
        m.insert(0x30, 0xff);
        m.insert(0x31, 0x18);
        let st = printer::PrinterStatus::from_eeprom(profile, &m);
        app.apply_msg(GuiMsg::Status(st));
        assert!(app.status_line.contains("Penuh"), "got: {}", app.status_line);
    }

    #[test]
    fn apply_msg_reset_done_clears_status_panel() {
        let mut app = App::new();
        let profile = profiles::select_profile(Some("l3110")).unwrap();
        app.status_info = Some(printer::PrinterStatus::from_eeprom(
            profile,
            &sample_eeprom(),
        ));
        app.status_line = "✓ lama".into();
        app.apply_msg(GuiMsg::ResetDone);
        assert!(app.status_info.is_none());
        assert!(app.status_line.contains("verifikasi"));
    }

    #[test]
    fn apply_msg_reset_done_resets_confirm_and_selection() {
        let mut app = App::new();
        app.confirm_reset = true;
        app.main_sel = false;
        app.platen_sel = false;
        app.apply_msg(GuiMsg::ResetDone);
        assert!(
            !app.confirm_reset,
            "konfirmasi harus tertutup setelah reset"
        );
        assert!(app.main_sel && app.platen_sel, "seleksi kembali ke awal");
    }

    // ── helper kartu status (gaya AdjProg) ──────────────────────────────────

    #[test]
    fn value_text_shows_number_or_placeholder() {
        assert_eq!(value_text(Some(1367)), "1367");
        assert_eq!(value_text(Some(0)), "0");
        assert_eq!(value_text(None), "—");
    }

    #[test]
    fn banner_colors_distinguish_success_fail_hint() {
        let (ok_fg, ok_bg) = banner_colors("✓ selesai");
        let (err_fg, err_bg) = banner_colors("✗ gagal");
        let (hint_fg, hint_bg) = banner_colors("Konfirmasi: tekan Reset…");
        assert_ne!(ok_fg, err_fg);
        assert_ne!(ok_fg, hint_fg);
        assert_ne!(ok_bg, err_bg);
        assert_ne!(ok_bg, hint_bg);
        assert_ne!(err_bg, hint_bg);
        // Latar lebih gelap dari teks (kontras).
        assert!(ok_fg != ok_bg && err_fg != err_bg && hint_fg != hint_bg);
    }

    #[test]
    fn selection_defaults_to_both_pads() {
        let app = App::new();
        assert!(
            app.main_sel && app.platen_sel,
            "default: kedua counter terpilih"
        );
    }

    #[test]
    fn apply_msg_detected_auto_selects_first_printer() {
        let mut app = App::new();
        app.apply_msg(GuiMsg::Detected(vec![
            DetectedPrinter {
                label: "usb 001:007 — Epson L3110".into(),
                transport: TransportKind::LibUsb,
                device: None,
                usb: Some((1, 7)),
                model_idx: 1,
            },
            DetectedPrinter {
                label: "/dev/usb/lp0 — Epson L1210".into(),
                transport: TransportKind::UsbLp,
                device: Some(PathBuf::from("/dev/usb/lp0")),
                usb: None,
                model_idx: 2,
            },
        ]));
        assert_eq!(app.detected.len(), 2);
        assert_eq!(app.detected_idx, 1);
        assert_eq!(app.usb, "001:007");
        assert_eq!(app.model_idx, 1);
        assert!(app.log_text.contains("2 printer ditemukan"));
        assert!(app.log_text.contains("Terpilih: usb 001:007"));
    }

    #[test]
    fn apply_msg_detected_empty_keeps_auto() {
        let mut app = App::new();
        app.apply_msg(GuiMsg::Detected(vec![]));
        assert!(app.detected.is_empty());
        assert_eq!(app.detected_idx, 0);
    }

    #[test]
    fn apply_msg_ok_and_fail_prefix_status_line() {
        let mut app = App::new();
        app.apply_msg(GuiMsg::Ok("selesai".into()));
        assert_eq!(app.status_line, "✓ selesai");
        app.apply_msg(GuiMsg::Fail("gagal".into()));
        assert_eq!(app.status_line, "✗ gagal");
        app.apply_msg(GuiMsg::Done);
        assert!(!app.busy);
    }
}
