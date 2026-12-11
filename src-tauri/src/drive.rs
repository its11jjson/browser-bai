//! Google Drive backup (appDataFolder): builds the backup payload, pushes /
//! pulls it, and recovers from expired tokens and stale file ids.

use tauri::{AppHandle, Emitter, State};

use crate::db::{db_get_setting, db_set_setting, lock_or_recover, now, Db};
use crate::oauth::{keystore_get, refresh_access_token};

const BACKUP_FILENAME: &str = "rustbrowser-backup.json";

pub fn build_backup_json(db: &Db) -> Result<Vec<u8>, String> {
    let bookmarks = {
        let conn = lock_or_recover(&db.0);
        let mut stmt = conn
            .prepare("SELECT url, title FROM bookmarks")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(serde_json::json!({ "url": r.get::<_, String>(0)?, "title": r.get::<_, String>(1)? }))
            })
            .map_err(|e| e.to_string())?;
        rows.filter_map(|r| r.ok()).collect::<Vec<_>>()
    };
    let history = {
        let conn = lock_or_recover(&db.0);
        let mut stmt = conn
            .prepare("SELECT url, title, visited_at FROM history")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok(serde_json::json!({
                    "url": r.get::<_, String>(0)?,
                    "title": r.get::<_, String>(1)?,
                    "visited_at": r.get::<_, i64>(2)?
                }))
            })
            .map_err(|e| e.to_string())?;
        rows.filter_map(|r| r.ok()).collect::<Vec<_>>()
    };
    let payload = serde_json::json!({
        "version": 1,
        "exported_at": now(),
        "bookmarks": bookmarks,
        "history": history
    });
    serde_json::to_vec(&payload).map_err(|e| e.to_string())
}

/// Builds a multipart/related body (what the Drive upload API expects for
/// creating files with metadata).
fn multipart_related(metadata: &serde_json::Value, data: &[u8]) -> (String, Vec<u8>) {
    let boundary = format!("----rustbrowser{}", uuid::Uuid::new_v4().to_string().replace('-', ""));
    let meta_str = serde_json::to_string(metadata).unwrap_or_else(|_| "{}".into());
    let mut body: Vec<u8> = Vec::new();
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta_str}\r\n").as_bytes(),
    );
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Type: application/json\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/related; boundary=\"{boundary}\""), body)
}

/// Finds the backup file in the appDataFolder even if the stored id was lost.
/// Returns Err("UNAUTHORIZED") when the token is expired so callers can
/// refresh and retry.
async fn discover_backup_file(client: &reqwest::Client, token: &str) -> Result<Option<String>, String> {
    let q = format!("name='{BACKUP_FILENAME}' and 'appDataFolder' in parents and trashed=false");
    let resp = client
        .get("https://www.googleapis.com/drive/v3/files")
        .query(&[("q", q.as_str()), ("spaces", "appDataFolder"), ("fields", "files(id)")])
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    if status.as_u16() == 401 {
        return Err("UNAUTHORIZED".into());
    }
    let v: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Drive API error {status}: {v}"));
    }
    Ok(v["files"][0]["id"].as_str().map(|s| s.to_string()))
}

/// Creates (multipart/related + parents:[appDataFolder]) or updates (PATCH,
/// media upload) the backup file.
async fn drive_upload(
    client: &reqwest::Client,
    token: &str,
    file_id: Option<&str>,
    data: &[u8],
) -> Result<serde_json::Value, String> {
    let resp = if let Some(id) = file_id {
        client
            .patch(format!(
                "https://www.googleapis.com/upload/drive/v3/files/{id}?uploadType=media"
            ))
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(data.to_vec())
            .send()
            .await
            .map_err(|e| e.to_string())?
    } else {
        let metadata = serde_json::json!({
            "name": BACKUP_FILENAME,
            "mimeType": "application/json",
            "parents": ["appDataFolder"]
        });
        let (ctype, body) = multipart_related(&metadata, data);
        client
            .post("https://www.googleapis.com/upload/drive/v3/files?uploadType=multipart")
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_TYPE, ctype)
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?
    };

    let status = resp.status();
    let v: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    if status.as_u16() == 401 {
        return Err("UNAUTHORIZED".into());
    }
    if status.as_u16() == 404 && file_id.is_some() {
        // stored file id went stale (file deleted/trashed in Drive) — caller
        // should clear it and recreate
        return Err("FILE_NOT_FOUND".into());
    }
    if !status.is_success() {
        return Err(format!("Drive API error {status}: {v}"));
    }
    Ok(v)
}

async fn drive_download(client: &reqwest::Client, token: &str, file_id: &str) -> Result<serde_json::Value, String> {
    let resp = client
        .get(format!(
            "https://www.googleapis.com/drive/v3/files/{file_id}?alt=media"
        ))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    if status.as_u16() == 401 {
        return Err("UNAUTHORIZED".into());
    }
    let v: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Drive API error {status}: {v}"));
    }
    Ok(v)
}

#[tauri::command]
pub async fn backup_push(app: AppHandle, db: State<'_, Db>) -> Result<serde_json::Value, String> {
    let mut token = keystore_get("google_access").ok_or("sign in with Google first")?;
    let data = build_backup_json(&db)?;
    let client = reqwest::Client::new();
    let mut file_id = db_get_setting(&db, "drive_file_id").filter(|s| !s.is_empty());

    if file_id.is_none() {
        file_id = match discover_backup_file(&client, &token).await {
            Ok(found) => found,
            Err(e) if e == "UNAUTHORIZED" => {
                token = refresh_access_token(&db).await?;
                discover_backup_file(&client, &token).await?
            }
            Err(e) => return Err(e),
        };
    }

    let mut result = drive_upload(&client, &token, file_id.as_deref(), &data).await;

    // 1. expired token — refresh and retry FIRST, so a simultaneously
    //    deleted Drive file is not mistaken for a permanent error (and so
    //    the stale-id recovery below runs with a valid token)
    if result.as_ref().err().map(String::as_str) == Some("UNAUTHORIZED") {
        token = refresh_access_token(&db).await?;
        if file_id.is_none() {
            file_id = discover_backup_file(&client, &token).await?;
        }
        result = drive_upload(&client, &token, file_id.as_deref(), &data).await;
    }

    // 2. stale stored id (file deleted in Drive): clear it and recreate once
    if result.as_ref().err().map(String::as_str) == Some("FILE_NOT_FOUND") {
        let _ = db_set_setting(&db, "drive_file_id", "");
        file_id = None;
        result = drive_upload(&client, &token, None, &data).await;
    }

    let v = result?;

    if let Some(id) = v["id"].as_str() {
        if file_id.as_deref() != Some(id) {
            db_set_setting(&db, "drive_file_id", id)?;
        }
    }

    let parsed = serde_json::from_slice::<serde_json::Value>(&data).ok();
    let nb = parsed
        .as_ref()
        .and_then(|p| p["bookmarks"].as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let nh = parsed
        .as_ref()
        .and_then(|p| p["history"].as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let _ = app.emit(
        "backup-done",
        serde_json::json!({ "bookmarks": nb, "history": nh }),
    );
    Ok(serde_json::json!({
        "ok": true,
        "file_id": v["id"].as_str().or(file_id.as_deref()),
        "bookmarks": nb,
        "history": nh
    }))
}

#[tauri::command]
pub async fn backup_pull(app: AppHandle, db: State<'_, Db>) -> Result<serde_json::Value, String> {
    let mut token = keystore_get("google_access").ok_or("sign in with Google first")?;
    let client = reqwest::Client::new();
    let mut file_id = db_get_setting(&db, "drive_file_id").filter(|s| !s.is_empty());

    if file_id.is_none() {
        file_id = match discover_backup_file(&client, &token).await {
            Ok(found) => found,
            Err(e) if e == "UNAUTHORIZED" => {
                token = refresh_access_token(&db).await?;
                discover_backup_file(&client, &token).await?
            }
            Err(e) => return Err(e),
        };
    }
    let file_id = file_id.ok_or("no backup found in Google Drive")?;

    // remember the discovered file id for the next push/pull
    if db_get_setting(&db, "drive_file_id").as_deref() != Some(file_id.as_str()) {
        db_set_setting(&db, "drive_file_id", &file_id)?;
    }

    let mut payload = drive_download(&client, &token, &file_id).await;
    if payload.as_ref().err().map(String::as_str) == Some("UNAUTHORIZED") {
        token = refresh_access_token(&db).await?;
        payload = drive_download(&client, &token, &file_id).await;
    }
    let payload = payload?;

    let mut added_bm = 0;
    let mut added_hist = 0;
    {
        let conn = lock_or_recover(&db.0);
        if let Some(bms) = payload["bookmarks"].as_array() {
            for bm in bms {
                let url = bm["url"].as_str().unwrap_or("");
                let title = bm["title"].as_str().unwrap_or("");
                if url.is_empty() {
                    continue;
                }
                let exists: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM bookmarks WHERE url = ?1",
                        rusqlite::params![url],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                if exists == 0 {
                    conn.execute(
                        "INSERT INTO bookmarks(url, title, added_at) VALUES (?1, ?2, ?3)",
                        rusqlite::params![url, title, now()],
                    )
                    .ok();
                    added_bm += 1;
                }
            }
        }
        if let Some(hists) = payload["history"].as_array() {
            for h in hists {
                let url = h["url"].as_str().unwrap_or("");
                let title = h["title"].as_str().unwrap_or("");
                let visited = h["visited_at"].as_i64().unwrap_or(0);
                if url.is_empty() || visited == 0 {
                    continue;
                }
                let exists: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM history WHERE url = ?1 AND visited_at = ?2",
                        rusqlite::params![url, visited],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                if exists == 0 {
                    conn.execute(
                        "INSERT INTO history(url, title, visited_at) VALUES (?1, ?2, ?3)",
                        rusqlite::params![url, title, visited],
                    )
                    .ok();
                    added_hist += 1;
                }
            }
        }
    }

    let counts = serde_json::json!({ "bookmarks": added_bm, "history": added_hist });
    let _ = app.emit("restore-done", &counts);
    Ok(counts)
}