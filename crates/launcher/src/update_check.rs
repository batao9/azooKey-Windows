use anyhow::{anyhow, Context as _, Result};
use serde::Deserialize;
use shared::update_status::{
    canonical_version_string, now_unix_secs, should_run_background_check,
    GITHUB_LATEST_RELEASE_API_URL,
};
use std::{thread, time::Duration};

const INITIAL_CHECK_DELAY: Duration = Duration::from_secs(20);
const REEVALUATE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_TOTAL_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RELEASE_RESPONSE_BYTES: usize = 256 * 1024;
const USER_AGENT: &str = "azookey-windows-updater";

#[derive(Debug, Deserialize)]
struct LatestReleaseTag {
    tag_name: String,
}

pub fn spawn_background_update_checker() {
    let builder = thread::Builder::new().name("update-checker".to_string());
    if let Err(error) = builder.spawn(|| {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("[launcher] failed to start update-checker runtime: {error}");
                return;
            }
        };
        runtime.block_on(run_background_update_loop());
    }) {
        eprintln!("[launcher] failed to spawn update-checker thread: {error}");
    }
}

async fn run_background_update_loop() {
    tokio::time::sleep(INITIAL_CHECK_DELAY).await;
    loop {
        maybe_check_for_updates().await;
        tokio::time::sleep(REEVALUATE_INTERVAL).await;
    }
}

async fn maybe_check_for_updates() {
    let current_version = shared::APP_BUILD_VERSION;
    let now = now_unix_secs();
    let existing = shared::update_status::store::read_cached_update_status();
    if !should_run_background_check(existing.as_ref(), current_version, now) {
        return;
    }

    match fetch_latest_release_tag(GITHUB_LATEST_RELEASE_API_URL).await {
        Ok(latest_version) => {
            if let Err(error) = shared::update_status::store::record_update_check_success(
                current_version,
                &latest_version,
                now_unix_secs(),
            ) {
                eprintln!("[launcher] failed to store update status: {error}");
            }
        }
        Err(error) => {
            eprintln!("[launcher] background update check skipped/failed: {error}");
            if let Err(store_error) = shared::update_status::store::record_update_check_failure(
                current_version,
                now_unix_secs(),
            ) {
                eprintln!("[launcher] failed to store update check attempt: {store_error}");
            }
        }
    }
}

async fn fetch_latest_release_tag(url: &str) -> Result<String> {
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_TOTAL_TIMEOUT)
        .build()
        .context("failed to build HTTP client")?;

    let mut response = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .context("failed to request latest release")?
        .error_for_status()
        .context("latest release request returned error status")?;

    if let Some(content_length) = response.content_length() {
        if content_length > MAX_RELEASE_RESPONSE_BYTES as u64 {
            return Err(anyhow!(
                "latest release response exceeds size limit: {content_length} bytes"
            ));
        }
    }

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("failed to read latest release response chunk")?
    {
        if body.len().saturating_add(chunk.len()) > MAX_RELEASE_RESPONSE_BYTES {
            return Err(anyhow!("latest release response exceeds size limit"));
        }
        body.extend_from_slice(&chunk);
    }

    parse_latest_release_tag(&body)
}

fn parse_latest_release_tag(body: &[u8]) -> Result<String> {
    let release: LatestReleaseTag =
        serde_json::from_slice(body).context("failed to parse latest release JSON")?;
    canonical_version_string(&release.tag_name)
        .ok_or_else(|| anyhow!("latest release tag is not a valid SemVer"))
}

#[cfg(test)]
mod tests {
    use super::parse_latest_release_tag;

    #[test]
    fn parse_latest_release_tag_normalizes_valid_tag() {
        let json = br#"{"tag_name":"v0.1.0-batao.16","name":"ignored"}"#;
        assert_eq!(
            parse_latest_release_tag(json).unwrap(),
            "0.1.0-batao.16".to_string()
        );
    }

    #[test]
    fn parse_latest_release_tag_rejects_malformed_and_oversized_tags() {
        assert!(parse_latest_release_tag(br#"{"tag_name":"invalid"}"#).is_err());
        let oversized = format!(r#"{{"tag_name":"v0.1.0-{}"}}"#, "a".repeat(80));
        assert!(parse_latest_release_tag(oversized.as_bytes()).is_err());
    }
}
