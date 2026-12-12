export type DictionaryEntry = { reading: string; word: string };
export type DictionaryRowErrors = Partial<Record<keyof DictionaryEntry, string>>;
export declare const MAX_ENTRIES: number;
export declare const normalizeDictionaryEntries: (value: unknown) => DictionaryEntry[];
export declare const validateDictionaryEntries: (draft: DictionaryEntry[]) => {
    entries: DictionaryEntry[];
    errors: DictionaryRowErrors[];
};
export declare const isDictionaryDirty: (
    draft: DictionaryEntry[],
    persisted: DictionaryEntry[] | null,
) => boolean;
export declare function matchingRows(entries: DictionaryEntry[], query: string): number[];
export declare function previewImport(bytes: Uint8Array, draft: DictionaryEntry[], csv: boolean): {
    additions: DictionaryEntry[];
    duplicates: number;
    invalid: number;
    overflow: number;
    examples: number[];
};
export declare function exportDictionary(entries: DictionaryEntry[], microsoft: boolean): Uint8Array<ArrayBuffer>;
