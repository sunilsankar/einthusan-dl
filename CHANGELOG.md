# Changelog

All notable changes to this project will be documented in this file.

## [2.0.4] - 2026-12-18

- Fix: surface `ffmpeg` exit status and trailing `stderr` error lines when MP4 remux fails instead of failing silently.
- Fix: remove partial `.mp4` files left behind after a failed `ffmpeg` remux so subsequent runs do not report them as already downloaded.

## [2.0.3] - 2026-12-08

- Fix: Einthusan is HLS-only now — the player endpoint no longer returns an MP4 link.
  Fall back to the HLS (.m3u8) link and download all segments natively, even with `--wget`/`--curl`.
- Remux HLS downloads to `.mp4` automatically when ffmpeg is installed; otherwise save as
  `.ts` with a hint to install ffmpeg.
- Progress bar for HLS downloads (percent by segment count, plus size and speed).
- MP4 remux with ffmpeg shows a progress bar (and falls back to keeping the `.ts` if ffmpeg is missing).
- Bump default `--fragments` from 4 to 16 for faster parallel downloads.

## [2.0.2] - 2026-11-23

- `--plot` prints only the plot (page-fetch log line suppressed).
- Add `--fragments <N>` to set the number of parallel download fragments (default: 4).
- Security: update `cookie` to 0.18.3 (fixes RUSTSEC-2026-0594).

## [2.0.1] - 2026-11-22

- Parallel downloads: split each movie into four byte-range fragments downloaded concurrently.
- Retry failed fragments individually instead of restarting the whole download.
- Show per-fragment download progress.
- Add `--version` flag.
- Security: update `url` to 2.5.9 (fixes RUSTSEC-2026-0592).

[2.0.4]: https://github.com/sunilsankar/einthusan-dl/compare/v2.0.3...v2.0.4
[2.0.3]: https://github.com/sunilsankar/einthusan-dl/compare/v2.0.2...v2.0.3
[2.0.2]: https://github.com/sunilsankar/einthusan-dl/compare/v2.0.1...v2.0.2
[2.0.1]: https://github.com/sunilsankar/einthusan-dl/compare/v2.0.0...v2.0.1
