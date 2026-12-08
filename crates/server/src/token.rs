use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Length of a 256-bit token in raw bytes.
pub const TOKEN_BYTE_LEN: usize = 32;
/// Length of a 256-bit token encoded as lowercase hexadecimal.
pub const TOKEN_HEX_LEN: usize = TOKEN_BYTE_LEN * 2;

/// Generates a fresh 256-bit cryptographically secure random token encoded as 64 lowercase hex characters.
pub fn generate_token() -> io::Result<String> {
    let mut bytes = [0u8; TOKEN_BYTE_LEN];
    getrandom::fill(&mut bytes).map_err(|err| {
        io::Error::other(format!(
            "Impossible de générer un jeton aléatoire sécurisé : {err}"
        ))
    })?;
    Ok(encode_hex_lower(&bytes))
}

/// Generates a random 128-bit lowercase hexadecimal identifier (32 hex chars) for job IDs.
pub fn generate_job_id() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| {
        io::Error::other(format!(
            "Impossible de générer un identifiant de tâche : {err}"
        ))
    })?;
    Ok(encode_hex_lower(&bytes))
}

/// Encodes `bytes` as lowercase hexadecimal.
#[must_use]
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Returns `true` if `token` is a valid 256-bit hex token (64 ASCII hex characters).
#[must_use]
pub fn is_valid_token_format(token: &str) -> bool {
    token.len() == TOKEN_HEX_LEN && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Compares two byte slices in constant time with respect to their contents.
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        diff = std::hint::black_box(diff | (lhs ^ rhs));
    }
    std::hint::black_box(diff) == 0
}

/// Returns the default per-user token file path:
/// - Windows: `%APPDATA%\MediaDownloader\token`
/// - Unix: `$XDG_CONFIG_HOME/mediadownloader/token` or `$HOME/.config/mediadownloader/token`
pub fn default_token_path() -> io::Result<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(appdata) = env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(appdata).join("MediaDownloader").join("token"));
        }
        if let Some(profile) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(profile)
                .join("AppData")
                .join("Roaming")
                .join("MediaDownloader")
                .join("token"));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Impossible de déterminer le dossier de configuration utilisateur (%APPDATA%).",
        ))
    }

    #[cfg(not(windows))]
    {
        if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(xdg).join("mediadownloader").join("token"));
        }
        if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(home)
                .join(".config")
                .join("mediadownloader")
                .join("token"));
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Impossible de déterminer le dossier de configuration utilisateur ($HOME).",
        ))
    }
}

/// Loads an existing valid 256-bit token from `path`, or generates and persists a new one
/// with restricted file permissions (`0600` on Unix).
pub fn load_or_create_token(path: &Path) -> io::Result<String> {
    if path.exists() {
        let existing = fs::read_to_string(path)?;
        let trimmed = existing.trim();
        if is_valid_token_format(trimmed) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
            }
            return Ok(trimmed.to_ascii_lowercase());
        }
    }

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        #[cfg(unix)]
        let parent_existed = parent.exists();
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        if !parent_existed {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    let token = generate_token()?;
    write_restricted_file(path, token.as_bytes())?;
    Ok(token)
}

fn write_restricted_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(contents)?;
        file.write_all(b"\n")?;
        file.flush()?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)?;
        file.write_all(contents)?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn generates_valid_256_bit_hex_tokens() {
        let a = generate_token().expect("token generation should succeed");
        let b = generate_token().expect("second token generation should succeed");
        assert_eq!(a.len(), TOKEN_HEX_LEN);
        assert!(is_valid_token_format(&a));
        assert_ne!(a, b);
    }

    #[test]
    fn constant_time_equality_works() {
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abcdef", b"abcde"));
    }

    #[test]
    fn load_or_create_persists_and_reuses_token() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("md-token-test-{}-{nanos}", std::process::id()));
        let path = dir.join("token");

        let first = load_or_create_token(&path).expect("should create token");
        assert!(is_valid_token_format(&first));

        let second = load_or_create_token(&path).expect("should reuse token");
        assert_eq!(first, second);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unix_token_file_and_parent_permissions_are_enforced() {
        use std::os::unix::fs::PermissionsExt;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base_dir =
            env::temp_dir().join(format!("md-token-perm-test-{}-{nanos}", std::process::id()));
        let new_parent = base_dir.join("created-parent");
        let token_path = new_parent.join("token");

        let created = load_or_create_token(&token_path).expect("should create token");
        assert!(is_valid_token_format(&created));

        let file_mode = fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "newly created token file must be 0o600");
        let parent_mode = fs::metadata(&new_parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(parent_mode, 0o700, "newly created parent dir must be 0o700");

        // Loosen permissions on existing valid token file and verify reload tightens them back to 0o600
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644)).unwrap();
        let reloaded = load_or_create_token(&token_path).expect("should reload token");
        assert_eq!(reloaded, created);
        let tightened_mode = fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            tightened_mode, 0o600,
            "existing valid token file must be tightened to 0o600"
        );

        // Pre-existing parent directory must keep its original permissions
        let existing_parent = base_dir.join("existing-parent");
        fs::create_dir_all(&existing_parent).unwrap();
        fs::set_permissions(&existing_parent, fs::Permissions::from_mode(0o755)).unwrap();
        let token_in_existing = existing_parent.join("token");
        let _ = load_or_create_token(&token_in_existing).expect("should create token");
        let existing_parent_mode =
            fs::metadata(&existing_parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            existing_parent_mode, 0o755,
            "pre-existing parent dir permissions must not be overwritten"
        );
        let second_file_mode = fs::metadata(&token_in_existing)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(second_file_mode, 0o600);

        let _ = fs::remove_dir_all(&base_dir);
    }
}
