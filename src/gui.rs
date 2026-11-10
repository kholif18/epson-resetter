//! GUI `epson-resetter-gui` — padanan antarmuka AdjProg untuk Linux,
//! dibangun dengan egui/eframe. Dibangun dengan: `cargo build --release --features gui`

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};

use eframe::egui;

use epson_resetter::printer::{self, Op, SessionKind};
use epson_resetter::profiles;
use epson_resetter::transport::{self, TransportKind};

enum GuiMsg {
    Log(String),
    Ok(String),
    Fail(String),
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
    status_line: String,
}

impl App {
    fn new() -> Self {
        let (tx, rx) = channel();
        App {
            tx,
            rx,
            busy: false,
            log_text: "Epson L-series Resetter (Linux, clean-room Rust).\nPilih model atau biarkan auto, lalu Deteksi Printer.\n".into(),
            model_idx: 0,
            transport: TransportKind::LibUsb,
            device: String::new(),
            usb: String::new(),
            session: SessionKind::D4,
            verbose: true,
            dry_run: false,
            confirm_reset: false,
            status_line: String::new(),
        }
    }

    fn log(&mut self, s: String) {
        self.log_text.push_str(&s);
        self.log_text.push('\n');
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

        self.spawn(move |tx| {
            let _ = tx.send(GuiMsg::Log(format!("=== {op} ===")));
            let run = || -> anyhow::Result<()> {
                let profile = profiles::select_profile(model.as_deref())?;
                let _ = tx.send(GuiMsg::Log(format!("Profil    : {}", profile.display)));
                if dry_run {
                    print_dry_run(
                        &mut |s| {
                            let _ = tx.send(GuiMsg::Log(s));
                        },
                        profile,
                        op,
                    );
                    return Ok(());
                }
                let mut t = transport::open_transport(tkind, device.as_ref(), usb)?;
                let _ = tx.send(GuiMsg::Log(format!("Transport : {}", t.name())));
                let mut logger = |s: String| {
                    let _ = tx.send(GuiMsg::Log(s));
                };
                match session {
                    SessionKind::D4 => {
                        printer::run_d4_session(t.as_mut(), profile, op, verbose, &mut logger)?
                    }
                    SessionKind::Raw => {
                        printer::run_raw_session(t.as_mut(), profile, op, verbose, &mut logger)?
                    }
                }
                Ok(())
            };
            match run() {
                Ok(()) => {
                    let _ = tx.send(GuiMsg::Ok(format!("{op} selesai tanpa error.")));
                }
                Err(e) => {
                    let _ = tx.send(GuiMsg::Fail(format!("error: {e:#}")));
                }
            }
        });
    }

    fn detect(&mut self) {
        self.spawn(|tx| {
            let mut logger = |s: String| {
                let _ = tx.send(GuiMsg::Log(s));
            };
            let _ = printer::list(&mut logger);
        });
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

fn print_dry_run(log: &mut dyn FnMut(String), profile: &profiles::ModelProfile, op: Op) {
    let frame = match op {
        Op::Status => profile.status_cmd.frame(),
        Op::Reset => profile.reset_cmd.frame(),
        Op::Clean => profile.clean_cmd.frame(),
    };
    log(format!(
        "Transport : (dry-run — tidak ada data terkirim)\nPaket negosiasi D4 ({} byte):\n{}",
        epson_resetter::d4::NEGOTIATION_PACKET.len(),
        epson_resetter::d4::hexdump(&epson_resetter::d4::NEGOTIATION_PACKET)
    ));
    log(format!(
        "Paket sesi D4:\n{}Paket tutup channel ctrl:\n{}",
        epson_resetter::d4::hexdump(&epson_resetter::d4::SESSION_CTRL_PACKET),
        epson_resetter::d4::hexdump(&epson_resetter::d4::close_channel_packet(
            epson_resetter::d4::CHANNEL_CTRL
        ))
    ));
    log(format!(
        "Frame ESC/P-R:\n{}",
        epson_resetter::d4::hexdump(&frame)
    ));
    log("Urutan: ESC @ → ESC ( R \"REMOTE1\" → frame di atas → ESC @".into());
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Drain pesan dari thread kerja.
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                GuiMsg::Log(s) => self.log(s),
                GuiMsg::Ok(s) => {
                    self.status_line = format!("✓ {s}");
                }
                GuiMsg::Fail(s) => {
                    self.status_line = format!("✗ {s}");
                }
                GuiMsg::Done => self.busy = false,
            }
        }

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.heading("Epson Resetter — L3110 / keluarga L1210");
            ui.add_space(2.0);
        });

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            if !self.status_line.is_empty() {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(&self.status_line).color(
                    if self.status_line.starts_with('✗') {
                        egui::Color32::from_rgb(0xff, 0x6b, 0x6b)
                    } else {
                        egui::Color32::from_rgb(0x8e, 0xd1, 0x8e)
                    },
                ));
            }
            ui.add_space(4.0);
        });

        egui::SidePanel::left("controls").show(ctx, |ui| {
            ui.add_space(6.0);
            egui::Grid::new("opts").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                ui.label("Model:");
                egui::ComboBox::from_id_salt("model")
                    .selected_text(if self.model_idx == 0 {
                        "auto (dari printer)".to_string()
                    } else {
                        profiles::profiles()[self.model_idx - 1].display.to_string()
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.model_idx, 0, "auto (dari printer)");
                        for (i, p) in profiles::profiles().iter().enumerate() {
                            ui.selectable_value(&mut self.model_idx, i + 1, p.id.to_string());
                        }
                    });
                ui.end_row();

                ui.label("Transport:");
                egui::ComboBox::from_id_salt("transport")
                    .selected_text(match self.transport {
                        TransportKind::LibUsb => "libusb (bulk langsung)".to_string(),
                        TransportKind::UsbLp => "/dev/usb/lpN (usblp)".to_string(),
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.transport, TransportKind::LibUsb, "libusb (bulk langsung)");
                        ui.selectable_value(&mut self.transport, TransportKind::UsbLp, "/dev/usb/lpN (usblp)");
                    });
                ui.end_row();

                if self.transport == TransportKind::UsbLp {
                    ui.label("Device:");
                    ui.add(egui::TextEdit::singleline(&mut self.device).hint_text("/dev/usb/lp0"));
                    ui.end_row();
                } else {
                    ui.label("USB bus:addr:");
                    ui.add(egui::TextEdit::singleline(&mut self.usb).hint_text("001:007 (kosong = pertama)"));
                    ui.end_row();
                }

                ui.label("Sesi:");
                egui::ComboBox::from_id_salt("session")
                    .selected_text(match self.session {
                        SessionKind::D4 => "D4 (framing adjustment)".to_string(),
                        SessionKind::Raw => "Raw (ESC/P-R langsung)".to_string(),
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.session, SessionKind::D4, "D4 (framing adjustment)");
                        ui.selectable_value(&mut self.session, SessionKind::Raw, "Raw (ESC/P-R langsung)");
                    });
                ui.end_row();
            });

            ui.add_space(6.0);
            ui.checkbox(&mut self.verbose, "Tampilkan paket (hex)");
            ui.checkbox(&mut self.dry_run, "Dry-run (tanpa kirim)");

            ui.add_space(8.0);
            ui.separator();

            if ui
                .add_enabled(!self.busy, egui::Button::new("Deteksi Printer"))
                .clicked()
            {
                self.detect();
            }

            if ui
                .add_enabled(!self.busy, egui::Button::new("Status Counter"))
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

            if !self.confirm_reset {
                if ui
                    .add_enabled(!self.busy, egui::Button::new("Reset Waste Ink Counter…"))
                    .clicked()
                {
                    self.confirm_reset = true;
                    self.log("Peringatan: reset hanya untuk printer milik sendiri dan wadah tinta limbah yang sudah dibersihkan.".into());
                }
            } else {
                ui.label(
                    egui::RichText::new("Konfirmasi: reset waste ink counter sekarang?")
                        .color(egui::Color32::from_rgb(0xff, 0xd1, 0x66)),
                );
                ui.horizontal(|ui| {
                    if ui.add_enabled(!self.busy, egui::Button::new("YA, RESET")).clicked() {
                        self.run_op(Op::Reset);
                    }
                    if ui.add_enabled(!self.busy, egui::Button::new("Batal")).clicked() {
                        self.confirm_reset = false;
                    }
                });
            }

            ui.add_space(6.0);
            if self.busy {
                ui.spinner();
                ui.label("Bekerja… menunggu printer.");
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                ui.label("D4 transport hasil RE apdadrv.dll · payload ESC/P-R · verifikasi respons via hexdump");
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.log_text)
                            .interactive(false)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(ui.available_width())
                            .desired_rows(24),
                    );
                });
            if self.busy {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([760.0, 560.0])
            .with_title("Epson Resetter (L3110 / L1210) — Linux"),
        ..Default::default()
    };
    eframe::run_native(
        "Epson Resetter",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}
