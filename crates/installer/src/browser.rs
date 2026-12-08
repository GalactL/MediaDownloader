use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::InstallError;

/// Default filename searched next to the MediaDownloader executable.
pub const DEFAULT_XPI_FILENAME: &str = "mediadownloader.xpi";

/// Resolved target for installing the Firefox extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XpiTarget {
    LocalFile(PathBuf),
    AmoUrl(String),
}

impl XpiTarget {
    #[must_use]
    pub fn display_value(&self) -> String {
        match self {
            Self::LocalFile(path) => path.display().to_string(),
            Self::AmoUrl(url) => url.clone(),
        }
    }
}

/// Outcome of the Firefox extension opening step during `install`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserOpenStatus {
    Opened { target: String },
    SkippedNoBrowser,
    SkippedNotFound,
    ManualFallback { target: String, note: String },
}

/// Resolves an explicit `--xpi` argument (local `.xpi` file or `https://` AMO URL)
/// or falls back to `mediadownloader.xpi` next to the executable.
pub fn resolve_xpi_target(
    explicit: Option<&str>,
    exe_dir: Option<&Path>,
) -> Result<Option<XpiTarget>, InstallError> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        if raw.starts_with("https://") {
            return Ok(Some(XpiTarget::AmoUrl(raw.to_string())));
        }
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Ok(Some(XpiTarget::LocalFile(path)));
        }
        return Err(InstallError::MissingXpi { path });
    }

    if let Some(dir) = exe_dir {
        let candidate = dir.join(DEFAULT_XPI_FILENAME);
        if candidate.is_file() {
            return Ok(Some(XpiTarget::LocalFile(candidate)));
        }
    }

    Ok(None)
}

/// Abstraction over launching Firefox / OS browser for unit testing.
pub trait BrowserLauncher {
    fn open_xpi(&self, target: &XpiTarget) -> Result<BrowserOpenStatus, InstallError>;
}

/// Default launcher that opens `.xpi` files or AMO URLs directly in Firefox without invoking a shell.
#[derive(Debug, Default, Clone, Copy)]
pub struct FirefoxLauncher;

impl BrowserLauncher for FirefoxLauncher {
    fn open_xpi(&self, target: &XpiTarget) -> Result<BrowserOpenStatus, InstallError> {
        let display = target.display_value();

        #[cfg(target_os = "windows")]
        {
            if let Some(firefox) = find_windows_firefox() {
                let spawn_result = Command::new(&firefox)
                    .arg(&display)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                if spawn_result.is_ok() {
                    return Ok(BrowserOpenStatus::Opened { target: display });
                }
            }
            Ok(BrowserOpenStatus::ManualFallback {
                target: display.clone(),
                note: format!(
                    "Firefox n'a pas pu être lancé automatiquement. Ouvrez ou glissez {display} dans Firefox."
                ),
            })
        }

        #[cfg(target_os = "macos")]
        {
            let firefox_try = Command::new("open")
                .args(["-a", "Firefox", &display])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if firefox_try.is_ok() {
                return Ok(BrowserOpenStatus::Opened { target: display });
            }
            let generic_try = Command::new("open")
                .arg(&display)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if generic_try.is_ok() {
                return Ok(BrowserOpenStatus::Opened { target: display });
            }
            Ok(BrowserOpenStatus::ManualFallback {
                target: display.clone(),
                note: format!(
                    "Impossible d'ouvrir Firefox automatiquement. Ouvrez {display} manuellement dans Firefox."
                ),
            })
        }

        #[cfg(target_os = "linux")]
        {
            let firefox_try = Command::new("firefox")
                .arg(&display)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if firefox_try.is_ok() {
                return Ok(BrowserOpenStatus::Opened { target: display });
            }
            let xdg_try = Command::new("xdg-open")
                .arg(&display)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            if xdg_try.is_ok() {
                return Ok(BrowserOpenStatus::Opened { target: display });
            }
            Ok(BrowserOpenStatus::ManualFallback {
                target: display.clone(),
                note: format!(
                    "Firefox est introuvable dans le PATH. Ouvrez {display} manuellement dans Firefox."
                ),
            })
        }

        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        {
            Ok(BrowserOpenStatus::ManualFallback {
                target: display.clone(),
                note: format!("Ouvrez {display} manuellement dans Firefox."),
            })
        }
    }
}

#[cfg(target_os = "windows")]
fn find_windows_firefox() -> Option<PathBuf> {
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("firefox.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = std::env::var_os(env_key).filter(|v| !v.is_empty()) {
            let candidate = PathBuf::from(base)
                .join("Mozilla Firefox")
                .join("firefox.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}
