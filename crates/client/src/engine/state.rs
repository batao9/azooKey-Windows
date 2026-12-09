use std::{
    fs, io,
    path::PathBuf,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};

use shared::AppConfig;
use windows::{
    core::Interface as _,
    Win32::UI::TextServices::{ITfCompartmentMgr, ITfContext, GUID_COMPARTMENT_KEYBOARD_DISABLED},
};

use super::{input_mode::InputMode, ipc_service::IPCService, romaji_lookup::RomajiLookup};

const APP_CONFIG_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
enum AppConfigCacheKey {
    File {
        path: PathBuf,
        len: u64,
        modified: Option<SystemTime>,
    },
    Missing {
        path: PathBuf,
    },
    Unavailable {
        reason: String,
    },
}

impl AppConfigCacheKey {
    fn current() -> Result<Self, shared::ConfigError> {
        Self::for_path(AppConfig::settings_path()?)
    }

    fn for_path(path: PathBuf) -> Result<Self, shared::ConfigError> {
        match fs::metadata(&path) {
            Ok(metadata) => Ok(Self::File {
                path,
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::Missing { path }),
            Err(source) => Err(shared::ConfigError::Read { path, source }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        ffi::OsString,
        fs,
        path::PathBuf,
        sync::{Mutex, MutexGuard, OnceLock},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use shared::AppConfig;

    use super::{AppConfigCacheKey, IMEState, APP_CONFIG_REFRESH_INTERVAL};

    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
    }

    struct AppDataGuard {
        _guard: MutexGuard<'static, ()>,
        previous: Option<OsString>,
    }

    impl AppDataGuard {
        fn set(path: &PathBuf) -> Self {
            let guard = env_lock();
            let previous = env::var_os("APPDATA");
            unsafe {
                env::set_var("APPDATA", path);
            }
            Self {
                _guard: guard,
                previous,
            }
        }
    }

    impl Drop for AppDataGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.previous {
                    Some(value) => env::set_var("APPDATA", value),
                    None => env::remove_var("APPDATA"),
                }
            }
        }
    }

    fn unique_test_dir(test_name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after UNIX_EPOCH")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "azookey-windows-{test_name}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn app_config_cache_key_uses_missing_variant_for_absent_settings_file() {
        let root = unique_test_dir("missing-config");
        fs::create_dir_all(&root).expect("temp config dir should be created");
        let path = root.join("settings.json");

        let cache_key = AppConfigCacheKey::for_path(path.clone()).unwrap();

        assert_eq!(cache_key, AppConfigCacheKey::Missing { path });
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn app_config_cache_key_changes_when_settings_file_changes_size() {
        let root = unique_test_dir("changed-config");
        fs::create_dir_all(&root).expect("temp config dir should be created");
        let path = root.join("settings.json");
        fs::write(&path, "a").expect("initial settings should be written");
        let initial = AppConfigCacheKey::for_path(path.clone()).unwrap();

        fs::write(&path, "abcd").expect("updated settings should be written");
        let updated = AppConfigCacheKey::for_path(path).unwrap();

        assert_ne!(initial, updated);
        assert!(matches!(updated, AppConfigCacheKey::File { len: 4, .. }));
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn app_config_snapshot_does_not_cache_default_after_read_error() {
        let root = unique_test_dir("config-read-error");
        let config_root = root.join("Azookey");
        fs::create_dir_all(&config_root).expect("temp config dir should be created");
        fs::create_dir(config_root.join("settings.json"))
            .expect("settings path directory should cause read_to_string to fail");
        let _appdata = AppDataGuard::set(&root);

        IMEState::get().unwrap().app_config_snapshot = None;
        IMEState::mark_app_config_stale();

        let start = Instant::now();
        let snapshot = IMEState::app_config_snapshot_at(start).unwrap();
        assert!(matches!(
            snapshot.cache_key.as_ref(),
            AppConfigCacheKey::Unavailable { .. }
        ));
        assert!(IMEState::get().unwrap().app_config_snapshot.is_none());

        // Replace the directory with a valid settings file and verify retries are throttled
        // within APP_CONFIG_REFRESH_INTERVAL without caching the fallback as a loaded config.
        fs::remove_dir(config_root.join("settings.json"))
            .expect("settings directory should be removed");
        let mut config = AppConfig::default();
        config.debug.server_log_enabled = true;
        config.debug.server_log_level = "debug".to_string();
        config.write().expect("valid settings should be written");

        let throttled =
            IMEState::app_config_snapshot_at(start + Duration::from_millis(200)).unwrap();
        assert!(matches!(
            throttled.cache_key.as_ref(),
            AppConfigCacheKey::Unavailable { .. }
        ));
        assert!(!throttled.performance_log_enabled());
        assert!(IMEState::get().unwrap().app_config_snapshot.is_none());

        let recovered =
            IMEState::app_config_snapshot_at(start + APP_CONFIG_REFRESH_INTERVAL).unwrap();
        assert!(recovered.performance_log_enabled());
        assert!(IMEState::get().unwrap().app_config_snapshot.is_some());

        IMEState::get().unwrap().app_config_snapshot = None;
        IMEState::mark_app_config_stale();
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn app_config_snapshot_keeps_previous_cache_after_read_error() {
        let root = unique_test_dir("config-read-error-keeps-cache");
        let config_root = root.join("Azookey");
        fs::create_dir_all(&config_root).expect("temp config dir should be created");
        let _appdata = AppDataGuard::set(&root);

        IMEState::get().unwrap().app_config_snapshot = None;
        IMEState::mark_app_config_stale();
        let initial = IMEState::app_config_snapshot().unwrap();
        assert!(matches!(
            initial.cache_key.as_ref(),
            AppConfigCacheKey::Missing { .. }
        ));

        fs::create_dir(config_root.join("settings.json"))
            .expect("settings path directory should cause read_to_string to fail");
        IMEState::mark_app_config_stale();
        let after_error = IMEState::app_config_snapshot().unwrap();
        assert_eq!(&after_error.cache_key, &initial.cache_key);
        assert_eq!(
            &IMEState::get()
                .unwrap()
                .app_config_snapshot
                .as_ref()
                .unwrap()
                .cache_key,
            &initial.cache_key
        );

        IMEState::get().unwrap().app_config_snapshot = None;
        IMEState::mark_app_config_stale();
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn app_config_snapshot_reuses_cache_within_refresh_interval_and_refreshes_when_stale() {
        let root = unique_test_dir("config-refresh-interval");
        let _appdata = AppDataGuard::set(&root);

        let mut config = AppConfig::default();
        assert!(!config.debug.server_log_enabled);
        config.write().expect("initial settings should be written");

        {
            let mut state = IMEState::get().unwrap();
            state.app_config_snapshot = None;
            state.app_config_last_checked = None;
        }

        let start = Instant::now();
        let initial = IMEState::app_config_snapshot_at(start).unwrap();
        assert!(!initial.performance_log_enabled());

        config.debug.server_log_enabled = true;
        config.debug.server_log_level = "debug".to_string();
        // Change byte length as well so the cache key updates deterministically even within one mtime tick.
        config.zenzai.profile = "refresh-interval-updated".to_string();
        config.write().expect("updated settings should be written");

        // Within the refresh interval, no metadata check or reload happens.
        let within_interval =
            IMEState::app_config_snapshot_at(start + Duration::from_millis(200)).unwrap();
        assert!(!within_interval.performance_log_enabled());
        assert_eq!(within_interval.cache_key, initial.cache_key);

        // Once the refresh interval elapses, the updated settings are loaded.
        let after_interval =
            IMEState::app_config_snapshot_at(start + APP_CONFIG_REFRESH_INTERVAL).unwrap();
        assert!(after_interval.performance_log_enabled());
        assert_ne!(after_interval.cache_key, initial.cache_key);

        // Explicit stale invalidation (e.g. on focus change) refreshes immediately.
        let restored = AppConfig::default();
        restored
            .write()
            .expect("restored settings should be written");
        IMEState::mark_app_config_stale();
        let after_focus =
            IMEState::app_config_snapshot_at(start + APP_CONFIG_REFRESH_INTERVAL).unwrap();
        assert!(!after_focus.performance_log_enabled());

        {
            let mut state = IMEState::get().unwrap();
            state.app_config_snapshot = None;
            state.app_config_last_checked = None;
        }
        fs::remove_dir_all(root).ok();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AppConfigSnapshot {
    app_config: Arc<AppConfig>,
    romaji_lookup: Arc<RomajiLookup>,
    cache_key: Arc<AppConfigCacheKey>,
    performance_log_enabled: bool,
}

impl AppConfigSnapshot {
    #[cfg(test)]
    pub(super) fn with_reconversion_key_for_test(mut self, key: shared::ReconversionKey) -> Self {
        Arc::make_mut(&mut self.app_config)
            .shortcuts
            .reconversion_key = key;
        self
    }

    fn new(app_config: AppConfig, cache_key: AppConfigCacheKey) -> Self {
        let romaji_lookup = RomajiLookup::from_rows(&app_config.romaji_table.rows);
        let performance_log_enabled = app_config.debug.server_log_enabled
            && app_config
                .debug
                .server_log_level
                .eq_ignore_ascii_case("debug");
        Self {
            app_config: Arc::new(app_config),
            romaji_lookup: Arc::new(romaji_lookup),
            cache_key: Arc::new(cache_key),
            performance_log_enabled,
        }
    }

    pub(super) fn app_config(&self) -> &AppConfig {
        self.app_config.as_ref()
    }

    pub(super) fn romaji_lookup(&self) -> &RomajiLookup {
        self.romaji_lookup.as_ref()
    }

    pub(crate) fn performance_log_enabled(&self) -> bool {
        self.performance_log_enabled
    }
}

#[derive(Debug)]
pub struct IMEState {
    pub ipc_service: Option<IPCService>,
    pub input_mode: InputMode,
    pub keyboard_disabled: bool,
    app_config_snapshot: Option<AppConfigSnapshot>,
    app_config_read_error_fallback: Option<AppConfigSnapshot>,
    app_config_last_checked: Option<Instant>,
}

pub static IME_STATE: LazyLock<Mutex<IMEState>> = LazyLock::new(|| {
    tracing::debug!("Creating IMEState");
    Mutex::new(IMEState {
        ipc_service: None,
        input_mode: InputMode::default(),
        keyboard_disabled: false,
        app_config_snapshot: None,
        app_config_read_error_fallback: None,
        app_config_last_checked: None,
    })
});

impl IMEState {
    #[cfg(test)]
    pub(super) fn swap_app_config_snapshot_for_test(
        snapshot: Option<AppConfigSnapshot>,
    ) -> anyhow::Result<Option<AppConfigSnapshot>> {
        let mut state = Self::get()?;
        state.app_config_read_error_fallback = None;
        state.app_config_last_checked = snapshot.as_ref().map(|_| Instant::now());
        Ok(std::mem::replace(&mut state.app_config_snapshot, snapshot))
    }

    pub(crate) fn mark_app_config_stale() {
        if let Ok(mut state) = Self::get() {
            state.app_config_read_error_fallback = None;
            state.app_config_last_checked = None;
        }
    }

    fn fresh_app_config_snapshot(state: &IMEState, now: Instant) -> Option<&AppConfigSnapshot> {
        let last_checked = state.app_config_last_checked?;
        if now.saturating_duration_since(last_checked) >= APP_CONFIG_REFRESH_INTERVAL {
            return None;
        }
        state
            .app_config_snapshot
            .as_ref()
            .or(state.app_config_read_error_fallback.as_ref())
    }

    pub(crate) fn performance_log_enabled() -> bool {
        let now = Instant::now();
        if let Ok(state) = Self::get() {
            if let Some(snapshot) = Self::fresh_app_config_snapshot(&state, now) {
                return snapshot.performance_log_enabled();
            }
        }
        Self::app_config_snapshot_at(now)
            .map(|snapshot| snapshot.performance_log_enabled())
            .unwrap_or(false)
    }

    pub fn get() -> anyhow::Result<MutexGuard<'static, IMEState>> {
        Ok(IME_STATE.lock().unwrap_or_else(|poisoned| {
            tracing::error!("IME state mutex was poisoned; recovering state");
            poisoned.into_inner()
        }))
    }

    pub fn ipc_service() -> anyhow::Result<Option<IPCService>> {
        Ok(Self::get()?.ipc_service.clone())
    }

    pub fn set_ipc_service(ipc_service: IPCService) -> anyhow::Result<()> {
        Self::get()?.ipc_service = Some(ipc_service);
        Ok(())
    }

    pub fn ensure_ipc_service() -> anyhow::Result<bool> {
        if Self::ipc_service()?.is_some() {
            return Ok(false);
        }

        let mut ipc_service = IPCService::new()?;
        ipc_service.append_text(String::new())?;
        Self::set_ipc_service(ipc_service)?;

        Ok(true)
    }

    pub fn input_mode() -> anyhow::Result<InputMode> {
        Ok(Self::get()?.input_mode.clone())
    }

    pub fn set_input_mode(input_mode: InputMode) -> anyhow::Result<()> {
        Self::get()?.input_mode = input_mode;
        Ok(())
    }

    pub fn keyboard_disabled() -> anyhow::Result<bool> {
        Ok(Self::get()?.keyboard_disabled)
    }

    pub fn set_keyboard_disabled_and_clone_ipc(
        disabled: bool,
    ) -> anyhow::Result<(bool, Option<IPCService>)> {
        let mut state = Self::get()?;
        let changed = state.keyboard_disabled != disabled;
        state.keyboard_disabled = disabled;
        let ipc_service = if disabled {
            state.ipc_service.clone()
        } else {
            None
        };

        Ok((changed, ipc_service))
    }

    pub(super) fn app_config_snapshot() -> anyhow::Result<AppConfigSnapshot> {
        Self::app_config_snapshot_at(Instant::now())
    }

    fn app_config_snapshot_at(now: Instant) -> anyhow::Result<AppConfigSnapshot> {
        {
            let state = Self::get()?;
            if let Some(snapshot) = Self::fresh_app_config_snapshot(&state, now) {
                return Ok(snapshot.clone());
            }
        }

        let (cache_key, inspect_error) = match AppConfigCacheKey::current() {
            Ok(cache_key) => (cache_key, None),
            Err(error) => {
                let reason = error.to_string();
                (
                    AppConfigCacheKey::Unavailable {
                        reason: reason.clone(),
                    },
                    Some(reason),
                )
            }
        };

        let mut state = Self::get()?;
        if let Some(snapshot) = state
            .app_config_snapshot
            .as_ref()
            .filter(|snapshot| snapshot.cache_key.as_ref() == &cache_key)
            .cloned()
        {
            state.app_config_read_error_fallback = None;
            state.app_config_last_checked = Some(now);
            return Ok(snapshot);
        }
        if let Some(error) = inspect_error {
            tracing::error!("Failed to inspect settings; using cached/default config: {error}");
        }
        match AppConfig::read() {
            Ok(app_config) => {
                let snapshot = AppConfigSnapshot::new(app_config, cache_key);
                state.app_config_snapshot = Some(snapshot.clone());
                state.app_config_read_error_fallback = None;
                state.app_config_last_checked = Some(now);
                Ok(snapshot)
            }
            Err(shared::ConfigError::Read { path, source }) => {
                tracing::error!(
                    "Failed to load settings; using cached/default config without updating cache: failed to read config {}: {}",
                    path.display(),
                    source
                );
                if let Some(snapshot) = state.app_config_snapshot.clone() {
                    state.app_config_read_error_fallback = None;
                    state.app_config_last_checked = Some(now);
                    return Ok(snapshot);
                }

                let fallback = AppConfigSnapshot::new(
                    AppConfig::default(),
                    AppConfigCacheKey::Unavailable {
                        reason: format!("read failed: {}: {}", path.display(), source),
                    },
                );
                state.app_config_read_error_fallback = Some(fallback.clone());
                state.app_config_last_checked = Some(now);
                Ok(fallback)
            }
            Err(error) => {
                tracing::error!("Failed to load settings; using defaults: {error}");
                let snapshot = AppConfigSnapshot::new(AppConfig::default(), cache_key);
                state.app_config_snapshot = Some(snapshot.clone());
                state.app_config_read_error_fallback = None;
                state.app_config_last_checked = Some(now);
                Ok(snapshot)
            }
        }
    }
}

pub fn keyboard_disabled_from_context(context: &ITfContext) -> bool {
    unsafe {
        let Ok(compartment_mgr) = context.cast::<ITfCompartmentMgr>() else {
            return false;
        };
        let Ok(compartment) = compartment_mgr.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_DISABLED)
        else {
            return false;
        };
        let Ok(value) = compartment.GetValue() else {
            return false;
        };

        i32::try_from(&value)
            .map(|value| value != 0)
            .unwrap_or(false)
    }
}
