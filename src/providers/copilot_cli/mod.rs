//! GitHub Copilot CLI provider — STUB ONLY.
//!
//! Recon summary:
//!  - macOS default: keychain generic-password service `copilot-cli`.
//!  - Fallback: `~/.copilot/config.json` (plaintext) when keychain unavailable.
//!  - Env-var override precedence: `COPILOT_GITHUB_TOKEN` > `GH_TOKEN` >
//!    `GITHUB_TOKEN`; last-ditch fallback reads gh CLI's token from
//!    `~/.config/gh/hosts.yml`.
//!  - No identity is persisted on disk — must call GitHub REST `/user` +
//!    `/user/emails` with the stored token to label the account.
//!  - No documented Copilot-CLI usage endpoint; premium-request consumption
//!    surfaces inline with chat responses (headers-only).

use crate::providers::trait_def::{Capabilities, CaptureMode, Provider, SecretBackend};

pub(crate) fn new() -> Box<dyn Provider> {
    Box::new(CopilotCliProvider)
}

struct CopilotCliProvider;

// Not wired yet (no capability exposed):
// TODO: read the `copilot-cli` macOS Keychain entry (or the plaintext
// fallback in `~/.copilot/config.json`, or the env-var override
// ladder), then GET `https://api.github.com/user` + `/user/emails`
// with the resulting token to label the account.
impl Provider for CopilotCliProvider {
    fn icon_png16(&self) -> Option<&'static [u8]> {
        Some(include_bytes!("../../../assets/icons/16/copilot-cli.png").as_slice())
    }

    fn provider_id(&self) -> &'static str {
        "copilot-cli"
    }

    fn display_name(&self) -> &'static str {
        "GitHub Copilot CLI"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_usage: false,
            supports_switching: false,
            supports_launch: false,
            supports_remove: true,
            supports_email_capture: false,
            secret_backend: SecretBackend::Keychain,
            capture_mode: CaptureMode::CredsOnDisk,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_and_capabilities_are_locked() {
        let p = CopilotCliProvider;
        assert_eq!(p.provider_id(), "copilot-cli");
        assert_eq!(p.display_name(), "GitHub Copilot CLI");
        let caps = p.capabilities();
        assert!(!caps.supports_usage);
        assert!(!caps.supports_switching);
        assert!(!caps.supports_email_capture);
        assert_eq!(caps.secret_backend, SecretBackend::Keychain);
        assert_eq!(caps.capture_mode, CaptureMode::CredsOnDisk);
    }

    #[test]
    fn capture_returns_none_placeholder() {
        assert!(CopilotCliProvider.login_capture().is_none());
    }
}
