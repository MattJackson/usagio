//! One watch cycle: refresh, assess, and swap.

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::cli::capture::warn_expiring_logins;
use crate::history::append_history;
use crate::poll::providers::refresh_provider_usage_caches_with;
use crate::poll::trackers::{
    fetch_tracker_key, record_inactive_fetch_failure, record_usage_fetch_429,
    record_usage_fetch_non_429, record_usage_fetch_success,
};
use crate::providers::require;
use crate::providers::trait_def::ProviderError;
use crate::rows::{cached_from_usage_snapshot, provider_rows, Row};
use crate::state_ops::{provider_active, with_state_lock};
use crate::store::{CachedUsage, State};
use crate::switching::manual_pick::settle_manual_picks;
use crate::switching::provider::{
    complete_pending_switches, provider_by_slug, provider_supports_swap,
};
use crate::watch::cadence::{cadence_max_pct, NEXT_CHECK_MIN_SECS};
use crate::{autoswap, credentials, logging, providers};

/// Anti-thrash state carried across watch cycles.
#[derive(Default)]
pub(crate) struct SwapGuard {
    pub(crate) last_swap: Option<std::time::Instant>,
    // The account the user switched to by hand, as `(slug, key)`. Mirrors
    // `State::manual_hold`, refreshed every cycle. Auto-swap stays on it
    // until it is exhausted or lapses, and never prepares a switch away from
    // it while every account is blocked.
    manual_locked_choice: Option<(String, String)>,
    // Any account the user switched to by hand, as `(slug, key)`. Mirrors
    // `State::manual_pick`. Blocks proactive flip-back off it; reaching the
    // trigger still swaps.
    pub(crate) manual_pick: Option<(String, String)>,
    // Settings ▸ Auto-swap ▸ "Use credits when every plan is used up".
    // Mirrors `State::use_credits_when_exhausted`, refreshed every cycle.
    pub(crate) use_credits: bool,
    // Auto-swap v2's in-memory shell state for this provider (request
    // budget, decision-log dedupe). Its persisted memory is in state.json.
    v2: autoswap::shell::ShellState,
}

/// Anti-thrash state for every provider: one independent `SwapGuard` each, so
/// a swap on one provider never starts another's cooldown or no-return window.
#[derive(Default)]
pub(crate) struct SwapGuards {
    by_provider: std::collections::HashMap<String, SwapGuard>,
}

impl SwapGuards {
    pub(crate) fn for_provider(&mut self, slug: &str) -> &mut SwapGuard {
        self.by_provider.entry(slug.to_string()).or_default()
    }
}

/// One switchable provider's result for a poll cycle.
pub(crate) struct ProviderCycle {
    pub(crate) slug: String,
    /// The provider's active account after this cycle (post-swap).
    pub(crate) active: Option<String>,
    /// The swap made this cycle, if any: (from, to).
    pub(crate) swapped: Option<(String, String)>,
    /// The active account's usage fetch was rate-limited (HTTP 429).
    pub(crate) rate_limited: bool,
    /// Accounts whose usage was fetched this cycle.
    pub(crate) fetched: usize,
    /// Accounts whose token refresh or usage fetch failed this cycle.
    pub(crate) failed: usize,
    /// The ACTIVE account's `Row::max_pct()` (session OR weekly, whichever is
    /// tighter), feeding `next_interval`'s cadence ramp. v0.5.13: scoped to the
    /// active account (see `cadence_max_pct`) so an inactive, already-maxed
    /// account can't pin the cadence at the 30s backstop indefinitely.
    pub(crate) max_pct: Option<f64>,
    /// Whether a swap is actionable this cycle: an eligible target exists for
    /// the active account, even if a cooldown currently blocks it. Feeds
    /// `next_interval` so the 30s backstop only engages when there is actually
    /// something to catch — a maxed active account with no eligible target
    /// (single-account user, or all others full/needs_relogin) falls back to
    /// BASE instead of hammering the usage endpoint into HTTP 429 (v0.5.17).
    pub(crate) actionable: bool,
    /// Auto-swap v2's urgency for this provider (`None` under the classic
    /// engine): selects the v2 cadence (60 s TIGHT floor, 120 s band cap).
    pub(crate) urgency: Option<autoswap::Urgency>,
    /// Auto-swap v2's next check time (estimate crossing, reset, cooldown
    /// expiry, pre-verify refresh): the loop wakes then even with no fetch due.
    pub(crate) next_check_at: Option<DateTime<Utc>>,
}

/// Result of one poll: one entry per switchable provider with accounts.
pub(crate) struct CycleOutcome {
    pub(crate) providers: Vec<ProviderCycle>,
}

/// `verify_swap_target`, telling a 429 (`Err(true)`, which arms the v2 storm
/// guard) from any other failure (`Err(false)`).
pub(crate) fn verify_swap_target_detailed(slug: &str, key: &str) -> std::result::Result<Row, bool> {
    let state = State::load().map_err(|_| false)?;
    let tracker = fetch_tracker_key(slug, key);
    let now_ts = Utc::now().timestamp();
    let mut rate_limited = false;
    let previous: Option<CachedUsage>;
    let fetched: std::result::Result<CachedUsage, String> = {
        let acct = state.find_provider_account(slug, key).ok_or(false)?;
        previous = acct.cached_usage.clone();
        // `ProviderAccount::expires_at` is epoch seconds (0 = unknown).
        if acct.needs_relogin || (acct.expires_at != 0 && acct.expires_at <= now_ts) {
            return Err(false);
        }
        match require(provider_by_slug(slug).map_err(|_| false)?.usage_source())
            .and_then(|usage| usage.fetch_account_usage(&acct.access_token, acct))
        {
            Ok(snap) => Ok(crate::rows::keep_higher_same_window(
                slug,
                previous.as_ref(),
                cached_from_usage_snapshot(&snap),
            )),
            Err(e) => {
                if matches!(e, ProviderError::RateLimited { .. }) {
                    rate_limited = true;
                    record_usage_fetch_429(&tracker);
                } else {
                    record_usage_fetch_non_429(&tracker);
                }
                Err(e.to_string())
            }
        }
    };
    let cu = match fetched {
        Ok(cu) => cu,
        Err(e) => {
            record_inactive_fetch_failure(&tracker, now_ts);
            logging::log(&format!(
                "swap target {slug}/{key}: usage re-check failed: {e}"
            ));
            return Err(rate_limited);
        }
    };
    record_usage_fetch_success(&tracker);
    if let Some(prev) = &previous {
        log_epoch_ends(slug, key, prev, &cu);
    }
    let saved = with_state_lock(|_| {
        let mut st = State::load()?;
        if let Some(a) = st.find_provider_account_mut(slug, key) {
            a.cached_usage = Some(cu.clone());
        }
        st.save()?;
        Ok(provider_rows(&st, slug)
            .into_iter()
            .find(|r| r.email.eq_ignore_ascii_case(key)))
    });
    match saved {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(false),
        Err(e) => {
            logging::log(&format!(
                "swap target {slug}/{key}: saving reading failed: {e:#}"
            ));
            Err(false)
        }
    }
}

/// Whether a window's epoch ended between two readings: its reported reset
/// changed AND either the old reset time has been reached or usage fell
/// (an early reset). A reset that moves while the old one is still ahead and
/// usage hasn't fallen is not an epoch end: an untouched Antigravity window
/// reports `now + window` on every read, and Claude's reset can jitter.
pub(crate) fn epoch_ended(
    old_pct: f64,
    new_pct: Option<f64>,
    old_reset: Option<i64>,
    new_reset: Option<i64>,
    now: i64,
) -> bool {
    let Some(o) = old_reset else {
        return false;
    };
    if Some(o) == new_reset {
        return false;
    }
    // A minute of slack for clock skew against the provider.
    now + 60 >= o || new_pct.is_some_and(|p| p < old_pct)
}

/// Epoch-end stranding log (§6, B18): when a window reset (`epoch_ended`),
/// log the last pre-reset pct — how much room expired unused.
pub(crate) fn log_epoch_ends(slug: &str, key: &str, old: &CachedUsage, new: &CachedUsage) {
    let now = Utc::now().timestamp();
    for (name, old_pct, new_pct, old_reset, new_reset) in [
        (
            "session",
            old.session_pct,
            new.session_pct,
            old.session_reset.as_deref(),
            new.session_reset.as_deref(),
        ),
        (
            "weekly",
            old.weekly_pct,
            new.weekly_pct,
            old.weekly_reset.as_deref(),
            new.weekly_reset.as_deref(),
        ),
    ] {
        let (Some(pct), Some(o), Some(n)) = (old_pct, old_reset, new_reset) else {
            continue;
        };
        let parse = |s: &str| DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp());
        if epoch_ended(pct, new_pct, parse(o), parse(n), now) {
            // R2-m4: room left on an account held back by a `trigger_left`
            // latch is the capacity-ordering cost of the latch.
            let latched = State::load().ok().is_some_and(|st| {
                st.swap_memory
                    .get(slug)
                    .and_then(|m| m.trigger_latch(key))
                    .is_some_and(|l| l.window.as_str() == name && l.resets_at == parse(o))
            });
            let unused = (100.0 - pct).max(0.0);
            logging::log(&format!(
                "event=epoch_end provider={slug} account={key} window={name} last_pct={pct:.0} \
                 unused_pts={unused:.0} latched_pts={:.0} reset={o}",
                if latched { unused } else { 0.0 }
            ));
        }
    }
}

/// Poll usage for every account (the only network path), record history, and
/// auto-swap each switchable provider's active account away if it has
/// reached `trigger` and a healthy target exists. Every switchable provider
/// goes through the same `provider_swap_cycle`. Shared by `usagio watch` and the menu-bar
/// poller.
pub(crate) fn watch_cycle(
    trigger: f64,
    ceiling: f64,
    guards: &mut SwapGuards,
    force: bool,
) -> Result<CycleOutcome> {
    complete_pending_switches();
    // Pre-cycle: absorb any on-disk credential rotations the vendor CLI made
    // behind our back (fsnotify may not fire on remote/network volumes, and
    // we want the invariant to hold even on the polling path). Then refresh
    // INACTIVE accounts eagerly so a user who switches to one later
    // doesn't have to wait for the reactive path to notice.
    for p in providers::all() {
        let _ = credentials::absorb_all_lagging(p.as_ref());
    }
    credentials::refresh_inactive_if_stale();

    // v2 budget (§5.7): an active fetch also respects the per-minute cap.
    let budget_now = Utc::now().timestamp();
    let spent: std::collections::HashSet<String> = providers::all()
        .iter()
        .map(|p| p.provider_id())
        .filter(|slug| {
            guards
                .for_provider(slug)
                .v2
                .budget
                .allow("", budget_now, true, false, 0)
                .is_err()
        })
        .map(str::to_string)
        .collect();
    let provider_refresh = refresh_provider_usage_caches_with(force, trigger, &spent);
    warn_expiring_logins();
    settle_manual_picks();

    let state = State::load()?;
    let now_ts = Utc::now().timestamp();
    let mut providers_out = Vec::new();
    for p in providers::all() {
        let slug = p.provider_id();
        if !provider_supports_swap(slug) {
            continue;
        }
        let mut rows = provider_rows(&state, slug);
        if rows.is_empty() {
            continue;
        }
        let active = provider_active(&state, slug);
        append_history(slug, &rows, active.as_deref());
        let rate_limited = provider_refresh.rate_limited.contains(slug);
        let active_fetched = provider_refresh.active_fetched.contains(slug);
        let saw_429 = provider_refresh.saw_429.contains(slug);
        let fetched = provider_refresh.fetched.get(slug).copied().unwrap_or(0);
        let failed = provider_refresh.failed.get(slug).copied().unwrap_or(0);
        let max_pct = cadence_max_pct(&rows, active.as_deref());
        let guard = guards.for_provider(slug);
        guard.manual_locked_choice = state
            .manual_hold(slug)
            .map(|k| (slug.to_string(), k.to_string()));
        guard.manual_pick = state
            .manual_pick(slug)
            .map(|k| (slug.to_string(), k.to_string()));
        guard.use_credits = state.use_credits_when_exhausted;
        if active_fetched {
            guard.v2.budget.note_request(now_ts);
        }
        if saw_429 {
            guard.v2.budget.note_429(now_ts);
        }
        let (swapped, actionable, urgency, next_check_at) = match active.as_deref() {
            Some(a) => {
                let r = autoswap::shell::run_cycle(
                    slug,
                    &mut rows,
                    a,
                    trigger,
                    ceiling,
                    &mut guard.v2,
                )?;
                (r.swapped, r.actionable, Some(r.urgency), r.next_check_at)
            }
            None => (None, false, None, None),
        };
        let next_check_at = if State::load()
            .ok()
            .and_then(|latest| {
                latest
                    .provider_accounts(slug)
                    .and_then(|accounts| accounts.pending_switch.clone())
            })
            .is_some()
        {
            Some(Utc::now() + chrono::Duration::seconds(NEXT_CHECK_MIN_SECS as i64))
        } else {
            next_check_at
        };
        providers_out.push(ProviderCycle {
            slug: slug.to_string(),
            active,
            swapped,
            rate_limited,
            fetched,
            failed,
            max_pct,
            actionable,
            urgency,
            next_check_at,
        });
    }
    crate::poll::identity::refresh_identities(
        if force {
            usize::MAX
        } else {
            crate::poll::identity::BATCH_SIZE
        },
        force,
    );
    Ok(CycleOutcome {
        providers: providers_out,
    })
}

/// One provider's auto-swap decision and execution for this cycle. Returns
/// the swap made (from, to), if any, and whether a swap is actionable (an
/// eligible target exists, even if a cooldown currently blocks it) — the
/// latter drives the cadence backstop (see `next_interval`).
/// Test entry point (`watch_cycle` dispatches inline so it can carry the v2
/// urgency to the cadence): v2 delegates to `autoswap::shell::run_cycle`.
#[cfg(test)]
fn provider_swap_cycle(
    slug: &str,
    rows: &mut [Row],
    active_email: &str,
    trigger: f64,
    ceiling: f64,
    guard: &mut SwapGuard,
) -> Result<(Option<(String, String)>, bool)> {
    {
        let r =
            autoswap::shell::run_cycle(slug, rows, active_email, trigger, ceiling, &mut guard.v2)?;
        Ok((r.swapped, r.actionable))
    }
}

#[cfg(test)]
#[path = "cycle_tests.rs"]
mod tests;
