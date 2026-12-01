//! Profil per model: read/write key EEPROM, spesifikasi counter waste ink
//! pad, dan pola reset per pad group.
//!
//! Data counter & reset disilang-verifikasi dari dua database open-source
//! protokol yang sama (Epson-Waste-Reset `database.json` dan reinkpy
//! `epson.toml`); keduanya sepakat untuk L3110 maupun keluarga L1210:
//!
//! * **L3110** — `rkey = 0x0797`, `wkey = "Nbsjcbzb"`, `wkey1 = "Maribaya"`,
//!   `mem_high = 0x7FF`.
//! * **Keluarga L1210** — `rkey = 0x364A`, keyword sama, dua alamat ekstra
//!   (`0xFC..0xFE`, `0xFF`) dan counter ketiga.
//!
//! Nilai counter adalah gabungan byte little-endian + nibble terpisah:
//!
//! ```text
//! main   = b[0x30] + b[0x31]<<8 + (b[0x2F] & 0x0F) * 254   (max 6346)
//! platen = b[0x32] + b[0x33]<<8 + (b[0x2F] & 0xF0)>>4 * 379 (max 3416)
//! ```
//!
//! Reset menulis ulang kedua pad group: platen `[0,0,0,0x5E,0x5E]` dan main
//! semua nol — sama persis dengan pola `reset` di kedua database.

use std::collections::BTreeMap;

/// Byte EEPROM tambahan yang ikut membentuk nilai counter (nibble pada
/// `addr`, dimask lalu dikali `weight`).
#[derive(Debug, Clone, Copy)]
pub struct MaskedByte {
    pub addr: u8,
    pub mask: u8,
    pub weight: u32,
}

/// Satu counter keterisian pad: byte little-endian utama + opsional
/// nibble tambahan, dengan batas maksimum untuk persentase.
#[derive(Debug, Clone, Copy)]
pub struct PadCounter {
    pub desc: &'static str,
    /// Nilai 100% (dari database referensi).
    pub max: u16,
    /// Byte nilai little-endian, urutan LSB → MSB.
    pub le: &'static [u8],
    /// Nibble tambahan (mis. alamat 0x2F) bila ada.
    pub extra: Option<MaskedByte>,
}

impl PadCounter {
    /// Nilai counter dari peta hasil baca EEPROM; `None` bila ada byte
    /// yang belum terbaca.
    pub fn value(&self, eeprom: &BTreeMap<u8, u8>) -> Option<u32> {
        let mut v: u32 = 0;
        for (i, &addr) in self.le.iter().enumerate() {
            v |= (*eeprom.get(&addr)? as u32) << (8 * i);
        }
        if let Some(e) = self.extra {
            let raw = *eeprom.get(&e.addr)?;
            let shift = e.mask.trailing_zeros().min(7);
            v += ((raw & e.mask) as u32 >> shift) * e.weight;
        }
        Some(v)
    }
}

/// Grup alamat EEPROM yang direset bersama-sama.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadKind {
    Main,
    Platen,
}

/// Operasi "commit" setelah reset (EWR: `close` di database.json) — pada
/// sebagian firmware byte counter belum final sampai flag byte ditulis ulang:
/// baca `addr`, AND dengan `mask_and`, tulis balik. L3110 tidak memerlukannya;
/// keluarga L1210: `addr 0x100, AND 0xFE` (hapus bit 0).
#[derive(Debug, Clone, Copy)]
pub struct CloseOp {
    pub addr: u16,
    pub mask_and: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct PadGroup {
    pub kind: PadKind,
    pub addrs: &'static [u8],
    /// Nilai reset, sepanjang `addrs`.
    pub reset: &'static [u8],
}

/// Per-model protocol profile (EPSON-CTRL + EEPROM pabrik).
#[derive(Debug, Clone)]
pub struct ModelProfile {
    pub id: &'static str,
    pub display: &'static str,
    /// Substrings matched (case-insensitive) against the USB product string.
    pub product_tokens: &'static [&'static str],
    /// Read key untuk perintah factory `||` (baca & tulis EEPROM, cleaning).
    pub rkey: u16,
    /// Keyword tulis utama & cadangan (8 karakter).
    pub wkey: &'static str,
    pub wkey1: &'static str,
    /// Counter keterisian: [main, platen] atau [main, platen, ketiga].
    pub counters: &'static [PadCounter],
    /// Pad group yang ditulis saat reset.
    pub pad_groups: &'static [PadGroup],
    /// Operasi commit pasca-reset (kosong = tidak perlu).
    pub close_ops: &'static [CloseOp],
    /// Level cleaning "normal" untuk perintah factory 0x84.
    pub clean_normal: u8,
}

impl ModelProfile {
    /// Semua alamat EEPROM yang perlu dibaca untuk status (urut, unik).
    pub fn read_addresses(&self) -> Vec<u8> {
        let mut addrs: Vec<u8> = Vec::new();
        let mut push = |a: u8| {
            if !addrs.contains(&a) {
                addrs.push(a);
            }
        };
        for c in self.counters {
            for &a in c.le {
                push(a);
            }
            if let Some(e) = c.extra {
                push(e.addr);
            }
        }
        for g in self.pad_groups {
            for &a in g.addrs {
                push(a);
            }
        }
        addrs.sort_unstable();
        addrs
    }

    /// Pasangan (alamat, nilai) untuk reset, sesuai seleksi grup.
    pub fn reset_writes(&self, main: bool, platen: bool) -> Vec<(u8, u8)> {
        let mut out = Vec::new();
        for g in self.pad_groups {
            let selected = match g.kind {
                PadKind::Main => main,
                PadKind::Platen => platen,
            };
            if !selected {
                continue;
            }
            for (&a, &v) in g.addrs.iter().zip(g.reset.iter()) {
                out.push((a, v));
            }
        }
        out
    }

    pub fn main_counter(&self) -> &PadCounter {
        &self.counters[0]
    }

    pub fn platen_counter(&self) -> &PadCounter {
        &self.counters[1]
    }
}

// ── L3110 ────────────────────────────────────────────────────────────────────

const L3110_COUNTERS: &[PadCounter] = &[
    PadCounter {
        desc: "Main Pad Counter",
        max: 6346,
        le: &[0x30, 0x31],
        extra: Some(MaskedByte {
            addr: 0x2f,
            mask: 0x0f,
            weight: 254,
        }),
    },
    PadCounter {
        desc: "Platen Pad Counter",
        max: 3416,
        le: &[0x32, 0x33],
        extra: Some(MaskedByte {
            addr: 0x2f,
            mask: 0xf0,
            weight: 379,
        }),
    },
];

const L3110_GROUPS: &[PadGroup] = &[
    PadGroup {
        kind: PadKind::Platen,
        addrs: &[0x1c, 0x34, 0x35, 0x36, 0x37],
        reset: &[0x00, 0x00, 0x00, 0x5e, 0x5e],
    },
    PadGroup {
        kind: PadKind::Main,
        addrs: &[0x2f, 0x30, 0x31, 0x32, 0x33],
        reset: &[0x00, 0x00, 0x00, 0x00, 0x00],
    },
];

pub const L3110: ModelProfile = ModelProfile {
    id: "l3110",
    display: "Epson L3110",
    product_tokens: &["L3110"],
    rkey: 0x0797,
    wkey: "Nbsjcbzb",
    wkey1: "Maribaya",
    counters: L3110_COUNTERS,
    pad_groups: L3110_GROUPS,
    close_ops: &[],
    clean_normal: 0x02,
};

// ── Keluarga L1210 (L1210/L1211/L1216/L1250/L1251/L1256/L3210/…) ───────────

const L1210_COUNTERS: &[PadCounter] = &[
    PadCounter {
        desc: "Main Pad Counter",
        max: 6346,
        le: &[0x30, 0x31],
        extra: Some(MaskedByte {
            addr: 0x2f,
            mask: 0x0f,
            weight: 254,
        }),
    },
    PadCounter {
        desc: "Platen Pad Counter",
        max: 3416,
        le: &[0x32, 0x33],
        extra: Some(MaskedByte {
            addr: 0x2f,
            mask: 0xf0,
            weight: 379,
        }),
    },
    PadCounter {
        desc: "Waste Counter 3",
        max: 1300,
        le: &[0xfc, 0xfd],
        extra: Some(MaskedByte {
            addr: 0xfe,
            mask: 0xff,
            weight: 90,
        }),
    },
];

const L1210_GROUPS: &[PadGroup] = &[
    PadGroup {
        kind: PadKind::Platen,
        addrs: &[0x1c, 0x34, 0x35, 0x36, 0x37, 0xff],
        reset: &[0x00, 0x00, 0x00, 0x5e, 0x5e, 0x5e],
    },
    PadGroup {
        kind: PadKind::Main,
        addrs: &[0x2f, 0x30, 0x31, 0x32, 0x33, 0xfc, 0xfd, 0xfe],
        reset: &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    },
];

/// L1210-family ink tank models shipped by the same adjustment package.
pub const L1210_FAMILY: ModelProfile = ModelProfile {
    id: "l1210",
    display: "Epson L1210 family (L1210/L1211/L1216/L1250/L1251/L1256/L3210/L3211/L3216/L3250/L3251/L3256/L5290/L5296)",
    product_tokens: &[
        "L1210", "L1211", "L1216", "L1250", "L1251", "L1256", "L3210", "L3211", "L3216", "L3250",
        "L3251", "L3256", "L5290", "L5296",
    ],
    rkey: 0x364a,
    wkey: "Nbsjcbzb",
    wkey1: "Maribaya",
    counters: L1210_COUNTERS,
    pad_groups: L1210_GROUPS,
    close_ops: &[CloseOp {
        addr: 0x0100,
        mask_and: 0xfe,
    }],
    clean_normal: 0x02,
};

/// All profiles, most specific first.
pub fn profiles() -> &'static [ModelProfile] {
    &[L3110, L1210_FAMILY]
}

/// Match a model by USB product string; falls back to explicit `--model` id.
pub fn match_profile(product: &str, profile_id: Option<&str>) -> Option<&'static ModelProfile> {
    if let Some(id) = profile_id {
        return profiles().iter().find(|p| p.id.eq_ignore_ascii_case(id));
    }
    let prod = product.to_ascii_uppercase();
    profiles().iter().find(|p| {
        p.product_tokens
            .iter()
            .any(|t| prod.contains(&t.to_ascii_uppercase()))
    })
}

/// Pilih profil: dari id eksplisit, atau auto-match dari product string
/// printer Epson pertama yang terdeteksi lewat libusb.
pub fn select_profile(model: Option<&str>) -> anyhow::Result<&'static ModelProfile> {
    use anyhow::Context as _;
    if let Some(id) = model {
        return match_profile("", Some(id))
            .with_context(|| format!("profile `{id}` tidak dikenal (tersedia: l3110, l1210)"));
    }
    let usb = crate::transport::libusb_transport::discover().unwrap_or_default();
    let product = usb.first().map(|d| d.product.clone()).unwrap_or_default();
    match_profile(&product, None).with_context(|| {
        format!(
            "model tidak dikenali dari product string \"{product}\" — tetapkan model eksplisit (l3110, l1210)"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches_profile(id: &str, product: &str) -> bool {
        match_profile(product, None).map(|p| p.id == id).unwrap_or(false)
    }

    #[test]
    fn matches_by_product_string() {
        assert!(matches_profile("l3110", "EPSON L3110 Series"));
        assert!(matches_profile("l1210", "EPSON L3250"));
    }

    #[test]
    fn l3110_keys_match_reference_databases() {
        assert_eq!(L3110.rkey, 0x0797);
        assert_eq!(L3110.wkey, "Nbsjcbzb");
        assert_eq!(L3110.wkey1, "Maribaya");
        assert_eq!(L1210_FAMILY.rkey, 0x364a);
    }

    #[test]
    fn counter_values_from_live_probe_bytes() {
        // Nilai teramati langsung di L3110 (probe11):
        let mut e = BTreeMap::new();
        for (a, v) in [
            (0x2fu8, 0x00u8),
            (0x30, 0x72),
            (0x31, 0x05),
            (0x32, 0x00),
            (0x33, 0x00),
            (0x1c, 0x00),
            (0x34, 0x0c),
            (0x35, 0x09),
            (0x36, 0x5e),
            (0x37, 0x5e),
        ] {
            e.insert(a, v);
        }
        let main = L3110.counters[0].value(&e).unwrap();
        assert_eq!(main, 0x72 + 0x05 * 256); // 1394
        let platen = L3110.counters[1].value(&e).unwrap();
        assert_eq!(platen, 0);
        // 1394/6346 = 21.9% — pembulatan integer memakai max database.
        assert_eq!(main * 100 / 6346, 21);
    }

    #[test]
    fn counter_nibble_contribution() {
        let mut e = BTreeMap::new();
        for a in [0x2fu8, 0x30, 0x31, 0x32, 0x33] {
            e.insert(a, 0);
        }
        // 0x2F = 0x05 → nibble rendah 5 → main += 5*254 = 1270
        e.insert(0x2f, 0x05);
        assert_eq!(L3110.counters[0].value(&e), Some(1270));
        // 0x2F = 0x30 → nibble tinggi 3 → platen += 3*379 = 1137
        e.insert(0x2f, 0x30);
        assert_eq!(L3110.counters[1].value(&e), Some(1137));
        // byte hilang → None
        let mut partial = BTreeMap::new();
        partial.insert(0x30u8, 1u8);
        assert_eq!(L3110.counters[0].value(&partial), None);
    }

    #[test]
    fn read_addresses_cover_counters_and_groups() {
        let addrs = L3110.read_addresses();
        assert_eq!(
            addrs,
            vec![0x1c, 0x2f, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37]
        );
        let addrs = L1210_FAMILY.read_addresses();
        assert!(addrs.contains(&0xfc) && addrs.contains(&0xfe) && addrs.contains(&0xff));
        assert_eq!(addrs.len(), 14);
    }

    #[test]
    fn reset_writes_respect_selection_and_values() {
        let all = L3110.reset_writes(true, true);
        assert_eq!(all.len(), 10);
        // Platen group lebih dulu (urutan profil): 0x36/0x37 = 0x5E.
        assert!(all.contains(&(0x36, 0x5e)));
        assert!(all.contains(&(0x37, 0x5e)));
        assert!(all.iter().filter(|(a, _)| (0x2f..=0x33).contains(a)).all(|(_, v)| *v == 0));

        let only_main = L3110.reset_writes(true, false);
        assert_eq!(only_main.len(), 5);
        assert!(only_main.iter().all(|(a, _)| (0x2f..=0x33).contains(a)));

        let only_platen = L3110.reset_writes(false, true);
        assert_eq!(only_platen.len(), 5);
        assert!(only_platen.iter().all(|(a, _)| *a == 0x1c || (0x34..=0x37).contains(a)));

        assert_eq!(L3110.reset_writes(false, false).len(), 0);

        let l1210 = L1210_FAMILY.reset_writes(true, true);
        assert_eq!(l1210.len(), 14);
        assert!(l1210.contains(&(0xff, 0x5e)));
    }
}
