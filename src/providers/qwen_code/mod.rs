//! Qwen Code (Alibaba) provider — STUB ONLY.
//!
//! Recon summary:
//!  - Creds path: `~/.qwen/oauth_creds.json` (mode 0600), OAuth 2.0 device
//!    flow against `chat.qwen.ai`.
//!  - Format: `{ access_token, refresh_token, token_type, resource_url,
//!    expiry_date }`. No email / sub / user_id / plan_tier are ever
//!    persisted — the `id_token` field is declared but never written.
//!  - No `/me`, `/userinfo`, `/quota`, or `/usage` endpoint is called by the
//!    CLI; rate-limit info arrives only as chat-completion response headers.
//!  - Single-slot; second `/auth` login overwrites via atomic temp+rename.

use crate::providers::trait_def::{Capabilities, CaptureMode, Provider, SecretBackend};

pub(crate) fn new() -> Box<dyn Provider> {
    Box::new(QwenCodeProvider)
}

struct QwenCodeProvider;

// Not wired yet (no capability exposed):
// TODO: read `~/.qwen/oauth_creds.json` and populate `TokenGrant` from
// its `access_token` / `refresh_token` / `expiry_date` fields. Email
// is not available at capture — the CLI never asks for it.
impl Provider for QwenCodeProvider {
    fn icon_png16(&self) -> Option<&'static [u8]> {
        Some(include_bytes!("../../../assets/icons/16/qwen-code.png").as_slice())
    }

    fn provider_id(&self) -> &'static str {
        "qwen-code"
    }

    fn display_name(&self) -> &'static str {
        "Qwen Code"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_usage: false,
            supports_switching: false,
            supports_launch: false,
            supports_remove: true,
            supports_email_capture: false,
            secret_backend: SecretBackend::File,
            capture_mode: CaptureMode::CredsOnDisk,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_and_capabilities_are_locked() {
        let p = QwenCodeProvider;
        assert_eq!(p.provider_id(), "qwen-code");
        assert_eq!(p.display_name(), "Qwen Code");
        let caps = p.capabilities();
        assert!(!caps.supports_usage);
        assert!(!caps.supports_switching);
        assert!(!caps.supports_email_capture);
        assert_eq!(caps.secret_backend, SecretBackend::File);
        assert_eq!(caps.capture_mode, CaptureMode::CredsOnDisk);
    }

    #[test]
    fn capture_returns_none_placeholder() {
        assert!(QwenCodeProvider.login_capture().is_none());
    }
}
