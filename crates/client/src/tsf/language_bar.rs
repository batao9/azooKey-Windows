use std::{
    cell::RefCell,
    collections::HashMap,
    env,
    ffi::c_void,
    os::windows::ffi::OsStrExt as _,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{
        atomic::{AtomicU32, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use windows::{
    core::{w, IUnknown, Interface as _, BSTR, GUID, PCWSTR},
    Win32::{
        Foundation::{
            FreeLibrary, GetLastError, BOOL, ERROR_CLASS_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND,
            ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, E_INVALIDARG, HINSTANCE, HMODULE, HWND, LPARAM,
            LRESULT, POINT, RECT, WPARAM,
        },
        System::{
            LibraryLoader::{GetModuleHandleExW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS},
            Ole::CONNECT_E_CANNOTCONNECT,
            Registry::{
                RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_ROUTINE_FLAGS,
                REG_VALUE_TYPE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY, RRF_SUBKEY_WOW6464KEY,
            },
            Threading::{
                FreeLibraryWhenCallbackReturns, TrySubmitThreadpoolCallback, PTP_CALLBACK_INSTANCE,
            },
        },
        UI::{
            Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW},
            TextServices::{
                ITfLangBarItemButton_Impl, ITfLangBarItemSink, ITfLangBarItem_Impl, ITfMenu,
                ITfSource_Impl, TfLBIClick, GUID_LBI_INPUTMODE, TF_LANGBARITEMINFO,
                TF_LBI_CLK_LEFT, TF_LBI_CLK_RIGHT, TF_LBI_ICON, TF_LBI_STATUS_DISABLED,
                TF_LBI_STYLE_BTN_BUTTON, TF_LBI_TOOLTIP,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
                DestroyWindow, GetWindowLongPtrW, LoadImageW, PostMessageW, RegisterClassW,
                SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu, UnregisterClassW, CS_IME,
                GWLP_USERDATA, HICON, HMENU, HWND_MESSAGE, IMAGE_ICON, LR_DEFAULTCOLOR,
                MF_SEPARATOR, MF_STRING, SW_SHOWNORMAL, TPM_NONOTIFY, TPM_RETURNCMD,
                TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_NCDESTROY, WM_NULL,
                WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
            },
        },
    },
};

use crate::{
    engine::{input_mode::InputMode, state::IMEState, theme::get_theme},
    extension::StringExt as _,
    globals::{DllModule, GUID_TEXT_SERVICE, TEXTSERVICE_LANGBARITEMSINK_COOKIE},
    launcher_control,
};

use anyhow::{Context as _, Result};

use super::factory::{TextServiceFactory, TextServiceFactory_Impl};

const INFO: TF_LANGBARITEMINFO = TF_LANGBARITEMINFO {
    clsidService: GUID_TEXT_SERVICE,
    guidItem: GUID_LBI_INPUTMODE,
    dwStyle: TF_LBI_STYLE_BTN_BUTTON,
    ulSort: 0,
    szDescription: [0; 32],
};

const IDI_MODE_KANA_BLACK: u16 = 102;
const IDI_MODE_LATN_BLACK: u16 = 103;
const IDI_MODE_KANA_WHITE: u16 = 104;
const IDI_MODE_LATN_WHITE: u16 = 105;
const IDI_MODE_KANA_BLACK_UPDATE: u16 = 106;
const IDI_MODE_LATN_BLACK_UPDATE: u16 = 107;
const IDI_MODE_KANA_WHITE_UPDATE: u16 = 108;
const IDI_MODE_LATN_WHITE_UPDATE: u16 = 109;

const SETTINGS_MENU_ID: usize = 1;
const RESTART_SERVER_MENU_ID: usize = 2;
const UPDATE_MENU_ID: usize = 3;
const SETTINGS_APP_DIRNAME: &str = "Azookey";
const SETTINGS_APP_FILENAME: &str = "frontend.exe";
const SETTINGS_APP_ABOUT_PARAM: PCWSTR = w!("--page=about");
const UPDATE_BADGE_CACHE_TTL: Duration = Duration::from_secs(60);
const WM_APP_UPDATE_BADGE: u32 = WM_APP + 0x241;
const SETTINGS_APP_INNO_UNINSTALL_SUBKEY: PCWSTR = w!(
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{80B746D4-D74D-4345-8F81-47E06BCAB515}_is1"
);
const SETTINGS_APP_LEGACY_NSIS_UNINSTALL_SUBKEY: PCWSTR =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Azookey");
const SETTINGS_APP_INSTALL_LOCATION_VALUE: PCWSTR = w!("InstallLocation");
const SETTINGS_APP_MAIN_BINARY_NAME_VALUE: PCWSTR = w!("MainBinaryName");

static MENU_OWNER_WINDOW_CLASS_SEQUENCE: AtomicU32 = AtomicU32::new(0);
static UPDATE_NOTIFIER_WINDOW_CLASS_SEQUENCE: AtomicU32 = AtomicU32::new(0);

#[derive(Default)]
struct UpdateBadgeCache {
    available_version: Option<String>,
    last_checked_at: Option<Instant>,
    refresh_in_flight: bool,
    notify_hwnds: Vec<usize>,
}

impl UpdateBadgeCache {
    fn is_expired(&self, now: Instant) -> bool {
        self.last_checked_at
            .is_none_or(|last| now.saturating_duration_since(last) >= UPDATE_BADGE_CACHE_TTL)
    }

    fn begin_async_refresh_if_needed(&mut self, now: Instant) -> bool {
        if self.refresh_in_flight || !self.is_expired(now) {
            return false;
        }
        self.refresh_in_flight = true;
        true
    }

    fn apply_refresh_result(
        &mut self,
        next_version: Option<String>,
        completed_at: Instant,
        from_async: bool,
    ) -> (bool, Vec<usize>) {
        let changed = self.available_version != next_version;
        self.available_version = next_version;
        self.last_checked_at = Some(completed_at);
        if from_async {
            self.refresh_in_flight = false;
        }
        let targets = if changed {
            self.notify_hwnds.clone()
        } else {
            Vec::new()
        };
        (changed, targets)
    }

    fn register_notifier_hwnd(&mut self, hwnd_raw: usize) {
        if !self.notify_hwnds.contains(&hwnd_raw) {
            self.notify_hwnds.push(hwnd_raw);
        }
    }

    fn unregister_notifier_hwnd(&mut self, hwnd_raw: usize) {
        self.notify_hwnds.retain(|&raw| raw != hwnd_raw);
    }

    #[cfg(test)]
    fn refresh_if_needed<F>(&mut self, now: Instant, force: bool, reader: F) -> Option<String>
    where
        F: FnOnce() -> Option<String>,
    {
        if force || self.is_expired(now) {
            self.available_version = reader();
            self.last_checked_at = Some(now);
        }
        self.available_version.clone()
    }
}

fn update_badge_cache() -> &'static Mutex<UpdateBadgeCache> {
    static CACHE: OnceLock<Mutex<UpdateBadgeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(UpdateBadgeCache::default()))
}

/// Memory-only read for latency-sensitive TSF callbacks (`Activate`, `OnSetFocus`,
/// `OnSetThreadFocus`, `GetIcon`, `GetTooltipString`). Never touches the registry.
fn cached_available_update_version() -> Option<String> {
    update_badge_cache()
        .try_lock()
        .ok()
        .and_then(|cache| cache.available_version.clone())
}

/// Schedules an off-thread registry refresh on the Windows Threadpool if the
/// in-memory cache is empty or expired and no refresh is already in flight.
/// Always returns immediately on the caller thread without doing registry I/O.
fn schedule_async_update_badge_refresh() {
    let now = Instant::now();
    let should_submit = update_badge_cache()
        .try_lock()
        .map(|mut cache| cache.begin_async_refresh_if_needed(now))
        .unwrap_or(false);
    if !should_submit {
        return;
    }

    let mut pinned_module = HMODULE::default();
    let pinned = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            PCWSTR(update_badge_refresh_work_callback as *const u16),
            &mut pinned_module,
        )
        .is_ok()
    };
    if !pinned || pinned_module.0.is_null() {
        if let Ok(mut cache) = update_badge_cache().lock() {
            cache.refresh_in_flight = false;
        }
        return;
    }

    let submitted = unsafe {
        TrySubmitThreadpoolCallback(
            Some(update_badge_refresh_work_callback),
            Some(pinned_module.0),
            None,
        )
        .is_ok()
    };
    if !submitted {
        unsafe {
            let _ = FreeLibrary(pinned_module);
        }
        if let Ok(mut cache) = update_badge_cache().lock() {
            cache.refresh_in_flight = false;
        }
    }
}

unsafe extern "system" fn update_badge_refresh_work_callback(
    instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
) {
    // Keep the DLL pinned until this threadpool callback returns.
    unsafe {
        FreeLibraryWhenCallbackReturns(instance, HMODULE(context));
    }

    let next_version = shared::update_status::store::read_available_update_for_current_version(
        shared::APP_BUILD_VERSION,
    );
    let completed_at = Instant::now();
    let targets = update_badge_cache()
        .lock()
        .map(|mut cache| {
            cache
                .apply_refresh_result(next_version, completed_at, true)
                .1
        })
        .unwrap_or_default();

    for hwnd_raw in targets {
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd_raw as *mut c_void),
                WM_APP_UPDATE_BADGE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// Explicit user-initiated right-click refresh (not used on focus or typing callbacks).
fn refresh_update_badge_version_for_menu() -> Option<String> {
    let next_version = shared::update_status::store::read_available_update_for_current_version(
        shared::APP_BUILD_VERSION,
    );
    let completed_at = Instant::now();
    let targets = update_badge_cache()
        .lock()
        .map(|mut cache| {
            cache
                .apply_refresh_result(next_version.clone(), completed_at, false)
                .1
        })
        .unwrap_or_default();
    for hwnd_raw in targets {
        unsafe {
            let _ = PostMessageW(
                HWND(hwnd_raw as *mut c_void),
                WM_APP_UPDATE_BADGE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
    next_version
}

fn select_langbar_icon_ids(
    input_mode: InputMode,
    keyboard_disabled: bool,
    is_light_theme: bool,
    update_available: bool,
) -> (u16, u16) {
    let effective_mode = if keyboard_disabled {
        InputMode::Latin
    } else {
        input_mode
    };
    let base_id = match (effective_mode, is_light_theme) {
        (InputMode::Kana, true) => IDI_MODE_KANA_BLACK,
        (InputMode::Kana, false) => IDI_MODE_KANA_WHITE,
        (InputMode::Latin, true) => IDI_MODE_LATN_BLACK,
        (InputMode::Latin, false) => IDI_MODE_LATN_WHITE,
    };
    let preferred_id = if update_available {
        match base_id {
            IDI_MODE_KANA_BLACK => IDI_MODE_KANA_BLACK_UPDATE,
            IDI_MODE_LATN_BLACK => IDI_MODE_LATN_BLACK_UPDATE,
            IDI_MODE_KANA_WHITE => IDI_MODE_KANA_WHITE_UPDATE,
            IDI_MODE_LATN_WHITE => IDI_MODE_LATN_WHITE_UPDATE,
            other => other,
        }
    } else {
        base_id
    };
    (preferred_id, base_id)
}

fn format_update_tooltip(version: Option<&str>) -> Option<String> {
    version.map(|ver| format!("azooKey — 新しいバージョン (v{ver}) があります"))
}

fn format_update_menu_label(version: &str) -> String {
    format!("新しいバージョンがあります (v{version})...")
}

fn should_notify_update_change(
    last_notified: &mut Option<String>,
    current: &Option<String>,
) -> bool {
    if last_notified != current {
        *last_notified = current.clone();
        true
    } else {
        false
    }
}

fn toggled_input_mode(mode: InputMode) -> InputMode {
    match mode {
        InputMode::Latin => InputMode::Kana,
        InputMode::Kana => InputMode::Latin,
    }
}

// you need to implement these three interfaces to create a language bar item
// if not, you will get E_FAIL error in ITfLangBarItemMgr::AddItem

#[derive(Debug)]
struct UpdateBadgeNotifier {
    hwnd: HWND,
    class_name: Vec<u16>,
    hinstance: HINSTANCE,
}

impl UpdateBadgeNotifier {
    fn create(sinks: &Rc<RefCell<LangBarSinkState>>) -> Result<Self> {
        let hmodule = DllModule::module_handle()?;
        let hinstance = HINSTANCE(hmodule.0);

        unsafe {
            for _ in 0..32 {
                let sequence =
                    UPDATE_NOTIFIER_WINDOW_CLASS_SEQUENCE.fetch_add(1, Ordering::Relaxed);
                let class_name = format!(
                    "AzookeyLangBarUpdateNotifier-{}-{:#x}-{}",
                    std::process::id(),
                    hmodule.0 as usize,
                    sequence
                )
                .as_str()
                .to_wide_16();
                let window_class = WNDCLASSW {
                    style: CS_IME,
                    lpfnWndProc: Some(update_badge_notifier_wndproc),
                    hInstance: hinstance,
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                if RegisterClassW(&window_class) == 0 {
                    let error = GetLastError();
                    if error == ERROR_CLASS_ALREADY_EXISTS {
                        continue;
                    }
                    anyhow::bail!(
                        "Failed to register update badge notifier window class: {:?}",
                        error
                    );
                }

                let hwnd = match CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(class_name.as_ptr()),
                    w!(""),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    HMENU::default(),
                    hinstance,
                    None,
                ) {
                    Ok(hwnd) => hwnd,
                    Err(error) => {
                        let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), hinstance);
                        return Err(error).context("Failed to create update badge notifier window");
                    }
                };

                let weak_ptr = Box::into_raw(Box::new(Rc::downgrade(sinks)));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, weak_ptr as usize as _);

                if let Ok(mut cache) = update_badge_cache().lock() {
                    cache.register_notifier_hwnd(hwnd.0 as usize);
                }

                return Ok(Self {
                    hwnd,
                    class_name,
                    hinstance,
                });
            }
        }

        anyhow::bail!("Failed to register unique update badge notifier window class")
    }
}

impl Drop for UpdateBadgeNotifier {
    fn drop(&mut self) {
        if let Ok(mut cache) = update_badge_cache().lock() {
            cache.unregister_notifier_hwnd(self.hwnd.0 as usize);
        }
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = UnregisterClassW(PCWSTR(self.class_name.as_ptr()), self.hinstance);
        }
    }
}

unsafe extern "system" fn update_badge_notifier_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_UPDATE_BADGE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize
                as *const Weak<RefCell<LangBarSinkState>>;
            if !ptr.is_null() {
                let weak = unsafe { &*ptr };
                if let Some(sinks_rc) = weak.upgrade() {
                    notify_langbar_sinks_from_memory_cache(&sinks_rc);
                }
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as usize
                as *mut Weak<RefCell<LangBarSinkState>>;
            if !ptr.is_null() {
                unsafe {
                    drop(Box::from_raw(ptr));
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn notify_langbar_sinks_from_memory_cache(sinks_rc: &RefCell<LangBarSinkState>) {
    let current = cached_available_update_version();
    let sinks = match sinks_rc.try_borrow_mut() {
        Ok(mut state) => {
            if !should_notify_update_change(&mut state.last_notified_update_version, &current) {
                return;
            }
            state.sinks.values().cloned().collect::<Vec<_>>()
        }
        Err(_) => return,
    };

    // Notify outside any RefCell borrow because TSF may reenter GetIcon/GetTooltipString/AdviseSink.
    for sink in sinks {
        unsafe {
            let _ = sink.OnUpdate(TF_LBI_ICON | TF_LBI_TOOLTIP);
        }
    }
}

#[derive(Default, Debug)]
pub(super) struct LangBarSinkState {
    sinks: HashMap<u32, ITfLangBarItemSink>,
    next_cookie: u32,
    last_notified_update_version: Option<String>,
    notifier: Option<UpdateBadgeNotifier>,
}

impl LangBarSinkState {
    fn advise(&mut self, sink: ITfLangBarItemSink) -> u32 {
        let cookie = if self.next_cookie == 0 {
            TEXTSERVICE_LANGBARITEMSINK_COOKIE
        } else {
            self.next_cookie
        };
        let mut next_cookie = cookie.wrapping_add(1);
        if next_cookie == 0 {
            next_cookie = 1;
        }
        self.next_cookie = next_cookie;
        self.sinks.insert(cookie, sink);
        cookie
    }

    fn unadvise(&mut self, cookie: u32) -> bool {
        self.sinks.remove(&cookie).is_some()
    }
}

impl TextServiceFactory {
    pub(super) fn initialize_langbar_update_notifier(&self) {
        let sinks_rc = self.langbar_sinks_rc();
        let initial = cached_available_update_version();
        let notifier = match UpdateBadgeNotifier::create(&sinks_rc) {
            Ok(notifier) => Some(notifier),
            Err(error) => {
                tracing::debug!(?error, "Failed to create update badge notifier window");
                None
            }
        };
        let old_notifier = match sinks_rc.try_borrow_mut() {
            Ok(mut state) => {
                state.last_notified_update_version = initial;
                std::mem::replace(&mut state.notifier, notifier)
            }
            Err(_) => {
                drop(notifier);
                None
            }
        };
        drop(old_notifier);
    }

    pub(super) fn clear_langbar_sinks(&self) {
        let notifier = match self.borrow_langbar_sinks_mut() {
            Ok(mut state) => {
                state.sinks.clear();
                state.last_notified_update_version = None;
                state.notifier.take()
            }
            Err(_) => None,
        };
        // Destroy the notifier window outside any RefCell borrow.
        drop(notifier);
    }

    /// Cache-only focus/activation sync: notifies sinks if memory cache changed and
    /// triggers an off-thread refresh if TTL expired. Never performs registry I/O inline.
    pub(super) fn sync_update_badge_from_cache_and_schedule_refresh(&self) {
        let sinks_rc = self.langbar_sinks_rc();
        notify_langbar_sinks_from_memory_cache(&sinks_rc);
        schedule_async_update_badge_refresh();
    }

    fn refresh_update_badge_for_menu(&self) -> Option<String> {
        let current = refresh_update_badge_version_for_menu();
        let sinks_rc = self.langbar_sinks_rc();
        notify_langbar_sinks_from_memory_cache(&sinks_rc);
        current
    }
}

impl TextServiceFactory_Impl {
    fn ensure_ipc_service_for_language_bar_event(event: &str) -> bool {
        match IMEState::ensure_ipc_service() {
            Ok(true) => {
                tracing::debug!(event, "Initialized IPC service during language bar event");
                true
            }
            Ok(false) => true,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    event,
                    "IPC service is unavailable during language bar event"
                );
                false
            }
        }
    }

    fn toggle_input_mode(&self) -> Result<()> {
        if !Self::ensure_ipc_service_for_language_bar_event("toggle_input_mode") {
            return Ok(());
        }

        let pending_mode = { self.borrow()?.pending_mode_switch() };
        let base_mode = match pending_mode {
            Some(mode) => mode,
            None => IMEState::input_mode()?,
        };
        let mode = toggled_input_mode(base_mode);

        self.request_language_bar_input_mode_toggle(mode)
    }

    fn handle_right_click(&self, pt: &POINT) -> Result<()> {
        let available_update = self.refresh_update_badge_for_menu();
        match show_settings_menu(pt, available_update.as_deref()) {
            Ok(Some(command)) if command == UPDATE_MENU_ID as u32 => {
                launch_settings_app_with_logging(true);
            }
            Ok(Some(command)) if command == SETTINGS_MENU_ID as u32 => {
                launch_settings_app_with_logging(false);
            }
            Ok(Some(command)) if command == RESTART_SERVER_MENU_ID as u32 => {
                restart_server_with_logging();
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(?error, "Failed to show settings menu");
            }
        }

        Ok(())
    }
}

impl ITfLangBarItem_Impl for TextServiceFactory_Impl {
    #[macros::anyhow]
    fn GetInfo(&self, p_info: *mut TF_LANGBARITEMINFO) -> Result<()> {
        unsafe {
            *p_info = INFO;
        }
        Ok(())
    }

    #[macros::anyhow]
    fn GetStatus(&self) -> Result<u32> {
        if IMEState::keyboard_disabled()? {
            Ok(TF_LBI_STATUS_DISABLED)
        } else {
            Ok(0)
        }
    }

    #[macros::anyhow]
    fn Show(&self, _f_show: BOOL) -> Result<()> {
        Ok(())
    }

    // this will be shown as a tooltip when you hover the language bar item
    #[macros::anyhow]
    fn GetTooltipString(&self) -> Result<BSTR> {
        let available = cached_available_update_version();
        Ok(match format_update_tooltip(available.as_deref()) {
            Some(tooltip) => BSTR::from(tooltip),
            None => BSTR::default(),
        })
    }
}

impl ITfLangBarItemButton_Impl for TextServiceFactory_Impl {
    #[macros::anyhow]
    fn OnClick(&self, click: TfLBIClick, pt: &POINT, _prcarea: *const RECT) -> Result<()> {
        if IMEState::keyboard_disabled()? {
            return Ok(());
        }

        match click {
            TF_LBI_CLK_LEFT => self.toggle_input_mode()?,
            TF_LBI_CLK_RIGHT => self.handle_right_click(pt)?,
            _ => {}
        }

        Ok(())
    }

    #[macros::anyhow]
    fn InitMenu(&self, _pmenu: Option<&ITfMenu>) -> Result<()> {
        Ok(())
    }

    #[macros::anyhow]
    fn OnMenuSelect(&self, _w_id: u32) -> Result<()> {
        Ok(())
    }

    #[macros::anyhow]
    fn GetIcon(&self) -> Result<HICON> {
        let keyboard_disabled = IMEState::keyboard_disabled()?;
        let input_mode = if keyboard_disabled {
            InputMode::Latin
        } else {
            IMEState::input_mode()?
        };
        let theme = get_theme()?;
        let update_available = cached_available_update_version().is_some();
        let (preferred_id, fallback_id) =
            select_langbar_icon_ids(input_mode, keyboard_disabled, theme, update_available);

        let module = DllModule::module_handle()?;
        let handle = unsafe {
            match LoadImageW(
                module,
                PCWSTR(preferred_id as *mut u16),
                IMAGE_ICON,
                0,
                0,
                LR_DEFAULTCOLOR,
            ) {
                Ok(handle) => handle,
                Err(_) if preferred_id != fallback_id => LoadImageW(
                    module,
                    PCWSTR(fallback_id as *mut u16),
                    IMAGE_ICON,
                    0,
                    0,
                    LR_DEFAULTCOLOR,
                )?,
                Err(error) => return Err(error.into()),
            }
        };

        Ok(HICON(handle.0))
    }

    #[macros::anyhow]
    fn GetText(&self) -> Result<BSTR> {
        Ok(BSTR::default())
    }
}

fn restart_server_with_logging() {
    if let Err(error) = launcher_control::request_restart() {
        tracing::warn!(?error, "Failed to restart server from language bar");
    }
}

fn launch_settings_app_with_logging(open_about: bool) {
    if let Err(error) = launch_settings_app(open_about) {
        tracing::warn!(?error, open_about, "Failed to launch settings app");
    }
}

struct MenuOwnerWindow {
    hwnd: HWND,
    class_name: Vec<u16>,
    hinstance: HINSTANCE,
}

impl Drop for MenuOwnerWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = UnregisterClassW(PCWSTR(self.class_name.as_ptr()), self.hinstance);
        }
    }
}

fn show_settings_menu(pt: &POINT, available_update: Option<&str>) -> Result<Option<u32>> {
    struct PopupMenu(HMENU);

    impl Drop for PopupMenu {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyMenu(self.0);
            }
        }
    }

    unsafe {
        let owner = create_menu_owner_window()?;
        let menu = PopupMenu(CreatePopupMenu()?);
        if let Some(version) = available_update {
            let label = format_update_menu_label(version).as_str().to_wide_16();
            AppendMenuW(menu.0, MF_STRING, UPDATE_MENU_ID, PCWSTR(label.as_ptr()))?;
            AppendMenuW(menu.0, MF_SEPARATOR, 0, PCWSTR::null())?;
        }
        AppendMenuW(menu.0, MF_STRING, SETTINGS_MENU_ID, w!("設定"))?;
        AppendMenuW(
            menu.0,
            MF_STRING,
            RESTART_SERVER_MENU_ID,
            w!("サーバー再起動"),
        )?;

        let _ = SetForegroundWindow(owner.hwnd);

        let selected = TrackPopupMenu(
            menu.0,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            owner.hwnd,
            None,
        )
        .0 as u32;

        let _ = PostMessageW(owner.hwnd, WM_NULL, WPARAM(0), LPARAM(0));

        if selected == 0 {
            Ok(None)
        } else {
            Ok(Some(selected))
        }
    }
}

unsafe extern "system" fn menu_owner_window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_menu_owner_window() -> Result<MenuOwnerWindow> {
    let hmodule = DllModule::module_handle()?;
    let hinstance = HINSTANCE(hmodule.0);

    unsafe {
        for _ in 0..32 {
            let class_name = menu_owner_window_class_name(hmodule);
            let window_class = WNDCLASSW {
                lpfnWndProc: Some(menu_owner_window_proc),
                hInstance: hinstance,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };

            let atom = RegisterClassW(&window_class);
            if atom == 0 {
                let error = GetLastError();
                if error == ERROR_CLASS_ALREADY_EXISTS {
                    continue;
                }

                anyhow::bail!("Failed to register menu owner window class: {:?}", error);
            }

            let hwnd = match CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(class_name.as_ptr()),
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            ) {
                Ok(hwnd) => hwnd,
                Err(error) => {
                    let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), hinstance);
                    return Err(error).context("Failed to create menu owner window");
                }
            };

            return Ok(MenuOwnerWindow {
                hwnd,
                class_name,
                hinstance,
            });
        }

        anyhow::bail!("Failed to register unique menu owner window class")
    }
}

fn menu_owner_window_class_name(hmodule: windows::Win32::Foundation::HMODULE) -> Vec<u16> {
    let sequence = MENU_OWNER_WINDOW_CLASS_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!(
        "AzookeyLangBarMenuOwner-{}-{:#x}-{}",
        std::process::id(),
        hmodule.0 as usize,
        sequence
    )
    .as_str()
    .to_wide_16()
}

fn launch_settings_app(open_about: bool) -> Result<()> {
    let settings_app = resolve_settings_app_path()?;
    let settings_path = settings_app.path;
    let install_dir = settings_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .context("Settings app directory not found")?;

    if !settings_path.is_file() {
        anyhow::bail!("Settings app not found: {}", settings_path.display());
    }

    let parameters = if open_about {
        SETTINGS_APP_ABOUT_PARAM
    } else {
        PCWSTR::null()
    };

    shell_execute_open(&settings_path, install_dir, parameters).with_context(|| {
        format!(
            "Failed to launch settings app from {}: {}",
            settings_app.source,
            settings_path.display()
        )
    })?;

    Ok(())
}

fn shell_execute_open(settings_path: &Path, install_dir: &Path, parameters: PCWSTR) -> Result<()> {
    let settings_path = path_to_wide(settings_path);
    let install_dir = path_to_wide(install_dir);

    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        hwnd: HWND::default(),
        lpVerb: w!("open"),
        lpFile: PCWSTR(settings_path.as_ptr()),
        lpParameters: parameters,
        lpDirectory: PCWSTR(install_dir.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    unsafe {
        ShellExecuteExW(&mut info).context("ShellExecuteExW failed")?;
    }

    Ok(())
}

fn path_to_wide(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SettingsAppPath {
    path: PathBuf,
    source: &'static str,
}

fn resolve_settings_app_path() -> Result<SettingsAppPath> {
    let mut candidates = resolve_settings_app_path_candidates()?;

    if let Some(local_app_data) = env::var_os("LOCALAPPDATA") {
        candidates.push(SettingsAppPath {
            path: Path::new(&local_app_data)
                .join(SETTINGS_APP_DIRNAME)
                .join(SETTINGS_APP_FILENAME),
            source: "LOCALAPPDATA fallback",
        });
    } else {
        tracing::debug!("LOCALAPPDATA is not set; skip settings app fallback path");
    }

    select_existing_settings_app_path(candidates, Path::is_file)
}

fn resolve_settings_app_path_candidates() -> Result<Vec<SettingsAppPath>> {
    let mut candidates = Vec::new();

    for (hkey, flags, subkey, source) in [
        (
            HKEY_CURRENT_USER,
            REG_ROUTINE_FLAGS(0),
            SETTINGS_APP_INNO_UNINSTALL_SUBKEY,
            "HKCU Inno uninstall key",
        ),
        (
            HKEY_CURRENT_USER,
            RRF_SUBKEY_WOW6464KEY,
            SETTINGS_APP_INNO_UNINSTALL_SUBKEY,
            "HKCU 64-bit Inno uninstall key",
        ),
        (
            HKEY_CURRENT_USER,
            RRF_SUBKEY_WOW6432KEY,
            SETTINGS_APP_INNO_UNINSTALL_SUBKEY,
            "HKCU 32-bit Inno uninstall key",
        ),
        (
            HKEY_LOCAL_MACHINE,
            REG_ROUTINE_FLAGS(0),
            SETTINGS_APP_INNO_UNINSTALL_SUBKEY,
            "HKLM Inno uninstall key",
        ),
        (
            HKEY_LOCAL_MACHINE,
            RRF_SUBKEY_WOW6464KEY,
            SETTINGS_APP_INNO_UNINSTALL_SUBKEY,
            "HKLM 64-bit Inno uninstall key",
        ),
        (
            HKEY_LOCAL_MACHINE,
            RRF_SUBKEY_WOW6432KEY,
            SETTINGS_APP_INNO_UNINSTALL_SUBKEY,
            "HKLM 32-bit Inno uninstall key",
        ),
        (
            HKEY_CURRENT_USER,
            REG_ROUTINE_FLAGS(0),
            SETTINGS_APP_LEGACY_NSIS_UNINSTALL_SUBKEY,
            "HKCU legacy NSIS uninstall key",
        ),
        (
            HKEY_CURRENT_USER,
            RRF_SUBKEY_WOW6464KEY,
            SETTINGS_APP_LEGACY_NSIS_UNINSTALL_SUBKEY,
            "HKCU 64-bit legacy NSIS uninstall key",
        ),
        (
            HKEY_CURRENT_USER,
            RRF_SUBKEY_WOW6432KEY,
            SETTINGS_APP_LEGACY_NSIS_UNINSTALL_SUBKEY,
            "HKCU 32-bit legacy NSIS uninstall key",
        ),
        (
            HKEY_LOCAL_MACHINE,
            REG_ROUTINE_FLAGS(0),
            SETTINGS_APP_LEGACY_NSIS_UNINSTALL_SUBKEY,
            "HKLM legacy NSIS uninstall key",
        ),
        (
            HKEY_LOCAL_MACHINE,
            RRF_SUBKEY_WOW6464KEY,
            SETTINGS_APP_LEGACY_NSIS_UNINSTALL_SUBKEY,
            "HKLM 64-bit legacy NSIS uninstall key",
        ),
        (
            HKEY_LOCAL_MACHINE,
            RRF_SUBKEY_WOW6432KEY,
            SETTINGS_APP_LEGACY_NSIS_UNINSTALL_SUBKEY,
            "HKLM 32-bit legacy NSIS uninstall key",
        ),
    ] {
        match resolve_settings_app_path_from_uninstall_key(hkey, flags, subkey, source) {
            Ok(Some(settings_path)) => candidates.push(settings_path),
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(?error, source, "Skip invalid settings app install metadata");
            }
        }
    }

    Ok(candidates)
}

fn resolve_settings_app_path_from_uninstall_key(
    hkey: HKEY,
    flags: REG_ROUTINE_FLAGS,
    subkey: PCWSTR,
    source: &'static str,
) -> Result<Option<SettingsAppPath>> {
    let install_location =
        match read_registry_string(hkey, subkey, SETTINGS_APP_INSTALL_LOCATION_VALUE, flags)? {
            Some(install_location) => install_location,
            None => return Ok(None),
        };

    let main_binary_name =
        read_registry_string(hkey, subkey, SETTINGS_APP_MAIN_BINARY_NAME_VALUE, flags)?
            .unwrap_or_else(|| SETTINGS_APP_FILENAME.to_string());

    let settings_path =
        resolve_settings_app_path_from_install_location(&install_location, &main_binary_name)?;

    Ok(Some(SettingsAppPath {
        path: settings_path,
        source,
    }))
}

fn select_existing_settings_app_path(
    candidates: Vec<SettingsAppPath>,
    exists: impl Fn(&Path) -> bool,
) -> Result<SettingsAppPath> {
    let mut missing_candidates = Vec::new();
    for candidate in candidates {
        if exists(&candidate.path) {
            return Ok(candidate);
        }

        missing_candidates.push(candidate);
    }

    if missing_candidates.is_empty() {
        anyhow::bail!(
            "Settings app not found because no install metadata or LOCALAPPDATA fallback candidate is available"
        );
    }

    let candidate_list = missing_candidates
        .iter()
        .map(|candidate| format!("{}={}", candidate.source, candidate.path.display()))
        .collect::<Vec<_>>()
        .join(", ");

    anyhow::bail!("Settings app not found in candidates: {candidate_list}")
}

fn resolve_settings_app_path_from_install_location(
    install_location: &str,
    main_binary_name: &str,
) -> Result<PathBuf> {
    let install_location = trim_registry_string(install_location);
    let main_binary_name = trim_registry_string(main_binary_name);

    if install_location.is_empty() {
        anyhow::bail!("Settings app install location is empty");
    }

    if main_binary_name.is_empty() {
        anyhow::bail!("Settings app main binary name is empty");
    }

    Ok(Path::new(install_location).join(main_binary_name))
}

fn trim_registry_string(value: &str) -> &str {
    value.trim().trim_matches('"')
}

fn read_registry_string(
    hkey: HKEY,
    subkey: PCWSTR,
    value: PCWSTR,
    flags: REG_ROUTINE_FLAGS,
) -> Result<Option<String>> {
    let flags = flags | RRF_RT_REG_SZ;
    let mut value_type = REG_VALUE_TYPE::default();
    let mut data_size = 0u32;

    let status = unsafe {
        RegGetValueW(
            hkey,
            subkey,
            value,
            flags,
            Some(&mut value_type),
            None,
            Some(&mut data_size),
        )
    };

    if status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
        return Ok(None);
    }

    if status != ERROR_SUCCESS {
        anyhow::bail!("Failed to read registry value: {:?}", status);
    }

    if data_size == 0 {
        return Ok(Some(String::new()));
    }

    let mut data = vec![0u16; data_size.div_ceil(2) as usize];
    let status = unsafe {
        RegGetValueW(
            hkey,
            subkey,
            value,
            flags,
            Some(&mut value_type),
            Some(data.as_mut_ptr().cast()),
            Some(&mut data_size),
        )
    };

    if status != ERROR_SUCCESS {
        anyhow::bail!("Failed to read registry value data: {:?}", status);
    }

    let mut len = (data_size as usize) / 2;
    if data.get(len.saturating_sub(1)) == Some(&0) {
        len = len.saturating_sub(1);
    }

    let value = String::from_utf16(&data[..len]).context("Registry value is not valid UTF-16")?;

    Ok(Some(value))
}

impl ITfSource_Impl for TextServiceFactory_Impl {
    #[macros::anyhow]
    fn AdviseSink(&self, riid: *const GUID, punk: Option<&IUnknown>) -> Result<u32> {
        let riid = unsafe { *riid };

        if riid != ITfLangBarItemSink::IID {
            return Err(anyhow::Error::new(windows_core::Error::from_hresult(
                E_INVALIDARG,
            )));
        }

        let Some(punk) = punk else {
            return Err(anyhow::Error::new(windows_core::Error::from_hresult(
                E_INVALIDARG,
            )));
        };

        let sink: ITfLangBarItemSink = punk.cast()?;
        let mut sink_state = self.borrow_langbar_sinks_mut()?;
        let cookie = sink_state.advise(sink);

        Ok(cookie)
    }

    #[macros::anyhow]
    fn UnadviseSink(&self, dw_cookie: u32) -> Result<()> {
        let mut sink_state = self.borrow_langbar_sinks_mut()?;
        if !sink_state.unadvise(dw_cookie) {
            return Err(anyhow::Error::new(windows_core::Error::from_hresult(
                CONNECT_E_CANNOTCONNECT,
            )));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        format_update_menu_label, format_update_tooltip,
        resolve_settings_app_path_from_install_location, select_existing_settings_app_path,
        select_langbar_icon_ids, should_notify_update_change, toggled_input_mode,
        trim_registry_string, SettingsAppPath, UpdateBadgeCache, IDI_MODE_KANA_BLACK,
        IDI_MODE_KANA_BLACK_UPDATE, IDI_MODE_KANA_WHITE, IDI_MODE_KANA_WHITE_UPDATE,
        IDI_MODE_LATN_BLACK, IDI_MODE_LATN_BLACK_UPDATE, IDI_MODE_LATN_WHITE,
        IDI_MODE_LATN_WHITE_UPDATE, UPDATE_BADGE_CACHE_TTL,
    };
    use crate::engine::input_mode::InputMode;
    use crate::launcher_control::parse_launcher_response;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    #[test]
    fn resolve_settings_app_path_from_install_location_uses_recorded_install_root() {
        let resolved =
            resolve_settings_app_path_from_install_location("D:/Apps/Azookey", "frontend.exe")
                .expect("path should resolve");

        assert_eq!(resolved, PathBuf::from("D:/Apps/Azookey/frontend.exe"));
    }

    #[test]
    fn resolve_settings_app_path_from_install_location_rejects_empty_path() {
        let result = resolve_settings_app_path_from_install_location("", "frontend.exe");

        assert!(result.is_err());
    }

    #[test]
    fn resolve_settings_app_path_from_install_location_trims_registry_quotes() {
        let resolved = resolve_settings_app_path_from_install_location(
            "\"C:/Users/test/AppData/Local/Azookey\"",
            "\"frontend.exe\"",
        )
        .expect("quoted path should resolve");

        assert_eq!(
            resolved,
            PathBuf::from("C:/Users/test/AppData/Local/Azookey/frontend.exe")
        );
    }

    #[test]
    fn trim_registry_string_removes_wrapping_quotes_only() {
        assert_eq!(trim_registry_string("  \"Azookey\"  "), "Azookey");
    }

    #[test]
    fn select_existing_settings_app_path_skips_missing_registry_candidate() {
        let candidates = vec![
            SettingsAppPath {
                path: PathBuf::from("C:/Old/Azookey/frontend.exe"),
                source: "HKCU Inno uninstall key",
            },
            SettingsAppPath {
                path: PathBuf::from("C:/Users/test/AppData/Local/Azookey/frontend.exe"),
                source: "LOCALAPPDATA fallback",
            },
        ];

        let selected = select_existing_settings_app_path(candidates, |path| {
            path == "C:/Users/test/AppData/Local/Azookey/frontend.exe"
        })
        .expect("existing fallback should be selected");

        assert_eq!(selected.source, "LOCALAPPDATA fallback");
        assert_eq!(
            selected.path,
            PathBuf::from("C:/Users/test/AppData/Local/Azookey/frontend.exe")
        );
    }

    #[test]
    fn select_existing_settings_app_path_reports_all_missing_candidates() {
        let candidates = vec![SettingsAppPath {
            path: PathBuf::from("C:/Old/Azookey/frontend.exe"),
            source: "HKCU Inno uninstall key",
        }];

        let error = select_existing_settings_app_path(candidates, |_| false)
            .expect_err("missing candidates should fail");

        assert!(error
            .to_string()
            .contains("HKCU Inno uninstall key=C:/Old/Azookey/frontend.exe"));
    }

    #[test]
    fn select_existing_settings_app_path_reports_empty_candidates() {
        let error = select_existing_settings_app_path(Vec::new(), |_| false)
            .expect_err("empty candidates should fail");

        assert!(error
            .to_string()
            .contains("no install metadata or LOCALAPPDATA fallback candidate is available"));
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

    #[test]
    fn two_pending_language_bar_toggles_return_to_the_original_mode() {
        let first_target = toggled_input_mode(InputMode::Latin);
        let second_target = toggled_input_mode(first_target);

        assert_eq!(second_target, InputMode::Latin);
    }

    #[test]
    fn select_langbar_icon_ids_covers_modes_themes_disabled_and_update_badge() {
        assert_eq!(
            select_langbar_icon_ids(InputMode::Kana, false, true, false),
            (IDI_MODE_KANA_BLACK, IDI_MODE_KANA_BLACK)
        );
        assert_eq!(
            select_langbar_icon_ids(InputMode::Kana, false, true, true),
            (IDI_MODE_KANA_BLACK_UPDATE, IDI_MODE_KANA_BLACK)
        );
        assert_eq!(
            select_langbar_icon_ids(InputMode::Kana, false, false, true),
            (IDI_MODE_KANA_WHITE_UPDATE, IDI_MODE_KANA_WHITE)
        );
        assert_eq!(
            select_langbar_icon_ids(InputMode::Latin, false, true, true),
            (IDI_MODE_LATN_BLACK_UPDATE, IDI_MODE_LATN_BLACK)
        );
        assert_eq!(
            select_langbar_icon_ids(InputMode::Latin, false, false, true),
            (IDI_MODE_LATN_WHITE_UPDATE, IDI_MODE_LATN_WHITE)
        );
        // Keyboard disabled always renders Latin icon even if InputMode is Kana.
        assert_eq!(
            select_langbar_icon_ids(InputMode::Kana, true, false, true),
            (IDI_MODE_LATN_WHITE_UPDATE, IDI_MODE_LATN_WHITE)
        );
    }

    #[test]
    fn update_badge_cache_respects_ttl_and_force_refresh() {
        let mut cache = UpdateBadgeCache::default();
        let t0 = Instant::now();
        let mut calls = 0;

        let first = cache.refresh_if_needed(t0, false, || {
            calls += 1;
            Some("0.2.0".to_string())
        });
        assert_eq!(first.as_deref(), Some("0.2.0"));
        assert_eq!(calls, 1);

        let second = cache.refresh_if_needed(t0 + Duration::from_secs(10), false, || {
            calls += 1;
            None
        });
        assert_eq!(second.as_deref(), Some("0.2.0"));
        assert_eq!(calls, 1);

        let forced = cache.refresh_if_needed(t0 + Duration::from_secs(15), true, || {
            calls += 1;
            None
        });
        assert_eq!(forced, None);
        assert_eq!(calls, 2);

        let expired = cache.refresh_if_needed(
            t0 + Duration::from_secs(15) + UPDATE_BADGE_CACHE_TTL,
            false,
            || {
                calls += 1;
                Some("0.3.0".to_string())
            },
        );
        assert_eq!(expired.as_deref(), Some("0.3.0"));
        assert_eq!(calls, 3);
    }

    #[test]
    fn unchanged_update_state_suppresses_sink_notification() {
        let mut last = None;
        assert!(!should_notify_update_change(&mut last, &None));
        assert!(should_notify_update_change(
            &mut last,
            &Some("0.2.0".to_string())
        ));
        assert!(!should_notify_update_change(
            &mut last,
            &Some("0.2.0".to_string())
        ));
        assert!(should_notify_update_change(&mut last, &None));
        assert_eq!(last, None);
    }

    #[test]
    fn update_tooltip_and_menu_label_format_canonical_version() {
        assert_eq!(format_update_tooltip(None), None);
        assert_eq!(
            format_update_tooltip(Some("0.1.0-batao.16")).as_deref(),
            Some("azooKey — 新しいバージョン (v0.1.0-batao.16) があります")
        );
        assert_eq!(
            format_update_menu_label("0.1.0-batao.16"),
            "新しいバージョンがあります (v0.1.0-batao.16)..."
        );
    }

    #[test]
    fn async_update_badge_refresh_runs_off_caller_thread_and_coalesces_in_flight() {
        use std::sync::{mpsc, Arc, Mutex};

        let caller_tid = std::thread::current().id();
        let cache = Arc::new(Mutex::new(UpdateBadgeCache::default()));
        cache.lock().unwrap().register_notifier_hwnd(0x1234);

        let now = Instant::now();
        assert!(cache.lock().unwrap().begin_async_refresh_if_needed(now));
        // Duplicate focus triggers while a refresh is in flight must coalesce without scheduling again.
        assert!(!cache
            .lock()
            .unwrap()
            .begin_async_refresh_if_needed(now + Duration::from_secs(1)));

        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker_cache = Arc::clone(&cache);
        let worker = std::thread::spawn(move || {
            let worker_tid = std::thread::current().id();
            release_rx.recv().unwrap();
            let (changed, targets) = worker_cache.lock().unwrap().apply_refresh_result(
                Some("0.2.0".to_string()),
                now + Duration::from_secs(2),
                true,
            );
            done_tx.send((worker_tid, changed, targets)).unwrap();
        });

        // Caller thread observes the cached value immediately without waiting for the worker.
        assert_eq!(cache.lock().unwrap().available_version, None);
        release_tx.send(()).unwrap();

        let (worker_tid, changed, targets) = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();

        assert_ne!(worker_tid, caller_tid);
        assert!(changed);
        assert_eq!(targets, vec![0x1234]);
        assert_eq!(
            cache.lock().unwrap().available_version.as_deref(),
            Some("0.2.0")
        );

        // Unchanged result suppresses notifier dispatch.
        let expired_at = now + Duration::from_secs(2) + UPDATE_BADGE_CACHE_TTL;
        assert!(cache
            .lock()
            .unwrap()
            .begin_async_refresh_if_needed(expired_at));
        let (changed_again, targets_again) =
            cache
                .lock()
                .unwrap()
                .apply_refresh_result(Some("0.2.0".to_string()), expired_at, true);
        assert!(!changed_again);
        assert!(targets_again.is_empty());
    }
}
