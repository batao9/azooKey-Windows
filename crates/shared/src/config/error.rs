use crate::config::AppConfig;
use serde::Serialize;
use std::{error, fmt, io, path::PathBuf};

#[derive(Debug)]
pub enum ConfigError {
    MissingAppData,
    CreateDir {
        path: PathBuf,
        source: io::Error,
    },
    Read {
        path: PathBuf,
        source: io::Error,
    },
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    InvalidVersion {
        path: PathBuf,
        version: String,
        source: semver::Error,
    },
    FutureVersion {
        path: PathBuf,
        stored: String,
        current: String,
    },
    Lock {
        message: String,
    },
    Backup {
        from: PathBuf,
        to: PathBuf,
        source: io::Error,
    },
    Serialize {
        source: serde_json::Error,
    },
    WriteTemp {
        path: PathBuf,
        source: io::Error,
    },
    Persist {
        from: PathBuf,
        to: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::MissingAppData => write!(f, "APPDATA is not set"),
            ConfigError::CreateDir { path, source } => {
                write!(
                    f,
                    "failed to create config directory {}: {}",
                    path.display(),
                    source
                )
            }
            ConfigError::Read { path, source } => {
                write!(f, "failed to read config {}: {}", path.display(), source)
            }
            ConfigError::Parse { path, source } => {
                write!(f, "failed to parse config {}: {}", path.display(), source)
            }
            ConfigError::InvalidVersion {
                path,
                version,
                source,
            } => write!(
                f,
                "invalid settings version {version:?} in {}: {source}",
                path.display()
            ),
            ConfigError::FutureVersion {
                path,
                stored,
                current,
            } => write!(
                f,
                "settings version {stored} in {} is newer than supported version {current}; refusing to rewrite it",
                path.display()
            ),
            ConfigError::Lock { message } => {
                write!(f, "failed to acquire config write lock: {message}")
            }
            ConfigError::Backup { from, to, source } => write!(
                f,
                "failed to back up corrupted config {} to {}: {}",
                from.display(),
                to.display(),
                source
            ),
            ConfigError::Serialize { source } => {
                write!(f, "failed to serialize config: {}", source)
            }
            ConfigError::WriteTemp { path, source } => {
                write!(
                    f,
                    "failed to write temporary config {}: {}",
                    path.display(),
                    source
                )
            }
            ConfigError::Persist { from, to, source } => write!(
                f,
                "failed to replace config {} with {}: {}",
                to.display(),
                from.display(),
                source
            ),
        }
    }
}

impl error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            ConfigError::MissingAppData
            | ConfigError::FutureVersion { .. }
            | ConfigError::Lock { .. } => None,
            ConfigError::CreateDir { source, .. }
            | ConfigError::Read { source, .. }
            | ConfigError::Backup { source, .. }
            | ConfigError::WriteTemp { source, .. }
            | ConfigError::Persist { source, .. } => Some(source),
            ConfigError::Parse { source, .. } | ConfigError::Serialize { source } => Some(source),
            ConfigError::InvalidVersion { source, .. } => Some(source),
        }
    }
}

impl ConfigError {
    pub fn is_version_compatibility_error(&self) -> bool {
        matches!(
            self,
            ConfigError::InvalidVersion { .. } | ConfigError::FutureVersion { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigRecovery {
    pub original_path: PathBuf,
    pub backup_path: PathBuf,
}

#[derive(Debug)]
pub struct AppConfigLoadResult {
    pub config: AppConfig,
    pub recovery: Option<ConfigRecovery>,
    pub rewrite_error: Option<ConfigError>,
}
