use super::{
    error::ConfigError,
    schema::{
        default_romaji_rows, default_symbol_fullwidth_map, AppConfig, CharacterWidthGroups,
        NumpadInputMode, RomajiRule, WidthMode, LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
        LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
    },
    CONFIG_VERSION, LEGACY_MIGRATION_TARGET_VERSION,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, io, path::Path};

#[derive(Debug, Deserialize, Serialize, Clone)]
struct LegacyCharacterWidthConfig {
    #[serde(default = "default_symbol_fullwidth_map")]
    symbol_fullwidth: HashMap<String, bool>,
}

fn group_mode_from_legacy(
    symbol_fullwidth: &HashMap<String, bool>,
    keys: &[&str],
    fallback: WidthMode,
) -> WidthMode {
    let mut full = 0;
    let mut half = 0;

    for key in keys {
        if let Some(value) = symbol_fullwidth.get(*key) {
            if *value {
                full += 1;
            } else {
                half += 1;
            }
        }
    }

    if full == 0 && half == 0 {
        fallback
    } else if full >= half {
        WidthMode::Full
    } else {
        WidthMode::Half
    }
}

fn legacy_groups_from_symbol_fullwidth(
    symbol_fullwidth: &HashMap<String, bool>,
) -> CharacterWidthGroups {
    let defaults = CharacterWidthGroups::default();
    CharacterWidthGroups {
        alphabet: defaults.alphabet,
        number: group_mode_from_legacy(
            symbol_fullwidth,
            &["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"],
            defaults.number,
        ),
        bracket: group_mode_from_legacy(
            symbol_fullwidth,
            &["(", ")", "{", "}", "[", "]"],
            defaults.bracket,
        ),
        comma_period: group_mode_from_legacy(symbol_fullwidth, &[",", "."], defaults.comma_period),
        middle_dot_corner_bracket: group_mode_from_legacy(
            symbol_fullwidth,
            &["/", "[", "]"],
            defaults.middle_dot_corner_bracket,
        ),
        quote: group_mode_from_legacy(symbol_fullwidth, &["\"", "'"], defaults.quote),
        colon_semicolon: group_mode_from_legacy(
            symbol_fullwidth,
            &[":", ";"],
            defaults.colon_semicolon,
        ),
        hash_group: group_mode_from_legacy(
            symbol_fullwidth,
            &["#", "%", "&", "@", "$", "^", "_", "|", "`", "\\"],
            defaults.hash_group,
        ),
        tilde: group_mode_from_legacy(symbol_fullwidth, &["~"], defaults.tilde),
        math_symbol: group_mode_from_legacy(
            symbol_fullwidth,
            &["<", ">", "=", "+", "-", "/", "*"],
            defaults.math_symbol,
        ),
        question_exclamation: group_mode_from_legacy(
            symbol_fullwidth,
            &["?", "!"],
            defaults.question_exclamation,
        ),
    }
}

fn is_legacy_removed_default_row(row: &RomajiRule) -> bool {
    matches!(
        (
            row.input.as_str(),
            row.output.as_str(),
            row.next_input.as_str()
        ),
        ("~", "〜", "") | (".", "。", "") | (",", "、", "") | ("[", "「", "") | ("]", "」", "")
    )
}

#[derive(Deserialize)]
struct ConfigVersionHeader {
    version: String,
}

pub(super) struct ConfigVersionComparison {
    pub(super) stored: semver::Version,
    pub(super) ordering: std::cmp::Ordering,
}

pub(super) fn compare_config_version(
    config_path: &Path,
    config_str: &str,
) -> Result<ConfigVersionComparison, ConfigError> {
    let header: ConfigVersionHeader =
        serde_json::from_str(config_str).map_err(|source| ConfigError::Parse {
            path: config_path.to_path_buf(),
            source,
        })?;
    let stored =
        semver::Version::parse(&header.version).map_err(|source| ConfigError::InvalidVersion {
            path: config_path.to_path_buf(),
            version: header.version,
            source,
        })?;
    let current = semver::Version::parse(CONFIG_VERSION)
        .expect("CONFIG_VERSION must be a valid semantic version");

    match stored.cmp_precedence(&current) {
        std::cmp::Ordering::Greater => Err(ConfigError::FutureVersion {
            path: config_path.to_path_buf(),
            stored: stored.to_string(),
            current: current.to_string(),
        }),
        ordering => Ok(ConfigVersionComparison { stored, ordering }),
    }
}

pub(super) fn ensure_existing_config_is_writable(config_path: &Path) -> Result<(), ConfigError> {
    let config_str = match fs::read_to_string(config_path) {
        Ok(config_str) => config_str,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ConfigError::Read {
                path: config_path.to_path_buf(),
                source,
            });
        }
    };
    compare_config_version(config_path, &config_str)?;
    Ok(())
}

pub(super) fn parse_config(config_path: &Path, config_str: &str) -> Result<AppConfig, ConfigError> {
    let version_comparison = compare_config_version(config_path, config_str)?;
    let mut config: AppConfig =
        serde_json::from_str(config_str).map_err(|source| ConfigError::Parse {
            path: config_path.to_path_buf(),
            source,
        })?;
    let legacy_migration_target = semver::Version::parse(LEGACY_MIGRATION_TARGET_VERSION)
        .expect("LEGACY_MIGRATION_TARGET_VERSION must be a valid semantic version");

    if version_comparison
        .stored
        .cmp_precedence(&legacy_migration_target)
        == std::cmp::Ordering::Less
    {
        config.general.numpad_input = match config.general.numpad_input {
            // 旧仕様との互換: always_half(直接入力) -> direct_input
            NumpadInputMode::AlwaysHalf => NumpadInputMode::DirectInput,
            // 旧仕様との互換: follow_input_mode(変換待ち半角) -> always_half
            NumpadInputMode::FollowInputMode => NumpadInputMode::AlwaysHalf,
            NumpadInputMode::DirectInput => NumpadInputMode::DirectInput,
        };

        if let Ok(value) = serde_json::from_str::<serde_json::Value>(config_str) {
            let legacy = value
                .get("character_width")
                .cloned()
                .and_then(|cw| serde_json::from_value::<LegacyCharacterWidthConfig>(cw).ok())
                .unwrap_or(LegacyCharacterWidthConfig {
                    symbol_fullwidth: config.character_width.symbol_fullwidth.clone(),
                });
            let legacy_groups = legacy_groups_from_symbol_fullwidth(&legacy.symbol_fullwidth);

            if config.character_width.groups == legacy_groups {
                config.character_width.groups = CharacterWidthGroups::default();
            }
        }

        config
            .romaji_table
            .rows
            .retain(|row| !is_legacy_removed_default_row(row));
    }

    if version_comparison.ordering == std::cmp::Ordering::Less {
        config.version = CONFIG_VERSION.to_string();
    }

    config.zenzai.model =
        crate::zenzai::effective_model(&config.zenzai.backend, &config.zenzai.model).to_string();
    config.general.live_conversion_reading_vertical_adjustment = config
        .general
        .live_conversion_reading_vertical_adjustment
        .clamp(
            LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
            LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
        );

    repair_mojibake_default_romaji_table(&mut config);

    Ok(config)
}

fn repair_mojibake_default_romaji_table(config: &mut AppConfig) {
    if romaji_table_looks_like_mojibake_default(&config.romaji_table.rows) {
        config.romaji_table.rows = default_romaji_rows();
    }
}

fn romaji_table_looks_like_mojibake_default(rows: &[RomajiRule]) -> bool {
    let default_rows = default_romaji_rows();
    if rows.len() != default_rows.len() {
        return false;
    }

    let matching_keys = rows
        .iter()
        .zip(default_rows.iter())
        .filter(|(row, default_row)| {
            row.input == default_row.input && row.next_input == default_row.next_input
        })
        .count();
    if matching_keys < default_rows.len().saturating_mul(9) / 10 {
        return false;
    }

    let differing_outputs = rows
        .iter()
        .zip(default_rows.iter())
        .filter(|(row, default_row)| row.output != default_row.output)
        .count();
    let mojibake_outputs = rows
        .iter()
        .filter(|row| contains_common_utf8_mojibake_marker(&row.output))
        .count();

    differing_outputs > default_rows.len() / 2 && mojibake_outputs > 10
}

fn contains_common_utf8_mojibake_marker(value: &str) -> bool {
    const MARKERS: [&str; 12] = [
        "繝", "縺", "繧", "窶", "竊", "縲", "荳", "譁", "ã", "Ã", "Â", "â",
    ];
    MARKERS.iter().any(|marker| value.contains(marker))
}
