mod download;
mod helper;
mod release;
mod result_store;
#[cfg(test)]
mod tests;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

pub use helper::run_installer_helper_cli;

const INSTALLER_ASSET_NAME: &str = "azookey-setup.exe";
const SHA256SUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct UpdateCheckResponse {
    pub current_version: String,
    pub latest_version: String,
    pub latest_tag: String,
    pub release_name: String,
    pub release_url: String,
    pub update_available: bool,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct UpdateStartResponse {
    pub latest_version: String,
    pub installer_path: String,
    pub result_path: String,
    pub install_log_path: String,
    pub launched: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct UpdateInstallResult {
    pub status: String,
    pub exit_code: Option<i32>,
    pub needs_restart: bool,
    pub message: String,
    pub completed_at: String,
    pub installer_path: Option<String>,
    pub install_log_path: Option<String>,
}

pub async fn check_for_updates() -> Result<UpdateCheckResponse> {
    let release = release::fetch_latest_release().await?;
    let response = release::update_check_response(&release)?;
    #[cfg(windows)]
    if !release::has_env_override() {
        let _ = shared::update_status::store::record_update_check_success(
            shared::APP_BUILD_VERSION,
            &response.latest_version,
            shared::update_status::now_unix_secs(),
        );
    }
    Ok(response)
}

pub async fn download_and_launch_update() -> Result<UpdateStartResponse> {
    download_and_launch_update_impl(false).await
}

pub async fn download_and_launch_update_for_integration_test() -> Result<UpdateStartResponse> {
    download_and_launch_update_impl(true).await
}

async fn download_and_launch_update_impl(silent_installer: bool) -> Result<UpdateStartResponse> {
    let release = release::fetch_latest_release().await?;
    let check = release::update_check_response(&release)?;
    if !check.update_available {
        return Err(anyhow!("利用可能な更新はありません"));
    }

    let assets = release::select_release_assets(&release.assets)?;
    let client = release::http_client()?;
    let sha256sums = download::download_text(&client, &assets.sha256sums_url).await?;
    let expected_hash = download::parse_sha256sum(&sha256sums, INSTALLER_ASSET_NAME)?;

    let staging_dir = download::updater_staging_dir()?;
    fs::create_dir_all(&staging_dir).with_context(|| {
        format!(
            "failed to create update staging dir: {}",
            staging_dir.display()
        )
    })?;
    let installer_path = staging_dir.join(INSTALLER_ASSET_NAME);
    let actual_hash =
        match download::download_file_with_sha256(&client, &assets.installer_url, &installer_path)
            .await
        {
            Ok(hash) => hash,
            Err(error) => {
                download::cleanup_owned_update_staging(&installer_path);
                return Err(error);
            }
        };
    if !download::hashes_match(&expected_hash, &actual_hash) {
        download::cleanup_owned_update_staging(&installer_path);
        return Err(anyhow!(
            "installer hash mismatch: expected {}, actual {}",
            expected_hash,
            actual_hash
        ));
    }

    let launch_result = (|| -> Result<(PathBuf, PathBuf)> {
        let result_path = result_store::update_result_path()?;
        let install_log_path = staging_dir.join("azookey-update-install.log");
        result_store::delete_legacy_update_result(&result_path)?;
        let result_target = result_store::prepare_update_result_target()?;
        if let Err(error) = helper::launch_installer_helper(
            &installer_path,
            &expected_hash,
            &result_path,
            &install_log_path,
            silent_installer,
            &result_target,
        ) {
            let _ = result_store::clear_protected_update_result();
            return Err(error);
        }
        Ok((result_path, install_log_path))
    })();
    let (result_path, install_log_path) = match launch_result {
        Ok(paths) => paths,
        Err(error) => {
            download::cleanup_owned_update_staging(&installer_path);
            return Err(error);
        }
    };

    Ok(UpdateStartResponse {
        latest_version: check.latest_version,
        installer_path: installer_path.display().to_string(),
        result_path: result_path.display().to_string(),
        install_log_path: install_log_path.display().to_string(),
        launched: true,
    })
}

pub fn take_update_install_result() -> Result<Option<UpdateInstallResult>> {
    let path = result_store::update_result_path()?;
    // The elevated helper writes the current result to the launching user's
    // explicit HKEY_USERS hive, rather than its own HKCU. The request id stored
    // by that user before elevation prevents a stale helper from publishing to
    // a newer update request. Prefer it over the pre-#129 AppData file.
    let Some((data, from_legacy_file)) = result_store::select_update_result_data(
        result_store::read_protected_update_result()?,
        &path,
    )?
    else {
        return Ok(None);
    };
    let mut result: UpdateInstallResult = serde_json::from_str(&data)
        .with_context(|| format!("failed to parse update result: {}", path.display()))?;
    result_store::normalize_update_install_result(&mut result);
    if from_legacy_file {
        result_store::delete_legacy_update_result(&path)?;
    } else {
        result_store::clear_protected_update_result()?;
        // Best-effort cleanup of a stale pre-#129 result. It must never prevent
        // consuming the authenticated current result from the registry.
        let _ = result_store::delete_legacy_update_result(&path);
    }
    Ok(Some(result))
}
