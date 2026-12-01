//! ESC/P-R command builders — the printer command layer that rides on top of
//! the D4 transport. `ESC @` and the `ESC ( R "REMOTE1"` remote-configuration
//! entry are part of the published Epson ESC/P-R command set; remote-mode
//! commands are two ASCII letters followed by a little-endian byte count and
//! binary parameters (Gutenprint "Remote Mode Commands" reference).

pub const INIT: &[u8] = &[0x1b, 0x40]; // ESC @ — initialize

/// `ESC ( R 08 00 00 "REMOTE1"` — enter remote configuration mode.
pub const ENTER_REMOTE: &[u8] = &[
    0x1b, b'(', b'R', 0x08, 0x00, 0x00, b'R', b'E', b'M', b'O', b'T', b'E', b'1',
];

/// `ESC 00 00 00` — terminate remote mode (wajib setelah semua perintah
/// remote dikirim, sebelum kembali ke ESC/P biasa).
pub const TERMINATE_REMOTE: &[u8] = &[0x1b, 0x00, 0x00, 0x00];

/// `NC BC=2 00 00` → `4E 43 02 00 00 00` — print nozzle check pattern
/// (remote mode; dua ASCII 'NC' + LE16 BC + 2 byte parameter).
pub const NOZZLE_CHECK: &[u8] = &[b'N', b'C', 0x02, 0x00, 0x00, 0x00];

/// `DT BC=3 00 xx 00` → print alignment pattern (remote mode).
/// `xx` memilih pola: 0 = coarse, 1 = medium, 2 = fine.
fn head_alignment(pattern: u8) -> Vec<u8> {
    vec![b'D', b'T', 0x03, 0x00, pattern, 0x00]
}

/// Pola alignment otomatis (pattern 0 — coarse).
pub fn head_alignment_auto() -> Vec<u8> {
    head_alignment(0)
}

/// Pola alignment manual (pattern 1 — medium).
pub fn head_alignment_manual() -> Vec<u8> {
    head_alignment(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nozzle_check_is_remote_nc_frame() {
        assert_eq!(NOZZLE_CHECK, &[0x4e, 0x43, 0x02, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn alignment_is_remote_dt_frame() {
        assert_eq!(head_alignment_auto(), vec![0x44, 0x54, 0x03, 0x00, 0x00, 0x00]);
        assert_eq!(head_alignment_manual(), vec![0x44, 0x54, 0x03, 0x00, 0x01, 0x00]);
    }

    #[test]
    fn terminate_remote_is_esc_zero_zero_zero() {
        assert_eq!(TERMINATE_REMOTE, &[0x1b, 0x00, 0x00, 0x00]);
    }
}
