use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use mediadownloader_core::{format_temp_dir_name, sanitize_file_name};

/// Resolves the platform default Videos directory:
/// - Windows: `FOLDERID_Videos` via `SHGetKnownFolderPath`, falling back to `%USERPROFILE%\Videos`.
/// - Unix: `$HOME/Videos`.
#[must_use]
pub fn default_videos_directory() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(known) = windows_known_videos_dir() {
            return known;
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(profile).join("Videos");
        }
    }

    #[cfg(not(windows))]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Videos");
        }
    }

    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(windows)]
fn windows_known_videos_dir() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::ptr;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_Videos = {18989B1D-99B5-455B-841C-AB7C74E4DDFC}
    const FOLDERID_VIDEOS: Guid = Guid {
        data1: 0x1898_9B1D,
        data2: 0x99B5,
        data3: 0x455B,
        data4: [0x84, 0x1C, 0xAB, 0x7C, 0x74, 0xE4, 0xDD, 0xFC],
    };

    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            flags: u32,
            token: *mut std::ffi::c_void,
            path: *mut *mut u16,
        ) -> i32;
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(pv: *mut std::ffi::c_void);
    }

    struct CoTaskMemGuard(*mut u16);

    impl Drop for CoTaskMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `SHGetKnownFolderPath` and must be freed with `CoTaskMemFree`.
                unsafe {
                    CoTaskMemFree(self.0.cast());
                }
            }
        }
    }

    let mut raw_path: *mut u16 = ptr::null_mut();
    // SAFETY: `FOLDERID_VIDEOS` is a valid static GUID and `raw_path` is freed by `CoTaskMemGuard`.
    let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_VIDEOS, 0, ptr::null_mut(), &mut raw_path) };
    let _guard = CoTaskMemGuard(raw_path);
    if hr != 0 || raw_path.is_null() {
        return None;
    }

    // SAFETY: `raw_path` is a null-terminated UTF-16 string allocated by `SHGetKnownFolderPath`.
    let path = unsafe {
        let mut len = 0usize;
        while *raw_path.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(raw_path, len);
        let os_str = OsString::from_wide(slice);
        PathBuf::from(os_str)
    };

    if path.as_os_str().is_empty() {
        None
    } else {
        Some(path)
    }
}

/// RAII guard for an isolated `.mediadownloader-<pid>-<timestamp>` working directory
/// created inside the output directory. Automatically removed on drop.
#[derive(Debug)]
pub struct TempWorkDir {
    path: PathBuf,
}

impl TempWorkDir {
    /// Creates a new isolated temporary working directory inside `output_dir`.
    pub fn create_in(output_dir: &Path) -> std::io::Result<Self> {
        let pid = std::process::id();
        let base_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        for offset in 0u128..64 {
            let candidate = output_dir.join(format_temp_dir_name(pid, base_ts + offset));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }

        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "Impossible de créer un dossier temporaire unique.",
        ))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Builds a sanitized final output path inside `output_dir`, avoiding clobbering existing files
/// unless `overwrite` is `true`.
#[must_use]
pub fn resolve_final_output_path(
    output_dir: &Path,
    stem: &str,
    extension: &str,
    overwrite: bool,
) -> PathBuf {
    let safe_stem = sanitize_file_name(stem);
    let clean_ext = extension.trim_start_matches('.');
    let ext = if clean_ext.is_empty() {
        "mp4"
    } else {
        clean_ext
    };

    let primary = output_dir.join(format!("{safe_stem}.{ext}"));
    if overwrite || !primary.exists() {
        return primary;
    }

    for index in 1u32..10_000 {
        let candidate = output_dir.join(format!("{safe_stem} ({index}).{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    output_dir.join(format!("{safe_stem}-{nanos}.{ext}"))
}

/// Atomically moves `source` to `destination`, handling overwrite on Windows and falling back
/// to a same-directory staged copy+rename if the OS reports a cross-device move.
pub fn move_file_to_destination(
    source: &Path,
    destination: &Path,
    overwrite: bool,
) -> std::io::Result<()> {
    if overwrite && destination.exists() {
        let _ = fs::remove_file(destination);
    }

    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            let parent = destination.parent().ok_or(rename_err)?;
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let staged = parent.join(format!(
                ".mediadownloader-stage-{}-{nanos}.tmp",
                std::process::id()
            ));
            fs::copy(source, &staged)?;
            if overwrite && destination.exists() {
                let _ = fs::remove_file(destination);
            }
            if let Err(err) = fs::rename(&staged, destination) {
                let _ = fs::remove_file(&staged);
                return Err(err);
            }
            let _ = fs::remove_file(source);
            Ok(())
        }
    }
}
