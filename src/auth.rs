//! Microsoft OAuth2 PKCE browser login, DPAPI token protection, and multi-account refresh.

use crate::config::{self, Settings};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    net::TcpListener,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const AUTH_ENDPOINT: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/authorize";
const TOKEN_ENDPOINT: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
const SCOPES: &str = "Files.ReadWrite.All offline_access User.Read";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredAccount {
    email: String,
    #[serde(default)]
    client_id: String,
    /// DPAPI-encrypted (base64) refresh token on Windows.
    refresh_token_enc: String,
    #[serde(default)]
    access_token_enc: String,
    #[serde(default)]
    expires_at: u64,
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: u64,
}

fn auth_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn generate_pkce() -> Result<(String, String, String)> {
    let mut verifier_bytes = [0u8; 32];
    getrandom::fill(&mut verifier_bytes).map_err(|e| anyhow::anyhow!("random error: {e}"))?;
    let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

    let mut state_bytes = [0u8; 16];
    getrandom::fill(&mut state_bytes).map_err(|e| anyhow::anyhow!("random error: {e}"))?;
    let state = URL_SAFE_NO_PAD.encode(state_bytes);
    Ok((verifier, challenge, state))
}

fn sanitize_account_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() {
        "onedrive_account".into()
    } else {
        cleaned
    }
}

fn load_accounts_map() -> BTreeMap<String, StoredAccount> {
    fs::read_to_string(config::accounts_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_accounts_map(map: &BTreeMap<String, StoredAccount>) -> Result<()> {
    config::write_json_atomic(&config::accounts_path(), map)
}

pub fn list_accounts() -> Vec<String> {
    let _guard = auth_lock().lock().unwrap();
    load_accounts_map().into_keys().collect()
}

pub fn remove_account(account: &str) -> Result<bool> {
    let _guard = auth_lock().lock().unwrap();
    let mut map = load_accounts_map();
    let removed = map.remove(account).is_some();
    if removed {
        save_accounts_map(&map)?;
    }
    Ok(removed)
}

#[cfg(windows)]
fn protect_secret(plain: &str) -> Result<String> {
    use std::ptr;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptProtectData},
    };
    let bytes = plain.as_bytes();
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &input,
            ptr::null(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null(),
            0,
            &mut output,
        )
    };
    ensure!(ok != 0, "CryptProtectData failed");
    let slice = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let encoded = STANDARD.encode(slice);
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(encoded)
}

#[cfg(windows)]
fn unprotect_secret(encoded: &str) -> Result<String> {
    use std::ptr;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptUnprotectData},
    };
    let bytes = STANDARD.decode(encoded).context("invalid DPAPI base64")?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            ptr::null_mut(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null(),
            0,
            &mut output,
        )
    };
    ensure!(ok != 0, "CryptUnprotectData failed");
    let slice = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
    let text = String::from_utf8(slice.to_vec()).context("decrypted token is not UTF-8")?;
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(text)
}

#[cfg(not(windows))]
fn protect_secret(plain: &str) -> Result<String> {
    Ok(STANDARD.encode(plain.as_bytes()))
}

#[cfg(not(windows))]
fn unprotect_secret(encoded: &str) -> Result<String> {
    let bytes = STANDARD.decode(encoded)?;
    Ok(String::from_utf8(bytes)?)
}

#[cfg(windows)]
fn open_browser(url: &str) {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let op: Vec<u16> = std::ffi::OsStr::new("open")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let target: Vec<u16> = std::ffi::OsStr::new(url)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

#[cfg(not(windows))]
fn open_browser(_url: &str) {}

/// Extracts `(code, state)` or an error description from a raw HTTP request line.
fn parse_oauth_callback(request_line: &str) -> Result<(String, String)> {
    let path = request_line
        .split_whitespace()
        .nth(1)
        .context("malformed OAuth callback HTTP request")?;
    let parsed = url::Url::parse(&format!("http://localhost{path}"))
        .context("invalid OAuth callback URL")?;
    let mut code = None;
    let mut state = None;
    let mut err = None;
    let mut err_desc = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => err = Some(v.into_owned()),
            "error_description" => err_desc = Some(v.into_owned()),
            _ => {}
        }
    }
    if let Some(e) = err {
        bail!(
            "Microsoft login failed: {e} ({})",
            err_desc.unwrap_or_default()
        );
    }
    Ok((
        code.context("OAuth callback missing authorization code")?,
        state.unwrap_or_default(),
    ))
}

fn html_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn wait_for_oauth_code(listener: TcpListener, expected_state: &str) -> Result<String> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + LOGIN_TIMEOUT;
    loop {
        if Instant::now() > deadline {
            bail!("OAuth login timed out after {} seconds", LOGIN_TIMEOUT.as_secs());
        }
        let (mut stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(80));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            continue;
        }
        let req = String::from_utf8_lossy(&buf[..n]);
        let first_line = req.lines().next().unwrap_or_default();
        if first_line.contains("/favicon.ico") {
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
            continue;
        }
        let result = parse_oauth_callback(first_line).and_then(|(code, state)| {
            ensure!(
                state == expected_state,
                "OAuth state mismatch; please retry login"
            );
            Ok(code)
        });
        let (status, body): (&str, String) = match &result {
            Ok(_) => (
                "200 OK",
                "<!doctype html><html><head><meta charset='utf-8'><title>OneDrive Fast</title></head>\
                 <body style='font-family:Segoe UI,sans-serif;padding:40px;text-align:center'>\
                 <h2>OneDrive 登录成功</h2><p>请关闭此标签页并返回 Total Commander。</p></body></html>"
                    .to_owned(),
            ),
            Err(err) => {
                let safe_err = html_escape(&format!("{err:#}"));
                (
                    "400 Bad Request",
                    format!(
                        "<!doctype html><html><head><meta charset='utf-8'><title>OneDrive Fast</title></head>\
                         <body style='font-family:Segoe UI,sans-serif;padding:40px;text-align:center'>\
                         <h2>登录失败</h2><p>{safe_err}</p></body></html>"
                    ),
                )
            }
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
        return result;
    }
}

/// Runs interactive OAuth2 PKCE login in the system browser and saves the account.
pub fn browser_login(settings: &Settings) -> Result<String> {
    let client_id = settings.client_id.trim();
    ensure!(!client_id.is_empty(), "OAuth Client ID is empty");

    let (verifier, challenge, state) = generate_pkce()?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .context("failed to bind local OAuth callback port")?;
    let port = listener.local_addr()?.port();
    // MUST use `localhost` (not `127.0.0.1`) to match Azure Desktop App redirect URI.
    let redirect_uri = format!("http://localhost:{port}");

    let mut auth_url = url::Url::parse(AUTH_ENDPOINT)?;
    auth_url
        .query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("response_mode", "query")
        .append_pair("scope", SCOPES)
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("prompt", "select_account");

    open_browser(auth_url.as_str());
    let code = wait_for_oauth_code(listener, &state)?;

    let http = config::build_http_client(settings, Some(30))?;
    let resp = http
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("client_id", client_id),
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("code_verifier", verifier.as_str()),
            ("scope", SCOPES),
        ])
        .send()
        .context("failed to exchange OAuth code for token")?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().unwrap_or_default();
        bail!("token exchange failed ({status}): {text}");
    }
    let token: TokenReply = resp.json().context("invalid token JSON reply")?;
    let refresh = token
        .refresh_token
        .context("Microsoft did not return refresh_token; ensure offline_access scope is allowed")?;

    // Resolve the user's email / UPN as the folder name in Total Commander.
    let me_resp = http
        .get("https://graph.microsoft.com/v1.0/me?$select=mail,userPrincipalName,displayName")
        .bearer_auth(&token.access_token)
        .send()
        .context("failed to query /v1.0/me")?;
    let me_json: serde_json::Value = me_resp.json().unwrap_or_default();
    let raw_email = me_json["mail"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| me_json["userPrincipalName"].as_str().filter(|s| !s.is_empty()))
        .or_else(|| me_json["displayName"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("onedrive_account");
    let email = sanitize_account_name(raw_email);

    let stored = StoredAccount {
        email: email.clone(),
        client_id: client_id.to_owned(),
        refresh_token_enc: protect_secret(&refresh)?,
        access_token_enc: protect_secret(&token.access_token)?,
        expires_at: unix_now().saturating_add(token.expires_in),
    };
    let _guard = auth_lock().lock().unwrap();
    let mut map = load_accounts_map();
    map.insert(email.clone(), stored);
    save_accounts_map(&map)?;
    Ok(email)
}

/// Returns a valid bearer access token for `account`, refreshing silently if near expiry.
pub fn valid_access_token(account: &str, settings: &Settings) -> Result<String> {
    get_access_token_inner(account, settings, false)
}

/// Forces an immediate refresh of the bearer access token (used on `401 Unauthorized`).
pub fn force_refresh_access_token(account: &str, settings: &Settings) -> Result<String> {
    get_access_token_inner(account, settings, true)
}

fn get_access_token_inner(
    account: &str,
    settings: &Settings,
    force_refresh: bool,
) -> Result<String> {
    let _guard = auth_lock().lock().unwrap();
    let mut map = load_accounts_map();
    let stored = map
        .get_mut(account)
        .with_context(|| format!("account not found: {account}"))?;

    let now = unix_now();
    if !force_refresh
        && !stored.access_token_enc.is_empty()
        && stored.expires_at > now.saturating_add(120)
        && let Ok(token) = unprotect_secret(&stored.access_token_enc)
    {
        return Ok(token);
    }

    let refresh_token = unprotect_secret(&stored.refresh_token_enc)
        .context("failed to decrypt stored refresh_token")?;
    let client_id = if stored.client_id.trim().is_empty() {
        settings.client_id.trim()
    } else {
        stored.client_id.trim()
    };

    let http = config::build_http_client(settings, Some(30))?;
    let resp = http
        .post(TOKEN_ENDPOINT)
        .form(&[
            ("client_id", client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.as_str()),
            ("scope", SCOPES),
        ])
        .send()
        .context("failed to refresh Microsoft OAuth token")?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().unwrap_or_default();
        bail!("token refresh failed ({status}): {text}");
    }
    let reply: TokenReply = resp.json().context("invalid refresh token JSON reply")?;
    stored.access_token_enc = protect_secret(&reply.access_token)?;
    if let Some(new_refresh) = reply.refresh_token.filter(|s| !s.is_empty()) {
        stored.refresh_token_enc = protect_secret(&new_refresh)?;
    }
    stored.expires_at = now.saturating_add(reply.expires_in);
    let access = reply.access_token;
    save_accounts_map(&map)?;
    Ok(access)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_pkce_pair() {
        let (verifier, challenge, state) = generate_pkce().unwrap();
        assert!(verifier.len() >= 43);
        assert_eq!(
            challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
        );
        assert!(!state.is_empty());
    }

    #[test]
    fn parses_oauth_callback_query_and_errors() {
        let (code, state) =
            parse_oauth_callback("GET /?code=abc123&state=xyz HTTP/1.1").unwrap();
        assert_eq!(code, "abc123");
        assert_eq!(state, "xyz");

        let err = parse_oauth_callback(
            "GET /?error=access_denied&error_description=cancelled HTTP/1.1",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("access_denied"));
    }

    #[test]
    fn protects_and_unprotects_secret_round_trip() {
        let secret = "M.R3_BAY.sample-refresh-token-value";
        let enc = protect_secret(secret).unwrap();
        assert_ne!(enc, secret);
        let dec = unprotect_secret(&enc).unwrap();
        assert_eq!(dec, secret);
    }
}
