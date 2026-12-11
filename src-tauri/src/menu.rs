//! Native context menu (⋮ button): rebuilt fresh on every click so bookmarks
//! reflect current data. Menu clicks are routed back to the owning window as
//! "menu-action" events, so no HTML dropdown is ever occluded by tabs.

use tauri::menu::{ContextMenu, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::{AppHandle, LogicalPosition, Manager, State};

use crate::db::{db_get_setting, lock_or_recover, Db};

#[tauri::command]
pub async fn show_menu(app: AppHandle, window: tauri::Window, x: f64, y: f64) -> Result<(), String> {
    let win_label = window.label().to_string();
    let db: State<'_, Db> = app.state();
    let signed_in = db_get_setting(&db, "google_email").is_some();

    let menu = Menu::new(&app).map_err(|e| e.to_string())?;

    // Bookmarks submenu
    let bookmarks = Submenu::new(&app, "Bookmarks", true).map_err(|e| e.to_string())?;
    let rows: Vec<(i64, String, String)> = {
        let conn = lock_or_recover(&db.0);
        let mut stmt = conn
            .prepare("SELECT id, url, title FROM bookmarks ORDER BY added_at DESC LIMIT 30")
            .map_err(|e| e.to_string())?;
        let mapped = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
            .map_err(|e| e.to_string())?;
        mapped.filter_map(|r| r.ok()).collect()
    };
    if rows.is_empty() {
        let none = MenuItem::with_id(&app, format!("bm|{win_label}|none"), "No bookmarks", false, None::<&str>)
            .map_err(|e| e.to_string())?;
        bookmarks.append(&none).map_err(|e| e.to_string())?;
    } else {
        for (id, url, title) in &rows {
            let mut text = if title.is_empty() { url.clone() } else { title.clone() };
            if text.len() > 60 {
                text = text.chars().take(57).collect::<String>() + "…";
            }
            let item = MenuItem::with_id(&app, format!("bm|{win_label}|{id}"), text, true, None::<&str>)
                .map_err(|e| e.to_string())?;
            bookmarks.append(&item).map_err(|e| e.to_string())?;
        }
    }
    menu.append(&bookmarks).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator(&app).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;

    let actions = [
        ("act|history", "History"),
        ("act|downloads-panel", "Downloads"),
        ("act|downloads", "Open downloads folder"),
    ];
    for (id, text) in actions {
        let item = MenuItem::with_id(&app, format!("{id}|{win_label}"), text, true, None::<&str>)
            .map_err(|e| e.to_string())?;
        menu.append(&item).map_err(|e| e.to_string())?;
    }
    menu.append(&PredefinedMenuItem::separator(&app).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;

    if signed_in {
        let item = MenuItem::with_id(&app, format!("act|signout|{win_label}"), "Sign out of Google", true, None::<&str>)
            .map_err(|e| e.to_string())?;
        menu.append(&item).map_err(|e| e.to_string())?;
        let item = MenuItem::with_id(&app, format!("act|backup-push|{win_label}"), "Back up to Google Drive", true, None::<&str>)
            .map_err(|e| e.to_string())?;
        menu.append(&item).map_err(|e| e.to_string())?;
        let item = MenuItem::with_id(&app, format!("act|backup-pull|{win_label}"), "Restore from Google Drive", true, None::<&str>)
            .map_err(|e| e.to_string())?;
        menu.append(&item).map_err(|e| e.to_string())?;
    } else {
        let item = MenuItem::with_id(&app, format!("act|signin|{win_label}"), "Sign in with Google…", true, None::<&str>)
            .map_err(|e| e.to_string())?;
        menu.append(&item).map_err(|e| e.to_string())?;
    }
    menu.append(&PredefinedMenuItem::separator(&app).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;

    let site_actions = [
        ("act|block-site", "Block this site"),
        ("act|clear-tab", "Clear this tab's site data"),
        ("act|clear-history", "Clear history"),
    ];
    for (id, text) in site_actions {
        let item = MenuItem::with_id(&app, format!("{id}|{win_label}"), text, true, None::<&str>)
            .map_err(|e| e.to_string())?;
        menu.append(&item).map_err(|e| e.to_string())?;
    }

    menu.popup_at(window, LogicalPosition::new(x, y)).map_err(|e| e.to_string())
}