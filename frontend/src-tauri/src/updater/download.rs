use super::INSTALLER_ASSET_NAME;
use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const UPDATE_DOWNLOAD_STAGING_PREFIX: &str = "azookey-update-";

pub(super) async fn download_text(client: &reqwest::Client, url: &str) -> Result<String> {
    client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to download {url}"))?
        .error_for_status()
        .with_context(|| format!("download failed: {url}"))?
        .text()
        .await
        .with_context(|| format!("failed to read text response: {url}"))
}

pub(super) async fn download_file_with_sha256(
    client: &reqwest::Client,
    url: &str,
    destination: &Path,
) -> Result<String> {
    cleanup_download_paths(destination);
    let mut response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to download {url}"))?
        .error_for_status()
        .with_context(|| format!("download failed: {url}"))?;
    let partial = partial_download_path(destination);
    let mut file = fs::File::create(&partial)
        .with_context(|| format!("failed to create installer: {}", partial.display()))?;
    let mut hasher = Sha256::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("failed to read binary response: {url}"))?
    {
        hasher.update(&chunk);
        file.write_all(&chunk)
            .with_context(|| format!("failed to write installer: {}", partial.display()))?;
    }
    file.flush()
        .with_context(|| format!("failed to flush installer: {}", partial.display()))?;
    drop(file);

    let digest = hasher.finalize();
    let hash = format_sha256(&digest);
    fs::rename(&partial, destination).with_context(|| {
        format!(
            "failed to move installer into place: {}",
            destination.display()
        )
    })?;
    Ok(hash)
}

pub(super) fn cleanup_download_paths(destination: &Path) {
    let _ = fs::remove_file(destination);
    let _ = fs::remove_file(partial_download_path(destination));
}

pub(super) fn is_owned_update_staging_installer(installer_path: &Path) -> bool {
    if installer_path.file_name() != Some(std::ffi::OsStr::new(INSTALLER_ASSET_NAME)) {
        return false;
    }
    let Some(staging_dir) = installer_path.parent() else {
        return false;
    };
    let Some(staging_name) = staging_dir.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let Some(nonce) = staging_name.strip_prefix(UPDATE_DOWNLOAD_STAGING_PREFIX) else {
        return false;
    };
    if nonce.is_empty() || !nonce.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    staging_dir.parent() == Some(env::temp_dir().as_path())
}

pub(super) fn cleanup_owned_update_staging(installer_path: &Path) {
    if !is_owned_update_staging_installer(installer_path) {
        return;
    }
    cleanup_download_paths(installer_path);
    let Some(staging_dir) = installer_path.parent() else {
        return;
    };
    let _ = fs::remove_file(staging_dir.join("azookey-update-install.log"));
    let _ = fs::remove_dir(staging_dir);
}

pub(super) fn partial_download_path(destination: &Path) -> PathBuf {
    let file_name = destination
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "download".into());
    destination.with_file_name(format!("{file_name}.part"))
}

pub(super) fn updater_staging_dir() -> Result<PathBuf> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before UNIX epoch")?
        .as_secs();
    Ok(env::temp_dir().join(format!("{UPDATE_DOWNLOAD_STAGING_PREFIX}{nonce}")))
}

pub(super) fn parse_sha256sum(contents: &str, filename: &str) -> Result<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        if name.trim_start_matches('*') == filename {
            if hash.len() == 64 && hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
                return Ok(hash.to_ascii_lowercase());
            }
            return Err(anyhow!("invalid SHA-256 hash for {filename}"));
        }
    }

    Err(anyhow!("SHA-256 hash not found for {filename}"))
}

pub(super) fn hashes_match(expected: &str, actual: &str) -> bool {
    expected.eq_ignore_ascii_case(actual)
}

pub(super) fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn sha256_from_reader(reader: &mut impl Read) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .context("failed to read installer")?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format_sha256(&hasher.finalize()))
}

fn format_sha256(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
