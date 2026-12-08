use std::fs::{self, File};
use std::io::{self, BufReader, Cursor, Read};
use std::path::{Component, Path, PathBuf};

use crate::error::InstallError;

/// Validates an archive entry path against zip-slip / tar-slip path traversal attacks.
///
/// Rejects:
/// - Empty paths or NUL bytes
/// - Absolute paths (`/etc/passwd`, `\Windows\...`)
/// - Windows drive/UNC prefixes (`C:\...`, `\\server\share`)
/// - Parent directory traversal (`..`)
pub fn validate_archive_entry_path(raw: &str) -> Result<PathBuf, InstallError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(InstallError::UnsafeArchivePath {
            entry: raw.to_string(),
        });
    }

    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(InstallError::UnsafeArchivePath {
            entry: raw.to_string(),
        });
    }

    // Normalize Windows separators so Unix hosts also detect Windows-style traversal (`..\evil`).
    let normalized = raw.replace('\\', "/");

    // Reject Windows drive-letter prefixes such as `C:/foo` or `C:foo` on all OSes.
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(InstallError::UnsafeArchivePath {
            entry: raw.to_string(),
        });
    }

    let mut clean = PathBuf::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(InstallError::UnsafeArchivePath {
                entry: raw.to_string(),
            });
        }
        clean.push(segment);
    }

    // Secondary check using std::path::Path components.
    for component in clean.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(InstallError::UnsafeArchivePath {
                    entry: raw.to_string(),
                });
            }
        }
    }

    if clean.as_os_str().is_empty() {
        return Err(InstallError::UnsafeArchivePath {
            entry: raw.to_string(),
        });
    }

    Ok(clean)
}

/// Sets `0o755` executable permissions on Unix; no-op on Windows.
pub fn set_executable_permissions(path: &Path) -> Result<(), InstallError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|source| {
            InstallError::Io {
                context: format!(
                    "Impossible de définir les permissions d'exécution sur {}",
                    path.display()
                ),
                source,
            }
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Safely extracts `required_binary` (and any `optional_binaries` found) from a `.zip` archive
/// into `dest_dir`.
///
/// Every entry path in the archive is validated first; any zip-slip traversal entry aborts
/// extraction before any file is written.
pub fn extract_from_zip(
    archive_path: &Path,
    tool_name: &'static str,
    required_binary: &str,
    optional_binaries: &[&str],
    dest_dir: &Path,
) -> Result<PathBuf, InstallError> {
    let file = File::open(archive_path).map_err(|source| InstallError::Io {
        context: format!("Impossible d'ouvrir l'archive {}", archive_path.display()),
        source,
    })?;
    let mut archive = zip::ZipArchive::new(file).map_err(|err| InstallError::ArchiveExtract {
        tool: tool_name,
        message: err.to_string(),
    })?;

    let mut matched_indices: Vec<(usize, String)> = Vec::new();
    let mut found_required = false;

    // First pass: validate EVERY entry path in the archive before writing anything.
    for idx in 0..archive.len() {
        let entry = archive
            .by_index(idx)
            .map_err(|err| InstallError::ArchiveExtract {
                tool: tool_name,
                message: err.to_string(),
            })?;
        let raw_name = entry.name().to_string();
        let is_dir = entry.is_dir();
        let is_symlink = entry.is_symlink();

        // Directory entries may end with `/` (e.g. `ffmpeg-7.0/`).
        let trimmed = raw_name.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() && is_dir {
            continue;
        }
        let validated = validate_archive_entry_path(trimmed)?;

        if is_dir || is_symlink {
            continue;
        }

        if let Some(file_name) = validated.file_name().and_then(|n| n.to_str()) {
            if file_name == required_binary {
                if !found_required {
                    found_required = true;
                    matched_indices.push((idx, required_binary.to_string()));
                }
            } else if optional_binaries.contains(&file_name)
                && !matched_indices.iter().any(|(_, name)| name == file_name)
            {
                matched_indices.push((idx, file_name.to_string()));
            }
        }
    }

    if !found_required {
        return Err(InstallError::MissingBinaryInArchive {
            tool: tool_name,
            expected: required_binary.to_string(),
        });
    }

    fs::create_dir_all(dest_dir).map_err(|source| InstallError::Io {
        context: format!(
            "Impossible de créer le dossier de destination {}",
            dest_dir.display()
        ),
        source,
    })?;

    for (idx, file_name) in matched_indices {
        let mut entry = archive
            .by_index(idx)
            .map_err(|err| InstallError::ArchiveExtract {
                tool: tool_name,
                message: err.to_string(),
            })?;
        write_extracted_binary(&mut entry, dest_dir, &file_name)?;
    }

    Ok(dest_dir.join(required_binary))
}

/// Safely extracts `required_binary` (and any `optional_binaries` found) from a `.tar.xz` archive
/// into `dest_dir`.
///
/// Every entry path is validated against path traversal before writing anything to `dest_dir`.
pub fn extract_from_tar_xz(
    archive_path: &Path,
    tool_name: &'static str,
    required_binary: &str,
    optional_binaries: &[&str],
    dest_dir: &Path,
) -> Result<PathBuf, InstallError> {
    let file = File::open(archive_path).map_err(|source| InstallError::Io {
        context: format!("Impossible d'ouvrir l'archive {}", archive_path.display()),
        source,
    })?;
    let mut buf_reader = BufReader::new(file);
    let mut tar_bytes = Vec::new();
    lzma_rs::xz_decompress(&mut buf_reader, &mut tar_bytes).map_err(|err| {
        InstallError::ArchiveExtract {
            tool: tool_name,
            message: err.to_string(),
        }
    })?;

    // First pass: validate EVERY entry path before extracting anything.
    {
        let mut tar_archive = tar::Archive::new(Cursor::new(&tar_bytes));
        let entries = tar_archive
            .entries()
            .map_err(|err| InstallError::ArchiveExtract {
                tool: tool_name,
                message: err.to_string(),
            })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|err| InstallError::ArchiveExtract {
                tool: tool_name,
                message: err.to_string(),
            })?;
            let path = entry.path().map_err(|err| InstallError::ArchiveExtract {
                tool: tool_name,
                message: err.to_string(),
            })?;
            let raw = path.to_string_lossy();
            let trimmed = raw.trim_end_matches(['/', '\\']);
            if trimmed.is_empty() && entry.header().entry_type().is_dir() {
                continue;
            }
            validate_archive_entry_path(trimmed)?;
        }
    }

    fs::create_dir_all(dest_dir).map_err(|source| InstallError::Io {
        context: format!(
            "Impossible de créer le dossier de destination {}",
            dest_dir.display()
        ),
        source,
    })?;

    let mut found_required = false;
    let mut extracted_optional: Vec<String> = Vec::new();
    let mut tar_archive = tar::Archive::new(Cursor::new(&tar_bytes));
    let entries = tar_archive
        .entries()
        .map_err(|err| InstallError::ArchiveExtract {
            tool: tool_name,
            message: err.to_string(),
        })?;

    for entry_res in entries {
        let mut entry = entry_res.map_err(|err| InstallError::ArchiveExtract {
            tool: tool_name,
            message: err.to_string(),
        })?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|err| InstallError::ArchiveExtract {
                tool: tool_name,
                message: err.to_string(),
            })?
            .into_owned();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if file_name == required_binary && !found_required {
            write_extracted_binary(&mut entry, dest_dir, required_binary)?;
            found_required = true;
        } else if optional_binaries.contains(&file_name)
            && !extracted_optional.iter().any(|n| n == file_name)
        {
            write_extracted_binary(&mut entry, dest_dir, file_name)?;
            extracted_optional.push(file_name.to_string());
        }
    }

    if !found_required {
        return Err(InstallError::MissingBinaryInArchive {
            tool: tool_name,
            expected: required_binary.to_string(),
        });
    }

    Ok(dest_dir.join(required_binary))
}

/// Atomically writes an extracted binary into `dest_dir/file_name` via a temporary sibling file
/// and sets executable permissions on Unix.
fn write_extracted_binary<R: Read>(
    reader: &mut R,
    dest_dir: &Path,
    file_name: &str,
) -> Result<(), InstallError> {
    let final_path = dest_dir.join(file_name);
    let tmp_path = dest_dir.join(format!(".{file_name}.tmp-{}", std::process::id()));

    let write_result = (|| -> Result<(), InstallError> {
        let mut out = File::create(&tmp_path).map_err(|source| InstallError::Io {
            context: format!(
                "Impossible de créer le fichier temporaire {}",
                tmp_path.display()
            ),
            source,
        })?;
        io::copy(reader, &mut out).map_err(|source| InstallError::Io {
            context: format!("Impossible d'extraire {}", final_path.display()),
            source,
        })?;
        drop(out);
        set_executable_permissions(&tmp_path)?;
        replace_file(&tmp_path, &final_path)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

/// Atomically replaces `dest` with `src` (handling Windows where `fs::rename` fails if `dest` exists).
pub fn replace_file(src: &Path, dest: &Path) -> Result<(), InstallError> {
    #[cfg(windows)]
    {
        if dest.exists() {
            fs::remove_file(dest).map_err(|source| InstallError::Io {
                context: format!("Impossible de remplacer {}", dest.display()),
                source,
            })?;
        }
    }
    fs::rename(src, dest).map_err(|source| InstallError::Io {
        context: format!(
            "Impossible de déplacer {} vers {}",
            src.display(),
            dest.display()
        ),
        source,
    })
}
