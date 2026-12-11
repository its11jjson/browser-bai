# Browser BAI

A lightweight browser built with **Rust** (Tauri v2 + WebView2). Chrome-like core features,
without the weight: tabs, address bar, bookmarks, history, downloads manager, zoom,
find-in-page, incognito windows, per-site blocking, Google sign-in, and cloud backup of
your data.

## Why it's lightweight

- No bundled Chromium engine — it reuses the **WebView2 runtime already installed on Windows**,
  the same rendering engine Edge uses.
- Native Rust backend (~small binary, minimal RAM footprint vs Chrome's multi-process model).
- Plain HTML/CSS/JS chrome bundled by esbuild — no heavy frontend framework.

## Features

| Area | Details |
|---|---|
| Tabs | Multi-tab browsing inside one window (native WebView2 child webviews), session restore on restart, middle-click a tab to close it |
| Navigation | Address bar with configurable search engine (Google / DuckDuckGo / Bing / Brave), bare-domain handling, back/forward/reload/home (configurable homepage) |
| Keyboard shortcuts | The full Chrome-standard Windows set (see table below) works **both in the chrome and while focus is inside a webpage**, scoped to the active window |
| Bookmarks | Bookmark bar, smart star (★ filled when bookmarked, toggles add/remove, no duplicate URLs), bookmark menu |
| History | Searchable history panel, auto-recorded, capped at 5000 entries, Chrome history import |
| Downloads | Downloads manager panel (Open file / Show in folder / Clear list, live updates); incognito downloads are not recorded |
| Google account | OAuth 2.0 **PKCE** sign-in (no client secret needed for desktop apps); tokens stored in the OS keyring |
| Backup & sync | Bookmarks + history backed up to your Google Drive **appDataFolder** (private to the app); recovers automatically from expired tokens and stale file ids |
| Zoom | Per-tab zoom (buttons and Ctrl +/−/0) |
| Find in page | Ctrl+F inline bar |
| Incognito | Separate incognito window with isolated, non-persistent data; history and downloads are never recorded |
| Site controls | Block sites from navigating; clear a tab's cookies/storage/cache |

## Keyboard shortcuts

All shortcuts work identically whether focus is in the browser toolbar **or inside a
child webpage** (an injected interceptor forwards in-page keys to the browser shell),
and are strictly scoped to the window you pressed them in.

| Shortcut | Action |
|---|---|
| `Ctrl+T` | New tab |
| `Ctrl+W` / `Ctrl+F4` | Close active tab (pushed onto a per-window closed-tab stack, max 25; incognito is never recorded) |
| `Ctrl+Shift+T` | Reopen last closed tab of this window |
| `Ctrl+N` | New browser window (`win-<uuid>`) |
| `Ctrl+Shift+N` | New incognito window |
| `Ctrl+Tab` / `Ctrl+PageDown` | Next tab (wraps around) |
| `Ctrl+Shift+Tab` / `Ctrl+PageUp` | Previous tab (wraps around) |
| `Ctrl+1`..`Ctrl+8` | Jump to tab N |
| `Ctrl+9` | Jump to the last (rightmost) tab |
| `Alt+Left` / `Alt+Right` | Back / Forward |
| `Alt+Home` | Homepage |
| `F5` / `Ctrl+R` | Reload |
| `Ctrl+F5` / `Ctrl+Shift+R` | Hard reload (cache-busting) |
| `Ctrl+L` / `Alt+D` / `F6` | Focus & select the address bar |
| `Alt+Enter` (in address bar) | Open the URL/search in a new tab |
| `Ctrl+Enter` (in address bar) | Complete a bare word `foo` as `https://www.foo.com` and navigate |
| `Ctrl+F` | Open & focus the inline find bar |
| `F3` / `Ctrl+G` · `Shift+F3` / `Ctrl+Shift+G` | Find next / previous |
| `Esc` | Close the find bar |
| `Ctrl++` / `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | Zoom in / out / reset to 100% |
| `F11` | Toggle fullscreen |
| `Ctrl+D` | Toggle bookmark for the current page |
| `Ctrl+H` | History panel |
| `Ctrl+J` | Downloads panel |
| `Ctrl+,` | Settings panel |
| `Ctrl+Shift+B` | Toggle the bookmarks bar (child webviews move between y = 78 and y = 106 accordingly) |

Page-native editing/scrolling keys (`Ctrl+C/V/X/A/Z/Y`, `Ctrl+P`, `Space`, `Home`/`End`,
arrow keys without `Alt`) are never intercepted.

## Building

Prerequisites: Rust (MSVC), Node.js, WebView2 runtime (preinstalled on Windows 10/11).

```powershell
npm install
npm run bundle                                                    # builds frontend/bundle.js
cargo build --release --manifest-path src-tauri/Cargo.toml        # builds src-tauri/target/release/rust-browser.exe
```

Or with the Tauri CLI: `npx tauri build` (release exe + NSIS installer).

## Google sign-in setup (one-time, ~5 minutes)

1. Go to [Google Cloud Console](https://console.cloud.google.com) → create a project.
2. **APIs & Services → OAuth consent screen**: configure (External), add scopes
   `openid`, `email`, `profile`, and `https://www.googleapis.com/auth/drive.appdata`.
3. **Credentials → Create credentials → OAuth client ID** → type **Desktop app**.
4. Copy the client ID into Browser BAI: menu ⋮ → Settings → paste → Save → Sign in.
   (A client *secret* is optional and stored in the OS keyring; desktop OAuth
   clients normally work without it.)

The app uses redirect URI `http://localhost:8919/callback`, served by a temporary
loopback listener on `127.0.0.1:8919` — no server or admin rights needed. Sign-in
times out after 5 minutes; if another program already holds that port the sign-in
will fail with a "cannot listen" error.
Backup files live in your Drive's hidden app-data folder, invisible to other apps and to you in
the Drive UI — they are only reachable through this app.

## Data locations

- Profile database (bookmarks/history/settings/downloads): `%APPDATA%\com.rustbrowser.app\browser.db`
- Downloads: your system Downloads folder.

## Project layout

```
frontend/                UI chrome
  index.html             browser window (tab strip + navbar + bookmark/find bars)
  newtab.html            dark static new-tab page (no IPC)
  history.html           history panel
  downloads.html         downloads manager panel
  settings.html          settings (account, backup, browsing prefs, site controls)
  app.js / bundle.js     chrome logic (bundled with esbuild)
  styles.css             shared dark theme
AGENT_LESSONS.md         engineering lessons & platform rules for AI agents
src-tauri/               Rust backend
  src/main.rs            slim entry point: module wiring + Tauri builder
  src/db.rs              SQLite store, bookmarks/history/settings commands
  src/tabs.rs            tab/window management, navigation, site blocking,
                         in-page keyboard-shortcut channel
  src/downloads.rs       filename sanitization, downloads table & commands
  src/menu.rs            native context menu (⋮)
  src/oauth.rs           Google OAuth 2.0 + PKCE, OS keyring
  src/drive.rs           Google Drive backup (appDataFolder)
  src/chrome_import.rs   Google Chrome history importer (profile discovery + safe copy)
```

## Known limitations

- Rendering engine is WebView2 (same as Edge). A fully custom Rust engine (Servo) is a
  possible future path but not production-ready for general browsing yet.
- In-page keyboard shortcuts are injected into the top frame of each tab; keys focused
  inside nested `<iframe>`s are not intercepted.
- Per-site cookie *deletion* is not exposed individually; you can block sites or clear all
  data for a tab. Google sign-in token auto-refresh happens on backup calls.
- No extension support, no reader mode.