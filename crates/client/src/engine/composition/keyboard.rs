use super::{
    CapsLockKeyboardLayout, Composition, ShiftKeyState, CAPSLOCK_SCAN_CODE,
    KEYBOARD_TYPE_ENHANCED_101_OR_102, KEYBOARD_TYPE_JAPANESE, VK_CAPITAL_KEY_CODE,
    VK_TRANSLATED_CAPSLOCK_KEY_CODE,
};
use crate::engine::client_action::SetTextType;
use crate::engine::full_width::convert_kana_symbol;
use crate::engine::full_width::to_halfwidth;
use crate::engine::input_mode::InputMode;
use crate::engine::romaji_lookup::RomajiLookup;
use crate::engine::user_action::Function;
use crate::engine::user_action::UserAction;
use crate::extension::VKeyExt as _;
use crate::tsf::factory::TextServiceFactory;
use anyhow::Result;
use shared::zenzai_cpu_backend_supported;
use shared::AppConfig;
use shared::NumpadInputMode;
#[cfg(test)]
use shared::RomajiRule;
use windows::core::w;
use windows::core::PCWSTR;
use windows::Win32::Foundation::LPARAM;
use windows::Win32::Foundation::WPARAM;
use windows::Win32::System::Registry::RegGetValueW;
use windows::Win32::System::Registry::HKEY;
use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows::Win32::System::Registry::RRF_RT_REG_SZ;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardType;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_CONTROL;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_LCONTROL;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_LMENU;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_LSHIFT;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_LWIN;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_MENU;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RCONTROL;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RMENU;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RSHIFT;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_RWIN;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT;

impl TextServiceFactory {
    #[inline]
    pub(crate) fn is_ctrl_pressed() -> bool {
        VK_CONTROL.is_pressed() || VK_LCONTROL.is_pressed() || VK_RCONTROL.is_pressed()
    }

    #[inline]
    pub(crate) fn is_alt_pressed() -> bool {
        VK_MENU.is_pressed() || VK_LMENU.is_pressed() || VK_RMENU.is_pressed()
    }

    #[inline]
    pub(crate) fn is_win_pressed() -> bool {
        VK_LWIN.is_pressed()
            || VK_RWIN.is_pressed()
            || unsafe {
                [VK_LWIN, VK_RWIN]
                    .iter()
                    .any(|key| GetAsyncKeyState(key.0 as i32) as u16 & 0x8000 != 0)
            }
    }

    #[inline]
    pub(crate) fn is_shift_pressed() -> bool {
        VK_SHIFT.is_pressed()
            || VK_LSHIFT.is_pressed()
            || VK_RSHIFT.is_pressed()
            || unsafe {
                [VK_SHIFT, VK_LSHIFT, VK_RSHIFT]
                    .iter()
                    .any(|key| GetAsyncKeyState(key.0 as i32) as u16 & 0x8000 != 0)
            }
    }

    #[inline]
    pub(super) fn shift_key_state(&self) -> ShiftKeyState {
        let tracked = self
            .borrow()
            .map(|text_service| text_service.shift_key_down)
            .unwrap_or(false);
        ShiftKeyState {
            physical: Self::is_shift_pressed(),
            tracked,
        }
    }

    #[inline]
    pub(crate) fn is_shift_key(wparam: WPARAM) -> bool {
        matches!(wparam.0, 0x10 | 0xA0 | 0xA1)
    }

    #[inline]
    pub(super) fn is_shift_alphabet_shortcut(wparam: WPARAM, is_shift_pressed: bool) -> bool {
        is_shift_pressed && (0x41..=0x5A).contains(&wparam.0)
    }

    #[inline]
    pub(super) fn is_eisu_shortcut(
        key_code: usize,
        lparam: LPARAM,
        is_shift_pressed: bool,
        is_ctrl_pressed: bool,
        is_alt_pressed: bool,
        keyboard_layout: CapsLockKeyboardLayout,
    ) -> bool {
        if is_ctrl_pressed || is_alt_pressed {
            return false;
        }

        match keyboard_layout {
            CapsLockKeyboardLayout::Japanese => {
                !is_shift_pressed
                    && (key_code == VK_CAPITAL_KEY_CODE
                        || Self::is_translated_capslock_key(key_code, lparam))
            }
            CapsLockKeyboardLayout::English => {
                is_shift_pressed
                    && (key_code == VK_CAPITAL_KEY_CODE
                        || Self::is_translated_capslock_key(key_code, lparam))
            }
        }
    }

    #[inline]
    pub(super) fn is_translated_capslock_key(key_code: usize, lparam: LPARAM) -> bool {
        key_code == VK_TRANSLATED_CAPSLOCK_KEY_CODE
            && ((lparam.0 >> 16) & 0xff) == CAPSLOCK_SCAN_CODE
    }

    #[inline]
    fn caps_lock_keyboard_layout_from_keyboard_type(
        keyboard_type: Option<i32>,
    ) -> Option<CapsLockKeyboardLayout> {
        match keyboard_type {
            Some(KEYBOARD_TYPE_ENHANCED_101_OR_102) => Some(CapsLockKeyboardLayout::English),
            Some(KEYBOARD_TYPE_JAPANESE) => Some(CapsLockKeyboardLayout::Japanese),
            _ => None,
        }
    }

    #[inline]
    fn caps_lock_keyboard_layout_from_hardware_registry(
        layer_driver: Option<&str>,
        keyboard_identifier: Option<&str>,
    ) -> CapsLockKeyboardLayout {
        if let Some(layer_driver) = layer_driver.map(str::trim) {
            if layer_driver.eq_ignore_ascii_case("kbd101.dll") {
                return CapsLockKeyboardLayout::English;
            }

            if layer_driver.eq_ignore_ascii_case("kbd106.dll") {
                return CapsLockKeyboardLayout::Japanese;
            }
        }

        if let Some(keyboard_identifier) = keyboard_identifier.map(str::trim) {
            if keyboard_identifier.contains("101") {
                return CapsLockKeyboardLayout::English;
            }

            if keyboard_identifier.contains("106") {
                return CapsLockKeyboardLayout::Japanese;
            }
        }

        CapsLockKeyboardLayout::Japanese
    }

    #[inline]
    pub(super) fn caps_lock_keyboard_layout_from_sources(
        keyboard_type: Option<i32>,
        layer_driver: Option<&str>,
        keyboard_identifier: Option<&str>,
    ) -> CapsLockKeyboardLayout {
        if let Some(layout) = Self::caps_lock_keyboard_layout_from_keyboard_type(keyboard_type) {
            return layout;
        }

        Self::caps_lock_keyboard_layout_from_hardware_registry(layer_driver, keyboard_identifier)
    }

    fn registry_string_value(root: HKEY, sub_key: PCWSTR, value: PCWSTR) -> Option<String> {
        let mut byte_len = 0u32;
        let result = unsafe {
            RegGetValueW(
                root,
                sub_key,
                value,
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut byte_len),
            )
        };
        if !result.is_ok() || byte_len == 0 {
            return None;
        }

        let mut buffer = vec![0u16; (byte_len as usize).div_ceil(2)];
        let result = unsafe {
            RegGetValueW(
                root,
                sub_key,
                value,
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut byte_len),
            )
        };
        if !result.is_ok() {
            return None;
        }

        let end = buffer
            .iter()
            .position(|ch| *ch == 0)
            .unwrap_or(buffer.len());
        Some(String::from_utf16_lossy(&buffer[..end]))
    }

    pub(crate) fn current_caps_lock_keyboard_layout() -> CapsLockKeyboardLayout {
        let keyboard_type = unsafe { GetKeyboardType(0) };
        let layer_driver = Self::registry_string_value(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Services\\i8042prt\\Parameters"),
            w!("LayerDriver JPN"),
        );
        let keyboard_identifier = Self::registry_string_value(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Services\\i8042prt\\Parameters"),
            w!("OverrideKeyboardIdentifier"),
        );

        Self::caps_lock_keyboard_layout_from_sources(
            Some(keyboard_type),
            layer_driver.as_deref(),
            keyboard_identifier.as_deref(),
        )
    }

    #[inline]
    pub(super) fn input_text_for_mode(input_char: char, mode: &InputMode) -> String {
        match mode {
            InputMode::Kana if input_char.is_ascii_uppercase() => {
                input_char.to_ascii_lowercase().to_string()
            }
            _ => input_char.to_string(),
        }
    }

    #[inline]
    pub(super) fn ctrl_conversion_shortcut_function(
        key_code: usize,
        is_ctrl_pressed: bool,
        is_alt_pressed: bool,
    ) -> Option<Function> {
        if is_ctrl_pressed && !is_alt_pressed {
            Function::from_ctrl_shortcut_key_code(key_code)
        } else {
            None
        }
    }

    #[inline]
    pub(super) fn set_text_type_for_function(function: Function) -> SetTextType {
        match function {
            Function::Six => SetTextType::Hiragana,
            Function::Seven => SetTextType::Katakana,
            Function::Eight => SetTextType::HalfKatakana,
            Function::Nine => SetTextType::FullLatin,
            Function::Ten => SetTextType::HalfLatin,
        }
    }

    #[inline]
    pub(super) fn direct_text_for_action(action: &UserAction) -> Option<String> {
        match action {
            UserAction::Input(input_char) => {
                Some(Self::normalize_direct_symbol_char(*input_char).to_string())
            }
            UserAction::Space => Some(" ".to_string()),
            UserAction::NumpadSymbol(symbol) => Some(symbol.to_string()),
            UserAction::Number { value, .. } => {
                let digit = char::from_digit(*value as u32, 10).unwrap_or('0');
                Some(digit.to_string())
            }
            _ => None,
        }
    }

    #[inline]
    pub(super) fn should_shrink_before_direct_append(
        composition: &Composition,
        start_temporary_latin: bool,
    ) -> bool {
        start_temporary_latin
            && composition.raw_input.ends_with('n')
            && composition.raw_hiragana.ends_with('ん')
            && Self::current_raw_input_suffix(
                &composition.raw_input,
                composition.corresponding_count,
            )
            .is_empty()
    }

    #[inline]
    fn normalize_direct_symbol_char(c: char) -> char {
        let halfwidth_ascii = Self::to_halfwidth_ascii_char(c);
        if halfwidth_ascii.is_ascii_graphic() || halfwidth_ascii == ' ' {
            return halfwidth_ascii;
        }

        if c.is_ascii_graphic() || c == ' ' {
            return c;
        }

        let converted = to_halfwidth(&c.to_string());
        let mut converted_chars = converted.chars();
        match (converted_chars.next(), converted_chars.next()) {
            (Some(converted_char), None) if converted_char.is_ascii_punctuation() => converted_char,
            _ => c,
        }
    }

    #[inline]
    pub(super) fn is_alt_backquote(wparam: WPARAM, lparam: LPARAM) -> bool {
        const VK_OEM_3: usize = 0xC0;
        const SCAN_CODE_BACKQUOTE: usize = 0x29;
        const ALT_CONTEXT_BIT: usize = 0x2000_0000;
        let is_alt_pressed = VK_MENU.is_pressed()
            || VK_LMENU.is_pressed()
            || VK_RMENU.is_pressed()
            || ((lparam.0 as usize) & ALT_CONTEXT_BIT) != 0;
        let scan_code = ((lparam.0 as usize) >> 16) & 0xFF;
        let is_backquote_key = wparam.0 == VK_OEM_3 || scan_code == SCAN_CODE_BACKQUOTE;

        is_alt_pressed && is_backquote_key
    }

    #[inline]
    fn to_fullwidth_ascii_char(c: char) -> char {
        if c == ' ' {
            return '　';
        }

        if c.is_ascii_punctuation() || c.is_ascii_digit() {
            return char::from_u32(c as u32 + 0xFEE0).unwrap_or(c);
        }

        c
    }

    #[inline]
    fn to_halfwidth_ascii_char(c: char) -> char {
        if c == '　' {
            return ' ';
        }

        if ('！'..='～').contains(&c) {
            return char::from_u32(c as u32 - 0xFEE0).unwrap_or(c);
        }

        c
    }

    #[inline]
    pub(super) fn numpad_text_for_mode(
        c: char,
        mode: NumpadInputMode,
        allow_direct_passthrough: bool,
    ) -> Option<String> {
        match mode {
            NumpadInputMode::DirectInput if allow_direct_passthrough => None,
            NumpadInputMode::DirectInput | NumpadInputMode::AlwaysHalf => {
                Some(Self::to_halfwidth_ascii_char(c).to_string())
            }
            NumpadInputMode::FollowInputMode => Some(Self::to_fullwidth_ascii_char(c).to_string()),
        }
    }

    #[inline]
    fn normalize_symbol_variant(c: char) -> Option<char> {
        match c {
            'ˆ' | '＾' => Some('^'),
            '〜' | '～' => Some('~'),
            '＼' | '￥' | '¥' => Some('\\'),
            '，' => Some(','),
            '．' => Some('.'),
            '”' => Some('"'),
            '’' => Some('\''),
            _ => None,
        }
    }

    #[inline]
    fn single_symbol_candidates(input: &str) -> Option<Vec<char>> {
        let mut chars = input.chars();
        let ch = chars.next()?;
        if chars.next().is_some() {
            return None;
        }

        let mut candidates = Vec::with_capacity(4);
        let mut push_unique = |candidate: char| {
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        };

        if ch.is_ascii_punctuation() || ch.is_ascii_digit() {
            push_unique(ch);
        }

        let halfwidth = Self::to_halfwidth_ascii_char(ch);
        if halfwidth.is_ascii_punctuation() || halfwidth.is_ascii_digit() {
            push_unique(ch);
            push_unique(halfwidth);
        }

        if let Some(mapped) = Self::normalize_symbol_variant(ch) {
            push_unique(ch);
            push_unique(mapped);
        }

        let converted = to_halfwidth(&ch.to_string());
        let mut converted_chars = converted.chars();
        if let (Some(converted_char), None) = (converted_chars.next(), converted_chars.next()) {
            if converted_char.is_ascii_punctuation() || converted_char.is_ascii_digit() {
                push_unique(ch);
                push_unique(converted_char);
            }
        }

        if candidates.is_empty() {
            None
        } else {
            Some(candidates)
        }
    }

    #[inline]
    fn has_romaji_table_context_with_lookup(
        raw_input_before: &str,
        symbol: char,
        romaji_lookup: &RomajiLookup,
    ) -> bool {
        romaji_lookup.has_romaji_table_context(raw_input_before, symbol)
    }

    #[inline]
    #[cfg(test)]
    pub(super) fn should_apply_symbol_fallback(
        raw_input_before: &str,
        input: &str,
        romaji_rows: &[RomajiRule],
    ) -> bool {
        let romaji_lookup = RomajiLookup::from_rows(romaji_rows);
        Self::should_apply_symbol_fallback_with_lookup(raw_input_before, input, &romaji_lookup)
    }

    #[inline]
    fn should_apply_symbol_fallback_with_lookup(
        raw_input_before: &str,
        input: &str,
        romaji_lookup: &RomajiLookup,
    ) -> bool {
        let Some(symbols) = Self::single_symbol_candidates(input) else {
            return false;
        };

        !symbols.iter().any(|symbol| {
            Self::has_romaji_table_context_with_lookup(raw_input_before, *symbol, romaji_lookup)
        })
    }

    #[inline]
    pub(super) fn has_multi_character_romaji_context_with_lookup(
        raw_input_before: &str,
        symbol: char,
        romaji_lookup: &RomajiLookup,
    ) -> bool {
        romaji_lookup.has_multi_character_romaji_context(raw_input_before, symbol)
    }

    #[inline]
    pub(super) fn effective_zenzai_runtime_enabled(app_config: &AppConfig) -> bool {
        if !app_config.zenzai.enable {
            return false;
        }

        let backend = app_config.zenzai.backend.trim().to_ascii_lowercase();
        if backend.is_empty() || backend == "cpu" {
            return zenzai_cpu_backend_supported();
        }

        true
    }

    #[inline]
    #[cfg(test)]
    pub(super) fn single_symbol_romaji_output(
        input: &str,
        romaji_rows: &[RomajiRule],
    ) -> Option<String> {
        let romaji_lookup = RomajiLookup::from_rows(romaji_rows);
        Self::single_symbol_romaji_output_with_lookup(input, &romaji_lookup)
    }

    #[inline]
    pub(super) fn single_symbol_romaji_output_with_lookup(
        input: &str,
        romaji_lookup: &RomajiLookup,
    ) -> Option<String> {
        let symbols = Self::single_symbol_candidates(input)?;
        romaji_lookup.single_symbol_output(&symbols)
    }

    #[inline]
    #[cfg(test)]
    pub(super) fn resolve_symbol_input_text(
        raw_input_before: &str,
        input: &str,
        app_config: &AppConfig,
    ) -> Option<String> {
        let romaji_lookup = RomajiLookup::from_rows(&app_config.romaji_table.rows);
        Self::resolve_symbol_input_text_with_lookup(
            raw_input_before,
            input,
            app_config,
            &romaji_lookup,
        )
    }

    #[inline]
    pub(super) fn resolve_symbol_input_text_with_lookup(
        raw_input_before: &str,
        input: &str,
        app_config: &AppConfig,
        romaji_lookup: &RomajiLookup,
    ) -> Option<String> {
        let symbols = Self::single_symbol_candidates(input)?;
        let is_zenzai_enabled = Self::effective_zenzai_runtime_enabled(app_config);
        if is_zenzai_enabled {
            if symbols.iter().any(|symbol| {
                Self::has_multi_character_romaji_context_with_lookup(
                    raw_input_before,
                    *symbol,
                    romaji_lookup,
                )
            }) {
                return None;
            }

            if let Some(mapped) =
                Self::single_symbol_romaji_output_with_lookup(input, romaji_lookup)
            {
                return Some(mapped);
            }

            return Some(convert_kana_symbol(
                input,
                &app_config.general,
                &app_config.character_width,
                &app_config.romaji_table.rows,
            ));
        }

        if Self::should_apply_symbol_fallback_with_lookup(raw_input_before, input, romaji_lookup) {
            return Some(convert_kana_symbol(
                input,
                &app_config.general,
                &app_config.character_width,
                &app_config.romaji_table.rows,
            ));
        }

        None
    }

    #[inline]
    pub(super) fn clear_temporary_latin_shift_pending_if_needed(
        &self,
        should_clear_shift_pending: bool,
    ) -> Result<()> {
        if !should_clear_shift_pending {
            return Ok(());
        }

        let text_service = self.borrow()?;
        let mut composition = text_service.borrow_mut_composition()?;
        composition.temporary_latin_shift_pending = false;
        Ok(())
    }
}
