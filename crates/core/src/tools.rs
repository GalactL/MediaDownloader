use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Environment variable overriding the `yt-dlp` binary path.
pub const ENV_YTDLP: &str = "MEDIADOWNLOADER_YTDLP";

/// Environment variable overriding the `ffmpeg` binary path.
pub const ENV_FFMPEG: &str = "MEDIADOWNLOADER_FFMPEG";

/// External tool kinds discovered by MediaDownloader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolKind {
    YtDlp,
    Ffmpeg,
    JavaScriptRuntime,
}

impl ToolKind {
    /// Returns the environment variable name for this tool, if one is supported.
    #[must_use]
    pub const fn env_var(self) -> Option<&'static str> {
        match self {
            Self::YtDlp => Some(ENV_YTDLP),
            Self::Ffmpeg => Some(ENV_FFMPEG),
            Self::JavaScriptRuntime => None,
        }
    }

    /// Returns candidate executable filenames for the current platform in priority order.
    #[must_use]
    pub const fn executable_names(self) -> &'static [&'static str] {
        #[cfg(windows)]
        {
            match self {
                Self::YtDlp => &["yt-dlp.exe"],
                Self::Ffmpeg => &["ffmpeg.exe"],
                Self::JavaScriptRuntime => &["deno.exe", "node.exe"],
            }
        }
        #[cfg(not(windows))]
        {
            match self {
                Self::YtDlp => &["yt-dlp"],
                Self::Ffmpeg => &["ffmpeg"],
                Self::JavaScriptRuntime => &["deno", "node"],
            }
        }
    }
}

/// Configuration for resolving external tool paths according to the standard lookup order:
/// 1. Explicit CLI path (`--yt-dlp` / `--ffmpeg`)
/// 2. Environment variable (`MEDIADOWNLOADER_YTDLP` / `MEDIADOWNLOADER_FFMPEG`)
/// 3. `tools/bin` next to project root or executable (and exe directory itself)
/// 4. `PATH`
#[derive(Debug, Default, Clone)]
pub struct ToolLookupContext {
    pub exe_dir: Option<PathBuf>,
    pub project_dir: Option<PathBuf>,
}

impl ToolLookupContext {
    /// Returns the ordered list of local directories searched before `PATH`.
    #[must_use]
    pub fn local_search_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(project_dir) = &self.project_dir {
            dirs.push(project_dir.join("tools").join("bin"));
        }
        if let Some(exe_dir) = &self.exe_dir {
            dirs.push(exe_dir.join("tools").join("bin"));
            dirs.push(exe_dir.clone());
        }
        dirs
    }
}

fn is_existing_file(path: &Path) -> bool {
    path.is_file()
}

fn canonical_or_absolute(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path
    }
}

/// Resolves an external tool using explicit inputs for deterministic testing and engine use.
///
/// Lookup order:
/// 1. `explicit_path` (if provided and exists as a file)
/// 2. `env_override` (value of `MEDIADOWNLOADER_YTDLP` / `MEDIADOWNLOADER_FFMPEG`, if exists as a file)
/// 3. `local_dirs` (typically `<project>/tools/bin`, `<exe_dir>/tools/bin`, `<exe_dir>`)
/// 4. `path_env` (`PATH` entries)
#[must_use]
pub fn resolve_tool(
    explicit_path: Option<&Path>,
    env_override: Option<&Path>,
    executable_names: &[&str],
    local_dirs: &[PathBuf],
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(path) = explicit_path {
        if is_existing_file(path) {
            return Some(canonical_or_absolute(path.to_path_buf()));
        }
    }

    if let Some(path) = env_override {
        if is_existing_file(path) {
            return Some(canonical_or_absolute(path.to_path_buf()));
        }
    }

    for dir in local_dirs {
        for name in executable_names {
            let candidate = dir.join(name);
            if is_existing_file(&candidate) {
                return Some(canonical_or_absolute(candidate));
            }
        }
    }

    if let Some(path_value) = path_env {
        for name in executable_names {
            for dir in std::env::split_paths(path_value) {
                let candidate = dir.join(name);
                if is_existing_file(&candidate) {
                    return Some(canonical_or_absolute(candidate));
                }
            }
        }
    }

    None
}

/// Resolves a [`ToolKind`] using the current process environment and the given lookup context.
#[must_use]
pub fn find_tool(
    kind: ToolKind,
    explicit_path: Option<&Path>,
    context: &ToolLookupContext,
) -> Option<PathBuf> {
    let env_override = kind.env_var().and_then(std::env::var_os).map(PathBuf::from);
    let local_dirs = context.local_search_dirs();
    let path_env = std::env::var_os("PATH");
    resolve_tool(
        explicit_path,
        env_override.as_deref(),
        kind.executable_names(),
        &local_dirs,
        path_env.as_deref(),
    )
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
            "mediadownloader-tools-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn resolves_tool_in_priority_order() {
        let root = unique_test_dir("order");
        let explicit_dir = root.join("explicit");
        let env_dir = root.join("env");
        let project_tools = root.join("project").join("tools").join("bin");
        let path_dir = root.join("path");

        for dir in [&explicit_dir, &env_dir, &project_tools, &path_dir] {
            fs::create_dir_all(dir).unwrap();
        }

        let bin_name = ToolKind::YtDlp.executable_names()[0];
        let explicit_bin = explicit_dir.join(bin_name);
        let env_bin = env_dir.join(bin_name);
        let project_bin = project_tools.join(bin_name);
        let path_bin = path_dir.join(bin_name);

        for file in [&explicit_bin, &env_bin, &project_bin, &path_bin] {
            fs::write(file, b"stub").unwrap();
        }

        let ctx = ToolLookupContext {
            project_dir: Some(root.join("project")),
            exe_dir: None,
        };
        let local_dirs = ctx.local_search_dirs();
        let path_env = std::env::join_paths([&path_dir]).unwrap();

        // 1. Explicit CLI path wins over everything
        assert_eq!(
            resolve_tool(
                Some(&explicit_bin),
                Some(&env_bin),
                ToolKind::YtDlp.executable_names(),
                &local_dirs,
                Some(path_env.as_os_str()),
            ),
            Some(explicit_bin)
        );

        // 2. Env var wins over tools/bin and PATH
        assert_eq!(
            resolve_tool(
                None,
                Some(&env_bin),
                ToolKind::YtDlp.executable_names(),
                &local_dirs,
                Some(path_env.as_os_str()),
            ),
            Some(env_bin)
        );

        // 3. tools/bin wins over PATH
        assert_eq!(
            resolve_tool(
                None,
                None,
                ToolKind::YtDlp.executable_names(),
                &local_dirs,
                Some(path_env.as_os_str()),
            ),
            Some(project_bin)
        );

        // 4. Falls back to PATH when local dirs are empty
        assert_eq!(
            resolve_tool(
                None,
                None,
                ToolKind::YtDlp.executable_names(),
                &[],
                Some(path_env.as_os_str()),
            ),
            Some(path_bin)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_javascript_runtime_preferring_deno_over_node() {
        let root = unique_test_dir("js-runtime");
        let bin_dir = root.join("tools").join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let names = ToolKind::JavaScriptRuntime.executable_names();
        assert_eq!(names.len(), 2);
        let deno_path = bin_dir.join(names[0]);
        let node_path = bin_dir.join(names[1]);

        fs::write(&node_path, b"node").unwrap();
        assert_eq!(
            resolve_tool(None, None, names, std::slice::from_ref(&bin_dir), None),
            Some(node_path)
        );

        fs::write(&deno_path, b"deno").unwrap();
        assert_eq!(
            resolve_tool(None, None, names, std::slice::from_ref(&bin_dir), None),
            Some(deno_path)
        );

        let _ = fs::remove_dir_all(&root);
    }
}
