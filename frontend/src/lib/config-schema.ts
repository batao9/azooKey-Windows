/**
 * Canonical TypeScript mirror of `crates/shared/src/config/schema.rs`.
 * Cross-layer drift across Rust, Swift, and Frontend is checked by
 * `scripts/validate-config-schema.mjs`.
 */

export const LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN = -12;
export const LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX = 12;
export const LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT = 4;

export type WidthMode = "half" | "full";

export type PunctuationStyle =
    | "touten_kuten"
    | "fullwidth_comma_fullwidth_period"
    | "touten_fullwidth_period"
    | "fullwidth_comma_kuten";

export type SymbolStyle =
    | "corner_bracket_middle_dot"
    | "square_bracket_backslash"
    | "corner_bracket_backslash"
    | "square_bracket_middle_dot";

export type SpaceInputMode = "always_half" | "follow_input_mode";

export type NumpadInputMode = "direct_input" | "always_half" | "follow_input_mode";

export type LearningMode = "enabled" | "read_only" | "disabled";

export type ReconversionKey =
    | "convert"
    | "shift_convert"
    | "space"
    | "win_slash"
    | "disabled";

export type ServerLogLevel = "off" | "error" | "warn" | "info" | "debug";

export interface CharacterWidthGroups {
    alphabet: WidthMode;
    number: WidthMode;
    bracket: WidthMode;
    comma_period: WidthMode;
    middle_dot_corner_bracket: WidthMode;
    quote: WidthMode;
    colon_semicolon: WidthMode;
    hash_group: WidthMode;
    tilde: WidthMode;
    math_symbol: WidthMode;
    question_exclamation: WidthMode;
}

export interface CharacterWidthConfig {
    symbol_fullwidth: Record<string, boolean>;
    groups: CharacterWidthGroups;
}

export interface GeneralConfig {
    jev_conversion: boolean;
    punctuation_style: PunctuationStyle;
    symbol_style: SymbolStyle;
    space_input: SpaceInputMode;
    numpad_input: NumpadInputMode;
    punctuation_commit: boolean;
    punctuation_commit_punctuation: boolean;
    punctuation_commit_exclamation: boolean;
    punctuation_commit_question: boolean;
    show_candidate_window_after_space: boolean;
    show_live_conversion_reading: boolean;
    live_conversion_reading_vertical_adjustment: number;
    experimental_typo_correction: boolean;
    experimental_mixed_input: boolean;
    english_dictionary: boolean;
    katakana_english_dictionary: boolean;
}

export interface RomajiRule {
    input: string;
    output: string;
    next_input: string;
}

export interface RomajiTableConfig {
    rows: RomajiRule[];
}

export interface ZenzaiConfig {
    enable: boolean;
    profile: string;
    backend: string;
    model: string;
}

export interface ShortcutConfig {
    ctrl_space_toggle: boolean;
    alt_backquote_toggle: boolean;
    eisu_toggle: boolean;
    reconversion_key: ReconversionKey;
}

export interface DebugConfig {
    server_log_enabled: boolean;
    server_log_level: ServerLogLevel;
    server_crash_trace_enabled: boolean;
}

export interface UserDictionaryEntry {
    reading: string;
    word: string;
}

export interface UserDictionaryConfig {
    entries: UserDictionaryEntry[];
}

export interface LearningConfig {
    mode: LearningMode;
}

export interface AppConfig {
    version: string;
    debug: DebugConfig;
    zenzai: ZenzaiConfig;
    shortcuts: ShortcutConfig;
    general: GeneralConfig;
    romaji_table: RomajiTableConfig;
    character_width: CharacterWidthConfig;
    user_dictionary: UserDictionaryConfig;
    learning: LearningConfig;
}

export const DEFAULT_GENERAL_CONFIG: GeneralConfig = {
    jev_conversion: false,
    punctuation_style: "touten_kuten",
    symbol_style: "corner_bracket_middle_dot",
    space_input: "always_half",
    numpad_input: "direct_input",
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
};

export const DEFAULT_WIDTH_GROUPS: CharacterWidthGroups = {
    alphabet: "half",
    number: "half",
    bracket: "full",
    comma_period: "full",
    middle_dot_corner_bracket: "full",
    quote: "full",
    colon_semicolon: "full",
    hash_group: "half",
    tilde: "full",
    math_symbol: "full",
    question_exclamation: "full",
};

export const DEFAULT_DEBUG_CONFIG: DebugConfig = {
    server_log_enabled: false,
    server_log_level: "warn",
    server_crash_trace_enabled: true,
};

export const DEFAULT_SHORTCUT_CONFIG: ShortcutConfig = {
    ctrl_space_toggle: true,
    alt_backquote_toggle: true,
    eisu_toggle: false,
    reconversion_key: "win_slash",
};
