import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { toast } from "sonner";

import { Button } from "@/components/ui/button";
import {
    AlertDialog, AlertDialogAction, AlertDialogCancel, AlertDialogContent,
    AlertDialogDescription, AlertDialogFooter, AlertDialogHeader,
    AlertDialogTitle, AlertDialogTrigger,
} from "@/components/ui/alert-dialog";
import {
    Select, SelectContent, SelectItem, SelectTrigger, SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { SettingsRow, SettingsSection } from "@/components/settings-section";
import { DefaultImeBanner, DefaultImeSystemSection, useDefaultIme } from "@/components/default-ime-section";
import { DebugSettings } from "@/components/debug-settings";
import { ReadingHeightPreview } from "@/components/reading-height-preview";
import { RomajiEditor, normalizeRomajiRows, type RomajiRow } from "@/components/romaji-editor";
import { Zenzai } from "@/pages/zenzai";
import { getConfigAfterPendingUpdates, saveConfigWithToast } from "@/lib/config";
import {
    DEFAULT_GENERAL_CONFIG,
    DEFAULT_SHORTCUT_CONFIG,
    DEFAULT_WIDTH_GROUPS,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
    type CharacterWidthGroups,
    type GeneralConfig,
    type LearningMode,
    type NumpadInputMode,
    type PunctuationStyle,
    type ReconversionKey,
    type ShortcutConfig,
    type SpaceInputMode,
    type SymbolStyle,
    type WidthMode,
} from "@/lib/config-schema";

const clampLiveConversionReadingVerticalAdjustment = (value: unknown): number => {
    const number = typeof value === "number" ? value
        : typeof value === "string" ? Number.parseInt(value, 10) : Number.NaN;
    return Number.isFinite(number)
        ? Math.min(LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
            Math.max(LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN, Math.round(number)))
        : DEFAULT_GENERAL_CONFIG.live_conversion_reading_vertical_adjustment;
};
const PUNCTUATION_OPTIONS: { value: PunctuationStyle; label: string }[] = [
    { value: "touten_kuten", label: "、。" },
    { value: "fullwidth_comma_fullwidth_period", label: "，．" },
    { value: "touten_fullwidth_period", label: "、．" },
    { value: "fullwidth_comma_kuten", label: "，。" },
];
const SYMBOL_OPTIONS: { value: SymbolStyle; label: string }[] = [
    { value: "corner_bracket_middle_dot", label: "「」・" },
    { value: "square_bracket_backslash", label: "［］／" },
    { value: "corner_bracket_backslash", label: "「」／" },
    { value: "square_bracket_middle_dot", label: "［］・" },
];
const SPACE_OPTIONS: { value: SpaceInputMode; label: string }[] = [
    { value: "always_half", label: "常に半角" },
    { value: "follow_input_mode", label: "入力モードに従う" },
];
const NUMPAD_OPTIONS: { value: NumpadInputMode; label: string }[] = [
    { value: "direct_input", label: "直接入力" },
    { value: "always_half", label: "常に半角" },
    { value: "follow_input_mode", label: "入力モードに従う" },
];
const RECONVERSION_KEY_OPTIONS: { value: ReconversionKey; label: string }[] = [
    { value: "convert", label: "変換" },
    { value: "shift_convert", label: "Shift + 変換" },
    { value: "space", label: "Space" },
    { value: "win_slash", label: "Win + /" },
    { value: "disabled", label: "無効" },
];
const normalizeReconversionKey = (value: unknown): ReconversionKey =>
    RECONVERSION_KEY_OPTIONS.some((option) => option.value === value)
        ? value as ReconversionKey : "win_slash";
const LEARNING_MODE_OPTIONS: { value: LearningMode; label: string }[] = [
    { value: "enabled", label: "学習して履歴を使う" },
    { value: "read_only", label: "既存の履歴のみ使う" },
    { value: "disabled", label: "学習も履歴の使用もしない" },
];
const WIDTH_OPTIONS = [
    { value: "half", label: "半角" },
    { value: "full", label: "全角" },
];
const WIDTH_ROWS: { key: keyof CharacterWidthGroups; label: string }[] = [
    { key: "number", label: "数字" },
    { key: "bracket", label: "() {} []" },
    { key: "comma_period", label: "、。" },
    { key: "middle_dot_corner_bracket", label: "･ ｢｣" },
    { key: "quote", label: "\" '" },
    { key: "colon_semicolon", label: ": ;" },
    { key: "hash_group", label: "# % & @ $ ^ _ | ` \\" },
    { key: "tilde", label: "~" },
    { key: "math_symbol", label: "< > = + - / *" },
    { key: "question_exclamation", label: "? !" },
];
const normalizeGeneralConfig = (value?: Partial<GeneralConfig> & Record<string, unknown>): GeneralConfig => {
    const next = { ...DEFAULT_GENERAL_CONFIG };
    for (const key of Object.keys(next) as (keyof GeneralConfig)[]) {
        if (typeof value?.[key] === typeof next[key]) {
            Object.assign(next, { [key]: value![key] });
        }
    }
    if ((next.space_input as string) === "always_full") next.space_input = "follow_input_mode";
    if (!["direct_input", "always_half", "follow_input_mode"].includes(next.numpad_input)) {
        next.numpad_input = DEFAULT_GENERAL_CONFIG.numpad_input;
    }
    next.live_conversion_reading_vertical_adjustment =
        clampLiveConversionReadingVerticalAdjustment(value?.live_conversion_reading_vertical_adjustment);
    return next;
};
const normalizeLearningMode = (value: unknown): LearningMode =>
    value === "enabled" || value === "read_only" || value === "disabled" ? value : "enabled";
const normalizeWidthGroups = (value?: Partial<CharacterWidthGroups> & Record<string, unknown>): CharacterWidthGroups => {
    const next = { ...DEFAULT_WIDTH_GROUPS };
    for (const key of Object.keys(next) as (keyof CharacterWidthGroups)[]) {
        if (value?.[key] === "half" || value?.[key] === "full") next[key] = value[key];
    }
    return next;
};

export const General = ({ page }: { page: "general" | "input" | "conversion" | "keys" | "advanced" }) => {
    const defaultIme = useDefaultIme(page === "general");
    const [shortcutValue, setShortcutValue] = useState({
        ctrlSpaceToggle: true, altBackquoteToggle: true, eisuToggle: false,
        reconversionKey: "win_slash" as ReconversionKey,
    });
    const [generalValue, setGeneralValue] = useState(DEFAULT_GENERAL_CONFIG);
    const [dictionarySaving, setDictionarySaving] = useState(false);
    const [widthGroups, setWidthGroups] = useState(DEFAULT_WIDTH_GROUPS);
    const [learningMode, setLearningMode] = useState<LearningMode>("enabled");
    const [romajiRows, setRomajiRows] = useState<RomajiRow[]>([]);
    const [loadState, setLoadState] = useState<"loading" | "ready" | "error">("loading");
    const [loadAttempt, setLoadAttempt] = useState(0);
    const mountedRef = useRef(true);
    const liveConversionReadingAdjustmentSaveRef = useRef<{
        inFlightCount: number;
        draftRevision: number;
        savedRevision: number;
        lastSavedValue: number | null;
    }>({
        inFlightCount: 0,
        draftRevision: 0,
        savedRevision: 0,
        lastSavedValue: null,
    });

    useEffect(() => {
        mountedRef.current = true;
        return () => { mountedRef.current = false; };
    }, []);

    useEffect(() => {
        let cancelled = false;
        setLoadState("loading");
        getConfigAfterPendingUpdates().then((data) => {
            if (cancelled) return;
            const shortcuts = data.shortcuts ?? DEFAULT_SHORTCUT_CONFIG;
            setShortcutValue({
                ctrlSpaceToggle: shortcuts.ctrl_space_toggle ?? true,
                altBackquoteToggle: shortcuts.alt_backquote_toggle ?? true,
                eisuToggle: shortcuts.eisu_toggle ?? false,
                reconversionKey: normalizeReconversionKey(shortcuts.reconversion_key),
            });
            const normalizedGeneral = normalizeGeneralConfig(data.general as Partial<GeneralConfig> & Record<string, unknown>);
            setGeneralValue(normalizedGeneral);
            const saveState = liveConversionReadingAdjustmentSaveRef.current;
            saveState.lastSavedValue = normalizedGeneral.live_conversion_reading_vertical_adjustment;
            saveState.savedRevision = saveState.draftRevision;
            setLearningMode(normalizeLearningMode(data.learning?.mode));
            setWidthGroups(normalizeWidthGroups(data.character_width?.groups as Partial<CharacterWidthGroups> & Record<string, unknown>));
            setRomajiRows(normalizeRomajiRows(data.romaji_table?.rows));
            setLoadState("ready");
        }).catch(() => { if (!cancelled) setLoadState("error"); });
        return () => { cancelled = true; };
    }, [page, loadAttempt]);

    const updateGeneralConfig = async <K extends keyof GeneralConfig>(key: K, nextValue: GeneralConfig[K]) => {
        const startRevision = liveConversionReadingAdjustmentSaveRef.current.draftRevision;
        const data = await saveConfigWithToast((config) => {
            config.general = config.general ?? { ...DEFAULT_GENERAL_CONFIG };
            config.general[key] = nextValue;
        });
        if (data && mountedRef.current) {
            const normalizedGeneral = normalizeGeneralConfig(data.general as Partial<GeneralConfig> & Record<string, unknown>);
            const saveState = liveConversionReadingAdjustmentSaveRef.current;
            saveState.lastSavedValue = normalizedGeneral.live_conversion_reading_vertical_adjustment;
            setGeneralValue((current) => {
                if (
                    saveState.inFlightCount > 0
                    || saveState.draftRevision !== startRevision
                    || saveState.draftRevision !== saveState.savedRevision
                ) {
                    return {
                        ...normalizedGeneral,
                        live_conversion_reading_vertical_adjustment:
                            current.live_conversion_reading_vertical_adjustment,
                    };
                }
                return normalizedGeneral;
            });
        }
    };
    const updateDictionaryConfig = async (key: "english_dictionary" | "katakana_english_dictionary", value: boolean) => {
        if (dictionarySaving) return;
        setDictionarySaving(true);
        try { await updateGeneralConfig(key, value); }
        finally { setDictionarySaving(false); }
    };
    const updateShortcut = async <K extends keyof ShortcutConfig>(key: K, nextValue: ShortcutConfig[K]) => {
        const data = await saveConfigWithToast((config) => {
            config.shortcuts = config.shortcuts ?? { ...DEFAULT_SHORTCUT_CONFIG };
            config.shortcuts[key] = nextValue;
        });
        if (data) {
            setShortcutValue({
                ctrlSpaceToggle: data.shortcuts.ctrl_space_toggle,
                altBackquoteToggle: data.shortcuts.alt_backquote_toggle,
                eisuToggle: data.shortcuts.eisu_toggle,
                reconversionKey: normalizeReconversionKey(data.shortcuts.reconversion_key),
            });
        }
    };
    const updateWidthGroup = async (key: keyof CharacterWidthGroups, nextValue: WidthMode) => {
        const data = await saveConfigWithToast((config) => {
            config.character_width = config.character_width ?? {
                symbol_fullwidth: {},
                groups: { ...DEFAULT_WIDTH_GROUPS },
            };
            config.character_width.groups = config.character_width.groups ?? { ...DEFAULT_WIDTH_GROUPS };
            config.character_width.groups[key] = nextValue;
        });
        if (data) setWidthGroups(normalizeWidthGroups(data.character_width?.groups as Partial<CharacterWidthGroups> & Record<string, unknown>));
    };
    const updateLearningMode = async (nextValue: LearningMode) => {
        const data = await saveConfigWithToast((config) => {
            config.learning = config.learning ?? { mode: "enabled" };
            config.learning.mode = nextValue;
        });
        if (data) setLearningMode(normalizeLearningMode(data.learning?.mode));
    };
    const resetLearningHistory = async () => {
        try {
            const result = await invoke<{ reset: boolean; server_applied: boolean; message?: string | null }>("reset_learning_history");
            if (result.reset && result.server_applied) toast("学習履歴を削除しました");
            else toast("学習履歴を削除できませんでした", { description: result.message ?? undefined });
        } catch (error) {
            toast("学習履歴を削除できませんでした", { description: String(error) });
        }
    };
    const updateLiveConversionReadingVerticalAdjustment = (nextValue: number) => {
        const clamped = clampLiveConversionReadingVerticalAdjustment(nextValue);
        const saveState = liveConversionReadingAdjustmentSaveRef.current;
        if (saveState.inFlightCount === 0 && saveState.lastSavedValue === clamped) {
            saveState.savedRevision = saveState.draftRevision;
            return;
        }
        const targetRevision = saveState.draftRevision;
        saveState.inFlightCount += 1;
        // Enqueue directly on the global serialized config queue so a remounted page
        // calling getConfigAfterPendingUpdates() always observes this write in order.
        void saveConfigWithToast((config) => {
            config.general = config.general ?? { ...DEFAULT_GENERAL_CONFIG };
            config.general.live_conversion_reading_vertical_adjustment = clamped;
        }).then((data) => {
            saveState.inFlightCount = Math.max(0, saveState.inFlightCount - 1);
            if (data) {
                const normalizedGeneral = normalizeGeneralConfig(data.general as Partial<GeneralConfig> & Record<string, unknown>);
                saveState.lastSavedValue = normalizedGeneral.live_conversion_reading_vertical_adjustment;
                if (mountedRef.current && saveState.inFlightCount === 0 && saveState.draftRevision === targetRevision) {
                    saveState.savedRevision = targetRevision;
                    setGeneralValue(normalizedGeneral);
                }
            } else if (
                mountedRef.current
                && saveState.inFlightCount === 0
                && saveState.draftRevision === targetRevision
                && saveState.lastSavedValue !== null
            ) {
                const restoredValue = saveState.lastSavedValue;
                saveState.savedRevision = targetRevision;
                setGeneralValue((current) => ({
                    ...current,
                    live_conversion_reading_vertical_adjustment: restoredValue,
                }));
            }
        });
    };

    if (loadState !== "ready") return (
        <div className="settings-content" role="status">
            <p className={loadState === "error" ? "text-sm text-destructive" : "settings-description"}>
                {loadState === "error" ? "設定を読み込めませんでした。" : "設定を読み込んでいます…"}
            </p>
            {loadState === "error" && <Button variant="outline" onClick={() => setLoadAttempt((attempt) => attempt + 1)}>再試行</Button>}
        </div>
    );

    return (
        <div className="settings-content">
            {page === "general" && <>
                <DefaultImeBanner ime={defaultIme} />
                <Zenzai />
                <SettingsSection title="候補と読みの表示">
                    <SettingsRow label="Space / Tab まで候補を非表示" htmlFor="candidate-delay">
                        <Switch id="candidate-delay" checked={generalValue.show_candidate_window_after_space} onCheckedChange={(value) => void updateGeneralConfig("show_candidate_window_after_space", value)} />
                    </SettingsRow>
                    <SettingsRow label="ライブ変換中の読みを表示" htmlFor="live-reading">
                        <Switch id="live-reading" checked={generalValue.show_live_conversion_reading} onCheckedChange={(value) => void updateGeneralConfig("show_live_conversion_reading", value)} />
                    </SettingsRow>
                    {generalValue.show_live_conversion_reading && <div className="settings-subgroup">
                        <SettingsRow label="読み表示の高さ" description="スライダーを動かしながら実際の表示位置を確認できます。" htmlFor="reading-height">
                            <div data-reading-height-control="" className="w-full space-y-2.5">
                                <ReadingHeightPreview value={generalValue.live_conversion_reading_vertical_adjustment} />
                                <div data-testid="reading-height-slider-row" className="flex min-h-6 items-center gap-2 text-xs">
                                    <span className="shrink-0 text-muted-foreground">下</span>
                                    <input id="reading-height" type="range" min={LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN} max={LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX} step={1}
                                        value={generalValue.live_conversion_reading_vertical_adjustment} className="min-w-0 w-full accent-primary"
                                        aria-valuetext={`${generalValue.live_conversion_reading_vertical_adjustment}px`}
                                        onChange={(event) => {
                                            const nextValue = clampLiveConversionReadingVerticalAdjustment(event.currentTarget.value);
                                            liveConversionReadingAdjustmentSaveRef.current.draftRevision += 1;
                                            setGeneralValue((current) => ({ ...current, live_conversion_reading_vertical_adjustment: nextValue }));
                                        }}
                                        onPointerUp={(event) => updateLiveConversionReadingVerticalAdjustment(event.currentTarget.valueAsNumber)}
                                        onKeyUp={(event) => {
                                            if (["ArrowDown", "ArrowLeft", "ArrowRight", "ArrowUp", "End", "Home", "PageDown", "PageUp"].includes(event.key)) {
                                                updateLiveConversionReadingVerticalAdjustment(event.currentTarget.valueAsNumber);
                                            }
                                        }}
                                        onBlur={(event) => updateLiveConversionReadingVerticalAdjustment(event.currentTarget.valueAsNumber)} />
                                    <span className="shrink-0 text-muted-foreground">上</span>
                                    <span className="w-11 shrink-0 text-right font-medium tabular-nums">
                                        {generalValue.live_conversion_reading_vertical_adjustment > 0 ? "+" : ""}
                                        {generalValue.live_conversion_reading_vertical_adjustment}px
                                    </span>
                                    <Button
                                        type="button"
                                        size="sm"
                                        variant="ghost"
                                        className="h-6 shrink-0 px-2 text-xs"
                                        disabled={generalValue.live_conversion_reading_vertical_adjustment === DEFAULT_GENERAL_CONFIG.live_conversion_reading_vertical_adjustment}
                                        onClick={() => {
                                            const defaultValue = DEFAULT_GENERAL_CONFIG.live_conversion_reading_vertical_adjustment;
                                            liveConversionReadingAdjustmentSaveRef.current.draftRevision += 1;
                                            setGeneralValue((current) => ({ ...current, live_conversion_reading_vertical_adjustment: defaultValue }));
                                            updateLiveConversionReadingVerticalAdjustment(defaultValue);
                                        }}
                                    >
                                        既定に戻す
                                    </Button>
                                </div>
                            </div>
                        </SettingsRow>
                    </div>}
                </SettingsSection>
                <SettingsSection title="確定">
                    <SettingsRow label="記号入力で変換を確定" htmlFor="punctuation-commit">
                        <Switch id="punctuation-commit" checked={generalValue.punctuation_commit} onCheckedChange={(value) => void updateGeneralConfig("punctuation_commit", value)} />
                    </SettingsRow>
                    {generalValue.punctuation_commit && <div className="settings-subgroup">
                        {([
                            ["punctuation_commit_punctuation", "句読点"],
                            ["punctuation_commit_exclamation", "！"],
                            ["punctuation_commit_question", "？"],
                        ] as const).map(([key, label]) => (
                            <SettingsRow key={key} label={label} htmlFor={key}>
                                <Switch id={key} checked={generalValue[key]} onCheckedChange={(value) => void updateGeneralConfig(key, value)} />
                            </SettingsRow>
                        ))}
                    </div>}
                </SettingsSection>
                <DefaultImeSystemSection ime={defaultIme} />
            </>}
            {page === "input" && <>
                <SettingsSection title="文字の入力">
                    {([
                        {
                            key: "punctuation_style" as const,
                            label: "句読点",
                            options: PUNCTUATION_OPTIONS,
                            onChange: (value: string) => void updateGeneralConfig("punctuation_style", value as PunctuationStyle),
                        },
                        {
                            key: "symbol_style" as const,
                            label: "記号",
                            options: SYMBOL_OPTIONS,
                            onChange: (value: string) => void updateGeneralConfig("symbol_style", value as SymbolStyle),
                        },
                        {
                            key: "space_input" as const,
                            label: "スペース",
                            options: SPACE_OPTIONS,
                            onChange: (value: string) => void updateGeneralConfig("space_input", value as SpaceInputMode),
                        },
                        {
                            key: "numpad_input" as const,
                            label: "テンキー",
                            options: NUMPAD_OPTIONS,
                            onChange: (value: string) => void updateGeneralConfig("numpad_input", value as NumpadInputMode),
                        },
                    ]).map(({ key, label, options, onChange }) => (
                        <SettingsRow key={key} label={label} htmlFor={key}>
                            <Select value={generalValue[key]} onValueChange={onChange}>
                                <SelectTrigger id={key}><SelectValue /></SelectTrigger>
                                <SelectContent>{options.map((option) => <SelectItem key={option.value} value={option.value}>{option.label}</SelectItem>)}</SelectContent>
                            </Select>
                        </SettingsRow>
                    ))}
                </SettingsSection>
                <SettingsSection title="半角・全角">
                    {WIDTH_ROWS.map(({ key, label }) => (
                        <SettingsRow key={key} label={label} htmlFor={`width-${key}`}>
                            <Select value={widthGroups[key]} onValueChange={(value: WidthMode) => void updateWidthGroup(key, value)}>
                                <SelectTrigger id={`width-${key}`}><SelectValue /></SelectTrigger>
                                <SelectContent>{WIDTH_OPTIONS.map((option) => <SelectItem key={option.value} value={option.value}>{option.label}</SelectItem>)}</SelectContent>
                            </Select>
                        </SettingsRow>
                    ))}
                </SettingsSection>
            </>}
            {page === "conversion" && <>
                <SettingsSection title="組み込み辞書">
                    <SettingsRow label="英単語辞書" htmlFor="english-dictionary">
                        <Switch id="english-dictionary" disabled={dictionarySaving} checked={generalValue.english_dictionary} onCheckedChange={(value) => void updateDictionaryConfig("english_dictionary", value)} />
                    </SettingsRow>
                    <SettingsRow label="カタカナ英語辞書" htmlFor="katakana-english-dictionary">
                        <Switch id="katakana-english-dictionary" disabled={dictionarySaving} checked={generalValue.katakana_english_dictionary} onCheckedChange={(value) => void updateDictionaryConfig("katakana_english_dictionary", value)} />
                    </SettingsRow>
                </SettingsSection>
                <SettingsSection title="変換学習">
                    <SettingsRow label="学習と履歴の使用" htmlFor="learning-mode">
                        <Select value={learningMode} onValueChange={(value: LearningMode) => void updateLearningMode(value)}>
                            <SelectTrigger id="learning-mode"><SelectValue /></SelectTrigger>
                            <SelectContent>{LEARNING_MODE_OPTIONS.map((option) => <SelectItem key={option.value} value={option.value}>{option.label}</SelectItem>)}</SelectContent>
                        </Select>
                    </SettingsRow>
                    <SettingsRow label="学習履歴">
                        <AlertDialog>
                            <AlertDialogTrigger asChild><Button variant="outline">履歴を削除</Button></AlertDialogTrigger>
                            <AlertDialogContent>
                                <AlertDialogHeader>
                                    <AlertDialogTitle>学習履歴を削除しますか？</AlertDialogTitle>
                                    <AlertDialogDescription>これまでの変換学習データを削除します。この操作は取り消せません。</AlertDialogDescription>
                                </AlertDialogHeader>
                                <AlertDialogFooter>
                                    <AlertDialogCancel>キャンセル</AlertDialogCancel>
                                    <AlertDialogAction onClick={() => void resetLearningHistory()}>削除</AlertDialogAction>
                                </AlertDialogFooter>
                            </AlertDialogContent>
                        </AlertDialog>
                    </SettingsRow>
                </SettingsSection>
            </>}
            {page === "keys" && <>
                <SettingsSection title="英数・かな切り替え">
                    {([
                        ["ctrl_space_toggle", "ctrlSpaceToggle", "Ctrl + Space"],
                        ["alt_backquote_toggle", "altBackquoteToggle", "Alt + `"],
                        ["eisu_toggle", "eisuToggle", "英数 (CapsLock)"],
                    ] as const).map(([key, stateKey, label]) => (
                        <SettingsRow key={key} label={label} htmlFor={key}>
                            <Switch id={key} checked={shortcutValue[stateKey]} onCheckedChange={(value) => void updateShortcut(key, value)} />
                        </SettingsRow>
                    ))}
                </SettingsSection>
                <SettingsSection title="再変換">
                    <SettingsRow label="再変換キー" htmlFor="reconversion-key">
                        <Select value={shortcutValue.reconversionKey} onValueChange={(value: ReconversionKey) => void updateShortcut("reconversion_key", value)}>
                            <SelectTrigger id="reconversion-key"><SelectValue /></SelectTrigger>
                            <SelectContent>{RECONVERSION_KEY_OPTIONS.map((option) => <SelectItem key={option.value} value={option.value}>{option.label}</SelectItem>)}</SelectContent>
                        </Select>
                    </SettingsRow>
                </SettingsSection>
                <SettingsSection title="ローマ字入力">
                    <SettingsRow label="ローマ字テーブル" description={`${romajiRows.length} 件`}>
                        <RomajiEditor rows={romajiRows} onSaved={setRomajiRows} />
                    </SettingsRow>
                </SettingsSection>
            </>}
            {page === "advanced" && <>
                <SettingsSection title="実験的機能">
                    <SettingsRow label="英単語の混在変換" description="google・github などの英単語を、日本語入力中も英字のまま残します。" htmlFor="mixed-input">
                        <Switch id="mixed-input" checked={generalValue.experimental_mixed_input} onCheckedChange={(value) => void updateGeneralConfig("experimental_mixed_input", value)} />
                    </SettingsRow>
                    <SettingsRow label="誤入力の補正" description="意図しない変換結果になる場合があります。" htmlFor="typo-correction">
                        <Switch id="typo-correction" checked={generalValue.experimental_typo_correction} onCheckedChange={(value) => void updateGeneralConfig("experimental_typo_correction", value)} />
                    </SettingsRow>
                </SettingsSection>
                <DebugSettings />
            </>}
        </div>
    );
};
