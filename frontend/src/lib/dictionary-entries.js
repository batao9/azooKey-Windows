export const MAX_ENTRIES = 1000;

const kana = (value) => value.normalize("NFC").replace(/[ぁ-ゖゝゞ]/g,
    (c) => String.fromCharCode(c.charCodeAt(0) + 0x60));
const entryKey = (reading, word) => JSON.stringify([kana(reading), word.normalize("NFC")]);
const invalidField = (value) => /[\u0000-\u001f\u007f]/.test(value);

export const normalizeDictionaryEntries = (value) =>
    Array.isArray(value)
        ? value
              .filter((entry) => entry && typeof entry.reading === "string" && typeof entry.word === "string")
              .map(({ reading, word }) => ({ reading, word }))
        : [];

export const validateDictionaryEntries = (draft) => {
    const entries = draft.map(({ reading, word }) => ({
        reading: reading.trim(),
        word: word.trim(),
    }));
    const seen = new Set();
    const errors = entries.map(({ reading, word }, index) => {
        const error = {};
        if (!reading) error.reading = "読みを入力してください";
        if (!word) error.word = "単語を入力してください";
        if (invalidField(reading)) error.reading = "読みから制御文字を削除してください";
        if (invalidField(word)) error.word = "単語から制御文字を削除してください";
        const key = entryKey(reading, word);
        if (reading && word && seen.has(key)) {
            error.reading = error.word = "同じ読み・単語の組み合わせが重複しています";
        }
        seen.add(key);
        if (index >= MAX_ENTRIES) error.reading = `最大 ${MAX_ENTRIES} 件までです。行を削除してください`;
        return error;
    });
    return { entries, errors };
};

export const isDictionaryDirty = (draft, persisted) =>
    persisted !== null &&
    (draft.length !== persisted.length ||
        draft.some((entry, index) =>
            entry.reading !== persisted[index].reading || entry.word !== persisted[index].word));

export function matchingRows(entries, query) {
    const needle = kana(query.trim()).toLowerCase();
    return entries.flatMap(({ reading, word }, i) =>
        !needle || [reading, word].some((value) => kana(value).toLowerCase().includes(needle)) ? [i] : []);
}

function decodeDictionary(bytes) {
    if (bytes[0] === 0xff && bytes[1] === 0xfe) return new TextDecoder("utf-16le", { fatal: true }).decode(bytes);
    if (bytes[0] === 0xfe && bytes[1] === 0xff) return new TextDecoder("utf-16be", { fatal: true }).decode(bytes);
    try {
        return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    } catch {
        return new TextDecoder("shift_jis", { fatal: true }).decode(bytes);
    }
}

// One dictionary entry per line. Quoted CSV fields may contain commas and doubled quotes.
function csvFields(line) {
    const fields = [];
    const field = /(?:^|,)("(?:""|[^"])*"|[^",]*)(?=,|$)/y;
    while (fields.length < 5) {
        const match = field.exec(line);
        if (!match) return [];
        const value = match[1];
        fields.push(value.startsWith('"') ? value.slice(1, -1).replaceAll('""', '"') : value);
        if (field.lastIndex === line.length) return fields;
        if (field.lastIndex === 0) return [];
    }
    return [];
}

export function previewImport(bytes, draft, csv) {
    const seen = new Set(draft.map(({ reading, word }) => entryKey(reading.trim(), word.trim())));
    const result = { additions: [], duplicates: 0, invalid: 0, overflow: 0, examples: [] };
    const lines = decodeDictionary(bytes).split(/\r\n?|\n/);
    let first = true;
    for (const [index, line] of lines.entries()) {
        if (!line.trim() || (!line.includes("\t") && /^[!#]/.test(line) && !csv)) continue;
        const fields = csv ? csvFields(line) : line.split("\t", 5);
        const [reading, word] = fields.map((field) => field.trim());
        const header = first && csv && ((reading === "読み" && word === "単語") || (reading === "reading" && word === "word"));
        first = false;
        if (header) continue;
        if (fields.length > 4 || !reading || !word || invalidField(reading) || invalidField(word)) {
            result.invalid++;
            if (result.examples.length < 3) result.examples.push(index + 1);
            continue;
        }
        const key = entryKey(reading, word);
        if (seen.has(key)) {
            result.duplicates++;
            continue;
        }
        seen.add(key);
        if (draft.length + result.additions.length >= MAX_ENTRIES) result.overflow++;
        else result.additions.push({ reading, word });
    }
    return result;
}

export function exportDictionary(entries, microsoft) {
    const lines = entries.map(({ reading, word }) => [reading, word, "名詞", ""].join("\t"));
    if (microsoft) lines.unshift("!Microsoft IME Dictionary Tool", "!Version:", "!Format:WORDLIST");
    const text = lines.join("\r\n") + "\r\n";
    if (!microsoft) return new TextEncoder().encode(text);
    const bytes = new Uint8Array((text.length + 1) * 2);
    const view = new DataView(bytes.buffer);
    view.setUint16(0, 0xfeff, true);
    for (let i = 0; i < text.length; i++) view.setUint16(2 * i + 2, text.charCodeAt(i), true);
    return bytes;
}
