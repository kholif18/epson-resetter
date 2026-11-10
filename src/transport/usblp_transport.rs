use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Result;

use super::Transport;

/// Transport via the kernel `usblp` device node (`/dev/usb/lpN`).
///
/// Blocking file IO with per-call timeout enforced by a reader thread.
pub struct UsbLpTransport {
    pub file: std::fs::File,
    pub node: PathBuf,
}

impl Transport for UsbLpTransport {
    fn name(&self) -> String {
        format!("usblp {}", self.node.display())
    }

    fn write_timeout(&mut self, data: &[u8], _timeout_ms: u64) -> Result<usize> {
        Ok(self.file.write(data)?)
    }

    fn read_timeout(&mut self, buf: &mut [u8], timeout_ms: u64) -> Result<usize> {
        let (tx, rx) = mpsc::channel();
        let mut file = self.file.try_clone()?;
        let want = buf.len();
        std::thread::spawn(move || {
            let mut tmp = vec![0u8; want];
            let res = file.read(&mut tmp);
            let _ = tx.send((res, tmp));
        });
        match rx.recv_timeout(Duration::from_millis(timeout_ms)) {
            Ok((Ok(n), tmp)) => {
                buf[..n].copy_from_slice(&tmp[..n]);
                Ok(n)
            }
            Ok((Err(e), _)) => Err(e.into()),
            Err(_) => Ok(0), // timeout
        }
    }
}
