//! Claude provider — first real `Provider` implementation.
//!
//! This module ports the existing Claude-specific logic that today lives as
//! free functions in `oauth`, `usage`, `crate::store`, and `crate::main`,
//! wrapping it behind the `Provider` trait so later phases can route through
//! `providers::get("claude")` uniformly.
//!
//! The CLI and menubar still call the free functions in `oauth` / `usage`
//! (re-exported at the crate root for backwards compatibility with `main.rs`);
//! deletion of that call path happens in a later phase.
//!
//! All existing tests keep passing because nothing here is on the pre-existing
//! call graph; the only new callers are the trait-level unit tests below.

// The trait implementation is only reachable through the registry, which is
// not yet wired into any command handler. Silence dead-code warnings until
// later phases start routing through `providers::get`.

pub(crate) mod config;
pub(crate) mod context;
mod identity;
mod legacy;
pub(crate) mod oauth;
mod prepaid;
pub(crate) mod usage;

use std::process::ExitStatus;

use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::Value;

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// This provider's slug.
pub(crate) const CLAUDE_SLUG: &str = "claude";

use crate::providers::trait_def::{
    AccountKey, Capabilities, CaptureMode, CapturedAccount, CredentialFreshness, IdentitySnapshot,
    LaunchMode, LoginSpec, PResult, Provider, ProviderError, SecretBackend, TokenGrant,
    TokenRequestStyle, UsageSnapshot, UsageWindow,
};
use crate::providers::ActiveSlot;
use crate::providers::CredentialSync;
use crate::providers::Launcher;
use crate::providers::LoginCapture;
use crate::providers::LoginFlow;
use crate::providers::PlanCheck;
use crate::providers::TokenLifecycle;
use crate::providers::UsageSource;

/// Read/write timeout applied to every outbound HTTP call this provider
/// makes. The default `ureq::Agent` only bounds the TCP *connect* (30s); a
/// server or proxy that accepts the connection but then stalls mid-response
/// (or mid-request-write) would otherwise hang `menubar::poller::poll_loop`'s
/// network thread forever with no diagnostics. 15s is generous for a
/// legitimate slow response but tight enough to fail fast and let the next
/// poll tick retry.
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

static HTTP_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

/// Shared `ureq::Agent` for every Claude HTTP call site (token refresh, usage
/// fetch, profile fetch), built once with [`HTTP_TIMEOUT`] applied to both
/// read and write.
pub(crate) fn http_agent() -> &'static ureq::Agent {
    HTTP_AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_read(HTTP_TIMEOUT)
            .timeout_write(HTTP_TIMEOUT)
            .build()
    })
}

/// Keychain generic-password service Claude Code writes to. Duplicated from
/// `main.rs` so this module has no dependency on the legacy CLI internals;
/// the two constants MUST stay in lock-step until the legacy path is deleted.
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

/// Serializes access to the shared active-identity keychain/file slot
/// (`mirror_rotated_token` writes, `read_active_slot` reads) across threads
/// in this process.
///
/// concurrency-01 (v0.5.1 audit): nothing previously stopped the periodic
/// poll thread's `run_cycle` and a user-triggered "Refresh usage now"
/// `run_cycle` from both landing in `main.rs::mirror_inactive_rotation` for
/// the same inactive account at the same time, when that account's email
/// happens to match Claude Code's own active identity. Without a lock here,
/// two `security delete-generic-password` + `add-generic-password` pairs (or
/// two atomic file writes, off-macOS) interleave on the exact same
/// (service, account) slot: the last `add` wins non-deterministically and
/// can clobber a still-valid grant with one already invalidated by the
/// loser's own refresh POST, and a third reader can transiently observe the
/// slot empty in the delete-to-add gap. Taking this mutex around every
/// write AND read of that slot closes the window for in-process races
/// (multiple usagio threads); it cannot exclude a genuinely separate
/// process (the real `claude` CLI) from writing the same slot concurrently —
/// that residual race is accepted and documented the same way the Codex
/// `auth.json` CAS gap is (see `codex::oauth::active_refresh_cas`).
static ACTIVE_SLOT_LOCK: Mutex<()> = Mutex::new(());

/// Constructor called from `providers::build()` behind the `claude` feature.
pub(crate) fn new() -> Box<dyn Provider> {
    Box::new(ClaudeProvider)
}

pub(crate) struct ClaudeProvider;

impl Provider for ClaudeProvider {
    fn context_source(&self) -> Option<&dyn crate::providers::ContextSource> {
        Some(self)
    }

    fn icon_png16(&self) -> Option<&'static [u8]> {
        Some(include_bytes!("../../../assets/icons/16/claude-code.png").as_slice())
    }

    fn cli_login_hint(&self) -> Option<&'static str> {
        Some("claude /login")
    }

    fn env_override_var(&self) -> Option<&'static str> {
        Some("CLAUDE_CODE_OAUTH_TOKEN")
    }

    fn plan_label(&self, account: &crate::store::ProviderAccount) -> Option<String> {
        identity::plan_label_for(account)
    }

    fn adopt_legacy_state(
        &self,
        root: &Value,
    ) -> Option<crate::providers::trait_def::LegacyAccounts> {
        legacy::adopt(root)
    }

    fn identity_refresh(&self) -> Option<&dyn crate::providers::trait_def::IdentityRefresh> {
        Some(self)
    }

    fn reset_claim(&self) -> Option<&dyn crate::providers::trait_def::ResetClaim> {
        Some(self)
    }

    fn provider_id(&self) -> &'static str {
        CLAUDE_SLUG
    }

    fn display_name(&self) -> &'static str {
        "Claude"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_usage: true,
            supports_switching: true,
            supports_launch: true,
            supports_remove: true,
            supports_email_capture: true,
            secret_backend: SecretBackend::Keychain,
            capture_mode: CaptureMode::CredsOnDisk,
        }
    }

    fn window_order(&self) -> &'static [&'static str] {
        &["session", "weekly"]
    }

    fn login_capture(&self) -> Option<&dyn LoginCapture> {
        Some(self)
    }

    fn login_flow(&self) -> Option<&dyn LoginFlow> {
        Some(self)
    }

    fn token_lifecycle(&self) -> Option<&dyn TokenLifecycle> {
        Some(self)
    }

    fn usage_source(&self) -> Option<&dyn UsageSource> {
        Some(self)
    }

    fn plan_check(&self) -> Option<&dyn PlanCheck> {
        Some(self)
    }

    fn active_slot(&self) -> Option<&dyn ActiveSlot> {
        Some(self)
    }

    fn launcher(&self) -> Option<&dyn Launcher> {
        Some(self)
    }

    fn credential_sync(&self) -> Option<&dyn CredentialSync> {
        Some(self)
    }
}

impl LoginCapture for ClaudeProvider {
    // --- Capture / listing --------------------------------------------------

    fn capture_current_login(&self) -> PResult<Option<CapturedAccount>> {
        let Some(blob) = active_slot_read()? else {
            return Ok(None);
        };
        let (access, refresh, expires_at) = parse_claude_blob(&blob)?;

        // Snapshot the identity Claude Code stores alongside the keychain
        // token in ~/.claude.json (used to fully restore an account on a
        // later switch — the token alone doesn't set who is signed in).
        // One strict read: a torn/unparseable file fails (retryable) instead
        // of silently yielding an identity-less capture.
        let (oauth_account, user_id) = read_claude_identity_strict()?;

        // Resolve the email: profile endpoint if online, else fall back to
        // the identity we just read from ~/.claude.json.
        let profile_email = usage::fetch_email(&access);
        ensure_identity_matches_token(profile_email.as_deref(), oauth_account.as_ref())?;
        if profile_email.is_none() {
            ensure_unverified_capture_is_safe(&refresh, oauth_account.as_ref())?;
        }
        let email = profile_email.or_else(|| {
            oauth_account
                .as_ref()
                .and_then(|o| o.get("emailAddress"))
                .and_then(|x| x.as_str())
                .map(String::from)
        });
        let uuid = oauth_account
            .as_ref()
            .and_then(|o| o.get("accountUuid"))
            .and_then(|x| x.as_str())
            .map(String::from);
        let display_name = oauth_account
            .as_ref()
            .and_then(|o| o.get("displayName"))
            .and_then(|x| x.as_str())
            .map(String::from);

        // Pack both the vendor oauthAccount blob and the userID into one
        // native_blob so `write_active_account` can fully restore
        // ~/.claude.json without needing state fields the trait doesn't
        // expose. The `oauthAccount` field mirrors Claude Code's own shape.
        let native_blob = serde_json::json!({
            "oauthAccount": oauth_account.unwrap_or(Value::Null),
            "userID": user_id,
        });

        let identity = IdentitySnapshot {
            email,
            uuid,
            display_name,
            native_blob,
        };
        let tokens = TokenGrant {
            access,
            refresh: Some(refresh),
            expires_in_secs: expires_in_secs_from_epoch_millis(expires_at),
        };
        Ok(Some(CapturedAccount {
            identity,
            secret_blob: blob,
            tokens,
        }))
    }
}

impl LoginFlow for ClaudeProvider {
    /// claude.ai keeps its session in the same store as the sign-in, so this
    /// opens signed in.
    fn account_page_url(&self) -> Option<&'static str> {
        Some("https://claude.ai/settings/usage")
    }

    /// Claude Code's own `/login` (claude.ai account), run by usagio.
    fn login_spec(&self) -> LoginSpec {
        LoginSpec {
            authorize_url: config::AUTHORIZE_URL,
            token_url: config::TOKEN_URL,
            client_id: config::CLIENT_ID,
            scopes: config::LOGIN_SCOPES,
            redirect_port: None,
            fallback_redirect_port: None,
            redirect_host: "localhost",
            redirect_path: "/callback",
            extra_authorize_params: &[("code", "true")],
            login_hint_param: Some("login_hint"),
            token_request: TokenRequestStyle::Json {
                include_state: true,
            },
        }
    }

    fn complete_login(&self, token_response: &Value) -> PResult<CapturedAccount> {
        let access = token_response
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::Other("sign-in returned no access token".into()))?;
        let profile = usage::fetch_profile_retrying(access, &usage::SIGN_IN_PROFILE_RETRY_DELAYS)
            .ok_or_else(|| {
            ProviderError::Other("couldn't read the signed-in account's profile".into())
        })?;
        login_capture(
            token_response,
            &profile,
            chrono::Utc::now().timestamp_millis(),
        )
    }
}

impl TokenLifecycle for ClaudeProvider {
    /// Claude's refresh grant is also a plain, programmatic HTTPS POST (see
    /// `oauth::refresh`) — `main.rs::active_refresh_cas` has driven a
    /// compare-and-swap on the ACTIVE account's keychain slot since v0.4.0,
    /// it just didn't previously go through this trait method to decide
    /// whether to run. `main.rs`'s poll cycle now checks
    /// `supports_active_refresh()` before invoking that CAS for ANY
    /// provider (Claude included), so this must stay `true` to keep today's
    /// behavior — see the call site's doc comment.
    fn supports_active_refresh(&self) -> bool {
        true
    }

    fn login_expires_at_ms(&self, blob: &str) -> Option<i64> {
        serde_json::from_str::<Value>(blob)
            .ok()?
            .get("claudeAiOauth")?
            .get("refreshTokenExpiresAt")?
            .as_i64()
    }

    // --- Token lifecycle ----------------------------------------------------

    fn parse_stored_blob(&self, blob: &str) -> PResult<TokenGrant> {
        let (access, refresh, expires_at) = parse_claude_blob(blob)?;
        Ok(TokenGrant {
            access,
            refresh: Some(refresh),
            expires_in_secs: expires_in_secs_from_epoch_millis(expires_at),
        })
    }

    fn patch_stored_blob(&self, blob: &str, grant: &TokenGrant) -> PResult<String> {
        let mut v: Value = serde_json::from_str(blob).map_err(|e| {
            ProviderError::Other(format!(
                "Claude credential (keychain or credentials file) is not valid JSON: {e}"
            ))
        })?;
        let obj = v
            .get_mut("claudeAiOauth")
            .and_then(|x| x.as_object_mut())
            .ok_or_else(|| {
                ProviderError::Other(
                    "Claude credential has no claudeAiOauth object (not a claude.ai login)".into(),
                )
            })?;
        let now_ms = Utc::now().timestamp_millis();
        let expires_at = now_ms.saturating_add(grant.expires_in_secs.saturating_mul(1000));
        obj.insert("accessToken".into(), Value::String(grant.access.clone()));
        // Preserve the existing refresh token if the server didn't rotate a
        // fresh one — mirrors `oauth::refresh`'s RFC 6749 §6 behaviour.
        if let Some(rt) = grant.refresh.as_ref() {
            obj.insert("refreshToken".into(), Value::String(rt.clone()));
        }
        obj.insert("expiresAt".into(), Value::from(expires_at));
        Ok(v.to_string())
    }

    fn refresh_token(&self, refresh: &str) -> PResult<TokenGrant> {
        Ok(oauth::refresh_grant(refresh)?.grant)
    }

    /// Spend the grant and patch the stored blob, recording the login's own
    /// new expiry (`refreshTokenExpiresAt`) when the server states it.
    fn refresh_credential(&self, blob: &str, refresh: &str) -> PResult<(TokenGrant, String)> {
        let r = oauth::refresh_grant(refresh)?;
        let mut v: Value = serde_json::from_str(&self.patch_stored_blob(blob, &r.grant)?)
            .map_err(|e| ProviderError::Other(format!("patched Claude credential: {e}")))?;
        if let (Some(secs), Some(o)) = (
            r.refresh_token_expires_in,
            v.get_mut("claudeAiOauth").and_then(|o| o.as_object_mut()),
        ) {
            let at = Utc::now()
                .timestamp_millis()
                .saturating_add(secs.saturating_mul(1000));
            o.insert("refreshTokenExpiresAt".into(), Value::from(at));
        }
        Ok((r.grant, v.to_string()))
    }
}

impl UsageSource for ClaudeProvider {
    // --- Usage --------------------------------------------------------------

    fn fetch_usage(&self, access_token: &str) -> PResult<UsageSnapshot> {
        let u = usage::fetch(access_token).map_err(map_usage_error)?;
        let mut windows: Vec<UsageWindow> = Vec::new();
        if let Some(w) = &u.five_hour {
            windows.push(claude_window("session", "5h", w));
        }
        if let Some(w) = &u.seven_day {
            windows.push(claude_window("weekly", "7d", w));
        }
        Ok(UsageSnapshot {
            windows,
            fetched_at: Utc::now(),
            // Claude's usage response carries no plan; see `check_plan`.
            plan: None,
            reported: usage::reported_usage(&u),
        })
    }

    /// The `/usage` reading plus the org's prepaid wallet balance, which
    /// `/usage` leaves null.
    fn fetch_account_usage(
        &self,
        access_token: &str,
        account: &crate::store::ProviderAccount,
    ) -> PResult<UsageSnapshot> {
        let mut snap = self.fetch_usage(access_token)?;
        let mut acct = account.clone();
        acct.access_token = access_token.to_string();
        prepaid::attach(&mut snap.reported, &acct);
        Ok(snap)
    }
}

impl crate::providers::trait_def::ResetClaim for ClaudeProvider {
    fn claim_reset(
        &self,
        access_token: &str,
        _account: &crate::store::ProviderAccount,
        grant_id: &str,
    ) -> Result<crate::providers::trait_def::ClaimOutcome, String> {
        // The org id comes from a fresh profile read, not the stored identity,
        // so a claim always targets the org the token belongs to now.
        let profile = usage::fetch_profile(access_token)
            .ok_or("could not read account profile (for organization id)")?;
        let org = usage::org_uuid_from_profile(&profile)
            .ok_or("account profile has no organization id")?;
        usage::claim_reset(access_token, &org, grant_id).map_err(|e| e.to_string())
    }
}

impl PlanCheck for ClaudeProvider {
    fn check_plan(&self, access_token: &str) -> Option<crate::providers::trait_def::PlanStatus> {
        usage::plan_status_from_profile(&usage::fetch_profile(access_token)?)
    }
}

impl ActiveSlot for ClaudeProvider {
    // --- Switching ----------------------------------------------------------

    fn write_active_account(&self, blob: &str, identity: &IdentitySnapshot) -> PResult<()> {
        // Sanity: refuse a non-Claude blob rather than corrupt the keychain.
        parse_claude_blob(blob)?;

        // Unpack the paired {oauthAccount, userID} we stashed at capture time.
        // Both fields are optional; missing ones fall through to the same
        // remove-key semantics the legacy path uses.
        let oauth_account = identity
            .native_blob
            .get("oauthAccount")
            .cloned()
            .filter(|x| !x.is_null());
        let user_id = identity
            .native_blob
            .get("userID")
            .and_then(|x| x.as_str())
            .map(String::from);

        let oauth_account = oauth_account.ok_or_else(|| {
            ProviderError::Other(
                "identity native_blob has no oauthAccount object; recapture the account".into(),
            )
        })?;

        // ~/.claude.json identity first, keychain last (the flaky commit
        // point). If the keychain write fails, roll ~/.claude.json back.
        let prior = read_claude_json_raw();
        write_claude_identity(&oauth_account, user_id.as_deref())
            .map_err(|e| ProviderError::Other(e.to_string()))?;
        if let Err(e) = active_slot_write(blob) {
            if let Some((bytes, mode)) = &prior {
                if let Err(re) = rollback_claude_identity(bytes, *mode) {
                    crate::logging::log(&format!(
                        "event=switch provider=claude slot_written=err:{e} rollback=err:{re}"
                    ));
                    return Err(ProviderError::Other(format!(
                        "{e}; rolling back ~/.claude.json failed too ({re}); it may now point \
                         at the new account while the credential slot holds the old one"
                    )));
                }
            }
            return Err(e);
        }
        Ok(())
    }

    fn read_active_identity(&self) -> PResult<Option<IdentitySnapshot>> {
        // Strict: a missing file is "no identity", but an unreadable or
        // unparseable one is an error callers can report.
        let (oauth_account, user_id) = read_claude_identity_strict()?;
        let Some(oa) = oauth_account else {
            return Ok(None);
        };
        let email = oa
            .get("emailAddress")
            .and_then(|x| x.as_str())
            .map(String::from);
        let uuid = oa
            .get("accountUuid")
            .and_then(|x| x.as_str())
            .map(String::from);
        let display_name = oa
            .get("displayName")
            .and_then(|x| x.as_str())
            .map(String::from);
        let native_blob = serde_json::json!({
            "oauthAccount": oa,
            "userID": user_id,
        });
        Ok(Some(IdentitySnapshot {
            email,
            uuid,
            display_name,
            native_blob,
        }))
    }

    /// Mirror a rotated blob (from an INACTIVE-account refresh) to wherever
    /// Claude Code actually reads its credentials from on this OS. Claude
    /// Code only uses the OS keychain on macOS (via the `security` CLI,
    /// hence `keychain_write` routing through `Platform::secrets()` with the
    /// exact service name Claude Code itself uses, see `keychain_service`); on
    /// Linux and Windows it reads a plaintext
    /// `~/.claude/.credentials.json` (`%USERPROFILE%\.claude\.credentials.json`
    /// on Windows, or under `CLAUDE_CONFIG_DIR`) instead. Branch on `Platform::os_display_name()` (a
    /// runtime check through the trait) rather than `cfg(target_os)`, per the
    /// strict-cfg rule that OS forks outside `src/platform/` must route
    /// through `Platform`.
    ///
    /// Overridden (rather than inheriting the `ActiveSlot` default) because
    /// the default routes through `write_active_account`, which requires a full
    /// `IdentitySnapshot` to rebuild `~/.claude.json` too — but mirroring a
    /// rotated token must NOT touch identity at all, only the token bytes.
    fn mirror_rotated_token(&self, blob: &str) -> PResult<()> {
        parse_claude_blob(blob)?;
        let to = if slot_is_keychain() {
            format!("keychain:{}", keychain_service())
        } else {
            claude_credentials_json_path().map_or_else(
                || "file:<no HOME>".to_string(),
                |p| format!("file:{}", p.display()),
            )
        };
        let result = active_slot_write(blob);
        // The blob is claudeAiOauth-only (no identity); the caller logs the
        // account (see `mirror_inactive_rotation`).
        crate::logging::log(&format!(
            "event=mirror provider={} to={to} result={}",
            self.provider_id(),
            match &result {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("err:{e}"),
            }
        ));
        result
    }

    /// Read half of the active-account CAS refresh (see the trait doc). Reads
    /// the exact same slot `mirror_rotated_token` writes: macOS keychain, or
    /// the plaintext credentials file on Linux/Windows.
    fn read_active_slot(&self) -> PResult<Option<String>> {
        active_slot_read()
    }
}

impl Launcher for ClaudeProvider {
    fn launch_client(&self, mode: LaunchMode) -> PResult<ExitStatus> {
        let mut cmd = std::process::Command::new("claude");
        if matches!(mode, LaunchMode::Continue) {
            cmd.arg("--continue");
        }
        cmd.status().map_err(ProviderError::Io)
    }
}

impl CredentialSync for ClaudeProvider {
    // --- Credential sync ---------------------------------------------------

    fn credential_paths(&self) -> Vec<PathBuf> {
        // `~/.claude.json` is deliberately not listed: it holds identity
        // only (no tokens), is often several MB, and every sync pass would
        // parse it three times for no possible absorb.
        claude_credentials_json_path().into_iter().collect()
    }

    /// Extract an AccountKey from either shape Claude writes on disk:
    ///
    /// - `~/.claude.json` has `oauthAccount.emailAddress` at the top level.
    /// - `~/.claude/.credentials.json` is normally just the keychain shape
    ///   (`claudeAiOauth.{accessToken,...}`) with NO identity; such a blob is
    ///   identified on demand by `identify_credential_online`.
    ///
    /// Emails are lowercased inside `AccountKey::new` so a case shift on
    /// disk can't create a phantom second account.
    fn identify_credential(&self, blob: &str) -> Option<AccountKey> {
        let v: Value = serde_json::from_str(blob).ok()?;
        let email = extract_claude_email(&v);
        email.map(|e| AccountKey::new(self.provider_id(), e))
    }

    /// A real `.credentials.json` carries tokens but no identity. Place it by
    /// asking the profile endpoint who the access token belongs to (one
    /// request; only reached from the invalid_grant last-chance fallback).
    fn identify_credential_online(&self, blob: &str) -> Option<AccountKey> {
        identify_via_profile(self.provider_id(), blob, usage::fetch_email)
    }

    fn credential_freshness(&self, blob: &str) -> CredentialFreshness {
        let Ok(v) = serde_json::from_str::<Value>(blob) else {
            return CredentialFreshness::Invalid;
        };
        // Both shapes expose expiresAt under claudeAiOauth. If neither is
        // present the blob is a bare identity file (~/.claude.json without
        // the keychain fields); we treat that as Unknown.
        let expires_at_ms = v
            .get("claudeAiOauth")
            .and_then(|o| o.get("expiresAt"))
            .and_then(|x| x.as_i64());
        let Some(expires_at_ms) = expires_at_ms else {
            return CredentialFreshness::Unknown;
        };
        let now_ms = Utc::now().timestamp_millis();
        let remaining_ms = expires_at_ms.saturating_sub(now_ms);
        if remaining_ms <= 0 {
            CredentialFreshness::Expired
        } else if remaining_ms < crate::credentials::REFRESH_SKEW_SECS * 1000 {
            CredentialFreshness::ExpiresIn(Duration::from_millis(remaining_ms as u64))
        } else {
            CredentialFreshness::Fresh
        }
    }

    /// Absorb a rotated Claude credential into the state.json slot for
    /// `account`. Fails cleanly if the blob isn't a Claude credential (no
    /// `claudeAiOauth` object) — we do not want a mis-identified blob to
    /// clobber a working slot.
    fn absorb_credential(&self, account: &AccountKey, blob: &str) -> PResult<()> {
        if account.provider != self.provider_id() {
            return Ok(()); // not ours
        }
        // Require a real Claude token blob before touching state. A bare
        // ~/.claude.json (identity-only) has no tokens and would zero out
        // the slot's access_token if we naively persisted it.
        let (access, refresh, expires_at) = match parse_claude_blob(blob) {
            Ok(t) => t,
            Err(_) => return Ok(()),
        };
        if refresh.is_empty() {
            return Ok(()); // never wipe the stored grant
        }
        let expires_at = expires_at / 1000;
        let blob_owned = blob.to_string();
        crate::credentials::with_state_lock_absorb(|st| {
            if let Some(a) = st.find_provider_account_mut(self.provider_id(), &account.key) {
                // Only overwrite if the incoming blob is at least as new; the
                // caller's read may race with a concurrent refresh.
                if expires_at >= a.expires_at {
                    a.secret_blob = carry_login_expiry(&a.secret_blob, &blob_owned);
                    a.access_token = access;
                    a.refresh_token = refresh;
                    a.expires_at = expires_at;
                    a.needs_relogin = false;
                }
            }
            Ok(())
        })
    }
}

/// Identify a tokens-only blob via `fetch_email(accessToken)`. Blobs without
/// an access token (e.g. `~/.claude.json`) make no request.
fn identify_via_profile(
    provider: &'static str,
    blob: &str,
    fetch_email: impl FnOnce(&str) -> Option<String>,
) -> Option<AccountKey> {
    let v: Value = serde_json::from_str(blob).ok()?;
    let access = v
        .get("claudeAiOauth")?
        .get("accessToken")?
        .as_str()
        .filter(|a| !a.is_empty())?;
    fetch_email(access).map(|e| AccountKey::new(provider, e))
}

/// Reach into a JSON blob and pull the Claude account email from wherever
/// Claude decided to put it. Pure so the tests can hit both shapes without
/// touching disk.
fn extract_claude_email(v: &Value) -> Option<String> {
    // Top-level oauthAccount (identity file / capture blob shape).
    if let Some(e) = v
        .get("oauthAccount")
        .and_then(|o| o.get("emailAddress"))
        .and_then(|x| x.as_str())
    {
        return Some(e.to_string());
    }
    // Nested under claudeAiOauth (some rewrites put the identity here).
    if let Some(e) = v
        .get("claudeAiOauth")
        .and_then(|o| o.get("oauthAccount"))
        .and_then(|o| o.get("emailAddress"))
        .and_then(|x| x.as_str())
    {
        return Some(e.to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// Shared helpers (duplicated from main.rs / store.rs / usage.rs so this
// module is self-contained until the legacy free-function path is deleted).
// ---------------------------------------------------------------------------

/// Decode a Claude keychain blob (`{"claudeAiOauth": {...}}`) into
/// `(access_token, refresh_token, expires_at_epoch_millis)`.
/// Build the keychain credential + identity Claude Code itself would store
/// after `/login`, from the token response and the account's profile. Pure.
fn login_capture(tok: &Value, profile: &Value, now_ms: i64) -> PResult<CapturedAccount> {
    let field = |k: &str| tok.get(k).and_then(Value::as_str);
    let missing = |what: &str| ProviderError::Other(format!("sign-in returned no {what}"));
    let access = field("access_token").ok_or_else(|| missing("access token"))?;
    let refresh = field("refresh_token").ok_or_else(|| missing("refresh token"))?;
    let expires_in = tok
        .get("expires_in")
        .and_then(Value::as_i64)
        .ok_or_else(|| missing("token lifetime"))?;
    let oauth_account = usage::oauth_account_from_profile(profile)
        .ok_or_else(|| ProviderError::Other("the profile has no account".into()))?;
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(String::from);
    let email = str_of(&oauth_account, "emailAddress")
        .ok_or_else(|| ProviderError::Other("the profile has no email".into()))?;
    let org = profile.get("organization").cloned().unwrap_or(Value::Null);
    let scopes: Vec<&str> = match field("scope") {
        Some(s) => s.split_whitespace().collect(),
        None => config::LOGIN_SCOPES.to_vec(),
    };
    let mut oauth = serde_json::json!({
        "accessToken": access,
        "refreshToken": refresh,
        "expiresAt": now_ms.saturating_add(expires_in.saturating_mul(1000)),
        "scopes": scopes,
        "subscriptionType": subscription_type(str_of(&org, "organization_type").as_deref()),
        "rateLimitTier": org.get("rate_limit_tier").cloned().unwrap_or(Value::Null),
    });
    if let Some(secs) = tok.get("refresh_token_expires_in").and_then(Value::as_i64) {
        oauth["refreshTokenExpiresAt"] = now_ms.saturating_add(secs.saturating_mul(1000)).into();
    }
    Ok(CapturedAccount {
        identity: IdentitySnapshot {
            email: Some(email),
            uuid: str_of(&oauth_account, "accountUuid"),
            display_name: str_of(&oauth_account, "displayName"),
            native_blob: serde_json::json!({ "oauthAccount": oauth_account, "userID": null }),
        },
        secret_blob: serde_json::json!({ "claudeAiOauth": oauth }).to_string(),
        tokens: TokenGrant {
            access: access.to_string(),
            refresh: Some(refresh.to_string()),
            expires_in_secs: expires_in,
        },
    })
}

/// Claude Code's `subscriptionType` for a profile's organization type.
fn subscription_type(org_type: Option<&str>) -> Value {
    match org_type {
        Some("claude_max") => "max".into(),
        Some("claude_pro") => "pro".into(),
        Some("claude_team") => "team".into(),
        Some("claude_enterprise") => "enterprise".into(),
        _ => Value::Null,
    }
}

fn parse_claude_blob(blob: &str) -> PResult<(String, String, i64)> {
    let v: Value = serde_json::from_str(blob).map_err(|e| {
        ProviderError::Other(format!(
            "Claude credential (keychain or credentials file) is not valid JSON: {e}"
        ))
    })?;
    let o = v.get("claudeAiOauth").ok_or_else(|| {
        ProviderError::Other(
            "Claude credential has no claudeAiOauth object (not a claude.ai login)".into(),
        )
    })?;
    let access = o
        .get("accessToken")
        .and_then(|x| x.as_str())
        .ok_or_else(|| ProviderError::Other("no accessToken in Claude credential".into()))?
        .to_string();
    let refresh = o
        .get("refreshToken")
        .and_then(|x| x.as_str())
        .ok_or_else(|| ProviderError::Other("no refreshToken in Claude credential".into()))?
        .to_string();
    let expires_at = o.get("expiresAt").and_then(|x| x.as_i64()).unwrap_or(0);
    Ok((access, refresh, expires_at))
}

/// `incoming` with the login's own expiry (`refreshTokenExpiresAt`) carried over
/// from `stored` when `incoming` doesn't state one: Claude Code warns "Your
/// login expires in N days" off it, so a rotation must never drop it.
fn carry_login_expiry(stored: &str, incoming: &str) -> String {
    const KEY: &str = "refreshTokenExpiresAt";
    let Ok(mut v) = serde_json::from_str::<Value>(incoming) else {
        return incoming.to_string();
    };
    let has = v
        .get("claudeAiOauth")
        .and_then(|o| o.get(KEY))
        .is_some_and(|x| x.is_i64());
    if has {
        return incoming.to_string();
    }
    let old = serde_json::from_str::<Value>(stored)
        .ok()
        .and_then(|s| s.get("claudeAiOauth")?.get(KEY)?.as_i64());
    match (
        old,
        v.get_mut("claudeAiOauth").and_then(|o| o.as_object_mut()),
    ) {
        (Some(at), Some(o)) => {
            o.insert(KEY.into(), Value::from(at));
            v.to_string()
        }
        _ => incoming.to_string(),
    }
}

/// Convert an absolute expiry (epoch millis, as Claude stores it) into the
/// relative `expires_in_secs` shape the trait uses. Saturating so a corrupt
/// value near i64::MIN reads as "expired" rather than overflowing.
fn expires_in_secs_from_epoch_millis(expires_at: i64) -> i64 {
    let now_ms = Utc::now().timestamp_millis();
    expires_at.saturating_sub(now_ms) / 1000
}

fn claude_window(id: &'static str, label: &'static str, w: &usage::Window) -> UsageWindow {
    UsageWindow {
        id: id.to_string(),
        label: label.to_string(),
        utilization: w.utilization,
        resets_at: w.resets_at.as_deref().and_then(parse_rfc3339_utc),
    }
}

fn parse_rfc3339_utc(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.with_timezone(&Utc))
        .or_else(|| {
            // Fall back to a permissive integer-seconds parse for legacy
            // callers; not exercised by Claude today but harmless.
            s.parse::<i64>()
                .ok()
                .and_then(|secs| Utc.timestamp_opt(secs, 0).single())
        })
}

fn map_usage_error(e: usage::FetchError) -> ProviderError {
    match e {
        usage::FetchError::RateLimited => ProviderError::RateLimited {
            retry_after_secs: None,
        },
        usage::FetchError::Auth => ProviderError::Auth,
        usage::FetchError::Transient(s) => ProviderError::Transient(s),
        usage::FetchError::Forbidden => ProviderError::Other(e.to_string()),
        usage::FetchError::Other(s) => ProviderError::Other(s),
    }
}

// ---- Keychain — delegate to the platform SecretStore ---------------------
//
// The macOS impl uses the `security` CLI to sidestep the Security.framework
// prompt on unsigned binaries; Linux uses secret-service; Windows uses
// Credential Manager. See `crate::platform::macos` for the historical
// rationale.

fn keychain_account() -> String {
    std::env::var("USER").unwrap_or_else(|_| "claude".to_string())
}

/// The keychain service name Claude Code uses for the active config root.
fn keychain_service() -> String {
    let var = |k| crate::paths::path_env_var(k).map(|v| v.to_string_lossy().into_owned());
    keychain_service_for(
        var("CLAUDE_SECURESTORAGE_CONFIG_DIR").as_deref(),
        var("CLAUDE_CONFIG_DIR").as_deref(),
    )
}

/// Claude Code (2.1.318, `qz` in its bundled JS) suffixes the service with
/// `-` + the first 8 hex digits of sha256(NFC(dir)) when a config dir is set:
/// `CLAUDE_SECURESTORAGE_CONFIG_DIR` if defined (empty = no suffix), else
/// `CLAUDE_CONFIG_DIR` as given (no trimming or path normalisation). With
/// neither set the name is the plain `KEYCHAIN_SERVICE`.
fn keychain_service_for(securestorage_dir: Option<&str>, config_dir: Option<&str>) -> String {
    use sha2::Digest;
    let dir = securestorage_dir.or(config_dir).unwrap_or("");
    if dir.is_empty() {
        return KEYCHAIN_SERVICE.to_string();
    }
    let nfc = icu_normalizer::ComposingNormalizerBorrowed::new_nfc().normalize(dir);
    let digest = sha2::Sha256::digest(nfc.as_bytes());
    let hex: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{KEYCHAIN_SERVICE}-{hex}")
}

fn keychain_read() -> Option<String> {
    crate::platform()
        .secrets()
        .get(&keychain_service(), &keychain_account())
        .ok()
        .flatten()
}

fn keychain_write(blob: &str) -> PResult<()> {
    crate::platform()
        .secrets()
        .set(&keychain_service(), &keychain_account(), blob)
        .map_err(|e| ProviderError::Other(format!("{e:#}")))
}

// ---- Active slot: where Claude Code itself reads its login ----------------
//
// Claude Code uses the OS keychain only on macOS; on Linux and Windows it
// reads the plaintext `~/.claude/.credentials.json`. Every read/write of the
// ACTIVE login goes through these two helpers so the slot can never disagree
// with itself. Branches on `Platform::os_display_name()` (not `cfg`) per the
// strict-cfg rule. They take `ACTIVE_SLOT_LOCK` themselves, so callers must
// NOT hold it (it is not re-entrant). `cmd_secrets_selftest` deliberately
// keeps using `platform().secrets()` directly.

fn slot_is_keychain() -> bool {
    crate::platform::current().os_display_name() == "macOS"
}

/// Read the active Claude login blob from the slot Claude Code uses.
pub(crate) fn active_slot_read() -> PResult<Option<String>> {
    // concurrency-01: serialize against in-process writers (see
    // `ACTIVE_SLOT_LOCK`). Recovering a poisoned guard is safe: the lock only
    // orders independent syscalls, it guards no in-memory invariant.
    let _guard = ACTIVE_SLOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if slot_is_keychain() {
        return Ok(keychain_read());
    }
    let path = claude_credentials_json_path()
        .ok_or_else(|| ProviderError::Other("could not resolve HOME".into()))?;
    match std::fs::read_to_string(&path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ProviderError::Io(e)),
    }
}

/// Write the active Claude login blob to the slot Claude Code uses
/// (keychain on macOS, 0600 `~/.claude/.credentials.json` elsewhere).
pub(crate) fn active_slot_write(blob: &str) -> PResult<()> {
    let _guard = ACTIVE_SLOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // The one test seam for a failed slot write, before either backend is
    // touched, so the apply_account rollback is exercised on every OS.
    #[cfg(test)]
    if crate::platform::test_secret_seam::take_set_failure() {
        return Err(ProviderError::Other(
            "injected active-slot write failure".into(),
        ));
    }
    if slot_is_keychain() {
        return keychain_write(blob);
    }
    let path = claude_credentials_json_path()
        .ok_or_else(|| ProviderError::Other("could not resolve HOME".into()))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(ProviderError::Io)?;
    }
    write_bytes_atomic_mode(&path, blob.as_bytes(), 0o600)
}

// ---- ~/.claude.json identity read/write (mirrors main.rs helpers) --------

/// Claude Code's relocatable config root: a non-empty `CLAUDE_CONFIG_DIR`.
pub(crate) fn claude_config_dir_override() -> Option<std::path::PathBuf> {
    crate::paths::path_env_var("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(std::path::PathBuf::from)
}

/// `$CLAUDE_CONFIG_DIR/.claude.json` when that variable is set and
/// non-empty (Claude Code's documented relocation), else `~/.claude.json`.
pub(crate) fn claude_json_path() -> Option<std::path::PathBuf> {
    if let Some(dir) = claude_config_dir_override() {
        return Some(dir.join(".claude.json"));
    }
    Some(crate::paths::user_home()?.join(".claude.json"))
}

/// Where Claude Code writes its plaintext credentials on Linux and Windows
/// (`~/.claude/.credentials.json` / `%USERPROFILE%\.claude\.credentials.json`,
/// or `$CLAUDE_CONFIG_DIR/.credentials.json` when that is set). Not
/// `cfg(target_os)`-gated; only the caller (which checks `os_display_name()`)
/// decides whether to use it. On macOS the keychain service name varies with
/// the config dir instead (see `keychain_service`).
fn claude_credentials_json_path() -> Option<std::path::PathBuf> {
    if let Some(dir) = claude_config_dir_override() {
        return Some(dir.join(".credentials.json"));
    }
    Some(
        crate::paths::user_home()?
            .join(".claude")
            .join(".credentials.json"),
    )
}

fn read_claude_json_raw() -> Option<(Vec<u8>, u32)> {
    let path = claude_json_path()?;
    let bytes = std::fs::read(&path).ok()?;
    let mode = claude_json_mode(&path);
    Some((bytes, mode))
}

#[cfg(unix)]
fn claude_json_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode())
        .unwrap_or(0o600)
}

#[cfg(not(unix))]
fn claude_json_mode(_path: &std::path::Path) -> u32 {
    0o600
}

/// Undo our identity patch without discarding Claude Code's own writes made
/// since the snapshot: re-patch the CURRENT file with the prior
/// `oauthAccount`/`userID`. Falls back to restoring the raw snapshot when the
/// prior file had no identity to patch back (or was unparseable).
pub(crate) fn rollback_claude_identity(prior_bytes: &[u8], mode: u32) -> PResult<()> {
    let prior: Option<Value> = serde_json::from_slice(prior_bytes).ok();
    let oauth = prior
        .as_ref()
        .and_then(|v| v.get("oauthAccount"))
        .filter(|x| !x.is_null());
    if let Some(oauth) = oauth {
        let uid = prior
            .as_ref()
            .and_then(|v| v.get("userID"))
            .and_then(Value::as_str);
        return write_claude_identity(oauth, uid);
    }
    restore_claude_json_raw(prior_bytes, mode)
}

fn restore_claude_json_raw(bytes: &[u8], mode: u32) -> PResult<()> {
    let path = claude_json_path().ok_or_else(|| ProviderError::Other("HOME is not set".into()))?;
    write_bytes_atomic_mode(&path, bytes, mode)
}

fn write_bytes_atomic_mode(path: &std::path::Path, bytes: &[u8], mode: u32) -> PResult<()> {
    let tmp = path.with_extension("json.usagio.tmp");
    if let Err(e) = crate::store::write_private(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(ProviderError::Io(e));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = mode;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(ProviderError::Io(e));
    }
    Ok(())
}

/// Read `(oauthAccount, userID)` from `~/.claude.json` in ONE read. Capture
/// must not store an identity-less account just because the file is mid-write
/// by Claude Code: a file that exists but cannot be read or parsed is a
/// (retryable) error. A missing file is fine: `(None, None)`.
fn read_claude_identity_strict() -> PResult<(Option<Value>, Option<String>)> {
    let Some(path) = claude_json_path() else {
        return Ok((None, None));
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(e) => return Err(ProviderError::Io(e)),
    };
    let v = serde_json::from_slice::<Value>(&bytes).map_err(|e| {
        ProviderError::Other(format!(
            "{} is not valid JSON right now ({e}); try again",
            path.display()
        ))
    })?;
    let oauth = v.get("oauthAccount").cloned().filter(|x| !x.is_null());
    let uid = v.get("userID").and_then(|u| u.as_str()).map(String::from);
    Ok((oauth, uid))
}

/// When the profile endpoint could not confirm whose token this is, the
/// `~/.claude.json` identity is unverified. If an account is already stored
/// under that identity with a DIFFERENT refresh token, capturing could
/// overwrite its real credential with another account's (mid-`/login`), so
/// refuse (retryable) rather than guess. A brand-new identity is allowed.
fn ensure_unverified_capture_is_safe(
    live_refresh: &str,
    oauth_account: Option<&Value>,
) -> PResult<()> {
    let Some(email) = oauth_account
        .and_then(|o| o.get("emailAddress"))
        .and_then(Value::as_str)
    else {
        return Ok(());
    };
    let Ok(st) = crate::store::State::load() else {
        return Ok(());
    };
    match st.find_provider_account(CLAUDE_SLUG, email) {
        Some(a) if a.refresh_token != live_refresh => {
            crate::logging::log(&format!(
                "event=capture provider=claude account={email} result=refused reason=unverified-identity"
            ));
            Err(ProviderError::Other(format!(
                "could not verify which account this token belongs to: the profile lookup failed \
                 (offline, or the live token is expired) and the token differs from the saved \
                 login for {email}; run `claude` once to refresh it, then capture again"
            )))
        }
        _ => Ok(()),
    }
}

/// The token's profile email and `~/.claude.json`'s `oauthAccount` must name
/// the same account, else the capture would pair X's token with Y's identity.
fn ensure_identity_matches_token(
    profile_email: Option<&str>,
    oauth_account: Option<&Value>,
) -> PResult<()> {
    let json_email = oauth_account
        .and_then(|o| o.get("emailAddress"))
        .and_then(Value::as_str);
    match (profile_email, json_email) {
        (Some(p), Some(j)) if !p.eq_ignore_ascii_case(j) => Err(ProviderError::Other(format!(
            "the signed-in token belongs to {p} but ~/.claude.json names {j}; \
             finish signing in as one account, then run capture again"
        ))),
        _ => Ok(()),
    }
}

fn write_claude_identity(oauth_account: &Value, user_id: Option<&str>) -> PResult<()> {
    write_claude_identity_with(oauth_account, user_id, || {})
}

/// Read-modify-write `~/.claude.json`. The Claude CLI rewrites this file
/// continually, so re-read just before committing and redo the patch if the
/// bytes moved (bounded). `before_commit` is a test seam.
pub(crate) fn write_claude_identity_with(
    oauth_account: &Value,
    user_id: Option<&str>,
    mut before_commit: impl FnMut(),
) -> PResult<()> {
    let path = claude_json_path().ok_or_else(|| ProviderError::Other("HOME is not set".into()))?;
    for attempt in 0..3 {
        let bytes = std::fs::read(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ProviderError::Other(format!(
                    "{} does not exist; run `claude` once to create it, then retry",
                    path.display()
                ))
            } else {
                ProviderError::Io(e)
            }
        })?;
        // A torn read (Claude Code rewriting in place) fails to parse; retry
        // within the bound instead of aborting the switch on attempt 0.
        let json = match patch_claude_json(&bytes, oauth_account, user_id) {
            Ok(j) => j,
            Err(_) if attempt < 2 => {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(e) => return Err(e),
        };
        let mode = claude_json_mode(&path);
        before_commit();
        let unchanged = std::fs::read(&path)
            .map(|now| now == bytes)
            .unwrap_or(false);
        if unchanged || attempt == 2 {
            return write_bytes_atomic_mode(&path, &json, mode);
        }
    }
    unreachable!("loop returns on the last attempt")
}

fn patch_claude_json(
    bytes: &[u8],
    oauth_account: &Value,
    user_id: Option<&str>,
) -> PResult<Vec<u8>> {
    let mut v: Value = serde_json::from_slice(bytes)
        .map_err(|e| ProviderError::Other(format!("parsing ~/.claude.json: {e}")))?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| ProviderError::Other("~/.claude.json is not a JSON object".into()))?;
    obj.insert("oauthAccount".into(), oauth_account.clone());
    match user_id {
        Some(uid) => {
            obj.insert("userID".into(), Value::String(uid.to_string()));
        }
        None => {
            obj.remove("userID");
        }
    }
    obj.remove("cachedUsageUtilization");
    serde_json::to_vec_pretty(&v)
        .map_err(|e| ProviderError::Other(format!("serializing ~/.claude.json: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_capture_builds_the_credential_claude_code_would_store() {
        let tok = serde_json::json!({
            "access_token": "sk-ant-oat01-new",
            "refresh_token": "sk-ant-ort01-new",
            "expires_in": 28_800,
            "refresh_token_expires_in": 2_419_200,
            "scope": "user:profile user:inference",
        });
        let profile = serde_json::json!({
            "account": { "uuid": "acct-1", "email": "dev@example.com", "display_name": "Dev" },
            "organization": {
                "uuid": "org-1",
                "organization_type": "claude_max",
                "rate_limit_tier": "default_claude_max_20x",
            },
        });
        let now = 1_000_000_000_000;
        let c = login_capture(&tok, &profile, now).unwrap();
        assert_eq!(c.identity.email.as_deref(), Some("dev@example.com"));
        assert_eq!(c.identity.uuid.as_deref(), Some("acct-1"));
        assert_eq!(
            c.identity.native_blob["oauthAccount"]["emailAddress"],
            "dev@example.com"
        );
        let blob: Value = serde_json::from_str(&c.secret_blob).unwrap();
        let o = &blob["claudeAiOauth"];
        assert_eq!(o["accessToken"], "sk-ant-oat01-new");
        assert_eq!(o["refreshToken"], "sk-ant-ort01-new");
        assert_eq!(o["expiresAt"], now + 28_800_000);
        assert_eq!(o["refreshTokenExpiresAt"], now + 2_419_200_000);
        assert_eq!(
            o["scopes"],
            serde_json::json!(["user:profile", "user:inference"])
        );
        assert_eq!(o["subscriptionType"], "max");
        assert_eq!(o["rateLimitTier"], "default_claude_max_20x");
        // The stored blob round-trips through the normal parser.
        assert_eq!(
            parse_claude_blob(&c.secret_blob).unwrap().0,
            "sk-ant-oat01-new"
        );
    }

    #[test]
    fn login_capture_rejects_a_response_without_tokens() {
        let profile = serde_json::json!({ "account": { "email": "dev@example.com" } });
        let tok = serde_json::json!({ "access_token": "a", "expires_in": 1 });
        assert!(
            login_capture(&tok, &profile, 0).is_err(),
            "no refresh token"
        );
        let tok = serde_json::json!({ "access_token": "a", "refresh_token": "r", "expires_in": 1 });
        assert!(
            login_capture(&tok, &serde_json::json!({}), 0).is_err(),
            "no account"
        );
    }

    #[test]
    fn claude_publishes_its_login_spec() {
        let spec = ClaudeProvider
            .login_flow()
            .expect("claude can renew")
            .login_spec();
        assert_eq!(spec.client_id, config::CLIENT_ID);
        assert_eq!(spec.token_url, config::TOKEN_URL);
        assert_eq!(spec.redirect_path, "/callback");
        assert!(spec.scopes.contains(&"user:inference"));
    }

    #[test]
    fn identity_and_capabilities_are_locked() {
        let p = ClaudeProvider;
        assert_eq!(p.provider_id(), "claude");
        assert_eq!(p.display_name(), "Claude");
        let caps = p.capabilities();
        assert!(caps.supports_usage);
        assert!(caps.supports_switching);
        assert!(caps.supports_launch);
        assert!(caps.supports_remove);
        assert!(caps.supports_email_capture);
        assert_eq!(caps.secret_backend, SecretBackend::Keychain);
        assert_eq!(caps.capture_mode, CaptureMode::CredsOnDisk);
        assert_eq!(p.window_order(), &["session", "weekly"]);
    }

    #[test]
    fn parse_stored_blob_extracts_tokens() {
        let blob = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "at",
                "refreshToken": "rt",
                "expiresAt": Utc::now().timestamp_millis() + 3_600_000,
            }
        })
        .to_string();
        let g = ClaudeProvider.parse_stored_blob(&blob).unwrap();
        assert_eq!(g.access, "at");
        assert_eq!(g.refresh.as_deref(), Some("rt"));
        assert!(g.expires_in_secs > 3500 && g.expires_in_secs <= 3600);
    }

    #[test]
    fn parse_stored_blob_rejects_non_claude_json() {
        assert!(matches!(
            ClaudeProvider.parse_stored_blob("{}"),
            Err(ProviderError::Other(_))
        ));
    }

    #[test]
    fn patch_stored_blob_updates_all_three_fields() {
        let blob = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "old",
                "refreshToken": "old-rt",
                "expiresAt": 0i64,
            }
        })
        .to_string();
        let grant = TokenGrant {
            access: "new".into(),
            refresh: Some("new-rt".into()),
            expires_in_secs: 1800,
        };
        let out = ClaudeProvider.patch_stored_blob(&blob, &grant).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let o = v.get("claudeAiOauth").unwrap();
        assert_eq!(o.get("accessToken").and_then(|x| x.as_str()), Some("new"));
        assert_eq!(
            o.get("refreshToken").and_then(|x| x.as_str()),
            Some("new-rt")
        );
        let expires_at = o.get("expiresAt").and_then(|x| x.as_i64()).unwrap();
        let now_ms = Utc::now().timestamp_millis();
        // ~30 minutes from now, allowing a generous window for slow CI.
        assert!(expires_at >= now_ms + 1_700_000 && expires_at <= now_ms + 1_900_000);
    }

    #[test]
    fn identify_credential_from_identity_json_shape() {
        // ~/.claude.json has oauthAccount at the top level. lowercased.
        let blob = serde_json::json!({
            "oauthAccount": { "emailAddress": "Alice@Example.com" }
        })
        .to_string();
        let k = ClaudeProvider.identify_credential(&blob).unwrap();
        assert_eq!(k.provider, "claude");
        assert_eq!(k.key, "alice@example.com");
    }

    #[test]
    fn identify_credential_from_credentials_json_shape() {
        // The credentials-file shape nests oauthAccount under claudeAiOauth.
        let blob = serde_json::json!({
            "claudeAiOauth": {
                "oauthAccount": { "emailAddress": "bob@example.com" }
            }
        })
        .to_string();
        let k = ClaudeProvider.identify_credential(&blob).unwrap();
        assert_eq!(k.key, "bob@example.com");
    }

    #[test]
    fn identify_credential_returns_none_for_blob_without_email() {
        // Bare token blob with no oauthAccount — cannot identify.
        let blob = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "t", "refreshToken": "r", "expiresAt": 0i64
            }
        })
        .to_string();
        assert!(ClaudeProvider.identify_credential(&blob).is_none());
    }

    #[test]
    fn credential_freshness_reports_fresh_for_far_future_expiry() {
        // 1 hour out with a 15-minute skew: Fresh (not within the window).
        let expires = Utc::now().timestamp_millis() + 3_600_000;
        let blob = serde_json::json!({
            "claudeAiOauth": { "expiresAt": expires }
        })
        .to_string();
        assert_eq!(
            ClaudeProvider.credential_freshness(&blob),
            CredentialFreshness::Fresh
        );
    }

    #[test]
    fn credential_freshness_reports_expires_in_within_skew() {
        // 60 seconds out, well inside the 900-second skew window.
        let expires = Utc::now().timestamp_millis() + 60_000;
        let blob = serde_json::json!({
            "claudeAiOauth": { "expiresAt": expires }
        })
        .to_string();
        match ClaudeProvider.credential_freshness(&blob) {
            CredentialFreshness::ExpiresIn(d) => {
                // Must be < the 15-minute skew, > 0.
                assert!(d.as_secs() > 0 && d.as_secs() < 900);
            }
            other => panic!("expected ExpiresIn, got {other:?}"),
        }
    }

    #[test]
    fn credential_freshness_reports_expired_for_past_expiry() {
        let blob = serde_json::json!({
            "claudeAiOauth": { "expiresAt": 1i64 }
        })
        .to_string();
        assert_eq!(
            ClaudeProvider.credential_freshness(&blob),
            CredentialFreshness::Expired
        );
    }

    #[test]
    fn credential_freshness_reports_invalid_for_bad_json() {
        assert_eq!(
            ClaudeProvider.credential_freshness("not json at all"),
            CredentialFreshness::Invalid
        );
    }

    #[test]
    fn credential_paths_lists_only_the_credentials_file_when_home_is_set() {
        // ~/.claude.json holds no tokens, so it is not scanned.
        crate::env_lock::scoped_env_var("HOME", Some("/some/home"), || {
            let paths = ClaudeProvider.credential_paths();
            assert_eq!(paths.len(), 1);
            assert!(paths[0].ends_with(".credentials.json"));
        });
    }

    #[test]
    fn patch_stored_blob_preserves_refresh_when_grant_omits_it() {
        let blob = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "old",
                "refreshToken": "keep-me",
                "expiresAt": 0i64,
            }
        })
        .to_string();
        let grant = TokenGrant {
            access: "new".into(),
            refresh: None,
            expires_in_secs: 60,
        };
        let out = ClaudeProvider.patch_stored_blob(&blob, &grant).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v.get("claudeAiOauth")
                .and_then(|o| o.get("refreshToken"))
                .and_then(|x| x.as_str()),
            Some("keep-me")
        );
    }

    #[test]
    fn mirror_rotated_token_writes_the_blob_where_the_vendor_reads_it() {
        // `mirror_rotated_token` logs via `logging::log`, which resolves
        // `store::config_dir()` — that panics in tests without a
        // `HOME_OVERRIDE` installed (see the tripwire in `store::config_dir`).
        // `ScopedConfigDir` installs that thread-local; reuse its tempdir as
        // the plain `$HOME` env var too, since the non-macOS path resolves
        // `~/.claude/.credentials.json` off `$HOME` directly rather than
        // through `store::config_dir()`.
        let _cfg = crate::store::ScopedConfigDir::new();
        let dir = _cfg.home();
        crate::env_lock::scoped_env_var("HOME", Some(dir.to_str().unwrap()), || {
            let blob = serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "mirrored-at",
                    "refreshToken": "mirrored-rt",
                    "expiresAt": Utc::now().timestamp_millis() + 3_600_000,
                }
            })
            .to_string();
            let res = ClaudeProvider.mirror_rotated_token(&blob);
            if crate::platform::current().os_display_name() == "macOS" {
                // On macOS this round-trips through the real keychain
                // abstraction; in a headless CI sandbox that may fail for
                // reasons unrelated to this code path (no Security.framework
                // session) — only assert the success case actually wrote the
                // blob, don't require success itself.
                if res.is_ok() {
                    assert_eq!(keychain_read().as_deref(), Some(blob.as_str()));
                }
            } else {
                res.unwrap();
                let path = dir.join(".claude").join(".credentials.json");
                let on_disk = std::fs::read_to_string(&path).unwrap();
                assert_eq!(on_disk, blob);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                    assert_eq!(mode & 0o777, 0o600);
                }
            }
        });
    }

    #[test]
    fn mirror_rotated_token_rejects_non_claude_blob() {
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            assert!(ClaudeProvider.mirror_rotated_token("{}").is_err());
        });
    }

    /// concurrency-01 (v0.5.1 audit): two threads racing `mirror_rotated_token`
    /// against the same slot must never panic, deadlock, or leave a
    /// half-written / unparseable blob behind — `ACTIVE_SLOT_LOCK` serializes
    /// every writer so the slot always ends up holding exactly one of the two
    /// complete blobs, never a torn mix of both. This exercises the
    /// off-macOS (plaintext file) path, which is what CI actually runs; the
    /// same lock also guards the macOS keychain branch, just not exercised
    /// here since headless CI has no Security.framework session (see the
    /// sibling test above).
    #[test]
    fn mirror_rotated_token_survives_concurrent_writers_without_corruption() {
        let _cfg = crate::store::ScopedConfigDir::new();
        let dir = _cfg.home();
        crate::env_lock::scoped_env_var("HOME", Some(dir.to_str().unwrap()), || {
            if crate::platform::current().os_display_name() == "macOS" {
                // Keychain writes in a headless CI sandbox are unreliable
                // for reasons unrelated to this lock; skip there, the
                // off-macOS branch below still exercises the same lock.
                return;
            }
            let blob_a = serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "at-a",
                    "refreshToken": "rt-a",
                    "expiresAt": Utc::now().timestamp_millis() + 3_600_000,
                }
            })
            .to_string();
            let blob_b = serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "at-b",
                    "refreshToken": "rt-b",
                    "expiresAt": Utc::now().timestamp_millis() + 3_600_000,
                }
            })
            .to_string();

            // `$HOME` is already set process-wide by the enclosing
            // `scoped_env_var` call above and spawned threads inherit the
            // process environment, so the threads below must NOT call
            // `scoped_env_var` themselves — nesting it across threads while
            // the outer call still holds `ENV_LOCK` (waiting on `join()`)
            // would deadlock, per that helper's own non-reentrancy doc.
            let ba = blob_a.clone();
            let bb = blob_b.clone();
            // HOME_OVERRIDE is thread-local; the ScopedConfigDir on the test
            // thread doesn't propagate to spawned workers, so `config_dir()`'s
            // tripwire (via `mirror_rotated_token` → `logging::log`) would
            // panic there. Install the same override on each worker up-front.
            let home_for_t1 = dir.clone();
            let home_for_t2 = dir.clone();
            let t1 = std::thread::spawn(move || {
                crate::store::set_home_override(Some(home_for_t1));
                for _ in 0..20 {
                    let _ = ClaudeProvider.mirror_rotated_token(&ba);
                }
            });
            let t2 = std::thread::spawn(move || {
                crate::store::set_home_override(Some(home_for_t2));
                for _ in 0..20 {
                    let _ = ClaudeProvider.mirror_rotated_token(&bb);
                }
            });
            t1.join().unwrap();
            t2.join().unwrap();

            let path = dir.join(".claude").join(".credentials.json");
            let on_disk = std::fs::read_to_string(&path).unwrap();
            // Must be exactly one of the two complete, valid blobs — never a
            // torn interleaving of both writers' bytes.
            assert!(
                on_disk == blob_a || on_disk == blob_b,
                "final slot content was neither writer's complete blob: {on_disk}"
            );
            // And it must still parse as a valid Claude credential.
            ClaudeProvider.parse_stored_blob(&on_disk).unwrap();
        });
    }

    #[test]
    fn supports_active_refresh_is_true() {
        assert!(ClaudeProvider.supports_active_refresh());
    }

    fn blob_with(access: &str, expires_at: i64) -> String {
        serde_json::json!({
            "claudeAiOauth": {
                "accessToken": access,
                "refreshToken": "rt",
                "expiresAt": expires_at,
            }
        })
        .to_string()
    }

    fn identity_with(native_blob: Value) -> IdentitySnapshot {
        IdentitySnapshot {
            email: Some("a@example.com".into()),
            uuid: None,
            display_name: None,
            native_blob,
        }
    }

    #[test]
    fn write_active_account_rejects_missing_or_null_oauth_account() {
        // Both are refused before anything on disk / in the keychain is touched.
        let blob = blob_with("at", 1);
        for native in [
            serde_json::json!({}),
            serde_json::json!({ "oauthAccount": null, "userID": "u" }),
        ] {
            let err = ClaudeProvider
                .write_active_account(&blob, &identity_with(native))
                .unwrap_err();
            assert!(
                matches!(&err, ProviderError::Other(m) if m.contains("oauthAccount")),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn write_active_account_rolls_claude_json_back_when_the_slot_write_fails() {
        let cfg = crate::store::ScopedConfigDir::new();
        let home = cfg.home();
        crate::env_lock::scoped_env_var("HOME", Some(home.to_str().unwrap()), || {
            let claude_json = home.join(".claude.json");
            let prior = r#"{"oauthAccount":{"emailAddress":"old@example.com"},"other":"keep"}"#;
            std::fs::write(&claude_json, prior).unwrap();
            // Fails the one slot write (keychain on macOS, file elsewhere).
            crate::platform::arm_keychain_set_failure();
            let identity = identity_with(serde_json::json!({
                "oauthAccount": { "emailAddress": "new@example.com" }
            }));
            let res = ClaudeProvider.write_active_account(&blob_with("at", 1), &identity);
            assert!(res.is_err(), "a failed slot write must fail the switch");
            let after: Value =
                serde_json::from_str(&std::fs::read_to_string(&claude_json).unwrap()).unwrap();
            let prior: Value = serde_json::from_str(prior).unwrap();
            assert_eq!(after, prior, "~/.claude.json was left on the new account");
        });
    }

    #[test]
    fn mirror_rotated_token_logs_where_it_wrote() {
        if crate::platform::current().os_display_name() == "macOS" {
            return; // would hit the real keychain
        }
        let cfg = crate::store::ScopedConfigDir::new();
        let dir = cfg.home();
        crate::env_lock::scoped_env_var("HOME", Some(dir.to_str().unwrap()), || {
            ClaudeProvider
                .mirror_rotated_token(&blob_with("at", 1))
                .unwrap();
        });
        let log = std::fs::read_to_string(crate::store::config_dir().unwrap().join("usagio.log"))
            .unwrap();
        assert!(
            log.contains(&format!(
                "to=file:{} result=ok",
                dir.join(".claude/.credentials.json").display()
            )),
            "log was: {log}"
        );
    }

    #[test]
    fn read_active_slot_reads_the_credentials_file_off_macos() {
        if crate::platform::current().os_display_name() == "macOS" {
            return; // reads the real keychain
        }
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            // Nothing captured yet: an empty slot, not an error.
            assert_eq!(ClaudeProvider.read_active_slot().unwrap(), None);

            let creds = dir.path().join(".claude").join(".credentials.json");
            std::fs::create_dir_all(&creds).unwrap();
            // Present but unreadable (a directory): a real IO error.
            assert!(matches!(
                ClaudeProvider.read_active_slot(),
                Err(ProviderError::Io(_))
            ));

            std::fs::remove_dir(&creds).unwrap();
            std::fs::write(&creds, "slot-bytes").unwrap();
            assert_eq!(
                ClaudeProvider.read_active_slot().unwrap().as_deref(),
                Some("slot-bytes")
            );
        });
    }

    fn state_with_account(
        email: &str,
        access: &str,
        expires_at: i64,
    ) -> crate::store::ScopedConfigDir {
        let cfg = crate::store::ScopedConfigDir::new();
        crate::credentials::with_state_lock(|_| {
            let mut st = crate::store::State::load()?;
            st.upsert_provider_account(
                CLAUDE_SLUG,
                crate::store::ProviderAccount {
                    key: email.into(),
                    secret_blob: blob_with(access, expires_at),
                    access_token: access.into(),
                    refresh_token: "rt".into(),
                    expires_at: expires_at / 1000,
                    ..Default::default()
                },
            );
            st.save()
        })
        .unwrap();
        cfg
    }

    fn stored(email: &str) -> (String, i64) {
        let st = crate::store::State::load().unwrap();
        let a = st.find_provider_account(CLAUDE_SLUG, email).unwrap();
        // Stored in seconds; the fixtures speak the blob's millis.
        (a.access_token.clone(), a.expires_at * 1000)
    }

    #[test]
    fn absorb_credential_only_for_claude_keys() {
        let _cfg = state_with_account("a@example.com", "old", 1000);
        let blob = blob_with("new", 2000);
        // Another provider's key must never touch Claude's slot.
        let other = AccountKey::new("codex", "a@example.com");
        ClaudeProvider.absorb_credential(&other, &blob).unwrap();
        assert_eq!(stored("a@example.com"), ("old".to_string(), 1000));
        // Our own key does.
        let ours = AccountKey::new("claude", "a@example.com");
        ClaudeProvider.absorb_credential(&ours, &blob).unwrap();
        assert_eq!(stored("a@example.com"), ("new".to_string(), 2000));
    }

    #[test]
    fn absorb_credential_overwrites_when_equal_but_never_with_older() {
        let _cfg = state_with_account("a@example.com", "old", 1000);
        let k = AccountKey::new("claude", "a@example.com");
        // A stale read racing a concurrent refresh must not clobber it.
        ClaudeProvider
            .absorb_credential(&k, &blob_with("stale", 500))
            .unwrap();
        assert_eq!(stored("a@example.com"), ("old".to_string(), 1000));
        // At-least-as-new includes equal expiry (a rotated token, same clock).
        ClaudeProvider
            .absorb_credential(&k, &blob_with("same-expiry", 1000))
            .unwrap();
        assert_eq!(stored("a@example.com"), ("same-expiry".to_string(), 1000));
    }

    #[test]
    fn parse_rfc3339_utc_accepts_rfc3339_and_epoch_seconds() {
        let a = parse_rfc3339_utc("2026-09-05T08:00:00+02:00").unwrap();
        assert_eq!(a.to_rfc3339(), "2026-09-05T06:00:00+00:00");
        let b = parse_rfc3339_utc("1700000000").unwrap();
        assert_eq!(b.timestamp(), 1_700_000_000);
        assert!(parse_rfc3339_utc("next tuesday").is_none());
    }

    #[test]
    fn keychain_account_is_user_or_claude() {
        crate::env_lock::scoped_env_var("USER", Some("alice"), || {
            assert_eq!(keychain_account(), "alice");
        });
        crate::env_lock::scoped_env_var("USER", None, || {
            assert_eq!(keychain_account(), "claude");
        });
    }

    #[test]
    fn keychain_service_follows_claude_codes_config_dir_suffix() {
        // Vectors from Claude Code 2.1.318's own naming (`qz` in its bundled
        // JS): "-" + first 8 hex of sha256(NFC(dir)) when a dir is set.
        let base = "Claude Code-credentials";
        assert_eq!(keychain_service_for(None, None), base);
        assert_eq!(keychain_service_for(None, Some("")), base);
        let work = "Claude Code-credentials-be865d75";
        assert_eq!(
            keychain_service_for(None, Some("/Users/alice/.claude-work")),
            work
        );
        // CLAUDE_SECURESTORAGE_CONFIG_DIR wins, even when empty.
        assert_eq!(keychain_service_for(Some(""), Some("/x")), base);
        assert_eq!(
            keychain_service_for(Some("/Users/alice/.claude-work"), Some("/x")),
            work
        );
        // The hash input is NFC-normalised: decomposed and composed agree.
        let nfc = "Claude Code-credentials-57dfd6dd";
        assert_eq!(
            keychain_service_for(None, Some("/Users/re\u{301}sume\u{301}")),
            nfc
        );
        assert_eq!(
            keychain_service_for(None, Some("/Users/r\u{e9}sum\u{e9}")),
            nfc
        );
        crate::env_lock::scoped_env_var(
            "CLAUDE_CONFIG_DIR",
            Some("/Users/alice/.claude-work"),
            || {
                assert_eq!(keychain_service(), work);
            },
        );
    }

    #[test]
    fn keychain_read_of_an_unknown_account_is_none() {
        crate::env_lock::scoped_env_var("USER", Some("usagio-test-no-such-account-8f3a1c"), || {
            assert_eq!(keychain_read(), None);
        });
    }

    #[test]
    fn claude_json_path_is_home_dot_claude_json() {
        crate::env_lock::scoped_env_var("HOME", Some("/some/home"), || {
            assert_eq!(
                claude_json_path(),
                Some(std::path::PathBuf::from("/some/home").join(".claude.json"))
            );
        });
        crate::env_lock::scoped_env_var("HOME", None, || {
            assert_eq!(claude_json_path(), None);
        });
    }

    /// Off macOS the active slot is `$HOME/.claude/.credentials.json` at 0600,
    /// and both helpers (which take the slot lock themselves) agree on it.
    #[test]
    fn active_slot_helpers_use_the_credentials_file_off_macos() {
        if crate::platform::current().os_display_name() == "macOS" {
            return; // the slot is the (mocked) keychain there
        }
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            assert_eq!(active_slot_read().unwrap(), None);
            active_slot_write("blob-1").unwrap();
            let path = dir.path().join(".claude").join(".credentials.json");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "blob-1");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
            }
            assert_eq!(active_slot_read().unwrap().as_deref(), Some("blob-1"));
        });
    }

    #[test]
    fn write_claude_identity_redoes_patch_when_file_changes_before_commit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            std::fs::write(&file, r#"{"projects":{}}"#).unwrap();
            let mut first = true;
            write_claude_identity_with(
                &serde_json::json!({"emailAddress":"a@e.com"}),
                None,
                || {
                    if std::mem::take(&mut first) {
                        // The CLI lands a write between our read and commit.
                        std::fs::write(&file, r#"{"projects":{},"cli_new_key":1}"#).unwrap();
                    }
                },
            )
            .unwrap();
            let v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(v["cli_new_key"], 1, "concurrent CLI write was dropped");
            assert_eq!(v["oauthAccount"]["emailAddress"], "a@e.com");
        });
    }

    #[test]
    fn read_claude_identity_strict_rejects_garbage_but_allows_missing() {
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            assert_eq!(read_claude_identity_strict().unwrap(), (None, None));
            std::fs::write(dir.path().join(".claude.json"), "{trunc").unwrap();
            assert!(read_claude_identity_strict().is_err());
            std::fs::write(
                dir.path().join(".claude.json"),
                r#"{"oauthAccount":{"emailAddress":"a@e.com"},"userID":"u"}"#,
            )
            .unwrap();
            let (oa, uid) = read_claude_identity_strict().unwrap();
            assert_eq!(oa.unwrap()["emailAddress"], "a@e.com");
            assert_eq!(uid.as_deref(), Some("u"));
        });
    }

    #[test]
    fn claude_config_dir_relocates_json_and_credentials_paths() {
        let _cfg = crate::store::ScopedConfigDir::new();
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        crate::env_lock::scoped_env_var("CLAUDE_CONFIG_DIR", Some(d), || {
            assert_eq!(claude_json_path(), Some(dir.path().join(".claude.json")));
            assert_eq!(
                claude_credentials_json_path(),
                Some(dir.path().join(".credentials.json"))
            );
            assert_eq!(
                ClaudeProvider.credential_paths(),
                vec![dir.path().join(".credentials.json")]
            );
        });
        // Empty counts as unset.
        crate::env_lock::scoped_env_var("CLAUDE_CONFIG_DIR", Some(""), || {
            assert!(claude_json_path().unwrap().ends_with(".claude.json"));
            assert!(claude_credentials_json_path()
                .unwrap()
                .ends_with(".claude/.credentials.json"));
        });
    }

    #[test]
    fn exported_claude_config_dir_never_redirects_a_home_scoped_test() {
        // A developer's real CLAUDE_CONFIG_DIR is in the process env but NOT
        // scoped by the test: it must be ignored (sentinel stays untouched).
        let sentinel = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let sfile = sentinel.path().join(".claude.json");
        std::fs::write(&sfile, r#"{"oauthAccount":{"emailAddress":"real@me.com"}}"#).unwrap();
        std::fs::write(home.path().join(".claude.json"), "{}").unwrap();
        // Emulate an exported variable the test did not scope: set it
        // directly, bypassing scoped_env_var, under the env lock.
        let _l = crate::env_lock::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct Restore(&'static str, Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                #[allow(clippy::disallowed_methods)]
                match self.1.take() {
                    Some(v) => std::env::set_var(self.0, v),
                    None => std::env::remove_var(self.0),
                }
            }
        }
        // Declared before the sets so they restore on panic too.
        #[allow(clippy::disallowed_methods)]
        let _u = Restore("CLAUDE_CONFIG_DIR", std::env::var_os("CLAUDE_CONFIG_DIR"));
        #[allow(clippy::disallowed_methods)]
        let _h = Restore("HOME", std::env::var_os("HOME"));
        #[allow(clippy::disallowed_methods)]
        std::env::set_var("CLAUDE_CONFIG_DIR", sentinel.path());
        #[allow(clippy::disallowed_methods)]
        std::env::set_var("HOME", home.path());
        let _hold = crate::env_lock::mark_scoped("HOME");
        write_claude_identity(&serde_json::json!({"emailAddress":"new@e.com"}), None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&sfile).unwrap(),
            r#"{"oauthAccount":{"emailAddress":"real@me.com"}}"#
        );
        let written = std::fs::read_to_string(home.path().join(".claude.json")).unwrap();
        assert!(written.contains("new@e.com"));
    }

    #[test]
    fn credential_paths_do_not_scan_claude_json() {
        let _cfg = crate::store::ScopedConfigDir::new();
        for p in ClaudeProvider.credential_paths() {
            assert!(!p.ends_with(".claude.json"), "{p:?}");
        }
    }

    #[test]
    fn tokens_only_blob_is_identified_through_the_profile() {
        let blob = serde_json::json!({"claudeAiOauth": {
            "accessToken": "at-1", "refreshToken": "rt", "expiresAt": 0i64
        }})
        .to_string();
        let k = identify_via_profile("claude", &blob, |t| {
            assert_eq!(t, "at-1");
            Some("Dev@Example.com".into())
        })
        .unwrap();
        assert_eq!(k.key, "dev@example.com");
        // An identity-only file has no access token: no request is made.
        let idfile = serde_json::json!({"oauthAccount":{"emailAddress":"a@e.com"}}).to_string();
        assert!(identify_via_profile("claude", &idfile, |_| panic!("no request")).is_none());
        // Profile failure => unidentified.
        assert!(identify_via_profile("claude", &blob, |_| None).is_none());
    }

    #[test]
    fn rollback_keeps_claude_codes_intervening_writes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            let prior = br#"{"oauthAccount":{"emailAddress":"old@e.com"},"userID":"u-old"}"#;
            std::fs::write(&file, prior).unwrap();
            // Our patch to the new account, then Claude Code saves unrelated state.
            write_claude_identity(
                &serde_json::json!({"emailAddress":"new@e.com"}),
                Some("u-new"),
            )
            .unwrap();
            let mut v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            v["projects"] = serde_json::json!({"p": 1});
            std::fs::write(&file, serde_json::to_vec(&v).unwrap()).unwrap();

            rollback_claude_identity(prior, 0o600).unwrap();
            let v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(v["oauthAccount"]["emailAddress"], "old@e.com");
            assert_eq!(v["userID"], "u-old");
            assert_eq!(v["projects"]["p"], 1, "CLI write was reverted");
        });
    }

    #[test]
    fn missing_claude_json_names_the_file_on_switch_write() {
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            let e = write_claude_identity(&serde_json::json!({"emailAddress":"a@e.com"}), None)
                .unwrap_err()
                .to_string();
            assert!(
                e.contains(".claude.json") && e.contains("run `claude`"),
                "{e}"
            );
        });
    }

    #[test]
    fn torn_claude_json_read_is_retried_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            std::fs::write(&file, "{\"a\":").unwrap(); // torn
            let f2 = file.clone();
            let healer = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(5));
                std::fs::write(&f2, "{}").unwrap();
            });
            let r = write_claude_identity(&serde_json::json!({"emailAddress":"a@e.com"}), None);
            healer.join().unwrap();
            r.expect("torn read must be retried within the bound");
            let v: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(v["oauthAccount"]["emailAddress"], "a@e.com");
        });
    }

    #[test]
    fn unverified_capture_refuses_to_overwrite_a_different_stored_grant() {
        let _cfg = crate::store::ScopedConfigDir::new();
        let oa = serde_json::json!({"emailAddress":"a@e.com"});
        // No stored account: allowed.
        assert!(ensure_unverified_capture_is_safe("rt-live", Some(&oa)).is_ok());
        crate::credentials::with_state_lock(|_| {
            let mut st = crate::store::State::load()?;
            st.upsert_provider_account(
                CLAUDE_SLUG,
                crate::store::ProviderAccount {
                    key: "a@e.com".into(),
                    access_token: "at".into(),
                    refresh_token: "rt-stored".into(),
                    ..Default::default()
                },
            );
            st.save()
        })
        .unwrap();
        assert!(ensure_unverified_capture_is_safe("rt-other", Some(&oa)).is_err());
        assert!(ensure_unverified_capture_is_safe("rt-stored", Some(&oa)).is_ok());
        assert!(ensure_unverified_capture_is_safe("rt-other", None).is_ok());
    }

    #[test]
    fn identity_must_match_the_token_profile_email() {
        let oa = serde_json::json!({"emailAddress":"Y@e.com"});
        assert!(ensure_identity_matches_token(Some("x@e.com"), Some(&oa)).is_err());
        assert!(ensure_identity_matches_token(Some("y@E.com"), Some(&oa)).is_ok());
        assert!(ensure_identity_matches_token(None, Some(&oa)).is_ok());
        assert!(ensure_identity_matches_token(Some("x@e.com"), None).is_ok());
    }

    #[test]
    fn empty_home_is_treated_as_unset_for_claude_paths() {
        crate::env_lock::scoped_env_var("HOME", Some(""), || {
            // Must never degrade to a cwd-relative `.claude.json`.
            assert_ne!(
                claude_json_path(),
                Some(std::path::PathBuf::from(".claude.json"))
            );
            assert_ne!(
                claude_credentials_json_path(),
                Some(std::path::PathBuf::from(".claude").join(".credentials.json"))
            );
            for p in ClaudeProvider.credential_paths() {
                assert!(p.is_absolute(), "relative credential path: {p:?}");
            }
        });
    }

    #[test]
    fn read_claude_identity_returns_account_and_user_id() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            assert_eq!(read_claude_identity_strict().unwrap(), (None, None));

            std::fs::write(
                &file,
                r#"{"oauthAccount":{"emailAddress":"a@example.com"},"userID":"uid-1"}"#,
            )
            .unwrap();
            assert_eq!(
                read_claude_identity_strict().unwrap(),
                (
                    Some(serde_json::json!({"emailAddress":"a@example.com"})),
                    Some("uid-1".to_string())
                )
            );

            // An explicit null oauthAccount is "no account", not Some(null).
            std::fs::write(&file, r#"{"oauthAccount":null,"userID":"uid-2"}"#).unwrap();
            assert_eq!(
                read_claude_identity_strict().unwrap(),
                (None, Some("uid-2".to_string()))
            );
        });
    }

    #[test]
    fn read_active_identity_surfaces_an_unreadable_claude_json() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            // Missing file: genuinely no identity.
            assert!(ClaudeProvider.read_active_identity().unwrap().is_none());
            // Present but unparseable: an error, not a silent "no identity".
            std::fs::write(&file, "not json").unwrap();
            assert!(ClaudeProvider.read_active_identity().is_err());
            std::fs::write(&file, r#"{"oauthAccount":{"emailAddress":"a@e.com"}}"#).unwrap();
            let id = ClaudeProvider.read_active_identity().unwrap().unwrap();
            assert_eq!(id.email.as_deref(), Some("a@e.com"));
        });
    }

    #[test]
    fn read_claude_json_raw_returns_bytes_and_mode() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude.json");
        crate::env_lock::scoped_env_var("HOME", Some(dir.path().to_str().unwrap()), || {
            assert!(read_claude_json_raw().is_none());
            std::fs::write(&file, b"{\"k\":1}").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
            }
            let (bytes, mode) = read_claude_json_raw().unwrap();
            assert_eq!(bytes, b"{\"k\":1}");
            #[cfg(unix)]
            assert_eq!(mode & 0o777, 0o640);
            #[cfg(not(unix))]
            assert_eq!(mode, 0o600);
        });
    }

    #[cfg(unix)]
    #[test]
    fn claude_json_mode_falls_back_to_0600_when_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(claude_json_mode(&dir.path().join("missing.json")), 0o600);
    }

    use crate::providers::Provider;

    // --- write_bytes_atomic_mode (rollback mode preservation) ---

    #[cfg(unix)]
    #[test]
    fn write_bytes_atomic_mode_applies_requested_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // Use a mode DISTINCT from write_private's hardcoded 0o600 default, so this
        // proves the `mode` argument controls the final mode (not write_private's
        // default) — deleting the set_permissions call would make this fail.
        let path = dir.path().join("claude.json");
        crate::providers::claude::write_bytes_atomic_mode(&path, b"{\"x\":1}", 0o640).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"x\":1}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o640,
            "the requested mode must be applied to the final file"
        );
        // No temp file left behind.
        assert!(!path.with_extension("json.usagio.tmp").exists());
    }
}

impl crate::providers::ContextSource for ClaudeProvider {
    fn collect_context(
        &self,
        project: Option<&std::path::Path>,
    ) -> Result<Vec<crate::context_ledger::LedgerItem>, crate::context_ledger::LedgerError> {
        context::collect(project)
    }

    fn input_usd_per_million(&self) -> f64 {
        3.0 // Sonnet input
    }

    fn context_aliases(&self) -> &'static [&'static str] {
        &["claude-code"]
    }
}
