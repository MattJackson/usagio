//! Codex (OpenAI) provider.
//!
//! Codex CLI stores its login in `$CODEX_HOME/auth.json` (default
//! `~/.codex/auth.json`, mode 0600). The blob is an `AuthDotJson` object:
//!
//! ```json
//! {
//!   "OPENAI_API_KEY": null,
//!   "tokens": {
//!     "id_token": "<jwt>",
//!     "access_token": "<jwt>",
//!     "refresh_token": "<opaque>",
//!     "account_id": "<uuid>"
//!   },
//!   "last_refresh": "<rfc3339>"
//! }
//! ```
//!
//! The `id_token` JWT payload carries `email` plus the ChatGPT plan/account
//! identifiers — no network call is needed to attach an email to the account.
//!
//! This adapter currently reads Codex's file credential backend. Credential
//! writes are atomic and owner-only. Codex also has keyring-backed storage;
//! file publication alone does not establish that a client loaded the account.
//!
//! The shared lifecycle owns refresh serialization, identity-safe adoption,
//! durable switch intent and retries. The client adapter handles daemon drain,
//! process-exit verification, startup and cached-account verification. Session
//! ownership belongs to Codex and is distinct from credential identity.

mod client;
pub(crate) mod context;
pub(crate) mod oauth;

use std::path::PathBuf;

use base64::Engine;
use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;

use std::sync::OnceLock;
use std::time::Duration;

use crate::providers::trait_def::{
    AccountKey, Capabilities, CaptureMode, CapturedAccount, CredentialFreshness, Credits,
    IdentitySnapshot, Money, PResult, Provider, ProviderError, ReportedUsage, ResetGrant,
    SecretBackend, TokenGrant, UsageSnapshot, UsageWindow,
};
use crate::providers::ActiveSlot;
use crate::providers::ClientHandoff;
use crate::providers::CredentialSync;
use crate::providers::Launcher;
use crate::providers::LoginCapture;
use crate::providers::LoginFlow;
use crate::providers::TokenLifecycle;
use crate::providers::UsageSource;

fn launch_command(mode: crate::providers::trait_def::LaunchMode) -> std::process::Command {
    let mut command = std::process::Command::new("codex");
    if matches!(mode, crate::providers::trait_def::LaunchMode::Continue) {
        command.args(["resume", "--last"]);
    }
    command
}

/// Read/write timeout applied to every outbound HTTP call this provider
/// makes. The default `ureq::Agent` only bounds the TCP *connect* (30s); a
/// server or proxy that accepts the connection but then stalls mid-response
/// (or mid-request-write) would otherwise hang `menubar::poller::poll_loop`'s
/// network thread forever with no diagnostics. 15s is generous for a
/// legitimate slow response but tight enough to fail fast and let the next
/// poll tick retry.
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

static HTTP_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

/// Shared `ureq::Agent` for every Codex HTTP call site (token refresh, usage
/// fetch), built once with [`HTTP_TIMEOUT`] applied to both read and write.
pub(crate) fn http_agent() -> &'static ureq::Agent {
    HTTP_AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_read(HTTP_TIMEOUT)
            .timeout_write(HTTP_TIMEOUT)
            .build()
    })
}

/// Decode both captured and newly authorized credentials without changing the
/// vendor's active login. The shared login engine chooses where to save them.
fn capture_blob(blob: String) -> PResult<CapturedAccount> {
    let parsed = parse_codex_blob(&blob)?;

    // The id_token JWT carries email + ChatGPT identifiers. Parsing is
    // pure-local: no network call.
    let id_claims = parsed
        .tokens
        .id_token
        .as_deref()
        .and_then(jwt_payload_claims)
        .unwrap_or_default();

    let email = id_claims
        .get("email")
        .and_then(|x| x.as_str())
        .map(String::from)
        .or_else(|| {
            id_claims
                .get("https://api.openai.com/profile")
                .and_then(|p| p.get("email"))
                .and_then(|x| x.as_str())
                .map(String::from)
        });
    let uuid = parsed.tokens.account_id.clone().or_else(|| {
        id_claims
            .get("https://api.openai.com/auth")
            .and_then(|p| p.get("chatgpt_account_id"))
            .and_then(|x| x.as_str())
            .map(String::from)
    });

    let native_blob = serde_json::json!({
        "account_id": parsed.tokens.account_id,
        "id_token_claims": id_claims,
    });

    let identity = IdentitySnapshot {
        email,
        uuid,
        display_name: None,
        native_blob,
    };
    let tokens = TokenGrant {
        access: parsed.tokens.access_token.clone(),
        refresh: parsed.tokens.refresh_token.clone(),
        // Unknown expiry reads as "expired" so callers refresh eagerly.
        expires_in_secs: expires_in_secs(blob_access_expires_at(&parsed)),
    };
    Ok(CapturedAccount {
        identity,
        secret_blob: blob,
        tokens,
    })
}

/// Constructor called from `providers::build()` behind the `codex` feature.
pub(crate) fn new() -> Box<dyn Provider> {
    Box::new(CodexProvider)
}

pub(crate) struct CodexProvider;

/// Codex rate-limit / usage endpoint. The ChatGPT backend variant works for
/// tokens issued by the standard ChatGPT-plan OAuth flow the CLI uses.
pub(crate) const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

fn usage_url() -> String {
    crate::endpoints::url(crate::endpoints::Endpoint::CodexUsage)
}

/// Parse the ChatGPT usage endpoint body into rate-limit windows. Pure (no
/// network / clock beyond `Utc::now` for the reset offset) so both JSON shapes
/// are unit-tested.
///
/// The backend has shipped two shapes. The CURRENT one nests `rate_limit`
/// (singular), whose `primary_window`/`secondary_window` objects each carry
/// `used_percent` and `reset_after_seconds`. An OLDER one used `rate_limits`
/// (plural), whose `primary`/`secondary` objects carried `resets_in_seconds`.
/// This accepts either shape (and `used` as a `used_percent` alias) so a
/// backend rollout or a plan-specific variant can't silently blank the reading
/// — the mismatch that made a captured Codex account render no usage at all.
/// An absent/`null` window (e.g. a free plan's `secondary_window`) is skipped.
/// The ChatGPT plan from the usage response's `plan_type` ("plus", "pro",
/// "prolite", "free", …). A "free" plan has no Codex allowance of its own —
/// that's what a lapsed subscription drops to.
fn parse_plan(body: &serde_json::Value) -> Option<crate::providers::trait_def::PlanStatus> {
    let raw = body.get("plan_type")?.as_str()?;
    let label = match raw {
        "free" => "Free".to_string(),
        "plus" => "Plus".to_string(),
        "pro" => "Pro".to_string(),
        "prolite" => "Pro Lite".to_string(),
        "team" => "Team".to_string(),
        "business" => "Business".to_string(),
        "enterprise" => "Enterprise".to_string(),
        "edu" => "Edu".to_string(),
        other => other.to_string(),
    };
    Some(crate::providers::trait_def::PlanStatus {
        label: Some(label),
        active: raw != "free",
    })
}

/// Credits from the usage response's `credits` object (`has_credits`,
/// `unlimited`, `overage_limit_reached`, `balance` as a decimal string in
/// Codex credits — not a currency). Preserve an explicit zero balance so
/// accounts without credits still show the same menu row.
fn parse_credits(body: &serde_json::Value) -> Option<Credits> {
    let c = body.get("credits")?.as_object()?;
    let flag = |k: &str| c.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
    // The backend sends ten decimal places ("636.4935245000"); two read fine.
    let cents = |s: &str| match s.split_once('.') {
        Some((whole, frac)) => format!("{whole}.{}", frac.chars().take(2).collect::<String>()),
        None => s.to_string(),
    };
    let balance = c.get("balance").and_then(|b| match b {
        Value::String(s) => Money::from_decimal_str(&cents(s), Money::CREDITS),
        Value::Number(n) => Money::from_decimal_str(&cents(&n.to_string()), Money::CREDITS),
        _ => None,
    });
    let credits = Credits {
        enabled: flag("has_credits"),
        unlimited: flag("unlimited"),
        limit_reached: flag("overage_limit_reached"),
        used: None,
        limit: None,
        balance,
    };
    let explicitly_reported =
        c.get("has_credits").is_some_and(Value::is_boolean) || credits.balance.is_some();
    (explicitly_reported || credits.is_meaningful()).then_some(credits)
}

fn parse_usage_windows(body: &serde_json::Value) -> Vec<UsageWindow> {
    let mut windows: Vec<UsageWindow> = Vec::new();
    let Some(rl) = body
        .get("rate_limit")
        .or_else(|| body.get("rate_limits"))
        .and_then(|v| v.as_object())
    else {
        return windows;
    };
    // Which response slot each pushed window came from ("primary"/"secondary"),
    // so the provider's own lock flag can name it.
    let mut slots: Vec<&str> = Vec::new();
    for (keys, id, label, slot) in [
        (["primary_window", "primary"], "session", "5h", "primary"),
        (
            ["secondary_window", "secondary"],
            "weekly",
            "7d",
            "secondary",
        ),
    ] {
        let Some(w) = keys
            .iter()
            .find_map(|k| rl.get(*k).and_then(|v| v.as_object()))
        else {
            continue;
        };
        // Primary is not necessarily a five-hour window: weekly-only plans
        // return their seven-day quota here. Only use position for older
        // responses that omit duration; never guess for an explicit unknown
        // duration (our cache has no slot for it).
        let (id, label) = match w.get("limit_window_seconds") {
            Some(duration) => match duration.as_i64() {
                Some(18_000) => ("session", "5h"),
                Some(604_800) => ("weekly", "7d"),
                _ => continue,
            },
            None => (id, label),
        };
        let utilization = w
            .get("used_percent")
            .and_then(|x| x.as_f64())
            .or_else(|| w.get("used").and_then(|x| x.as_f64()));
        // R2-P1 (round-2 codeaudit): use checked_add_signed so a hostile /
        // buggy vendor JSON with a reset offset near i64::MAX (or otherwise
        // producing an out-of-range year) doesn't panic the refresh loop.
        // Also clamp to ~400d, matching notifications::evaluate_pace.
        let resets_at = w
            .get("reset_at")
            .and_then(|x| x.as_i64())
            .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
            .or_else(|| {
                w.get("reset_after_seconds")
                    .or_else(|| w.get("resets_in_seconds"))
                    .and_then(|x| x.as_i64())
                    .and_then(|s| {
                        let capped = s.clamp(0, 60 * 60 * 24 * 400);
                        Utc::now().checked_add_signed(chrono::Duration::seconds(capped))
                    })
            });
        windows.push(UsageWindow {
            id: id.to_string(),
            label: label.to_string(),
            utilization,
            resets_at,
        });
        slots.push(slot);
    }
    apply_reported_lock(rl, &slots, &mut windows);
    windows
}

/// Codex says outright whether the account is limited (`limit_reached`, or
/// `allowed: false`), so that replaces usagio's own "≥99.5% means locked"
/// guess. Locked: the window it names in `rate_limit_reached_type` (else the
/// fullest one) reads 100%. Not locked: no window reads as locked, even at
/// 99.5–100% (it shows 99%). Neither field present: the percentages stand.
fn apply_reported_lock(
    rl: &serde_json::Map<String, Value>,
    slots: &[&str],
    windows: &mut [UsageWindow],
) {
    let reached = rl.get("limit_reached").and_then(Value::as_bool);
    let allowed = rl.get("allowed").and_then(Value::as_bool);
    let locked = match (reached, allowed) {
        (None, None) => return,
        (r, a) => r == Some(true) || a == Some(false),
    };
    if !locked {
        for w in windows.iter_mut() {
            if let Some(p) = w.utilization.filter(|p| *p >= 99.5) {
                w.utilization = Some(p.min(99.0));
            }
        }
        return;
    }
    let named = rl
        .get("rate_limit_reached_type")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    let by_name = named.as_deref().and_then(|t| {
        slots.iter().position(|slot| t.contains(slot)).or_else(|| {
            windows.iter().position(|w| {
                (t.contains("week") && w.id == "weekly")
                    || ((t.contains("session") || t.contains("5h")) && w.id == "session")
            })
        })
    });
    let fullest = || {
        (0..windows.len()).max_by(|&a, &b| {
            let p = |i: usize| windows[i].utilization.unwrap_or(0.0);
            p(a).total_cmp(&p(b))
        })
    };
    if let Some(i) = by_name.or_else(fullest) {
        windows[i].utilization = Some(100.0);
    }
}

/// Codex's banked rate-limit resets (`rate_limit_reset_credits`) as a reset
/// grant, so the menu shows one is available. `usable_now` follows
/// `applicable_available_count` (a reset that would apply right now). The id
/// carries the count so a newly banked reset announces itself again.
fn parse_reset_credits(body: &Value) -> Vec<ResetGrant> {
    let Some(c) = body
        .get("rate_limit_reset_credits")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let count = |k: &str| {
        c.get(k)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    };
    let available = count("available_count");
    if available == 0 {
        return Vec::new();
    }
    vec![ResetGrant {
        id: format!("codex-reset-credits-{available}"),
        label: "Codex rate-limit reset".to_string(),
        resets_left: available,
        usable_now: count("applicable_available_count") > 0,
        expires_at: None,
        clears: Vec::new(),
    }]
}

/// Usage fields usagio doesn't read yet, logged when they start carrying data
/// (see `providers::log_watched_fields`).
const WATCHED_FIELDS: &[&str] = &[
    "rate_limit_reached_type",
    "spend_control",
    "additional_rate_limits",
    "code_review_rate_limit",
    "promo",
];

impl Provider for CodexProvider {
    fn icon_png16(&self) -> Option<&'static [u8]> {
        Some(include_bytes!("../../../assets/icons/16/codex.png").as_slice())
    }

    fn context_source(&self) -> Option<&dyn crate::providers::ContextSource> {
        Some(self)
    }

    fn provider_id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_usage: true,
            // See the module doc RESOLVED note: state v2's `State::providers`
            // slot plus `main.rs`/`menubar.rs`'s provider-dispatched switch
            // path mean `write_active_account` below is now reachable from
            // the live app, so the "Switch to this account" row is safe to
            // show (H3, v0.5.0 codeaudit — closed).
            supports_switching: true,
            supports_launch: true,
            supports_remove: true,
            supports_email_capture: true,
            secret_backend: SecretBackend::File,
            capture_mode: CaptureMode::CredsOnDisk,
        }
    }

    fn window_order(&self) -> &'static [&'static str] {
        &["session", "weekly"]
    }

    /// One email can sign into several ChatGPT workspaces, each with its own
    /// account_id, credentials and limits: key by both (`email#account_id`).
    fn account_identifier(&self, id: &IdentitySnapshot) -> String {
        match &id.email {
            Some(email) => crate::providers::trait_def::workspace_key(email, id.uuid.as_deref()),
            // Same fallbacks as the default identifier.
            None => id.uuid.clone().unwrap_or_else(|| {
                format!(
                    "anon-{}",
                    crate::providers::trait_def::short_hash(&id.native_blob)
                )
            }),
        }
    }

    /// Older builds keyed Codex accounts by email alone. Derive the
    /// workspace from the stored identity, else from the stored auth blob;
    /// an entry with neither keeps its key until it is next captured.
    fn upgraded_account_key(&self, account: &crate::store::ProviderAccount) -> Option<String> {
        if account
            .key
            .contains(crate::providers::trait_def::WORKSPACE_KEY_SEP)
        {
            return None;
        }
        let email = account.identity_email.as_deref().unwrap_or(&account.key);
        if !email.eq_ignore_ascii_case(&account.key) {
            return None; // not an email key (uuid/anon fallback): leave it
        }
        let workspace = account
            .identity_uuid
            .clone()
            .filter(|w| !w.trim().is_empty())
            .or_else(|| {
                parse_codex_blob(&account.secret_blob)
                    .ok()
                    .and_then(|p| blob_account_id(&p))
            })?;
        Some(crate::providers::trait_def::workspace_key(
            email,
            Some(&workspace),
        ))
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

    fn active_slot(&self) -> Option<&dyn ActiveSlot> {
        Some(self)
    }

    fn client_handoff(&self) -> Option<&dyn ClientHandoff> {
        Some(self)
    }

    fn launcher(&self) -> Option<&dyn Launcher> {
        Some(self)
    }

    fn credential_sync(&self) -> Option<&dyn CredentialSync> {
        Some(self)
    }
}

impl LoginCapture for CodexProvider {
    // --- Capture -----------------------------------------------------------

    fn capture_current_login(&self) -> PResult<Option<CapturedAccount>> {
        let Some(path) = auth_json_path() else {
            return Ok(None);
        };
        ensure_file_backend(&path)?;
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(ProviderError::Io(e)),
        };
        let blob = String::from_utf8(bytes)
            .map_err(|e| ProviderError::Other(format!("auth.json is not UTF-8: {e}")))?;
        Ok(Some(capture_blob(blob)?))
    }
}

impl LoginFlow for CodexProvider {
    /// ChatGPT has its own web session: the first open asks for one email
    /// code, and the OpenAI session it leaves also lets later renews skip theirs.
    fn account_page_url(&self) -> Option<&'static str> {
        Some("https://chatgpt.com/#settings/Account")
    }

    fn login_spec(&self) -> crate::providers::trait_def::LoginSpec {
        use crate::providers::trait_def::{LoginSpec, TokenRequestStyle};
        LoginSpec {
            authorize_url: "https://auth.openai.com/oauth/authorize",
            token_url: oauth::TOKEN_URL,
            client_id: oauth::CLIENT_ID,
            scopes: &[
                "openid",
                "profile",
                "email",
                "offline_access",
                "api.connectors.read",
                "api.connectors.invoke",
            ],
            redirect_port: Some(1455),
            // Codex's registered fallback for a busy 1455.
            fallback_redirect_port: Some(1457),
            redirect_host: "127.0.0.1",
            redirect_path: "/auth/callback",
            extra_authorize_params: &[
                ("id_token_add_organizations", "true"),
                ("codex_cli_simplified_flow", "true"),
                ("originator", "codex_cli_rs"),
            ],
            login_hint_param: Some("login_hint"),
            token_request: TokenRequestStyle::Form,
        }
    }

    fn complete_login(&self, response: &Value) -> PResult<CapturedAccount> {
        for field in ["access_token", "refresh_token", "id_token"] {
            if response
                .get(field)
                .and_then(Value::as_str)
                .is_none_or(|s| s.trim().is_empty())
            {
                return Err(ProviderError::Other(format!(
                    "Codex sign-in returned no {field}"
                )));
            }
        }
        let claims =
            jwt_payload_claims(response["id_token"].as_str().unwrap()).ok_or_else(|| {
                ProviderError::Other("Codex sign-in returned an invalid identity token".into())
            })?;
        let account_id = claims
            .get("https://api.openai.com/auth")
            .and_then(|auth| auth.get("chatgpt_account_id"))
            .and_then(Value::as_str);
        let blob = serde_json::json!({
            "auth_mode": "chatgpt", "OPENAI_API_KEY": null,
            "tokens": {
                "access_token": response["access_token"], "refresh_token": response["refresh_token"],
                "id_token": response["id_token"], "account_id": account_id,
                "oauth_provenance": { "issuer": "https://auth.openai.com", "client_id": oauth::CLIENT_ID },
                "login_owner_id": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>()),
            },
            "last_refresh": Utc::now().to_rfc3339(),
        });
        let captured = capture_blob(blob.to_string())?;
        if captured.identity.email.is_none() || captured.identity.uuid.is_none() {
            return Err(ProviderError::Other(
                "Codex sign-in did not identify the account".into(),
            ));
        }
        Ok(captured)
    }
}

impl TokenLifecycle for CodexProvider {
    /// Codex's refresh grant is a plain, programmatic HTTPS POST (no vendor
    /// CLI / browser step) — see `oauth.rs`'s module doc for the endpoint
    /// research. `oauth::active_refresh_cas` is the CAS-safe entry point a
    /// future proactive-refresh caller should use for the single active
    /// login; nothing in the credential-sync loop wires it up yet (that loop
    /// lives in `credentials.rs`, out of this provider's scope).
    fn supports_active_refresh(&self) -> bool {
        true
    }

    fn parse_stored_blob(&self, blob: &str) -> PResult<TokenGrant> {
        let parsed = parse_codex_blob(blob)?;
        let expires_in_secs = expires_in_secs(blob_access_expires_at(&parsed));
        Ok(TokenGrant {
            access: parsed.tokens.access_token,
            refresh: parsed.tokens.refresh_token,
            expires_in_secs,
        })
    }

    fn patch_stored_blob(&self, blob: &str, grant: &TokenGrant) -> PResult<String> {
        let mut v: Value = serde_json::from_str(blob)
            .map_err(|e| ProviderError::Other(format!("auth.json is not valid JSON: {e}")))?;
        let obj = v
            .as_object_mut()
            .ok_or_else(|| ProviderError::Other("auth.json is not a JSON object".into()))?;
        // Ensure `tokens` exists as an object even if the caller handed us a
        // freshly-minted API-key-only blob.
        let tokens = obj
            .entry("tokens".to_string())
            .or_insert_with(|| Value::Object(Default::default()));
        let tokens_obj = tokens
            .as_object_mut()
            .ok_or_else(|| ProviderError::Other("auth.json `tokens` is not an object".into()))?;
        tokens_obj.insert("access_token".into(), Value::String(grant.access.clone()));
        // RFC 6749 §6: keep the caller-supplied refresh token if the caller
        // didn't rotate one. Mirrors Claude's behaviour.
        if let Some(rt) = grant.refresh.as_ref() {
            tokens_obj.insert("refresh_token".into(), Value::String(rt.clone()));
        }
        obj.insert(
            "last_refresh".into(),
            Value::String(Utc::now().to_rfc3339()),
        );
        Ok(v.to_string())
    }

    /// Refresh the access token via Codex's `/oauth/token` endpoint. See
    /// `oauth.rs`'s module doc for the endpoint, client_id, and single-use
    /// rotation semantics (mirrors Anthropic's: a stale refresh_token comes
    /// back `refresh_token_reused`/`invalid_grant`, never retryable).
    fn refresh_token(&self, refresh: &str) -> PResult<TokenGrant> {
        oauth::refresh_token_grant(refresh)
            .map(|g| g.into())
            .map_err(|e| match e {
                oauth::RefreshError::InvalidGrant => ProviderError::Auth,
                oauth::RefreshError::RateLimited => ProviderError::RateLimited {
                    retry_after_secs: None,
                },
                oauth::RefreshError::Transient(s) => ProviderError::Transient(s),
            })
    }

    fn refresh_credential(&self, blob: &str, refresh: &str) -> PResult<(TokenGrant, String)> {
        let refreshed = oauth::refresh_token_grant(refresh).map_err(|e| match e {
            oauth::RefreshError::InvalidGrant => ProviderError::Auth,
            oauth::RefreshError::RateLimited => ProviderError::RateLimited {
                retry_after_secs: None,
            },
            oauth::RefreshError::Transient(s) => ProviderError::Transient(s),
        })?;
        let id_token = refreshed.id_token.clone();
        let grant = refreshed.into();
        let mut updated: Value = serde_json::from_str(&self.patch_stored_blob(blob, &grant)?)
            .map_err(|e| ProviderError::Other(e.to_string()))?;
        if let Some(id_token) = id_token {
            updated["tokens"]["id_token"] = Value::String(id_token);
        }
        Ok((grant, updated.to_string()))
    }
}

impl UsageSource for CodexProvider {
    // --- Usage -------------------------------------------------------------

    fn fetch_usage(&self, access_token: &str) -> PResult<UsageSnapshot> {
        fetch_usage_as(access_token, None)
    }

    /// Like the Codex client, name the ChatGPT workspace the token is for
    /// (`ChatGPT-Account-Id`, from `tokens.account_id`): one login can belong
    /// to several workspaces, each with its own limits.
    fn fetch_account_usage(
        &self,
        access_token: &str,
        account: &crate::store::ProviderAccount,
    ) -> PResult<UsageSnapshot> {
        let account_id = parse_codex_blob(&account.secret_blob)
            .ok()
            .and_then(|parsed| blob_account_id(&parsed));
        fetch_usage_as(access_token, account_id.as_deref())
    }
}

impl ActiveSlot for CodexProvider {
    fn read_active_identity(&self) -> PResult<Option<IdentitySnapshot>> {
        Ok(self
            .capture_current_login()?
            .map(|captured| captured.identity))
    }

    fn read_active_slot(&self) -> PResult<Option<String>> {
        let Some(path) = auth_json_path() else {
            return Ok(None);
        };
        ensure_file_backend(&path)?;
        match std::fs::read_to_string(path) {
            Ok(blob) => Ok(Some(blob)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ProviderError::Other(format!(
                "reading Codex credentials: {error}"
            ))),
        }
    }

    // --- Switching -----------------------------------------------------------

    /// Make `blob` the active Codex login by rewriting `auth.json` in place.
    /// `identity` is accepted for trait-signature parity with Claude (which
    /// needs it to rebuild `~/.claude.json`) but Codex has no analogous
    /// identity file, so it's unused here — the id_token JWT embedded in
    /// `blob` already carries everything `capture_current_login` needs to
    /// re-derive the identity on the next read.
    ///
    /// Validates that `blob` is a well-formed Codex auth blob (JSON, non-empty
    /// `tokens.access_token`) before writing, so a caller can't corrupt
    /// `auth.json` with garbage. Writes atomically (tmp file + rename) so a
    /// concurrent reader (the `codex` CLI, or our own credential-sync watcher)
    /// never observes a partially-written file.
    fn write_active_account(&self, blob: &str, _identity: &IdentitySnapshot) -> PResult<()> {
        // Defense in depth: an empty blob means the caller couldn't find a
        // stored secret for this account (shouldn't happen — state should
        // never hand us an account with no secret bytes — but distinguish it
        // from "malformed JSON" so callers can prompt a fresh login instead
        // of reporting a generic parse error).
        if blob.trim().is_empty() {
            return Err(ProviderError::NotLoggedIn);
        }
        // Sanity: refuse a blob that isn't a usable Codex auth.json rather
        // than corrupt the file the vendor CLI reads on every invocation.
        parse_codex_blob(blob)?;

        let path = auth_json_path().ok_or_else(|| {
            ProviderError::Other("could not resolve $CODEX_HOME / $HOME for auth.json".into())
        })?;
        ensure_file_backend(&path)?;
        write_auth_json_atomically(&path, blob)?;
        Ok(())
    }

    /// An inactive rotation must never overwrite a different live login.
    fn mirror_rotated_token(&self, blob: &str) -> PResult<()> {
        let incoming = self
            .identify_credential(blob)
            .ok_or(ProviderError::NotLoggedIn)?;
        let current = self
            .capture_current_login()?
            .ok_or(ProviderError::NotLoggedIn)?;
        if !self
            .account_identifier(&current.identity)
            .eq_ignore_ascii_case(&incoming.key)
        {
            return Err(ProviderError::Other(
                "active Codex identity changed; rotation was not mirrored".into(),
            ));
        }
        self.write_active_account(blob, &current.identity)
    }
}

impl ClientHandoff for CodexProvider {
    fn client_status(&self) -> PResult<crate::providers::ClientStatus> {
        if let Some(path) = auth_json_path() {
            ensure_file_backend(&path)?;
        }
        client::probe()
            .map(|state| match state {
                Some(state) => crate::providers::ClientStatus {
                    running: true,
                    busy: state.busy,
                    account_key: state.email,
                    account_id: state.account_id,
                    handoff_token: state.instance_token,
                },
                None => crate::providers::ClientStatus::default(),
            })
            .map_err(|error| ProviderError::Other(error.to_string()))
    }

    fn begin_handoff(&self, token: &str) -> PResult<()> {
        client::begin_drain(token).map_err(|error| ProviderError::Other(error.to_string()))
    }

    fn handoff_stops_synchronously(&self) -> bool {
        cfg!(unix)
    }

    fn handoff_request_is_idempotent(&self) -> bool {
        crate::platform::graceful_drain_is_idempotent()
    }

    fn verify_handoff_stopped(&self, token: &str) -> PResult<()> {
        client::verify_stopped(token).map_err(|error| ProviderError::Other(error.to_string()))
    }

    fn handoff_client(&self, identity: &IdentitySnapshot, token: Option<&str>) -> PResult<()> {
        if token.is_none() {
            return Ok(());
        }
        client::start_and_verify(identity).map_err(|error| ProviderError::Other(error.to_string()))
    }
}

impl Launcher for CodexProvider {
    fn launch_client(
        &self,
        mode: crate::providers::trait_def::LaunchMode,
    ) -> PResult<std::process::ExitStatus> {
        launch_command(mode).status().map_err(ProviderError::Io)
    }
}

impl CredentialSync for CodexProvider {
    // --- Credential sync ---------------------------------------------------

    fn credential_paths(&self) -> Vec<PathBuf> {
        match auth_json_path() {
            Some(p) if ensure_file_backend(&p).is_ok() => vec![p],
            Some(_) => Vec::new(),
            None => Vec::new(),
        }
    }

    /// Identify a Codex account from its auth.json blob by decoding the
    /// id_token JWT and reading the `email` claim.
    fn identify_credential(&self, blob: &str) -> Option<AccountKey> {
        let parsed: AuthDotJson = serde_json::from_str(blob).ok()?;
        let claims = parsed
            .tokens
            .id_token
            .as_deref()
            .and_then(jwt_payload_claims)?;
        let email = claims
            .get("email")
            .and_then(|x| x.as_str())
            .map(String::from)
            .or_else(|| {
                claims
                    .get("https://api.openai.com/profile")
                    .and_then(|p| p.get("email"))
                    .and_then(|x| x.as_str())
                    .map(String::from)
            })?;
        let workspace = blob_account_id(&parsed);
        Some(AccountKey::new(
            self.provider_id(),
            crate::providers::trait_def::workspace_key(&email, workspace.as_deref()),
        ))
    }

    fn credential_freshness(&self, blob: &str) -> CredentialFreshness {
        let Ok(parsed) = serde_json::from_str::<AuthDotJson>(blob) else {
            return CredentialFreshness::Invalid;
        };
        // No decodable id_token: the blob cannot be attributed to an account.
        if parsed
            .tokens
            .id_token
            .as_deref()
            .and_then(jwt_payload_claims)
            .is_none()
        {
            return CredentialFreshness::Invalid;
        }
        let Some(exp) = blob_access_expires_at(&parsed) else {
            return CredentialFreshness::Unknown;
        };
        let now = Utc::now().timestamp();
        let remaining = exp.saturating_sub(now);
        if remaining <= 0 {
            CredentialFreshness::Expired
        } else if remaining < crate::credentials::REFRESH_SKEW_SECS {
            CredentialFreshness::ExpiresIn(Duration::from_secs(remaining as u64))
        } else {
            CredentialFreshness::Fresh
        }
    }

    /// Absorb a rotated `auth.json` blob into `account`'s state v2 slot
    /// (`State::providers["codex"]`), mirroring `ClaudeProvider`'s
    /// `absorb_credential`. Only updates an ALREADY-captured account (never
    /// creates one from a bare fsnotify event) and only if the incoming
    /// blob's expiry is at least as new as what's stored, so a stale read
    /// racing a concurrent refresh can't clobber a fresher grant.
    fn absorb_credential(&self, account: &AccountKey, blob: &str) -> PResult<()> {
        if account.provider != self.provider_id() {
            return Ok(()); // not ours
        }
        if self.identify_credential(blob).as_ref() != Some(account) {
            return Err(ProviderError::Other(
                "credential identity does not match the destination account".into(),
            ));
        }
        let parsed = match parse_codex_blob(blob) {
            Ok(p) => p,
            Err(_) => return Ok(()), // not a usable token blob; nothing to absorb
        };
        let expires_at = blob_access_expires_at(&parsed).unwrap_or(0);
        let access = parsed.tokens.access_token.clone();
        // A blob without a refresh token must not wipe the stored grant (or
        // clear needs_relogin); Claude's absorb refuses such blobs too.
        let Some(refresh) = parsed
            .tokens
            .refresh_token
            .clone()
            .filter(|r| !r.is_empty())
        else {
            return Ok(());
        };
        let incoming_account_id = blob_account_id(&parsed);
        let blob_owned = blob.to_string();
        crate::credentials::with_state_lock_absorb(|st| {
            if let Some(a) = st.find_provider_account_mut(self.provider_id(), &account.key) {
                // One email can sign into several workspaces, each with its
                // own account_id and quota. Never let another workspace's
                // login replace this account's grant.
                let stored_account_id = a.identity_uuid.clone().or_else(|| {
                    parse_codex_blob(&a.secret_blob)
                        .ok()
                        .and_then(|p| blob_account_id(&p))
                });
                if let (Some(stored), Some(incoming)) = (&stored_account_id, &incoming_account_id) {
                    if stored != incoming {
                        anyhow::bail!(
                            "credential belongs to a different Codex workspace (account_id mismatch); not absorbed"
                        );
                    }
                }
                if expires_at >= a.expires_at {
                    a.secret_blob = blob_owned;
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

/// GET the usage endpoint, as `account_id`'s workspace when known.
fn fetch_usage_as(access_token: &str, account_id: Option<&str>) -> PResult<UsageSnapshot> {
    let url = usage_url();
    let mut request = http_agent()
        .get(&url)
        .set("Authorization", &format!("Bearer {access_token}"))
        .set("Content-Type", "application/json");
    if let Some(account_id) = account_id.filter(|id| !id.is_empty()) {
        request = request.set("ChatGPT-Account-Id", account_id);
    }
    let resp = request.call();
    let body: Value = match resp {
        Ok(r) => r
            .into_json()
            .map_err(|e| ProviderError::Other(format!("parsing codex usage: {e}")))?,
        Err(ureq::Error::Status(401, _)) => return Err(ProviderError::Auth),
        Err(ureq::Error::Status(429, _)) => {
            return Err(ProviderError::RateLimited {
                retry_after_secs: None,
            })
        }
        Err(ureq::Error::Status(code, _)) => {
            return Err(ProviderError::Other(format!(
                "codex usage endpoint returned HTTP {code}"
            )))
        }
        Err(e) => return Err(ProviderError::Transient(e.to_string())),
    };

    crate::providers::log_watched_fields("codex", &body, WATCHED_FIELDS);
    Ok(UsageSnapshot {
        windows: parse_usage_windows(&body),
        fetched_at: Utc::now(),
        plan: parse_plan(&body),
        reported: ReportedUsage {
            credits: parse_credits(&body),
            reset_grants: parse_reset_credits(&body),
            ..ReportedUsage::default()
        },
    })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Parsed shape of `auth.json` — only the fields this provider reads.
///
/// `pub(super)` (not private): `oauth.rs`'s CAS refresh needs to parse the
/// same shape (to pull `refresh_token` and check `last_refresh` staleness)
/// without duplicating this struct.
#[derive(Debug, Deserialize)]
struct AuthDotJson {
    #[serde(default)]
    pub(super) tokens: TokenData,
    /// RFC 3339 timestamp of the last successful refresh. Absent on a blob
    /// that has never been refreshed since login. With an opaque access
    /// token, the 8-day cadence from here is the refresh due time
    /// (`access_expires_at`), as in the Codex client.
    #[serde(default)]
    last_refresh: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct TokenData {
    #[serde(default)]
    pub(super) id_token: Option<String>,
    #[serde(default)]
    pub(super) access_token: String,
    #[serde(default)]
    pub(super) refresh_token: Option<String>,
    #[serde(default)]
    pub(super) account_id: Option<String>,
}

/// Codex's proactive refresh cadence for an access token whose expiry it
/// cannot read (`TOKEN_REFRESH_INTERVAL`, 8 days, in openai/codex
/// `login/src/auth/manager.rs`).
const REFRESH_INTERVAL_SECS: i64 = 8 * 86_400;

/// When a Codex access token is due for refresh (unix seconds), judged the
/// way the Codex client judges it (`proactive_refresh_reason`): the access
/// token's own JWT `exp`; else `last_refresh` plus the 8-day cadence. The
/// id_token's `exp` describes the ID token, not the access token, so it is
/// only a last resort for a blob with neither (it errs early). `None` when
/// nothing is known.
fn access_expires_at(
    access_token: &str,
    last_refresh: Option<&str>,
    id_token: Option<&str>,
) -> Option<i64> {
    let exp_of = |jwt: &str| jwt_payload_claims(jwt)?.get("exp")?.as_i64();
    exp_of(access_token)
        .or_else(|| {
            let at = chrono::DateTime::parse_from_rfc3339(last_refresh?).ok()?;
            Some(at.timestamp().saturating_add(REFRESH_INTERVAL_SECS))
        })
        .or_else(|| exp_of(id_token?))
}

fn blob_access_expires_at(parsed: &AuthDotJson) -> Option<i64> {
    access_expires_at(
        &parsed.tokens.access_token,
        parsed.last_refresh.as_deref(),
        parsed.tokens.id_token.as_deref(),
    )
}

/// Seconds from now until `expires_at`; 0 (refresh now) when unknown.
pub(super) fn expires_in_secs(expires_at: Option<i64>) -> i64 {
    expires_at
        .map(|exp| exp.saturating_sub(Utc::now().timestamp()))
        .unwrap_or(0)
}

/// The Codex workspace id of a parsed blob: `tokens.account_id`, else the
/// id_token's `chatgpt_account_id` claim (same precedence as capture).
fn blob_account_id(parsed: &AuthDotJson) -> Option<String> {
    parsed
        .tokens
        .account_id
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            parsed
                .tokens
                .id_token
                .as_deref()
                .and_then(jwt_payload_claims)?
                .get("https://api.openai.com/auth")
                .and_then(|p| p.get("chatgpt_account_id"))
                .and_then(|x| x.as_str())
                .map(String::from)
        })
}

fn parse_codex_blob(blob: &str) -> PResult<AuthDotJson> {
    let v: AuthDotJson = serde_json::from_str(blob)
        .map_err(|e| ProviderError::Other(format!("parsing codex auth.json: {e}")))?;
    if v.tokens.access_token.is_empty() {
        return Err(ProviderError::Other(format!(
            "codex auth.json has no tokens.access_token ({} blob)",
            crate::providers::trait_def::API_KEY_ONLY_MARK
        )));
    }
    Ok(v)
}

/// Resolve the Codex auth file path, honoring `$CODEX_HOME`. `pub(super)`
/// so `oauth.rs`'s CAS refresh resolves the same path this module uses for
/// capture/switching — a single source of truth for "where is auth.json".
/// Refuse to treat a fallback auth.json as the live login when Codex uses
/// another credential backend. The upstream default is file; explicit auto
/// can prefer keyring and therefore cannot safely be inferred from file presence.
fn ensure_file_backend(auth_path: &std::path::Path) -> PResult<()> {
    let config = auth_path.with_file_name("config.toml");
    let text = match std::fs::read_to_string(config) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(ProviderError::Io(error)),
    };
    let config: toml::Value = toml::from_str(&text).map_err(|_| {
        ProviderError::Other("cannot read Codex credential backend from invalid config.toml".into())
    })?;
    match config.get("cli_auth_credentials_store") {
        None => Ok(()),
        Some(mode) if mode.as_str() == Some("file") => Ok(()),
        _ => Err(ProviderError::Other("Codex uses a credential backend other than file; this account adapter cannot safely switch it".into())),
    }
}

fn auth_json_path() -> Option<PathBuf> {
    // An empty `CODEX_HOME` counts as unset (as in Codex itself and
    // `context_ledger::codex`); otherwise the path would be cwd-relative.
    if let Some(h) = crate::paths::path_env_var("CODEX_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(h).join("auth.json"));
    }
    Some(crate::paths::user_home()?.join(".codex").join("auth.json"))
}

/// Map a filesystem `io::Result` into `PResult`, naming the operation and
/// path on failure. A bare `?` on `create_dir_all` / `set_permissions` /
/// `write` / `rename` collapses into `ProviderError::Io`, which `Display`s as
/// just `"io: <message>"` — no indication of which of the 4 operations, or
/// which path, actually failed. `ProviderError::Other` carries the full
/// annotated string instead.
fn fs_ctx<T>(r: std::io::Result<T>, op: &str, path: &std::path::Path) -> PResult<T> {
    r.map_err(|e| ProviderError::Other(format!("while {op} on {}: {e}", path.display())))
}

/// Write `contents` to `path` atomically (tmp file in the same directory +
/// rename), matching the permissions the `codex` CLI itself uses: parent
/// directory `0700` (created if missing), file `0600`. Rename is atomic on
/// the same filesystem, so a concurrent reader never observes a partial
/// write.
///
/// H1 (v0.5.0 codeaudit): the tmp file is created with `create_new` +
/// `mode(0o600)` in a single `open()` call — never `std::fs::write` followed
/// by a separate `set_permissions`. That two-step sequence has a TOCTOU
/// window where the file exists at the umask-default mode (typically 0644)
/// before the chmod lands, during which another local user could read the
/// OAuth tokens. Mirrors `crate::store::write_private`.
///
/// Any failure between creating the tmp file and the final rename removes
/// the tmp file so a secret-bearing orphan never survives (H4 finding from
/// the same audit).
#[cfg(unix)]
fn write_auth_json_atomically(path: &std::path::Path, contents: &str) -> PResult<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let dir = path
        .parent()
        .ok_or_else(|| ProviderError::Other("auth.json path has no parent directory".into()))?;
    fs_ctx(std::fs::create_dir_all(dir), "create_dir_all", dir)?;
    fs_ctx(
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)),
        "set_permissions",
        dir,
    )?;

    // Tmp file lives in the same directory as the target so the rename below
    // is guaranteed to be on the same filesystem (atomic).
    let tmp_path = dir.join(format!(
        ".auth.json.tmp.{}.{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));

    // H1 (security codeaudit) + M9 (errors codeaudit) combined: create the
    // tmp file with mode 0600 via `OpenOptions::create_new(true).mode(0o600)`
    // in one syscall so no TOCTOU window exposes tokens to other local
    // users, and wrap the fs ops with `fs_ctx` so a failure reports which
    // operation on which path (not just "io: <msg>"). Clean up the tmp
    // file on any failure so a partial write doesn't leave a
    // secret-bearing orphan.
    let create_and_write = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(contents.as_bytes())?;
        // Durable before the rename: a crash must not leave a zero-length
        // auth.json (matches `store::write_private`).
        f.sync_all()
    })();
    if let Err(e) = fs_ctx(create_and_write, "open/write", &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs_ctx(std::fs::rename(&tmp_path, path), "rename", &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    // Best effort: persist the rename itself.
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// robustness-02 (v0.5.1 audit): a rename failure on Windows commonly means
/// another process (the real `codex` CLI, opened without `FILE_SHARE_DELETE`)
/// briefly holds `path` open — transient, so retry a few times with a short
/// backoff before giving up.
#[cfg(not(unix))]
const WINDOWS_RENAME_RETRIES: u32 = 3;
#[cfg(not(unix))]
const WINDOWS_RENAME_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(100);

#[cfg(not(unix))]
fn write_auth_json_atomically(path: &std::path::Path, contents: &str) -> PResult<()> {
    let dir = path
        .parent()
        .ok_or_else(|| ProviderError::Other("auth.json path has no parent directory".into()))?;
    fs_ctx(std::fs::create_dir_all(dir), "create_dir_all", dir)?;
    let tmp_path = dir.join(format!(
        ".auth.json.tmp.{}.{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    // robustness-02: clean up the tmp file (which holds the plaintext OAuth
    // blob being switched in) on ANY failure between creating it and
    // completing the rename, mirroring the unix impl above — previously a
    // write or rename failure here left a secret-bearing orphan on disk
    // forever.
    if let Err(e) = fs_ctx(std::fs::write(&tmp_path, contents), "write", &tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    let mut attempt = 0;
    loop {
        match fs_ctx(std::fs::rename(&tmp_path, path), "rename", &tmp_path) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < WINDOWS_RENAME_RETRIES => {
                attempt += 1;
                std::thread::sleep(WINDOWS_RENAME_RETRY_DELAY);
                let _ = e; // retrying; only the final failure is surfaced
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e);
            }
        }
    }
}

/// Decode a JWT and return its payload claims as a JSON map. Signature is not
/// verified — Codex's id_token is bearer-signed by OpenAI; we're only reading
/// claims we would trust the provider to have written. `pub(super)` so
/// `oauth.rs` can compute `expires_in_secs` from a freshly-refreshed
/// `access_token`/`id_token` the same way capture does.
fn jwt_payload_claims(jwt: &str) -> Option<serde_json::Map<String, Value>> {
    let mut parts = jwt.split('.');
    let _hdr = parts.next()?;
    let payload = parts.next()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()
        .or_else(|| {
            // Some producers pad; try the padded variant too.
            base64::engine::general_purpose::URL_SAFE
                .decode(payload)
                .ok()
        })?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    match v {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_credits_does_not_panic_on_multibyte_fraction() {
        let body = serde_json::json!({ "credits": { "balance": "1.a\u{20ac}" } });
        let _ = parse_credits(&body); // must not panic slicing mid-char
    }

    #[test]
    fn parse_credits_preserves_explicit_zero_and_omits_unknown() {
        // A zero balance still needs a Credits · 0 row in the menu.
        let body = serde_json::json!({ "credits": {
            "has_credits": false, "unlimited": false, "overage_limit_reached": false,
            "balance": "0", "approx_local_messages": [0, 0], "approx_cloud_messages": [0, 0]
        }});
        let credits = parse_credits(&body).unwrap();
        assert!(!credits.enabled);
        assert!(credits.balance.as_ref().unwrap().is_zero());
        assert!(parse_credits(&serde_json::json!({})).is_none());
        assert!(parse_credits(&serde_json::json!({ "credits": null })).is_none());
        assert!(parse_credits(&serde_json::json!({ "credits": "lots" })).is_none());
    }

    /// The live weekly-only Pro shape, with the lock flags set as given.
    fn weekly_body(pct: f64, rl_extra: Value) -> Value {
        let mut rl = serde_json::json!({
            "primary_window": {
                "used_percent": pct, "limit_window_seconds": 604800,
                "reset_after_seconds": 600000
            },
            "secondary_window": null
        });
        rl.as_object_mut()
            .unwrap()
            .extend(rl_extra.as_object().unwrap().clone());
        serde_json::json!({ "rate_limit": rl })
    }

    fn pcts(body: &Value) -> Vec<(String, Option<f64>)> {
        parse_usage_windows(body)
            .into_iter()
            .map(|w| (w.id, w.utilization))
            .collect()
    }

    #[test]
    fn provider_lock_flag_replaces_the_pct_guess() {
        // Codex says limited at 97%: the window reads locked.
        let b = weekly_body(97.0, serde_json::json!({ "limit_reached": true }));
        assert_eq!(pcts(&b), [("weekly".to_string(), Some(100.0))]);
        let b = weekly_body(97.0, serde_json::json!({ "allowed": false }));
        assert_eq!(pcts(&b), [("weekly".to_string(), Some(100.0))]);
        // Codex says NOT limited at 100%: it doesn't read as locked.
        let b = weekly_body(
            100.0,
            serde_json::json!({ "limit_reached": false, "allowed": true }),
        );
        assert_eq!(pcts(&b), [("weekly".to_string(), Some(99.0))]);
        // Below the line, an unlocked reading is untouched.
        let b = weekly_body(42.0, serde_json::json!({ "limit_reached": false }));
        assert_eq!(pcts(&b), [("weekly".to_string(), Some(42.0))]);
        // No flags at all (older shape): the percentages stand.
        let b = weekly_body(100.0, serde_json::json!({}));
        assert_eq!(pcts(&b), [("weekly".to_string(), Some(100.0))]);
    }

    #[test]
    fn provider_lock_lands_on_the_named_else_fullest_window() {
        let body = |kind: Value| {
            serde_json::json!({ "rate_limit": {
                "limit_reached": true,
                "rate_limit_reached_type": kind,
                "primary_window": { "used_percent": 80, "limit_window_seconds": 18000 },
                "secondary_window": { "used_percent": 60, "limit_window_seconds": 604800 }
            }})
        };
        let s = |p: f64| ("session".to_string(), Some(p));
        let w = |p: f64| ("weekly".to_string(), Some(p));
        assert_eq!(pcts(&body("secondary".into())), [s(80.0), w(100.0)]);
        assert_eq!(pcts(&body("weekly_limit".into())), [s(80.0), w(100.0)]);
        assert_eq!(pcts(&body("primary".into())), [s(100.0), w(60.0)]);
        // Unnamed or unrecognised: the fullest window is the one that hit.
        assert_eq!(pcts(&body(Value::Null)), [s(100.0), w(60.0)]);
        assert_eq!(pcts(&body("mystery".into())), [s(100.0), w(60.0)]);
    }

    #[test]
    fn reset_credits_become_a_reset_grant() {
        // The live shape with none banked: nothing to show.
        let none = serde_json::json!({ "rate_limit_reset_credits": {
            "available_count": 0, "applicable_available_count": 0
        }});
        assert!(parse_reset_credits(&none).is_empty());
        assert!(parse_reset_credits(&serde_json::json!({})).is_empty());
        let banked = serde_json::json!({ "rate_limit_reset_credits": {
            "available_count": 2, "applicable_available_count": 0
        }});
        let g = &parse_reset_credits(&banked)[0];
        assert_eq!(g.resets_left, 2);
        assert!(g.is_available() && !g.usable_now);
        assert_eq!(g.id, "codex-reset-credits-2");
        let usable = serde_json::json!({ "rate_limit_reset_credits": {
            "available_count": 1, "applicable_available_count": 1
        }});
        assert!(parse_reset_credits(&usable)[0].usable_now);
    }

    #[test]
    fn parse_credits_reports_a_balance_in_credits() {
        let body = serde_json::json!({ "credits": {
            "has_credits": true, "unlimited": false, "overage_limit_reached": false,
            "balance": "120"
        }});
        let c = parse_credits(&body).unwrap();
        assert!(c.enabled);
        let b = c.balance.unwrap();
        assert_eq!(b.unit, Money::CREDITS);
        assert_eq!(b.display(), "120");
        // A non-zero balance counts even if `has_credits` is off; decimals stay exact.
        let body = serde_json::json!({ "credits": { "has_credits": false, "balance": "12.50" } });
        assert_eq!(
            parse_credits(&body).unwrap().balance.unwrap().display(),
            "12.50"
        );
        // The live backend's ten decimal places are cut to two.
        let body =
            serde_json::json!({ "credits": { "has_credits": true, "balance": "636.4935245000" } });
        assert_eq!(
            parse_credits(&body).unwrap().balance.unwrap().display(),
            "636.49"
        );
    }

    #[test]
    fn parse_credits_flags_overage_and_unlimited() {
        let body = serde_json::json!({ "credits": {
            "has_credits": true, "unlimited": true, "overage_limit_reached": true, "balance": "junk"
        }});
        let c = parse_credits(&body).unwrap();
        assert!(c.unlimited);
        assert!(c.limit_reached);
        assert!(c.balance.is_none());
    }

    #[test]
    fn parse_plan_labels_paid_and_flags_free_as_lapsed() {
        let plan = |t: &str| parse_plan(&serde_json::json!({ "plan_type": t })).unwrap();
        assert_eq!(plan("prolite").label.as_deref(), Some("Pro Lite"));
        assert!(plan("prolite").active);
        assert_eq!(plan("plus").label.as_deref(), Some("Plus"));
        assert!(!plan("free").active);
        assert_eq!(plan("free").label.as_deref(), Some("Free"));
        assert!(parse_plan(&serde_json::json!({})).is_none());
    }

    #[test]
    fn parse_usage_current_shape_rate_limit_singular() {
        // The live 2026 shape: `rate_limit` → `primary_window`/`secondary_window`,
        // `used_percent` + `reset_after_seconds`.
        let body = serde_json::json!({
            "rate_limit": {
                "primary_window": { "used_percent": 42.0, "reset_after_seconds": 3600 },
                "secondary_window": { "used_percent": 79.0, "reset_after_seconds": 604800 }
            }
        });
        let w = parse_usage_windows(&body);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].id, "session");
        assert_eq!(w[0].label, "5h");
        assert_eq!(w[0].utilization, Some(42.0));
        assert!(w[0].resets_at.is_some());
        assert_eq!(w[1].id, "weekly");
        assert_eq!(w[1].label, "7d");
        assert_eq!(w[1].utilization, Some(79.0));
    }

    #[test]
    fn parse_usage_duration_maps_through_cache_to_correct_columns() {
        // Reproduce the live weekly-only account, then both windows in either
        // position. A weekly window near reset must still remain weekly.
        for (primary_seconds, secondary_seconds) in [
            (604_800, None),
            (18_000, Some(604_800)),
            (604_800, Some(18_000)),
        ] {
            let window = |seconds| {
                serde_json::json!({
                    "used_percent": if seconds == 604_800 { 40.0 } else { 12.0 },
                    "limit_window_seconds": seconds,
                    "reset_at": 1791047392_i64,
                    "reset_after_seconds": 60
                })
            };
            let body = serde_json::json!({"rate_limit": {
                "primary_window": window(primary_seconds),
                "secondary_window": secondary_seconds.map(window)
            }});
            let snapshot = UsageSnapshot {
                windows: parse_usage_windows(&body),
                fetched_at: Utc::now(),
                plan: parse_plan(&body),
                reported: ReportedUsage::default(),
            };
            let cache = crate::rows::cached_from_usage_snapshot(&snapshot);
            assert_eq!(cache.weekly_pct, Some(40.0));
            assert_eq!(cache.session_pct, secondary_seconds.map(|_| 12.0));
            assert_eq!(
                cache.weekly_reset.as_deref(),
                Some("2026-10-03T17:09:52+00:00")
            );
            if secondary_seconds.is_none() {
                assert!(cache.session_reset.is_none());
            }
        }
    }

    #[test]
    fn parse_usage_unknown_duration_is_not_mislabeled() {
        for duration in [
            serde_json::json!(3600),
            serde_json::json!(null),
            serde_json::json!("604800"),
        ] {
            let body = serde_json::json!({"rate_limit": {"primary_window": {
                "used_percent": 40, "limit_window_seconds": duration
            }}});
            assert!(parse_usage_windows(&body).is_empty());
        }
    }

    #[test]
    fn parse_usage_legacy_shape_rate_limits_plural() {
        // The older shape must still parse (backward tolerance).
        let body = serde_json::json!({
            "rate_limits": {
                "primary": { "used": 10.0, "resets_in_seconds": 60 },
                "secondary": { "used_percent": 20.0, "resets_in_seconds": 120 }
            }
        });
        let w = parse_usage_windows(&body);
        assert_eq!(w.len(), 2);
        assert_eq!(w[0].utilization, Some(10.0)); // `used` alias
        assert_eq!(w[1].utilization, Some(20.0));
    }

    #[test]
    fn parse_usage_free_plan_null_secondary_yields_only_primary() {
        // A free plan returns `secondary_window: null` — skip it, keep primary.
        let body = serde_json::json!({
            "rate_limit": {
                "primary_window": { "used_percent": 0.0, "reset_after_seconds": 300 },
                "secondary_window": serde_json::Value::Null
            }
        });
        let w = parse_usage_windows(&body);
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].id, "session");
        assert_eq!(w[0].utilization, Some(0.0));
    }

    #[test]
    fn parse_usage_missing_container_is_empty_not_panic() {
        assert!(parse_usage_windows(&serde_json::json!({})).is_empty());
        assert!(parse_usage_windows(&serde_json::json!({ "rate_limit": null })).is_empty());
    }

    #[test]
    fn parse_usage_absurd_reset_offset_does_not_panic() {
        let body = serde_json::json!({
            "rate_limit": { "primary_window": { "used_percent": 5.0, "reset_after_seconds": i64::MAX } }
        });
        let w = parse_usage_windows(&body);
        assert_eq!(w.len(), 1);
        assert!(w[0].resets_at.is_some()); // clamped, not overflowed
    }

    #[test]
    fn identity_and_capabilities_are_locked() {
        let p = CodexProvider;
        assert_eq!(p.provider_id(), "codex");
        assert_eq!(p.display_name(), "Codex");
        let caps = p.capabilities();
        assert!(caps.supports_usage);
        // H3 (v0.5.0 codeaudit, closed): `write_active_account` below is a
        // real, tested implementation, and state v2 (`State::providers`) now
        // gives Codex a place to store a second account to switch to, wired
        // through `main.rs`/`menubar.rs` — see the module doc RESOLVED note.
        assert!(caps.supports_switching);
        assert!(caps.supports_launch);
        assert!(caps.supports_remove);
        assert!(caps.supports_email_capture);
        assert_eq!(caps.secret_backend, SecretBackend::File);
        assert_eq!(caps.capture_mode, CaptureMode::CredsOnDisk);
        assert_eq!(p.window_order(), &["session", "weekly"]);
    }

    #[test]
    fn launch_modes_use_codex_native_resume() {
        use crate::providers::trait_def::LaunchMode;
        let fresh = launch_command(LaunchMode::Fresh);
        assert_eq!(fresh.get_program(), "codex");
        assert_eq!(fresh.get_args().count(), 0);
        let resume = launch_command(LaunchMode::Continue);
        assert_eq!(
            resume.get_args().collect::<Vec<_>>(),
            vec!["resume", "--last"]
        );
    }

    #[test]
    fn write_active_account_rejects_malformed_blob() {
        // A blob missing tokens.access_token must not be written to disk —
        // parse_codex_blob's validation runs before any filesystem write.
        let p = CodexProvider;
        let id = IdentitySnapshot {
            email: None,
            uuid: None,
            display_name: None,
            native_blob: Value::Null,
        };
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(dir.path().to_str().unwrap()), || {
            let bad_blob = serde_json::json!({ "tokens": { "refresh_token": "rt" } }).to_string();
            assert!(p.write_active_account(&bad_blob, &id).is_err());
            assert!(!dir.path().join("auth.json").exists());
        });
    }

    #[test]
    fn wrong_account_rotation_cannot_replace_live_or_saved_credentials() {
        let _cfg = crate::store::ScopedConfigDir::new();
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(dir.path().to_str().unwrap()), || {
            let a = make_blob("a@example.com", 4_000_000_000);
            let b = make_blob("b@example.com", 4_000_000_001);
            let captured = capture_blob(a.clone()).unwrap();
            CodexProvider
                .write_active_account(&a, &captured.identity)
                .unwrap();
            assert!(CodexProvider.mirror_rotated_token(&b).is_err());
            assert_eq!(
                std::fs::read_to_string(dir.path().join("auth.json")).unwrap(),
                a
            );
            assert!(CodexProvider
                .absorb_credential(&AccountKey::new("codex", "a@example.com"), &b)
                .is_err());
        });
    }

    #[test]
    fn mirror_rotated_token_writes_the_blob_where_the_vendor_reads_it() {
        // `mirror_rotated_token` logs via `logging::log`, which resolves
        // `store::config_dir()` — that panics in tests without a
        // `HOME_OVERRIDE` installed (see the tripwire in `store::config_dir`).
        // Unrelated to `$CODEX_HOME` below; just satisfies that tripwire.
        let _cfg = crate::store::ScopedConfigDir::new();
        let p = CodexProvider;
        let dir = tempfile::tempdir().unwrap();
        let codex_home = dir.path().join("codex-home");
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(codex_home.to_str().unwrap()), || {
            let blob = make_blob("rotated@example.com", Utc::now().timestamp() + 3600);
            let captured = capture_blob(blob.clone()).unwrap();
            p.write_active_account(&blob, &captured.identity).unwrap();
            p.mirror_rotated_token(&blob).unwrap();
            let auth_path = codex_home.join("auth.json");
            let on_disk = std::fs::read_to_string(&auth_path).unwrap();
            assert_eq!(on_disk, blob);
        });
    }

    #[test]
    fn switch_account_writes_auth_json_atomically() {
        let p = CodexProvider;
        let id = IdentitySnapshot {
            email: Some("switcher@example.com".into()),
            uuid: None,
            display_name: None,
            native_blob: Value::Null,
        };
        let dir = tempfile::tempdir().unwrap();
        let codex_home = dir.path().join("codex-home-nonexistent");
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(codex_home.to_str().unwrap()), || {
            let blob = make_blob("switcher@example.com", Utc::now().timestamp() + 3600);
            p.write_active_account(&blob, &id).unwrap();

            let auth_path = codex_home.join("auth.json");
            assert!(auth_path.exists());
            let on_disk = std::fs::read_to_string(&auth_path).unwrap();
            assert_eq!(on_disk, blob);

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&auth_path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
                let dir_mode = std::fs::metadata(&codex_home).unwrap().permissions().mode();
                assert_eq!(dir_mode & 0o777, 0o700);
            }
        });
    }

    #[test]
    #[cfg(unix)]
    fn write_auth_json_atomically_names_the_failing_operation() {
        // Skip under root (e.g. some CI containers): root ignores the 0o000
        // permission bit this test relies on to force create_dir_all to fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping: running as root, permission bits are not enforced");
            return;
        }
        use std::os::unix::fs::PermissionsExt;

        let base = tempfile::tempdir().unwrap();
        let readonly = base.path().join("readonly-parent");
        std::fs::create_dir(&readonly).unwrap();
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o000)).unwrap();

        // `dir` (readonly-parent/subdir) doesn't exist yet, and its parent
        // has no write permission, so `create_dir_all` must fail here.
        let target = readonly.join("subdir").join("auth.json");
        let err = write_auth_json_atomically(&target, "{}")
            .expect_err("create_dir_all under a read-only parent must fail");
        let msg = err.to_string();

        // Restore permissions so the tempdir can be cleaned up regardless of
        // the assertion outcome below.
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            msg.contains("create_dir_all"),
            "error should name the failing operation: {msg}"
        );
        assert!(
            msg.contains("subdir"),
            "error should include the failing path: {msg}"
        );
    }

    #[test]
    fn switch_account_round_trips_through_absorb() {
        // Switch to A, absorb() the file we just wrote → identify_credential
        // reports A. Switch to B, absorb again → reports B. This is the
        // guarantee `credentials::absorb_before_switch` / the fsnotify
        // watcher depend on: whatever we just wrote is exactly what a fresh
        // read (and identity extraction) produces.
        let p = CodexProvider;
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(dir.path().to_str().unwrap()), || {
            let id_a = IdentitySnapshot {
                email: Some("a@example.com".into()),
                uuid: None,
                display_name: None,
                native_blob: Value::Null,
            };
            let blob_a = make_blob("a@example.com", Utc::now().timestamp() + 3600);
            p.write_active_account(&blob_a, &id_a).unwrap();
            let on_disk_a = std::fs::read_to_string(dir.path().join("auth.json")).unwrap();
            let key_a = p.identify_credential(&on_disk_a).unwrap();
            assert_eq!(key_a, AccountKey::new("codex", "a@example.com"));

            let id_b = IdentitySnapshot {
                email: Some("b@example.com".into()),
                uuid: None,
                display_name: None,
                native_blob: Value::Null,
            };
            let blob_b = make_blob("b@example.com", Utc::now().timestamp() + 3600);
            p.write_active_account(&blob_b, &id_b).unwrap();
            let on_disk_b = std::fs::read_to_string(dir.path().join("auth.json")).unwrap();
            let key_b = p.identify_credential(&on_disk_b).unwrap();
            assert_eq!(key_b, AccountKey::new("codex", "b@example.com"));
        });
    }

    #[test]
    #[cfg(unix)]
    fn write_auth_json_creates_with_mode_0600_atomically() {
        // H1: the file must never be observable at the umask-default mode —
        // it must be created 0600 in the same syscall that creates it, not
        // written then chmod'd afterwards.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        write_auth_json_atomically(&path, r#"{"tokens":{"access_token":"at"}}"#).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    #[cfg(unix)]
    fn write_auth_json_cleans_up_tmp_file_on_rename_failure() {
        // H1/H4: if the final rename fails (simulated here by pointing the
        // target at a path whose parent doesn't exist so create_dir_all
        // succeeds but we then swap the target to a directory, forcing
        // rename() to fail with EISDIR), the tmp file must not survive.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("auth.json");
        // Make the rename destination itself a non-empty directory so
        // std::fs::rename(file -> dir) fails.
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keepme"), b"x").unwrap();

        let result = write_auth_json_atomically(&target, r#"{"tokens":{"access_token":"at"}}"#);
        assert!(result.is_err());

        // No leftover `.auth.json.tmp.*` files in the directory.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".auth.json.tmp.")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "orphaned tmp file(s) left behind: {leftovers:?}"
        );
    }

    /// robustness-02 (v0.5.1 audit), Windows path: a rename failure must not
    /// leak the secret-bearing tmp file, mirroring the unix test above.
    /// Windows-only because the `#[cfg(not(unix))]` impl this exercises only
    /// compiles there; CI runs this on the Windows runner.
    #[test]
    #[cfg(not(unix))]
    fn write_auth_json_cleans_up_tmp_file_on_rename_failure_windows() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("auth.json");
        // Make the rename destination itself a non-empty directory so
        // std::fs::rename(file -> dir) fails on every retry attempt too.
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keepme"), b"x").unwrap();

        let result = write_auth_json_atomically(&target, r#"{"tokens":{"access_token":"at"}}"#);
        assert!(result.is_err());

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".auth.json.tmp.")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "orphaned tmp file(s) left behind: {leftovers:?}"
        );
    }

    /// robustness-02, Windows path: a transient rename failure that clears up
    /// on its own (mirroring a vendor CLI briefly holding the file open)
    /// must succeed via the retry loop rather than failing immediately.
    #[test]
    #[cfg(not(unix))]
    fn write_auth_json_retries_transient_rename_failure_windows() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("auth.json");
        // Occupy the destination with a directory so the FIRST rename
        // attempt fails, then remove it from a background thread shortly
        // after so a later retry attempt succeeds.
        std::fs::create_dir(&target).unwrap();
        let target_clone = target.clone();
        let remover = std::thread::spawn(move || {
            std::thread::sleep(WINDOWS_RENAME_RETRY_DELAY);
            let _ = std::fs::remove_dir(&target_clone);
        });
        let result = write_auth_json_atomically(&target, r#"{"tokens":{"access_token":"at"}}"#);
        remover.join().unwrap();
        assert!(result.is_ok(), "expected the retry to eventually succeed");
        let on_disk = std::fs::read_to_string(&target).unwrap();
        assert_eq!(on_disk, r#"{"tokens":{"access_token":"at"}}"#);
    }

    #[test]
    fn switch_account_missing_secret_errors() {
        // Defense in depth: an empty/absent secret blob (the caller couldn't
        // find one in state) must surface a clean error, not panic or write
        // garbage to auth.json.
        let p = CodexProvider;
        let id = IdentitySnapshot {
            email: None,
            uuid: None,
            display_name: None,
            native_blob: Value::Null,
        };
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(dir.path().to_str().unwrap()), || {
            let err = p.write_active_account("", &id).unwrap_err();
            assert!(matches!(err, ProviderError::NotLoggedIn));
            assert!(!dir.path().join("auth.json").exists());
        });
    }

    #[test]
    fn parse_stored_blob_extracts_tokens() {
        let blob = serde_json::json!({
            "tokens": {
                "access_token": "at",
                "refresh_token": "rt",
                "account_id": "acc-1",
            }
        })
        .to_string();
        let g = CodexProvider.parse_stored_blob(&blob).unwrap();
        assert_eq!(g.access, "at");
        assert_eq!(g.refresh.as_deref(), Some("rt"));
    }

    #[test]
    fn parse_stored_blob_rejects_missing_access_token() {
        let blob = serde_json::json!({
            "tokens": { "refresh_token": "rt" }
        })
        .to_string();
        assert!(matches!(
            CodexProvider.parse_stored_blob(&blob),
            Err(ProviderError::Other(_))
        ));
    }

    #[test]
    fn patch_stored_blob_updates_access_and_preserves_refresh() {
        let blob = serde_json::json!({
            "tokens": {
                "access_token": "old",
                "refresh_token": "keep-me",
            }
        })
        .to_string();
        let grant = TokenGrant {
            access: "new".into(),
            refresh: None,
            expires_in_secs: 60,
        };
        let out = CodexProvider.patch_stored_blob(&blob, &grant).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let t = v.get("tokens").unwrap();
        assert_eq!(t.get("access_token").and_then(|x| x.as_str()), Some("new"));
        assert_eq!(
            t.get("refresh_token").and_then(|x| x.as_str()),
            Some("keep-me")
        );
    }

    fn make_id_token(email: &str, exp: i64) -> String {
        let hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({ "email": email, "exp": exp })
                .to_string()
                .as_bytes(),
        );
        format!("{hdr}.{payload}.sig")
    }

    fn make_blob(email: &str, exp: i64) -> String {
        let id_token = make_id_token(email, exp);
        serde_json::json!({
            "tokens": {
                "id_token": id_token,
                "access_token": "at",
                "refresh_token": "rt"
            }
        })
        .to_string()
    }

    #[test]
    fn identify_credential_extracts_email_from_id_token() {
        let blob = make_blob("user@example.com", 4_000_000_000);
        let k = CodexProvider.identify_credential(&blob).unwrap();
        assert_eq!(k.provider, "codex");
        assert_eq!(k.key, "user@example.com");
    }

    #[test]
    fn identify_credential_returns_none_without_id_token() {
        // No id_token in tokens => no way to identify.
        let blob = serde_json::json!({
            "tokens": { "access_token": "at", "refresh_token": "rt" }
        })
        .to_string();
        assert!(CodexProvider.identify_credential(&blob).is_none());
    }

    #[test]
    fn credential_freshness_reports_fresh_for_far_future_exp() {
        let blob = make_blob("u@e.com", Utc::now().timestamp() + 3600);
        assert_eq!(
            CodexProvider.credential_freshness(&blob),
            CredentialFreshness::Fresh
        );
    }

    #[test]
    fn credential_freshness_reports_expired_for_past_exp() {
        let blob = make_blob("u@e.com", 1);
        assert_eq!(
            CodexProvider.credential_freshness(&blob),
            CredentialFreshness::Expired
        );
    }

    #[test]
    fn usage_request_names_the_chatgpt_workspace() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/wham/usage", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut headers = Vec::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                    break;
                }
                headers.push(line.trim().to_ascii_lowercase());
            }
            let body = "{}";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            headers
        });
        let blob = serde_json::json!({
            "tokens": {
                "id_token": make_id_token("u@e.com", 4_000_000_000),
                "access_token": "at",
                "account_id": "ws-1",
            }
        })
        .to_string();
        crate::endpoints::set_test_override(crate::endpoints::Endpoint::CodexUsage, Some(&url));
        let result = CodexProvider.fetch_account_usage("at", &blob);
        crate::endpoints::set_test_override(crate::endpoints::Endpoint::CodexUsage, None);
        result.unwrap();
        let headers = server.join().unwrap();
        assert!(
            headers.iter().any(|h| h == "chatgpt-account-id: ws-1"),
            "{headers:?}"
        );
    }

    #[test]
    fn access_token_expiry_comes_from_the_access_token_not_the_id_token() {
        // The Codex client judges the access token by its own `exp`; an
        // expired id_token says nothing about it.
        let now = Utc::now().timestamp();
        let blob = serde_json::json!({
            "tokens": {
                "id_token": make_id_token("u@e.com", 1),
                "access_token": make_id_token("u@e.com", now + 7200),
                "refresh_token": "rt",
            }
        })
        .to_string();
        assert_eq!(
            CodexProvider.credential_freshness(&blob),
            CredentialFreshness::Fresh
        );
        let grant = CodexProvider.parse_stored_blob(&blob).unwrap();
        assert!((7100..=7200).contains(&grant.expires_in_secs), "{grant:?}");
        // An opaque access token is due 8 days after `last_refresh`, the
        // Codex client's scheduled-refresh cadence.
        let last = (Utc::now() - chrono::Duration::days(1)).to_rfc3339();
        let blob = serde_json::json!({
            "tokens": {
                "id_token": make_id_token("u@e.com", 1),
                "access_token": "opaque",
                "refresh_token": "rt",
            },
            "last_refresh": last,
        })
        .to_string();
        let grant = CodexProvider.parse_stored_blob(&blob).unwrap();
        let seven_days = 7 * 86_400;
        assert!(
            (seven_days - 60..=seven_days).contains(&grant.expires_in_secs),
            "{grant:?}"
        );
    }

    #[test]
    fn credential_paths_uses_codex_home_when_set() {
        // Serialised across the crate via `env_lock::ENV_LOCK` — no other
        // test can flip `$CODEX_HOME` mid-assertion.
        crate::env_lock::scoped_env_var("CODEX_HOME", Some("/tmp/codex-fixture"), || {
            let paths = CodexProvider.credential_paths();
            assert_eq!(paths.len(), 1);
            assert!(paths[0].ends_with("auth.json"));
            assert!(paths[0].starts_with("/tmp/codex-fixture"));
        });
    }

    #[test]
    fn absorb_credential_for_wrong_provider_is_noop() {
        // absorb_credential must ignore keys belonging to a different
        // provider — never touch Claude's slot from Codex or vice versa.
        let k = AccountKey::new("claude", "x@e.com");
        assert!(CodexProvider.absorb_credential(&k, "irrelevant").is_ok());
    }

    #[test]
    fn absorb_credential_updates_existing_provider_account_in_state() {
        // A rotated blob for an ALREADY-captured account must land in
        // state.providers["codex"] via `with_state_lock_absorb` — the state
        // v2 equivalent of Claude's `absorb_credential`.
        let _cfg = crate::store::ScopedConfigDir::new();
        crate::credentials::with_state_lock(|_| {
            let mut st = crate::store::State::load()?;
            st.upsert_provider_account(
                "codex",
                crate::store::ProviderAccount {
                    key: "user@example.com".into(),
                    secret_blob: make_blob("user@example.com", 1000),
                    access_token: "old-at".into(),
                    refresh_token: "old-rt".into(),
                    expires_at: 1000,
                    identity_email: Some("user@example.com".into()),
                    identity_uuid: None,
                    identity_display_name: None,
                    identity_native_blob: Value::Null,
                    cached_usage: None,
                    notif_state: Default::default(),
                    needs_relogin: false,
                    no_subscription: false,
                    plan: None,
                },
            );
            st.save()
        })
        .unwrap();

        let new_blob = make_blob("user@example.com", 5_000_000_000);
        let k = AccountKey::new("codex", "user@example.com");
        CodexProvider.absorb_credential(&k, &new_blob).unwrap();

        let st = crate::store::State::load().unwrap();
        let a = st
            .find_provider_account("codex", "user@example.com")
            .unwrap();
        assert_eq!(a.access_token, "at");
        assert_eq!(a.expires_at, 5_000_000_000);
        assert_eq!(a.secret_blob, new_blob);
    }

    #[test]
    fn absorb_credential_without_refresh_token_keeps_stored_grant() {
        let _cfg = crate::store::ScopedConfigDir::new();
        crate::credentials::with_state_lock(|_| {
            let mut st = crate::store::State::load()?;
            st.upsert_provider_account(
                "codex",
                crate::store::ProviderAccount {
                    key: "user@example.com".into(),
                    secret_blob: make_blob("user@example.com", 1000),
                    access_token: "old-at".into(),
                    refresh_token: "old-rt".into(),
                    expires_at: 1000,
                    identity_email: Some("user@example.com".into()),
                    identity_uuid: None,
                    identity_display_name: None,
                    identity_native_blob: Value::Null,
                    cached_usage: None,
                    notif_state: Default::default(),
                    needs_relogin: true,
                    no_subscription: false,
                    plan: None,
                },
            );
            st.save()
        })
        .unwrap();
        let no_rt = serde_json::json!({"tokens": {
            "id_token": make_id_token("user@example.com", 5_000_000_000i64),
            "access_token": "at"
        }})
        .to_string();
        let k = AccountKey::new("codex", "user@example.com");
        CodexProvider.absorb_credential(&k, &no_rt).unwrap();
        let st = crate::store::State::load().unwrap();
        let a = st
            .find_provider_account("codex", "user@example.com")
            .unwrap();
        assert_eq!(a.refresh_token, "old-rt");
        // The refresh-token-less event is not a re-login: the flag, access
        // token and stored blob are all left alone.
        assert!(a.needs_relogin, "must not clear needs_relogin");
        assert_eq!(a.access_token, "old-at");
        assert_eq!(a.secret_blob, make_blob("user@example.com", 1000));
        assert_eq!(a.expires_at, 1000);
    }

    #[test]
    fn absorb_credential_does_not_create_a_new_account() {
        // Absorb must never CREATE an account from a bare fsnotify event —
        // only refresh one that was already captured through
        // `capture_current_login`.
        let _cfg = crate::store::ScopedConfigDir::new();
        let blob = make_blob("nobody@example.com", 5_000_000_000);
        let k = AccountKey::new("codex", "nobody@example.com");
        CodexProvider.absorb_credential(&k, &blob).unwrap();
        let st = crate::store::State::load().unwrap();
        assert!(st
            .find_provider_account("codex", "nobody@example.com")
            .is_none());
    }

    #[test]
    fn empty_codex_home_is_treated_as_unset() {
        let _cfg = crate::store::ScopedConfigDir::new();
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(""), || {
            let p = auth_json_path();
            assert_ne!(p, Some(PathBuf::from("auth.json")));
            if let Some(p) = p {
                assert!(p.ends_with(".codex/auth.json"), "{p:?}");
            }
        });
    }

    #[test]
    fn absorb_credential_refuses_a_different_workspace_for_the_same_email() {
        let _cfg = crate::store::ScopedConfigDir::new();
        let blob_for = |acct: &str, exp: i64| {
            serde_json::json!({"tokens": {
                "id_token": make_id_token("user@example.com", exp),
                "access_token": "at-new",
                "refresh_token": "rt-new",
                "account_id": acct
            }})
            .to_string()
        };
        crate::credentials::with_state_lock(|_| {
            let mut st = crate::store::State::load()?;
            st.upsert_provider_account(
                "codex",
                crate::store::ProviderAccount {
                    key: "user@example.com".into(),
                    secret_blob: blob_for("ws-personal", 1000),
                    access_token: "old-at".into(),
                    refresh_token: "old-rt".into(),
                    expires_at: 1000,
                    identity_email: Some("user@example.com".into()),
                    identity_uuid: Some("ws-personal".into()),
                    identity_display_name: None,
                    identity_native_blob: Value::Null,
                    cached_usage: None,
                    notif_state: Default::default(),
                    needs_relogin: false,
                    no_subscription: false,
                    plan: None,
                },
            );
            st.save()
        })
        .unwrap();
        // Loading the email-keyed entry upgrades it to email#workspace.
        let k = AccountKey::new("codex", "user@example.com#ws-personal");
        let team = blob_for("ws-team", 5_000_000_000);
        assert!(CodexProvider.absorb_credential(&k, &team).is_err());
        let st = crate::store::State::load().unwrap();
        let a = st
            .find_provider_account("codex", "user@example.com#ws-personal")
            .unwrap();
        assert_eq!(a.refresh_token, "old-rt", "other workspace must not absorb");
        // Same workspace still absorbs.
        let same = blob_for("ws-personal", 5_000_000_000);
        CodexProvider.absorb_credential(&k, &same).unwrap();
        let st = crate::store::State::load().unwrap();
        let a = st
            .find_provider_account("codex", "user@example.com#ws-personal")
            .unwrap();
        assert_eq!(a.refresh_token, "rt-new");
    }

    #[test]
    fn jwt_payload_claims_decodes_email() {
        // {"alg":"none"}.{"email":"user@example.com","exp":1234567890}
        let hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"email":"user@example.com","exp":1234567890}"#);
        let jwt = format!("{hdr}.{payload}.sig");
        let claims = jwt_payload_claims(&jwt).unwrap();
        assert_eq!(
            claims.get("email").and_then(|x| x.as_str()),
            Some("user@example.com")
        );
        assert_eq!(claims.get("exp").and_then(|x| x.as_i64()), Some(1234567890));
    }

    #[test]
    fn parse_usage_reset_offset_is_clamped_to_400_days() {
        let reset_after = |secs: i64| {
            let body = serde_json::json!({
                "rate_limit": { "primary_window": { "used_percent": 1.0, "reset_after_seconds": secs } }
            });
            let w = parse_usage_windows(&body);
            (w[0].resets_at.unwrap() - Utc::now()).num_seconds()
        };
        let day = 60 * 60 * 24;
        // An ordinary 30d offset passes through untouched.
        assert!((reset_after(30 * day) - 30 * day).abs() < 60);
        // A hostile offset is capped at exactly 400d, not rejected or wrapped.
        assert!((reset_after(i64::MAX / 4) - 400 * day).abs() < 60);
        // A negative offset clamps to "now".
        assert!(reset_after(-5000).abs() < 60);
    }

    #[test]
    fn capture_current_login_missing_auth_json_is_none() {
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(dir.path().to_str().unwrap()), || {
            assert!(CodexProvider.capture_current_login().unwrap().is_none());
        });
    }

    #[test]
    fn capture_current_login_unreadable_auth_json_is_io_error() {
        // A directory squatting on the auth.json path: the read fails with
        // something other than NotFound, which must surface rather than
        // masquerade as "not logged in".
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("auth.json")).unwrap();
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(dir.path().to_str().unwrap()), || {
            assert!(matches!(
                CodexProvider.capture_current_login(),
                Err(ProviderError::Io(_))
            ));
        });
    }

    #[test]
    fn credential_freshness_reports_expires_in_within_skew_and_fresh_beyond() {
        let soon = make_blob("u@e.com", Utc::now().timestamp() + 60);
        match CodexProvider.credential_freshness(&soon) {
            CredentialFreshness::ExpiresIn(d) => assert!(d.as_secs() > 0 && d.as_secs() <= 60),
            other => panic!("expected ExpiresIn, got {other:?}"),
        }
        let later = make_blob("u@e.com", Utc::now().timestamp() + 3600);
        assert_eq!(
            CodexProvider.credential_freshness(&later),
            CredentialFreshness::Fresh
        );
    }

    /// Windows-only rename-retry path: a rename that can never succeed (the
    /// target is a non-empty directory) must be retried with backoff before
    /// the error surfaces, and must not leave the tmp file behind.
    #[cfg(not(unix))]
    #[test]
    fn write_auth_json_atomically_writes_and_retries_failed_rename() {
        let dir = tempfile::tempdir().unwrap();
        let ok_path = dir.path().join("auth.json");
        write_auth_json_atomically(&ok_path, "{\"a\":1}").unwrap();
        assert_eq!(std::fs::read_to_string(&ok_path).unwrap(), "{\"a\":1}");

        let blocked = dir.path().join("blocked");
        std::fs::create_dir_all(blocked.join("child")).unwrap();
        let started = std::time::Instant::now();
        assert!(write_auth_json_atomically(&blocked, "x").is_err());
        assert!(
            started.elapsed() >= WINDOWS_RENAME_RETRY_DELAY * (WINDOWS_RENAME_RETRIES - 1),
            "rename failure was not retried"
        );
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".auth.json.tmp")
            })
            .count();
        assert_eq!(leftovers, 0);
    }

    use crate::providers;
    use crate::providers::Provider;
    use crate::test_support::codex_login_response;

    #[test]
    fn codex_browser_login_uses_vendor_contract_and_rejects_missing_identity() {
        let provider = providers::codex::CodexProvider;
        let spec = provider.login_spec();
        assert_eq!(spec.redirect_port, Some(1455));
        assert_eq!(spec.redirect_host, "127.0.0.1");
        assert_eq!(spec.redirect_path, "/auth/callback");
        assert_eq!(
            spec.token_request,
            providers::trait_def::TokenRequestStyle::Form
        );
        let captured = provider
            .complete_login(&codex_login_response("b@example.com", "account-b"))
            .unwrap();
        assert_eq!(captured.identity.email.as_deref(), Some("b@example.com"));
        assert_eq!(captured.identity.uuid.as_deref(), Some("account-b"));
        let blob: serde_json::Value = serde_json::from_str(&captured.secret_blob).unwrap();
        assert_eq!(blob["tokens"]["account_id"], "account-b");
        assert_eq!(
            blob["tokens"]["oauth_provenance"]["client_id"],
            providers::codex::oauth::CLIENT_ID
        );
        assert!(provider
            .complete_login(&serde_json::json!({"access_token": "at", "refresh_token": "rt"}))
            .is_err());
        assert!(provider
            .complete_login(
                &serde_json::json!({"access_token": "at", "refresh_token": "rt", "id_token": "invalid"})
            )
            .is_err());
    }

    #[test]
    fn codex_non_file_backend_is_rejected_before_drain_or_write() {
        let _cfg = crate::store::ScopedConfigDir::new();
        let dir = tempfile::tempdir().unwrap();
        crate::env_lock::scoped_env_var("CODEX_HOME", Some(dir.path().to_str().unwrap()), || {
            let provider = providers::codex::CodexProvider;
            let captured = provider
                .complete_login(&codex_login_response("a@example.com", "a"))
                .unwrap();
            let path = dir.path().join("auth.json");
            std::fs::write(&path, "stale-fallback").unwrap();
            for mode in ["keyring", "auto", "ephemeral"] {
                std::fs::write(
                    dir.path().join("config.toml"),
                    format!("cli_auth_credentials_store = \"{mode}\"\n"),
                )
                .unwrap();
                assert!(provider.client_status().is_err());
                assert!(provider.capture_current_login().is_err());
                assert!(provider.read_active_slot().is_err());
                assert!(provider.credential_paths().is_empty());
                assert!(provider
                    .write_active_account(&captured.secret_blob, &captured.identity)
                    .is_err());
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "stale-fallback");
            }
            std::fs::write(
                dir.path().join("config.toml"),
                "cli_auth_credentials_store = \"file\"\n",
            )
            .unwrap();
            provider
                .write_active_account(&captured.secret_blob, &captured.identity)
                .unwrap();
            assert_eq!(
                provider
                    .capture_current_login()
                    .unwrap()
                    .unwrap()
                    .identity
                    .email
                    .as_deref(),
                Some("a@example.com")
            );
        });
    }
}

impl crate::providers::ContextSource for CodexProvider {
    fn collect_context(
        &self,
        project: Option<&std::path::Path>,
    ) -> Result<Vec<crate::context_ledger::LedgerItem>, crate::context_ledger::LedgerError> {
        context::collect(project)
    }

    fn input_usd_per_million(&self) -> f64 {
        5.0 // ballpark; not tied to one model
    }
}
