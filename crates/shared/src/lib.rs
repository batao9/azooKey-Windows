// Generated Tonic APIs prescribe tonic::Status as their error type.
#[allow(clippy::result_large_err)]
pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/azookey.rs"));
    include!(concat!(env!("OUT_DIR"), "/window.rs"));
    pub const FILE_DESCRIPTOR_SET: &[u8] =
        tonic::include_file_descriptor_set!("azookey_service_descriptor");
}

// Bounds the suffix-bearing candidate payload and snapshot cloning performed
// when clause navigation starts. Longer compositions continue lazily.
pub const MAX_PREPARED_CLAUSE_ADVANCES: usize = 16;

#[cfg(windows)]
pub mod jev_credentials;

mod config;
mod cpu;
mod pipe;
mod process_mitigation;

pub use config::{
    default_symbol_fullwidth_map, get_default_romaji_rows, AppConfig, AppConfigLoadResult,
    CharacterWidthConfig, CharacterWidthGroups, ConfigError, ConfigRecovery, ConfigWriteGuard,
    DebugConfig, GeneralConfig, LearningConfig, LearningMode, NumpadInputMode, PunctuationStyle,
    ReconversionKey, RomajiRule, RomajiTableConfig, ShortcutConfig, SpaceInputMode, SymbolStyle,
    UserDictionaryConfig, UserDictionaryEntry, WidthMode, ZenzaiConfig,
    CHARACTER_WIDTH_SYMBOL_DEFAULTS, LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
};
pub use cpu::{zenzai_backend_dir, zenzai_cpu_avx2_supported, zenzai_cpu_backend_supported};
pub const APP_BUILD_VERSION: &str = env!("AZOOKEY_BUILD_VERSION");

pub mod tsf_profile;
pub mod update_status;
pub mod zenzai;
#[cfg(windows)]
pub use pipe::open_named_pipe_client_handle;
pub use pipe::{launcher_pipe_path, server_pipe_path, ui_pipe_path};
pub use process_mitigation::enable_redirection_guard;
