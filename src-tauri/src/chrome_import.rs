//! Google Chrome history importer: discovers Chrome profiles under
//! `%LOCALAPPDATA%\Google\Chrome\User Data`, safely copies `History` (plus any
//! WAL/SHM siblings) to a temp folder so Chrome's active file locks never block
//! reading, converts WebKit/Chrome microsecond timestamps to Unix seconds, and
//! inserts deduplicated entries into Browser BAI's SQLite `history` table.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use tauri::{AppHandle, Emitter, State};

use crate::db::{lock_or_recover, Db, HISTORY_LIMIT};
use crate::tabs::is_internal_url;

/// Seconds between Windows/WebKit epoch (1601-01-01T00:00:00Z) and Unix epoch
/// (1970-01-01T00:00:00Z).
const CHROME_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct ChromeProfile {
    pub dir: String,
    pub name: String,
}

/// Converts a Chrome `last_visit_time` (microseconds since 1601-01-01 UTC) to
/// Unix epoch seconds. Returns `None` for zero, negative, or pre-1970 values.
pub fn chrome_time_to_unix(chrome_us: i64) -> Option<i64> {
    if chrome_us <= 0 {
        return None;
    }
    let unix = (chrome_us / 1_000_000) - CHROME_EPOCH_OFFSET_SECS;
    if unix > 0 {
        Some(unix)
    } else {
        None
    }
}

pub fn chrome_user_data_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("Google").join("Chrome").join("User Data"))
}

fn read_profile_display_names(user_data_dir: &Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Ok(raw) = std::fs::read_to_string(user_data_dir.join("Local State")) else {
        return names;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return names;
    };
    if let Some(cache) = v
        .get("profile")
        .and_then(|p| p.get("info_cache"))
        .and_then(|c| c.as_object())
    {
        for (dir, info) in cache {
            if let Some(name) = info.get("name").and_then(|n| n.as_str()) {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    names.insert(dir.clone(), trimmed.to_string());
                }
            }
        }
    }
    names
}

/// Lists Chrome profile folders inside `user_data_dir` that contain a `History`
/// SQLite file, sorted with `"Default"` first and alphabetically after.
pub fn discover_chrome_profiles(user_data_dir: &Path) -> Vec<ChromeProfile> {
    let Ok(entries) = std::fs::read_dir(user_data_dir) else {
        return Vec::new();
    };
    let display_names = read_profile_display_names(user_data_dir);
    let mut profiles = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if !path.join("History").is_file() {
            continue;
        }
        let dir = entry.file_name().to_string_lossy().to_string();
        let name = display_names
            .get(&dir)
            .cloned()
            .unwrap_or_else(|| dir.clone());
        profiles.push(ChromeProfile { dir, name });
    }

    profiles.sort_by(|a, b| {
        let a_def = a.dir == "Default";
        let b_def = b.dir == "Default";
        match (a_def, b_def) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.dir.to_lowercase().cmp(&b.dir.to_lowercase()),
        }
    });
    profiles
}

fn is_safe_profile_dir(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(':')
}

fn copy_chrome_history_to_temp(history_path: &Path) -> Result<(PathBuf, PathBuf), String> {
    let temp_dir =
        std::env::temp_dir().join(format!("rustbrowser-chrome-import-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).map_err(|e| format!("create temp dir: {e}"))?;

    let dest_history = temp_dir.join("History");
    if let Err(e) = std::fs::copy(history_path, &dest_history) {
        let _ = std::fs::remove_dir_all(&temp_dir);
        return Err(format!("copy Chrome History: {e}"));
    }

    // Best-effort copy of WAL/SHM siblings so uncommitted visits are preserved
    // when Chrome is currently running.
    if let Some(parent) = history_path.parent() {
        for suffix in ["History-wal", "History-shm"] {
            let src = parent.join(suffix);
            if src.is_file() {
                let _ = std::fs::copy(&src, temp_dir.join(suffix));
            }
        }
    }

    Ok((temp_dir, dest_history))
}

/// Reads up to `limit` HTTP(S) visits from a Chrome `History` SQLite copy and
/// inserts unseen `(url, visited_at)` rows into `dest` inside one transaction.
/// Returns `(imported, skipped)`.
pub fn import_history_from_sqlite(
    chrome_db_path: &Path,
    dest: &Connection,
    limit: i64,
) -> Result<(usize, usize), String> {
    let rows: Vec<(String, String, i64)> = {
        let src = Connection::open(chrome_db_path).map_err(|e| format!("open Chrome DB: {e}"))?;
        let mut stmt = src
            .prepare(
                "SELECT url, title, last_visit_time
                 FROM urls
                 WHERE (url LIKE 'http://%' OR url LIKE 'https://%')
                   AND last_visit_time > 0
                 ORDER BY last_visit_time DESC
                 LIMIT ?1",
            )
            .map_err(|e| format!("query Chrome history: {e}"))?;
        let mapped = stmt
            .query_map(params![limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| format!("read Chrome rows: {e}"))?;
        let mut out = Vec::new();
        for item in mapped {
            let (url, title, ts) = item.map_err(|e| format!("decode Chrome row: {e}"))?;
            if is_internal_url(&url) {
                continue;
            }
            if let Some(visited_at) = chrome_time_to_unix(ts) {
                out.push((url, title, visited_at));
            }
        }
        out
    };

    let mut imported = 0usize;
    let mut skipped = 0usize;

    let tx = dest
        .unchecked_transaction()
        .map_err(|e| format!("start transaction: {e}"))?;
    {
        let mut exists_stmt = tx
            .prepare("SELECT 1 FROM history WHERE url = ?1 AND visited_at = ?2 LIMIT 1")
            .map_err(|e| e.to_string())?;
        let mut insert_stmt = tx
            .prepare("INSERT INTO history(url, title, visited_at) VALUES (?1, ?2, ?3)")
            .map_err(|e| e.to_string())?;

        for (url, title, visited_at) in rows {
            let exists = exists_stmt
                .exists(params![url, visited_at])
                .map_err(|e| e.to_string())?;
            if exists {
                skipped += 1;
            } else {
                insert_stmt
                    .execute(params![url, title, visited_at])
                    .map_err(|e| e.to_string())?;
                imported += 1;
            }
        }
    }
    tx.execute(
        "DELETE FROM history WHERE id NOT IN (SELECT id FROM history ORDER BY visited_at DESC LIMIT ?1)",
        params![limit],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;

    Ok((imported, skipped))
}

#[tauri::command]
pub fn chrome_profiles() -> Vec<ChromeProfile> {
    chrome_user_data_dir()
        .map(|dir| discover_chrome_profiles(&dir))
        .unwrap_or_default()
}

#[tauri::command]
pub fn import_chrome_history(
    app: AppHandle,
    db: State<'_, Db>,
    profile: Option<String>,
) -> Result<serde_json::Value, String> {
    let user_data_dir =
        chrome_user_data_dir().ok_or_else(|| "Could not locate LocalAppData directory".to_string())?;

    let profile_dir = match profile.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => {
            if !is_safe_profile_dir(p) {
                return Err("Invalid Chrome profile name".to_string());
            }
            p.to_string()
        }
        None => discover_chrome_profiles(&user_data_dir)
            .into_iter()
            .next()
            .map(|p| p.dir)
            .ok_or_else(|| "No Google Chrome profile found on this PC".to_string())?,
    };

    let history_path = user_data_dir.join(&profile_dir).join("History");
    if !history_path.is_file() {
        return Err(format!("Chrome History file not found for profile '{profile_dir}'"));
    }

    let (temp_dir, temp_history) = copy_chrome_history_to_temp(&history_path)?;
    let result = {
        let conn = lock_or_recover(&db.0);
        import_history_from_sqlite(&temp_history, &conn, HISTORY_LIMIT)
    };
    let _ = std::fs::remove_dir_all(&temp_dir);

    let (imported, skipped) = result?;
    let _ = app.emit(
        "history-updated",
        serde_json::json!({ "imported": imported, "skipped": skipped }),
    );
    Ok(serde_json::json!({
        "imported": imported,
        "skipped": skipped,
        "profile": profile_dir
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_db;

    #[test]
    fn chrome_time_conversion_matches_unix_epoch() {
        // 2024-01-01T00:00:00Z = 1_704_067_200 Unix seconds
        let unix_2024 = 1_704_067_200i64;
        let chrome_us = (unix_2024 + CHROME_EPOCH_OFFSET_SECS) * 1_000_000;
        assert_eq!(chrome_time_to_unix(chrome_us), Some(unix_2024));

        assert_eq!(chrome_time_to_unix(0), None);
        assert_eq!(chrome_time_to_unix(-500), None);
        // 1960-01-01 (before Unix epoch) -> None
        let pre_unix_us = (CHROME_EPOCH_OFFSET_SECS - 315_360_000) * 1_000_000;
        assert_eq!(chrome_time_to_unix(pre_unix_us), None);
    }

    #[test]
    fn discover_chrome_profiles_finds_default_and_named_profiles() {
        let dir = std::env::temp_dir().join(format!("rustbrowser-chrome-prof-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("Default")).unwrap();
        std::fs::create_dir_all(dir.join("Profile 1")).unwrap();
        std::fs::create_dir_all(dir.join("Crashpad")).unwrap();

        std::fs::write(dir.join("Default").join("History"), b"").unwrap();
        std::fs::write(dir.join("Profile 1").join("History"), b"").unwrap();
        std::fs::write(
            dir.join("Local State"),
            serde_json::json!({
                "profile": {
                    "info_cache": {
                        "Default": { "name": "Personal" },
                        "Profile 1": { "name": "Work" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let found = discover_chrome_profiles(&dir);
        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(
            found,
            vec![
                ChromeProfile {
                    dir: "Default".into(),
                    name: "Personal".into()
                },
                ChromeProfile {
                    dir: "Profile 1".into(),
                    name: "Work".into()
                },
            ]
        );
    }

    #[test]
    fn import_history_from_sqlite_imports_dedups_filters_and_trims() {
        let dir = std::env::temp_dir().join(format!("rustbrowser-chrome-db-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let chrome_db = dir.join("History");

        let t1 = (1_704_067_200 + CHROME_EPOCH_OFFSET_SECS) * 1_000_000;
        let t2 = (1_704_153_600 + CHROME_EPOCH_OFFSET_SECS) * 1_000_000;
        {
            let src = Connection::open(&chrome_db).unwrap();
            src.execute_batch(
                "CREATE TABLE urls(
                    id INTEGER PRIMARY KEY,
                    url LONGVARCHAR,
                    title LONGVARCHAR,
                    last_visit_time INTEGER NOT NULL
                );",
            )
            .unwrap();
            src.execute(
                "INSERT INTO urls(url, title, last_visit_time) VALUES (?1, ?2, ?3)",
                params!["https://a.dev", "Site A", t1],
            )
            .unwrap();
            src.execute(
                "INSERT INTO urls(url, title, last_visit_time) VALUES (?1, ?2, ?3)",
                params!["http://b.dev", "Site B", t2],
            )
            .unwrap();
            src.execute(
                "INSERT INTO urls(url, title, last_visit_time) VALUES (?1, ?2, ?3)",
                params!["chrome://settings", "Settings", t2],
            )
            .unwrap();
            src.execute(
                "INSERT INTO urls(url, title, last_visit_time) VALUES (?1, ?2, ?3)",
                params!["file:///C:/test.html", "Local", t2],
            )
            .unwrap();
            src.execute(
                "INSERT INTO urls(url, title, last_visit_time) VALUES (?1, ?2, ?3)",
                params!["https://zero.dev", "Zero", 0i64],
            )
            .unwrap();
        }

        let dest = Connection::open_in_memory().unwrap();
        init_db(&dest).unwrap();

        let (imported, skipped) = import_history_from_sqlite(&chrome_db, &dest, 5000).unwrap();
        assert_eq!((imported, skipped), (2, 0));

        // Second import skips both existing (url, visited_at) entries
        let (imported2, skipped2) = import_history_from_sqlite(&chrome_db, &dest, 5000).unwrap();
        assert_eq!((imported2, skipped2), (0, 2));

        // Trimming keeps only the newest `limit` entries
        let (imported3, _) = import_history_from_sqlite(&chrome_db, &dest, 1).unwrap();
        assert_eq!(imported3, 0);
        let remaining: Vec<String> = {
            let mut stmt = dest.prepare("SELECT url FROM history").unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(remaining, vec!["http://b.dev".to_string()]);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
