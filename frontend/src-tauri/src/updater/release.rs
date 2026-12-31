use super::{UpdateCheckResponse, INSTALLER_ASSET_NAME, SHA256SUMS_ASSET_NAME};
use anyhow::{anyhow, Context, Result};
use semver::Version;
use serde::Deserialize;
use std::env;

const DEFAULT_RELEASE_API_URL: &str =
    "https://api.github.com/repos/batao9/azooKey-Windows/releases/latest";
pub(super) const RELEASE_API_URL_ENV: &str = "AZOOKEY_UPDATE_RELEASE_API_URL";
pub(super) const CURRENT_VERSION_ENV: &str = "AZOOKEY_UPDATE_CURRENT_VERSION";
const BUILD_VERSION: &str = env!("AZOOKEY_BUILD_VERSION");

#[derive(Debug, Deserialize, Clone)]
pub(super) struct ReleaseAsset {
    pub(super) name: String,
    #[serde(default)]
    pub(super) browser_download_url: String,
}

#[derive(Debug, Deserialize, Clone)]
pub(super) struct GithubRelease {
    pub(super) tag_name: String,
    #[serde(default)]
    pub(super) name: String,
    #[serde(default)]
    pub(super) html_url: String,
    pub(super) assets: Vec<ReleaseAsset>,
}

#[derive(Debug)]
pub(super) struct ReleaseAssets {
    pub(super) installer_url: String,
    pub(super) sha256sums_url: String,
}

pub(super) async fn fetch_latest_release() -> Result<GithubRelease> {
    let url = release_api_url();
    let client = http_client()?;
    let response = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("failed to request latest release: {url}"))?
        .error_for_status()
        .with_context(|| format!("latest release request failed: {url}"))?;

    response
        .json::<GithubRelease>()
        .await
        .context("failed to parse latest release response")
}

pub(super) fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("azookey-windows-updater")
        .build()
        .context("failed to build HTTP client")
}

pub(super) fn has_env_override() -> bool {
    env::var(RELEASE_API_URL_ENV)
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
        || env::var(CURRENT_VERSION_ENV)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
}

pub(super) fn release_api_url() -> String {
    env::var(RELEASE_API_URL_ENV)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_API_URL.to_string())
}

pub(super) fn current_version_string() -> Result<String> {
    if let Ok(version) = env::var(CURRENT_VERSION_ENV) {
        let trimmed = version.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }

    Ok(BUILD_VERSION.to_string())
}

pub(super) fn update_check_response(release: &GithubRelease) -> Result<UpdateCheckResponse> {
    let current_version = current_version_string()?;
    let latest_version = normalize_version(&release.tag_name)?;
    let current = parse_version(&current_version)?;
    let latest = parse_version(&latest_version)?;

    Ok(UpdateCheckResponse {
        current_version,
        latest_version,
        latest_tag: release.tag_name.clone(),
        release_name: release.name.clone(),
        release_url: release.html_url.clone(),
        update_available: latest.cmp_precedence(&current) == std::cmp::Ordering::Greater,
    })
}

fn normalize_version(value: &str) -> Result<String> {
    let trimmed = value.trim();
    let without_prefix = trimmed.strip_prefix('v').unwrap_or(trimmed);
    parse_version(without_prefix)?;
    Ok(without_prefix.to_string())
}

fn parse_version(value: &str) -> Result<Version> {
    Version::parse(value.trim().strip_prefix('v').unwrap_or(value.trim()))
        .with_context(|| format!("invalid version: {value}"))
}

pub(super) fn select_release_assets(assets: &[ReleaseAsset]) -> Result<ReleaseAssets> {
    let installer = find_asset_download_url(assets, INSTALLER_ASSET_NAME)?;
    let sha256sums = find_asset_download_url(assets, SHA256SUMS_ASSET_NAME)?;
    Ok(ReleaseAssets {
        installer_url: installer.to_string(),
        sha256sums_url: sha256sums.to_string(),
    })
}

fn find_asset_download_url<'a>(assets: &'a [ReleaseAsset], name: &str) -> Result<&'a str> {
    let asset = assets
        .iter()
        .find(|asset| asset.name == name)
        .ok_or_else(|| anyhow!("release asset not found: {name}"))?;
    if asset.browser_download_url.trim().is_empty() {
        return Err(anyhow!("release asset has no download URL: {name}"));
    }
    Ok(&asset.browser_download_url)
}
