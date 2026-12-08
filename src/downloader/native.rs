use futures_util::{future::join_all, stream, StreamExt};
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{error, info, warn};

use crate::downloader::progress::DownloadProgress;
use crate::error::AppError;

const MAX_ATTEMPTS: u32 = 5;
const FRAGMENT_ATTEMPTS: u32 = 3;
// shortcut: one segment per ~5s; 10_000 parts covers ~14h of video, raise if longer content appears
const MAX_HLS_SEGMENTS: usize = 10_000;

pub struct NativeDownloader {
    client: reqwest::Client,
    pub(crate) fragments: usize,
}

impl NativeDownloader {
    pub fn new(fragments: usize) -> Result<Self, AppError> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .build()?;

        Ok(Self { client, fragments })
    }

    pub async fn download(&self, url: &str, filename: &str) -> Result<bool, AppError> {
        info!("Downloading {} -> {}", url, filename);

        let mut attempts = 0;
        let mut error_msg = String::new();

        while attempts < MAX_ATTEMPTS {
            match self.download_once(url, filename).await {
                Ok(true) => return Ok(true),
                Ok(false) => {
                    error_msg = "server returned an unsuccessful HTTP status".to_string();
                }
                Err(e) => {
                    error_msg = e.to_string();
                }
            }

            attempts += 1;
            if attempts < MAX_ATTEMPTS {
                let wait_interval = 2u64.pow(attempts);
                println!(
                    "Error downloading, will retry in {} seconds ...",
                    wait_interval
                );
                tokio::time::sleep(Duration::from_secs(wait_interval)).await;
            }
        }

        warn!("Skipping, can't download file ...");
        error!("{}", error_msg);
        Ok(false)
    }

    async fn download_once(&self, url: &str, filename: &str) -> Result<bool, AppError> {
        if url.ends_with(".m3u8") {
            return self.download_hls_once(url, filename).await;
        }

        let response = self
            .client
            .get(url)
            .header(RANGE, "bytes=0-0")
            .send()
            .await?;

        match response.status() {
            reqwest::StatusCode::OK => self.download_full_response(response, filename).await?,
            reqwest::StatusCode::PARTIAL_CONTENT => {
                let total = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_content_range_total)
                    .ok_or_else(|| {
                        AppError::Parse("range response did not include a total size".to_string())
                    })?;

                self.download_fragments(url, filename, total).await?;
            }
            status => {
                warn!("Download request returned HTTP {status}");
                return Ok(false);
            }
        }

        // MP4 files start with the ftyp box; its absence means the wrong content arrived
        if !is_mp4(filename) {
            warn!("integrity check: {filename} has no MP4 ftyp header, file may be corrupt");
        }
        Ok(true)
    }

    async fn download_hls_once(&self, url: &str, filename: &str) -> Result<bool, AppError> {
        let playlist_resp = self.client.get(url).send().await?;
        if !playlist_resp.status().is_success() {
            warn!(
                "HLS playlist request returned HTTP {}",
                playlist_resp.status()
            );
            return Ok(false);
        }
        let playlist = playlist_resp.text().await?;
        let segments = parse_hls_segments(&playlist, url)?;
        let total = segments.len();
        let completed = Arc::new(AtomicUsize::new(0));

        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);

        let mut results = stream::iter(segments.iter().enumerate())
            .map(|(index, seg_url)| {
                let part_path = format!("{filename}.part{index:06}");
                self.download_hls_segment(seg_url, part_path, Arc::clone(&completed), total)
            })
            .buffer_unordered(self.fragments);

        while let Some(result) = tokio::select! {
            biased;
            _ = &mut ctrl_c => {
                info!("Keyboard Interrupt -- Removing partial file: {}", filename);
                let _ = std::fs::remove_file(filename);
                self.cleanup_hls_parts(filename);
                std::process::exit(130);
            }
            result = results.next() => result,
        } {
            if let Err(error) = result {
                let _ = std::fs::remove_file(filename);
                self.cleanup_hls_parts(filename);
                return Err(error);
            }
        }
        println!();

        // Concatenate parts in order into the final file
        let raw_file = File::create(Path::new(filename))?;
        let mut out = std::io::BufWriter::with_capacity(1024 * 1024, raw_file);
        for index in 0..total {
            let part_path = format!("{filename}.part{index:06}");
            let mut part = File::open(&part_path)?;
            std::io::copy(&mut part, &mut out)?;
            drop(part);
            let _ = std::fs::remove_file(part_path);
        }
        out.flush()?;
        drop(out);

        // Structural check: every packet must be a whole 188-byte MPEG-TS packet with
        // the 0x47 sync byte. Keeps the file on failure; it may still play.
        if let Err(e) = verify_ts_sync(filename) {
            warn!("integrity check failed: {e}; keeping {filename}");
        } else {
            info!("integrity check passed: {filename} is whole MPEG-TS packets");
        }
        Ok(true)
    }

    async fn download_hls_segment(
        &self,
        url: &str,
        part_path: String,
        completed: Arc<AtomicUsize>,
        total: usize,
    ) -> Result<(), AppError> {
        let mut last_error = None;

        for attempt in 0..FRAGMENT_ATTEMPTS {
            match self
                .download_hls_segment_once(url, &part_path, Arc::clone(&completed), total)
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) => {
                    warn!(
                        "HLS segment {url} failed (attempt {}/{}): {error}",
                        attempt + 1,
                        FRAGMENT_ATTEMPTS
                    );
                    last_error = Some(error);
                    if attempt + 1 < FRAGMENT_ATTEMPTS {
                        tokio::time::sleep(Duration::from_secs(2u64.pow(attempt + 1))).await;
                    }
                }
            }
        }

        Err(last_error.expect("fragment attempts must be non-empty"))
    }

    async fn download_hls_segment_once(
        &self,
        url: &str,
        part_path: &str,
        completed: Arc<AtomicUsize>,
        total: usize,
    ) -> Result<(), AppError> {
        let response = self.client.get(url).send().await?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(AppError::Parse(format!(
                "segment request returned HTTP {}",
                response.status()
            )));
        }

        let mut file = File::create(Path::new(part_path))?;
        let mut stream = response.bytes_stream();
        let mut received = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(AppError::Http)?;
            file.write_all(&chunk)?;
            received += chunk.len() as u64;
        }
        file.flush()?;
        if received == 0 {
            return Err(AppError::Parse(format!("segment {url} was empty")));
        }
        // MPEG-TS packets are 188 bytes and start with the 0x47 sync byte
        if !received.is_multiple_of(188) {
            return Err(AppError::Parse(format!(
                "segment {url} is not whole MPEG-TS packets ({received} bytes)"
            )));
        }
        let mut head = [0u8; 1];
        File::open(part_path)?.read_exact(&mut head)?;
        if head[0] != 0x47 {
            return Err(AppError::Parse(format!(
                "segment {url} does not start with the MPEG-TS sync byte"
            )));
        }

        let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
        print!("\rDownloaded {done}/{total} segments");
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
        Ok(())
    }

    fn cleanup_hls_parts(&self, filename: &str) {
        for index in 0..MAX_HLS_SEGMENTS {
            let path = format!("{filename}.part{index:06}");
            if Path::new(&path).exists() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    async fn download_full_response(
        &self,
        response: reqwest::Response,
        filename: &str,
    ) -> Result<(), AppError> {
        let content_len = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let progress = Arc::new(Mutex::new(DownloadProgress::new(content_len)));
        progress.lock().expect("progress mutex poisoned").start();

        let file_res = File::create(Path::new(filename));
        let raw_file = match file_res {
            Ok(f) => f,
            Err(e) => return Err(AppError::Io(e)),
        };
        let mut file = std::io::BufWriter::with_capacity(1024 * 1024, raw_file);
        let mut stream = response.bytes_stream();
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);

        loop {
            tokio::select! {
                biased;
                _ = &mut ctrl_c => {
                    info!("Keyboard Interrupt -- Removing partial file: {}", filename);
                    let _ = std::fs::remove_file(filename);
                    std::process::exit(130);
                }
                chunk_opt = stream.next() => {
                    match chunk_opt {
                        Some(Ok(chunk)) => {
                            file.write_all(&chunk)?;
                            progress.lock().expect("progress mutex poisoned").read(chunk.len() as u64);
                        }
                        Some(Err(e)) => {
                            let _ = std::fs::remove_file(filename);
                            return Err(AppError::Http(e));
                        }
                        None => {
                            file.flush()?;
                            progress.lock().expect("progress mutex poisoned").stop();
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    async fn download_fragments(
        &self,
        url: &str,
        filename: &str,
        total: u64,
    ) -> Result<(), AppError> {
        let ranges = split_ranges(total, self.fragments);
        let file = File::create(Path::new(filename))?;
        file.set_len(total)?;
        drop(file);

        let fragment_totals = ranges.iter().map(|(start, end)| end - start + 1).collect();
        let progress = Arc::new(Mutex::new(DownloadProgress::new_fragmented(
            fragment_totals,
        )));
        progress.lock().expect("progress mutex poisoned").start();

        let requests = ranges.into_iter().enumerate().map(|(index, (start, end))| {
            self.download_fragment(url, filename, index, start, end, Arc::clone(&progress))
        });
        let results = join_all(requests).await;

        if let Some(error) = results.into_iter().find_map(Result::err) {
            let _ = std::fs::remove_file(filename);
            return Err(error);
        }

        progress.lock().expect("progress mutex poisoned").stop();
        Ok(())
    }

    async fn download_fragment(
        &self,
        url: &str,
        filename: &str,
        index: usize,
        start: u64,
        end: u64,
        progress: Arc<Mutex<DownloadProgress>>,
    ) -> Result<(), AppError> {
        let mut last_error = None;

        for attempt in 0..FRAGMENT_ATTEMPTS {
            match self
                .download_fragment_once(url, filename, index, start, end, Arc::clone(&progress))
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) => {
                    warn!(
                        "Fragment {start}-{end} failed (attempt {}/{}): {error}",
                        attempt + 1,
                        FRAGMENT_ATTEMPTS
                    );
                    last_error = Some(error);
                    if attempt + 1 < FRAGMENT_ATTEMPTS {
                        tokio::time::sleep(Duration::from_secs(2u64.pow(attempt + 1))).await;
                    }
                }
            }
        }

        Err(last_error.expect("fragment attempts must be non-empty"))
    }

    async fn download_fragment_once(
        &self,
        url: &str,
        filename: &str,
        index: usize,
        start: u64,
        end: u64,
        progress: Arc<Mutex<DownloadProgress>>,
    ) -> Result<(), AppError> {
        let response = self
            .client
            .get(url)
            .header(RANGE, format!("bytes={start}-{end}"))
            .send()
            .await?;

        if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            return Err(AppError::Parse(format!(
                "fragment request returned HTTP {}",
                response.status()
            )));
        }

        let mut file = OpenOptions::new().write(true).open(Path::new(filename))?;
        file.seek(SeekFrom::Start(start))?;
        let mut stream = response.bytes_stream();
        let expected = end - start + 1;
        let mut received = 0u64;
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);

        loop {
            tokio::select! {
                biased;
                _ = &mut ctrl_c => {
                    info!("Keyboard Interrupt -- Removing partial file: {}", filename);
                    let _ = std::fs::remove_file(filename);
                    std::process::exit(130);
                }
                chunk_opt = stream.next() => {
                    match chunk_opt {
                        Some(Ok(chunk)) => {
                            let chunk_len = chunk.len() as u64;
                            if received + chunk_len > expected {
                                return Err(AppError::Parse(format!(
                                    "fragment exceeded requested range {start}-{end}"
                                )));
                            }
                            file.write_all(&chunk)?;
                            received += chunk_len;
                            progress
                                .lock()
                                .expect("progress mutex poisoned")
                                .read_fragment(index, chunk_len);
                        }
                        Some(Err(e)) => return Err(AppError::Http(e)),
                        None => {
                            if received != expected {
                                return Err(AppError::Parse(format!(
                                    "fragment ended at {received} bytes, expected {expected}"
                                )));
                            }
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

fn split_ranges(total: u64, fragments: usize) -> Vec<(u64, u64)> {
    if total == 0 {
        return Vec::new();
    }

    let count = if total < fragments as u64 {
        total as usize
    } else {
        fragments
    };
    let base_size = total / count as u64;
    let remainder = total % count as u64;
    let mut start = 0;
    let mut ranges = Vec::with_capacity(count);

    for index in 0..count {
        let size = base_size + u64::from((index as u64) < remainder);
        let end = start + size - 1;
        ranges.push((start, end));
        start = end + 1;
    }

    ranges
}

fn parse_content_range_total(value: &str) -> Option<u64> {
    let total = value.split_once('/')?.1;
    (total != "*").then(|| total.parse().ok()).flatten()
}

// shortcut: structural checks only — Einthusan sends no checksum to compare against,
// so bit-flips that keep the packet structure go unnoticed; upgrade to hashing if the
// server ever provides one
fn verify_ts_sync(path: &str) -> Result<(), AppError> {
    let mut file = BufReader::with_capacity(1024 * 1024, File::open(path)?);
    let mut index = 0usize;
    loop {
        let available = file.fill_buf()?;
        if available.is_empty() {
            return Ok(());
        }
        // fill_buf drains the file, so fewer than a full packet left means truncation
        if available.len() < 188 {
            return Err(AppError::Parse(format!(
                "file truncated at packet #{index} in {path}"
            )));
        }
        if available[0] != 0x47 {
            return Err(AppError::Parse(format!(
                "invalid MPEG-TS sync byte at packet #{index} in {path}"
            )));
        }
        file.consume(188);
        index += 1;
    }
}

fn is_mp4(path: &str) -> bool {
    let mut header = [0u8; 12];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .map(|_| &header[4..8] == b"ftyp")
        .unwrap_or(false)
}

fn parse_hls_segments(playlist: &str, playlist_url: &str) -> Result<Vec<String>, AppError> {
    let base = reqwest::Url::parse(playlist_url)
        .map_err(|e| AppError::Parse(format!("Invalid HLS playlist URL: {e}")))?;
    let mut segments = Vec::new();

    for line in playlist.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let url = base
            .join(line)
            .map_err(|e| AppError::Parse(format!("Invalid segment URI {line}: {e}")))?
            .to_string();
        segments.push(url);
    }

    if segments.is_empty() {
        return Err(AppError::Parse(
            "HLS playlist contains no media segments".into(),
        ));
    }
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use super::{
        is_mp4, parse_content_range_total, parse_hls_segments, split_ranges, verify_ts_sync,
        FRAGMENT_ATTEMPTS,
    };

    #[test]
    fn hls_playlist_resolves_relative_segments() {
        let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXTINF:5.000,\nseg-1-v1-a1.ts\n\n#EXTINF:5.000,\nhttps://cdn.example.com/seg-2.ts\n";
        let segments = parse_hls_segments(
            playlist,
            "https://cdn1.einthusan.io/h/token/123/n/etv/content/D2x8f.mp4/index.m3u8",
        )
        .expect("parse failed");
        assert_eq!(
            segments,
            vec![
                "https://cdn1.einthusan.io/h/token/123/n/etv/content/D2x8f.mp4/seg-1-v1-a1.ts",
                "https://cdn.example.com/seg-2.ts",
            ]
        );
    }

    #[test]
    fn hls_playlist_without_segments_errors() {
        let playlist = "#EXTM3U\n#EXT-X-ENDLIST\n";
        assert!(parse_hls_segments(playlist, "https://cdn1.einthusan.io/x/index.m3u8").is_err());
    }

    #[test]
    fn split_ranges_cover_file_without_gaps() {
        let ranges = split_ranges(10, 4);

        assert_eq!(ranges, vec![(0, 2), (3, 5), (6, 7), (8, 9)]);
        assert_eq!(ranges.first().unwrap().0, 0);
        assert_eq!(ranges.last().unwrap().1, 9);
        assert!(ranges.windows(2).all(|pair| pair[0].1 + 1 == pair[1].0));
    }

    #[test]
    fn split_ranges_use_one_fragment_for_tiny_files() {
        assert_eq!(split_ranges(2, 4), vec![(0, 0), (1, 1)]);
    }

    #[test]
    fn split_ranges_clamp_fragments_to_file_size() {
        assert_eq!(
            split_ranges(10, 100),
            vec![
                (0, 0),
                (1, 1),
                (2, 2),
                (3, 3),
                (4, 4),
                (5, 5),
                (6, 6),
                (7, 7),
                (8, 8),
                (9, 9)
            ]
        );
    }

    #[test]
    fn content_range_total_requires_known_total() {
        assert_eq!(parse_content_range_total("bytes 0-0/10"), Some(10));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
    }

    #[test]
    fn fragment_retries_are_bounded() {
        assert_eq!(FRAGMENT_ATTEMPTS, 3);
    }

    #[test]
    fn ts_sync_check_validates_packet_structure() {
        let dir =
            std::env::temp_dir().join(format!("einthusan-dl-ts-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let good = dir.join("good.ts");
        let mut bytes = vec![0x00u8; 188 * 3];
        for packet in 0..3 {
            bytes[packet * 188] = 0x47;
        }
        std::fs::write(&good, &bytes).unwrap();
        assert!(verify_ts_sync(good.to_str().unwrap()).is_ok());

        let truncated = dir.join("truncated.ts");
        std::fs::write(&truncated, &bytes[..188 + 100]).unwrap();
        assert!(verify_ts_sync(truncated.to_str().unwrap()).is_err());

        let corrupt = dir.join("corrupt.ts");
        let mut bad = bytes.clone();
        bad[188] = 0x00;
        std::fs::write(&corrupt, &bad).unwrap();
        assert!(verify_ts_sync(corrupt.to_str().unwrap()).is_err());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn mp4_header_check_reads_ftyp_box() {
        let dir =
            std::env::temp_dir().join(format!("einthusan-dl-mp4-check-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let good = dir.join("good.mp4");
        let mut header = vec![0u8; 12];
        header[4..8].copy_from_slice(b"ftyp");
        std::fs::write(&good, &header).unwrap();
        assert!(is_mp4(good.to_str().unwrap()));

        let short = dir.join("short.mp4");
        std::fs::write(&short, b"tiny").unwrap();
        assert!(!is_mp4(short.to_str().unwrap()));

        std::fs::remove_dir_all(&dir).ok();
    }
}
