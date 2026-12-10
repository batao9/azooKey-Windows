use super::{
    error::{AppConfigLoadResult, ConfigError, ConfigRecovery},
    migration::{compare_config_version, ensure_existing_config_is_writable, parse_config},
    schema::AppConfig,
    SETTINGS_FILENAME,
};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

fn get_config_root() -> Result<PathBuf, ConfigError> {
    let appdata = env::var_os("APPDATA").ok_or(ConfigError::MissingAppData)?;
    Ok(PathBuf::from(appdata).join("Azookey"))
}

/// Serializes settings read-modify-write operations across azooKey processes.
///
/// `AppConfig::write` acquires this guard before checking the on-disk version,
/// so a future-version process cannot replace the file between that check and
/// the atomic file replacement. Callers that read before writing can acquire
/// the same guard around the whole transaction; Windows mutexes are reentrant
/// for their owning thread.
pub struct ConfigWriteGuard {
    #[cfg(windows)]
    handle: windows::Win32::Foundation::HANDLE,
}

impl ConfigWriteGuard {
    #[cfg(windows)]
    pub fn acquire() -> Result<Self, ConfigError> {
        use windows::{
            core::w,
            Win32::{
                Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0},
                System::Threading::{CreateMutexW, WaitForSingleObject, INFINITE},
            },
        };

        let handle = unsafe { CreateMutexW(None, false, w!("Local\\AzookeyWindowsConfigUpdate")) }
            .map_err(|error| ConfigError::Lock {
                message: format!("failed to create mutex: {error}"),
            })?;
        let wait = unsafe { WaitForSingleObject(handle, INFINITE) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Ok(Self { handle })
        } else {
            let _ = unsafe { CloseHandle(handle) };
            Err(ConfigError::Lock {
                message: format!("unexpected wait result: {}", wait.0),
            })
        }
    }

    #[cfg(not(windows))]
    pub fn acquire() -> Result<Self, ConfigError> {
        Ok(Self {})
    }
}

impl Drop for ConfigWriteGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            use windows::Win32::{Foundation::CloseHandle, System::Threading::ReleaseMutex};

            let _ = unsafe { ReleaseMutex(self.handle) };
            let _ = unsafe { CloseHandle(self.handle) };
        }
    }
}

impl AppConfig {
    pub fn settings_path() -> Result<PathBuf, ConfigError> {
        Ok(get_config_root()?.join(SETTINGS_FILENAME))
    }

    pub fn write(&self) -> Result<(), ConfigError> {
        let _write_guard = ConfigWriteGuard::acquire()?;
        let config_root = get_config_root()?;
        ensure_config_dir(&config_root)?;
        let config_path = config_root.join(SETTINGS_FILENAME);
        ensure_existing_config_is_writable(&config_path)?;
        let temp_path = temporary_config_path(&config_root);
        let config_str = serde_json::to_string_pretty(self)
            .map_err(|source| ConfigError::Serialize { source })?;
        compare_config_version(&config_path, &config_str)?;

        write_temp_config(&temp_path, config_str.as_bytes())?;
        replace_config_file(&temp_path, &config_path).map_err(|source| {
            let _ = fs::remove_file(&temp_path);
            ConfigError::Persist {
                from: temp_path.clone(),
                to: config_path,
                source,
            }
        })?;

        Ok(())
    }

    pub fn read() -> Result<Self, ConfigError> {
        let config_path = get_config_root()?.join(SETTINGS_FILENAME);
        if !config_path.exists() {
            return Ok(AppConfig::default());
        }
        let config_str = fs::read_to_string(&config_path).map_err(|source| ConfigError::Read {
            path: config_path.clone(),
            source,
        })?;
        let config = parse_config(&config_path, &config_str)?;

        Ok(config)
    }

    pub fn new() -> Result<Self, ConfigError> {
        Ok(Self::new_with_recovery()?.config)
    }

    pub fn new_with_recovery() -> Result<AppConfigLoadResult, ConfigError> {
        let config_root = get_config_root()?;
        Self::new_with_recovery_from_root(&config_root, |config| config.write())
    }

    pub(super) fn new_with_recovery_from_root(
        config_root: &Path,
        rewrite_config: impl FnOnce(&AppConfig) -> Result<(), ConfigError>,
    ) -> Result<AppConfigLoadResult, ConfigError> {
        ensure_config_dir(config_root)?;
        let config_path = config_root.join(SETTINGS_FILENAME);

        let (config, recovery) = if !config_path.exists() {
            (AppConfig::default(), None)
        } else {
            let config_str =
                fs::read_to_string(&config_path).map_err(|source| ConfigError::Read {
                    path: config_path.clone(),
                    source,
                })?;

            match parse_config(&config_path, &config_str) {
                Ok(config) => (config, None),
                Err(ConfigError::Parse { .. } | ConfigError::InvalidVersion { .. }) => {
                    let backup_path = backup_corrupted_config(&config_path)?;
                    (
                        AppConfig::default(),
                        Some(ConfigRecovery {
                            original_path: config_path.clone(),
                            backup_path,
                        }),
                    )
                }
                Err(error) => return Err(error),
            }
        };

        let rewrite_error = rewrite_config(&config).err();
        Ok(AppConfigLoadResult {
            config,
            recovery,
            rewrite_error,
        })
    }
}

fn ensure_config_dir(config_root: &Path) -> Result<(), ConfigError> {
    fs::create_dir_all(config_root).map_err(|source| ConfigError::CreateDir {
        path: config_root.to_path_buf(),
        source,
    })
}

fn write_temp_config(temp_path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    let mut file = fs::File::create(temp_path).map_err(|source| ConfigError::WriteTemp {
        path: temp_path.to_path_buf(),
        source,
    })?;
    use std::io::Write as _;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|source| ConfigError::WriteTemp {
            path: temp_path.to_path_buf(),
            source,
        })
}

fn temporary_config_path(config_root: &Path) -> PathBuf {
    let timestamp = chrono::Local::now().format("%Y%m%d%H%M%S%f");
    config_root.join(format!(
        "{SETTINGS_FILENAME}.tmp-{}-{timestamp}",
        std::process::id()
    ))
}

fn backup_corrupted_config(config_path: &Path) -> Result<PathBuf, ConfigError> {
    let base_name = format!(
        "{SETTINGS_FILENAME}.broken-{}",
        chrono::Local::now().format("%Y%m%d%H%M%S")
    );
    let parent = config_path.parent().unwrap_or_else(|| Path::new("."));

    for index in 0..1000 {
        let candidate = if index == 0 {
            parent.join(&base_name)
        } else {
            parent.join(format!("{base_name}-{index}"))
        };

        if candidate.exists() {
            continue;
        }

        fs::rename(config_path, &candidate).map_err(|source| ConfigError::Backup {
            from: config_path.to_path_buf(),
            to: candidate.clone(),
            source,
        })?;
        return Ok(candidate);
    }

    let fallback = parent.join(format!("{base_name}-overflow"));
    fs::rename(config_path, &fallback).map_err(|source| ConfigError::Backup {
        from: config_path.to_path_buf(),
        to: fallback.clone(),
        source,
    })?;
    Ok(fallback)
}

#[cfg(not(windows))]
fn replace_config_file(temp_path: &Path, config_path: &Path) -> io::Result<()> {
    fs::rename(temp_path, config_path)
}

#[cfg(windows)]
fn replace_config_file(temp_path: &Path, config_path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        },
    };

    let from: Vec<u16> = temp_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let to: Vec<u16> = config_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        MoveFileExW(
            PCWSTR(from.as_ptr()),
            PCWSTR(to.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|error| io::Error::other(error.to_string()))
}
