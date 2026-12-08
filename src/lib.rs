#![forbid(unsafe_code)]

pub mod cli;
pub mod client;
pub mod downloader;
pub mod error;
pub mod logging;
pub mod scraper;

use std::fs;
use std::process::Command;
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
                    match remux_ts_to_mp4(&download_target, &filename_str) {
                        Ok(true) => {
                            fs::remove_file(&download_target)?;
                            info!("Remuxed MPEG-TS to {}", filename_str);
                        }
                        Ok(false) => warn!("ffmpeg remux failed; keeping {}", download_target),
                        Err(e) => warn!("ffmpeg remux failed: {e}; keeping {}", download_target),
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

fn remux_ts_to_mp4(ts_path: &str, mp4_path: &str) -> Result<bool, AppError> {
    let base: &[&str] = &["-y", "-i", ts_path, "-c", "copy"];

    let status = Command::new("ffmpeg")
        .args(base)
        .args([
            "-bsf:a",
            "aac_adtstoasc",
            "-hide_banner",
            "-loglevel",
            "error",
            mp4_path,
        ])
        .status()
        .map_err(|e| {
            AppError::Io(std::io::Error::new(
                e.kind(),
                format!("{e}. Is ffmpeg installed and on PATH?"),
            ))
        })?;
    if status.success() {
        return Ok(true);
    }

    // AAC in MPEG-TS needs the adts->asc filter for valid MP4; retry without it
    // (e.g. non-AAC audio) so any stream can still be remuxed.
    Command::new("ffmpeg")
        .args(base)
        .args(["-hide_banner", "-loglevel", "error", mp4_path])
        .status()
        .map(|s| s.success())
        .map_err(AppError::Io)
}

async fn print_movie_plot(client: &EinthusanClient, movie_page_url: &str) -> Result<(), AppError> {
    if let Some(plot) = client.fetch_movie_plot(movie_page_url).await? {
        println!("{plot}");
    } else {
        info!("No plot was found for {}", movie_page_url);
    }

    Ok(())
}
