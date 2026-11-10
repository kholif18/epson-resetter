//! ESC/P-R command builders — the printer command layer that rides on top of
//! the D4 transport. `ESC @` and the `ESC ( R "REMOTE1"` remote-configuration
//! entry are part of the published Epson ESC/P-R command set; remote-mode
//! commands are two ASCII letters followed by binary parameters.

pub const INIT: &[u8] = &[0x1b, 0x40]; // ESC @ — initialize

/// `ESC ( R 08 00 00 "REMOTE1"` — enter remote configuration mode.
pub const ENTER_REMOTE: &[u8] = &[
    0x1b, b'(', b'R', 0x08, 0x00, 0x00, b'R', b'E', b'M', b'O', b'T', b'E', b'1',
];
