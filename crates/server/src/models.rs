use std::path::PathBuf;

use mediadownloader_core::{
    is_resolution, is_supported_browser, is_supported_url, validate_time_range, Command,
    DoctorTools, Event, Options, DEFAULT_DISCORD_MAX_SIZE_MB,
};
use serde::{Deserialize, Serialize};

/// Standardized JSON error body returned by the HTTP daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

/// Top-level JSON error envelope (`{"error": {"code": "...", "message": "..."}}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: ErrorBody,
}

impl ErrorResponse {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: ErrorBody {
                code: code.into(),
                message: message.into(),
            },
        }
    }
}

/// Response body for `GET /health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

/// Response body for `GET /doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub ok: bool,
    pub tools: DoctorTools,
    pub logs: Vec<String>,
}

/// Request body for `POST /probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeRequest {
    pub url: String,
    #[serde(default)]
    pub cookies_from_browser: Option<String>,
}

impl ProbeRequest {
    /// Converts and validates this probe request into canonical [`Options`].
    pub fn to_options(&self) -> Result<Options, String> {
        let url = self.url.trim();
        if url.is_empty() {
            return Err("Le champ url est obligatoire.".to_string());
        }
        if !is_supported_url(url) {
            return Err("Seules les URL HTTP et HTTPS sont acceptées.".to_string());
        }

        let cookies_from_browser = match self.cookies_from_browser.as_deref() {
            Some(raw) => {
                let normalized = raw.trim().to_ascii_lowercase();
                if normalized.is_empty() {
                    None
                } else if !is_supported_browser(&normalized) {
                    return Err(
                        "Navigateur non pris en charge pour l'authentification.".to_string()
                    );
                } else {
                    Some(normalized)
                }
            }
            None => Some("auto".to_string()),
        };

        Ok(Options {
            command: Command::Probe,
            url: url.to_string(),
            cookies_from_browser,
            ..Options::default()
        })
    }
}

/// Request body for `POST /jobs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateJobRequest {
    pub url: String,
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub quality: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub max_size_mb: Option<f64>,
    #[serde(default)]
    pub discord: bool,
    #[serde(default)]
    pub start_time: Option<f64>,
    #[serde(default)]
    pub end_time: Option<f64>,
    #[serde(default)]
    pub cookies_from_browser: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub low_resources: bool,
}

impl CreateJobRequest {
    /// Converts and validates this download job request into canonical [`Options`].
    pub fn to_options(&self) -> Result<Options, String> {
        let url = self.url.trim();
        if url.is_empty() {
            return Err("Le champ url est obligatoire.".to_string());
        }
        if !is_supported_url(url) {
            return Err("Seules les URL HTTP et HTTPS sont acceptées.".to_string());
        }

        let quality = self
            .quality
            .as_deref()
            .map(|q| q.trim().to_ascii_lowercase())
            .filter(|q| !q.is_empty())
            .unwrap_or_else(|| "best".to_string());
        if quality != "best" && !is_resolution(&quality) {
            return Err(
                "La qualité doit être best ou une hauteur telle que 720 ou 1080.".to_string(),
            );
        }

        let format = self
            .format
            .as_deref()
            .map(|f| f.trim().to_ascii_lowercase())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "mp4".to_string());
        if !matches!(format.as_str(), "mp4" | "mkv" | "webm") {
            return Err("Le format doit être mp4, mkv ou webm.".to_string());
        }

        let max_size_mb = match self.max_size_mb {
            Some(size) => {
                if !size.is_finite() || size <= 0.0 {
                    return Err(
                        "La taille maximale doit être un nombre strictement positif.".to_string(),
                    );
                }
                Some(size)
            }
            None if self.discord => Some(DEFAULT_DISCORD_MAX_SIZE_MB),
            None => None,
        };

        if max_size_mb.is_some() && format != "mp4" {
            return Err("La limitation de taille produit actuellement un fichier MP4.".to_string());
        }

        let title = self
            .title
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if title.chars().count() > 180 {
            return Err("Le titre personnalisé est limité à 180 caractères.".to_string());
        }

        validate_time_range(self.start_time, self.end_time)?;

        let cookies_from_browser = match self.cookies_from_browser.as_deref() {
            Some(raw) => {
                let normalized = raw.trim().to_ascii_lowercase();
                if normalized.is_empty() {
                    None
                } else if !is_supported_browser(&normalized) {
                    return Err(
                        "Navigateur non pris en charge pour l'authentification.".to_string()
                    );
                } else {
                    Some(normalized)
                }
            }
            None => Some("auto".to_string()),
        };

        let output_directory = self
            .output_dir
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);

        Ok(Options {
            command: Command::Download,
            url: url.to_string(),
            output_directory,
            quality,
            format,
            title,
            cookies_from_browser,
            max_size_mb,
            start_time_seconds: self.start_time,
            end_time_seconds: self.end_time,
            yt_dlp: None,
            ffmpeg: None,
            ffprobe: None,
            overwrite: self.overwrite,
            low_resources: self.low_resources,
        })
    }
}

/// Response body for `POST /jobs` (`202 Accepted`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateJobResponse {
    pub job_id: String,
}

/// Response body for `DELETE /jobs/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelJobResponse {
    pub job_id: String,
    pub cancelled: bool,
}

/// WebSocket event frame wrapping a core protocol [`Event`] with its `jobId`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobEvent {
    pub job_id: String,
    #[serde(flatten)]
    pub event: Event,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn job_event_serializes_with_job_id_and_event_fields() {
        let frame = JobEvent {
            job_id: "job-123".to_string(),
            event: Event::progress("download", 55.2, None),
        };
        let value = serde_json::to_value(&frame).unwrap();
        assert_eq!(
            value,
            json!({
                "jobId": "job-123",
                "type": "progress",
                "stage": "download",
                "percent": 55.2
            })
        );
    }

    #[test]
    fn discord_flag_sets_20_mb_limit() {
        let req = CreateJobRequest {
            url: "https://example.com/v".to_string(),
            output_dir: None,
            quality: None,
            format: None,
            title: None,
            max_size_mb: None,
            discord: true,
            start_time: None,
            end_time: None,
            cookies_from_browser: None,
            overwrite: false,
            low_resources: false,
        };
        let opts = req.to_options().expect("discord request should validate");
        assert_eq!(opts.max_size_mb, Some(DEFAULT_DISCORD_MAX_SIZE_MB));
        assert_eq!(opts.format, "mp4");
    }

    #[test]
    fn rejects_invalid_url_and_time_range() {
        let bad_url = ProbeRequest {
            url: "file:///etc/passwd".to_string(),
            cookies_from_browser: None,
        };
        assert!(bad_url.to_options().is_err());

        let bad_range = CreateJobRequest {
            url: "https://example.com/v".to_string(),
            output_dir: None,
            quality: None,
            format: None,
            title: None,
            max_size_mb: None,
            discord: false,
            start_time: Some(20.0),
            end_time: Some(10.0),
            cookies_from_browser: None,
            overwrite: false,
            low_resources: false,
        };
        assert!(bad_range.to_options().is_err());
    }
}
