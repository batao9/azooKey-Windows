use super::{
    download::{cleanup_owned_update_staging, is_sha256},
    result_store::{
        completed_at_string, is_supported_user_sid, is_update_request_id, write_update_result,
        UpdateResultTarget,
    },
    UpdateInstallResult,
};
use anyhow::{anyhow, Context, Result};
use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

#[cfg(windows)]
use super::download::{hashes_match, sha256_from_reader};
#[cfg(windows)]
use std::{
    io::{Seek, SeekFrom},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(not(windows))]
use std::process::Command;

const UPDATE_HELPER_EXE_NAME: &str = "azookey-updater-helper.exe";
pub(super) const INSTALLER_LOCK_SHARE_MODE: u32 = 0x0000_0001;
#[cfg(windows)]
const PROTECTED_UPDATE_STAGING_DIRECTORY_NAME: &str = ".azookey-updater-staging";

#[cfg(windows)]
fn reject_reparse_point(path: &Path, label: &str) -> Result<()> {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect {label}: {}", path.display()))?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(anyhow!("{label} is a reparse point: {}", path.display()));
    }
    Ok(())
}

#[cfg(windows)]
fn protected_install_directory(executable: &Path) -> Result<PathBuf> {
    use windows::Win32::{
        Foundation::HANDLE,
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT},
    };

    let raw_program_files =
        unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, HANDLE::default()) }
            .context("failed to resolve Program Files")?;
    let program_files_string = unsafe { raw_program_files.to_string() };
    unsafe { CoTaskMemFree(Some(raw_program_files.0.cast())) };
    let expected =
        PathBuf::from(program_files_string.context("Program Files is not valid UTF-16")?)
            .join("Azookey");
    reject_reparse_point(&expected, "expected Azookey install directory")?;

    let install_dir = executable
        .parent()
        .ok_or_else(|| anyhow!("updater executable has no parent"))?;
    reject_reparse_point(install_dir, "updater install directory")?;

    let expected = fs::canonicalize(&expected).with_context(|| {
        format!(
            "failed to canonicalize expected Azookey install directory: {}",
            expected.display()
        )
    })?;
    let actual = fs::canonicalize(install_dir).with_context(|| {
        format!(
            "failed to canonicalize updater install directory: {}",
            install_dir.display()
        )
    })?;
    if !actual
        .to_string_lossy()
        .eq_ignore_ascii_case(&expected.to_string_lossy())
    {
        return Err(anyhow!(
            "updater executable is outside the protected install directory: {}",
            actual.display()
        ));
    }
    Ok(actual)
}

#[cfg(windows)]
pub(super) fn launch_installer_helper(
    installer_path: &Path,
    expected_hash: &str,
    result_path: &Path,
    install_log_path: &Path,
    silent_installer: bool,
    result_target: &UpdateResultTarget,
) -> Result<()> {
    use std::{ffi::OsStr, mem::size_of, os::windows::ffi::OsStrExt};
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{CloseHandle, HANDLE},
            UI::{
                Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW},
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
    };

    let executable = env::current_exe().context("failed to resolve updater executable")?;
    let install_dir = protected_install_directory(&executable)?;
    let helper_path = install_dir.join(UPDATE_HELPER_EXE_NAME);
    if !helper_path.is_file() {
        return Err(anyhow!(
            "protected updater helper is missing: {}",
            helper_path.display()
        ));
    }
    reject_reparse_point(&helper_path, "protected updater helper")?;

    let quoted = |value: &OsStr| -> Result<String> {
        let value = value.to_string_lossy();
        if value.contains('"') {
            return Err(anyhow!("updater helper argument contains a quote"));
        }
        Ok(format!("\"{value}\""))
    };
    let mut parameters = format!(
        "--azookey-apply-update --installer-path {} --expected-sha256 {} --result-path {} --install-log-path {} --result-user-sid {} --result-request-id {}",
        quoted(installer_path.as_os_str())?,
        expected_hash,
        quoted(result_path.as_os_str())?,
        quoted(install_log_path.as_os_str())?,
        result_target.user_sid,
        result_target.request_id,
    );
    if silent_installer {
        parameters.push_str(" --silent");
    }

    let verb: Vec<u16> = OsStr::new("runas").encode_wide().chain(Some(0)).collect();
    let helper: Vec<u16> = helper_path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let parameters: Vec<u16> = OsStr::new(&parameters)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let working_dir: Vec<u16> = install_dir
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut execute_info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(helper.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: PCWSTR(working_dir.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut execute_info) }
        .context("failed to launch elevated protected updater helper")?;
    if execute_info.hProcess == HANDLE::default() {
        return Err(anyhow!(
            "ShellExecuteEx returned no updater helper process handle"
        ));
    }
    let _ = unsafe { CloseHandle(execute_info.hProcess) };

    Ok(())
}

#[cfg(not(windows))]
pub(super) fn launch_installer_helper(
    installer_path: &Path,
    expected_hash: &str,
    result_path: &Path,
    install_log_path: &Path,
    silent_installer: bool,
    result_target: &UpdateResultTarget,
) -> Result<()> {
    let executable = env::current_exe().context("failed to resolve updater executable")?;
    let install_dir = executable
        .parent()
        .ok_or_else(|| anyhow!("updater executable has no parent"))?;
    let helper_path = install_dir.join(UPDATE_HELPER_EXE_NAME);
    let mut command = Command::new(&helper_path);
    command
        .arg("--azookey-apply-update")
        .arg("--installer-path")
        .arg(installer_path)
        .arg("--expected-sha256")
        .arg(expected_hash)
        .arg("--result-path")
        .arg(result_path)
        .arg("--install-log-path")
        .arg(install_log_path)
        .arg("--result-user-sid")
        .arg(&result_target.user_sid)
        .arg("--result-request-id")
        .arg(&result_target.request_id);
    if silent_installer {
        command.arg("--silent");
    }
    command
        .spawn()
        .context("failed to launch protected updater helper")?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct InstallerHelperArgs {
    pub(super) installer_path: PathBuf,
    pub(super) expected_sha256: String,
    pub(super) result_path: PathBuf,
    pub(super) install_log_path: PathBuf,
    pub(super) result_target: UpdateResultTarget,
    pub(super) silent: bool,
}

fn next_helper_arg(args: &mut impl Iterator<Item = OsString>, option: &str) -> Result<OsString> {
    args.next()
        .ok_or_else(|| anyhow!("missing value for updater helper option: {option}"))
}

pub(super) fn parse_installer_helper_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<InstallerHelperArgs> {
    let mut args = args.into_iter();
    let mut installer_path = None;
    let mut expected_sha256 = None;
    let mut result_path = None;
    let mut install_log_path = None;
    let mut result_user_sid = None;
    let mut result_request_id = None;
    let mut silent = false;

    while let Some(option) = args.next() {
        match option.to_string_lossy().as_ref() {
            "--installer-path" => {
                installer_path = Some(PathBuf::from(next_helper_arg(
                    &mut args,
                    "--installer-path",
                )?));
            }
            "--expected-sha256" => {
                expected_sha256 = Some(
                    next_helper_arg(&mut args, "--expected-sha256")?
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            "--result-path" => {
                result_path = Some(PathBuf::from(next_helper_arg(&mut args, "--result-path")?));
            }
            "--install-log-path" => {
                install_log_path = Some(PathBuf::from(next_helper_arg(
                    &mut args,
                    "--install-log-path",
                )?));
            }
            "--result-user-sid" => {
                result_user_sid = Some(
                    next_helper_arg(&mut args, "--result-user-sid")?
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            "--result-request-id" => {
                result_request_id = Some(
                    next_helper_arg(&mut args, "--result-request-id")?
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            "--silent" => silent = true,
            unexpected => return Err(anyhow!("unexpected updater helper option: {unexpected}")),
        }
    }

    let expected_sha256 = expected_sha256
        .filter(|value| is_sha256(value))
        .ok_or_else(|| anyhow!("missing or invalid expected installer SHA-256"))?;
    let user_sid = result_user_sid
        .filter(|value| is_supported_user_sid(value))
        .ok_or_else(|| anyhow!("missing or invalid updater result user SID"))?;
    let request_id = result_request_id
        .filter(|value| is_update_request_id(value))
        .ok_or_else(|| anyhow!("missing or invalid updater result request id"))?;
    Ok(InstallerHelperArgs {
        installer_path: installer_path.ok_or_else(|| anyhow!("missing installer path"))?,
        expected_sha256,
        result_path: result_path.ok_or_else(|| anyhow!("missing result path"))?,
        install_log_path: install_log_path.ok_or_else(|| anyhow!("missing install log path"))?,
        result_target: UpdateResultTarget {
            user_sid,
            request_id,
        },
        silent,
    })
}

#[derive(Debug)]
struct InstallerExecution {
    exit_code: i32,
    install_log_path: PathBuf,
}

#[cfg(windows)]
fn execute_verified_installer(
    installer_path: &Path,
    expected_sha256: &str,
    _requested_install_log_path: &Path,
    silent: bool,
) -> Result<InstallerExecution> {
    use std::{
        mem::size_of,
        os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
        process,
    };
    use windows::{
        core::PCWSTR,
        Win32::{
            Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0},
            System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE},
            UI::{
                Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW},
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
    };

    // The download directory is user-writable and may contain reparse points.
    // Pin the downloaded bytes with a deny-write/delete handle, then copy those
    // exact bytes into a Program Files child that an unprivileged process cannot
    // replace before execution.
    let mut installer = fs::OpenOptions::new()
        .read(true)
        .share_mode(INSTALLER_LOCK_SHARE_MODE)
        .open(installer_path)
        .with_context(|| format!("failed to lock installer: {}", installer_path.display()))?;
    let actual_hash = sha256_from_reader(&mut installer)?;
    if !hashes_match(expected_sha256, &actual_hash) {
        return Err(anyhow!(
            "installer changed before elevation: expected {}, actual {}",
            expected_sha256,
            actual_hash
        ));
    }

    let helper_executable = env::current_exe().context("failed to resolve updater helper")?;
    let install_dir = protected_install_directory(&helper_executable)?;
    reject_reparse_point(&helper_executable, "protected updater helper")?;

    let protected_staging_dir = install_dir.join(PROTECTED_UPDATE_STAGING_DIRECTORY_NAME);
    fs::create_dir_all(&protected_staging_dir).with_context(|| {
        format!(
            "failed to create protected updater staging dir: {}",
            protected_staging_dir.display()
        )
    })?;
    reject_reparse_point(
        &protected_staging_dir,
        "protected updater staging directory",
    )?;

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let protected_installer_path = protected_staging_dir.join(format!(
        ".azookey-setup-verified-{}-{nonce}.exe",
        process::id()
    ));
    let protected_install_log_path = protected_staging_dir.join(format!(
        "azookey-update-install-{}-{nonce}.log",
        process::id()
    ));
    struct ProtectedInstallerCleanup {
        file: PathBuf,
        directory: PathBuf,
    }
    impl Drop for ProtectedInstallerCleanup {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.file);
            let _ = fs::remove_dir(&self.directory);
        }
    }
    let _protected_cleanup = ProtectedInstallerCleanup {
        file: protected_installer_path.clone(),
        directory: protected_staging_dir.clone(),
    };
    let mut protected_installer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(INSTALLER_LOCK_SHARE_MODE)
        .open(&protected_installer_path)
        .with_context(|| {
            format!(
                "failed to create protected installer copy: {}",
                protected_installer_path.display()
            )
        })?;
    installer.seek(SeekFrom::Start(0))?;
    std::io::copy(&mut installer, &mut protected_installer)
        .context("failed to copy verified installer into Program Files")?;
    protected_installer
        .sync_all()
        .context("failed to flush protected installer copy")?;
    protected_installer.seek(SeekFrom::Start(0))?;
    let protected_hash = sha256_from_reader(&mut protected_installer)?;
    if !hashes_match(expected_sha256, &protected_hash) {
        return Err(anyhow!(
            "protected installer copy hash mismatch: expected {}, actual {}",
            expected_sha256,
            protected_hash
        ));
    }

    // The destination is now an independently verified file under the
    // protected Program Files ACL. Close the write handle before CreateProcess:
    // keeping it open with FILE_SHARE_READ only prevents the Windows loader
    // from reopening the executable and can deadlock ShellExecuteEx.
    drop(protected_installer);
    drop(installer);

    // The protected helper was already started with `runas`. Using `runas`
    // again here can leave a second UAC prompt waiting in a non-interactive
    // session. `open` inherits the helper's elevated token; the installer's
    // own requestedExecutionLevel still prompts if the helper was invoked
    // directly without elevation.
    let verb: Vec<u16> = std::ffi::OsStr::new("open")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let executable: Vec<u16> = protected_installer_path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let parameters = if silent {
        format!(
            "/SP- /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /RESTARTEXITCODE=3010 /LOG=\"{}\"",
            protected_install_log_path.display()
        )
    } else {
        format!(
            "/RESTARTEXITCODE=3010 /LOG=\"{}\"",
            protected_install_log_path.display()
        )
    };
    let parameters: Vec<u16> = std::ffi::OsStr::new(&parameters)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let working_dir: Vec<u16> = protected_staging_dir
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();

    let mut execute_info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(executable.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: PCWSTR(working_dir.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    let result = (|| -> Result<InstallerExecution> {
        unsafe { ShellExecuteExW(&mut execute_info) }
            .context("failed to create elevated installer process")?;
        if execute_info.hProcess == HANDLE::default() {
            return Err(anyhow!(
                "ShellExecuteEx returned no installer process handle"
            ));
        }
        let process = execute_info.hProcess;
        let wait = unsafe { WaitForSingleObject(process, INFINITE) };
        if wait != WAIT_OBJECT_0 {
            let _ = unsafe { CloseHandle(process) };
            return Err(anyhow!("failed while waiting for installer: {wait:?}"));
        }
        let mut exit_code = 0_u32;
        let exit_result = unsafe { GetExitCodeProcess(process, &mut exit_code) }
            .context("failed to read installer exit code");
        let _ = unsafe { CloseHandle(process) };
        exit_result?;
        Ok(InstallerExecution {
            exit_code: exit_code as i32,
            install_log_path: protected_install_log_path,
        })
    })();
    result
}

#[cfg(not(windows))]
fn execute_verified_installer(
    _installer_path: &Path,
    _expected_sha256: &str,
    _install_log_path: &Path,
    _silent: bool,
) -> Result<InstallerExecution> {
    Err(anyhow!("the Azookey updater helper is Windows-only"))
}

fn helper_result(args: &InstallerHelperArgs) -> UpdateInstallResult {
    let execution = execute_verified_installer(
        &args.installer_path,
        &args.expected_sha256,
        &args.install_log_path,
        args.silent,
    );
    // The helper has copied and re-verified the installer under Program Files
    // before it returns from execution. Remove only the exact staging shape
    // created by this updater; direct helper invocations must not be able to
    // turn an arbitrary --installer-path into an elevated delete primitive.
    cleanup_owned_update_staging(&args.installer_path);
    match execution {
        Ok(InstallerExecution {
            exit_code: exit_code @ (0 | 3010),
            install_log_path,
        }) => {
            let parent = install_log_path.parent().map(Path::to_path_buf);
            let _ = fs::remove_file(&install_log_path);
            if let Some(parent) = parent {
                let _ = fs::remove_dir(parent);
            }
            UpdateInstallResult {
                status: "success".to_string(),
                exit_code: Some(exit_code),
                needs_restart: exit_code == 3010,
                message: if exit_code == 3010 {
                    "更新が完了しました。Windows の再起動が必要です。".to_string()
                } else {
                    "更新が完了しました。".to_string()
                },
                completed_at: completed_at_string(),
                installer_path: Some(args.installer_path.display().to_string()),
                install_log_path: None,
            }
        }
        Ok(InstallerExecution {
            exit_code,
            install_log_path,
        }) => UpdateInstallResult {
            status: "failed".to_string(),
            exit_code: Some(exit_code),
            needs_restart: false,
            message: format!("更新に失敗しました。終了コード: {exit_code}"),
            completed_at: completed_at_string(),
            installer_path: Some(args.installer_path.display().to_string()),
            install_log_path: Some(install_log_path.display().to_string()),
        },
        Err(error) => UpdateInstallResult {
            status: "failed".to_string(),
            exit_code: None,
            needs_restart: false,
            message: error.to_string(),
            completed_at: completed_at_string(),
            installer_path: Some(args.installer_path.display().to_string()),
            install_log_path: None,
        },
    }
}

pub fn run_installer_helper_cli(args: impl IntoIterator<Item = OsString>) -> Result<()> {
    shared::enable_redirection_guard().map_err(anyhow::Error::msg)?;
    let executable = env::current_exe().context("failed to resolve updater helper executable")?;
    let file_name = executable
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if !file_name.eq_ignore_ascii_case(UPDATE_HELPER_EXE_NAME) {
        return Err(anyhow!(
            "updater helper mode is only available from {UPDATE_HELPER_EXE_NAME}"
        ));
    }

    let args = parse_installer_helper_args(args)?;
    let result = helper_result(&args);
    write_update_result(&args.result_path, &result, &args.result_target)?;
    if result.status == "success" {
        Ok(())
    } else {
        Err(anyhow!(result.message))
    }
}
