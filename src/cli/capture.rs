//! `usagio capture` / `add`: save the logged-in account, and the shared login-persist path the sign-in window also uses.

use anyhow::{anyhow, Context, Result};
use chrono::Utc;

use crate::notifications::notify;
use crate::providers::require;
use crate::state_ops::with_state_lock;
use crate::store::{ProviderAccount, State};
use crate::switching::provider::{commit_provider_switch, provider_by_slug};
use crate::{lifecycle, logging, login, providers, store};

// ---------------------------------------------------------------------------
// capture — snapshot the current keychain login, keyed by its email
// ---------------------------------------------------------------------------

pub(crate) fn cmd_capture(args: &[String]) -> Result<()> {
    // The headless twin of the menu's "Capture ▸ <provider>" items. No arg
    // captures the first registered provider that can capture a login.
    // Slugs are lowercase; match a `Codex` the way a `Codex:` qualifier is.
    let slug = match args.first() {
        Some(s) => s.to_ascii_lowercase(),
        None => providers::all()
            .iter()
            .find(|p| p.login_capture().is_some())
            .map(|p| p.provider_id().to_string())
            .context("no provider in this build can capture a login")?,
    };
    // Validate the provider up front for a clean error (and its display name).
    let provider = provider_by_slug(&slug)?;
    let (key, existed) = capture_current_generic(&slug)?;
    println!(
        "{} {} {key} — it's the active {} login.",
        if existed { "Refreshed" } else { "Captured" },
        provider.display_name(),
        slug
    );
    Ok(())
}

/// `captured` as a stored account, keeping what a fresh login doesn't carry
/// over from the `existing` record (usage, notification and plan state). A
/// provider with an `IdentityRefresh` keeps the richer stored identity and
/// folds in what the login reported.
fn account_from_login(
    provider: &dyn providers::trait_def::Provider,
    key: String,
    captured: providers::trait_def::CapturedAccount,
    existing: Option<&ProviderAccount>,
) -> ProviderAccount {
    let mut acct = ProviderAccount::from_captured(key, captured);
    let Some(old) = existing else {
        return acct;
    };
    acct.cached_usage = old.cached_usage.clone();
    acct.notif_state = old.notif_state.clone();
    acct.plan = old.plan.clone();
    acct.identity_refresh_after = old.identity_refresh_after;
    if let Some(refresh) = provider.identity_refresh() {
        let live = acct.identity_snapshot();
        acct.identity_email = old.identity_email.clone().or(acct.identity_email);
        acct.identity_uuid = old.identity_uuid.clone().or(acct.identity_uuid);
        acct.identity_display_name = old
            .identity_display_name
            .clone()
            .or(acct.identity_display_name);
        if !old.identity_native_blob.is_null() {
            acct.identity_native_blob = old.identity_native_blob.clone();
        }
        if let Some(update) = refresh.merge_live_identity(&acct, &live) {
            acct.apply_identity_update(&update);
        }
    }
    acct
}

/// Capture whatever `slug` currently has logged in on this host into
/// `State::providers[slug]`, and make it that provider's active account.
/// Returns the account key and whether it already existed (so callers can say
/// "Captured" vs. "Refreshed"). Shared by the CLI and the menu bar.
pub(crate) fn capture_current_generic(slug: &str) -> Result<(String, bool)> {
    let provider = provider_by_slug(slug)?;
    let captured = require(provider.login_capture())
        .and_then(|c| c.capture_current_login())
        .map_err(|e| anyhow!("{e}"))?
        .ok_or_else(|| match provider.cli_login_hint() {
            Some(h) => anyhow!("nothing to capture — run `{h}` first"),
            None => anyhow!("nothing to capture — is {slug} logged in on this host?"),
        })?;
    let key = provider.account_identifier(&captured.identity);

    let existed = with_state_lock(|_| {
        let mut state = State::load()?;
        state.adopt_legacy_provider_key(slug, &key);
        let existing = state.find_provider_account(slug, &key).cloned();
        let existed = existing.is_some();
        let acct = account_from_login(provider, key.clone(), captured, existing.as_ref());
        state.upsert_provider_account(slug, acct);
        // Capture always reflects whatever is currently logged in, so it
        // also becomes the active account for this provider.
        state.provider_accounts_mut(slug).active = Some(key.clone());
        state.save()?;
        Ok(existed)
    })?;
    logging::log(&format!(
        "event=capture provider={slug} account={key} existed={existed}"
    ));
    Ok((key, existed))
}

/// Save a login the user just completed in usagio's sign-in window or browser
/// ("Renew login…"). Unlike `capture`, it never changes which account is
/// active. A renewal of the ACTIVE account is staged as a pending switch and
/// published through the shared handoff (immediately when the client is idle
/// or has no handoff; otherwise once it drains — retried every poll).
///
/// `new_store` is the sign-in window store a brand-new sign-in used; it's
/// remembered on the account so later renewals reuse that session.
pub(crate) fn persist_login(
    provider: &dyn providers::trait_def::Provider,
    captured: providers::trait_def::CapturedAccount,
    new_store: Option<&str>,
) -> Result<login::Renewed> {
    let slug = provider.provider_id();
    let key = provider.account_identifier(&captured.identity);
    let active = with_state_lock(|_| {
        let mut state = State::load()?;
        state.adopt_legacy_provider_key(slug, &key);
        let existing = state.find_provider_account(slug, &key).cloned();
        let mut acct =
            account_from_login(provider, key.clone(), captured.clone(), existing.as_ref());
        acct.no_subscription = existing.as_ref().is_some_and(|a| a.no_subscription);
        if let (Some(old), Some(flow)) = (existing.as_ref(), provider.login_flow()) {
            acct.secret_blob = flow.merge_renewed_blob(&old.secret_blob, &acct.secret_blob);
        }
        if let Some(store) = new_store {
            state
                .provider_accounts_mut(slug)
                .login_stores
                .insert(key.to_lowercase(), store.to_string());
        }
        let active = state.provider_accounts_mut(slug).active.as_deref() == Some(key.as_str());
        // A switch to a DIFFERENT account is already queued: never overwrite
        // that intent. Stage the renewed tokens only; the queued switch
        // finishes first.
        let other_queued = state
            .provider_accounts(slug)
            .and_then(|pa| pa.pending_switch.as_ref())
            .is_some_and(|pending| pending.key != key);
        if other_queued && active {
            logging::log(&format!(
                "event=renewal_handoff_deferred provider={slug} reason=other_switch_pending"
            ));
        }
        let active = active && !other_queued;
        if active {
            let accounts = state.provider_accounts_mut(slug);
            let drain_token = accounts
                .pending_switch
                .as_ref()
                .and_then(|pending| pending.drain_token.clone());
            accounts.pending_switch = Some(store::PendingSwitch {
                key: key.clone(),
                // A renewal is not a pick: `manual: false` on a switch whose
                // target is already active marks it so the commit leaves
                // manual_pick/manual_hold alone.
                manual: false,
                from: accounts.active.clone(),
                drain_token,
                credentials_written: false,
                leave_latch: None,
                renewed_account: Some(acct),
                renewal: true,
            });
        } else {
            state.upsert_provider_account(slug, acct);
            // A queued switch TO this account may already have written its old
            // credentials to the vendor file; make the retry rewrite them.
            if let Some(pending) = state
                .provider_accounts_mut(slug)
                .pending_switch
                .as_mut()
                .filter(|pending| pending.key == key)
            {
                pending.credentials_written = false;
            }
        }
        state.save()?;
        Ok(active)
    })?;
    let mut made_live = false;
    if active {
        let refresh = lifecycle::refresh_lock()?;
        let attempt = (|| -> Result<bool> {
            let status = lifecycle::client_status(provider)?;
            let ready = with_state_lock(|lock| {
                let mut state = State::load()?;
                lifecycle::prepare_handoff(
                    lock, &refresh, provider, &status, &mut state, &key, false,
                )
            })?;
            if ready {
                commit_provider_switch(provider, slug, &key, false, false)?;
            }
            Ok(ready)
        })();
        match attempt {
            Ok(ready) => made_live = ready,
            Err(error) => logging::log(&format!(
                "event=renewal_handoff_pending provider={slug} reason={error}"
            )),
        }
    }
    let login_expires_at = provider
        .token_lifecycle()
        .and_then(|t| t.login_expires_at_ms(&captured.secret_blob));
    Ok(login::Renewed {
        key,
        login_expires_at,
        made_live,
    })
}

/// Once per expiry, tell the user a renewable login is about to die (the
/// vendor CLI itself starts nagging at the same point). Only providers with a
/// browser sign-in (a way to renew) and a stated login lifetime take part.
/// Lapsed-plan accounts are skipped — they render as their plan.
pub(crate) fn warn_expiring_logins() {
    let now = Utc::now().timestamp_millis();
    let due = with_state_lock(|_| {
        let mut st = State::load()?;
        let mut due = Vec::new();
        for provider in providers::all() {
            let (Some(_), Some(lifecycle)) = (provider.login_flow(), provider.token_lifecycle())
            else {
                continue;
            };
            let slug = provider.provider_id();
            let Some(pa) = st.providers.get_mut(slug) else {
                continue;
            };
            for a in pa.accounts.iter_mut().filter(|a| !a.no_subscription) {
                let at = lifecycle.login_expires_at_ms(&a.secret_blob);
                if login::should_warn_expiry(at, now, a.notif_state.login_expiry_warned) {
                    a.notif_state.login_expiry_warned = at;
                    due.push((a.key.clone(), at.unwrap_or(now)));
                }
            }
        }
        if !due.is_empty() {
            st.save()?;
        }
        Ok(due)
    })
    .unwrap_or_default();
    for (key, at) in due {
        let days = ((at - now) / 86_400_000).max(0);
        let when = if days >= 1 {
            format!("in {days}d")
        } else {
            "today".to_string()
        };
        notify(&format!(
            "{key}: login expires {when} — Renew login… in usagio"
        ));
    }
}

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
