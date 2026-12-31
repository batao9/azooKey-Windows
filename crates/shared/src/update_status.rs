use semver::Version;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

pub const UPDATE_STATUS_SCHEMA_VERSION: u32 = 1;
pub const UPDATE_STATUS_MAX_BYTES: usize = 2048;
pub const UPDATE_VERSION_MAX_LEN: usize = 64;
pub const UPDATE_CHECK_SUCCESS_COOLDOWN_SECS: i64 = 24 * 60 * 60;
pub const UPDATE_CHECK_FAILURE_COOLDOWN_SECS: i64 = 6 * 60 * 60;
pub const UPDATE_STATUS_MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60;
pub const UPDATE_STATUS_FUTURE_SKEW_SECS: i64 = 60 * 60;
pub const GITHUB_LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/batao9/azooKey-Windows/releases/latest";
pub const UPDATE_STATUS_REGISTRY_SUBKEY: &str = r"Software\Azookey\UpdateStatus";
pub const UPDATE_STATUS_REGISTRY_VALUE: &str = "StatusJson";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedUpdateStatus {
    pub schema_version: u32,
    pub checked_for_version: String,
    pub latest_version: Option<String>,
    pub last_attempt_at_unix: i64,
    pub last_success_at_unix: Option<i64>,
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

pub fn parse_canonical_version(raw: &str) -> Option<Version> {
    let trimmed = raw.trim();
    let without_prefix = trimmed.strip_prefix('v').unwrap_or(trimmed);
    if without_prefix.is_empty()
        || without_prefix.len() > UPDATE_VERSION_MAX_LEN
        || !without_prefix.is_ascii()
        || without_prefix.bytes().any(|byte| byte.is_ascii_control())
    {
        return None;
    }
    let parsed = Version::parse(without_prefix).ok()?;
    let canonical = parsed.to_string();
    if canonical.len() > UPDATE_VERSION_MAX_LEN {
        return None;
    }
    Some(parsed)
}

pub fn canonical_version_string(raw: &str) -> Option<String> {
    parse_canonical_version(raw).map(|version| version.to_string())
}

pub fn is_newer_version(current: &str, latest: &str) -> Option<bool> {
    let current = parse_canonical_version(current)?;
    let latest = parse_canonical_version(latest)?;
    Some(latest.cmp_precedence(&current) == Ordering::Greater)
}

pub fn parse_cached_update_status(raw: &str) -> Option<CachedUpdateStatus> {
    if raw.len() > UPDATE_STATUS_MAX_BYTES {
        return None;
    }
    let mut status: CachedUpdateStatus = serde_json::from_str(raw).ok()?;
    if status.schema_version != UPDATE_STATUS_SCHEMA_VERSION {
        return None;
    }
    if status.last_attempt_at_unix <= 0 {
        return None;
    }
    if let Some(last_success) = status.last_success_at_unix {
        if last_success <= 0 {
            return None;
        }
    }
    status.checked_for_version = canonical_version_string(&status.checked_for_version)?;
    status.latest_version = match status.latest_version.as_deref() {
        Some(version) => Some(canonical_version_string(version)?),
        None => None,
    };
    Some(status)
}

pub fn available_update_version(
    status: &CachedUpdateStatus,
    current_version: &str,
    now_unix: i64,
) -> Option<String> {
    if status.schema_version != UPDATE_STATUS_SCHEMA_VERSION || now_unix <= 0 {
        return None;
    }
    let current = parse_canonical_version(current_version)?;
    let checked = parse_canonical_version(&status.checked_for_version)?;
    if checked != current {
        return None;
    }
    let last_success = status.last_success_at_unix?;
    if !is_success_timestamp_fresh(last_success, now_unix) {
        return None;
    }
    let latest = parse_canonical_version(status.latest_version.as_deref()?)?;
    if latest.cmp_precedence(&current) != Ordering::Greater {
        return None;
    }
    Some(latest.to_string())
}

pub fn should_run_background_check(
    existing: Option<&CachedUpdateStatus>,
    current_version: &str,
    now_unix: i64,
) -> bool {
    if now_unix <= 0 {
        return false;
    }
    let Some(current) = parse_canonical_version(current_version) else {
        return false;
    };
    let Some(status) = existing else {
        return true;
    };
    if status.schema_version != UPDATE_STATUS_SCHEMA_VERSION {
        return true;
    }
    let Some(checked) = parse_canonical_version(&status.checked_for_version) else {
        return true;
    };
    if checked != current {
        return true;
    }
    if now_unix < status.last_attempt_at_unix {
        return true;
    }
    let cooldown = if status.last_success_at_unix == Some(status.last_attempt_at_unix) {
        UPDATE_CHECK_SUCCESS_COOLDOWN_SECS
    } else {
        UPDATE_CHECK_FAILURE_COOLDOWN_SECS
    };
    now_unix.saturating_sub(status.last_attempt_at_unix) >= cooldown
}

fn is_recorded_in_invalid_future(prev: &CachedUpdateStatus, now_unix: i64) -> bool {
    let max_allowed = now_unix.saturating_add(UPDATE_STATUS_FUTURE_SKEW_SECS);
    prev.last_attempt_at_unix > max_allowed
        || prev
            .last_success_at_unix
            .is_some_and(|prev_success| prev_success > max_allowed)
}

pub fn merge_success_result(
    existing: Option<&CachedUpdateStatus>,
    current_version: &str,
    latest_tag: &str,
    checked_at_unix: i64,
) -> Option<CachedUpdateStatus> {
    if checked_at_unix <= 0 {
        return None;
    }
    let current = parse_canonical_version(current_version)?;
    let latest = parse_canonical_version(latest_tag)?;
    if let Some(prev) =
        existing.filter(|prev| !is_recorded_in_invalid_future(prev, checked_at_unix))
    {
        if prev.schema_version == UPDATE_STATUS_SCHEMA_VERSION
            && parse_canonical_version(&prev.checked_for_version).as_ref() == Some(&current)
            && prev
                .last_success_at_unix
                .is_some_and(|prev_success| prev_success > checked_at_unix)
        {
            return Some(prev.clone());
        }
    }
    Some(CachedUpdateStatus {
        schema_version: UPDATE_STATUS_SCHEMA_VERSION,
        checked_for_version: current.to_string(),
        latest_version: Some(latest.to_string()),
        last_attempt_at_unix: checked_at_unix,
        last_success_at_unix: Some(checked_at_unix),
    })
}

pub fn merge_failure_result(
    existing: Option<&CachedUpdateStatus>,
    current_version: &str,
    attempt_at_unix: i64,
) -> Option<CachedUpdateStatus> {
    if attempt_at_unix <= 0 {
        return None;
    }
    let current = parse_canonical_version(current_version)?;
    if let Some(prev) =
        existing.filter(|prev| !is_recorded_in_invalid_future(prev, attempt_at_unix))
    {
        if prev.schema_version == UPDATE_STATUS_SCHEMA_VERSION
            && parse_canonical_version(&prev.checked_for_version).as_ref() == Some(&current)
        {
            if prev.last_attempt_at_unix > attempt_at_unix
                || prev
                    .last_success_at_unix
                    .is_some_and(|prev_success| prev_success > attempt_at_unix)
            {
                return Some(prev.clone());
            }
            let keep_cached = prev
                .last_success_at_unix
                .is_some_and(|ts| is_success_timestamp_fresh(ts, attempt_at_unix));
            return Some(CachedUpdateStatus {
                schema_version: UPDATE_STATUS_SCHEMA_VERSION,
                checked_for_version: current.to_string(),
                latest_version: if keep_cached {
                    prev.latest_version.clone()
                } else {
                    None
                },
                last_attempt_at_unix: attempt_at_unix,
                last_success_at_unix: if keep_cached {
                    prev.last_success_at_unix
                } else {
                    None
                },
            });
        }
    }
    Some(CachedUpdateStatus {
        schema_version: UPDATE_STATUS_SCHEMA_VERSION,
        checked_for_version: current.to_string(),
        latest_version: None,
        last_attempt_at_unix: attempt_at_unix,
        last_success_at_unix: None,
    })
}

fn is_success_timestamp_fresh(last_success_unix: i64, now_unix: i64) -> bool {
    if last_success_unix <= 0 || now_unix <= 0 {
        return false;
    }
    if now_unix < last_success_unix.saturating_sub(UPDATE_STATUS_FUTURE_SKEW_SECS) {
        return false;
    }
    now_unix.saturating_sub(last_success_unix) <= UPDATE_STATUS_MAX_AGE_SECS
}

#[cfg(windows)]
pub mod store {
    use super::{
        available_update_version, merge_failure_result, merge_success_result, now_unix_secs,
        parse_cached_update_status, CachedUpdateStatus, UPDATE_STATUS_MAX_BYTES,
        UPDATE_STATUS_REGISTRY_SUBKEY, UPDATE_STATUS_REGISTRY_VALUE,
    };
    use windows::{
        core::{w, PCWSTR},
        Win32::{
            Foundation::{
                CloseHandle, LocalFree, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
                HANDLE, HLOCAL, WAIT_ABANDONED, WAIT_OBJECT_0,
            },
            Security::{
                Authorization::{
                    ConvertStringSidToSidW, GetSecurityInfo, SetEntriesInAclW, SetSecurityInfo,
                    EXPLICIT_ACCESS_W, GRANT_ACCESS, SE_REGISTRY_KEY, TRUSTEE_IS_SID,
                    TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
                },
                ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE, PSECURITY_DESCRIPTOR, PSID,
            },
            Storage::FileSystem::{READ_CONTROL, WRITE_DAC},
            System::{
                Registry::{
                    RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW, HKEY,
                    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE,
                    REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_SZ,
                },
                Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
            },
        },
    };

    const SUBKEY_WIDE: PCWSTR = w!(r"Software\Azookey\UpdateStatus");
    const VALUE_WIDE: PCWSTR = w!("StatusJson");
    const ALL_APPLICATION_PACKAGES_SID: PCWSTR = w!("S-1-15-2-1");
    const WRITE_LOCK_MUTEX_NAME: PCWSTR = w!(r"Local\AzookeyUpdateStatusWriteLock");
    const WRITE_LOCK_TIMEOUT_MS: u32 = 5_000;

    struct UpdateStatusWriteLock {
        handle: HANDLE,
        acquired: bool,
    }

    impl UpdateStatusWriteLock {
        fn acquire() -> Result<Self, String> {
            Self::acquire_named(WRITE_LOCK_MUTEX_NAME, WRITE_LOCK_TIMEOUT_MS)
        }

        fn acquire_named(name: PCWSTR, timeout_ms: u32) -> Result<Self, String> {
            let handle = unsafe { CreateMutexW(None, false, name) }
                .map_err(|error| format!("failed to create update status mutex: {error}"))?;
            let wait = unsafe { WaitForSingleObject(handle, timeout_ms) };
            if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                Ok(Self {
                    handle,
                    acquired: true,
                })
            } else {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Err(format!(
                    "failed to acquire update status write mutex: wait={wait:?}"
                ))
            }
        }
    }

    impl Drop for UpdateStatusWriteLock {
        fn drop(&mut self) {
            unsafe {
                if self.acquired {
                    let _ = ReleaseMutex(self.handle);
                }
                let _ = CloseHandle(self.handle);
            }
        }
    }

    struct OwnedRegKey(HKEY);

    impl Drop for OwnedRegKey {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    pub fn read_cached_update_status() -> Option<CachedUpdateStatus> {
        let raw = read_registry_status_json()?;
        parse_cached_update_status(&raw)
    }

    pub fn read_available_update_for_current_version(current_version: &str) -> Option<String> {
        let status = read_cached_update_status()?;
        available_update_version(&status, current_version, now_unix_secs())
    }

    pub fn record_update_check_success(
        current_version: &str,
        latest_tag: &str,
        checked_at_unix: i64,
    ) -> Result<(), String> {
        let _lock = UpdateStatusWriteLock::acquire()?;
        let existing = read_cached_update_status();
        let Some(merged) = merge_success_result(
            existing.as_ref(),
            current_version,
            latest_tag,
            checked_at_unix,
        ) else {
            return Err("invalid version or timestamp for update status".to_string());
        };
        if existing.as_ref() == Some(&merged) {
            return Ok(());
        }
        write_cached_update_status(&merged)
    }

    pub fn record_update_check_failure(
        current_version: &str,
        attempt_at_unix: i64,
    ) -> Result<(), String> {
        let _lock = UpdateStatusWriteLock::acquire()?;
        let existing = read_cached_update_status();
        let Some(merged) =
            merge_failure_result(existing.as_ref(), current_version, attempt_at_unix)
        else {
            return Err("invalid version or timestamp for update failure status".to_string());
        };
        if existing.as_ref() == Some(&merged) {
            return Ok(());
        }
        write_cached_update_status(&merged)
    }

    #[cfg(test)]
    pub(super) fn run_serialized_with_named_mutex<T>(
        name: PCWSTR,
        f: impl FnOnce() -> T,
    ) -> Result<T, String> {
        let _lock = UpdateStatusWriteLock::acquire_named(name, WRITE_LOCK_TIMEOUT_MS)?;
        Ok(f())
    }

    pub fn write_cached_update_status(status: &CachedUpdateStatus) -> Result<(), String> {
        let json = serde_json::to_string(status)
            .map_err(|error| format!("failed to serialize update status: {error}"))?;
        if json.len() > UPDATE_STATUS_MAX_BYTES {
            return Err("serialized update status exceeds size limit".to_string());
        }

        let (key, can_update_dac) = open_or_create_status_key()?;
        if can_update_dac {
            grant_appcontainer_read_on_status_key(key.0);
        }

        let wide: Vec<u16> = json.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = unsafe {
            std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * size_of::<u16>())
        };
        let status_code = unsafe { RegSetValueExW(key.0, VALUE_WIDE, 0, REG_SZ, Some(bytes)) };
        if status_code != ERROR_SUCCESS {
            return Err(format!(
                "failed to write {}\\{}: {:?}",
                UPDATE_STATUS_REGISTRY_SUBKEY, UPDATE_STATUS_REGISTRY_VALUE, status_code
            ));
        }
        Ok(())
    }

    fn open_or_create_status_key() -> Result<(OwnedRegKey, bool), String> {
        let mut hkey = HKEY::default();
        let full_access = REG_SAM_FLAGS(KEY_SET_VALUE.0 | WRITE_DAC.0 | READ_CONTROL.0);
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                SUBKEY_WIDE,
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                full_access,
                None,
                &mut hkey,
                None,
            )
        };
        if status == ERROR_SUCCESS {
            return Ok((OwnedRegKey(hkey), true));
        }

        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                SUBKEY_WIDE,
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
        };
        if status == ERROR_SUCCESS {
            return Ok((OwnedRegKey(hkey), false));
        }

        Err(format!(
            "failed to open or create HKCU\\{}: {:?}",
            UPDATE_STATUS_REGISTRY_SUBKEY, status
        ))
    }

    fn grant_appcontainer_read_on_status_key(hkey: HKEY) {
        unsafe {
            let mut existing_dacl: *mut ACL = std::ptr::null_mut();
            let mut security_descriptor = PSECURITY_DESCRIPTOR::default();
            let get_status = GetSecurityInfo(
                HANDLE(hkey.0),
                SE_REGISTRY_KEY,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(&mut existing_dacl),
                None,
                Some(&mut security_descriptor),
            );
            if get_status != ERROR_SUCCESS {
                return;
            }

            let mut appcontainer_sid = PSID::default();
            let sid_ok =
                ConvertStringSidToSidW(ALL_APPLICATION_PACKAGES_SID, &mut appcontainer_sid).is_ok();
            if sid_ok && !appcontainer_sid.0.is_null() {
                let ea = EXPLICIT_ACCESS_W {
                    grfAccessPermissions: KEY_READ.0,
                    grfAccessMode: GRANT_ACCESS,
                    grfInheritance: NO_INHERITANCE,
                    Trustee: TRUSTEE_W {
                        pMultipleTrustee: std::ptr::null_mut(),
                        MultipleTrusteeOperation: Default::default(),
                        TrusteeForm: TRUSTEE_IS_SID,
                        TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                        ptstrName: windows::core::PWSTR(appcontainer_sid.0.cast()),
                    },
                };
                let mut new_dacl: *mut ACL = std::ptr::null_mut();
                let acl_status = SetEntriesInAclW(
                    Some(&[ea]),
                    if existing_dacl.is_null() {
                        None
                    } else {
                        Some(existing_dacl)
                    },
                    &mut new_dacl,
                );
                if acl_status == ERROR_SUCCESS && !new_dacl.is_null() {
                    let _ = SetSecurityInfo(
                        HANDLE(hkey.0),
                        SE_REGISTRY_KEY,
                        DACL_SECURITY_INFORMATION,
                        None,
                        None,
                        Some(new_dacl),
                        None,
                    );
                    let _ = LocalFree(HLOCAL(new_dacl.cast()));
                }
                let _ = LocalFree(HLOCAL(appcontainer_sid.0));
            }

            if !security_descriptor.0.is_null() {
                let _ = LocalFree(HLOCAL(security_descriptor.0));
            }
        }
    }

    fn read_registry_status_json() -> Option<String> {
        let mut value_type = REG_VALUE_TYPE::default();
        let mut data_size = 0u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                SUBKEY_WIDE,
                VALUE_WIDE,
                RRF_RT_REG_SZ,
                Some(&mut value_type),
                None,
                Some(&mut data_size),
            )
        };
        if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            return None;
        }
        if status != ERROR_SUCCESS || data_size == 0 {
            return None;
        }
        let max_utf16_bytes = ((UPDATE_STATUS_MAX_BYTES + 1) * size_of::<u16>()) as u32;
        if data_size > max_utf16_bytes {
            return None;
        }

        let mut data = vec![0u16; (data_size as usize).div_ceil(2)];
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                SUBKEY_WIDE,
                VALUE_WIDE,
                RRF_RT_REG_SZ,
                Some(&mut value_type),
                Some(data.as_mut_ptr().cast()),
                Some(&mut data_size),
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let mut len = (data_size as usize) / 2;
        if data.get(len.saturating_sub(1)) == Some(&0) {
            len = len.saturating_sub(1);
        }
        String::from_utf16(&data[..len]).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        available_update_version, canonical_version_string, is_newer_version, merge_failure_result,
        merge_success_result, parse_cached_update_status, should_run_background_check,
        CachedUpdateStatus, UPDATE_CHECK_FAILURE_COOLDOWN_SECS, UPDATE_CHECK_SUCCESS_COOLDOWN_SECS,
        UPDATE_STATUS_FUTURE_SKEW_SECS, UPDATE_STATUS_MAX_AGE_SECS, UPDATE_STATUS_MAX_BYTES,
        UPDATE_STATUS_SCHEMA_VERSION,
    };

    #[test]
    fn build_version_is_valid_semver() {
        assert!(canonical_version_string(crate::APP_BUILD_VERSION).is_some());
    }

    #[test]
    fn semver_ordering_handles_prerelease_and_build_metadata() {
        assert_eq!(
            is_newer_version("0.1.0-batao.15", "v0.1.0-batao.16"),
            Some(true)
        );
        assert_eq!(is_newer_version("0.1.0-batao.16", "0.1.0"), Some(true));
        assert_eq!(is_newer_version("0.1.0", "0.1.0-batao.16"), Some(false));
        assert_eq!(
            is_newer_version("0.1.0+build.1", "0.1.0+build.2"),
            Some(false)
        );
        assert_eq!(
            is_newer_version("0.1.0+build.1", "0.1.1+build.0"),
            Some(true)
        );
    }

    #[test]
    fn canonical_version_rejects_malformed_and_oversized_tags() {
        assert_eq!(canonical_version_string(""), None);
        assert_eq!(canonical_version_string("not-a-version"), None);
        assert_eq!(canonical_version_string("0.1.0\r\n&evil"), None);
        assert_eq!(canonical_version_string("vv0.1.0"), None);
        let oversized = format!("0.1.0-{}", "a".repeat(70));
        assert_eq!(canonical_version_string(&oversized), None);
    }

    #[test]
    fn parse_cached_status_rejects_oversized_or_malformed_json() {
        let oversized = " ".repeat(UPDATE_STATUS_MAX_BYTES + 1);
        assert_eq!(parse_cached_update_status(&oversized), None);
        assert_eq!(parse_cached_update_status("{}"), None);

        let wrong_schema = serde_json::to_string(&CachedUpdateStatus {
            schema_version: 99,
            checked_for_version: "0.1.0".into(),
            latest_version: Some("0.2.0".into()),
            last_attempt_at_unix: 1_700_000_000,
            last_success_at_unix: Some(1_700_000_000),
        })
        .unwrap();
        assert_eq!(parse_cached_update_status(&wrong_schema), None);

        let bad_latest = serde_json::to_string(&CachedUpdateStatus {
            schema_version: UPDATE_STATUS_SCHEMA_VERSION,
            checked_for_version: "0.1.0".into(),
            latest_version: Some("bad tag".into()),
            last_attempt_at_unix: 1_700_000_000,
            last_success_at_unix: Some(1_700_000_000),
        })
        .unwrap();
        assert_eq!(parse_cached_update_status(&bad_latest), None);
    }

    #[test]
    fn available_update_clears_after_upgrade_or_expiry_or_rollback() {
        let now = 1_700_000_000;
        let status = merge_success_result(None, "0.1.0-batao.15", "v0.1.0-batao.16", now).unwrap();
        assert_eq!(
            available_update_version(&status, "0.1.0-batao.15", now + 60),
            Some("0.1.0-batao.16".to_string())
        );
        // After upgrading to 0.1.0-batao.16, stale record for .15 must not show badge.
        assert_eq!(
            available_update_version(&status, "0.1.0-batao.16", now + 60),
            None
        );
        // Expired after 7 days.
        assert_eq!(
            available_update_version(
                &status,
                "0.1.0-batao.15",
                now + UPDATE_STATUS_MAX_AGE_SECS + 1
            ),
            None
        );
        // Significant clock rollback invalidates cached badge.
        assert_eq!(
            available_update_version(
                &status,
                "0.1.0-batao.15",
                now - UPDATE_STATUS_FUTURE_SKEW_SECS - 1
            ),
            None
        );
    }

    #[test]
    fn background_check_cooldown_respects_success_failure_upgrade_and_rollback() {
        let now = 1_700_000_000;
        assert!(should_run_background_check(None, "0.1.0", now));

        let ok = merge_success_result(None, "0.1.0", "0.2.0", now).unwrap();
        assert!(!should_run_background_check(
            Some(&ok),
            "0.1.0",
            now + UPDATE_CHECK_SUCCESS_COOLDOWN_SECS - 1
        ));
        assert!(should_run_background_check(
            Some(&ok),
            "0.1.0",
            now + UPDATE_CHECK_SUCCESS_COOLDOWN_SECS
        ));
        // Upgraded version bypasses cooldown immediately.
        assert!(should_run_background_check(Some(&ok), "0.2.0", now + 10));
        // Clock rollback triggers fresh check.
        assert!(should_run_background_check(Some(&ok), "0.1.0", now - 10));

        // Failure uses shorter cooldown and preserves valid cached update.
        let failed =
            merge_failure_result(Some(&ok), "0.1.0", now + UPDATE_CHECK_SUCCESS_COOLDOWN_SECS)
                .unwrap();
        assert_eq!(failed.latest_version.as_deref(), Some("0.2.0"));
        assert_eq!(failed.last_success_at_unix, Some(now));
        assert!(!should_run_background_check(
            Some(&failed),
            "0.1.0",
            failed.last_attempt_at_unix + UPDATE_CHECK_FAILURE_COOLDOWN_SECS - 1
        ));
        assert!(should_run_background_check(
            Some(&failed),
            "0.1.0",
            failed.last_attempt_at_unix + UPDATE_CHECK_FAILURE_COOLDOWN_SECS
        ));
    }

    #[test]
    fn older_concurrent_check_cannot_overwrite_newer_result() {
        let newer = merge_success_result(None, "0.1.0", "0.3.0", 2_000_000_000).unwrap();
        let older_success =
            merge_success_result(Some(&newer), "0.1.0", "0.2.0", 1_999_999_000).unwrap();
        assert_eq!(older_success, newer);

        let older_failure = merge_failure_result(Some(&newer), "0.1.0", 1_999_999_000).unwrap();
        assert_eq!(older_failure, newer);
    }

    #[test]
    fn failure_clears_expired_cached_availability() {
        let old = merge_success_result(None, "0.1.0", "0.2.0", 1_700_000_000).unwrap();
        let after_expiry = merge_failure_result(
            Some(&old),
            "0.1.0",
            1_700_000_000 + UPDATE_STATUS_MAX_AGE_SECS + 10,
        )
        .unwrap();
        assert_eq!(after_expiry.latest_version, None);
        assert_eq!(after_expiry.last_success_at_unix, None);
    }

    #[test]
    fn clock_rollback_past_skew_allows_recovery_on_next_check() {
        let future = 2_000_000_000;
        let rolled_back = future - UPDATE_STATUS_FUTURE_SKEW_SECS - 120;
        let recorded_in_future = merge_success_result(None, "0.1.0", "0.2.0", future).unwrap();
        assert_eq!(
            available_update_version(&recorded_in_future, "0.1.0", rolled_back),
            None
        );

        // Fresh success after clock rollback must overwrite the invalid future record and restore the badge.
        let recovered =
            merge_success_result(Some(&recorded_in_future), "0.1.0", "0.2.0", rolled_back).unwrap();
        assert_eq!(recovered.last_attempt_at_unix, rolled_back);
        assert_eq!(recovered.last_success_at_unix, Some(rolled_back));
        assert_eq!(
            available_update_version(&recovered, "0.1.0", rolled_back + 5),
            Some("0.2.0".to_string())
        );

        // Fresh failure after clock rollback clears the invalid future record rather than pinning it.
        let failed = merge_failure_result(Some(&recorded_in_future), "0.1.0", rolled_back).unwrap();
        assert_eq!(failed.last_attempt_at_unix, rolled_back);
        assert_eq!(failed.last_success_at_unix, None);
        assert_eq!(failed.latest_version, None);
    }

    #[cfg(windows)]
    #[test]
    fn serialized_write_mutex_blocks_second_writer_until_first_releases() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            mpsc, Arc,
        };
        use std::time::Duration;
        use windows::core::PCWSTR;

        let mutex_name: Vec<u16> = format!(
            "Local\\AzookeyUpdateStatusWriteLockTest-{}",
            std::process::id()
        )
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

        let second_entered = Arc::new(AtomicBool::new(false));
        let (first_locked_tx, first_locked_rx) = mpsc::channel();
        let (second_done_tx, second_done_rx) = mpsc::channel();

        let name_first = mutex_name.clone();
        let second_entered_check = Arc::clone(&second_entered);
        let first = std::thread::spawn(move || {
            super::store::run_serialized_with_named_mutex(PCWSTR(name_first.as_ptr()), || {
                first_locked_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(120));
                // While the first writer holds the named mutex, the second writer must not enter.
                assert!(!second_entered_check.load(Ordering::SeqCst));
            })
            .unwrap();
        });

        let name_second = mutex_name;
        let second_entered_flag = Arc::clone(&second_entered);
        let second = std::thread::spawn(move || {
            first_locked_rx.recv().unwrap();
            super::store::run_serialized_with_named_mutex(PCWSTR(name_second.as_ptr()), || {
                second_entered_flag.store(true, Ordering::SeqCst);
            })
            .unwrap();
            second_done_tx.send(()).unwrap();
        });

        first.join().unwrap();
        second.join().unwrap();
        second_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(second_entered.load(Ordering::SeqCst));
    }
}
