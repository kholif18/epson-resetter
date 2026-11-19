//! ESC/P-R command builders — the printer command layer that rides on top of
//! the D4 transport. `ESC @` and the `ESC ( R "REMOTE1"` remote-configuration
//! entry are part of the published Epson ESC/P-R command set; remote-mode
//! commands are two ASCII letters followed by binary parameters.

pub const INIT: &[u8] = &[0x1b, 0x40]; // ESC @ — initialize

/// `ESC ( R 08 00 00 "REMOTE1"` — enter remote configuration mode.
pub const ENTER_REMOTE: &[u8] = &[
    0x1b, b'(', b'R', 0x08, 0x00, 0x00, b'R', b'E', b'M', b'O', b'T', b'E', b'1',
];

/// `ESC ( p 04 00 00 00` — Nozzle Check Pattern (auto).
pub const NOZZLE_CHECK: &[u8] = &[
    0x1b, b'(', b'p', 0x04, 0x00, 0x00, 0x00,
];

/// `ESC ( c` — Print Head Alignment (sub-commands via payload).
/// Payload format: [length_lsb, length_msb, 0x00, sub_cmd, ...params]
pub fn head_alignment_auto() -> Vec<u8> {
    // ESC ( c 06 00 00 01 00 00 00 00  (auto alignment)
    vec![0x1b, b'(', b'c', 0x06, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00]
}

pub fn head_alignment_manual() -> Vec<u8> {
    // ESC ( c 06 00 00 02 00 00 00 00  (manual alignment)
    vec![0x1b, b'(', b'c', 0x06, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00]
}
