use anyhow::Result;

#[cfg(test)]
pub(crate) use ipc_transport::parse_launcher_response;

pub(crate) fn request_restart() -> Result<()> {
    if ipc_transport::try_request_launcher_server_restart()? {
        return Ok(());
    }
    anyhow::bail!("Launcher restart pipe is not available")
}

#[cfg(test)]
mod tests {
    use super::parse_launcher_response;

    #[test]
    fn launcher_restart_response_is_strictly_validated() {
        assert!(parse_launcher_response(b"ok\n").is_ok());
        assert!(parse_launcher_response(b"error: restart throttled\n").is_err());
        assert!(parse_launcher_response(b"unexpected\n").is_err());
    }
}
