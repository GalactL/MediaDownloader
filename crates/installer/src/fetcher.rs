use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::error::InstallError;

/// Maximum checksum document size (1 MiB) to prevent excessive memory allocation.
const MAX_CHECKSUM_BYTES: u64 = 1024 * 1024;

/// Ensures that a URL strictly uses `https://`.
pub fn validate_https_url(url: &str) -> Result<(), InstallError> {
    if !url.starts_with("https://") {
        return Err(InstallError::InsecureUrl {
            url: url.to_string(),
        });
    }
    Ok(())
}

/// Resolves a `Location` header value against an HTTPS request URL.
///
/// Supports absolute `https://` targets and root-relative `/...` paths on the same origin.
pub fn resolve_redirect_location(base_url: &str, location: &str) -> Result<String, InstallError> {
    validate_https_url(base_url)?;
    let trimmed = location.trim();
    if trimmed.starts_with("https://") {
        return Ok(trimmed.to_string());
    }
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        let rest = &base_url["https://".len()..];
        let origin_len = rest.find('/').unwrap_or(rest.len());
        let origin = &base_url[.."https://".len() + origin_len];
        return Ok(format!("{origin}{trimmed}"));
    }
    Err(InstallError::InsecureUrl {
        url: trimmed.to_string(),
    })
}

/// Abstraction over HTTP fetching so unit tests can mock network responses deterministically.
pub trait HttpFetcher {
    /// Fetches a UTF-8 text resource over HTTPS (e.g. a SHA-256 checksum manifest).
    fn get_text(&self, url: &str) -> Result<String, InstallError>;

    /// Downloads a binary resource over HTTPS directly to `dest`.
    fn download_to_file(&self, url: &str, dest: &Path) -> Result<(), InstallError>;

    /// Resolves a single HTTP redirect target (`Location` header) for `url` without downloading
    /// the target body.
    fn resolve_redirect(&self, url: &str) -> Result<String, InstallError>;
}

/// Production HTTP fetcher backed by `ureq` with `rustls`.
#[derive(Debug, Clone)]
pub struct UreqHttpFetcher {
    agent: ureq::Agent,
}

impl Default for UreqHttpFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqHttpFetcher {
    /// Creates a new HTTPS-only `ureq` client with sensible timeouts.
    #[must_use]
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_recv_body(Some(Duration::from_secs(600)))
            .https_only(true)
            .user_agent(concat!("MediaDownloader/", env!("CARGO_PKG_VERSION")))
            .build();
        Self {
            agent: config.into(),
        }
    }
}

impl HttpFetcher for UreqHttpFetcher {
    fn get_text(&self, url: &str) -> Result<String, InstallError> {
        validate_https_url(url)?;
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|err| InstallError::Network {
                url: url.to_string(),
                message: err.to_string(),
            })?;
        let mut reader = response.body_mut().as_reader().take(MAX_CHECKSUM_BYTES);
        let mut text = String::new();
        reader
            .read_to_string(&mut text)
            .map_err(|err| InstallError::Network {
                url: url.to_string(),
                message: err.to_string(),
            })?;
        Ok(text)
    }

    fn download_to_file(&self, url: &str, dest: &Path) -> Result<(), InstallError> {
        validate_https_url(url)?;
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|err| InstallError::Network {
                url: url.to_string(),
                message: err.to_string(),
            })?;
        let mut reader = response.body_mut().as_reader();
        let mut file = File::create(dest).map_err(|source| InstallError::Io {
            context: format!(
                "Impossible de créer le fichier temporaire {}",
                dest.display()
            ),
            source,
        })?;
        io::copy(&mut reader, &mut file).map_err(|source| InstallError::Io {
            context: format!(
                "Erreur lors de l'écriture du fichier temporaire {}",
                dest.display()
            ),
            source,
        })?;
        file.flush().map_err(|source| InstallError::Io {
            context: format!("Impossible de finaliser le fichier {}", dest.display()),
            source,
        })?;
        Ok(())
    }

    fn resolve_redirect(&self, url: &str) -> Result<String, InstallError> {
        validate_https_url(url)?;
        let response = self
            .agent
            .get(url)
            .config()
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .call()
            .map_err(|err| InstallError::Network {
                url: url.to_string(),
                message: err.to_string(),
            })?;

        if !response.status().is_redirection() {
            return Err(InstallError::Network {
                url: url.to_string(),
                message: format!(
                    "Redirection HTTP attendue mais statut {} reçu",
                    response.status().as_u16()
                ),
            });
        }

        let location = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| InstallError::Network {
                url: url.to_string(),
                message: "En-tête Location manquant ou invalide dans la redirection".to_string(),
            })?;

        resolve_redirect_location(url, location)
    }
}

/// Computes the lowercase hex SHA-256 digest of a file on disk.
pub fn compute_file_sha256(path: &Path) -> Result<String, InstallError> {
    let mut file = File::open(path).map_err(|source| InstallError::Io {
        context: format!(
            "Impossible d'ouvrir {} pour vérifier le SHA-256",
            path.display()
        ),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf).map_err(|source| InstallError::Io {
            context: format!(
                "Erreur de lecture lors du calcul SHA-256 de {}",
                path.display()
            ),
            source,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(encode_hex_lower(&hasher.finalize()))
}

/// Computes the lowercase hex SHA-256 digest of an in-memory byte slice.
#[must_use]
pub fn compute_bytes_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    encode_hex_lower(&hasher.finalize())
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
