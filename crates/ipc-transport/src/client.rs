use anyhow::{Context as _, Result};

#[cfg(windows)]
use std::{
    os::windows::io::IntoRawHandle,
    time::{Duration, Instant},
};
#[cfg(windows)]
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient},
    time,
};
#[cfg(windows)]
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_PIPE_BUSY};

#[cfg(windows)]
const LAUNCHER_RESTART_COMMAND: &[u8] = b"restart-server\n";
#[cfg(windows)]
const LAUNCHER_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(windows)]
const LAUNCHER_RETRY_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(windows)]
const LAUNCHER_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(windows)]
pub fn open_named_pipe_client(pipe_name: &str) -> std::io::Result<NamedPipeClient> {
    let handle = shared::open_named_pipe_client_handle(pipe_name)?;
    unsafe { NamedPipeClient::from_raw_handle(handle.into_raw_handle()) }
}

#[cfg(windows)]
pub fn is_pipe_missing_error(raw_os_error: Option<i32>) -> bool {
    raw_os_error == Some(ERROR_FILE_NOT_FOUND.0 as i32)
        || raw_os_error == Some(ERROR_PATH_NOT_FOUND.0 as i32)
}

#[cfg(windows)]
pub fn is_transient_pipe_connect_error(raw_os_error: Option<i32>) -> bool {
    raw_os_error == Some(ERROR_PIPE_BUSY.0 as i32) || is_pipe_missing_error(raw_os_error)
}

/// Sends a server restart command to the launcher control pipe when available.
/// Returns `Ok(true)` if the launcher acknowledged the restart, or `Ok(false)`
/// if the launcher control pipe does not exist.
#[cfg(windows)]
pub fn try_request_launcher_server_restart() -> Result<bool> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let Some(mut client) = open_launcher_pipe().await? else {
            return Ok(false);
        };

        client
            .write_all(LAUNCHER_RESTART_COMMAND)
            .await
            .context("Failed to write launcher restart request")?;
        client
            .flush()
            .await
            .context("Failed to flush launcher restart request")?;

        let mut response = [0u8; 512];
        let size = time::timeout(LAUNCHER_RESPONSE_TIMEOUT, client.read(&mut response))
            .await
            .context("Timed out waiting for launcher restart response")?
            .context("Failed to read launcher restart response")?;
        parse_launcher_response(&response[..size])?;

        Ok(true)
    })
}

#[cfg(windows)]
async fn open_launcher_pipe() -> Result<Option<NamedPipeClient>> {
    let pipe_path = shared::launcher_pipe_path()?;
    let started_at = Instant::now();

    loop {
        match ClientOptions::new().open(pipe_path) {
            Ok(client) => return Ok(Some(client)),
            Err(error) if is_pipe_missing_error(error.raw_os_error()) => return Ok(None),
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32)
                    && started_at.elapsed() < LAUNCHER_CONNECT_TIMEOUT =>
            {
                time::sleep(LAUNCHER_RETRY_INTERVAL).await;
            }
            Err(error) => return Err(error).context("Failed to connect launcher restart pipe"),
        }
    }
}

pub fn parse_launcher_response(bytes: &[u8]) -> Result<()> {
    let response = std::str::from_utf8(bytes)
        .context("Launcher restart response is not UTF-8")?
        .trim();

    if response == "ok" {
        return Ok(());
    }

    if let Some(message) = response.strip_prefix("error:") {
        anyhow::bail!("Launcher failed to restart server: {}", message.trim());
    }

    anyhow::bail!("Unexpected launcher restart response: {response}");
}

#[cfg(test)]
mod tests {
    use super::parse_launcher_response;

    #[test]
    fn launcher_restart_response_is_strictly_validated() {
        assert!(parse_launcher_response(b"ok\n").is_ok());
        let error = parse_launcher_response(b"error: restart throttled\n").unwrap_err();
        assert!(error.to_string().contains("restart throttled"));
        assert!(parse_launcher_response(b"unexpected\n").is_err());
    }
}
