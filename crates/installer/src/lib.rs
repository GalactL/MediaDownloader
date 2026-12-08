pub mod archive;
pub mod autostart;
pub mod browser;
pub mod catalog;
pub mod error;
pub mod fetcher;

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use mediadownloader_core::{default_app_data_bin_dir, resolve_tool, ToolLookupContext};
use mediadownloader_server::{default_token_path, load_or_create_token};

pub use archive::{
    extract_from_tar_xz, extract_from_zip, set_executable_permissions, validate_archive_entry_path,
};
pub use autostart::{
    escape_xdg_exec_arg, escape_xml, format_windows_run_command, render_linux_desktop_entry,
    render_macos_launch_agent_plist, AutostartBackend, SystemAutostartBackend,
    LINUX_DESKTOP_FILENAME, MACOS_PLIST_FILENAME, MACOS_PLIST_LABEL, WINDOWS_RUN_KEY,
    WINDOWS_RUN_VALUE,
};
pub use browser::{
    resolve_xpi_target, BrowserLauncher, BrowserOpenStatus, FirefoxLauncher, XpiTarget,
    DEFAULT_XPI_FILENAME,
};
pub use catalog::{
    parse_sha256_checksum, release_spec, ArchiveFormat, ChecksumSource, ManagedTool, Platform,
    ToolReleaseSpec,
};
pub use error::InstallError;
pub use fetcher::{
    compute_bytes_sha256, compute_file_sha256, resolve_redirect_location, validate_https_url,
    HttpFetcher, UreqHttpFetcher,
};

/// Options configuring the `install` workflow.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// Optional explicit `.xpi` file path or AMO `https://` URL.
    pub xpi: Option<String>,
    /// Skip opening Firefox / OS browser even if an `.xpi` is available.
    pub no_browser: bool,
    /// Lookup context used to detect already-installed tools.
    pub lookup_context: ToolLookupContext,
    /// Destination `bin/` directory for newly downloaded tools.
    pub app_data_bin_dir: PathBuf,
    /// Path to the executable registered for autostart (`<exe> serve`).
    pub current_exe: PathBuf,
    /// Path where the 256-bit Bearer token is stored/created.
    pub token_path: PathBuf,
    /// Target platform for release URL selection.
    pub platform: Platform,
    /// Optional `PATH` value override for deterministic tool detection in tests.
    pub path_env: Option<OsString>,
    /// Whether to honor `MEDIADOWNLOADER_*` env overrides when detecting tools.
    pub honor_tool_env_vars: bool,
}

impl InstallOptions {
    /// Builds default production [`InstallOptions`] from the current process environment.
    pub fn from_current_env(xpi: Option<String>, no_browser: bool) -> Result<Self, InstallError> {
        let current_exe = std::env::current_exe().map_err(|source| InstallError::Io {
            context: "Impossible de localiser l'exécutable courant mediadownloader".to_string(),
            source,
        })?;
        let exe_dir = current_exe.parent().map(PathBuf::from);
        let app_data_bin_dir = default_app_data_bin_dir().ok_or(InstallError::MissingAppDataDir)?;
        let token_path = default_token_path().map_err(|source| InstallError::Token { source })?;
        let platform = Platform::current()?;

        let lookup_context = ToolLookupContext {
            exe_dir,
            project_dir: None,
            app_data_bin_dir: Some(app_data_bin_dir.clone()),
        };

        Ok(Self {
            xpi,
            no_browser,
            lookup_context,
            app_data_bin_dir,
            current_exe,
            token_path,
            platform,
            path_env: std::env::var_os("PATH"),
            honor_tool_env_vars: true,
        })
    }
}

/// Installation outcome for a single managed tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolInstallOutcome {
    /// Tool was already present on the system; download was skipped.
    AlreadyInstalled { tool: ManagedTool, path: PathBuf },
    /// Tool was downloaded, SHA-256 verified, and installed into `app_data_bin_dir`.
    Installed { tool: ManagedTool, path: PathBuf },
}

/// Summary returned after a successful `install` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub tools: Vec<ToolInstallOutcome>,
    pub token_path: PathBuf,
    pub autostart_target: String,
    pub browser_status: BrowserOpenStatus,
}

/// Summary returned after an `uninstall` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    pub autostart_removed: bool,
}

/// Runs the full `install` workflow using production network, autostart, and browser backends.
pub fn install(
    options: &InstallOptions,
    on_progress: &mut dyn FnMut(&str),
) -> Result<InstallReport, InstallError> {
    let fetcher = UreqHttpFetcher::new();
    let autostart = SystemAutostartBackend;
    let browser = FirefoxLauncher;
    install_with_deps(options, &fetcher, &autostart, &browser, on_progress)
}

/// Runs the `install` workflow with injectable dependencies for deterministic unit testing.
pub fn install_with_deps(
    options: &InstallOptions,
    fetcher: &dyn HttpFetcher,
    autostart: &dyn AutostartBackend,
    browser: &dyn BrowserLauncher,
    on_progress: &mut dyn FnMut(&str),
) -> Result<InstallReport, InstallError> {
    let local_dirs = options.lookup_context.local_search_dirs();
    let mut outcomes = Vec::with_capacity(ManagedTool::ALL.len());

    for tool in ManagedTool::ALL {
        let exe_name = tool.executable_name(options.platform);
        let env_override = if options.honor_tool_env_vars {
            tool.env_var().and_then(std::env::var_os).map(PathBuf::from)
        } else {
            None
        };

        if let Some(existing) = resolve_tool(
            None,
            env_override.as_deref(),
            &[exe_name],
            &local_dirs,
            options.path_env.as_deref(),
        ) {
            on_progress(&format!(
                "Outil {} déjà présent : {} (téléchargement ignoré).",
                tool.display_name(),
                existing.display()
            ));
            outcomes.push(ToolInstallOutcome::AlreadyInstalled {
                tool,
                path: existing,
            });
            continue;
        }

        let spec = release_spec(tool, options.platform);
        on_progress(&format!(
            "Téléchargement et vérification SHA-256 de {}…",
            tool.display_name()
        ));
        let installed_path = download_verify_and_install_tool(
            &spec,
            options.platform,
            &options.app_data_bin_dir,
            fetcher,
        )?;
        on_progress(&format!(
            "Outil {} installé dans {}.",
            tool.display_name(),
            installed_path.display()
        ));
        outcomes.push(ToolInstallOutcome::Installed {
            tool,
            path: installed_path,
        });
    }

    on_progress("Vérification du jeton d'authentification local…");
    let _token = load_or_create_token(&options.token_path)
        .map_err(|source| InstallError::Token { source })?;

    on_progress("Enregistrement du démarrage automatique de la session…");
    let autostart_target = autostart.register(&options.current_exe)?;

    let browser_status = if options.no_browser {
        on_progress("Ouverture de Firefox ignorée (--no-browser).");
        BrowserOpenStatus::SkippedNoBrowser
    } else {
        match resolve_xpi_target(
            options.xpi.as_deref(),
            options.lookup_context.exe_dir.as_deref(),
        )? {
            Some(target) => {
                on_progress(&format!(
                    "Ouverture de l'extension Firefox ({})…",
                    target.display_value()
                ));
                browser.open_xpi(&target)?
            }
            None => {
                on_progress(
                    "Extension mediadownloader.xpi introuvable à côté de l'exécutable ; étape Firefox ignorée.",
                );
                BrowserOpenStatus::SkippedNotFound
            }
        }
    };

    Ok(InstallReport {
        tools: outcomes,
        token_path: options.token_path.clone(),
        autostart_target,
        browser_status,
    })
}

/// Runs `uninstall` using the native OS autostart backend.
pub fn uninstall() -> Result<UninstallReport, InstallError> {
    uninstall_with_backend(&SystemAutostartBackend)
}

/// Runs `uninstall` with an injectable [`AutostartBackend`].
pub fn uninstall_with_backend(
    autostart: &dyn AutostartBackend,
) -> Result<UninstallReport, InstallError> {
    let autostart_removed = autostart.unregister()?;
    Ok(UninstallReport { autostart_removed })
}

/// Downloads a single tool to a temporary file, strictly verifies its SHA-256 checksum,
/// deletes the temporary file on any mismatch or error, and installs the verified binary.
pub fn download_verify_and_install_tool(
    spec: &ToolReleaseSpec,
    platform: Platform,
    dest_bin_dir: &Path,
    fetcher: &dyn HttpFetcher,
) -> Result<PathBuf, InstallError> {
    validate_https_url(spec.download_url)?;

    let (resolved_download_url, resolved_checksum_url) = match spec.checksum_source {
        ChecksumSource::StaticUrl(checksum_url) => {
            validate_https_url(checksum_url)?;
            (spec.download_url.to_string(), checksum_url.to_string())
        }
        ChecksumSource::RedirectedDownloadSuffix {
            allowed_redirect_prefix,
            suffix,
        } => {
            let target = fetcher.resolve_redirect(spec.download_url)?;
            validate_https_url(&target)?;
            if !target.starts_with(allowed_redirect_prefix)
                || target.contains('?')
                || target.contains('#')
            {
                return Err(InstallError::Network {
                    url: spec.download_url.to_string(),
                    message: format!(
                        "Redirection inattendue hors du préfixe autorisé ({allowed_redirect_prefix}) : {target}"
                    ),
                });
            }
            let checksum_url = format!("{target}{suffix}");
            (target, checksum_url)
        }
    };

    let checksum_doc = fetcher.get_text(&resolved_checksum_url)?;
    let expected_sha256 = parse_sha256_checksum(&checksum_doc, spec.tool, spec.asset_name)?;

    fs::create_dir_all(dest_bin_dir).map_err(|source| InstallError::Io {
        context: format!(
            "Impossible de créer le dossier d'installation {}",
            dest_bin_dir.display()
        ),
        source,
    })?;

    let tmp_path = unique_temp_file_path(dest_bin_dir, spec.tool.display_name());
    let result = (|| -> Result<PathBuf, InstallError> {
        fetcher.download_to_file(&resolved_download_url, &tmp_path)?;

        let actual_sha256 = compute_file_sha256(&tmp_path)?;
        if actual_sha256 != expected_sha256 {
            return Err(InstallError::ChecksumMismatch {
                tool: spec.tool.display_name(),
                expected: expected_sha256,
                actual: actual_sha256,
            });
        }

        let required_binary = spec.tool.executable_name(platform);
        let optional_binaries = spec.tool.companion_executables(platform);

        match spec.format {
            ArchiveFormat::DirectBinary => {
                set_executable_permissions(&tmp_path)?;
                let final_path = dest_bin_dir.join(required_binary);
                archive::replace_file(&tmp_path, &final_path)?;
                Ok(final_path)
            }
            ArchiveFormat::Zip => extract_from_zip(
                &tmp_path,
                spec.tool.display_name(),
                required_binary,
                optional_binaries,
                dest_bin_dir,
            ),
            ArchiveFormat::TarXz => extract_from_tar_xz(
                &tmp_path,
                spec.tool.display_name(),
                required_binary,
                optional_binaries,
                dest_bin_dir,
            ),
        }
    })();

    // Always clean up the temporary download file if it still exists (on error or after extraction).
    if tmp_path.exists() {
        let _ = fs::remove_file(&tmp_path);
    }

    result
}

fn unique_temp_file_path(dir: &Path, tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(
        ".{tag}.download-{}-{nanos}.tmp",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mediadownloader-installer-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    fn build_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    struct MockFetcher {
        texts: HashMap<String, String>,
        binaries: HashMap<String, Vec<u8>>,
        redirects: HashMap<String, String>,
        download_calls: AtomicUsize,
        text_calls: AtomicUsize,
    }

    impl MockFetcher {
        fn new() -> Self {
            Self {
                texts: HashMap::new(),
                binaries: HashMap::new(),
                redirects: HashMap::new(),
                download_calls: AtomicUsize::new(0),
                text_calls: AtomicUsize::new(0),
            }
        }

        fn with_text(mut self, url: &str, body: String) -> Self {
            self.texts.insert(url.to_string(), body);
            self
        }

        fn with_binary(mut self, url: &str, bytes: Vec<u8>) -> Self {
            self.binaries.insert(url.to_string(), bytes);
            self
        }

        fn with_redirect(mut self, url: &str, target: &str) -> Self {
            self.redirects.insert(url.to_string(), target.to_string());
            self
        }

        fn download_count(&self) -> usize {
            self.download_calls.load(Ordering::SeqCst)
        }
    }

    impl HttpFetcher for MockFetcher {
        fn get_text(&self, url: &str) -> Result<String, InstallError> {
            validate_https_url(url)?;
            self.text_calls.fetch_add(1, Ordering::SeqCst);
            self.texts
                .get(url)
                .cloned()
                .ok_or_else(|| InstallError::Network {
                    url: url.to_string(),
                    message: "404 mock".to_string(),
                })
        }

        fn download_to_file(&self, url: &str, dest: &Path) -> Result<(), InstallError> {
            validate_https_url(url)?;
            self.download_calls.fetch_add(1, Ordering::SeqCst);
            let bytes = self
                .binaries
                .get(url)
                .ok_or_else(|| InstallError::Network {
                    url: url.to_string(),
                    message: "404 mock".to_string(),
                })?;
            fs::write(dest, bytes).map_err(|source| InstallError::Io {
                context: "mock write".to_string(),
                source,
            })
        }

        fn resolve_redirect(&self, url: &str) -> Result<String, InstallError> {
            validate_https_url(url)?;
            let target = self
                .redirects
                .get(url)
                .ok_or_else(|| InstallError::Network {
                    url: url.to_string(),
                    message: "no redirect mock".to_string(),
                })?;
            resolve_redirect_location(url, target)
        }
    }

    fn static_checksum_url(spec: &ToolReleaseSpec) -> &'static str {
        match spec.checksum_source {
            ChecksumSource::StaticUrl(url) => url,
            ChecksumSource::RedirectedDownloadSuffix { .. } => {
                panic!("expected static checksum URL for {:?}", spec.tool)
            }
        }
    }

    struct MockAutostart {
        registered: Mutex<Option<PathBuf>>,
    }

    impl MockAutostart {
        fn new() -> Self {
            Self {
                registered: Mutex::new(None),
            }
        }
    }

    impl AutostartBackend for MockAutostart {
        fn register(&self, exe_path: &Path) -> Result<String, InstallError> {
            *self.registered.lock().unwrap() = Some(exe_path.to_path_buf());
            Ok("mock-autostart".to_string())
        }

        fn unregister(&self) -> Result<bool, InstallError> {
            Ok(self.registered.lock().unwrap().take().is_some())
        }
    }

    struct MockBrowser {
        opened: Mutex<Vec<XpiTarget>>,
    }

    impl MockBrowser {
        fn new() -> Self {
            Self {
                opened: Mutex::new(Vec::new()),
            }
        }
    }

    impl BrowserLauncher for MockBrowser {
        fn open_xpi(&self, target: &XpiTarget) -> Result<BrowserOpenStatus, InstallError> {
            self.opened.lock().unwrap().push(target.clone());
            Ok(BrowserOpenStatus::Opened {
                target: target.display_value(),
            })
        }
    }

    #[test]
    fn skips_already_installed_tools_with_zero_downloads() {
        let root = unique_test_dir("skip-present");
        let app_bin = root.join("appdata-bin");
        let path_dir = root.join("path-bin");
        fs::create_dir_all(&app_bin).unwrap();
        fs::create_dir_all(&path_dir).unwrap();

        let platform = Platform::WindowsX64;
        // Put yt-dlp and ffmpeg in app-data bin, and deno in PATH.
        fs::write(app_bin.join("yt-dlp.exe"), b"existing-ytdlp").unwrap();
        fs::write(app_bin.join("ffmpeg.exe"), b"existing-ffmpeg").unwrap();
        fs::write(path_dir.join("deno.exe"), b"existing-deno").unwrap();

        let options = InstallOptions {
            xpi: None,
            no_browser: true,
            lookup_context: ToolLookupContext {
                exe_dir: Some(root.clone()),
                project_dir: None,
                app_data_bin_dir: Some(app_bin.clone()),
            },
            app_data_bin_dir: app_bin.clone(),
            current_exe: root.join("mediadownloader.exe"),
            token_path: root.join("config").join("token"),
            platform,
            path_env: Some(std::env::join_paths([&path_dir]).unwrap()),
            honor_tool_env_vars: false,
        };

        let fetcher = MockFetcher::new();
        let autostart = MockAutostart::new();
        let browser = MockBrowser::new();
        let mut logs = Vec::new();

        let report = install_with_deps(&options, &fetcher, &autostart, &browser, &mut |msg| {
            logs.push(msg.to_string())
        })
        .expect("install should succeed when all tools exist");

        assert_eq!(fetcher.download_count(), 0);
        assert_eq!(report.tools.len(), 3);
        assert!(report
            .tools
            .iter()
            .all(|o| matches!(o, ToolInstallOutcome::AlreadyInstalled { .. })));
        assert!(options.token_path.is_file());
        assert_eq!(report.browser_status, BrowserOpenStatus::SkippedNoBrowser);

        let uninstall_report = uninstall_with_backend(&autostart).unwrap();
        assert!(uninstall_report.autostart_removed);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn downloads_verifies_sha256_and_installs_missing_tools() {
        let root = unique_test_dir("install-valid");
        let app_bin = root.join("appdata-bin");
        fs::create_dir_all(&root).unwrap();

        let platform = Platform::WindowsX64;
        let ytdlp_spec = release_spec(ManagedTool::YtDlp, platform);
        let ffmpeg_spec = release_spec(ManagedTool::Ffmpeg, platform);
        let deno_spec = release_spec(ManagedTool::Deno, platform);

        let ytdlp_bytes = b"fake-yt-dlp-binary".to_vec();
        let ytdlp_hash = compute_bytes_sha256(&ytdlp_bytes);
        let ytdlp_sums = format!(
            "0000000000000000000000000000000000000000000000000000000000000000  yt-dlp_linux\n\
             {ytdlp_hash}  yt-dlp.exe\n"
        );

        let ffmpeg_zip = build_zip_bytes(&[
            ("ffmpeg-7.1/bin/ffmpeg.exe", b"fake-ffmpeg-binary"),
            ("ffmpeg-7.1/bin/ffprobe.exe", b"fake-ffprobe-binary"),
        ]);
        let ffmpeg_hash = compute_bytes_sha256(&ffmpeg_zip);

        let deno_zip = build_zip_bytes(&[("deno.exe", b"fake-deno-binary")]);
        let deno_hash = compute_bytes_sha256(&deno_zip);
        let deno_sum_ps = format!(
            "Algorithm : SHA256\nHash      : {}\n",
            deno_hash.to_uppercase()
        );

        let fetcher = MockFetcher::new()
            .with_text(static_checksum_url(&ytdlp_spec), ytdlp_sums)
            .with_binary(ytdlp_spec.download_url, ytdlp_bytes.clone())
            .with_text(static_checksum_url(&ffmpeg_spec), ffmpeg_hash)
            .with_binary(ffmpeg_spec.download_url, ffmpeg_zip)
            .with_text(static_checksum_url(&deno_spec), deno_sum_ps)
            .with_binary(deno_spec.download_url, deno_zip);

        let xpi_file = root.join("mediadownloader.xpi");
        fs::write(&xpi_file, b"xpi").unwrap();

        let options = InstallOptions {
            xpi: None,
            no_browser: false,
            lookup_context: ToolLookupContext {
                exe_dir: Some(root.clone()),
                project_dir: None,
                app_data_bin_dir: Some(app_bin.clone()),
            },
            app_data_bin_dir: app_bin.clone(),
            current_exe: root.join("mediadownloader.exe"),
            token_path: root.join("config").join("token"),
            platform,
            path_env: None,
            honor_tool_env_vars: false,
        };

        let autostart = MockAutostart::new();
        let browser = MockBrowser::new();
        let report = install_with_deps(&options, &fetcher, &autostart, &browser, &mut |_| {})
            .expect("install should succeed with valid SHA-256");

        assert_eq!(fetcher.download_count(), 3);
        assert!(report
            .tools
            .iter()
            .all(|o| matches!(o, ToolInstallOutcome::Installed { .. })));
        assert_eq!(fs::read(app_bin.join("yt-dlp.exe")).unwrap(), ytdlp_bytes);
        assert_eq!(
            fs::read(app_bin.join("ffmpeg.exe")).unwrap(),
            b"fake-ffmpeg-binary"
        );
        assert_eq!(
            fs::read(app_bin.join("ffprobe.exe")).unwrap(),
            b"fake-ffprobe-binary"
        );
        assert_eq!(
            fs::read(app_bin.join("deno.exe")).unwrap(),
            b"fake-deno-binary"
        );
        assert_eq!(browser.opened.lock().unwrap().len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_invalid_sha256_and_does_not_create_target_binary() {
        let root = unique_test_dir("invalid-sha256");
        let app_bin = root.join("appdata-bin");
        let platform = Platform::WindowsX64;
        let spec = release_spec(ManagedTool::YtDlp, platform);

        let wrong_hash = "a".repeat(64);
        let fetcher = MockFetcher::new()
            .with_text(
                static_checksum_url(&spec),
                format!("{wrong_hash}  yt-dlp.exe\n"),
            )
            .with_binary(spec.download_url, b"corrupted-binary".to_vec());

        let err = download_verify_and_install_tool(&spec, platform, &app_bin, &fetcher)
            .expect_err("corrupted binary must fail SHA-256 verification");

        assert!(matches!(err, InstallError::ChecksumMismatch { .. }));
        assert!(
            !app_bin.join("yt-dlp.exe").exists(),
            "target binary must NOT be created on SHA-256 mismatch"
        );
        // Ensure no leftover .tmp download files remain in app_bin
        let leftovers: Vec<_> = fs::read_dir(&app_bin)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary corrupted download must be deleted"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_zip_slip_path_traversal_during_extraction() {
        let root = unique_test_dir("zip-slip");
        let dest = root.join("bin");
        fs::create_dir_all(&root).unwrap();

        let malicious_zip = root.join("evil.zip");
        let bytes = build_zip_bytes(&[("deno.exe", b"good"), ("../../evil.exe", b"pwned")]);
        fs::write(&malicious_zip, bytes).unwrap();

        let err = extract_from_zip(&malicious_zip, "deno", "deno.exe", &[], &dest)
            .expect_err("zip-slip archive must be rejected");
        assert!(matches!(err, InstallError::UnsafeArchivePath { .. }));
        assert!(
            !dest.join("deno.exe").exists(),
            "nothing should be extracted from an archive containing traversal entries"
        );
        assert!(!root.join("evil.exe").exists());

        // Also test Windows-style backslash & drive-letter traversal directly
        assert!(validate_archive_entry_path(r"..\outside.exe").is_err());
        assert!(validate_archive_entry_path(r"C:\Windows\evil.exe").is_err());
        assert!(validate_archive_entry_path("/etc/passwd").is_err());
        assert!(validate_archive_entry_path("ffmpeg-7.1/bin/ffmpeg.exe").is_ok());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn renders_autostart_entries_with_proper_escaping() {
        let win_cmd = format_windows_run_command(Path::new(
            r"C:\Program Files\Media Downloader\mediadownloader.exe",
        ));
        assert_eq!(
            win_cmd,
            r#""C:\Program Files\Media Downloader\mediadownloader.exe" serve"#
        );

        let desktop =
            render_linux_desktop_entry(Path::new("/home/user/my $dir/100%/mediadownloader"))
                .expect("valid path should render");
        assert!(desktop.contains("[Desktop Entry]"));
        assert!(desktop.contains("Type=Application"));
        assert!(desktop.contains(r#"Exec="/home/user/my \\$dir/100%%/mediadownloader" serve"#));
        assert!(desktop.contains("X-GNOME-Autostart-enabled=true"));

        // Verify FreeDesktop two-stage escaping for \, ", `, $, and %
        let complex = escape_xdg_exec_arg(r#"/tmp/a\b"c`d$e%f"#).expect("valid arg");
        assert_eq!(complex, r#"/tmp/a\\\\b\\"c\\`d\\$e%%f"#);

        // Verify newline injection is rejected
        assert!(matches!(
            render_linux_desktop_entry(Path::new("/tmp/bad\nExec=evil")),
            Err(InstallError::Autostart { .. })
        ));
        assert!(matches!(
            escape_xdg_exec_arg("/tmp/bad\rpath"),
            Err(InstallError::Autostart { .. })
        ));

        let plist =
            render_macos_launch_agent_plist(Path::new("/Applications/Media & Co/mediadownloader"));
        assert!(plist.contains("<string>com.mediadownloader.daemon</string>"));
        assert!(plist.contains("<string>/Applications/Media &amp; Co/mediadownloader</string>"));
        assert!(plist.contains("<string>serve</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
    }

    #[test]
    fn resolves_macos_ffmpeg_redirect_and_fetches_resolved_sha256() {
        let root = unique_test_dir("macos-ffmpeg-redirect");
        let app_bin = root.join("bin");
        let platform = Platform::MacOsArm64;
        let spec = release_spec(ManagedTool::Ffmpeg, platform);

        let resolved_zip_url =
            "https://ffmpeg.martin-riedl.de/download/macos/arm64/1730000000_7.1/ffmpeg.zip";
        let resolved_sha_url = format!("{resolved_zip_url}.sha256");

        let ffmpeg_zip = build_zip_bytes(&[("ffmpeg", b"fake-macos-ffmpeg")]);
        let ffmpeg_hash = compute_bytes_sha256(&ffmpeg_zip);

        // Test relative Location resolution as well as full URL
        let fetcher = MockFetcher::new()
            .with_redirect(
                spec.download_url,
                "/download/macos/arm64/1730000000_7.1/ffmpeg.zip",
            )
            .with_text(&resolved_sha_url, ffmpeg_hash)
            .with_binary(resolved_zip_url, ffmpeg_zip);

        let installed = download_verify_and_install_tool(&spec, platform, &app_bin, &fetcher)
            .expect("macOS FFmpeg should resolve redirect and verify SHA-256");
        assert_eq!(installed, app_bin.join("ffmpeg"));
        assert_eq!(fs::read(&installed).unwrap(), b"fake-macos-ffmpeg");

        // Redirect outside allowed prefix must be rejected
        let evil_fetcher =
            MockFetcher::new().with_redirect(spec.download_url, "https://evil.example/ffmpeg.zip");
        let err = download_verify_and_install_tool(&spec, platform, &app_bin, &evil_fetcher)
            .expect_err("redirect outside allowed prefix must be rejected");
        assert!(matches!(err, InstallError::Network { .. }));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn from_current_env_sets_project_dir_to_none() {
        let opts = InstallOptions::from_current_env(None, true)
            .expect("from_current_env should succeed in test environment");
        assert!(
            opts.lookup_context.project_dir.is_none(),
            "InstallOptions::from_current_env must not bind project_dir to CWD"
        );
    }

    #[test]
    fn skips_symlink_entries_in_zip_extraction() {
        let root = unique_test_dir("zip-symlink");
        let dest = root.join("bin");
        fs::create_dir_all(&root).unwrap();

        let zip_path = root.join("with-symlink.zip");
        let cursor = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(cursor);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        // Add a symlink entry named `ffmpeg` first, followed by a regular file in a subdir.
        writer
            .add_symlink("ffmpeg", "/etc/passwd", options)
            .unwrap();
        writer.start_file("bin/ffmpeg", options).unwrap();
        writer.write_all(b"real-ffmpeg-binary").unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        fs::write(&zip_path, bytes).unwrap();

        let extracted = extract_from_zip(&zip_path, "ffmpeg", "ffmpeg", &[], &dest)
            .expect("should skip symlink and extract regular binary");
        assert_eq!(fs::read(extracted).unwrap(), b"real-ffmpeg-binary");

        // If ONLY a symlink entry exists for the required binary, extraction must fail.
        let symlink_only_zip = root.join("symlink-only.zip");
        let cursor2 = std::io::Cursor::new(Vec::new());
        let mut writer2 = zip::ZipWriter::new(cursor2);
        writer2
            .add_symlink("ffmpeg", "/etc/passwd", options)
            .unwrap();
        fs::write(&symlink_only_zip, writer2.finish().unwrap().into_inner()).unwrap();

        let err = extract_from_zip(&symlink_only_zip, "ffmpeg", "ffmpeg", &[], &dest)
            .expect_err("symlink-only archive must not satisfy required binary");
        assert!(matches!(err, InstallError::MissingBinaryInArchive { .. }));

        let _ = fs::remove_dir_all(&root);
    }
}
