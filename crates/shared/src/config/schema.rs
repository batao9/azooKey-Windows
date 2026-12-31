use super::CONFIG_VERSION;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN: i32 = -12;
pub const LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX: i32 = 12;
pub const LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT: i32 = 4;

pub const CHARACTER_WIDTH_SYMBOL_DEFAULTS: [(&str, bool); 42] = [
    ("0", false),
    ("1", false),
    ("2", false),
    ("3", false),
    ("4", false),
    ("5", false),
    ("6", false),
    ("7", false),
    ("8", false),
    ("9", false),
    ("!", true),
    ("\"", true),
    ("#", false),
    ("$", false),
    ("%", false),
    ("&", false),
    ("'", true),
    ("(", true),
    (")", true),
    ("*", true),
    ("+", true),
    (",", true),
    ("-", true),
    (".", true),
    ("/", true),
    (":", true),
    (";", true),
    ("<", true),
    ("=", true),
    (">", true),
    ("?", true),
    ("@", false),
    ("[", true),
    ("\\", false),
    ("]", true),
    ("^", false),
    ("_", false),
    ("`", false),
    ("{", true),
    ("|", false),
    ("}", true),
    ("~", true),
];

pub fn default_symbol_fullwidth_map() -> HashMap<String, bool> {
    CHARACTER_WIDTH_SYMBOL_DEFAULTS
        .into_iter()
        .map(|(symbol, is_fullwidth)| (symbol.to_string(), is_fullwidth))
        .collect()
}

#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WidthMode {
    Half,
    Full,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PunctuationStyle {
    #[default]
    ToutenKuten,
    FullwidthCommaFullwidthPeriod,
    ToutenFullwidthPeriod,
    FullwidthCommaKuten,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SymbolStyle {
    #[default]
    CornerBracketMiddleDot,
    SquareBracketBackslash,
    CornerBracketBackslash,
    SquareBracketMiddleDot,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpaceInputMode {
    #[default]
    AlwaysHalf,
    #[serde(alias = "always_full")]
    FollowInputMode,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NumpadInputMode {
    #[default]
    DirectInput,
    AlwaysHalf,
    FollowInputMode,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LearningMode {
    #[default]
    Enabled,
    ReadOnly,
    Disabled,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct CharacterWidthGroups {
    pub alphabet: WidthMode,
    pub number: WidthMode,
    pub bracket: WidthMode,
    pub comma_period: WidthMode,
    pub middle_dot_corner_bracket: WidthMode,
    pub quote: WidthMode,
    pub colon_semicolon: WidthMode,
    pub hash_group: WidthMode,
    pub tilde: WidthMode,
    pub math_symbol: WidthMode,
    pub question_exclamation: WidthMode,
}

impl Default for CharacterWidthGroups {
    fn default() -> Self {
        Self {
            alphabet: WidthMode::Half,
            number: WidthMode::Half,
            bracket: WidthMode::Full,
            comma_period: WidthMode::Full,
            middle_dot_corner_bracket: WidthMode::Full,
            quote: WidthMode::Full,
            colon_semicolon: WidthMode::Full,
            hash_group: WidthMode::Half,
            tilde: WidthMode::Full,
            math_symbol: WidthMode::Full,
            question_exclamation: WidthMode::Full,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct GeneralConfig {
    #[serde(default)]
    pub jev_conversion: bool,
    #[serde(default)]
    pub punctuation_style: PunctuationStyle,
    #[serde(default)]
    pub symbol_style: SymbolStyle,
    #[serde(default)]
    pub space_input: SpaceInputMode,
    #[serde(default)]
    pub numpad_input: NumpadInputMode,
    #[serde(default)]
    pub punctuation_commit: bool,
    #[serde(default = "default_punctuation_commit_target_enabled")]
    pub punctuation_commit_punctuation: bool,
    #[serde(default = "default_punctuation_commit_target_enabled")]
    pub punctuation_commit_exclamation: bool,
    #[serde(default = "default_punctuation_commit_target_enabled")]
    pub punctuation_commit_question: bool,
    #[serde(default)]
    pub show_candidate_window_after_space: bool,
    #[serde(default = "default_live_conversion_reading_enabled")]
    pub show_live_conversion_reading: bool,
    #[serde(default = "default_live_conversion_reading_vertical_adjustment")]
    pub live_conversion_reading_vertical_adjustment: i32,
    #[serde(default)]
    pub experimental_typo_correction: bool,
    #[serde(default)]
    pub experimental_mixed_input: bool,
    #[serde(default = "default_bundled_dictionary_enabled")]
    pub english_dictionary: bool,
    #[serde(default = "default_bundled_dictionary_enabled")]
    pub katakana_english_dictionary: bool,
}

fn default_bundled_dictionary_enabled() -> bool {
    true
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            jev_conversion: false,
            punctuation_style: PunctuationStyle::ToutenKuten,
            symbol_style: SymbolStyle::CornerBracketMiddleDot,
            space_input: SpaceInputMode::AlwaysHalf,
            numpad_input: NumpadInputMode::DirectInput,
            punctuation_commit: false,
            punctuation_commit_punctuation: true,
            punctuation_commit_exclamation: true,
            punctuation_commit_question: true,
            show_candidate_window_after_space: false,
            show_live_conversion_reading: true,
            live_conversion_reading_vertical_adjustment:
                LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT,
            experimental_typo_correction: false,
            experimental_mixed_input: false,
            english_dictionary: true,
            katakana_english_dictionary: true,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct RomajiRule {
    pub input: String,
    pub output: String,
    #[serde(default)]
    pub next_input: String,
}

pub(super) fn default_romaji_rows() -> Vec<RomajiRule> {
    include_str!("../default_romaji_table.txt")
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }

            let mut parts = trimmed.split('\t');
            let input = parts.next()?.trim();
            let output = parts.next()?.trim();
            if input.is_empty() || output.is_empty() {
                return None;
            }
            let next_input = parts.next().unwrap_or_default().trim();

            Some(RomajiRule {
                input: input.to_string(),
                output: output.to_string(),
                next_input: next_input.to_string(),
            })
        })
        .collect()
}

pub fn get_default_romaji_rows() -> Vec<RomajiRule> {
    default_romaji_rows()
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct RomajiTableConfig {
    #[serde(default = "default_romaji_rows")]
    pub rows: Vec<RomajiRule>,
}

impl Default for RomajiTableConfig {
    fn default() -> Self {
        Self {
            rows: default_romaji_rows(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct ZenzaiConfig {
    pub enable: bool,
    pub profile: String,
    pub backend: String,
    #[serde(default)]
    pub model: String,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReconversionKey {
    Convert,
    ShiftConvert,
    Space,
    #[default]
    WinSlash,
    Disabled,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct ShortcutConfig {
    #[serde(default = "default_shortcut_enabled")]
    pub ctrl_space_toggle: bool,
    #[serde(default = "default_shortcut_enabled")]
    pub alt_backquote_toggle: bool,
    #[serde(default)]
    pub eisu_toggle: bool,
    #[serde(default)]
    pub reconversion_key: ReconversionKey,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct DebugConfig {
    #[serde(default)]
    pub server_log_enabled: bool,
    #[serde(default = "default_server_log_level")]
    pub server_log_level: String,
    #[serde(default = "default_server_crash_trace_enabled")]
    pub server_crash_trace_enabled: bool,
}

impl Default for DebugConfig {
    fn default() -> Self {
        Self {
            server_log_enabled: false,
            server_log_level: default_server_log_level(),
            server_crash_trace_enabled: default_server_crash_trace_enabled(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct CharacterWidthConfig {
    #[serde(default = "default_symbol_fullwidth_map")]
    pub symbol_fullwidth: HashMap<String, bool>,
    #[serde(default)]
    pub groups: CharacterWidthGroups,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct UserDictionaryEntry {
    pub reading: String,
    pub word: String,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default, PartialEq, Eq)]
pub struct UserDictionaryConfig {
    #[serde(default)]
    pub entries: Vec<UserDictionaryEntry>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct LearningConfig {
    #[serde(default)]
    pub mode: LearningMode,
}

impl Default for LearningConfig {
    fn default() -> Self {
        Self {
            mode: LearningMode::Enabled,
        }
    }
}

impl Default for CharacterWidthConfig {
    fn default() -> Self {
        Self {
            symbol_fullwidth: default_symbol_fullwidth_map(),
            groups: CharacterWidthGroups::default(),
        }
    }
}

fn default_shortcut_enabled() -> bool {
    true
}

fn default_server_log_level() -> String {
    "warn".to_string()
}

fn default_server_crash_trace_enabled() -> bool {
    true
}

fn default_punctuation_commit_target_enabled() -> bool {
    true
}

fn default_live_conversion_reading_enabled() -> bool {
    true
}

fn default_live_conversion_reading_vertical_adjustment() -> i32 {
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT
}

impl Default for ShortcutConfig {
    fn default() -> Self {
        Self {
            ctrl_space_toggle: true,
            alt_backquote_toggle: true,
            eisu_toggle: false,
            reconversion_key: ReconversionKey::default(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct AppConfig {
    pub version: String,
    #[serde(default)]
    pub debug: DebugConfig,
    pub zenzai: ZenzaiConfig,
    #[serde(default)]
    pub shortcuts: ShortcutConfig,
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub romaji_table: RomajiTableConfig,
    #[serde(default)]
    pub character_width: CharacterWidthConfig,
    #[serde(default)]
    pub user_dictionary: UserDictionaryConfig,
    #[serde(default)]
    pub learning: LearningConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig {
            version: CONFIG_VERSION.to_string(),
            debug: DebugConfig::default(),
            zenzai: ZenzaiConfig {
                enable: false,
                profile: "".to_string(),
                backend: "cpu".to_string(),
                model: crate::zenzai::MODEL_V35_XSMALL.to_string(),
            },
            shortcuts: ShortcutConfig::default(),
            general: GeneralConfig::default(),
            romaji_table: RomajiTableConfig::default(),
            character_width: CharacterWidthConfig::default(),
            user_dictionary: UserDictionaryConfig::default(),
            learning: LearningConfig::default(),
        }
    }
}
