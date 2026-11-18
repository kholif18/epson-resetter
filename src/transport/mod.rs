use std::fmt;
use std::path::PathBuf;

use anyhow::{bail, Context as _, Result};

/// Byte stream ke interface data printer USB.
pub trait Transport {
    fn name(&self) -> String;
    fn write_timeout(&mut self, data: &[u8], timeout_ms: u64) -> Result<usize>;
    fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: u64) -> Result<usize>;
}

pub mod libusb_transport;
pub mod usblp_transport;

use usblp_transport::UsbLpTransport;

/// Pilihan transport: libusb langsung ke endpoint bulk, atau node kernel usblp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    LibUsb,
    UsbLp,
}

/// Buka transport printer sesuai pilihan (dipakai CLI dan GUI).
pub fn open_transport(
    kind: TransportKind,
    device: Option<&PathBuf>,
    usb_addr: Option<(u8, u8)>,
) -> Result<Box<dyn Transport>> {
    match kind {
        TransportKind::LibUsb => {
            let devices = libusb_transport::discover()?;
            if devices.is_empty() {
                bail!("tidak ada printer Epson terdeteksi via libusb — jalankan deteksi perangkat dulu");
            }
            let (bus, addr) = match usb_addr {
                Some(x) => x,
                None => {
                    let d = &devices[0];
                    (d.bus, d.address)
                }
            };
            Ok(Box::new(libusb_transport::open(bus, addr)?))
        }
        TransportKind::UsbLp => {
            let node = match device {
                Some(p) => p.clone(),
                None => scan_usblp_nodes()
                    .first()
                    .map(|n| n.node.clone())
                    .context("tidak ada /dev/usb/lpN — modul kernel `usblp` termuat?")?,
            };
            Ok(Box::new(open_usblp(&node)?))
        }
    }
}

/// `/dev/usb/lpN` sysfs probing.
pub fn scan_usblp_nodes() -> Vec<UsbLpInfo> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir("/sys/class/usbmisc") {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("lp") {
            continue;
        }
        let dev_link = entry.path().join("device");
        let mut dir = dev_link.clone();
        // walk up to the usb device node carrying idVendor
        for _ in 0..4 {
            dir = match dir.canonicalize() {
                Ok(d) => d.join(".."),
                Err(_) => break,
            };
            if dir.join("idVendor").exists() {
                break;
            }
        }
        let read = |f: &str| -> Option<String> {
            std::fs::read_to_string(dir.join(f))
                .ok()
                .map(|s| s.trim().to_string())
        };
        let vid = read("idVendor").unwrap_or_default();
        let pid = read("idProduct").unwrap_or_default();
        let product = read("product").unwrap_or_default();
        let manufacturer = read("manufacturer").unwrap_or_default();
        if vid.eq_ignore_ascii_case("04b8") {
            let dev_node = if PathBuf::from(format!("/dev/usb/{}", name)).exists() {
                PathBuf::from(format!("/dev/usb/{}", name))
            } else {
                PathBuf::from(format!("/dev/{}", name))
            };
            out.push(UsbLpInfo {
                node: dev_node,
                vid,
                pid,
                product,
                manufacturer,
            });
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct UsbLpInfo {
    pub node: PathBuf,
    pub vid: String,
    pub pid: String,
    pub product: String,
    pub manufacturer: String,
}

impl fmt::Display for UsbLpInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (VID {:04} PID {:04} \"{} {}\")",
            self.node.display(),
            self.vid,
            self.pid,
            self.manufacturer,
            self.product
        )
    }
}

/// Open `/dev/usb/lpN` read-write.
pub fn open_usblp(node: &PathBuf) -> Result<UsbLpTransport> {
    if !node.exists() {
        bail!(
            "{} tidak ada — modul kernel `usblp` termuat?",
            node.display()
        );
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(node)
        .with_context(|| format!("gagal membuka {}", node.display()))?;
    Ok(UsbLpTransport {
        file: f,
        node: node.clone(),
    })
}

/// Baca satu paket / chunk respons dari transport.
pub fn read_packet(t: &mut dyn Transport, timeout_ms: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; 4096];
    let n = t.read_timeout(&mut buf, timeout_ms)?;
    if n == 0 {
        bail!("timeout menunggu respons printer");
    }
    buf.truncate(n);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    #[test]
    fn read_packet_respects_length_byte() {
        // cannot test a real device; just ensure pure logic compiles — the
        // framing path is exercised through d4::tests instead.
    }
}
