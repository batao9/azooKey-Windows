import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
    validateConfigSchemas,
    validateRepoConfigSchemas,
} from "./validate-config-schema.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "..");

function readNormalized(relativePath) {
    return fs.readFileSync(path.join(REPO_ROOT, relativePath), "utf8").replace(/\r\n/g, "\n");
}

function loadRepoSources() {
    return {
        rustSource: readNormalized("crates/shared/src/config/schema.rs"),
        frontendSource: readNormalized("frontend/src/lib/config-schema.ts"),
        swiftSources: [
            readNormalized("server-swift/Sources/azookey-server/ServerConfigAndRuntime.swift"),
            readNormalized("server-swift/Sources/azookey-server/LearningState.swift"),
            readNormalized("server-swift/Sources/azookey-server/romaji_table_compiler.swift"),
        ],
    };
}

test("repository Rust, Swift, and Frontend config schemas are synchronized", () => {
    const result = validateRepoConfigSchemas(REPO_ROOT);
    assert.equal(result.ok, true, result.errors.join("\n"));
    assert.ok(result.summary.rustStructs >= 12);
    assert.ok(result.summary.rustEnums >= 7);
});

test("detects missing frontend field drift from Rust schema", () => {
    const sources = loadRepoSources();
    sources.frontendSource = sources.frontendSource.replace(
        "    katakana_english_dictionary: boolean;\n",
        "",
    );
    const result = validateConfigSchemas(sources);
    assert.equal(result.ok, false);
    assert.match(result.errors.join("\n"), /GeneralConfig.*missing Rust fields: katakana_english_dictionary/);
});

test("detects enum variant drift between Rust and Frontend", () => {
    const sources = loadRepoSources();
    sources.frontendSource = sources.frontendSource.replace(
        '    | "win_slash"\n',
        "",
    );
    const result = validateConfigSchemas(sources);
    assert.equal(result.ok, false);
    assert.match(result.errors.join("\n"), /ReconversionKey.*missing Rust variants: win_slash/);
});

test("detects numeric constant drift between Rust and Frontend", () => {
    const sources = loadRepoSources();
    sources.frontendSource = sources.frontendSource.replace(
        "LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT = 4;",
        "LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT = 9;",
    );
    const result = validateConfigSchemas(sources);
    assert.equal(result.ok, false);
    assert.match(result.errors.join("\n"), /LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT.*mismatch/);
});

test("detects unknown Swift Decodable field absent from Rust schema", () => {
    const sources = loadRepoSources();
    sources.swiftSources[0] = sources.swiftSources[0].replace(
        "    let katakana_english_dictionary: Bool?\n",
        "    let katakana_english_dictionary: Bool?\n    let stale_ghost_flag: Bool?\n",
    );
    const result = validateConfigSchemas(sources);
    assert.equal(result.ok, false);
    assert.match(result.errors.join("\n"), /GeneralSettings.*stale_ghost_flag/);
});

test("handles CRLF line endings identically to LF", () => {
    const sources = loadRepoSources();
    const crlfSources = {
        rustSource: sources.rustSource.replace(/\n/g, "\r\n"),
        frontendSource: sources.frontendSource.replace(/\n/g, "\r\n"),
        swiftSources: sources.swiftSources.map((src) => src.replace(/\n/g, "\r\n")),
    };
    const result = validateConfigSchemas(crlfSources);
    assert.equal(result.ok, true, result.errors.join("\n"));
});
