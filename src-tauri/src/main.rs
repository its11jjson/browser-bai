#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Browser BAI backend entry point: wires the modules together and runs the
//! Tauri builder. All functionality lives in:
//!   db.rs       SQLite storage + bookmarks/history/settings commands
//!   tabs.rs     tab/window management, navigation, site blocking, shortcuts
//!   downloads.rs  filename handling + downloads table & commands
//!   menu.rs     native context menu (⋮)
//!   oauth.rs       Google sign-in (OAuth 2.0 + PKCE) + OS keyring
//!   drive.rs       Google Drive backup (appDataFolder)
//!   chrome_import.rs  Google Chrome history importer

mod chrome_import;
mod db;
mod downloads;
mod drive;
mod menu;
mod oauth;
mod tabs;

use std::sync::{Arc, Mutex};

use rusqlite::Connection;
use tauri::{Emitter, Manager};

use crate::db::{db_get_setting, lock_or_recover, Db};
use crate::tabs::{
    Blocked, Chrome, ClosedTabs, DragHoverState, FullscreenState, PendingWindowTabs, SuggestPopups,
    Tabs,
};

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let dir = app
                .path()
                .app_data_dir()
                .map_err(|e| format!("app data dir: {e}"))?;
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let conn = Connection::open(dir.join("browser.db")).map_err(|e| e.to_string())?;
            db::init_db(&conn).map_err(|e| e.to_string())?;
            let db = Db(Arc::new(Mutex::new(conn)));

            // restore blocked-site list
            let blocked = Blocked::default();
            if let Some(json) = db_get_setting(&db, "blocked_sites") {
                if let Ok(list) = serde_json::from_str::<Vec<String>>(&json) {
                    *lock_or_recover(&blocked.0) = list;
                }
            }

            app.manage(db);
            app.manage(blocked);
            app.manage(Tabs::default());
            app.manage(Chrome::default());
            app.manage(ClosedTabs::default());
            app.manage(SuggestPopups::default());
            app.manage(PendingWindowTabs::default());
            app.manage(DragHoverState::default());
            app.manage(FullscreenState::default());
            app.manage(oauth::OauthState::default());
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label().starts_with("suggest-") {
                return;
            }
            match event {
                // keep tab webviews filling the area below the toolbar when the window resizes
                tauri::WindowEvent::Resized(_) => {
                    tabs::hide_suggest_popup(window.app_handle(), window.label());
                    tabs::resize_tabs_for_window(window);
                }
                tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Focused(false) => {
                    tabs::hide_suggest_popup(window.app_handle(), window.label());
                }
                // clean up tab registry entries when a window is destroyed
                tauri::WindowEvent::Destroyed => {
                    let tabs: tauri::State<'_, Tabs> = window.state();
                    tabs::cleanup_window_pub(&tabs, window.label());
                    let chrome: tauri::State<'_, Chrome> = window.state();
                    let closed: tauri::State<'_, ClosedTabs> = window.state();
                    tabs::cleanup_window_chrome(&chrome, &closed, window.label());
                    let popups: tauri::State<'_, SuggestPopups> = window.state();
                    tabs::cleanup_suggest_popup(window.app_handle(), &popups, window.label());
                    let pending: tauri::State<'_, PendingWindowTabs> = window.state();
                    tabs::cleanup_pending_tab(&pending, window.label());
                    let fs: tauri::State<'_, FullscreenState> = window.state();
                    tabs::cleanup_fullscreen(&fs, window.label());
                }
                _ => {}
            }
        })
        .on_menu_event(|app, event| {
            // route native menu clicks back to the owning window
            let raw = event.id().0.clone();
            let parts: Vec<&str> = raw.split('|').collect();
            match parts.as_slice() {
                ["bm", win, id] if *id != "none" => {
                    if let Some(url) = menu_bookmark_url(app, id) {
                        let _ = app.emit_to(
                            win,
                            "menu-action",
                            serde_json::json!({ "id": raw, "url": url }),
                        );
                    }
                }
                ["act", name, win] => {
                    let _ = app.emit_to(
                        win,
                        "menu-action",
                        serde_json::json!({ "id": raw, "action": name }),
                    );
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            // tabs / windows
            tabs::window_label,
            tabs::tab_new,
            tabs::tab_navigate,
            tabs::tab_close,
            tabs::tab_activate,
            tabs::tab_state,
            tabs::tab_reload,
            tabs::tab_set_zoom,
            tabs::tab_eval,
            tabs::tab_find,
            tabs::tab_clear_data,
            tabs::tabs_reopen,
            tabs::tabs_jump,
            tabs::tabs_reorder,
            tabs::tab_drag_hover,
            tabs::tab_drag_clear,
            tabs::tab_drag_drop,
            tabs::window_take_initial_tab,
            tabs::address_complete,
            tabs::window_toggle_fullscreen,
            tabs::window_close,
            tabs::chrome_set_metrics,
            tabs::suggestions_show,
            tabs::suggestions_select,
            tabs::suggestions_hide,
            tabs::suggestions_get,
            tabs::suggestions_pick,
            tabs::open_in_main,
            tabs::open_window,
            tabs::open_incognito,
            tabs::open_panel,
            // site blocking
            tabs::site_block_add,
            tabs::site_block_list,
            tabs::site_block_remove,
            // downloads
            downloads::open_downloads_folder,
            downloads::downloads_list,
            downloads::downloads_clear,
            downloads::open_file,
            downloads::show_in_folder,
            // menu
            menu::show_menu,
            // bookmarks / history / settings
            db::bookmark_add,
            db::bookmark_list,
            db::bookmark_remove,
            db::bookmark_toggle,
            db::history_list,
            db::history_clear,
            db::setting_set,
            db::setting_get,
            db::address_suggestions,
            // Google sign-in
            oauth::oauth_start,
            oauth::oauth_status,
            oauth::oauth_signout,
            oauth::oauth_set_client_secret,
            oauth::oauth_get_client_secret,
            // Drive backup
            drive::backup_push,
            drive::backup_pull,
            // Chrome history import
            chrome_import::chrome_profiles,
            chrome_import::import_chrome_history
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn menu_bookmark_url(app: &tauri::AppHandle, id: &str) -> Option<String> {
    let db: tauri::State<'_, Db> = app.state();
    let conn = lock_or_recover(&db.0);
    conn.query_row(
        "SELECT url FROM bookmarks WHERE id = ?1",
        rusqlite::params![id.parse::<i64>().ok()?],
        |r| r.get(0),
    )
    .ok()
}