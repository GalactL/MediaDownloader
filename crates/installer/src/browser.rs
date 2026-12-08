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
            return Ok(Some(XpiTarget::LocalFile(absolutize_local_path(path)?)));
        }
        return Err(InstallError::MissingXpi { path });
    }

    if let Some(dir) = exe_dir {
        let candidate = dir.join(DEFAULT_XPI_FILENAME);
        if candidate.is_file() {
            return Ok(Some(XpiTarget::LocalFile(absolutize_local_path(
                candidate,
            )?)));
        }
    }

    Ok(None)
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(rest);
            }
        }
    }
    path
}

fn absolutize_local_path_with_base(path: PathBuf, base_dir: &Path) -> PathBuf {
    match std::fs::canonicalize(&path) {
        Ok(canonical) => strip_windows_verbatim_prefix(canonical),
        Err(_) if path.is_absolute() => path,
        Err(_) => base_dir.join(path),
    }
}

fn absolutize_local_path(path: PathBuf) -> Result<PathBuf, InstallError> {
    if let Ok(canonical) = std::fs::canonicalize(&path) {
        return Ok(strip_windows_verbatim_prefix(canonical));
    }
    if path.is_absolute() {
        return Ok(path);
    }
    let cwd = std::env::current_dir().map_err(|source| InstallError::Io {
        context: format!(
            "Impossible de résoudre le chemin absolu de {}",
            path.display()
        ),
        source,
    })?;
    Ok(absolutize_local_path_with_base(path, &cwd))
}

fn browser_launch_arg(target: &XpiTarget) -> Result<String, InstallError> {
    let arg = match target {
        XpiTarget::LocalFile(path) => absolutize_local_path(path.clone())?
            .to_string_lossy()
            .into_owned(),
        XpiTarget::AmoUrl(url) => url.clone(),
    };
    if arg.starts_with('-') {
        return Err(InstallError::MissingXpi {
            path: PathBuf::from(arg),
        });
    }
    Ok(arg)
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
        let display = browser_launch_arg(target)?;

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
    for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(env_key).filter(|v| !v.is_empty()) {
            let candidate = PathBuf::from(base)
                .join("Mozilla Firefox")
                .join("firefox.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env).filter(|d| !d.as_os_str().is_empty()) {
            let candidate = dir.join("firefox.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mediadownloader-browser-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn absolutizes_xpi_path_and_prevents_leading_dash_option_injection() {
        let root = unique_test_dir("xpi-abs");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let dash_xpi = root.join("-malicious.xpi");
        fs::write(&dash_xpi, b"xpi").unwrap();

        // Non-canonical path with `..` pointing to a `-`-prefixed filename
        let non_canonical = sub.join("..").join("-malicious.xpi");
        let resolved = resolve_xpi_target(Some(non_canonical.to_str().unwrap()), None)
            .unwrap()
            .expect("should resolve local xpi");

        match &resolved {
            XpiTarget::LocalFile(path) => {
                assert!(path.is_absolute(), "resolved XPI path must be absolute");
                let arg = browser_launch_arg(&resolved).unwrap();
                assert!(
                    !arg.starts_with('-'),
                    "launch arg must never start with '-': {arg}"
                );
                assert!(arg.ends_with("-malicious.xpi"));
            }
            XpiTarget::AmoUrl(_) => panic!("expected LocalFile"),
        }

        // Relative `-`-prefixed path passed directly to `browser_launch_arg` is also absolutized
        let direct_arg =
            browser_launch_arg(&XpiTarget::LocalFile(PathBuf::from("-flag.xpi"))).unwrap();
        assert!(
            Path::new(&direct_arg).is_absolute(),
            "relative XPI path must be absolutized before launch: {direct_arg}"
        );
        assert!(
            !direct_arg.starts_with('-'),
            "absolutized arg must not start with '-': {direct_arg}"
        );

        // Synthetic `-`-prefixed URL is rejected
        assert!(browser_launch_arg(&XpiTarget::AmoUrl("-headless".to_string())).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
