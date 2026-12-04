//! Persistent, owner-only token store for all captured accounts.
//!
//! Accounts are keyed by their Claude account **email** — the stable identity
//! Claude Code itself uses. Each account keeps the *exact* keychain blob
//! captured from a real `claude` login (`{"claudeAiOauth":{...}}`), so writing
//! it back on a switch always produces a login Claude Code accepts. The
//! access/refresh tokens are also mirrored as plain fields for API calls, and
//! patched back into the blob whenever we refresh.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Per-thread config-dir override (used by tests to redirect state.json into a
// tempdir without racing against sibling threads mutating the process HOME).
// ---------------------------------------------------------------------------

thread_local! {
    /// Thread-local override for the "$HOME" root that `config_dir()` uses.
    /// When `Some(p)`, every `config_dir()` call on THIS thread resolves to
    /// `p/.config/<APP_SLUG>` instead of consulting the platform Paths
    /// backend (which would otherwise read the process-wide `HOME`).
    ///
    /// Two properties matter:
    ///
    /// 1. **Thread-local** — so parallel tests can hold different overrides
    ///    without racing each other or the process's real `HOME`.
    /// 2. **Explicit** — every unit test MUST install one (`ScopedConfigDir`
    ///    in-crate, or `TestConfigDir` in `tests/common/mod.rs`). When
    ///    compiled with `cfg(test)`, `config_dir()` panics if no override
    ///    is set, so a stray test that forgets the guard can never write
    ///    to the developer's real `~/.config/usagio/state.json`.
    static HOME_OVERRIDE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Current thread's `HOME_OVERRIDE`, or `None` if unset.
pub(crate) fn home_override() -> Option<PathBuf> {
    HOME_OVERRIDE.with(|c| c.borrow().clone())
}

/// Install (or clear) the current thread's `HOME_OVERRIDE`. Public within the
/// crate so tests in any module can build their own guard on top of it —
/// `ScopedConfigDir` (in `store_tests`) is currently the only caller, but
/// keeping the helper `pub(crate)` avoids a new caller having to duplicate
/// the thread-local API on top of it.
pub(crate) fn set_home_override(p: Option<PathBuf>) {
    HOME_OVERRIDE.with(|c| *c.borrow_mut() = p);
}

/// Spawn a worker thread that resolves the config dir the way the calling
/// thread does. In the app no thread has an override, so this is a plain
/// spawn; a unit test's thread-scoped config dir (`ScopedConfigDir`) is
/// carried to the worker, so the worker's state and log writes land in the
/// test's tempdir too, never the real one.
pub(crate) fn spawn_in_config_scope(f: impl FnOnce() + Send + 'static) {
    let home = home_override();
    std::thread::spawn(move || {
        set_home_override(home);
        f();
    });
}

/// The last usage snapshot fetched for an account. Written only by the
/// scheduler's poll; read (never fetched) by `list`, `switch`, and the menu bar
/// so ad-hoc commands never hit the usage API (and never trigger HTTP 429).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct CachedUsage {
    #[serde(default)]
    pub(crate) session_pct: Option<f64>,
    #[serde(default)]
    pub(crate) weekly_pct: Option<f64>,
    #[serde(default)]
    pub(crate) session_reset: Option<String>,
    #[serde(default)]
    pub(crate) weekly_reset: Option<String>,
    #[serde(default)]
    pub(crate) opus_pct: Option<f64>,
    #[serde(default)]
    pub(crate) opus_reset: Option<String>,
    /// Unix epoch seconds when this snapshot was fetched.
    pub(crate) fetched_at: i64,
    /// Credits / breakdown / scoped limits the provider reported with this
    /// snapshot. Absent in state written before these existed (defaults to
    /// empty) and omitted from state.json when there's nothing to keep.
    #[serde(
        default,
        skip_serializing_if = "crate::providers::trait_def::ReportedUsage::is_empty"
    )]
    pub(crate) reported: crate::providers::trait_def::ReportedUsage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Account {
    /// The account's email — the identity key. Always set for a captured
    /// account; `None` only transiently while building one from a keychain blob
    /// before its email is resolved.
    #[serde(default)]
    pub(crate) email: Option<String>,
    pub(crate) access_token: String,
    pub(crate) refresh_token: String,
    /// Unix epoch millis when the access token expires.
    pub(crate) expires_at: i64,
    /// The verbatim keychain value: `{"claudeAiOauth":{...}}`.
    pub(crate) keychain_blob: String,
    /// The `oauthAccount` object from `~/.claude.json` at capture time. This is
    /// the identity Claude Code actually uses for the active account, so a switch
    /// must restore it alongside the keychain token.
    #[serde(default)]
    pub(crate) oauth_account: Option<serde_json::Value>,
    /// The `userID` from `~/.claude.json` at capture time.
    #[serde(default)]
    pub(crate) user_id: Option<String>,
    /// Last usage snapshot; populated only by the scheduler poll.
    #[serde(default)]
    pub(crate) cached_usage: Option<CachedUsage>,
    /// Per-account notification bookkeeping (crossings we've already fired,
    /// pace-fired-this-window bit). Persisted alongside the account so a
    /// menu-bar restart doesn't re-fire the same "70% crossed" notification.
    #[serde(default)]
    pub(crate) notif_state: crate::notifications::NotifState,
    /// True after the OAuth token endpoint has rejected this account's
    /// refresh token as invalid_grant. Anthropic single-uses refresh tokens
    /// and rotates on every refresh, so any stale grant (most commonly one
    /// the real `claude` CLI rotated behind our back while we weren't
    /// running) is permanently dead for its family — no retry recovers it.
    /// When set: menu shows a re-login row, auto-swap skips the account,
    /// switching to it launches `claude /login` instead of failing silently.
    /// Cleared on any successful refresh or fresh capture.
    #[serde(default)]
    pub(crate) needs_relogin: bool,
    /// Fingerprint of the refresh token whose renewal could not be written to
    /// the live slot (`persist_claude_login`). While it matches the stored
    /// refresh token the active-account CAS rewrites the slot instead of
    /// adopting it; anything else is adopted as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) live_write_pending: Option<String>,
    /// True while the account's Claude subscription has lapsed (the usage
    /// endpoint answers 403/429 and the profile shows a free/canceled org).
    /// When set: the poller stops calling the usage endpoint for it (those
    /// calls only burn the request budget and come back 429) and instead
    /// re-checks the profile on a slow cadence, clearing the flag the moment
    /// a plan is back; the menu and `usagio list` show "no subscription";
    /// auto-swap skips it.
    #[serde(default)]
    pub(crate) no_subscription: bool,
    /// Last plan label the provider reported ("Max 20x", "Pro", …); falls
    /// back to the captured `oauth_account` when never checked.
    #[serde(default)]
    pub(crate) plan: Option<String>,
    /// Earliest unix second for the next background Claude profile request.
    /// Persisted so restart loops and concurrent pollers respect its throttle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile_refresh_after: Option<i64>,
    /// Which of usagio's sign-in window cookie stores holds this account's
    /// vendor session (`crate::login::store_id`); `None` = the one keyed by
    /// its own email. Set when the account was added via "Sign in to a new
    /// account…", whose store existed before the email was known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) login_store: Option<String>,
}

impl Account {
    /// Build an Account from a raw keychain blob string. The email is resolved
    /// separately by the caller (it is not present in the keychain blob).
    pub(crate) fn from_keychain_blob(blob: &str) -> Result<Account> {
        let v: serde_json::Value =
            serde_json::from_str(blob).context("keychain value is not valid JSON")?;
        let o = v.get("claudeAiOauth").ok_or_else(|| {
            anyhow!("keychain value has no claudeAiOauth object (not a claude.ai login)")
        })?;
        let access_token = o
            .get("accessToken")
            .and_then(|x| x.as_str())
            .ok_or_else(|| anyhow!("no accessToken in keychain value"))?
            .to_string();
        let refresh_token = o
            .get("refreshToken")
            .and_then(|x| x.as_str())
            .ok_or_else(|| anyhow!("no refreshToken in keychain value"))?
            .to_string();
        let expires_at = o.get("expiresAt").and_then(|x| x.as_i64()).unwrap_or(0);
        Ok(Account {
            email: None,
            access_token,
            refresh_token,
            expires_at,
            keychain_blob: blob.trim().to_string(),
            oauth_account: None,
            user_id: None,
            cached_usage: None,
            notif_state: crate::notifications::NotifState::default(),
            needs_relogin: false,
            live_write_pending: None,
            no_subscription: false,
            plan: None,
            profile_refresh_after: None,
            login_store: None,
        })
    }

    /// The identity key for this account (its email, or "" if unresolved).
    pub(crate) fn key(&self) -> &str {
        self.email.as_deref().unwrap_or("")
    }

    /// The account's stable identity from its captured `oauthAccount`: the
    /// accountUuid, or `None` if it has not been captured.
    pub(crate) fn identity_uuid(&self) -> Option<String> {
        self.oauth_account
            .as_ref()
            .and_then(|o| o.get("accountUuid"))
            .and_then(|x| x.as_str())
            .map(String::from)
    }

    /// When the refresh token itself dies (unix millis), as recorded in the
    /// blob's `refreshTokenExpiresAt`. Claude Code warns "Your login expires in
    /// N days" off this field, so it must track every rotation we make.
    pub(crate) fn refresh_token_expires_at(&self) -> Option<i64> {
        blob_refresh_token_expires_at(&self.keychain_blob)
    }

    /// Record a new refresh-token expiry in the blob (what the keychain gets).
    pub(crate) fn set_refresh_token_expires_at(&mut self, at: i64) {
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&self.keychain_blob) {
            if let Some(o) = v.get_mut("claudeAiOauth").and_then(|x| x.as_object_mut()) {
                o.insert("refreshTokenExpiresAt".into(), serde_json::Value::from(at));
                self.keychain_blob = v.to_string();
            }
        }
    }

    /// Take a brand-new login for this account (usagio's "Renew login…"):
    /// its tokens unconditionally, plus whatever the new credential says about
    /// the login (expiry, scopes, plan) — keeping every other field Claude
    /// Code put in the blob.
    pub(crate) fn adopt_login(&mut self, fresh: &Account) {
        self.profile_refresh_after = None;
        self.live_write_pending = None;
        self.set_tokens(
            fresh.access_token.clone(),
            fresh.refresh_token.clone(),
            fresh.expires_at,
        );
        let Ok(new) = serde_json::from_str::<serde_json::Value>(&fresh.keychain_blob) else {
            return;
        };
        let Some(new) = new.get("claudeAiOauth").and_then(|x| x.as_object()) else {
            return;
        };
        let mut blob = serde_json::from_str::<serde_json::Value>(&self.keychain_blob)
            .unwrap_or_else(|_| serde_json::json!({}));
        if !blob.is_object() {
            // IndexMut panics on arrays/strings/numbers.
            blob = serde_json::json!({});
        }
        if !blob.get("claudeAiOauth").is_some_and(|x| x.is_object()) {
            blob["claudeAiOauth"] = serde_json::json!({});
        }
        let Some(old) = blob["claudeAiOauth"].as_object_mut() else {
            return;
        };
        for (k, v) in new {
            if !v.is_null() {
                old.insert(k.clone(), v.clone());
            }
        }
        // The old login's expiry must not outlive it: a new login that
        // doesn't state one has an unknown expiry, not the old date.
        if !new.contains_key("refreshTokenExpiresAt") {
            old.remove("refreshTokenExpiresAt");
        }
        self.keychain_blob = blob.to_string();
    }

    /// [`Self::set_tokens_if_newer`] from another copy of this account,
    /// carrying its refresh-token expiry along with the tokens.
    pub(crate) fn adopt_tokens_if_newer(&mut self, src: &Account) -> bool {
        let applied = self.set_tokens_if_newer(
            src.access_token.clone(),
            src.refresh_token.clone(),
            src.expires_at,
        );
        if applied {
            if let Some(at) = src.refresh_token_expires_at() {
                self.set_refresh_token_expires_at(at);
            }
        }
        applied
    }

    /// Update tokens only if `expires_at` is at least as new as what we already
    /// hold. Prevents a stale phase-1 snapshot (captured before a lock) from
    /// clobbering a fresher token a concurrent refresh rotated in the meantime —
    /// a single-use refresh token, once superseded, would otherwise be lost.
    /// Returns whether the update was applied.
    fn set_tokens_if_newer(&mut self, access: String, refresh: String, expires_at: i64) -> bool {
        if expires_at >= self.expires_at {
            self.set_tokens(access, refresh, expires_at);
            true
        } else {
            false
        }
    }

    /// Update the tokens after a refresh, keeping the blob in sync.
    pub(crate) fn set_tokens(&mut self, access: String, refresh: String, expires_at: i64) {
        self.access_token = access.clone();
        self.refresh_token = refresh.clone();
        self.expires_at = expires_at;
        // Any successful token write means we do have a working grant again,
        // so clear the re-login flag. Recovers automatically after a manual
        // `claude /login` (the next capture / sync overwrites the tokens).
        self.needs_relogin = false;
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&self.keychain_blob) {
            if let Some(o) = v.get_mut("claudeAiOauth").and_then(|x| x.as_object_mut()) {
                o.insert("accessToken".into(), serde_json::Value::String(access));
                o.insert("refreshToken".into(), serde_json::Value::String(refresh));
                o.insert("expiresAt".into(), serde_json::Value::from(expires_at));
                self.keychain_blob = v.to_string();
            }
        }
    }
}

/// One captured account for a non-Claude provider (currently just Codex).
/// Unlike [`Account`] (Claude's keychain-shaped record with its dedicated
/// `~/.claude.json` identity fields), this is the generic shape every future
/// `CredsOnDisk` provider can reuse without a parallel struct: `secret_blob`
/// is the provider's *entire* on-disk credential blob verbatim (Codex's full
/// `auth.json` contents), so writing it back via
/// `ActiveSlot::write_active_account` always reproduces exactly what a real
/// login would have produced. `access_token`/`refresh_token`/`expires_at`
/// mirror the blob's tokens for refresh math, exactly like `Account` does for
/// Claude.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ProviderAccount {
    /// The provider's own identifier for this account (email, or a UUID/hash
    /// fallback — see `Provider::account_identifier`). Codex qualifies the
    /// email with the ChatGPT workspace: `email#account_id`.
    pub(crate) key: String,
    /// Verbatim provider credential blob (e.g. Codex's `auth.json` bytes).
    pub(crate) secret_blob: String,
    pub(crate) access_token: String,
    #[serde(default)]
    pub(crate) refresh_token: String,
    /// Unix epoch SECONDS when the access token expires. (Note: `Account`
    /// above uses epoch MILLIS for Claude's keychain shape — this field uses
    /// SECONDS, matching `TokenGrant::expires_in_secs` math used to compute
    /// it. Callers must not mix the two units across account types.)
    #[serde(default)]
    pub(crate) expires_at: i64,
    #[serde(default)]
    pub(crate) identity_email: Option<String>,
    #[serde(default)]
    pub(crate) identity_uuid: Option<String>,
    #[serde(default)]
    pub(crate) identity_display_name: Option<String>,
    #[serde(default)]
    pub(crate) identity_native_blob: serde_json::Value,
    #[serde(default)]
    pub(crate) cached_usage: Option<CachedUsage>,
    #[serde(default)]
    pub(crate) notif_state: crate::notifications::NotifState,
    #[serde(default)]
    pub(crate) needs_relogin: bool,
    /// Same meaning as [`Account::no_subscription`], for any provider.
    #[serde(default)]
    pub(crate) no_subscription: bool,
    /// Last plan label the provider reported ("Plus", "Pro", …).
    #[serde(default)]
    pub(crate) plan: Option<String>,
}

impl ProviderAccount {
    /// Rebuild the `IdentitySnapshot` this account was captured with, for
    /// callers that need to hand it back to `ActiveSlot::write_active_account`.
    pub(crate) fn identity_snapshot(&self) -> crate::providers::trait_def::IdentitySnapshot {
        crate::providers::trait_def::IdentitySnapshot {
            email: self.identity_email.clone(),
            uuid: self.identity_uuid.clone(),
            display_name: self.identity_display_name.clone(),
            native_blob: self.identity_native_blob.clone(),
        }
    }
}

/// `State::resolve` found several accounts for a prefix (typed, so callers
/// never match on message text).
#[derive(Debug)]
struct AmbiguousSelector(pub(crate) String);

impl std::fmt::Display for AmbiguousSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AmbiguousSelector {}

/// Whether `e` is an [`AmbiguousSelector`] error.
pub(crate) fn is_ambiguous_selector(e: &anyhow::Error) -> bool {
    e.downcast_ref::<AmbiguousSelector>().is_some()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PendingSwitch {
    pub(crate) key: String,
    pub(crate) manual: bool,
    pub(crate) from: Option<String>,
    #[serde(default)]
    pub(crate) drain_token: Option<String>,
    /// Credential publication completed; retries must verify/start the client,
    /// not drain the replacement instance or overwrite a rotated credential.
    #[serde(default)]
    pub(crate) credentials_written: bool,
    /// A renewed active login waits here until the old client has drained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) renewed_account: Option<ProviderAccount>,
    /// This queued "switch" is a login renewal of the already-active account:
    /// its commit must leave the user's pick/hold alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) renewal: bool,
    #[serde(default)]
    pub(crate) leave_latch: Option<(
        crate::autoswap::memory::LatchKind,
        crate::autoswap::memory::Latch,
    )>,
}

/// One non-Claude provider's multi-account slot: every captured account plus
/// which one is currently written to the provider's on-disk credential file.
/// This is state v2's answer to the gap documented in `providers::codex::mod`'s
/// module doc (H3, v0.5.0 codeaudit) — before this, v1 `State` had nowhere to
/// persist a *second* Codex account to switch to.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct ProviderAccounts {
    /// Explicit selection waiting for a safe client handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending_switch: Option<PendingSwitch>,
    #[serde(default)]
    pub(crate) accounts: Vec<ProviderAccount>,
    /// Key of the account currently written to this provider's active
    /// credential slot, if known.
    #[serde(default)]
    pub(crate) active: Option<String>,
    /// Raw `accounts` entries that failed to deserialize at load. Kept
    /// verbatim and written back so a single malformed entry is never
    /// silently erased by the next save (and the overwrite guard counts them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) unparsed_accounts: Vec<serde_json::Value>,
    /// Sign-in window store an account was added with ("Sign in to a new
    /// account…"), keyed by lowercased account key, so its renewals reopen
    /// that session (see `login::new_store_key`). Claude keeps this on
    /// `Account::login_store` instead.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) login_stores: std::collections::HashMap<String, String>,
}

impl ProviderAccounts {
    /// The sign-in store `key` was added with, if remembered.
    pub(crate) fn login_store(&self, key: &str) -> Option<&str> {
        self.login_stores
            .get(&key.to_lowercase())
            .map(String::as_str)
    }
}

/// Parse one `providers.<slug>` value. Fast path is a whole-struct parse; when
/// that fails, fall back to per-field / per-account parsing so one bad account
/// entry only costs that entry (kept raw in `unparsed_accounts`), not the
/// provider's whole slot. Every skipped piece is logged.
fn parse_provider_accounts(slug: &str, val: &serde_json::Value) -> Option<ProviderAccounts> {
    let mut pa = parse_provider_accounts_raw(slug, val)?;
    pa.promote_unparsed(slug);
    Some(pa)
}

fn parse_provider_accounts_raw(slug: &str, val: &serde_json::Value) -> Option<ProviderAccounts> {
    let whole_err = match serde_json::from_value::<ProviderAccounts>(val.clone()) {
        Ok(pa) => return Some(pa),
        Err(e) => e,
    };
    let Some(obj) = val.as_object() else {
        crate::logging::log(&format!(
            "warn: providers.{slug} in state.json is not an object, ignoring it: {whole_err}"
        ));
        return None;
    };
    let mut pa = ProviderAccounts::default();
    if let Some(ps) = obj.get("pending_switch").filter(|x| !x.is_null()) {
        match serde_json::from_value(ps.clone()) {
            Ok(p) => pa.pending_switch = Some(p),
            Err(e) => crate::logging::log(&format!(
                "warn: failed to parse providers.{slug}.pending_switch, dropping it: {e}"
            )),
        }
    }
    pa.active = obj.get("active").and_then(|x| x.as_str()).map(String::from);
    if let Some(stores) = obj.get("login_stores") {
        match serde_json::from_value(stores.clone()) {
            Ok(m) => pa.login_stores = m,
            Err(e) => crate::logging::log(&format!(
                "warn: failed to parse providers.{slug}.login_stores, dropping it: {e}"
            )),
        }
    }
    for (field, is_raw) in [("accounts", false), ("unparsed_accounts", true)] {
        let Some(arr) = obj.get(field).and_then(|x| x.as_array()) else {
            continue;
        };
        for (i, entry) in arr.iter().enumerate() {
            if is_raw {
                pa.unparsed_accounts.push(entry.clone());
                continue;
            }
            match serde_json::from_value::<ProviderAccount>(entry.clone()) {
                Ok(a) => pa.accounts.push(a),
                Err(e) => {
                    crate::logging::log(&format!(
                        "warn: failed to parse providers.{slug}.accounts[{i}] in state.json \
                         ({e}); keeping the raw entry untouched, the account is unusable until \
                         the entry is repaired"
                    ));
                    pa.unparsed_accounts.push(entry.clone());
                }
            }
        }
    }
    Some(pa)
}

/// The key a raw Claude `accounts[]` entry would load under: its `email`,
/// else `oauth_account.emailAddress`, else the legacy `name`.
fn raw_account_key(e: &serde_json::Value) -> Option<String> {
    e.get("email")
        .and_then(|x| x.as_str())
        .or_else(|| {
            e.get("oauth_account")
                .and_then(|o| o.get("emailAddress"))
                .and_then(|x| x.as_str())
        })
        .or_else(|| e.get("name").and_then(|x| x.as_str()))
        .filter(|k| !k.is_empty())
        .map(String::from)
}

/// Lowercased `(slug, key)` of every provider account held in memory,
/// including raw `unparsed_accounts` entries.
fn provider_keys_in_state(state: &State) -> HashSet<(String, String)> {
    let mut out = HashSet::new();
    for (slug, pa) in &state.providers {
        for a in &pa.accounts {
            out.insert((slug.to_lowercase(), a.key.to_lowercase()));
        }
        for e in &pa.unparsed_accounts {
            if let Some(k) = e.get("key").and_then(|x| x.as_str()) {
                out.insert((slug.to_lowercase(), k.to_lowercase()));
            }
        }
    }
    out
}

/// Lowercased `(slug, key)` of every provider account recorded in the raw
/// `state.json` value, including entries that no longer deserialize.
fn raw_provider_account_keys(v: &serde_json::Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Some(providers) = v.get("providers").and_then(|p| p.as_object()) else {
        return out;
    };
    for (slug, pv) in providers {
        for field in ["accounts", "unparsed_accounts"] {
            let Some(arr) = pv.get(field).and_then(|x| x.as_array()) else {
                continue;
            };
            for entry in arr {
                if let Some(k) = entry.get("key").and_then(|x| x.as_str()) {
                    out.push((slug.to_lowercase(), k.to_lowercase()));
                }
            }
        }
    }
    out
}

impl ProviderAccounts {
    /// Re-attempt every preserved raw entry: those that now parse (hand
    /// repaired, or written by a newer build) become real accounts unless that
    /// key is already present; the rest stay raw.
    fn promote_unparsed(&mut self, slug: &str) {
        if self.unparsed_accounts.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.unparsed_accounts);
        for entry in raw {
            match serde_json::from_value::<ProviderAccount>(entry.clone()) {
                Ok(a) => {
                    if self.find(&a.key).is_none() {
                        crate::logging::log(&format!(
                            "providers.{slug}: preserved entry {} now parses; restored",
                            a.key
                        ));
                        self.accounts.push(a);
                    }
                }
                Err(_) => self.unparsed_accounts.push(entry),
            }
        }
    }

    /// Drop any preserved raw entry whose `key` matches `key`.
    fn drop_unparsed(&mut self, key: &str) -> bool {
        let before = self.unparsed_accounts.len();
        self.unparsed_accounts.retain(|e| {
            !e.get("key")
                .and_then(|k| k.as_str())
                .is_some_and(|k| k.eq_ignore_ascii_case(key))
        });
        self.unparsed_accounts.len() != before
    }

    pub(crate) fn find(&self, key: &str) -> Option<&ProviderAccount> {
        self.accounts
            .iter()
            .find(|a| a.key.eq_ignore_ascii_case(key))
    }

    pub(crate) fn find_mut(&mut self, key: &str) -> Option<&mut ProviderAccount> {
        self.accounts
            .iter_mut()
            .find(|a| a.key.eq_ignore_ascii_case(key))
    }

    pub(crate) fn upsert(&mut self, acct: ProviderAccount) {
        // A fresh capture supersedes a stale unparseable copy of the same key.
        self.drop_unparsed(&acct.key);
        if let Some(existing) = self.find_mut(&acct.key) {
            *existing = acct;
        } else {
            self.accounts.push(acct);
        }
    }
}

/// Current on-disk `state.json` schema version. Bumped to 2 for the
/// per-provider multi-account slot (`State::providers`) added alongside
/// Codex switching. `State::from_value` accepts any version at or below this
/// (an absent/older `schema_version` is v1 — the flat Claude-only shape) and
/// always upgrades the in-memory result to this version. No on-disk migration
/// step is required beyond that: every v2 field is `#[serde(default)]` and
/// purely additive, so a v1 file loads as-is with an empty `providers` map,
/// and the next `save()` simply starts writing `schema_version: 2` and (once
/// populated) `providers`, alongside the unchanged `accounts`/`active`
/// fields. Existing v1 `state.json` files therefore continue to load with
/// nothing lost — see `store_tests::v1_state_json_loads_and_upgrades_to_v2`
/// for the fixture that pins this contract.
const STATE_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct State {
    /// Schema version this in-memory `State` represents. Always
    /// [`STATE_SCHEMA_VERSION`] once loaded via `State::load`/`from_value` —
    /// see that constant's doc for the v1→v2 migration story.
    #[serde(default)]
    pub(crate) schema_version: u32,
    #[serde(default)]
    pub(crate) accounts: Vec<Account>,
    /// Raw Claude `accounts[]` entries that are not usable accounts (no
    /// `access_token`/`refresh_token`, e.g. a half-written or hand-edited
    /// entry). Kept verbatim and written back so a save never silently erases
    /// them, and so the overwrite guard can count them without refusing every
    /// save while one exists. Re-tried on each load: an entry that gains its
    /// tokens is restored as a real account.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) unparsed_accounts: Vec<serde_json::Value>,
    /// Email of the account currently written to the keychain, if known.
    #[serde(default)]
    pub(crate) active: Option<String>,
    /// Per-provider multi-account slots for every non-Claude provider that
    /// supports switching (currently just `codex`), keyed by
    /// `Provider::provider_id`. Claude keeps its dedicated `accounts`/`active`
    /// fields above (unchanged) rather than moving into this map, so a v1
    /// `state.json` needs no data migration at all — this map is simply empty
    /// until a non-Claude account is captured.
    #[serde(default)]
    pub(crate) providers: std::collections::HashMap<String, ProviderAccounts>,
    /// Menu-bar: auto-swap is on unless this is set (defaults to enabled).
    #[serde(default)]
    pub(crate) autoswap_disabled: bool,
    /// Menu-bar: swap trigger threshold percent (defaults to 95).
    #[serde(default)]
    pub(crate) trigger_pct: Option<f64>,
    /// Auto-swap may move onto an account that runs on usage credits (paid
    /// extra usage) once every account's plan usage is used up. Off by
    /// default: it spends real money. Plan usage always wins when there is
    /// any, and the swap leaves credits as soon as a plan account frees up.
    #[serde(default)]
    pub(crate) use_credits_when_exhausted: bool,
    /// Menu-bar: what the tray icon/title reflects. `None` (the default) =
    /// "at risk" — the captured agent closest to its limit across every
    /// provider. `Some(slug)` pins the tray to one registered provider's
    /// active account (e.g. `"claude"`, `"codex"`). Set from Settings ▸ Tray
    /// Icon; read by `menubar::tray::tray_target`/`title_for`.
    #[serde(default)]
    pub(crate) tray_icon_mode: Option<String>,
    /// Menu-bar: Settings ▸ Notifications ▸ per-trigger enable checkboxes
    /// (threshold crossings / reset-back / weekly-pace projection). Read by
    /// `watch_cycle` on every poll so a menu toggle takes effect on the next
    /// cycle without a restart.
    #[serde(default)]
    pub(crate) notification_config: crate::notifications::NotificationConfig,
    /// Accounts the user switched to by hand while at/over the trigger, keyed
    /// by provider slug. While a provider's active account is its held one,
    /// auto-swap leaves it alone until it is exhausted or lapses. Shared by
    /// the CLI and the menu bar so a manual choice made in either sticks the
    /// same way.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) manual_holds: std::collections::HashMap<String, String>,
    /// Every account the user switched to by hand, keyed by provider slug.
    /// While it is still active, auto-swap makes no optional (proactive)
    /// move off it; reaching the trigger still swaps as usual.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) manual_picks: std::collections::HashMap<String, String>,
    /// When each provider's manual pick was made (unix secs), until the first
    /// reading taken after it settles whether the pick holds. The reading the
    /// switch decided on may be minutes old (see `settle_manual_pick`).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) manual_pick_at: std::collections::HashMap<String, i64>,
    /// The settled tier of each provider's manual pick (`"ready"`,
    /// `"draining"`, `"blocked"`), from the switch-time reading and re-settled
    /// by the first fresh one (auto-swap v2). A pick holds while its tier is
    /// Draining or worse. Migrated from `manual_holds` (a held key maps to
    /// Draining) when absent; `manual_holds` is still written for rollback.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) manual_pick_tier: std::collections::HashMap<String, String>,
    /// Auto-swap v2's persisted swap memory, keyed by provider slug (left
    /// times, latches, cooldown, stuck notice).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) swap_memory: std::collections::HashMap<String, crate::autoswap::SwapMemory>,
    /// Usage-history aliases, keyed by provider slug: account key (lowercase)
    /// → the key its older history rows were written under, for accounts
    /// renamed by a keying upgrade (Codex: email → `email#account_id`).
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub(crate) history_aliases:
        std::collections::HashMap<String, std::collections::BTreeMap<String, String>>,
    /// Fetch-tracker keys of logins renewed since their last poll (written by
    /// any process: `usagio renew` included). The poller fetches each once
    /// and drops it, so a renewal shows at once even on a locked account.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub(crate) renewed_logins: std::collections::BTreeSet<String>,
    /// Emails this in-memory state has explicitly requested be dropped via
    /// `remove()`. NOT serialized — transient authorization consumed by
    /// `save_state_safe`, so `save()` can distinguish "the caller meant to
    /// drop this account" from "a stale/blank load is about to wipe the
    /// entire config". Any other diff between old-on-disk and new-in-memory
    /// accounts (i.e. an account on disk but missing from `accounts` without
    /// being in this set) causes the save to be refused.
    #[serde(skip)]
    pub(crate) pending_removals: HashSet<String>,
    /// Like `pending_removals`, but for provider-account keys: `(provider
    /// slug lowercased, account key lowercased)`. Authorises
    /// `remove_provider_account`'s drops the same way `pending_removals`
    /// authorises `remove`'s.
    #[serde(skip)]
    pub(crate) pending_provider_removals: HashSet<(String, String)>,
}

/// `manual_pick_tier` from state.json, migrating 0.12.1's `manual_holds`: a
/// held pick (the held key is still the pick) maps to tier Draining.
fn migrate_manual_pick_tier(v: &serde_json::Value) -> std::collections::HashMap<String, String> {
    let mut tiers: std::collections::HashMap<String, String> = v
        .get("manual_pick_tier")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    let holds: std::collections::HashMap<String, String> = v
        .get("manual_holds")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    let picks: std::collections::HashMap<String, String> = v
        .get("manual_picks")
        .and_then(|x| serde_json::from_value(x.clone()).ok())
        .unwrap_or_default();
    for (slug, held) in holds {
        let still_the_pick = picks
            .get(&slug)
            .is_none_or(|p| p.eq_ignore_ascii_case(&held));
        if still_the_pick && !tiers.contains_key(&slug) {
            tiers.insert(slug, "draining".to_string());
        }
    }
    tiers
}

/// Parse `v[field]` into `T`, defaulting when absent; a present-but-malformed
/// value is logged (not silently dropped) before defaulting.
fn parse_field_or_warn<T: serde::de::DeserializeOwned + Default>(
    v: &serde_json::Value,
    field: &str,
) -> T {
    match v.get(field) {
        None => T::default(),
        Some(x) => serde_json::from_value(x.clone()).unwrap_or_else(|e| {
            crate::logging::log(&format!(
                "warn: failed to parse {field} in state.json, resetting it: {e}"
            ));
            T::default()
        }),
    }
}

/// Per-app config directory. Delegates to the platform Paths backend so the
/// path resolves to the OS-appropriate location (`~/.config/usagio` on
/// macOS, XDG on Linux, `%APPDATA%\usagio` on Windows). Kept as a
/// `Result` for callsite stability; the underlying trait call is infallible
/// today.
pub(crate) fn config_dir() -> Result<PathBuf> {
    // Test-only tripwire: every unit test that lands here MUST have installed
    // a `ScopedConfigDir` / `TestConfigDir` first. Without one, a stray
    // `State::load()` or `state.save()` inside a test would resolve to the
    // developer's real `~/.config/usagio`. That's how one prior test
    // wiped a live account list. Panic loudly instead of silently corrupting
    // real data.
    #[cfg(test)]
    {
        assert!(
            home_override().is_some(),
            "store::config_dir() called from a unit test with no HOME_OVERRIDE \
             installed — wrap the test in ScopedConfigDir (in-crate) or \
             TestConfigDir (integration) so state.json writes stay in a tempdir."
        );
    }

    if let Some(home) = home_override() {
        let p = home.join(".config").join(crate::paths::APP_SLUG);
        // security-01 (v0.5.2 audit): harden the top-level config dir itself,
        // not just `backups/` beneath it — see the non-override branch below
        // for the full rationale.
        let _ = ensure_dir_0700(&p);
        return Ok(p);
    }

    let p = crate::platform().paths().config_dir(crate::paths::APP_SLUG);
    // Guard against a platform Paths impl returning an empty or relative path
    // because e.g. HOME is unset. Every downstream call to `config_dir()`
    // joins onto this, so a bad root would silently create state under CWD —
    // fail loudly with actionable context instead.
    if p.as_os_str().is_empty() || p.is_relative() {
        anyhow::bail!(
            "cannot resolve config directory: platform returned {p:?} \
             (is $HOME set?)"
        );
    }
    // security-01 (v0.5.2 audit): `backups/` under this dir was hardened to
    // 0700 (`ensure_dir_0700`) but the parent `~/.config/usagio` itself was
    // never chmod'd — it's created ad hoc by whichever caller happens to
    // `create_dir_all` it first (e.g. `with_state_lock`'s lock file,
    // `save_state_safe`'s state.json), under the process umask, so it can
    // land world-readable (0755) and expose account emails / metadata (not
    // token bytes, those live only in 0600 files, but still directory
    // listing + timestamps) to other local users. Best-effort: a chmod
    // failure here must not break every caller of `config_dir()`.
    let _ = ensure_dir_0700(&p);
    Ok(p)
}

/// `claudeAiOauth.refreshTokenExpiresAt` from a Claude keychain blob.
pub(crate) fn blob_refresh_token_expires_at(blob: &str) -> Option<i64> {
    serde_json::from_str::<serde_json::Value>(blob)
        .ok()?
        .get("claudeAiOauth")?
        .get("refreshTokenExpiresAt")?
        .as_i64()
}

fn state_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("state.json"))
}

impl State {
    pub(crate) fn load() -> Result<State> {
        let path = state_path()?;
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(e).context("reading state.json"),
        };
        let v: serde_json::Value =
            serde_json::from_slice(&bytes).context("state.json is corrupt; edit or remove it")?;
        Ok(State::from_value(&v))
    }

    /// Build a State from parsed JSON, migrating the old name-keyed shape
    /// (`Account.name`, `active` = a name) to the email-keyed shape.
    pub(crate) fn from_value(v: &serde_json::Value) -> State {
        let mut accounts = Vec::new();
        // Map an old `name` -> resolved email so a legacy `active` (a name) can be
        // migrated to the new email key.
        let mut name_to_email: Vec<(String, String)> = Vec::new();
        let mut unparsed_accounts: Vec<serde_json::Value> = Vec::new();

        // Real entries first, then preserved raw ones (which may have been
        // repaired since); a raw entry whose key a real one already holds is
        // dropped by the dedup below in favour of the usable copy.
        let entries = ["accounts", "unparsed_accounts"]
            .into_iter()
            .filter_map(|f| v.get(f).and_then(|a| a.as_array()))
            .flatten();
        for obj in entries {
            {
                let access_token = obj.get("access_token").and_then(|x| x.as_str());
                let refresh_token = obj.get("refresh_token").and_then(|x| x.as_str());
                let (Some(access_token), Some(refresh_token)) = (access_token, refresh_token)
                else {
                    crate::logging::log(&format!(
                        "warn: state.json accounts[] entry without access_token/\
                         refresh_token (email={:?}); keeping it untouched, the account is \
                         unusable until it is re-captured",
                        obj.get("email").and_then(|x| x.as_str())
                    ));
                    unparsed_accounts.push(obj.clone());
                    continue; // not a usable account entry
                };
                let legacy_name = obj.get("name").and_then(|x| x.as_str());
                let email = obj
                    .get("email")
                    .and_then(|x| x.as_str())
                    .map(String::from)
                    .or_else(|| {
                        obj.get("oauth_account")
                            .and_then(|o| o.get("emailAddress"))
                            .and_then(|x| x.as_str())
                            .map(String::from)
                    })
                    // Last resort so nothing is lost: fall back to the old name.
                    .or_else(|| legacy_name.map(String::from));
                if let (Some(name), Some(em)) = (legacy_name, email.as_deref()) {
                    name_to_email.push((name.to_string(), em.to_string()));
                }
                let candidate = Account {
                    email,
                    access_token: access_token.to_string(),
                    refresh_token: refresh_token.to_string(),
                    expires_at: obj.get("expires_at").and_then(|x| x.as_i64()).unwrap_or(0),
                    keychain_blob: obj
                        .get("keychain_blob")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    oauth_account: obj.get("oauth_account").cloned().filter(|x| !x.is_null()),
                    user_id: obj
                        .get("user_id")
                        .and_then(|x| x.as_str())
                        .map(String::from),
                    cached_usage: obj
                        .get("cached_usage")
                        .and_then(|x| serde_json::from_value(x.clone()).ok()),
                    notif_state: obj
                        .get("notif_state")
                        .and_then(|x| serde_json::from_value(x.clone()).ok())
                        .unwrap_or_default(),
                    needs_relogin: obj
                        .get("needs_relogin")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false),
                    live_write_pending: obj
                        .get("live_write_pending")
                        .and_then(|x| x.as_str())
                        .map(String::from),
                    no_subscription: obj
                        .get("no_subscription")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false),
                    plan: obj.get("plan").and_then(|x| x.as_str()).map(String::from),
                    profile_refresh_after: obj
                        .get("profile_refresh_after")
                        .and_then(|x| x.as_i64()),
                    login_store: obj
                        .get("login_store")
                        .and_then(|x| x.as_str())
                        .map(String::from),
                };
                // robustness-05 (v0.5.1 audit): dedup by lowercased email as we
                // build the list. Every account-keyed lookup elsewhere in
                // this type (`find`/`find_mut`/`upsert`) resolves to only
                // the FIRST matching entry, so a second entry sharing an
                // email (a hand-edited or merged-backup state.json) would
                // otherwise load silently, double-count in every
                // enumeration, and have its tokens rot forever since nothing
                // could ever target it again. Only dedup when the email
                // actually resolved — merging on the empty-string key would
                // wrongly collapse multiple genuinely-unresolved accounts
                // into one.
                let existing_idx = if candidate.email.is_some() {
                    accounts
                        .iter()
                        .position(|a: &Account| a.key().eq_ignore_ascii_case(candidate.key()))
                } else {
                    None
                };
                if let Some(existing_idx) = existing_idx {
                    let existing = &accounts[existing_idx];
                    if candidate.expires_at > existing.expires_at {
                        crate::logging::log(&format!(
                            "warn: state.json had duplicate account entries for {}; \
                             keeping the newer grant (expires_at={}), dropping the \
                             older (expires_at={})",
                            candidate.key(),
                            candidate.expires_at,
                            existing.expires_at
                        ));
                        accounts[existing_idx] = candidate;
                    } else {
                        crate::logging::log(&format!(
                            "warn: state.json had duplicate account entries for {}; \
                             keeping the newer grant (expires_at={}), dropping the \
                             older (expires_at={})",
                            existing.key(),
                            existing.expires_at,
                            candidate.expires_at
                        ));
                    }
                } else {
                    accounts.push(candidate);
                }
            }
        }

        let active = v.get("active").and_then(|x| x.as_str()).map(|a| {
            // If it already matches an account email, keep it; else migrate a
            // legacy active-name to that account's email.
            if accounts.iter().any(|acc| acc.key().eq_ignore_ascii_case(a)) {
                a.to_string()
            } else if let Some((_, em)) = name_to_email
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(a))
            {
                em.clone()
            } else {
                a.to_string()
            }
        });

        // v1→v2 migration: a missing/absent `schema_version` means this file
        // predates `State::providers` entirely. Nothing to move — Claude
        // accounts already live in `accounts` above, unchanged — so the
        // "migration" is simply defaulting `providers` to empty and always
        // reporting the in-memory result as the current schema version (see
        // `STATE_SCHEMA_VERSION`'s doc). Parse problems below are logged via
        // `logging::log`, which resolves `config_dir()` — under `cfg(test)`
        // that panics without a `HOME_OVERRIDE`, so tests that feed
        // malformed input here must hold a `ScopedConfigDir`.
        if let Some(sv) = v.get("schema_version").and_then(|x| x.as_u64()) {
            if sv > u64::from(STATE_SCHEMA_VERSION) {
                crate::logging::log(&format!(
                    "warn: state.json schema_version {sv} is newer than this build \
                     understands ({STATE_SCHEMA_VERSION}); fields added by the newer \
                     version will be lost on the next save"
                ));
            }
        }
        let providers: std::collections::HashMap<String, ProviderAccounts> = v
            .get("providers")
            .and_then(|p| p.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(slug, val)| {
                        parse_provider_accounts(slug, val).map(|pa| (slug.clone(), pa))
                    })
                    .collect()
            })
            .unwrap_or_default();

        // A raw entry superseded by a usable account of the same key is stale.
        unparsed_accounts.retain(|e| {
            raw_account_key(e)
                .is_none_or(|k| !accounts.iter().any(|a| a.key().eq_ignore_ascii_case(&k)))
        });

        let mut state = State {
            schema_version: STATE_SCHEMA_VERSION,
            accounts,
            unparsed_accounts,
            active,
            providers,
            autoswap_disabled: v
                .get("autoswap_disabled")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            trigger_pct: v.get("trigger_pct").and_then(|x| x.as_f64()),
            use_credits_when_exhausted: v
                .get("use_credits_when_exhausted")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
            tray_icon_mode: v
                .get("tray_icon_mode")
                .and_then(|x| x.as_str())
                .map(String::from),
            notification_config: v
                .get("notification_config")
                .and_then(|x| match serde_json::from_value(x.clone()) {
                    Ok(cfg) => Some(cfg),
                    Err(e) => {
                        crate::logging::log(&format!(
                            "warn: failed to parse notification_config, resetting to defaults: {e}"
                        ));
                        None
                    }
                })
                .unwrap_or_default(),
            manual_holds: parse_field_or_warn(v, "manual_holds"),
            manual_picks: parse_field_or_warn(v, "manual_picks"),
            manual_pick_at: parse_field_or_warn(v, "manual_pick_at"),
            manual_pick_tier: migrate_manual_pick_tier(v),
            swap_memory: v
                .get("swap_memory")
                .and_then(|x| x.as_object())
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(slug, val)| match serde_json::from_value(val.clone()) {
                            Ok(m) => Some((slug.clone(), m)),
                            Err(e) => {
                                crate::logging::log(&format!(
                                    "warn: failed to parse swap_memory.{slug} in \
                                         state.json, dropping it: {e}"
                                ));
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default(),
            history_aliases: parse_field_or_warn(v, "history_aliases"),
            renewed_logins: parse_field_or_warn(v, "renewed_logins"),
            pending_removals: HashSet::new(),
            pending_provider_removals: HashSet::new(),
        };
        state.upgrade_provider_keys();
        state.register_history_aliases();
        state
    }

    /// Rename every provider account whose provider now keys it differently
    /// (see `Provider::upgraded_account_key`).
    fn upgrade_provider_keys(&mut self) {
        let mut renames = Vec::new();
        for (slug, pa) in &self.providers {
            let Some(provider) = crate::providers::get(slug) else {
                continue;
            };
            for a in &pa.accounts {
                if let Some(to) = provider.upgraded_account_key(a) {
                    renames.push((slug.clone(), a.key.clone(), to));
                }
            }
        }
        for (slug, from, to) in renames {
            if self.rename_provider_account(&slug, &from, &to) {
                crate::logging::log(&format!(
                    "event=account_key_upgraded provider={slug} from={from} to={to}"
                ));
            }
        }
    }

    /// If `key` has no account in `slug` but its email-only (pre-workspace)
    /// form does, rename that account to `key`: a capture of a legacy entry
    /// whose workspace could not be derived on load.
    pub(crate) fn adopt_legacy_provider_key(&mut self, slug: &str, key: &str) {
        let email = crate::providers::trait_def::key_email(key);
        if email.len() == key.len() || self.find_provider_account(slug, key).is_some() {
            return;
        }
        if self.find_provider_account(slug, email).is_some() {
            self.rename_provider_account(slug, email, key);
        }
    }

    /// Rename `slug`'s account `from` to `to` everywhere state refers to it
    /// (active, queued switch, manual pick/hold, swap memory), authorise the
    /// old key's disappearance for the save guard, and keep its usage
    /// history reachable. Refuses when `to` already exists.
    fn rename_provider_account(&mut self, slug: &str, from: &str, to: &str) -> bool {
        if from.eq_ignore_ascii_case(to) || self.find_provider_account(slug, to).is_some() {
            return false;
        }
        let Some(pa) = self.providers.get_mut(slug) else {
            return false;
        };
        let Some(acct) = pa.find_mut(from) else {
            return false;
        };
        let old = std::mem::replace(&mut acct.key, to.to_string());
        let same = |k: &str| k.eq_ignore_ascii_case(&old);
        let fix = |k: &mut String| {
            if same(k) {
                *k = to.to_string();
            }
        };
        if let Some(active) = pa.active.as_mut() {
            fix(active);
        }
        // The sign-in store it was added with, so renewals keep reopening it
        // and the store sweep keeps it.
        if let Some(store) = pa.login_stores.remove(&old.to_lowercase()) {
            pa.login_stores.insert(to.to_lowercase(), store);
        }
        if let Some(pending) = pa.pending_switch.as_mut() {
            fix(&mut pending.key);
            if let Some(from) = pending.from.as_mut() {
                fix(from);
            }
            if let Some(renewed) = pending.renewed_account.as_mut() {
                fix(&mut renewed.key);
            }
        }
        for map in [&mut self.manual_holds, &mut self.manual_picks] {
            if let Some(k) = map.get_mut(slug) {
                fix(k);
            }
        }
        if let Some(memory) = self.swap_memory.get_mut(slug) {
            let (old_lc, new_lc) = (old.to_ascii_lowercase(), to.to_ascii_lowercase());
            if let Some(v) = memory.left_at.remove(&old_lc) {
                memory.left_at.insert(new_lc.clone(), v);
            }
            if let Some(v) = memory.trigger_left.remove(&old_lc) {
                memory.trigger_left.insert(new_lc.clone(), v);
            }
            if let Some(v) = memory.drained.remove(&old_lc) {
                memory.drained.insert(new_lc.clone(), v);
            }
            for k in [&mut memory.last_seen_active, &mut memory.draining]
                .into_iter()
                .flatten()
            {
                fix(k);
            }
        }
        self.pending_provider_removals
            .insert((slug.to_lowercase(), old.to_lowercase()));
        let aliases = self.history_aliases.entry(slug.to_string()).or_default();
        // A chain of renames keeps pointing at the original history key.
        let history = aliases
            .remove(&old.to_ascii_lowercase())
            .unwrap_or_else(|| old.clone());
        aliases.insert(to.to_ascii_lowercase(), history);
        self.register_history_aliases();
        true
    }

    fn register_history_aliases(&self) {
        for (slug, aliases) in &self.history_aliases {
            for (key, legacy) in aliases {
                crate::usage_log::register_history_alias(slug, key, legacy);
            }
        }
    }

    /// The account `slug` is held on, if the hold still applies: the user's
    /// manual choice is still that provider's active account. A hold left
    /// behind by a later `claude /login` (or any other switch we didn't
    /// record) is ignored.
    pub(crate) fn manual_hold(&self, slug: &str) -> Option<&str> {
        self.still_active(slug, self.manual_holds.get(slug)?)
    }

    /// The account the user picked by hand for `slug`, if it is still that
    /// provider's active account (see `manual_hold`).
    pub(crate) fn manual_pick(&self, slug: &str) -> Option<&str> {
        self.still_active(slug, self.manual_picks.get(slug)?)
    }

    fn still_active<'a>(&self, slug: &str, key: &'a str) -> Option<&'a str> {
        let active = if slug == crate::providers::CLAUDE_SLUG {
            self.active.as_deref()
        } else {
            self.provider_accounts(slug)?.active.as_deref()
        };
        active
            .is_some_and(|a| a.eq_ignore_ascii_case(key))
            .then_some(key)
    }

    /// Hold `slug` on `key` (a manual switch), or clear its hold (`None`: an
    /// auto-swap or auto-pick moved it).
    pub(crate) fn set_manual_hold(&mut self, slug: &str, key: Option<&str>) {
        set_or_clear(&mut self.manual_holds, slug, key);
    }

    /// Record `key` as `slug`'s manual pick, or clear it (`None`: an
    /// auto-swap or auto-pick moved it).
    pub(crate) fn set_manual_pick(&mut self, slug: &str, key: Option<&str>) {
        set_or_clear(&mut self.manual_picks, slug, key);
        match key {
            Some(_) => {
                self.manual_pick_at
                    .insert(slug.to_string(), chrono::Utc::now().timestamp());
            }
            None => {
                self.manual_pick_at.remove(slug);
                self.manual_pick_tier.remove(slug);
            }
        }
    }

    /// Record `slug`'s manual-pick tier (`None` clears it).
    pub(crate) fn set_manual_pick_tier(&mut self, slug: &str, tier: Option<&str>) {
        set_or_clear(&mut self.manual_pick_tier, slug, tier);
    }

    /// Record a change of `slug`'s active account in its swap memory (§3.5):
    /// `left_at[from]`, `last_switch_at`, `last_seen_active`. Only when the key
    /// actually changed — same-account token adoption is not a change.
    pub(crate) fn note_active_change(
        &mut self,
        slug: &str,
        from: Option<&str>,
        to: &str,
        kind: crate::autoswap::memory::ChangeKind,
    ) {
        if from.is_some_and(|f| f.eq_ignore_ascii_case(to)) {
            return;
        }
        let m = self.swap_memory.entry(slug.to_string()).or_default();
        m.note_active_change(from, to, chrono::Utc::now().timestamp(), kind);
        // An engine switch hands its leave latch over so it lands in the same
        // locked write as the switch itself (§3.5).
        if let Some(from) = from {
            if let Some((k, l)) = crate::autoswap::shell::take_leave_latch(slug, from) {
                m.apply_latch(from, k, l);
            }
        }
    }

    /// Persist this state to `~/.config/usagio/state.json`.
    ///
    /// Delegates to [`save_state_safe`], which:
    /// * refuses to write if the new state DROPS any account not marked in
    ///   `pending_removals` (guards against a stale/blank load wiping the
    ///   config), and
    /// * writes a rolling backup of the previous `state.json` under
    ///   `backups/state-YYYYMMDD-HHMMSS.json` (keeping the last 20) before
    ///   overwriting.
    ///
    /// The atomic tmp+rename semantics of the underlying writer are preserved.
    pub(crate) fn save(&self) -> Result<()> {
        save_state_safe(self)
    }

    /// Look up an account by exact email (case-insensitive).
    pub(crate) fn find(&self, email: &str) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|a| a.key().eq_ignore_ascii_case(email))
    }

    pub(crate) fn find_mut(&mut self, email: &str) -> Option<&mut Account> {
        self.accounts
            .iter_mut()
            .find(|a| a.key().eq_ignore_ascii_case(email))
    }

    /// Resolve a user-supplied selector (a full email or a unique prefix) to an
    /// account's email key. Ambiguous prefixes and misses are errors.
    pub(crate) fn resolve(&self, selector: &str) -> Result<String> {
        let sel = selector.trim();
        if sel.is_empty() {
            return Err(anyhow!("no account specified"));
        }
        // Exact (case-insensitive) email match wins outright.
        if let Some(a) = self.find(sel) {
            return Ok(a.key().to_string());
        }
        let matches: Vec<&str> = self
            .accounts
            .iter()
            .map(|a| a.key())
            .filter(|k| k.to_lowercase().starts_with(&sel.to_lowercase()))
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).to_string()),
            [] => Err(anyhow!("no account matches '{sel}'")),
            many => Err(anyhow::Error::new(AmbiguousSelector(format!(
                "'{sel}' is ambiguous — matches: {}",
                many.join(", ")
            )))),
        }
    }

    pub(crate) fn upsert(&mut self, acct: Account) {
        let key = acct.key().to_string();
        // A fresh capture supersedes a stale unusable copy of the same key.
        self.unparsed_accounts
            .retain(|e| raw_account_key(e).is_none_or(|k| !k.eq_ignore_ascii_case(&key)));
        if let Some(existing) = self.find_mut(&key) {
            *existing = acct;
        } else {
            self.accounts.push(acct);
        }
    }

    /// Drop the account matching `email` (case-insensitive) AND authorise the
    /// drop for the next `save()` by recording its key in `pending_removals`.
    /// The authorization is what lets `save_state_safe` distinguish this
    /// intentional removal from an accidental account-list wipe.
    pub(crate) fn remove(&mut self, email: &str) -> bool {
        let before = self.accounts.len();
        // Snapshot the keys we're about to drop so pending_removals can carry
        // their canonical lowercase form (matches the diff below in
        // `save_state_safe`).
        let removed_keys: Vec<String> = self
            .accounts
            .iter()
            .filter(|a| a.key().eq_ignore_ascii_case(email))
            .map(|a| a.key().to_lowercase())
            .collect();
        self.accounts
            .retain(|a| !a.key().eq_ignore_ascii_case(email));
        let raw_before = self.unparsed_accounts.len();
        self.unparsed_accounts
            .retain(|e| raw_account_key(e).is_none_or(|k| !k.eq_ignore_ascii_case(email)));
        let raw_dropped = self.unparsed_accounts.len() != raw_before;
        let changed = self.accounts.len() != before || raw_dropped;
        if changed {
            for k in removed_keys {
                self.pending_removals.insert(k);
            }
            if raw_dropped {
                self.pending_removals.insert(email.to_lowercase());
            }
        }
        changed
    }

    // -----------------------------------------------------------------
    // Per-provider (non-Claude) account slots — state v2.
    // -----------------------------------------------------------------

    /// Read-only view of `slug`'s multi-account slot, or `None` if nothing has
    /// ever been captured for that provider.
    pub(crate) fn provider_accounts(&self, slug: &str) -> Option<&ProviderAccounts> {
        self.providers.get(slug)
    }

    /// Mutable view of `slug`'s multi-account slot, creating an empty one if
    /// this is the first account ever captured for that provider.
    pub(crate) fn provider_accounts_mut(&mut self, slug: &str) -> &mut ProviderAccounts {
        self.providers.entry(slug.to_string()).or_default()
    }

    /// Look up one account within `slug`'s slot by key (case-insensitive).
    pub(crate) fn find_provider_account(&self, slug: &str, key: &str) -> Option<&ProviderAccount> {
        self.providers.get(slug)?.find(key)
    }

    pub(crate) fn find_provider_account_mut(
        &mut self,
        slug: &str,
        key: &str,
    ) -> Option<&mut ProviderAccount> {
        self.providers.get_mut(slug)?.find_mut(key)
    }

    /// Insert or replace an account within `slug`'s slot, keyed on
    /// `acct.key`.
    pub(crate) fn upsert_provider_account(&mut self, slug: &str, acct: ProviderAccount) {
        self.provider_accounts_mut(slug).upsert(acct);
    }

    /// Drop `key` from `slug`'s slot AND authorise the drop for the next
    /// `save()` (mirrors `remove()`'s `pending_removals` contract, scoped to
    /// provider accounts).
    pub(crate) fn remove_provider_account(&mut self, slug: &str, key: &str) -> bool {
        let Some(pa) = self.providers.get_mut(slug) else {
            return false;
        };
        let before = pa.accounts.len();
        pa.accounts.retain(|a| !a.key.eq_ignore_ascii_case(key));
        let dropped_raw = pa.drop_unparsed(key);
        let changed = pa.accounts.len() != before || dropped_raw;
        if changed {
            pa.login_stores.remove(&key.to_lowercase());
            if pa
                .active
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(key))
            {
                pa.active = None;
            }
            self.pending_provider_removals
                .insert((slug.to_lowercase(), key.to_lowercase()));
        }
        changed
    }
}

fn set_or_clear(
    map: &mut std::collections::HashMap<String, String>,
    slug: &str,
    key: Option<&str>,
) {
    match key {
        Some(k) => {
            map.insert(slug.to_string(), k.to_string());
        }
        None => {
            map.remove(slug);
        }
    }
}

// ---------------------------------------------------------------------------
// save_state_safe: overwrite protection + rolling backups
// ---------------------------------------------------------------------------

/// Cap on rolling `state.json` backups kept under `backups/`. 20 is a middle
/// ground between "one botched save can't erase everything" and disk cost —
/// each backup is a few KB even with a dozen accounts.
const BACKUP_KEEP_COUNT: usize = 20;

/// Minimum spacing between rolling backups for saves that keep the same set
/// of accounts. Without it every poll (each rewrites usage snapshots) rotated
/// the whole 20-file history out within minutes.
const BACKUP_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Whether a routine (same-accounts) save should write a rolling backup: no
/// backup yet, the newest is at least [`BACKUP_MIN_INTERVAL`] old, or it is
/// dated in the future (the clock went back), so its age can't be trusted.
fn backup_due(backups_dir: &Path, now: std::time::SystemTime) -> bool {
    let Ok(rd) = std::fs::read_dir(backups_dir) else {
        return true;
    };
    let newest = rd
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("state-")
                && name.ends_with(".json")
                && !name.starts_with("state-rejected-")
        })
        .filter_map(|e| e.metadata().and_then(|m| m.modified()).ok())
        .max();
    match newest {
        None => true,
        Some(m) => match now.duration_since(m) {
            Ok(age) => age >= BACKUP_MIN_INTERVAL,
            // Slack for filesystem timestamp rounding; beyond it, a future
            // mtime means the clock moved back.
            Err(e) => e.duration() > std::time::Duration::from_secs(60),
        },
    }
}

/// Persist `state` to `state.json` with two guards on top of the atomic
/// tmp+rename write path:
///
/// 1. **Overwrite protection.** Reads the existing `state.json` from disk,
///    diffs its account emails against `state.accounts`, and REFUSES the
///    write if any old email is missing without being marked in
///    `state.pending_removals`. On refusal, dumps the rejected in-memory
///    state to `backups/state-rejected-<unix_ts>.json` (owner-only; account
///    keys only, tokens redacted) so the user has both the "before" (on
///    disk) and a token-free picture of the rejected in-memory state.
/// 2. **Rolling backups.** Before overwriting, copies the current
///    `state.json` to `backups/state-YYYYMMDD-HHMMSS.json` (mode 0600 under
///    a 0700 dir), then prunes so at most [`BACKUP_KEEP_COUNT`] survive.
fn save_state_safe(state: &State) -> Result<()> {
    let dir = config_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = state_path()?;

    // (1) Overwrite protection.
    //
    // If the existing state.json can't be READ (non-NotFound I/O error) or can't
    // be PARSED (corruption / partial write), the guard below can't run — and
    // that must NOT be silent: a corrupt or unreadable file is exactly when a
    // stale/empty in-memory state could otherwise wipe accounts. Log it loudly
    // so the situation is diagnosable (the rolling backup still preserves the old
    // bytes in the parse-fail case, so the accounts are recoverable from
    // backups/, but the operator needs to know the safety net was bypassed).
    let json = serde_json::to_vec_pretty(state)?;
    let existing = std::fs::read(&path);
    // Nothing to do when the file already holds this state: no rewrite, and
    // no rolling backup that would push real history out. "This state" means
    // what loading the file would give: callers save under the state lock,
    // so a state that equals its own load is unchanged. Compared as JSON
    // values, not bytes, because the map fields serialize in per-process hash
    // order. This is the one place every save passes through, so no caller
    // has to remember to skip an unchanged save itself.
    if existing.as_deref().is_ok_and(|old| {
        old == json.as_slice()
            || serde_json::from_slice::<serde_json::Value>(old).is_ok_and(|on_disk| {
                serde_json::to_value(State::from_value(&on_disk)).ok()
                    == serde_json::to_value(state).ok()
            })
    }) {
        return Ok(());
    }
    if let Err(ref e) = existing {
        if e.kind() != std::io::ErrorKind::NotFound {
            crate::logging::log(&format!(
                "save_state: could not read existing state.json for overwrite protection \
                 ({e}); guard AND rolling backup SKIPPED for this write"
            ));
        }
    }
    if let Ok(old_bytes) = existing {
        // Whether the set of accounts differs from the file's: such a save is
        // always backed up; other changes (usage snapshots, token refreshes)
        // are backed up at most once per BACKUP_MIN_INTERVAL.
        let mut membership_changed = true;
        let parsed = serde_json::from_slice::<serde_json::Value>(&old_bytes);
        if let Err(ref e) = parsed {
            crate::logging::log(&format!(
                "save_state: existing state.json is unparseable ({e}); overwrite-protection \
                 guard SKIPPED — writing anyway (the unparseable file is rolled to backups/ first)"
            ));
        }
        if let Ok(v) = parsed {
            let old = State::from_value(&v);
            // Usable accounts and preserved raw (tokenless) entries both
            // count, on each side: an entry kept raw in memory is not a drop.
            let new_keys: HashSet<String> = state
                .accounts
                .iter()
                .map(|a| a.key().to_lowercase())
                .chain(state.unparsed_accounts.iter().filter_map(raw_account_key))
                .map(|k| k.to_lowercase())
                .collect();
            let mut unauthorized: Vec<String> = old
                .accounts
                .iter()
                .map(|a| a.key().to_lowercase())
                .chain(old.unparsed_accounts.iter().filter_map(raw_account_key))
                .map(|k| k.to_lowercase())
                .filter(|k| !new_keys.contains(k) && !state.pending_removals.contains(k))
                .collect();
            unauthorized.dedup();
            // Same guard, scoped to each non-Claude provider's slot: a
            // provider-account key present on disk but missing from the
            // in-memory state (without an explicit `remove_provider_account`
            // authorization) is refused for the same reason a Claude account
            // drop is — a stale/blank load must never silently wipe a
            // captured account.
            //
            // The on-disk side is read from the RAW json (not the lossy
            // `from_value` parse) so an entry that failed to deserialize is
            // still protected; it survives in memory as `unparsed_accounts`.
            let mut unauthorized_provider: Vec<String> = Vec::new();
            let new_provider_keys = provider_keys_in_state(state);
            for (slug_lc, k) in raw_provider_account_keys(&v) {
                if !new_provider_keys.contains(&(slug_lc.clone(), k.clone()))
                    && !state
                        .pending_provider_removals
                        .contains(&(slug_lc.clone(), k.clone()))
                {
                    unauthorized_provider.push(format!("{slug_lc}:{k}"));
                }
            }
            let old_keys: HashSet<String> = old
                .accounts
                .iter()
                .map(|a| a.key().to_string())
                .chain(old.unparsed_accounts.iter().filter_map(raw_account_key))
                .map(|k| k.to_lowercase())
                .collect();
            let old_provider_keys: HashSet<(String, String)> =
                raw_provider_account_keys(&v).into_iter().collect();
            membership_changed = old_keys != new_keys || old_provider_keys != new_provider_keys;
            if !unauthorized.is_empty() || !unauthorized_provider.is_empty() {
                // Dump a REDACTED diagnostic (account keys/emails only, no
                // tokens) into config_dir/backups/ with owner-only permissions.
                // The old path wrote plaintext OAuth tokens to /tmp (shared,
                // default umask, world-readable on macOS multi-user systems).
                // See H2 in the round-1 codeaudit findings.
                let ts = chrono::Utc::now().timestamp();
                let backups_dir = dir.join("backups");
                let _ = ensure_dir_0700(&backups_dir);
                // R2-2 (round-2 codeaudit): uniquify with `-N` if two refusals
                // land in the same second, mirroring write_rolling_backup, so
                // the second dump doesn't silently overwrite the first.
                let mut dump_path = backups_dir.join(format!("state-rejected-{ts}.json"));
                let mut n: u32 = 1;
                while dump_path.exists() {
                    dump_path = backups_dir.join(format!("state-rejected-{ts}-{n}.json"));
                    n += 1;
                }
                let redacted = redact_state_for_dump(state);
                let dump_bytes = serde_json::to_vec_pretty(&redacted).unwrap_or_default();
                let dump_note = match write_private(&dump_path, &dump_bytes) {
                    Ok(()) => format!(
                        "Redacted (token-free) diagnostic written to {}",
                        dump_path.display()
                    ),
                    Err(e) => format!(
                        "Redacted diagnostic could NOT be written to {} ({e})",
                        dump_path.display()
                    ),
                };
                // R2-1: cap the rejected-dump family separately so a run of
                // consecutive refusals cannot grow unbounded, and cannot
                // dilute the BACKUP_KEEP_COUNT cap shared with real backups
                // (prune_backups matches both `state-*` prefixes).
                let _ = prune_rejected_dumps(&backups_dir, BACKUP_KEEP_COUNT, Some(&dump_path));
                let msg = format!(
                    "REFUSED save_state: would drop {} claude account(s) without an explicit \
                     remove(): {:?}, and {} provider account(s) without an explicit \
                     remove_provider_account(): {:?}. {}. On-disk state.json is UNCHANGED.",
                    unauthorized.len(),
                    unauthorized,
                    unauthorized_provider.len(),
                    unauthorized_provider,
                    dump_note,
                );
                crate::logging::log(&msg);
                return Err(anyhow!("{msg}"));
            }
        }

        // (2) Rolling backup of the (still-current) state.json. Best-effort:
        // a backup failure logs but does NOT block the save — losing a backup
        // is far less bad than blocking a legitimate write.
        if membership_changed || backup_due(&dir.join("backups"), std::time::SystemTime::now()) {
            if let Err(e) = write_rolling_backup(&dir, &path, &old_bytes) {
                crate::logging::log(&format!("backup: rolling copy failed: {e:#}"));
            }
        }
    }

    let tmp = path.with_extension("json.tmp");
    // Create the temp file owner-only from the start (no umask window), then
    // rename it into place; clean up the temp file on any failure.
    if let Err(e) = write_private(&tmp, &json) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).context("writing state.json.tmp");
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).context("renaming state.json");
    }
    // Durability: the tmp file's data was fsync'd in write_private, but the
    // rename itself (the directory entry) is not durable until the containing
    // directory is fsync'd. Without this, a crash right after this returns can
    // leave the directory pointing at neither the old nor the new file. Best-
    // effort — the rename already gives readers an atomic old-or-new view, so a
    // fsync hiccup must not fail a legitimate save (same philosophy as the
    // rolling-backup step above).
    if let Err(e) = fsync_dir(&dir) {
        crate::logging::log(&format!("state.json: parent dir fsync failed: {e:#}"));
    }
    Ok(())
}

/// fsync a directory so a preceding `rename` into it is durable across a crash.
/// Opening a directory read-only and calling `sync_all` is the portable-on-unix
/// way to flush its entries; on non-unix it's a no-op (the atomic-replace still
/// holds for readers, only crash-durability is best-effort there).
#[cfg(unix)]
fn fsync_dir(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}
#[cfg(not(unix))]
fn fsync_dir(_dir: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// Compute the account emails present in the on-disk `state.json` but absent
/// from `new_state` — i.e. exactly what a restore to `new_state` would drop.
/// Used by the Restore… dialog (`menubar::backup::handle_backup_restore_dialog`) to
/// build a confirmation that names the accounts, rather than just a bare
/// count (H2, v0.5.0 codeaudit — "will drop 2 account(s)" told the user
/// nothing about *which* two).
pub(crate) fn accounts_dropped_by(new_state: &State) -> Result<Vec<String>> {
    let path = state_path()?;
    let old_bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("reading state.json"),
    };
    let v: serde_json::Value =
        serde_json::from_slice(&old_bytes).context("state.json is corrupt")?;
    let old = State::from_value(&v);
    let new_keys: HashSet<String> = new_state
        .accounts
        .iter()
        .map(|a| a.key().to_lowercase())
        .collect();
    let mut dropped: Vec<String> = old
        .accounts
        .iter()
        .filter(|a| !new_keys.contains(&a.key().to_lowercase()))
        .map(|a| a.key().to_string())
        .collect();
    // Provider-account drops are reported as "<slug>:<key>" so the caller can
    // distinguish them from Claude emails in the confirmation dialog.
    let new_provider_keys = provider_keys_in_state(new_state);
    for (slug, k) in raw_provider_account_keys(&v) {
        if !new_provider_keys.contains(&(slug.clone(), k.clone())) {
            dropped.push(format!("{slug}:{k}"));
        }
    }
    // `old.providers` is a HashMap: sort so repeated calls (and the Restore
    // re-check under the lock) compare equal when nothing changed.
    dropped.sort();
    Ok(dropped)
}

/// Restore `state.json` from `new_state`, explicitly authorising any account
/// drops relative to the current on-disk state before delegating to
/// [`save_state_safe`]. The caller (the Restore… dialog) MUST already have
/// confirmed those drops with the user — see [`accounts_dropped_by`] — this
/// function's job is only to carry that authorization through the same
/// drop-protection guard every other write goes through, rather than
/// bypassing it. Runs under the state lock (H2, v0.5.0 codeaudit: the prior
/// restore path took no lock at all, racing the daemon poll / a concurrent
/// CLI command).
pub(crate) fn save_state_restore(
    _lock: &crate::credentials::StateGuard,
    mut new_state: State,
) -> Result<()> {
    let dropped = accounts_dropped_by(&new_state).unwrap_or_default();
    for entry in dropped {
        // `accounts_dropped_by` reports provider-account drops as
        // "<slug>:<key>" (see its doc) — route those into
        // `pending_provider_removals` instead of `pending_removals` so both
        // guards in `save_state_safe` see their matching authorization.
        // Route "<slug>:<key>" entries to `pending_provider_removals` even
        // when the whole `providers[slug]` bucket has been dropped by the
        // restore. The prior guard (`new_state.providers.contains_key(slug)`)
        // meant a restore that dropped an entire provider silently fell
        // through to the Claude-only `pending_removals` set, which
        // `save_state_safe`'s guard then refused — surfacing as "restore
        // failed to preserve auth" even though the drop was authorized.
        // `accounts_dropped_by`'s "slug:" prefix is the authoritative source
        // of truth here; if it says provider, we trust it.
        match entry.split_once(':') {
            Some((slug, key)) => {
                new_state
                    .pending_provider_removals
                    .insert((slug.to_lowercase(), key.to_lowercase()));
            }
            None => {
                new_state.pending_removals.insert(entry.to_lowercase());
            }
        }
    }
    save_state_safe(&new_state)
}

/// Stash the live `state.json` (if any) to
/// `<config_dir>/backups/pre-restore-<unix_ts>.json` (owner-only: `0700` dir,
/// `0600` file) ahead of a Restore… overwrite. Returns the stash path, or
/// `None` if there was no live file to preserve.
///
/// H2 (v0.5.0 codeaudit): the prior implementation stashed to
/// `/tmp/usagio-state-pre-restore-<ts>.json` — a world-writable shared
/// directory with a default umask — which briefly exposed the full,
/// non-redacted OAuth tokens (access/refresh/id_token) to any other local
/// user. This mirrors the fix already applied to the "REFUSED save" dump
/// path (see `save_state_safe`'s doc comment) but had not been applied here
/// because this restore flow was written fresh for v0.5.0's "Restore…"
/// dialog.
pub(crate) fn stash_pre_restore(config_dir: &Path) -> Result<Option<PathBuf>> {
    let live = state_path()?;
    if !live.exists() {
        return Ok(None);
    }
    let backups_dir = config_dir.join("backups");
    ensure_dir_0700(&backups_dir).context("preparing backups directory")?;
    let ts = chrono::Utc::now().timestamp();
    let mut dst = backups_dir.join(format!("pre-restore-{ts}.json"));
    let mut n: u32 = 1;
    while dst.exists() {
        dst = backups_dir.join(format!("pre-restore-{ts}-{n}.json"));
        n += 1;
    }
    // Copy (never rename away) so lock-free `State::load` readers always see
    // the live file; the restore's own tmp+rename write then replaces it
    // atomically. `write_private` creates the stash owner-only.
    let bytes = std::fs::read(&live).context("reading live state.json for pre-restore stash")?;
    write_private(&dst, &bytes).context("writing pre-restore stash")?;
    // Keep only a small number of stashes; they are not covered by
    // `prune_backups` (which matches `state-*`).
    let _ = prune_pre_restore_stashes(&backups_dir, PRE_RESTORE_KEEP_COUNT, &dst);
    Ok(Some(dst))
}

/// Number of `pre-restore-*.json` stashes kept under `backups/`.
const PRE_RESTORE_KEEP_COUNT: usize = 5;

/// Delete the oldest `pre-restore-*.json` stashes beyond `keep`, never
/// touching `just_written`.
fn prune_pre_restore_stashes(dir: &Path, keep: usize, just_written: &Path) -> Result<()> {
    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for e in std::fs::read_dir(dir)
        .context("read backups dir")?
        .flatten()
    {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("pre-restore-") || !name.ends_with(".json") {
            continue;
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        entries.push((e.path(), mtime));
    }
    entries.sort_by_key(|(_, m)| *m);
    while entries.len() > keep {
        let (p, _) = entries.remove(0);
        if p != just_written {
            let _ = std::fs::remove_file(&p);
        }
    }
    Ok(())
}

/// Build a token-free serialisation of `state` suitable for a diagnostic
/// dump when `save_state_safe` refuses a write. Preserves account keys,
/// emails, `active`, and `pending_removals` so the developer can reason
/// about what was rejected — replaces every secret string with "<redacted>".
pub(crate) fn redact_state_for_dump(state: &State) -> serde_json::Value {
    let accounts: Vec<serde_json::Value> = state
        .accounts
        .iter()
        .map(|a| {
            serde_json::json!({
                "email": a.email,
                "expires_at": a.expires_at,
                "access_token": "<redacted>",
                "refresh_token": "<redacted>",
                "keychain_blob": "<redacted>",
                "user_id": a.user_id,
                "oauth_account": a.oauth_account,
                "needs_relogin": a.needs_relogin,
                "no_subscription": a.no_subscription,
            })
        })
        .collect();
    let providers: serde_json::Value = state
        .providers
        .iter()
        .map(|(slug, pa)| {
            let accts: Vec<serde_json::Value> = pa
                .accounts
                .iter()
                .map(|a| {
                    serde_json::json!({
                        "key": a.key,
                        "expires_at": a.expires_at,
                        "secret_blob": "<redacted>",
                        "access_token": "<redacted>",
                        "refresh_token": "<redacted>",
                        "identity_email": a.identity_email,
                        "needs_relogin": a.needs_relogin,
                        "no_subscription": a.no_subscription,
                    })
                })
                .collect();
            (
                slug.clone(),
                serde_json::json!({ "accounts": accts, "active": pa.active }),
            )
        })
        .collect();
    serde_json::json!({
        "schema_version": state.schema_version,
        "accounts": accounts,
        "active": state.active,
        "providers": providers,
        "autoswap_disabled": state.autoswap_disabled,
        "trigger_pct": state.trigger_pct,
        "use_credits_when_exhausted": state.use_credits_when_exhausted,
        "tray_icon_mode": state.tray_icon_mode,
        "pending_removals": state.pending_removals.iter().collect::<Vec<_>>(),
        "pending_provider_removals": state
            .pending_provider_removals
            .iter()
            .map(|(s, k)| format!("{s}:{k}"))
            .collect::<Vec<_>>(),
    })
}

/// Copy the bytes we just read for `state_path` into a timestamped file under
/// `<dir>/backups/`, then prune so at most `BACKUP_KEEP_COUNT` survive.
fn write_rolling_backup(dir: &Path, _state_path: &Path, current_bytes: &[u8]) -> Result<()> {
    let backups_dir = dir.join("backups");
    ensure_dir_0700(&backups_dir).context("preparing backups directory")?;
    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    // Uniquify with a per-boot counter suffix if two saves land in the same
    // second — otherwise the second save silently overwrites the first
    // (defeating the "20 rolling backups" guarantee).
    let mut dst = backups_dir.join(format!("state-{ts}.json"));
    let mut n: u32 = 1;
    while dst.exists() {
        dst = backups_dir.join(format!("state-{ts}-{n}.json"));
        n += 1;
    }
    if let Err(e) = write_private(&dst, current_bytes) {
        // Don't leave a truncated/empty backup that would count against (and
        // eventually evict) good ones.
        let _ = std::fs::remove_file(&dst);
        return Err(e).context("writing backup file");
    }
    prune_backups(&backups_dir, BACKUP_KEEP_COUNT, Some(&dst))?;
    Ok(())
}

/// Enumerate `state-*.json` under `dir`, sort by mtime ascending, and delete
/// the oldest until at most `keep` survive.
///
/// Never evicts `just_written` (a skewed clock can make the newest backup
/// sort as the oldest). Backups dated in the future (written before the clock
/// went back) are evicted first, so post-jump history is not reduced to the
/// one file just written.
fn prune_backups(dir: &Path, keep: usize, just_written: Option<&Path>) -> Result<()> {
    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for e in std::fs::read_dir(dir).context("read backups dir")? {
        let e = match e {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("state-") || !name.ends_with(".json") {
            continue;
        }
        // R2-1: rolling-backup cap must not evict/count rejected dumps —
        // they have their own cap via `prune_rejected_dumps`.
        if name.starts_with("state-rejected-") {
            continue;
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        entries.push((e.path(), mtime));
    }
    // A little slack for filesystem timestamp rounding.
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    entries.sort_by_key(|(_, m)| (*m <= future, *m));
    let mut i = 0;
    while entries.len() > keep && i < entries.len() {
        if Some(entries[i].0.as_path()) == just_written {
            i += 1;
            continue;
        }
        let (p, _) = entries.remove(i);
        let _ = std::fs::remove_file(&p);
    }
    Ok(())
}

/// R2-1: cap `state-rejected-*.json` diagnostic dumps at `keep` so a run of
/// consecutive save refusals cannot grow unbounded. Oldest are evicted first,
/// never `just_written` (the dump the REFUSED log line points at).
fn prune_rejected_dumps(dir: &Path, keep: usize, just_written: Option<&Path>) -> Result<()> {
    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for e in std::fs::read_dir(dir).context("read backups dir")? {
        let e = match e {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("state-rejected-") || !name.ends_with(".json") {
            continue;
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        entries.push((e.path(), mtime));
    }
    entries.sort_by_key(|(_, m)| *m);
    let mut i = 0;
    while entries.len() > keep && i < entries.len() {
        if Some(entries[i].0.as_path()) == just_written {
            i += 1;
            continue;
        }
        let (p, _) = entries.remove(i);
        let _ = std::fs::remove_file(&p);
    }
    Ok(())
}

/// List backup files (name, mtime) newest-first. v0.5.0 dropped the menu-bar
/// "Restore from backup ▸ <list>" submenu that used to render these directly
/// (replaced by a native file panel defaulting to the backups directory —
/// see `menubar::backup::handle_backup_restore_dialog`), but this stays a public,
/// tested entry point for anything that wants to enumerate rolling backups
/// (a future `usagio backups list` CLI command, or a test).
#[allow(dead_code)]
fn list_backups() -> Result<Vec<(PathBuf, std::time::SystemTime)>> {
    let dir = config_dir()?.join("backups");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for e in std::fs::read_dir(&dir).context("read backups dir")? {
        let e = match e {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("state-") || !name.ends_with(".json") {
            continue;
        }
        // Redacted diagnostic dumps live alongside rolling backups but must
        // NOT appear as a restore candidate — restoring one would clobber the
        // live state with `<redacted>` tokens.
        if name.starts_with("state-rejected-") {
            continue;
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        out.push((e.path(), mtime));
    }
    out.sort_by_key(|(_, mt)| std::cmp::Reverse(*mt));
    Ok(out)
}

/// Path of the live state.json for callers that need to render or open it
/// (menu bar "Copy current state" / "Restore" flows).
pub(crate) fn state_json_path() -> Result<PathBuf> {
    state_path()
}

fn ensure_dir_0700(p: &Path) -> Result<()> {
    std::fs::create_dir_all(p).context("creating dir")?;
    // Best-effort, matching the prior `#[cfg(unix)]` behavior: a chmod
    // failure here shouldn't fail the caller, only the mkdir above should.
    // No-op on Windows — see `Platform::secure_permissions`.
    let _ = crate::platform::current().secure_permissions(p);
    Ok(())
}

/// Write `bytes` to `path`, creating the file owner-only (0600) from the start
/// (no umask window). Shared by every writer of token-bearing files.
#[cfg(unix)]
pub(crate) fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // `mode` only applies on creation; tighten a pre-existing wider file.
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(bytes)?;
    // Flush the data to disk before the handle drops. For the state.json
    // atomic-replace path this is what makes the tmp file's contents durable
    // BEFORE `save_state_safe` renames it into place — without it a crash can
    // leave a zero-length / half-written state.json that fails to parse on the
    // next load. write_private only ever handles small secret/state blobs, so
    // the fsync cost is negligible and durability is the right default here.
    f.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

// ---------------------------------------------------------------------------
// In-crate test guard. Every unit test that ends up calling `config_dir()`
// (directly or via `State::load()` / `state.save()` / `with_state_lock`) MUST
// install one of these first — the tripwire in `config_dir()` panics
// otherwise, so a bug can never wipe the developer's real state.json.
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) struct ScopedConfigDir {
    _home: tempfile::TempDir,
    prev: Option<PathBuf>,
}

#[cfg(test)]
impl ScopedConfigDir {
    /// Allocate a fresh tempdir and repoint the thread-local `HOME_OVERRIDE`
    /// at it. Old override (if any) is restored on drop.
    pub(crate) fn new() -> Self {
        let home = tempfile::tempdir().expect("tempdir for ScopedConfigDir");
        let prev = home_override();
        set_home_override(Some(home.path().to_path_buf()));
        Self { _home: home, prev }
    }

    /// Path of the tempdir this guard is pinning as `$HOME`.
    pub(crate) fn home(&self) -> PathBuf {
        self._home.path().to_path_buf()
    }
}

#[cfg(test)]
impl Drop for ScopedConfigDir {
    fn drop(&mut self) {
        set_home_override(self.prev.take());
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
