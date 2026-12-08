//! `usagio token`: print a fresh access token.

use anyhow::{bail, Context, Result};
use chrono::Utc;

use crate::lifecycle;
use crate::selectors::resolve_account_selector;
use crate::store::State;
use crate::switching::provider::provider_by_slug;

/// The `(slug, key)` `usagio token` prints for: the selector's account, or
/// the only captured account when none is given.
fn token_target(state: &State, selector: Option<&str>) -> Result<(String, String)> {
    if let Some(sel) = selector {
        return resolve_account_selector(state, sel);
    }
    let mut all: Vec<(String, String)> = Vec::new();
    for (slug, pa) in &state.providers {
        all.extend(pa.accounts.iter().map(|a| (slug.clone(), a.key.clone())));
    }
    match all.len() {
        1 => Ok(all.remove(0)),
        0 => bail!("no accounts; capture one with: usagio capture"),
        _ => bail!("multiple accounts; specify one by email or prefix (provider:email)"),
    }
}

/// GUARANTEE: never POST /token for the ACTIVE account of a provider whose
/// vendor CLI rotates it (a single-use refresh token would invalidate the live
/// CLI's copy → forced re-login): adopt the vendor slot's current token
/// instead, so a script gets the same bearer the CLI is using. Any other
/// account is refreshed when near expiry.
pub(crate) fn cmd_token(selector: Option<&str>) -> Result<()> {
    let state = State::load()?;
    let (slug, key) = token_target(&state, selector)?;
    let provider = provider_by_slug(&slug)?;
    let acct = match lifecycle::ensure_fresh_with_fallback(provider, &key) {
        Ok(a) => a,
        Err(e) if lifecycle::is_auth_error(&e) => {
            let hint = provider
                .cli_login_hint()
                .map(|h| format!("run `{h}` for it or "))
                .unwrap_or_default();
            bail!(
                "account {key} needs re-login (refresh token rejected); {hint}click the \
                 account row in the menu"
            );
        }
        Err(e) => return Err(e).with_context(|| format!("token refresh for {key} failed")),
    };
    let vendor_owned = state
        .active_key(&slug)
        .is_some_and(|a| a.eq_ignore_ascii_case(&key))
        && provider
            .token_lifecycle()
            .is_some_and(|t| t.supports_active_refresh());
    if vendor_owned && acct.expires_at != 0 && acct.expires_at <= Utc::now().timestamp() {
        eprintln!(
            "warning: {key}'s access token (the one {} is using) has expired; use the \
             CLI to renew it — usagio never refreshes the active login",
            provider.display_name()
        );
    }
    println!("{}", acct.access_token);
    Ok(())
}

#[cfg(test)]
#[path = "token_tests.rs"]
mod tests;
