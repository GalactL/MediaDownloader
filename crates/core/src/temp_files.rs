use std::fs;
use std::path::{Path, PathBuf};

/// Prefix used for per-job temporary working directories inside the output directory.
pub const TEMP_DIR_PREFIX: &str = ".mediadownloader-";

/// Outcome of cleaning up orphaned temporary directories.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TempCleanupResult {
    pub removed: Vec<PathBuf>,
    pub failures: Vec<(PathBuf, String)>,
}

/// Formats a temporary working directory name: `.mediadownloader-<pid>-<timestamp>`.
#[must_use]
pub fn format_temp_dir_name(pid: u32, timestamp: u128) -> String {
    format!("{TEMP_DIR_PREFIX}{pid}-{timestamp}")
}

/// Parses a temporary directory name `.mediadownloader-<pid>-<timestamp>` and returns its PID.
///
/// Rejects malformed names, non-numeric PID/timestamp parts, extra dashes, or PID `0`.
#[must_use]
pub fn try_parse_temp_dir_name(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix(TEMP_DIR_PREFIX)?;
    let (pid_text, timestamp_text) = suffix.split_once('-')?;
    if pid_text.is_empty()
        || timestamp_text.is_empty()
        || !pid_text.bytes().all(|b| b.is_ascii_digit())
        || !timestamp_text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let pid = pid_text.parse::<u32>().ok()?;
    if pid == 0 {
        return None;
    }
    Some(pid)
}

/// Removes orphaned `.mediadownloader-<pid>-<timestamp>` directories inside `output_dir`
/// whose owning process is no longer running according to `is_process_running`.
pub fn cleanup_orphaned_temp_dirs(
    output_dir: &Path,
    is_process_running: impl Fn(u32) -> bool,
) -> TempCleanupResult {
    let mut result = TempCleanupResult::default();
    let entries = match fs::read_dir(output_dir) {
        Ok(entries) => entries,
        Err(err) => {
            result
                .failures
                .push((output_dir.to_path_buf(), err.to_string()));
            return result;
        }
    };

    for entry_res in entries {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(err) => {
                result
                    .failures
                    .push((output_dir.to_path_buf(), err.to_string()));
                continue;
            }
        };

        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if !file_type.is_dir() {
            continue;
        }

        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(pid) = try_parse_temp_dir_name(&name) else {
            continue;
        };
        if is_process_running(pid) {
            continue;
        }

        let path = entry.path();
        match fs::remove_dir_all(&path) {
            Ok(()) => result.removed.push(path),
            Err(err) => result.failures.push((path, err.to_string())),
        }
    }

    result
}

/// Checks whether the OS process with the given PID is currently running.
#[cfg(windows)]
#[must_use]
pub fn is_process_running(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const STILL_ACTIVE: u32 = 259;

    extern "system" {
        fn OpenProcess(
            desired_access: u32,
            inherit_handle: i32,
            process_id: u32,
        ) -> *mut std::ffi::c_void;
        fn GetExitCodeProcess(process: *mut std::ffi::c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }

    if pid == 0 {
        return false;
    }

    // SAFETY: Win32 handle lifecycle is strictly scoped within this function.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
        }
        let mut exit_code: u32 = 0;
        let running = GetExitCodeProcess(handle, &mut exit_code) != 0 && exit_code == STILL_ACTIVE;
        CloseHandle(handle);
        running
    }
}

/// Checks whether the OS process with the given PID is currently running.
#[cfg(unix)]
#[must_use]
pub fn is_process_running(pid: u32) -> bool {
    const EPERM: i32 = 1;

    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    if pid == 0 {
        return false;
    }
    let Ok(raw_pid) = i32::try_from(pid) else {
        return false;
    };

    // SAFETY: `kill(pid, 0)` performs an existence/permission check without delivering a signal.
    unsafe {
        if kill(raw_pid, 0) == 0 {
            return true;
        }
    }
    std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mediadownloader-core-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn formats_and_parses_temp_dir_names() {
        let name = format_temp_dir_name(42, 123_456);
        assert_eq!(name, ".mediadownloader-42-123456");
        assert_eq!(try_parse_temp_dir_name(&name), Some(42));
        assert_eq!(try_parse_temp_dir_name(".mediadownloader-0-123456"), None);
        assert_eq!(try_parse_temp_dir_name(".mediadownloader-important"), None);
        assert_eq!(
            try_parse_temp_dir_name(".mediadownloader-42-123-extra"),
            None
        );
        assert_eq!(try_parse_temp_dir_name(".mediadownloader-42-"), None);
        assert_eq!(try_parse_temp_dir_name("other-42-123"), None);
    }

    #[test]
    fn cleans_only_orphaned_temp_dirs_using_injected_check() {
        let root = unique_test_dir("cleanup");
        let orphan = root.join(".mediadownloader-101-1");
        let active = root.join(".mediadownloader-202-2");
        let unrelated = root.join(".mediadownloader-not-ours");

        fs::create_dir_all(&orphan).unwrap();
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&unrelated).unwrap();
        fs::write(orphan.join("partial.file"), b"test").unwrap();

        let result = cleanup_orphaned_temp_dirs(&root, |pid| pid == 202);
        assert!(!orphan.exists());
        assert!(active.exists());
        assert!(unrelated.exists());
        assert_eq!(result.removed, vec![orphan]);
        assert!(result.failures.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reports_current_process_as_running() {
        assert!(is_process_running(std::process::id()));
        assert!(!is_process_running(0));
    }
}
