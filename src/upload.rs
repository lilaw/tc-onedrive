//! OneDrive upload engine: simple PUT (<= 4 MiB) and resumable uploadSession (> 4 MiB).

use crate::{
    config::{self, Settings},
    download::TransferOutcome,
    graph::{self, GraphClient},
};
use anyhow::{Context, Result, bail};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::UNIX_EPOCH,
};

const SIMPLE_UPLOAD_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredUploadSession {
    size: u64,
    mtime_secs: u64,
    upload_url: String,
}

#[derive(Deserialize)]
struct SessionCreated {
    #[serde(rename = "uploadUrl")]
    upload_url: String,
}

#[derive(Deserialize)]
struct SessionStatus {
    #[serde(rename = "nextExpectedRanges", default)]
    next_expected_ranges: Vec<String>,
}

fn load_sessions() -> HashMap<String, StoredUploadSession> {
    fs::read_to_string(config::upload_sessions_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_sessions(map: &HashMap<String, StoredUploadSession>) {
    let _ = config::write_json_atomic(&config::upload_sessions_path(), map);
}

fn session_key(account: &str, local_path: &Path, remote_rel: &str) -> String {
    format!("{account}|{}|{remote_rel}", local_path.to_string_lossy())
}

/// Returns `true` if a matching unfinished upload session exists for `local_path` -> `remote_rel`.
pub fn has_resumable_session(
    account: &str,
    settings: &Settings,
    local_path: &Path,
    remote_rel: &str,
) -> bool {
    if !settings.resume_enabled {
        return false;
    }
    let Ok(meta) = fs::metadata(local_path) else {
        return false;
    };
    let total_size = meta.len();
    if total_size <= SIMPLE_UPLOAD_LIMIT {
        return false;
    }
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let key = session_key(account, local_path, remote_rel);
    load_sessions()
        .get(&key)
        .is_some_and(|s| s.size == total_size && s.mtime_secs == mtime_secs)
}

/// Parses OneDrive's `nextExpectedRanges` (e.g. `["10485760-"]`) into the next byte offset.
pub fn parse_next_expected_offset(ranges: &[String], total_size: u64) -> u64 {
    let Some(first) = ranges.first() else {
        return 0;
    };
    let start_str = first.split('-').next().unwrap_or("0").trim();
    start_str.parse::<u64>().unwrap_or(0).min(total_size)
}

/// Owns one upload fragment so `reqwest` streams it in 64 KiB reads while the
/// caller thread polls `progress_bytes` and reports progress to Total Commander.
struct ChunkProgressReader {
    data: Vec<u8>,
    pos: usize,
    base_offset: u64,
    aborted: Arc<AtomicBool>,
    progress_bytes: Arc<AtomicU64>,
}

impl Read for ChunkProgressReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.aborted.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "user aborted",
            ));
        }
        let max_step = buf.len().min(64 * 1024);
        let remaining = &self.data[self.pos..];
        let n = remaining.len().min(max_step);
        if n == 0 {
            return Ok(0);
        }
        buf[..n].copy_from_slice(&remaining[..n]);
        self.pos += n;
        self.progress_bytes
            .store(self.base_offset + self.pos as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Uploads `local_path` to `remote_rel` on OneDrive. Uses resumable
/// `createUploadSession` for files larger than 4 MiB.
pub fn upload_file(
    client: &GraphClient,
    settings: &Settings,
    local_path: &Path,
    remote_rel: &str,
    mut on_progress: impl FnMut(i32) -> bool,
) -> Result<TransferOutcome> {
    let mut file = fs::File::open(local_path)
        .with_context(|| format!("cannot open local file {}", local_path.display()))?;
    let meta = file.metadata()?;
    let total_size = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    if total_size <= SIMPLE_UPLOAD_LIMIT {
        let mut bytes = Vec::with_capacity(total_size as usize);
        file.read_to_end(&mut bytes)?;
        let url = graph::content_url_for_path(remote_rel);
        let mut token = client.token()?;
        let mut resp = graph::send_with_retry(|| {
            client
                .http_transfer
                .put(&url)
                .bearer_auth(&token)
                .header("Content-Type", "application/octet-stream")
                .body(bytes.clone())
        })?;
        if resp.status() == StatusCode::UNAUTHORIZED
            && let Ok(fresh) = client.force_refresh_token()
        {
            token = fresh;
            resp = graph::send_with_retry(|| {
                client
                    .http_transfer
                    .put(&url)
                    .bearer_auth(&token)
                    .header("Content-Type", "application/octet-stream")
                    .body(bytes.clone())
            })?;
        }
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            bail!("OneDrive simple upload failed ({status}): {text}");
        }
        graph::invalidate_cache(&client.account);
        let _ = on_progress(100);
        return Ok(TransferOutcome::Ok);
    }

    let resume_on = settings.resume_enabled;
    let key = session_key(&client.account, local_path, remote_rel);
    let mut sessions = if resume_on {
        load_sessions()
    } else {
        HashMap::new()
    };

    let mut upload_url: Option<String> = None;
    let mut start_offset: u64 = 0;

    if resume_on
        && let Some(saved) = sessions.get(&key)
        && saved.size == total_size
        && saved.mtime_secs == mtime_secs
        && let Ok(resp) = client.http_meta.get(&saved.upload_url).send()
    {
        if resp.status() == StatusCode::OK {
            if let Ok(st) = resp.json::<SessionStatus>() {
                upload_url = Some(saved.upload_url.clone());
                start_offset = parse_next_expected_offset(&st.next_expected_ranges, total_size);
            }
        } else if matches!(resp.status(), StatusCode::NOT_FOUND | StatusCode::GONE) {
            sessions.remove(&key);
            save_sessions(&sessions);
        }
    }

    let upload_url = match upload_url {
        Some(url) => url,
        None => {
            let create_url = graph::upload_session_url_for_path(remote_rel);
            let body = serde_json::json!({
                "item": { "@microsoft.graph.conflictBehavior": "replace" }
            });
            let resp = client.request_json(Method::POST, &create_url, Some(&body))?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().unwrap_or_default();
                bail!("createUploadSession failed ({status}): {text}");
            }
            let created: SessionCreated = resp.json().context("invalid uploadSession JSON")?;
            if resume_on {
                sessions.insert(
                    key.clone(),
                    StoredUploadSession {
                        size: total_size,
                        mtime_secs,
                        upload_url: created.upload_url.clone(),
                    },
                );
                save_sessions(&sessions);
            }
            created.upload_url
        }
    };

    let chunk_size = settings.upload_chunk_bytes();
    let mut offset = start_offset;
    let aborted = Arc::new(AtomicBool::new(false));
    let progress_bytes = Arc::new(AtomicU64::new(offset));
    let mut last_pct = ((offset as u128 * 100) / total_size as u128).min(100) as i32;
    if !on_progress(last_pct) {
        if !resume_on {
            let _ = client.http_meta.delete(&upload_url).send();
        }
        return Ok(TransferOutcome::Aborted);
    }

    let mut frag_attempt = 0u32;
    while offset < total_size {
        let len = (total_size - offset).min(chunk_size);
        let end = offset + len - 1;
        let mut chunk_buf = vec![0u8; len as usize];
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut chunk_buf)?;
        progress_bytes.store(offset, Ordering::Relaxed);

        let reader = ChunkProgressReader {
            data: chunk_buf,
            pos: 0,
            base_offset: offset,
            aborted: aborted.clone(),
            progress_bytes: progress_bytes.clone(),
        };
        let http_w = client.http_transfer.clone();
        let url_w = upload_url.clone();
        let range_header = format!("bytes {offset}-{end}/{total_size}");
        let done_flag = Arc::new(AtomicBool::new(false));
        let done_w = done_flag.clone();
        let handle = std::thread::spawn(move || {
            let body = reqwest::blocking::Body::sized(reader, len);
            let res = http_w
                .put(&url_w)
                .header("Content-Range", range_header)
                .header("Content-Length", len)
                .body(body)
                .send();
            done_w.store(true, Ordering::SeqCst);
            res
        });

        while !done_flag.load(Ordering::SeqCst) {
            let done = progress_bytes.load(Ordering::Relaxed).min(total_size);
            let pct = ((done as u128 * 100) / total_size as u128).min(100) as i32;
            if pct != last_pct {
                last_pct = pct;
            }
            if !on_progress(last_pct) {
                aborted.store(true, Ordering::SeqCst);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        let send_res = match handle.join() {
            Ok(res) => res,
            Err(_) => bail!("upload worker thread panicked"),
        };

        if aborted.load(Ordering::Relaxed) {
            if !resume_on {
                let _ = client.http_meta.delete(&upload_url).send();
            }
            return Ok(TransferOutcome::Aborted);
        }

        let resp = match send_res {
            Ok(r) => r,
            Err(err) if frag_attempt < 3 => {
                frag_attempt += 1;
                std::thread::sleep(std::time::Duration::from_secs(u64::from(frag_attempt)));
                if let Ok(probe) = client.http_meta.get(&upload_url).send()
                    && probe.status() == StatusCode::OK
                    && let Ok(st) = probe.json::<SessionStatus>()
                {
                    offset = parse_next_expected_offset(&st.next_expected_ranges, total_size);
                }
                continue;
            }
            Err(err) => return Err(err).context("upload fragment request failed"),
        };

        let status = resp.status();
        match status {
            StatusCode::OK | StatusCode::CREATED => {
                if resume_on {
                    sessions.remove(&key);
                    save_sessions(&sessions);
                }
                graph::invalidate_cache(&client.account);
                let _ = on_progress(100);
                return Ok(TransferOutcome::Ok);
            }
            StatusCode::ACCEPTED => {
                frag_attempt = 0;
                if let Ok(st) = resp.json::<SessionStatus>() {
                    let next = parse_next_expected_offset(&st.next_expected_ranges, total_size);
                    offset = if next > offset { next } else { offset + len };
                } else {
                    offset += len;
                }
                last_pct = ((offset as u128 * 100) / total_size as u128).min(100) as i32;
            }
            s if (s == StatusCode::TOO_MANY_REQUESTS || s.is_server_error())
                && frag_attempt < 3 =>
            {
                frag_attempt += 1;
                let wait_secs = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .unwrap_or(1u64 << frag_attempt)
                    .clamp(1, 30);
                std::thread::sleep(std::time::Duration::from_secs(wait_secs));
                if let Ok(probe) = client.http_meta.get(&upload_url).send()
                    && probe.status() == StatusCode::OK
                    && let Ok(st) = probe.json::<SessionStatus>()
                {
                    offset = parse_next_expected_offset(&st.next_expected_ranges, total_size);
                }
            }
            StatusCode::NOT_FOUND | StatusCode::GONE => {
                if resume_on {
                    sessions.remove(&key);
                    save_sessions(&sessions);
                }
                bail!("OneDrive upload session expired ({status}); retry to start a new session");
            }
            _ => {
                let text = resp.text().unwrap_or_default();
                bail!("upload fragment failed ({status}): {text}");
            }
        }
    }

    if resume_on {
        sessions.remove(&key);
        save_sessions(&sessions);
    }
    graph::invalidate_cache(&client.account);
    let _ = on_progress(100);
    Ok(TransferOutcome::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_next_expected_ranges() {
        assert_eq!(parse_next_expected_offset(&[], 100), 0);
        assert_eq!(
            parse_next_expected_offset(&["10485760-".into()], 50_000_000),
            10_485_760
        );
        assert_eq!(
            parse_next_expected_offset(&["99999999-".into()], 1000),
            1000
        );
    }
}
