//! SQLite storage: connection wrapper, schema, and bookmarks / history /
//! settings helpers. Every mutex access goes through [`lock_or_recover`] so a
//! panic while holding the lock can never cascade (release builds use
//! `panic = "abort"`).

use rusqlite::{params, Connection};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, State};

/// Shared SQLite connection.
#[derive(Clone)]
pub struct Db(pub Arc<Mutex<Connection>>);

/// Locks a mutex, recovering the guard when an earlier holder panicked
/// instead of propagating the poison.
pub fn lock_or_recover<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Current Unix time in seconds (0 when the system clock is before the epoch).
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub const HISTORY_LIMIT: i64 = 5000;

pub fn init_db(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS bookmarks(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            url TEXT NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            added_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS history(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            url TEXT NOT NULL,
            title TEXT NOT NULL DEFAULT '',
            visited_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS settings(
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS downloads(
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            url TEXT NOT NULL,
            filename TEXT NOT NULL DEFAULT '',
            path TEXT NOT NULL DEFAULT '',
            status TEXT NOT NULL DEFAULT 'downloading',
            started_at INTEGER NOT NULL,
            finished_at INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_history_visited ON history(visited_at);
        CREATE INDEX IF NOT EXISTS idx_downloads_started ON downloads(started_at);",
    )
}

pub fn db_set_setting(db: &Db, key: &str, value: &str) -> Result<(), String> {
    let conn = lock_or_recover(&db.0);
    conn.execute(
        "INSERT INTO settings(key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = ?2",
        params![key, value],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn db_get_setting(db: &Db, key: &str) -> Option<String> {
    let conn = lock_or_recover(&db.0);
    conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| {
        r.get(0)
    })
    .ok()
}

/// Records a history visit, skipping consecutive duplicates and trimming old entries.
pub fn record_history(conn: &Connection, url: &str, title: &str, limit: i64) -> bool {
    let last: Option<String> = conn
        .query_row("SELECT url FROM history ORDER BY visited_at DESC LIMIT 1", [], |r| {
            r.get(0)
        })
        .ok();
    if last.as_deref() == Some(url) {
        return false;
    }
    conn.execute(
        "INSERT INTO history(url, title, visited_at) VALUES (?1, ?2, ?3)",
        params![url, title, now()],
    )
    .ok();
    conn.execute(
        "DELETE FROM history WHERE id NOT IN (SELECT id FROM history ORDER BY visited_at DESC LIMIT ?1)",
        params![limit],
    )
    .ok();
    true
}

/* ---------------- bookmarks ---------------- */

/// Adds a bookmark, refreshing the title of an existing entry instead of
/// inserting a duplicate for the same URL.
pub fn insert_or_update_bookmark(conn: &Connection, url: &str, title: &str) -> rusqlite::Result<()> {
    let exists: i64 = conn.query_row(
        "SELECT COUNT(*) FROM bookmarks WHERE url = ?1",
        params![url],
        |r| r.get(0),
    )?;
    if exists > 0 {
        conn.execute(
            "UPDATE bookmarks SET title = ?2 WHERE url = ?1",
            params![url, title],
        )?;
    } else {
        conn.execute(
            "INSERT INTO bookmarks(url, title, added_at) VALUES (?1, ?2, ?3)",
            params![url, title, now()],
        )?;
    }
    Ok(())
}

/// Toggles the bookmark state for a URL. Returns `true` when the bookmark was
/// added, `false` when it was removed.
pub fn bookmark_toggle_row(conn: &Connection, url: &str, title: &str) -> rusqlite::Result<bool> {
    let id: Option<i64> = conn
        .query_row("SELECT id FROM bookmarks WHERE url = ?1", params![url], |r| {
            r.get(0)
        })
        .ok();
    match id {
        Some(id) => {
            conn.execute("DELETE FROM bookmarks WHERE id = ?1", params![id])?;
            Ok(false)
        }
        None => {
            insert_or_update_bookmark(conn, url, title)?;
            Ok(true)
        }
    }
}

/* ---------------- tauri commands ---------------- */

#[tauri::command]
pub fn bookmark_add(db: State<'_, Db>, url: String, title: String) -> Result<(), String> {
    let conn = lock_or_recover(&db.0);
    insert_or_update_bookmark(&conn, &url, &title).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn bookmark_list(db: State<'_, Db>) -> Result<Vec<serde_json::Value>, String> {
    let conn = lock_or_recover(&db.0);
    let mut stmt = conn
        .prepare("SELECT id, url, title FROM bookmarks ORDER BY added_at DESC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(serde_json::json!({
                "id": r.get::<_, i64>(0)?,
                "url": r.get::<_, String>(1)?,
                "title": r.get::<_, String>(2)?
            }))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

#[tauri::command]
pub fn bookmark_remove(db: State<'_, Db>, id: i64) -> Result<(), String> {
    let conn = lock_or_recover(&db.0);
    conn.execute("DELETE FROM bookmarks WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Adds the URL's bookmark if absent, removes it if present.
/// Returns `true` when added, `false` when removed.
#[tauri::command]
pub fn bookmark_toggle(db: State<'_, Db>, url: String, title: String) -> Result<bool, String> {
    let conn = lock_or_recover(&db.0);
    bookmark_toggle_row(&conn, &url, &title).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn history_list(db: State<'_, Db>, limit: i64) -> Result<Vec<serde_json::Value>, String> {
    let conn = lock_or_recover(&db.0);
    let mut stmt = conn
        .prepare("SELECT url, title, visited_at FROM history ORDER BY visited_at DESC LIMIT ?1")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![limit], |r| {
            Ok(serde_json::json!({
                "url": r.get::<_, String>(0)?,
                "title": r.get::<_, String>(1)?,
                "visited_at": r.get::<_, i64>(2)?
            }))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

#[tauri::command]
pub fn history_clear(db: State<'_, Db>) -> Result<(), String> {
    let conn = lock_or_recover(&db.0);
    conn.execute("DELETE FROM history", []).map_err(|e| e.to_string())?;
    Ok(())
}

/// Writes a setting. Changing browsing preferences (`search_engine` or
/// `homepage`) emits `"prefs-changed"` so every open browser window can
/// reload its live preferences without a restart.
#[tauri::command]
pub fn setting_set(
    app: AppHandle,
    db: State<'_, Db>,
    key: String,
    value: String,
) -> Result<(), String> {
    db_set_setting(&db, &key, &value)?;
    if key == "search_engine" || key == "homepage" {
        let _ = app.emit("prefs-changed", serde_json::json!({ "key": key }));
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct Suggestion {
    pub url: String,
    pub title: String,
    pub kind: String,
}

fn strip_url_prefix(s: &str) -> String {
    let lower = s.trim().to_ascii_lowercase();
    let no_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    no_scheme
        .strip_prefix("www.")
        .unwrap_or(no_scheme)
        .to_string()
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Queries ranked autocomplete suggestions from `bookmarks` and `history`.
/// When `query` is empty, returns top bookmarks followed by most recently
/// visited distinct history URLs. When non-empty, scores prefix/substring
/// matches with bookmarks boosted.
pub fn query_suggestions(
    conn: &Connection,
    query: &str,
    limit: usize,
    include_history: bool,
) -> rusqlite::Result<Vec<Suggestion>> {
    use std::collections::{HashMap, HashSet};

    let limit = limit.clamp(1, 20);
    let q = query.trim();

    if q.is_empty() {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out: Vec<Suggestion> = Vec::with_capacity(limit);

        let mut bm_stmt = conn.prepare(
            "SELECT url, title FROM bookmarks ORDER BY added_at DESC LIMIT ?1",
        )?;
        let bm_rows = bm_stmt.query_map(params![limit as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in bm_rows {
            let (url, title) = row?;
            if url.is_empty() || !seen.insert(url.clone()) {
                continue;
            }
            out.push(Suggestion {
                url,
                title,
                kind: "bookmark".to_string(),
            });
            if out.len() >= limit {
                return Ok(out);
            }
        }

        if include_history {
            let mut h_stmt = conn.prepare(
                "SELECT url, title, MAX(visited_at) AS last_v
                 FROM history
                 GROUP BY url
                 ORDER BY last_v DESC
                 LIMIT ?1",
            )?;
            let h_rows = h_stmt.query_map(params![(limit * 2) as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in h_rows {
                let (url, title) = row?;
                if url.is_empty() || !seen.insert(url.clone()) {
                    continue;
                }
                out.push(Suggestion {
                    url,
                    title,
                    kind: "history".to_string(),
                });
                if out.len() >= limit {
                    break;
                }
            }
        }
        return Ok(out);
    }

    let q_lower = q.to_ascii_lowercase();
    let pattern = format!("%{}%", escape_like(&q_lower));

    // url -> (title, kind, ts)
    let mut candidates: HashMap<String, (String, &'static str, i64)> = HashMap::new();

    let mut bm_stmt = conn.prepare(
        "SELECT url, title, added_at
         FROM bookmarks
         WHERE LOWER(url) LIKE ?1 ESCAPE '\\' OR LOWER(title) LIKE ?1 ESCAPE '\\'
         ORDER BY added_at DESC
         LIMIT 40",
    )?;
    let bm_rows = bm_stmt.query_map(params![&pattern], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in bm_rows {
        let (url, title, ts) = row?;
        if url.is_empty() {
            continue;
        }
        candidates.entry(url).or_insert((title, "bookmark", ts));
    }

    if include_history {
        let mut h_stmt = conn.prepare(
            "SELECT url, title, MAX(visited_at) AS last_v
             FROM history
             WHERE LOWER(url) LIKE ?1 ESCAPE '\\' OR LOWER(title) LIKE ?1 ESCAPE '\\'
             GROUP BY url
             ORDER BY last_v DESC
             LIMIT 80",
        )?;
        let h_rows = h_stmt.query_map(params![&pattern], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in h_rows {
            let (url, title, ts) = row?;
            if url.is_empty() {
                continue;
            }
            match candidates.get_mut(&url) {
                Some(existing) => {
                    // Keep bookmark kind, refresh timestamp if history is newer
                    if ts > existing.2 {
                        existing.2 = ts;
                    }
                }
                None => {
                    candidates.insert(url, (title, "history", ts));
                }
            }
        }
    }

    let mut scored: Vec<(i32, i64, Suggestion)> = candidates
        .into_iter()
        .map(|(url, (title, kind, ts))| {
            let mut score = 0i32;
            let host_url = strip_url_prefix(&url);
            let url_lower = url.to_ascii_lowercase();
            let title_lower = title.to_ascii_lowercase();
            if host_url.starts_with(&q_lower) {
                score += 100;
            }
            if title_lower.starts_with(&q_lower) {
                score += 60;
            }
            if url_lower.contains(&q_lower) {
                score += 30;
            }
            if title_lower.contains(&q_lower) {
                score += 15;
            }
            if kind == "bookmark" {
                score += 20;
            }
            (
                score,
                ts,
                Suggestion {
                    url,
                    title,
                    kind: kind.to_string(),
                },
            )
        })
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    scored.truncate(limit);
    Ok(scored.into_iter().map(|(_, _, s)| s).collect())
}

#[tauri::command]
pub fn address_suggestions(
    db: State<'_, Db>,
    window: tauri::Window,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<Suggestion>, String> {
    let conn = lock_or_recover(&db.0);
    // incognito windows must not surface normal-mode history via autocomplete
    let include_history = !window.label().starts_with("incognito");
    query_suggestions(&conn, &query, limit.unwrap_or(7), include_history)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn setting_get(db: State<'_, Db>, key: String) -> Option<String> {
    db_get_setting(&db, &key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_and_upsert() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();
        let db = Db(Arc::new(Mutex::new(conn)));

        db_set_setting(&db, "k1", "v1").unwrap();
        db_set_setting(&db, "k1", "v2").unwrap();
        assert_eq!(db_get_setting(&db, "k1").as_deref(), Some("v2"));
        assert_eq!(db_get_setting(&db, "missing"), None);
    }

    #[test]
    fn bookmark_dedup_and_toggle() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();

        // adding the same URL twice must not create a duplicate
        insert_or_update_bookmark(&conn, "https://a.dev", "A").unwrap();
        insert_or_update_bookmark(&conn, "https://a.dev", "A (renamed)").unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM bookmarks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let title: String = conn
            .query_row("SELECT title FROM bookmarks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "A (renamed)");

        // toggle removes the existing bookmark
        assert!(!bookmark_toggle_row(&conn, "https://a.dev", "").unwrap());
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM bookmarks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);

        // toggling again re-adds it
        assert!(bookmark_toggle_row(&conn, "https://a.dev", "A").unwrap());
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM bookmarks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);

        // distinct URLs stay distinct
        insert_or_update_bookmark(&conn, "https://b.dev", "B").unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM bookmarks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn history_dedup_and_trim() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();

        assert!(record_history(&conn, "https://x.dev/1", "one", 100));
        assert!(!record_history(&conn, "https://x.dev/1", "one", 100)); // consecutive duplicate skipped
        assert!(record_history(&conn, "https://x.dev/2", "two", 100));
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);

        // trim to a small limit
        for i in 0..10 {
            record_history(&conn, &format!("https://x.dev/{i}"), "", 5);
        }
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 5);
    }

    #[test]
    fn suggestions_empty_query_returns_bookmarks_and_recent_history_deduped() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();

        conn.execute(
            "INSERT INTO bookmarks(url, title, added_at) VALUES ('https://bm.dev', 'Bookmark', 100)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO history(url, title, visited_at) VALUES ('https://bm.dev', 'Bookmark', 200)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO history(url, title, visited_at) VALUES ('https://old.dev', 'Old', 150)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO history(url, title, visited_at) VALUES ('https://new.dev', 'New', 300)",
            [],
        )
        .unwrap();

        let list = query_suggestions(&conn, "", 7, true).unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].url, "https://bm.dev");
        assert_eq!(list[0].kind, "bookmark");
        assert_eq!(list[1].url, "https://new.dev");
        assert_eq!(list[1].kind, "history");
        assert_eq!(list[2].url, "https://old.dev");
    }

    #[test]
    fn suggestions_filter_ranks_prefix_and_bookmarks_first() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();

        conn.execute(
            "INSERT INTO history(url, title, visited_at) VALUES ('https://sub.example.com/rust', 'Sub', 500)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO history(url, title, visited_at) VALUES ('https://rust-lang.org', 'Rust Lang', 200)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bookmarks(url, title, added_at) VALUES ('https://www.rust-docs.dev', 'Rust Docs', 100)",
            [],
        )
        .unwrap();
        // LIKE special chars in DB must not falsely match escaped queries
        conn.execute(
            "INSERT INTO history(url, title, visited_at) VALUES ('https://100percent.dev', 'Literal', 400)",
            [],
        )
        .unwrap();

        let list = query_suggestions(&conn, "rust", 7, true).unwrap();
        assert_eq!(list[0].url, "https://www.rust-docs.dev"); // prefix + bookmark
        assert_eq!(list[1].url, "https://rust-lang.org");     // prefix
        assert_eq!(list[2].url, "https://sub.example.com/rust");

        let pct = query_suggestions(&conn, "100%", 7, true).unwrap();
        assert!(pct.is_empty());
    }

    #[test]
    fn suggestions_without_history_never_return_history_rows() {
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();

        conn.execute(
            "INSERT INTO bookmarks(url, title, added_at) VALUES ('https://bm.dev', 'Bookmark', 100)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO history(url, title, visited_at) VALUES ('https://hist.dev', 'History', 200)",
            [],
        )
        .unwrap();

        // normal windows see bookmarks + history
        let list = query_suggestions(&conn, "", 7, true).unwrap();
        assert_eq!(list.len(), 2);
        // incognito (include_history=false): bookmarks only
        let list = query_suggestions(&conn, "", 7, false).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].url, "https://bm.dev");
        // same for filtered queries
        let list = query_suggestions(&conn, "hist", 7, false).unwrap();
        assert!(list.is_empty());
    }
}