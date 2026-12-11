//! Download handling: filename sanitization, collision-free paths, and the
//! SQLite `downloads` table (recorded on start/finish, skipped for incognito
//! windows by the caller in `tabs.rs`).

use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use tauri::{State, Url};

use crate::db::{lock_or_recover, now, Db};

pub fn downloads_dir() -> PathBuf {
    dirs::download_dir().unwrap_or_else(std::env::temp_dir)
}

/// Makes a string safe to use as a Windows/Unix filename.
pub fn sanitize_filename(name: &str) -> String {
    let mut cleaned: String = name
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c => c,
        })
        .collect();

    // Windows forbids trailing dots/spaces and leading dots are hidden files
    while cleaned.ends_with('.') || cleaned.ends_with(' ') {
        cleaned.pop();
    }
    let trimmed = cleaned.trim_start_matches(['.', ' ']).to_string();
    let mut cleaned = trimmed;

    // Windows reserved device names
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = cleaned
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        cleaned = format!("_{cleaned}");
    }

    if cleaned.is_empty() {
        return "download".to_string();
    }

    // length cap (chars, not bytes), preserving the extension at the LAST dot.
    // `split_at` takes a BYTE index, so the fallback for "no dot" must be the
    // byte length — a char count would panic on dotless multi-byte names.
    if cleaned.chars().count() > 150 {
        let ext_start = cleaned.rfind('.').unwrap_or(cleaned.len());
        let (stem, ext) = cleaned.split_at(ext_start);
        let mut ext = ext.to_string();
        if ext.chars().count() > 30 {
            ext = ext.chars().take(30).collect();
        }
        let keep = 150usize.saturating_sub(ext.chars().count());
        let mut s: String = stem.chars().take(keep).collect();
        s.push_str(&ext);
        cleaned = s;
    }

    cleaned
}

/// Strips a trailing " (n)" duplicate suffix from a file stem so repeated
/// calls don't stack ("file (1)" -> "file").
fn strip_dup_suffix(stem: &str) -> &str {
    if let Some(open) = stem.rfind(" (") {
        let rest = &stem[open + 2..];
        if let Some(close) = rest.find(')') {
            let digits = &rest[..close];
            if close + 1 == rest.len() && !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return &stem[..open];
            }
        }
    }
    stem
}

/// If `path` already exists, appends " (1)", " (2)", … before the extension
/// so an existing download is never overwritten.
pub fn unique_download_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().map(PathBuf::from).unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|s| strip_dup_suffix(&s.to_string_lossy()).to_string())
        .unwrap_or_else(|| "download".to_string());
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    for n in 1..1000 {
        let candidate = parent.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}

/// Last path segment of a URL, if it looks like a filename.
pub fn filename_from_url(url: &Url) -> Option<String> {
    url.path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/* ---------------- downloads table ---------------- */

/// Records a download start and returns its row id.
pub fn record_download_start(conn: &Connection, url: &str, filename: &str, path: &str) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO downloads(url, filename, path, status, started_at)
         VALUES (?1, ?2, ?3, 'downloading', ?4)",
        params![url, filename, path, now()],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Marks the most recent unfinished download for `url` as completed/failed,
/// updating the final path when provided.
pub fn record_download_finish(conn: &Connection, url: &str, path: Option<&str>, success: bool) -> rusqlite::Result<()> {
    let status = if success { "completed" } else { "failed" };
    conn.execute(
        "UPDATE downloads
            SET status = ?1,
                path = COALESCE(?2, path),
                finished_at = ?3
          WHERE id = (SELECT id FROM downloads
                       WHERE url = ?4 AND finished_at IS NULL
                       ORDER BY id DESC LIMIT 1)",
        params![status, path, now(), url],
    )?;
    Ok(())
}

pub fn downloads_list_rows(conn: &Connection, limit: i64) -> rusqlite::Result<Vec<serde_json::Value>> {
    let mut stmt = conn.prepare(
        "SELECT id, url, filename, path, status, started_at, finished_at
           FROM downloads ORDER BY started_at DESC, id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![limit], |r| {
        Ok(serde_json::json!({
            "id": r.get::<_, i64>(0)?,
            "url": r.get::<_, String>(1)?,
            "filename": r.get::<_, String>(2)?,
            "path": r.get::<_, String>(3)?,
            "status": r.get::<_, String>(4)?,
            "started_at": r.get::<_, i64>(5)?,
            "finished_at": r.get::<_, Option<i64>>(6)?
        }))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn downloads_clear_rows(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM downloads", [])?;
    Ok(())
}

/* ---------------- tauri commands ---------------- */

#[tauri::command]
pub fn downloads_list(db: State<'_, Db>, limit: i64) -> Result<Vec<serde_json::Value>, String> {
    let conn = lock_or_recover(&db.0);
    downloads_list_rows(&conn, limit).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn downloads_clear(db: State<'_, Db>) -> Result<(), String> {
    let conn = lock_or_recover(&db.0);
    downloads_clear_rows(&conn).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn open_downloads_folder() {
    let dir = downloads_dir();
    let _ = std::process::Command::new("explorer").arg(&dir).spawn();
}

/// Opens a downloaded file with its default application via the opener
/// plugin (ShellExecute on Windows) — downloaded filenames are NEVER routed
/// through `cmd.exe`, which would allow command injection.
#[tauri::command]
pub fn open_file(path: String) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("empty path".into());
    }
    tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| e.to_string())
}

/// Reveals a downloaded file in Explorer (with it selected) via the opener
/// plugin instead of a hand-built `explorer /select,` command line.
#[tauri::command]
pub fn show_in_folder(path: String) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("empty path".into());
    }
    tauri_plugin_opener::reveal_item_in_dir(&path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_removes_unsafe_chars() {
        assert_eq!(sanitize_filename("a<b>:c|d?.txt"), "a_b__c_d_.txt");
        assert_eq!(sanitize_filename("path/traversal\\name"), "path_traversal_name");
        assert_eq!(sanitize_filename(""), "download");
        assert_eq!(sanitize_filename(".."), "download");
        assert_eq!(sanitize_filename("trailing..."), "trailing");
        assert_eq!(sanitize_filename("CON"), "_CON");
        assert_eq!(sanitize_filename("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_filename("file\x00name.txt"), "filename.txt");
    }

    #[test]
    fn sanitize_filename_caps_length_preserving_last_extension() {
        let long_stem = "a".repeat(300);
        let out = sanitize_filename(&format!("{long_stem}.tar.gz"));
        assert_eq!(out.chars().count(), 150);
        assert!(out.ends_with(".gz"));
        // the cap is counted in chars, not bytes
        let wide = "é".repeat(200);
        let out = sanitize_filename(&format!("{wide}.txt"));
        assert_eq!(out.chars().count(), 150);
        assert!(out.ends_with(".txt"));
        // short names are untouched, dots in the stem are fine
        assert_eq!(sanitize_filename("report.final.pdf"), "report.final.pdf");
    }

    #[test]
    fn sanitize_filename_handles_dotless_multibyte_names() {
        // regression: split_at takes a byte index, so using the char count as
        // the "no dot" fallback panicked on names like this one
        let out = sanitize_filename(&"é".repeat(200));
        assert_eq!(out.chars().count(), 150);
        assert_eq!(out.len(), 300);
        assert!(out.chars().all(|c| c == 'é'));

        // multi-byte stem WITH a dot still caps correctly
        let out = sanitize_filename(&format!("{}x.zip", "é".repeat(200)));
        assert_eq!(out.chars().count(), 150);
        assert!(out.ends_with(".zip"));

        // ASCII dotless long name still caps
        let out = sanitize_filename(&"a".repeat(300));
        assert_eq!(out.chars().count(), 150);
    }

    #[test]
    fn unique_download_path_avoids_overwriting() {
        let dir = std::env::temp_dir().join(format!("rustbrowser-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let base = dir.join("file.txt");
        assert_eq!(unique_download_path(&base), base); // nothing there yet

        std::fs::write(&base, b"x").unwrap();
        let one = unique_download_path(&base);
        assert_eq!(one.file_name().unwrap(), "file (1).txt");

        std::fs::write(&one, b"x").unwrap();
        // both taken → first free slot is (2), not an existing path
        assert_eq!(unique_download_path(&base).file_name().unwrap(), "file (2).txt");
        assert_eq!(unique_download_path(&one).file_name().unwrap(), "file (2).txt");

        // no extension → " (n)" is appended bare
        let plain = dir.join("archive");
        std::fs::write(&plain, b"x").unwrap();
        assert_eq!(unique_download_path(&plain).file_name().unwrap(), "archive (1)");

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn filename_from_url_extracts_last_segment() {
        let url = Url::parse("https://x.dev/files/report.pdf?dl=1").unwrap();
        assert_eq!(filename_from_url(&url).as_deref(), Some("report.pdf"));
        let no_seg = Url::parse("https://x.dev/").unwrap();
        assert_eq!(filename_from_url(&no_seg), None);
    }

    #[test]
    fn downloads_table_crud() {
        use crate::db::init_db;
        let conn = Connection::open_in_memory().unwrap();
        init_db(&conn).unwrap();

        let url = "https://x.dev/file.zip";
        let id = record_download_start(&conn, url, "file.zip", r"C:\dl\file.zip").unwrap();
        assert!(id > 0);

        // still downloading, no finish time yet
        let list = downloads_list_rows(&conn, 10).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["status"], "downloading");
        assert!(list[0]["finished_at"].is_null());

        // finish with a moved final path
        record_download_finish(&conn, url, Some(r"C:\dl\file (1).zip"), true).unwrap();
        let list = downloads_list_rows(&conn, 10).unwrap();
        assert_eq!(list[0]["status"], "completed");
        assert_eq!(list[0]["path"], r"C:\dl\file (1).zip");
        assert!(!list[0]["finished_at"].is_null());

        // a failed download keeps its recorded path when none is provided
        let id2 = record_download_start(&conn, "https://y.dev/x", "x", r"C:\dl\x").unwrap();
        assert_ne!(id2, id);
        record_download_finish(&conn, "https://y.dev/x", None, false).unwrap();
        let list = downloads_list_rows(&conn, 10).unwrap();
        let failed = list.iter().find(|r| r["url"] == "https://y.dev/x").unwrap();
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["path"], r"C:\dl\x");

        // clearing empties the table
        downloads_clear_rows(&conn).unwrap();
        assert!(downloads_list_rows(&conn, 10).unwrap().is_empty());
    }
}