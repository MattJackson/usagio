//! Display/decision rows built from stored accounts and their cached usage.

use chrono::{DateTime, Utc};

use crate::display::humanize_until;
use crate::poll::trackers::{fetch_tracker_key, last_refresh_error};
use crate::providers::trait_def::UsageSnapshot;
use crate::store::{CachedUsage, ProviderAccount, State};
use crate::{countdown, providers};

/// The swap-decision rows for one provider's captured accounts.
pub(crate) fn provider_rows(state: &State, slug: &str) -> Vec<Row> {
    state
        .provider_accounts(slug)
        .map(|pa| {
            pa.accounts
                .iter()
                .map(|a| row_from_provider_account(slug, a))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Usage rows + auto-pick
// ---------------------------------------------------------------------------

pub(crate) struct Row {
    /// Slug of the provider that owns this row's account (matches a registered
    /// `Provider::provider_id`). Threaded through swap decisions so we can
    /// consult `providers::get(...).capabilities()` without re-reading state.
    /// A Row whose slug isn't registered is simply skipped as an auto-swap
    /// candidate.
    pub(crate) provider_id: String,
    /// True when the OAuth token endpoint has permanently rejected this
    /// account's refresh token. Filtered out of the auto-swap picker and
    /// surfaced by the menu as a re-login row.
    pub(crate) needs_relogin: bool,
    /// The account's subscription has lapsed (see
    /// `ProviderAccount::no_subscription`). Rendered as the plan instead of
    /// usage, never a swap target, and a reason to swap AWAY when active.
    pub(crate) no_subscription: bool,
    /// Short plan label ("Max 20x", "Pro", "Free", …) when known.
    pub(crate) plan: Option<String>,
    pub(crate) email: String,
    pub(crate) session: Cell,
    pub(crate) weekly: Cell,
    pub(crate) error: Option<String>,
    /// Unix epoch seconds when the cached usage was fetched (None = no data yet).
    pub(crate) fetched_at: Option<i64>,
    /// Credits / breakdown / scoped limits the provider reported (never estimates).
    pub(crate) reported: providers::trait_def::ReportedUsage,
}

pub(crate) struct Cell {
    pub(crate) pct: Option<f64>,
    pub(crate) resets_at: Option<DateTime<Utc>>,
}

impl Cell {
    pub(crate) fn resets_in(&self) -> String {
        match self.resets_at {
            Some(dt) => humanize_until(dt),
            None => String::new(),
        }
    }
}

/// Build a display row from `slug`'s captured account (never fetches).
pub(crate) fn row_from_provider_account(slug: &str, a: &ProviderAccount) -> Row {
    let c = a.cached_usage.as_ref();
    let plan = match providers::get(slug) {
        Some(p) => p.plan_label(a),
        None => match (&a.plan, a.no_subscription) {
            (Some(p), _) => Some(p.clone()),
            (None, true) => Some("Free".to_string()),
            (None, false) => None,
        },
    };
    Row {
        provider_id: slug.to_string(),
        needs_relogin: a.needs_relogin,
        no_subscription: a.no_subscription,
        plan,
        email: a.key.clone(),
        session: cell_from_parts(
            c.and_then(|c| c.session_pct),
            c.and_then(|c| c.session_reset.as_deref()),
        ),
        weekly: cell_from_parts(
            c.and_then(|c| c.weekly_pct),
            c.and_then(|c| c.weekly_reset.as_deref()),
        ),
        error: last_refresh_error(&fetch_tracker_key(slug, &a.key)),
        fetched_at: c.map(|c| c.fetched_at),
        reported: c.map(|c| c.reported.clone()).unwrap_or_default(),
    }
}

impl Row {
    /// True once we have a cached usage sample to reason about. A refresh
    /// error does not discard it: the engine keeps judging the cached sample
    /// by its age, and the menu shows the error beside it.
    pub(crate) fn has_data(&self) -> bool {
        self.fetched_at.is_some()
    }

    /// Money the account can still spend on usage credits — see
    /// `Credits::spendable`. `None` means it can't run on credits.
    pub(crate) fn spendable_credits(&self) -> Option<providers::trait_def::Money> {
        self.reported.credits.as_ref()?.spendable()
    }

    /// Remaining percent on the tightest of session/weekly.
    pub(crate) fn headroom(&self) -> f64 {
        100.0 - self.max_pct()
    }

    /// Utilization of the tightest of session/weekly.
    pub(crate) fn max_pct(&self) -> f64 {
        self.session
            .pct
            .unwrap_or(0.0)
            .max(self.weekly.pct.unwrap_or(0.0))
    }
}

fn cell_from_parts(pct: Option<f64>, reset: Option<&str>) -> Cell {
    Cell {
        pct,
        resets_at: reset
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc)),
    }
}

/// Map a provider [`UsageSnapshot`] into the stored [`CachedUsage`] shape the
/// menu/list render from. Providers normalize durations to `session`/`weekly`;
/// `primary`/`secondary` remain aliases for providers using the older contract.
pub(crate) fn cached_from_usage_snapshot(snap: &UsageSnapshot) -> CachedUsage {
    let mut cu = CachedUsage {
        session_pct: None,
        weekly_pct: None,
        session_reset: None,
        weekly_reset: None,
        fetched_at: snap.fetched_at.timestamp(),
        reported: snap.reported.clone(),
    };
    for w in &snap.windows {
        let reset = w.resets_at.map(|dt| dt.to_rfc3339());
        match w.id.as_str() {
            "primary" | "session" => {
                cu.session_pct = w.utilization;
                cu.session_reset = reset;
            }
            "secondary" | "weekly" => {
                cu.weekly_pct = w.utilization;
                cu.weekly_reset = reset;
            }
            _ => {}
        }
    }
    cu
}

/// A fresh reading `cu` for `slug`, with any window that fell below `prev`
/// for the same reset time put back to `prev`'s value, when the provider's
/// usage can only rise until a reset (`Provider::usage_only_rises`). A lower
/// value for the same reset is a lagging replica's answer, not usage coming
/// back; a real reset changes the reset time, so it always comes through.
pub(crate) fn keep_higher_same_window(
    slug: &str,
    prev: Option<&CachedUsage>,
    mut cu: CachedUsage,
) -> CachedUsage {
    let Some(prev) = prev else {
        return cu;
    };
    if !crate::providers::get(slug).is_some_and(|p| p.usage_only_rises()) {
        return cu;
    }
    let same_reset = |a: &Option<String>, b: &Option<String>| {
        let parse = |s: &Option<String>| {
            s.as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        };
        matches!((parse(a), parse(b)), (Some(x), Some(y)) if x == y)
    };
    let hold = |new: &mut Option<f64>, old: Option<f64>| {
        if let (Some(n), Some(o)) = (*new, old) {
            if o > n {
                *new = Some(o);
            }
        }
    };
    if same_reset(&cu.weekly_reset, &prev.weekly_reset) {
        hold(&mut cu.weekly_pct, prev.weekly_pct);
    }
    if same_reset(&cu.session_reset, &prev.session_reset) {
        hold(&mut cu.session_pct, prev.session_pct);
    }
    cu
}

// ---------------------------------------------------------------------------
// watch — auto-swap daemon
// ---------------------------------------------------------------------------

/// Fold a `Row`'s cached usage into `countdown::AccountUsage` so
/// `countdown` can reason about its reset instants.
pub(crate) fn row_to_account_usage(r: &Row) -> countdown::AccountUsage {
    countdown::AccountUsage {
        session_pct: r.session.pct,
        session_reset: r.session.resets_at,
        weekly_pct: r.weekly.pct,
        weekly_reset: r.weekly.resets_at,
        fetched_at: r.fetched_at.and_then(|t| DateTime::from_timestamp(t, 0)),
        model: crate::autoswap::availability::UsageModel::of(&r.provider_id),
        rate: Default::default(),
    }
}

/// Parse a cached-usage snapshot into the `countdown::AccountUsage` the lock
/// predicates operate on (RFC3339 reset strings → `DateTime<Utc>`, epoch
/// seconds → `DateTime`). Used by the usage poll to decide, per
/// account, whether the account is locked-until-reset and can skip its network
/// refresh this cycle.
pub(crate) fn cached_to_account_usage(cu: &CachedUsage, slug: &str) -> countdown::AccountUsage {
    let parse = |s: &Option<String>| {
        s.as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
    };
    countdown::AccountUsage {
        session_pct: cu.session_pct,
        session_reset: parse(&cu.session_reset),
        weekly_pct: cu.weekly_pct,
        weekly_reset: parse(&cu.weekly_reset),
        fetched_at: DateTime::from_timestamp(cu.fetched_at, 0),
        model: crate::autoswap::availability::UsageModel::of(slug),
        rate: Default::default(),
    }
}

#[cfg(test)]
#[path = "rows_tests.rs"]
mod tests;
