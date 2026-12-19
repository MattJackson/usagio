//! Table tests on `decide` (design §8.3): one test per row, `now` injected,
//! times UTC 2026-10-25 unless noted.

use super::assess::{rank_cmp, Assessed};
use super::memory::{ChangeKind, Latch, SwapMemory};
use super::rates::{rates_from_points, AccountRate, Point};
use super::runway::{binding_window, time_to, BindingShown};
use super::shell::{decide_with_reads, Budget, DecisionLog, Defer, ReadResult};
use super::*;
use chrono::{Duration, TimeZone};

// --- fixtures ---------------------------------------------------------------

fn ymd(mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, mo, d, h, mi, s).unwrap()
}

/// 2026-10-25 at h:m:s UTC.
fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
    ymd(10, 25, h, m, s)
}

/// A weekly reset far enough out to never matter (Oct 31).
fn far() -> DateTime<Utc> {
    ymd(10, 31, 3, 0, 0)
}

/// An account read at `read` with session/weekly pct; the session resets 4 h
/// after the reading, the weekly at `far()`; default (no-data) rates.
fn acct(key: &str, s: f64, w: f64, read: DateTime<Utc>) -> AccountIn {
    AccountIn {
        session: Some(WindowIn {
            pct: s,
            resets_at: Some(read + Duration::hours(4)),
        }),
        weekly: Some(WindowIn {
            pct: w,
            resets_at: Some(far()),
        }),
        fetched_at: Some(read.timestamp()),
        ..AccountIn::new(key)
    }
}

trait AcctExt {
    fn rate(self, s: f64, w: f64) -> Self;
    fn peak(self, s: f64, w: f64) -> Self;
    fn sreset(self, t: Option<DateTime<Utc>>) -> Self;
    fn wreset(self, t: Option<DateTime<Utc>>) -> Self;
    fn backoff(self) -> Self;
    fn failed_read(self) -> Self;
    fn credits(self, minor: i64) -> Self;
}

impl AcctExt for AccountIn {
    fn rate(mut self, s: f64, w: f64) -> Self {
        self.rate = AccountRate {
            session: Some(s),
            weekly: Some(w),
            ..self.rate
        };
        self
    }
    fn peak(mut self, s: f64, w: f64) -> Self {
        self.rate.peak_session = Some(s);
        self.rate.peak_weekly = Some(w);
        self
    }
    fn sreset(mut self, t: Option<DateTime<Utc>>) -> Self {
        if let Some(w) = self.session.as_mut() {
            w.resets_at = t;
        }
        self
    }
    fn wreset(mut self, t: Option<DateTime<Utc>>) -> Self {
        if let Some(w) = self.weekly.as_mut() {
            w.resets_at = t;
        }
        self
    }
    fn backoff(mut self) -> Self {
        self.in_backoff = true;
        self
    }
    fn failed_read(mut self) -> Self {
        self.attempted = true;
        self.unverified = true;
        self
    }
    fn credits(mut self, minor: i64) -> Self {
        self.credits = Money::new(minor, 2, "USD");
        self
    }
}

fn snap(now: DateTime<Utc>, active: &str, accounts: Vec<AccountIn>) -> Snapshot {
    Snapshot {
        now,
        provider: "claude".to_string(),
        active: active.to_string(),
        accounts,
        manual: None,
        memory: SwapMemory::default(),
        // The arm tables read percents as exact: whole-percent stepping has
        // its own tests (and the simulator reads whole percents).
        policy: {
            let mut p = Policy::new(95.0, 95.0);
            p.model.whole_percent = false;
            p
        },
        sleep: Vec::new(),
    }
}

fn pick(key: &str, _at: DateTime<Utc>, settled: Tier) -> Option<ManualPick> {
    Some(ManualPick {
        key: key.to_string(),
        settled,
    })
}

fn switched(d: &Decision) -> Option<(&str, Kind)> {
    match &d.action {
        Action::Switch { to, kind } => Some((to.as_str(), *kind)),
        _ => None,
    }
}

fn assessed(s: &Snapshot, key: &str) -> Assessed {
    assess_all(s)
        .into_iter()
        .find(|a| a.key == key)
        .expect("account in snapshot")
}

fn latch(window: WindowId, resets_at: Option<DateTime<Utc>>, pct: f64, at: DateTime<Utc>) -> Latch {
    Latch {
        window,
        resets_at: resets_at.map(|r| r.timestamp()),
        pct,
        at: at.timestamp(),
    }
}

// --- incident and history rows ----------------------------------------------

#[test]
fn t1_today_1711_429_on_fresh_reading_stays() {
    let s = snap(
        at(17, 11, 14),
        "dev8",
        vec![
            acct("dev8", 40.0, 90.0, at(17, 10, 43))
                .rate(0.71, 0.18)
                .backoff(),
            acct("dev4", 16.0, 92.0, at(17, 5, 0)),
        ],
    );
    let d = decide(&s);
    assert_eq!(d.action, Action::Stay, "{d:?}");
    assert_eq!(assessed(&s, "dev4").tier, Tier::Draining);
}

#[test]
fn t2_today_1623_429_31s_old_stays() {
    let s = snap(
        at(16, 23, 37),
        "dev4",
        vec![
            acct("dev4", 12.0, 91.0, at(16, 23, 6))
                .rate(0.71, 0.18)
                .backoff(),
            acct("dev8", 0.0, 80.0, at(16, 20, 5)),
        ],
    );
    let d = decide(&s);
    assert_eq!(d.action, Action::Stay, "{d:?}");
    assert!(d.need_reading.is_empty());
}

#[test]
fn t3_today_1728_real_block_serves_immediately() {
    let mut s = snap(
        at(17, 28, 40),
        "dev4",
        vec![
            acct("dev4", 47.0, 100.0, at(17, 28, 31)),
            acct("dev8", 41.0, 90.0, at(17, 22, 27)).wreset(Some(far() + Duration::hours(5))),
        ],
    );
    s.memory
        .left_at
        .insert("dev8".to_string(), at(17, 11, 14).timestamp());
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("dev8", Kind::Serve)), "{d:?}");
    assert!(d.need_reading.is_empty(), "no read required");
}

#[test]
fn t4_today_session_vs_weekly_ranking() {
    let now = at(17, 0, 0);
    let s = snap(
        now,
        "dev6",
        vec![
            acct("dev6", 10.0, 100.0, now),
            acct("dev4", 16.0, 92.0, now),
            acct("dev8", 40.0, 90.0, now),
        ],
    );
    let mut c: Vec<Assessed> = assess_all(&s)
        .into_iter()
        .filter(|a| !a.is_active)
        .collect();
    c.sort_by(|a, b| rank_cmp(a, b, None));
    assert_eq!(c[0].key, "dev8", "40/90 ranks above 16/92");
    assert_eq!(c[1].key, "dev4");
}

/// 2026-11-04 00:08: dev3 hit a real 100%. matthew (86%, weekly reset Nov 10
/// 17:00) and dev5 (0%, reset Nov 10 23:00) were both Ready; v2 served dev5
/// on runway and matthew's room would have expired first. Earliest reset wins.
#[test]
fn ready_serve_spends_the_earliest_weekly_reset_first() {
    let now = ymd(11, 4, 0, 8, 52);
    let acct_w = |key: &str, w: f64, reset| {
        let mut a = acct(key, 0.0, w, now).wreset(Some(reset));
        a.session = None;
        a
    };
    let s = snap(
        now,
        "dev3",
        vec![
            acct_w("dev3", 100.0, ymd(11, 13, 0, 0, 0)),
            acct_w("dev5", 0.0, ymd(11, 10, 23, 0, 0)),
            acct_w("matthew", 86.0, ymd(11, 10, 17, 0, 0)),
        ],
    );
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("matthew", Kind::Serve)), "{d:?}");

    // D2 still holds: an earlier reset without MIN_LANDING runway is not Ready
    // and loses to a roomy account.
    let s = snap(
        now,
        "dev3",
        vec![
            acct_w("dev3", 100.0, ymd(11, 13, 0, 0, 0)),
            acct_w("dev5", 0.0, ymd(11, 10, 23, 0, 0)),
            acct_w("matthew", 93.0, ymd(11, 10, 17, 0, 0)),
        ],
    );
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("dev5", Kind::Serve)), "{d:?}");
}

#[test]
fn t19_rebalance_horizon_strict_and_6h() {
    let now = at(12, 0, 0);
    let mk = |reset: DateTime<Utc>| {
        snap(
            now,
            "act",
            vec![
                acct("act", 30.0, 50.0, now - Duration::seconds(30)),
                acct("cand", 10.0, 20.0, now - Duration::seconds(30)).wreset(Some(reset)),
            ],
        )
    };
    let d = decide(&mk(now + Duration::hours(6) - Duration::minutes(1)));
    assert_eq!(switched(&d), Some(("cand", Kind::Rebalance)), "{d:?}");
    let d = decide(&mk(now + Duration::hours(6)));
    assert_eq!(d.action, Action::Stay, "exactly 6 h is outside the horizon");
}

#[test]
fn t20_ready_requires_floored_runway() {
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 10.0, 100.0, now),
            acct("idle", 10.0, 94.9, now).rate(0.0, 0.0),
        ],
    );
    let c = assessed(&s, "idle");
    assert_eq!(c.tier, Tier::Draining, "B7: an idle 94.9 is not Ready");
    assert!(!c.ready_basis);
    assert!(c.soft_runway.is_finite() && !c.soft_runway.is_nan());
    assert!(!c.hard_runway.is_nan());
    assert!((c.soft_runway - 0.4).abs() < 1e-6, "0.1 pt at 0.25/min");
}

#[test]
fn t21_rate_includes_zero_deltas_and_skips_gaps() {
    let now = at(12, 0, 0);
    let t = |min_ago: i64| now.timestamp() - min_ago * 60;
    let flat: Vec<Point> = (0..=15)
        .map(|i| Point {
            t: t(30 - i * 2),
            session: Some(40.0),
            weekly: Some(70.0),
        })
        .collect();
    let r = rates_from_points(&flat, now, false);
    assert_eq!(r.session, Some(0.0), "flat data gives rate 0");
    assert_eq!(r.weekly, Some(0.0));
    // An 8 h gap is ignored; a drop (reset) is skipped.
    let gappy = vec![
        Point {
            t: t(8 * 60 + 10),
            session: Some(5.0),
            weekly: Some(10.0),
        },
        Point {
            t: t(10),
            session: Some(50.0),
            weekly: Some(60.0),
        },
        Point {
            t: t(5),
            session: Some(55.0),
            weekly: Some(61.0),
        },
        Point {
            t: t(3),
            session: Some(2.0),
            weekly: Some(61.0),
        },
    ];
    let r = rates_from_points(&gappy, now, false);
    assert_eq!(
        r.session,
        Some(1.0),
        "5 pts over 5 min; the drop is skipped"
    );
    assert!((r.weekly.unwrap() - 1.0 / 7.0).abs() < 1e-9);
    // Fewer than two readings: no rate (defaults apply).
    assert_eq!(rates_from_points(&gappy[..1], now, false).session, None);
}

#[test]
fn t22_credits_and_codex_logging() {
    let now = at(12, 0, 0);
    let mut a = acct("cx", 0.0, 100.0, now).credits(50_000);
    a.session = None; // Codex reports no session window
    let mut s = snap(now, "cx", vec![a]);
    s.provider = "codex".to_string();
    s.policy.use_credits = true;
    let mut log = DecisionLog::default();
    let mut lines = 0;
    for i in 0..10 {
        s.now = now + Duration::seconds(60 * i);
        let d = decide(&s);
        assert_eq!(d.reason, Reason::OnCredits);
        if log.should_log(&d) {
            lines += 1;
        }
    }
    assert_eq!(lines, 1, "one decision line, not ten");
}

#[test]
fn t23_prepare_requires_lb_block_and_known_until() {
    let now = at(12, 0, 0);
    let base = || {
        vec![
            acct("act", 0.0, 100.0, now).wreset(Some(now + Duration::days(5))),
            acct("soon", 0.0, 100.0, now).wreset(Some(now + Duration::hours(2))),
        ]
    };
    let d = decide(&snap(now, "act", base()));
    assert_eq!(switched(&d), Some(("soon", Kind::Prepare)), "{d:?}");
    // A row with no reading: not proof of all-blocked.
    let mut v = base();
    v.push(AccountIn::new("nodata"));
    let mut s = snap(now, "act", v);
    // (its read is attempted and fails, so only Prepare's precondition stops it)
    s.accounts[2].attempted = true;
    s.accounts[2].unverified = true;
    let d = decide(&s);
    assert!(switched(&d).is_none(), "{d:?}");
    // The active account's block has no known end.
    let mut v = base();
    v[0] = v[0].clone().wreset(None);
    assert!(switched(&decide(&snap(now, "act", v))).is_none());
    // The target's block has no known end.
    let mut v = base();
    v[1] = v[1].clone().wreset(None);
    assert!(switched(&decide(&snap(now, "act", v))).is_none());
}

#[test]
fn t24_drain_gain_rule_supersedes_5pt() {
    let now = at(12, 0, 0);
    let mk = |cand_w: f64| {
        snap(
            now,
            "act",
            vec![
                // About to run out: 99.9 + 20 s at 0.25/min, plus the next
                // check and the swap, reaches 100.
                acct("act", 10.0, 99.9, now - Duration::seconds(20)),
                acct("cand", 10.0, cand_w, now - Duration::seconds(20)),
            ],
        )
    };
    let d = decide(&mk(99.0));
    assert!(switched(&d).is_none(), "99: 4 min of hard runway < 5");
    assert_eq!(d.reason, Reason::Draining);
    let d = decide(&mk(97.0));
    assert_eq!(switched(&d), Some(("cand", Kind::Drain)), "97: 12 min ≥ 5");
    let d = decide(&mk(90.0));
    assert_eq!(switched(&d), Some(("cand", Kind::Trigger)), "90: Ready");
}

// --- blocker scenarios from the review --------------------------------------

#[test]
fn t5_b1_two_at_real_98_no_pingpong() {
    // Both drain-eligible (98) but neither blocked (99): no swap between them.
    let now = at(17, 25, 40);
    let mut s = snap(
        now,
        "dev4",
        vec![
            acct("dev4", 43.0, 98.0, at(17, 25, 29)),
            acct("devB", 30.0, 98.0, at(17, 25, 0)),
        ],
    );
    let d = decide(&s);
    assert_eq!(d.action, Action::Stay, "{d:?}");
    assert_eq!(d.reason, Reason::Draining);
    // Ride A to a real block, then Serve onto B.
    s.now = at(17, 28, 0);
    s.accounts[0] = acct("dev4", 47.0, 100.0, at(17, 27, 50));
    s.accounts[1].fetched_at = Some(at(17, 27, 0).timestamp());
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("devB", Kind::Serve)), "{d:?}");
}

#[test]
fn t6_b2_429_streak_no_phantom_prepare() {
    let now = at(16, 1, 0);
    let fleet = |backoff: bool| {
        let mut dev4 = acct("dev4", 4.0, 89.0, at(15, 36, 59));
        dev4.in_backoff = backoff;
        snap(
            now,
            "dev4",
            vec![
                dev4,
                acct("dev8", 100.0, 80.0, at(15, 50, 0)).sreset(Some(at(16, 19, 59))),
                acct("dev6", 10.0, 100.0, at(14, 0, 0)),
                acct("dev7", 10.0, 100.0, at(14, 0, 0)),
            ],
        )
    };
    let d = decide(&fleet(true));
    assert_eq!(d.action, Action::Stay);
    assert_eq!(d.reason, Reason::ActiveUnknown);
    assert!(d.need_reading.is_empty(), "none while in backoff");
    assert!(!d.stuck, "no notice");
    let d = decide(&fleet(false));
    assert_eq!(d.action, Action::NeedReading);
    assert_eq!(d.need_reading, vec!["dev4".to_string()]);
}

#[test]
fn t7_b2_sleep_8h_no_switch_on_no_info() {
    let now = at(8, 0, 0);
    let mut s = snap(
        now,
        "dev",
        vec![
            acct("dev", 30.0, 92.0, at(0, 0, 0)).backoff(),
            acct("tgt", 10.0, 10.0, at(7, 50, 0)).failed_read(),
        ],
    );
    s.sleep = vec![(at(0, 1, 0).timestamp(), at(7, 59, 0).timestamp())];
    let a = assessed(&s, "dev");
    assert!(a.blind_in_band);
    let proj = a.max_proj().unwrap();
    assert!(
        proj < 94.0,
        "sleep excluded: projection near 92, got {proj}"
    );
    let d = decide(&s);
    assert!(switched(&d).is_none(), "{d:?}");
    assert!(d.need_reading.is_empty());
}

#[test]
fn t8_b3_burst_after_idle_backstop() {
    let dev4 = || {
        acct("dev4", 12.0, 91.0, at(16, 23, 6))
            .rate(0.0, 0.0)
            .peak(0.0, 0.67)
            .backoff()
    };
    // Blind for 144 s: pre-verify dev8 (its reading is 3 min old).
    let s = snap(
        at(16, 25, 30),
        "dev4",
        vec![dev4(), acct("dev8", 0.0, 80.0, at(16, 22, 30))],
    );
    let d = decide(&s);
    assert_eq!(d.action, Action::NeedReading, "{d:?}");
    assert_eq!(d.reason, Reason::PreVerify);
    assert_eq!(d.need_reading, vec!["dev8".to_string()]);
    // Once the projection reaches 95 with dev8 verified: Trigger.
    let s = snap(
        at(16, 28, 30),
        "dev4",
        vec![dev4(), acct("dev8", 0.0, 80.0, at(16, 28, 0))],
    );
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("dev8", Kind::Trigger)), "{d:?}");
}

#[test]
fn t9_b4_reset_pending_verified_first() {
    let now = ymd(10, 26, 5, 0, 0);
    let s = snap(
        now,
        "dev8",
        vec![
            acct("dev8", 20.0, 100.0, ymd(10, 26, 4, 58, 0))
                .wreset(Some(ymd(10, 26, 21, 0, 0)))
                .backoff(),
            acct("dev7", 0.0, 100.0, at(23, 0, 0)).wreset(Some(ymd(10, 26, 7, 59, 59))),
            acct("dev6", 0.0, 100.0, at(23, 0, 0)).wreset(Some(ymd(10, 26, 4, 59, 59))),
        ],
    );
    let d = decide(&s);
    assert_eq!(d.action, Action::NeedReading, "{d:?}");
    assert_eq!(d.need_reading.first().map(String::as_str), Some("dev6"));
}

#[test]
fn t10_b4_unknown_active_keeps_weekly_block() {
    let now = at(19, 31, 0);
    let dev4 = || acct("dev4", 47.0, 100.0, at(19, 0, 0)).sreset(Some(at(19, 30, 0)));
    let d = decide(&snap(
        now,
        "dev4",
        vec![dev4(), acct("dev8", 50.0, 50.0, at(19, 0, 0))],
    ));
    assert_eq!(switched(&d), Some(("dev8", Kind::Serve)), "{d:?}");
    let d = decide(&snap(now, "dev4", vec![dev4()]));
    assert_eq!(d.reason, Reason::AllBlocked);
    assert!(
        !d.need_reading.contains(&"dev4".to_string()),
        "lb-blocked: not fetched"
    );
}

#[test]
fn t11_b4_credits_leave_after_reset_verified() {
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "dev4",
        vec![
            acct("dev4", 10.0, 100.0, now - Duration::seconds(30)).credits(60_000),
            acct("dev6", 0.0, 100.0, at(6, 0, 0)).wreset(Some(now - Duration::minutes(10))),
        ],
    );
    s.policy.use_credits = true;
    let d = decide(&s);
    assert_eq!(d.active_tier, Tier::Credits);
    assert_eq!(d.action, Action::NeedReading, "{d:?}");
    assert_eq!(d.need_reading, vec!["dev6".to_string()]);
    // The read shows the reset: off credits.
    s.accounts[1] = acct("dev6", 0.0, 0.0, now).wreset(Some(now + Duration::days(7)));
    s.accounts[1].attempted = true;
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("dev6", Kind::OffCredits)), "{d:?}");
}

#[test]
fn t12_b8_phantom_drift_no_aba() {
    let now = at(13, 0, 0);
    let left = at(12, 30, 0);
    let mut s = snap(
        now,
        "B",
        vec![
            // B crossed by drift: 94 read 5 min ago at 0.47/min.
            acct("B", 20.0, 94.0, now - Duration::minutes(5)).rate(1.0, 0.47),
            // A, Real, post-leave, 4 under the trigger.
            acct("A", 20.0, 91.0, now - Duration::seconds(30)),
        ],
    );
    s.memory.left_at.insert("a".to_string(), left.timestamp());
    s.memory
        .latch_trigger("A", latch(WindowId::Weekly, Some(far()), 91.0, left));
    let d = decide(&s);
    assert_eq!(d.active_tier, Tier::Draining);
    assert!(
        switched(&d).is_none(),
        "latched A is no Trigger target: {d:?}"
    );
    assert!(assessed(&s, "A").trigger_latched);
    // 5 under the trigger on a Real reading clears the latch.
    s.accounts[1] = acct("A", 20.0, 90.0, now - Duration::seconds(30));
    assert!(!assessed(&s, "A").trigger_latched);
}

#[test]
fn t13_b9_unsettled_pick_96_holds() {
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "dev4",
        vec![
            acct("dev4", 20.0, 96.0, now - Duration::minutes(3)).backoff(),
            acct("dev8", 10.0, 10.0, now - Duration::seconds(30)),
        ],
    );
    s.manual = pick("dev4", now - Duration::minutes(3), Tier::Draining);
    let d = decide(&s);
    assert_eq!(d.reason, Reason::ManualHold, "{d:?}");
    assert_eq!(d.action, Action::Stay);
}

#[test]
fn t14_b9_pick_leaves_only_on_real_reading() {
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "dev4",
        vec![
            acct("dev4", 20.0, 93.0, now - Duration::minutes(4)).rate(1.0, 0.5),
            acct("dev8", 10.0, 10.0, now - Duration::seconds(30)),
        ],
    );
    s.manual = pick("dev4", now - Duration::minutes(20), Tier::Ready);
    let d = decide(&s);
    assert!(switched(&d).is_none());
    assert_eq!(d.action, Action::NeedReading, "{d:?}");
    assert_eq!(d.need_reading, vec!["dev4".to_string()]);
    // A Real 95: leaves at the trigger.
    s.accounts[0] = acct("dev4", 20.0, 95.0, now).rate(1.0, 0.5);
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("dev8", Kind::Trigger)), "{d:?}");
}

#[test]
fn t15_b9_held_pick_leaves_at_real_100() {
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "dev4",
        vec![
            acct("dev4", 20.0, 97.0, now - Duration::minutes(4)).rate(1.0, 0.44),
            acct("dev8", 10.0, 10.0, now - Duration::minutes(30)),
        ],
    );
    s.manual = pick("dev4", now - Duration::hours(1), Tier::Draining);
    let d = decide(&s);
    assert!(assessed(&s, "dev4").max_est() > 98.5);
    assert_eq!(d.reason, Reason::ManualHold, "est 98.8: {d:?}");
    // 99 still has room (whole percents): the hold rides on.
    s.accounts[0] = acct("dev4", 20.0, 99.0, now);
    assert_eq!(decide(&s).reason, Reason::ManualHold);
    s.accounts[0] = acct("dev4", 20.0, 100.0, now);
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("dev8", Kind::Serve)), "{d:?}");
}

#[test]
fn t16_b10_serve_rejects_preleave_reading() {
    let now = at(17, 30, 0);
    let mut s = snap(
        now,
        "dev4",
        vec![
            acct("dev4", 47.0, 100.0, now - Duration::seconds(10)),
            acct("dev8", 41.0, 90.0, at(17, 0, 0)),
        ],
    );
    s.memory
        .left_at
        .insert("dev8".to_string(), at(17, 5, 0).timestamp());
    let d = decide(&s);
    assert!(switched(&d).is_none());
    assert_eq!(d.action, Action::NeedReading, "{d:?}");
    assert_eq!(d.need_reading, vec!["dev8".to_string()]);
}

#[test]
fn t17_b15_post_leave_reading_needs_60s() {
    let now = at(16, 24, 0);
    let mut s = snap(
        now,
        "dev8",
        vec![
            acct("dev8", 0.0, 80.0, now),
            acct("dev4", 16.0, 92.0, at(16, 23, 50)),
        ],
    );
    s.memory
        .left_at
        .insert("dev4".to_string(), at(16, 23, 38).timestamp());
    let a = assessed(&s, "dev4");
    assert!(!a.post_leave_ok);
    assert!(!a.verified);
    assert!(!a.servable);
    assert_eq!(a.evidence, Evidence::Stale);
}

#[test]
fn t18_reset_pending_by_reported_reset() {
    let now = at(5, 1, 0);
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 10.0, 100.0, now),
            acct("c", 0.0, 100.0, at(4, 0, 0)).wreset(Some(now - Duration::seconds(60))),
        ],
    );
    assert!(assessed(&s, "c").any_pending);
    // A re-read 60 s later still reports the old reset (fast local clock):
    // still pending, and re-read at most once per 120 s.
    let mut b = Budget::default();
    let t0 = now.timestamp();
    assert!(b.allow("c", t0, false, true, 0).is_ok());
    b.record_read("c", t0, false);
    assert_eq!(
        b.allow("c", t0 + 60, false, true, 0),
        Err(Defer::PerAccount)
    );
    assert!(b.allow("c", t0 + 120, false, true, 0).is_ok());
    // A reading that reports the next reset is post-reset.
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 10.0, 100.0, now),
            acct("c", 0.0, 0.0, now).wreset(Some(now + Duration::days(7))),
        ],
    );
    assert!(!assessed(&s, "c").any_pending);
}

// --- v3 additional table tests -------------------------------------------------

#[test]
fn t25_r2b1_old_full_reading_still_blocked() {
    let s = snap(
        at(17, 35, 11),
        "dev4",
        vec![
            acct("dev4", 47.0, 100.0, at(17, 28, 31)).backoff(),
            acct("dev8", 10.0, 93.0, at(17, 35, 0)),
        ],
    );
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("dev8", Kind::Serve)), "{d:?}");
}

#[test]
fn t26_r2b3_overnight_locked_rows_need_no_reads() {
    let now = ymd(10, 26, 2, 30, 0);
    let read = at(20, 30, 0);
    let mut v = vec![acct("dev6", 0.0, 100.0, read).wreset(Some(ymd(10, 26, 4, 59, 59)))];
    for i in 0..9 {
        v.push(acct(&format!("o{i}"), 0.0, 100.0, read).wreset(Some(ymd(
            10,
            26,
            6 + i as u32,
            0,
            0,
        ))));
    }
    let d = decide(&snap(now, "dev6", v));
    assert_eq!(d.action, Action::Stay);
    assert_eq!(d.reason, Reason::AllBlocked, "{d:?}");
    assert!(d.need_reading.is_empty());
    assert!(!d.actionable, "BASE cadence overnight");
}

#[test]
fn t27_r2b2_blind_projection_no_cutoff() {
    let read = at(12, 0, 0);
    let mk = |blind_min: i64| {
        let now = read + Duration::minutes(blind_min);
        snap(
            now,
            "act",
            vec![
                acct("act", 20.0, 90.0, read).rate(0.0, 0.0).backoff(),
                acct("tgt", 10.0, 10.0, now - Duration::seconds(30)),
            ],
        )
    };
    assert!(switched(&decide(&mk(5))).is_none(), "proj 94.2 at 5 min");
    assert_eq!(switched(&decide(&mk(7))), Some(("tgt", Kind::Trigger)));
    assert_eq!(
        switched(&decide(&mk(25))),
        Some(("tgt", Kind::Trigger)),
        "no age cutoff"
    );
}

#[test]
fn t28_r2m1_serve_accepts_postleave_reading_after_failed_verify() {
    let mut s = snap(
        at(17, 28, 45),
        "dev4",
        vec![
            acct("dev4", 47.0, 100.0, at(17, 28, 31)),
            acct("dev8", 41.0, 90.0, at(17, 22, 27)).failed_read(),
        ],
    );
    s.memory
        .left_at
        .insert("dev8".to_string(), at(17, 11, 14).timestamp());
    assert_eq!(switched(&decide(&s)), Some(("dev8", Kind::Serve)));
}

#[test]
fn t29_r2m1_trigger_still_needs_2x_landing_if_unverified() {
    let now = at(12, 0, 0);
    let mk = |w: f64| {
        snap(
            now,
            "act",
            vec![
                acct("act", 20.0, 95.0, now - Duration::seconds(30)),
                acct("tgt", 10.0, w, now - Duration::minutes(10)).failed_read(),
            ],
        )
    };
    assert!(switched(&decide(&mk(90.0))).is_none(), "20 min < 2×15");
    assert_eq!(
        switched(&decide(&mk(85.0))),
        Some(("tgt", Kind::Trigger)),
        "40 min ≥ 2×15 with a post-leave reading"
    );
}

#[test]
fn t30_r2m1_reset_pct_drop_counts_as_post_reset() {
    let now = ymd(10, 26, 5, 0, 30);
    let s = snap(
        now,
        "dev8",
        vec![
            acct("dev8", 10.0, 100.0, now - Duration::seconds(20))
                .wreset(Some(ymd(10, 26, 21, 0, 0))),
            acct("dev6", 0.0, 0.0, ymd(10, 26, 5, 0, 5)).wreset(Some(ymd(11, 2, 5, 0, 0))),
        ],
    );
    let a = assessed(&s, "dev6");
    assert!(!a.any_pending);
    assert_eq!(a.tier, Tier::Ready);
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("dev6", Kind::Serve)));
    assert!(d.need_reading.is_empty(), "no re-read");
}

#[test]
fn t31_r2m2_manual_switch_records_left_at() {
    let t = at(12, 0, 0);
    let mut m = SwapMemory::default();
    m.note_active_change(Some("A"), "B", t.timestamp(), ChangeKind::Manual);
    assert_eq!(m.left_at("A"), Some(t.timestamp()));
    let mut s = snap(
        t + Duration::seconds(10),
        "B",
        vec![
            acct("B", 10.0, 10.0, t),
            acct("A", 10.0, 50.0, t - Duration::seconds(30)),
        ],
    );
    s.memory = m;
    assert!(!assessed(&s, "A").post_leave_ok, "A's reading is pre-leave");
}

#[test]
fn t32_r3b1_token_adoption_is_not_an_active_change() {
    // Same-account adoption: nothing changes.
    let mut st = crate::store::State::default();
    st.swap_memory.insert(
        "claude".to_string(),
        SwapMemory {
            last_switch_at: Some(100),
            last_seen_active: Some("a".to_string()),
            ..Default::default()
        },
    );
    st.provider_accounts_mut("claude").active = Some("a".to_string());
    st.manual_picks
        .insert("claude".to_string(), "a".to_string());
    let before = st.swap_memory["claude"].clone();
    st.note_active_change("claude", Some("a"), "a", ChangeKind::Auto);
    assert_eq!(st.swap_memory["claude"], before);
    assert_eq!(st.manual_pick("claude"), Some("a"));
    // External: the active key changed with no note.
    let mut m = before.clone();
    let left = m.detect_external(Some("b"), 5_000);
    assert_eq!(left.as_deref(), Some("a"));
    assert_eq!(m.left_at("a"), Some(5_000));
    assert_eq!(m.last_switch_at, Some(5_000), "cooldown restarts");
    assert_eq!(m.last_seen_active.as_deref(), Some("b"));
    // A memory that never saw an active key just starts tracking.
    let mut fresh = SwapMemory::default();
    assert!(fresh.detect_external(Some("a"), 5_000).is_none());
    assert!(fresh.last_switch_at.is_none());
}

#[test]
fn t32b_external_change_clears_the_pick_under_the_lock() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let mut st = crate::store::State::default();
    let pa = crate::store::ProviderAccounts {
        active: Some("b".to_string()),
        ..Default::default()
    };
    st.providers.insert("codex".to_string(), pa);
    st.manual_picks.insert("codex".to_string(), "b".to_string());
    st.manual_pick_tier
        .insert("codex".to_string(), "draining".to_string());
    st.swap_memory.insert(
        "codex".to_string(),
        SwapMemory {
            last_seen_active: Some("a".to_string()),
            ..Default::default()
        },
    );
    st.save().unwrap();
    let now = Utc::now();
    let st = super::shell::begin_cycle("codex", now).unwrap();
    let m = &st.swap_memory["codex"];
    assert!(m.left_at("a").is_some());
    assert_eq!(m.last_switch_at, Some(now.timestamp()));
    assert!(!st.manual_picks.contains_key("codex"), "pick cleared");
    assert!(!st.manual_pick_tier.contains_key("codex"));
}

#[test]
fn t33_r2m2_memory_merge_keeps_cli_write() {
    let mut daemon = SwapMemory::default();
    daemon.left_at.insert("x".to_string(), 100);
    daemon.last_switch_at = Some(100);
    daemon.stuck_notified = true;
    let mut cli = SwapMemory::default();
    cli.left_at.insert("y".to_string(), 200);
    cli.left_at.insert("x".to_string(), 50);
    cli.last_switch_at = Some(200);
    daemon.merge_from(&cli);
    assert_eq!(daemon.left_at("x"), Some(100), "max per key");
    assert_eq!(daemon.left_at("y"), Some(200), "both entries survive");
    assert_eq!(daemon.last_switch_at, Some(200));
    assert!(daemon.stuck_notified, "the daemon's value");
    // Through the state lock: a CLI write between load and save survives.
    let _cfg = crate::store::ScopedConfigDir::new();
    let mut st = crate::store::State::default();
    st.note_active_change("claude", Some("cli-left"), "z", ChangeKind::Manual);
    st.save().unwrap();
    super::shell::update_memory("claude", |m| {
        m.left_at.insert("daemon-left".to_string(), 7);
    })
    .unwrap();
    let m = crate::store::State::load().unwrap().swap_memory["claude"].clone();
    assert!(m.left_at("cli-left").is_some());
    assert!(m.left_at("daemon-left").is_some());
}

#[test]
fn t34_r2m2_dual_write_manual_holds() {
    let _cfg = crate::store::ScopedConfigDir::new();
    let mut st = crate::store::State::default();
    let pa = crate::store::ProviderAccounts {
        active: Some("p@e.com".to_string()),
        ..Default::default()
    };
    st.providers.insert("codex".to_string(), pa);
    st.set_manual_pick("codex", Some("p@e.com"));
    st.set_manual_pick_tier("codex", Some("draining"));
    st.save().unwrap();
    super::shell::dual_write_hold("codex");
    let st = crate::store::State::load().unwrap();
    assert_eq!(
        st.manual_holds.get("codex").map(String::as_str),
        Some("p@e.com")
    );
    // After a toggle to the classic engine, v1 holds it.
    assert_eq!(st.manual_hold("codex"), Some("p@e.com"));
    // Settled Ready: no hold.
    let mut st = st;
    st.set_manual_pick_tier("codex", Some("ready"));
    st.save().unwrap();
    super::shell::dual_write_hold("codex");
    assert_eq!(
        crate::store::State::load().unwrap().manual_hold("codex"),
        None
    );
}

#[test]
fn t35_r2m4_budget_storm_guard() {
    let t0 = at(12, 0, 0).timestamp();
    let mut b = Budget::default();
    b.note_429(t0 - 30);
    assert_eq!(b.allow("x", t0, false, false, 0), Err(Defer::StormGuard));
    assert!(
        b.allow("x", t0, false, true, 0).is_ok(),
        "reset-pending exempt"
    );
    assert!(
        b.allow("x", t0 + 31, false, false, 0).is_ok(),
        "guard lapses"
    );
    // ≤ 3 requests per 60 s in total (active + verification).
    let mut b = Budget::default();
    b.note_request(t0);
    b.record_read("a", t0, false);
    b.record_read("b", t0, false);
    assert_eq!(b.allow("c", t0 + 1, false, true, 0), Err(Defer::PerMinute));
    assert_eq!(
        b.allow("act", t0 + 1, true, false, 0),
        Err(Defer::PerMinute)
    );
    // ≤ 2 verification reads per cycle, ≤ 20 per hour.
    let b2 = Budget::default();
    assert_eq!(b2.allow("x", t0, false, false, 2), Err(Defer::PerCycle));
    let mut b3 = Budget::default();
    for i in 0..20 {
        b3.record_read(&format!("k{i}"), t0 - 3000 + i * 150, false);
    }
    assert_eq!(b3.allow("y", t0, false, false, 0), Err(Defer::PerHour));

    // Through the read loop: an active Serve with one reset-pending candidate
    // and two pre-leave ones, right after a 429 — only the reset-pending one
    // is read.
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "act",
        vec![
            acct("act", 10.0, 100.0, now),
            acct("pend", 0.0, 100.0, at(5, 0, 0)).wreset(Some(now - Duration::minutes(1))),
            acct("pre1", 10.0, 10.0, at(9, 0, 0)),
            acct("pre2", 10.0, 10.0, at(9, 0, 0)),
        ],
    );
    s.memory
        .left_at
        .insert("pre1".to_string(), at(10, 0, 0).timestamp());
    s.memory
        .left_at
        .insert("pre2".to_string(), at(10, 0, 0).timestamp());
    let mut b = Budget::default();
    b.note_429(now.timestamp() - 10);
    let mut asked = Vec::new();
    let (_d, log) = decide_with_reads(&mut s, &mut b, &mut |k, _| {
        asked.push(k.to_string());
        ReadResult::Failed
    });
    assert_eq!(asked, vec!["pend".to_string()]);
    assert!(log
        .iter()
        .all(|r| r.key == "pend" || r.outcome == "defer:storm_guard"));
    assert!(b.requests_last_minute(now.timestamp()) <= PROVIDER_REQ_PER_MIN);
}

#[test]
fn urgent_verification_read_passes_the_per_minute_cap_only() {
    let t0 = at(12, 0, 0).timestamp();
    // The per-minute cap is full (active + two verification reads).
    let mut b = Budget::default();
    b.note_request(t0);
    b.record_read("a", t0, false);
    b.record_read("b", t0, false);
    assert_eq!(b.requests_last_minute(t0 + 1), PROVIDER_REQ_PER_MIN);
    // A verification read: deferred unless urgent.
    assert_eq!(
        b.allow_with("c", t0 + 1, false, false, 0, false),
        Err(Defer::PerMinute)
    );
    assert_eq!(b.allow("c", t0 + 1, false, false, 0), Err(Defer::PerMinute));
    assert!(b.allow_with("c", t0 + 1, false, false, 0, true).is_ok());
    // The active read keeps the cap either way.
    for urgent in [false, true] {
        assert_eq!(
            b.allow_with("act", t0 + 1, true, false, 0, urgent),
            Err(Defer::PerMinute),
            "urgent {urgent}"
        );
    }
    // Urgent still keeps the per-cycle, per-account, hourly and storm caps.
    assert_eq!(
        b.allow_with("c", t0 + 1, false, false, MAX_VERIFY_FETCHES, true),
        Err(Defer::PerCycle)
    );
    assert_eq!(
        b.allow_with("a", t0 + 1, false, false, 0, true),
        Err(Defer::PerAccount)
    );
    let mut h = Budget::default();
    for i in 0..VERIFY_PER_HOUR as i64 {
        h.record_read(&format!("k{i}"), t0 - 3000 + i * 150, false);
    }
    assert_eq!(
        h.allow_with("y", t0, false, false, 0, true),
        Err(Defer::PerHour)
    );
    b.note_429(t0);
    assert_eq!(
        b.allow_with("c", t0 + 1, false, false, 0, true),
        Err(Defer::StormGuard)
    );
}

#[test]
fn t36_r2b2_dev8_1752_skip_to_100_with_pick() {
    let others = |now: DateTime<Utc>| {
        let _ = now;
        vec![
            acct("dev4", 47.0, 100.0, at(17, 28, 31)),
            acct("dev6", 0.0, 100.0, at(17, 0, 0)).wreset(Some(ymd(10, 26, 4, 59, 59))),
            acct("dev7", 0.0, 100.0, at(17, 0, 0)).wreset(Some(ymd(10, 26, 7, 59, 59))),
        ]
    };
    let mut v = vec![acct("dev8", 70.0, 98.0, at(17, 52, 43)).wreset(Some(ymd(10, 26, 21, 0, 0)))];
    v.extend(others(at(17, 52, 50)));
    let mut s = snap(at(17, 52, 50), "dev8", v);
    s.manual = pick("dev8", at(17, 30, 55), Tier::Ready);
    let d = decide(&s);
    assert_eq!(d.reason, Reason::Draining, "{d:?}");
    assert!(d.stuck);
    assert!(d.need_reading.is_empty(), "0 verification reads");
    // 17:55:46 Real 100: the pick no longer prevents preparing an earlier reset.
    s.now = at(17, 55, 50);
    s.accounts[0] = acct("dev8", 76.0, 100.0, at(17, 55, 46)).wreset(Some(ymd(10, 26, 21, 0, 0)));
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("dev6", Kind::Prepare)), "{d:?}");
    assert!(d.need_reading.is_empty(), "0 dev8 fetches afterwards");
}

// --- v3.1 round-3 table tests --------------------------------------------------

#[test]
fn t37_r3b3_claimed_reset_starts_new_epoch() {
    let now = at(12, 0, 0);
    let reset = ymd(11, 1, 3, 0, 0);
    let mut s = snap(
        now,
        "act",
        vec![
            acct("act", 10.0, 100.0, now - Duration::seconds(10)),
            acct("dev8", 0.0, 0.0, now - Duration::seconds(10)).wreset(Some(reset)),
        ],
    );
    let l = latch(
        WindowId::Weekly,
        Some(reset),
        100.0,
        now - Duration::hours(1),
    );
    s.memory.latch_trigger("dev8", l.clone());
    s.memory.latch_drained("dev8", l);
    let a = assessed(&s, "dev8");
    assert!(!a.blocked);
    assert!(!a.trigger_latched && !a.drained_latched, "latches void");
    assert_eq!(a.tier, Tier::Ready);
    // As the active account: no Serve away.
    s.active = "dev8".to_string();
    let d = decide(&s);
    assert!(switched(&d).is_none(), "{d:?}");
}

#[test]
fn t38_r3b2_pick_on_blocked_dev8_stays_until_its_reset() {
    // The user picked dev8 while it was used up: a held pick. Another
    // account reset meanwhile, but the pick is the user's choice and stays
    // (1.3.0; before, the engine read dev6 and served the user away).
    let now = ymd(10, 26, 5, 0, 5);
    let mut s = snap(
        now,
        "dev8",
        vec![
            acct("dev8", 50.0, 100.0, at(21, 0, 0)).wreset(Some(ymd(10, 26, 21, 0, 0))),
            acct("dev6", 0.0, 100.0, at(22, 0, 0)).wreset(Some(ymd(10, 26, 4, 59, 59))),
        ],
    );
    s.manual = pick("dev8", at(21, 0, 0), Tier::Blocked);
    let mut b = Budget::default();
    let mut asked = Vec::new();
    let (d, _) = decide_with_reads(&mut s, &mut b, &mut |k, _| {
        asked.push(k.to_string());
        ReadResult::Ok(Box::new(acct(k, 0.0, 0.0, now)))
    });
    assert!(
        asked.is_empty(),
        "a held pick needs no candidate reads: {asked:?}"
    );
    assert!(switched(&d).is_none(), "{d:?}");
    assert_eq!(d.reason, Reason::ManualHold, "{d:?}");
}

#[test]
fn t39_r3m1_projection_never_drains() {
    let now = at(12, 0, 0);
    let act = || {
        acct("act", 20.0, 93.0, now - Duration::minutes(10))
            .rate(1.0, 0.47)
            .peak(2.0, 1.0)
            .backoff()
    };
    let s = snap(
        now,
        "act",
        vec![act(), acct("drn", 10.0, 97.0, now - Duration::seconds(30))],
    );
    assert!(assessed(&s, "act").max_proj().unwrap() >= 99.0);
    let d = decide(&s);
    assert!(switched(&d).is_none(), "no Drain on a projection: {d:?}");
    let s = snap(
        now,
        "act",
        vec![
            act(),
            acct("drn", 10.0, 97.0, now - Duration::seconds(30)),
            acct("rdy", 10.0, 10.0, now - Duration::seconds(30)),
        ],
    );
    assert_eq!(switched(&decide(&s)), Some(("rdy", Kind::Trigger)));
}

// --- invariants and v2 counterparts of flipped v1 tests (§8.4) ----------------

#[test]
fn a_429_near_the_trigger_moves_nobody() {
    // Flip of `a_429_near_the_trigger_does_not_move_a_manual_pick` (and of
    // `first_429_near_trigger_swaps_immediately_even_after_a_recent_swap`):
    // a 429 changes only reading age.
    let now = at(12, 0, 0);
    for manual in [None, pick("act", now - Duration::hours(1), Tier::Ready)] {
        let mut s = snap(
            now,
            "act",
            vec![
                acct("act", 20.0, 93.0, now - Duration::seconds(40)).backoff(),
                acct("tgt", 10.0, 10.0, now - Duration::seconds(30)),
            ],
        );
        s.manual = manual;
        s.memory.last_switch_at = Some((now - Duration::minutes(1)).timestamp());
        assert!(switched(&decide(&s)).is_none());
    }
}

#[test]
fn banded_account_that_resets_soonest_is_used_in_drain_mode() {
    // Flip of `reactive_swap_drains_a_banded_account_that_resets_soonest`: a
    // banded account (too close to the trigger to be Ready) is used by the
    // drain exit once the active account is about to run out.
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 20.0, 99.8, now - Duration::seconds(30)),
            acct("banded", 20.0, 93.0, now - Duration::seconds(30))
                .wreset(Some(now + Duration::hours(3))),
        ],
    );
    assert_eq!(assessed(&s, "banded").tier, Tier::Draining);
    assert_eq!(switched(&decide(&s)), Some(("banded", Kind::Drain)));
}

#[test]
fn no_proactive_swap_without_a_reset_inside_the_horizon() {
    // Flips of `choose_swap_target_proactive_swap_beyond_headroom_margin` and
    // `proactive_flip_back_needs_a_full_margin_when_the_active_reset_is_unknown`.
    let now = at(12, 0, 0);
    let roomy = |reset: Option<DateTime<Utc>>| {
        acct("cand", 5.0, 5.0, now - Duration::seconds(30)).wreset(reset)
    };
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 60.0, 60.0, now - Duration::seconds(30)),
            roomy(Some(now + Duration::days(2))),
        ],
    );
    assert!(
        switched(&decide(&s)).is_none(),
        "far more headroom is not a reason"
    );
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 60.0, 60.0, now - Duration::seconds(30)).wreset(None),
            roomy(Some(now + Duration::hours(1))),
        ],
    );
    assert!(
        switched(&decide(&s)).is_none(),
        "unknown active reset: no flip"
    );
}

#[test]
fn a_post_leave_reading_allows_returning() {
    // Flip of `choose_swap_target_excludes_recently_left_account`.
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "act",
        vec![
            acct("act", 20.0, 96.0, now - Duration::seconds(30)),
            acct("left", 10.0, 10.0, now - Duration::seconds(30)),
        ],
    );
    s.memory
        .left_at
        .insert("left".to_string(), (now - Duration::minutes(5)).timestamp());
    s.memory.last_switch_at = Some((now - Duration::minutes(5)).timestamp());
    assert_eq!(switched(&decide(&s)), Some(("left", Kind::Trigger)));
}

#[test]
fn hold_lets_go_exactly_at_100_on_a_real_reading() {
    let now = at(12, 0, 0);
    let mk = |w: f64| {
        let mut s = snap(
            now,
            "held",
            vec![
                acct("held", 20.0, w, now - Duration::seconds(20)),
                acct("tgt", 10.0, 10.0, now - Duration::seconds(30)),
            ],
        );
        s.manual = pick("held", now - Duration::hours(1), Tier::Draining);
        s
    };
    assert_eq!(decide(&mk(98.0)).reason, Reason::ManualHold);
    assert_eq!(decide(&mk(99.0)).reason, Reason::ManualHold);
    assert_eq!(decide(&mk(99.9)).reason, Reason::ManualHold);
    assert_eq!(switched(&decide(&mk(100.0))), Some(("tgt", Kind::Serve)));
}

#[test]
fn reset_clock_alone_never_clears_a_target_but_a_reading_at_the_reset_does() {
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "act",
        vec![
            acct("act", 20.0, 100.0, now - Duration::seconds(20)),
            acct("c", 0.0, 100.0, at(6, 0, 0)).wreset(Some(now - Duration::minutes(2))),
        ],
    );
    let d = decide(&s);
    assert!(switched(&d).is_none());
    assert_eq!(d.need_reading, vec!["c".to_string()]);
    s.accounts[1] = acct("c", 0.0, 0.0, now).wreset(Some(now + Duration::days(7)));
    assert_eq!(switched(&decide(&s)), Some(("c", Kind::Serve)));
}

#[test]
fn credits_are_used_only_when_on_and_every_plan_is_blocked() {
    let now = at(12, 0, 0);
    let fleet = |use_credits: bool, roomy: bool| {
        let mut v = vec![
            acct("act", 10.0, 100.0, now - Duration::seconds(20)),
            acct("rich", 10.0, 100.0, now - Duration::seconds(20)).credits(90_000),
        ];
        if roomy {
            v.push(acct("plan", 10.0, 50.0, now - Duration::seconds(20)));
        }
        let mut s = snap(now, "act", v);
        s.policy.use_credits = use_credits;
        s
    };
    assert!(
        switched(&decide(&fleet(false, false))).is_none(),
        "credits off"
    );
    assert_eq!(
        switched(&decide(&fleet(true, false))),
        Some(("rich", Kind::Credits))
    );
    assert_eq!(
        switched(&decide(&fleet(true, true))),
        Some(("plan", Kind::Serve)),
        "plan room beats credits"
    );
    // On credits: never prepared away onto a blocked account.
    let mut s = snap(
        now,
        "act",
        vec![
            acct("act", 10.0, 100.0, now - Duration::seconds(20))
                .credits(90_000)
                .wreset(Some(now + Duration::days(5))),
            acct("soon", 10.0, 100.0, now - Duration::seconds(20))
                .wreset(Some(now + Duration::hours(1))),
        ],
    );
    s.policy.use_credits = true;
    let d = decide(&s);
    assert_eq!(d.reason, Reason::OnCredits);
}

#[test]
fn serve_and_drain_latches_bound_churn() {
    // I4: an account left by Drain is not a drain target again in its epoch,
    // but the latch yields to I1 when every other account is blocked.
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "act",
        vec![
            acct("act", 20.0, 98.0, now - Duration::seconds(20)),
            acct("prev", 10.0, 94.0, now - Duration::seconds(20)),
        ],
    );
    s.memory.latch_drained(
        "prev",
        latch(
            WindowId::Weekly,
            Some(far()),
            94.0,
            now - Duration::hours(1),
        ),
    );
    let d = decide(&s);
    assert!(switched(&d).is_none(), "drained-latched: no drain target");
    s.accounts[0] = acct("act", 20.0, 100.0, now - Duration::seconds(20));
    assert_eq!(
        switched(&decide(&s)),
        Some(("prev", Kind::Serve)),
        "the latch yields to I1"
    );
}

#[test]
fn disabled_or_env_override_stays() {
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "act",
        vec![acct("act", 20.0, 100.0, now), acct("c", 10.0, 10.0, now)],
    );
    s.policy = Policy::new(101.0, 101.0);
    assert_eq!(decide(&s).reason, Reason::Disabled);
    s.policy = Policy::new(95.0, 95.0);
    s.policy.env_override = true;
    assert_eq!(decide(&s).reason, Reason::Disabled);
}

#[test]
fn trigger_of_exactly_100_still_serves_off_a_full_account() {
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "act",
        vec![acct("act", 20.0, 100.0, now), acct("c", 10.0, 10.0, now)],
    );
    s.policy = Policy::new(100.0, 100.0);
    assert_eq!(switched(&decide(&s)), Some(("c", Kind::Serve)));
}

#[test]
fn urgency_and_next_check_feed_the_cadence() {
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 20.0, 92.0, now - Duration::seconds(20)).rate(1.0, 0.5),
            acct("c", 10.0, 10.0, now - Duration::seconds(20)),
        ],
    );
    let d = decide(&s);
    assert_eq!(d.urgency, Urgency::Band);
    let next = d.next_check_at.unwrap();
    assert!(next > now && next < now + Duration::minutes(10), "{next}");
    let s = snap(now, "act", vec![acct("act", 20.0, 40.0, now)]);
    assert_eq!(decide(&s).urgency, Urgency::Calm);
}

// --- binding display (§4) ----------------------------------------------------

fn display(s: f64, w: f64, rs: Option<f64>, rw: Option<f64>) -> AccountIn {
    let now = at(17, 16, 0);
    let mut a = acct("d", s, w, now);
    a.rate = AccountRate {
        session: rs,
        weekly: rw,
        ..Default::default()
    };
    a
}

#[test]
fn binding_1716_dev4_shows_weekly() {
    let b = binding_window(&display(29.0, 96.0, Some(1.8), Some(0.47)), at(17, 16, 0)).unwrap();
    assert_eq!(b.window, WindowId::Weekly);
    assert_eq!(b.pct, 96.0);
}

#[test]
fn binding_1630_dev8_weekly_binds_first() {
    let b = binding_window(&display(12.0, 83.0, Some(0.71), Some(0.18)), at(17, 16, 0)).unwrap();
    // 124 min (session) vs 94 min (weekly).
    assert_eq!(b.window, WindowId::Weekly);
    assert!((b.time_to_block.unwrap() - 17.0 / 0.18).abs() < 1e-6);
}

#[test]
fn binding_session_reset_in_10_min_does_not_bind() {
    let now = at(17, 16, 0);
    let a = display(95.0, 50.0, Some(0.2), Some(0.1)).sreset(Some(now + Duration::minutes(10)));
    assert_eq!(binding_window(&a, now).unwrap().window, WindowId::Weekly);
}

#[test]
fn binding_no_rate_uses_the_higher_pct() {
    let now = at(17, 16, 0);
    assert_eq!(
        binding_window(&display(70.0, 40.0, None, None), now)
            .unwrap()
            .window,
        WindowId::Session
    );
    assert_eq!(
        binding_window(&display(30.0, 40.0, None, None), now)
            .unwrap()
            .window,
        WindowId::Weekly
    );
}

#[test]
fn binding_reset_pending_window_is_skipped() {
    let now = at(17, 16, 0);
    let a = display(99.0, 40.0, None, None).sreset(Some(now - Duration::minutes(1)));
    assert_eq!(binding_window(&a, now).unwrap().window, WindowId::Weekly);
}

#[test]
fn binding_hysteresis_does_not_flicker_within_the_margin() {
    let t0 = at(17, 0, 0);
    // Session 100 min vs weekly ~95–105 min, alternating.
    let mut shown = BindingShown::update(
        None,
        &display(0.0, 0.0, Some(1.0), Some(1.0)),
        t0,
        used_up_at(95.0),
    );
    let first = shown.unwrap().window;
    for i in 1..10 {
        let t = t0 + Duration::seconds(30 * i);
        let w: f64 = if i % 2 == 0 { 5.0 } else { -5.0 };
        // weekly time to block = (100 − (w)) / 1.0 vs session 100.
        let a = display(
            0.0,
            w.max(0.0),
            Some(1.0),
            Some(if w < 0.0 { 0.95 } else { 1.0 }),
        );
        shown = BindingShown::update(shown, &a, t, used_up_at(95.0));
        assert_eq!(shown.unwrap().window, first, "flickered at step {i}");
    }
    // A decisive lead after the dwell switches.
    let a = display(0.0, 60.0, Some(1.0), Some(1.0));
    let later =
        BindingShown::update(shown, &a, t0 + Duration::minutes(6), used_up_at(95.0)).unwrap();
    assert_eq!(later.window, WindowId::Weekly);
}

#[test]
fn binding_override_at_the_trigger_skips_the_dwell() {
    let t0 = at(17, 0, 0);
    let shown = BindingShown::update(None, &display(70.0, 50.0, None, None), t0, used_up_at(95.0));
    assert_eq!(shown.unwrap().window, WindowId::Session);
    let a = display(70.0, 96.0, None, None);
    let next =
        BindingShown::update(shown, &a, t0 + Duration::seconds(10), used_up_at(95.0)).unwrap();
    assert_eq!(next.window, WindowId::Weekly, "96%w at once");
}

#[test]
fn binding_codex_weekly_only() {
    let now = at(17, 16, 0);
    let mut a = display(0.0, 1.0, None, None);
    a.session = None;
    let b = binding_window(&a, now).unwrap();
    assert_eq!(b.window, WindowId::Weekly);
    assert_eq!(b.pct, 1.0);
}

#[test]
fn time_to_never_nans() {
    assert_eq!(time_to(50.0, 95.0, 0.0), f64::INFINITY);
    assert_eq!(time_to(96.0, 95.0, 0.0), 0.0);
    assert_eq!(time_to(f64::NAN, 95.0, 1.0), 0.0);
    assert_eq!(time_to(90.0, 95.0, f64::NAN), f64::INFINITY);
    assert!((time_to(90.0, 95.0, 0.5) - 10.0).abs() < 1e-12);
}

// --- review fixes (0.12.2 review round) ------------------------------------

#[test]
fn rf1_blocked_active_with_credits_serves_before_staying_on_credits() {
    // I1 over I7: an account at 100% with credits must still Serve onto a
    // servable plan account (97% weekly, left long ago, 8 min of runway).
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "act",
        vec![
            acct("act", 10.0, 100.0, now - Duration::seconds(20)).credits(90_000),
            acct("p97", 10.0, 97.0, now - Duration::minutes(40)).failed_read(),
        ],
    );
    s.policy.use_credits = true;
    s.memory
        .left_at
        .insert("p97".to_string(), (now - Duration::hours(3)).timestamp());
    let d = decide(&s);
    assert!(matches!(switched(&d), Some(("p97", _))), "{d:?}");
    assert_eq!(d.urgency, Urgency::Blocked, "credits polls like Blocked");
    // Nothing servable: stays on credits (never prepared away).
    s.accounts[1] = acct("p97", 10.0, 100.0, now - Duration::minutes(40))
        .wreset(Some(now + Duration::hours(1)));
    let d = decide(&s);
    assert_eq!(d.reason, Reason::OnCredits, "{d:?}");
    assert_eq!(d.urgency, Urgency::Blocked);
}

#[test]
fn rf2_flat_weekly_at_the_trigger_beats_a_slow_rated_session() {
    // Session 10→12 over 30 min (0.067/min), weekly flat at 97 → `97%w`.
    let now = at(17, 16, 0);
    let a = display(12.0, 97.0, Some(2.0 / 30.0), Some(0.0)).sreset(None);
    let b = super::runway::binding_window_at(&a, now, used_up_at(95.0)).unwrap();
    assert_eq!(b.window, WindowId::Weekly);
    // A no-rate window with the higher pct beats a slow rated one.
    let a = display(12.0, 90.0, Some(2.0 / 30.0), None).sreset(None);
    assert_eq!(
        super::runway::binding_window_at(&a, now, used_up_at(95.0))
            .unwrap()
            .window,
        WindowId::Weekly
    );
}

#[test]
fn rf2_spec_70_96_shows_weekly_at_once_and_keeps_it() {
    let t0 = at(17, 0, 0);
    let shown = BindingShown::update(
        None,
        &display(70.0, 50.0, Some(1.0), Some(0.1)),
        t0,
        used_up_at(95.0),
    );
    assert_eq!(shown.unwrap().window, WindowId::Session);
    let a = display(70.0, 96.0, Some(1.0), Some(0.1));
    let next = BindingShown::update(shown, &a, t0 + Duration::seconds(10), used_up_at(95.0));
    assert_eq!(next.unwrap().window, WindowId::Weekly, "96%w immediately");
    // Never switch away from a window at the trigger, even after the dwell
    // and with a faster session.
    let fast = display(80.0, 96.0, Some(3.0), Some(0.1));
    let later = BindingShown::update(next, &fast, t0 + Duration::minutes(10), used_up_at(95.0));
    assert_eq!(later.unwrap().window, WindowId::Weekly);
}

#[test]
fn rf3_draining_active_reads_reset_pending_accounts() {
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 20.0, 96.0, now - Duration::seconds(20)),
            acct("pend", 0.0, 100.0, at(6, 0, 0)).wreset(Some(now - Duration::minutes(2))),
        ],
    );
    let d = decide(&s);
    assert_eq!(d.action, Action::NeedReading, "{d:?}");
    assert_eq!(d.need_reading, vec!["pend".to_string()]);
}

#[test]
fn rf4_budget_ignores_entries_from_the_future() {
    // A backward clock jump leaves timestamps "in the future": they must not
    // hold reads off.
    let t0 = at(12, 0, 0).timestamp();
    let mut b = Budget::default();
    for k in ["a", "b", "c"] {
        b.record_read(k, t0 + 600, false);
    }
    b.note_429(t0 + 600);
    assert_eq!(b.requests_last_minute(t0), 0);
    assert_eq!(b.verify_reads_last_hour(t0), 0);
    assert!(
        b.allow("a", t0, false, false, 0).is_ok(),
        "{:?}",
        b.allow("a", t0, false, false, 0)
    );
}

#[test]
fn rf5_stuck_notice_rearms_only_on_a_real_tier_change() {
    use super::shell::stuck_update;
    let now = at(12, 0, 0);
    let fleet = |w: f64, read: DateTime<Utc>, backoff: bool| {
        let mut a = acct("act", 20.0, w, read).rate(1.0, 1.0);
        a.in_backoff = backoff;
        snap(now, "act", vec![a])
    };
    let mut m = SwapMemory::default();
    let mut notices = 0;
    // Draining by drift (stuck) → a 429 streak makes it Stale under the band
    // → active_unknown → a Real reading at 95: Draining again.
    for (w, read, backoff) in [
        (89.0, now - Duration::minutes(6), false),
        (89.0, now - Duration::minutes(11), true),
        (89.0, now - Duration::minutes(12), true),
        (95.0, now - Duration::seconds(20), false),
    ] {
        let mut s = fleet(w, read, backoff);
        s.memory = m.clone();
        let d = decide(&s);
        assert!(
            matches!(d.reason, Reason::Draining | Reason::ActiveUnknown),
            "{d:?}"
        );
        if stuck_update(&mut m, &d, "act") {
            notices += 1;
        }
    }
    assert_eq!(notices, 1, "one notice for one stuck episode");
    // A Real Ready reading re-arms it.
    let mut s = snap(now, "act", vec![acct("act", 20.0, 50.0, now)]);
    s.memory = m.clone();
    assert!(!stuck_update(&mut m, &decide(&s), "act"));
    assert!(!m.stuck_notified);
}

#[test]
fn blocked_manual_pick_prepares_only_when_not_picked_used_up() {
    let now = at(12, 0, 0);
    let mk = |settled| {
        let mut s = snap(
            now,
            "dev8",
            vec![
                acct("dev8", 100.0, 27.0, now).sreset(Some(now + Duration::hours(4))),
                acct("dev4", 100.0, 54.0, now - Duration::minutes(30))
                    .sreset(Some(now + Duration::hours(2))),
            ],
        );
        s.manual = pick("dev8", now - Duration::hours(1), settled);
        s
    };
    // Picked with room (settled Ready or Draining) and run out since:
    // prepared like any other account, behind the cooldown.
    for settled in [Tier::Ready, Tier::Draining] {
        let mut s = mk(settled);
        let d = decide(&s);
        assert_eq!(switched(&d), Some(("dev4", Kind::Prepare)), "{d:?}");
        s.memory.last_switch_at = Some(now.timestamp());
        let d = decide(&s);
        assert_eq!(d.reason, Reason::Cooldown, "{d:?}");
        assert!(switched(&d).is_none());
        s.memory.last_switch_at = None;
        s.accounts.swap(0, 1);
        s.active = "dev4".to_string();
        s.manual = pick("dev4", now - Duration::hours(1), settled);
        assert!(
            switched(&decide(&s)).is_none(),
            "never prepare to a later reset"
        );
    }
    // Picked while already used up: the user's choice stays until it resets.
    let d = decide(&mk(Tier::Blocked));
    assert!(switched(&d).is_none(), "{d:?}");
    assert_eq!(d.reason, Reason::ManualHold, "{d:?}");
}

#[test]
fn stuck_notice_names_the_soonest_unlock_not_the_soonest_weekly_reset() {
    let now = at(12, 0, 0);
    // Both session-blocked, weekly has room and resets days out.
    let s = snap(
        now,
        "a",
        vec![
            acct("a", 100.0, 40.0, now).sreset(Some(now + Duration::hours(1))),
            acct("b", 100.0, 70.0, now).sreset(Some(now + Duration::hours(3))),
        ],
    );
    let soonest = super::shell::soonest_unlock(&assess_all(&s), now);
    assert_eq!(soonest, Some(now + Duration::hours(1)));
    // A block whose reset already passed is not "soonest".
    assert_eq!(
        super::shell::soonest_unlock(&assess_all(&s), now + Duration::hours(2)),
        Some(now + Duration::hours(3))
    );
}

#[test]
fn stale_stuck_decision_never_touches_the_new_actives_memory() {
    use super::shell::stuck_update;
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "a",
        vec![
            acct("a", 100.0, 100.0, now).sreset(Some(now + Duration::hours(1))),
            acct("b", 100.0, 100.0, now).sreset(Some(now + Duration::hours(2))),
        ],
    );
    let d = decide(&s);
    assert!(d.stuck, "{d:?}");
    // A concurrent manual switch moved the memory on to "b".
    let mut m = SwapMemory {
        last_seen_active: Some("b".to_string()),
        ..Default::default()
    };
    assert!(!stuck_update(&mut m, &d, "a"));
    assert!(!m.stuck_notified && m.real_tier.is_none() && m.draining.is_none());
    // The matching active still arms and fires as before.
    m.last_seen_active = Some("a".to_string());
    assert!(stuck_update(&mut m, &d, "a"));
}

#[test]
fn a_pick_set_after_the_cycle_began_is_detected() {
    use crate::store::State;
    let mut before = State::default();
    before.provider_accounts_mut("claude").active = Some("a@x.io".to_string());
    let mut after = before.clone();
    assert!(!super::shell::pick_changed(&before, &after, "claude"));
    after.set_manual_pick("claude", Some("a@x.io"));
    assert!(super::shell::pick_changed(&before, &after, "claude"));
}

#[test]
fn a_missing_pct_is_shown_as_a_dash_not_zero() {
    assert_eq!(super::shell::fmt_pct(None), "—");
    assert_eq!(super::shell::fmt_pct(Some(41.6)), "42%");
}

#[test]
fn credits_in_different_non_dominant_units_are_not_ranked_by_raw_minor_units() {
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "x",
        vec![
            acct("x", 100.0, 100.0, now),
            acct("b", 100.0, 100.0, now),
            acct("c", 100.0, 100.0, now),
        ],
    );
    let mut v = assess_all(&s);
    for a in v.iter_mut() {
        a.tier = Tier::Credits;
    }
    v[1].credits = Money::new(5_000, 2, "EUR");
    v[2].credits = Money::new(100_000, 0, "JPY");
    // Neither is the dominant unit ("USD"): group by unit, not raw amount.
    let order = |a: &Assessed, b: &Assessed| rank_cmp(a, b, Some("USD"));
    // EUR sorts before JPY by unit name regardless of the raw minor amounts.
    assert_eq!(order(&v[1], &v[2]), std::cmp::Ordering::Less);
    assert_eq!(order(&v[2], &v[1]), std::cmp::Ordering::Greater);
}

#[test]
fn credits_rank_richest_first_within_the_dominant_unit_and_ahead_of_other_units() {
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "x",
        vec![
            acct("x", 100.0, 100.0, now),
            acct("b", 100.0, 100.0, now),
            acct("c", 100.0, 100.0, now),
        ],
    );
    let mut v = assess_all(&s);
    for a in v.iter_mut() {
        a.tier = Tier::Credits;
    }
    let usd = Some("USD");
    let order = |a: &Assessed, b: &Assessed| rank_cmp(a, b, usd);

    // Same unit: the larger balance sorts first.
    v[0].credits = Money::new(1_000, 2, "USD");
    v[1].credits = Money::new(9_000, 2, "USD");
    assert_eq!(order(&v[1], &v[0]), std::cmp::Ordering::Less);
    assert_eq!(order(&v[0], &v[1]), std::cmp::Ordering::Greater);

    // The dominant unit sorts ahead of another unit, however large the
    // foreign raw amount is.
    v[2].credits = Money::new(99_999_999, 2, "EUR");
    assert_eq!(order(&v[0], &v[2]), std::cmp::Ordering::Less);
    assert_eq!(order(&v[2], &v[0]), std::cmp::Ordering::Greater);
}

#[test]
fn blind_projection_only_applies_to_windows_that_were_in_the_band() {
    let read = at(12, 0, 0);
    let now = read + Duration::minutes(4);
    // Weekly 94 (in band, binding is irrelevant); session 85 is outside the
    // band and must not get a projection that could cross the limit.
    let s = snap(now, "act", vec![acct("act", 85.0, 94.0, read).backoff()]);
    let act = assess_all(&s).into_iter().find(|a| a.is_active).unwrap();
    let sess = act
        .windows
        .iter()
        .find(|w| w.id == WindowId::Session)
        .unwrap();
    assert!(sess.proj.is_none(), "{sess:?}");
}

#[test]
fn an_absurd_negative_pct_does_not_panic_the_next_check() {
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 20.0, -1.0e300, now).rate(1.0, 1.0).wreset(None),
            acct("b", 10.0, 10.0, now),
        ],
    );
    let _ = decide(&s);
}

#[test]
fn stuck_notice_falls_back_to_the_earliest_window_reset_when_nothing_is_blocked() {
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "a",
        vec![
            acct("a", 50.0, 50.0, now).sreset(Some(now + Duration::hours(2))),
            acct("b", 60.0, 60.0, now).sreset(Some(now + Duration::hours(1))),
        ],
    );
    let v = assess_all(&s);
    assert!(v.iter().all(|a| a.blocked_until.is_none()));
    assert_eq!(
        super::shell::soonest_unlock(&v, now),
        Some(now + Duration::hours(1))
    );
}

#[test]
fn stuck_notice_stays_unknown_when_a_blocked_account_has_no_known_unlock() {
    let now = at(12, 0, 0);
    // Session maxed with no reset time: blocked indefinitely. Its weekly
    // window resets in 1h, but nothing unlocks then.
    let s = snap(
        now,
        "a",
        vec![acct("a", 100.0, 40.0, now)
            .sreset(None)
            .wreset(Some(now + Duration::hours(1)))],
    );
    let v = assess_all(&s);
    assert!(v.iter().any(|a| a.blocked));
    assert_eq!(super::shell::soonest_unlock(&v, now), None);
}

#[test]
fn prune_clamps_future_timestamps_to_now() {
    let now = Utc.with_ymd_and_hms(2026, 11, 3, 12, 0, 0).unwrap();
    let nt = now.timestamp();
    let future = nt + 90 * 86_400;
    let mut m = SwapMemory::default();
    m.left_at.insert("b@e.com".into(), future);
    m.left_at.insert("c@e.com".into(), nt + 30); // within slack: untouched
    m.last_switch_at = Some(future);
    m.trigger_left.insert(
        "b@e.com".into(),
        Latch {
            window: WindowId::Session,
            resets_at: None,
            pct: 95.0,
            at: future,
        },
    );
    m.prune(now);
    assert_eq!(m.left_at("b@e.com"), Some(nt));
    assert_eq!(m.left_at("c@e.com"), Some(nt + 30));
    assert_eq!(m.last_switch_at, Some(nt));
    assert_eq!(m.trigger_latch("b@e.com").map(|l| l.at), Some(nt));
}

#[test]
fn failed_switch_notifies_once_per_target_and_kind() {
    use super::shell::should_notify_failure as notify;
    let mut last = None;
    assert!(notify(&mut last, "B@e.com", "auth"));
    assert!(!notify(&mut last, "b@e.com", "auth"), "same episode");
    assert!(notify(&mut last, "b@e.com", "client-handoff"), "new kind");
    assert!(notify(&mut last, "c@e.com", "client-handoff"), "new target");
    last = None; // a success clears it
    assert!(notify(&mut last, "c@e.com", "client-handoff"));
}

#[test]
fn stay_cycle_ends_the_failure_episode() {
    use super::shell::{clear_failure_on_stay, should_notify_failure as notify};
    let mut last = None;
    assert!(notify(&mut last, "b@e.com", "auth"));
    let sw = Action::Switch {
        to: "b@e.com".into(),
        kind: Kind::Trigger,
    };
    clear_failure_on_stay(&mut last, &sw);
    assert!(
        !notify(&mut last, "b@e.com", "auth"),
        "still the same episode"
    );
    clear_failure_on_stay(&mut last, &Action::Stay);
    assert!(
        notify(&mut last, "b@e.com", "auth"),
        "a new episode notifies"
    );
}

#[test]
fn failure_kind_classifies_causes() {
    let k = |s: &str| super::shell::failure_kind(&anyhow::anyhow!("{s}"), "b@e.com");
    assert_eq!(k("keychain write denied"), "credential-write");
    assert_eq!(
        k("client has no supported graceful handoff"),
        "client-handoff"
    );
    assert_eq!(k("refresh failed"), "auth");
    assert_eq!(k("boom"), "other");
}

// --- audit round 3 (B3) ----------------------------------------------------

#[test]
fn r3_display_switches_off_an_over_trigger_window_when_the_other_is_higher() {
    // Session shown at 96 (over the 95 trigger); weekly climbs to 99.4 and
    // then 100: the tray must show the weekly window (§4 override).
    let now = at(17, 16, 0);
    let prev = Some(BindingShown {
        window: WindowId::Session,
        since: now - Duration::minutes(1),
    });
    for w in [99.4, 100.0] {
        let a = display(96.0, w, Some(0.1), Some(0.01));
        let next = BindingShown::update(prev, &a, now, used_up_at(95.0)).unwrap();
        assert_eq!(next.window, WindowId::Weekly, "weekly {w}");
    }
    // Both over the trigger, the shown one still higher: keep it.
    let a = display(98.0, 96.0, Some(0.1), Some(0.01));
    let next = BindingShown::update(prev, &a, now, used_up_at(95.0)).unwrap();
    assert_eq!(next.window, WindowId::Session);
}

#[test]
fn r3_binding_time_to_block_is_none_for_a_non_binding_window() {
    let now = at(17, 16, 0);
    // Neither window binds: session resets in 1 h (ttb 250 min), weekly in
    // 2 days (ttb ~4.9 days).
    let a = display(50.0, 30.0, Some(0.2), Some(0.01))
        .sreset(Some(now + Duration::minutes(60)))
        .wreset(Some(now + Duration::days(2)));
    let b = super::runway::binding_window_at(&a, now, used_up_at(95.0)).unwrap();
    assert_eq!(b.window, WindowId::Session);
    assert_eq!(b.time_to_block, None, "{b:?}");
    // Near used up but resetting before it could block (0.5 pt at 0.01/min
    // is 50 min; the reset is in 30).
    let a = display(99.5, 10.0, Some(0.01), Some(0.0)).sreset(Some(now + Duration::minutes(30)));
    let b = binding_window(&a, now).unwrap();
    assert_eq!(b.window, WindowId::Session);
    assert_eq!(b.time_to_block, None, "{b:?}");
}

#[test]
fn r3_trigger_latch_keys_on_the_binding_window_not_a_resetting_one() {
    // Session 96 resets in 1 min (non-binding: ~1.6 min to 98); weekly 96 binds and drives
    // the leave: the latch must last until the weekly reset.
    let now = at(12, 0, 0);
    let s = snap(
        now,
        "act",
        vec![acct("act", 96.0, 96.0, now - Duration::seconds(20))
            .sreset(Some(now + Duration::minutes(1)))],
    );
    let a = assessed(&s, "act");
    let ses = a
        .windows
        .iter()
        .find(|w| w.id == WindowId::Session)
        .unwrap();
    assert!(!ses.binds, "precondition: the session resets first");
    assert_eq!(a.binding_window().unwrap().id, WindowId::Weekly);
    let l = a.latch(now).unwrap();
    assert_eq!(l.window, WindowId::Weekly);
    assert_eq!(l.resets_at, Some(far().timestamp()));
}

#[test]
fn r3_a_future_fetched_at_is_not_a_fresh_verified_reading() {
    // Read while the clock was 3 h ahead, then corrected.
    let now = at(12, 0, 0);
    let future = now + Duration::hours(3);
    let s = snap(
        now,
        "act",
        vec![
            acct("act", 92.0, 10.0, future).backoff(),
            acct("b", 10.0, 10.0, future),
        ],
    );
    let act = assessed(&s, "act");
    assert_ne!(act.evidence, Evidence::Real, "{act:?}");
    assert!(act.blind_in_band, "in band with an untrusted age: project");
    let b = assessed(&s, "b");
    assert!(!b.verified, "{b:?}");
    assert_ne!(b.evidence, Evidence::Real);
    // Within the slack it is still a fresh reading.
    let s = snap(
        now,
        "act",
        vec![acct("act", 50.0, 10.0, now + Duration::seconds(30))],
    );
    assert_eq!(assessed(&s, "act").evidence, Evidence::Real);
}

#[test]
fn r3_failure_kind_ignores_the_account_key_and_flags_renewals() {
    let k = |s: &str, to: &str| super::shell::failure_kind(&anyhow::anyhow!("{s}"), to);
    assert_eq!(
        k(
            "stored credentials belong to another account; renew login for a@b.com",
            "a@b.com"
        ),
        "auth"
    );
    assert_eq!(
        k("renew login for client.ops@corp.com", "client.ops@corp.com"),
        "auth"
    );
    assert_eq!(
        k(
            "no claude account matches 'auth.client@x.io'",
            "auth.client@x.io"
        ),
        "other"
    );
}

#[test]
fn binding_by_rate_lead_waits_for_the_dwell() {
    let t0 = at(17, 0, 0);
    let shown = BindingShown::update(
        None,
        &display(0.0, 0.0, Some(1.0), Some(1.0)),
        t0,
        used_up_at(95.0),
    );
    assert_eq!(shown.unwrap().window, WindowId::Session);
    // Weekly blocks in 40 min vs session 100: decisive, but not an override.
    let lead = display(0.0, 60.0, Some(1.0), Some(1.0));
    let early = BindingShown::update(shown, &lead, t0 + Duration::seconds(30), used_up_at(95.0));
    assert_eq!(
        early.unwrap().window,
        WindowId::Session,
        "switched before the dwell"
    );
    let just_before = t0 + Duration::seconds(super::policy::BIND_MIN_DWELL_S - 1);
    let still = BindingShown::update(early, &lead, just_before, used_up_at(95.0));
    assert_eq!(still.unwrap().window, WindowId::Session);
    let after = t0 + Duration::seconds(super::policy::BIND_MIN_DWELL_S + 1);
    let later = BindingShown::update(still, &lead, after, used_up_at(95.0));
    assert_eq!(later.unwrap().window, WindowId::Weekly);
}

#[test]
fn ready_serve_ranks_an_unknown_weekly_reset_after_a_known_one() {
    // Room that resets in a day is spent before room whose reset is unknown,
    // even when the unknown one is roomier and sorts first by key.
    let now = ymd(11, 4, 0, 8, 52);
    let s = snap(
        now,
        "dev3",
        vec![
            acct("dev3", 0.0, 100.0, now).wreset(Some(ymd(11, 13, 0, 0, 0))),
            acct("aaa-unknown", 0.0, 0.0, now).wreset(None),
            acct("known", 0.0, 50.0, now).wreset(Some(now + Duration::days(1))),
        ],
    );
    let mut c: Vec<Assessed> = assess_all(&s)
        .into_iter()
        .filter(|a| !a.is_active)
        .collect();
    assert!(c.iter().all(|a| a.tier == Tier::Ready), "{c:?}");
    c.sort_by(|a, b| rank_cmp(a, b, None));
    assert_eq!(c[0].key, "known", "an unknown reset outranked a known one");
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("known", Kind::Serve)), "{d:?}");
}

#[test]
fn a_hold_or_a_cleared_or_moved_pick_after_the_cycle_began_is_detected() {
    use crate::store::State;
    let mut before = State::default();
    before.provider_accounts_mut("claude").active = Some("a@x.io".to_string());
    before.set_manual_pick("claude", Some("a@x.io"));
    // A hold added with the pick unchanged.
    let mut held = before.clone();
    held.set_manual_hold("claude", Some("a@x.io"));
    assert_eq!(held.manual_pick("claude"), before.manual_pick("claude"));
    assert!(super::shell::pick_changed(&before, &held, "claude"));
    // The hold cleared with the pick unchanged.
    let mut unheld = held.clone();
    unheld.set_manual_hold("claude", None);
    assert!(super::shell::pick_changed(&held, &unheld, "claude"));
    // The pick cleared, and the pick moved.
    let mut cleared = before.clone();
    cleared.set_manual_pick("claude", None);
    assert!(super::shell::pick_changed(&before, &cleared, "claude"));
    let mut moved = before.clone();
    moved.set_manual_pick("claude", Some("b@x.io"));
    assert!(super::shell::pick_changed(&before, &moved, "claude"));
    // Another provider's pick is not this one's.
    let mut other = before.clone();
    other.set_manual_hold("codex", Some("c@x.io"));
    assert!(!super::shell::pick_changed(&before, &other, "claude"));
}

#[test]
fn latch_epoch_tolerates_relative_reset_jitter() {
    // Codex reports `reset_after_seconds`, so each read's `resets_at` lands a
    // few seconds apart. The latch must still hold in that epoch, and must
    // not hold once the reset moves by a real epoch.
    let now = at(13, 0, 0);
    let left = at(12, 30, 0);
    let mut s = snap(
        now,
        "B",
        vec![
            acct("B", 20.0, 50.0, now - Duration::seconds(30)),
            acct("A", 20.0, 91.0, now - Duration::seconds(30)),
        ],
    );
    s.memory.left_at.insert("a".to_string(), left.timestamp());
    s.memory.latch_trigger(
        "A",
        latch(
            WindowId::Weekly,
            Some(far() - Duration::seconds(7)),
            91.0,
            left,
        ),
    );
    assert!(
        assessed(&s, "A").trigger_latched,
        "jitter is the same epoch"
    );
    s.memory.latch_trigger(
        "A",
        latch(
            WindowId::Weekly,
            Some(far() - Duration::hours(5)),
            91.0,
            left,
        ),
    );
    assert!(!assessed(&s, "A").trigger_latched, "a new epoch voids it");
}

#[test]
fn claimed_reset_on_a_just_left_account_serves_it_at_once() {
    let now = at(4, 26, 46);
    let left = now - Duration::seconds(17);
    let mut s = snap(
        now,
        "dev4",
        vec![
            acct("dev4", 100.0, 62.0, now - Duration::seconds(10)),
            // Read 17 s after we left it (inside the settle window), cleared.
            acct("dev8", 0.0, 53.0, now - Duration::seconds(1)),
        ],
    );
    s.memory
        .left_at
        .insert("dev8".to_string(), left.timestamp());
    assert!(!assessed(&s, "dev8").servable, "unsettled before the claim");
    s.memory.note_reset_claimed("DEV8");
    assert!(assessed(&s, "dev8").servable);
    let d = decide(&s);
    assert_eq!(switched(&d).map(|(to, _)| to), Some("dev8"), "{d:?}");
}

#[test]
fn a_recently_left_account_that_resets_sooner_is_read_not_passed_over() {
    // 2026-12-08: dev10 hit the trigger; dev3 (weekly 73, resets 16:00) was
    // passed over for matthew@ (weekly 5, resets 17:00) because dev3's last
    // reading predated a manual switch away from it, so it ranked as
    // Draining and was never asked for a fresh reading.
    let now = at(12, 0, 0);
    let left = now - Duration::minutes(6);
    let mk = |soon_read: DateTime<Utc>| {
        let mut s = snap(
            now,
            "act",
            vec![
                acct("act", 96.0, 20.0, now - Duration::seconds(30)),
                acct("late", 10.0, 5.0, now - Duration::seconds(30))
                    .wreset(Some(now + Duration::hours(17))),
                acct("soon", 10.0, 73.0, soon_read).wreset(Some(now + Duration::hours(16))),
            ],
        );
        s.memory
            .left_at
            .insert("soon".to_string(), left.timestamp());
        s
    };

    // Reading taken 8 s before the switch away.
    let s = mk(left - Duration::seconds(8));
    let soon = assessed(&s, "soon");
    assert!(!soon.post_leave_ok);
    assert!(!soon.verified, "still not a switch target unread");
    assert!(soon.ready_basis, "but it ranks with the Ready accounts");
    let d = decide(&s);
    assert_eq!(d.action, Action::NeedReading, "{d:?}");
    assert_eq!(d.need_reading.first().map(String::as_str), Some("soon"));
    assert_eq!(
        d.diag.cands.first().map(|c| c.key.as_str()),
        Some("soon"),
        "the log lists candidates in rank order"
    );

    // A fresh reading after the leave: switch to the sooner reset.
    let s = mk(now - Duration::seconds(10));
    assert_eq!(switched(&decide(&s)), Some(("soon", Kind::Trigger)));

    // Within the settle window a read can't clear the gate yet: don't rank
    // it ahead (no wasted read).
    let mut s = mk(left - Duration::seconds(8));
    s.memory.left_at.insert(
        "soon".to_string(),
        (now - Duration::seconds(30)).timestamp(),
    );
    assert!(!assessed(&s, "soon").ready_basis);
}

/// Antigravity reports exact fractions: its 99.38% still serves requests.
/// With the provider's 99.99 threshold that account isn't blocked, so Prepare
/// must not park it on an account that is really at 100% (the 1.2.5 flap:
/// merseywaydev 99.38% -> mattjackson86 100% every cooldown).
#[test]
fn exact_fraction_provider_keeps_an_account_with_room_left() {
    let now = at(12, 0, 0);
    let accounts = || {
        vec![
            acct("act", 23.0, 99.38, now).wreset(Some(now + Duration::days(5))),
            acct("soon", 0.0, 100.0, now).wreset(Some(now + Duration::hours(13))),
        ]
    };
    // Whole-percent default (used up at 100): a reading of 99 still has
    // room, so it stays too.
    let mut s = snap(now, "act", accounts());
    s.accounts[0].weekly.as_mut().unwrap().pct = 99.0;
    let d = decide(&s);
    assert_eq!(switched(&d), None, "{d:?}");
    assert!(!assessed(&s, "act").windows.iter().any(|w| w.blocked));
    s.accounts[0].weekly.as_mut().unwrap().pct = 100.0;
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("soon", Kind::Prepare)), "{d:?}");
    // Exact-fraction provider: it has room, so it stays.
    let mut s = snap(now, "act", accounts());
    s.policy.model = super::availability::UsageModel::EXACT;
    let d = decide(&s);
    assert_eq!(switched(&d), None, "{d:?}");
    assert!(!assessed(&s, "act").windows.iter().any(|w| w.blocked));
    // At the limit it is blocked again.
    let mut s = snap(now, "act", accounts());
    s.policy.model = super::availability::UsageModel::EXACT;
    s.accounts[0].weekly.as_mut().unwrap().pct = 99.995;
    let d = decide(&s);
    assert_eq!(switched(&d), Some(("soon", Kind::Prepare)), "{d:?}");
}

// --- 1.3.0 runway rule -------------------------------------------------------

/// A whole-percent trickle (0.01/min) read every minute: the 30-minute
/// sample rate is rounding noise, the step edges measure the true pace.
#[test]
fn whole_percent_step_rate_is_measured_between_edges() {
    let t0 = at(10, 0, 0);
    let pts: Vec<Point> = (0..=200)
        .map(|m| Point {
            t: (t0 + Duration::minutes(m)).timestamp(),
            session: Some(0.0),
            weekly: Some((97.5 + 0.01 * m as f64).floor()),
        })
        .collect();
    let now = t0 + Duration::minutes(200);
    let r = rates_from_points(&pts, now, true);
    let step = r.step(WindowId::Weekly);
    let rate = step.rate.expect("two edges: 98 at 50 min, 99 at 150 min");
    assert!((rate - 0.01).abs() < 1e-9, "{rate}");
    assert_eq!(step.peak, None, "edges are 100 min apart");
    let p = step.plateau.expect("plateau at 99");
    assert_eq!(p.pct, 99.0);
    assert_eq!(p.below_at, (t0 + Duration::minutes(149)).timestamp());
    assert!((r.lead(WindowId::Weekly) - 0.01).abs() < 1e-9);
    // Exact providers keep no step facts.
    assert_eq!(
        rates_from_points(&pts, now, false).step(WindowId::Weekly),
        Default::default()
    );
}

/// Two whole-percent readings 30 s apart (97 → 98) are rounding noise, not a
/// 2 pct/min pace: no raw rate until five minutes of readings. Exact
/// readings are trusted at once.
#[test]
fn whole_percent_raw_rate_needs_five_minutes_of_readings() {
    let t0 = at(17, 50, 30);
    let pt = |s: i64, w: f64| Point {
        t: (t0 + Duration::seconds(s)).timestamp(),
        session: Some(70.0),
        weekly: Some(w),
    };
    let short = [pt(0, 97.0), pt(30, 98.0)];
    let now = t0 + Duration::seconds(30);
    assert_eq!(rates_from_points(&short, now, true).weekly, None);
    let exact = rates_from_points(&short, now, false).weekly.expect("exact");
    assert!((exact - 2.0).abs() < 1e-9, "{exact}");
    // Five minutes of readings: measured.
    let long: Vec<Point> = (0..=10)
        .map(|i| pt(i * 30, 97.0 + (i / 4) as f64))
        .collect();
    let now = t0 + Duration::seconds(300);
    assert!(rates_from_points(&long, now, true).weekly.is_some());
}

/// The whole-percent estimate starts from when the reading first showed its
/// value: a fresh 99 has a point of room, a 99 held for most of a step at
/// the measured pace is about to run out.
#[test]
fn whole_percent_active_leaves_near_the_end_of_the_last_step() {
    let now = at(12, 0, 0);
    let mk = |since_min: i64| {
        let mut a = acct("act", 0.0, 99.0, now - Duration::seconds(30));
        a.rate.weekly = Some(0.0);
        a.rate.session = Some(0.0);
        a.rate.step_weekly = super::rates::StepInfo {
            rate: Some(0.01),
            peak: None,
            plateau: Some(super::rates::Plateau {
                pct: 99.0,
                below_at: (now - Duration::minutes(since_min)).timestamp(),
            }),
        };
        let mut s = snap(
            now,
            "act",
            vec![a, acct("tgt", 0.0, 10.0, now - Duration::seconds(30))],
        );
        s.policy = Policy::new(policy::NO_CAP_PCT, policy::NO_CAP_PCT);
        s
    };
    // 50 min into the step: ~99.5, stays.
    let d = decide(&mk(50));
    assert!(switched(&d).is_none(), "{d:?}");
    assert!(!assessed(&mk(50), "act").blocked, "99 is not used up");
    // 99.6 min in: 99.996 + the next check and the swap reach 100.
    assert_eq!(switched(&decide(&mk(100))), Some(("tgt", Kind::Trigger)));
    // Exact readings are taken as they are: 99 has a point left.
    let mut s = mk(100);
    s.policy.model.whole_percent = false;
    assert!(switched(&decide(&s)).is_none());
}

/// The runway check: half the runway to the limit, never sooner than 30 s.
#[test]
fn active_check_is_half_the_runway() {
    let now = at(12, 0, 0);
    let mut s = snap(
        now,
        "act",
        vec![
            acct("act", 80.0, 10.0, now).rate(1.0, 0.0),
            acct("tgt", 0.0, 10.0, now),
        ],
    );
    s.policy = Policy::new(policy::NO_CAP_PCT, policy::NO_CAP_PCT);
    s.policy.model.whole_percent = false;
    // 20 points at 1.0 × 1.25 = 16 min of runway: check in 8 min.
    let d = decide(&s);
    let m = (d.active_check_at.unwrap() - now).num_seconds();
    assert!((m - 480).abs() <= 1, "{m}");
    // Close to the end the fast floor applies.
    s.accounts[0].session.as_mut().unwrap().pct = 99.0;
    let d = decide(&s);
    assert_eq!((d.active_check_at.unwrap() - now).num_seconds(), 30);
}

/// A whole-percent availability model used up at `pct` (the binding display
/// tests' threshold).
fn used_up_at(pct: f64) -> super::availability::UsageModel {
    super::availability::UsageModel {
        used_up: pct,
        whole_percent: true,
    }
}
