use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use rusb::{Context, Device, DeviceHandle, UsbContext};

use super::Transport;

const EPSON_VID: u16 = crate::d4::EPSON_VID;

#[derive(Debug, Clone)]
pub struct UsbPrinterInfo {
    pub bus: u8,
    pub address: u8,
    pub vid: u16,
    pub pid: u16,
    pub product: String,
    pub manufacturer: String,
    #[allow(dead_code)]
    pub serial: String,
    pub iface: u8,
    pub ep_out: u8,
    pub ep_in: u8,
}

impl std::fmt::Display for UsbPrinterInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "usb {:03}:{:03} VID {:04x} PID {:04x} \"{} {}\" (iface {} ep {:02x}/{:02x})",
            self.bus,
            self.address,
            self.vid,
            self.pid,
            self.manufacturer,
            self.product,
            self.iface,
            self.ep_out,
            self.ep_in
        )
    }
}

fn read_string(handle: &DeviceHandle<Context>, idx: Option<u8>) -> String {
    match idx {
        Some(0) | None => String::new(),
        Some(i) => handle.read_string_descriptor_ascii(i).unwrap_or_default(),
    }
}

/// Find the printer-class interface (USB class 0x07) and its bulk endpoints.
fn printer_interface(dev: &Device<Context>) -> Option<(u8, u8, u8)> {
    let cfg = dev
        .active_config_descriptor()
        .or_else(|_| dev.config_descriptor(0))
        .ok()?;
    for iface in cfg.interfaces() {
        for setting in iface.descriptors() {
            if setting.class_code() == 0x07 {
                let mut ep_out = None;
                let mut ep_in = None;
                for ep in setting.endpoint_descriptors() {
                    match (ep.direction(), ep.transfer_type()) {
                        (rusb::Direction::Out, rusb::TransferType::Bulk) => {
                            ep_out = Some(ep.address())
                        }
                        (rusb::Direction::In, rusb::TransferType::Bulk) => {
                            ep_in = Some(ep.address())
                        }
                        _ => {}
                    }
                }
                if let (Some(o), Some(i)) = (ep_out, ep_in) {
                    return Some((setting.interface_number(), o, i));
                }
            }
        }
    }
    None
}

/// Enumerate every Epson USB device exposing a printer interface.
pub fn discover() -> Result<Vec<UsbPrinterInfo>> {
    let ctx = Context::new().context("gagal inisialisasi libusb")?;
    let mut out = Vec::new();
    for dev in ctx
        .devices()
        .context("gagal enumerasi perangkat USB")?
        .iter()
    {
        let desc = match dev.device_descriptor() {
            Ok(d) => d,
            Err(_) => continue,
        };
        if desc.vendor_id() != EPSON_VID {
            continue;
        }
        let Some((iface, ep_out, ep_in)) = printer_interface(&dev) else {
            continue;
        };
        let (product, manufacturer, serial) = match dev.open() {
            Ok(h) => (
                read_string(&h, desc.product_string_index()),
                read_string(&h, desc.manufacturer_string_index()),
                read_string(&h, desc.serial_number_string_index()),
            ),
            Err(_) => (String::new(), String::new(), String::new()),
        };
        out.push(UsbPrinterInfo {
            bus: dev.bus_number(),
            address: dev.address(),
            vid: desc.vendor_id(),
            pid: desc.product_id(),
            product,
            manufacturer,
            serial,
            iface,
            ep_out,
            ep_in,
        });
    }
    Ok(out)
}

pub struct LibUsbTransport {
    handle: DeviceHandle<Context>,
    ep_out: u8,
    ep_in: u8,
    desc: String,
}

pub fn open(bus: u8, address: u8) -> Result<LibUsbTransport> {
    let ctx = Context::new().context("gagal inisialisasi libusb")?;
    let dev = find_device(&ctx, bus, address)?;
    let (iface, ep_out, ep_in) = printer_interface(&dev)
        .context("perangkat tidak memiliki interface printer (class 0x07)")?;
    let desc = dev.device_descriptor().context("baca descriptor")?;

    let handle = dev.open().context(
        "gagal membuka perangkat USB — coba jalankan dengan sudo, atau tambahkan udev rule untuk vendor 04b8",
    )?;
    // Detach usblp if the kernel grabbed the interface.
    let _ = handle.set_auto_detach_kernel_driver(true);
    if let Err(e) = handle.claim_interface(iface) {
        bail!(
            "gagal claim interface {}: {:?} — biasanya kernel driver (usblp) masih memegang interface; coba `rmmod usblp` atau jalankan sebagai root",
            iface,
            e
        );
    }
    let info = UsbPrinterInfo {
        bus,
        address,
        vid: desc.vendor_id(),
        pid: desc.product_id(),
        product: read_string(&handle, desc.product_string_index()),
        manufacturer: read_string(&handle, desc.manufacturer_string_index()),
        serial: read_string(&handle, desc.serial_number_string_index()),
        iface,
        ep_out,
        ep_in,
    };
    Ok(LibUsbTransport {
        handle,
        ep_out,
        ep_in,
        desc: format!("{info}"),
    })
}

fn find_device(ctx: &Context, bus: u8, address: u8) -> Result<Device<Context>> {
    for dev in ctx
        .devices()
        .context("gagal enumerasi perangkat USB")?
        .iter()
    {
        if dev.bus_number() == bus && dev.address() == address {
            return Ok(dev);
        }
    }
    bail!("perangkat {bus:03}:{address:03} tidak ditemukan")
}

impl Transport for LibUsbTransport {
    fn name(&self) -> String {
        self.desc.clone()
    }

    fn write_timeout(&mut self, data: &[u8], timeout_ms: u64) -> Result<usize> {
        let n = self
            .handle
            .write_bulk(self.ep_out, data, Duration::from_millis(timeout_ms))
            .context("gagal menulis ke endpoint bulk OUT")?;
        Ok(n)
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: u64) -> Result<usize> {
        match self
            .handle
            .read_bulk(self.ep_in, buf, Duration::from_millis(timeout_ms))
        {
            Ok(n) => Ok(n),
            Err(rusb::Error::Timeout) => Ok(0),
            Err(e) => Err(anyhow::anyhow!("gagal membaca endpoint bulk IN: {e:?}")),
        }
    }
}
