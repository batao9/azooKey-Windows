#[test]
fn legacy_jev_conversion_field_is_ignored_on_load() {
    let general: GeneralConfig = serde_json::from_str(r#"{"jev_conversion":true}"#).unwrap();
    assert_eq!(general, GeneralConfig::default());
    let saved = serde_json::to_value(&general).unwrap();
    assert!(saved.get("jev_conversion").is_none());

    let app_config: AppConfig = serde_json::from_str(
        r#"{
            "version": "0.1.3",
            "zenzai": { "enable": true, "profile": "", "backend": "cpu" },
            "general": { "jev_conversion": true, "punctuation_commit": true }
        }"#,
    )
    .unwrap();
    assert!(app_config.general.punctuation_commit);
    let saved_app = serde_json::to_value(&app_config).unwrap();
    assert!(saved_app["general"].get("jev_conversion").is_none());
}

#[cfg(windows)]
use super::ConfigWriteGuard;
use super::{
    AppConfig, ConfigError, DebugConfig, GeneralConfig, LearningConfig, LearningMode,
    NumpadInputMode, ReconversionKey, ShortcutConfig, WidthMode, CONFIG_VERSION,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT, SETTINGS_FILENAME,
};
use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
};

const OLD_SETTINGS_FIXTURE: &str = include_str!("../../tests/fixtures/settings-version/old.json");
const CURRENT_SETTINGS_FIXTURE: &str =
    include_str!("../../tests/fixtures/settings-version/current.json");
const FUTURE_SETTINGS_FIXTURE: &str =
    include_str!("../../tests/fixtures/settings-version/future.json");
const MALFORMED_SETTINGS_FIXTURE: &str =
    include_str!("../../tests/fixtures/settings-version/malformed.json");

fn write_settings_fixture(config_root: &Path, fixture: &str) -> PathBuf {
    fs::create_dir_all(config_root).unwrap();
    let config_path = config_root.join(SETTINGS_FILENAME);
    fs::write(&config_path, fixture).unwrap();
    config_path
}

fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
}

struct AppDataGuard {
    _guard: MutexGuard<'static, ()>,
    previous: Option<OsString>,
}

impl AppDataGuard {
    fn set(path: &Path) -> Self {
        let guard = env_lock();
        let previous = env::var_os("APPDATA");
        unsafe {
            env::set_var("APPDATA", path);
        }
        Self {
            _guard: guard,
            previous,
        }
    }

    fn unset() -> Self {
        let guard = env_lock();
        let previous = env::var_os("APPDATA");
        unsafe {
            env::remove_var("APPDATA");
        }
        Self {
            _guard: guard,
            previous,
        }
    }
}

impl Drop for AppDataGuard {
    fn drop(&mut self) {
        unsafe {
            match &self.previous {
                Some(value) => env::set_var("APPDATA", value),
                None => env::remove_var("APPDATA"),
            }
        }
    }
}

#[test]
fn candidate_window_delay_defaults_to_off() {
    let default_config = GeneralConfig::default();
    assert!(!default_config.show_candidate_window_after_space);

    let deserialized: GeneralConfig = serde_json::from_str("{}").unwrap();
    assert!(!deserialized.show_candidate_window_after_space);
}

#[test]
fn live_conversion_reading_defaults_to_on() {
    let default_config = GeneralConfig::default();
    assert!(default_config.show_live_conversion_reading);

    let deserialized: GeneralConfig = serde_json::from_str("{}").unwrap();
    assert!(deserialized.show_live_conversion_reading);
}

#[test]
fn live_conversion_reading_vertical_adjustment_defaults_to_slightly_higher_position() {
    let default_config = GeneralConfig::default();
    assert_eq!(
        default_config.live_conversion_reading_vertical_adjustment,
        LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT
    );

    let deserialized: GeneralConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(
        deserialized.live_conversion_reading_vertical_adjustment,
        LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT
    );
}

#[test]
fn experimental_typo_correction_defaults_to_off() {
    let default_config = GeneralConfig::default();
    assert!(!default_config.experimental_typo_correction);

    let deserialized: GeneralConfig = serde_json::from_str("{}").unwrap();
    assert!(!deserialized.experimental_typo_correction);

    let enabled: GeneralConfig =
        serde_json::from_str(r#"{"experimental_typo_correction":true}"#).unwrap();
    assert!(enabled.experimental_typo_correction);
}

#[test]
fn experimental_mixed_input_defaults_off_and_round_trips_when_enabled() {
    assert!(!GeneralConfig::default().experimental_mixed_input);
    let mut config: GeneralConfig = serde_json::from_str("{}").unwrap();
    assert!(!config.experimental_mixed_input);
    config.experimental_mixed_input = true;
    let saved = serde_json::to_string(&config).unwrap();
    assert!(
        serde_json::from_str::<GeneralConfig>(&saved)
            .unwrap()
            .experimental_mixed_input
    );
}

#[test]
fn bundled_dictionaries_default_on_and_preserve_independent_opt_outs() {
    let missing: GeneralConfig = serde_json::from_str("{}").unwrap();
    assert!(missing.english_dictionary);
    assert!(missing.katakana_english_dictionary);
    assert!(GeneralConfig::default().english_dictionary);
    assert!(GeneralConfig::default().katakana_english_dictionary);
    for english in [false, true] {
        for katakana in [false, true] {
            let mut input = serde_json::to_value(AppConfig::default()).unwrap();
            input["general"] = serde_json::json!({
                    "english_dictionary": english,
                    "katakana_english_dictionary": katakana
            });
            let parsed: AppConfig = serde_json::from_value(input).unwrap();
            let roundtrip: AppConfig =
                serde_json::from_value(serde_json::to_value(parsed).unwrap()).unwrap();
            assert_eq!(roundtrip.general.english_dictionary, english);
            assert_eq!(roundtrip.general.katakana_english_dictionary, katakana);
        }
    }
}

#[test]
fn punctuation_commit_defaults_to_off() {
    let default_config = GeneralConfig::default();
    assert!(!default_config.punctuation_commit);
    assert!(default_config.punctuation_commit_punctuation);
    assert!(default_config.punctuation_commit_exclamation);
    assert!(default_config.punctuation_commit_question);

    let deserialized: GeneralConfig = serde_json::from_str("{}").unwrap();
    assert!(!deserialized.punctuation_commit);
    assert!(deserialized.punctuation_commit_punctuation);
    assert!(deserialized.punctuation_commit_exclamation);
    assert!(deserialized.punctuation_commit_question);
}

#[test]
fn debug_server_log_defaults_to_off() {
    let default_config = DebugConfig::default();
    assert!(!default_config.server_log_enabled);
    assert_eq!(default_config.server_log_level, "warn");
    assert!(default_config.server_crash_trace_enabled);

    let deserialized: DebugConfig = serde_json::from_str("{}").unwrap();
    assert!(!deserialized.server_log_enabled);
    assert_eq!(deserialized.server_log_level, "warn");
    assert!(deserialized.server_crash_trace_enabled);
}

#[test]
fn shortcut_toggles_default_to_expected_values() {
    let default_config = ShortcutConfig::default();
    assert!(default_config.ctrl_space_toggle);
    assert!(default_config.alt_backquote_toggle);
    assert!(!default_config.eisu_toggle);
    assert_eq!(default_config.reconversion_key, ReconversionKey::WinSlash);

    let deserialized: ShortcutConfig = serde_json::from_str("{}").unwrap();
    assert!(deserialized.ctrl_space_toggle);
    assert!(deserialized.alt_backquote_toggle);
    assert!(!deserialized.eisu_toggle);
    assert_eq!(deserialized.reconversion_key, ReconversionKey::WinSlash);
}

#[test]
fn reconversion_key_serializes_as_a_preset() {
    let config = ShortcutConfig {
        reconversion_key: ReconversionKey::WinSlash,
        ..ShortcutConfig::default()
    };

    let serialized = serde_json::to_value(config).unwrap();
    assert_eq!(serialized["reconversion_key"], "win_slash");

    let deserialized: ShortcutConfig = serde_json::from_value(serde_json::json!({
        "reconversion_key": "shift_convert"
    }))
    .unwrap();
    assert_eq!(deserialized.reconversion_key, ReconversionKey::ShiftConvert);
}

#[test]
fn learning_defaults_to_enabled() {
    let default_config = LearningConfig::default();
    assert_eq!(default_config.mode, LearningMode::Enabled);

    let deserialized: LearningConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(deserialized.mode, LearningMode::Enabled);

    let app_config: AppConfig = serde_json::from_str(
        r#"{
            "version": "0.1.2",
            "zenzai": { "enable": false, "profile": "", "backend": "cpu" }
        }"#,
    )
    .unwrap();
    assert_eq!(app_config.learning.mode, LearningMode::Enabled);
}

#[test]
fn new_creates_default_settings_when_file_is_missing() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());

    let result = AppConfig::new_with_recovery().unwrap();
    let config_path = temp.path().join("Azookey").join(SETTINGS_FILENAME);

    assert!(result.recovery.is_none());
    assert_eq!(result.config.version, CONFIG_VERSION);
    assert!(config_path.exists());

    let saved: AppConfig = serde_json::from_str(&fs::read_to_string(config_path).unwrap())
        .expect("saved default config should be valid JSON");
    assert_eq!(saved.version, CONFIG_VERSION);
}

#[test]
fn corrupted_settings_are_backed_up_and_default_settings_are_written() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let config_root = temp.path().join("Azookey");
    fs::create_dir_all(&config_root).unwrap();
    let config_path = config_root.join(SETTINGS_FILENAME);
    fs::write(&config_path, "{not valid json").unwrap();

    let result = AppConfig::new_with_recovery().unwrap();
    let recovery = result
        .recovery
        .expect("broken settings should produce recovery metadata");

    assert_eq!(recovery.original_path, config_path);
    assert!(recovery.backup_path.exists());
    assert!(recovery
        .backup_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("settings.json.broken-"));
    assert_eq!(
        fs::read_to_string(recovery.backup_path).unwrap(),
        "{not valid json"
    );

    let saved: AppConfig = serde_json::from_str(&fs::read_to_string(config_path).unwrap())
        .expect("recreated settings should be valid JSON");
    assert_eq!(saved.version, CONFIG_VERSION);
}

#[test]
fn read_migrates_valid_legacy_config() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let config_root = temp.path().join("Azookey");
    fs::create_dir_all(&config_root).unwrap();
    let config_path = config_root.join(SETTINGS_FILENAME);
    let mut legacy = AppConfig {
        version: "0.1.1".to_string(),
        ..AppConfig::default()
    };
    legacy.general.numpad_input = NumpadInputMode::AlwaysHalf;
    fs::write(&config_path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();

    let migrated = AppConfig::read().unwrap();

    assert_eq!(migrated.version, CONFIG_VERSION);
    assert_eq!(migrated.general.numpad_input, NumpadInputMode::DirectInput);
}

#[test]
fn old_version_fixture_keeps_legacy_migration_and_rewrites_current_version() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let config_root = temp.path().join("Azookey");
    let config_path = write_settings_fixture(&config_root, OLD_SETTINGS_FIXTURE);

    let result = AppConfig::new_with_recovery().unwrap();

    assert_eq!(result.config.version, CONFIG_VERSION);
    assert_eq!(
        result.config.general.numpad_input,
        NumpadInputMode::DirectInput
    );
    let saved: AppConfig = serde_json::from_str(&fs::read_to_string(config_path).unwrap())
        .expect("migrated settings should be valid JSON");
    assert_eq!(saved.version, CONFIG_VERSION);
    assert_eq!(saved.general.numpad_input, NumpadInputMode::DirectInput);
}

#[test]
fn previous_release_fixture_updates_schema_without_reapplying_legacy_migrations() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let config_root = temp.path().join("Azookey");
    let config_path = write_settings_fixture(&config_root, CURRENT_SETTINGS_FIXTURE);

    let result = AppConfig::new_with_recovery().unwrap();

    assert_eq!(CONFIG_VERSION, "0.1.3");
    assert_eq!(result.config.version, CONFIG_VERSION);
    assert!(result.config.zenzai.enable);
    assert_eq!(result.config.zenzai.profile, "current-version-profile");
    assert_eq!(
        result.config.general.numpad_input,
        NumpadInputMode::AlwaysHalf
    );
    assert_eq!(result.config.character_width.groups.number, WidthMode::Full);
    assert!(result
        .config
        .romaji_table
        .rows
        .iter()
        .any(|row| row.input == "~" && row.output == "〜"));
    assert_eq!(
        result.config.shortcuts.reconversion_key,
        ReconversionKey::WinSlash
    );

    let saved_str = fs::read_to_string(config_path).unwrap();
    let saved: AppConfig =
        serde_json::from_str(&saved_str).expect("schema-updated settings should be valid JSON");
    assert_eq!(saved.version, CONFIG_VERSION);
    assert_eq!(saved.general.numpad_input, NumpadInputMode::AlwaysHalf);
    assert_eq!(saved.character_width.groups.number, WidthMode::Full);
    assert!(saved
        .romaji_table
        .rows
        .iter()
        .any(|row| row.input == "~" && row.output == "〜"));
    let saved_json: serde_json::Value = serde_json::from_str(&saved_str).unwrap();
    assert_eq!(saved_json["shortcuts"]["reconversion_key"], "win_slash");
}

#[test]
fn future_version_fixture_is_rejected_without_modifying_the_file() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let config_root = temp.path().join("Azookey");
    let config_path = write_settings_fixture(&config_root, FUTURE_SETTINGS_FIXTURE);
    let original = fs::read(&config_path).unwrap();

    let error = AppConfig::new_with_recovery()
        .expect_err("future-version settings must not be loaded or rewritten");

    assert!(error.to_string().contains("newer than supported"));
    assert_eq!(fs::read(&config_path).unwrap(), original);
    assert_eq!(fs::read_dir(&config_root).unwrap().count(), 1);

    let write_error = AppConfig::default()
        .write()
        .expect_err("direct writes must not overwrite future-version settings");
    assert!(write_error.to_string().contains("newer than supported"));
    assert_eq!(fs::read(config_path).unwrap(), original);
}

#[test]
fn malformed_version_fixture_is_backed_up_before_defaults_are_written() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let config_root = temp.path().join("Azookey");
    let config_path = write_settings_fixture(&config_root, MALFORMED_SETTINGS_FIXTURE);
    let original = fs::read(&config_path).unwrap();

    let result = AppConfig::new_with_recovery().unwrap();
    let recovery = result
        .recovery
        .expect("malformed settings versions should use corrupted-config recovery");

    assert_eq!(fs::read(recovery.backup_path).unwrap(), original);
    let saved: AppConfig = serde_json::from_str(&fs::read_to_string(config_path).unwrap())
        .expect("recreated settings should be valid JSON");
    assert_eq!(saved.version, CONFIG_VERSION);
}

#[test]
fn new_with_recovery_repairs_mojibake_default_romaji_table() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let config_root = temp.path().join("Azookey");
    fs::create_dir_all(&config_root).unwrap();
    let config_path = config_root.join(SETTINGS_FILENAME);
    let mut config = AppConfig::default();
    for row in &mut config.romaji_table.rows {
        row.output = "繝ｼ".to_string();
    }
    fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let result = AppConfig::new_with_recovery().unwrap();

    assert_eq!(
        result
            .config
            .romaji_table
            .rows
            .iter()
            .find(|row| row.input == "-")
            .unwrap()
            .output,
        "ー"
    );
    assert_eq!(
        result
            .config
            .romaji_table
            .rows
            .iter()
            .find(|row| row.input == "a")
            .unwrap()
            .output,
        "あ"
    );

    let saved: AppConfig = serde_json::from_str(&fs::read_to_string(config_path).unwrap())
        .expect("rewritten settings should be valid JSON");
    assert_eq!(
        saved
            .romaji_table
            .rows
            .iter()
            .find(|row| row.input == "a")
            .unwrap()
            .output,
        "あ"
    );
}

#[test]
fn read_keeps_custom_romaji_table_output() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let config_root = temp.path().join("Azookey");
    fs::create_dir_all(&config_root).unwrap();
    let config_path = config_root.join(SETTINGS_FILENAME);
    let mut config = AppConfig::default();
    config.romaji_table.rows[0].output = "custom".to_string();
    fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let loaded = AppConfig::read().unwrap();

    assert_eq!(loaded.romaji_table.rows[0].output, "custom");
}

#[test]
fn new_with_recovery_keeps_loaded_config_when_rewrite_fails() {
    let temp = tempfile::tempdir().unwrap();
    let config_root = temp.path().join("Azookey");
    fs::create_dir_all(&config_root).unwrap();
    let config_path = config_root.join(SETTINGS_FILENAME);
    let mut config = AppConfig::default();
    config.zenzai.enable = true;
    fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let result = AppConfig::new_with_recovery_from_root(&config_root, |_| {
        Err(ConfigError::WriteTemp {
            path: config_root.join("settings.json.tmp-test"),
            source: io::Error::new(io::ErrorKind::PermissionDenied, "test write failure"),
        })
    })
    .unwrap();

    assert!(result.config.zenzai.enable);
    assert!(result.recovery.is_none());
    assert!(matches!(
        result.rewrite_error,
        Some(ConfigError::WriteTemp { .. })
    ));
}

#[test]
fn write_persists_valid_json_without_temp_file_leftover() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let mut config = AppConfig::default();
    config.zenzai.enable = true;

    config.write().unwrap();

    let config_root = temp.path().join("Azookey");
    let saved: AppConfig =
        serde_json::from_str(&fs::read_to_string(config_root.join(SETTINGS_FILENAME)).unwrap())
            .expect("written settings should be valid JSON");
    assert!(saved.zenzai.enable);
    let temp_files = fs::read_dir(config_root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("settings.json.tmp-")
        })
        .count();
    assert_eq!(temp_files, 0);
}

#[cfg(windows)]
#[test]
fn write_reenters_the_cross_process_config_guard() {
    let temp = tempfile::tempdir().unwrap();
    let _appdata = AppDataGuard::set(temp.path());
    let _transaction_guard = ConfigWriteGuard::acquire().unwrap();

    AppConfig::default().write().unwrap();

    assert!(temp.path().join("Azookey").join(SETTINGS_FILENAME).exists());
}

#[test]
fn missing_appdata_returns_config_error() {
    let _appdata = AppDataGuard::unset();

    let error = AppConfig::read().expect_err("APPDATA absence should not panic");

    assert!(matches!(error, ConfigError::MissingAppData));
}

#[test]
fn legacy_and_invalid_zenzai_model_fields_are_normalized_on_load() {
    use super::migration::parse_config;
    let path = Path::new("settings.json");

    // Legacy CPU settings (no model field) -> v3.5-xsmall.
    let cpu_legacy = parse_config(
        path,
        r#"{ "version": "0.1.3", "zenzai": { "enable": true, "profile": "", "backend": "cpu" } }"#,
    )
    .unwrap();
    assert_eq!(cpu_legacy.zenzai.backend, "cpu");
    assert_eq!(cpu_legacy.zenzai.model, crate::zenzai::MODEL_V35_XSMALL);

    // Legacy GPU settings (no model field or empty) -> v3.2-small.
    for backend in ["cuda", "vulkan"] {
        for model_snippet in ["", r#", "model": """#, r#", "model": "v3.5-xsmall""#] {
            let json = format!(
                r#"{{ "version": "0.1.3", "zenzai": {{ "enable": true, "profile": "", "backend": "{backend}"{model_snippet} }} }}"#
            );
            let parsed = parse_config(path, &json).unwrap();
            assert_eq!(parsed.zenzai.backend, backend);
            assert_eq!(parsed.zenzai.model, crate::zenzai::MODEL_V32_SMALL);
        }
    }

    // Explicit CPU + v3.2-small is preserved; empty or unknown CPU model becomes v3.5-xsmall.
    let cpu_v32 = parse_config(
        path,
        r#"{ "version": "0.1.3", "zenzai": { "enable": true, "profile": "", "backend": "cpu", "model": "v3.2-small" } }"#,
    )
    .unwrap();
    assert_eq!(cpu_v32.zenzai.model, crate::zenzai::MODEL_V32_SMALL);

    let cpu_empty = parse_config(
        path,
        r#"{ "version": "0.1.3", "zenzai": { "enable": true, "profile": "", "backend": "cpu", "model": "" } }"#,
    )
    .unwrap();
    assert_eq!(cpu_empty.zenzai.model, crate::zenzai::MODEL_V35_XSMALL);
}

#[test]
fn live_conversion_reading_vertical_adjustment_is_clamped_on_load() {
    use super::{
        migration::parse_config, LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
        LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
    };
    let path = Path::new("settings.json");

    let negative = parse_config(
        path,
        r#"{
            "version": "0.1.3",
            "zenzai": { "enable": false, "profile": "", "backend": "cpu" },
            "general": { "live_conversion_reading_vertical_adjustment": -8 }
        }"#,
    )
    .unwrap();
    assert_eq!(
        negative.general.live_conversion_reading_vertical_adjustment,
        LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN
    );

    let above_max = parse_config(
        path,
        r#"{
            "version": "0.1.3",
            "zenzai": { "enable": false, "profile": "", "backend": "cpu" },
            "general": { "live_conversion_reading_vertical_adjustment": 24 }
        }"#,
    )
    .unwrap();
    assert_eq!(
        above_max
            .general
            .live_conversion_reading_vertical_adjustment,
        LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX
    );

    let in_range = parse_config(
        path,
        r#"{
            "version": "0.1.3",
            "zenzai": { "enable": false, "profile": "", "backend": "cpu" },
            "general": { "live_conversion_reading_vertical_adjustment": 16 }
        }"#,
    )
    .unwrap();
    assert_eq!(
        in_range.general.live_conversion_reading_vertical_adjustment,
        16
    );
}
