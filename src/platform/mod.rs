//! Platform abstraction.
//!
//! All host-OS integration (menu bar, credential store, autostart daemon,
//! filesystem paths) hides behind these four traits. `platform::current()`
//! returns the correct `Box<dyn Platform>` at process start; the rest of the
//! crate calls trait methods and never sees `#[cfg(target_os = ...)]`.
//!
//! Sync-only: all methods block. The menu backend event loop runs on the main
//! thread; secret / autostart / paths are called synchronously off worker
//! threads under short locks. If a backend needs async internally (D-Bus on
//! Linux, Win32 dispatch on Windows), it should use `block_on` inside the impl
//! rather than infecting the trait surface.

// The `Platform` / `MenuTree` / `MenuBackend` trait set is implemented by all
// three platforms (`macos.rs` / `linux.rs` / `windows.rs`). macOS drives its
// own main-thread `NSApplication` run loop instead of `MenuBackend::run_event_loop`
// (see `menubar::run`'s macOS branch) but shares the same `MenuTree` +
// `platform::render::render_menu` content path as Linux/Windows. File-level
// allow so the trait shape stays reviewed as a whole rather than pruned one
// unused-on-some-target method at a time.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

pub(crate) type Result<T> = anyhow::Result<T>;

/// Root platform facade. `current()` returns the concrete impl for this target.
pub(crate) trait Platform: Send + Sync + 'static {
    fn menu(&self) -> &dyn MenuBackend;
    fn secrets(&self) -> &dyn SecretStore;
    fn autostart(&self) -> &dyn Autostart;
    fn paths(&self) -> &dyn Paths;
    /// Human name used in error messages / diagnostics.
    fn os_display_name(&self) -> &'static str;
    /// Restrict `path` to owner-only access: `0700` for a directory, `0600`
    /// for a file. Unix backends `chmod` based on the path's file type.
    /// Windows has no chmod equivalent worth forging here — `%APPDATA%` /
    /// `%LOCALAPPDATA%` are already per-user directories protected by the
    /// user's NTFS ACL, so this is a documented no-op on that backend rather
    /// than a scattered `#[cfg(unix)]` at every call site. `path` must exist.
    fn secure_permissions(&self, path: &Path) -> Result<()>;

    /// Start a separate application without making usagio responsible for its
    /// later privacy requests. macOS must launch through launchd: daemonizing
    /// or reparenting an ordinary child does not break TCC responsibility.
    /// Failure must propagate; falling back to a direct spawn defeats isolation.
    fn run_independent(
        &self,
        program: &Path,
        args: &[&str],
        environment: &[(&str, &std::ffi::OsStr)],
        timeout: std::time::Duration,
    ) -> Result<std::process::ExitStatus> {
        let mut command = std::process::Command::new(program);
        command
            .args(args)
            .envs(environment.iter().copied())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = own_process_group(&mut command).spawn()?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if std::time::Instant::now() >= deadline {
                kill_tree(&mut child);
                anyhow::bail!("independent process start timed out");
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    /// Native save/open panels for the "Advanced ▸ Backups ▸ Save…/Restore…"
    /// menu flow. Default-implemented against `rfd` (Win32
    /// IFileOpenDialog/IFileSaveDialog on Windows, NSOpenPanel/NSSavePanel on
    /// macOS, xdg-desktop-portal on Linux) via the process-wide
    /// [`RfdFileDialog`] — `rfd` already backs every target from one
    /// cross-platform call, so there's no per-OS behavior to fork here the
    /// way there is for menu/secrets/autostart/paths. Kept as a trait method
    /// (rather than a bare free function `menubar.rs` calls directly) so
    /// tests can substitute a capturing mock instead of popping a real
    /// native dialog — see `handle_backup_save_with` /
    /// `handle_backup_restore_dialog_with` in `crate::menubar`.
    fn file_dialog(&self) -> &dyn FileDialog {
        &RfdFileDialog
    }
    /// Register this app's bundle identity with the OS notification system at
    /// daemon startup so notifications attribute correctly. On macOS this calls
    /// `notify_rust::set_application(<bundle id>)`; without it `mac-notification-
    /// sys` falls back to the literal `"use_default"`, and macOS then pops a
    /// "Where is use_default?" Choose-Application dialog on the first
    /// notification (the recurring install-time dialog users hit). No-op on
    /// Linux/Windows. Best-effort — logged, never fatal. Call once per process.
    fn register_notification_app(&self) {}

    /// Fire a best-effort desktop notification. Overridden on macOS and Linux
    /// to fire through `notify-rust` (macOS User Notifications, Linux dbus).
    ///
    /// The default here is a no-op, which is what Windows uses: `notify-rust`
    /// is a non-Windows-only dependency because it links a WinRT toast backend
    /// (`RoGetActivationFactory` from `api-ms-win-core-winrt-l1-1-0.dll`) whose
    /// activation entry point isn't resolvable at process load on clean/Server
    /// Windows SKUs — the exe would die with STATUS_ENTRYPOINT_NOT_FOUND
    /// (0xC0000139) before `main` (caught by the CI Windows load-time smoke
    /// test). Notifications are best-effort, so a Windows no-op costs nothing.
    /// See the `notify-rust` note in Cargo.toml.
    fn notify(&self, _summary: &str, _body: &str) -> Result<()> {
        Ok(())
    }

    /// Whether usagio's own per-account sign-in window ("Renew login…", see
    /// `crate::login`) can be shown here. When not, callers use `open_url`.
    fn sign_in_window_available(&self) -> bool {
        sign_in::available()
    }

    /// Show `url` in the sign-in window keyed to `(slug, key)`'s own cookie
    /// store. UI thread only; closes itself when `progress` finishes.
    fn open_sign_in_window(
        &self,
        title: &str,
        url: &str,
        slug: &str,
        key: &str,
        progress: std::sync::Arc<crate::login::Progress>,
    ) -> Result<()> {
        sign_in::open(title, url, slug, key, progress)
    }

    /// Ask `question` in a warning dialog with `buttons` and wait for the
    /// answer. Worker threads only. The default is rfd's blocking dialog.
    fn ask_confirm(
        &self,
        question: &str,
        buttons: rfd::MessageButtons,
    ) -> rfd::MessageDialogResult {
        rfd::MessageDialog::new()
            .set_title("usagio")
            .set_description(question)
            .set_level(rfd::MessageLevel::Warning)
            .set_buttons(buttons)
            .show()
    }

    /// Open `url` in the user's default browser.
    fn open_url(&self, url: &str) -> Result<()> {
        sign_in::open_url(url)
    }

    /// Delete every sign-in window cookie store (see `crate::login::store_id`)
    /// not in `keep` and not used by an open sign-in window. UI thread only;
    /// best-effort (failures are logged, and the next sweep retries).
    fn sweep_sign_in_stores(&self, keep: std::collections::HashSet<[u8; 16]>) {
        sign_in::sweep(keep)
    }
}

// ---------- MenuBackend ---------------------------------------------------

/// Opaque handle to a live status-bar item / tray icon. Dropping it removes
/// the item from the bar.
pub(crate) trait MenuHandle: Send {
    /// Replace the icon (PNG bytes on every platform: a 16pt template on
    /// macOS; decoded via `MuriIcon::from_png` on Windows; ksni on Linux).
    fn set_icon(&self, png_bytes: &[u8]) -> Result<()>;
    /// Replace the tooltip / title shown next to the icon.
    fn set_title(&self, title: &str) -> Result<()>;
    /// Replace the dropdown menu tree.
    fn set_menu(&self, menu: MenuTree) -> Result<()>;
}

/// Provider-agnostic dropdown tree. `platform::render::render_menu` translates
/// it to a live muri (`muda-compat`) menu — the same translator on every OS.
/// Kept small and imperative so the renderer has room to lay it out natively.
#[derive(Debug, Clone)]
pub(crate) struct MenuTree {
    pub(crate) items: Vec<MenuItem>,
}

#[derive(Debug, Clone)]
pub(crate) enum MenuItem {
    /// Clickable row. `id` is opaque to the backend; dispatched back via
    /// `MenuBackend::on_click`.
    Action {
        id: String,
        label: String,
        icon_png: Option<Vec<u8>>, // 16pt template
        enabled: bool,
        checked: bool, // check mark
        /// Whether this row should render as a checkbox item at all (vs a
        /// plain row). Separate from `checked` so an UNCHECKED checkbox
        /// (e.g. "Auto-swap enabled" while auto-swap is off) still gets a
        /// (empty) checkbox instead of silently degrading to a plain row —
        /// `checked` alone can't distinguish "not a checkbox" from
        /// "checkbox, currently unchecked".
        checkable: bool,
    },
    /// Non-clickable header / status row.
    Static {
        label: String,
        icon_png: Option<Vec<u8>>,
    },
    /// Non-clickable detail line inside a submenu (never highlights on
    /// hover), optionally tinted — e.g. a red "Session locked · unlocks in
    /// 28m" so a lock reads the same as the red countdown on the account row.
    Info {
        label: String,
        color: Option<ValueColor>,
    },
    Separator,
    Submenu {
        label: String,
        icon_png: Option<Vec<u8>>,
        items: Vec<MenuItem>,
        /// Render this row as the *active* account — bold with a leading
        /// checkmark (the 0.5.x active-account affordance). Maps to muri's
        /// `Submenu::set_active` (muri #18). Always `false` for non-account
        /// submenus (provider-group / Settings).
        active: bool,
        /// Per-span severity tints for the trailing `\t` value segment, each
        /// `(start, len, color)` in UTF-16 units RELATIVE to the value segment
        /// (i.e. the text after the `\t`). Native muri renders these as
        /// per-run `StyleRun` colors, so `session` and `weekly` can carry
        /// DIFFERENT bands (e.g. `85%` amber next to `95%` red) instead of the
        /// whole value collapsing to the most-severe one. Empty = no tint.
        value_spans: Vec<ValueSpan>,
    },
}

/// One colored span of a submenu row's trailing value segment. `start`/`len`
/// are UTF-16 offsets into the value text (after the `\t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ValueSpan {
    pub(crate) start: usize,
    pub(crate) len: usize,
    pub(crate) color: ValueColor,
}

/// Severity tint for a submenu row's trailing value segment. Platform-agnostic
/// so the generic `MenuTree` never names the renderer's color type; each
/// backend maps it to muri's `Color` (`SystemRed` / `SystemOrange`). Mirrors
/// `menubar::model::Severity`'s two bands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValueColor {
    Red,
    Amber,
}

/// **Threading invariant**: `create_status_item` and `run_event_loop` MUST
/// be called on the same OS thread. Windows enforces this at runtime via a
/// thread-id check in `TrayState` (see `windows.rs`); Linux relies on a
/// `thread_local!` that silently drops mutations if violated (see
/// `LinuxMenu` in `linux.rs`). Callers responsible for wiring the menu
/// backend must arrange the main-thread call sequence documented in
/// `menubar.rs::run`.
pub(crate) trait MenuBackend: Send + Sync {
    /// Create the status-bar item. Called once at startup. Handle lives for
    /// the process lifetime; the backend owns the event loop.
    fn create_status_item(
        &self,
        initial_title: &str,
        initial_icon: &[u8],
    ) -> Result<Box<dyn MenuHandle>>;

    /// Register a click dispatch callback. Called from the menu backend's
    /// event thread with the `id` of the clicked `MenuItem::Action`.
    fn on_click(&self, cb: Box<dyn Fn(&str) + Send + Sync + 'static>) -> Result<()>;

    /// Run the platform event loop. Blocks. Called on the main thread. Never
    /// returns except on quit request (backend may return `Ok(())` cleanly
    /// when the user chooses Quit).
    fn run_event_loop(&self) -> Result<()>;

    /// Ask the event loop to exit cleanly (called from a click handler for
    /// the Quit menu item).
    fn request_quit(&self);
}

// ---------- SecretStore ---------------------------------------------------

/// Per-item secret storage keyed by `(service, account)`. Service is a stable
/// namespace string (e.g. `"claude-usage"` — kept frozen post-rename to
/// preserve existing tokens); account is a per-user identifier (e.g.
/// `"matt@example.com"` or `$USER`).
///
/// Kept CLI-shape (String in/out) so macOS keeps its `security(1)` subprocess
/// contract without a Rust FFI dep, and Linux / Windows can layer their
/// crates on top.
pub(crate) trait SecretStore: Send + Sync {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>>;
    fn set(&self, service: &str, account: &str, secret: &str) -> Result<()>;
    fn delete(&self, service: &str, account: &str) -> Result<()>;
    /// Enumerate account labels for a service. Empty vec if none. Some
    /// backends (macOS `security dump-keychain -a`) require heavier calls;
    /// implementations may return an empty vec + a documented caveat rather
    /// than a real enumeration until a caller needs it.
    fn list(&self, service: &str) -> Result<Vec<String>>;
}

// ---------- Autostart -----------------------------------------------------

/// Login-time launch registration. `label` is a reverse-DNS identifier
/// (`com.mattjackson.usagio.menubar`) reused across install / uninstall.
pub(crate) trait Autostart: Send + Sync {
    fn install(&self, label: &str, binary: &Path, args: &[&str]) -> Result<()>;
    fn uninstall(&self, label: &str) -> Result<()>;
    fn is_installed(&self, label: &str) -> Result<bool>;
    /// Stop the running instance and start the freshly-installed one. Used by
    /// `brew upgrade` hot-swap. Backends without a live-restart primitive
    /// (Windows registry Run key) may implement as uninstall+install+spawn.
    fn restart(&self, label: &str) -> Result<()>;
}

// ---------- Paths ---------------------------------------------------------

/// Canonical directories for the app's mutable state. Callers should use
/// these, never `~/.config/...` string literals.
///
/// Naming convention: pass the app slug (`"usagio"`) as `app` so the rename
/// doesn't ripple through every callsite. Legacy code paths that still
/// resolve the old `"claude-usage"` directory live in
/// `crate::paths::migrate_config_dir_if_needed`.
pub(crate) trait Paths: Send + Sync {
    fn config_dir(&self, app: &str) -> PathBuf;
    fn data_dir(&self, app: &str) -> PathBuf;
    fn log_dir(&self, app: &str) -> PathBuf;
    fn cache_dir(&self, app: &str) -> PathBuf;
    /// Environment variables consulted for the user's home directory, in
    /// priority order. Matches what the vendor CLIs resolve on this OS
    /// (Windows: `USERPROFILE` first; Unix: `HOME` first).
    fn home_env_order(&self) -> [&'static str; 2];
}

// ---------- FileDialog -----------------------------------------------------

/// Native file-open/save panels. See `Platform::file_dialog` for why this
/// isn't forked per-OS the way menu/secrets/autostart/paths are.
///
/// No `Send + Sync` supertrait bound (unlike the other backend traits): every
/// production impl (`RfdFileDialog`) is a stateless unit struct held by value
/// inside a `Platform` impl (never boxed as a trait object field), and the
/// test mock (`MockFileDialog`) intentionally uses `RefCell` — a `Sync`
/// requirement here would forbid that without buying anything, since nothing
/// stores `Box<dyn FileDialog>` behind a shared reference across threads.
pub(crate) trait FileDialog {
    /// Open a SAVE panel defaulting to `default_name` inside `default_dir`
    /// (falls back to the OS's normal default location if `None`). Returns
    /// `None` if the user cancels.
    fn save_file(&self, default_name: &str, default_dir: Option<&Path>) -> Option<PathBuf>;
    /// Open an OPEN panel defaulting to `default_dir`, filtered to
    /// `*.json` (the only caller today is the state-file restore flow).
    /// Returns `None` if the user cancels.
    fn pick_file(&self, default_dir: Option<&Path>) -> Option<PathBuf>;
}

/// `rfd`-backed `FileDialog`. Stateless — `rfd::FileDialog` is built fresh
/// per call, so this is a zero-sized marker type wired into every `Platform`
/// impl via the trait's default method.
struct RfdFileDialog;

impl FileDialog for RfdFileDialog {
    fn save_file(&self, default_name: &str, default_dir: Option<&Path>) -> Option<PathBuf> {
        let mut dialog = rfd::FileDialog::new().set_file_name(default_name);
        if let Some(dir) = default_dir {
            dialog = dialog.set_directory(dir);
        }
        dialog.save_file()
    }

    fn pick_file(&self, default_dir: Option<&Path>) -> Option<PathBuf> {
        let mut dialog = rfd::FileDialog::new().add_filter("usagio state (*.json)", &["json"]);
        if let Some(dir) = default_dir {
            dialog = dialog.set_directory(dir);
        }
        dialog.pick_file()
    }
}

/// Test-only capturing mock for [`FileDialog`], shared by any module that
/// needs to assert "the Save…/Restore… click handler called `FileDialog`
/// with X arguments" without popping a real native panel. `pub(crate)` so
/// `crate::menubar`'s `#[cfg(test)]` module can reach it.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MockFileDialog {
    pub(crate) save_file_calls: std::cell::RefCell<Vec<(String, Option<PathBuf>)>>,
    save_file_returns: std::cell::RefCell<Option<PathBuf>>,
    pub(crate) pick_file_calls: std::cell::RefCell<Vec<Option<PathBuf>>>,
    pub(crate) pick_file_returns: std::cell::RefCell<Option<PathBuf>>,
}

#[cfg(test)]
impl FileDialog for MockFileDialog {
    fn save_file(&self, default_name: &str, default_dir: Option<&Path>) -> Option<PathBuf> {
        self.save_file_calls
            .borrow_mut()
            .push((default_name.to_string(), default_dir.map(Path::to_path_buf)));
        self.save_file_returns.borrow_mut().take()
    }

    fn pick_file(&self, default_dir: Option<&Path>) -> Option<PathBuf> {
        self.pick_file_calls
            .borrow_mut()
            .push(default_dir.map(Path::to_path_buf));
        self.pick_file_returns.borrow_mut().take()
    }
}

// ---------- current() -----------------------------------------------------

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

/// Wake the tray's UI-thread loop so work queued for it (see
/// `menubar::actions::run_ui_tasks`) runs now. Only the Windows loop blocks between
/// ticks; the macOS and GTK loops tick on a timer, so this is a no-op there.
pub(crate) fn wake_ui_thread() {
    #[cfg(target_os = "windows")]
    windows::wake_ui_thread();
}

// The single IR→muri menu translator, shared by every platform's tray backend
// (macOS's bespoke run loop in `menubar`, plus the Linux/Windows `MenuBackend`
// impls). muri renders identically on all three, so there is exactly one
// `MenuTree` → live-menu path.
pub(crate) mod render;

// "Renew login…" sign-in window (wry) + default-browser opener.
mod sign_in;

// Test-only failure-injection seam for the active-slot write, checked once in
// `providers::claude::active_slot_write` before either backend (keychain or
// credentials file) is touched. Lets a test arm the next write to fail so the
// apply_account rollback path (never a half-applied switch) is exercisable on
// every CI platform. Not compiled into production builds.
#[cfg(test)]
pub(crate) mod test_secret_seam {
    use std::cell::Cell;
    thread_local! {
        // THREAD-LOCAL, one-shot: `apply_account` (and its `set`) runs
        // synchronously on the arming test's own thread, so a parallel test's
        // `set` on another thread can never consume this failure.
        static FAIL_NEXT_SET: Cell<bool> = const { Cell::new(false) };
    }
    pub(crate) fn arm_set_failure() {
        FAIL_NEXT_SET.with(|f| f.set(true));
    }
    /// Consume the armed failure (true at most once per `arm_set_failure`).
    pub(crate) fn take_set_failure() -> bool {
        FAIL_NEXT_SET.with(|f| f.replace(false))
    }
}

/// Make the next active-slot write on this thread fail (see
/// `providers::claude::active_slot_write`).
#[cfg(test)]
pub(crate) fn arm_keychain_set_failure() {
    test_secret_seam::arm_set_failure();
}

/// Shared Unix chmod backing `Platform::secure_permissions` on both macOS and
/// Linux: `0700` for a directory, `0600` for a file, based on the path's
/// actual file type rather than a caller-supplied mode. Lives here (rather
/// than in `macos.rs`) because macOS and Linux are mutually-exclusive
/// `cfg(target_os = ...)` modules that never compile together — a helper
/// defined in one wouldn't be visible from the other.
#[cfg(unix)]
fn secure_permissions_unix(path: &Path) -> Result<()> {
    use anyhow::Context;
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path)
        .with_context(|| format!("stat {} for secure_permissions", path.display()))?;
    let mode = if meta.is_dir() { 0o700 } else { 0o600 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {} for secure_permissions", path.display()))
}

/// Return the platform impl for this OS. Panics only in the impossible case
/// of an unsupported target that got past the cfg guard.
pub(crate) fn current() -> Box<dyn Platform> {
    #[cfg(target_os = "macos")]
    return Box::new(macos::MacOsPlatform::new());
    #[cfg(target_os = "linux")]
    return Box::new(linux::LinuxPlatform::new());
    #[cfg(target_os = "windows")]
    return Box::new(windows::WindowsPlatform::new());
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    compile_error!("unsupported target OS");
}

// ---------------------------------------------------------------------------
// secure_permissions_unix — the only guard on secret-file permissions on
// macOS + Linux. Pinned so a refactor that quietly stops chmod'ing (e.g.
// "simplify" to always return Ok) is caught by a red test, not by an
// incident.
// ---------------------------------------------------------------------------

#[cfg(all(test, unix))]
mod tests {
    use super::secure_permissions_unix;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn process_generation_compares_instants_across_zones() {
        use super::{compare_generation, parse_lstart, Generation};
        let utc = chrono::FixedOffset::east_opt(0).unwrap();
        let plus2 = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        let actual = parse_lstart("Tue Nov  3 10:00:00 2026");
        assert!(actual.is_some());
        // Recorded in UTC, or in our +02:00 zone: same process either way.
        assert_eq!(
            compare_generation("Tue Nov  3 10:00:00 2026", actual, utc),
            Generation::Same
        );
        assert_eq!(
            compare_generation("Tue Nov  3 12:00:00 2026", actual, plus2),
            Generation::Same
        );
        // A whole-hour gap we can't explain by our zone may be Codex's zone.
        assert_eq!(
            compare_generation("Tue Nov  3 15:00:00 2026", actual, utc),
            Generation::Unknown
        );
        // Any other gap is a different process.
        assert_eq!(
            compare_generation("Tue Nov  3 10:00:07 2026", actual, utc),
            Generation::Different
        );
        // Another locale's rendering, or no live reading: can't tell.
        assert_eq!(
            compare_generation("Di  3 Nov 10:00:00 2026", actual, utc),
            Generation::Unknown
        );
        assert_eq!(
            compare_generation("Tue Nov  3 10:00:00 2026", None, utc),
            Generation::Unknown
        );
    }

    #[test]
    fn a_generation_recorded_in_another_locale_and_zone_is_still_alive() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        // Codex recorded its start under C/UTC; we run in the user's zone.
        let output = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "lstart="])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .output()
            .unwrap();
        let start = String::from_utf8(output.stdout).unwrap();
        let alive = super::daemon_instance_alive(pid, start.trim());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(alive.unwrap(), "a live daemon was reported stopped");
    }

    #[test]
    fn kill_tree_kills_a_grandchild_too() {
        use std::io::BufRead;
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "sleep 30 & echo $!; wait"])
            .stdout(std::process::Stdio::piped());
        let mut child = super::own_process_group(&mut command).spawn().unwrap();
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grandchild: libc::pid_t = line.trim().parse().unwrap();
        super::kill_tree(&mut child);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        // Gone, or an exited zombie awaiting reaping by init.
        let alive = || {
            let out = std::process::Command::new("ps")
                .args(["-p", &grandchild.to_string(), "-o", "stat="])
                .output()
                .unwrap();
            let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
            !stat.is_empty() && !stat.starts_with('Z')
        };
        while alive() {
            assert!(
                std::time::Instant::now() < deadline,
                "grandchild {grandchild} survived kill_tree"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    #[test]
    fn daemon_pid_guard_rejects_group_and_wrapping_pids() {
        // 0 and 1 would signal our process group / init; anything above
        // i32::MAX wraps to a negative pid_t (kill(-n) signals a group).
        for pid in [0u32, 1, i32::MAX as u32 + 1, u32::MAX] {
            let e = super::daemon_instance_alive(pid, "x").unwrap_err();
            assert!(e.to_string().contains("invalid daemon PID"), "{pid}: {e}");
            let e = super::graceful_daemon_signal(pid, "x").unwrap_err();
            assert!(e.to_string().contains("invalid daemon PID"), "{pid}: {e}");
        }
        // A sane pid with no recorded generation is rejected before any ps.
        let e = super::daemon_instance_alive(std::process::id(), "").unwrap_err();
        assert!(e.to_string().contains("missing daemon generation"), "{e}");
    }

    #[test]
    fn exited_unreaped_daemon_does_not_block_handoff() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let output = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "lstart="])
            .output()
            .unwrap();
        let start = String::from_utf8(output.stdout).unwrap();
        child.kill().unwrap();
        // Deliberately do not reap: this reproduces the daemon parent's zombie.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let exited = loop {
            if !super::daemon_instance_alive(pid, start.trim()).unwrap() {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        child.wait().unwrap();
        assert!(exited, "unreaped exited daemon blocked handoff");
    }

    #[test]
    fn daemon_exit_verification_tracks_process_generation() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let output = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "lstart="])
            .output()
            .unwrap();
        let start = String::from_utf8(output.stdout).unwrap();
        let token = serde_json::json!({"pid": pid, "start": start.trim()}).to_string();
        let alive = super::daemon_instance_alive(pid, start.trim());
        let pending = crate::providers::ClientHandoff::verify_handoff_stopped(
            &crate::providers::codex::CodexProvider,
            &token,
        );
        let wrong_generation = super::daemon_instance_alive(pid, "Thu Jan  1 00:00:07 1970");
        let unknown_generation = super::daemon_instance_alive(pid, "not a start time");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(alive.unwrap());
        assert!(pending.is_err());
        assert!(!wrong_generation.unwrap());
        // An unparseable record is "can't tell", never "stopped".
        assert!(unknown_generation.is_err());
        assert!(!super::daemon_instance_alive(pid, start.trim()).unwrap());
        crate::providers::ClientHandoff::verify_handoff_stopped(
            &crate::providers::codex::CodexProvider,
            &token,
        )
        .unwrap();
    }

    #[test]
    fn secure_permissions_unix_chmods_regular_file_to_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        std::fs::write(&path, b"shh").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        secure_permissions_unix(&path).expect("chmod should succeed on an existing file");

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "file mode should be exactly 0600");
    }

    #[test]
    fn secure_permissions_unix_chmods_directory_to_0700() {
        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("secretdir");
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

        secure_permissions_unix(&path).expect("chmod should succeed on an existing dir");

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "dir mode should be exactly 0700");
    }

    #[test]
    fn secure_permissions_unix_errors_on_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");

        // Pinning current behavior: stat fails before any chmod is attempted,
        // so a missing path is a loud error, not a silent no-op success.
        let err = secure_permissions_unix(&missing)
            .expect_err("a missing path must not be treated as already-secure");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("secure_permissions"),
            "error should identify the operation: {msg}"
        );
    }
}

/// Spawn `command`'s child as the leader of its own process group, so
/// [`kill_tree`] can reach any descendant it starts (a `codex` launcher shim
/// runs the real binary as a grandchild). Windows has no group to set up:
/// `kill_tree` walks the tree there instead.
pub(crate) fn own_process_group(command: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
}

/// Kill `child` and its descendants, then reap `child`. Precondition: the
/// child was spawned through [`own_process_group`], so on Unix its group id
/// is its own pid and no unrelated group can be signalled. The child is not
/// reaped before the group kill, so its pid cannot have been reused.
pub(crate) fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    // SAFETY: plain syscall on the child's own group; ESRCH is harmless.
    unsafe {
        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        // Before the parent dies, so the tree is still linked to it.
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Request a bounded Codex restart after checking the PID generation.
/// Returns false on hosts that use the daemon control endpoint instead.
pub(crate) fn graceful_drain_is_idempotent() -> bool {
    cfg!(unix)
}

#[cfg(unix)]
pub(crate) fn graceful_daemon_signal(pid: u32, expected_start: &str) -> Result<bool> {
    anyhow::ensure!(
        daemon_instance_alive(pid, expected_start)?,
        "daemon process changed before drain"
    );
    // Enter shutdown, then promptly escalate instead of rejecting input for
    // an unbounded active-turn drain. Recheck generation before each signal.
    for _ in 0..2 {
        if !daemon_instance_alive(pid, expected_start)? {
            return Ok(true);
        }
        let result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(true);
            }
            return Err(error.into());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while daemon_instance_alive(pid, expected_start)? {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "Codex restart stop timed out"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    Ok(true)
}

/// A missing control socket is not proof that the process released its sessions.
///
/// The recorded generation is Codex's own `ps -o lstart=` rendering, made in
/// Codex's locale and time zone. An exact match with ours proves the same
/// process; otherwise both sides are compared as instants (see
/// [`compare_generation`]). `Ok(false)` only when the process is gone or is
/// provably a different one; an `Err` when the generation can't be compared,
/// so a handoff waits rather than treating a live daemon as stopped.
#[cfg(unix)]
pub(crate) fn daemon_instance_alive(pid: u32, expected_start: &str) -> Result<bool> {
    anyhow::ensure!(pid > 1 && pid <= i32::MAX as u32, "invalid daemon PID");
    anyhow::ensure!(!expected_start.is_empty(), "missing daemon generation");
    let Some((status, start)) = ps_status_and_start(pid, false)? else {
        return Ok(false);
    };
    // Zombies have exited and released descriptors, even before parent reaping.
    if status.starts_with('Z') {
        return Ok(false);
    }
    if start == expected_start.trim() {
        return Ok(true);
    }
    // Same process rendered in another locale/zone? Ask ps again in a fixed
    // one so our side is an exact instant.
    let utc_start = match ps_status_and_start(pid, true)? {
        Some((_, s)) => parse_lstart(&s),
        // Exited between the two reads.
        None => return Ok(false),
    };
    // Our zone's offset at the moment the process started (DST-correct).
    let local = utc_start.map_or_else(
        || *chrono::Local::now().offset(),
        |a| chrono::TimeZone::offset_from_utc_datetime(&chrono::Local, &a),
    );
    match compare_generation(expected_start, utc_start, local) {
        Generation::Same => Ok(true),
        Generation::Different => Ok(false),
        Generation::Unknown => Err(anyhow::anyhow!(
            "cannot verify the daemon's process generation (recorded start time \
             {expected_start:?} is not comparable with ps output)"
        )),
    }
}

/// `(stat, lstart)` for `pid`, or `None` when no such process exists. With
/// `fixed`, ps runs under `LC_ALL=C TZ=UTC` so the start time is a C-locale
/// UTC rendering.
#[cfg(unix)]
fn ps_status_and_start(pid: u32, fixed: bool) -> Result<Option<(String, String)>> {
    let mut cmd = std::process::Command::new("ps");
    cmd.args(["-p", &pid.to_string(), "-o", "stat=", "-o", "lstart="]);
    if fixed {
        cmd.env("LC_ALL", "C").env("TZ", "UTC");
    }
    let output = cmd.output()?;
    if !output.status.success() {
        anyhow::ensure!(
            output.status.code() == Some(1) && output.stdout.is_empty(),
            "could not inspect daemon process"
        );
        return Ok(None);
    }
    let actual = String::from_utf8(output.stdout)?;
    let (status, start) = actual
        .trim()
        .split_once(char::is_whitespace)
        .ok_or_else(|| anyhow::anyhow!("invalid daemon process status"))?;
    Ok(Some((status.to_string(), start.trim().to_string())))
}

/// Outcome of comparing a recorded process generation with the live one.
#[derive(Debug, PartialEq, Eq)]
enum Generation {
    Same,
    Different,
    /// The two can't be compared (unrecognised format, or an offset that may
    /// just be a different time zone).
    Unknown,
}

/// Parse a C-locale `ps -o lstart` value (`"Tue Nov  3 10:00:00 2026"`).
fn parse_lstart(s: &str) -> Option<chrono::NaiveDateTime> {
    let norm = s.split_whitespace().collect::<Vec<_>>().join(" ");
    chrono::NaiveDateTime::parse_from_str(&norm, "%a %b %e %H:%M:%S %Y").ok()
}

/// Compare the recorded `expected` lstart with the live process's start
/// (`actual_utc`, a UTC wall time). `expected` is read as wall time in our
/// zone (`local`) and in UTC; either landing on the same second is the same
/// process. A gap that is a whole number of quarter hours within ±14 h could
/// be Codex running in another zone, so that is `Unknown`, as is a recorded
/// value in a format we can't parse (another locale) or no live reading.
fn compare_generation(
    expected: &str,
    actual_utc: Option<chrono::NaiveDateTime>,
    local: chrono::FixedOffset,
) -> Generation {
    let (Some(expected), Some(actual)) = (parse_lstart(expected), actual_utc) else {
        return Generation::Unknown;
    };
    let as_local_utc = expected - chrono::Duration::seconds(i64::from(local.local_minus_utc()));
    if as_local_utc == actual || expected == actual {
        return Generation::Same;
    }
    let gap = (expected - actual).num_seconds().abs();
    if gap <= 14 * 3600 && gap % (15 * 60) == 0 {
        Generation::Unknown
    } else {
        Generation::Different
    }
}

#[cfg(windows)]
pub(crate) fn daemon_instance_alive(pid: u32, expected_start: &str) -> Result<bool> {
    windows::daemon_instance_alive(pid, expected_start)
}

#[cfg(not(unix))]
pub(crate) fn graceful_daemon_signal(_pid: u32, _expected_start: &str) -> Result<bool> {
    Ok(false)
}

/// Run `fut` to completion on this thread, parking between polls. Enough for
/// the one future it drives (rfd's dialog answer, completed by rfd's own
/// thread), so no async runtime is pulled in for it.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}
