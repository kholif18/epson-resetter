//! D4 packet framing — the Epson service-tool transport.
//!
//! Evidence: static analysis of `apdadrv.dll` (sha256
//! f2277c9f1f477a6bd06b4645bd818e241ce8352395b4d67bab87583aaebd36fd),
//! class `CApdadrv`, methods `ADD4Negotiation`, `ADD4SetCommPacketSize`,
//! `ADD4SendAndReceiveCtrlCh`, `ADD4Close{Ctrl,Data}Channel`.
//!
//! Wire format (control packets):
//!
//! ```text
//! 00 00 00 <len> <type=01> <seq> <cmd> [payload]
//! ```
//!
//! * `len`   – total packet length including this byte position
//! * `seq`   – sequence byte; a valid ACK echoes `req[6] + 0x80` at `resp[6]`
//! * status byte `{0, 1, 2, 4}` accepted by the original driver, others error
//! * channels: control = `0x02`, data = `0x40`

pub const EPSON_VID: u16 = 0x04b8;

pub const CHANNEL_CTRL: u8 = 0x02;
pub const CHANNEL_DATA: u8 = 0x40;

// Kode perintah transaction-channel IEEE 1284.4 (revisi 0x10/0x20; silang-
// cek reinkpy `d4.py` + skill usb-d4-probing). Balasan = permintaan + 0x80.
/// `Error` — frame `7f PSID SSID (0x80+code)` (decode @0x10001280).
pub const CMD_ERROR: u8 = 0x7f;
/// `GetSocketID` (reinkpy 0x09) — tidak dipakai: socket 0x02 well-known.
pub const CMD_GET_SOCKET_ID: u8 = 0x09;
pub const CMD_SOCKET_REPLY: u8 = 0x89;
/// Balasan `Init` (`00 10` → `80 result rev`).
pub const CMD_INIT_REPLY: u8 = 0x80;
/// Balasan `OpenChannel` (`81 result sidP sidS …`).
pub const CMD_OPEN_CH_REPLY: u8 = 0x81;
/// Balasan `CloseChannel` — juga dijadikan ACK frame data oleh sebagian
/// firmware (`data frame ch=0x02 → resp[6]=0x82`, skill usb-d4-probing).
pub const CMD_CLOSE_CH_REPLY: u8 = 0x82;
/// `Exit` (reinkpy `d4.py` protokol 0x10/0x20: `(0x08, 'Exit', '', '')`) —
/// keluar dari sesi IEEE 1284.4; interface kembali ke mode kompatibilitas
/// sehingga byte ESC/P-R mentah aman ditulis setelahnya.
pub const CMD_EXIT: u8 = 0x08;
/// Balasan `Exit` (reinkpy: ExitReply = 0x88).
pub const CMD_EXIT_REPLY: u8 = 0x88;
/// `Credit` — memberi kredit ke penerima (apdadrv @0x10001be0).
pub const CMD03: u8 = 0x03;
/// Balasan `Credit` (`83 result sidP sidS` — tanpa field kredit).
pub const CMD03_REPLY: u8 = 0x83;
/// Balasan `CreditRequest` (`84 result sidP sidS addCredit:BE16`;
/// kredit di resp[0x0a..0x0c] menurut apdadrv, payload[4..6] setelah header).
pub const CMD04_REPLY: u8 = 0x84;
/// Balasan paket negosiasi EJL 1284.4: `00 00 00 08 01 00 C5 00`
/// (reinkpy `epson.py CMD_ENTER_D4_REPLY`).
pub const CMD_EJL_REPLY: u8 = 0xc5;

/// 27-byte negotiation packet extracted verbatim from `ADD4Negotiation`
/// (apdadrv.dll @0x10001690): `00 00 00 1B 01 40` + "EJL 1284.4\n@EJL\n@EJL\n".
pub const NEGOTIATION_PACKET: [u8; 27] = [
    0x00, 0x00, 0x00, 0x1b, 0x01, 0x40, 0x45, 0x4a, 0x4c, 0x20, 0x31, 0x32, 0x38, 0x34, 0x2e, 0x34,
    0x0a, 0x40, 0x45, 0x4a, 0x4c, 0x0a, 0x40, 0x45, 0x4a, 0x4c, 0x0a,
];

/// 8-byte session-control packet extracted verbatim from the D4 session open
/// (apdadrv.dll @0x100017a0): `00 00 00 08 01 00 00 10`.
pub const SESSION_CTRL_PACKET: [u8; 8] = [0x00, 0x00, 0x00, 0x08, 0x01, 0x00, 0x00, 0x10];

/// Status bytes the original driver accepts (jump table @0x10001878).
pub fn status_ok(status: u8) -> bool {
    matches!(status, 0x00 | 0x01 | 0x02 | 0x04)
}

/// Build a 7-byte-header D4 control packet.
///
/// `cmd` and `payload` correspond to the fields observed in the 10-byte
/// channel-close packet `00 00 00 0A 01 00 02 <ch> <ch> <ch>` (apdadrv.dll
/// @0x10001b20): header `00 00 00 LEN TYPE SEQ CMD` + payload.
pub fn build_packet(seq: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
    let total: u8 = (7 + payload.len()).min(0xff) as u8;
    let mut p = Vec::with_capacity(7 + payload.len());
    p.extend_from_slice(&[0x00, 0x00, 0x00, total, 0x01, seq, cmd]);
    p.extend_from_slice(payload);
    p
}

/// 10-byte channel-close packet (`cmd = 0x02`, payload = channel id × 3).
pub fn close_channel_packet(ch: u8) -> Vec<u8> {
    build_packet(0x00, 0x02, &[ch, ch, ch])
}

/// 7-byte `Exit` transaction packet (`00 00 00 07 01 00 08`) — tanpa payload,
/// di kanal transaksi (0x00, 0x00). Balasan yang diharapkan: `cmd = 0x88`.
pub fn exit_packet() -> Vec<u8> {
    build_packet(0x00, CMD_EXIT, &[])
}

/// ACK rule observed at apdadrv.dll @0x10001620:
/// `request[6] - response[6] == 0x80` (mod 256) → success.
pub fn ack_matches(request: &[u8], response: &[u8]) -> bool {
    request.len() > 6 && response.len() > 6 && request[6].wrapping_sub(response[6]) == 0x80
}

/// 17-byte open-channel packet (apdadrv.dll @0x10001900):
/// `00 00 00 11 01 00 01 CH CH W1HI W1LO W2HI W2LO 00 00 00 00`
pub fn open_channel_packet(ch: u8, w1: u16, w2: u16) -> Vec<u8> {
    build_packet(
        0x00,
        0x01,
        &[
            ch,
            ch,
            (w1 >> 8) as u8,
            (w1 & 0xff) as u8,
            (w2 >> 8) as u8,
            (w2 & 0xff) as u8,
            0x00,
            0x00,
            0x00,
            0x00,
        ],
    )
}

/// CMD 0x03 packet (apdadrv.dll @0x10001be0): `00 00 00 0B 01 00 03 CH CH WHI WLO`
pub fn cmd03_packet(ch: u8, word: u16) -> Vec<u8> {
    build_packet(
        0x00,
        0x03,
        &[ch, ch, (word >> 8) as u8, (word & 0xff) as u8],
    )
}

/// CMD 0x04 packet (apdadrv.dll @0x10001ce0):
/// `00 00 00 0D 01 00 04 CH CH FF FF WHI WLO`
pub fn cmd04_packet(ch: u8, word: u16) -> Vec<u8> {
    build_packet(
        0x00,
        0x04,
        &[ch, ch, 0xff, 0xff, (word >> 8) as u8, (word & 0xff) as u8],
    )
}

/// Data-channel frame per @0x100013f0: 6-byte header + payload.
pub fn data_frame(ch: u8, payload: &[u8]) -> Vec<u8> {
    let total = (payload.len() + 6) as u16;
    let mut v = vec![ch, ch, (total >> 8) as u8, (total & 0xff) as u8, 0x00, 0x00];
    v.extend_from_slice(payload);
    v
}

pub fn hexdump(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(16) {
        out.push_str("  ");
        for b in chunk {
            out.push_str(&format!("{:02x} ", b));
        }
        let pad = 16 - chunk.len();
        for _ in 0..pad {
            out.push_str("   ");
        }
        out.push_str(" |");
        for &b in chunk {
            out.push(if (0x20..0x7f).contains(&b) {
                b as char
            } else {
                '.'
            });
        }
        out.push_str("|\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_packet_is_27_bytes_and_fixed() {
        assert_eq!(NEGOTIATION_PACKET.len(), 27);
        assert_eq!(
            &NEGOTIATION_PACKET[..7],
            &[0x00, 0x00, 0x00, 0x1b, 0x01, 0x40, 0x45]
        );
        assert_eq!(&NEGOTIATION_PACKET[6..17], b"EJL 1284.4\n");
    }

    #[test]
    fn close_packet_matches_extracted_layout() {
        assert_eq!(
            close_channel_packet(CHANNEL_CTRL),
            vec![0x00, 0x00, 0x00, 0x0a, 0x01, 0x00, 0x02, 0x02, 0x02, 0x02]
        );
        assert_eq!(
            close_channel_packet(CHANNEL_DATA),
            vec![0x00, 0x00, 0x00, 0x0a, 0x01, 0x00, 0x02, 0x40, 0x40, 0x40]
        );
    }

    #[test]
    fn exit_packet_is_7_bytes_without_payload() {
        assert_eq!(exit_packet(), vec![0x00, 0x00, 0x00, 0x07, 0x01, 0x00, 0x08]);
        assert_eq!(CMD_EXIT_REPLY, 0x88);
    }

    #[test]
    fn ack_rule() {
        let req = build_packet(0x01, 0x10, &[]);
        let mut resp = req.clone();
        resp[6] = req[6].wrapping_add(0x80);
        assert!(ack_matches(&req, &resp));
        assert!(!ack_matches(&req, &req));
    }
}
