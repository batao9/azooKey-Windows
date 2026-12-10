use super::{
    download::{
        cleanup_download_paths, cleanup_owned_update_staging, hashes_match,
        is_owned_update_staging_installer, parse_sha256sum, partial_download_path,
        sha256_from_reader, UPDATE_DOWNLOAD_STAGING_PREFIX,
    },
    helper::{parse_installer_helper_args, INSTALLER_LOCK_SHARE_MODE},
    release::{
        current_version_string, release_api_url, select_release_assets, update_check_response,
        GithubRelease, ReleaseAsset, CURRENT_VERSION_ENV, RELEASE_API_URL_ENV,
    },
    result_store::{
        select_protected_update_result, select_update_result_data, update_result_path,
        user_update_result_registry_path, ProtectedUpdateResult, UPDATE_RESULT_FILENAME,
    },
    take_update_install_result, UpdateInstallResult, INSTALLER_ASSET_NAME, SHA256SUMS_ASSET_NAME,
};
use std::{
    env,
    ffi::OsString,
    fs,
    path::PathBuf,
    sync::MutexGuard,
    time::{SystemTime, UNIX_EPOCH},
};

fn env_lock() -> MutexGuard<'static, ()> {
    crate::test_env_lock()
}

struct EnvGuard {
    _guard: MutexGuard<'static, ()>,
    release_api_url: Option<OsString>,
    current_version: Option<OsString>,
    appdata: Option<OsString>,
}

impl EnvGuard {
    fn new() -> Self {
        let guard = env_lock();
        Self {
            _guard: guard,
            release_api_url: env::var_os(RELEASE_API_URL_ENV),
            current_version: env::var_os(CURRENT_VERSION_ENV),
            appdata: env::var_os("APPDATA"),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.release_api_url {
                Some(value) => env::set_var(RELEASE_API_URL_ENV, value),
                None => env::remove_var(RELEASE_API_URL_ENV),
            }
            match &self.current_version {
                Some(value) => env::set_var(CURRENT_VERSION_ENV, value),
                None => env::remove_var(CURRENT_VERSION_ENV),
            }
            match &self.appdata {
                Some(value) => env::set_var("APPDATA", value),
                None => env::remove_var("APPDATA"),
            }
        }
    }
}

fn release(tag_name: &str) -> GithubRelease {
    GithubRelease {
        tag_name: tag_name.to_string(),
        name: format!("Release {tag_name}"),
        html_url: "https://example.test/release".to_string(),
        assets: vec![
            ReleaseAsset {
                name: INSTALLER_ASSET_NAME.to_string(),
                browser_download_url: "https://example.test/azookey-setup.exe".to_string(),
            },
            ReleaseAsset {
                name: SHA256SUMS_ASSET_NAME.to_string(),
                browser_download_url: "https://example.test/SHA256SUMS.txt".to_string(),
            },
        ],
    }
}

#[test]
fn compares_versions_with_v_prefix() {
    let _env = EnvGuard::new();
    unsafe {
        env::set_var(CURRENT_VERSION_ENV, "0.1.0-batao.2");
    }

    let response = update_check_response(&release("v0.1.0-batao.3")).unwrap();

    assert!(response.update_available);
    assert_eq!(response.latest_version, "0.1.0-batao.3");
}

#[test]
fn reports_no_update_for_same_version() {
    let _env = EnvGuard::new();
    unsafe {
        env::set_var(CURRENT_VERSION_ENV, "0.1.0-batao.3");
    }

    let response = update_check_response(&release("v0.1.0-batao.3")).unwrap();

    assert!(!response.update_available);
}

#[test]
fn compares_prerelease_suffixes_as_semver() {
    let _env = EnvGuard::new();
    unsafe {
        env::set_var(CURRENT_VERSION_ENV, "0.1.0-batao.2");
    }

    let response = update_check_response(&release("v0.1.0-batao.10")).unwrap();

    assert!(response.update_available);
}

#[test]
fn validation_build_does_not_downgrade_to_its_base_release() {
    let _env = EnvGuard::new();
    unsafe {
        env::set_var(CURRENT_VERSION_ENV, "0.1.0-batao.11.dev.1842.gd1525a6b");
    }

    let response = update_check_response(&release("v0.1.0-batao.11")).unwrap();

    assert!(!response.update_available);
}

#[test]
fn validation_build_updates_to_the_next_release() {
    let _env = EnvGuard::new();
    unsafe {
        env::set_var(CURRENT_VERSION_ENV, "0.1.0-batao.11.dev.1842.gd1525a6b");
    }

    let response = update_check_response(&release("v0.1.0-batao.12")).unwrap();

    assert!(response.update_available);
}

#[test]
fn validation_build_from_a_stable_base_updates_to_the_next_patch_release() {
    let _env = EnvGuard::new();
    unsafe {
        env::set_var(CURRENT_VERSION_ENV, "1.0.1-dev.1842.gd1525a6b");
    }

    let response = update_check_response(&release("v1.0.1")).unwrap();

    assert!(response.update_available);
}

#[test]
fn selects_required_release_assets() {
    let assets = select_release_assets(&release("v0.1.0").assets).unwrap();

    assert_eq!(
        assets.installer_url,
        "https://example.test/azookey-setup.exe"
    );
    assert_eq!(assets.sha256sums_url, "https://example.test/SHA256SUMS.txt");
}

#[test]
fn rejects_missing_release_asset() {
    let err = select_release_assets(&[]).unwrap_err();

    assert!(err.to_string().contains(INSTALLER_ASSET_NAME));
}

#[test]
fn rejects_missing_hash_asset() {
    let assets = vec![ReleaseAsset {
        name: INSTALLER_ASSET_NAME.to_string(),
        browser_download_url: "https://example.test/azookey-setup.exe".to_string(),
    }];

    let err = select_release_assets(&assets).unwrap_err();

    assert!(err.to_string().contains(SHA256SUMS_ASSET_NAME));
}

#[test]
fn rejects_similar_installer_asset_name() {
    let assets = vec![
        ReleaseAsset {
            name: "azookey-setup-old.exe".to_string(),
            browser_download_url: "https://example.test/azookey-setup-old.exe".to_string(),
        },
        ReleaseAsset {
            name: SHA256SUMS_ASSET_NAME.to_string(),
            browser_download_url: "https://example.test/SHA256SUMS.txt".to_string(),
        },
    ];

    let err = select_release_assets(&assets).unwrap_err();

    assert!(err.to_string().contains(INSTALLER_ASSET_NAME));
}

#[test]
fn parses_sha256sum_for_installer() {
    let hash = "F36FCAE86160DBEA7FD605CCD7355E3DAFE51F04BE10C2FA95E25AA01F60C475";
    let contents = format!("{hash}  {INSTALLER_ASSET_NAME}\n");

    let parsed = parse_sha256sum(&contents, INSTALLER_ASSET_NAME).unwrap();

    assert_eq!(parsed, hash.to_ascii_lowercase());
}

#[test]
fn rejects_hash_mismatch() {
    assert!(!hashes_match(
        "a".repeat(64).as_str(),
        "b".repeat(64).as_str()
    ));
}

#[test]
fn partial_download_path_stays_out_of_final_installer_name() {
    let path = PathBuf::from(r"C:\Temp\azookey-setup.exe");

    let partial = partial_download_path(&path);

    assert_eq!(
        partial.file_name().and_then(|name| name.to_str()),
        Some("azookey-setup.exe.part")
    );
}

#[test]
fn cleanup_removes_final_and_partial_downloads() {
    let temp = tempfile::tempdir().unwrap();
    let installer = temp.path().join(INSTALLER_ASSET_NAME);
    let partial = partial_download_path(&installer);
    fs::write(&installer, b"final").unwrap();
    fs::write(&partial, b"partial").unwrap();

    cleanup_download_paths(&installer);

    assert!(!installer.exists());
    assert!(!partial.exists());
}

#[test]
fn cleanup_removes_only_the_owned_updater_staging_shape() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let staging = env::temp_dir().join(format!(
        "{UPDATE_DOWNLOAD_STAGING_PREFIX}{}{nonce}",
        std::process::id()
    ));
    fs::create_dir(&staging).unwrap();
    let installer = staging.join(INSTALLER_ASSET_NAME);
    fs::write(&installer, b"installer").unwrap();
    fs::write(partial_download_path(&installer), b"partial").unwrap();
    fs::write(staging.join("azookey-update-install.log"), b"log").unwrap();

    assert!(is_owned_update_staging_installer(&installer));
    cleanup_owned_update_staging(&installer);

    assert!(!staging.exists());
    assert!(!is_owned_update_staging_installer(
        &env::temp_dir().join("unrelated").join(INSTALLER_ASSET_NAME)
    ));
    assert!(!is_owned_update_staging_installer(
        &env::temp_dir()
            .join(format!("{UPDATE_DOWNLOAD_STAGING_PREFIX}123"))
            .join("unrelated.exe")
    ));
    assert!(!is_owned_update_staging_installer(
        &env::temp_dir()
            .join(format!("{UPDATE_DOWNLOAD_STAGING_PREFIX}not-a-nonce"))
            .join(INSTALLER_ASSET_NAME)
    ));
}

#[test]
fn parses_protected_helper_arguments_without_losing_path_spaces() {
    let expected_hash = "a".repeat(64);
    let args = parse_installer_helper_args(
        [
            "--installer-path",
            r"C:\User Data\azookey-setup.exe",
            "--expected-sha256",
            &expected_hash,
            "--result-path",
            r"C:\User Data\update-result.json",
            "--install-log-path",
            r"C:\User Data\install.log",
            "--result-user-sid",
            "S-1-5-21-100-200-300-400",
            "--result-request-id",
            "abc123-def456",
        ]
        .into_iter()
        .map(OsString::from),
    )
    .unwrap();

    assert_eq!(
        args.installer_path,
        PathBuf::from(r"C:\User Data\azookey-setup.exe")
    );
    assert_eq!(args.expected_sha256, expected_hash);
    assert_eq!(args.result_target.user_sid, "S-1-5-21-100-200-300-400");
    assert_eq!(args.result_target.request_id, "abc123-def456");
    assert!(!args.silent);
    assert_eq!(
        args.result_path,
        PathBuf::from(r"C:\User Data\update-result.json")
    );
}

#[test]
fn parses_silent_installer_helper_mode() {
    let expected_hash = "a".repeat(64);
    let args = parse_installer_helper_args(
        [
            "--installer-path",
            "installer.exe",
            "--expected-sha256",
            &expected_hash,
            "--result-path",
            "result.json",
            "--install-log-path",
            "install.log",
            "--result-user-sid",
            "S-1-12-1-100-200-300-400",
            "--result-request-id",
            "123abc-456def",
            "--silent",
        ]
        .into_iter()
        .map(OsString::from),
    )
    .unwrap();

    assert!(args.silent);
}

#[test]
fn rejects_invalid_helper_hash() {
    let error = parse_installer_helper_args(
        [
            "--installer-path",
            "installer.exe",
            "--expected-sha256",
            "not-a-hash",
            "--result-path",
            "result.json",
            "--install-log-path",
            "install.log",
            "--result-user-sid",
            "S-1-5-21-100-200-300-400",
            "--result-request-id",
            "abc123-def456",
        ]
        .into_iter()
        .map(OsString::from),
    )
    .unwrap_err();

    assert!(error.to_string().contains("SHA-256"));
}

#[test]
fn launching_user_result_path_accepts_only_user_sid_shapes() {
    assert_eq!(
        user_update_result_registry_path("S-1-5-21-100-200-300-400").unwrap(),
        r"S-1-5-21-100-200-300-400\Software\Azookey"
    );
    assert!(user_update_result_registry_path(r"S-1-5-21-100\..\Microsoft\Windows").is_err());
    assert!(user_update_result_registry_path("S-1-5-32-544").is_err());
}

#[test]
fn protected_result_must_match_launching_user_request() {
    let result = UpdateInstallResult {
        status: "success".to_string(),
        exit_code: Some(3010),
        needs_restart: true,
        message: "updated".to_string(),
        completed_at: "unix:1".to_string(),
        installer_path: None,
        install_log_path: None,
    };
    let data = serde_json::to_string(&ProtectedUpdateResult {
        request_id: "current-request".to_string(),
        result: result.clone(),
    })
    .unwrap();

    let selected = select_protected_update_result(&data, "current-request")
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<UpdateInstallResult>(&selected).unwrap(),
        result
    );
    assert!(select_protected_update_result(&data, "stale-request")
        .unwrap()
        .is_none());
}

#[test]
fn hashes_the_bytes_read_from_the_locked_installer_handle() {
    let mut bytes = &b"verified installer bytes"[..];
    assert_eq!(
        sha256_from_reader(&mut bytes).unwrap(),
        "f12fa6b847f35162dbbacc2fe6870f73824c25140f77218e49b047beb434cfef"
    );
}

#[test]
fn installer_lock_allows_reads_but_denies_write_and_delete_sharing() {
    assert_eq!(INSTALLER_LOCK_SHARE_MODE, 0x0000_0001);
}

#[test]
fn env_overrides_are_used() {
    let _env = EnvGuard::new();
    unsafe {
        env::set_var(RELEASE_API_URL_ENV, "http://127.0.0.1:7777/latest.json");
        env::set_var(CURRENT_VERSION_ENV, "0.0.1");
    }

    assert_eq!(release_api_url(), "http://127.0.0.1:7777/latest.json");
    assert_eq!(current_version_string().unwrap(), "0.0.1");
}

#[test]
fn update_result_is_taken_once() {
    let _env = EnvGuard::new();
    let temp = tempfile::tempdir().unwrap();
    unsafe {
        env::set_var("APPDATA", temp.path());
    }
    let path = update_result_path().unwrap();
    fs::write(
        &path,
        r#"{
  "status": "success",
  "exit_code": 3010,
  "needs_restart": true,
  "message": "restart required",
  "completed_at": "2026-05-27T00:00:00Z",
  "installer_path": "installer.exe",
  "install_log_path": "install.log"
}"#,
    )
    .unwrap();

    let result = take_update_install_result().unwrap().unwrap();

    assert_eq!(result.exit_code, Some(3010));
    assert!(result.needs_restart);
    assert_eq!(
        result.message,
        "更新が完了しました。Windows の再起動が必要です。"
    );
    assert!(take_update_install_result().unwrap().is_none());
}

#[test]
fn protected_update_result_takes_priority_over_malformed_legacy_file() {
    let temp = tempfile::tempdir().unwrap();
    let legacy_path = temp.path().join(UPDATE_RESULT_FILENAME);
    fs::write(&legacy_path, "not valid json").unwrap();
    let protected = r#"{
  "status": "success",
  "exit_code": 0,
  "needs_restart": false,
  "message": "updated",
  "completed_at": "2026-07-21T00:00:00Z",
  "installer_path": "protected-installer.exe",
  "install_log_path": null
}"#
    .to_string();

    let (selected, from_legacy) = select_update_result_data(Some(protected.clone()), &legacy_path)
        .unwrap()
        .unwrap();

    assert_eq!(selected, protected);
    assert!(!from_legacy);
}

#[test]
fn update_result_recovers_legacy_failed_restart_exit_code() {
    let _env = EnvGuard::new();
    let temp = tempfile::tempdir().unwrap();
    unsafe {
        env::set_var("APPDATA", temp.path());
    }
    let path = update_result_path().unwrap();
    fs::write(
        &path,
        r#"{
  "status": "failed",
  "exit_code": 3010,
  "needs_restart": false,
  "message": "譖ｴ譁ｰ縺ｫ螟ｱ謨励＠縺ｾ縺励◆縲らｵゆｺ�繧ｳ繝ｼ繝�: 3010",
  "completed_at": "2026-05-27T00:00:00Z",
  "installer_path": "installer.exe",
  "install_log_path": "install.log"
}"#,
    )
    .unwrap();

    let result = take_update_install_result().unwrap().unwrap();

    assert_eq!(result.status, "success");
    assert_eq!(result.exit_code, Some(3010));
    assert!(result.needs_restart);
    assert_eq!(
        result.message,
        "更新が完了しました。Windows の再起動が必要です。"
    );
}

#[test]
fn update_result_replaces_failed_exit_code_message() {
    let _env = EnvGuard::new();
    let temp = tempfile::tempdir().unwrap();
    unsafe {
        env::set_var("APPDATA", temp.path());
    }
    let path = update_result_path().unwrap();
    fs::write(
        &path,
        r#"{
  "status": "failed",
  "exit_code": 42,
  "needs_restart": false,
  "message": "譖ｴ譁ｰ縺ｫ螟ｱ謨励＠縺ｾ縺励◆縲らｵゆｺ�繧ｳ繝ｼ繝�: 42",
  "completed_at": "2026-05-27T00:00:00Z",
  "installer_path": "installer.exe",
  "install_log_path": "install.log"
}"#,
    )
    .unwrap();

    let result = take_update_install_result().unwrap().unwrap();

    assert_eq!(result.status, "failed");
    assert_eq!(result.exit_code, Some(42));
    assert!(!result.needs_restart);
    assert_eq!(result.message, "更新に失敗しました。終了コード: 42");
}

#[test]
fn update_result_preserves_success_exit_zero() {
    let result: UpdateInstallResult = serde_json::from_str(
        r#"{
  "status": "success",
  "exit_code": 0,
  "needs_restart": false,
  "message": "updated",
  "completed_at": "2026-05-27T00:00:00Z",
  "installer_path": "installer.exe",
  "install_log_path": "install.log"
}"#,
    )
    .unwrap();

    assert_eq!(result.status, "success");
    assert_eq!(result.exit_code, Some(0));
    assert!(!result.needs_restart);
}

#[test]
fn update_result_preserves_failed_exit_code() {
    let result: UpdateInstallResult = serde_json::from_str(
        r#"{
  "status": "failed",
  "exit_code": 42,
  "needs_restart": false,
  "message": "failed",
  "completed_at": "2026-05-27T00:00:00Z",
  "installer_path": "installer.exe",
  "install_log_path": "install.log"
}"#,
    )
    .unwrap();

    assert_eq!(result.status, "failed");
    assert_eq!(result.exit_code, Some(42));
    assert!(!result.needs_restart);
}
