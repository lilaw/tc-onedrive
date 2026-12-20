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

const GRAPH_V1: &str = "https://graph.microsoft.com/v1.0";
const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0/me/drive";
const CACHE_TTL: Duration = Duration::from_secs(20);

/// Virtual folder displayed at the top of each OneDrive account root, mirroring
/// Ghisler's official Cloud Plugin (`Shared with me`).
pub const VIRTUAL_SHARED_WITH_ME: &str = "[Shared with me]";

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ItemParentReference {
    #[serde(rename = "driveId", default)]
    pub drive_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RemoteItem {
    pub id: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(rename = "lastModifiedDateTime", default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub folder: Option<serde_json::Value>,
    #[serde(rename = "parentReference", default)]
    pub parent_reference: Option<ItemParentReference>,
}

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
    #[serde(rename = "parentReference", default)]
    pub parent_reference: Option<ItemParentReference>,
    #[serde(rename = "remoteItem", default)]
    pub remote_item: Option<RemoteItem>,
    #[serde(rename = "@microsoft.graph.downloadUrl", default)]
    pub download_url: Option<String>,
}

impl DriveItem {
    pub fn is_dir(&self) -> bool {
        self.folder.is_some()
            || self
                .remote_item
                .as_ref()
                .is_some_and(|r| r.folder.is_some())
    }

    pub fn effective_size(&self) -> u64 {
        if self.size > 0 {
            self.size
        } else {
            self.remote_item
                .as_ref()
                .and_then(|r| r.size)
                .unwrap_or(0)
        }
    }

    pub fn effective_last_modified(&self) -> Option<&str> {
        self.last_modified.as_deref().or_else(|| {
            self.remote_item
                .as_ref()
                .and_then(|r| r.last_modified.as_deref())
        })
    }

    pub fn drive_id(&self) -> Option<&str> {
        self.parent_reference
            .as_ref()
            .and_then(|p| p.drive_id.as_deref())
            .filter(|s| !s.is_empty())
    }

    /// Returns `(remote_drive_id, remote_item_id)` if this item is a OneDrive
    /// shortcut or a `sharedWithMe` remote reference.
    pub fn remote_target(&self) -> Option<(&str, &str)> {
        let remote = self.remote_item.as_ref()?;
        let drive_id = remote
            .parent_reference
            .as_ref()?
            .drive_id
            .as_deref()
            .filter(|s| !s.is_empty())?;
        (!remote.id.is_empty()).then_some((drive_id, remote.id.as_str()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteMount {
    drive_id: String,
    item_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedTarget {
    SharedWithMeRoot,
    MyDrive {
        rel: String,
    },
    RemoteDrive {
        drive_id: String,
        base_item_id: String,
        subpath: String,
    },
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

fn remote_mounts() -> &'static Mutex<HashMap<(String, String), RemoteMount>> {
    static MOUNTS: OnceLock<Mutex<HashMap<(String, String), RemoteMount>>> = OnceLock::new();
    MOUNTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn invalidate_cache(account: &str) {
    dir_cache()
        .lock()
        .unwrap()
        .retain(|(acc, _), _| acc != account);
}

pub fn clear_account_mounts(account: &str) {
    remote_mounts()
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

impl ResolvedTarget {
    pub fn item_url(&self) -> Result<String> {
        match self {
            Self::SharedWithMeRoot => bail!("cannot fetch item metadata for virtual [Shared with me] root"),
            Self::MyDrive { rel } => Ok(item_url_for_path(rel)),
            Self::RemoteDrive {
                drive_id,
                base_item_id,
                subpath,
            } => {
                let encoded = encode_onedrive_path(subpath);
                if encoded.is_empty() {
                    Ok(format!("{GRAPH_V1}/drives/{drive_id}/items/{base_item_id}"))
                } else {
                    Ok(format!(
                        "{GRAPH_V1}/drives/{drive_id}/items/{base_item_id}:/{encoded}"
                    ))
                }
            }
        }
    }

    pub fn children_collection_url(&self) -> Result<String> {
        match self {
            Self::SharedWithMeRoot => bail!("cannot create folder directly in virtual [Shared with me] root"),
            Self::MyDrive { rel } => Ok(children_collection_url(rel)),
            Self::RemoteDrive {
                drive_id,
                base_item_id,
                subpath,
            } => {
                let encoded = encode_onedrive_path(subpath);
                if encoded.is_empty() {
                    Ok(format!(
                        "{GRAPH_V1}/drives/{drive_id}/items/{base_item_id}/children"
                    ))
                } else {
                    Ok(format!(
                        "{GRAPH_V1}/drives/{drive_id}/items/{base_item_id}:/{encoded}:/children"
                    ))
                }
            }
        }
    }

    pub fn children_list_url(&self) -> String {
        match self {
            Self::SharedWithMeRoot => format!("{GRAPH_BASE}/sharedWithMe?allowexternal=true"),
            Self::MyDrive { rel } => children_list_url(rel),
            Self::RemoteDrive { .. } => {
                format!("{}?$top=200", self.children_collection_url().unwrap())
            }
        }
    }

    pub fn content_url(&self) -> Result<String> {
        match self {
            Self::SharedWithMeRoot => bail!("cannot upload directly to virtual [Shared with me] root"),
            Self::MyDrive { rel } => Ok(content_url_for_path(rel)),
            Self::RemoteDrive {
                drive_id,
                base_item_id,
                subpath,
            } => {
                let encoded = encode_onedrive_path(subpath);
                if encoded.is_empty() {
                    Ok(format!(
                        "{GRAPH_V1}/drives/{drive_id}/items/{base_item_id}/content"
                    ))
                } else {
                    Ok(format!(
                        "{GRAPH_V1}/drives/{drive_id}/items/{base_item_id}:/{encoded}:/content"
                    ))
                }
            }
        }
    }

    pub fn upload_session_url(&self) -> Result<String> {
        match self {
            Self::SharedWithMeRoot => bail!("cannot upload directly to virtual [Shared with me] root"),
            Self::MyDrive { rel } => Ok(upload_session_url_for_path(rel)),
            Self::RemoteDrive {
                drive_id,
                base_item_id,
                subpath,
            } => {
                let encoded = encode_onedrive_path(subpath);
                if encoded.is_empty() {
                    Ok(format!(
                        "{GRAPH_V1}/drives/{drive_id}/items/{base_item_id}/createUploadSession"
                    ))
                } else {
                    Ok(format!(
                        "{GRAPH_V1}/drives/{drive_id}/items/{base_item_id}:/{encoded}:/createUploadSession"
                    ))
                }
            }
        }
    }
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

    fn register_remote_mounts(&self, parent_norm: &str, items: &[DriveItem]) {
        let mut mounts = remote_mounts().lock().unwrap();
        for item in items {
            if let Some((drive_id, item_id)) = item.remote_target() {
                let full_key = if parent_norm.is_empty() {
                    item.name.clone()
                } else {
                    format!("{parent_norm}/{}", item.name)
                };
                mounts.insert(
                    (self.account.clone(), full_key),
                    RemoteMount {
                        drive_id: drive_id.to_owned(),
                        item_id: item_id.to_owned(),
                    },
                );
            }
        }
    }

    fn lookup_remote_mount(&self, norm: &str) -> Option<ResolvedTarget> {
        let mounts = remote_mounts().lock().unwrap();
        if let Some(m) = mounts.get(&(self.account.clone(), norm.to_owned())) {
            return Some(ResolvedTarget::RemoteDrive {
                drive_id: m.drive_id.clone(),
                base_item_id: m.item_id.clone(),
                subpath: String::new(),
            });
        }
        // Check longest prefix match (e.g. `SharedFolder/Sub/file.mp4` -> mount at `SharedFolder`).
        let mut split_at = norm.len();
        while let Some(pos) = norm[..split_at].rfind('/') {
            let prefix = &norm[..pos];
            if let Some(m) = mounts.get(&(self.account.clone(), prefix.to_owned())) {
                return Some(ResolvedTarget::RemoteDrive {
                    drive_id: m.drive_id.clone(),
                    base_item_id: m.item_id.clone(),
                    subpath: norm[pos + 1..].to_owned(),
                });
            }
            split_at = pos;
        }
        None
    }

    /// Resolves a virtual relative path into either the user's own drive, the
    /// virtual `[Shared with me]` root, or a remote drive (`remoteItem` shortcut / shared item).
    pub fn resolve_target(&self, rel_path: &str) -> Result<ResolvedTarget> {
        let norm = normalize_rel(rel_path);
        if norm == VIRTUAL_SHARED_WITH_ME {
            return Ok(ResolvedTarget::SharedWithMeRoot);
        }
        if let Some(hit) = self.lookup_remote_mount(&norm) {
            return Ok(hit);
        }
        if norm.starts_with(&format!("{VIRTUAL_SHARED_WITH_ME}/")) {
            // Populate sharedWithMe mounts on cold cache and re-check.
            let _ = self.list_dir(VIRTUAL_SHARED_WITH_ME, true)?;
            if let Some(hit) = self.lookup_remote_mount(&norm) {
                return Ok(hit);
            }
            bail!("shared item not found: {norm}");
        }
        Ok(ResolvedTarget::MyDrive { rel: norm })
    }

    /// Walks ancestors of `norm` on `/me/drive` to discover any `remoteItem` shortcut
    /// that wasn't yet cached in `remote_mounts()`.
    fn discover_shortcut_ancestor(&self, norm: &str) -> Option<ResolvedTarget> {
        let segments: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
        let mut prefix = String::new();
        for (idx, seg) in segments.iter().enumerate() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            let url = item_url_for_path(&prefix);
            if let Ok(resp) = self.request_json(Method::GET, &url, None)
                && resp.status().is_success()
                && let Ok(item) = resp.json::<DriveItem>()
                && let Some((did, rid)) = item.remote_target()
            {
                remote_mounts().lock().unwrap().insert(
                    (self.account.clone(), prefix.clone()),
                    RemoteMount {
                        drive_id: did.to_owned(),
                        item_id: rid.to_owned(),
                    },
                );
                let subpath = segments[idx + 1..].join("/");
                return Some(ResolvedTarget::RemoteDrive {
                    drive_id: did.to_owned(),
                    base_item_id: rid.to_owned(),
                    subpath,
                });
            }
        }
        None
    }

    pub fn content_url(&self, rel_path: &str) -> Result<String> {
        self.resolve_target(rel_path)?.content_url()
    }

    pub fn upload_session_url(&self, rel_path: &str) -> Result<String> {
        self.resolve_target(rel_path)?.upload_session_url()
    }

    /// Lists all children of `rel_path` (with automatic `@odata.nextLink` pagination,
    /// `[Shared with me]` support, and OneDrive `remoteItem` shortcut traversal).
    pub fn list_dir(&self, rel_path: &str, use_cache: bool) -> Result<Vec<DriveItem>> {
        let norm = normalize_rel(rel_path);
        let key = (self.account.clone(), norm.clone());
        if use_cache
            && let Some(hit) = dir_cache().lock().unwrap().get(&key)
            && hit.at.elapsed() < CACHE_TTL
        {
            return Ok(hit.items.clone());
        }

        let mut target = self.resolve_target(&norm)?;
        let mut url = target.children_list_url();
        let mut items = Vec::new();
        let mut retried_shortcut = false;
        loop {
            let resp = self.request_json(Method::GET, &url, None)?;
            let status = resp.status();
            if !status.is_success() {
                if !retried_shortcut
                    && matches!(target, ResolvedTarget::MyDrive { .. })
                    && !norm.is_empty()
                    && let Some(remote_target) = self.discover_shortcut_ancestor(&norm)
                {
                    retried_shortcut = true;
                    target = remote_target;
                    url = target.children_list_url();
                    items.clear();
                    continue;
                }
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
        self.register_remote_mounts(&norm, &items);
        items.sort_by(|a, b| {
            b.is_dir()
                .cmp(&a.is_dir())
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        if norm.is_empty() {
            // Prepend virtual `[Shared with me]` folder at the top of the account root.
            items.insert(
                0,
                DriveItem {
                    id: "__shared_with_me__".into(),
                    name: VIRTUAL_SHARED_WITH_ME.into(),
                    folder: Some(serde_json::json!({})),
                    ..DriveItem::default()
                },
            );
        }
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
        let target = self.resolve_target(rel_path)?;
        if matches!(target, ResolvedTarget::SharedWithMeRoot) {
            return Ok(true);
        }
        let url = target.item_url()?;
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
        let norm = normalize_rel(rel_path);
        let mut target = self.resolve_target(&norm)?;
        let mut url = target.item_url()?;
        let mut resp = self.request_json(Method::GET, &url, None)?;
        if !resp.status().is_success()
            && matches!(target, ResolvedTarget::MyDrive { .. })
            && !norm.is_empty()
            && let Some(remote_target) = self.discover_shortcut_ancestor(&norm)
        {
            target = remote_target;
            url = target.item_url()?;
            resp = self.request_json(Method::GET, &url, None)?;
        }
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("Graph get_item({rel_path}) failed ({status}): {text}");
        }
        let item: DriveItem = resp.json()?;
        // If this item is itself a shortcut / remoteItem (e.g. a shared file shortcut),
        // follow it to its real target drive to obtain `@microsoft.graph.downloadUrl`, size, and cTag.
        if let Some((remote_drive_id, remote_item_id)) = item.remote_target() {
            return self.get_item_by_id(Some(remote_drive_id), remote_item_id);
        }
        Ok(item)
    }

    pub fn get_item_by_id(&self, drive_id: Option<&str>, item_id: &str) -> Result<DriveItem> {
        let url = match drive_id.filter(|s| !s.is_empty()) {
            Some(did) => format!("{GRAPH_V1}/drives/{did}/items/{item_id}"),
            None => format!("{GRAPH_BASE}/items/{item_id}"),
        };
        let resp = self.request_json(Method::GET, &url, None)?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("Graph get_item_by_id({item_id}) failed ({status}): {text}");
        }
        Ok(resp.json()?)
    }

    pub fn refresh_download_url(&self, drive_id: Option<&str>, item_id: &str) -> Result<String> {
        self.get_item_by_id(drive_id, item_id)?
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
        let url = self.resolve_target(parent)?.children_collection_url()?;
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
        let url = self.resolve_target(rel_path)?.item_url()?;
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
        let url = match item.drive_id() {
            Some(did) => format!("{GRAPH_V1}/drives/{did}/items/{}", item.id),
            None => format!("{GRAPH_BASE}/items/{}", item.id),
        };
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
    fn resolves_remote_drive_and_shared_urls() {
        let remote_root = ResolvedTarget::RemoteDrive {
            drive_id: "b!drive123".into(),
            base_item_id: "ITEM999".into(),
            subpath: String::new(),
        };
        assert_eq!(
            remote_root.children_list_url(),
            "https://graph.microsoft.com/v1.0/drives/b!drive123/items/ITEM999/children?$top=200"
        );
        let remote_sub = ResolvedTarget::RemoteDrive {
            drive_id: "b!drive123".into(),
            base_item_id: "ITEM999".into(),
            subpath: "视频/EP 01.mp4".into(),
        };
        assert_eq!(
            remote_sub.item_url().unwrap(),
            "https://graph.microsoft.com/v1.0/drives/b!drive123/items/ITEM999:/%E8%A7%86%E9%A2%91/EP%2001.mp4"
        );
        assert_eq!(
            ResolvedTarget::SharedWithMeRoot.children_list_url(),
            "https://graph.microsoft.com/v1.0/me/drive/sharedWithMe?allowexternal=true"
        );
    }

    #[test]
    fn recognizes_remote_item_folder_shortcuts() {
        let json = r#"{
            "id": "local_shortcut_id",
            "name": "SharedMovies",
            "remoteItem": {
                "id": "REMOTE_ID",
                "size": 1024,
                "folder": { "childCount": 5 },
                "parentReference": { "driveId": "REMOTE_DRIVE" }
            }
        }"#;
        let item: DriveItem = serde_json::from_str(json).unwrap();
        assert!(item.is_dir());
        assert_eq!(item.effective_size(), 1024);
        assert_eq!(item.remote_target(), Some(("REMOTE_DRIVE", "REMOTE_ID")));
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
