use std::path::Path;

use mediadownloader_core::{
    build_download_section, build_format_selector, is_youtube_url, Options,
};

pub const BEFORE_DL_PREFIX: &str = "__MD_DL__:";

const DOWNLOAD_PROGRESS_TEMPLATE: &str = "download:__MD_PROGRESS__:%(progress.status)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.fragment_index)s|%(progress.fragment_count)s|%(info.format_id)s";
const POSTPROCESS_PROGRESS_TEMPLATE: &str =
    "postprocess:__MD_POST__:%(progress.status)s|%(progress.postprocessor)s";
const BEFORE_DL_PRINT_TEMPLATE: &str = "before_dl:__MD_DL__:%(id)s";

/// Formats the `--js-runtimes` value expected by `yt-dlp` (`deno:<path>` or `node:<path>`).
#[must_use]
pub fn js_runtime_arg(js_runtime: &Path) -> Option<String> {
    let stem = js_runtime.file_stem()?.to_str()?.to_ascii_lowercase();
    if stem == "deno" || stem == "node" {
        Some(format!("{stem}:{}", js_runtime.to_string_lossy()))
    } else {
        None
    }
}

/// Resolves the effective browser name for `--cookies-from-browser`.
///
/// When `cookies_from_browser` is `"auto"`, returns `Some("firefox")` ONLY for valid YouTube URLs.
#[must_use]
pub fn resolve_cookies_browser(cookies_from_browser: Option<&str>, url: &str) -> Option<String> {
    let browser = cookies_from_browser?.trim();
    if browser.is_empty() || browser.eq_ignore_ascii_case("none") {
        return None;
    }
    if browser.eq_ignore_ascii_case("auto") {
        if is_youtube_url(url) {
            Some("firefox".to_string())
        } else {
            None
        }
    } else {
        Some(browser.to_ascii_lowercase())
    }
}

/// Builds `yt-dlp` arguments for `probe` (`--dump-single-json`).
///
/// Always places `--` immediately before `url` to prevent option injection.
#[must_use]
pub fn build_probe_arguments(
    url: &str,
    cookies_from_browser: Option<&str>,
    js_runtime: Option<&Path>,
) -> Vec<String> {
    let mut args = vec![
        "--dump-single-json".to_string(),
        "--no-warnings".to_string(),
        "--no-playlist".to_string(),
        "--skip-download".to_string(),
    ];

    if let Some(rt) = js_runtime.and_then(js_runtime_arg) {
        args.push("--js-runtimes".to_string());
        args.push(rt);
    }

    if let Some(browser) = resolve_cookies_browser(cookies_from_browser, url) {
        args.push("--cookies-from-browser".to_string());
        args.push(browser);
    }

    args.push("--".to_string());
    args.push(url.to_string());
    args
}

/// Builds `yt-dlp` arguments for `download`.
///
/// Always places `--` immediately before `options.url` to prevent option injection.
#[must_use]
pub fn build_download_arguments(
    options: &Options,
    temp_dir: &Path,
    ffmpeg_path: &Path,
    js_runtime: Option<&Path>,
) -> Vec<String> {
    let output_template = temp_dir.join("%(title)s.%(ext)s");
    let mut args = vec![
        "--no-playlist".to_string(),
        "--newline".to_string(),
        "--progress".to_string(),
        "--progress-template".to_string(),
        DOWNLOAD_PROGRESS_TEMPLATE.to_string(),
        "--progress-template".to_string(),
        POSTPROCESS_PROGRESS_TEMPLATE.to_string(),
        "--print".to_string(),
        BEFORE_DL_PRINT_TEMPLATE.to_string(),
        "-f".to_string(),
        build_format_selector(&options.quality),
        "--merge-output-format".to_string(),
        options.format.clone(),
        "--ffmpeg-location".to_string(),
        ffmpeg_path.to_string_lossy().into_owned(),
        "-o".to_string(),
        output_template.to_string_lossy().into_owned(),
    ];

    if let Some(rt) = js_runtime.and_then(js_runtime_arg) {
        args.push("--js-runtimes".to_string());
        args.push(rt);
    }

    if let Some(browser) =
        resolve_cookies_browser(options.cookies_from_browser.as_deref(), &options.url)
    {
        args.push("--cookies-from-browser".to_string());
        args.push(browser);
    }

    if let Some(range) = options.time_range() {
        args.push("--download-sections".to_string());
        args.push(build_download_section(
            range.start_seconds,
            range.end_seconds,
        ));
        args.push("--force-keyframes-at-cuts".to_string());
    }

    args.push("--".to_string());
    args.push(options.url.clone());
    args
}

/// Builds `ffmpeg -i` arguments for probing media duration.
#[must_use]
pub fn build_ffmpeg_probe_arguments(file_path: &Path) -> Vec<String> {
    vec![
        "-hide_banner".to_string(),
        "-i".to_string(),
        file_path.to_string_lossy().into_owned(),
    ]
}

/// Builds `yt-dlp -U` arguments for updating `yt-dlp`.
#[must_use]
pub fn build_update_arguments() -> Vec<String> {
    vec!["-U".to_string()]
}

/// Parses elapsed seconds from an FFmpeg `-progress pipe:1` line (`out_time_us=...` or `out_time=HH:MM:SS.ffffff`).
#[must_use]
pub fn parse_ffmpeg_progress_seconds(line: &str) -> Option<f64> {
    let trimmed = line.trim();
    if let Some(raw_us) = trimmed
        .strip_prefix("out_time_us=")
        .or_else(|| trimmed.strip_prefix("out_time_ms="))
    {
        let us: i64 = raw_us.trim().parse().ok()?;
        if us < 0 {
            return None;
        }
        return Some(us as f64 / 1_000_000.0);
    }

    if let Some(raw_time) = trimmed.strip_prefix("out_time=") {
        let mut parts = raw_time.trim().split(':');
        let hours: u64 = parts.next()?.parse().ok()?;
        let minutes: u64 = parts.next()?.parse().ok()?;
        let seconds: f64 = parts.next()?.parse().ok()?;
        if parts.next().is_some() || !seconds.is_finite() || seconds < 0.0 {
            return None;
        }
        return Some((hours as f64) * 3600.0 + (minutes as f64) * 60.0 + seconds);
    }

    None
}
