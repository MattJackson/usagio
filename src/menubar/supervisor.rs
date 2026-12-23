//! Poll-loop panic supervision and self-relaunch (upgrade / launchd kickstart).

use super::poller::poll_loop;
use std::time::Duration;

/// Max panic-and-respawn cycles tolerated in `PANIC_LOOP_WINDOW_SECS` before
/// `poll_loop_supervisor` treats it as a crash-loop (asks launchd for a clean
/// restart, else respawns slowly) rather than a transient one-off panic.
const MAX_PANICS_PER_WINDOW: usize = 10;
const PANIC_LOOP_WINDOW_SECS: u64 = 60;
/// What the supervisor does once it sees a panic loop.
#[derive(Debug, PartialEq, Eq)]
enum PanicLoopResponse {
    Exit,
    KeepRespawning,
}

/// Both LaunchAgent plists ship `KeepAlive=false`, so a bare exit is never
/// restarted: only exit once a launchd restart was actually issued; otherwise
/// keep respawning the poller (slowly) so the tray stays alive.
fn panic_loop_response(restart: &LaunchdRestart) -> PanicLoopResponse {
    match restart {
        LaunchdRestart::Issued => PanicLoopResponse::Exit,
        LaunchdRestart::Failed | LaunchdRestart::NotManaged => PanicLoopResponse::KeepRespawning,
    }
}

/// Minimum process uptime before a panic loop may ask launchd for a restart.
/// A process that was itself just restarted and loops again falls to the slow
/// respawn path, so a deterministic panic cannot kickstart forever.
const MIN_UPTIME_FOR_KICKSTART_SECS: u64 = 600;

fn may_kickstart(uptime: Duration) -> bool {
    uptime.as_secs() >= MIN_UPTIME_FOR_KICKSTART_SECS
}

/// When this process started (first call wins; the supervisor primes it).
fn process_uptime() -> Duration {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed()
}

/// Backoff between respawns once a panic loop was detected and no restart
/// was possible.
const PANIC_LOOP_BACKOFF_SECS: u64 = 300;

/// Backoff between a `poll_loop` panic and respawning it.
const PANIC_RESPAWN_BACKOFF_SECS: u64 = 5;

/// Best-effort human string for a `catch_unwind` payload (usually a `&str` or
/// `String` from a `panic!`/`unwrap`/`expect` message; anything else — a
/// custom payload type — falls back to a fixed string rather than failing to
/// log at all).
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Supervises `poll_loop`: if ANY unwind (an unwrap/expect/index-panic
/// anywhere in `run_cycle`/the usage poll/the active-slot adoption/…)
/// escapes it, the bare `std::thread::spawn(poll_loop)` this replaces would
/// let the whole background thread die silently — permanently disabling
/// polling, auto-swap, notifications, and credential sync for the rest of
/// the app's lifetime with no user-visible
/// symptom beyond stale menu numbers. Instead: log the panic, back off, and
/// respawn — self-healing by default. Only a genuine panic-loop (more than
/// `MAX_PANICS_PER_WINDOW` in `PANIC_LOOP_WINDOW_SECS`) asks launchd for a
/// clean restart (the `watchdog_self_restart` path) and exits only once that
/// was issued; the plists ship `KeepAlive=false`, so otherwise it keeps
/// respawning slowly rather than exiting into a dead tray.
pub(super) fn poll_loop_supervisor() {
    let _ = process_uptime(); // start the uptime clock
    let mut panics: Vec<std::time::Instant> = Vec::new();
    loop {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(poll_loop));
        // `poll_loop` is an infinite `loop {}` — reaching here at all means it
        // either panicked (Err) or, in principle, returned (Ok), which it
        // never does today but respawning either way is strictly safer than
        // silently exiting the supervisor thread.
        let reason = match outcome {
            Err(payload) => panic_payload_message(&*payload),
            Ok(()) => "poll_loop returned without panicking (unexpected)".to_string(),
        };
        crate::logging::log(&format!(
            "event=poll_loop_panic reason={reason} ; respawning"
        ));

        let now = std::time::Instant::now();
        panics.retain(|t| now.duration_since(*t).as_secs() < PANIC_LOOP_WINDOW_SECS);
        panics.push(now);
        if panics.len() > MAX_PANICS_PER_WINDOW {
            crate::logging::log(&format!(
                "event=poll_loop_panic_loop reason=\"more than {MAX_PANICS_PER_WINDOW} panics in \
                 {PANIC_LOOP_WINDOW_SECS}s\" ; asking launchd for a clean restart"
            ));
            let restart = if may_kickstart(process_uptime()) {
                relaunch_via_launchd()
            } else {
                LaunchdRestart::Failed
            };
            if panic_loop_response(&restart) == PanicLoopResponse::Exit {
                // The restart ends this process; wait to be replaced.
                std::thread::sleep(Duration::from_secs(3));
                std::process::exit(0);
            }
            crate::logging::log(
                "event=poll_loop_panic_loop no launchd restart available (KeepAlive=false); \
                 staying alive and retrying slowly",
            );
            std::thread::sleep(Duration::from_secs(PANIC_LOOP_BACKOFF_SECS));
            continue;
        }
        std::thread::sleep(Duration::from_secs(PANIC_RESPAWN_BACKOFF_SECS));
    }
}

/// Relaunch into the on-disk binary if it changed since we started (i.e. a
/// `brew upgrade` repointed the stable symlink), so the menu bar hot-swaps to
/// the new version without waiting for the next login.
///
/// When we're the launchd-managed agent we must NOT just spawn a child and
/// exit: the child is in the job's process group, and launchd SIGKILLs that
/// whole group when the main process exits (AbandonProcessGroup defaults to
/// false), so the replacement dies with us and — with KeepAlive=false — is never
/// restarted. Instead the job is registered afresh (`restart_launchd_job`),
/// which starts the new binary in a fresh job context. A bare/from-source run has
/// no such job, so there the orphaned self-spawn survives our exit as usual.
pub(super) fn maybe_relaunch_after_upgrade(start: &std::path::Path) {
    // Called from the macOS main-thread NSTimer tick (~0.75s). `canonicalize`
    // is a real syscall that hits disk; skip it 90%+ of the time via a
    // per-process last-check clock so the tray thread doesn't do blocking I/O
    // on the hot path (R2-PERF audit finding). A stale check window of 10s
    // is plenty — the brew upgrade + relaunch is best-effort and doesn't need
    // sub-second detection.
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static LAST_CHECK: Mutex<Option<Instant>> = Mutex::new(None);
    static FAILED_TARGET: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);
    {
        let mut g = LAST_CHECK.lock().unwrap();
        let should_check = !matches!(*g, Some(t) if t.elapsed() < Duration::from_secs(10));
        if !should_check {
            return;
        }
        *g = Some(Instant::now());
    }

    let stable = crate::cli::install::stable_exe_path();
    let Ok(now) = std::fs::canonicalize(&stable) else {
        return;
    };
    let mut failed = FAILED_TARGET.lock().unwrap_or_else(|e| e.into_inner());
    if !relaunch_due(start, &now, failed.as_deref()) {
        return;
    }
    crate::logging::log("binary changed on disk (brew upgrade); relaunching");
    match relaunch_via_launchd() {
        LaunchdRestart::Issued => {
            // The restart ends this process; wait to be replaced.
            std::thread::sleep(Duration::from_secs(3));
            std::process::exit(0);
        }
        LaunchdRestart::Failed => {
            // Under launchd but the restart didn't take. Staying on the current
            // (old) binary — alive — is far better than exiting into a dead,
            // never-restarted state (KeepAlive=false won't bring us back).
            crate::logging::log(
                "launchd restart failed; staying on current version until the binary changes again",
            );
            *failed = Some(now);
        }
        LaunchdRestart::NotManaged => {
            // Bare run (no launchd job): an orphaned child re-parents to
            // launchd/init and outlives our exit — but only exit if the spawn
            // actually succeeded, else we'd vanish with no replacement.
            match std::process::Command::new(&stable).arg("menubar").spawn() {
                Ok(_) => std::process::exit(0),
                Err(e) => {
                    crate::logging::log(&format!(
                        "relaunch spawn failed: {e}; staying on current version until the binary changes again"
                    ));
                    *failed = Some(now);
                }
            }
        }
    }
}

/// Whether the binary at `now` should be relaunched into: it differs from the
/// one this process started from, and a relaunch into it hasn't already failed
/// (a failure isn't retried every 10s; a newer binary is tried again).
fn relaunch_due(
    start: &std::path::Path,
    now: &std::path::Path,
    failed: Option<&std::path::Path>,
) -> bool {
    now != start && failed != Some(now)
}

/// Outcome of attempting a launchd-driven restart.
#[cfg_attr(not(unix), allow(dead_code))]
enum LaunchdRestart {
    /// A restart is under way — the caller should wait to be replaced.
    Issued,
    /// We're launchd-managed but the restart failed — caller must NOT exit.
    Failed,
    /// Not launchd-managed — caller should self-spawn a replacement.
    NotManaged,
}

/// If we're running as the launchd agent, have the job restarted (see
/// `restart_launchd_job`). Success is only reported once a restart is really
/// under way, so a failed request can't lead the caller to exit into a dead,
/// unrestarted state.
fn relaunch_via_launchd() -> LaunchdRestart {
    if !is_launchd_managed() {
        return LaunchdRestart::NotManaged;
    }
    restart_launchd_job()
}

/// Watchdog self-restart: when the fd/keychain watchdog's remediation ladder
/// reaches `SelfRestart`, bring the daemon back in a clean process via a
/// launchd restart. We reuse `relaunch_via_launchd` (the same path the
/// brew-upgrade hot-swap uses), which is battle-tested and only acts when we're
/// actually launchd-managed.
///
/// Deliberately restart-loop-safe: the restart replaces the process with a
/// fresh fd table, so we `sleep` briefly then `exit(0)` and wait to be
/// replaced. If we are NOT launchd-managed (a bare foreground `usagio watch`)
/// or the restart fails, we DO NOT exit — the plist ships `KeepAlive=false`,
/// so a bare `exit()` would leave nothing to revive us. Returning `false` there
/// is correct: the watcher respawn + the watchdog's surfaced log lines are the
/// safety net for that case, with zero restart-loop risk. Returns `true` only
/// when a restart was issued (in which case this does not return).
pub(crate) fn watchdog_self_restart() -> bool {
    match relaunch_via_launchd() {
        LaunchdRestart::Issued => {
            crate::logging::log("event=fd_watchdog self_restart=issued");
            std::thread::sleep(Duration::from_secs(3));
            std::process::exit(0);
        }
        LaunchdRestart::Failed => {
            crate::logging::log(
                "event=fd_watchdog self_restart=failed (launchd restart did not take); \
                 staying alive",
            );
            false
        }
        LaunchdRestart::NotManaged => {
            crate::logging::log(
                "event=fd_watchdog self_restart=skipped (not launchd-managed); \
                 relying on watcher respawn",
            );
            false
        }
    }
}

/// Unregister the launchd job and register it again: `sh -c` arguments are the
/// uid, the job label and its plist. Unregistering kills the app, so this runs
/// detached from it. Registering fails while the old job is still going away,
/// so it is retried; every retry unregisters again in case that didn't take.
#[cfg(unix)]
const RELOAD_AGENT: &str = r#"launchctl bootout "gui/$1/$2"
tries=0
until launchctl bootstrap "gui/$1" "$3"; do
  tries=$((tries + 1))
  [ "$tries" -ge 40 ] && exec launchctl load -w "$3"
  sleep 0.25
  launchctl bootout "gui/$1/$2"
done
"#;

/// Restart the launchd job on the binary now on disk.
///
/// `launchctl kickstart -k` is not enough after an upgrade: launchd pins the
/// code signature a job was first started with, and every usagio build (signed
/// ad hoc) has a new one, so macOS kills the new binary at launch ("Launch
/// Constraint Violation") and, with KeepAlive=false, the menu bar app stays
/// gone. Registering the job afresh drops the old pin. Kickstart remains the
/// fallback for a job whose plist is no longer there to register.
// Split out from `relaunch_via_launchd` so the `libc::getuid()` call (`libc`
// is a `[target.'cfg(unix)'.dependencies]` crate — not available on Windows
// at all) doesn't have to gate on `target_os` (which `tests/strict_cfg.rs`
// restricts outside `src/platform/`). `cfg(unix)`/`cfg(not(unix))` aren't
// `target_os` checks, so this needs no allowlist entry.
#[cfg(unix)]
fn restart_launchd_job() -> LaunchdRestart {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let uid = unsafe { libc::getuid() };
    let label = crate::cli::install::AUTOSTART_LABEL;
    let plist = dirs::home_dir().map(|h| h.join(format!("Library/LaunchAgents/{label}.plist")));
    if let Some(plist) = plist.filter(|p| p.is_file()) {
        crate::logging::log(&format!(
            "relaunching by registering gui/{uid}/{label} again"
        ));
        // Its own process group: launchd kills the job's whole group with it.
        match Command::new("/bin/sh")
            .args(["-c", RELOAD_AGENT, "usagio-reload"])
            .args([uid.to_string().as_str(), label])
            .arg(&plist)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
        {
            Ok(_) => return LaunchdRestart::Issued,
            Err(e) => crate::logging::log(&format!("reload helper could not run: {e}")),
        }
    }
    kickstart_launchd_job(&format!("gui/{uid}/{label}"))
}

#[cfg(unix)]
fn kickstart_launchd_job(target: &str) -> LaunchdRestart {
    crate::logging::log(&format!("relaunching via launchctl kickstart -k {target}"));
    match std::process::Command::new("launchctl")
        .args(["kickstart", "-k", target])
        .status()
    {
        Ok(s) if s.success() => LaunchdRestart::Issued,
        Ok(s) => {
            crate::logging::log(&format!("launchctl kickstart exited with {s}"));
            LaunchdRestart::Failed
        }
        Err(e) => {
            crate::logging::log(&format!("launchctl kickstart could not run: {e}"));
            LaunchdRestart::Failed
        }
    }
}

/// launchd is macOS-only; `is_launchd_managed()` (an `XPC_SERVICE_NAME` env
/// check) can only be true there, so this is unreachable at runtime on
/// Windows — it exists purely so `relaunch_via_launchd` compiles without
/// `libc` (a unix-only dependency).
#[cfg(not(unix))]
fn restart_launchd_job() -> LaunchdRestart {
    LaunchdRestart::NotManaged
}

/// Whether we're the launchd-managed agent. `XPC_SERVICE_NAME` is set by launchd
/// to the job label for a LaunchAgent, so a manual `usagio menubar` run
/// (which self-spawns fine) isn't misrouted to the launchd path.
fn is_launchd_managed() -> bool {
    launchd_managed_from_env(std::env::var("XPC_SERVICE_NAME").ok().as_deref())
}

/// Pure predicate behind `is_launchd_managed`, split out for testing.
fn launchd_managed_from_env(xpc_service_name: Option<&str>) -> bool {
    xpc_service_name == Some(crate::cli::install::AUTOSTART_LABEL)
}

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod tests;
