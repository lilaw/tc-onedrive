//! Plugin configuration persisted alongside Total Commander's INI directory.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{OnceLock, RwLock},
    time::Duration,
};

/// Pre-configured public desktop OAuth2 Client ID (registered on Azure with
/// `http://localhost` redirect URI, public client flows enabled, and
/// Microsoft Graph `Files.ReadWrite.All`, `offline_access`, `User.Read`).
pub const DEFAULT_CLIENT_ID: &str = "d1d26940-31e2-405a-8435-b5c72e8d85c1";

/// OneDrive Graph upload sessions require each non-final fragment size to be
/// an exact multiple of 320 KiB (327,680 bytes).
pub const UPLOAD_ALIGN_BYTES: u64 = 320 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Enables resumable downloads (`.odpart` + bitmap) and resumable uploads (`uploadSession`).
    pub resume_enabled: bool,
    /// Concurrent Range worker threads per downloaded file (`1..=16`).
    pub download_threads: u8,
    /// Download Range chunk size in MiB (`1..=32`).
    pub download_chunk_mb: u8,
    /// Upload session fragment size in MiB (`4..=60`), automatically rounded to a 320 KiB multiple.
    pub upload_chunk_mb: u8,
    /// Optional HTTP/HTTPS proxy URL (e.g. `http://127.0.0.1:10808`). Empty uses system default.
    pub proxy_url: String,
    /// Microsoft OAuth2 public client application ID.
    pub client_id: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            resume_enabled: true,
            download_threads: 6,
            download_chunk_mb: 4,
            upload_chunk_mb: 10,
            proxy_url: String::new(),
            client_id: DEFAULT_CLIENT_ID.to_owned(),
        }
    }
}

impl Settings {
    pub fn normalized(mut self) -> Self {
        self.download_threads = self.download_threads.clamp(1, 16);
        self.download_chunk_mb = self.download_chunk_mb.clamp(1, 32);
        self.upload_chunk_mb = self.upload_chunk_mb.clamp(4, 60);
        self.proxy_url = self.proxy_url.trim().to_owned();
        let cid = self.client_id.trim();
        self.client_id = if cid.is_empty() {
            DEFAULT_CLIENT_ID.to_owned()
        } else {
            cid.to_owned()
        };
        self
    }

    pub fn download_chunk_bytes(&self) -> u64 {
        u64::from(self.download_chunk_mb.clamp(1, 32)) * 1024 * 1024
    }

    /// Returns the upload fragment size aligned down to an exact multiple of 320 KiB.
    pub fn upload_chunk_bytes(&self) -> u64 {
        let raw = u64::from(self.upload_chunk_mb.clamp(4, 60)) * 1024 * 1024;
        (raw / UPLOAD_ALIGN_BYTES).max(1) * UPLOAD_ALIGN_BYTES
    }

    pub fn load_from(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
            .map(Settings::normalized)
            .unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let normalized = self.clone().normalized();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(&normalized)?;
        fs::write(&tmp, data).with_context(|| format!("failed to write {}", tmp.display()))?;
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        fs::rename(&tmp, path)
            .with_context(|| format!("failed to move {} to {}", tmp.display(), path.display()))?;
        Ok(())
    }
}

fn data_dir_store() -> &'static RwLock<PathBuf> {
    static DIR: OnceLock<RwLock<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let fallback = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("tc_onedrive");
        RwLock::new(fallback)
    })
}

/// Sets the plugin data directory (derived from Total Commander's `DefaultIniName`).
pub fn set_data_dir(dir: PathBuf) {
    let _ = fs::create_dir_all(&dir);
    *data_dir_store().write().unwrap() = dir;
}

pub fn data_dir() -> PathBuf {
    data_dir_store().read().unwrap().clone()
}

pub fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

pub fn accounts_path() -> PathBuf {
    data_dir().join("accounts.json")
}

pub fn upload_sessions_path() -> PathBuf {
    data_dir().join("upload_sessions.json")
}

pub fn load_settings() -> Settings {
    Settings::load_from(&settings_path())
}

pub fn save_settings(settings: &Settings) -> Result<()> {
    settings.save_to(&settings_path())
}

/// Builds a blocking HTTP client honoring the plugin's optional proxy setting.
///
/// Pass `Some(secs)` for short metadata/OAuth JSON requests, or `None` for
/// large binary chunk downloads and upload fragments so multi-megabyte chunks
/// are never killed by a fixed wall-clock timeout on slower links.
pub fn build_http_client(
    settings: &Settings,
    timeout_secs: Option<u64>,
) -> Result<reqwest::blocking::Client> {
    let mut builder = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .tcp_keepalive(Duration::from_secs(30));
    if let Some(secs) = timeout_secs {
        builder = builder.timeout(Duration::from_secs(secs));
    }
    let proxy = settings.proxy_url.trim();
    if !proxy.is_empty() {
        builder = builder.proxy(
            reqwest::Proxy::all(proxy).with_context(|| format!("invalid proxy URL: {proxy}"))?,
        );
    }
    Ok(builder.build()?)
}

/// Atomic JSON file write helper shared by auth and upload session stores.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(value)?;
    fs::write(&tmp, data)?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_bounds_and_default_client_id() {
        let s = Settings {
            resume_enabled: false,
            download_threads: 99,
            download_chunk_mb: 0,
            upload_chunk_mb: 100,
            proxy_url: "  http://127.0.0.1:10808  ".into(),
            client_id: "   ".into(),
        }
        .normalized();
        assert!(!s.resume_enabled);
        assert_eq!(s.download_threads, 16);
        assert_eq!(s.download_chunk_mb, 1);
        assert_eq!(s.upload_chunk_mb, 60);
        assert_eq!(s.proxy_url, "http://127.0.0.1:10808");
        assert_eq!(s.client_id, DEFAULT_CLIENT_ID);
    }

    #[test]
    fn aligns_upload_chunks_to_320_kib() {
        for mb in 4..=60 {
            let s = Settings {
                upload_chunk_mb: mb,
                ..Settings::default()
            };
            let bytes = s.upload_chunk_bytes();
            assert!(bytes >= UPLOAD_ALIGN_BYTES);
            assert_eq!(bytes % UPLOAD_ALIGN_BYTES, 0, "mb={mb} bytes={bytes}");
        }
        let s10 = Settings::default();
        assert_eq!(s10.upload_chunk_bytes(), 10 * 1024 * 1024);
    }

    #[test]
    fn round_trips_settings_json() {
        let path = std::env::temp_dir().join(format!(
            "tc-onedrive-settings-test-{}.json",
            std::process::id()
        ));
        let original = Settings {
            resume_enabled: false,
            download_threads: 8,
            download_chunk_mb: 8,
            upload_chunk_mb: 20,
            proxy_url: "http://127.0.0.1:10808".into(),
            client_id: "11111111-2222-3333-4444-555555555555".into(),
        };
        original.save_to(&path).unwrap();
        let loaded = Settings::load_from(&path);
        let _ = fs::remove_file(&path);
        assert_eq!(loaded, original);
    }
}
