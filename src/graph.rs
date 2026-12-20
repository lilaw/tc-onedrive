//! Microsoft Graph API v1.0 client for OneDrive browsing and item management.

use crate::{auth, config::{self, Settings}};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, StatusCode, blocking::{Client, Response}};
use serde::Deserialize;
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0/me/drive";
const CACHE_TTL: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, Default, Deserialize)]
pub struct DriveItem {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(rename = "lastModifiedDateTime", default)]
    pub last_modified: Option<String>,
    #[serde(rename = "eTag", default)]
    pub etag: Option<String>,
    #[serde(rename = "cTag", default)]
    pub ctag: Option<String>,
    #[serde(default)]
    pub folder: Option<serde_json::Value>,
    #[serde(rename = "@microsoft.graph.downloadUrl", default)]
    pub download_url: Option<String>,
}

impl DriveItem {
    pub fn is_dir(&self) -> bool {
        self.folder.is_some()
    }
}

#[derive(Deserialize)]
struct ListPage {
    value: Vec<DriveItem>,
    #[serde(rename = "@odata.nextLink", default)]
    next_link: Option<String>,
}

struct CachedDir {
    at: Instant,
    items: Vec<DriveItem>,
}

fn dir_cache() -> &'static Mutex<HashMap<(String, String), CachedDir>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), CachedDir>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn invalidate_cache(account: &str) {
    dir_cache()
        .lock()
        .unwrap()
        .retain(|(acc, _), _| acc != account);
}

fn normalize_rel(path: &str) -> String {
    path.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Encodes each path segment per RFC 3986 so Chinese names, spaces, `#`, `%`,
/// and brackets work safely in Microsoft Graph `root:/{path}:` URLs.
pub fn encode_onedrive_path(rel_path: &str) -> String {
    rel_path
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn percent_encode_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn item_url_for_path(rel_path: &str) -> String {
    let encoded = encode_onedrive_path(rel_path);
    if encoded.is_empty() {
        format!("{GRAPH_BASE}/root")
    } else {
        format!("{GRAPH_BASE}/root:/{encoded}")
    }
}

/// Collection URL for `POST` (e.g. `create_folder`) — MUST NOT contain `$top` query params.
pub fn children_collection_url(rel_path: &str) -> String {
    let encoded = encode_onedrive_path(rel_path);
    if encoded.is_empty() {
        format!("{GRAPH_BASE}/root/children")
    } else {
        format!("{GRAPH_BASE}/root:/{encoded}:/children")
    }
}

/// Paginated `GET` URL for `list_dir`.
pub fn children_list_url(rel_path: &str) -> String {
    format!("{}?$top=200", children_collection_url(rel_path))
}

pub fn content_url_for_path(rel_path: &str) -> String {
    let encoded = encode_onedrive_path(rel_path);
    format!("{GRAPH_BASE}/root:/{encoded}:/content")
}

pub fn upload_session_url_for_path(rel_path: &str) -> String {
    let encoded = encode_onedrive_path(rel_path);
    format!("{GRAPH_BASE}/root:/{encoded}:/createUploadSession")
}

/// Parses an ISO-8601 / RFC-3339 timestamp (`YYYY-MM-DDTHH:MM:SS...Z`) into
/// Windows `FILETIME` (100ns ticks since 1601-01-01 UTC).
pub fn rfc3339_to_filetime(ts: &str) -> u64 {
    let b = ts.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return 0;
    }
    let parse = |r: std::ops::Range<usize>| -> Option<i64> {
        std::str::from_utf8(b.get(r)?).ok()?.parse().ok()
    };
    let (Some(y), Some(m), Some(d), Some(hh), Some(mm), Some(ss)) = (
        parse(0..4),
        parse(5..7),
        parse(8..10),
        parse(11..13),
        parse(14..16),
        parse(17..19),
    ) else {
        return 0;
    };
    let unix_days = days_from_civil(y, m, d);
    let unix_secs = unix_days * 86_400 + hh * 3_600 + mm * 60 + ss;
    let ticks = (unix_secs + 11_644_473_600).saturating_mul(10_000_000);
    ticks.max(0) as u64
}

/// Converts Windows `FILETIME` ticks (100ns since 1601-01-01 UTC) into `SystemTime`.
pub fn filetime_to_system_time(ticks: u64) -> Option<std::time::SystemTime> {
    if ticks == 0 {
        return None;
    }
    let total_secs = ticks / 10_000_000;
    let unix_secs = total_secs.checked_sub(11_644_473_600)?;
    let sub_nanos = ((ticks % 10_000_000) * 100) as u32;
    std::time::UNIX_EPOCH.checked_add(Duration::new(unix_secs, sub_nanos))
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Sends an HTTP request with automatic `429` / `503` `Retry-After` backoff.
pub fn send_with_retry(mut make_req: impl FnMut() -> reqwest::blocking::RequestBuilder) -> Result<Response> {
    let mut attempt = 0u32;
    loop {
        let resp = make_req().send()?;
        let status = resp.status();
        if (status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE)
            && attempt < 4
        {
            attempt += 1;
            let wait_secs = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(1u64 << attempt)
                .clamp(1, 30);
            std::thread::sleep(Duration::from_secs(wait_secs));
            continue;
        }
        return Ok(resp);
    }
}

pub struct GraphClient {
    pub account: String,
    pub settings: Settings,
    /// Short-timeout client (30s) for metadata & session control JSON calls.
    pub http_meta: Client,
    /// Uncapped transfer client (TCP keepalive + connect timeout) for large binary chunks.
    pub http_transfer: Client,
}

impl GraphClient {
    pub fn new(account: String, settings: Settings) -> Result<Self> {
        let http_meta = config::build_http_client(&settings, Some(30))?;
        let http_transfer = config::build_http_client(&settings, None)?;
        Ok(Self {
            account,
            settings,
            http_meta,
            http_transfer,
        })
    }

    pub fn token(&self) -> Result<String> {
        auth::valid_access_token(&self.account, &self.settings)
    }

    pub fn force_refresh_token(&self) -> Result<String> {
        auth::force_refresh_access_token(&self.account, &self.settings)
    }

    pub fn request_json(
        &self,
        method: Method,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<Response> {
        let mut token = self.token()?;
        let mut resp = send_with_retry(|| {
            let mut req = self
                .http_meta
                .request(method.clone(), url)
                .bearer_auth(&token);
            if let Some(json) = body {
                req = req.json(json);
            }
            req
        })?;
        if resp.status() == StatusCode::UNAUTHORIZED
            && let Ok(fresh) = self.force_refresh_token()
        {
            token = fresh;
            resp = send_with_retry(|| {
                let mut req = self
                    .http_meta
                    .request(method.clone(), url)
                    .bearer_auth(&token);
                if let Some(json) = body {
                    req = req.json(json);
                }
                req
            })?;
        }
        Ok(resp)
    }

    /// Lists all children of `rel_path` (with automatic `@odata.nextLink` pagination).
    pub fn list_dir(&self, rel_path: &str, use_cache: bool) -> Result<Vec<DriveItem>> {
        let key = (self.account.clone(), normalize_rel(rel_path));
        if use_cache
            && let Some(hit) = dir_cache().lock().unwrap().get(&key)
            && hit.at.elapsed() < CACHE_TTL
        {
            return Ok(hit.items.clone());
        }

        let mut url = children_list_url(rel_path);
        let mut items = Vec::new();
        loop {
            let resp = self.request_json(Method::GET, &url, None)?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().unwrap_or_default();
                bail!("Graph list_dir failed ({status}): {text}");
            }
            let page: ListPage = resp.json().context("invalid Graph list JSON")?;
            items.extend(page.value);
            match page.next_link {
                Some(next) if !next.is_empty() => url = next,
                _ => break,
            }
        }
        items.sort_by(|a, b| {
            b.is_dir()
                .cmp(&a.is_dir())
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        dir_cache().lock().unwrap().insert(
            key,
            CachedDir {
                at: Instant::now(),
                items: items.clone(),
            },
        );
        Ok(items)
    }

    pub fn item_exists(&self, rel_path: &str) -> Result<bool> {
        let url = item_url_for_path(rel_path);
        let resp = self.request_json(Method::GET, &url, None)?;
        let status = resp.status();
        if status.is_success() {
            Ok(true)
        } else if status == StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            let text = resp.text().unwrap_or_default();
            bail!("Graph item_exists({rel_path}) failed ({status}): {text}");
        }
    }

    pub fn get_item_by_path(&self, rel_path: &str) -> Result<DriveItem> {
        let url = item_url_for_path(rel_path);
        let resp = self.request_json(Method::GET, &url, None)?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("Graph get_item({rel_path}) failed ({status}): {text}");
        }
        Ok(resp.json()?)
    }

    pub fn get_item_by_id(&self, item_id: &str) -> Result<DriveItem> {
        let url = format!("{GRAPH_BASE}/items/{item_id}");
        let resp = self.request_json(Method::GET, &url, None)?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("Graph get_item_by_id({item_id}) failed ({status}): {text}");
        }
        Ok(resp.json()?)
    }

    pub fn refresh_download_url(&self, item_id: &str) -> Result<String> {
        self.get_item_by_id(item_id)?
            .download_url
            .context("OneDrive item did not return a downloadUrl")
    }

    pub fn create_folder(&self, rel_path: &str) -> Result<DriveItem> {
        let norm = normalize_rel(rel_path);
        let (parent, name) = match norm.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", norm.as_str()),
        };
        ensure!(!name.is_empty(), "folder name cannot be empty");
        let url = children_collection_url(parent);
        let body = serde_json::json!({
            "name": name,
            "folder": {},
            "@microsoft.graph.conflictBehavior": "fail"
        });
        let resp = self.request_json(Method::POST, &url, Some(&body))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("Graph create_folder failed ({status}): {text}");
        }
        invalidate_cache(&self.account);
        Ok(resp.json()?)
    }

    pub fn delete_path(&self, rel_path: &str) -> Result<()> {
        let url = item_url_for_path(rel_path);
        let resp = self.request_json(Method::DELETE, &url, None)?;
        let status = resp.status();
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            let text = resp.text().unwrap_or_default();
            bail!("Graph delete failed ({status}): {text}");
        }
        invalidate_cache(&self.account);
        Ok(())
    }

    pub fn rename_or_move(&self, old_rel: &str, new_rel: &str, overwrite: bool) -> Result<DriveItem> {
        let item = self.get_item_by_path(old_rel)?;
        let new_norm = normalize_rel(new_rel);
        let (new_parent, new_name) = match new_norm.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", new_norm.as_str()),
        };
        let mut body = serde_json::json!({
            "name": new_name,
            "@microsoft.graph.conflictBehavior": if overwrite { "replace" } else { "fail" }
        });
        let old_norm = normalize_rel(old_rel);
        let old_parent = old_norm.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        if old_parent != new_parent {
            let parent_item = self.get_item_by_path(new_parent)?;
            body["parentReference"] = serde_json::json!({ "id": parent_item.id });
        }
        let url = format!("{GRAPH_BASE}/items/{}", item.id);
        let resp = self.request_json(Method::PATCH, &url, Some(&body))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("Graph rename_or_move failed ({status}): {text}");
        }
        invalidate_cache(&self.account);
        Ok(resp.json()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_chinese_spaces_and_special_chars() {
        assert_eq!(
            encode_onedrive_path(r"\视频\EP01 #1 [100%].mp4"),
            "%E8%A7%86%E9%A2%91/EP01%20%231%20%5B100%25%5D.mp4"
        );
        assert_eq!(
            children_collection_url(""),
            "https://graph.microsoft.com/v1.0/me/drive/root/children"
        );
        assert_eq!(
            children_list_url(""),
            "https://graph.microsoft.com/v1.0/me/drive/root/children?$top=200"
        );
        assert_eq!(
            item_url_for_path("docs/a b.txt"),
            "https://graph.microsoft.com/v1.0/me/drive/root:/docs/a%20b.txt"
        );
    }

    #[test]
    fn converts_iso_timestamp_to_filetime_and_system_time() {
        let ticks = rfc3339_to_filetime("1970-01-01T00:00:00Z");
        assert_eq!(ticks, 116_444_736_000_000_000);
        assert_eq!(filetime_to_system_time(ticks), Some(std::time::UNIX_EPOCH));
        assert_eq!(rfc3339_to_filetime("bad"), 0);
        assert_eq!(filetime_to_system_time(0), None);
    }
}
