//! Tab & window management: child webviews (tabs), navigation normalization
//! (address bar → URL/search), site blocking, and the in-page keyboard
//! shortcut channel (keys pressed inside a webpage are forwarded to the
//! chrome via a cancelled navigation to the `rustbrowser-shortcut` scheme).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::webview::{DownloadEvent, NewWindowResponse, PageLoadEvent, WebviewBuilder};
use tauri::{
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, State, Url, WebviewUrl,
    WebviewWindowBuilder,
};

use crate::db::{db_get_setting, db_set_setting, lock_or_recover, record_history, Db, HISTORY_LIMIT};
use crate::downloads::{
    downloads_dir, filename_from_url, record_download_finish, record_download_start,
    sanitize_filename, unique_download_path,
};

/// Height of the browser chrome (tab strip + navbar + bookmark bar) in logical px.
pub const TOOLBAR_H: f64 = 106.0;
/// Height of the bookmark row inside the chrome.
pub const BOOKMARK_H: f64 = 28.0;
/// Chrome height when the bookmark bar is hidden (and Find is closed).
pub const CHROME_H_MIN: f64 = TOOLBAR_H - BOOKMARK_H;

/// Maximum number of closed tabs remembered per window (Ctrl+Shift+T).
pub const CLOSED_TAB_LIMIT: usize = 25;

/// Custom scheme used to forward keyboard shortcuts pressed inside a webpage
/// to the chrome window. The navigation is always cancelled in
/// `on_navigation`; it is never loaded.
pub const SHORTCUT_SCHEME: &str = "rustbrowser-shortcut";

/// Verifies a shortcut URL against the per-launch nonce and returns the
/// requested action. `on_navigation` only emits `"page-shortcut"` when the
/// `t` query parameter matches the injected nonce, so untrusted websites
/// cannot spoof browser shortcuts.
pub fn shortcut_action(url: &Url, nonce: &str) -> Option<String> {
    if url.scheme() != SHORTCUT_SCHEME {
        return None;
    }
    let mut token: Option<String> = None;
    let mut action: Option<String> = None;
    for (k, v) in url.query_pairs() {
        if k == "t" {
            token = Some(v.into_owned());
        } else if k == "a" {
            action = Some(v.into_owned());
        }
    }
    if token.as_deref() != Some(nonce) {
        return None;
    }
    action
}

#[derive(Clone, Default)]
pub struct Blocked(pub Arc<Mutex<Vec<String>>>);

#[derive(Clone, Default)]
pub struct Tabs {
    handles: Arc<Mutex<HashMap<String, tauri::Webview>>>,
    titles: Arc<Mutex<HashMap<String, String>>>,
    /// window label -> active tab label
    active: Arc<Mutex<HashMap<String, String>>>,
    /// window label -> tab labels in strip order (left to right)
    order: Arc<Mutex<HashMap<String, Vec<String>>>>,
}

/// Per-window chrome height (logical px). The bookmark bar can be toggled
/// with Ctrl+Shift+B, which changes where child tab webviews start; the
/// height is remembered across resizes and new tabs.
/// Chrome height per window (logical px).
#[derive(Clone, Default)]
pub struct Chrome(Arc<Mutex<HashMap<String, f64>>>);

/// Latest suggestions payload per popup window (`"suggest-<owner>"`),
/// so `suggestions.html` can read its initial items immediately on load
/// without missing early events.
#[derive(Clone, Default)]
pub struct SuggestPopups(Arc<Mutex<HashMap<String, serde_json::Value>>>);

pub fn suggest_popup_label(owner: &str) -> String {
    format!("suggest-{owner}")
}

/// Pending initial tab handed off when tearing a tab out into a new window.
#[derive(Clone)]
pub struct PendingTab {
    pub url: String,
    pub title: String,
    pub zoom: f64,
}

#[derive(Clone, Default)]
pub struct PendingWindowTabs(pub Arc<Mutex<HashMap<String, PendingTab>>>);

/// Tracks which compatible window currently displays a floating drop indicator
/// during a cross-window tab drag.
#[derive(Clone, Default)]
pub struct DragHoverState(pub Arc<Mutex<Option<String>>>);

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct FullscreenInfo {
    pub video_fs: bool,
    pub user_fs: bool,
    pub pre_video_window_fs: bool,
}

/// Tracks both DOM/video fullscreen and user `F11` fullscreen per window so
/// child tab webviews expand to `y = 0` (covering the toolbar/address bar)
/// and restore cleanly when exiting.
#[derive(Clone, Default)]
pub struct FullscreenState(pub Arc<Mutex<HashMap<String, FullscreenInfo>>>);

pub fn is_window_fullscreen_active(fs: &FullscreenState, window_label: &str) -> bool {
    lock_or_recover(&fs.0)
        .get(window_label)
        .map(|info| info.video_fs || info.user_fs)
        .unwrap_or(false)
}

pub fn effective_chrome_height(chrome: &Chrome, fs: &FullscreenState, window_label: &str) -> f64 {
    if is_window_fullscreen_active(fs, window_label) {
        0.0
    } else {
        chrome_height(chrome, window_label)
    }
}

pub fn apply_video_fullscreen_transition(
    info: &mut FullscreenInfo,
    entering: bool,
    os_is_fullscreen: bool,
) -> bool {
    if entering {
        if !info.video_fs {
            info.pre_video_window_fs = info.user_fs || os_is_fullscreen;
        }
        info.video_fs = true;
        true
    } else {
        info.video_fs = false;
        let keep = info.user_fs || info.pre_video_window_fs;
        info.pre_video_window_fs = false;
        keep
    }
}

/// Applies an `F11` toggle and returns `(new_window_fullscreen, should_exit_dom_video_fs)`.
pub fn apply_user_fullscreen_toggle(info: &mut FullscreenInfo, os_is_fullscreen: bool) -> (bool, bool) {
    if info.video_fs {
        info.video_fs = false;
        info.user_fs = false;
        info.pre_video_window_fs = false;
        (false, true)
    } else {
        info.user_fs = !(info.user_fs || os_is_fullscreen);
        (info.user_fs, false)
    }
}

fn sync_video_fullscreen(app: &AppHandle, window_label: &str, entering: bool) {
    let Some(window) = app.get_window(window_label) else {
        return;
    };
    let os_fs = window.is_fullscreen().unwrap_or(false);
    let fs: tauri::State<'_, FullscreenState> = app.state();
    let target_fs = {
        let mut map = lock_or_recover(&fs.0);
        let entry = map.entry(window_label.to_string()).or_default();
        apply_video_fullscreen_transition(entry, entering, os_fs)
    };
    if entering {
        hide_suggest_popup(app, window_label);
    }
    let _ = window.set_fullscreen(target_fs);
    resize_tabs_for_window(&window);
}

fn exit_video_fullscreen_if_active(app: &AppHandle, window_label: &str) {
    let fs: tauri::State<'_, FullscreenState> = app.state();
    let active = lock_or_recover(&fs.0)
        .get(window_label)
        .map(|i| i.video_fs)
        .unwrap_or(false);
    if active {
        sync_video_fullscreen(app, window_label, false);
    }
}

pub fn is_browser_window_label(label: &str) -> bool {
    label == "main" || label.starts_with("win-") || label.starts_with("incognito-")
}

pub fn compatible_drop_target(src_label: &str, dst_label: &str) -> bool {
    src_label != dst_label
        && is_browser_window_label(dst_label)
        && (src_label.starts_with("incognito") == dst_label.starts_with("incognito"))
}

/// Reorders `existing` tab labels according to `requested` (deduplicated),
/// preserving any existing labels absent from `requested` at the end so no
/// tab can ever be dropped during concurrent updates.
pub fn reorder_tab_list(existing: &[String], requested: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(existing.len());
    for l in requested {
        if existing.contains(l) && !out.contains(l) {
            out.push(l.clone());
        }
    }
    for l in existing {
        if !out.contains(l) {
            out.push(l.clone());
        }
    }
    out
}

#[cfg(windows)]
#[repr(C)]
#[derive(Copy, Clone)]
struct Point {
    x: i32,
    y: i32,
}

#[cfg(windows)]
fn cursor_screen_pos() -> Option<(i32, i32)> {
    #[link(name = "user32")]
    extern "system" {
        fn GetCursorPos(lp_point: *mut Point) -> i32;
    }
    let mut pt = Point { x: 0, y: 0 };
    // SAFETY: Valid mutable stack pointer passed to GetCursorPos.
    let ok = unsafe { GetCursorPos(&mut pt) };
    if ok != 0 {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

#[cfg(windows)]
fn root_hwnd_at_point(x: i32, y: i32) -> *mut std::ffi::c_void {
    const GA_ROOT: u32 = 2;
    #[link(name = "user32")]
    extern "system" {
        fn WindowFromPoint(point: Point) -> *mut std::ffi::c_void;
        fn GetAncestor(hwnd: *mut std::ffi::c_void, ga_flags: u32) -> *mut std::ffi::c_void;
    }
    // SAFETY: Standard Win32 hit-testing for screen coordinates.
    unsafe {
        let h = WindowFromPoint(Point { x, y });
        if h.is_null() {
            return std::ptr::null_mut();
        }
        let root = GetAncestor(h, GA_ROOT);
        if root.is_null() {
            h
        } else {
            root
        }
    }
}

#[cfg(windows)]
fn set_hwnd_visible_no_activate(hwnd_ptr: *mut std::ffi::c_void, visible: bool) {
    const SW_HIDE: i32 = 0;
    const SW_SHOWNOACTIVATE: i32 = 4;
    #[link(name = "user32")]
    extern "system" {
        fn ShowWindow(hwnd: *mut std::ffi::c_void, n_cmd_show: i32) -> i32;
    }
    // SAFETY: Caller passes a valid window HWND owned by this process.
    unsafe {
        ShowWindow(hwnd_ptr, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
    }
}

pub fn hide_suggest_popup(app: &AppHandle, owner_label: &str) {
    if let Some(w) = app.get_webview_window(&suggest_popup_label(owner_label)) {
        #[cfg(windows)]
        if let Ok(hwnd) = w.hwnd() {
            set_hwnd_visible_no_activate(hwnd.0, false);
        }
        #[cfg(not(windows))]
        let _ = w.hide();
    }
}

pub fn cleanup_suggest_popup(app: &AppHandle, popups: &SuggestPopups, owner_label: &str) {
    let label = suggest_popup_label(owner_label);
    if let Some(w) = app.get_webview_window(&label) {
        let _ = w.close();
    }
    lock_or_recover(&popups.0).remove(&label);
}

pub fn chrome_height(chrome: &Chrome, window_label: &str) -> f64 {
    lock_or_recover(&chrome.0)
        .get(window_label)
        .copied()
        .unwrap_or(TOOLBAR_H)
}

/// One entry of a window's closed-tab stack (for Ctrl+Shift+T).
#[derive(Clone)]
pub struct ClosedEntry {
    pub url: String,
    pub title: String,
}

#[derive(Clone, Default)]
pub struct ClosedTabs(Arc<Mutex<HashMap<String, Vec<ClosedEntry>>>>);

/// Whether a URL is an internal/blank page (`""`, `about:*`, `tauri:*`, or
/// `http(s)://tauri.localhost/*` where Tauri serves bundled assets on Windows).
/// Internal URLs are hidden from the address bar, history, session restore,
/// bookmarks, and the closed-tab stack.
pub fn is_internal_url(url: &str) -> bool {
    let t = url.trim();
    if t.is_empty() {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("about:") || lower.starts_with("tauri:") {
        return true;
    }
    if let Ok(parsed) = Url::parse(t) {
        if parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("tauri.localhost"))
        {
            return true;
        }
    }
    false
}

/// Whether a closed tab should be remembered: never for incognito windows,
/// never for empty/`about:`/internal pages.
pub fn recordable_closed(window_label: &str, url: &str) -> bool {
    !window_label.starts_with("incognito") && !is_internal_url(url)
}

/// Pushes onto the closed-tab stack, evicting the oldest entry past the cap.
pub fn push_closed_entry(stack: &mut Vec<ClosedEntry>, entry: ClosedEntry) {
    stack.push(entry);
    if stack.len() > CLOSED_TAB_LIMIT {
        stack.remove(0);
    }
}

/// Maps a Ctrl+1..9 digit to a 0-based tab index. `9` always targets the
/// LAST tab; digits beyond the tab count (and `0`) resolve to `None`.
pub fn resolve_tab_index(digit: u8, count: usize) -> Option<usize> {
    if digit == 9 {
        return count.checked_sub(1);
    }
    if digit == 0 {
        return None;
    }
    let idx = (digit - 1) as usize;
    if idx < count {
        Some(idx)
    } else {
        None
    }
}

/// Chrome-standard Ctrl+Enter completion: a bare single word `foo` becomes
/// `https://www.foo.com`. Anything with spaces, dots, slashes (or `localhost`)
/// passes through unchanged.
pub fn complete_domain(input: &str) -> String {
    let t = input.trim();
    if t.is_empty()
        || t.contains(' ')
        || t.contains('.')
        || t.contains('/')
        || t.eq_ignore_ascii_case("localhost")
    {
        return t.to_string();
    }
    format!("https://www.{t}.com")
}

/* ---------------- search engines ---------------- */

pub const DEFAULT_SEARCH_ENGINE: &str = "google";

/// (id, search URL template with {q} placeholder). Order matters only for the
/// settings dropdown.
pub const SEARCH_ENGINES: [(&str, &str); 4] = [
    ("google", "https://www.google.com/search?q={q}"),
    ("duckduckgo", "https://duckduckgo.com/?q={q}"),
    ("bing", "https://www.bing.com/search?q={q}"),
    ("brave", "https://search.brave.com/search?q={q}"),
];

pub fn search_engine_url(engine: &str, query: &str) -> String {
    let template = SEARCH_ENGINES
        .iter()
        .find(|(id, _)| *id == engine)
        .map(|(_, t)| *t)
        .unwrap_or(SEARCH_ENGINES[0].1);
    template.replace("{q}", &urlencode(query))
}

/// Reads the configured search engine from settings (falling back to Google).
pub fn configured_search_engine(db: &Db) -> String {
    db_get_setting(db, "search_engine").unwrap_or_else(|| DEFAULT_SEARCH_ENGINE.to_string())
}

/* ---------------- URL helpers ---------------- */

/// Normalizes address-bar input: full URLs pass through, bare domains get
/// https://, anything else becomes a search with the configured engine.
pub fn normalize_input(raw: &str, engine: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("about:")
        || lower.starts_with("file:")
    {
        return t.to_string();
    }
    if !t.contains(' ') && (t.contains('.') || lower.starts_with("localhost")) {
        return format!("https://{t}");
    }
    search_engine_url(engine, t)
}

pub fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

pub fn host_blocked(blocked: &Blocked, url: &Url) -> bool {
    let host = match url.host_str() {
        Some(h) => h.to_lowercase(),
        None => return false,
    };
    let list = lock_or_recover(&blocked.0);
    list.iter()
        .any(|b| host == *b || host.ends_with(&format!(".{b}")))
}

/* ---------------- in-page keyboard shortcuts ---------------- */

/// Injected into every page loaded in a tab webview (main frame). Intercepts
/// the browser shortcuts and forwards them to Rust by navigating to the
/// `rustbrowser-shortcut` scheme, which `on_navigation` cancels while
/// dispatching an event to the owning chrome window. Runs before page
/// scripts and never throws into the page.
/// The interceptor never touches page-native editing/scrolling keys
/// (Ctrl+C/V/X/A/Z/Y, Ctrl+P, Space, Home/End, bare arrows) — only the
/// browser shortcuts listed here are forwarded.
pub const SHORTCUT_SCRIPT: &str = r#"
(function () {
  if (window.__rustbrowserShortcuts) return;
  window.__rustbrowserShortcuts = true;
  window.addEventListener('keydown', function (e) {
    try {
      // only real key presses count: page scripts can dispatch synthetic
      // KeyboardEvents (e.isTrusted === false) to fire browser shortcuts
      // (close tabs, open windows, etc.) without the user's consent
      if (!e.isTrusted) return;
      if (e.isComposing) return;
      var k = (e.key || '').toLowerCase();
      var mod = e.ctrlKey || e.metaKey;
      var a = null;
      if (e.altKey && !mod) {
        // Alt navigation only (never Alt+F4 — just these)
        if (e.key === 'ArrowLeft') a = 'back';
        else if (e.key === 'ArrowRight') a = 'fwd';
        else if (e.key === 'Home') a = 'home';
        else if (k === 'd') a = 'addr';
      } else if (mod) {
        if (k === 'tab') a = e.shiftKey ? 'tab-prev' : 'tab-next';
        else if (/^[1-9]$/.test(k)) a = 'tab-' + k;
        else if (k === 'pagedown') a = 'tab-next';
        else if (k === 'pageup') a = 'tab-prev';
        else if (k === 'r') a = e.shiftKey ? 'reload-hard' : 'reload';
        else if (k === 'f5') a = 'reload-hard';
        else if (k === 't') a = e.shiftKey ? 'tab-reopen' : 'tab-new';
        else if (k === 'n') a = e.shiftKey ? 'window-incognito' : 'window-new';
        else if (k === 'w' || k === 'f4') a = 'tab-close';
        else if (k === 'l') a = 'addr';
        else if (k === 'f') a = 'find';
        else if (k === 'd') a = 'bookmark';
        else if (k === 'h') a = 'panel-history';
        else if (k === 'j') a = 'panel-downloads';
        else if (k === 'g') a = e.shiftKey ? 'find-prev' : 'find-next';
        else if (k === 'b' && e.shiftKey) a = 'toggle-bookmarks';
        else if (k === ',') a = 'panel-settings';
        else if (k === '+' || k === '=') a = 'zoom-in';
        else if (k === '-') a = 'zoom-out';
        else if (k === '0') a = 'zoom-reset';
      } else {
        if (k === 'f5') a = 'reload';
        else if (k === 'f6') a = 'addr';
        else if (k === 'f11') a = 'fullscreen';
        else if (k === 'f3') a = e.shiftKey ? 'find-prev' : 'find-next';
      }
      if (!a) return;
      e.preventDefault();
      e.stopPropagation();
      if (e.stopImmediatePropagation) e.stopImmediatePropagation();
      // __RUSTBROWSER_NONCE__ is replaced with a per-launch random secret at
      // injection time; on_navigation rejects shortcut events that don't
      // carry it, so untrusted pages cannot spoof shortcuts
      location.href = 'rustbrowser-shortcut://go?t=__RUSTBROWSER_NONCE__&a=' + encodeURIComponent(a);
    } catch (err) { /* never break the page */ }
  }, true);
})();
"#;

/// Binds a fresh random nonce into [`SHORTCUT_SCRIPT`], replacing the
/// `__RUSTBROWSER_NONCE__` placeholder inside the IIFE closure.
pub fn shortcut_script_for(nonce: &str) -> String {
    SHORTCUT_SCRIPT.replace("__RUSTBROWSER_NONCE__", nonce)
}

/* ---------------- tab management ---------------- */

fn set_active(tabs: &Tabs, window_label: &str, tab_label: &str) {
    lock_or_recover(&tabs.active)
        .insert(window_label.to_string(), tab_label.to_string());
}

/// Drops every registry entry belonging to a window (called on window destroy).
fn cleanup_window(tabs: &Tabs, window_label: &str) {
    let mut handles = lock_or_recover(&tabs.handles);
    let mut removed: Vec<String> = Vec::new();
    handles.retain(|l, wv| {
        let keep = wv.window().label() != window_label;
        if !keep {
            removed.push(l.clone());
        }
        keep
    });
    drop(handles);
    let mut titles = lock_or_recover(&tabs.titles);
    for l in removed {
        titles.remove(&l);
    }
    lock_or_recover(&tabs.active).remove(window_label);
    lock_or_recover(&tabs.order).remove(window_label);
}

pub fn get_webview(app: &AppHandle, label: &str) -> Result<tauri::Webview, String> {
    app.get_webview(label)
        .ok_or_else(|| format!("webview '{label}' not found"))
}

/// Creates a child webview (a tab) inside the given window.
/// Incognito windows (label starts with "incognito") get isolated,
/// non-persistent tabs and their history/downloads are never recorded.
#[allow(clippy::too_many_arguments)]
pub fn create_tab(
    app: &AppHandle,
    parent: &tauri::Window,
    tabs: &Tabs,
    blocked: &Blocked,
    db: &Db,
    chrome: &Chrome,
    label: &str,
    url: Option<String>,
) -> Result<tauri::Webview, String> {
    let size = parent.inner_size().map_err(|e| e.to_string())?;
    let scale = parent.scale_factor().unwrap_or(1.0);
    let w = size.width as f64 / scale;
    let h = size.height as f64 / scale;
    let is_incognito = parent.label().starts_with("incognito");
    let engine = configured_search_engine(db);
    let fs: tauri::State<'_, FullscreenState> = app.state();
    let chrome_h = effective_chrome_height(chrome, &fs, parent.label());

    let web_url = match url {
        Some(u) if !u.trim().is_empty() => {
            let parsed =
                Url::parse(normalize_input(&u, &engine).as_str()).map_err(|e| format!("Invalid URL: {e}"))?;
            WebviewUrl::External(parsed)
        }
        _ => WebviewUrl::App("newtab.html".into()),
    };

    let blocked_c = blocked.clone();
    let tabs_c = tabs.clone();
    let app_c = app.clone();
    let db_c = db.clone();
    let window_label = parent.label().to_string();

    // per-launch secret nonce for the in-page shortcut channel: the injected
    // script embeds it in every shortcut URL and on_navigation verifies it,
    // so untrusted websites cannot spoof browser shortcuts
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let shortcut_script = shortcut_script_for(&nonce);

    let builder = WebviewBuilder::new(label, web_url)
        .incognito(is_incognito)
        // let the page (and our injected interceptor) see every key instead
        // of WebView2 consuming F5/Ctrl+F/Ctrl+P/zoom keys itself
        .browser_accelerator_keys(false)
        .initialization_script(&shortcut_script)
        .on_navigation({
            let blocked2 = blocked_c.clone();
            let app2 = app_c.clone();
            let win = window_label.clone();
            let nonce2 = nonce.clone();
            move |u| {
                // shortcut channel: the injected script navigates here to
                // report a keypress; cancel it and forward to the chrome —
                // but only when the URL carries this launch's nonce
                if u.scheme() == SHORTCUT_SCHEME {
                    if let Some(action) = shortcut_action(u, &nonce2) {
                        // Win32 focus currently sits in this child tab
                        // webview; move it back to the parent chrome
                        // webview so #address / #findInput can actually
                        // receive keyboard focus.
                        if action == "addr" || action == "find" {
                            if let Some(chrome_wv) = app2.get_webview(&win) {
                                let _ = chrome_wv.set_focus();
                            }
                        }
                        let _ = app2.emit_to(
                            win.as_str(),
                            "page-shortcut",
                            serde_json::json!({ "action": action }),
                        );
                    }
                    return false;
                }
                !host_blocked(&blocked2, u)
            }
        })
        .on_new_window({
            let blocked3 = blocked_c.clone();
            let app3 = app_c.clone();
            let win3 = window_label.clone();
            move |url, _features| {
                // Route target="_blank", window.open(), and middle-clicked links
                // into a new tab in the owning browser window instead of
                // spawning an unmanaged WebView2 popup.
                if (url.scheme() == "http" || url.scheme() == "https")
                    && !is_internal_url(url.as_str())
                    && !host_blocked(&blocked3, &url)
                {
                    let _ = app3.emit_to(
                        win3.as_str(),
                        "open-new-tab",
                        serde_json::json!({ "url": url.as_str() }),
                    );
                }
                NewWindowResponse::Deny
            }
        })
        .on_document_title_changed({
            let tabs2 = tabs_c.clone();
            let app2 = app_c.clone();
            move |wv, title| {
                let l = wv.label().to_string();
                lock_or_recover(&tabs2.titles).insert(l.clone(), title.clone());
                let _ = app2.emit("tab-title", serde_json::json!({ "label": l, "title": title }));
            }
        })
        .on_page_load({
            let db2 = db_c.clone();
            let tabs2 = tabs_c.clone();
            move |wv, payload| {
                // incognito browsing is never written to the history database
                if is_incognito {
                    return;
                }
                if matches!(payload.event(), PageLoadEvent::Finished) {
                    let u = payload.url();
                    if (u.scheme() == "http" || u.scheme() == "https")
                        && !is_internal_url(u.as_str())
                    {
                        let l = wv.label().to_string();
                        let title = lock_or_recover(&tabs2.titles)
                            .get(&l)
                            .cloned()
                            .unwrap_or_default();
                        record_history(
                            &lock_or_recover(&db2.0),
                            u.as_str(),
                            &title,
                            HISTORY_LIMIT,
                        );
                    }
                }
            }
        })
        .on_download({
            let app2 = app_c.clone();
            let db2 = db_c.clone();
            move |_wv, event| {
                match event {
                    DownloadEvent::Requested { url, destination } => {
                        // prefer the webview-provided destination name, then the URL path;
                        // never issue a blocking HEAD on this thread
                        let fname = destination
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .or_else(|| filename_from_url(&url))
                            .unwrap_or_else(|| "download".to_string());
                        *destination =
                            unique_download_path(&downloads_dir().join(sanitize_filename(&fname)));
                        // record the ACTUAL final filename (sanitized +
                        // de-duplicated) in the downloads table; never for
                        // incognito. record_download_finish updates the row
                        // by matching the most recent unfinished entry.
                        if !is_incognito {
                            let final_name = destination
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| fname.clone());
                            let _ = record_download_start(
                                &lock_or_recover(&db2.0),
                                url.as_str(),
                                &final_name,
                                &destination.to_string_lossy(),
                            );
                        }
                        let _ = app2.emit(
                            "download-started",
                            serde_json::json!({ "url": url.as_str() }),
                        );
                        true
                    }
                    DownloadEvent::Finished { url, path, success } => {
                        let final_path = path.as_ref().map(|p| p.to_string_lossy().to_string());
                        if !is_incognito {
                            let _ = record_download_finish(
                                &lock_or_recover(&db2.0),
                                url.as_str(),
                                final_path.as_deref(),
                                success,
                            );
                        }
                        let _ = app2.emit(
                            "download-finished",
                            serde_json::json!({
                                "url": url.as_str(),
                                "path": final_path.unwrap_or_default(),
                                "success": success
                            }),
                        );
                        true
                    }
                    _ => true,
                }
            }
        });

    let wv = parent
        .add_child(
            builder,
            LogicalPosition::new(0.0, chrome_h),
            LogicalSize::new(w, (h - chrome_h).max(80.0)),
        )
        .map_err(|e| e.to_string())?;

    #[cfg(windows)]
    {
        let app_fs = app.clone();
        let win_fs = window_label.clone();
        let _ = wv.with_webview(move |platform_wv| {
            use webview2_com::ContainsFullScreenElementChangedEventHandler;
            use windows::core::BOOL;
            let controller = platform_wv.controller();
            // SAFETY: Valid COM controller on the WebView2 UI thread; callback runs only while the webview exists.
            unsafe {
                if let Ok(core_wv) = controller.CoreWebView2() {
                    let mut token = 0i64;
                    let handler = ContainsFullScreenElementChangedEventHandler::create(Box::new(
                        move |sender, _| {
                            if let Some(wv2) = sender {
                                let mut is_fs = BOOL::default();
                                if wv2.ContainsFullScreenElement(&mut is_fs).is_ok() {
                                    let entering = is_fs.as_bool();
                                    let app2 = app_fs.clone();
                                    let win2 = win_fs.clone();
                                    let _ = app_fs.run_on_main_thread(move || {
                                        sync_video_fullscreen(&app2, &win2, entering);
                                    });
                                }
                            }
                            Ok(())
                        },
                    ));
                    let _ = core_wv.add_ContainsFullScreenElementChanged(&handler, &mut token);
                }
            }
        });
    }

    lock_or_recover(&tabs.handles).insert(label.to_string(), wv.clone());
    lock_or_recover(&tabs.titles).insert(label.to_string(), String::new());
    {
        // keep the per-window strip order (append at the right end)
        let mut order = lock_or_recover(&tabs.order);
        let list = order.entry(parent.label().to_string()).or_default();
        if !list.iter().any(|l| l == label) {
            list.push(label.to_string());
        }
    }
    set_active(tabs, parent.label(), label);
    Ok(wv)
}

fn hide_other_tabs(tabs: &Tabs, window_label: &str, keep: &str) {
    let handles = lock_or_recover(&tabs.handles);
    for (label, wv) in handles.iter() {
        if wv.window().label() == window_label && label != keep {
            let _ = wv.hide();
        }
    }
}

/* ---------------- tab commands ---------------- */

#[tauri::command]
pub async fn window_label(window: tauri::Window) -> String {
    window.label().to_string()
}

#[tauri::command]
pub async fn tab_new(
    app: AppHandle,
    window: tauri::Window,
    tabs: tauri::State<'_, Tabs>,
    blocked: tauri::State<'_, Blocked>,
    db: tauri::State<'_, Db>,
    chrome: tauri::State<'_, Chrome>,
    url: Option<String>,
) -> Result<String, String> {
    let is_blank = url.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true);
    let label = format!("tab-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    create_tab(&app, &window, &tabs, &blocked, &db, &chrome, &label, url.clone())?;
    let wv = get_webview(&app, &label)?;
    hide_other_tabs(&tabs, window.label(), &label);
    let _ = wv.show();
    if is_blank {
        // Keep Win32 focus on the parent chrome webview so the user can
        // immediately type in the address bar on a blank new tab.
        if let Some(chrome_wv) = app.get_webview(window.label()) {
            let _ = chrome_wv.set_focus();
        }
    } else {
        let _ = wv.set_focus();
    }
    let _ = app.emit_to(
        window.label(),
        "tab-added",
        serde_json::json!({ "label": label, "url": url.unwrap_or_default() }),
    );
    Ok(label)
}

#[tauri::command]
pub async fn tab_navigate(
    app: AppHandle,
    db: tauri::State<'_, Db>,
    label: String,
    url: String,
) -> Result<(), String> {
    let wv = get_webview(&app, &label)?;
    let engine = configured_search_engine(&db);
    let normalized = normalize_input(&url, &engine);
    let parsed = Url::parse(&normalized).map_err(|e| e.to_string())?;
    wv.navigate(parsed).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn tab_close(
    app: AppHandle,
    tabs: tauri::State<'_, Tabs>,
    closed: tauri::State<'_, ClosedTabs>,
    label: String,
) -> Result<(), String> {
    let wv = get_webview(&app, &label)?;
    let window_label = wv.window().label().to_string();

    // remember the page for Ctrl+Shift+T (never incognito, never about: pages)
    if let Ok(u) = wv.url() {
        let url = u.to_string();
        if recordable_closed(&window_label, &url) {
            let title = lock_or_recover(&tabs.titles)
                .get(&label)
                .cloned()
                .unwrap_or_default();
            let mut stack = lock_or_recover(&closed.0);
            push_closed_entry(
                stack.entry(window_label.clone()).or_default(),
                ClosedEntry { url, title },
            );
        }
    }

    let _ = wv.close();
    lock_or_recover(&tabs.handles).remove(&label);
    lock_or_recover(&tabs.titles).remove(&label);
    // drop from the per-window strip order
    {
        let mut order = lock_or_recover(&tabs.order);
        if let Some(list) = order.get_mut(&window_label) {
            list.retain(|l| l != &label);
        }
    }
    // if the closed tab was the active one, exit video fullscreen and drop the stale pointer
    let was_active = {
        let mut active = lock_or_recover(&tabs.active);
        if active.get(&window_label).map(String::as_str) == Some(label.as_str()) {
            active.remove(&window_label);
            true
        } else {
            false
        }
    };
    if was_active {
        exit_video_fullscreen_if_active(&app, &window_label);
    }
    Ok(())
}

#[tauri::command]
pub async fn tab_activate(
    app: AppHandle,
    tabs: tauri::State<'_, Tabs>,
    label: String,
) -> Result<(), String> {
    let wv = get_webview(&app, &label)?;
    let window_label = wv.window().label().to_string();
    let prev_active = lock_or_recover(&tabs.active).get(&window_label).cloned();
    if prev_active.as_deref() != Some(label.as_str()) {
        exit_video_fullscreen_if_active(&app, &window_label);
    }
    hide_other_tabs(&tabs, &window_label, &label);
    let _ = wv.show();
    let _ = wv.set_focus();
    set_active(&tabs, &window_label, &label);
    Ok(())
}

#[tauri::command]
pub async fn tab_state(
    app: AppHandle,
    tabs: tauri::State<'_, Tabs>,
    label: String,
) -> Result<serde_json::Value, String> {
    let wv = get_webview(&app, &label)?;
    let raw_url = wv.url().map(|u| u.to_string()).unwrap_or_default();
    let url = if is_internal_url(&raw_url) {
        String::new()
    } else {
        raw_url
    };
    let title = lock_or_recover(&tabs.titles)
        .get(&label)
        .cloned()
        .unwrap_or_default();
    Ok(serde_json::json!({ "url": url, "title": title }))
}

#[tauri::command]
pub async fn tab_reload(app: AppHandle, label: String) -> Result<(), String> {
    get_webview(&app, &label)?.reload().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn tab_set_zoom(app: AppHandle, label: String, factor: f64) -> Result<(), String> {
    get_webview(&app, &label)?
        .set_zoom(factor)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn tab_eval(app: AppHandle, label: String, js: String) -> Result<(), String> {
    get_webview(&app, &label)?.eval(&js).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn tab_find(app: AppHandle, label: String, term: String, reverse: bool) -> Result<(), String> {
    // window.find(term, forwards, reverse, wrap-around) — the reverse flag is
    // the THIRD argument, not the second
    let js = format!(
        "try{{window.find({0}, false, {1}, true)}}catch(e){{}};",
        serde_json::to_string(&term).unwrap_or_else(|_| "\"\"".into()),
        reverse
    );
    get_webview(&app, &label)?.eval(&js).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn tab_clear_data(app: AppHandle, label: String) -> Result<(), String> {
    get_webview(&app, &label)?
        .clear_all_browsing_data()
        .map_err(|e| e.to_string())
}

/* ---------------- extended shortcut commands ---------------- */

/// Ctrl+Shift+T: reopens the most recently closed tab of this window.
/// Returns `{label, url}` (or `null` when the stack is empty). The caller
/// (chrome JS) owns the UI update — no event is emitted here.
#[tauri::command]
pub async fn tabs_reopen(
    app: AppHandle,
    window: String,
    tabs: tauri::State<'_, Tabs>,
    blocked: tauri::State<'_, Blocked>,
    db: tauri::State<'_, Db>,
    chrome: tauri::State<'_, Chrome>,
    closed: tauri::State<'_, ClosedTabs>,
) -> Result<Option<serde_json::Value>, String> {
    let entry = {
        let mut stack = lock_or_recover(&closed.0);
        stack.get_mut(&window).and_then(Vec::pop)
    };
    let Some(entry) = entry else {
        return Ok(None);
    };
    let parent = app
        .get_window(&window)
        .ok_or_else(|| "window not found".to_string())?;
    let label = format!("tab-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    create_tab(&app, &parent, &tabs, &blocked, &db, &chrome, &label, Some(entry.url.clone()))?;
    let wv = get_webview(&app, &label)?;
    hide_other_tabs(&tabs, &window, &label);
    let _ = wv.show();
    let _ = wv.set_focus();
    Ok(Some(serde_json::json!({
        "label": label,
        "url": entry.url,
        "title": entry.title
    })))
}

/// Ctrl+1..9: resolves the target tab through [`resolve_tab_index`] (9 = last
/// tab) and activates it. Returns the activated tab label, or `null` when the
/// digit is out of range for this window's tab count.
#[tauri::command]
pub async fn tabs_jump(
    app: AppHandle,
    tabs: tauri::State<'_, Tabs>,
    window: String,
    digit: u8,
) -> Result<Option<String>, String> {
    let order = lock_or_recover(&tabs.order)
        .get(&window)
        .cloned()
        .unwrap_or_default();
    let Some(idx) = resolve_tab_index(digit, order.len()) else {
        return Ok(None);
    };
    let label = order[idx].clone();
    let prev_active = lock_or_recover(&tabs.active).get(&window).cloned();
    if prev_active.as_deref() != Some(label.as_str()) {
        exit_video_fullscreen_if_active(&app, &window);
    }
    let wv = get_webview(&app, &label)?;
    hide_other_tabs(&tabs, &window, &label);
    let _ = wv.show();
    let _ = wv.set_focus();
    set_active(&tabs, &window, &label);
    Ok(Some(label))
}

/// Ctrl+Enter completion helper for the address bar.
#[tauri::command]
pub fn address_complete(input: String) -> String {
    complete_domain(&input)
}

/// F11: toggles fullscreen for the calling window and hides/restores chrome.
#[tauri::command]
pub async fn window_toggle_fullscreen(
    app: AppHandle,
    window: tauri::Window,
    tabs: State<'_, Tabs>,
    fs: State<'_, FullscreenState>,
) -> Result<(), String> {
    let os_fs = window.is_fullscreen().map_err(|e| e.to_string())?;
    let win_label = window.label().to_string();
    let (new_fs, exit_dom_video) = {
        let mut map = lock_or_recover(&fs.0);
        let entry = map.entry(win_label.clone()).or_default();
        apply_user_fullscreen_toggle(entry, os_fs)
    };
    if exit_dom_video {
        if let Some(active_label) = lock_or_recover(&tabs.active).get(&win_label).cloned() {
            if let Ok(wv) = get_webview(&app, &active_label) {
                let _ = wv.eval("try{if(document.fullscreenElement)document.exitFullscreen();}catch(e){}");
            }
        }
    }
    if new_fs {
        hide_suggest_popup(&app, &win_label);
    }
    window.set_fullscreen(new_fs).map_err(|e| e.to_string())?;
    resize_tabs_for_window(&window);
    Ok(())
}

/// Closes the calling browser window (used when its last tab is closed).
#[tauri::command]
pub async fn window_close(window: tauri::Window) -> Result<(), String> {
    window.close().map_err(|e| e.to_string())
}

fn effective_cursor_pos(screen_x: f64, screen_y: f64) -> (i32, i32) {
    #[cfg(windows)]
    if let Some(pt) = cursor_screen_pos() {
        return pt;
    }
    (screen_x.round() as i32, screen_y.round() as i32)
}

/// Finds a compatible visible Browser BAI window whose tabstrip/titlebar band
/// sits directly under screen coordinates `(cx, cy)`, returning `(label, local_x)`.
fn find_drop_target(app: &AppHandle, src_label: &str, cx: i32, cy: i32) -> Option<(String, f64)> {
    #[cfg(windows)]
    let top_hwnd = root_hwnd_at_point(cx, cy);

    for (label, w) in app.windows() {
        if !compatible_drop_target(src_label, &label) {
            continue;
        }
        if !w.is_visible().unwrap_or(false) || w.is_minimized().unwrap_or(false) {
            continue;
        }
        #[cfg(windows)]
        if w.hwnd().ok().map(|h| h.0) != Some(top_hwnd) {
            continue;
        }
        let Ok(pos) = w.inner_position() else {
            continue;
        };
        let Ok(size) = w.inner_size() else {
            continue;
        };
        let scale = w.scale_factor().unwrap_or(1.0);
        let top_y = pos.y - (40.0 * scale) as i32;
        let bot_y = pos.y + (76.0 * scale) as i32;
        if cx >= pos.x && cx <= pos.x + size.width as i32 && cy >= top_y && cy <= bot_y {
            let local_x = ((cx - pos.x) as f64 / scale).max(0.0);
            return Some((label, local_x));
        }
    }
    None
}

fn clear_drag_hover(app: &AppHandle, hover: &DragHoverState) {
    let prev = lock_or_recover(&hover.0).take();
    if let Some(prev_label) = prev {
        let _ = app.emit_to(
            &prev_label,
            "tab-drag-indicator",
            serde_json::json!({ "active": false }),
        );
    }
}

/// Closes a child tab webview and removes all registry state WITHOUT pushing
/// onto `ClosedTabs` (used when detaching or docking into another window).
fn remove_tab_webview(app: &AppHandle, tabs: &Tabs, label: &str) {
    if let Some(wv) = app.get_webview(label) {
        let win_label = wv.window().label().to_string();
        let _ = wv.close();
        lock_or_recover(&tabs.handles).remove(label);
        lock_or_recover(&tabs.titles).remove(label);
        if let Some(list) = lock_or_recover(&tabs.order).get_mut(&win_label) {
            list.retain(|l| l != label);
        }
        let mut active = lock_or_recover(&tabs.active);
        if active.get(&win_label).map(String::as_str) == Some(label) {
            active.remove(&win_label);
            drop(active);
            exit_video_fullscreen_if_active(app, &win_label);
        }
    }
}

/// Updates the per-window tab strip order in Rust to match dragged tab order.
#[tauri::command]
pub async fn tabs_reorder(
    window: tauri::Window,
    tabs: State<'_, Tabs>,
    order: Vec<String>,
) -> Result<(), String> {
    let win_label = window.label().to_string();
    let mut guard = lock_or_recover(&tabs.order);
    let list = guard.entry(win_label).or_default();
    *list = reorder_tab_list(list, &order);
    Ok(())
}

/// Shows/moves the live insertion indicator on another compatible window while
/// dragging a tab outside its source window.
#[tauri::command]
pub async fn tab_drag_hover(
    app: AppHandle,
    window: tauri::Window,
    hover: State<'_, DragHoverState>,
    screen_x: f64,
    screen_y: f64,
) -> Result<serde_json::Value, String> {
    let (cx, cy) = effective_cursor_pos(screen_x, screen_y);
    let found = find_drop_target(&app, window.label(), cx, cy);
    let new_label = found.as_ref().map(|(l, _)| l.clone());

    let prev = {
        let mut guard = lock_or_recover(&hover.0);
        let old = guard.clone();
        *guard = new_label.clone();
        old
    };
    if let Some(old_label) = prev {
        if new_label.as_deref() != Some(old_label.as_str()) {
            let _ = app.emit_to(
                &old_label,
                "tab-drag-indicator",
                serde_json::json!({ "active": false }),
            );
        }
    }
    if let Some((ref target, local_x)) = found {
        let _ = app.emit_to(
            target,
            "tab-drag-indicator",
            serde_json::json!({ "active": true, "localX": local_x }),
        );
        return Ok(serde_json::json!({ "target": target, "localX": local_x }));
    }
    Ok(serde_json::json!({ "target": null, "localX": null }))
}

/// Clears any floating drop indicator left on another window.
#[tauri::command]
pub async fn tab_drag_clear(app: AppHandle, hover: State<'_, DragHoverState>) -> Result<(), String> {
    clear_drag_hover(&app, &hover);
    Ok(())
}

/// Completes an out-of-window tab drag: attaches into a hovered Browser BAI
/// window, repositions the window if dragging its sole tab, or detaches into a
/// fresh Browser BAI window at the cursor.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn tab_drag_drop(
    app: AppHandle,
    window: tauri::Window,
    tabs: State<'_, Tabs>,
    blocked: State<'_, Blocked>,
    db: State<'_, Db>,
    chrome: State<'_, Chrome>,
    pending: State<'_, PendingWindowTabs>,
    hover: State<'_, DragHoverState>,
    label: String,
    zoom: f64,
    sole_tab: bool,
    screen_x: f64,
    screen_y: f64,
) -> Result<serde_json::Value, String> {
    clear_drag_hover(&app, &hover);
    let (cx, cy) = effective_cursor_pos(screen_x, screen_y);
    let src_label = window.label().to_string();

    if let Some((dst_label, local_x)) = find_drop_target(&app, &src_label, cx, cy) {
        let wv = get_webview(&app, &label)?;
        let raw_url = wv.url().map(|u| u.to_string()).unwrap_or_default();
        let clean_url = if is_internal_url(&raw_url) {
            String::new()
        } else {
            raw_url
        };
        let title = lock_or_recover(&tabs.titles)
            .get(&label)
            .cloned()
            .unwrap_or_default();

        let dst_win = app
            .get_window(&dst_label)
            .ok_or_else(|| "target window not found".to_string())?;
        let new_label = format!("tab-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let initial_url = if clean_url.is_empty() {
            None
        } else {
            Some(clean_url.clone())
        };
        create_tab(&app, &dst_win, &tabs, &blocked, &db, &chrome, &new_label, initial_url)?;
        let new_wv = get_webview(&app, &new_label)?;
        if (zoom - 1.0).abs() > 0.01 {
            let _ = new_wv.set_zoom(zoom);
        }
        hide_other_tabs(&tabs, &dst_label, &new_label);
        let _ = new_wv.show();
        let _ = new_wv.set_focus();
        let _ = dst_win.set_focus();

        remove_tab_webview(&app, &tabs, &label);
        let _ = app.emit_to(
            &dst_label,
            "tab-attached",
            serde_json::json!({
                "label": new_label,
                "url": clean_url,
                "title": title,
                "zoom": zoom,
                "localX": local_x
            }),
        );
        return Ok(serde_json::json!({ "action": "attached", "target": dst_label }));
    }

    let scale = window.scale_factor().unwrap_or(1.0);
    let target_x = cx - (140.0 * scale).round() as i32;
    let target_y = cy - (20.0 * scale).round() as i32;

    if sole_tab {
        let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
        let _ = window.set_focus();
        return Ok(serde_json::json!({ "action": "moved-window" }));
    }

    let wv = get_webview(&app, &label)?;
    let raw_url = wv.url().map(|u| u.to_string()).unwrap_or_default();
    let clean_url = if is_internal_url(&raw_url) {
        String::new()
    } else {
        raw_url
    };
    let title = lock_or_recover(&tabs.titles)
        .get(&label)
        .cloned()
        .unwrap_or_default();

    let is_incognito = src_label.starts_with("incognito");
    let new_win_label = if is_incognito {
        format!("incognito-{}", &uuid::Uuid::new_v4().to_string()[..8])
    } else {
        format!("win-{}", &uuid::Uuid::new_v4().to_string()[..8])
    };

    lock_or_recover(&pending.0).insert(
        new_win_label.clone(),
        PendingTab {
            url: clean_url,
            title,
            zoom,
        },
    );
    remove_tab_webview(&app, &tabs, &label);

    let (w, h, win_title) = if is_incognito {
        (1100.0, 700.0, "Browser BAI — Incognito")
    } else {
        (1280.0, 800.0, "Browser BAI")
    };
    let new_win = WebviewWindowBuilder::new(&app, new_win_label.clone(), WebviewUrl::App("index.html".into()))
        .title(win_title)
        .incognito(is_incognito)
        .inner_size(w, h)
        .build()
        .map_err(|e| e.to_string())?;
    let _ = new_win.set_position(tauri::PhysicalPosition::new(target_x, target_y));
    let _ = new_win.set_focus();

    Ok(serde_json::json!({ "action": "detached", "window": new_win_label }))
}

/// Pops the pending detached tab (if this window was created via tab tear-off).
#[tauri::command]
pub fn window_take_initial_tab(
    window: tauri::Window,
    pending: State<'_, PendingWindowTabs>,
) -> Option<serde_json::Value> {
    lock_or_recover(&pending.0)
        .remove(window.label())
        .map(|p| serde_json::json!({ "url": p.url, "title": p.title, "zoom": p.zoom }))
}

/// Ctrl+Shift+B / Find-bar interaction: records the chrome height for this
/// window and repositions its child tab webviews. The chrome is `TOOLBAR_H`
/// (106) while the bookmark bar or the Find bar occupies the bottom row, and
/// `CHROME_H_MIN` (78) when both are hidden.
#[tauri::command]
pub async fn chrome_set_metrics(
    window: tauri::Window,
    chrome: tauri::State<'_, Chrome>,
    fs: tauri::State<'_, FullscreenState>,
    tabs: tauri::State<'_, Tabs>,
    bookmarks: bool,
    find: bool,
) -> Result<f64, String> {
    let height = if bookmarks || find { TOOLBAR_H } else { CHROME_H_MIN };
    lock_or_recover(&chrome.0).insert(window.label().to_string(), height);
    let effective = effective_chrome_height(&chrome, &fs, window.label());
    apply_tab_geometry(&window, &tabs, effective);
    Ok(effective)
}

/* ---------------- floating address-bar suggestions popup ---------------- */

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn suggestions_show(
    app: AppHandle,
    window: tauri::Window,
    popups: tauri::State<'_, SuggestPopups>,
    x: f64,
    y: f64,
    width: f64,
    items: Vec<serde_json::Value>,
    selected: i32,
) -> Result<(), String> {
    if items.is_empty() {
        hide_suggest_popup(&app, window.label());
        return Ok(());
    }

    let popup_label = suggest_popup_label(window.label());
    let origin = window.inner_position().map_err(|e| e.to_string())?;
    let scale = window.scale_factor().unwrap_or(1.0);
    let screen_x = origin.x + (x * scale).round() as i32;
    let screen_y = origin.y + (y * scale).round() as i32;
    let w = width.max(260.0);
    let h = (items.len() as f64 * 34.0 + 10.0).clamp(44.0, 260.0);

    let payload = serde_json::json!({ "items": items, "selected": selected });
    lock_or_recover(&popups.0).insert(popup_label.clone(), payload.clone());

    if let Some(popup) = app.get_webview_window(&popup_label) {
        let _ = popup.set_position(tauri::PhysicalPosition::new(screen_x, screen_y));
        let _ = popup.set_size(LogicalSize::new(w, h));
        let _ = app.emit_to(&popup_label, "suggestions-data", payload);
        #[cfg(windows)]
        if let Ok(hwnd) = popup.hwnd() {
            // Never call popup.show() after creation: tao clears MARKER_DONT_FOCUS
            // post-build, so show() invokes ShowWindow(SW_SHOW) and steals focus.
            set_hwnd_visible_no_activate(hwnd.0, true);
        }
        #[cfg(not(windows))]
        let _ = popup.show();
    } else {
        let logical_x = origin.x as f64 / scale + x;
        let logical_y = origin.y as f64 / scale + y;
        #[allow(unused_mut)]
        let mut builder =
            WebviewWindowBuilder::new(&app, popup_label.clone(), WebviewUrl::App("suggestions.html".into()))
                .decorations(false)
                .shadow(true)
                .resizable(false)
                .skip_taskbar(true)
                .focused(false)
                .focusable(false)
                .visible(true)
                .position(logical_x, logical_y)
                .inner_size(w, h);
        #[cfg(windows)]
        if let Ok(hwnd) = window.hwnd() {
            builder = builder.owner_raw(hwnd);
        }
        let popup = builder.build().map_err(|e| e.to_string())?;
        let _ = popup.set_position(tauri::PhysicalPosition::new(screen_x, screen_y));
        let _ = popup.set_size(LogicalSize::new(w, h));
        let _ = app.emit_to(&popup_label, "suggestions-data", payload);
    }
    Ok(())
}

#[tauri::command]
pub async fn suggestions_select(
    app: AppHandle,
    window: tauri::Window,
    popups: tauri::State<'_, SuggestPopups>,
    selected: i32,
) -> Result<(), String> {
    let popup_label = suggest_popup_label(window.label());
    if let Some(entry) = lock_or_recover(&popups.0).get_mut(&popup_label) {
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("selected".to_string(), serde_json::json!(selected));
        }
    }
    let _ = app.emit_to(
        &popup_label,
        "suggestions-select",
        serde_json::json!({ "selected": selected }),
    );
    Ok(())
}

#[tauri::command]
pub async fn suggestions_hide(app: AppHandle, window: tauri::Window) -> Result<(), String> {
    hide_suggest_popup(&app, window.label());
    Ok(())
}

#[tauri::command]
pub fn suggestions_get(
    window: tauri::Window,
    popups: tauri::State<'_, SuggestPopups>,
) -> Option<serde_json::Value> {
    lock_or_recover(&popups.0).get(window.label()).cloned()
}

#[tauri::command]
pub async fn suggestions_pick(
    app: AppHandle,
    window: tauri::Window,
    url: String,
    new_tab: bool,
) -> Result<(), String> {
    let Some(owner) = window.label().strip_prefix("suggest-") else {
        return Ok(());
    };
    #[cfg(windows)]
    if let Ok(hwnd) = window.hwnd() {
        set_hwnd_visible_no_activate(hwnd.0, false);
    }
    #[cfg(not(windows))]
    let _ = window.hide();
    let _ = app.emit_to(
        owner,
        "suggestion-picked",
        serde_json::json!({ "url": url, "newTab": new_tab }),
    );
    Ok(())
}

/* ---------------- windows ---------------- */

#[tauri::command]
pub async fn open_in_main(app: AppHandle, url: String) -> Result<(), String> {
    let parent = app
        .get_window("main")
        .or_else(|| {
            app.windows()
                .into_iter()
                .find(|(l, _)| l.starts_with("win-"))
                .map(|(_, w)| w)
        })
        .ok_or_else(|| "browser window not found".to_string())?;
    let target_label = parent.label().to_string();
    let tabs: tauri::State<'_, Tabs> = parent.state();
    let blocked: tauri::State<'_, Blocked> = parent.state();
    let db: tauri::State<'_, Db> = parent.state();
    let chrome: tauri::State<'_, Chrome> = parent.state();
    let label = format!("tab-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    create_tab(&app, &parent, &tabs, &blocked, &db, &chrome, &label, Some(url.clone()))?;
    let wv = get_webview(&app, &label)?;
    hide_other_tabs(&tabs, &target_label, &label);
    let _ = wv.show();
    let _ = wv.set_focus();
    let _ = parent.set_focus();
    let _ = app.emit_to(
        target_label.as_str(),
        "tab-added",
        serde_json::json!({ "label": label, "url": url }),
    );
    Ok(())
}

/// Ctrl+N: opens a new normal browser window (label `win-<uuid>`).
#[tauri::command]
pub async fn open_window(app: AppHandle) -> Result<String, String> {
    let label = format!("win-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    WebviewWindowBuilder::new(&app, label.clone(), WebviewUrl::App("index.html".into()))
        .title("Browser BAI")
        .inner_size(1280.0, 800.0)
        .center()
        .build()
        .map_err(|e| e.to_string())?;
    Ok(label)
}

#[tauri::command]
pub async fn open_incognito(app: AppHandle) -> Result<String, String> {
    let label = format!("incognito-{}", &uuid::Uuid::new_v4().to_string()[..8]);
    WebviewWindowBuilder::new(&app, label.clone(), WebviewUrl::App("index.html".into()))
        .title("Browser BAI — Incognito")
        .incognito(true)
        .inner_size(1100.0, 700.0)
        .center()
        .build()
        .map_err(|e| e.to_string())?;
    Ok(label)
}

#[tauri::command]
pub async fn open_panel(app: AppHandle, kind: String) -> Result<(), String> {
    let (title, file) = match kind.as_str() {
        "history" => ("History", "history.html"),
        "settings" => ("Settings", "settings.html"),
        "downloads" => ("Downloads", "downloads.html"),
        _ => return Err(format!("unknown panel kind: {kind}")),
    };
    let label = format!("panel-{}-{}", kind, &uuid::Uuid::new_v4().to_string()[..6]);
    WebviewWindowBuilder::new(&app, label, WebviewUrl::App(file.into()))
        .title(title)
        .inner_size(760.0, 620.0)
        .center()
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/* ---------------- site blocking ---------------- */

fn persist_blocked(db: &Db, blocked: &Blocked) {
    let list = lock_or_recover(&blocked.0);
    let json = serde_json::to_string(&*list).unwrap_or_else(|_| "[]".into());
    let _ = db_set_setting(db, "blocked_sites", &json);
}

#[tauri::command]
pub fn site_block_add(
    db: State<'_, Db>,
    blocked: State<'_, Blocked>,
    host: String,
) -> Result<(), String> {
    let host = host
        .to_lowercase()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .to_string();
    {
        let mut list = lock_or_recover(&blocked.0);
        if !list.contains(&host) {
            list.push(host);
        }
    }
    persist_blocked(&db, &blocked);
    Ok(())
}

#[tauri::command]
pub fn site_block_list(blocked: State<'_, Blocked>) -> Vec<String> {
    lock_or_recover(&blocked.0).clone()
}

#[tauri::command]
pub fn site_block_remove(
    db: State<'_, Db>,
    blocked: State<'_, Blocked>,
    host: String,
) -> Result<(), String> {
    lock_or_recover(&blocked.0).retain(|h| h != &host);
    persist_blocked(&db, &blocked);
    Ok(())
}

/* ---------------- window resize / cleanup helpers ---------------- */

/// Positions/sizes every child tab webview of `window` to fill the area
/// below a chrome of `height` logical px.
pub fn apply_tab_geometry(window: &tauri::Window, tabs: &Tabs, height: f64) {
    let Ok(size) = window.inner_size() else {
        return;
    };
    // minimized/hidden windows report 0x0 — leave webviews untouched
    if size.width == 0 || size.height == 0 {
        return;
    }
    let scale = window.scale_factor().unwrap_or(1.0);
    let w = size.width as f64 / scale;
    let h = ((size.height as f64 / scale) - height).max(80.0);
    let handles = lock_or_recover(&tabs.handles);
    for wv in handles.values() {
        if wv.window().label() == window.label() {
            let _ = wv.set_position(LogicalPosition::new(0.0, height));
            let _ = wv.set_size(LogicalSize::new(w, h));
        }
    }
}

pub fn resize_tabs_for_window(window: &tauri::Window) {
    let chrome: tauri::State<'_, Chrome> = window.state();
    let fs: tauri::State<'_, FullscreenState> = window.state();
    let tabs: tauri::State<'_, Tabs> = window.state();
    let height = effective_chrome_height(&chrome, &fs, window.label());
    apply_tab_geometry(window, &tabs, height);
}

pub fn cleanup_window_pub(tabs: &Tabs, window_label: &str) {
    cleanup_window(tabs, window_label);
}

/// Drops per-window bookkeeping (chrome height, closed-tab stack) when a
/// window is destroyed.
pub fn cleanup_window_chrome(chrome: &Chrome, closed: &ClosedTabs, window_label: &str) {
    lock_or_recover(&chrome.0).remove(window_label);
    lock_or_recover(&closed.0).remove(window_label);
}

pub fn cleanup_pending_tab(pending: &PendingWindowTabs, window_label: &str) {
    lock_or_recover(&pending.0).remove(window_label);
}

pub fn cleanup_fullscreen(fs: &FullscreenState, window_label: &str) {
    lock_or_recover(&fs.0).remove(window_label);
}

/* ---------------- tests ---------------- */

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_input_handles_urls_domains_and_searches() {
        assert_eq!(normalize_input("https://example.com/x", "google"), "https://example.com/x");
        assert_eq!(normalize_input("http://a.dev", "google"), "http://a.dev");
        assert_eq!(normalize_input("about:blank", "google"), "about:blank");
        assert_eq!(normalize_input("example.com", "google"), "https://example.com");
        assert_eq!(normalize_input(" localhost:8919", "google"), "https://localhost:8919");
        assert_eq!(normalize_input("  ", "google"), "");
    }

    #[test]
    fn normalize_input_uses_configured_search_engine() {
        assert_eq!(
            normalize_input("rust browser", "google"),
            "https://www.google.com/search?q=rust%20browser"
        );
        assert_eq!(
            normalize_input("rust browser", "duckduckgo"),
            "https://duckduckgo.com/?q=rust%20browser"
        );
        assert_eq!(
            normalize_input("rust browser", "bing"),
            "https://www.bing.com/search?q=rust%20browser"
        );
        assert_eq!(
            normalize_input("rust browser", "brave"),
            "https://search.brave.com/search?q=rust%20browser"
        );
        // unknown engine ids fall back to Google
        assert_eq!(
            normalize_input("rust browser", "nonexistent"),
            "https://www.google.com/search?q=rust%20browser"
        );
        // domains are unaffected by the engine choice
        assert_eq!(normalize_input("example.com", "duckduckgo"), "https://example.com");
    }

    #[test]
    fn search_engine_url_encodes_queries() {
        assert_eq!(
            search_engine_url("bing", "a b&c=d"),
            "https://www.bing.com/search?q=a%20b%26c%3Dd"
        );
    }

    #[test]
    fn urlencode_escapes_reserved_characters() {
        assert_eq!(urlencode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(urlencode("safe-_.~"), "safe-_.~");
    }

    #[test]
    fn host_blocking_matches_exact_and_subdomains() {
        let blocked = Blocked::default();
        lock_or_recover(&blocked.0).push("example.com".to_string());
        let exact = Url::parse("https://example.com/page").unwrap();
        assert!(host_blocked(&blocked, &exact));
        let sub = Url::parse("https://sub.EXAMPLE.com/x").unwrap();
        assert!(host_blocked(&blocked, &sub));
        let other = Url::parse("https://notexample.com").unwrap();
        assert!(!host_blocked(&blocked, &other));
        let no_host = Url::parse("about:blank").unwrap();
        assert!(!host_blocked(&blocked, &no_host));
    }

    #[test]
    fn shortcut_script_is_valid_and_guarded() {
        // sanity: the injected script must define its guard flag and use the
        // shortcut scheme; a syntax error here would silently disable
        // in-page shortcuts on every page
        assert!(SHORTCUT_SCRIPT.contains("__rustbrowserShortcuts"));
        // synthetic (untrusted) key events dispatched by page scripts must be
        // ignored, otherwise any website could fire browser shortcuts
        assert!(SHORTCUT_SCRIPT.contains("if (!e.isTrusted) return;"));
        assert!(SHORTCUT_SCRIPT.contains(SHORTCUT_SCHEME));
        assert!(SHORTCUT_SCRIPT.contains("addEventListener('keydown'"));
        // the per-launch nonce placeholder must be inside the shortcut URL
        assert!(SHORTCUT_SCRIPT.contains("__RUSTBROWSER_NONCE__"));
        // Shift+F3 maps to find-prev (parity with Chrome)
        assert!(SHORTCUT_SCRIPT.contains("e.shiftKey ? 'find-prev' : 'find-next'"));
        // Alt+D focuses the address bar
        assert!(shortcut_script_for("abc123").contains("t=abc123"));
        // Esc must never be intercepted in-page (webpage modals need it)
        assert!(!SHORTCUT_SCRIPT.contains("'Escape'") && !SHORTCUT_SCRIPT.contains("'escape'"));
        // the full Chrome-standard shortcut set must be covered
        for action in [
            "tab-new", "tab-reopen", "tab-close", "window-new", "window-incognito",
            "tab-next", "tab-prev", "back", "fwd", "home", "reload", "reload-hard",
            "addr", "find", "find-next", "find-prev", "bookmark", "toggle-bookmarks",
            "panel-history", "panel-downloads", "panel-settings", "fullscreen",
            "zoom-in", "zoom-out", "zoom-reset",
        ] {
            assert!(
                SHORTCUT_SCRIPT.contains(&format!("'{action}'")),
                "shortcut script missing action: {action}"
            );
        }
        // page-native editing keys must never be intercepted (Alt+Home is
        // allowed — it is gated behind the altKey branch — but bare
        // Space/End and the editing letters must not appear as keys)
        for forbidden in ["'c'", "'v'", "'x'", "'z'", "'y'", "'p'", "=== ' '", "'End'"] {
            assert!(
                !SHORTCUT_SCRIPT.contains(forbidden),
                "shortcut script must not intercept {forbidden}"
            );
        }
    }

    #[test]
    fn shortcut_nonce_verification_accepts_only_matching_tokens() {
        let nonce = uuid::Uuid::new_v4().simple().to_string();

        // genuine event: nonce matches
        let ok = Url::parse(&format!(
            "{SHORTCUT_SCHEME}://go?t={nonce}&a=addr"
        ))
        .unwrap();
        assert_eq!(shortcut_action(&ok, &nonce).as_deref(), Some("addr"));

        // forged nonce from an untrusted page must be rejected
        let forged =
            Url::parse(&format!("{SHORTCUT_SCHEME}://go?t=deadbeef&a=tab-close")).unwrap();
        assert_eq!(shortcut_action(&forged, &nonce), None);

        // missing nonce parameter is rejected too
        let missing = Url::parse(&format!("{SHORTCUT_SCHEME}://go?a=tab-close")).unwrap();
        assert_eq!(shortcut_action(&missing, &nonce), None);

        // a different scheme with the right token is not the shortcut channel
        let other = Url::parse(&format!("https://evil.dev/?t={nonce}&a=tab-close")).unwrap();
        assert_eq!(shortcut_action(&other, &nonce), None);
    }

    #[test]
    fn resolve_tab_index_maps_digits_to_positions() {
        // 1-based jump; 9 always targets the LAST tab
        assert_eq!(resolve_tab_index(1, 5), Some(0));
        assert_eq!(resolve_tab_index(3, 5), Some(2));
        assert_eq!(resolve_tab_index(5, 5), Some(4));
        assert_eq!(resolve_tab_index(9, 5), Some(4)); // last tab
        assert_eq!(resolve_tab_index(9, 1), Some(0));
        // digits beyond the tab count (1..8) do nothing; 0 never matches
        assert_eq!(resolve_tab_index(6, 5), None);
        assert_eq!(resolve_tab_index(8, 5), None);
        assert_eq!(resolve_tab_index(9, 0), None);
        assert_eq!(resolve_tab_index(0, 5), None);
    }

    #[test]
    fn complete_domain_wraps_bare_words() {
        assert_eq!(complete_domain("foo"), "https://www.foo.com");
        assert_eq!(complete_domain(" foo "), "https://www.foo.com");
        // dotted inputs, phrases, paths and localhost pass through untouched
        assert_eq!(complete_domain("foo.com"), "foo.com");
        assert_eq!(complete_domain("foo bar"), "foo bar");
        assert_eq!(complete_domain("foo/bar"), "foo/bar");
        assert_eq!(complete_domain("localhost"), "localhost");
        assert_eq!(complete_domain(""), "");
    }

    #[test]
    fn closed_tab_stack_caps_at_25_and_evicts_oldest() {
        let mut stack = Vec::new();
        for i in 0..30 {
            push_closed_entry(
                &mut stack,
                ClosedEntry {
                    url: format!("https://x.dev/{i}"),
                    title: String::new(),
                },
            );
        }
        assert_eq!(stack.len(), CLOSED_TAB_LIMIT);
        assert_eq!(stack.first().unwrap().url, "https://x.dev/5"); // 0..4 evicted
        assert_eq!(stack.last().unwrap().url, "https://x.dev/29");
        // reopening pops the most recent first
        let last = stack.pop().unwrap();
        assert_eq!(last.url, "https://x.dev/29");
        assert_eq!(stack.len(), 24);
    }

    #[test]
    fn internal_urls_are_detected() {
        assert!(is_internal_url(""));
        assert!(is_internal_url("   "));
        assert!(is_internal_url("about:blank"));
        assert!(is_internal_url("tauri://localhost/newtab.html"));
        assert!(is_internal_url("http://tauri.localhost/newtab.html"));
        assert!(is_internal_url("https://tauri.localhost/newtab.html"));
        assert!(!is_internal_url("https://example.com"));
        assert!(!is_internal_url("http://localhost:8919"));
    }

    #[test]
    fn closed_tab_recording_skips_incognito_and_about_pages() {
        assert!(recordable_closed("main", "https://a.dev"));
        assert!(recordable_closed("win-abc", "https://a.dev"));
        assert!(!recordable_closed("incognito-1", "https://a.dev"));
        assert!(!recordable_closed("main", "about:blank"));
        assert!(!recordable_closed("main", "http://tauri.localhost/newtab.html"));
        assert!(!recordable_closed("main", ""));
    }

    #[test]
    fn browser_window_labels_match_only_browser_shells() {
        assert!(is_browser_window_label("main"));
        assert!(is_browser_window_label("win-1234"));
        assert!(is_browser_window_label("incognito-abcd"));
        assert!(!is_browser_window_label("panel-history-1"));
        assert!(!is_browser_window_label("suggest-main"));
    }

    #[test]
    fn compatible_drop_target_enforces_incognito_isolation() {
        assert!(compatible_drop_target("main", "win-1"));
        assert!(compatible_drop_target("win-1", "main"));
        assert!(compatible_drop_target("incognito-1", "incognito-2"));
        assert!(!compatible_drop_target("main", "main"));
        assert!(!compatible_drop_target("main", "incognito-1"));
        assert!(!compatible_drop_target("incognito-1", "main"));
        assert!(!compatible_drop_target("main", "panel-settings-1"));
    }

    #[test]
    fn reorder_tab_list_preserves_all_tabs_and_dedups() {
        let existing = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        let requested = vec!["c".into(), "a".into(), "c".into(), "missing".into()];
        assert_eq!(reorder_tab_list(&existing, &requested), vec!["c", "a", "b", "d"]);
    }

    #[test]
    fn video_fullscreen_transitions_restore_previous_window_state() {
        let mut info = FullscreenInfo::default();
        // Enter video fullscreen from normal window -> fullscreen = true
        assert!(apply_video_fullscreen_transition(&mut info, true, false));
        assert!(info.video_fs);
        assert!(!info.pre_video_window_fs);
        // Exit video fullscreen -> restores non-fullscreen
        assert!(!apply_video_fullscreen_transition(&mut info, false, true));
        assert!(!info.video_fs);

        // Enter video fullscreen while already in F11 user fullscreen
        info.user_fs = true;
        assert!(apply_video_fullscreen_transition(&mut info, true, true));
        // Exit video fullscreen -> keeps F11 fullscreen active
        assert!(apply_video_fullscreen_transition(&mut info, false, true));
        // F11 toggles off cleanly
        assert_eq!(apply_user_fullscreen_toggle(&mut info, true), (false, false));
    }

    #[test]
    fn effective_chrome_height_collapses_to_zero_in_fullscreen() {
        let chrome = Chrome::default();
        lock_or_recover(&chrome.0).insert("main".into(), CHROME_H_MIN);
        let fs = FullscreenState::default();
        assert_eq!(effective_chrome_height(&chrome, &fs, "main"), CHROME_H_MIN);

        lock_or_recover(&fs.0).insert(
            "main".into(),
            FullscreenInfo {
                video_fs: true,
                user_fs: false,
                pre_video_window_fs: false,
            },
        );
        assert_eq!(effective_chrome_height(&chrome, &fs, "main"), 0.0);
    }
}