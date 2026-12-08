use crate::error::InstallError;

/// External tools managed by the MediaDownloader bootstrap installer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManagedTool {
    YtDlp,
    Ffmpeg,
    Deno,
}

impl ManagedTool {
    /// All tools checked and installed by default, in installation order.
    pub const ALL: [Self; 3] = [Self::YtDlp, Self::Ffmpeg, Self::Deno];

    /// Display name used in messages and errors.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp",
            Self::Ffmpeg => "ffmpeg",
            Self::Deno => "deno",
        }
    }

    /// Environment variable override if supported by `mediadownloader-core`.
    #[must_use]
    pub const fn env_var(self) -> Option<&'static str> {
        match self {
            Self::YtDlp => Some(mediadownloader_core::ENV_YTDLP),
            Self::Ffmpeg => Some(mediadownloader_core::ENV_FFMPEG),
            Self::Deno => None,
        }
    }

    /// Primary executable filename on the given platform.
    #[must_use]
    pub const fn executable_name(self, platform: Platform) -> &'static str {
        match (self, platform.is_windows()) {
            (Self::YtDlp, true) => "yt-dlp.exe",
            (Self::YtDlp, false) => "yt-dlp",
            (Self::Ffmpeg, true) => "ffmpeg.exe",
            (Self::Ffmpeg, false) => "ffmpeg",
            (Self::Deno, true) => "deno.exe",
            (Self::Deno, false) => "deno",
        }
    }

    /// Optional companion binaries to extract if present in the same archive.
    #[must_use]
    pub const fn companion_executables(self, platform: Platform) -> &'static [&'static str] {
        match (self, platform.is_windows()) {
            (Self::Ffmpeg, true) => &["ffprobe.exe"],
            (Self::Ffmpeg, false) => &["ffprobe"],
            _ => &[],
        }
    }
}

/// Supported target platforms for automatic binary downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    WindowsX64,
    LinuxX64,
    MacOsX64,
    MacOsArm64,
}

impl Platform {
    /// Detects the current host platform.
    pub fn current() -> Result<Self, InstallError> {
        Self::from_os_arch(std::env::consts::OS, std::env::consts::ARCH)
    }

    /// Maps `(std::env::consts::OS, std::env::consts::ARCH)` to a supported [`Platform`].
    pub fn from_os_arch(os: &str, arch: &str) -> Result<Self, InstallError> {
        match (os, arch) {
            ("windows", "x86_64") => Ok(Self::WindowsX64),
            ("linux", "x86_64") => Ok(Self::LinuxX64),
            ("macos", "x86_64") => Ok(Self::MacOsX64),
            ("macos", "aarch64") => Ok(Self::MacOsArm64),
            _ => Err(InstallError::UnsupportedPlatform {
                os: os.to_string(),
                arch: arch.to_string(),
            }),
        }
    }

    #[must_use]
    pub const fn is_windows(self) -> bool {
        matches!(self, Self::WindowsX64)
    }
}

/// Packaging format of a downloaded tool release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    /// Downloaded file is directly the executable binary.
    DirectBinary,
    /// Downloaded file is a `.zip` archive containing the executable.
    Zip,
    /// Downloaded file is a `.tar.xz` archive containing the executable.
    TarXz,
}

/// How the SHA-256 checksum document is located for a [`ToolReleaseSpec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksumSource {
    /// Static HTTPS URL returning the checksum document.
    StaticUrl(&'static str),
    /// Resolve the HTTP redirect target of `download_url`, verify it stays within
    /// `allowed_redirect_prefix`, and fetch `<resolved_download_url><suffix>`.
    /// The binary is also downloaded from the resolved URL so binary and checksum match.
    RedirectedDownloadSuffix {
        allowed_redirect_prefix: &'static str,
        suffix: &'static str,
    },
}

/// Official release download & checksum metadata for a `(ManagedTool, Platform)` pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolReleaseSpec {
    pub tool: ManagedTool,
    pub download_url: &'static str,
    pub checksum_source: ChecksumSource,
    /// Asset filename used to match lines in multi-file checksum manifests (`SHA2-256SUMS`, `checksums.sha256`).
    pub asset_name: &'static str,
    pub format: ArchiveFormat,
}

/// Returns the official HTTPS release specification for `tool` on `platform`.
#[must_use]
pub const fn release_spec(tool: ManagedTool, platform: Platform) -> ToolReleaseSpec {
    match (tool, platform) {
        // yt-dlp official GitHub releases + SHA2-256SUMS
        (ManagedTool::YtDlp, Platform::WindowsX64) => ToolReleaseSpec {
            tool,
            download_url: "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe",
            checksum_source: ChecksumSource::StaticUrl(
                "https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS",
            ),
            asset_name: "yt-dlp.exe",
            format: ArchiveFormat::DirectBinary,
        },
        (ManagedTool::YtDlp, Platform::LinuxX64) => ToolReleaseSpec {
            tool,
            download_url: "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_linux",
            checksum_source: ChecksumSource::StaticUrl(
                "https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS",
            ),
            asset_name: "yt-dlp_linux",
            format: ArchiveFormat::DirectBinary,
        },
        (ManagedTool::YtDlp, Platform::MacOsX64 | Platform::MacOsArm64) => ToolReleaseSpec {
            tool,
            download_url: "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp_macos",
            checksum_source: ChecksumSource::StaticUrl(
                "https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS",
            ),
            asset_name: "yt-dlp_macos",
            format: ArchiveFormat::DirectBinary,
        },

        // FFmpeg official builds referenced by ffmpeg.org
        (ManagedTool::Ffmpeg, Platform::WindowsX64) => ToolReleaseSpec {
            tool,
            download_url: "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip",
            checksum_source: ChecksumSource::StaticUrl(
                "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip.sha256",
            ),
            asset_name: "ffmpeg-release-essentials.zip",
            format: ArchiveFormat::Zip,
        },
        (ManagedTool::Ffmpeg, Platform::LinuxX64) => ToolReleaseSpec {
            tool,
            download_url: "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-linux64-gpl.tar.xz",
            checksum_source: ChecksumSource::StaticUrl(
                "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/checksums.sha256",
            ),
            asset_name: "ffmpeg-master-latest-linux64-gpl.tar.xz",
            format: ArchiveFormat::TarXz,
        },
        (ManagedTool::Ffmpeg, Platform::MacOsX64) => ToolReleaseSpec {
            tool,
            download_url: "https://ffmpeg.martin-riedl.de/redirect/latest/macos/amd64/release/ffmpeg.zip",
            checksum_source: ChecksumSource::RedirectedDownloadSuffix {
                allowed_redirect_prefix: "https://ffmpeg.martin-riedl.de/download/",
                suffix: ".sha256",
            },
            asset_name: "ffmpeg.zip",
            format: ArchiveFormat::Zip,
        },
        (ManagedTool::Ffmpeg, Platform::MacOsArm64) => ToolReleaseSpec {
            tool,
            download_url: "https://ffmpeg.martin-riedl.de/redirect/latest/macos/arm64/release/ffmpeg.zip",
            checksum_source: ChecksumSource::RedirectedDownloadSuffix {
                allowed_redirect_prefix: "https://ffmpeg.martin-riedl.de/download/",
                suffix: ".sha256",
            },
            asset_name: "ffmpeg.zip",
            format: ArchiveFormat::Zip,
        },

        // Deno official GitHub releases + .sha256sum
        (ManagedTool::Deno, Platform::WindowsX64) => ToolReleaseSpec {
            tool,
            download_url: "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip",
            checksum_source: ChecksumSource::StaticUrl(
                "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip.sha256sum",
            ),
            asset_name: "deno-x86_64-pc-windows-msvc.zip",
            format: ArchiveFormat::Zip,
        },
        (ManagedTool::Deno, Platform::LinuxX64) => ToolReleaseSpec {
            tool,
            download_url: "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-unknown-linux-gnu.zip",
            checksum_source: ChecksumSource::StaticUrl(
                "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-unknown-linux-gnu.zip.sha256sum",
            ),
            asset_name: "deno-x86_64-unknown-linux-gnu.zip",
            format: ArchiveFormat::Zip,
        },
        (ManagedTool::Deno, Platform::MacOsX64) => ToolReleaseSpec {
            tool,
            download_url: "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-apple-darwin.zip",
            checksum_source: ChecksumSource::StaticUrl(
                "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-apple-darwin.zip.sha256sum",
            ),
            asset_name: "deno-x86_64-apple-darwin.zip",
            format: ArchiveFormat::Zip,
        },
        (ManagedTool::Deno, Platform::MacOsArm64) => ToolReleaseSpec {
            tool,
            download_url: "https://github.com/denoland/deno/releases/latest/download/deno-aarch64-apple-darwin.zip",
            checksum_source: ChecksumSource::StaticUrl(
                "https://github.com/denoland/deno/releases/latest/download/deno-aarch64-apple-darwin.zip.sha256sum",
            ),
            asset_name: "deno-aarch64-apple-darwin.zip",
            format: ArchiveFormat::Zip,
        },
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parses a SHA-256 hex digest for `asset_name` from a checksum document.
///
/// Supports:
/// - Multi-line GNU sha256sum format (`<64-hex>  <filename>` or `<64-hex> *<filename>`)
/// - Single-hash files containing only `<64-hex>`
/// - PowerShell `Get-FileHash` format (`Hash : <64-hex>`) used by some Deno releases
pub fn parse_sha256_checksum(
    document: &str,
    tool: ManagedTool,
    asset_name: &str,
) -> Result<String, InstallError> {
    let mut single_bare_hash: Option<String> = None;
    let mut non_empty_lines = 0usize;

    for raw_line in document.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        non_empty_lines += 1;

        // PowerShell `Hash : <64-hex>` format (e.g., Deno Windows .sha256sum)
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case("hash") {
                let candidate = value.trim();
                if is_sha256_hex(candidate) {
                    return Ok(candidate.to_ascii_lowercase());
                }
            }
        }

        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };

        if !is_sha256_hex(first) {
            continue;
        }

        if let Some(file_part) = parts.next() {
            let normalized = file_part
                .trim_start_matches('*')
                .trim_start_matches("./")
                .trim_start_matches(".\\");
            let file_name = normalized.rsplit(['/', '\\']).next().unwrap_or(normalized);
            if file_name == asset_name {
                return Ok(first.to_ascii_lowercase());
            }
        } else {
            single_bare_hash = Some(first.to_ascii_lowercase());
        }
    }

    if non_empty_lines == 1 {
        if let Some(hash) = single_bare_hash {
            return Ok(hash);
        }
    }

    Err(InstallError::ChecksumParse {
        tool: tool.display_name(),
        asset: asset_name.to_string(),
    })
}
