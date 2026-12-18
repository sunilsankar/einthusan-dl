#![forbid(unsafe_code)]

pub mod cli;
pub mod client;
pub mod downloader;
pub mod error;
pub mod logging;
pub mod scraper;

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Instant;
use tracing::{debug, error, info, warn};

use crate::cli::Args;
use crate::client::EinthusanClient;
use crate::downloader::DownloaderKind;
use crate::error::AppError;
use crate::scraper::slugify_filename;

pub async fn run_app(args: Args) -> Result<(), AppError> {
    logging::init_logging(args.logfile.as_deref(), args.debug)?;

    let client = EinthusanClient::new()?;

    if args.plot {
        for movie_page_url in &args.urls {
            if let Err(e) = print_movie_plot(&client, movie_page_url).await {
                error!("Failed to fetch plot for {}: {}", movie_page_url, e);
            }
        }
        return Ok(());
    }

    let downloader = DownloaderKind::from_args(&args)?;

    for movie_page_url in &args.urls {
        if let Err(e) = process_single_movie(&client, &downloader, &args, movie_page_url).await {
            error!("Failed to process movie {}: {}", movie_page_url, e);
        }
    }

    Ok(())
}

async fn process_single_movie(
    client: &EinthusanClient,
    downloader: &DownloaderKind,
    args: &Args,
    movie_page_url: &str,
) -> Result<(), AppError> {
    info!("Downloading movie from page : {}", movie_page_url);
    let (meta, links) = client.resolve_movie_info(movie_page_url).await?;

    let movie_name = meta.movie_name;
    let movie_url = if links.mp4_link.is_empty() {
        links
            .hls_link
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Parse("Site returned neither an MP4 nor an HLS link".into()))?
            .to_string()
    } else {
        links.mp4_link
    };
    // HLS downloads arrive as MPEG-TS; ffmpeg remuxes them to .mp4, without it we keep the .ts
    let is_hls = movie_url.ends_with(".m3u8");
    let ffmpeg_ok = !is_hls || ffmpeg_available();
    let ext = if ffmpeg_ok { "mp4" } else { "ts" };

    // shortcut: truncate-write per movie; with multiple URLs the last name wins, upgrade to append/one file per movie if needed
    if let Some(path) = &args.output_movie_name {
        fs::write(path, &movie_name)?;
    }

    debug!(
        "Start downloading movie [{}] from url {}",
        movie_name, movie_url
    );

    let slugified_name = slugify_filename(&movie_name);
    let dest_dir = if args.path.is_empty() {
        std::path::PathBuf::from(&slugified_name)
    } else {
        std::path::Path::new(&args.path).join(&slugified_name)
    };

    if !dest_dir.exists() {
        debug!(
            "Destination path {} not exists. Let's create one.",
            dest_dir.display()
        );
        fs::create_dir_all(&dest_dir)?;
    }

    let filename = dest_dir.join(format!("{}.{}", slugified_name, ext));
    let filename_str = filename.to_string_lossy().to_string();

    let file_exists = filename.exists();

    if args.overwrite || !file_exists {
        if file_exists {
            info!("File already exists and will be overwritten since option \"--overwrite\" is enabled.");
        }

        if !args.skip_download {
            if is_hls && !ffmpeg_ok {
                info!(
                    "ffmpeg not found; downloading as {filename_str}. Install ffmpeg (e.g. 'brew install ffmpeg') to get MP4 automatically."
                );
            }
            info!("Downloading: {}", movie_name);
            let start = Instant::now();

            // HLS arrives as MPEG-TS; with ffmpeg it is remuxed to the final .mp4
            let remux = is_hls && ffmpeg_ok;
            let download_target = if remux {
                dest_dir
                    .join(format!("{}.ts", slugified_name))
                    .to_string_lossy()
                    .to_string()
            } else {
                filename_str.clone()
            };
            let success = downloader.download(&movie_url, &download_target).await?;
            let time_taken = start.elapsed().as_secs();

            if success {
                if remux {
                    info!("ffmpeg found — converting {download_target} to MP4...");
                    match remux_ts_to_mp4(&download_target, &filename_str) {
                        Ok(None) => {
                            fs::remove_file(&download_target)?;
                            info!("Remuxed MPEG-TS to {}", filename_str);
                        }
                        Ok(Some(reason)) => {
                            let _ = fs::remove_file(&filename_str);
                            warn!("ffmpeg remux failed ({reason}); keeping {}", download_target);
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&filename_str);
                            warn!("ffmpeg remux failed: {e}; keeping {}", download_target);
                        }
                    }
                }
                info!(
                    "Successfully downloaded the movie [{}]. Took [{}] seconds!",
                    movie_name, time_taken
                );
            }
        } else {
            info!(
                "Skipping downloading the movie {} since the option \"--skip-download\" is enabled.",
                movie_name
            );
        }
    } else {
        info!("{} already downloaded", filename_str);
    }

    Ok(())
}

fn ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn remux_ts_to_mp4(ts_path: &str, mp4_path: &str) -> Result<Option<String>, AppError> {
    let base: &[&str] = &["-y", "-i", ts_path, "-c", "copy"];

    if let Some(reason) = run_ffmpeg(base, &["-bsf:a", "aac_adtstoasc"], mp4_path)? {
        debug!("ffmpeg remux with aac_adtstoasc failed ({reason}); retrying without bitstream filter");
    } else {
        return Ok(None);
    }

    // AAC in MPEG-TS needs the adts->asc filter for valid MP4; retry without it
    // (e.g. non-AAC audio) so any stream can still be remuxed.
    run_ffmpeg(base, &[], mp4_path)
}

fn run_ffmpeg(base: &[&str], extra: &[&str], mp4_path: &str) -> Result<Option<String>, AppError> {
    // -progress pipe:1 -> out_time_us on stdout; Duration and errors come from stderr.
    // -loglevel info is required for the Duration line; -nostats avoids progress spam on stderr.
    let mut child = Command::new("ffmpeg")
        .args(base)
        .args(extra)
        .args([
            "-hide_banner",
            "-loglevel",
            "info",
            "-nostats",
            "-progress",
            "pipe:1",
            mp4_path,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            AppError::Io(std::io::Error::new(
                e.kind(),
                format!("{e}. Is ffmpeg installed and on PATH?"),
            ))
        })?;

    let (total_tx, total_rx) = mpsc::channel::<u64>();
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AppError::Io(std::io::Error::other("ffmpeg stderr pipe missing")))?;
    let stderr_handle = thread::spawn(move || drain_ffmpeg_stderr(stderr, total_tx));

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::Io(std::io::Error::other("ffmpeg stdout pipe missing")))?;
    let mut total_us = None;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if total_us.is_none() {
            if let Ok(total) = total_rx.try_recv() {
                total_us = Some(total);
            }
        }
        if let Some(value) = line.strip_prefix("out_time_us=") {
            render_remux_progress(total_us, value.parse().unwrap_or(0));
        }
    }
    let status = child.wait().map_err(AppError::Io)?;
    println!();
    let stderr_tail = stderr_handle.join().unwrap_or_default();
    if status.success() {
        Ok(None)
    } else if stderr_tail.is_empty() {
        Ok(Some(format!("exit {status}")))
    } else {
        Ok(Some(format!("exit {status}: {stderr_tail}")))
    }
}

fn drain_ffmpeg_stderr<R: Read>(stderr: R, total_tx: mpsc::Sender<u64>) -> String {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    let mut tail: VecDeque<String> = VecDeque::with_capacity(5);
    while reader.read_until(b'\n', &mut buf).unwrap_or(0) > 0 {
        let chunk = String::from_utf8_lossy(&buf);
        for part in chunk.split('\r') {
            let trimmed = part.trim_end_matches('\n');
            if let Some(total_us) = parse_ffmpeg_duration(trimmed) {
                let _ = total_tx.send(total_us);
            }
            if !trimmed.trim().is_empty() {
                if tail.len() == 5 {
                    tail.pop_front();
                }
                tail.push_back(trimmed.trim().to_string());
            }
        }
        buf.clear();
    }
    tail.into_iter().collect::<Vec<_>>().join(" | ")
}

fn parse_ffmpeg_duration(line: &str) -> Option<u64> {
    let value = line.strip_prefix("  Duration: ")?;
    let (hms, fraction) = value.split_once('.')?;
    let fraction = fraction.split(',').next()?; // ", start: ..." follows the fraction
    let mut parts = hms.split(':');
    let hours: u64 = parts.next()?.parse().ok()?;
    let minutes: u64 = parts.next()?.parse().ok()?;
    let seconds: u64 = parts.next()?.parse().ok()?;
    let fraction = fraction.get(..6).unwrap_or(fraction);
    let fraction_value: u64 = fraction.parse().ok()?;
    let micros = fraction_value * 10u64.pow((6 - fraction.len()) as u32);
    Some((hours * 3600 + minutes * 60 + seconds) * 1_000_000 + micros)
}

fn render_remux_progress(total_us: Option<u64>, current_us: u64) {
    const WIDTH: usize = 50;
    let (filled, percent) = match total_us.filter(|total| *total > 0) {
        Some(total) => {
            let pct = (current_us.min(total) * 100 / total) as usize;
            (pct * WIDTH / 100, format!("{pct}%"))
        }
        None => (0, "..%".to_string()),
    };
    print!(
        "\rConverting to MP4: [{}{}] {}",
        "#".repeat(filled),
        " ".repeat(WIDTH - filled),
        percent
    );
    let _ = std::io::stdout().flush();
}

async fn print_movie_plot(client: &EinthusanClient, movie_page_url: &str) -> Result<(), AppError> {
    if let Some(plot) = client.fetch_movie_plot(movie_page_url).await? {
        println!("{plot}");
    } else {
        info!("No plot was found for {}", movie_page_url);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{drain_ffmpeg_stderr, parse_ffmpeg_duration};
    use std::sync::mpsc;

    #[test]
    fn parses_ffmpeg_duration_line() {
        let line = "  Duration: 01:02:03.45, start: 0.000000, bitrate: 867 kb/s";
        assert_eq!(
            parse_ffmpeg_duration(line),
            Some((3600 + 120 + 3) * 1_000_000 + 450_000)
        );
        assert_eq!(parse_ffmpeg_duration("  Duration: N/A"), None);
        assert_eq!(parse_ffmpeg_duration("frame= 42"), None);
    }

    #[test]
    fn drains_ffmpeg_stderr_duration_and_error_tail() {
        let raw = b"Input #0, mpegts\n  Duration: 00:00:10.00, start: 0.0\nline1\rline2\n\xffbadutf8\nNo space left on device\nConversion failed!\n";
        let (tx, rx) = mpsc::channel();
        let tail = drain_ffmpeg_stderr(&raw[..], tx);
        assert_eq!(rx.try_recv(), Ok(10_000_000));
        assert_eq!(
            tail,
            "line1 | line2 | \u{fffd}badutf8 | No space left on device | Conversion failed!"
        );
    }
}
