/// Remote-mode command (two ASCII letters + binary parameters).
#[derive(Debug, Clone, Copy)]
pub struct RemoteCmd {
    pub code: [u8; 2],
    pub params: &'static [u8],
}

impl RemoteCmd {
    pub fn frame(&self) -> Vec<u8> {
        let mut f = Vec::with_capacity(2 + self.params.len());
        f.push(self.code[0]);
        f.push(self.code[1]);
        let mut i = 0;
        while i < self.params.len() {
            f.push(self.params[i]);
            i += 1;
        }
        f
    }
}

/// Per-model protocol profile.
///
/// Transport and framing (`d4.rs`) are extracted from the original Windows
/// driver (`apdadrv.dll`). The remote-command payloads below follow the
/// ESC/P-R remote configuration command set used by Epson adjustment
/// programs (`II` read info / `EI` erase counters / `CL` head cleaning).
/// Responses are always hex-dumped so the exchange can be verified against
/// the real printer, and the `raw` subcommand accepts custom payloads.
#[derive(Debug, Clone)]
pub struct ModelProfile {
    pub id: &'static str,
    pub display: &'static str,
    /// Substrings matched (case-insensitive) against the USB product string.
    pub product_tokens: &'static [&'static str],
    /// Read device info / waste ink counter.
    pub status_cmd: RemoteCmd,
    /// Erase (reset) the waste ink pad counter.
    pub reset_cmd: RemoteCmd,
    /// Print head cleaning.
    pub clean_cmd: RemoteCmd,
}

const PARAMS_ZERO4: &[u8] = &[0x00, 0x00, 0x00, 0x00];

const fn cmd(code: [u8; 2], params: &'static [u8]) -> RemoteCmd {
    RemoteCmd { code, params }
}

pub const L3110: ModelProfile = ModelProfile {
    id: "l3110",
    display: "Epson L3110",
    product_tokens: &["L3110"],
    status_cmd: cmd(*b"II", PARAMS_ZERO4),
    reset_cmd: cmd(*b"EI", PARAMS_ZERO4),
    clean_cmd: cmd(*b"CL", &[0x00, 0x00]),
};

/// L1210-family ink tank models shipped by the same adjustment package.
pub const L1210_FAMILY: ModelProfile = ModelProfile {
    id: "l1210",
    display: "Epson L1210 family (L1210/L1211/L1216/L1250/L1251/L1256/L3210/L3211/L3216/L3250/L3251/L3256/L5290/L5296)",
    product_tokens: &[
        "L1210", "L1211", "L1216", "L1250", "L1251", "L1256", "L3210", "L3211", "L3216", "L3250",
        "L3251", "L3256", "L5290", "L5296",
    ],
    status_cmd: cmd(*b"II", PARAMS_ZERO4),
    reset_cmd: cmd(*b"EI", PARAMS_ZERO4),
    clean_cmd: cmd(*b"CL", &[0x00, 0x00]),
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

    #[test]
    fn matches_by_product_string() {
        assert!(matches_profile(L3110.id, "EPSON L3110 Series"));
        assert!(matches_profile("l1210", "EPSON L3250"));
    }

    fn matches_profile(id: &str, product: &str) -> bool {
        match_profile(product, None)
            .map(|p| p.id == id)
            .unwrap_or(false)
            || (id == "l1210"
                && match_profile(product, None)
                    .map(|p| p.id == "l1210")
                    .unwrap_or(false))
    }
}
