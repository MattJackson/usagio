//! Countdown-when-locked helper for the usagio menu redesign.
//!
//! When an account is fully consumed (session or weekly at or above its provider's used-up percent), the menu
//! row swaps its percentage display for a countdown to when the account is
//! usable again. See `compute_display` for the picking logic.
//!
//! Copied verbatim from `/tmp/usagio-drafts/countdown.rs` (locked spec, 22
//! tests) with two adaptations to match the crate:
//!   * `f32` → `f64` on pct fields (matches `crate::Cell::pct`).
//!   * Test-only `usage()` builder uses the crate `f64` types too.

use chrono::{DateTime, Duration, Utc};

use crate::autoswap::availability::UsageModel;

#[derive(Clone, Debug)]
pub(crate) struct AccountUsage {
    pub(crate) session_pct: Option<f64>,
    pub(crate) session_reset: Option<DateTime<Utc>>,
    pub(crate) weekly_pct: Option<f64>,
    pub(crate) weekly_reset: Option<DateTime<Utc>>,
    /// When the cached usage values were fetched. Used to detect a stale
    /// cache that predates a reset boundary (see `DisplayState::StaleAfterReset`).
    pub(crate) fetched_at: Option<DateTime<Utc>>,
    /// How the provider's readings map to room: a window is locked when
    /// [`UsageModel::is_used_up`] says so.
    pub(crate) model: UsageModel,
    /// The account's measured burn rates: with `model` they decide whether
    /// what's left is enough to be usable (see `room_lock`).
    pub(crate) rate: crate::autoswap::AccountRate,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DisplayState {
    Usage {
        session_pct: Option<f64>,
        weekly_pct: Option<f64>,
    },
    Locked {
        until: DateTime<Utc>,
        window: BlockingWindow,
    },
    /// The cached percentage is at/above the locked threshold, but the
    /// window's reset time has already passed *and* our last fetch predates
    /// that reset — i.e. the cache is known-stale rather than a live
    /// "still locked" reading. Rendering the raw cached pct here (typically
    /// a misleading `100%`) would lie to the user; callers should render a
    /// "pending refresh" placeholder (e.g. "-% / -%") until the next poll
    /// picks up fresh, post-reset data.
    StaleAfterReset {
        window: BlockingWindow,
        reset: DateTime<Utc>,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum BlockingWindow {
    Session,
    Weekly,
}

pub(crate) fn compute_display(usage: &AccountUsage, now: DateTime<Utc>) -> DisplayState {
    // A window is "blocking" only if it's over the threshold AND its reset is
    // still in the future. Stale reset times (past) are treated as unlocked
    // since data is presumed stale — the next refresh will correct it.
    let session_blocking = is_blocking(usage.session_pct, usage.session_reset, now, usage.model);
    let weekly_blocking = is_blocking(usage.weekly_pct, usage.weekly_reset, now, usage.model);

    match (session_blocking, weekly_blocking) {
        (Some(s), Some(w)) => {
            // Both limits must clear before the account is usable.
            if s >= w {
                DisplayState::Locked {
                    until: s,
                    window: BlockingWindow::Session,
                }
            } else {
                DisplayState::Locked {
                    until: w,
                    window: BlockingWindow::Weekly,
                }
            }
        }
        (Some(s), None) => DisplayState::Locked {
            until: s,
            window: BlockingWindow::Session,
        },
        (None, Some(w)) => DisplayState::Locked {
            until: w,
            window: BlockingWindow::Weekly,
        },
        (None, None) => {
            // Neither window is actively blocking. Before falling back to a
            // plain Usage display, check whether either window's cached pct
            // is stale-after-reset: still at/above threshold, its reset has
            // already passed, and our last fetch predates that reset. That
            // combination means the cached value is a known lie (it can't
            // still be true post-reset) rather than fresh data that happens
            // to be low/zero. Session takes priority when both are stale,
            // mirroring the Locked-branch tie-break above.
            let session_stale = is_stale_after_reset(
                usage.session_pct,
                usage.session_reset,
                usage.fetched_at,
                now,
                usage.model,
            );
            let weekly_stale = is_stale_after_reset(
                usage.weekly_pct,
                usage.weekly_reset,
                usage.fetched_at,
                now,
                usage.model,
            );

            match (session_stale, weekly_stale) {
                (Some(reset), _) => DisplayState::StaleAfterReset {
                    window: BlockingWindow::Session,
                    reset,
                },
                (None, Some(reset)) => DisplayState::StaleAfterReset {
                    window: BlockingWindow::Weekly,
                    reset,
                },
                (None, None) => match room_lock(usage, now) {
                    Some((until, window)) => DisplayState::Locked { until, window },
                    None => DisplayState::Usage {
                        session_pct: usage.session_pct,
                        weekly_pct: usage.weekly_pct,
                    },
                },
            }
        }
    }
}

/// A read account that isn't used up but has too little room to be usable
/// ([`crate::autoswap::availability::usable`], the engine's own answer — an
/// Antigravity window at 99.97%) is locked like a used-up one, until the
/// latest reset among the windows that alone leave it unusable. The engine
/// never lands there, so no display may offer it as available either.
/// `None` without a reading, when it is usable, or when a lacking window's
/// reset is unknown or already passed (the next reading decides).
fn room_lock(u: &AccountUsage, now: DateTime<Utc>) -> Option<(DateTime<Utc>, BlockingWindow)> {
    use crate::autoswap::availability::usable;
    use crate::autoswap::{AccountIn, WindowIn};
    let fetched_at = Some(u.fetched_at?.timestamp());
    let window = |pct: Option<f64>, resets_at: Option<DateTime<Utc>>| {
        pct.map(|pct| WindowIn { pct, resets_at })
    };
    let session = window(u.session_pct, u.session_reset);
    let weekly = window(u.weekly_pct, u.weekly_reset);
    let account = |session: Option<WindowIn>, weekly: Option<WindowIn>| AccountIn {
        session,
        weekly,
        fetched_at,
        rate: u.rate,
        ..AccountIn::new("")
    };
    if usable(&account(session.clone(), weekly.clone()), u.model, now) {
        return None;
    }
    let lacking = |alone: AccountIn, reset: Option<DateTime<Utc>>| {
        (!usable(&alone, u.model, now)).then_some(reset)
    };
    let s = session
        .clone()
        .and_then(|w| lacking(account(Some(w), None), u.session_reset));
    let w = weekly.and_then(|w| lacking(account(None, Some(w)), u.weekly_reset));
    // A lacking window with no future reset gives no unlock time.
    let until = |r: Option<DateTime<Utc>>| r.filter(|r| *r > now);
    match (s, w) {
        (None, None) => None,
        (Some(s), None) => Some((until(s)?, BlockingWindow::Session)),
        (None, Some(w)) => Some((until(w)?, BlockingWindow::Weekly)),
        (Some(s), Some(w)) => {
            let (s, w) = (until(s)?, until(w)?);
            Some(if s >= w {
                (s, BlockingWindow::Session)
            } else {
                (w, BlockingWindow::Weekly)
            })
        }
    }
}

/// A window at/above the lock threshold whose reset time is unknown stays
/// blocked indefinitely: no other window's unlock time says when the account
/// is usable again, so callers must not present one as a countdown.
pub(crate) fn has_indefinite_block(u: &AccountUsage) -> bool {
    let unknown = |pct: Option<f64>, reset: Option<DateTime<Utc>>| {
        pct.is_some_and(|p| u.model.is_used_up(p)) && reset.is_none()
    };
    unknown(u.session_pct, u.session_reset) || unknown(u.weekly_pct, u.weekly_reset)
}

fn is_blocking(
    pct: Option<f64>,
    reset: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    model: UsageModel,
) -> Option<DateTime<Utc>> {
    let pct = pct?;
    let reset = reset?;
    if model.is_used_up(pct) && reset > now {
        Some(reset)
    } else {
        None
    }
}

/// Whether a usage refresh can be skipped this cycle because the account is
/// locked: `true` iff some window is at/above the lock threshold with a reset
/// still in the future (i.e. [`is_blocking`] fires for session or weekly).
///
/// While any window is locked with an unexpired reset, the account is
/// unusable, so its usage cannot change until that reset — polling it only
/// burns request budget (and risks the shared-tenant HTTP 429s that then
/// starve the accounts we DO need to refresh). The reset-boundary wake
/// (`menubar::poller::next_reset_wake_secs`) brings the poller back exactly at expiry,
/// at which point this returns `false` (the reset is now in the past) and the
/// account refreshes to its fresh post-reset reading.
///
/// Returns `false` when the account is NOT locked (refresh normally), when a
/// lock's reset has already passed (stale-after-reset — must refresh to
/// correct the cache), and when a window is at the limit but its reset time is
/// unknown (we can't prove when it unlocks, so we don't skip). The caller must
/// never skip the ACTIVE account — its adopt/CAS keeps the vendor slot in sync
/// regardless of lock state.
pub(crate) fn is_locked_until_reset(u: &AccountUsage, now: DateTime<Utc>) -> bool {
    is_blocking(u.session_pct, u.session_reset, now, u.model).is_some()
        || is_blocking(u.weekly_pct, u.weekly_reset, now, u.model).is_some()
}

/// Mirrors `is_blocking`, but for the *already-reset* case: the reset time
/// has passed (so `is_blocking` returns `None`), yet the cached pct is still
/// at/above threshold because it was fetched before that reset happened.
fn is_stale_after_reset(
    pct: Option<f64>,
    reset: Option<DateTime<Utc>>,
    fetched_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    model: UsageModel,
) -> Option<DateTime<Utc>> {
    let pct = pct?;
    let reset = reset?;
    let fetched_at = fetched_at?;
    if model.is_used_up(pct) && reset <= now && fetched_at < reset {
        Some(reset)
    } else {
        None
    }
}

/// Format a remaining duration into one of: "1d 23h" | "23h 52m" | "51m" | "<1m".
/// Saturating: negative/huge durations are clamped to "<1m" and the largest
/// representable-day-count respectively; never panics.
pub(crate) fn format_countdown(remaining: Duration) -> String {
    // Saturating: anything at-or-below zero → "<1m" (the "never show 0" rule).
    if remaining <= Duration::zero() {
        return "<1m".to_string();
    }

    let total_secs = remaining.num_seconds();
    let total_mins = total_secs / 60;
    let total_hours = total_secs / 3600;
    let total_days = total_secs / 86_400;

    if total_days >= 1 {
        let hours_within_day = (total_secs % 86_400) / 3600;
        format!("{}d {}h", total_days, hours_within_day)
    } else if total_hours >= 1 {
        let mins_within_hour = (total_secs % 3600) / 60;
        format!("{}h {}m", total_hours, mins_within_hour)
    } else if total_mins >= 1 {
        format!("{}m", total_mins)
    } else {
        // 0 < remaining < 60s
        "<1m".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(secs_from_epoch: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs_from_epoch, 0).unwrap()
    }

    // ---- format_countdown ----

    #[test]
    fn format_zero_is_lt_1m() {
        assert_eq!(format_countdown(Duration::zero()), "<1m");
    }

    #[test]
    fn format_sub_minute_is_lt_1m() {
        assert_eq!(format_countdown(Duration::seconds(1)), "<1m");
        assert_eq!(format_countdown(Duration::seconds(59)), "<1m");
    }

    #[test]
    fn format_one_minute() {
        assert_eq!(format_countdown(Duration::seconds(60)), "1m");
    }

    #[test]
    fn format_59_minutes() {
        assert_eq!(format_countdown(Duration::minutes(59)), "59m");
    }

    #[test]
    fn format_60_minutes_is_1h_0m() {
        assert_eq!(format_countdown(Duration::minutes(60)), "1h 0m");
    }

    #[test]
    fn format_61_minutes_is_1h_1m() {
        assert_eq!(format_countdown(Duration::minutes(61)), "1h 1m");
    }

    #[test]
    fn format_23h_59m() {
        assert_eq!(
            format_countdown(Duration::hours(23) + Duration::minutes(59)),
            "23h 59m"
        );
    }

    #[test]
    fn format_24h_is_1d_0h() {
        assert_eq!(format_countdown(Duration::hours(24)), "1d 0h");
    }

    #[test]
    fn format_1d_23h() {
        assert_eq!(
            format_countdown(Duration::days(1) + Duration::hours(23)),
            "1d 23h"
        );
    }

    #[test]
    fn format_6d_23h() {
        assert_eq!(
            format_countdown(Duration::days(6) + Duration::hours(23)),
            "6d 23h"
        );
    }

    #[test]
    fn format_7d_0h() {
        assert_eq!(format_countdown(Duration::days(7)), "7d 0h");
    }

    #[test]
    fn format_negative_saturates_to_lt_1m() {
        assert_eq!(format_countdown(Duration::seconds(-999)), "<1m");
    }

    #[test]
    fn format_huge_duration_does_not_panic() {
        // 10 years — well beyond any real weekly reset. Must not panic.
        let s = format_countdown(Duration::days(3650));
        assert!(s.ends_with(" 0h") && s.starts_with("3650d"));
    }

    #[test]
    fn has_indefinite_block_sees_a_maxed_weekly_with_no_reset() {
        // Weekly maxed with no reset time, session maxed but resetting soon:
        // the 2h session unlock is not when the account is usable again.
        assert!(has_indefinite_block(&usage(
            Some(100.0),
            Some(7200),
            Some(100.0),
            None
        )));
        // Both windows' resets known: not indefinite.
        assert!(!has_indefinite_block(&usage(
            Some(100.0),
            Some(7200),
            Some(100.0),
            Some(9000)
        )));
        // A weekly without a reset but below the lock threshold: not blocked.
        assert!(!has_indefinite_block(&usage(
            Some(100.0),
            Some(7200),
            Some(10.0),
            None
        )));
    }

    // ---- compute_display ----

    fn usage(sp: Option<f64>, sr: Option<i64>, wp: Option<f64>, wr: Option<i64>) -> AccountUsage {
        AccountUsage {
            session_pct: sp,
            session_reset: sr.map(t),
            weekly_pct: wp,
            weekly_reset: wr.map(t),
            fetched_at: None,
            model: UsageModel::WHOLE_PERCENT,
            rate: Default::default(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn usage_with_fetched_at(
        sp: Option<f64>,
        sr: Option<i64>,
        wp: Option<f64>,
        wr: Option<i64>,
        fetched_at: i64,
    ) -> AccountUsage {
        AccountUsage {
            session_pct: sp,
            session_reset: sr.map(t),
            weekly_pct: wp,
            weekly_reset: wr.map(t),
            fetched_at: Some(t(fetched_at)),
            model: UsageModel::WHOLE_PERCENT,
            rate: Default::default(),
        }
    }

    // ---- is_locked_until_reset (refresh-skip predicate) ----

    #[test]
    fn not_locked_is_not_skippable() {
        // Both windows below threshold → must refresh (the idle-account case).
        let u = usage(Some(83.0), Some(2000), Some(75.0), Some(5000));
        assert!(!is_locked_until_reset(&u, t(1000)));
    }

    #[test]
    fn session_locked_future_reset_is_skippable() {
        let u = usage(Some(100.0), Some(2000), Some(50.0), Some(5000));
        assert!(is_locked_until_reset(&u, t(1000)));
    }

    #[test]
    fn weekly_locked_future_reset_is_skippable() {
        let u = usage(Some(30.0), Some(2000), Some(100.0), Some(5000));
        assert!(is_locked_until_reset(&u, t(1000)));
    }

    #[test]
    fn locked_but_reset_already_passed_is_not_skippable() {
        // Reset in the past: cache is stale-after-reset, must refresh.
        let u = usage(Some(100.0), Some(500), Some(50.0), Some(400));
        assert!(!is_locked_until_reset(&u, t(1000)));
    }

    #[test]
    fn at_limit_without_reset_time_is_not_skippable() {
        // We can't prove when it unlocks, so we don't skip.
        let u = usage(Some(100.0), None, Some(100.0), None);
        assert!(!is_locked_until_reset(&u, t(1000)));
    }

    #[test]
    fn boundary_100_locked_is_skippable_99_9_is_not() {
        // Whole percents: 99 still has room; 100 is used up.
        let at = usage(Some(100.0), Some(2000), None, None);
        assert!(is_locked_until_reset(&at, t(1000)));
        let below = usage(Some(99.9), Some(2000), None, None);
        assert!(!is_locked_until_reset(&below, t(1000)));
    }

    #[test]
    fn neither_locked_returns_usage() {
        let u = usage(Some(42.0), Some(2000), Some(61.0), Some(5000));
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Usage {
                session_pct: Some(42.0),
                weekly_pct: Some(61.0)
            }
        );
    }

    #[test]
    fn session_locked_only() {
        let u = usage(Some(100.0), Some(2000), Some(61.0), Some(5000));
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Locked {
                until: t(2000),
                window: BlockingWindow::Session
            }
        );
    }

    #[test]
    fn weekly_locked_only() {
        let u = usage(Some(42.0), Some(2000), Some(100.0), Some(5000));
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Locked {
                until: t(5000),
                window: BlockingWindow::Weekly
            }
        );
    }

    #[test]
    fn both_locked_later_reset_wins_weekly() {
        let u = usage(Some(100.0), Some(2000), Some(100.0), Some(5000));
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Locked {
                until: t(5000),
                window: BlockingWindow::Weekly
            }
        );
    }

    #[test]
    fn both_locked_later_reset_wins_session() {
        let u = usage(Some(100.0), Some(5000), Some(100.0), Some(2000));
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Locked {
                until: t(5000),
                window: BlockingWindow::Session
            }
        );
    }

    #[test]
    fn both_locked_equal_reset_prefers_session() {
        // Ambiguity resolution: exact tie → Session (the shorter-cycle window).
        let u = usage(Some(100.0), Some(3000), Some(100.0), Some(3000));
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Locked {
                until: t(3000),
                window: BlockingWindow::Session
            }
        );
    }

    #[test]
    fn stale_reset_treated_as_unlocked() {
        // pct is at 100 but reset time is in the past — data is stale.
        let u = usage(Some(100.0), Some(500), Some(50.0), Some(5000));
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Usage {
                session_pct: Some(100.0),
                weekly_pct: Some(50.0)
            }
        );
    }

    #[test]
    fn boundary_exactly_100_is_locked() {
        let u = usage(Some(100.0), Some(2000), None, None);
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Locked {
                until: t(2000),
                window: BlockingWindow::Session
            }
        );
    }

    /// An exact-fraction provider (Antigravity, 99.99) is not used up at
    /// 99.71%: the menu must agree with the swap engine.
    #[test]
    fn provider_used_up_percent_decides_the_lock() {
        let mut u = usage(Some(99.71), Some(2000), None, None);
        u.model = UsageModel::EXACT;
        assert!(!is_locked_until_reset(&u, t(1000)));
        assert!(matches!(
            compute_display(&u, t(1000)),
            DisplayState::Usage { .. }
        ));
        u.session_pct = Some(100.0);
        assert!(is_locked_until_reset(&u, t(1000)));
    }

    /// One answer to "usable?": a read account with too little room to land
    /// on (the engine never switches there) is locked until that window
    /// resets, like a used-up one (1.3.0).
    #[test]
    fn too_little_room_locks_until_that_windows_reset() {
        let mut u = usage_with_fetched_at(Some(10.0), Some(2000), Some(99.97), Some(5000), 1000);
        u.model = UsageModel::EXACT;
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Locked {
                until: t(5000),
                window: BlockingWindow::Weekly,
            }
        );
        // Not used up, so the poll still reads it.
        assert!(!is_locked_until_reset(&u, t(1000)));
        // Two points of weekly room is ~8 min at the floored pace: usable.
        u.weekly_pct = Some(98.0);
        assert!(matches!(
            compute_display(&u, t(1000)),
            DisplayState::Usage { .. }
        ));
        // Without a reading there is no room verdict.
        u.weekly_pct = Some(99.97);
        u.fetched_at = None;
        assert!(matches!(
            compute_display(&u, t(1000)),
            DisplayState::Usage { .. }
        ));
    }

    #[test]
    fn boundary_98_9_is_not_locked() {
        let u = usage(Some(98.9), Some(2000), None, None);
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Usage {
                session_pct: Some(98.9),
                weekly_pct: None
            }
        );
    }

    #[test]
    fn missing_reset_time_is_not_locked() {
        // pct at 100 but no reset time known → treat as usage, not locked.
        let u = usage(Some(100.0), None, None, None);
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Usage {
                session_pct: Some(100.0),
                weekly_pct: None
            }
        );
    }

    #[test]
    fn missing_pct_never_locks() {
        let u = usage(None, Some(2000), None, Some(5000));
        assert_eq!(
            compute_display(&u, t(1000)),
            DisplayState::Usage {
                session_pct: None,
                weekly_pct: None
            }
        );
    }

    // ---- stale-after-reset ----

    #[test]
    fn stale_after_weekly_reset_returns_stale_variant() {
        // weekly at 100%, reset 30s ago, but our cache was fetched 5min ago
        // (i.e. before the reset happened) — the cached 100% is a known lie.
        let now = t(10_000);
        let weekly_reset = 9_970; // 30s before `now`
        let fetched_at = 9_700; // 5min before `now`, i.e. before weekly_reset too
        let u = usage_with_fetched_at(None, None, Some(100.0), Some(weekly_reset), fetched_at);
        assert_eq!(
            compute_display(&u, now),
            DisplayState::StaleAfterReset {
                window: BlockingWindow::Weekly,
                reset: t(weekly_reset),
            }
        );
    }

    #[test]
    fn fresh_poll_after_reset_returns_usage_variant() {
        // Same reset as above, but fetched_at is only 10s ago — i.e. after
        // the reset happened, so the cached pct (whatever it is) is fresh
        // and trusted as-is.
        let now = t(10_000);
        let weekly_reset = 9_970; // 30s before `now`
        let fetched_at = 9_990; // 10s before `now`, i.e. after weekly_reset
        let u = usage_with_fetched_at(None, None, Some(0.0), Some(weekly_reset), fetched_at);
        assert_eq!(
            compute_display(&u, now),
            DisplayState::Usage {
                session_pct: None,
                weekly_pct: Some(0.0),
            }
        );
    }

    #[test]
    fn still_before_reset_returns_locked_variant() {
        // Reset is still 2min in the future — current locked behavior must
        // be preserved regardless of fetched_at.
        let now = t(10_000);
        let session_reset = 10_120; // +2min
        let u = usage_with_fetched_at(Some(100.0), Some(session_reset), None, None, 9_700);
        assert_eq!(
            compute_display(&u, now),
            DisplayState::Locked {
                until: t(session_reset),
                window: BlockingWindow::Session,
            }
        );
    }

    #[test]
    fn stale_session_and_session_priority_over_weekly() {
        let now = t(10_000);
        // Session alone stale.
        let u = usage_with_fetched_at(Some(100.0), Some(9_970), None, None, 9_700);
        assert_eq!(
            compute_display(&u, now),
            DisplayState::StaleAfterReset {
                window: BlockingWindow::Session,
                reset: t(9_970),
            }
        );
        // Both stale: the session window wins even though weekly reset later.
        let u = usage_with_fetched_at(Some(100.0), Some(9_900), Some(100.0), Some(9_970), 9_700);
        assert_eq!(
            compute_display(&u, now),
            DisplayState::StaleAfterReset {
                window: BlockingWindow::Session,
                reset: t(9_900),
            }
        );
    }

    #[test]
    fn missing_fetched_at_is_never_stale() {
        let now = t(10_000);
        let mut u = usage_with_fetched_at(None, None, Some(100.0), Some(9_970), 9_700);
        u.fetched_at = None;
        assert_eq!(
            compute_display(&u, now),
            DisplayState::Usage {
                session_pct: None,
                weekly_pct: Some(100.0),
            }
        );
    }

    #[test]
    fn reset_exactly_now_is_stale_not_locked_and_one_second_later_is_locked() {
        let now = t(10_000);
        let u = usage_with_fetched_at(None, None, Some(100.0), Some(10_000), 9_700);
        assert_eq!(
            compute_display(&u, now),
            DisplayState::StaleAfterReset {
                window: BlockingWindow::Weekly,
                reset: t(10_000),
            }
        );
        let u = usage_with_fetched_at(None, None, Some(100.0), Some(10_001), 9_700);
        assert_eq!(
            compute_display(&u, now),
            DisplayState::Locked {
                until: t(10_001),
                window: BlockingWindow::Weekly,
            }
        );
    }

    // ---- is_stale_after_reset: every condition must hold ----

    #[test]
    fn stale_after_reset_requires_all_conditions() {
        let now = t(10_000);
        let past = Some(t(9_000));
        let before_reset = Some(t(8_000));
        // All true: locked pct, reset passed, fetched before reset.
        assert_eq!(
            is_stale_after_reset(
                Some(100.0),
                past,
                before_reset,
                now,
                UsageModel::WHOLE_PERCENT
            ),
            past
        );
        // pct below threshold -> not stale even though reset passed and fetch predates it.
        assert_eq!(
            is_stale_after_reset(
                Some(50.0),
                past,
                before_reset,
                now,
                UsageModel::WHOLE_PERCENT
            ),
            None
        );
        // Reset still in the future -> still locked, not stale.
        let future = Some(t(20_000));
        assert_eq!(
            is_stale_after_reset(
                Some(100.0),
                future,
                before_reset,
                now,
                UsageModel::WHOLE_PERCENT
            ),
            None
        );
        // Low pct AND future reset, fetch predates reset -> not stale.
        assert_eq!(
            is_stale_after_reset(
                Some(50.0),
                future,
                before_reset,
                now,
                UsageModel::WHOLE_PERCENT
            ),
            None
        );
        // Fetched after the reset -> reading is fresh, not stale.
        assert_eq!(
            is_stale_after_reset(
                Some(100.0),
                past,
                Some(t(9_500)),
                now,
                UsageModel::WHOLE_PERCENT
            ),
            None
        );
    }

    #[test]
    fn stale_after_reset_fetch_exactly_at_reset_is_fresh() {
        let now = t(10_000);
        let reset = Some(t(9_000));
        assert_eq!(
            is_stale_after_reset(Some(100.0), reset, reset, now, UsageModel::WHOLE_PERCENT),
            None
        );
    }
}
