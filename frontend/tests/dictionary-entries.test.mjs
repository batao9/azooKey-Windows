import test from "node:test";
import assert from "node:assert/strict";
import {
    MAX_ENTRIES, previewImport, exportDictionary, matchingRows,
    normalizeDictionaryEntries,
    validateDictionaryEntries,
    isDictionaryDirty,
} from "../src/lib/dictionary-entries.js";

const entry = (reading = "よみ", word = "単語") => ({ reading, word });

test("validation trims both fields and identifies the first offending field", () => {
    const draft = [entry(" よみ ", " 単語 "), entry(" \t", "語"), entry("ことば", "　")];
    const { entries, errors } = validateDictionaryEntries(draft);
    assert.deepEqual(entries[0], entry());
    assert.equal(errors.findIndex((error) => error.reading || error.word), 1);
    assert.ok(errors[1].reading);
    assert.equal(errors[1].word, undefined);
    assert.ok(errors[2].word);
    assert.equal(errors[2].reading, undefined);
    assert.equal(draft[0].reading, " よみ ", "validation must not mutate the draft");
});

test("duplicates are checked after trimming, but different words and tuple boundaries are valid", () => {
    const { errors } = validateDictionaryEntries([
        entry(), entry(" よみ ", "単語　"), entry("よみ", "別の単語"),
        entry("a\u0000b", "c"), entry("a", "b\u0000c"),
    ]);
    assert.deepEqual(errors[0], {});
    assert.ok(errors[1].reading);
    assert.ok(errors[1].word);
    assert.deepEqual(errors[2], {});
    assert.ok(errors[3].reading && errors[4].word);
});

test("the entry limit and an empty dictionary are valid; the first excess row has an inline error", () => {
    const draft = Array.from({ length: MAX_ENTRIES }, (_, index) => entry(`よみ${index}`));
    assert.ok(validateDictionaryEntries(draft).errors.every((error) => !error.reading && !error.word));
    const { errors } = validateDictionaryEntries([...draft, entry("追加")]);
    assert.equal(errors.findIndex((error) => error.reading || error.word), MAX_ENTRIES);
    assert.ok(errors[MAX_ENTRIES].reading.includes(String(MAX_ENTRIES)));
    assert.deepEqual(validateDictionaryEntries([]), { entries: [], errors: [] });
});

test("dirty comparison tracks raw drafts, additions, deletions, reordering, and reversions", () => {
    const persisted = [entry(), entry("べつ", "別")];
    assert.equal(isDictionaryDirty([], null), false, "a failed or pending load is not an editable draft");
    assert.equal(isDictionaryDirty(structuredClone(persisted), persisted), false);
    assert.equal(isDictionaryDirty([entry(" よみ "), persisted[1]], persisted), true);
    assert.equal(isDictionaryDirty([entry("よみ", "変更"), persisted[1]], persisted), true);
    assert.equal(isDictionaryDirty([...persisted, entry("", "")], persisted), true);
    assert.equal(isDictionaryDirty(persisted.slice(1), persisted), true);
    assert.equal(isDictionaryDirty([...persisted].reverse(), persisted), true);
    assert.equal(isDictionaryDirty(persisted, persisted), false, "reverting clears dirty state");
    assert.equal(isDictionaryDirty([], []), false);
});

test("a draft stays dirty against the old snapshot until the trimmed saved entries become the baseline", () => {
    const persisted = [entry()];
    const draft = [entry(" ついか ", " 追加 ")];
    const validated = validateDictionaryEntries(draft).entries;
    assert.equal(isDictionaryDirty(draft, persisted), true);
    assert.equal(isDictionaryDirty(validated, persisted), true);
    assert.deepEqual(persisted, [entry()], "validation cannot advance the successful snapshot");
    assert.equal(isDictionaryDirty(validated, structuredClone(validated)), false);
});

test("load normalization accepts missing dictionaries and filters malformed rows without trimming drafts", () => {
    assert.deepEqual(normalizeDictionaryEntries(undefined), []);
    assert.deepEqual(normalizeDictionaryEntries({ entries: [] }), []);
    assert.deepEqual(normalizeDictionaryEntries([null, {}, { reading: 1, word: "x" }, entry(" よみ ")]), [entry(" よみ ")]);
});

const bytes = (s) => new TextEncoder().encode(s);

test("MS-IME and Google TSV exports round-trip the entire dictionary including non-BMP words", () => {
    const draft = Array.from({ length: MAX_ENTRIES }, (_, i) => entry("よみ" + i, "𠮷😀" + i));
    for (const ms of [true, false]) {
        const data = exportDictionary(draft, ms);
        const text = new TextDecoder(ms ? "utf-16le" : "utf-8").decode(data);
        assert.ok(text.includes("よみ50\t𠮷😀50\t名詞\t\r\n"));
        assert.equal(text.startsWith("!Microsoft IME"), ms);
        assert.deepEqual(previewImport(data, [], false).additions, draft);
    }
});

test("preview preserves existing edits, counts normalized duplicates, bad rows and overflow", () => {
    const draft = Array.from({ length: MAX_ENTRIES - 1 }, (_, i) => entry("よみ" + i));
    const data = bytes("!Microsoft IME Dictionary Tool\r\n!Format:WORDLIST\r\nヨミ0\t単語\t名詞\t注釈\r\n あ \t 亜 \nあ\t亜\n不正\n\t空\nい\t伊");
    assert.deepEqual(previewImport(data, draft, false), {
        additions: [entry("あ", "亜")], duplicates: 2, invalid: 2, examples: [6, 7], overflow: 1,
    });
    assert.equal(draft.length, MAX_ENTRIES - 1);
    assert.ok(validateDictionaryEntries([entry(), entry("ヨミ")]).errors[1].word);
});

test("CSV import handles quoted commas, escaped quotes, bad quoting and headers", () => {
    const result = previewImport(bytes('読み,単語,品詞\nかな,"a,""b""",名詞\n"未完,列\nあ,い,う,え,お'), [], true);
    assert.deepEqual(result.additions, [entry("かな", 'a,"b"')]);
    assert.equal(result.invalid, 2);
});

test("Shift JIS and BOMs are supported and malformed UTF-16 is rejected", () => {
    assert.deepEqual(previewImport(Uint8Array.of(0x82, 0xa0, 9, 0x88, 0x9f), [], false).additions, [entry("あ", "亜")]);
    assert.throws(() => previewImport(Uint8Array.of(0xff, 0xfe, 0), [], false));
});

test("filter returns original indices for kana and case-insensitive word matches", () => {
    const list = [entry(), entry("カナ", "OpenAI"), entry("かな", "別")];
    assert.deepEqual(matchingRows(list, "かな"), [1, 2]);
    assert.deepEqual(matchingRows(list, "openai"), [1]);
});
