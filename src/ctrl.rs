//! Perintah EPSON-CTRL — payload yang dikirim di dalam channel data IEEE
//! 1284.4 (D4) untuk membaca/menulis EEPROM pabrik, status, dan cleaning.
//!
//! Bukti: probe live L3110 (`examples/probe7`–`probe11`, sesi tunggal
//! 10/10 baca EEPROM sukses) dan silang-verifikasi byte-per-byte dengan dua
//! implementasi open-source protokol yang sama (reinkpy, Epson-Waste-Reset).
//!
//! Bentuk paket yang diamati di printer:
//!
//! ```text
//! ctrl biasa : "<2 huruf ASCII>" <len LE16> <payload>
//!              mis. "st" 01 00 01   → balasan "@BDC ST2…"
//!              mis. "di" 01 00 01   → balasan "@EJL ID…"
//!
//! factory    : 7C 7C <len LE16> <rkey LE16> <c> <~c> <ror1(c)> <payload>
//!              baca    c = 0x41 ("A") → payload = <addr LE16>
//!                      balasan "@BDC PS\r\nEE:<addr><value>;"
//!              tulis   c = 0x42 ("B") → payload = <addr LE16> <val> <wkey 8>
//!                      balasan "…:42:OK;" | "…:42:NG;" | "…:42:NA;"
//!              clean   c = 0x84        → payload = <level> (normal = 2)
//! ```
//!
//! `~c` = komplementer satu-satunya, `ror1(c)` = rotate-right 1 bit.
//! Periksa: ror1(0x41) = 0xA0, ror1(0x42) = 0x21, ror1(0x84) = 0x42 —
//! sama dengan yang teramati langsung di jalur USB (`41 BE A0`, `42 BD 21`).

/// Aksi factory command: baca EEPROM.
pub const CMD_EEPROM_READ: u8 = 0x41;
/// Aksi factory command: tulis EEPROM.
pub const CMD_EEPROM_WRITE: u8 = 0x42;
/// Aksi factory command: head cleaning / ink charge (payload = level).
pub const CMD_CLEAN: u8 = 0x84;

/// Rotate-right 1 bit — check-byte ketiga factory command.
fn ror1(c: u8) -> u8 {
    c.rotate_right(1)
}

/// Perintah ctrl biasa: 2 huruf ASCII + `<len LE16>` + payload.
pub fn ctrl_cmd(cmd: &[u8; 2], payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + payload.len());
    v.extend_from_slice(cmd);
    v.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

/// Query status penuh — dijawab printer dengan `@BDC ST2`.
pub fn status_query() -> Vec<u8> {
    ctrl_cmd(b"st", &[0x01])
}

/// Query ID printer — dijawab `@EJL ID\r\nMFG:EPSON;…;MDL:…;`.
pub fn device_id_query() -> Vec<u8> {
    ctrl_cmd(b"di", &[0x01])
}

/// Perintah factory `||`: `<7C 7C>` `<len LE16>` `<rkey LE16>` `<c>` `<~c>`
/// `<ror1(c)>` + payload.
pub fn factory_cmd(rkey: u16, action: u8, payload: &[u8]) -> Vec<u8> {
    let inner_len = 2u16 + 3 + payload.len() as u16;
    let mut v = Vec::with_capacity(4 + inner_len as usize);
    v.extend_from_slice(&[0x7c, 0x7c]);
    v.extend_from_slice(&inner_len.to_le_bytes());
    v.extend_from_slice(&rkey.to_le_bytes());
    v.push(action);
    v.push(!action);
    v.push(ror1(action));
    v.extend_from_slice(payload);
    v
}

/// Baca satu byte EEPROM pada `addr` (rkey = read key per model).
pub fn eeprom_read(rkey: u16, addr: u16) -> Vec<u8> {
    factory_cmd(rkey, CMD_EEPROM_READ, &addr.to_le_bytes())
}

/// Tulis satu byte EEPROM: `<addr LE16> <value> <wkey 8>`.
///
/// Balasan `NG`/`NA` berarti keyword bukan milik printer ini — coba lagi
/// dengan `wkey1` (keyword cadangan per model).
pub fn eeprom_write(rkey: u16, addr: u16, value: u8, wkey: &str) -> Vec<u8> {
    let mut payload = addr.to_le_bytes().to_vec();
    payload.push(value);
    payload.extend_from_slice(wkey.as_bytes());
    factory_cmd(rkey, CMD_EEPROM_WRITE, &payload)
}

/// Head cleaning: level 1 = gentle, 2 = normal, 3 = medium, 4 = strong,
/// 255 = ink charge.
pub fn clean(rkey: u16, level: u8) -> Vec<u8> {
    factory_cmd(rkey, CMD_CLEAN, &[level])
}

/// Hasil balasan tulis EEPROM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteReply {
    Ok,
    Ng,
    Na,
    Unknown,
}

impl WriteReply {
    pub fn is_ok(self) -> bool {
        matches!(self, WriteReply::Ok)
    }
}

impl std::fmt::Display for WriteReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            WriteReply::Ok => "OK",
            WriteReply::Ng => "NG (keyword ditolak)",
            WriteReply::Na => "NA (ditolak printer)",
            WriteReply::Unknown => "balasan tidak dikenal",
        })
    }
}

/// Parse balasan tulis: cari `:42:OK;` / `:42:NG;` / `:42:NA;`.
pub fn parse_write_reply(payload: &[u8]) -> WriteReply {
    let text = String::from_utf8_lossy(payload);
    if text.contains(":42:OK") {
        WriteReply::Ok
    } else if text.contains(":42:NG") {
        WriteReply::Ng
    } else if text.contains(":42:NA") {
        WriteReply::Na
    } else {
        WriteReply::Unknown
    }
}

/// Parse balasan baca EEPROM: `(addr, value)`.
///
/// Bentuk teramati: `@BDC PS\r\nEE:003072;` → addr `0x0030`, value `0x72`.
/// Bentuk alternatif firmware lama: `…:41:HH;` (hanya value, addr tidak
/// diecho → `addr = None`).
pub fn parse_read_reply(payload: &[u8]) -> Option<(Option<u16>, u8)> {
    let text = String::from_utf8_lossy(payload);
    if let Some(i) = text.find("EE:") {
        let hex: String = text[i + 3..]
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if hex.len() >= 6 {
            let addr = u16::from_str_radix(&hex[..4], 16).ok()?;
            let value = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some((Some(addr), value));
        }
        if hex.len() >= 2 {
            let value = u8::from_str_radix(&hex[..2], 16).ok()?;
            return Some((None, value));
        }
        return None;
    }
    if let Some(i) = text.find(":41:") {
        let hex: String = text[i + 4..]
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if hex.len() >= 2 {
            let value = u8::from_str_radix(&hex[..2], 16).ok()?;
            return Some((None, value));
        }
    }
    None
}

/// Field `@BDC ST2` yang kita pakai (layout TLV: header, panjang, data).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct St2Info {
    /// Kode keadaan printer (0x04 = IDLE, 0x07 = CLEANING, …).
    pub state: Option<u8>,
    /// Kode error (0x05 = INK OUT, 0x22 = NO MAINTENANCE BOX, …).
    pub error: Option<u8>,
    /// Nomor seri (field 0x40).
    pub serial: Option<String>,
    /// Lama cleaning dalam detik (field 0x0C, LE16).
    pub cleaning_secs: Option<u16>,
}

/// Nama keadaan printer — konstanta ESC/P-R yang dipublikasikan Epson
/// (paket driver epson-inkjet-escpr GPLv2) + epson_print_conf.
pub fn state_name(code: u8) -> &'static str {
    match code {
        0x00 => "ERROR",
        0x01 => "SELF PRINTING",
        0x02 => "BUSY",
        0x03 => "WAITING",
        0x04 => "IDLE",
        0x05 => "PAUSE",
        0x06 => "INK DRYING",
        0x07 => "CLEANING",
        0x08 => "FACTORY SHIPMENT",
        0x09 => "MOTOR DRIVE OFF",
        0x0A => "SHUTDOWN",
        0x0B => "WAIT PAPER INIT",
        0x0C => "INIT PAPER",
        0x0F => "NOZZLE CHECK",
        0x11 => "CHARGING",
        _ => "UNKNOWN STATE",
    }
}

/// Nama kode error printer (bidang ESC/P-R yang sama).
pub fn error_name(code: u8) -> &'static str {
    match code {
        0x00 => "FATAL",
        0x01 => "INTERFACE",
        0x04 => "PAPER JAM",
        0x05 => "INK OUT",
        0x06 => "PAPER OUT",
        0x0A => "PAPER SIZE",
        0x0C => "PAPER PATH",
        0x10 => "SERVICE REQUEST",
        0x12 => "DOUBLE FEED",
        0x1A => "INK COVER OPEN",
        0x22 => "NO MAINTENANCE BOX",
        0x25 => "COVER OPEN",
        0x29 => "NO TRAY",
        0x2A => "CARD LOADING",
        0x2B => "CD/DVD CONFIG",
        0x2C => "CARTRIDGE OVERFLOW",
        0x36 => "MAINTENANCE BOX COVER OPEN",
        0x37 => "SCANNER OPEN",
        _ => "UNKNOWN ERROR",
    }
}

/// Parse laporan `@BDC ST2`: cari prefix di mana pun dalam payload (balanced
/// framing D4 maupun stream polos mode raw), lalu jalanilah TLV-nya.
///
/// Layout: `@BDC ST2\r\n` + `<len LE16>` + `{ header, panjang, data }*`.
pub fn parse_st2(payload: &[u8]) -> Option<St2Info> {
    const PREFIX: &[u8] = b"@BDC ST2\r\n";
    let pos = find_subslice(payload, PREFIX)?;
    let body = pos + PREFIX.len();
    if body + 2 > payload.len() {
        return None;
    }
    let declared = u16::from_le_bytes([payload[body], payload[body + 1]]) as usize;
    let end = (body + 2 + declared).min(payload.len());

    let mut info = St2Info::default();
    let mut i = body + 2;
    let mut decoded = 0usize;
    while i + 2 <= end {
        let header = payload[i];
        let len = payload[i + 1] as usize;
        i += 2;
        if i + len > end {
            break;
        }
        let field = &payload[i..i + len];
        match header {
            0x01 if !field.is_empty() => {
                info.state = Some(field[0]);
                decoded += 1;
            }
            0x02 if !field.is_empty() => {
                info.error = Some(field[0]);
                decoded += 1;
            }
            0x0C if field.len() >= 2 => {
                info.cleaning_secs = Some(u16::from_le_bytes([field[0], field[1]]));
                decoded += 1;
            }
            0x40 => {
                let serial: String = field
                    .iter()
                    .copied()
                    .filter(|b| (0x20..0x7f).contains(b))
                    .map(|b| b as char)
                    .collect();
                if !serial.is_empty() {
                    info.serial = Some(serial);
                    decoded += 1;
                }
            }
            _ => {}
        }
        i += len;
    }
    (decoded > 0).then_some(info)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ror1_matches_observed_check_bytes() {
        assert_eq!(ror1(0x41), 0xa0);
        assert_eq!(ror1(0x42), 0x21);
        assert_eq!(ror1(0x84), 0x42);
    }

    #[test]
    fn ctrl_cmd_layout() {
        assert_eq!(status_query(), vec![0x73, 0x74, 0x01, 0x00, 0x01]);
        assert_eq!(device_id_query(), vec![0x64, 0x69, 0x01, 0x00, 0x01]);
    }

    #[test]
    fn eeprom_read_matches_live_probe_bytes() {
        // Teramati langsung di probe11 (L3110, rkey 0x0797, addr 0x0030):
        // 7C 7C 07 00 97 07 41 BE A0 30 00
        assert_eq!(
            eeprom_read(0x0797, 0x0030),
            vec![0x7c, 0x7c, 0x07, 0x00, 0x97, 0x07, 0x41, 0xbe, 0xa0, 0x30, 0x00]
        );
        // addr 0x1C — little-endian.
        assert_eq!(
            eeprom_read(0x0797, 0x001c),
            vec![0x7c, 0x7c, 0x07, 0x00, 0x97, 0x07, 0x41, 0xbe, 0xa0, 0x1c, 0x00]
        );
    }

    #[test]
    fn eeprom_write_layout_is_16_byte_inner() {
        // ilen = 16 (0x10): rkey(2) + aksi(3) + addr(2) + val(1) + wkey(8).
        let p = eeprom_write(0x0797, 0x0030, 0x00, "Nbsjcbzb");
        assert_eq!(&p[..4], &[0x7c, 0x7c, 0x10, 0x00]);
        assert_eq!(&p[4..6], &[0x97, 0x07]); // rkey LE
        assert_eq!(&p[6..9], &[0x42, 0xbd, 0x21]); // 'B' + ~B + ror1(B)
        assert_eq!(&p[9..11], &[0x30, 0x00]); // addr LE
        assert_eq!(p[11], 0x00); // value
        assert_eq!(&p[12..], b"Nbsjcbzb"); // wkey
        assert_eq!(p.len(), 4 + 16);
    }

    #[test]
    fn clean_layout_uses_level_byte() {
        let p = clean(0x0797, 0x02);
        assert_eq!(
            p,
            vec![0x7c, 0x7c, 0x06, 0x00, 0x97, 0x07, 0x84, 0x7b, 0x42, 0x02]
        );
    }

    #[test]
    fn parse_read_reply_ee_form() {
        let reply = b"@BDC PS\r\nEE:003072;";
        assert_eq!(parse_read_reply(reply), Some((Some(0x0030), 0x72)));
        let reply = b"@BDC PS\r\nEE:001c00;";
        assert_eq!(parse_read_reply(reply), Some((Some(0x001c), 0x00)));
        let reply = b"@BDC PS\r\nEE:00375e;";
        assert_eq!(parse_read_reply(reply), Some((Some(0x0037), 0x5e)));
    }

    #[test]
    fn parse_read_reply_action_form() {
        assert_eq!(parse_read_reply(b"xx:41:5e;"), Some((None, 0x5e)));
        assert_eq!(parse_read_reply(b"garbage"), None);
    }

    #[test]
    fn parse_write_reply_variants() {
        assert_eq!(parse_write_reply(b"@BDC PS\r\n||:42:OK;"), WriteReply::Ok);
        assert_eq!(parse_write_reply(b"||:42:NG;"), WriteReply::Ng);
        assert_eq!(parse_write_reply(b"||:42:NA;"), WriteReply::Na);
        assert_eq!(parse_write_reply(b"@BDC PS\r\nEE:003072;"), WriteReply::Unknown);
        assert!(WriteReply::Ok.is_ok());
        assert!(!WriteReply::Ng.is_ok());
    }

    #[test]
    fn parse_st2_tlv_fields() {
        // @BDC ST2 + len LE16 + field(01,01,IDLE=04) + field(02,01,22) +
        // field(40,03,"AB1") + field(0C,02,3C 00 → 60 detik)
        let mut p = Vec::new();
        p.extend_from_slice(b"@BDC ST2\r\n");
        let fields = [
            0x01u8, 0x01, 0x04, // state = IDLE
            0x02, 0x01, 0x22, // error = NO MAINTENANCE BOX
            0x40, 0x03, b'A', b'B', b'1', // serial
            0x0C, 0x02, 0x3c, 0x00, // cleaning 60 s
        ];
        p.extend_from_slice(&(fields.len() as u16).to_le_bytes());
        p.extend_from_slice(&fields);
        let info = parse_st2(&p).expect("ST2 harus terparse");
        assert_eq!(info.state, Some(0x04));
        assert_eq!(state_name(info.state.unwrap()), "IDLE");
        assert_eq!(info.error, Some(0x22));
        assert_eq!(error_name(info.error.unwrap()), "NO MAINTENANCE BOX");
        assert_eq!(info.serial.as_deref(), Some("AB1"));
        assert_eq!(info.cleaning_secs, Some(60));
    }

    #[test]
    fn parse_st2_inside_d4_frame_and_absent() {
        // Prefixed dengan header data D4 (psid/ssid/len/credit/control).
        let mut p = vec![0x02, 0x02, 0x00, 0x14, 0x00, 0x01];
        p.extend_from_slice(b"@BDC ST2\r\n");
        // Panjang body = 3 byte TLV (header, panjang, data).
        p.extend_from_slice(&3u16.to_le_bytes());
        p.extend_from_slice(&[0x01, 0x01, 0x07]); // CLEANING
        assert_eq!(parse_st2(&p).and_then(|i| i.state), Some(0x07));
        assert_eq!(parse_st2(b"bukan status"), None);
        assert_eq!(parse_st2(b"@BDC ST2"), None); // tanpa body
    }
}
