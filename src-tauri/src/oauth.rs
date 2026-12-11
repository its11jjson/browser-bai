//! Google sign-in (OAuth 2.0 + PKCE via the system browser) and the OS
//! keyring wrapper that keeps tokens off disk in plain text.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::{general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::RngCore;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter, State};

use crate::db::{db_get_setting, db_set_setting, lock_or_recover, Db};
use crate::tabs::urlencode;

const KEYRING_SERVICE: &str = "rustbrowser";
pub const REDIRECT_URI: &str = "http://localhost:8919/callback";
pub const LISTEN_ADDR: &str = "127.0.0.1:8919";
const OAUTH_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Default)]
pub struct OauthState(Arc<Mutex<Option<OauthSession>>>);

pub struct OauthSession {
    client_id: String,
    verifier: String,
    state: String,
}

/* ---------------- OS keystore (tokens never touch disk in plain text) ---------------- */

pub fn keystore_set(user: &str, value: &str) -> Result<(), String> {
    keyring::Entry::new(KEYRING_SERVICE, user)
        .map_err(|e| e.to_string())?
        .set_password(value)
        .map_err(|e| e.to_string())
}

pub fn keystore_get(user: &str) -> Option<String> {
    keyring::Entry::new(KEYRING_SERVICE, user)
        .ok()?
        .get_password()
        .ok()
}

pub fn keystore_delete(user: &str) {
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, user) {
        let _ = entry.delete_password();
    }
}

/* ---------------- OAuth flow ---------------- */

/// Extracts the query parameters from an HTTP request line
/// ("GET /callback?code=…&state=… HTTP/1.1"). The target path is the SECOND
/// whitespace-separated token; splitting the raw line on the first space and
/// then on '?' would corrupt the last parameter ("xyz HTTP/1.1").
pub fn parse_query_from_request_line(line: &str) -> Vec<(String, String)> {
    let path = line.split_whitespace().nth(1).unwrap_or("");
    match path.split_once('?') {
        Some((_, query)) => url::form_urlencoded::parse(query.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect(),
        None => Vec::new(),
    }
}

/// Optional client secret (some OAuth setups require it; desktop apps usually
/// don't). Stored in the OS keystore, sent with token requests when non-empty.
#[tauri::command]
pub fn oauth_set_client_secret(secret: String) -> Result<(), String> {
    let secret = secret.trim();
    if secret.is_empty() {
        keystore_delete("google_client_secret");
    } else {
        keystore_set("google_client_secret", secret)?;
    }
    Ok(())
}

#[tauri::command]
pub fn oauth_get_client_secret() -> Option<String> {
    keystore_get("google_client_secret").filter(|s| !s.is_empty())
}

pub fn exchange_token(
    client: &reqwest::blocking::Client,
    oauth: &OauthState,
    code: &str,
) -> Result<(String, String, String, String), String> {
    let (client_id, verifier) = {
        let s = lock_or_recover(&oauth.0);
        let s = s.as_ref().ok_or("OAuth session expired")?;
        (s.client_id.clone(), s.verifier.clone())
    };
    let secret = keystore_get("google_client_secret").unwrap_or_default();
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", client_id.as_str()),
        ("redirect_uri", REDIRECT_URI),
        ("code_verifier", verifier.as_str()),
    ];
    if !secret.is_empty() {
        form.push(("client_secret", secret.as_str()));
    }
    let resp = client
        .post("https://oauth2.googleapis.com/token")
        .form(&form)
        .send()
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = resp.json().map_err(|e| e.to_string())?;
    let access = v["access_token"]
        .as_str()
        .ok_or_else(|| format!("token error: {v}"))?
        .to_string();
    let refresh = v["refresh_token"].as_str().unwrap_or("").to_string();
    let userinfo: serde_json::Value = client
        .get("https://openidconnect.googleapis.com/v1/userinfo")
        .bearer_auth(&access)
        .send()
        .map_err(|e| e.to_string())?
        .json()
        .map_err(|e| e.to_string())?;
    Ok((
        access,
        refresh,
        userinfo["email"].as_str().unwrap_or("").to_string(),
        userinfo["name"].as_str().unwrap_or("").to_string(),
    ))
}

/// Signs in through the user's default browser: opens the Google consent page,
/// waits on a loopback TCP listener for the redirect, validates the random
/// state parameter, then exchanges the code (PKCE) and stores tokens in the
/// OS keystore.
#[tauri::command]
pub async fn oauth_start(
    app: AppHandle,
    db: State<'_, Db>,
    oauth: State<'_, OauthState>,
    client_id: String,
) -> Result<(), String> {
    let client_id = client_id.trim().to_string();
    if client_id.is_empty() {
        return Err("Google client ID is empty".into());
    }

    let mut state_buf = [0u8; 32];
    RngCore::fill_bytes(&mut rand::thread_rng(), &mut state_buf);
    let state = URL_SAFE_NO_PAD.encode(state_buf);

    let mut verifier_buf = [0u8; 48];
    RngCore::fill_bytes(&mut rand::thread_rng(), &mut verifier_buf);
    let verifier = URL_SAFE_NO_PAD.encode(verifier_buf);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

    let scope = urlencode("openid email profile https://www.googleapis.com/auth/drive.appdata");
    let auth_url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&response_type=code&redirect_uri={}&scope={}&access_type=offline&prompt=consent&code_challenge={}&code_challenge_method=S256&state={}",
        urlencode(&client_id),
        urlencode(REDIRECT_URI),
        scope,
        challenge,
        urlencode(&state)
    );

    *lock_or_recover(&oauth.0) = Some(OauthSession {
        client_id: client_id.clone(),
        verifier,
        state,
    });

    // Bind the loopback listener BEFORE opening the browser so the redirect
    // can never arrive before we are listening.
    let listener = std::net::TcpListener::bind(LISTEN_ADDR).map_err(|e| {
        let msg = format!("cannot listen on {LISTEN_ADDR}: {e}");
        *lock_or_recover(&oauth.0) = None;
        let _ = app.emit("google-error", msg.clone());
        msg
    })?;

    // open the system's default browser
    if let Err(e) = tauri_plugin_opener::open_url(&auth_url, None::<&str>) {
        *lock_or_recover(&oauth.0) = None;
        return Err(e.to_string());
    }

    // background thread: wait for the loopback redirect, then complete the flow
    let app2 = app.clone();
    let db_c: Db = db.inner().clone();
    let oauth_c: OauthState = oauth.inner().clone();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let _ = listener.set_nonblocking(true);
        let deadline = Instant::now() + OAUTH_TIMEOUT;
        let html_ok = "<!doctype html><meta charset=utf8><title>Signed in</title>\
<body style='font-family:sans-serif;padding:48px;text-align:center'>\
<h2>Sign-in complete</h2><p>You can close this window and return to Browser BAI.</p></body>";
        let html_err = "<!doctype html><meta charset=utf8><title>Sign-in failed</title>\
<body style='font-family:sans-serif;padding:48px;text-align:center'>\
<h2>Sign-in failed</h2><p>You can close this window and try again from Browser BAI.</p></body>";
        // Wait for the FIRST redirect carrying this launch's state. Any process
        // on the machine (or any website the user visits - the loopback is
        // reachable cross-origin) can send a /callback request, so a
        // forged/stray one is answered with the error page and the wait
        // continues: it can never consume the real Google redirect.
        let (mut stream, code, oauth_err): (
            std::net::TcpStream,
            Option<String>,
            Option<String>,
        ) = loop {
            let accepted = match listener.accept() {
                Ok(pair) => Some(pair),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() > deadline {
                        let _ = app2.emit("google-cancelled", ());
                        *lock_or_recover(&oauth_c.0) = None;
                        return;
                    }
                    None
                }
                Err(_) => {
                    let _ = app2.emit("google-cancelled", ());
                    *lock_or_recover(&oauth_c.0) = None;
                    return;
                }
            };
            let Some((mut conn, _addr)) = accepted else {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            };
            let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = [0u8; 8192];
            let n = conn.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let line = req.lines().next().unwrap_or("").to_string();
            let path = line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .to_string();
            if !path.starts_with("/callback") {
                // stray browser requests (e.g. /favicon.ico) - answer and keep waiting
                let _ = conn.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                continue;
            }

            let mut code: Option<String> = None;
            let mut returned_state: Option<String> = None;
            let mut oauth_err: Option<String> = None;
            for (k, v) in parse_query_from_request_line(&line) {
                match k.as_str() {
                    "code" => code = Some(v),
                    "state" => returned_state = Some(v),
                    "error" => oauth_err = Some(v),
                    _ => {}
                }
            }

            let session_state = lock_or_recover(&oauth_c.0)
                .as_ref()
                .map(|s| s.state.clone());
            let state_ok = match (&session_state, &returned_state) {
                (Some(expected), Some(got)) => expected == got,
                _ => false,
            };
            if !state_ok || code.is_none() {
                // forged state or a callback without a code: answer with the
                // error page and keep waiting for the real redirect
                let _ = conn.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        html_err.len(),
                        html_err
                    )
                    .as_bytes(),
                );
                continue;
            }
            break (conn, code, oauth_err);
        };

        let result: Result<(), String> = match code {
            Some(code) => {
                // state was already verified in the accept loop
                let client = reqwest::blocking::Client::new();
                match exchange_token(&client, &oauth_c, &code) {
                    Ok((access, refresh, email, name)) => {
                        // tokens live in the OS keystore, never in plain-text storage
                        let _ = keystore_set("google_access", &access);
                        if !refresh.is_empty() {
                            let _ = keystore_set("google_refresh", &refresh);
                        }
                        let _ = db_set_setting(&db_c, "google_email", &email);
                        let _ = db_set_setting(&db_c, "google_name", &name);
                        let _ = app2.emit(
                            "google-signed-in",
                            serde_json::json!({ "email": email, "name": name }),
                        );
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            None => match oauth_err {
                Some(e) => Err(format!("Google returned an error: {e}")),
                None => Err("no authorization code received".into()),
            },
        };

        let body = if result.is_ok() { html_ok } else { html_err };
        let _ = stream.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .as_bytes(),
        );
        if let Err(e) = result {
            let _ = app2.emit("google-error", e);
        }
        *lock_or_recover(&oauth_c.0) = None;
    });

    Ok(())
}

#[tauri::command]
pub fn oauth_status(db: State<'_, Db>) -> Option<serde_json::Value> {
    let email = db_get_setting(&db, "google_email")?;
    let name = db_get_setting(&db, "google_name").unwrap_or_default();
    Some(serde_json::json!({ "email": email, "name": name }))
}

#[tauri::command]
pub fn oauth_signout(db: State<'_, Db>) -> Result<(), String> {
    keystore_delete("google_access");
    keystore_delete("google_refresh");
    let conn = lock_or_recover(&db.0);
    for key in ["google_email", "google_name", "drive_file_id"] {
        conn.execute("DELETE FROM settings WHERE key = ?1", rusqlite::params![key])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub async fn refresh_access_token(db: &Db) -> Result<String, String> {
    let client_id = db_get_setting(db, "google_client_id").ok_or("no client ID")?;
    let refresh = keystore_get("google_refresh").ok_or("no refresh token; sign in again")?;
    let secret = keystore_get("google_client_secret").unwrap_or_default();
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.as_str()),
        ("client_id", client_id.as_str()),
    ];
    if !secret.is_empty() {
        form.push(("client_secret", secret.as_str()));
    }
    let client = reqwest::Client::new();
    let resp = client
        .post("https://oauth2.googleapis.com/token")
        .form(&form)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    let access = v["access_token"]
        .as_str()
        .ok_or_else(|| format!("refresh failed: {v}"))?
        .to_string();
    keystore_set("google_access", &access)?;
    Ok(access)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_line_query_keeps_last_param_intact() {
        // "state" is the last param before " HTTP/1.1" — the old naive
        // split-on-first-space parsing corrupted it into "xyz123 HTTP/1.1"
        let params: std::collections::HashMap<_, _> =
            parse_query_from_request_line("GET /callback?code=abc&state=xyz123 HTTP/1.1")
                .into_iter()
                .collect();
        assert_eq!(params.get("code").map(String::as_str), Some("abc"));
        assert_eq!(params.get("state").map(String::as_str), Some("xyz123"));

        let params: std::collections::HashMap<_, _> =
            parse_query_from_request_line("GET /callback?state=only&code=last HTTP/1.1")
                .into_iter()
                .collect();
        assert_eq!(params.get("code").map(String::as_str), Some("last"));

        assert!(parse_query_from_request_line("GET /callback HTTP/1.1").is_empty());
        assert_eq!(
            parse_query_from_request_line("GET /?a=1 HTTP/1.0"),
            vec![("a".to_string(), "1".to_string())]
        );
        assert!(parse_query_from_request_line("").is_empty());
        assert!(parse_query_from_request_line("garbage").is_empty());
    }
}