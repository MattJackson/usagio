//! Resolving a user-typed account selector (`email`, prefix, `provider:email`).

use anyhow::{anyhow, bail, Result};

use crate::picking::auto_pick_for;
use crate::rows::provider_rows;
use crate::store::State;
use crate::switching::provider::provider_by_slug;
use crate::watch::cadence::TRIGGER_PCT;

/// Resolve `selector` (a full account key, or a unique case-insensitive
/// prefix, optionally `provider:`-qualified) against every provider's captured
/// accounts. Returns `(provider_slug, account_key)` on an unambiguous match.
/// Account keys are only unique within one provider, so the scan covers every
/// provider slot.
pub(crate) fn resolve_provider_selector(state: &State, selector: &str) -> Option<(String, String)> {
    let mut matches = provider_selector_matches(state, selector);
    (matches.len() == 1).then(|| matches.remove(0))
}

/// Every `(slug, key)` `selector` matches: the exact matches if any, else the
/// prefix matches. More than one means the selector is ambiguous.
pub(crate) fn provider_selector_matches(state: &State, selector: &str) -> Vec<(String, String)> {
    let (scope, sel) = selector
        .trim()
        .split_once(':')
        .map_or((None, selector.trim()), |(slug, key)| (Some(slug), key));
    if sel.is_empty() {
        return Vec::new();
    }
    let sel_lc = sel.to_lowercase();
    let mut exact: Vec<(String, String)> = Vec::new();
    let mut prefix: Vec<(String, String)> = Vec::new();
    for (slug, pa) in &state.providers {
        if scope.is_some_and(|scope| !scope.eq_ignore_ascii_case(slug)) {
            continue;
        }
        for a in &pa.accounts {
            let key_lc = a.key.to_lowercase();
            if key_lc == sel_lc {
                exact.push((slug.clone(), a.key.clone()));
            } else if key_lc.starts_with(&sel_lc) {
                prefix.push((slug.clone(), a.key.clone()));
            }
        }
    }
    // Stable order for messages (the provider map is a HashMap).
    exact.sort();
    prefix.sort();
    if exact.is_empty() {
        prefix
    } else {
        exact
    }
}

/// Resolve `selector` to one of `slug`'s account keys, or auto-pick among
/// them when none is given.
pub(crate) fn select_account(state: &State, slug: &str, selector: Option<&str>) -> Result<String> {
    match selector {
        Some(sel) => state.resolve_in(slug, sel),
        None => {
            let rows = provider_rows(state, slug);
            let trigger = state.trigger_pct.unwrap_or(TRIGGER_PCT);
            auto_pick_for(state, &rows, trigger, trigger)
        }
    }
}

/// Resolve an account selector across providers: `claude:x` / `codex:x`
/// qualify the provider; an unqualified selector must match exactly one
/// account across all providers (this feeds a destructive `rm`). Returns
/// `(slug, key)`.
pub(crate) fn resolve_account_selector(state: &State, sel: &str) -> Result<(String, String)> {
    if let Some((slug, account)) = sel.split_once(':') {
        let slug = slug.to_ascii_lowercase();
        provider_by_slug(&slug)?;
        return Ok((slug.clone(), state.resolve_in(&slug, account)?));
    }
    let mut matches = provider_selector_matches(state, sel);
    match matches.len() {
        0 => Err(anyhow!("no account matches '{sel}'")),
        1 => Ok(matches.remove(0)),
        _ => bail!(ambiguous_provider_selector(sel, &matches)),
    }
}

pub(crate) fn ambiguous_provider_selector(sel: &str, matches: &[(String, String)]) -> String {
    let list: Vec<String> = matches.iter().map(|(s, k)| format!("{s}:{k}")).collect();
    format!(
        "'{sel}' matches more than one account ({}); be more specific",
        list.join(", ")
    )
}

#[cfg(test)]
#[path = "selectors_tests.rs"]
mod tests;
