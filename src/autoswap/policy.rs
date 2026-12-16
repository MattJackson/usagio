//! The auto-swap v2 constants (design §3.7) and the per-cycle [`Policy`].
//!
//! Every tunable number the engine uses lives here, named once, so a test or
//! a review can find the whole policy in one place.

/// The used-up percent `L` of whole-percent providers (Claude, Codex): a
/// reading of 100 means requests are already refused, so it is blocked (never
/// a target). A reading of 99 is a true value anywhere in `[99, 100)` and
/// still has real room: it is neither blocked nor a reason to leave by itself.
/// When to leave is the runway rule (`assess`): leave once the true-now
/// estimate plus `rate × SAFETY × (next check + SWAP_LATENCY_S)` reaches `L`.
/// Providers that report exact fractions override `L`
/// (`Provider::blocked_pct`).
pub(crate) const BLOCKED_PCT: f64 = 100.0;
/// No explicit leave cap (`usagio watch --trigger` sets one): the engine
/// leaves each account by its runway to the provider's used-up percent.
pub(crate) const NO_CAP_PCT: f64 = 100.0;
/// Seconds a switch takes to land (keychain write, client handoff): runway
/// the active account still needs once the engine decides to leave.
pub(crate) const SWAP_LATENCY_S: u64 = 5;
/// A whole-percent reading of `p` is a true value below `p + 1`: the
/// estimate at the reading's time never goes past `p + 1 − STEP_TOP_GAP`.
pub(crate) const STEP_TOP_GAP: f64 = 0.001;
/// Whole-percent step rates look back this many minutes, so a slow trickle
/// (a point every hour or two) still has two step edges to measure.
pub(crate) const STEP_LOOKBACK_MIN: i64 = 360;
/// A manual pick within this many points of the used-up percent holds: the
/// user owns that choice until it runs out (I6).
pub(crate) const PICK_HOLD_PTS: f64 = 1.0;
/// A candidate needs this many minutes of runway (floored rate) to be Ready.
pub(crate) const MIN_LANDING_MIN: f64 = 15.0;
/// Drain targets need at least this much hard runway…
pub(crate) const MIN_DRAIN_LANDING_MIN: f64 = 5.0;
/// …and this many minutes more than the active account (the real-gain rule).
pub(crate) const DRAIN_GAIN_MIN: f64 = 5.0;
/// "Has room" readings are `Real` up to this age (seconds)…
pub(crate) const REAL_MAX_AGE_S: i64 = 180;
/// …`Estimated` up to this age, `Stale` beyond it. Also caps the drift.
pub(crate) const EST_MAX_AGE_S: i64 = 600;
/// Drift multiplier on estimates and projections.
pub(crate) const SAFETY: f64 = 1.25;
/// The blind projection applies when the last reading was within this many
/// points of the limit…
pub(crate) const BLIND_BAND: f64 = 5.0;
/// …and is older than this (seconds).
pub(crate) const BLIND_AFTER_S: i64 = 120;
/// Worst plausible blind rate, pct/min (session, weekly).
pub(crate) const BLIND_RATE_SESSION: f64 = 2.0;
pub(crate) const BLIND_RATE_WEEKLY: f64 = 0.67;
/// Request budget (§5.7): verification reads per hour per provider.
pub(crate) const VERIFY_PER_HOUR: usize = 20;
/// Total usage requests (active + verification) per 60 s per provider.
pub(crate) const PROVIDER_REQ_PER_MIN: usize = 3;
/// No verification reads for this long after a 429 on any token (except
/// reset-pending reads).
pub(crate) const STORM_GUARD_S: i64 = 60;
/// Floor and no-data default rate, pct/min (session, weekly).
pub(crate) const DEFAULT_RATE_SESSION: f64 = 1.0;
pub(crate) const DEFAULT_RATE_WEEKLY: f64 = 0.25;
/// Rates: samples from the last 30 min…
pub(crate) const RATE_WINDOW_MIN: i64 = 30;
/// …skipping intervals longer than this (sleep, downtime)…
pub(crate) const RATE_GAP_MAX_MIN: i64 = 15;
/// …and the peak is the highest rate over 5-minute spans in the last 60 min.
pub(crate) const PEAK_SPAN_MIN: i64 = 5;
pub(crate) const PEAK_WINDOW_MIN: i64 = 60;
/// A target is verified by a reading at most this old (seconds)…
pub(crate) const TARGET_VERIFY_MAX_AGE_S: i64 = 120;
/// …taken at least this long after we last left it.
pub(crate) const POST_LEAVE_SETTLE_S: i64 = 60;
/// At most this many verification reads per cycle…
pub(crate) const MAX_VERIFY_FETCHES: usize = 2;
/// …and at most one per account per this many seconds.
pub(crate) const VERIFY_MIN_INTERVAL_S: i64 = 120;
/// Optional moves (Rebalance, Prepare) are at least this far apart.
pub(crate) const SWAP_COOLDOWN_S: i64 = 300;
/// A manual pick's first reading within this window re-settles its tier.
pub(crate) const MANUAL_PICK_SETTLE_S: i64 = 300;
/// A Real post-leave reading this far under the limit clears `trigger_left`.
pub(crate) const LATCH_CLEAR_PTS: f64 = 5.0;
/// Two readings whose reported `resets_at` differ by at most this many seconds
/// are the same reset epoch. Codex derives `resets_at` from `now +
/// reset_after_seconds` on each read, so it drifts by a few seconds between
/// reads; Claude's is fixed. Real epochs are hours apart, so a few minutes of
/// tolerance cannot merge two of them.
pub(crate) const EPOCH_MATCH_TOLERANCE_S: i64 = 300;
/// Rebalance only toward a weekly reset sooner than this (hours).
pub(crate) const REBALANCE_HORIZON_H: i64 = 6;
/// Active poll floor in the TIGHT band / Draining (seconds).
pub(crate) const ACTIVE_TIGHT_FLOOR_S: u64 = 60;
/// Active poll floor while Draining or Blocked with somewhere to go: the move
/// waits on this reading, so it must come fast.
pub(crate) const ACTIVE_DRAIN_FLOOR_S: u64 = 30;
/// Active 429 backoff cap while in band or Draining (seconds).
pub(crate) const ACTIVE_BAND_429_CAP_S: u64 = 120;
/// Display hysteresis: relative margin and minimum dwell.
pub(crate) const BIND_SWITCH_MARGIN: f64 = 0.20;
pub(crate) const BIND_MIN_DWELL_S: i64 = 300;
/// Display override: the other window blocks within this many minutes.
pub(crate) const BIND_OVERRIDE_MIN: f64 = 15.0;
/// Display hysteresis in no-rate mode: the other pct must lead by this much.
pub(crate) const BIND_NO_RATE_LEAD_PTS: f64 = 3.0;
/// Latch entries are pruned after this many days at the latest.
pub(crate) const LATCH_MAX_AGE_DAYS: i64 = 8;
/// Below this a rate is treated as zero (division guard).
pub(crate) const RATE_EPSILON: f64 = 1e-9;
/// An lb-blocked active account is fetched again at the latest after this
/// long (v1's `MAX_LOCKED_STALENESS`).
pub(crate) const MAX_LOCKED_STALENESS_S: i64 = 12 * 3600;

/// The per-cycle policy: the user's settings plus the switches that turn the
/// engine off.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Policy {
    /// An explicit leave cap (`usagio watch --trigger`); [`NO_CAP_PCT`] by
    /// default, so the limit is the provider's used-up percent.
    pub(crate) trigger: f64,
    /// Session ceiling (`usagio watch --ceiling`); only sets `limit_session`.
    session_ceiling: f64,
    /// Settings ▸ Auto-swap ▸ "Use credits when every plan is used up".
    pub(crate) use_credits: bool,
    /// Auto-swap is on.
    pub(crate) enabled: bool,
    /// The provider's env override is set (a switch would be ignored).
    pub(crate) env_override: bool,
    /// This provider's used-up percent `L` ([`blocked_pct_for`]).
    pub(crate) blocked: f64,
    /// The provider reports whole percents ([`whole_percent_for`]): a
    /// reading `p` is a true value in `[p, p + 1)`.
    pub(crate) whole_percent: bool,
}

impl Policy {
    pub(crate) fn new(trigger: f64, session_ceiling: f64) -> Self {
        Policy {
            trigger,
            session_ceiling: session_ceiling.min(trigger),
            use_credits: false,
            enabled: trigger <= 100.0,
            env_override: false,
            blocked: BLOCKED_PCT,
            whole_percent: true,
        }
    }

    /// `limit_session = min(cap, ceiling, L)`.
    pub(crate) fn limit_session(&self) -> f64 {
        self.trigger.min(self.session_ceiling).min(self.blocked)
    }

    /// `limit_weekly = min(cap, L)`.
    pub(crate) fn limit_weekly(&self) -> f64 {
        self.trigger.min(self.blocked)
    }
}

/// The percent at which `slug`'s windows count as blocked: [`BLOCKED_PCT`]
/// unless the provider reports exact fractions (`Provider::blocked_pct`).
pub(crate) fn blocked_pct_for(slug: &str) -> f64 {
    crate::providers::get(slug).map_or(BLOCKED_PCT, |p| p.blocked_pct())
}

/// Whether `slug` reports whole percents (`Provider::whole_percent`).
pub(crate) fn whole_percent_for(slug: &str) -> bool {
    crate::providers::get(slug).is_none_or(|p| p.whole_percent())
}

/// The percent at or above which a manual pick of a `slug` account holds.
pub(crate) fn pick_hold_pct_for(slug: &str) -> f64 {
    blocked_pct_for(slug) - PICK_HOLD_PTS
}
