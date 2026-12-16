// The provider trait surface below is the crate's provider-facing API: several
// items are only consumed by feature-gated per-provider impls (or by callers
// yet to land), so dead-code warnings on the trait/enum surface itself are
// noise rather than signal. R2-CRAFT-01: narrowed from the previous crate-wide
// #![allow(dead_code)] on providers/mod.rs to just this file (and state.rs).

//! Provider trait scaffolding.
//!
//! This is the core-agents-refactor v1 trait definition: one `Box<dyn Provider>`
//! per module, registered by `providers::init()` in `mod.rs`. The trait is
//! live and dispatched in production: `menubar` (account list, capture menu,
//! switch/refresh) and the `main` command handlers resolve providers via
//! `providers::get(slug)` / `providers::all()` and call `capabilities()`,
//! capture, and active-refresh through this surface.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;

/// Errors returned from any `Provider` method. Kept small and structured so
/// menu code can decide how to surface each variant (silence, retry, warn,
/// disable auto-swap) without string-matching.
#[derive(Debug)]
pub(crate) enum ProviderError {
    /// The provider does not implement this operation. Default trait methods
    /// return this so callers can distinguish "not yet built" from "failed".
    Unsupported,
    /// No captured account / stored token for this provider on this host.
    NotLoggedIn,
    /// Provider quota endpoint told us to back off.
    RateLimited { retry_after_secs: Option<u64> },
    /// Credentials refused / expired / revoked upstream.
    Auth,
    /// Transient network / server error worth retrying with backoff.
    Transient(String),
    /// Local filesystem / keychain / sqlite IO error.
    Io(std::io::Error),
    /// Anything else; carries a short human string for logs.
    Other(String),
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderError::Unsupported => write!(f, "unsupported"),
            ProviderError::NotLoggedIn => write!(f, "not logged in"),
            ProviderError::RateLimited { retry_after_secs } => match retry_after_secs {
                Some(s) => write!(f, "rate limited (retry after {}s)", s),
                None => write!(f, "rate limited"),
            },
            ProviderError::Auth => write!(f, "auth error"),
            ProviderError::Transient(s) => write!(f, "transient: {}", s),
            ProviderError::Io(e) => write!(f, "io: {}", e),
            ProviderError::Other(s) => write!(f, "{}", s),
        }
    }
}

impl std::error::Error for ProviderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ProviderError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ProviderError {
    fn from(e: std::io::Error) -> Self {
        ProviderError::Io(e)
    }
}

pub(crate) type PResult<T> = std::result::Result<T, ProviderError>;

/// Coarse window classification used by analytics modules (burn-rate,
/// cost-tracking) that don't need the full `UsageWindow` metadata but do need
/// to distinguish "the ~5h session bucket" from "the ~7d weekly bucket."
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Window {
    Session,
    Weekly,
}

/// OAuth-style token grant, decoded to the shape the core needs for refresh
/// scheduling. Providers translate their own on-disk blob to/from this shape
/// via `parse_stored_blob` / `patch_stored_blob`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct TokenGrant {
    pub(crate) access: String,
    pub(crate) refresh: Option<String>,
    /// Seconds from issuance until the access token expires. Providers whose
    /// blob only stores an absolute expiry compute this at parse time.
    pub(crate) expires_in_secs: i64,
}

/// One rate-limit / quota window as displayed in the menu. `id` is a stable
/// per-provider slug ("session", "weekly", "opus", ...); `label` is what the
/// menu prints. `utilization` is a percentage in `0.0..=100.0`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct UsageWindow {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) utilization: Option<f64>,
    pub(crate) resets_at: Option<DateTime<Utc>>,
}

/// Snapshot of every usage window a provider reports for a single account.
/// `Vec`, not a map — order is provider-defined and deterministic without
/// depending on serde's `preserve_order` feature.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct UsageSnapshot {
    pub(crate) windows: Vec<UsageWindow>,
    pub(crate) fetched_at: DateTime<Utc>,
    /// The account's plan, when the usage response reports it (Codex's
    /// `plan_type`). `None` when the provider only exposes it elsewhere —
    /// see [`PlanCheck::check_plan`].
    #[serde(default)]
    pub(crate) plan: Option<PlanStatus>,
    /// Extra figures the provider itself reported alongside the windows
    /// (credits, where the week's usage went, per-model limits). Never an
    /// estimate — empty when the provider reported nothing meaningful.
    #[serde(default)]
    pub(crate) reported: ReportedUsage,
}

/// Provider-reported extras beyond the fixed session/weekly windows. Every
/// provider fills the parts its API exposes; the menu renders them once,
/// generically. All fields default so a cache written before they existed
/// (or a provider that reports none of them) round-trips cleanly.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ReportedUsage {
    /// Credits / extra-usage spend, when the provider reports any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) credits: Option<Credits>,
    /// How this week's usage splits across the provider's products/surfaces
    /// (Claude: Claude Code / Chats / Cowork / Other), in provider order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) breakdown: Vec<UsageShare>,
    /// Extra limits scoped to one model or surface (e.g. a "Fable" weekly
    /// bucket), beyond the fixed windows. `label` is display-ready.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) scoped_limits: Vec<UsageWindow>,
    /// One-shot usage-limit reset grants the provider is offering this account
    /// (Claude's `cedar_ember` promo resets). Empty when none are banked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) reset_grants: Vec<ResetGrant>,
}

impl ReportedUsage {
    pub(crate) fn is_empty(&self) -> bool {
        self.credits.is_none()
            && self.breakdown.is_empty()
            && self.scoped_limits.is_empty()
            && self.reset_grants.is_empty()
    }
}

/// A one-shot usage-limit reset the provider has banked for this account — the
/// thing Anthropic hands out as a launch/referral promo (`cedar_ember`). A
/// grant with `resets_left >= 1` is still available; `usable_now` is true only
/// when it can be spent right now (typically the account is at its limit).
/// Provider-agnostic so a Codex equivalent can fill the same shape.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ResetGrant {
    /// Stable grant id — the dedup key for "already notified" and the value
    /// POSTed to claim it.
    pub(crate) id: String,
    /// Human label the provider gives the grant (e.g. "Claude Opus 5.5
    /// launch: one usage-limit reset for Pro and Max").
    #[serde(default)]
    pub(crate) label: String,
    /// How many resets remain on this grant (0 == already spent).
    #[serde(default)]
    pub(crate) resets_left: u32,
    /// Whether the reset can be claimed right now (vs. banked until the
    /// account actually hits a limit, or still in cooldown).
    #[serde(default)]
    pub(crate) usable_now: bool,
    /// When the grant expires and can no longer be claimed, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expires_at: Option<DateTime<Utc>>,
    /// The limits a claim would clear, each with its current usage %, as the
    /// provider reports them (Claude: `clears` + `percent_used`, keyed
    /// `five_hour`, `seven_day`, `seven_day_overage_included`, …). Empty when
    /// the provider doesn't say (Codex).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) clears: Vec<ClearedLimit>,
}

/// One limit a reset grant clears, and how full it is right now.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct ClearedLimit {
    pub(crate) key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pct: Option<f64>,
}

impl Eq for ClearedLimit {}

/// Provider keys for the 5-hour session and the weekly window.
pub(crate) const SESSION_LIMIT_KEY: &str = "five_hour";
pub(crate) const WEEKLY_LIMIT_KEY: &str = "seven_day";

impl ResetGrant {
    /// A grant worth surfacing: it still has a reset left to spend.
    pub(crate) fn is_available(&self) -> bool {
        self.resets_left >= 1
    }

    fn clears_key(&self, key: &str) -> bool {
        self.clears.iter().any(|c| c.key == key)
    }

    /// Clears the 5-hour session limit.
    pub(crate) fn clears_session(&self) -> bool {
        self.clears_key(SESSION_LIMIT_KEY)
    }

    /// Clears the weekly limit.
    pub(crate) fn clears_weekly(&self) -> bool {
        self.clears_key(WEEKLY_LIMIT_KEY)
    }

    /// Claiming now would give something back: the provider allows it and at
    /// least one limit it clears has usage on it. A grant whose only target is
    /// an empty bucket (e.g. a weekly-capped Claude account, where it clears
    /// just the unused extra-usage bucket) is spent for nothing — not ready.
    /// When the provider doesn't list what it clears, trust `usable_now`.
    pub(crate) fn is_ready(&self) -> bool {
        self.is_available()
            && self.usable_now
            && (self.clears.is_empty()
                || self.clears.iter().any(|c| c.pct.is_some_and(|p| p > 0.0)))
    }
}

/// Marker in the error a vendor-slot read returns for an API-key-only blob
/// (no OAuth login). `lifecycle` matches on it; keep both ends on this const.
pub(crate) const API_KEY_ONLY_MARK: &str = "API-key-only";

/// An exact amount of money or credits: `amount_minor / 10^exponent` in
/// `unit`. Kept in integer minor units so formatting never drifts through a
/// float. `unit` is an ISO currency code ("USD") or [`Money::CREDITS`] for a
/// provider's own credit unit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Money {
    pub(crate) amount_minor: i64,
    #[serde(default)]
    pub(crate) exponent: u32,
    pub(crate) unit: String,
}

impl Money {
    /// `unit` for amounts in a provider's own credits rather than a currency.
    pub(crate) const CREDITS: &'static str = "credits";
    /// Largest exponent we'll format; anything bigger is a garbled response.
    const MAX_EXPONENT: u32 = 12;
    /// `amount_minor` standing for "unlimited" (see `Credits::spendable`):
    /// ranks above any real amount and renders as "unlimited".
    const UNLIMITED_MINOR: i64 = i64::MAX;

    pub(crate) fn new(amount_minor: i64, exponent: u32, unit: impl Into<String>) -> Option<Self> {
        (exponent <= Self::MAX_EXPONENT).then(|| Money {
            amount_minor,
            exponent,
            unit: unit.into(),
        })
    }

    /// Parse a plain decimal string ("120", "12.50", "-3.1") exactly.
    /// Anything else (exponents, junk, too many digits) is `None`.
    pub(crate) fn from_decimal_str(s: &str, unit: impl Into<String>) -> Option<Self> {
        let s = s.trim();
        let (neg, digits) = match s.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, s),
        };
        let (int, frac) = digits.split_once('.').unwrap_or((digits, ""));
        if int.is_empty() && frac.is_empty() {
            return None;
        }
        if !int.chars().chain(frac.chars()).all(|c| c.is_ascii_digit()) {
            return None;
        }
        let exponent = u32::try_from(frac.len()).ok()?;
        let joined = format!("{int}{frac}");
        let mut amount: i64 = if joined.is_empty() {
            0
        } else {
            joined.parse().ok()?
        };
        if neg {
            amount = -amount;
        }
        Money::new(amount, exponent, unit)
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.amount_minor == 0
    }

    /// Display form: "$12.34", "€5.00", "12.34 CAD", or "120" for credits.
    pub(crate) fn display(&self) -> String {
        self.render(false)
    }

    /// Whole units only, rounded down: "$627" for $627.06. For tight spots
    /// like an account row; `display` keeps the exact figure.
    pub(crate) fn display_whole(&self) -> String {
        self.render(true)
    }

    fn render(&self, whole_only: bool) -> String {
        if self.amount_minor == Self::UNLIMITED_MINOR {
            return "unlimited".to_string();
        }
        // `Deserialize` bypasses `new`'s exponent check; a corrupt cached value
        // must not overflow `pow` (panic) or wrap it to 0 (divide by zero).
        if self.exponent > Self::MAX_EXPONENT {
            return format!("{}e-{} {}", self.amount_minor, self.exponent, self.unit)
                .trim_end()
                .to_string();
        }
        let scale = 10i128.pow(self.exponent);
        let abs = i128::from(self.amount_minor).abs();
        let whole = group_thousands(abs / scale);
        let number = if self.exponent == 0 || whole_only {
            whole
        } else {
            format!(
                "{whole}.{:0width$}",
                abs % scale,
                width = self.exponent as usize
            )
        };
        let sign = if self.amount_minor < 0 { "-" } else { "" };
        let symbol = match self.unit.to_ascii_uppercase().as_str() {
            "USD" => Some("$"),
            "EUR" => Some("€"),
            "GBP" => Some("£"),
            _ => None,
        };
        match symbol {
            Some(sym) => format!("{sign}{sym}{number}"),
            None if self.unit.eq_ignore_ascii_case(Self::CREDITS) || self.unit.is_empty() => {
                format!("{sign}{number}")
            }
            None => format!("{sign}{number} {}", self.unit),
        }
    }
}

/// "1234567" → "1,234,567".
fn group_thousands(n: i128) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Credits / extra-usage spend as the provider reports it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Credits {
    /// Credits / extra usage is switched on for the account.
    #[serde(default)]
    pub(crate) enabled: bool,
    /// The provider reports unlimited credits.
    #[serde(default)]
    pub(crate) unlimited: bool,
    /// The spend cap / overage limit has been hit.
    #[serde(default)]
    pub(crate) limit_reached: bool,
    /// Spent so far in the current period.
    #[serde(default)]
    pub(crate) used: Option<Money>,
    /// The spend cap for the period.
    #[serde(default)]
    pub(crate) limit: Option<Money>,
    /// Remaining prepaid balance.
    #[serde(default)]
    pub(crate) balance: Option<Money>,
}

impl Credits {
    /// Worth showing at all: switched on, capped, or carrying a non-zero
    /// figure. An all-off, all-zero report is noise and maps to `None`.
    pub(crate) fn is_meaningful(&self) -> bool {
        self.enabled
            || self.unlimited
            || self.limit_reached
            || [&self.used, &self.limit, &self.balance]
                .into_iter()
                .flatten()
                .any(|m| !m.is_zero())
    }

    /// Money that can still be spent right now: the smaller of the wallet
    /// balance and what's left under the spend cap, whichever are reported.
    /// `None` when credits are off, the cap is reached, nothing is reported,
    /// or nothing is left — i.e. "can this account keep working on credits".
    /// Unlimited credits are always spendable (until the cap is reported
    /// reached), whatever balance is reported.
    pub(crate) fn spendable(&self) -> Option<Money> {
        if !(self.enabled || self.unlimited) || self.limit_reached {
            return None;
        }
        if self.unlimited {
            let unit = [&self.balance, &self.limit, &self.used]
                .into_iter()
                .flatten()
                .next()
                .map_or(Money::CREDITS, |m| m.unit.as_str());
            return Some(Money {
                amount_minor: Money::UNLIMITED_MINOR,
                exponent: 0,
                unit: unit.to_string(),
            });
        }
        let under_cap = match (&self.limit, &self.used) {
            (Some(limit), Some(used))
                if limit.unit == used.unit && limit.exponent == used.exponent =>
            {
                Some(Money {
                    amount_minor: limit.amount_minor - used.amount_minor,
                    ..limit.clone()
                })
            }
            (Some(limit), None) => Some(limit.clone()),
            _ => None,
        };
        let left = match (&self.balance, under_cap) {
            (Some(b), Some(c)) if b.unit == c.unit && b.exponent == c.exponent => {
                if c.amount_minor < b.amount_minor {
                    c
                } else {
                    b.clone()
                }
            }
            (Some(b), _) => b.clone(),
            (None, Some(c)) => c,
            (None, None) => return None,
        };
        (left.amount_minor > 0).then_some(left)
    }
}

/// One product/surface's share of the week's usage, as the provider reports it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct UsageShare {
    /// Provider's stable key ("claude_code", "chat", …).
    #[serde(default)]
    pub(crate) key: String,
    /// Display name ("Claude Code", "Chats", …).
    pub(crate) label: String,
    /// Share of the week's usage, `0.0..=100.0`.
    pub(crate) percent: f64,
}

/// What plan an account is on, and whether it still pays for one. A lapsed
/// plan (`active == false`) is rendered as "-" with an explanation, never
/// polled for usage, and never a swap target — uniformly across providers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct PlanStatus {
    /// Short human label ("Max 20x", "Pro", "Free", …) when known.
    pub(crate) label: Option<String>,
    pub(crate) active: bool,
}

/// Identity fields we know about an account. All optional so a provider with
/// only a UUID (opencode, qwen-code) can still populate what it has; the raw
/// vendor blob rides along in `native_blob` for round-tripping.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct IdentitySnapshot {
    pub(crate) email: Option<String>,
    pub(crate) uuid: Option<String>,
    pub(crate) display_name: Option<String>,
    pub(crate) native_blob: Value,
}

/// Where the provider stores its secret bytes. state.json holds only a
/// pointer (`secret_ref`) to one of these backends; the token itself never
/// lives inside state.json.
#[derive(Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SecretBackend {
    Keychain,
    File,
    Sqlite,
}

/// Result of `capture_current_login`: identity + the exact secret bytes we
/// need to persist plus the decoded token grant for refresh math.
#[derive(Clone, Debug)]
pub(crate) struct CapturedAccount {
    pub(crate) identity: IdentitySnapshot,
    pub(crate) secret_blob: String,
    pub(crate) tokens: TokenGrant,
}

/// A provider's browser login: OAuth 2.0 authorization code + PKCE (RFC 7636)
/// with a loopback redirect — the flow every vendor CLI's own `login` runs.
/// One engine (`crate::login`) drives it for every provider; a provider only
/// describes its endpoints here and turns the token response into its own
/// credential blob in [`LoginFlow::complete_login`].
#[derive(Clone, Debug)]
pub(crate) struct LoginSpec {
    pub(crate) authorize_url: &'static str,
    pub(crate) token_url: &'static str,
    pub(crate) client_id: &'static str,
    pub(crate) scopes: &'static [&'static str],
    /// Loopback redirect port; `None` = any free port. Some vendors register
    /// one fixed port (Codex: 1455).
    pub(crate) redirect_port: Option<u16>,
    /// A second registered port, used when `redirect_port` stays busy
    /// (Codex: 1457, as in openai/codex `login/src/server.rs`).
    pub(crate) fallback_redirect_port: Option<u16>,
    /// Registered loopback host (localhost or the IPv4 loopback literal).
    pub(crate) redirect_host: &'static str,
    /// Loopback redirect path, e.g. `/callback`.
    pub(crate) redirect_path: &'static str,
    /// Vendor-specific authorize query params, added verbatim.
    pub(crate) extra_authorize_params: &'static [(&'static str, &'static str)],
    /// Authorize param that pre-fills the sign-in email, if the vendor has one.
    pub(crate) login_hint_param: Option<&'static str>,
    pub(crate) token_request: TokenRequestStyle,
}

/// How the authorization-code exchange is encoded.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum TokenRequestStyle {
    /// JSON body; `include_state` echoes `state` (Anthropic expects it).
    Json { include_state: bool },
    /// `application/x-www-form-urlencoded` (RFC 6749 §4.1.3).
    Form,
}

/// Runtime metadata used by the shared handoff policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClientStatus {
    pub(crate) running: bool,
    pub(crate) busy: bool,
    pub(crate) account_key: Option<String>,
    pub(crate) account_id: Option<String>,
    pub(crate) handoff_token: Option<String>,
}

/// How to launch the vendor CLI after a swap. Providers that don't shell out
/// (reporting-only) may ignore this.
#[derive(Copy, Clone, Debug)]
pub(crate) enum LaunchMode {
    Fresh,
    Continue,
}

/// Amber / red thresholds for menu row coloring. Providers may override in
/// `Provider::severity_bands` if their quota semantics differ.
#[derive(Copy, Clone, Debug)]
pub(crate) struct SeverityBands {
    pub(crate) amber: f64,
    pub(crate) red: f64,
}

/// How a provider onboards a new account. The menu's "Add account" flow uses
/// this to pick between the on-disk credential capture UX (read whatever the
/// vendor CLI already persisted) and the paste-an-API-key UX (prompt the
/// user for a raw key + optional nickname).
#[derive(Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CaptureMode {
    /// Read credentials that the vendor CLI wrote to disk / keychain during
    /// its own `login` flow (Claude, Codex, ...).
    CredsOnDisk,
    /// Accept a raw API key pasted by the user (OpenRouter, DeepSeek, ...).
    ApiKey,
}

/// Runtime feature flags a provider exposes so menu code can decide what UI
/// elements to render (Switch row, usage rows, capture entry, ...).
///
/// H3 (v0.5.0 codeaudit): `supports_switching`, `supports_launch`, and
/// `supports_remove` are read directly by the menu builder to decide whether
/// to construct a "Switch to this account" / "Launch client" / "Remove…" row
/// at all — they must stay truthful. Before this fix, `supports_switching`
/// alone gated BOTH the Switch row and the Launch row (a provider whose
/// `write_active_account` was wired but which had no launcher would still
/// get a Launch row that always errored), and the Remove row wasn't gated on
/// anything.
#[derive(Copy, Clone, Debug)]
pub(crate) struct Capabilities {
    pub(crate) supports_usage: bool,
    pub(crate) supports_switching: bool,
    /// True only if `launch_client` is actually wired to spawn the vendor
    /// CLI. Independent of `supports_switching` — a provider can support one
    /// without the other (e.g. `write_active_account` implemented, no client
    /// launcher yet).
    pub(crate) supports_launch: bool,
    /// True if removing a captured account (dropping it from state.json) is
    /// safe for this provider. Defaults to `true` for every provider that
    /// sets it explicitly — removing an account is a generic state.json
    /// operation every provider can, in principle, support — but stays an
    /// explicit field so a future provider needing extra cleanup (e.g.
    /// deleting an on-disk auth file) can flip it off until that's wired.
    pub(crate) supports_remove: bool,
    /// Declared provider metadata; asserted by each provider's tests, not
    /// read by the app yet.
    #[allow(dead_code)]
    pub(crate) supports_email_capture: bool,
    #[allow(dead_code)]
    pub(crate) secret_backend: SecretBackend,
    pub(crate) capture_mode: CaptureMode,
}

/// Stable per-provider identity for an account. `provider` is the owning
/// provider's slug (matches `Provider::provider_id`); `key` is the lowercased
/// account identifier (email or UUID) used to locate the account in state.
///
/// Used by the credential-sync subsystem so a provider-agnostic watcher can
/// route a blob it just read from disk back to the right account slot
/// without needing to know per-provider schemas.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct AccountKey {
    pub(crate) provider: String,
    pub(crate) key: String,
}

impl AccountKey {
    pub(crate) fn new(provider: impl Into<String>, key: impl Into<String>) -> Self {
        AccountKey {
            provider: provider.into(),
            key: key.into().to_ascii_lowercase(),
        }
    }
}

/// How fresh a stored credential blob is relative to `now`. Returned by
/// `CredentialSync::credential_freshness` so a provider-agnostic sync layer can
/// compare rotations across paths without knowing per-provider timestamps.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CredentialFreshness {
    /// Access token has significant remaining life (> refresh skew).
    Fresh,
    /// Access token expires within `Duration` — refresh soon.
    ExpiresIn(Duration),
    /// Access token has already expired (still refreshable if the refresh
    /// token is intact, but no longer usable as a bearer).
    Expired,
    /// The blob could not be parsed as a credential (corrupt / wrong shape).
    Invalid,
    /// Provider did not implement freshness detection.
    Unknown,
}

impl CredentialFreshness {
    /// Order for "pick the freshest of several blobs": Fresh > ExpiresIn(long
    /// remaining) > ExpiresIn(short) > Expired > Invalid > Unknown. Used by
    /// the last-chance fallback when re-reading credential paths.
    pub(crate) fn rank(&self) -> i64 {
        match self {
            CredentialFreshness::Fresh => i64::MAX,
            CredentialFreshness::ExpiresIn(d) => d.as_secs() as i64,
            CredentialFreshness::Expired => -1,
            CredentialFreshness::Invalid => -2,
            CredentialFreshness::Unknown => -3,
        }
    }

    /// True if we consider this blob still usable as-is (bearer + refresh).
    /// `Expired` is deliberately not usable — we want to hand out fresh
    /// access tokens only.
    pub(crate) fn is_usable(&self) -> bool {
        matches!(
            self,
            CredentialFreshness::Fresh | CredentialFreshness::ExpiresIn(_)
        )
    }
}

/// One provider (Claude, Codex, opencode, ...). Registered once at startup
/// via `providers::init()`; every method is called through `&dyn Provider`.
///
/// The core trait covers only what every provider has: its identity, its
/// UI flags, and how its accounts are keyed and labelled. Everything a
/// provider may or may not support is a separate capability trait, reached
/// through an accessor that returns `None` when the provider lacks it — a
/// caller asks for the capability and handles its absence, instead of
/// calling a method that answers `Unsupported`.
pub(crate) trait Provider: Send + Sync + 'static {
    // --- Identity of the provider itself ---

    /// Stable machine-readable slug: "claude", "codex", "opencode", ...
    fn provider_id(&self) -> &'static str;

    /// Human-facing name for menu headers and status rows.
    fn display_name(&self) -> &'static str;

    /// Feature flags — see `Capabilities`.
    fn capabilities(&self) -> Capabilities;

    /// Amber / red utilization thresholds for menu coloring.
    fn severity_bands(&self) -> SeverityBands {
        SeverityBands {
            amber: 80.0,
            red: 90.0,
        }
    }

    /// Order in which `UsageWindow::id`s should render in the menu.
    fn window_order(&self) -> &'static [&'static str] {
        &[]
    }

    /// The percent at which a window counts as used up (blocked, never a swap
    /// target). Whole-percent providers keep the default 100: a reading of 99
    /// is a true value in [99, 100) with room left. A provider reporting exact
    /// fractions overrides it.
    fn blocked_pct(&self) -> f64 {
        crate::autoswap::policy::BLOCKED_PCT
    }

    /// Whether usage readings are whole percents (a reading `p` is a true
    /// value in `[p, p + 1)`). Exact-fraction providers return `false`.
    fn whole_percent(&self) -> bool {
        true
    }

    /// After a switch to `key`: the notice to show when a running client keeps
    /// its old login in memory and must be restarted to use the new one.
    /// `None` (the default) when clients pick up the swap on their own.
    fn restart_notice(&self, _key: &str) -> Option<String> {
        None
    }

    /// Whether a window's usage can only rise until its reset. When `true`, a
    /// reading lower than the cached one for the same window and the same
    /// reset time is a stale answer and the cached value is kept
    /// (`rows::keep_higher_same_window`). `false` (the default) takes every
    /// reading as it comes.
    fn usage_only_rises(&self) -> bool {
        false
    }

    /// The bundled 16px PNG shown beside this provider's rows, if any.
    fn icon_png16(&self) -> Option<&'static [u8]> {
        None
    }

    /// The command a user runs to sign in with the vendor CLI (shown in
    /// "Fix: log in with `…`" hints). `None` = no CLI login to suggest.
    fn cli_login_hint(&self) -> Option<&'static str> {
        None
    }

    /// Env var whose presence pins the vendor CLI to a token of its own,
    /// bypassing the stored login (so a switch would be silently ignored).
    fn env_override_var(&self) -> Option<&'static str> {
        None
    }

    /// The plan label to show for `account`. Default: the label the provider
    /// last reported, or "Free" for a lapsed subscription.
    fn plan_label(&self, account: &crate::store::ProviderAccount) -> Option<String> {
        match (&account.plan, account.no_subscription) {
            (Some(p), _) => Some(p.clone()),
            (None, true) => Some("Free".to_string()),
            (None, false) => None,
        }
    }

    /// Adopt this provider's accounts from a state.json written before every
    /// provider lived under `providers.<slug>` (`root` is the whole raw file).
    /// Called on load only when `providers.<slug>` is absent or empty.
    fn adopt_legacy_state(&self, root: &Value) -> Option<LegacyAccounts> {
        let _ = root;
        None
    }

    // --- Account identity helpers ---

    /// The key a stored account should have under this build's keying, when
    /// it differs from `account.key` (an older build keyed it differently).
    /// `State::from_value` renames such entries on load. Default: never.
    fn upgraded_account_key(&self, account: &crate::store::ProviderAccount) -> Option<String> {
        let _ = account;
        None
    }

    /// Stable per-provider key used inside state.json's `providers.<slug>
    /// .accounts.<key>` namespace. Default: lowercased email, then UUID,
    /// then a short hash of `native_blob`.
    fn account_identifier(&self, id: &IdentitySnapshot) -> String {
        id.email
            .as_ref()
            .map(|e| e.to_ascii_lowercase())
            .or_else(|| id.uuid.clone())
            .unwrap_or_else(|| format!("anon-{}", short_hash(&id.native_blob)))
    }

    // --- Capabilities (None = the provider doesn't have it) ---

    /// Reading the login the vendor CLI persisted on this host.
    fn login_capture(&self) -> Option<&dyn LoginCapture> {
        None
    }

    /// Onboarding an account from a pasted API key.
    fn api_key_capture(&self) -> Option<&dyn ApiKeyCapture> {
        None
    }

    /// usagio's own browser sign-in for this provider.
    fn login_flow(&self) -> Option<&dyn LoginFlow> {
        None
    }

    /// Decoding, patching and refreshing the stored credential blob.
    fn token_lifecycle(&self) -> Option<&dyn TokenLifecycle> {
        None
    }

    /// Fetching usage from the provider's usage endpoint.
    fn usage_source(&self) -> Option<&dyn UsageSource> {
        None
    }

    /// Asking which plan an account is on, separately from usage.
    fn plan_check(&self) -> Option<&dyn PlanCheck> {
        None
    }

    /// Reading and writing the vendor CLI's active login (switching).
    fn active_slot(&self) -> Option<&dyn ActiveSlot> {
        None
    }

    /// Draining a running client that caches credentials before a switch.
    /// Absent = the client is stateless and needs no handoff.
    fn client_handoff(&self) -> Option<&dyn ClientHandoff> {
        None
    }

    /// Launching the vendor CLI.
    fn launcher(&self) -> Option<&dyn Launcher> {
        None
    }

    /// Following rotations the vendor CLI writes to disk (fsnotify sync,
    /// proactive refresh, and the invalid_grant last-chance fallback).
    fn credential_sync(&self) -> Option<&dyn CredentialSync> {
        None
    }

    /// Keeping a stored account's identity/plan metadata current, from the
    /// vendor CLI's live identity and from the provider's profile endpoint.
    fn identity_refresh(&self) -> Option<&dyn IdentityRefresh> {
        None
    }

    /// Spending a banked usage-limit reset (`ReportedUsage::reset_grants`).
    fn reset_claim(&self) -> Option<&dyn ResetClaim> {
        None
    }

    /// Reading the vendor CLI's local session transcripts (Context Ledger).
    fn context_source(&self) -> Option<&dyn ContextSource> {
        None
    }
}

/// Accounts recovered from a pre-v3 state.json by
/// [`Provider::adopt_legacy_state`].
#[derive(Clone, Debug, Default)]
pub(crate) struct LegacyAccounts {
    pub(crate) accounts: Vec<crate::store::ProviderAccount>,
    /// Raw entries that were not usable accounts; kept verbatim (each carries
    /// a `key` so the save guard still counts it).
    pub(crate) unparsed: Vec<Value>,
    pub(crate) active: Option<String>,
    /// Lowercased account key → sign-in window store.
    pub(crate) login_stores: std::collections::HashMap<String, String>,
}

/// What an identity refresh learned about an account.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IdentityUpdate {
    pub(crate) identity: IdentitySnapshot,
    /// New plan label, when the provider reported one.
    pub(crate) plan: Option<String>,
    /// Whether the subscription is active, when known.
    pub(crate) subscription_active: Option<bool>,
}

/// Keeps stored identity metadata (plan, org, display name) current.
pub(crate) trait IdentityRefresh: Send + Sync {
    /// Merge the identity the vendor CLI currently reports (`live`, from
    /// `ActiveSlot::read_active_identity`) into the stored ACTIVE account.
    /// `None` = nothing to change (or `live` is a different login).
    fn merge_live_identity(
        &self,
        account: &crate::store::ProviderAccount,
        live: &IdentitySnapshot,
    ) -> Option<IdentityUpdate>;

    /// Re-read the account's identity/plan from the provider (one network
    /// request). `None` = unreachable or unchanged-shape response.
    fn fetch_identity(
        &self,
        access_token: &str,
        account: &crate::store::ProviderAccount,
    ) -> Option<IdentityUpdate>;

    /// Minimum seconds between background `fetch_identity` calls per account.
    fn refresh_interval_secs(&self) -> i64 {
        1800
    }

    /// Back-off after a failed `fetch_identity`.
    fn retry_interval_secs(&self) -> i64 {
        300
    }

    /// Whether `account` lacks identity the provider needs to write it into
    /// the active slot (then a switch calls `fetch_identity` first).
    fn needs_backfill(&self, account: &crate::store::ProviderAccount) -> bool {
        let _ = account;
        false
    }
}

/// What spending a reset grant did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaimOutcome {
    /// The reset went through; `cleared` names the limits it cleared.
    Reset { cleared: Vec<String> },
    /// The provider accepted the request but nothing changed (status text).
    NoChange(String),
}

/// Spends a banked usage-limit reset. SPENDS a one-shot grant: only ever
/// called from an explicit user action.
pub(crate) trait ResetClaim: Send + Sync {
    fn claim_reset(
        &self,
        access_token: &str,
        account: &crate::store::ProviderAccount,
        grant_id: &str,
    ) -> std::result::Result<ClaimOutcome, String>;
}

/// What the vendor CLI loads into every turn's context (instructions, skills,
/// MCP tools, …), for the Context Ledger (`usagio context`).
pub(crate) trait ContextSource: Send + Sync {
    /// Every context item the CLI would load for `project` (or globally).
    fn collect_context(
        &self,
        project: Option<&std::path::Path>,
    ) -> Result<Vec<crate::context_ledger::LedgerItem>, crate::context_ledger::LedgerError>;

    /// Input price (USD per million tokens) of the CLI's default model, for
    /// the per-turn cost estimate.
    fn input_usd_per_million(&self) -> f64;

    /// Other names `usagio context --provider` accepts for this provider.
    fn context_aliases(&self) -> &'static [&'static str] {
        &[]
    }
}

/// A capability a caller cannot do without: `Unsupported` when absent.
pub(crate) fn require<C: ?Sized>(capability: Option<&C>) -> PResult<&C> {
    capability.ok_or(ProviderError::Unsupported)
}

/// Reads whatever the vendor CLI persisted on this host.
pub(crate) trait LoginCapture: Send + Sync {
    /// `Ok(None)` means "nothing captured / not logged in".
    fn capture_current_login(&self) -> PResult<Option<CapturedAccount>>;
}

/// Registers an account onboarded via a pasted API key.
pub(crate) trait ApiKeyCapture: Send + Sync {
    /// `nickname` is the user-supplied label (used for menu display and, for
    /// providers that can't derive an email from the key alone, for
    /// `account_identifier`); `key` is the raw API key.
    fn capture_api_key(&self, nickname: String, key: String) -> PResult<CapturedAccount>;
}

/// usagio's own browser login (the "Renew login…" action). A provider
/// without it is signed in through the vendor CLI.
pub(crate) trait LoginFlow: Send + Sync {
    /// The authorization endpoints and client parameters of the login.
    fn login_spec(&self) -> LoginSpec;

    /// Turn a successful authorization-code exchange (the token endpoint's
    /// JSON response) into a captured account: identity resolved from the
    /// provider (never trusted from the window) plus the credential blob the
    /// vendor CLI would have written.
    fn complete_login(&self, token_response: &Value) -> PResult<CapturedAccount>;

    /// Client secrets for the code exchange, tried in order until one is not
    /// `invalid_client`. Empty (the default) for a public PKCE client that
    /// sends none; Google's installed-app clients need theirs.
    fn client_secrets(&self) -> Vec<String> {
        Vec::new()
    }

    /// The credential to store when a fresh login (`fresh`) renews an account
    /// already holding `stored`. Defaults to the fresh one; a provider whose
    /// vendor CLI keeps other fields in the same credential merges them over.
    fn merge_renewed_blob(&self, stored: &str, fresh: &str) -> String {
        let _ = stored;
        fresh.to_string()
    }

    /// The vendor's account page for "Open account…", opened in the account's
    /// own sign-in window store (so it shows that account, signed in).
    fn account_page_url(&self) -> Option<&'static str> {
        None
    }

    /// Whether the vendor lets this login run in usagio's embedded sign-in
    /// window. `false` sends it (and "Open account…") to the default browser:
    /// Google refuses sign-in inside embedded web views ("browser not
    /// supported", `disallowed_useragent`).
    fn embedded_window_allowed(&self) -> bool {
        true
    }
}

/// The stored credential blob's token lifecycle.
pub(crate) trait TokenLifecycle: Send + Sync {
    /// Decode the vendor's on-disk credential bytes to a `TokenGrant`.
    fn parse_stored_blob(&self, blob: &str) -> PResult<TokenGrant>;

    /// Merge a fresh `TokenGrant` back into the vendor blob (typically after
    /// a refresh); returns the bytes to persist.
    fn patch_stored_blob(&self, blob: &str, grant: &TokenGrant) -> PResult<String>;

    /// Refresh an access token using the stored refresh token.
    fn refresh_token(&self, refresh: &str) -> PResult<TokenGrant>;

    /// Refresh a saved credential, preserving vendor metadata alongside tokens.
    /// Ownership, serialization and persistence belong to the lifecycle engine.
    fn refresh_credential(&self, blob: &str, refresh: &str) -> PResult<(TokenGrant, String)> {
        let grant = self.refresh_token(refresh)?;
        let updated = self.patch_stored_blob(blob, &grant)?;
        Ok((grant, updated))
    }

    /// Whether this provider's refresh grant is fully programmatic (a plain
    /// HTTPS POST `usagio` can issue itself, with no vendor CLI / browser
    /// step required) and therefore safe to drive proactively — including,
    /// for providers whose active-login store is a single file (no separate
    /// keychain/identity-file layer), refreshing the ACTIVE account under a
    /// compare-and-swap on that file (see `codex::oauth::active_refresh_cas`
    /// for the reference implementation and its doc comment for why Codex's
    /// CAS is simpler than a keychain-backed provider's).
    fn supports_active_refresh(&self) -> bool;

    /// Whether a refresh token survives being spent (Google: yes; Anthropic
    /// and OpenAI rotate and single-use it). Then usagio may refresh the
    /// ACTIVE login itself when it has expired (the vendor CLI isn't running
    /// to do it) without invalidating the copy the vendor CLI holds.
    fn refresh_token_reusable(&self) -> bool {
        false
    }

    /// When the login in `blob` itself dies (unix MILLIS) — a refresh-token
    /// lifetime the vendor states, after which only a new sign-in helps.
    /// `None` when the provider doesn't say.
    fn login_expires_at_ms(&self, blob: &str) -> Option<i64> {
        let _ = blob;
        None
    }
}

/// The provider's usage endpoint.
pub(crate) trait UsageSource: Send + Sync {
    /// Call the provider's usage endpoint with the given access token.
    fn fetch_usage(&self, access_token: &str) -> PResult<UsageSnapshot>;

    /// [`Self::fetch_usage`] for a stored account, whose blob, identity or
    /// previous reading may carry request context the token alone lacks
    /// (a workspace id, an org id). Defaults to `fetch_usage`.
    fn fetch_account_usage(
        &self,
        access_token: &str,
        account: &crate::store::ProviderAccount,
    ) -> PResult<UsageSnapshot> {
        let _ = account;
        self.fetch_usage(access_token)
    }

    /// A cheap, precise reading of just the fixed windows that skips the
    /// usage endpoint (Claude: a zero-output-token request whose response
    /// headers carry the utilization), for when precision matters: the active
    /// account near its limit, or the usage endpoint answering 429. The
    /// snapshot's `reported` is empty; the caller keeps the last full
    /// reading's. `None` = the provider has no such reading.
    fn fetch_quick_usage(&self, access_token: &str) -> Option<PResult<UsageSnapshot>> {
        let _ = access_token;
        None
    }
}

/// Asks the provider which plan the account is on, WITHOUT touching the
/// usage endpoint (so it's safe to call while that endpoint 403s/429s a
/// lapsed account). Used to confirm a suspected lapse and to notice a
/// renewal.
pub(crate) trait PlanCheck: Send + Sync {
    /// `None` = unknown; callers then fall back to the plan reported in
    /// [`UsageSnapshot::plan`], if any.
    fn check_plan(&self, access_token: &str) -> Option<PlanStatus>;
}

/// The vendor CLI's active login: what account switching writes.
pub(crate) trait ActiveSlot: Send + Sync {
    /// Persist `blob` as the active login for this provider and update any
    /// identity-adjacent files the vendor CLI expects to read.
    fn write_active_account(&self, blob: &str, identity: &IdentitySnapshot) -> PResult<()>;

    /// Read whatever the vendor CLI currently considers the active identity.
    fn read_active_identity(&self) -> PResult<Option<IdentitySnapshot>>;

    /// Read the vendor CLI's current OS-native credential blob for whichever
    /// account it currently considers active — the slot `write_active_account`
    /// writes (macOS keychain, or the on-disk credentials file on Linux/Windows).
    ///
    /// This is the read half of the compare-and-swap the ACTIVE account's
    /// refresh cycle uses (`lifecycle::refresh_provider_active_account`): usagio reads this
    /// slot before AND after its own `/token` POST to detect whether the
    /// vendor CLI rotated the same slot concurrently, without introducing any
    /// new OS-specific code outside `platform/*` — providers implement this
    /// purely in terms of `Platform::secrets()` / `credential_paths()`.
    ///
    /// `Ok(None)` means the slot is empty (nothing captured yet).
    fn read_active_slot(&self) -> PResult<Option<String>>;
}

/// A client that caches credentials in a running process, so a switch must
/// drain it first.
pub(crate) trait ClientHandoff: Send + Sync {
    /// Inspect the running client.
    fn client_status(&self) -> PResult<ClientStatus>;

    /// Load the newly written credentials and verify the running identity.
    /// Called only after the shared engine permits the handoff.
    fn begin_handoff(&self, token: &str) -> PResult<()>;

    /// Whether begin_handoff waits for process exit within a bounded deadline.
    fn handoff_stops_synchronously(&self) -> bool;

    /// Whether retrying the same stop request is supported.
    fn handoff_request_is_idempotent(&self) -> bool;

    /// Confirm that the drained instance has fully exited before credentials change.
    fn verify_handoff_stopped(&self, token: &str) -> PResult<()>;

    fn handoff_client(&self, identity: &IdentitySnapshot, token: Option<&str>) -> PResult<()>;
}

/// Launches the vendor CLI.
pub(crate) trait Launcher: Send + Sync {
    /// Launch the vendor CLI in the given mode (fresh session vs continue).
    fn launch_client(&self, mode: LaunchMode) -> PResult<ExitStatus>;
}

/// Credential sync: following rotations the vendor CLI writes behind our
/// back (fsnotify + proactive refresh + last-chance fallback).
pub(crate) trait CredentialSync: Send + Sync {
    /// On-disk paths where the vendor CLI may write this provider's
    /// credential blob. The credential-sync watcher subscribes to these with
    /// notify(); the last-chance fallback re-reads them on invalid_grant to
    /// adopt whichever rotation the vendor did behind our back.
    fn credential_paths(&self) -> Vec<PathBuf>;

    /// Which account does this raw credential blob belong to? Returns
    /// `Some(AccountKey)` if the blob is recognisable and carries an
    /// identifier this provider tracks.
    fn identify_credential(&self, blob: &str) -> Option<AccountKey>;

    /// Last-resort identification for a blob `identify_credential` could not
    /// place (e.g. tokens but no embedded identity). May perform ONE network
    /// request, so it is only called from the invalid_grant last-chance
    /// fallback, never from polling or watcher paths. Default is `None`.
    fn identify_credential_online(&self, blob: &str) -> Option<AccountKey> {
        let _ = blob;
        None
    }

    /// Report how fresh the blob's access token is right now. Used to pick
    /// the freshest of several observed rotations, and to decide when to
    /// pre-emptively refresh an inactive account.
    fn credential_freshness(&self, blob: &str) -> CredentialFreshness;

    /// Absorb a rotated blob into `account`'s stored credentials.
    fn absorb_credential(&self, account: &AccountKey, blob: &str) -> PResult<()>;
}

/// Separates an account key's email from the workspace it belongs to, for
/// providers where one email signs into several workspaces (Codex keys are
/// `email#chatgpt_account_id`). Emails never contain it.
pub(crate) const WORKSPACE_KEY_SEP: char = '#';

/// The email part of an account key (the whole key when it has no workspace).
pub(crate) fn key_email(key: &str) -> &str {
    key.split_once(WORKSPACE_KEY_SEP)
        .map_or(key, |(email, _)| email)
}

/// `email` (lowercased) qualified by `workspace` when known.
pub(crate) fn workspace_key(email: &str, workspace: Option<&str>) -> String {
    let email = email.to_ascii_lowercase();
    match workspace.map(str::trim).filter(|w| !w.is_empty()) {
        Some(w) => format!("{email}{WORKSPACE_KEY_SEP}{}", w.to_ascii_lowercase()),
        None => email,
    }
}

/// Human label for account `key` among the keys of the same provider: the
/// email, plus a short workspace tag only when another account shares it.
pub(crate) fn account_label<'a>(key: &str, siblings: impl IntoIterator<Item = &'a str>) -> String {
    let Some((email, workspace)) = key.split_once(WORKSPACE_KEY_SEP) else {
        return key.to_string();
    };
    let shared = siblings
        .into_iter()
        .filter(|k| !k.eq_ignore_ascii_case(key))
        .any(|k| key_email(k).eq_ignore_ascii_case(email));
    if shared {
        let tag: String = workspace.chars().take(8).collect();
        format!("{email} (workspace {tag})")
    } else {
        email.to_string()
    }
}

/// Short deterministic id derived from a JSON blob. Used only as an
/// account-identifier fallback when neither email nor UUID is available.
pub(crate) fn short_hash(v: &Value) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(v).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(16);
    for b in digest.iter().take(8) {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn deserialized_money_with_huge_exponent_renders_without_panic() {
        for exp in [39u32, 200] {
            let m: Money = serde_json::from_str(&format!(
                r#"{{"amount_minor":5,"exponent":{exp},"unit":"USD"}}"#
            ))
            .unwrap();
            assert!(m.display().contains('5'));
            assert!(m.display_whole().contains('5'));
        }
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn money_displays_exactly_from_minor_units() {
        let m = |a, e, u| Money::new(a, e, u).unwrap().display();
        assert_eq!(m(1234, 2, "USD"), "$12.34");
        assert_eq!(m(5, 2, "usd"), "$0.05");
        assert_eq!(m(0, 2, "USD"), "$0.00");
        assert_eq!(m(-310, 2, "USD"), "-$3.10");
        assert_eq!(m(500, 2, "EUR"), "€5.00");
        assert_eq!(m(1999, 2, "CAD"), "19.99 CAD");
        assert_eq!(m(120, 0, Money::CREDITS), "120");
        // Past f64's exact-integer range: no float drift.
        assert_eq!(m(9_007_199_254_740_993, 2, "USD"), "$90,071,992,547,409.93");
        assert!(Money::new(1, 13, "USD").is_none());
        assert_eq!(m(100_000, 2, "USD"), "$1,000.00");
        assert_eq!(m(-123_456, 0, Money::CREDITS), "-123,456");
        let w = |a, e, u| Money::new(a, e, u).unwrap().display_whole();
        assert_eq!(w(62_706, 2, "USD"), "$627");
        assert_eq!(w(123_456_789, 2, "USD"), "$1,234,567");
        assert_eq!(w(99, 2, "USD"), "$0");
    }

    #[test]
    fn credits_spendable_is_the_tighter_of_balance_and_cap() {
        let usd = |a| Money::new(a, 2, "USD");
        let on = |used, limit, balance| Credits {
            enabled: true,
            used,
            limit,
            balance,
            ..Credits::default()
        };
        let amt = |c: Credits| c.spendable().map(|m| m.amount_minor);
        // Live 2026-10-23: $627.06 in the wallet, $627.75 left under the cap.
        assert_eq!(
            amt(on(usd(37_225), usd(100_000), usd(62_706))),
            Some(62_706)
        );
        // A $400 cap with $372.25 spent leaves $27.75, whatever the wallet holds.
        assert_eq!(amt(on(usd(37_225), usd(40_000), usd(62_706))), Some(2_775));
        // Only one side reported: use it.
        assert_eq!(amt(on(None, None, usd(500))), Some(500));
        assert_eq!(amt(on(usd(100), usd(1_000), None)), Some(900));
        // Nothing left, nothing known, switched off, or cap hit: not spendable.
        assert_eq!(amt(on(usd(1_000), usd(1_000), usd(500))), None);
        assert_eq!(amt(on(usd(0), None, None)), None);
        assert_eq!(amt(on(None, None, usd(0))), None);
        let off = Credits {
            enabled: false,
            ..on(None, None, usd(500))
        };
        assert_eq!(amt(off), None);
        let capped = Credits {
            limit_reached: true,
            ..on(None, None, usd(500))
        };
        assert_eq!(amt(capped), None);
    }

    #[test]
    fn unlimited_credits_are_spendable_without_a_balance() {
        let unlimited = |balance| Credits {
            enabled: true,
            unlimited: true,
            balance,
            ..Credits::default()
        };
        // Codex reports {has_credits, unlimited, balance: "0"}: still spendable.
        let zero = unlimited(Money::from_decimal_str("0", Money::CREDITS));
        let left = zero.spendable().expect("unlimited is spendable");
        assert_eq!(left.display(), "unlimited");
        assert!(unlimited(None).spendable().is_some());
        // ...unless the provider says the cap is reached.
        let capped = Credits {
            limit_reached: true,
            ..unlimited(None)
        };
        assert_eq!(capped.spendable(), None);
    }

    #[test]
    fn money_parses_decimal_strings_exactly() {
        let p = |s| Money::from_decimal_str(s, Money::CREDITS);
        assert_eq!(p("120").unwrap(), Money::new(120, 0, "credits").unwrap());
        assert_eq!(p("12.50").unwrap(), Money::new(1250, 2, "credits").unwrap());
        assert_eq!(p(" -3.1 ").unwrap(), Money::new(-31, 1, "credits").unwrap());
        assert_eq!(p(".5").unwrap(), Money::new(5, 1, "credits").unwrap());
        for bad in [
            "",
            ".",
            "1e3",
            "abc",
            "1.2.3",
            "--1",
            "99999999999999999999",
        ] {
            assert!(p(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn credits_meaningful_only_when_on_or_non_zero() {
        assert!(!Credits::default().is_meaningful());
        let zero = Credits {
            used: Money::new(0, 2, "USD"),
            balance: Money::new(0, 0, Money::CREDITS),
            ..Credits::default()
        };
        assert!(!zero.is_meaningful());
        assert!(Credits {
            enabled: true,
            ..Credits::default()
        }
        .is_meaningful());
        assert!(Credits {
            limit_reached: true,
            ..Credits::default()
        }
        .is_meaningful());
        assert!(Credits {
            used: Money::new(1, 2, "USD"),
            ..Credits::default()
        }
        .is_meaningful());
    }

    #[test]
    fn usage_snapshot_without_reported_field_deserializes() {
        let snap: UsageSnapshot = serde_json::from_value(json!({
            "windows": [],
            "fetched_at": "2026-09-27T00:00:00Z"
        }))
        .unwrap();
        assert!(snap.reported.is_empty());
    }

    /// A minimal in-test provider used to check the default trait method
    /// implementations behave as documented.
    struct Dummy;

    impl Provider for Dummy {
        fn provider_id(&self) -> &'static str {
            "dummy"
        }
        fn display_name(&self) -> &'static str {
            "Dummy"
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

        fn login_capture(&self) -> Option<&dyn LoginCapture> {
            Some(self)
        }
    }

    impl LoginCapture for Dummy {
        fn capture_current_login(&self) -> PResult<Option<CapturedAccount>> {
            Ok(None)
        }
    }

    #[test]
    fn defaults_expose_no_capabilities() {
        let p = Dummy;
        assert!(p.api_key_capture().is_none());
        assert!(p.login_flow().is_none());
        assert!(p.token_lifecycle().is_none());
        assert!(p.usage_source().is_none());
        assert!(p.plan_check().is_none());
        assert!(p.active_slot().is_none());
        assert!(p.client_handoff().is_none());
        assert!(p.launcher().is_none());
        assert!(p.credential_sync().is_none());
        assert!(matches!(
            require(p.launcher()).map(|_| ()),
            Err(ProviderError::Unsupported)
        ));
    }

    #[test]
    fn capture_mode_default_is_creds_on_disk() {
        let caps = Dummy.capabilities();
        assert_eq!(caps.capture_mode, CaptureMode::CredsOnDisk);
    }

    #[test]
    fn account_identifier_prefers_email() {
        let p = Dummy;
        let id = IdentitySnapshot {
            email: Some("Foo@Example.com".into()),
            uuid: Some("uuid-1".into()),
            display_name: None,
            native_blob: json!({}),
        };
        assert_eq!(p.account_identifier(&id), "foo@example.com");
    }

    #[test]
    fn credential_defaults_report_nothing() {
        // A provider that opts out of credential sync exposes no capability,
        // and the sync layer treats that as "nothing to do".
        let p = Dummy;
        assert!(p.credential_sync().is_none());
        assert!(crate::credentials::absorb_all_lagging(&p).is_empty());
        let k = AccountKey::new("dummy", "x");
        assert!(!crate::credentials::last_chance_fallback(&p, &k));
    }

    #[test]
    fn credential_freshness_rank_ordering_is_sane() {
        // Fresh dominates any ExpiresIn; ExpiresIn(longer) beats ExpiresIn(shorter);
        // Expired beats Invalid beats Unknown. Used by last_chance_fallback.
        let fresh = CredentialFreshness::Fresh.rank();
        let long = CredentialFreshness::ExpiresIn(std::time::Duration::from_secs(600)).rank();
        let short = CredentialFreshness::ExpiresIn(std::time::Duration::from_secs(10)).rank();
        let expired = CredentialFreshness::Expired.rank();
        let invalid = CredentialFreshness::Invalid.rank();
        let unknown = CredentialFreshness::Unknown.rank();
        assert!(fresh > long);
        assert!(long > short);
        assert!(short > expired);
        assert!(expired > invalid);
        assert!(invalid > unknown);
    }

    #[test]
    fn account_key_lowercases_identifier() {
        // AccountKey identifiers are lowercased so a case shift on disk
        // (Foo@Example.com vs foo@example.com) doesn't create a phantom
        // second account slot.
        let k = AccountKey::new("claude", "Foo@Example.COM");
        assert_eq!(k.provider, "claude");
        assert_eq!(k.key, "foo@example.com");
    }

    #[test]
    fn credential_freshness_is_usable_excludes_expired() {
        use std::time::Duration;
        assert!(CredentialFreshness::Fresh.is_usable());
        assert!(CredentialFreshness::ExpiresIn(Duration::from_secs(60)).is_usable());
        assert!(!CredentialFreshness::Expired.is_usable());
        assert!(!CredentialFreshness::Invalid.is_usable());
        assert!(!CredentialFreshness::Unknown.is_usable());
    }

    #[test]
    fn account_identifier_falls_back_to_uuid_then_hash() {
        let p = Dummy;
        let id_uuid = IdentitySnapshot {
            email: None,
            uuid: Some("uuid-1".into()),
            display_name: None,
            native_blob: json!({"a":1}),
        };
        assert_eq!(p.account_identifier(&id_uuid), "uuid-1");

        let id_anon = IdentitySnapshot {
            email: None,
            uuid: None,
            display_name: None,
            native_blob: json!({"a":1}),
        };
        assert!(p.account_identifier(&id_anon).starts_with("anon-"));
    }

    #[test]
    fn provider_error_display_texts() {
        assert_eq!(ProviderError::Unsupported.to_string(), "unsupported");
        assert_eq!(ProviderError::NotLoggedIn.to_string(), "not logged in");
        assert_eq!(
            ProviderError::RateLimited {
                retry_after_secs: Some(7)
            }
            .to_string(),
            "rate limited (retry after 7s)"
        );
        assert_eq!(
            ProviderError::RateLimited {
                retry_after_secs: None
            }
            .to_string(),
            "rate limited"
        );
        assert_eq!(ProviderError::Auth.to_string(), "auth error");
        assert_eq!(
            ProviderError::Transient("boom".into()).to_string(),
            "transient: boom"
        );
        let io = std::io::Error::other("disk");
        assert_eq!(ProviderError::Io(io).to_string(), "io: disk");
        assert_eq!(ProviderError::Other("misc".into()).to_string(), "misc");
    }

    #[test]
    fn provider_error_source_only_for_io() {
        use std::error::Error;
        let io = ProviderError::Io(std::io::Error::other("disk"));
        assert_eq!(io.source().map(|s| s.to_string()).as_deref(), Some("disk"));
        assert!(ProviderError::Auth.source().is_none());
        assert!(ProviderError::Other("x".into()).source().is_none());
    }

    #[test]
    fn expired_rank_is_exactly_minus_one() {
        assert_eq!(CredentialFreshness::Expired.rank(), -1);
        assert_eq!(CredentialFreshness::Invalid.rank(), -2);
        assert_eq!(CredentialFreshness::Unknown.rank(), -3);
        // An about-to-expire (0s) token still outranks an already-expired one.
        assert!(
            CredentialFreshness::ExpiresIn(std::time::Duration::ZERO).rank()
                > CredentialFreshness::Expired.rank()
        );
    }

    #[test]
    fn default_window_order_is_empty() {
        assert!(Dummy.window_order().is_empty());
    }

    #[test]
    fn anon_account_identifier_is_stable_truncated_sha256() {
        // sha256 of the compact JSON `{"a":1}`, first 8 bytes hex.
        let id = IdentitySnapshot {
            email: None,
            uuid: None,
            display_name: None,
            native_blob: json!({"a":1}),
        };
        assert_eq!(Dummy.account_identifier(&id), "anon-015abd7f5cc57a2d");
    }
}
