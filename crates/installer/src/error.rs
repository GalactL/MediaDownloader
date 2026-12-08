use std::fmt;
use std::io;
use std::path::PathBuf;

/// Errors returned by the MediaDownloader bootstrap installer.
#[derive(Debug)]
pub enum InstallError {
    UnsupportedPlatform {
        os: String,
        arch: String,
    },
    InsecureUrl {
        url: String,
    },
    Network {
        url: String,
        message: String,
    },
    ChecksumParse {
        tool: &'static str,
        asset: String,
    },
    ChecksumMismatch {
        tool: &'static str,
        expected: String,
        actual: String,
    },
    UnsafeArchivePath {
        entry: String,
    },
    ArchiveExtract {
        tool: &'static str,
        message: String,
    },
    MissingBinaryInArchive {
        tool: &'static str,
        expected: String,
    },
    MissingAppDataDir,
    Token {
        source: io::Error,
    },
    Autostart {
        message: String,
    },
    MissingXpi {
        path: PathBuf,
    },
    Io {
        context: String,
        source: io::Error,
    },
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform { os, arch } => write!(
                f,
                "Plateforme non prise en charge pour le téléchargement automatique : {os}/{arch}."
            ),
            Self::InsecureUrl { url } => write!(
                f,
                "URL refusée (HTTPS obligatoire) : {url}"
            ),
            Self::Network { url, message } => write!(
                f,
                "Échec du téléchargement depuis {url} : {message}"
            ),
            Self::ChecksumParse { tool, asset } => write!(
                f,
                "Impossible de trouver une somme SHA-256 valide pour {tool} ({asset})."
            ),
            Self::ChecksumMismatch {
                tool,
                expected,
                actual,
            } => write!(
                f,
                "Somme SHA-256 invalide pour {tool} (attendu : {expected}, obtenu : {actual}). Le fichier corrompu a été supprimé."
            ),
            Self::UnsafeArchivePath { entry } => write!(
                f,
                "Entrée d'archive dangereuse rejetée (traversée de chemin) : {entry}"
            ),
            Self::ArchiveExtract { tool, message } => write!(
                f,
                "Impossible d'extraire l'archive de {tool} : {message}"
            ),
            Self::MissingBinaryInArchive { tool, expected } => write!(
                f,
                "L'archive de {tool} ne contient pas l'exécutable attendu ({expected})."
            ),
            Self::MissingAppDataDir => write!(
                f,
                "Impossible de déterminer le dossier de données utilisateur pour installer les outils."
            ),
            Self::Token { source } => write!(
                f,
                "Impossible d'initialiser le jeton d'authentification local : {source}"
            ),
            Self::Autostart { message } => write!(
                f,
                "Échec de la configuration du démarrage automatique : {message}"
            ),
            Self::MissingXpi { path } => write!(
                f,
                "Le fichier d'extension Firefox spécifié est introuvable : {}",
                path.display()
            ),
            Self::Io { context, source } => write!(f, "{context} : {source}"),
        }
    }
}

impl std::error::Error for InstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Token { source } | Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
