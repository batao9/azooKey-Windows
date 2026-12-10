mod error;
mod migration;
mod schema;
mod storage;
#[cfg(test)]
mod tests;

pub use error::{AppConfigLoadResult, ConfigError, ConfigRecovery};
pub use schema::{
    default_symbol_fullwidth_map, get_default_romaji_rows, AppConfig, CharacterWidthConfig,
    CharacterWidthGroups, DebugConfig, GeneralConfig, LearningConfig, LearningMode,
    NumpadInputMode, PunctuationStyle, ReconversionKey, RomajiRule, RomajiTableConfig,
    ShortcutConfig, SpaceInputMode, SymbolStyle, UserDictionaryConfig, UserDictionaryEntry,
    WidthMode, ZenzaiConfig, CHARACTER_WIDTH_SYMBOL_DEFAULTS,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
};
pub use storage::ConfigWriteGuard;

pub(crate) const SETTINGS_FILENAME: &str = "settings.json";
pub(crate) const CONFIG_VERSION: &str = "0.1.3";
pub(crate) const LEGACY_MIGRATION_TARGET_VERSION: &str = "0.1.2";
