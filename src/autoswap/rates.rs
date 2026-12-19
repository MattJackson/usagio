//! Per-account burn rates (§3.2): one model for decisions, cadence and the
//! menu's "empty in" rows.
//!
//! Rate = Δpct/Δt over the account's own active readings in the last 30 min.
//! Zero deltas are included (flat data gives 0). Intervals with a drop in pct
//! (a reset) or longer than 15 min (sleep, downtime) are skipped. The peak is
//! the highest rate over 5-minute spans in the last 60 min.

use super::policy::{
    DEFAULT_RATE_SESSION, DEFAULT_RATE_WEEKLY, PEAK_SPAN_MIN, PEAK_WINDOW_MIN, RATE_GAP_MAX_MIN,
    RATE_WINDOW_MIN, STEP_LOOKBACK_MIN,
};
use super::WindowId;
use chrono::{DateTime, Utc};

/// Whole-percent step facts for one window (empty for exact providers).
///
/// A whole-percent series only moves in steps, so a short-window rate is
/// mostly rounding noise (one step in 5 min reads as 0.2 pct/min even when
/// the true pace is a point an hour). Rates measured between *step edges*
/// (the first reading of each new value) cancel the rounding: both ends are
/// crossing times, known to within one poll.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct StepInfo {
    /// Rate between the latest edge and the latest edge at least
    /// `RATE_WINDOW_MIN` before it (else the earliest), within
    /// `STEP_LOOKBACK_MIN`.
    pub(crate) rate: Option<f64>,
    /// Highest edge-to-edge rate over spans of at least `PEAK_SPAN_MIN`
    /// within the last `PEAK_WINDOW_MIN`.
    pub(crate) peak: Option<f64>,
    /// The latest reading's value and when the series was last seen below
    /// it: the true value crossed `pct` after `below_at`.
    pub(crate) plateau: Option<Plateau>,
}

/// The current value of a whole-percent window and the last time a lower
/// value was read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Plateau {
    pub(crate) pct: f64,
    pub(crate) below_at: i64,
}

/// An account's measured rates, pct/min. `None` = not enough samples.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct AccountRate {
    pub(crate) session: Option<f64>,
    pub(crate) weekly: Option<f64>,
    pub(crate) peak_session: Option<f64>,
    pub(crate) peak_weekly: Option<f64>,
    /// Whole-percent step facts (`rates_from_points(.., whole = true)`).
    pub(crate) step_session: StepInfo,
    pub(crate) step_weekly: StepInfo,
}

/// The default (and floor) rate of a window.
fn default_rate(w: WindowId) -> f64 {
    match w {
        WindowId::Session => DEFAULT_RATE_SESSION,
        WindowId::Weekly => DEFAULT_RATE_WEEKLY,
    }
}

impl AccountRate {
    /// The measured rate, if any (the display uses this: "at current pace").
    pub(crate) fn own(&self, w: WindowId) -> Option<f64> {
        match w {
            WindowId::Session => self.session,
            WindowId::Weekly => self.weekly,
        }
    }

    /// The measured rate, or the default when there is no data yet.
    pub(crate) fn effective(&self, w: WindowId) -> f64 {
        self.own(w).unwrap_or_else(|| default_rate(w)).max(0.0)
    }

    /// `max(rate, DEFAULT)`: candidate runway, drain gain and I2 use this.
    pub(crate) fn floored(&self, w: WindowId) -> f64 {
        self.effective(w).max(default_rate(w))
    }

    /// The 5-minute peak in the last hour (0 when unknown).
    pub(crate) fn peak(&self, w: WindowId) -> f64 {
        match w {
            WindowId::Session => self.peak_session,
            WindowId::Weekly => self.peak_weekly,
        }
        .unwrap_or(0.0)
        .max(0.0)
    }

    /// The window's whole-percent step facts.
    pub(crate) fn step(&self, w: WindowId) -> StepInfo {
        match w {
            WindowId::Session => self.step_session,
            WindowId::Weekly => self.step_weekly,
        }
    }

    /// The rate the leave rule projects with: the step rate and step peak
    /// when whole-percent step edges measured one, else `max(effective,
    /// peak)`. Not floored: an idle account is not pushed off early.
    pub(crate) fn lead(&self, w: WindowId) -> f64 {
        let s = self.step(w);
        match s.rate {
            Some(r) => r.max(s.peak.unwrap_or(0.0)).max(0.0),
            None => self.effective(w).max(self.peak(w)),
        }
    }
}

/// One reading: unix seconds and the two window percentages.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Point {
    pub(crate) t: i64,
    pub(crate) session: Option<f64>,
    pub(crate) weekly: Option<f64>,
}

fn pick(p: &Point, w: WindowId) -> Option<f64> {
    match w {
        WindowId::Session => p.session,
        WindowId::Weekly => p.weekly,
    }
}

/// Rate over `[now − 30 min, now]`: Σ valid Δpct / Σ valid Δt, once the valid
/// spans add up to `min_dt` minutes. Whole-percent readings a few seconds
/// apart are rounding noise (97 → 98 in 30 s reads as 2 pct/min at a true
/// 0.75), so those need `PEAK_SPAN_MIN` of readings; until then the default
/// applies and the step edges measure the pace.
fn window_rate(points: &[Point], w: WindowId, now_ts: i64, min_dt: f64) -> Option<f64> {
    let from = now_ts - RATE_WINDOW_MIN * 60;
    let pts: Vec<(i64, f64)> = points
        .iter()
        .filter(|p| p.t >= from && p.t <= now_ts)
        .filter_map(|p| pick(p, w).map(|v| (p.t, v)))
        .collect();
    let (mut dp, mut dt) = (0.0, 0.0);
    for pair in pts.windows(2) {
        let ((t0, v0), (t1, v1)) = (pair[0], pair[1]);
        let gap = t1 - t0;
        if gap <= 0 || gap > RATE_GAP_MAX_MIN * 60 || v1 < v0 {
            continue;
        }
        dp += v1 - v0;
        dt += gap as f64 / 60.0;
    }
    (dt > 0.0 && dt >= min_dt).then(|| (dp / dt).max(0.0))
}

/// Highest rate over spans of at least 5 minutes within the last 60 min,
/// skipping spans that contain a drop or a gap.
fn window_peak(points: &[Point], w: WindowId, now_ts: i64) -> Option<f64> {
    let from = now_ts - PEAK_WINDOW_MIN * 60;
    let pts: Vec<(i64, f64)> = points
        .iter()
        .filter(|p| p.t >= from && p.t <= now_ts)
        .filter_map(|p| pick(p, w).map(|v| (p.t, v)))
        .collect();
    let mut best: Option<f64> = None;
    for i in 1..pts.len() {
        // Walk back to the latest sample at least PEAK_SPAN_MIN earlier.
        let mut j = i;
        let mut ok = true;
        while j > 0 {
            let (ta, va) = pts[j - 1];
            let (tb, vb) = pts[j];
            if tb - ta > RATE_GAP_MAX_MIN * 60 || vb < va {
                ok = false;
                break;
            }
            j -= 1;
            if pts[i].0 - pts[j].0 >= PEAK_SPAN_MIN * 60 {
                break;
            }
        }
        if !ok || j == i {
            continue;
        }
        let span = (pts[i].0 - pts[j].0) as f64 / 60.0;
        if span < PEAK_SPAN_MIN as f64 {
            continue;
        }
        let r = (pts[i].1 - pts[j].1) / span;
        best = Some(best.map_or(r, |b: f64| b.max(r)));
    }
    best
}

/// Two whole-percent readings show the same value.
fn same(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

/// Step edges `(t, value)` of a whole-percent series: each reading that first
/// showed a higher value than the reading just before it. A drop (a reset) or
/// a gap longer than `RATE_GAP_MAX_MIN` (sleep, downtime, another account
/// active) breaks the chain: the crossing time across it is unknown.
fn step_edges(pts: &[(i64, f64)]) -> Vec<(i64, f64)> {
    let mut edges = Vec::new();
    for pair in pts.windows(2) {
        let ((t0, v0), (t1, v1)) = (pair[0], pair[1]);
        if t1 - t0 > RATE_GAP_MAX_MIN * 60 || (v1 < v0 && !same(v0, v1)) {
            edges.clear();
            continue;
        }
        if v1 > v0 && !same(v0, v1) {
            edges.push((t1, v1));
        }
    }
    edges
}

/// Whole-percent step facts for window `w` (see [`StepInfo`]).
fn step_info(points: &[Point], w: WindowId, now_ts: i64) -> StepInfo {
    let all: Vec<(i64, f64)> = points
        .iter()
        .filter(|p| p.t <= now_ts)
        .filter_map(|p| pick(p, w).map(|v| (p.t, v)))
        .collect();
    let plateau = all.last().and_then(|&(_, v)| {
        let &(below_at, before) = all.iter().rev().find(|(_, x)| !same(*x, v))?;
        (before < v).then_some(Plateau { pct: v, below_at })
    });
    let recent: Vec<(i64, f64)> = all
        .iter()
        .copied()
        .filter(|(t, _)| *t >= now_ts - STEP_LOOKBACK_MIN * 60)
        .collect();
    let edges = step_edges(&recent);
    let rate = edges.last().and_then(|&(tl, vl)| {
        let (tf, vf) = edges
            .iter()
            .rev()
            .find(|(t, _)| *t <= tl - RATE_WINDOW_MIN * 60)
            .or(edges.first())
            .copied()?;
        (tl > tf).then(|| ((vl - vf) / ((tl - tf) as f64 / 60.0)).max(0.0))
    });
    let mut peak: Option<f64> = None;
    let from = now_ts - PEAK_WINDOW_MIN * 60;
    for (j, &(tj, vj)) in edges.iter().enumerate() {
        if tj < from {
            continue;
        }
        // The latest earlier edge at least PEAK_SPAN_MIN before this one.
        if let Some(&(ti, vi)) = edges[..j]
            .iter()
            .rev()
            .find(|(t, _)| *t >= from && tj - *t >= PEAK_SPAN_MIN * 60)
        {
            let r = (vj - vi) / ((tj - ti) as f64 / 60.0);
            peak = Some(peak.map_or(r, |p: f64| p.max(r)));
        }
    }
    StepInfo {
        rate,
        peak,
        plateau,
    }
}

/// Rates from readings (any order, duplicates allowed). `whole`: the
/// provider reports whole percents, so step facts are measured too.
pub(crate) fn rates_from_points(points: &[Point], now: DateTime<Utc>, whole: bool) -> AccountRate {
    let now_ts = now.timestamp();
    let mut pts: Vec<Point> = points.to_vec();
    pts.sort_by_key(|p| p.t);
    pts.dedup_by_key(|p| p.t);
    let min_dt = if whole { PEAK_SPAN_MIN as f64 } else { 0.0 };
    let step = |w| {
        if whole {
            step_info(&pts, w, now_ts)
        } else {
            StepInfo::default()
        }
    };
    AccountRate {
        session: window_rate(&pts, WindowId::Session, now_ts, min_dt),
        weekly: window_rate(&pts, WindowId::Weekly, now_ts, min_dt),
        peak_session: window_peak(&pts, WindowId::Session, now_ts),
        peak_weekly: window_peak(&pts, WindowId::Weekly, now_ts),
        step_session: step(WindowId::Session),
        step_weekly: step(WindowId::Weekly),
    }
}

/// Rates for `key` from usage-log rows: only successful readings (rows with
/// no outcome are pre-0.12.2 readings), only while the account was active (or
/// not marked), timed by `fetched_at` when the row has it.
fn rates_from_samples(
    samples: &[crate::usage_log::Snapshot],
    key: &str,
    now: DateTime<Utc>,
    whole: bool,
) -> AccountRate {
    let points: Vec<Point> = samples
        .iter()
        .filter(|s| s.account.eq_ignore_ascii_case(key))
        .filter(|s| s.is_reading() && s.active != Some(false))
        .map(|s| Point {
            t: s.fetched_at.unwrap_or_else(|| s.ts.timestamp()),
            session: s.session_pct.map(f64::from),
            weekly: s.weekly_pct.map(f64::from),
        })
        .collect();
    rates_from_points(&points, now, whole)
}

/// Rates for one account from the on-disk usage log (last day of rows).
pub(crate) fn rates_for(provider: &str, key: &str, now: DateTime<Utc>) -> AccountRate {
    let rows = crate::usage_log::last_n_days(&crate::usage_log::AccountKey::new(provider, key), 1);
    let whole = super::availability::UsageModel::of(provider).whole_percent;
    rates_from_samples(&rows, key, now, whole)
}
