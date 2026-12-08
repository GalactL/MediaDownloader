use serde::{Deserialize, Serialize};

/// Standard CLI exit codes defined by the MediaDownloader protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum ExitCode {
    /// Operation succeeded.
    Ok = 0,
    /// Invalid CLI arguments or options.
    BadArgs = 2,
    /// Required external tool (`yt-dlp`, `ffmpeg`, etc.) is missing.
    MissingTool = 3,
    /// Download, probe, encode, or cancellation failure.
    Failure = 4,
}

impl ExitCode {
    pub const OK: i32 = Self::Ok as i32;
    pub const BAD_ARGS: i32 = Self::BadArgs as i32;
    pub const MISSING_TOOL: i32 = Self::MissingTool as i32;
    pub const FAILURE: i32 = Self::Failure as i32;

    /// Returns the numeric process exit code.
    #[must_use]
    pub const fn code(self) -> i32 {
        self as i32
    }
}

impl From<ExitCode> for i32 {
    fn from(value: ExitCode) -> Self {
        value.code()
    }
}

impl From<ExitCode> for std::process::ExitCode {
    fn from(value: ExitCode) -> Self {
        std::process::ExitCode::from(value.code() as u8)
    }
}

/// Discovery status of a single external tool reported by the `doctor` command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorTool {
    pub found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl DoctorTool {
    #[must_use]
    pub fn found(path: impl Into<String>) -> Self {
        Self {
            found: true,
            path: Some(path.into()),
        }
    }

    #[must_use]
    pub fn missing() -> Self {
        Self {
            found: false,
            path: None,
        }
    }
}

/// Set of external tools reported by the `doctor` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorTools {
    #[serde(rename = "yt-dlp")]
    pub yt_dlp: DoctorTool,
    pub ffmpeg: DoctorTool,
    #[serde(rename = "javascript-runtime")]
    pub javascript_runtime: DoctorTool,
}

/// Typed CLI protocol event serialized as a single-line JSON object on stdout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Event {
    Started {
        #[serde(rename = "outputDirectory")]
        output_directory: String,
    },
    Log {
        level: String,
        message: String,
    },
    Progress {
        stage: String,
        percent: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        pass: Option<u8>,
    },
    Phase {
        stage: String,
    },
    EncodingPlan {
        #[serde(rename = "durationSeconds")]
        duration_seconds: f64,
        #[serde(rename = "videoKbps")]
        video_kbps: u32,
        #[serde(rename = "audioKbps")]
        audio_kbps: u32,
    },
    Completed {
        path: String,
        bytes: u64,
    },
    Error {
        code: String,
        message: String,
    },
    Doctor {
        tools: DoctorTools,
    },
    Probe {
        data: serde_json::Value,
    },
}

impl Event {
    /// Creates a `Progress` event with `percent` clamped to `0.0..=100.0` and rounded to 1 decimal.
    #[must_use]
    pub fn progress(stage: impl Into<String>, percent: f64, pass: Option<u8>) -> Self {
        let clamped = if percent.is_finite() {
            (percent.clamp(0.0, 100.0) * 10.0).round() / 10.0
        } else {
            0.0
        };
        Self::Progress {
            stage: stage.into(),
            percent: clamped,
            pass,
        }
    }

    /// Serializes the event as a compact single-line JSON object with no trailing newline.
    pub fn to_json_line(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exit_codes_match_protocol() {
        assert_eq!(ExitCode::Ok.code(), 0);
        assert_eq!(ExitCode::BadArgs.code(), 2);
        assert_eq!(ExitCode::MissingTool.code(), 3);
        assert_eq!(ExitCode::Failure.code(), 4);
        assert_eq!(ExitCode::OK, 0);
        assert_eq!(ExitCode::BAD_ARGS, 2);
        assert_eq!(ExitCode::MISSING_TOOL, 3);
        assert_eq!(ExitCode::FAILURE, 4);
        assert_eq!(i32::from(ExitCode::MissingTool), 3);
    }

    #[test]
    fn events_serialize_as_single_line_protocol_json() {
        let started = Event::Started {
            output_directory: r"C:\Videos".to_string(),
        };
        let started_line = started.to_json_line().unwrap();
        assert!(!started_line.contains('\n'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&started_line).unwrap(),
            json!({"type": "started", "outputDirectory": r"C:\Videos"})
        );

        let log = Event::Log {
            level: "info".to_string(),
            message: "ligne 1\nligne 2".to_string(),
        };
        let log_line = log.to_json_line().unwrap();
        assert!(!log_line.contains('\n'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&log_line).unwrap(),
            json!({"type": "log", "level": "info", "message": "ligne 1\nligne 2"})
        );

        let progress_no_pass = Event::progress("download", 42.56, None);
        let progress_json: serde_json::Value =
            serde_json::from_str(&progress_no_pass.to_json_line().unwrap()).unwrap();
        assert_eq!(
            progress_json,
            json!({"type": "progress", "stage": "download", "percent": 42.6})
        );
        assert!(progress_json.get("pass").is_none());

        let progress_pass = Event::progress("encode", 120.0, Some(2));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&progress_pass.to_json_line().unwrap())
                .unwrap(),
            json!({"type": "progress", "stage": "encode", "percent": 100.0, "pass": 2})
        );

        let plan = Event::EncodingPlan {
            duration_seconds: 60.0,
            video_kbps: 2400,
            audio_kbps: 128,
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&plan.to_json_line().unwrap()).unwrap(),
            json!({"type": "encodingPlan", "durationSeconds": 60.0, "videoKbps": 2400, "audioKbps": 128})
        );

        let completed = Event::Completed {
            path: "/tmp/out.mp4".to_string(),
            bytes: 12345,
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&completed.to_json_line().unwrap()).unwrap(),
            json!({"type": "completed", "path": "/tmp/out.mp4", "bytes": 12345})
        );

        let err = Event::Error {
            code: "invalid_arguments".to_string(),
            message: "Option inconnue".to_string(),
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&err.to_json_line().unwrap()).unwrap(),
            json!({"type": "error", "code": "invalid_arguments", "message": "Option inconnue"})
        );

        let doctor = Event::Doctor {
            tools: DoctorTools {
                yt_dlp: DoctorTool::found("/usr/bin/yt-dlp"),
                ffmpeg: DoctorTool::missing(),
                javascript_runtime: DoctorTool::found("/usr/bin/deno"),
            },
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&doctor.to_json_line().unwrap()).unwrap(),
            json!({
                "type": "doctor",
                "tools": {
                    "yt-dlp": {"found": true, "path": "/usr/bin/yt-dlp"},
                    "ffmpeg": {"found": false},
                    "javascript-runtime": {"found": true, "path": "/usr/bin/deno"}
                }
            })
        );
    }
}
