use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const SUPPORTED_BROWSERS: &[&str] = &[
    "auto", "brave", "chrome", "chromium", "edge", "firefox", "opera", "vivaldi",
];

const YOUTUBE_DOMAINS: &[&str] = &["youtube.com", "youtu.be", "youtube-nocookie.com"];

/// Top-level CLI commands supported by MediaDownloader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Help,
    Doctor,
    Probe,
    Download,
    Update,
}

/// Validated clip time range (`0.0 <= start_seconds < end_seconds`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeRange {
    pub start_seconds: f64,
    pub end_seconds: f64,
}

impl TimeRange {
    /// Returns the clip duration in seconds (`end_seconds - start_seconds`).
    #[must_use]
    pub fn duration_seconds(self) -> f64 {
        self.end_seconds - self.start_seconds
    }
}

/// Parsed CLI options.
#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub command: Command,
    pub url: String,
    pub output_directory: Option<PathBuf>,
    pub quality: String,
    pub format: String,
    pub title: String,
    pub cookies_from_browser: Option<String>,
    pub max_size_mb: Option<f64>,
    pub start_time_seconds: Option<f64>,
    pub end_time_seconds: Option<f64>,
    pub yt_dlp: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub overwrite: bool,
    pub low_resources: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            command: Command::Help,
            url: String::new(),
            output_directory: None,
            quality: "best".to_string(),
            format: "mp4".to_string(),
            title: String::new(),
            cookies_from_browser: Some("auto".to_string()),
            max_size_mb: None,
            start_time_seconds: None,
            end_time_seconds: None,
            yt_dlp: None,
            ffmpeg: None,
            ffprobe: None,
            overwrite: false,
            low_resources: false,
        }
    }
}

impl Options {
    /// Returns the validated clip [`TimeRange`] when both `start_time_seconds` and `end_time_seconds` are set.
    #[must_use]
    pub fn time_range(&self) -> Option<TimeRange> {
        match (self.start_time_seconds, self.end_time_seconds) {
            (Some(start_seconds), Some(end_seconds)) => Some(TimeRange {
                start_seconds,
                end_seconds,
            }),
            _ => None,
        }
    }
}

fn split_http_authority(value: &str) -> Option<&str> {
    let rest = if value
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        &value[8..]
    } else if value
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        &value[7..]
    } else {
        return None;
    };

    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty()
        || authority
            .chars()
            .any(|c| c == '\\' || c.is_whitespace() || c.is_control())
    {
        return None;
    }

    Some(authority)
}

fn is_valid_ascii_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Returns `true` if `value` is an `http://` or `https://` URL (case-insensitive)
/// with a non-empty authority free of backslashes, whitespace, and control characters.
#[must_use]
pub fn is_supported_url(value: &str) -> bool {
    split_http_authority(value).is_some()
}

/// Returns `true` if `value` is an `http(s)` URL pointing to a valid YouTube host.
///
/// Accepts `youtube.com`, `youtu.be`, `youtube-nocookie.com` and their subdomains
/// (e.g., `www.youtube.com`, `m.youtube.com`, `music.youtube.com`, `www.youtu.be`,
/// `www.youtube-nocookie.com`) and rejects look-alike hosts (e.g. `notyoutube.com`,
/// `youtube.com.evil.com`) as well as malformed or smuggled authorities.
#[must_use]
pub fn is_youtube_url(value: &str) -> bool {
    let Some(authority) = split_http_authority(value) else {
        return false;
    };

    let host_and_port = match authority.rfind('@') {
        Some(at_idx) => &authority[at_idx + 1..],
        None => authority,
    };
    let host_raw = match host_and_port.split_once(':') {
        Some((h, port)) => {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            h
        }
        None => host_and_port,
    };

    let host = host_raw.to_ascii_lowercase();
    if !is_valid_ascii_hostname(&host) {
        return false;
    }

    YOUTUBE_DOMAINS.iter().any(|domain| {
        host == *domain
            || (host.len() > domain.len()
                && host.ends_with(domain)
                && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
    })
}

/// Validates an optional `(start_time, end_time)` pair.
///
/// Both bounds must be provided together (or both omitted), must be finite, and must satisfy
/// `0.0 <= start_time < end_time`. Returns French error messages for invalid inputs.
pub fn validate_time_range(
    start_time: Option<f64>,
    end_time: Option<f64>,
) -> Result<Option<TimeRange>, String> {
    match (start_time, end_time) {
        (None, None) => Ok(None),
        (Some(_), None) | (None, Some(_)) => Err(
            "Les options --start-time et --end-time doivent être fournies ensemble.".to_string(),
        ),
        (Some(start), Some(end)) => {
            if !start.is_finite() || start < 0.0 {
                return Err(
                    "Le début de la plage doit être un nombre fini supérieur ou égal à 0."
                        .to_string(),
                );
            }
            if !end.is_finite() || end < 0.0 {
                return Err(
                    "La fin de la plage doit être un nombre fini supérieur ou égal à 0."
                        .to_string(),
                );
            }
            if end <= start {
                return Err(
                    "La fin de la plage doit être strictement supérieure au début.".to_string(),
                );
            }
            Ok(Some(TimeRange {
                start_seconds: start,
                end_seconds: end,
            }))
        }
    }
}

/// Returns `true` if `value` is a supported browser name for `--cookies-from-browser`.
#[must_use]
pub fn is_supported_browser(value: &str) -> bool {
    SUPPORTED_BROWSERS.contains(&value)
}

/// Returns `true` if `value` is a valid resolution height (all ASCII digits).
#[must_use]
pub fn is_resolution(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

fn parse_positive_f64(value: &str) -> Option<f64> {
    let parsed = value.parse::<f64>().ok()?;
    if parsed.is_finite() && parsed > 0.0 {
        Some(parsed)
    } else {
        None
    }
}

fn parse_non_negative_f64(value: &str) -> Option<f64> {
    let parsed = value.parse::<f64>().ok()?;
    if parsed.is_finite() && parsed >= 0.0 {
        Some(parsed)
    } else {
        None
    }
}

/// Parses CLI arguments (excluding `argv[0]`) and validates all invariants.
pub fn parse_arguments(arguments: &[String]) -> Result<Options, String> {
    let mut result = Options::default();
    if arguments.is_empty()
        || arguments[0] == "help"
        || arguments[0] == "--help"
        || arguments[0] == "-h"
    {
        result.command = Command::Help;
        return Ok(result);
    }

    let command = arguments[0].to_ascii_lowercase();
    match command.as_str() {
        "doctor" => result.command = Command::Doctor,
        "probe" => result.command = Command::Probe,
        "download" => result.command = Command::Download,
        "update" => {
            if let Some(extra) = arguments.get(1) {
                return Err(format!("update n'accepte aucun argument : {extra}"));
            }
            return Ok(Options {
                command: Command::Update,
                ..Options::default()
            });
        }
        _ => return Err(format!("Commande inconnue : {}", arguments[0])),
    }

    let mut index = 1;
    while index < arguments.len() {
        let name = &arguments[index];
        match name.as_str() {
            "--overwrite" => {
                result.overwrite = true;
                index += 1;
                continue;
            }
            "--low-resources" => {
                result.low_resources = true;
                index += 1;
                continue;
            }
            _ => {}
        }

        if index + 1 >= arguments.len() {
            return Err(format!("Valeur manquante après {name}"));
        }
        let value = &arguments[index + 1];
        index += 2;

        match name.as_str() {
            "--url" => result.url = value.clone(),
            "--output" => result.output_directory = Some(PathBuf::from(value)),
            "--quality" => result.quality = value.to_ascii_lowercase(),
            "--format" => result.format = value.to_ascii_lowercase(),
            "--title" => result.title = value.clone(),
            "--start-time" => {
                let Some(parsed) = parse_non_negative_f64(value) else {
                    return Err(
                        "Le début de la plage doit être un nombre fini supérieur ou égal à 0."
                            .to_string(),
                    );
                };
                result.start_time_seconds = Some(parsed);
            }
            "--end-time" => {
                let Some(parsed) = parse_non_negative_f64(value) else {
                    return Err(
                        "La fin de la plage doit être un nombre fini supérieur ou égal à 0."
                            .to_string(),
                    );
                };
                result.end_time_seconds = Some(parsed);
            }
            "--cookies-from-browser" => {
                result.cookies_from_browser = Some(value.to_ascii_lowercase());
            }
            "--max-size-mb" => {
                let Some(parsed) = parse_positive_f64(value) else {
                    return Err(
                        "La taille maximale doit être un nombre strictement positif.".to_string(),
                    );
                };
                result.max_size_mb = Some(parsed);
            }
            "--yt-dlp" => result.yt_dlp = Some(PathBuf::from(value)),
            "--ffmpeg" => result.ffmpeg = Some(PathBuf::from(value)),
            "--ffprobe" => result.ffprobe = Some(PathBuf::from(value)),
            _ => return Err(format!("Option inconnue : {name}")),
        }
    }

    if matches!(result.command, Command::Probe | Command::Download) && result.url.is_empty() {
        return Err("L'option --url est obligatoire.".to_string());
    }
    if !result.url.is_empty() && !is_supported_url(&result.url) {
        return Err("Seules les URL HTTP et HTTPS sont acceptées.".to_string());
    }
    if result.quality != "best" && !is_resolution(&result.quality) {
        return Err("La qualité doit être best ou une hauteur telle que 720 ou 1080.".to_string());
    }
    if !matches!(result.format.as_str(), "mp4" | "mkv" | "webm") {
        return Err("Le format doit être mp4, mkv ou webm.".to_string());
    }
    if result.max_size_mb.is_some() && result.format != "mp4" {
        return Err("La limitation de taille produit actuellement un fichier MP4.".to_string());
    }
    if result.title.chars().count() > 180 {
        return Err("Le titre personnalisé est limité à 180 caractères.".to_string());
    }
    validate_time_range(result.start_time_seconds, result.end_time_seconds)?;
    if let Some(browser) = &result.cookies_from_browser {
        if !is_supported_browser(browser) {
            return Err("Navigateur non pris en charge pour l'authentification.".to_string());
        }
    }

    Ok(result)
}

/// Builds the `yt-dlp` `-f` format selector string for a given quality (`"best"` or height).
#[must_use]
pub fn build_format_selector(quality: &str) -> String {
    if quality == "best" {
        "bestvideo+bestaudio/best".to_string()
    } else {
        format!("bestvideo[height<={quality}]+bestaudio/best[height<={quality}]/best")
    }
}

/// Builds the `yt-dlp` `--download-sections` argument (`*<start>-<end>`).
#[must_use]
pub fn build_download_section(start_time_seconds: f64, end_time_seconds: f64) -> String {
    format!("*{start_time_seconds}-{end_time_seconds}")
}

/// Parses `Duration: HH:MM:SS.xx` from `ffmpeg -i` output and returns total seconds.
#[must_use]
pub fn parse_ffmpeg_duration(output: &str) -> Option<f64> {
    let key = "Duration:";
    let idx = output.find(key)?;
    let rest = output[idx + key.len()..].trim_start();
    let token_end = rest.find([',', ' ', '\r', '\n']).unwrap_or(rest.len());
    let token = &rest[..token_end];

    let mut parts = token.split(':');
    let hours: u64 = parts.next()?.parse().ok()?;
    let minutes: u64 = parts.next()?.parse().ok()?;
    let seconds: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }

    let total = (hours as f64) * 3600.0 + (minutes as f64) * 60.0 + seconds;
    if !total.is_finite() || total <= 0.0 {
        return None;
    }
    Some(total)
}

/// Translates common `yt-dlp` failure output into a concise French diagnostic message.
#[must_use]
pub fn summarize_download_failure(output: &str) -> String {
    let lower = output.to_lowercase();

    if lower.contains("could not copy") && lower.contains("cookie") {
        return "Impossible de lire les cookies du navigateur. Fermez complètement le navigateur sélectionné, puis réessayez.".to_string();
    }
    if lower.contains("failed to decrypt with dpapi")
        || ((lower.contains("decrypt") || lower.contains("dpapi")) && lower.contains("cookie"))
    {
        return "Windows n'a pas pu déchiffrer les cookies de ce navigateur Chromium. Utilisez de préférence Firefox connecté à YouTube, puis fermez-le avant de réessayer.".to_string();
    }
    if lower.contains("sign in to confirm your age") || lower.contains("confirm your age") {
        return "YouTube n'a pas reconnu une session autorisée pour cette vidéo. Vérifiez le navigateur sélectionné et l'âge du compte.".to_string();
    }
    if lower.contains("sign in to confirm you're not a bot")
        || lower.contains("sign in to confirm you\u{2019}re not a bot")
    {
        return "YouTube demande une session connectée valide. Sélectionnez le navigateur où YouTube est ouvert avec votre compte.".to_string();
    }
    if lower.contains("requested format is not available") {
        return "La qualité ou le format demandé n'est pas disponible pour cette vidéo. Essayez la qualité Best.".to_string();
    }
    if lower.contains("video unavailable") {
        return "Cette vidéo est indisponible pour le compte ou la région actuellement utilisés."
            .to_string();
    }
    if lower.contains("challenge solving failed") || lower.contains("page needs to be reloaded") {
        return "Le challenge JavaScript de YouTube n'a pas pu être résolu. Vérifiez qu'un runtime Node ou Deno récent est disponible.".to_string();
    }

    let mut last_error = String::new();
    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("ERROR:") {
            last_error = rest.trim_start_matches([' ', '\t']).to_string();
        }
    }

    if last_error.is_empty() {
        "yt-dlp n'a pas pu télécharger cette vidéo.".to_string()
    } else {
        last_error
    }
}

/// Resolves `requested` to an absolute path, creates the directory if missing, and verifies
/// write permissions with a temporary probe file that is always removed afterwards.
pub fn ensure_output_directory(requested: &Path) -> Result<PathBuf, std::io::Error> {
    let resolved = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        std::env::current_dir()?.join(requested)
    };

    fs::create_dir_all(&resolved)?;
    if !resolved.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "Le chemin cible n'est pas un dossier.",
        ));
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let probe = resolved.join(format!(
        ".mediadownloader-probe-{}-{nanos}",
        std::process::id()
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&probe)?;
        file.write_all(b"x")?;
        file.flush()?;
        Ok(())
    })();
    let _ = fs::remove_file(&probe);
    write_res?;

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn validates_supported_and_youtube_urls() {
        assert!(is_supported_url("https://www.youtube.com/watch?v=test"));
        assert!(is_supported_url("HTTP://example.test/video"));
        assert!(!is_supported_url("file:///C:/secret.mp4"));
        assert!(!is_supported_url("javascript:alert(1)"));
        assert!(!is_supported_url("ftp://example.test/video"));
        assert!(!is_supported_url("https://"));
        assert!(!is_supported_url(
            "https://evil.com\\@youtube.com/watch?v=1"
        ));
        assert!(!is_supported_url("https://youtube.com /watch?v=1"));
        assert!(!is_supported_url("https://youtube.com\t/watch?v=1"));
        assert!(!is_supported_url("https://youtube.com\x00/watch?v=1"));

        for valid in [
            "https://youtube.com/watch?v=test",
            "https://www.youtube.com/watch?v=test",
            "https://m.youtube.com/watch?v=test",
            "https://music.youtube.com/watch?v=test",
            "https://youtu.be/test",
            "https://www.youtu.be/test",
            "https://youtube-nocookie.com/embed/test",
            "https://www.youtube-nocookie.com/embed/test",
            "http://WWW.YOUTUBE.COM:443/watch?v=test",
        ] {
            assert!(is_youtube_url(valid), "expected YouTube URL: {valid}");
        }

        for invalid in [
            "https://notyoutube.com/watch?v=test",
            "https://youtube.com.evil.com/video",
            "https://evil-youtube.com/video",
            "https://youtu.be.evil.com/test",
            "file://youtube.com/watch?v=test",
            "youtube.com/watch?v=test",
            "https://evil.com\\@youtube.com/watch?v=1",
            "https://evil.com\\.youtube.com/watch?v=1",
            "https://.youtube.com/watch?v=1",
            "https://www..youtube.com/watch?v=1",
            "https://-www.youtube.com/watch?v=1",
            "https://www-.youtube.com/watch?v=1",
            "https://youtube.com:abc/watch?v=1",
            "https://youtube.com\n/watch?v=1",
        ] {
            assert!(
                !is_youtube_url(invalid),
                "expected non-YouTube URL: {invalid}"
            );
        }
    }

    #[test]
    fn validates_time_ranges() {
        assert_eq!(validate_time_range(None, None), Ok(None));
        assert_eq!(
            validate_time_range(Some(0.0), Some(30.0)),
            Ok(Some(TimeRange {
                start_seconds: 0.0,
                end_seconds: 30.0
            }))
        );
        assert!(validate_time_range(Some(10.0), None).is_err());
        assert!(validate_time_range(None, Some(10.0)).is_err());
        assert!(validate_time_range(Some(-1.0), Some(10.0)).is_err());
        assert!(validate_time_range(Some(10.0), Some(10.0)).is_err());
        assert!(validate_time_range(Some(20.0), Some(10.0)).is_err());
        assert!(validate_time_range(Some(f64::NAN), Some(10.0)).is_err());
        assert!(validate_time_range(Some(0.0), Some(f64::INFINITY)).is_err());
    }

    #[test]
    fn builds_format_selectors_and_download_sections() {
        assert_eq!(build_format_selector("best"), "bestvideo+bestaudio/best");
        assert_eq!(
            build_format_selector("2160"),
            "bestvideo[height<=2160]+bestaudio/best[height<=2160]/best"
        );
        assert_eq!(
            build_format_selector("1080"),
            "bestvideo[height<=1080]+bestaudio/best[height<=1080]/best"
        );
        assert_eq!(build_download_section(30.0, 95.5), "*30-95.5");
    }

    #[test]
    fn parses_ffmpeg_duration() {
        assert_eq!(
            parse_ffmpeg_duration("  Duration: 01:02:03.50, start: 0.000000, bitrate: 800 kb/s"),
            Some(3723.5)
        );
        assert_eq!(parse_ffmpeg_duration("  Duration: N/A, bitrate: N/A"), None);
        assert_eq!(
            parse_ffmpeg_duration("  Duration: 00:00:00.00, start: 0"),
            None
        );
        assert_eq!(parse_ffmpeg_duration("pas de durée"), None);
    }

    #[test]
    fn parses_cli_arguments_and_validates_constraints() {
        let parsed = parse_arguments(&args(&[
            "download",
            "--url",
            "https://example.test/v",
            "--quality",
            "720",
            "--max-size-mb",
            "20",
        ]))
        .unwrap();
        assert_eq!(parsed.command, Command::Download);
        assert_eq!(parsed.quality, "720");
        assert_eq!(parsed.max_size_mb, Some(20.0));
        assert_eq!(parsed.cookies_from_browser.as_deref(), Some("auto"));
        assert!(!parsed.low_resources);

        let low = parse_arguments(&args(&[
            "download",
            "--url",
            "https://example.test/v",
            "--low-resources",
        ]))
        .unwrap();
        assert!(low.low_resources);

        assert!(parse_arguments(&args(&["download", "--url", "file:///x"])).is_err());
        assert!(parse_arguments(&args(&["download", "--quality", "4k"])).is_err());
        assert!(parse_arguments(&args(&[
            "download",
            "--url",
            "https://example.test/v",
            "--cookies-from-browser",
            "inconnu"
        ]))
        .is_err());

        let range = parse_arguments(&args(&[
            "download",
            "--url",
            "https://example.test/v",
            "--start-time",
            "30",
            "--end-time",
            "95.5",
        ]))
        .unwrap();
        assert_eq!(
            range.time_range(),
            Some(TimeRange {
                start_seconds: 30.0,
                end_seconds: 95.5
            })
        );

        for invalid in ["NaN", "inf", "texte"] {
            assert!(parse_arguments(&args(&[
                "download",
                "--url",
                "https://example.test/v",
                "--start-time",
                invalid,
                "--end-time",
                "30"
            ]))
            .is_err());
        }

        assert_eq!(
            parse_arguments(&args(&["update"])).unwrap().command,
            Command::Update
        );
        assert!(parse_arguments(&args(&["update", "--x"])).is_err());
    }

    #[test]
    fn summarizes_download_failures_in_french() {
        assert_eq!(
            summarize_download_failure("ERROR: Could not copy Chrome cookie database"),
            "Impossible de lire les cookies du navigateur. Fermez complètement le navigateur sélectionné, puis réessayez."
        );
        assert_eq!(
            summarize_download_failure("ERROR: Sign in to confirm your age"),
            "YouTube n'a pas reconnu une session autorisée pour cette vidéo. Vérifiez le navigateur sélectionné et l'âge du compte."
        );
        assert_eq!(
            summarize_download_failure("ERROR: Failed to decrypt with DPAPI. See issue 10927"),
            "Windows n'a pas pu déchiffrer les cookies de ce navigateur Chromium. Utilisez de préférence Firefox connecté à YouTube, puis fermez-le avant de réessayer."
        );
        assert_eq!(
            summarize_download_failure("noise\nERROR: panne précise\n"),
            "panne précise"
        );
        assert_eq!(
            summarize_download_failure(
                "WARNING: n challenge solving failed\nERROR: The page needs to be reloaded"
            ),
            "Le challenge JavaScript de YouTube n'a pas pu être résolu. Vérifiez qu'un runtime Node ou Deno récent est disponible."
        );
    }

    #[test]
    fn ensures_output_directory_and_cleans_probe_file() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("md-out-{}-{nanos}", std::process::id()));
        let nested = base.join("a").join("b");

        let resolved = ensure_output_directory(&nested).unwrap();
        assert!(resolved.is_dir());

        let has_probe = fs::read_dir(&resolved)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".mediadownloader-probe-")
            });
        assert!(!has_probe);

        let file_path = base.join("f.txt");
        fs::write(&file_path, b"x").unwrap();
        assert!(ensure_output_directory(&file_path).is_err());
        assert!(ensure_output_directory(&file_path.join("sub")).is_err());

        let _ = fs::remove_dir_all(&base);
    }
}
