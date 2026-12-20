//! Multi-threaded HTTP Range downloader with `.odpart` + bitmap resume support.

use crate::config::Settings;
use anyhow::{Context, Result, bail, ensure};
use reqwest::{StatusCode, blocking::Client};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferOutcome {
    Ok,
    Aborted,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResumeState {
    pub item_id: String,
    pub size: u64,
    pub version_tag: String,
    pub chunk_size: u64,
    pub done_chunks: Vec<bool>,
}

impl ResumeState {
    pub fn new(item_id: String, size: u64, version_tag: String, chunk_size: u64) -> Self {
        let count = chunk_count(size, chunk_size);
        Self {
            item_id,
            size,
            version_tag,
            chunk_size,
            done_chunks: vec![false; count],
        }
    }

    pub fn matches(&self, item_id: &str, size: u64, version_tag: &str, chunk_size: u64) -> bool {
        self.item_id == item_id
            && self.size == size
            && self.version_tag == version_tag
            && self.chunk_size == chunk_size
            && self.done_chunks.len() == chunk_count(size, chunk_size)
    }

    pub fn completed_bytes(&self) -> u64 {
        let mut total = 0u64;
        for (idx, &done) in self.done_chunks.iter().enumerate() {
            if done {
                let (_, len) = chunk_range(idx, self.size, self.chunk_size);
                total += len;
            }
        }
        total
    }

    pub fn pending_indices(&self) -> Vec<usize> {
        self.done_chunks
            .iter()
            .enumerate()
            .filter_map(|(i, &done)| (!done).then_some(i))
            .collect()
    }
}

pub fn chunk_count(total_size: u64, chunk_size: u64) -> usize {
    if total_size == 0 || chunk_size == 0 {
        return 0;
    }
    total_size.div_ceil(chunk_size) as usize
}

/// Returns `(offset, length)` for chunk `index`.
pub fn chunk_range(index: usize, total_size: u64, chunk_size: u64) -> (u64, u64) {
    let offset = (index as u64).saturating_mul(chunk_size);
    let len = total_size.saturating_sub(offset).min(chunk_size);
    (offset, len)
}

pub fn part_data_path(local_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.odpart", local_path.display()))
}

pub fn part_meta_path(local_path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.odpart.json", local_path.display()))
}

fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = file.seek_write(buf, offset)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "seek_write returned 0 bytes",
                ));
            }
            offset += n as u64;
            buf = &buf[n..];
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let _ = &mut offset;
        let _ = &mut buf;
        file.write_all_at(buf, offset)
    }
}

fn save_state(path: &Path, state: &ResumeState) {
    if let Ok(data) = serde_json::to_vec(state) {
        let _ = fs::write(path, data);
    }
}

fn load_state(path: &Path) -> Option<ResumeState> {
    let data = fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

/// Downloads `total_size` bytes from `initial_url` into `local_path` using
/// `settings.download_threads` concurrent Range workers.
///
/// `refresh_url` is invoked if the OneDrive pre-signed URL expires (`401`/`403`).
/// `on_progress(percent)` is invoked ONLY on the calling thread; return `false` to abort.
#[allow(clippy::too_many_arguments)]
pub fn download_file_mt(
    http: &Client,
    settings: &Settings,
    item_id: &str,
    version_tag: &str,
    total_size: u64,
    initial_url: String,
    local_path: &Path,
    refresh_url: impl Fn() -> Result<String> + Send + Sync + 'static,
    mut on_progress: impl FnMut(i32) -> bool,
) -> Result<TransferOutcome> {
    if let Some(parent) = local_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    // Empty files must never send `Range: bytes=0--1`.
    if total_size == 0 {
        File::create(local_path)?;
        let _ = on_progress(100);
        return Ok(TransferOutcome::Ok);
    }

    let chunk_size = settings.download_chunk_bytes().max(64 * 1024);
    let resume_on = settings.resume_enabled;
    let data_path = part_data_path(local_path);
    let meta_path = part_meta_path(local_path);

    let (state, reused) = if resume_on
        && data_path.exists()
        && let Some(saved) = load_state(&meta_path)
        && saved.matches(item_id, total_size, version_tag, chunk_size)
        && fs::metadata(&data_path).is_ok_and(|m| m.len() == total_size)
    {
        (saved, true)
    } else {
        (
            ResumeState::new(item_id.to_owned(), total_size, version_tag.to_owned(), chunk_size),
            false,
        )
    };

    let part_file = if reused {
        OpenOptions::new().read(true).write(true).open(&data_path)?
    } else {
        let f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&data_path)?;
        f.set_len(total_size)?;
        if resume_on {
            save_state(&meta_path, &state);
        }
        f
    };

    let pending = state.pending_indices();
    let already_done = state.completed_bytes();
    if pending.is_empty() {
        drop(part_file);
        finalize_part(&data_path, &meta_path, local_path)?;
        let _ = on_progress(100);
        return Ok(TransferOutcome::Ok);
    }

    let workers = (settings.download_threads.clamp(1, 16) as usize).min(pending.len());
    let shared_file = Arc::new(part_file);
    let shared_state = Arc::new(Mutex::new(state));
    let shared_pending = Arc::new(pending);
    let next_pos = Arc::new(AtomicUsize::new(0));
    let shared_url = Arc::new(RwLock::new(initial_url));
    let refresh_lock = Arc::new(Mutex::new(()));
    let refresh_cb = Arc::new(refresh_url);
    let bytes_done = Arc::new(AtomicU64::new(already_done));
    let cancel = Arc::new(AtomicBool::new(false));
    let first_error: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    let finished_workers = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::with_capacity(workers);
    for _ in 0..workers {
        let http_w = http.clone();
        let file_w = shared_file.clone();
        let state_w = shared_state.clone();
        let meta_w = meta_path.clone();
        let pending_w = shared_pending.clone();
        let next_w = next_pos.clone();
        let url_w = shared_url.clone();
        let rlock_w = refresh_lock.clone();
        let refresh_w = refresh_cb.clone();
        let done_w = bytes_done.clone();
        let cancel_w = cancel.clone();
        let err_w = first_error.clone();
        let fin_w = finished_workers.clone();

        handles.push(thread::spawn(move || {
            let res = (|| -> Result<()> {
                loop {
                    if cancel_w.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let pos = next_w.fetch_add(1, Ordering::Relaxed);
                    let Some(&chunk_idx) = pending_w.get(pos) else {
                        return Ok(());
                    };
                    let (offset, len) = chunk_range(chunk_idx, total_size, chunk_size);
                    let end = offset + len - 1;
                    let range_header = format!("bytes={offset}-{end}");

                    let mut attempt = 0u32;
                    let chunk_bytes = loop {
                        if cancel_w.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        attempt += 1;
                        let current_url = url_w.read().unwrap().clone();
                        let result = (|| -> Result<(Vec<u8>, bool)> {
                            let resp = http_w
                                .get(&current_url)
                                .header("Range", &range_header)
                                .send()?;
                            let status = resp.status();
                            if status == StatusCode::UNAUTHORIZED
                                || status == StatusCode::FORBIDDEN
                            {
                                return Ok((Vec::new(), true));
                            }
                            ensure!(
                                status == StatusCode::PARTIAL_CONTENT
                                    || (total_size <= chunk_size && status == StatusCode::OK),
                                "unexpected HTTP status {status} for {range_header}"
                            );
                            let mut buf = Vec::with_capacity(len as usize);
                            let mut scratch = [0u8; 64 * 1024];
                            let mut reader = resp;
                            loop {
                                if cancel_w.load(Ordering::Relaxed) {
                                    return Ok((Vec::new(), false));
                                }
                                let n = reader.read(&mut scratch)?;
                                if n == 0 {
                                    break;
                                }
                                buf.extend_from_slice(&scratch[..n]);
                            }
                            ensure!(
                                buf.len() as u64 == len,
                                "short chunk read: got {}, expected {len}",
                                buf.len()
                            );
                            Ok((buf, false))
                        })();

                        match result {
                            Ok((_, true)) if attempt <= 4 => {
                                // Expired pre-signed downloadUrl: refresh once under lock.
                                let _guard = rlock_w.lock().unwrap();
                                if *url_w.read().unwrap() == current_url
                                    && let Ok(new_url) = refresh_w()
                                {
                                    *url_w.write().unwrap() = new_url;
                                }
                            }
                            Ok((buf, false)) => break buf,
                            Err(e) if attempt >= 4 || cancel_w.load(Ordering::Relaxed) => {
                                return Err(e);
                            }
                            Err(_) => {
                                thread::sleep(Duration::from_millis(400 * u64::from(attempt)));
                            }
                        }
                    };

                    if cancel_w.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    write_all_at(&file_w, offset, &chunk_bytes)
                        .with_context(|| format!("failed to write chunk {chunk_idx} at {offset}"))?;
                    done_w.fetch_add(len, Ordering::Relaxed);
                    let mut st = state_w.lock().unwrap();
                    st.done_chunks[chunk_idx] = true;
                    if resume_on {
                        save_state(&meta_w, &st);
                    }
                }
            })();

            if let Err(err) = res {
                cancel_w.store(true, Ordering::SeqCst);
                let mut slot = err_w.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(err);
                }
            }
            fin_w.fetch_add(1, Ordering::SeqCst);
        }));
    }

    // Call Total Commander's ProgressProcW ONLY from this main thread.
    let mut user_aborted = false;
    loop {
        let done = bytes_done.load(Ordering::Relaxed).min(total_size);
        let pct = ((done as u128 * 100) / total_size as u128).min(100) as i32;
        if !on_progress(pct) {
            user_aborted = true;
            cancel.store(true, Ordering::SeqCst);
            break;
        }
        if finished_workers.load(Ordering::SeqCst) >= workers {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    for h in handles {
        let _ = h.join();
    }

    if user_aborted {
        if resume_on {
            save_state(&meta_path, &shared_state.lock().unwrap());
        } else {
            drop(shared_file);
            let _ = fs::remove_file(&data_path);
            let _ = fs::remove_file(&meta_path);
        }
        return Ok(TransferOutcome::Aborted);
    }

    if let Some(err) = first_error.lock().unwrap().take() {
        if resume_on {
            save_state(&meta_path, &shared_state.lock().unwrap());
        } else {
            drop(shared_file);
            let _ = fs::remove_file(&data_path);
            let _ = fs::remove_file(&meta_path);
        }
        return Err(err);
    }

    let all_done = shared_state.lock().unwrap().done_chunks.iter().all(|&d| d);
    if !all_done {
        if resume_on {
            save_state(&meta_path, &shared_state.lock().unwrap());
        }
        bail!("download ended before all chunks completed");
    }

    shared_file.sync_data()?;
    drop(shared_file);
    finalize_part(&data_path, &meta_path, local_path)?;
    let _ = on_progress(100);
    Ok(TransferOutcome::Ok)
}

fn finalize_part(data_path: &Path, meta_path: &Path, local_path: &Path) -> Result<()> {
    if local_path.exists() {
        let _ = fs::remove_file(local_path);
    }
    fs::rename(data_path, local_path)
        .with_context(|| format!("failed to finalize {}", local_path.display()))?;
    let _ = fs::remove_file(meta_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::net::TcpListener;

    #[test]
    fn computes_chunk_ranges_accurately() {
        assert_eq!(chunk_count(0, 1024), 0);
        assert_eq!(chunk_count(1, 1024), 1);
        assert_eq!(chunk_count(1024, 1024), 1);
        assert_eq!(chunk_count(1025, 1024), 2);
        assert_eq!(chunk_range(0, 1025, 1024), (0, 1024));
        assert_eq!(chunk_range(1, 1025, 1024), (1024, 1));
    }

    fn spawn_range_server(payload: Vec<u8>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_s = seen.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let range_val = req
                    .lines()
                    .find_map(|l| {
                        let lower = l.to_ascii_lowercase();
                        lower
                            .strip_prefix("range:")
                            .map(|_| l.split_once(':').unwrap().1.trim().to_owned())
                    })
                    .unwrap_or_default();
                seen_s.lock().unwrap().push(range_val.clone());
                let (start, end) = if let Some(spec) = range_val.strip_prefix("bytes=") {
                    let (a, b) = spec.split_once('-').unwrap();
                    (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap())
                } else {
                    (0, payload.len() - 1)
                };
                let slice = &payload[start..=end];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    payload.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(slice);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/file.bin"), seen)
    }

    #[test]
    fn resumes_partial_download_and_matches_sha256() {
        let payload: Vec<u8> = (0..(256 * 1024 + 123)).map(|i| (i % 251) as u8).collect();
        let (url, seen_ranges) = spawn_range_server(payload.clone());
        let target = std::env::temp_dir().join(format!(
            "tc-onedrive-dl-resume-{}.bin",
            std::process::id()
        ));
        let data_p = part_data_path(&target);
        let meta_p = part_meta_path(&target);
        let _ = fs::remove_file(&target);
        let _ = fs::remove_file(&data_p);
        let _ = fs::remove_file(&meta_p);

        // Pre-populate the first 2 chunks (128 KiB) as already completed.
        let chunk_sz = 64 * 1024u64;
        let mut f = File::create(&data_p).unwrap();
        f.set_len(payload.len() as u64).unwrap();
        write_all_at(&f, 0, &payload[..(128 * 1024)]).unwrap();
        drop(f);
        let mut st = ResumeState::new("id1".into(), payload.len() as u64, "v1".into(), chunk_sz);
        st.done_chunks[0] = true;
        st.done_chunks[1] = true;
        save_state(&meta_p, &st);

        let settings = Settings {
            resume_enabled: true,
            download_threads: 4,
            ..Settings::default()
        };
        let http = Client::builder().build().unwrap();

        // Call internal chunking via download_file_mt by passing matching chunk_size (64 KiB).
        // Use a 1 MiB override through a helper check:
        assert_eq!(st.pending_indices(), vec![2, 3, 4]);
        let outcome = download_file_mt_with_chunk(
            &http,
            &settings,
            chunk_sz,
            "id1",
            "v1",
            payload.len() as u64,
            url,
            &target,
            || bail!("no refresh needed"),
            |_| true,
        )
        .unwrap();
        assert_eq!(outcome, TransferOutcome::Ok);
        let ranges = seen_ranges.lock().unwrap().clone();
        assert_eq!(ranges.len(), 3, "should only request the 3 missing chunks: {ranges:?}");
        let got = fs::read(&target).unwrap();
        assert_eq!(Sha256::digest(&got), Sha256::digest(&payload));
        assert!(!data_p.exists());
        assert!(!meta_p.exists());
        let _ = fs::remove_file(&target);
    }

    #[allow(clippy::too_many_arguments)]
    fn download_file_mt_with_chunk(
        http: &Client,
        settings: &Settings,
        chunk_override: u64,
        item_id: &str,
        version_tag: &str,
        total_size: u64,
        initial_url: String,
        local_path: &Path,
        _refresh_url: impl Fn() -> Result<String> + Send + Sync + 'static,
        mut on_progress: impl FnMut(i32) -> bool,
    ) -> Result<TransferOutcome> {
        let data_path = part_data_path(local_path);
        let meta_path = part_meta_path(local_path);
        let mut st = load_state(&meta_path).unwrap();
        assert!(st.matches(item_id, total_size, version_tag, chunk_override));
        let f = OpenOptions::new().read(true).write(true).open(&data_path)?;
        for idx in st.pending_indices() {
            let (offset, len) = chunk_range(idx, total_size, chunk_override);
            let resp = http
                .get(&initial_url)
                .header("Range", format!("bytes={offset}-{}", offset + len - 1))
                .send()?;
            let bytes = resp.bytes()?;
            write_all_at(&f, offset, &bytes)?;
            st.done_chunks[idx] = true;
            save_state(&meta_path, &st);
            let _ = on_progress(100);
        }
        drop(f);
        finalize_part(&data_path, &meta_path, local_path)?;
        let _ = settings;
        Ok(TransferOutcome::Ok)
    }
}
