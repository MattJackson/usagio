//! Per-window and per-account assessment (§3.3): lower bounds, estimates,
//! the blind projection, runway, evidence, verification and tiers.

use std::cmp::Ordering;

use chrono::{DateTime, Duration, Utc};

use super::memory::{Latch, SwapMemory, FUTURE_SLACK_SECS};
use super::policy::*;
use super::runway::{est_window, time_to};
use super::{AccountIn, Evidence, Policy, Tier, WindowId, WindowIn};
use crate::providers::trait_def::Money;

/// What the engine needs besides the account itself.
pub(crate) struct Ctx<'a> {
    pub(crate) now: DateTime<Utc>,
    pub(crate) policy: &'a Policy,
    pub(crate) memory: &'a SwapMemory,
    /// Detected sleep intervals `(from, to)` in unix secs (excluded from the
    /// blind age).
    pub(crate) sleep: &'a [(i64, i64)],
}

impl Ctx<'_> {
    fn now_ts(&self) -> i64 {
        self.now.timestamp()
    }

    fn limit(&self, w: WindowId) -> f64 {
        match w {
            WindowId::Session => self.policy.limit_session(),
            WindowId::Weekly => self.policy.limit_weekly(),
        }
    }
}

/// One window's assessment.
#[derive(Debug, Clone)]
pub(crate) struct WinAssess {
    pub(crate) id: WindowId,
    /// The lower bound: the latest successful reading's pct.
    pub(crate) lb: f64,
    pub(crate) resets_at: Option<DateTime<Utc>>,
    /// The reading predates the window's reset (`resets_at ≤ now`): its pct
    /// is an upper bound only.
    pub(crate) pending: bool,
    /// `lb ≥ Policy::blocked` and not pending.
    pub(crate) blocked: bool,
    /// Active: the true-now estimate (the value at the reading plus the lead
    /// rate since, no SAFETY). Others: the reading (B10 drift for left ones).
    pub(crate) est: f64,
    /// Blind projection (active, blind in band only).
    pub(crate) proj: Option<f64>,
    /// Where the engine leaves: `min(cap, ceiling, L)`.
    pub(crate) limit: f64,
    /// The provider's used-up percent `L`.
    blocked_pct: f64,
    /// Whether the window can block before it resets.
    pub(crate) binds: bool,
    /// Floored rate (`max(rate, DEFAULT)`).
    pub(crate) floored: f64,
    /// Active only: the rate the leave rule projects with
    /// (`AccountRate::lead`, or the blind rate when blind).
    pub(crate) lead: f64,
    /// Active only: the runway rule says leave now (the value expected at
    /// the next check plus the swap reaches `limit`, or `lb ≥ limit`).
    pub(crate) leave: bool,
    /// Active only: the same rule against `L`, on the estimate from the
    /// reading (never the blind projection): the account is about to run
    /// out, so a Drain move may take a near-limit target.
    leave_hard: bool,
    /// Active only: within one more check of `leave` (poll fast, pre-verify).
    pub(crate) approaching: bool,
    /// Active only: the estimated true value when the reading was taken.
    at_read: f64,
}

impl WinAssess {
    /// The value runway is measured from: the projection when there is one,
    /// else the estimate.
    fn current(&self) -> f64 {
        self.proj.map_or(self.est, |p| p.max(self.est))
    }
}

/// One account's assessment.
#[derive(Debug, Clone)]
pub(crate) struct Assessed {
    pub(crate) key: String,
    pub(crate) is_active: bool,
    pub(crate) has_reading: bool,
    pub(crate) windows: Vec<WinAssess>,
    pub(crate) lapsed: bool,
    /// lb-blocked in a non-pending window, or lapsed.
    pub(crate) blocked: bool,
    /// Max reset of the blocked windows; `None` when unknown (or lapsed).
    pub(crate) blocked_until: Option<DateTime<Utc>>,
    /// Minutes until the binding windows reach their limit (floored rate).
    pub(crate) soft_runway: f64,
    /// Minutes until the binding windows reach `L` (floored).
    pub(crate) hard_runway: f64,
    /// Active only: minutes until it should be checked again (half its
    /// runway to the limit, at least the fast floor); infinite with no rate.
    pub(crate) check_in_min: f64,
    pub(crate) evidence: Evidence,
    /// Never left, or read at least `POST_LEAVE_SETTLE_S` after we left it.
    pub(crate) post_leave_ok: bool,
    /// Some window is reset-pending.
    pub(crate) any_pending: bool,
    /// I5.
    pub(crate) verified: bool,
    /// §3.4 `servable`.
    pub(crate) servable: bool,
    pub(crate) tier: Tier,
    /// Ready apart from freshness (the arms pick from these; the evidence
    /// post-pass decides whether a read is needed first).
    pub(crate) ready_basis: bool,
    pub(crate) trigger_latched: bool,
    pub(crate) drained_latched: bool,
    /// Active only: last reading in band and older than `BLIND_AFTER_S`.
    pub(crate) blind_in_band: bool,
    pub(crate) credits: Option<Money>,
    pub(crate) attempted: bool,
    pub(crate) unverified: bool,
    pub(crate) in_backoff: bool,
    pub(crate) weekly_reset: Option<DateTime<Utc>>,
    pub(crate) fetched_at: Option<i64>,
}

impl Assessed {
    /// The highest lower bound over binding, non-pending windows, relative
    /// to nothing (raw pct). Used for logs.
    pub(crate) fn max_lb(&self) -> f64 {
        self.windows
            .iter()
            .filter(|w| !w.pending)
            .map(|w| w.lb)
            .fold(0.0, f64::max)
    }

    pub(crate) fn max_est(&self) -> f64 {
        self.windows
            .iter()
            .filter(|w| !w.pending)
            .map(|w| w.est)
            .fold(0.0, f64::max)
    }

    pub(crate) fn max_proj(&self) -> Option<f64> {
        self.windows
            .iter()
            .filter_map(|w| w.proj)
            .fold(None, |a, p| Some(a.map_or(p, |m: f64| m.max(p))))
    }

    /// Some binding window is about to run out on its reading (the hard
    /// leave): a Drain move may go.
    pub(crate) fn leave_hard_on_reading(&self) -> bool {
        self.windows.iter().any(|w| w.binds && w.leave_hard)
    }

    /// Some binding window is within one more check of leaving.
    pub(crate) fn approaching(&self) -> bool {
        self.windows.iter().any(|w| w.binds && w.approaching)
    }

    /// The window that drove the account to its limit (for latches): the
    /// blocked window, else the binding window closest to (or most over) its
    /// limit; with no binding window, the non-pending one.
    pub(crate) fn binding_window(&self) -> Option<&WinAssess> {
        if let Some(w) = self.windows.iter().find(|w| w.blocked) {
            return Some(w);
        }
        let closest = |binding_only: bool| {
            self.windows
                .iter()
                .filter(|w| !w.pending && (w.binds || !binding_only))
                .max_by(|a, b| (a.current() - a.limit).total_cmp(&(b.current() - b.limit)))
        };
        closest(true).or_else(|| closest(false))
    }

    /// A latch for leaving this account now.
    pub(crate) fn latch(&self, now: DateTime<Utc>) -> Option<Latch> {
        let w = self.binding_window()?;
        Some(Latch {
            window: w.id,
            resets_at: w.resets_at.map(|r| r.timestamp()),
            pct: w.lb,
            at: now.timestamp(),
        })
    }
}

/// Seconds of `[from, to]` covered by the detected sleep intervals.
fn sleep_overlap(sleep: &[(i64, i64)], from: i64, to: i64) -> i64 {
    sleep
        .iter()
        .map(|&(a, b)| (b.min(to) - a.max(from)).max(0))
        .sum()
}

fn minutes(d: Duration) -> f64 {
    d.num_milliseconds() as f64 / 60_000.0
}

/// A latch holds while the account is still in the epoch it was set in.
fn latch_holds(latch: &Latch, a: &AccountIn, now: DateTime<Utc>) -> bool {
    let w = match latch.window {
        WindowId::Session => a.session.as_ref(),
        WindowId::Weekly => a.weekly.as_ref(),
    };
    let Some(w) = w else { return false };
    if w.resets_at.is_some_and(|r| r <= now) {
        return false; // its reset passed: a new epoch
    }
    let same_epoch = match (w.resets_at.map(|r| r.timestamp()), latch.resets_at) {
        (None, None) => true,
        // Tolerant: a provider that reports a relative reset (Codex) yields
        // a `resets_at` that jitters by seconds between reads.
        (Some(now_reset), Some(latched)) => (now_reset - latched).abs() <= EPOCH_MATCH_TOLERANCE_S,
        _ => false,
    };
    if !same_epoch {
        return false; // a different epoch
    }
    w.pct + 1e-9 >= latch.pct // a lower reading starts a new epoch
}

/// Assess `a` (the active account when `is_active`).
pub(crate) fn assess(a: &AccountIn, is_active: bool, ctx: &Ctx) -> Assessed {
    let now = ctx.now;
    let now_ts = ctx.now_ts();
    let left_at = if is_active {
        None
    } else {
        ctx.memory.left_at(&a.key)
    };
    // A reading stamped in the future (taken under a clock that was ahead)
    // has an unknown age: treat it as just past `EST_MAX_AGE_S` (Stale,
    // unverified, blind-projected in band) rather than as brand new.
    let fetched_at = a.fetched_at.map(|f| {
        if f > now_ts + FUTURE_SLACK_SECS {
            now_ts - EST_MAX_AGE_S - 1
        } else {
            f
        }
    });
    let has_reading = fetched_at.is_some() && (a.session.is_some() || a.weekly.is_some());
    let age_s = fetched_at.map(|f| (now_ts - f).max(0));
    let age_min = age_s.unwrap_or(0) as f64 / 60.0;
    let post_leave_ok = match (left_at, fetched_at) {
        (None, _) => true,
        (Some(l), Some(f)) => f >= l + POST_LEAVE_SETTLE_S,
        (Some(_), None) => false,
    };

    // Blind in band (active only): the last reading is in the band and old.
    let blind_age_min = fetched_at.map(|f| {
        let raw = now_ts - f;
        (raw - sleep_overlap(ctx.sleep, f, now_ts)).max(0) as f64 / 60.0
    });

    // The leave rule's horizon (minutes): the next active check plus the
    // swap itself, and one more check for "approaching".
    let horizon = (ACTIVE_DRAIN_FLOOR_S + SWAP_LATENCY_S) as f64 / 60.0;
    let horizon2 = (2 * ACTIVE_DRAIN_FLOOR_S + SWAP_LATENCY_S) as f64 / 60.0;
    let mut windows = Vec::new();
    for (id, w) in [
        (WindowId::Session, a.session.as_ref()),
        (WindowId::Weekly, a.weekly.as_ref()),
    ] {
        let Some(WindowIn { pct, resets_at }) = w.cloned() else {
            continue;
        };
        let pending = resets_at.is_some_and(|r| r <= now);
        let limit = ctx.limit(id);
        let own = a.rate.effective(id);
        let floored = a.rate.floored(id);
        let lead = if is_active { a.rate.lead(id) } else { 0.0 };
        // The true value at the reading: exact for exact-fraction providers;
        // for whole percents somewhere in `[p, p + 1)`, estimated from when
        // the reading first showed `p` (the last lower reading), else the
        // middle of the step.
        let at_read = if is_active && !pending && ctx.policy.model.whole_percent {
            let top = pct + 1.0 - STEP_TOP_GAP;
            match (a.rate.step(id).plateau, fetched_at) {
                (Some(p), Some(f)) if (p.pct - pct).abs() < 1e-6 && p.below_at <= f => {
                    (pct + lead * (f - p.below_at) as f64 / 60.0).clamp(pct, top)
                }
                _ => pct + 0.5,
            }
        } else {
            pct
        };
        let est = if pending {
            pct
        } else if is_active {
            // True-now estimate. Awake age: no usage accrues while the
            // machine sleeps.
            let awake = blind_age_min.unwrap_or(age_min);
            est_window(at_read, lead, awake.min(EST_MAX_AGE_S as f64 / 60.0), 1.0)
        } else if let (Some(l), Some(f)) = (left_at, fetched_at) {
            // Carry the drift forward to when we left it (B10).
            est_window(pct, own, ((l - f).max(0)) as f64 / 60.0, 1.0)
        } else {
            pct
        };
        windows.push(WinAssess {
            id,
            lb: pct,
            resets_at,
            pending,
            blocked: ctx.policy.model.is_used_up(pct) && !pending,
            est,
            proj: None,
            limit,
            blocked_pct: ctx.policy.model.used_up,
            binds: true,
            floored,
            lead,
            leave: false,
            leave_hard: false,
            approaching: false,
            at_read,
        });
    }

    let blind_in_band = is_active
        && has_reading
        && age_s.is_some_and(|s| s > BLIND_AFTER_S)
        && windows
            .iter()
            .any(|w| !w.pending && !w.blocked && w.lb >= w.limit - BLIND_BAND);
    if blind_in_band {
        let bm = blind_age_min.unwrap_or(0.0);
        // Per window (§3.3): only a window whose last reading was in the band.
        for w in windows
            .iter_mut()
            .filter(|w| !w.pending && w.lb >= w.limit - BLIND_BAND)
        {
            let blind_rate = match w.id {
                WindowId::Session => BLIND_RATE_SESSION,
                WindowId::Weekly => BLIND_RATE_WEEKLY,
            };
            let r = w.lead.max(blind_rate).max(w.floored);
            w.proj = Some(est_window(w.at_read, r, bm, SAFETY));
            // Blind, the forward projection uses the blind rate too.
            w.lead = r;
        }
    }

    // A window that resets before it could block doesn't bind (B4).
    for w in windows.iter_mut() {
        if w.pending {
            w.binds = false;
            continue;
        }
        if let Some(r) = w.resets_at {
            let t = time_to(w.current(), w.blocked_pct, w.floored);
            if t.is_finite() && minutes(r - now) < t {
                w.binds = false;
            }
        }
    }

    // The runway rule (active only): leave once the value expected at the
    // next check, plus the swap, reaches the limit; "approaching" one check
    // earlier. The hard leave (drain) is judged on a Real reading's
    // estimate, never on an old one or the blind projection (R3-M1).
    if is_active {
        let real = age_s.is_some_and(|s| s <= REAL_MAX_AGE_S);
        for w in windows.iter_mut().filter(|w| !w.pending && !w.blocked) {
            let lead = w.lead;
            let fwd = |h: f64| lead * SAFETY * h;
            w.leave = w.lb >= w.limit || w.current() + fwd(horizon) >= w.limit;
            w.leave_hard = real && w.est + fwd(horizon) >= w.blocked_pct;
            w.approaching = w.current() + fwd(horizon2) >= w.limit;
        }
    }

    let blocked_windows: Vec<&WinAssess> = windows.iter().filter(|w| w.blocked).collect();
    let blocked = a.lapsed || !blocked_windows.is_empty();
    let blocked_until = if a.lapsed
        || blocked_windows.is_empty()
        || blocked_windows.iter().any(|w| w.resets_at.is_none())
    {
        None
    } else {
        blocked_windows.iter().filter_map(|w| w.resets_at).max()
    };
    let soft_runway = windows
        .iter()
        .filter(|w| w.binds)
        .map(|w| time_to(w.current(), w.limit, w.floored))
        .fold(f64::INFINITY, f64::min);
    let hard_runway = windows
        .iter()
        .filter(|w| w.binds)
        .map(|w| time_to(w.current(), w.blocked_pct, w.floored))
        .fold(f64::INFINITY, f64::min);
    // When the active account should be checked again: half its runway to
    // the limit at the projected rate (with SAFETY), never sooner than the
    // fast active floor (minutes; infinite with no rate).
    let check_in_min = if is_active && !blocked {
        windows
            .iter()
            .filter(|w| w.binds && w.lead > RATE_EPSILON)
            .map(|w| {
                let rs = time_to(w.current(), w.limit, w.lead * SAFETY);
                (rs / 2.0).max(ACTIVE_DRAIN_FLOOR_S as f64 / 60.0)
            })
            .fold(f64::INFINITY, f64::min)
    } else {
        f64::INFINITY
    };
    let any_pending = windows.iter().any(|w| w.pending);
    let pending_would_block = windows
        .iter()
        .any(|w| w.pending && ctx.policy.model.is_used_up(w.lb));

    let evidence = match age_s {
        _ if !post_leave_ok => Evidence::Stale,
        Some(s) if s <= REAL_MAX_AGE_S => Evidence::Real,
        Some(s) if s <= EST_MAX_AGE_S => Evidence::Estimated,
        _ => Evidence::Stale,
    };
    let verified = has_reading
        && post_leave_ok
        && !any_pending
        && !a.unverified
        && age_s.is_some_and(|s| s <= TARGET_VERIFY_MAX_AGE_S);
    let servable = super::availability::worth_landing(blocked, hard_runway)
        && has_reading
        && post_leave_ok
        && !any_pending;

    let trigger_latched = !is_active
        && ctx
            .memory
            .trigger_latch(&a.key)
            .is_some_and(|l| latch_holds(l, a, now))
        && !(evidence == Evidence::Real
            && windows
                .iter()
                .filter(|w| !w.pending)
                .all(|w| w.lb <= w.limit - LATCH_CLEAR_PTS));
    let drained_latched = !is_active
        && ctx
            .memory
            .drained_latch(&a.key)
            .is_some_and(|l| latch_holds(l, a, now));

    let credit_capable = !a.lapsed && a.credits.is_some() && ctx.policy.use_credits;
    let all_pending = !windows.is_empty() && windows.iter().all(|w| w.pending);

    let (tier, ready_basis) = if is_active {
        if !has_reading {
            (Tier::Unknown, false)
        } else if blocked {
            if credit_capable && !blocked_windows.is_empty() {
                (Tier::Credits, false)
            } else {
                (Tier::Blocked, false)
            }
        } else if all_pending {
            (Tier::Unknown, false)
        } else {
            // The runway rule (I3): leave before the next check could be
            // too late.
            let over = windows.iter().filter(|w| w.binds).any(|w| w.leave);
            // Re-entry to Ready from Draining needs a Real reading under
            // `limit − 1` (B8).
            let was_draining = ctx
                .memory
                .draining
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(&a.key));
            let real_clear = evidence == Evidence::Real
                && windows
                    .iter()
                    .filter(|w| w.binds)
                    .all(|w| w.lb < w.limit - 1.0);
            if over || (was_draining && !real_clear) {
                (Tier::Draining, false)
            } else {
                (Tier::Ready, true)
            }
        }
    } else if !has_reading {
        (Tier::Unknown, false)
    } else if blocked {
        if credit_capable {
            (Tier::Credits, false)
        } else {
            (Tier::Blocked, false)
        }
    } else if pending_would_block {
        (Tier::Unknown, false)
    } else {
        // A missing post-leave reading gates the switch (`verified`), not the
        // ranking: once a settled read is possible the account ranks with
        // the Ready ones in reset order, so `evidence_pick` asks to read it
        // instead of passing over room that expires sooner.
        let settle_possible =
            post_leave_ok || left_at.is_some_and(|l| now_ts >= l + POST_LEAVE_SETTLE_S);
        let basis = soft_runway >= MIN_LANDING_MIN && settle_possible && !trigger_latched;
        if basis && verified {
            (Tier::Ready, true)
        } else {
            (Tier::Draining, basis)
        }
    };

    Assessed {
        key: a.key.clone(),
        is_active,
        has_reading,
        weekly_reset: a.weekly.as_ref().and_then(|w| w.resets_at),
        windows,
        lapsed: a.lapsed,
        blocked,
        blocked_until,
        soft_runway,
        hard_runway,
        check_in_min,
        evidence,
        post_leave_ok,
        any_pending,
        verified,
        servable,
        tier,
        ready_basis,
        trigger_latched,
        drained_latched,
        blind_in_band,
        credits: a.credits.clone(),
        attempted: a.attempted,
        unverified: a.unverified,
        in_backoff: a.in_backoff,
        fetched_at: a.fetched_at,
    }
}

/// The tier an account ranks in: candidates that are Ready apart from
/// freshness rank with the Ready ones.
fn rank_tier(a: &Assessed) -> Tier {
    if a.ready_basis {
        Tier::Ready
    } else {
        a.tier
    }
}

/// The provider's dominant credits unit: the most common among `accounts`.
pub(crate) fn dominant_unit(accounts: &[Assessed]) -> Option<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for c in accounts.iter().filter_map(|a| a.credits.as_ref()) {
        match counts.iter_mut().find(|(u, _)| *u == c.unit) {
            Some(e) => e.1 += 1,
            None => counts.push((c.unit.clone(), 1)),
        }
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
        .map(|(u, _)| u)
}

/// `rank_key` (§3.3) as a comparator: better first. Also used by `auto_pick`,
/// `optimize_now` and `switch` with no selector. Uses `total_cmp` throughout,
/// so it is a total order and never NaN-poisoned.
///
/// Ready accounts go earliest weekly reset first: room left at a reset is
/// lost, so the room that expires soonest is spent first. Every Ready account
/// already clears `MIN_LANDING_MIN`, so this never lands on an account about
/// to block (D2). Matches the menu order (`account_order::Priority`).
pub(crate) fn rank_cmp(a: &Assessed, b: &Assessed, unit: Option<&str>) -> Ordering {
    let (ta, tb) = (rank_tier(a), rank_tier(b));
    ta.cmp(&tb).then_with(|| match ta {
        Tier::Ready => {
            let reset = |x: &Assessed| x.weekly_reset.unwrap_or(DateTime::<Utc>::MAX_UTC);
            reset(a)
                .cmp(&reset(b))
                .then(b.soft_runway.total_cmp(&a.soft_runway))
                .then_with(|| a.key.cmp(&b.key))
        }
        Tier::Draining => b
            .hard_runway
            .total_cmp(&a.hard_runway)
            .then_with(|| a.key.cmp(&b.key)),
        Tier::Credits => {
            let k = |x: &Assessed| {
                let m = x.credits.as_ref();
                let other_unit = m.is_some_and(|m| Some(m.unit.as_str()) != unit);
                // Amounts compare only within one unit: other units group by
                // unit name first (§3.3 B11).
                let group = if other_unit {
                    m.map_or_else(String::new, |m| m.unit.clone())
                } else {
                    String::new()
                };
                (other_unit, group, -m.map_or(0, |m| m.amount_minor))
            };
            k(a).cmp(&k(b)).then_with(|| a.key.cmp(&b.key))
        }
        Tier::Blocked => a
            .blocked_until
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
            .cmp(&b.blocked_until.unwrap_or(DateTime::<Utc>::MAX_UTC))
            .then_with(|| a.key.cmp(&b.key)),
        Tier::Unknown => a.key.cmp(&b.key),
    })
}
