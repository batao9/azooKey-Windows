use super::UpdateInstallResult;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const UPDATE_RESULT_FILENAME: &str = "update-result.json";
const UPDATE_RESULT_REGISTRY_KEY: &str = r"Software\Azookey";
#[cfg(windows)]
const UPDATE_RESULT_REGISTRY_VALUE: &str = "UpdateResultJson";
#[cfg(windows)]
const PENDING_UPDATE_REQUEST_REGISTRY_VALUE: &str = "PendingUpdateRequestId";

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub(super) struct ProtectedUpdateResult {
    pub(super) request_id: String,
    pub(super) result: UpdateInstallResult,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UpdateResultTarget {
    pub(super) user_sid: String,
    pub(super) request_id: String,
}

pub(super) fn select_update_result_data(
    protected_result: Option<String>,
    legacy_path: &Path,
) -> Result<Option<(String, bool)>> {
    if let Some(data) = protected_result {
        return Ok(Some((data, false)));
    }
    if legacy_path.exists() {
        let data = fs::read_to_string(legacy_path)
            .with_context(|| format!("failed to read update result: {}", legacy_path.display()))?;
        return Ok(Some((data, true)));
    }
    Ok(None)
}

pub(super) fn normalize_update_install_result(result: &mut UpdateInstallResult) {
    if result.exit_code == Some(3010) {
        result.status = "success".to_string();
        result.needs_restart = true;
    }

    if result.status == "success" {
        result.message = if result.needs_restart {
            "更新が完了しました。Windows の再起動が必要です。".to_string()
        } else {
            "更新が完了しました。".to_string()
        };
        return;
    }

    if result.status == "failed" {
        if let Some(exit_code) = result.exit_code {
            result.message = format!("更新に失敗しました。終了コード: {exit_code}");
        }
    }
}

fn app_data_dir() -> Result<PathBuf> {
    let appdata = env::var_os("APPDATA").ok_or_else(|| anyhow!("APPDATA is not set"))?;
    Ok(PathBuf::from(appdata).join("Azookey"))
}

pub(super) fn update_result_path() -> Result<PathBuf> {
    let dir = app_data_dir()?;
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create app data dir: {}", dir.display()))?;
    Ok(dir.join(UPDATE_RESULT_FILENAME))
}

fn new_update_request_id() -> Result<String> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before UNIX epoch")?
        .as_nanos();
    Ok(format!("{:x}-{:x}", std::process::id(), nonce))
}

pub(super) fn is_supported_user_sid(value: &str) -> bool {
    let Some(rest) = value
        .strip_prefix("S-1-5-21-")
        .or_else(|| value.strip_prefix("S-1-12-1-"))
    else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
        && rest.split('-').all(|part| !part.is_empty())
}

pub(super) fn is_update_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

#[cfg(windows)]
fn current_user_sid_string() -> Result<String> {
    use windows::{
        core::PWSTR,
        Win32::{
            Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL},
            Security::{
                Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, TOKEN_QUERY,
                TOKEN_USER,
            },
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .context("failed to open updater process token")?;
        let result = (|| -> Result<String> {
            let mut token_info_length = 0;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut token_info_length);
            if token_info_length == 0 {
                return Err(anyhow!("failed to get updater user SID size"));
            }

            let mut token_info = vec![0_u8; token_info_length as usize];
            GetTokenInformation(
                token,
                TokenUser,
                Some(token_info.as_mut_ptr().cast()),
                token_info_length,
                &mut token_info_length,
            )
            .context("failed to get updater user SID")?;
            let token_user = &*(token_info.as_ptr() as *const TOKEN_USER);
            let mut sid_string = PWSTR::null();
            ConvertSidToStringSidW(token_user.User.Sid, &mut sid_string)
                .context("failed to convert updater user SID")?;
            let result = sid_string
                .to_string()
                .context("failed to decode updater user SID");
            let _ = LocalFree(HLOCAL(sid_string.as_ptr().cast()));
            result
        })();
        let _ = CloseHandle(token);
        result
    }
}

#[cfg(not(windows))]
fn current_user_sid_string() -> Result<String> {
    Ok("S-1-5-21-0".to_string())
}

#[cfg(windows)]
pub(super) fn prepare_update_result_target() -> Result<UpdateResultTarget> {
    let user_sid = current_user_sid_string()?;
    if !is_supported_user_sid(&user_sid) {
        return Err(anyhow!("unsupported updater user SID: {user_sid}"));
    }
    let request_id = new_update_request_id()?;
    let key = windows_registry::CURRENT_USER
        .create(UPDATE_RESULT_REGISTRY_KEY)
        .context("failed to create updater request registry key")?;
    key.set_string(PENDING_UPDATE_REQUEST_REGISTRY_VALUE, &request_id)
        .context("failed to write updater request id")?;
    Ok(UpdateResultTarget {
        user_sid,
        request_id,
    })
}

#[cfg(not(windows))]
pub(super) fn prepare_update_result_target() -> Result<UpdateResultTarget> {
    Ok(UpdateResultTarget {
        user_sid: current_user_sid_string()?,
        request_id: new_update_request_id()?,
    })
}

pub(super) fn delete_legacy_update_result(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() || metadata.file_type().is_symlink() => {
            fs::remove_file(path).with_context(|| {
                format!("failed to remove legacy update result: {}", path.display())
            })?;
        }
        Ok(_) => {
            return Err(anyhow!(
                "legacy update result is not a file: {}",
                path.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("failed to inspect legacy update result: {}", path.display())
            });
        }
    }

    if fs::symlink_metadata(path).is_ok() {
        return Err(anyhow!(
            "legacy update result still exists after deletion: {}",
            path.display()
        ));
    }
    Ok(())
}

pub(super) fn completed_at_string() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    format!("unix:{seconds}")
}

#[cfg(not(windows))]
pub(super) fn write_update_result(
    path: &Path,
    result: &UpdateInstallResult,
    _target: &UpdateResultTarget,
) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("update result path has no parent"))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create update result dir: {}", parent.display()))?;
    let temporary = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(result).context("failed to serialize update result")?;
    fs::write(&temporary, data)
        .with_context(|| format!("failed to write update result: {}", temporary.display()))?;
    if path.exists() {
        fs::remove_file(path)
            .with_context(|| format!("failed to replace update result: {}", path.display()))?;
    }
    fs::rename(&temporary, path)
        .with_context(|| format!("failed to publish update result: {}", path.display()))?;
    Ok(())
}

#[cfg(windows)]
pub(super) fn write_update_result(
    _path: &Path,
    result: &UpdateInstallResult,
    target: &UpdateResultTarget,
) -> Result<()> {
    let registry_path = user_update_result_registry_path(&target.user_sid)?;
    let envelope = ProtectedUpdateResult {
        request_id: target.request_id.clone(),
        result: result.clone(),
    };
    let data = serde_json::to_string_pretty(&envelope)
        .context("failed to serialize protected update result")?;
    let key = windows_registry::USERS
        .create(&registry_path)
        .context("failed to open launching user updater result registry key")?;
    let pending_request = key
        .get_string(PENDING_UPDATE_REQUEST_REGISTRY_VALUE)
        .context("launching user has no pending updater request")?;
    if pending_request != target.request_id {
        return Err(anyhow!(
            "launching user's pending updater request does not match helper request"
        ));
    }
    key.set_string(UPDATE_RESULT_REGISTRY_VALUE, &data)
        .context("failed to write launching user updater result registry value")?;
    Ok(())
}

#[cfg(windows)]
pub(super) fn read_protected_update_result() -> Result<Option<String>> {
    let Some(request_id) = read_pending_update_request()? else {
        return Ok(None);
    };
    let key = match windows_registry::CURRENT_USER.open(UPDATE_RESULT_REGISTRY_KEY) {
        Ok(key) => key,
        Err(_) => return Ok(None),
    };
    let data = match key.get_string(UPDATE_RESULT_REGISTRY_VALUE) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    select_protected_update_result(&data, &request_id)
}

#[cfg(not(windows))]
pub(super) fn read_protected_update_result() -> Result<Option<String>> {
    Ok(None)
}

pub(super) fn select_protected_update_result(
    data: &str,
    request_id: &str,
) -> Result<Option<String>> {
    let envelope: ProtectedUpdateResult = serde_json::from_str(data)
        .context("failed to parse launching user updater result registry value")?;
    if envelope.request_id != request_id {
        return Ok(None);
    }
    serde_json::to_string(&envelope.result)
        .map(Some)
        .context("failed to serialize selected updater result")
}

#[cfg(windows)]
fn read_pending_update_request() -> Result<Option<String>> {
    let key = match windows_registry::CURRENT_USER.open(UPDATE_RESULT_REGISTRY_KEY) {
        Ok(key) => key,
        Err(_) => return Ok(None),
    };
    match key.get_string(PENDING_UPDATE_REQUEST_REGISTRY_VALUE) {
        Ok(value) if is_update_request_id(&value) => Ok(Some(value)),
        Ok(_) => Err(anyhow!("invalid pending updater request id")),
        Err(_) => Ok(None),
    }
}

pub(super) fn user_update_result_registry_path(user_sid: &str) -> Result<String> {
    if !is_supported_user_sid(user_sid) {
        return Err(anyhow!("unsupported updater result user SID: {user_sid}"));
    }
    Ok(format!("{user_sid}\\{UPDATE_RESULT_REGISTRY_KEY}"))
}

#[cfg(windows)]
pub(super) fn clear_protected_update_result() -> Result<()> {
    let key = windows_registry::CURRENT_USER
        .create(UPDATE_RESULT_REGISTRY_KEY)
        .context("failed to open updater request registry key for deletion")?;
    let _ = key.remove_value(PENDING_UPDATE_REQUEST_REGISTRY_VALUE);
    let _ = key.remove_value(UPDATE_RESULT_REGISTRY_VALUE);
    if key
        .get_string(PENDING_UPDATE_REQUEST_REGISTRY_VALUE)
        .is_ok()
        || key.get_string(UPDATE_RESULT_REGISTRY_VALUE).is_ok()
    {
        return Err(anyhow!("failed to remove updater result/request values"));
    }
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn clear_protected_update_result() -> Result<()> {
    Ok(())
}
