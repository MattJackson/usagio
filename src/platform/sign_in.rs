//! usagio's own sign-in window: the OS's web engine via wry (WKWebView on
//! macOS, WebView2 on Windows, WebKitGTK on Linux), one persistent cookie
//! store per account. Each account keeps its own vendor session here — apart
//! from the user's everyday browser, which is usually signed in as someone
//! else — so renewing is normally a single "Authorize" click.
//!
//! Must be opened on the UI thread (menu clicks already run there). The window
//! closes itself once the flow finishes; closing it first cancels the flow.
//! Reached through `Platform::open_sign_in_window`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{bail, Context, Result};

use crate::login::Progress;

pub(super) fn available() -> bool {
    imp::available()
}

thread_local! {
    /// Cookie stores of the sign-in windows open on this (the UI) thread. A
    /// sweep never deletes these: the window's web view still uses them.
    static OPEN: RefCell<Vec<[u8; 16]>> = const { RefCell::new(Vec::new()) };
}

fn window_opened(id: [u8; 16]) {
    OPEN.with(|o| o.borrow_mut().push(id));
}

/// The window using store `id` closed (its web view is dropped): sweep, so a
/// failed or cancelled "Sign in to a new account…" leaves no store behind.
fn window_closed(id: [u8; 16]) {
    OPEN.with(|o| {
        let mut o = o.borrow_mut();
        if let Some(i) = o.iter().position(|x| *x == id) {
            o.remove(i);
        }
    });
    crate::menubar::signin::sweep_sign_in_stores_later();
}

fn is_open(id: &[u8; 16]) -> bool {
    OPEN.with(|o| o.borrow().contains(id))
}

pub(super) fn sweep(keep: HashSet<[u8; 16]>) {
    if !imp::available() {
        return;
    }
    imp::sweep(keep);
}

/// The store id a per-account web data folder is named for (32 lowercase hex
/// digits, see `crate::login::store_dir`); `None` for anything else.
fn store_id_of_dir_name(name: &str) -> Option<[u8; 16]> {
    if name.len() != 32 || !name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&name[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(id)
}

/// Remove the store folders in `dir` that `drop` selects. Only folders named
/// like a store id are touched. Returns how many were removed.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn sweep_store_dirs(dir: &std::path::Path, drop: impl Fn(&[u8; 16]) -> bool) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(store_id_of_dir_name) else {
            continue;
        };
        if !drop(&id) || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        match std::fs::remove_dir_all(entry.path()) {
            Ok(()) => removed += 1,
            Err(e) => crate::logging::log(&format!(
                "event=sign_in_store_remove_failed store={} reason={e}",
                name.to_string_lossy()
            )),
        }
    }
    removed
}

/// [`sweep_store_dirs`] over `<config>/webview` (Windows/Linux).
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn sweep_webview_dir(keep: &HashSet<[u8; 16]>) {
    let Ok(dir) = crate::store::config_dir().map(|d| d.join("webview")) else {
        return;
    };
    sweep_store_dirs(&dir, |id| !keep.contains(id) && !is_open(id));
}

pub(super) fn open(
    title: &str,
    url: &str,
    slug: &str,
    key: &str,
    prefill_email: Option<&str>,
    progress: Arc<Progress>,
) -> Result<()> {
    imp::open(title, url, slug, key, prefill_email, progress)
}

/// Init script for every sign-in and account window: fill the page's email
/// box with `email` once (React-controlled inputs need the native value
/// setter and an `input` event), never over what's already there or what the
/// user cleared. Empty without an email.
fn prefill_script(email: Option<&str>) -> String {
    let Some(email) = email.filter(|e| e.contains('@')) else {
        return String::new();
    };
    let want = serde_json::to_string(email).unwrap_or_default();
    format!(
        r#"(() => {{
  const want = {want};
  const sel = 'input[type=email], input[name=email], input[name=username], input[autocomplete=email], input[autocomplete=username]';
  const fill = () => {{
    const el = document.querySelector(sel);
    if (!el || el.value || el.dataset.usagioFilled) return;
    el.dataset.usagioFilled = '1';
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(el, want);
    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
  }};
  const start = () => {{
    new MutationObserver(fill).observe(document.documentElement, {{ childList: true, subtree: true }});
    fill();
  }};
  if (document.documentElement) start(); else document.addEventListener('DOMContentLoaded', start);
}})();"#
    )
}

/// The IPC message the page sends for Ctrl+W (Windows; see `imp::open`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const CLOSE_MESSAGE: &str = "usagio:close";

/// Init script: Ctrl+W asks the window to close (Windows, where WebView2
/// keeps keystrokes from the native window).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn close_shortcut_script() -> String {
    format!(
        r#"document.addEventListener('keydown', (e) => {{
  if ((e.ctrlKey || e.metaKey) && (e.key === 'w' || e.key === 'W')) {{
    e.preventDefault();
    window.ipc.postMessage({msg});
  }}
}}, true);"#,
        msg = serde_json::to_string(CLOSE_MESSAGE).unwrap_or_default()
    )
}

/// Ctrl+W (the primary modifier + W) closes a sign-in or account window, as
/// its close button does. macOS gets ⌘W from the window's Close menu item.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_close_shortcut(primary_modifier: bool, key: char) -> bool {
    primary_modifier && key.eq_ignore_ascii_case(&'w')
}

/// Open `url` in the user's default browser.
pub(super) fn open_url(url: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(target_os = "linux")]
    let mut cmd = std::process::Command::new("xdg-open");
    // Not `cmd /C start`: cmd.exe would split the URL at its `&`s.
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    let mut child = cmd.arg(url).spawn().context("opening the browser")?;
    // `xdg-open` may run a foreground (text-mode / $BROWSER) browser that
    // doesn't return until it exits, and this is called on the UI thread:
    // reap it in the background instead of blocking the tray loop.
    #[cfg(target_os = "linux")]
    {
        // Still catch a fast failure (no handler / no browser: xdg-open exits
        // 3/4 within milliseconds) so the caller can report it.
        let grace = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if !status.success() => {
                    bail!("opening the browser failed ({status})")
                }
                Ok(Some(_)) => return Ok(()),
                Ok(None) if std::time::Instant::now() < grace => {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Ok(None) | Err(_) => break,
            }
        }
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let status = child.wait().context("opening the browser")?;
        if !status.success() {
            bail!("opening the browser failed ({status})");
        }
        Ok(())
    }
}

const WIDTH: f64 = 520.0;
const HEIGHT: f64 = 760.0;
const POLL_MS: u64 = 300;

#[cfg(target_os = "macos")]
mod imp {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::Arc;

    use anyhow::{Context, Result};
    use block2::RcBlock;
    use objc2::sel;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSApplication, NSBackingStoreType, NSMenu, NSMenuItem, NSWindow, NSWindowStyleMask,
    };
    use objc2_foundation::{
        NSOperatingSystemVersion, NSPoint, NSProcessInfo, NSRect, NSSize, NSString, NSTimer,
    };
    use raw_window_handle::{
        AppKitWindowHandle, HandleError, HasWindowHandle, RawWindowHandle, WindowHandle,
    };
    use wry::{WebView, WebViewBuilder, WebViewBuilderExtDarwin, WebViewExtDarwin};

    use super::{Progress, HEIGHT, POLL_MS, WIDTH};

    /// Remove every WebKit data store of this app not in `keep` and not used
    /// by an open window. Both calls complete on the main run loop.
    pub(crate) fn sweep(keep: std::collections::HashSet<[u8; 16]>) {
        // The class-level store calls don't initialise WebKit themselves. Before any web view
        // exists (the startup sweep) macOS 27 crashes on WebKit's missing main run loop, so
        // touch the default store first: it runs WebKit's process initialisation.
        if let Some(mtm) = MainThreadMarker::new() {
            // SAFETY: called on the main thread; the returned store is only dropped.
            let _ = unsafe { objc2_web_kit::WKWebsiteDataStore::defaultDataStore(mtm) };
        }
        let listed = WebView::fetch_data_store_identifiers(move |ids| {
            for id in ids {
                if keep.contains(&id) || super::is_open(&id) {
                    continue;
                }
                WebView::remove_data_store(&id, move |r| {
                    let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
                    crate::logging::log(&match r {
                        Ok(()) => format!("event=sign_in_store_removed store={hex}"),
                        Err(e) => {
                            format!("event=sign_in_store_remove_failed store={hex} reason={e}")
                        }
                    });
                });
            }
        });
        if let Err(e) = listed {
            crate::logging::log(&format!("event=sign_in_store_sweep_failed reason={e}"));
        }
    }

    struct ViewHandle(NonNull<c_void>);

    impl HasWindowHandle for ViewHandle {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let raw = RawWindowHandle::AppKit(AppKitWindowHandle::new(self.0));
            // SAFETY: the view outlives the builder call that borrows it.
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    /// Per-identifier WebKit data stores need macOS 14; before that wry would
    /// silently share one store across every account.
    pub(crate) fn available() -> bool {
        NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion {
            majorVersion: 14,
            minorVersion: 0,
            patchVersion: 0,
        })
    }

    /// ⌘V/⌘C/⌘X/⌘A/⌘Z reach a web view only through the app's Edit menu key
    /// equivalents, and a menu-bar-only app has no main menu — so paste into
    /// the sign-in page silently did nothing. Install a minimal (never shown)
    /// Edit menu once.
    fn ensure_edit_menu(mtm: MainThreadMarker) {
        let app = NSApplication::sharedApplication(mtm);
        if app.mainMenu().is_some() {
            return;
        }
        let edit = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("Edit"));
        for (title, action, key) in [
            ("Undo", sel!(undo:), "z"),
            ("Redo", sel!(redo:), "Z"),
            ("Cut", sel!(cut:), "x"),
            ("Copy", sel!(copy:), "c"),
            ("Paste", sel!(paste:), "v"),
            ("Select All", sel!(selectAll:), "a"),
        ] {
            // SAFETY: standard responder-chain actions with a nil target.
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(key),
                )
            };
            edit.addItem(&item);
        }
        let edit_item = NSMenuItem::new(mtm);
        edit_item.setSubmenu(Some(&edit));
        let main = NSMenu::new(mtm);
        main.addItem(&edit_item);
        // ⌘W closes the window like its close button (a renew is cancelled).
        let window_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("Window"));
        // SAFETY: standard responder-chain action with a nil target.
        let close = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Close"),
                Some(sel!(performClose:)),
                &NSString::from_str("w"),
            )
        };
        window_menu.addItem(&close);
        let window_item = NSMenuItem::new(mtm);
        window_item.setSubmenu(Some(&window_menu));
        main.addItem(&window_item);
        app.setMainMenu(Some(&main));
    }

    pub(crate) fn open(
        title: &str,
        url: &str,
        slug: &str,
        key: &str,
        prefill_email: Option<&str>,
        progress: Arc<Progress>,
    ) -> Result<()> {
        let mtm =
            MainThreadMarker::new().context("the sign-in window must open on the main thread")?;
        let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, HEIGHT));
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        // SAFETY: plain AppKit window construction on the main thread.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // We own the window's lifetime (dropped below), not AppKit's close.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str(title));
        window.center();
        let view = window
            .contentView()
            .context("sign-in window has no content view")?;
        let handle = ViewHandle(NonNull::from(&*view).cast());
        let store = crate::login::store_id(slug, key);
        let webview = WebViewBuilder::new()
            .with_url(url)
            .with_initialization_script(super::prefill_script(prefill_email))
            .with_data_store_identifier(store)
            .build(&handle)
            .context("creating the sign-in web view")?;
        super::window_opened(store);
        ensure_edit_menu(mtm);
        window.makeKeyAndOrderFront(None);
        // A menu-bar (accessory) app must activate to bring a window forward.
        #[allow(deprecated)]
        NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);

        let slot = RefCell::new(Some((window, webview)));
        let tick = RcBlock::new(move |timer: NonNull<NSTimer>| {
            let mut slot = slot.borrow_mut();
            let Some((window, _)) = slot.as_ref() else {
                return;
            };
            // Hidden (minimized, or the app hidden with ⌘H) isn't closed.
            let closed_by_user = !window.isVisible()
                && !window.isMiniaturized()
                && !NSApplication::sharedApplication(mtm).isHidden();
            if !progress.is_finished() && !closed_by_user {
                return;
            }
            if closed_by_user {
                progress.cancel();
            }
            if let Some((window, webview)) = slot.take() {
                drop(webview);
                window.close();
                super::window_closed(store);
            }
            // SAFETY: the run loop retains the timer while it is scheduled.
            unsafe { timer.as_ref().invalidate() };
        });
        // SAFETY: scheduled on the main run loop, which retains it.
        unsafe {
            NSTimer::scheduledTimerWithTimeInterval_repeats_block(
                POLL_MS as f64 / 1000.0,
                true,
                &tick,
            )
        };
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{bail, Context, Result};
    use gtk::glib;
    use gtk::prelude::*;
    use wry::{WebContext, WebViewBuilder, WebViewBuilderExtUnix};

    use super::{Progress, HEIGHT, POLL_MS, WIDTH};

    pub(crate) fn available() -> bool {
        gtk::is_initialized_main_thread()
    }

    pub(crate) fn sweep(keep: std::collections::HashSet<[u8; 16]>) {
        super::sweep_webview_dir(&keep);
    }

    pub(crate) fn open(
        title: &str,
        url: &str,
        slug: &str,
        key: &str,
        prefill_email: Option<&str>,
        progress: Arc<Progress>,
    ) -> Result<()> {
        if !gtk::is_initialized_main_thread() {
            bail!("GTK isn't running on this thread");
        }
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title(title);
        window.set_default_size(WIDTH as i32, HEIGHT as i32);
        window.set_position(gtk::WindowPosition::Center);
        let container = gtk::Box::new(gtk::Orientation::Vertical, 0);
        window.add(&container);
        // GTK keeps toplevels alive after the wrapper drops, so close the
        // never-shown window on the early-error paths instead of leaking it.
        let store = match crate::login::store_dir(slug, key) {
            Ok(store) => store,
            Err(e) => {
                // SAFETY: the window was never shown or handed out; nothing
                // else holds a use of it after this early return.
                unsafe { window.destroy() };
                return Err(e);
            }
        };
        let mut context = WebContext::new(Some(store));
        let webview = match WebViewBuilder::new_with_web_context(&mut context)
            .with_url(url)
            .with_initialization_script(super::prefill_script(prefill_email))
            .build_gtk(&container)
            .context("creating the sign-in web view")
        {
            Ok(webview) => webview,
            Err(e) => {
                // SAFETY: as above.
                unsafe { window.destroy() };
                return Err(e);
            }
        };
        let store_id = crate::login::store_id(slug, key);
        super::window_opened(store_id);
        window.show_all();
        window.present();

        let closed = Rc::new(Cell::new(false));
        {
            let closed = Rc::clone(&closed);
            window.connect_delete_event(move |_, _| {
                closed.set(true);
                glib::Propagation::Proceed
            });
        }
        // Ctrl+W closes the window like its close button (a renew is cancelled).
        window.connect_key_press_event(|w, ev| {
            let ctrl = ev.state().contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let key = ev.keyval().to_unicode().unwrap_or_default();
            if super::is_close_shortcut(ctrl, key) {
                w.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        let slot = RefCell::new(Some((window, webview, context)));
        glib::timeout_add_local(Duration::from_millis(POLL_MS), move || {
            if !progress.is_finished() && !closed.get() {
                return glib::ControlFlow::Continue;
            }
            if closed.get() {
                progress.cancel();
            }
            if let Some((window, webview, context)) = slot.borrow_mut().take() {
                drop(webview);
                drop(context);
                if !closed.get() {
                    window.close();
                }
                super::window_closed(store_id);
            }
            glib::ControlFlow::Break
        });
        Ok(())
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::num::NonZeroIsize;
    use std::sync::{Arc, Once};

    use anyhow::{Context, Result};
    use raw_window_handle::{
        HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle,
    };
    use windows::core::{w, HSTRING};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, KillTimer, LoadCursorW, PostMessageW,
        RegisterClassW, SetForegroundWindow, SetTimer, ShowWindow, CW_USEDEFAULT, IDC_ARROW,
        SW_SHOW, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_TIMER, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };
    use wry::{WebContext, WebView, WebViewBuilder};

    use super::{Progress, HEIGHT, POLL_MS, WIDTH};

    const CLASS: windows::core::PCWSTR = w!("usagio-sign-in");
    const TIMER_ID: usize = 1;

    struct Entry {
        _webview: WebView,
        _context: WebContext,
        progress: Arc<Progress>,
        store: [u8; 16],
    }

    thread_local! {
        static OPEN: RefCell<HashMap<isize, Entry>> = RefCell::new(HashMap::new());
    }

    struct HwndHandle(HWND);

    impl HasWindowHandle for HwndHandle {
        fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
            let hwnd = NonZeroIsize::new(self.0 .0 as isize).ok_or(HandleError::Unavailable)?;
            let raw = RawWindowHandle::Win32(Win32WindowHandle::new(hwnd));
            // SAFETY: the window outlives the builder call that borrows it.
            Ok(unsafe { WindowHandle::borrow_raw(raw) })
        }
    }

    pub(crate) fn available() -> bool {
        true
    }

    pub(crate) fn sweep(keep: std::collections::HashSet<[u8; 16]>) {
        super::sweep_webview_dir(&keep);
    }

    pub(crate) fn open(
        title: &str,
        url: &str,
        slug: &str,
        key: &str,
        prefill_email: Option<&str>,
        progress: Arc<Progress>,
    ) -> Result<()> {
        static REGISTER: Once = Once::new();
        // SAFETY: Win32 calls on the UI thread with valid arguments.
        unsafe {
            // WebView2 needs an STA thread; an already-initialized thread just
            // reports so, which is fine.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let instance = GetModuleHandleW(None).context("GetModuleHandleW")?;
            REGISTER.call_once(|| {
                let class = WNDCLASSW {
                    lpfnWndProc: Some(wndproc),
                    hInstance: instance.into(),
                    lpszClassName: CLASS,
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    ..Default::default()
                };
                RegisterClassW(&class);
            });
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CLASS,
                &HSTRING::from(title),
                WS_OVERLAPPEDWINDOW,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                WIDTH as i32,
                HEIGHT as i32,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .context("creating the sign-in window")?;
            let mut context = WebContext::new(Some(crate::login::store_dir(slug, key)?));
            let webview = match WebViewBuilder::new_with_web_context(&mut context)
                .with_url(url)
                .with_initialization_script(super::prefill_script(prefill_email))
                // WebView2 keeps keystrokes from the window, so the page asks for
                // Ctrl+W and the window closes as its close button does.
                .with_initialization_script(super::close_shortcut_script())
                .with_ipc_handler(move |req: wry::http::Request<String>| {
                    if req.body() == super::CLOSE_MESSAGE {
                        // Inside `open`'s unsafe block: posting to our own window; a
                        // stale handle only makes the call fail.
                        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                })
                .build(&HwndHandle(hwnd))
            {
                Ok(w) => w,
                Err(e) => {
                    let _ = DestroyWindow(hwnd);
                    return Err(e)
                        .context("creating the sign-in web view (is WebView2 installed?)");
                }
            };
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            SetTimer(Some(hwnd), TIMER_ID, POLL_MS as u32, None);
            let store = crate::login::store_id(slug, key);
            super::window_opened(store);
            OPEN.with(|m| {
                m.borrow_mut().insert(
                    hwnd.0 as isize,
                    Entry {
                        _webview: webview,
                        _context: context,
                        progress,
                        store,
                    },
                )
            });
        }
        Ok(())
    }

    fn progress_of(hwnd: HWND) -> Option<Arc<Progress>> {
        OPEN.with(|m| {
            m.borrow()
                .get(&(hwnd.0 as isize))
                .map(|e| Arc::clone(&e.progress))
        })
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TIMER => {
                if progress_of(hwnd).is_some_and(|p| p.is_finished()) {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                if let Some(p) = progress_of(hwnd) {
                    if !p.is_finished() {
                        p.cancel();
                    }
                }
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), TIMER_ID);
                let entry = OPEN.with(|m| m.borrow_mut().remove(&(hwnd.0 as isize)));
                let store = entry.as_ref().map(|e| e.store);
                drop(entry);
                if let Some(store) = store {
                    super::window_closed(store);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_w_closes_and_nothing_else_does() {
        assert!(is_close_shortcut(true, 'w'));
        assert!(is_close_shortcut(true, 'W'));
        assert!(!is_close_shortcut(false, 'w'));
        assert!(!is_close_shortcut(true, 'q'));
        // Windows asks through the page: the script sends the handler's message.
        assert!(close_shortcut_script().contains(&format!("\"{CLOSE_MESSAGE}\"")));
    }

    #[test]
    fn the_prefill_script_carries_the_email_safely_or_is_empty() {
        assert_eq!(prefill_script(None), "");
        assert_eq!(prefill_script(Some("not-an-email")), "");
        let s = prefill_script(Some("dev@example.com"));
        assert!(s.contains("const want = \"dev@example.com\";"), "{s}");
        // Quotes can't break out of the string literal.
        let s = prefill_script(Some("a\"};alert(1);//@x.com"));
        assert!(
            s.contains(r#"const want = "a\"};alert(1);//@x.com";"#),
            "{s}"
        );
    }

    fn hex(id: &[u8; 16]) -> String {
        id.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn store_dir_names_round_trip_and_nothing_else_parses() {
        let id = crate::login::store_id("claude", "dev@example.com");
        assert_eq!(store_id_of_dir_name(&hex(&id)), Some(id));
        assert_eq!(store_id_of_dir_name("not-a-store"), None);
        assert_eq!(store_id_of_dir_name(&hex(&id).to_uppercase()), None);
        assert_eq!(store_id_of_dir_name(&hex(&id)[..30]), None);
    }

    #[test]
    fn a_sweep_removes_only_unkept_store_folders() {
        let td = tempfile::tempdir().unwrap();
        let kept = crate::login::store_id("claude", "kept@example.com");
        let orphan = crate::login::store_id("codex", "gone@example.com");
        for id in [&kept, &orphan] {
            std::fs::create_dir_all(td.path().join(hex(id)).join("Cookies")).unwrap();
        }
        std::fs::create_dir(td.path().join("unrelated")).unwrap();
        let removed = sweep_store_dirs(td.path(), |id| *id != kept);
        assert_eq!(removed, 1);
        assert!(td.path().join(hex(&kept)).is_dir());
        assert!(!td.path().join(hex(&orphan)).exists());
        assert!(
            td.path().join("unrelated").is_dir(),
            "not a store: untouched"
        );
    }

    #[test]
    fn a_sweep_spares_the_store_of_an_open_window() {
        let _home = crate::store::ScopedConfigDir::new();
        let dir = crate::store::config_dir().unwrap().join("webview");
        let open = crate::login::store_id("claude", "open@example.com");
        std::fs::create_dir_all(dir.join(hex(&open))).unwrap();
        window_opened(open);
        sweep_webview_dir(&HashSet::new());
        assert!(dir.join(hex(&open)).is_dir(), "in use by an open window");
        OPEN.with(|o| o.borrow_mut().clear());
        sweep_webview_dir(&HashSet::new());
        assert!(!dir.join(hex(&open)).exists());
    }
}
