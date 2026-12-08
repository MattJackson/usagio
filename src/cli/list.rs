//! `usagio list`: the cached-usage table.

use anyhow::Result;
use chrono::Utc;

use crate::display::{age_str, bar, truncate};
use crate::picking::menu_order;
use crate::poll::plan::SUBSCRIPTION_RECHECK_SECS;
use crate::poll::providers::refresh_provider_usage_caches_with;
use crate::providers;
use crate::rows::{provider_rows, Row};
use crate::store::State;
use crate::watch::cadence::TRIGGER_PCT;

// ---------------------------------------------------------------------------
// list (default) — dashboard
// ---------------------------------------------------------------------------

pub(crate) fn cmd_list(args: &[String]) -> Result<()> {
    let refresh = args.iter().any(|a| a == "--refresh" || a == "-r");
    providers::init();
    // By default read the cache (no network); --refresh does exactly one fetch.
    if refresh {
        let trigger = State::load()
            .ok()
            .and_then(|s| s.trigger_pct)
            .unwrap_or(TRIGGER_PCT);
        refresh_provider_usage_caches_with(true, trigger, &std::collections::HashSet::new());
        crate::poll::identity::refresh_identities(usize::MAX, true);
    }
    let state = State::load()?;
    if state.providers.values().all(|p| p.accounts.is_empty()) {
        println!("No accounts yet. Log into one with its CLI, then: usagio capture [<provider>]");
        return Ok(());
    }
    // One section per provider in `providers::all()` order, each ordered by
    // `menu_order` and marked by that provider's own active key — the same
    // rules as the menu bar, so `usagio list` and the menu agree.
    for provider in providers::all() {
        let slug = provider.provider_id();
        let Some(pa) = state.providers.get(slug) else {
            continue;
        };
        if pa.accounts.is_empty() {
            continue;
        }
        let mut rows: Vec<Row> = provider_rows(&state, slug);
        let now = Utc::now();
        rows.sort_by(|a, b| menu_order(a, b, pa.active.as_deref(), now));
        println!("\n{}:", provider.display_name());
        render_table(&rows, pa.active.as_deref());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

pub(crate) fn render_table(rows: &[Row], active: Option<&str>) {
    println!();
    let mut header = format!(
        "{:<2} {:<28} {:<22} {:<11}",
        "", "ACCOUNT", "SESSION (5h)", "RESETS IN"
    );
    header.push_str(&format!("  {:<22} {:<11}", "WEEKLY (7d)", "RESETS IN"));
    header.push_str(&format!("  {:<10}", "UPDATED"));
    println!("{header}");
    println!("{}", "-".repeat(header.len()));

    for r in rows {
        let label = providers::trait_def::account_label(
            &r.email,
            rows.iter()
                .filter(|o| o.provider_id == r.provider_id)
                .map(|o| o.email.as_str()),
        );
        let marker = if active == Some(r.email.as_str()) {
            "▶"
        } else {
            " "
        };
        if r.no_subscription {
            println!(
                "{marker}  {:<28} no subscription (Free plan) — usage paused; re-checked every {}m",
                truncate(&label, 28),
                SUBSCRIPTION_RECHECK_SECS / 60,
            );
            continue;
        }
        if !r.has_data() {
            println!(
                "{marker}  {:<28} no data yet (run the menu-bar app or `usagio watch`)",
                truncate(&label, 28),
            );
            continue;
        }
        let mut line = format!(
            "{marker}  {:<28} {:<22} {:<11}",
            truncate(&label, 28),
            bar(r.session.pct),
            r.session.resets_in(),
        );
        line.push_str(&format!(
            "  {:<22} {:<11}",
            bar(r.weekly.pct),
            r.weekly.resets_in()
        ));
        line.push_str(&format!("  {:<10}", age_str(r.fetched_at)));
        println!("{line}");
    }
    println!();
    if active.is_none() {
        println!("(no active account tracked yet — `capture` the one you're on)");
    }
    println!(
        "Usage updates on a schedule (menu-bar app / `usagio watch`). \
         Run `usagio list --refresh` to fetch now.\n"
    );
}

#[cfg(test)]
#[path = "list_tests.rs"]
mod tests;
