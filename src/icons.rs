//! Menu and tray icons.
//!
//! Each provider ships its own 16px PNG (`Provider::icon_png16`); attribution
//! for each lives in `THIRD_PARTY_NOTICES.md` at the repo root. The macOS
//! menu-bar renderer passes the bytes into `NSImage::initWithData` to decorate
//! a provider's section header. A missing icon leaves the row text-only.

/// Bytes of the usagio brand mark (44px PNG). macOS uses it as the fixed
/// status-item icon beside the `%` title; Windows/Linux use it as the fallback
/// tray icon when there is no target agent (otherwise the tray shows the
/// target agent's icon via `png16_for`).
pub(crate) fn usagio_tray_icon() -> &'static [u8] {
    include_bytes!("../assets/icons/usagio.png").as_slice()
}

/// Bytes of the 16px PNG for the provider identified by `slug`, or `None` for
/// an unknown slug or a provider that ships no icon.
pub(crate) fn png16_for(slug: &str) -> Option<&'static [u8]> {
    crate::providers::get(slug)?.icon_png16()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_SIG: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    #[test]
    fn every_shipped_provider_icon_is_a_png() {
        let mut with_icon = 0;
        for p in crate::providers::all() {
            if let Some(bytes) = png16_for(p.provider_id()) {
                assert!(bytes.len() > 8, "{} icon empty", p.provider_id());
                assert_eq!(&bytes[..8], &PNG_SIG, "{} icon not a PNG", p.provider_id());
                with_icon += 1;
            }
        }
        assert!(with_icon > 0);
    }

    #[test]
    fn png16_for_returns_none_for_unknown_slug() {
        assert!(png16_for("does-not-exist").is_none());
    }

    #[test]
    fn usagio_tray_icon_is_the_bundled_png() {
        let bytes = usagio_tray_icon();
        assert!(bytes.len() > 8);
        assert_eq!(&bytes[..8], &PNG_SIG, "expected PNG magic");
    }
}
