use std::path::Path;

use crate::error::InstallError;

/// Windows Registry Run key for per-user session autostart.
pub const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Windows Registry value name for MediaDownloader.
pub const WINDOWS_RUN_VALUE: &str = "MediaDownloader";
/// Linux XDG autostart desktop entry filename.
pub const LINUX_DESKTOP_FILENAME: &str = "mediadownloader.desktop";
/// macOS LaunchAgent label.
pub const MACOS_PLIST_LABEL: &str = "com.mediadownloader.daemon";
/// macOS LaunchAgent plist filename.
pub const MACOS_PLIST_FILENAME: &str = "com.mediadownloader.daemon.plist";

/// Formats the Windows `Run` registry command line (`"<exe_path>" serve`).
#[must_use]
pub fn format_windows_run_command(exe_path: &Path) -> String {
    let raw = exe_path.to_string_lossy();
    let escaped = raw.replace('"', "\\\"");
    format!("\"{escaped}\" serve")
}

/// Escapes an argument for an XDG `.desktop` `Exec=` quoted string.
///
/// Per the FreeDesktop Desktop Entry Specification, `.desktop` string unescaping runs before
/// `Exec` double-quote unescaping:
/// - `\` is escaped as `\\\\`
/// - `"`, `` ` ``, and `$` are escaped with two backslashes (`\\"`, `` \\` ``, `\\$`)
/// - `%` is escaped as `%%`
/// - Newlines (`\n`, `\r`) are rejected to prevent desktop entry line injection.
pub fn escape_xdg_exec_arg(arg: &str) -> Result<String, InstallError> {
    if arg.contains(['\n', '\r']) {
        return Err(InstallError::Autostart {
            message: "Le chemin de l'exécutable ne peut pas contenir de saut de ligne.".to_string(),
        });
    }
    let mut out = String::with_capacity(arg.len() + 8);
    for ch in arg.chars() {
        match ch {
            '\\' => out.push_str(r"\\\\"),
            '"' | '`' | '$' => {
                out.push_str(r"\\");
                out.push(ch);
            }
            '%' => out.push_str("%%"),
            _ => out.push(ch),
        }
    }
    Ok(out)
}

/// Renders the Linux `~/.config/autostart/mediadownloader.desktop` file content.
pub fn render_linux_desktop_entry(exe_path: &Path) -> Result<String, InstallError> {
    let escaped_exe = escape_xdg_exec_arg(&exe_path.to_string_lossy())?;
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=MediaDownloader\n\
         Comment=Démon local MediaDownloader\n\
         Exec=\"{escaped_exe}\" serve\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n"
    ))
}

/// Escapes special XML characters for plist text nodes.
#[must_use]
pub fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Renders the macOS `~/Library/LaunchAgents/com.mediadownloader.daemon.plist` file content.
#[must_use]
pub fn render_macos_launch_agent_plist(exe_path: &Path) -> String {
    let escaped_exe = escape_xml(&exe_path.to_string_lossy());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
             <key>Label</key>\n\
             <string>{MACOS_PLIST_LABEL}</string>\n\
             <key>ProgramArguments</key>\n\
             <array>\n\
                 <string>{escaped_exe}</string>\n\
                 <string>serve</string>\n\
             </array>\n\
             <key>RunAtLoad</key>\n\
             <true/>\n\
             <key>KeepAlive</key>\n\
             <false/>\n\
         </dict>\n\
         </plist>\n"
    )
}

/// Abstraction over OS user-session autostart registration for deterministic testing.
pub trait AutostartBackend {
    /// Registers `exe_path serve` to start at user login and returns a description of the target.
    fn register(&self, exe_path: &Path) -> Result<String, InstallError>;

    /// Unregisters the user-session autostart entry.
    /// Returns `Ok(true)` if an entry was removed, or `Ok(false)` if none existed.
    fn unregister(&self) -> Result<bool, InstallError>;
}

/// Native OS autostart backend (Windows Registry `Run`, Linux XDG `.desktop`, macOS `LaunchAgents`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemAutostartBackend;

impl AutostartBackend for SystemAutostartBackend {
    fn register(&self, exe_path: &Path) -> Result<String, InstallError> {
        #[cfg(target_os = "windows")]
        {
            use std::process::Command;

            let command_value = format_windows_run_command(exe_path);
            let reg_exe = windows_reg_exe_path();
            let output = Command::new(&reg_exe)
                .args([
                    "add",
                    WINDOWS_RUN_KEY,
                    "/v",
                    WINDOWS_RUN_VALUE,
                    "/t",
                    "REG_SZ",
                    "/d",
                    &command_value,
                    "/f",
                ])
                .output()
                .map_err(|err| InstallError::Autostart {
                    message: format!("Impossible d'exécuter reg.exe : {err}"),
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(InstallError::Autostart {
                    message: format!("reg.exe a échoué : {}", stderr.trim()),
                });
            }

            Ok(format!("{WINDOWS_RUN_KEY}\\{WINDOWS_RUN_VALUE}"))
        }

        #[cfg(target_os = "linux")]
        {
            use std::fs;
            let path = linux_autostart_path()?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|source| InstallError::Io {
                    context: format!(
                        "Impossible de créer le dossier autostart {}",
                        parent.display()
                    ),
                    source,
                })?;
            }
            let content = render_linux_desktop_entry(exe_path)?;
            fs::write(&path, content).map_err(|source| InstallError::Io {
                context: format!("Impossible d'écrire l'entrée autostart {}", path.display()),
                source,
            })?;
            Ok(path.display().to_string())
        }

        #[cfg(target_os = "macos")]
        {
            use std::fs;
            let path = macos_launch_agent_path()?;
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|source| InstallError::Io {
                    context: format!(
                        "Impossible de créer le dossier LaunchAgents {}",
                        parent.display()
                    ),
                    source,
                })?;
            }
            let content = render_macos_launch_agent_plist(exe_path);
            fs::write(&path, content).map_err(|source| InstallError::Io {
                context: format!("Impossible d'écrire le fichier plist {}", path.display()),
                source,
            })?;
            Ok(path.display().to_string())
        }

        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        {
            let _ = exe_path;
            Err(InstallError::Autostart {
                message: "Le démarrage automatique n'est pas pris en charge sur ce système."
                    .to_string(),
            })
        }
    }

    fn unregister(&self) -> Result<bool, InstallError> {
        #[cfg(target_os = "windows")]
        {
            use std::process::Command;

            let reg_exe = windows_reg_exe_path();
            let query = Command::new(&reg_exe)
                .args(["query", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE])
                .output()
                .map_err(|err| InstallError::Autostart {
                    message: format!("Impossible d'exécuter reg.exe : {err}"),
                })?;

            if !query.status.success() {
                return Ok(false);
            }

            let output = Command::new(&reg_exe)
                .args(["delete", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE, "/f"])
                .output()
                .map_err(|err| InstallError::Autostart {
                    message: format!("Impossible d'exécuter reg.exe : {err}"),
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(InstallError::Autostart {
                    message: format!(
                        "Impossible de supprimer la clé de registre : {}",
                        stderr.trim()
                    ),
                });
            }

            Ok(true)
        }

        #[cfg(target_os = "linux")]
        {
            use std::fs;
            let path = linux_autostart_path()?;
            if !path.exists() {
                return Ok(false);
            }
            fs::remove_file(&path).map_err(|source| InstallError::Io {
                context: format!(
                    "Impossible de supprimer l'entrée autostart {}",
                    path.display()
                ),
                source,
            })?;
            Ok(true)
        }

        #[cfg(target_os = "macos")]
        {
            use std::fs;
            let path = macos_launch_agent_path()?;
            if !path.exists() {
                return Ok(false);
            }
            fs::remove_file(&path).map_err(|source| InstallError::Io {
                context: format!(
                    "Impossible de supprimer le fichier plist {}",
                    path.display()
                ),
                source,
            })?;
            Ok(true)
        }

        #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
        {
            Ok(false)
        }
    }
}

#[cfg(target_os = "windows")]
fn windows_reg_exe_path() -> std::path::PathBuf {
    let system_root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
    system_root.join("System32").join("reg.exe")
}

#[cfg(target_os = "linux")]
fn linux_autostart_path() -> Result<std::path::PathBuf, InstallError> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Ok(std::path::PathBuf::from(xdg)
            .join("autostart")
            .join(LINUX_DESKTOP_FILENAME));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(std::path::PathBuf::from(home)
            .join(".config")
            .join("autostart")
            .join(LINUX_DESKTOP_FILENAME));
    }
    Err(InstallError::Autostart {
        message: "Impossible de déterminer le dossier autostart ($HOME introuvable).".to_string(),
    })
}

#[cfg(target_os = "macos")]
fn macos_launch_agent_path() -> Result<std::path::PathBuf, InstallError> {
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(std::path::PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join(MACOS_PLIST_FILENAME));
    }
    Err(InstallError::Autostart {
        message: "Impossible de déterminer le dossier LaunchAgents ($HOME introuvable)."
            .to_string(),
    })
}
