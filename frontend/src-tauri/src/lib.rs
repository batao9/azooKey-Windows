mod default_ime;
mod gpu_model;
mod ipc;
mod jev_api;
mod server_process;
mod updater;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use shared::{
    AppConfig, AppConfigLoadResult, ConfigError, ConfigRecovery, ConfigWriteGuard, RomajiRule,
    ZenzaiConfig,
};
use std::{path::PathBuf, sync::Mutex, time::Duration};

use anyhow::Context as _;
use tauri::Manager as _;

#[derive(Debug)]
pub struct AppState {
    settings: Mutex<AppConfig>,
    ipc: Mutex<Option<ipc::IPCService>>,
    config_update_lock: Mutex<()>,
    server_config_dirty: Mutex<bool>,
    startup_notice: Mutex<Option<ConfigStartupNotice>>,
    initial_route: Option<String>,
}

fn parse_initial_route_from_args<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for arg in args {
        if arg.as_ref() == "--page=about" {
            return Some("/about".to_string());
        }
    }
    None
}

impl AppState {
    fn new(initial_route: Option<String>) -> Self {
        let (settings, startup_notice) = match AppConfig::new_with_recovery() {
            Ok(result) => {
                if let Some(error) = result.rewrite_error.as_ref() {
                    eprintln!("Failed to rewrite loaded settings: {}", error);
                }
                let notice = notice_from_load_result(&result);
                (result.config, notice)
            }
            Err(error) => {
                eprintln!("Failed to load settings; using defaults: {}", error);
                (AppConfig::default(), Some(notice_from_load_error(&error)))
            }
        };

        let ipc = match ipc::IPCService::new() {
            Ok(service) => Some(service),
            Err(error) => {
                eprintln!("Failed to initialize IPC service: {}", error);
                None
            }
        };

        AppState {
            settings: Mutex::new(settings),
            ipc: Mutex::new(ipc),
            config_update_lock: Mutex::new(()),
            server_config_dirty: Mutex::new(false),
            startup_notice: Mutex::new(startup_notice),
            initial_route,
        }
    }
}

#[derive(Debug, Serialize, Clone)]
struct ConfigStartupNotice {
    kind: String,
    message: String,
    backup_path: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
struct UpdateConfigResponse {
    saved: bool,
    server_applied: bool,
    changed: bool,
    config: AppConfig,
    message: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
struct ResetLearningHistoryResponse {
    reset: bool,
    server_applied: bool,
    message: Option<String>,
}

fn notice_from_recovery(recovery: &ConfigRecovery) -> ConfigStartupNotice {
    ConfigStartupNotice {
        kind: "recovered".to_string(),
        message: "壊れた設定ファイルを退避し、既定値で起動しました。".to_string(),
        backup_path: Some(recovery.backup_path.display().to_string()),
    }
}

fn notice_from_rewrite_error(error: &ConfigError) -> ConfigStartupNotice {
    ConfigStartupNotice {
        kind: "rewrite_error".to_string(),
        message: format!("設定は読み込めましたが、設定ファイルの保存に失敗しました: {error}"),
        backup_path: None,
    }
}

fn notice_from_recovered_rewrite_error(
    recovery: &ConfigRecovery,
    error: &ConfigError,
) -> ConfigStartupNotice {
    ConfigStartupNotice {
        kind: "recovered_rewrite_error".to_string(),
        message: format!(
            "壊れた設定ファイルを退避しましたが、既定値設定の保存に失敗しました: {error}"
        ),
        backup_path: Some(recovery.backup_path.display().to_string()),
    }
}

fn notice_from_load_error(error: &ConfigError) -> ConfigStartupNotice {
    match error {
        ConfigError::FutureVersion {
            stored, current, ..
        } => ConfigStartupNotice {
            kind: "future_version".to_string(),
            message: format!(
                "このアプリより新しい設定ファイル（version {stored}、対応 version {current}）を検出しました。設定ファイルは書き換えず、既定値で起動しました。設定を変更するには新しいバージョンのアプリを使用してください。"
            ),
            backup_path: None,
        },
        _ => ConfigStartupNotice {
            kind: "load_error".to_string(),
            message: format!("設定の読み込みに失敗したため、既定値で起動しました: {error}"),
            backup_path: None,
        },
    }
}

fn notice_from_load_result(result: &AppConfigLoadResult) -> Option<ConfigStartupNotice> {
    match (&result.recovery, &result.rewrite_error) {
        (Some(recovery), Some(error)) => Some(notice_from_recovered_rewrite_error(recovery, error)),
        (Some(recovery), None) => Some(notice_from_recovery(recovery)),
        (None, Some(error)) => Some(notice_from_rewrite_error(error)),
        (None, None) => None,
    }
}

#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

#[tauri::command]
fn get_config(state: tauri::State<AppState>) -> AppConfig {
    get_config_impl(&state)
}

#[derive(Debug, Serialize)]
struct ZenzaiSettings {
    zenzai: ZenzaiConfig,
    backend_restart_pending: bool,
}

#[tauri::command]
fn get_zenzai_settings(state: tauri::State<AppState>) -> ZenzaiSettings {
    get_zenzai_settings_impl(&state)
}

fn get_zenzai_settings_impl(state: &AppState) -> ZenzaiSettings {
    let _update_guard = state.config_update_lock.lock().unwrap();
    let zenzai = read_latest_config(state).zenzai;
    let backend_restart_pending =
        PendingZenzaiRestart::for_selection(&zenzai.backend, &zenzai.model).is_some();
    ZenzaiSettings {
        zenzai,
        backend_restart_pending,
    }
}

#[tauri::command]
fn has_jev_api_key() -> bool {
    shared::jev_credentials::read_jev_api_key().is_some()
}

#[tauri::command]
fn save_jev_api_key(api_key: String) -> Result<(), String> {
    shared::jev_credentials::save_jev_api_key(&api_key)
}

#[tauri::command]
fn delete_jev_api_key() -> Result<(), String> {
    shared::jev_credentials::delete_jev_api_key()
}

#[tauri::command]
async fn check_jev_api_key() -> Result<(), String> {
    let api_key = shared::jev_credentials::read_jev_api_key()
        .ok_or_else(|| "保存済みのAPIキーがありません。".to_string())?;
    jev_api::check_api_key(&api_key).await
}

fn get_config_impl(state: &AppState) -> AppConfig {
    let _update_guard = state.config_update_lock.lock().unwrap();
    read_latest_config(state)
}

fn read_latest_config(state: &AppState) -> AppConfig {
    match AppConfig::read() {
        Ok(config) => {
            *state.settings.lock().unwrap() = config.clone();
            config
        }
        Err(error) => {
            eprintln!("Failed to refresh settings from disk: {error}");
            state.settings.lock().unwrap().clone()
        }
    }
}

#[tauri::command]
fn take_config_startup_notice(state: tauri::State<AppState>) -> Option<ConfigStartupNotice> {
    state.startup_notice.lock().unwrap().take()
}

#[tauri::command]
fn get_initial_route(state: tauri::State<AppState>) -> Option<String> {
    state.initial_route.clone()
}

#[tauri::command]
fn update_config(
    state: tauri::State<AppState>,
    base_config: AppConfig,
    new_config: AppConfig,
) -> Result<UpdateConfigResponse, String> {
    update_config_impl(&state, base_config, new_config)
}

fn apply_config_delta(current: &mut Value, base: &Value, updated: &Value) {
    if base == updated {
        return;
    }

    let (Some(current_object), Some(base_object), Some(updated_object)) = (
        current.as_object_mut(),
        base.as_object(),
        updated.as_object(),
    ) else {
        *current = updated.clone();
        return;
    };

    for (key, updated_value) in updated_object {
        match base_object.get(key) {
            Some(base_value) if base_value == updated_value => {}
            Some(base_value) => {
                if let Some(current_value) = current_object.get_mut(key) {
                    apply_config_delta(current_value, base_value, updated_value);
                } else {
                    current_object.insert(key.clone(), updated_value.clone());
                }
            }
            None => {
                current_object.insert(key.clone(), updated_value.clone());
            }
        }
    }

    for key in base_object.keys() {
        if !updated_object.contains_key(key) {
            current_object.remove(key);
        }
    }
}

fn merge_config_update(
    current_config: AppConfig,
    base_config: AppConfig,
    new_config: AppConfig,
) -> Result<AppConfig, String> {
    if new_config.user_dictionary != base_config.user_dictionary
        && current_config.user_dictionary != base_config.user_dictionary
        && current_config.user_dictionary != new_config.user_dictionary
    {
        return Err("別の画面でユーザ辞書が変更されました。辞書を開き直してください".into());
    }
    let mut current = serde_json::to_value(current_config).map_err(|error| error.to_string())?;
    let base = serde_json::to_value(base_config).map_err(|error| error.to_string())?;
    let updated = serde_json::to_value(new_config).map_err(|error| error.to_string())?;
    apply_config_delta(&mut current, &base, &updated);
    serde_json::from_value(current).map_err(|error| error.to_string())
}

fn update_config_impl(
    state: &AppState,
    base_config: AppConfig,
    new_config: AppConfig,
) -> Result<UpdateConfigResponse, String> {
    let _update_guard = state.config_update_lock.lock().unwrap();
    let _cross_process_guard = ConfigWriteGuard::acquire().map_err(|error| error.to_string())?;
    let current_config = match AppConfig::read() {
        Ok(config) => config,
        Err(error) if error.is_version_compatibility_error() => {
            eprintln!("Refusing to update incompatible settings: {error}");
            return Err(error.to_string());
        }
        Err(error) => {
            eprintln!("Failed to read latest settings before update: {error}");
            state.settings.lock().unwrap().clone()
        }
    };
    let new_config = merge_config_update(current_config.clone(), base_config, new_config)?;
    let changed = current_config != new_config;
    if changed {
        if current_config.zenzai.enable != new_config.zenzai.enable
            && shared::zenzai::uses_v32_model(&new_config)
        {
            // Enabling or disabling a v3.2-small setup (GPU or CPU) needs a
            // server restart to select DLLs and acquire or release the pinned handle.
            // Record the retry before saving, under the same cross-process lock.
            let path =
                PendingZenzaiRestart::path(&new_config.zenzai.backend, &new_config.zenzai.model)
                    .map_err(|e| e.to_string())?;
            PendingZenzaiRestart::write(&path).map_err(|e| e.to_string())?;
        }
        new_config.write().map_err(|error| error.to_string())?;
    }
    *state.settings.lock().unwrap() = new_config.clone();

    if changed {
        *state.server_config_dirty.lock().unwrap() = true;
    } else if !*state.server_config_dirty.lock().unwrap() {
        return Ok(UpdateConfigResponse {
            saved: true,
            server_applied: true,
            changed: false,
            config: new_config,
            message: None,
        });
    }

    let applied = ipc::IPCService::get_or_connect(&mut state.ipc.lock().unwrap())
        .and_then(|ipc| ipc.update_config());
    if let Err(error) = applied {
        eprintln!("Failed to notify IPC config update: {}", error);
        return Ok(UpdateConfigResponse {
            saved: true,
            server_applied: false,
            changed,
            config: new_config,
            message: Some(error.to_string()),
        });
    }

    *state.server_config_dirty.lock().unwrap() = false;
    Ok(UpdateConfigResponse {
        saved: true,
        server_applied: true,
        changed,
        config: new_config,
        message: None,
    })
}

#[tauri::command]
fn reset_learning_history(
    state: tauri::State<AppState>,
) -> Result<ResetLearningHistoryResponse, String> {
    Ok(reset_learning_history_impl(&state))
}

fn reset_learning_history_impl(state: &AppState) -> ResetLearningHistoryResponse {
    let reset = ipc::IPCService::get_or_connect(&mut state.ipc.lock().unwrap())
        .and_then(|ipc| ipc.reset_learning_memory());
    match reset {
        Err(error) => {
            eprintln!("Failed to reset learning memory: {}", error);
            return ResetLearningHistoryResponse {
                reset: false,
                server_applied: false,
                message: Some(error.to_string()),
            };
        }
        Ok(false) => {
            return ResetLearningHistoryResponse {
                reset: false,
                server_applied: true,
                message: Some("サーバー側で学習履歴の削除に失敗しました。".to_string()),
            }
        }
        Ok(true) => {}
    }

    ResetLearningHistoryResponse {
        reset: true,
        server_applied: true,
        message: None,
    }
}

#[tauri::command]
async fn restart_server(
    app: tauri::AppHandle,
    zenzai_backend: Option<String>,
    zenzai_model: Option<String>,
) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        restart_server_impl(
            &app.state::<AppState>(),
            zenzai_backend.as_deref(),
            zenzai_model.as_deref(),
        )
        .map_err(|error| format!("{error:#}"))
    })
    .await
    .map_err(|error| error.to_string())?
}

fn restart_server_impl(
    state: &AppState,
    zenzai_backend: Option<&str>,
    zenzai_model: Option<&str>,
) -> Result<bool, anyhow::Error> {
    restart_server_impl_with(
        state,
        zenzai_backend,
        zenzai_model,
        server_process::restart_server,
    )
}

// Settings may close after the backend/model is saved but before the new server is
// available. Keep this retry state outside settings.json (which the server reads).
#[derive(Debug, PartialEq, Eq)]
struct PendingZenzaiRestart(String);

impl PendingZenzaiRestart {
    fn path(backend: &str, model: &str) -> anyhow::Result<PathBuf> {
        let effective = shared::zenzai::effective_model(backend, model);
        let name = match (backend, effective) {
            ("cpu", shared::zenzai::MODEL_V35_XSMALL) => "zenzai-restart-cpu",
            ("cpu", shared::zenzai::MODEL_V32_SMALL) => "zenzai-restart-cpu-v3.2-small",
            ("cuda", _) => "zenzai-restart-cuda",
            ("vulkan", _) => "zenzai-restart-vulkan",
            _ => anyhow::bail!("Invalid Zenzai backend"),
        };
        Ok(AppConfig::settings_path()?.with_file_name(name))
    }

    fn read(path: &std::path::Path) -> Option<Self> {
        std::fs::read_to_string(path).ok().map(Self)
    }

    fn for_selection(backend: &str, model: &str) -> Option<(PathBuf, Self)> {
        let path = Self::path(backend, model).ok()?;
        let attempt = Self::read(&path)?;
        Some((path, attempt))
    }

    fn is_download_only(&self) -> bool {
        self.0.starts_with("download:")
    }

    fn write(path: &std::path::Path) -> anyhow::Result<Self> {
        Self::write_with_reason(path, "config")
    }

    fn write_download(path: &std::path::Path) -> anyhow::Result<Self> {
        Self::write_with_reason(path, "download")
    }

    fn write_with_reason(path: &std::path::Path, reason: &str) -> anyhow::Result<Self> {
        use std::io::Write as _;

        let directory = path.parent().context("Missing settings directory")?;
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        let token = file
            .path()
            .file_name()
            .context("Missing restart marker filename")?
            .to_string_lossy();
        let pending = Self(format!("{reason}:{token}"));
        file.write_all(pending.0.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(pending)
    }

    fn clear_if_current(&self, path: &std::path::Path) -> anyhow::Result<()> {
        // Restart and reconnect run outside the cross-process settings guard.
        // Do not clear a newer apply attempt made by another settings process.
        let _cross_process_guard = ConfigWriteGuard::acquire()?;
        if Self::read(path).as_ref() == Some(self) {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

fn restart_server_impl_with(
    state: &AppState,
    zenzai_backend: Option<&str>,
    zenzai_model: Option<&str>,
    restart_process: impl FnOnce(&AppConfig) -> Result<(), anyhow::Error>,
) -> Result<bool, anyhow::Error> {
    if zenzai_backend.is_some_and(|backend| !matches!(backend, "cpu" | "cuda" | "vulkan")) {
        anyhow::bail!("Invalid Zenzai backend");
    }
    if zenzai_model.is_some_and(|model| !shared::zenzai::is_valid_model(model)) {
        anyhow::bail!("Invalid Zenzai model");
    }
    let _update_guard = state.config_update_lock.lock().unwrap();
    let (config, pending_restart) = {
        let _cross_process_guard = ConfigWriteGuard::acquire()?;
        let mut config = match AppConfig::read() {
            Ok(config) => config,
            Err(error) if zenzai_backend.is_none() && zenzai_model.is_none() => {
                eprintln!("Failed to refresh settings before server restart: {error}");
                state.settings.lock().unwrap().clone()
            }
            Err(error) => return Err(error).context("Failed to read settings for Zenzai change"),
        };
        let mut pending =
            PendingZenzaiRestart::for_selection(&config.zenzai.backend, &config.zenzai.model);
        if zenzai_backend.is_some() || zenzai_model.is_some() {
            let next_backend = zenzai_backend.unwrap_or(&config.zenzai.backend).to_owned();
            if !matches!(next_backend.as_str(), "cpu" | "cuda" | "vulkan") {
                anyhow::bail!("Invalid Zenzai backend");
            }
            if matches!(next_backend.as_str(), "cuda" | "vulkan")
                && zenzai_model == Some(shared::zenzai::MODEL_V35_XSMALL)
            {
                anyhow::bail!("Zenz v3.5-xsmall is CPU-only");
            }
            let next_model = shared::zenzai::effective_model(
                &next_backend,
                zenzai_model.unwrap_or(&config.zenzai.model),
            )
            .to_owned();
            let changed =
                next_backend != config.zenzai.backend || next_model != config.zenzai.model;
            if !changed && pending.is_none() {
                return Ok(false);
            }
            let path = PendingZenzaiRestart::path(&next_backend, &next_model)?;
            // Keep the prior selection's marker until its replacement is saved.
            // If Settings closes mid-save, only the saved value's marker is used.
            let attempt =
                PendingZenzaiRestart::write(&path).context("Failed to save Zenzai settings")?;
            if changed {
                // The launcher selects the runtime DLL directory and model on process start.
                config.zenzai.backend = next_backend;
                config.zenzai.model = next_model;
                if let Err(error) = config.write() {
                    let _ = std::fs::remove_file(&path);
                    return Err(error).context("Failed to save Zenzai settings");
                }
                if let Some((old_path, _)) = pending {
                    if old_path != path {
                        let _ = std::fs::remove_file(old_path);
                    }
                }
                *state.server_config_dirty.lock().unwrap() = true;
            }
            pending = Some((path, attempt));
        }
        *state.settings.lock().unwrap() = config.clone();
        (config, pending)
    };

    restart_process(&config)?;

    let ipc = ipc::IPCService::new_with_timeout(Duration::from_secs(10))
        .context("Server restarted, but IPC reconnect failed")?;
    *state.ipc.lock().unwrap() = Some(ipc);
    *state.server_config_dirty.lock().unwrap() = false;
    if let Some((path, pending)) = pending_restart {
        if let Err(error) = pending.clear_if_current(&path) {
            eprintln!("Failed to clear Zenzai restart marker: {error:#}");
        }
    }

    Ok(true)
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct Capability {
    cpu: bool,
    cuda: bool,
    vulkan: bool,
}

#[tauri::command]
fn check_capability() -> Capability {
    // cuda:
    // cudart64_12.dll
    // cublas64_12.dll

    // vulkan:
    // vulkan-1.dllの存在確認

    let mut capability = Capability {
        cpu: shared::zenzai_cpu_backend_supported(),
        cuda: false,
        vulkan: false,
    };

    // Check for CUDA availability
    let cuda_files = ["cudart64_12.dll", "cublas64_12.dll"];
    let cuda_available = cuda_files.iter().all(|file| {
        // Check if the file exists in system path or in the current directory
        std::env::var("PATH")
            .unwrap_or_default()
            .split(';')
            .map(PathBuf::from)
            .chain(std::iter::once(std::env::current_dir().unwrap_or_default()))
            .any(|path| path.join(file).exists())
    });
    capability.cuda = cuda_available;

    // Check for Vulkan availability
    let vulkan_file = "vulkan-1.dll";
    let vulkan_available = std::env::var("PATH")
        .unwrap_or_default()
        .split(';')
        .map(PathBuf::from)
        .chain(std::iter::once(std::env::current_dir().unwrap_or_default()))
        .any(|path| path.join(vulkan_file).exists());
    capability.vulkan = vulkan_available;

    capability
}

#[tauri::command]
fn get_default_romaji_rows() -> Vec<RomajiRule> {
    shared::get_default_romaji_rows()
}

#[tauri::command]
async fn check_for_updates() -> Result<updater::UpdateCheckResponse, String> {
    updater::check_for_updates()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn start_update() -> Result<updater::UpdateStartResponse, String> {
    updater::download_and_launch_update()
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn take_update_install_result() -> Result<Option<updater::UpdateInstallResult>, String> {
    updater::take_update_install_result().map_err(|error| error.to_string())
}

/// Runs the production updater without starting the Tauri UI for Windows VM
/// verification. The marker must be created beside the protected executable by
/// an administrator, so normal users cannot turn environment overrides into an
/// unattended update trigger.
pub fn run_updater_integration_test() -> Result<updater::UpdateStartResponse, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let install_dir = executable
        .parent()
        .ok_or_else(|| "failed to resolve frontend install directory".to_string())?;
    let marker = install_dir.join(".azookey-updater-integration-test");
    if !marker.is_file() {
        return Err(format!(
            "protected updater integration marker is missing: {}",
            marker.display()
        ));
    }

    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime
        .block_on(updater::download_and_launch_update_for_integration_test())
        .map_err(|error| error.to_string())
}

/// Runs the protected updater helper copy. The helper reopens and hashes the
/// downloaded installer while denying write/delete sharing, then holds that
/// handle until Windows has created the elevated installer process.
pub fn run_updater_helper() -> Result<(), String> {
    updater::run_installer_helper_cli(std::env::args_os().skip(2))
        .map_err(|error| error.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let initial_route = parse_initial_route_from_args(std::env::args().skip(1));
    let app_state = AppState::new(initial_route);

    tauri::Builder::default()
        .manage(app_state)
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            greet,
            get_config,
            get_zenzai_settings,
            has_jev_api_key,
            save_jev_api_key,
            delete_jev_api_key,
            check_jev_api_key,
            take_config_startup_notice,
            get_initial_route,
            update_config,
            check_capability,
            get_default_romaji_rows,
            check_for_updates,
            start_update,
            take_update_install_result,
            restart_server,
            gpu_model::gpu_model_status,
            gpu_model::download_gpu_model,
            gpu_model::cancel_gpu_model,
            gpu_model::delete_gpu_model,
            reset_learning_history,
            default_ime::get_default_ime_status,
            default_ime::set_default_ime,
            default_ime::open_windows_keyboard_settings
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
pub(crate) fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, ffi::OsString, fs, io, path::Path, sync::MutexGuard};

    fn env_lock() -> MutexGuard<'static, ()> {
        crate::test_env_lock()
    }

    struct AppDataGuard {
        _guard: MutexGuard<'static, ()>,
        previous: Option<OsString>,
    }

    impl AppDataGuard {
        fn set(path: &Path) -> Self {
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

        fn unset() -> Self {
            let guard = env_lock();
            let previous = env::var_os("APPDATA");
            unsafe {
                env::remove_var("APPDATA");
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

    fn test_state() -> AppState {
        AppState {
            settings: Mutex::new(AppConfig::default()),
            ipc: Mutex::new(None),
            config_update_lock: Mutex::new(()),
            server_config_dirty: Mutex::new(false),
            startup_notice: Mutex::new(None),
            initial_route: None,
        }
    }

    #[test]
    fn parse_initial_route_only_allows_exact_about_flag() {
        assert_eq!(
            parse_initial_route_from_args(["--page=about"]),
            Some("/about".to_string())
        );
        assert_eq!(
            parse_initial_route_from_args(["--foo", "--page=about"]),
            Some("/about".to_string())
        );
        assert_eq!(parse_initial_route_from_args(["--page=advanced"]), None);
        assert_eq!(parse_initial_route_from_args(["--page=about/extra"]), None);
        assert_eq!(parse_initial_route_from_args(Vec::<&str>::new()), None);
    }

    #[test]
    fn update_config_reports_saved_when_server_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        let mut config = AppConfig::default();
        config.zenzai.enable = true;

        let result = update_config_impl(&state, AppConfig::default(), config).unwrap();

        assert!(result.saved);
        assert!(!result.server_applied);
        assert!(result.changed);
        assert!(result.message.is_some());
        assert!(temp.path().join("Azookey").join("settings.json").exists());
        assert!(state.settings.lock().unwrap().zenzai.enable);
    }

    #[test]
    fn update_config_skips_disk_and_server_for_unchanged_settings() {
        let _appdata = AppDataGuard::unset();
        let state = test_state();

        let config = AppConfig::default();
        let result = update_config_impl(&state, config.clone(), config).unwrap();

        assert!(result.saved);
        assert!(result.server_applied);
        assert!(!result.changed);
        assert!(result.message.is_none());
    }

    #[test]
    fn update_config_returns_error_when_save_fails() {
        let _appdata = AppDataGuard::unset();
        let state = test_state();
        let mut config = AppConfig::default();
        config.zenzai.enable = true;

        let error = update_config_impl(&state, AppConfig::default(), config)
            .expect_err("save failure should be returned to the UI");

        assert!(error.contains("APPDATA"));
        assert!(!state.settings.lock().unwrap().zenzai.enable);
    }

    #[test]
    fn unchanged_settings_remain_pending_after_server_apply_failure() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        let mut config = AppConfig::default();
        config.zenzai.profile = "profile".to_string();

        let first = update_config_impl(&state, AppConfig::default(), config.clone()).unwrap();
        let retry = update_config_impl(&state, config.clone(), config).unwrap();

        assert!(first.changed);
        assert!(!first.server_applied);
        assert!(!retry.changed);
        assert!(!retry.server_applied);
        assert!(*state.server_config_dirty.lock().unwrap());
    }

    #[test]
    fn conflicting_dictionary_updates_preserve_the_first_save() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        let base = AppConfig::default();
        let mut first = base.clone();
        first
            .user_dictionary
            .entries
            .push(shared::UserDictionaryEntry {
                reading: "よみ".into(),
                word: "先".into(),
            });
        let mut second = first.clone();
        second.user_dictionary.entries[0].word = "後".into();
        update_config_impl(&state, base.clone(), first.clone()).unwrap();
        assert!(update_config_impl(&state, base, second).is_err());
        assert_eq!(
            AppConfig::read().unwrap().user_dictionary,
            first.user_dictionary
        );
    }

    #[test]
    fn stale_full_config_update_preserves_newer_unrelated_fields() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        let base = AppConfig::default();
        let mut current = base.clone();
        current.zenzai.profile = "newer profile".to_string();
        current.write().unwrap();
        let mut stale_update = base.clone();
        stale_update.shortcuts.eisu_toggle = true;

        let result = update_config_impl(&state, base, stale_update).unwrap();

        assert!(result.changed);
        assert_eq!(result.config.zenzai.profile, "newer profile");
        assert!(result.config.shortcuts.eisu_toggle);
        let persisted = AppConfig::read().unwrap();
        assert_eq!(persisted.zenzai.profile, "newer profile");
        assert!(persisted.shortcuts.eisu_toggle);
    }

    #[test]
    fn update_config_rejects_future_version_without_modifying_the_file() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let config_root = temp.path().join("Azookey");
        fs::create_dir_all(&config_root).unwrap();
        let config_path = config_root.join("settings.json");
        let future_settings = r#"{
            "version": "0.1.4",
            "zenzai": "future-schema",
            "future_only": { "must_be_preserved": true }
        }"#;
        fs::write(&config_path, future_settings).unwrap();
        let state = test_state();
        let mut update = AppConfig::default();
        update.zenzai.enable = true;

        let error = update_config_impl(&state, AppConfig::default(), update)
            .expect_err("future-version settings must be read-only");

        assert!(error.contains("newer than supported"));
        assert_eq!(fs::read_to_string(config_path).unwrap(), future_settings);
        assert!(!state.settings.lock().unwrap().zenzai.enable);
    }

    #[test]
    fn reset_learning_history_reports_unavailable_server() {
        let state = test_state();

        let result = reset_learning_history_impl(&state);

        assert!(!result.reset);
        assert!(!result.server_applied);
        assert!(result.message.is_some());
    }

    #[test]
    fn restart_server_keeps_existing_ipc_when_restart_fails() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        *state.ipc.lock().unwrap() = Some(ipc::IPCService::new_for_test());

        let error = restart_server_impl(&state, None, None)
            .expect_err("missing server exe should fail restart");

        assert!(error.to_string().contains("Server executable not found"));
        assert!(state.ipc.lock().unwrap().is_some());
    }

    #[cfg(windows)]
    #[test]
    fn restart_server_releases_config_guard_before_process_request() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();

        let error = restart_server_impl_with(&state, None, None, |_| {
            let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
            let waiter = std::thread::spawn(move || {
                let _guard = ConfigWriteGuard::acquire().unwrap();
                acquired_tx.send(()).unwrap();
            });

            acquired_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("launcher-side config load must not wait for the frontend restart lock");
            waiter.join().unwrap();
            Err(anyhow::anyhow!("stop after lock-scope assertion"))
        })
        .expect_err("injected restart failure should be returned");

        assert!(error.to_string().contains("lock-scope assertion"));
    }

    #[test]
    fn selecting_unchanged_backend_and_model_skips_restart() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        let current = AppConfig::default();
        current.write().unwrap();

        let restarted = restart_server_impl_with(
            &state,
            Some(&current.zenzai.backend),
            Some(&current.zenzai.model),
            |_| {
                panic!("an unchanged backend and model must not restart the server");
            },
        )
        .unwrap();

        assert!(!restarted);
        assert!(!get_zenzai_settings_impl(&state).backend_restart_pending);
    }

    #[test]
    fn changing_zenzai_model_on_cpu_persists_and_keeps_retry_marker() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let mut current = AppConfig::default();
        current.zenzai.backend = "cpu".into();
        current.zenzai.model = shared::zenzai::MODEL_V35_XSMALL.into();
        current.write().unwrap();

        for _ in 0..2 {
            let state = test_state();
            let error = restart_server_impl_with(
                &state,
                Some("cpu"),
                Some(shared::zenzai::MODEL_V32_SMALL),
                |config| {
                    let saved = AppConfig::read().unwrap();
                    assert_eq!(&saved, config);
                    assert_eq!(saved.zenzai.backend, "cpu");
                    assert_eq!(saved.zenzai.model, shared::zenzai::MODEL_V32_SMALL);
                    anyhow::bail!("injected restart failure")
                },
            )
            .expect_err("report failure and preserve retry marker for CPU+v3.2");
            assert_eq!(error.to_string(), "injected restart failure");
            let settings = get_zenzai_settings_impl(&state);
            assert_eq!(settings.zenzai.backend, "cpu");
            assert_eq!(settings.zenzai.model, shared::zenzai::MODEL_V32_SMALL);
            assert!(settings.backend_restart_pending);
        }
        assert!(
            PendingZenzaiRestart::path("cpu", shared::zenzai::MODEL_V32_SMALL)
                .unwrap()
                .exists()
        );
    }

    #[test]
    fn rejecting_cpu_only_model_on_gpu_backend_does_not_mutate_config() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        AppConfig::default().write().unwrap();

        let error = restart_server_impl_with(
            &state,
            Some("vulkan"),
            Some(shared::zenzai::MODEL_V35_XSMALL),
            |_| panic!("must not restart for invalid GPU+v3.5 pair"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("CPU-only"));
        assert_eq!(AppConfig::read().unwrap().zenzai.backend, "cpu");
    }

    #[test]
    fn profile_update_preserves_model_changed_in_another_window() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        let base = AppConfig::default();
        let mut current = base.clone();
        current.zenzai.model = shared::zenzai::MODEL_V32_SMALL.into();
        current.write().unwrap();
        let mut profile_only = base.clone();
        profile_only.zenzai.profile = "updated profile".into();

        let result = update_config_impl(&state, base, profile_only).unwrap();
        assert_eq!(result.config.zenzai.model, shared::zenzai::MODEL_V32_SMALL);
        assert_eq!(result.config.zenzai.profile, "updated profile");
    }

    #[test]
    fn toggling_enable_on_cpu_v32_writes_restart_marker() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        let mut base = AppConfig::default();
        base.zenzai.enable = true;
        base.zenzai.backend = "cpu".into();
        base.zenzai.model = shared::zenzai::MODEL_V32_SMALL.into();
        base.write().unwrap();

        let mut disabled = base.clone();
        disabled.zenzai.enable = false;
        update_config_impl(&state, base, disabled).unwrap();

        assert!(get_zenzai_settings_impl(&state).backend_restart_pending);
    }

    #[test]
    fn changing_zenzai_backend_persists_latest_config_before_restarting() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let mut current = AppConfig::default();
        current.zenzai.backend = "cpu".into();
        current.zenzai.profile = "latest profile".into();
        current.write().unwrap();

        for _ in 0..2 {
            // Reopening Settings creates fresh AppState; the saved backend must
            // still be retryable even when it already matches settings.json.
            let state = test_state();
            let error = restart_server_impl_with(&state, Some("vulkan"), None, |config| {
                let saved = AppConfig::read().unwrap();
                assert_eq!(&saved, config);
                assert_eq!(saved.zenzai.backend, "vulkan");
                assert_eq!(saved.zenzai.model, shared::zenzai::MODEL_V32_SMALL);
                assert_eq!(saved.zenzai.profile, "latest profile");
                anyhow::bail!("injected restart failure")
            })
            .expect_err("report the failure and preserve the saved backend for retry");
            assert_eq!(error.to_string(), "injected restart failure");
            let settings = get_zenzai_settings_impl(&state);
            assert_eq!(settings.zenzai.backend, "vulkan");
            assert_eq!(settings.zenzai.model, shared::zenzai::MODEL_V32_SMALL);
            assert!(settings.backend_restart_pending);
        }
    }

    #[test]
    fn completing_old_restart_does_not_clear_new_attempt() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let path = PendingZenzaiRestart::path("vulkan", shared::zenzai::MODEL_V32_SMALL).unwrap();
        let old = PendingZenzaiRestart::write(&path).unwrap();
        let newer = PendingZenzaiRestart::write(&path).unwrap();

        old.clear_if_current(&path).unwrap();
        assert_eq!(PendingZenzaiRestart::read(&path), Some(newer));
        let current = PendingZenzaiRestart::read(&path).unwrap();
        current.clear_if_current(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn interrupted_save_keeps_retry_for_the_still_saved_backend() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let mut current = AppConfig::default();
        current.zenzai.backend = "vulkan".into();
        current.zenzai.model = shared::zenzai::MODEL_V32_SMALL.into();
        current.write().unwrap();
        PendingZenzaiRestart::write(
            &PendingZenzaiRestart::path("vulkan", shared::zenzai::MODEL_V32_SMALL).unwrap(),
        )
        .unwrap();
        // Prepare CPU, then simulate the settings process closing before saving it.
        PendingZenzaiRestart::write(
            &PendingZenzaiRestart::path("cpu", shared::zenzai::MODEL_V35_XSMALL).unwrap(),
        )
        .unwrap();

        let state = test_state();
        let settings = get_zenzai_settings_impl(&state);
        assert_eq!(settings.zenzai.backend, "vulkan");
        assert!(settings.backend_restart_pending);
        let error = restart_server_impl_with(
            &state,
            Some("vulkan"),
            Some(shared::zenzai::MODEL_V32_SMALL),
            |config| {
                assert_eq!(config.zenzai.backend, "vulkan");
                anyhow::bail!("retry reached the restart step");
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "retry reached the restart step");
    }

    #[test]
    fn changing_zenzai_backend_does_not_restart_if_saving_fails() {
        let temp = tempfile::tempdir().unwrap();
        let _appdata = AppDataGuard::set(temp.path());
        let state = test_state();
        // The settings directory is occupied by a file. Reading sees no settings,
        // but writing the default config with the new backend cannot succeed.
        fs::write(temp.path().join("Azookey"), "not a directory").unwrap();

        let error = restart_server_impl_with(&state, Some("vulkan"), None, |_| {
            panic!("must not restart when the backend could not be saved");
        })
        .expect_err("settings must be saved before the restart");
        assert_eq!(error.to_string(), "Failed to save Zenzai settings");
        assert!(!*state.server_config_dirty.lock().unwrap());
        assert!(!get_zenzai_settings_impl(&state).backend_restart_pending);
    }

    #[test]
    fn recovery_notice_includes_backup_path() {
        let recovery = ConfigRecovery {
            original_path: PathBuf::from("settings.json"),
            backup_path: PathBuf::from("settings.json.broken-20260524120000"),
        };

        let notice = notice_from_recovery(&recovery);

        assert_eq!(notice.kind, "recovered");
        assert_eq!(
            notice.backup_path.as_deref(),
            Some("settings.json.broken-20260524120000")
        );
    }

    #[test]
    fn rewrite_error_notice_keeps_loaded_config_message() {
        let result = AppConfigLoadResult {
            config: AppConfig::default(),
            recovery: None,
            rewrite_error: Some(ConfigError::WriteTemp {
                path: PathBuf::from("settings.json.tmp-test"),
                source: io::Error::new(io::ErrorKind::PermissionDenied, "test write failure"),
            }),
        };

        let notice = notice_from_load_result(&result).unwrap();

        assert_eq!(notice.kind, "rewrite_error");
        assert!(notice.message.contains("設定は読み込めました"));
        assert!(notice.backup_path.is_none());
    }

    #[test]
    fn future_version_notice_explains_read_only_fallback() {
        let error = ConfigError::FutureVersion {
            path: PathBuf::from("settings.json"),
            stored: "0.1.4".to_string(),
            current: "0.1.3".to_string(),
        };

        let notice = notice_from_load_error(&error);

        assert_eq!(notice.kind, "future_version");
        assert!(notice.message.contains("version 0.1.4"));
        assert!(notice.message.contains("書き換えず"));
        assert!(notice.message.contains("新しいバージョン"));
        assert!(notice.backup_path.is_none());
    }
}
