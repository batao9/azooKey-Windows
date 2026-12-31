use anyhow::{anyhow, Context as _, Result};
use serde::Serialize;
use shared::tsf_profile::{
    azookey_input_dll_tip, azookey_override_tip, GUID_PROFILE_U128, GUID_TEXT_SERVICE_U128,
    LANGID_JA_JP,
};
use std::sync::{Mutex, OnceLock};

const LOTP_INPUTPROCESSOR: u32 = 1;
const LOT_DEFAULT: u32 = 0x0001;
const LOT_DISABLED: u32 = 0x0002;

#[cfg(windows)]
const MAX_ENUM_RETRIES: usize = 4;
#[cfg(windows)]
const USER_PROFILE_REGISTRY_KEY: &str = r"Control Panel\International\User Profile";
#[cfg(windows)]
const INPUT_METHOD_OVERRIDE_VALUE: &str = "InputMethodOverride";
#[cfg(windows)]
const WINDOWS_TYPING_SETTINGS_URI: &str = "ms-settings:typing";
#[cfg(windows)]
const HRESULT_ERROR_FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;
#[cfg(windows)]
const HRESULT_ERROR_PATH_NOT_FOUND: i32 = 0x8007_0003_u32 as i32;

static DEFAULT_IME_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn default_ime_lock() -> std::sync::MutexGuard<'static, ()> {
    DEFAULT_IME_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultImeState {
    Default,
    NotDefault,
    NotRegistered,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DefaultImeStatus {
    pub state: DefaultImeState,
    pub registered: bool,
    pub enabled: bool,
    pub is_default: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetDefaultImeResponse {
    pub applied: bool,
    pub enabled_now: bool,
    pub status: DefaultImeStatus,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EnumeratedProfile {
    profile_type: u32,
    langid: u16,
    clsid: u128,
    profile: u128,
    flags: u32,
}

impl EnumeratedProfile {
    fn is_azookey(&self) -> bool {
        self.profile_type == LOTP_INPUTPROCESSOR
            && self.langid == LANGID_JA_JP
            && self.clsid == GUID_TEXT_SERVICE_U128
            && self.profile == GUID_PROFILE_U128
    }

    fn is_enabled(&self) -> bool {
        (self.flags & LOT_DISABLED) == 0
    }

    fn is_default(&self) -> bool {
        self.is_enabled() && (self.flags & LOT_DEFAULT) != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedOverride {
    Tip {
        langid: u16,
        clsid: u128,
        profile: u128,
    },
    Other,
}

fn parse_guid_braced(input: &str) -> Option<u128> {
    let bytes = input.as_bytes();
    if bytes.len() != 38 || bytes[0] != b'{' || bytes[37] != b'}' {
        return None;
    }
    let inner = &input[1..37];
    if inner.as_bytes()[8] != b'-'
        || inner.as_bytes()[13] != b'-'
        || inner.as_bytes()[18] != b'-'
        || inner.as_bytes()[23] != b'-'
    {
        return None;
    }
    let data1 = u32::from_str_radix(&inner[0..8], 16).ok()?;
    let data2 = u16::from_str_radix(&inner[9..13], 16).ok()?;
    let data3 = u16::from_str_radix(&inner[14..18], 16).ok()?;
    let data4_hi = u16::from_str_radix(&inner[19..23], 16).ok()?;
    let data4_lo = u64::from_str_radix(&inner[24..36], 16).ok()?;
    let data4 = ((data4_hi as u64) << 48) | data4_lo;
    Some(
        ((data1 as u128) << 96) | ((data2 as u128) << 80) | ((data3 as u128) << 64) | data4 as u128,
    )
}

fn parse_override_value(raw: &str) -> Option<ParsedOverride> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Some((lang_part, rest)) = trimmed.split_once(':') else {
        return Some(ParsedOverride::Other);
    };
    let lang_hex = lang_part
        .strip_prefix("0x")
        .or_else(|| lang_part.strip_prefix("0X"))
        .unwrap_or(lang_part);
    if lang_hex.len() != 4 || !lang_hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(ParsedOverride::Other);
    }
    let Ok(langid) = u16::from_str_radix(lang_hex, 16) else {
        return Some(ParsedOverride::Other);
    };
    if rest.len() == 76 && rest.is_ascii() {
        if let (Some(clsid), Some(profile)) = (
            parse_guid_braced(&rest[..38]),
            parse_guid_braced(&rest[38..]),
        ) {
            return Some(ParsedOverride::Tip {
                langid,
                clsid,
                profile,
            });
        }
    }
    Some(ParsedOverride::Other)
}

fn evaluate_status(
    registered: bool,
    enumerated: &[EnumeratedProfile],
    override_raw: Option<&str>,
) -> DefaultImeStatus {
    if !registered {
        return DefaultImeStatus {
            state: DefaultImeState::NotRegistered,
            registered: false,
            enabled: false,
            is_default: false,
            detail: None,
        };
    }

    let enabled = enumerated
        .iter()
        .any(|profile| profile.is_azookey() && profile.is_enabled());
    let enumerated_is_default = enumerated
        .iter()
        .any(|profile| profile.is_azookey() && profile.is_default());
    let other_enabled_default = enumerated
        .iter()
        .any(|profile| !profile.is_azookey() && profile.is_default());

    if let Some(parsed) = override_raw.and_then(parse_override_value) {
        let override_matches_azookey = matches!(
            parsed,
            ParsedOverride::Tip {
                langid,
                clsid,
                profile,
            } if langid == LANGID_JA_JP
                && clsid == GUID_TEXT_SERVICE_U128
                && profile == GUID_PROFILE_U128
        );
        return if override_matches_azookey && enabled {
            DefaultImeStatus {
                state: DefaultImeState::Default,
                registered: true,
                enabled: true,
                is_default: true,
                detail: None,
            }
        } else if override_matches_azookey {
            DefaultImeStatus {
                state: DefaultImeState::NotDefault,
                registered: true,
                enabled: false,
                is_default: false,
                detail: Some(
                    "既定の入力方式の上書きに azooKey が指定されていますが、入力方式が有効になっていません。"
                        .to_string(),
                ),
            }
        } else {
            DefaultImeStatus {
                state: DefaultImeState::NotDefault,
                registered: true,
                enabled,
                is_default: false,
                detail: None,
            }
        };
    }

    if enumerated_is_default && !other_enabled_default {
        DefaultImeStatus {
            state: DefaultImeState::Default,
            registered: true,
            enabled: true,
            is_default: true,
            detail: None,
        }
    } else if enumerated_is_default && other_enabled_default {
        DefaultImeStatus {
            state: DefaultImeState::Unknown,
            registered: true,
            enabled: true,
            is_default: false,
            detail: Some(
                "複数の既定の入力方式が検出されたため、既定の IME を確定できませんでした。"
                    .to_string(),
            ),
        }
    } else if !enabled || other_enabled_default {
        DefaultImeStatus {
            state: DefaultImeState::NotDefault,
            registered: true,
            enabled,
            is_default: false,
            detail: None,
        }
    } else {
        DefaultImeStatus {
            state: DefaultImeState::Unknown,
            registered: true,
            enabled: true,
            is_default: false,
            detail: Some("Windows から既定の IME を判別できませんでした。".to_string()),
        }
    }
}

trait DefaultImeOps {
    fn is_registered(&mut self) -> Result<bool>;
    fn enum_enabled_profiles(&mut self) -> Result<Vec<EnumeratedProfile>>;
    fn read_input_method_override(&mut self) -> Result<Option<String>>;
    fn install_tip(&mut self, tip: &str) -> Result<()>;
    fn set_default_tip(&mut self, tip: &str) -> Result<()>;
    fn set_input_method_override(&mut self, override_tip: &str) -> Result<()>;
}

fn read_status_with(ops: &mut impl DefaultImeOps) -> Result<DefaultImeStatus> {
    let registered = ops.is_registered()?;
    if !registered {
        return Ok(evaluate_status(false, &[], None));
    }
    let enumerated = ops.enum_enabled_profiles()?;
    let override_raw = ops.read_input_method_override()?;
    Ok(evaluate_status(true, &enumerated, override_raw.as_deref()))
}

fn set_default_ime_with(ops: &mut impl DefaultImeOps) -> Result<SetDefaultImeResponse> {
    let registered = ops.is_registered()?;
    if !registered {
        return Ok(SetDefaultImeResponse {
            applied: false,
            enabled_now: false,
            status: evaluate_status(false, &[], None),
            message: Some(
                "azooKey が Windows に登録されていません。インストーラーを実行して登録してください。"
                    .to_string(),
            ),
        });
    }

    let before_profiles = ops.enum_enabled_profiles()?;
    let before_override = ops.read_input_method_override()?;
    let status_before = evaluate_status(true, &before_profiles, before_override.as_deref());
    if status_before.state == DefaultImeState::Default {
        return Ok(SetDefaultImeResponse {
            applied: true,
            enabled_now: false,
            status: status_before,
            message: None,
        });
    }

    let input_dll_tip = azookey_input_dll_tip();
    let mut enabled_now = false;
    if !status_before.enabled {
        ops.install_tip(&input_dll_tip)
            .context("azooKey の入力方式を有効にできませんでした")?;
        let after_install = ops.enum_enabled_profiles()?;
        let is_now_enabled = after_install
            .iter()
            .any(|profile| profile.is_azookey() && profile.is_enabled());
        if !is_now_enabled {
            return Err(anyhow!(
                "azooKey の入力方式を有効化しましたが、有効な入力方式一覧に反映されませんでした。"
            ));
        }
        enabled_now = true;
    }

    let native_set_error = ops.set_default_tip(&input_dll_tip).err();
    let mut status_after = read_status_with(ops)?;
    if status_after.state == DefaultImeState::Default {
        return Ok(SetDefaultImeResponse {
            applied: true,
            enabled_now,
            status: status_after,
            message: None,
        });
    }

    // Windows 10/11 can retain an explicit InputMethodOverride or primary-language
    // selection that SetDefaultLayoutOrTip alone does not supersede. Fall back to
    // the documented International override cmdlet and verify by readback.
    let override_error = ops.set_input_method_override(&azookey_override_tip()).err();
    status_after = read_status_with(ops)?;
    if status_after.state == DefaultImeState::Default {
        return Ok(SetDefaultImeResponse {
            applied: true,
            enabled_now,
            status: status_after,
            message: None,
        });
    }

    let base_message = if enabled_now {
        "azooKey を有効にしましたが、既定の IME への変更を確認できませんでした。"
    } else {
        "既定の IME への変更を確認できませんでした。"
    };
    let message = match (native_set_error, override_error) {
        (Some(native), Some(override_err)) => format!(
            "{base_message} Windows のキーボード詳細設定から変更してください。（詳細: {native:#} / {override_err:#}）"
        ),
        (Some(err), None) | (None, Some(err)) => {
            format!("{base_message} Windows のキーボード詳細設定から変更してください。（詳細: {err:#}）")
        }
        (None, None) => {
            format!("{base_message} Windows のキーボード詳細設定から変更してください。")
        }
    };

    Ok(SetDefaultImeResponse {
        applied: false,
        enabled_now,
        status: status_after,
        message: Some(message),
    })
}

#[cfg(any(windows, test))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawGuid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[cfg(any(windows, test))]
impl RawGuid {
    fn to_u128(self) -> u128 {
        ((self.data1 as u128) << 96)
            | ((self.data2 as u128) << 80)
            | ((self.data3 as u128) << 64)
            | (u64::from_be_bytes(self.data4) as u128)
    }
}

#[cfg(any(windows, test))]
#[repr(C)]
#[derive(Clone, Copy)]
struct LayoutOrTipProfile {
    profile_type: u32,
    langid: u16,
    clsid: RawGuid,
    profile: RawGuid,
    category: RawGuid,
    substitute_layout: u32,
    flags: u32,
    id: [u16; 260],
}

#[cfg(any(windows, test))]
impl Default for LayoutOrTipProfile {
    fn default() -> Self {
        Self {
            profile_type: 0,
            langid: 0,
            clsid: RawGuid::default(),
            profile: RawGuid::default(),
            category: RawGuid::default(),
            substitute_layout: 0,
            flags: 0,
            id: [0; 260],
        }
    }
}

#[cfg(any(windows, test))]
impl From<LayoutOrTipProfile> for EnumeratedProfile {
    fn from(value: LayoutOrTipProfile) -> Self {
        Self {
            profile_type: value.profile_type,
            langid: value.langid,
            clsid: value.clsid.to_u128(),
            profile: value.profile.to_u128(),
            flags: value.flags,
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::OsStr,
        os::windows::{ffi::OsStrExt as _, process::CommandExt as _},
        path::PathBuf,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    use windows::{
        core::{s, w, GUID, PCSTR, PCWSTR},
        Win32::{
            Foundation::{
                FreeLibrary, BOOL, HANDLE, HMODULE, HWND, RPC_E_CHANGED_MODE, S_FALSE, S_OK,
            },
            System::{
                Com::{
                    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
                    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
                },
                LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
            },
            UI::{
                Shell::{FOLDERID_System, SHGetKnownFolderPath, ShellExecuteW, KF_FLAG_DEFAULT},
                TextServices::{
                    CLSID_TF_InputProcessorProfiles, ITfInputProcessorProfileMgr,
                    TF_INPUTPROCESSORPROFILE, TF_PROFILETYPE_INPUTPROCESSOR,
                },
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const POWERSHELL_TIMEOUT: Duration = Duration::from_secs(15);

    type EnumEnabledLayoutOrTipFn = unsafe extern "system" fn(
        psz_user_reg: PCWSTR,
        psz_system_reg: PCWSTR,
        psz_software_reg: PCWSTR,
        p_layout_or_tip_profile: *mut LayoutOrTipProfile,
        u_buf_length: u32,
    ) -> u32;
    type InstallLayoutOrTipFn = unsafe extern "system" fn(psz: PCWSTR, dw_flags: u32) -> BOOL;
    type SetDefaultLayoutOrTipFn = unsafe extern "system" fn(psz: PCWSTR, dw_flags: u32) -> BOOL;

    fn encode_wide_nul(value: &str) -> Vec<u16> {
        OsStr::new(value).encode_wide().chain(Some(0)).collect()
    }

    struct ComApartmentGuard;

    impl Drop for ComApartmentGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    fn with_sta_com<T, F>(f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == S_OK || hr == S_FALSE {
            let _guard = ComApartmentGuard;
            return f();
        }
        if hr == RPC_E_CHANGED_MODE {
            return std::thread::Builder::new()
                .name("azookey-default-ime-sta".to_string())
                .spawn(move || {
                    let thread_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                    if thread_hr != S_OK && thread_hr != S_FALSE {
                        return Err(anyhow::Error::new(windows::core::Error::from(thread_hr))
                            .context("COM STA の初期化に失敗しました"));
                    }
                    let _guard = ComApartmentGuard;
                    f()
                })
                .context("STA スレッドの作成に失敗しました")?
                .join()
                .map_err(|_| anyhow!("既定の IME 操作スレッドが異常終了しました"))?;
        }
        Err(anyhow::Error::new(windows::core::Error::from(hr))
            .context("COM STA の初期化に失敗しました"))
    }

    struct InputDll {
        module: HMODULE,
        enum_enabled: EnumEnabledLayoutOrTipFn,
        install: InstallLayoutOrTipFn,
        set_default: SetDefaultLayoutOrTipFn,
    }

    impl InputDll {
        fn load() -> Result<Self> {
            let module = unsafe {
                LoadLibraryExW(
                    w!("input.dll"),
                    HANDLE::default(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                )
            }
            .context("System32 から input.dll を読み込めませんでした")?;

            let resolve = |name: PCSTR| -> Result<usize> {
                let proc = unsafe { GetProcAddress(module, name) };
                proc.map(|func| func as usize).ok_or_else(|| {
                    anyhow!(
                        "input.dll から必要な API ({}) を解決できませんでした",
                        unsafe { name.to_string().unwrap_or_default() }
                    )
                })
            };

            let enum_enabled_addr = match resolve(s!("EnumEnabledLayoutOrTip")) {
                Ok(addr) => addr,
                Err(error) => {
                    let _ = unsafe { FreeLibrary(module) };
                    return Err(error);
                }
            };
            let install_addr = match resolve(s!("InstallLayoutOrTip")) {
                Ok(addr) => addr,
                Err(error) => {
                    let _ = unsafe { FreeLibrary(module) };
                    return Err(error);
                }
            };
            let set_default_addr = match resolve(s!("SetDefaultLayoutOrTip")) {
                Ok(addr) => addr,
                Err(error) => {
                    let _ = unsafe { FreeLibrary(module) };
                    return Err(error);
                }
            };

            unsafe {
                Ok(Self {
                    module,
                    enum_enabled: std::mem::transmute::<usize, EnumEnabledLayoutOrTipFn>(
                        enum_enabled_addr,
                    ),
                    install: std::mem::transmute::<usize, InstallLayoutOrTipFn>(install_addr),
                    set_default: std::mem::transmute::<usize, SetDefaultLayoutOrTipFn>(
                        set_default_addr,
                    ),
                })
            }
        }

        fn enum_enabled_profiles(&self) -> Result<Vec<EnumeratedProfile>> {
            for _ in 0..MAX_ENUM_RETRIES {
                let needed = unsafe {
                    (self.enum_enabled)(
                        PCWSTR::null(),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        std::ptr::null_mut(),
                        0,
                    )
                };
                if needed == 0 {
                    return Ok(Vec::new());
                }
                let capacity = needed.saturating_add(4);
                let mut buffer = vec![LayoutOrTipProfile::default(); capacity as usize];
                let count = unsafe {
                    (self.enum_enabled)(
                        PCWSTR::null(),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        buffer.as_mut_ptr(),
                        capacity,
                    )
                };
                if count == 0 {
                    return Ok(Vec::new());
                }
                if count < capacity {
                    buffer.truncate(count as usize);
                    return Ok(buffer.into_iter().map(EnumeratedProfile::from).collect());
                }
            }
            Err(anyhow!(
                "有効な入力方式一覧の取得が再試行上限を超えて不安定でした"
            ))
        }

        fn install_tip(&self, tip: &str) -> Result<()> {
            let wide = encode_wide_nul(tip);
            let ok = unsafe { (self.install)(PCWSTR(wide.as_ptr()), 0) };
            if ok.as_bool() {
                Ok(())
            } else {
                Err(anyhow!("InstallLayoutOrTip が FALSE を返しました"))
            }
        }

        fn set_default_tip(&self, tip: &str) -> Result<()> {
            let wide = encode_wide_nul(tip);
            let ok = unsafe { (self.set_default)(PCWSTR(wide.as_ptr()), 0) };
            if ok.as_bool() {
                Ok(())
            } else {
                Err(anyhow!("SetDefaultLayoutOrTip が FALSE を返しました"))
            }
        }
    }

    impl Drop for InputDll {
        fn drop(&mut self) {
            let _ = unsafe { FreeLibrary(self.module) };
        }
    }

    struct WindowsDefaultImeOps {
        input_dll: InputDll,
    }

    impl WindowsDefaultImeOps {
        fn new() -> Result<Self> {
            Ok(Self {
                input_dll: InputDll::load()?,
            })
        }
    }

    fn system32_directory() -> Result<PathBuf> {
        let raw =
            unsafe { SHGetKnownFolderPath(&FOLDERID_System, KF_FLAG_DEFAULT, HANDLE::default()) }
                .context("System32 ディレクトリを解決できませんでした")?;
        let path_string = unsafe { raw.to_string() };
        unsafe { CoTaskMemFree(Some(raw.0.cast())) };
        Ok(PathBuf::from(
            path_string.context("System32 パスの UTF-16 変換に失敗しました")?,
        ))
    }

    fn is_not_found_registry_error(code: i32) -> bool {
        matches!(
            code,
            HRESULT_ERROR_FILE_NOT_FOUND | HRESULT_ERROR_PATH_NOT_FOUND
        )
    }

    impl DefaultImeOps for WindowsDefaultImeOps {
        fn is_registered(&mut self) -> Result<bool> {
            let target_clsid = GUID::from_u128(GUID_TEXT_SERVICE_U128);
            let target_profile = GUID::from_u128(GUID_PROFILE_U128);

            let profile_mgr: ITfInputProcessorProfileMgr = unsafe {
                CoCreateInstance(&CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER)
            }
            .context("ITfInputProcessorProfileMgr の取得に失敗しました")?;
            let enumerator = unsafe { profile_mgr.EnumProfiles(LANGID_JA_JP) }
                .context("TSF 入力プロファイルの列挙に失敗しました")?;

            let mut profiles = [TF_INPUTPROCESSORPROFILE::default(); 16];
            loop {
                let mut fetched = 0u32;
                unsafe { enumerator.Next(&mut profiles, &mut fetched) }
                    .context("TSF 入力プロファイルの読み取りに失敗しました")?;
                if fetched == 0 {
                    return Ok(false);
                }
                let slice = &profiles[..(fetched as usize).min(profiles.len())];
                if slice.iter().any(|item| {
                    item.dwProfileType == TF_PROFILETYPE_INPUTPROCESSOR
                        && item.langid == LANGID_JA_JP
                        && item.clsid == target_clsid
                        && item.guidProfile == target_profile
                }) {
                    return Ok(true);
                }
            }
        }

        fn enum_enabled_profiles(&mut self) -> Result<Vec<EnumeratedProfile>> {
            self.input_dll.enum_enabled_profiles()
        }

        fn read_input_method_override(&mut self) -> Result<Option<String>> {
            let key = match windows_registry::CURRENT_USER.open(USER_PROFILE_REGISTRY_KEY) {
                Ok(key) => key,
                Err(error) if is_not_found_registry_error(error.code().0) => return Ok(None),
                Err(error) => {
                    return Err(anyhow!(
                        "既定の入力方式の上書き設定を開けませんでした: {error}"
                    ));
                }
            };
            match key.get_string(INPUT_METHOD_OVERRIDE_VALUE) {
                Ok(value) => {
                    let trimmed = value.trim();
                    if trimmed.is_empty() {
                        Ok(None)
                    } else {
                        Ok(Some(trimmed.to_string()))
                    }
                }
                Err(error) if is_not_found_registry_error(error.code().0) => Ok(None),
                Err(error) => Err(anyhow!(
                    "既定の入力方式の上書き設定を読み取れませんでした: {error}"
                )),
            }
        }

        fn install_tip(&mut self, tip: &str) -> Result<()> {
            self.input_dll.install_tip(tip)
        }

        fn set_default_tip(&mut self, tip: &str) -> Result<()> {
            self.input_dll.set_default_tip(tip)
        }

        fn set_input_method_override(&mut self, override_tip: &str) -> Result<()> {
            if override_tip != azookey_override_tip() {
                return Err(anyhow!("予期しない既定入力方式識別子が指定されました"));
            }
            let powershell = system32_directory()?
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe");
            let command_text = format!(
                "$ErrorActionPreference='Stop'; Set-WinDefaultInputMethodOverride -InputTip '{override_tip}'"
            );
            let mut child = Command::new(&powershell)
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &command_text,
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .with_context(|| {
                    format!(
                        "Set-WinDefaultInputMethodOverride の起動に失敗しました: {}",
                        powershell.display()
                    )
                })?;

            let stderr_thread = child.stderr.take().map(|mut pipe| {
                std::thread::spawn(move || {
                    use std::io::Read as _;
                    let mut output = String::new();
                    let _ = pipe.read_to_string(&mut output);
                    output
                })
            });

            let deadline = Instant::now() + POWERSHELL_TIMEOUT;
            loop {
                match child.try_wait()? {
                    Some(status) => {
                        let stderr = stderr_thread
                            .and_then(|handle| handle.join().ok())
                            .unwrap_or_default();
                        if status.success() {
                            return Ok(());
                        }
                        let detail = stderr.trim();
                        if detail.is_empty() {
                            return Err(anyhow!(
                                "Set-WinDefaultInputMethodOverride が失敗しました (exit={status})"
                            ));
                        }
                        return Err(anyhow!(
                            "Set-WinDefaultInputMethodOverride が失敗しました: {detail}"
                        ));
                    }
                    None => {
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            if let Some(handle) = stderr_thread {
                                let _ = handle.join();
                            }
                            return Err(anyhow!(
                                "Set-WinDefaultInputMethodOverride がタイムアウトしました"
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
    }

    pub(super) fn get_status_impl() -> Result<DefaultImeStatus> {
        let _lock = default_ime_lock();
        with_sta_com(|| {
            let mut ops = WindowsDefaultImeOps::new()?;
            read_status_with(&mut ops)
        })
    }

    pub(super) fn set_default_impl() -> Result<SetDefaultImeResponse> {
        let _lock = default_ime_lock();
        with_sta_com(|| {
            let mut ops = WindowsDefaultImeOps::new()?;
            set_default_ime_with(&mut ops)
        })
    }

    fn shell_execute_uri(uri: &str) -> bool {
        let uri_wide = encode_wide_nul(uri);
        let result = unsafe {
            ShellExecuteW(
                HWND::default(),
                w!("open"),
                PCWSTR(uri_wide.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        result.0 as isize > 32
    }

    pub(super) fn open_windows_keyboard_settings_impl() -> Result<()> {
        with_sta_com(|| {
            if shell_execute_uri(WINDOWS_TYPING_SETTINGS_URI) {
                Ok(())
            } else {
                Err(anyhow!("Windows のキーボード設定を開けませんでした"))
            }
        })
    }
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub(super) fn get_status_impl() -> Result<DefaultImeStatus> {
        let _lock = default_ime_lock();
        Err(anyhow!("既定の IME 設定は Windows 専用機能です"))
    }

    pub(super) fn set_default_impl() -> Result<SetDefaultImeResponse> {
        let _lock = default_ime_lock();
        Err(anyhow!("既定の IME 設定は Windows 専用機能です"))
    }

    pub(super) fn open_windows_keyboard_settings_impl() -> Result<()> {
        Err(anyhow!("Windows のキーボード設定は Windows 専用機能です"))
    }
}

#[tauri::command]
pub async fn get_default_ime_status() -> Result<DefaultImeStatus, String> {
    tauri::async_runtime::spawn_blocking(platform::get_status_impl)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn set_default_ime() -> Result<SetDefaultImeResponse, String> {
    tauri::async_runtime::spawn_blocking(platform::set_default_impl)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn open_windows_keyboard_settings() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(platform::open_windows_keyboard_settings_impl)
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    fn azookey_profile(flags: u32) -> EnumeratedProfile {
        EnumeratedProfile {
            profile_type: LOTP_INPUTPROCESSOR,
            langid: LANGID_JA_JP,
            clsid: GUID_TEXT_SERVICE_U128,
            profile: GUID_PROFILE_U128,
            flags,
        }
    }

    fn ms_ime_profile(flags: u32) -> EnumeratedProfile {
        EnumeratedProfile {
            profile_type: LOTP_INPUTPROCESSOR,
            langid: LANGID_JA_JP,
            clsid: 0x03b5835f_f03c_411b_9ce2_aa23e1171e36,
            profile: 0xa76c93d9_5523_4e90_aafa_4db112f9ac76,
            flags,
        }
    }

    #[test]
    fn layout_or_tip_profile_matches_windows_abi() {
        assert_eq!(size_of::<RawGuid>(), 16);
        assert_eq!(align_of::<RawGuid>(), 4);
        assert_eq!(size_of::<LayoutOrTipProfile>(), 584);
        assert_eq!(align_of::<LayoutOrTipProfile>(), 4);
        assert_eq!(offset_of!(LayoutOrTipProfile, profile_type), 0);
        assert_eq!(offset_of!(LayoutOrTipProfile, langid), 4);
        assert_eq!(offset_of!(LayoutOrTipProfile, clsid), 8);
        assert_eq!(offset_of!(LayoutOrTipProfile, profile), 24);
        assert_eq!(offset_of!(LayoutOrTipProfile, category), 40);
        assert_eq!(offset_of!(LayoutOrTipProfile, substitute_layout), 56);
        assert_eq!(offset_of!(LayoutOrTipProfile, flags), 60);
        assert_eq!(offset_of!(LayoutOrTipProfile, id), 64);

        #[cfg(windows)]
        {
            assert_eq!(size_of::<RawGuid>(), size_of::<windows::core::GUID>());
            assert_eq!(align_of::<RawGuid>(), align_of::<windows::core::GUID>());
            let win_guid = windows::core::GUID::from_u128(GUID_TEXT_SERVICE_U128);
            let raw_guid = RawGuid {
                data1: win_guid.data1,
                data2: win_guid.data2,
                data3: win_guid.data3,
                data4: win_guid.data4,
            };
            assert_eq!(raw_guid.to_u128(), GUID_TEXT_SERVICE_U128);
        }
    }

    #[test]
    fn parse_override_handles_case_prefix_klid_and_invalid_values() {
        let lower =
            "0411:{ffdefe79-2fc2-11ef-b16b-94e70b2c378c}{ffdefe7a-2fc2-11ef-b16b-94e70b2c378c}";
        let upper_prefixed =
            "0x0411:{FFDEFE79-2FC2-11EF-B16B-94E70B2C378C}{FFDEFE7A-2FC2-11EF-B16B-94E70B2C378C}";
        let expected = Some(ParsedOverride::Tip {
            langid: LANGID_JA_JP,
            clsid: GUID_TEXT_SERVICE_U128,
            profile: GUID_PROFILE_U128,
        });
        assert_eq!(parse_override_value(lower), expected);
        assert_eq!(parse_override_value(upper_prefixed), expected);
        assert_eq!(
            parse_override_value("0411:00000411"),
            Some(ParsedOverride::Other)
        );
        assert_eq!(parse_override_value("   "), None);
        assert_eq!(
            parse_override_value("0411:{not-a-guid}{not-a-guid}"),
            Some(ParsedOverride::Other)
        );
        // 76 UTF-8 bytes with a 2-byte character straddling byte offset 38 must not panic.
        let multibyte_crossing_38 = format!("0411:{}é{}", "a".repeat(37), "b".repeat(37));
        assert_eq!(multibyte_crossing_38["0411:".len()..].len(), 76);
        assert_eq!(
            parse_override_value(&multibyte_crossing_38),
            Some(ParsedOverride::Other)
        );
    }

    #[test]
    fn evaluate_status_covers_registration_flags_and_overrides() {
        assert_eq!(
            evaluate_status(false, &[azookey_profile(LOT_DEFAULT)], None).state,
            DefaultImeState::NotRegistered
        );

        let default_without_override = evaluate_status(
            true,
            &[azookey_profile(LOT_DEFAULT), ms_ime_profile(0)],
            None,
        );
        assert_eq!(default_without_override.state, DefaultImeState::Default);
        assert!(default_without_override.enabled);
        assert!(default_without_override.is_default);

        let disabled_with_default_flag = evaluate_status(
            true,
            &[
                azookey_profile(LOT_DEFAULT | LOT_DISABLED),
                ms_ime_profile(LOT_DEFAULT),
            ],
            None,
        );
        assert_eq!(
            disabled_with_default_flag.state,
            DefaultImeState::NotDefault
        );
        assert!(!disabled_with_default_flag.enabled);
        assert!(!disabled_with_default_flag.is_default);

        let conflicting_override = evaluate_status(
            true,
            &[azookey_profile(LOT_DEFAULT), ms_ime_profile(0)],
            Some(
                "0411:{03B5835F-F03C-411B-9CE2-AA23E1171E36}{A76C93D9-5523-4E90-AAFA-4DB112F9AC76}",
            ),
        );
        assert_eq!(conflicting_override.state, DefaultImeState::NotDefault);
        assert!(conflicting_override.enabled);
        assert!(!conflicting_override.is_default);

        let matching_override_while_disabled = evaluate_status(
            true,
            &[azookey_profile(LOT_DISABLED)],
            Some(&azookey_override_tip()),
        );
        assert_eq!(
            matching_override_while_disabled.state,
            DefaultImeState::NotDefault
        );
        assert!(!matching_override_while_disabled.enabled);
        assert!(matching_override_while_disabled.detail.is_some());

        let matching_override_while_enabled = evaluate_status(
            true,
            &[azookey_profile(0), ms_ime_profile(LOT_DEFAULT)],
            Some(&azookey_override_tip()),
        );
        assert_eq!(
            matching_override_while_enabled.state,
            DefaultImeState::Default
        );
        assert!(matching_override_while_enabled.is_default);

        let ambiguous_no_default =
            evaluate_status(true, &[azookey_profile(0), ms_ime_profile(0)], None);
        assert_eq!(ambiguous_no_default.state, DefaultImeState::Unknown);

        let ambiguous_multiple_defaults = evaluate_status(
            true,
            &[azookey_profile(LOT_DEFAULT), ms_ime_profile(LOT_DEFAULT)],
            None,
        );
        assert_eq!(ambiguous_multiple_defaults.state, DefaultImeState::Unknown);
    }

    struct MockOps {
        registered: bool,
        profiles: Vec<EnumeratedProfile>,
        override_value: Option<String>,
        install_calls: Vec<String>,
        set_default_calls: Vec<String>,
        set_override_calls: Vec<String>,
        fail_install: bool,
        install_leaves_disabled: bool,
        fail_set_default: bool,
        set_default_updates_native: bool,
        set_default_clears_override: bool,
        fail_set_override: bool,
        set_override_updates_value: bool,
    }

    impl MockOps {
        fn new() -> Self {
            Self {
                registered: true,
                profiles: vec![ms_ime_profile(LOT_DEFAULT)],
                override_value: None,
                install_calls: Vec::new(),
                set_default_calls: Vec::new(),
                set_override_calls: Vec::new(),
                fail_install: false,
                install_leaves_disabled: false,
                fail_set_default: false,
                set_default_updates_native: true,
                set_default_clears_override: false,
                fail_set_override: false,
                set_override_updates_value: true,
            }
        }
    }

    impl DefaultImeOps for MockOps {
        fn is_registered(&mut self) -> Result<bool> {
            Ok(self.registered)
        }

        fn enum_enabled_profiles(&mut self) -> Result<Vec<EnumeratedProfile>> {
            Ok(self.profiles.clone())
        }

        fn read_input_method_override(&mut self) -> Result<Option<String>> {
            Ok(self.override_value.clone())
        }

        fn install_tip(&mut self, tip: &str) -> Result<()> {
            self.install_calls.push(tip.to_string());
            if self.fail_install {
                return Err(anyhow!("mock install failed"));
            }
            if !self.install_leaves_disabled {
                self.profiles.retain(|item| !item.is_azookey());
                self.profiles.push(azookey_profile(0));
            }
            Ok(())
        }

        fn set_default_tip(&mut self, tip: &str) -> Result<()> {
            self.set_default_calls.push(tip.to_string());
            if self.fail_set_default {
                return Err(anyhow!("mock set_default failed"));
            }
            if self.set_default_updates_native {
                for item in &mut self.profiles {
                    item.flags &= !LOT_DEFAULT;
                    if item.is_azookey() {
                        item.flags |= LOT_DEFAULT;
                    }
                }
            }
            if self.set_default_clears_override {
                self.override_value = None;
            }
            Ok(())
        }

        fn set_input_method_override(&mut self, override_tip: &str) -> Result<()> {
            self.set_override_calls.push(override_tip.to_string());
            if self.fail_set_override {
                return Err(anyhow!("mock set_override failed"));
            }
            if self.set_override_updates_value {
                self.override_value = Some(override_tip.to_string());
            }
            Ok(())
        }
    }

    #[test]
    fn set_default_ime_skips_mutation_when_not_registered() {
        let mut ops = MockOps::new();
        ops.registered = false;

        let result = set_default_ime_with(&mut ops).unwrap();
        assert!(!result.applied);
        assert!(!result.enabled_now);
        assert_eq!(result.status.state, DefaultImeState::NotRegistered);
        assert!(ops.install_calls.is_empty());
        assert!(ops.set_default_calls.is_empty());
        assert!(ops.set_override_calls.is_empty());
    }

    #[test]
    fn set_default_ime_enables_then_sets_default_without_override_fallback() {
        let mut ops = MockOps::new();

        let result = set_default_ime_with(&mut ops).unwrap();
        assert!(result.applied);
        assert!(result.enabled_now);
        assert_eq!(result.status.state, DefaultImeState::Default);
        assert_eq!(ops.install_calls, vec![azookey_input_dll_tip()]);
        assert_eq!(ops.set_default_calls, vec![azookey_input_dll_tip()]);
        assert!(ops.set_override_calls.is_empty());
    }

    #[test]
    fn set_default_ime_uses_override_fallback_when_conflicting_override_remains() {
        let mut ops = MockOps::new();
        ops.profiles.push(azookey_profile(0));
        ops.override_value = Some("0409:00000409".to_string());

        let result = set_default_ime_with(&mut ops).unwrap();
        assert!(result.applied);
        assert!(!result.enabled_now);
        assert_eq!(result.status.state, DefaultImeState::Default);
        assert!(ops.install_calls.is_empty());
        assert_eq!(ops.set_default_calls, vec![azookey_input_dll_tip()]);
        assert_eq!(ops.set_override_calls, vec![azookey_override_tip()]);
    }

    #[test]
    fn set_default_ime_reports_partial_failure_when_enabled_but_readback_unchanged() {
        let mut ops = MockOps::new();
        ops.set_default_updates_native = false;
        ops.set_override_updates_value = false;

        let result = set_default_ime_with(&mut ops).unwrap();
        assert!(!result.applied);
        assert!(result.enabled_now);
        assert_eq!(result.status.state, DefaultImeState::NotDefault);
        assert!(result.status.enabled);
        assert!(result
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("azooKey を有効にしましたが"));
    }

    #[test]
    fn set_default_ime_propagates_enable_failure() {
        let mut ops = MockOps::new();
        ops.fail_install = true;

        let error = set_default_ime_with(&mut ops).unwrap_err();
        assert!(error.to_string().contains("有効にできませんでした"));
        assert!(ops.set_default_calls.is_empty());
    }
}
