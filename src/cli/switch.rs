//! `usagio switch` / `start` / `continue`.

use anyhow::{anyhow, bail, Result};

use crate::providers;
use crate::providers::require;
use crate::providers::Provider;
use crate::selectors::{ambiguous_provider_selector, provider_selector_matches, select_account};
use crate::store::State;
use crate::switching::provider::{
    provider_by_slug, provider_supports_swap, queued_provider_switch, switch_provider_expecting,
    switch_to_provider_account, try_provider_switch_pending,
};

#[derive(Clone, Copy)]
pub(crate) enum Launch {
    Fresh,
    Continue,
}

// ---------------------------------------------------------------------------
// switch / start / continue
// ---------------------------------------------------------------------------

pub(crate) fn cmd_switch(selector: Option<&str>, launch: Option<Launch>) -> Result<()> {
    let state = State::load()?;
    if state.providers.values().all(|p| p.accounts.is_empty()) {
        bail!("no accounts yet; capture one with: usagio capture");
    }
    // An explicit pick under the trigger stays until the trigger (no
    // proactive flip-back), then auto-swaps as usual. A pick already at/over
    // the trigger holds until it's exhausted (see `State::manual_holds`).
    if let Some(sel) = selector {
        if let Some((slug, account)) = sel.split_once(':') {
            let slug = slug.to_ascii_lowercase();
            provider_by_slug(&slug)?;
            let key = select_account(&state, &slug, (!account.is_empty()).then_some(account))?;
            return finish_provider_switch(&slug, &key, launch, !account.is_empty());
        }
        let mut matches = provider_selector_matches(&state, sel);
        return match matches.len() {
            0 => bail!("no account matches '{sel}'"),
            1 => {
                let (slug, key) = matches.remove(0);
                finish_provider_switch(&slug, &key, launch, true)
            }
            _ => bail!(ambiguous_provider_selector(sel, &matches)),
        };
    }
    // No selector: auto-pick within the first registered switchable provider
    // that has captured accounts (`provider:` picks another).
    let slug = providers::all()
        .iter()
        .map(|p| p.provider_id())
        .find(|slug| {
            provider_supports_swap(slug)
                && state
                    .provider_accounts(slug)
                    .is_some_and(|pa| !pa.accounts.is_empty())
        })
        .ok_or_else(|| anyhow!("no switchable accounts; capture one with: usagio capture"))?;
    let key = select_account(&state, slug, None)?;
    finish_provider_switch(slug, &key, launch, false)
}

fn finish_provider_switch(slug: &str, key: &str, launch: Option<Launch>, hold: bool) -> Result<()> {
    let provider = provider_by_slug(slug)?;
    if launch.is_some() && !provider.capabilities().supports_launch {
        bail!("launching {} is not supported", provider.display_name());
    }
    let label = switch_to_provider_account(slug, key, hold)?;
    if try_provider_switch_pending(slug, key)? {
        println!("Switch to {label} ({slug}) is queued until the client finishes its work.");
        if launch.is_none() {
            return Ok(());
        }
        wait_for_queued_provider_switch(slug, key, hold, |secs| {
            std::thread::sleep(std::time::Duration::from_secs(secs));
        })?;
        ensure_switch_landed(slug, key, &label)?;
    }
    println!("Active login is now {label} ({slug}).");
    println!(
        "New {} sessions will use it. Already-running sessions keep their current \
         account until they're restarted.",
        provider.display_name()
    );
    launch_selected_client(provider, launch)
}

/// Re-drive the queued switch to `key` until it leaves the queue, calling
/// `pause(secs)` between attempts. Each re-drive probes the client (a
/// subprocess for Codex), so back off from 1s to 5s while it is still busy.
fn wait_for_queued_provider_switch(
    slug: &str,
    key: &str,
    hold: bool,
    mut pause: impl FnMut(u64),
) -> Result<()> {
    let mut wait = 1;
    while let Some(pending) = queued_provider_switch(slug, key)? {
        pause(wait);
        // Compare-and-set on the intent seen before the pause: a newer pick
        // queued meanwhile wins, and the loop ends on the next check.
        switch_provider_expecting(slug, key, hold, Some(&pending))?;
        wait = (wait + 1).min(5);
    }
    Ok(())
}

/// After waiting out a queued switch: bail unless `key` really became active
/// (the queue may have been superseded or cancelled instead).
fn ensure_switch_landed(slug: &str, key: &str, label: &str) -> Result<()> {
    let active = State::load()?
        .provider_accounts(slug)
        .and_then(|pa| pa.active.clone());
    if active.is_some_and(|a| a.eq_ignore_ascii_case(key)) {
        return Ok(());
    }
    bail!("the queued switch to {label} ({slug}) did not complete; it is not the active login")
}

fn launch_selected_client(provider: &dyn Provider, launch: Option<Launch>) -> Result<()> {
    let Some(launch) = launch else {
        return Ok(());
    };
    println!("\nLaunching {}…\n", provider.display_name());
    let mode = match launch {
        Launch::Fresh => providers::trait_def::LaunchMode::Fresh,
        Launch::Continue => providers::trait_def::LaunchMode::Continue,
    };
    let status = require(provider.launcher())?.launch_client(mode)?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

#[cfg(test)]
#[path = "switch_tests.rs"]
mod tests;
