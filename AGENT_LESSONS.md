# Engineering Lessons Learned — Browser BAI (For Local Agent Reference)

> Read this before modifying Browser BAI or building similar Tauri v2 + WebView2 desktop apps. Every rule below comes from real bugs caught during development and QA.

---

## 1. Windows / Tauri v2 / WebView2 Platform Gotchas

- **Never Accept `tauri::WebviewWindow` in Commands on Multi-Webview Windows:** Once `parent.add_child(...)` attaches a 2nd webview to a window, `window.is_webview_window()` becomes `false` and Tauri's `CommandArg` for `WebviewWindow` rejects every invoke with `"current webview is not a WebviewWindow"`. Always extract `window: tauri::Window` or `webview: tauri::Webview` instead (they work for both single- and multi-webview windows).
- **Native Child HWNDs Always Occlude Parent HTML:** Child `Webview` tabs (`parent.add_child(...)`) are native Win32 child HWNDs. They always paint **above** the parent chrome DOM regardless of CSS `z-index`.
  - **Fix:** Never put dropdowns, find bars, or toasts below `TOOLBAR_H` inside the parent HTML. Use native `tauri::menu::Menu::popup_at`, inline strips inside the top chrome bar (`y < TOOLBAR_H`), shift `#statusbar` to `top: 0` when `.chrome-compact` shrinks the chrome, or—for rich overlapping dropdowns like address-bar suggestions—use a borderless, non-focusable (`focusable(false)` / `WS_EX_NOACTIVATE`), owner-attached (`owner_raw(hwnd)`) Tauri popup window (`suggestions.html`) created with `.visible(true).focused(false)` and toggled via Win32 `ShowWindow(hwnd, SW_SHOWNOACTIVATE)` / `SW_HIDE` (never `popup.show()`, because `tao` clears `MARKER_DONT_FOCUS` after creation so `show()` calls `SW_SHOW` and steals focus).
- **Win32 HWND Focus ≠ DOM `.focus()`:** Calling `document.getElementById('address').focus()` in the chrome webview does nothing if Win32 keyboard focus sits inside a child WebView2 tab.
  - **Fix:** Call `app.get_webview(&win_label).set_focus()` in Rust first when moving focus back from a webpage (`Ctrl+L`, `Ctrl+F`, blank `Ctrl+T`).
- **`WebviewUrl::App` Resolves to `http://tauri.localhost/<file>` on Windows:** Because its scheme is `http`, `on_page_load`, `tab_state`, history, session save, bookmarks, and closed-tab tracking will treat `newtab.html` as a real website unless filtered with `is_internal_url()` (`about:`, `tauri:`, or host `tauri.localhost`).
- **Keep `newtab.html` Pure Static HTML:** Never include `<script>` or `@tauri-apps/api` in pages loaded inside `tab-*` webviews, so untrusted tab contexts stay isolated from Tauri IPC capabilities.
- **`about:blank` & `initialization_script`:** Blank tabs should load a real local asset (`WebviewUrl::App("newtab.html".into())`) rather than `about:blank`—it prevents white flash and ensures WebView2 reliably runs `initialization_script`.
- **Intercept `target="_blank"` & `window.open()`:** Set `.on_new_window(...)` on `WebviewBuilder` returning `NewWindowResponse::Deny` and emit an event (`open-new-tab`) to the owning window instead of letting WebView2 spawn unmanaged popup windows.
- **Guard Minimized Window Resizes:** Windows sends `WindowEvent::Resized(0, 0)` on minimize; skip resizing child webviews when `size.width == 0 || size.height == 0`, and clean up `Tabs`/`Chrome`/`ClosedTabs` on `WindowEvent::Destroyed`.
- **Tauri v2 `listen()` Without `{ target }` Bypasses `app.emit_to(...)`:** In `@tauri-apps/api/event`, bare `listen(event, fn)` registers `EventTarget::Any`, and Tauri's `match_any_or_filter` delivers every `app.emit_to(win, ...)` to all `EventTarget::Any` listeners across every open window. Always pass `{ target: winLabel }` to every window-scoped listener (`tab-added`, `open-new-tab`, `page-shortcut`, `menu-action`, `suggestion-picked`, `suggestions-data`, `suggestions-select`), reserving bare `listen(...)` only for intentional app-wide broadcasts.
- **Child WebView2 Video Fullscreen Needs `ContainsFullScreenElementChanged`:** Because `wry` does not listen to `ICoreWebView2::add_ContainsFullScreenElementChanged` and child tab webviews are sized below `TOOLBAR_H`, HTML5/video fullscreen (`video.requestFullscreen()`, YouTube, Kick, `<iframe>`) only expands inside the child HWND unless you hook `ContainsFullScreenElementChanged` via `wv.with_webview(...)`, toggle OS `window.set_fullscreen(...)`, and collapse the child webview's `y` offset to `0.0` while fullscreen (`effective_chrome_height`).

---

## 2. Rust Safety & Async Runtime Rules

- **Never Drop `reqwest::blocking::Client` Inside Tokio Async:** `async fn` Tauri commands run on Tokio. Constructing or dropping `reqwest::blocking::Client` inside an async context panics (`Cannot drop a runtime in a context where blocking is not allowed`) and aborts under `panic = "abort"`. Use async `reqwest::Client` in async commands, and `blocking::Client` only inside dedicated `std::thread::spawn` workers.
- **`str::split_at` Takes Byte Indices, Not Char Counts:** Never mix `.chars().count()` with `.split_at(idx)` or `.unwrap_or(s.chars().count())` — multi-byte UTF-8 names (e.g. `"é".repeat(200)`) will panic. Always use `s.len()` for byte fallbacks.
- **Never Invoke `cmd /C` on Untrusted Paths:** Filenames with `&`, `|`, `^`, or `%VAR%` allow command injection through `cmd.exe` even if quotes are stripped. Use `tauri_plugin_opener::open_path` and `reveal_item_in_dir`.
- **No Poison Cascades Under `panic = "abort"`:** Use `lock_or_recover(&mutex)` and `SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()` instead of bare `.unwrap()`.
- **Never Block WebView2's UI Thread in `DownloadEvent::Requested`:** Do not run network `HEAD` requests inside download callbacks (freezes UI, lacks cookies, consumes one-time tokens). Prefer WebView2's pre-populated `destination.file_name()`, fall back to URL segment, sanitize (control chars, `..`, reserved Windows names `CON`/`NUL`/`COM1`), and deduplicate (`file (1).ext`).

---

## 3. Web & Cloud Protocol Accuracy

- **OAuth 2.0 Desktop Loopback (RFC 8252):**
  1. Never load Google OAuth inside an embedded WebView (`403 disallowed_useragent`); use `tauri_plugin_opener::open_url`.
  2. Bind `TcpListener::bind("127.0.0.1:8919")` **before** opening the browser so redirects never race, and loop past `/favicon.ico` or speculative sockets (`204 No Content`) until `/callback` arrives.
  3. Parse HTTP request lines with `line.split_whitespace().nth(1)` before `split_once('?')` — splitting on first space leaves `" HTTP/1.1"` attached to the last query param and breaks `state` validation.
  4. Always verify random `state`, store tokens/`client_secret` in the OS `keyring` (never plaintext SQLite), and support optional `client_secret` in token/refresh forms.
- **Google Drive `appDataFolder` API:**
  - Creating files requires `"parents": ["appDataFolder"]` and `Content-Type: multipart/related` (not `multipart/form-data`).
  - Updating existing files uses `PATCH` (not `PUT`).
  - Check `401 UNAUTHORIZED` (refresh token + retry) **before** `404 FILE_NOT_FOUND` (clear stale `drive_file_id` + recreate), and propagate `401` out of `discover_backup_file` too.
- **DOM API & Custom Scheme Security:**
  - `window.find(term, caseSensitive, backwards, wrapAround)` takes `backwards` as the **3rd** argument, not the 2nd.
  - Any custom scheme intercepted in `on_navigation` (`rustbrowser-shortcut://`) MUST carry a per-tab/per-launch random nonce validated in Rust so untrusted webpages cannot spoof chrome actions.

---

## 4. Multi-Window & Browser UX Invariants

- **Explicit Tab Switches vs. Background Polling:** `updateAddress()` should only skip overwriting `#address` during background polling (`!force`). Explicit `newTab`, `activateTab`, `closeTab`, and `tab-added` must pass `force = true` so the previous tab's URL never stays stuck when switching tabs.
- **Scope State Strictly by Window:**
  - `emit_to(win_label, ...)` for tab/menu/shortcut events.
  - Only `winLabel === 'main'` restores and saves `session_urls` (`Ctrl+N` `win-*` windows start with one fresh tab).
  - Incognito windows (`winLabel.startsWith('incognito')`) must apply `.incognito(true)` to **every child tab**, and skip SQLite history, downloads logging, session save, and `Ctrl+Shift+T` closed-tab stack.
- **Keep Multi-Window UI Synced:** Emit `"prefs-changed"` on settings updates and `"restore-done"` on Drive restores; attach `<div id="statusbar" class="hidden"></div>` to every panel HTML that calls `toast()`.
- **Tab Strip Layout:** Keep `#tabs` sized with `max-width: calc(100% - 34px); min-width: 0;` and `#newTabBtn` with `flex: none;` so `+` stays beside the last tab, and call `.scrollIntoView({ block: 'nearest', inline: 'nearest' })` on the active tab.

---

## 5. Pre-Ship Verification Checklist

Always run all four from `c:\Users\Administrator\Documents\Strata\Workspace\rust-browser` before reporting done:
```powershell
npm run bundle
cargo test --manifest-path src-tauri/Cargo.toml
cargo clippy --all-targets --manifest-path src-tauri/Cargo.toml -- -D warnings
npx tauri build
```
Then verify `frontend/bundle.js` and `src-tauri/target/release/rust-browser.exe` timestamps are fresh.
