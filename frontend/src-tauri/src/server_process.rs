use anyhow::{Context as _, Result};
use shared::AppConfig;
use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        Security::{GetTokenInformation, TokenSessionId, TOKEN_QUERY},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, TerminateProcess,
                WaitForSingleObject, PROCESS_ACCESS_RIGHTS, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
            },
        },
    },
};

const SERVER_EXE_NAME: &str = "azookey-server.exe";
const LAUNCHER_EXE_NAME: &str = "launcher.exe";
const PROCESS_SYNCHRONIZE: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010_0000);
const SERVER_EXIT_TIMEOUT_MS: u32 = 5_000;
const SERVER_GRACEFUL_EXIT_MS: u32 = 3_000;

pub fn restart_server(config: &AppConfig) -> Result<()> {
    if ipc_transport::try_request_launcher_settings_restart()? {
        return Ok(());
    }

    restart_server_direct(config)
}

fn restart_server_direct(config: &AppConfig) -> Result<()> {
    let server_path = resolve_server_path()?;
    let target = normalize_path(&server_path);

    let process_ids = matching_server_process_ids(&target)?;
    for process_id in process_ids {
        terminate_process(process_id)
            .with_context(|| format!("Failed to terminate {SERVER_EXE_NAME} pid={process_id}"))?;
    }

    if ipc_transport::try_request_launcher_settings_restart()? {
        return Ok(());
    }
    let launcher_path = server_path.with_file_name(LAUNCHER_EXE_NAME);
    if launcher_path.is_file() {
        // Normal installations have a launcher. Let its first-instance pipe
        // reservation arbitrate concurrent startup (e.g. the logon task) rather
        // than racing it with a separately started conversion server.
        start_launcher(&launcher_path)?;
    } else if matching_server_process_ids(&target)?.is_empty() {
        start_server(&server_path, config)?;
    }

    Ok(())
}

fn resolve_server_path() -> Result<PathBuf> {
    let current_exe = std::env::current_exe()?;
    let install_dir = current_exe
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .context("Failed to resolve settings app directory")?;
    Ok(install_dir.join(SERVER_EXE_NAME))
}

fn matching_server_process_ids(target: &str) -> Result<Vec<u32>> {
    let session_id = process_session_id(std::process::id())?;
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)? };
    let _snapshot_guard = HandleGuard(snapshot);

    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    let mut process_ids = Vec::new();
    let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry).is_ok() };

    while has_entry {
        if wide_null_terminated_to_string(&entry.szExeFile).eq_ignore_ascii_case(SERVER_EXE_NAME) {
            let process_id = entry.th32ProcessID;
            if process_session_id(process_id).ok() == Some(session_id)
                && process_image_path(process_id)
                    .map(|path| normalize_path(&path) == target)
                    .unwrap_or(false)
            {
                process_ids.push(process_id);
            }
        }

        has_entry = unsafe { Process32NextW(snapshot, &mut entry).is_ok() };
    }

    Ok(process_ids)
}

fn process_session_id(process_id: u32) -> Result<u32> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id)? };
    let _process_guard = HandleGuard(process);
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }?;
    let _token_guard = HandleGuard(token);
    let mut session_id = 0u32;
    let mut returned_length = 0;
    unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            Some((&mut session_id as *mut u32).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut returned_length,
        )
    }
    .context("Failed to get process session")?;
    Ok(session_id)
}

fn terminate_process(process_id: u32) -> Result<()> {
    let access = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
    let process = unsafe { OpenProcess(access, false, process_id)? };
    let _process_guard = HandleGuard(process);

    if let Err(error) = ipc_transport::request_settings_shutdown(process_id) {
        eprintln!("Graceful server shutdown request was not acknowledged: {error:#}");
    }
    unsafe {
        match WaitForSingleObject(process, SERVER_GRACEFUL_EXIT_MS) {
            WAIT_OBJECT_0 => return Ok(()),
            WAIT_TIMEOUT => {}
            event => anyhow::bail!("Unexpected server process wait result: {event:?}"),
        }
        TerminateProcess(process, 0)?;
        match WaitForSingleObject(process, SERVER_EXIT_TIMEOUT_MS) {
            WAIT_OBJECT_0 => Ok(()),
            WAIT_TIMEOUT => anyhow::bail!("Timed out waiting for process exit"),
            event => anyhow::bail!("Unexpected wait result: {:?}", event),
        }
    }
}

fn process_image_path(process_id: u32) -> Option<PathBuf> {
    let process =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).ok()? };
    let _process_guard = HandleGuard(process);

    let mut buffer = vec![0u16; 32_768];
    let mut size = buffer.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        )
        .ok()?;
    }

    let size = usize::try_from(size).ok()?;
    Some(PathBuf::from(OsString::from_wide(&buffer[..size])))
}

fn start_server(server_path: &Path, config: &AppConfig) -> Result<()> {
    if !server_path.is_file() {
        anyhow::bail!("Server executable not found: {}", server_path.display());
    }

    let install_dir = server_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .context("Server executable directory not found")?;
    let (backend, model) = shared::zenzai::runtime(install_dir, &config.zenzai.backend);
    let backend_path = install_dir.join(shared::zenzai_backend_dir(
        install_dir,
        backend,
        shared::zenzai_cpu_avx2_supported(),
    ));
    let path = prepend_to_path(&backend_path);

    Command::new(server_path)
        .env("AZOOKEY_RUNTIME_BACKEND", backend)
        .env("AZOOKEY_RUNTIME_MODEL", model)
        .current_dir(install_dir)
        .env("AZOOKEY_ZENZAI_CPU_SUPPORTED", zenzai_cpu_supported_env())
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to start {}", server_path.display()))?;

    Ok(())
}

fn start_launcher(launcher_path: &Path) -> Result<()> {
    let install_dir = launcher_path
        .parent()
        .context("Launcher directory missing")?;
    Command::new(launcher_path)
        .current_dir(install_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to start {}", launcher_path.display()))?;
    Ok(())
}

fn zenzai_cpu_supported_env() -> &'static str {
    if shared::zenzai_cpu_backend_supported() {
        "1"
    } else {
        "0"
    }
}

fn prepend_to_path(path: &Path) -> String {
    let existing = std::env::var("PATH").unwrap_or_default();
    format!("{};{}", path.to_string_lossy(), existing)
}

fn normalize_path(path: &Path) -> String {
    path.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('/', r"\")
        .to_ascii_lowercase()
}

fn wide_null_terminated_to_string(value: &[u16]) -> String {
    let len = value
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(value.len());
    OsString::from_wide(&value[..len])
        .to_string_lossy()
        .into_owned()
}

struct HandleGuard(windows::Win32::Foundation::HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_path, wide_null_terminated_to_string};
    use ipc_transport::parse_launcher_response;
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt as _, path::Path};

    #[test]
    fn normalize_path_ignores_case_and_extended_prefix() {
        assert_eq!(
            normalize_path(Path::new(r"\\?\C:\Azookey/azookey-server.exe")),
            r"c:\azookey\azookey-server.exe"
        );
    }

    #[test]
    fn wide_null_terminated_to_string_stops_at_null() {
        let mut wide: Vec<u16> = OsStr::new("azookey-server.exe").encode_wide().collect();
        wide.push(0);
        wide.extend(OsStr::new("ignored").encode_wide());

        assert_eq!(wide_null_terminated_to_string(&wide), "azookey-server.exe");
    }

    #[test]
    fn parse_launcher_response_accepts_ok() {
        parse_launcher_response(b"ok\n").unwrap();
    }

    #[test]
    fn parse_launcher_response_rejects_launcher_error() {
        let error = parse_launcher_response(b"error:denied\n").unwrap_err();
        assert!(error.to_string().contains("denied"));
    }
}
