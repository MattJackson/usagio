//! Usage polling: the per-provider refresh pass plus per-account fetch bookkeeping.

pub(crate) mod identity;
pub(crate) mod plan;
pub(crate) mod providers;
pub(crate) mod trackers;

use chrono::{DateTime, Utc};

use crate::poll::trackers::active_fetch_in_backoff;
use crate::store::CachedUsage;
use crate::watch::cadence::{tier_interval_for_pct, WATCH_INTERVAL_SECS, WATCH_TIGHT_BAND};
use crate::{autoswap, logging, usage_log};

/// Max age a *locked* account's cached usage may reach before we refresh it
/// anyway, even though `is_locked_until_reset` says to skip. Bounds staleness so
/// an account that reset or got a temporary limit boost EARLIER than its cached
/// reset can't stay frozen at a stale "locked" reading until the (wrong) reset.
pub(crate) const MAX_LOCKED_STALENESS_SECS: i64 = autoswap::policy::MAX_LOCKED_STALENESS_S;

/// Whether a `skip` replay row (a cycle that didn't fetch the account) is due:
/// at most one per 60 s for the active account and one per hour for an
/// inactive one, whose cached reading can't change between its own fetches.
/// 429/err rows are always written.
pub(crate) fn skip_row_due(slug: &str, key: &str, active: bool, now_ts: i64) -> bool {
    type Last = std::collections::HashMap<String, i64>;
    static LAST: std::sync::Mutex<Option<Last>> = std::sync::Mutex::new(None);
    let every = if active { 60 } else { 3600 };
    let mut g = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(Default::default);
    let k = format!("{slug}/{key}/{active}");
    if map.get(&k).is_some_and(|t| now_ts - t < every) {
        return false;
    }
    map.insert(k, now_ts);
    true
}

/// A decisions-log line for a manual switch (§6: every switch, including
/// manual ones).
pub(crate) fn log_manual_switch(slug: &str, from: Option<&str>, to: &str) {
    if from.is_some_and(|f| f.eq_ignore_ascii_case(to)) {
        return;
    }
    let v = serde_json::json!({
        "ts": Utc::now().timestamp(),
        "provider": slug,
        "engine": "manual",
        "action": "switching",
        "reason": "manual",
        "from": from,
        "target": to,
    });
    if let Err(e) = usage_log::append_decision(&v) {
        logging::log(&format!("decisions log append failed: {e:#}"));
    }
}

/// One usage-log row for `key` (§6 replay fields).
pub(crate) fn replay_row(
    slug: &str,
    key: &str,
    cu: &CachedUsage,
    active: bool,
    outcome: &str,
) -> usage_log::Snapshot {
    let parse = |s: &Option<String>| {
        s.as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
    };
    let (scoped, grants) = usage_log::reported_log(&cu.reported);
    usage_log::Snapshot {
        ts: Utc::now(),
        provider: slug.to_string(),
        account: key.to_string(),
        session_pct: cu.session_pct.map(|p| p as f32),
        weekly_pct: cu.weekly_pct.map(|p| p as f32),
        active_model: None,
        active: Some(active),
        session_reset: parse(&cu.session_reset),
        weekly_reset: parse(&cu.weekly_reset),
        fetched_at: Some(cu.fetched_at),
        outcome: Some(outcome.to_string()),
        scoped,
        grants: Some(grants),
    }
}

/// The active account's fetch floor under v2 (§5): the tier ramp with a 60 s
/// TIGHT floor (no burn-rate projection — the blind projection covers that),
/// the provider's own backoff after a failed attempt, and never while the
/// active account is lb-blocked (R3-B2) — it is read again only once that
/// window is reset-pending, at the 12 h cap, or on a forced refresh. Returns
/// why it skips, or `None` to fetch.
pub(crate) fn v2_active_fetch_skip(
    slug: &str,
    key: &str,
    cu: &CachedUsage,
    trigger: f64,
    now_ts: i64,
) -> Option<&'static str> {
    let now = Utc::now();
    let age = now_ts - cu.fetched_at;
    if active_cache_lb_blocked(cu, now, autoswap::policy::blocked_pct_for(slug))
        && age < MAX_LOCKED_STALENESS_SECS
    {
        return Some("lb_blocked");
    }
    if cache_crossed_reset(cu, now) {
        return None;
    }
    let max_pct = match (cu.session_pct, cu.weekly_pct) {
        (Some(s), Some(w)) => Some(s.max(w)),
        (s, w) => s.or(w),
    };
    let floor = v2_active_floor_secs(max_pct, trigger, WATCH_INTERVAL_SECS) as i64;
    // The engine's runway check (half the runway to the limit) may ask for
    // a reading before the tier floor, never faster than the fast floor.
    let runway_due =
        active_check_due(slug, now_ts) && age >= autoswap::policy::ACTIVE_DRAIN_FLOOR_S as i64;
    if age >= 0 && age < floor && !runway_due {
        return Some("fresh");
    }
    if active_fetch_in_backoff(slug, key, now_ts) {
        return Some("backoff");
    }
    None
}

/// Per provider: when the engine wants the active account read again by its
/// runway (`Decision::active_check_at`, unix secs).
static ACTIVE_CHECK_AT: std::sync::Mutex<Option<std::collections::HashMap<String, i64>>> =
    std::sync::Mutex::new(None);

/// Record (or clear) `slug`'s runway check time.
pub(crate) fn set_active_check_at(slug: &str, at: Option<i64>) {
    let mut g = ACTIVE_CHECK_AT.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(Default::default);
    match at {
        Some(t) => map.insert(slug.to_string(), t),
        None => map.remove(slug),
    };
}

/// Whether `slug`'s runway check time has come.
fn active_check_due(slug: &str, now_ts: i64) -> bool {
    let g = ACTIVE_CHECK_AT.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref()
        .and_then(|m| m.get(slug))
        .is_some_and(|t| now_ts >= *t)
}

/// The cached reading has a window at the limit that hasn't reset yet (a
/// lower bound, valid at any age): an lb-blocked account.
fn active_cache_lb_blocked(cu: &CachedUsage, now: DateTime<Utc>, blocked: f64) -> bool {
    let parse = |s: &Option<String>| {
        s.as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Utc))
    };
    [
        (cu.session_pct, parse(&cu.session_reset)),
        (cu.weekly_pct, parse(&cu.weekly_reset)),
    ]
    .into_iter()
    .any(|(p, r)| p.is_some_and(|p| p >= blocked) && r.is_none_or(|r| r > now))
}

/// v2's active fetch floor: 30 s at or over the trigger (Draining: the move
/// waits on this reading), 60 s in the band just below it.
pub(crate) fn v2_active_floor_secs(max_pct: Option<f64>, trigger: f64, base: u64) -> u64 {
    let Some(pct) = max_pct else { return base };
    if pct >= trigger {
        autoswap::policy::ACTIVE_DRAIN_FLOOR_S
    } else if pct >= trigger - WATCH_TIGHT_BAND {
        autoswap::policy::ACTIVE_TIGHT_FLOOR_S
    } else {
        tier_interval_for_pct(pct, trigger, base)
    }
}

/// A reset boundary invalidates even a recently fetched sample. Let that
/// account bypass its fetch floor so the boundary wake can confirm recovery.
pub(crate) fn cache_crossed_reset(cu: &CachedUsage, now: DateTime<Utc>) -> bool {
    [cu.session_reset.as_deref(), cu.weekly_reset.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|s| DateTime::parse_from_rfc3339(s).ok())
        .any(|reset| cu.fetched_at < reset.timestamp() && reset <= now)
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
