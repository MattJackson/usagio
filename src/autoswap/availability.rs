//! The one availability model (design §14): how a provider's readings map to
//! room ([`UsageModel`]) and whether an account is usable (the engine's own
//! assessment, [`usable`]). Every reader — engine,
//! countdown, menu rows, tray title, manual picks, poll — asks this module;
//! none compares a percent to a threshold of its own.

use chrono::{DateTime, Utc};

use super::assess::{assess, Ctx};
use super::policy::{NO_CAP_PCT, PICK_HOLD_PTS};
use super::{AccountIn, Policy, SwapMemory, Tier};

/// How a provider's usage readings map to room.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct UsageModel {
    /// The used-up percent `L`: a reading at or above it means requests are
    /// refused (blocked, never a target).
    pub(crate) used_up: f64,
    /// Readings are whole percents: a reading `p` is a true value in
    /// `[p, p + 1)`, so 99 still has up to a point of room.
    pub(crate) whole_percent: bool,
}

impl UsageModel {
    /// Whole-percent providers (Claude, Codex): used up at a reading of 100.
    pub(crate) const WHOLE_PERCENT: UsageModel = UsageModel {
        used_up: 100.0,
        whole_percent: true,
    };
    /// Exact-fraction providers (Antigravity): 99.38% still serves requests,
    /// only a window within a hundredth of a point of the limit is used up.
    pub(crate) const EXACT: UsageModel = UsageModel {
        used_up: 99.99,
        whole_percent: false,
    };

    /// The model of provider `slug` (`Provider::usage_model`).
    pub(crate) fn of(slug: &str) -> UsageModel {
        crate::providers::get(slug).map_or(Self::WHOLE_PERCENT, |p| p.usage_model())
    }

    /// A window reading `pct` is used up (the only "blocked"/"locked" test).
    pub(crate) fn is_used_up(&self, pct: f64) -> bool {
        pct >= self.used_up
    }

    /// The tier a manual pick at `pct` settles at: Blocked when used up;
    /// Draining (held: the user owns the choice until it runs out) at or over
    /// an explicit leave `cap`, or within `PICK_HOLD_PTS` of used up; else
    /// Ready. `cap` is [`NO_CAP_PCT`] unless `usagio watch --trigger` set one.
    pub(crate) fn pick_tier(&self, pct: f64, cap: f64) -> Tier {
        if self.is_used_up(pct) {
            Tier::Blocked
        } else if pct >= cap.min(self.used_up - PICK_HOLD_PTS) {
            Tier::Draining
        } else {
            Tier::Ready
        }
    }
}

/// Enough room to be worth landing on at all: not used up, and at least
/// `MIN_SERVE_LANDING_MIN` of runway to `L` at the floored rate. Serve
/// targets need it (an account at 99.97% would be refused within seconds);
/// Drain and Ready targets need more.
pub(crate) fn worth_landing(used_up: bool, hard_runway: f64) -> bool {
    !used_up && hard_runway >= super::policy::MIN_SERVE_LANDING_MIN
}

/// Whether account `a` (as last read) is usable: the one answer every reader
/// shares. It is the engine's own assessment of `a` as a Serve target — a
/// reading, not used up, and room worth landing on ([`worth_landing`]). An
/// account that isn't usable is never a target and every display shows it
/// locked until its fullest window resets, so a sliver of room (99.97%) is
/// never "available" in one place and "full" in another.
pub(crate) fn usable(a: &AccountIn, model: UsageModel, now: DateTime<Utc>) -> bool {
    let mut policy = Policy::new(NO_CAP_PCT, NO_CAP_PCT);
    policy.model = model;
    let memory = SwapMemory::default();
    let ctx = Ctx {
        now,
        policy: &policy,
        memory: &memory,
        sleep: &[],
    };
    let x = assess(a, false, &ctx);
    x.has_reading && worth_landing(x.blocked, x.hard_runway)
}
