#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, "..");

const CANONICAL_CONSTANTS = [
    "LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN",
    "LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX",
    "LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_DEFAULT",
];

// Mapping from Swift Decodable settings structs to canonical Rust schema structs.
const SWIFT_TO_RUST_STRUCT_MAP = new Map([
    ["AppSettings", "AppConfig"],
    ["GeneralSettings", "GeneralConfig"],
    ["LearningSettings", "LearningConfig"],
    ["ZenzaiSettings", "ZenzaiConfig"],
    ["UserDictionarySettings", "UserDictionaryConfig"],
    ["UserDictionaryEntry", "UserDictionaryEntry"],
    ["RomajiTableSettings", "RomajiTableConfig"],
    ["RomajiTableRow", "RomajiRule"],
]);

function stripLineComments(source) {
    return source.replace(/\r\n/g, "\n").replace(/\/\/[^\n]*/g, "");
}

function pascalToSnake(name) {
    return name
        .replace(/([a-z0-9])([A-Z])/g, "$1_$2")
        .replace(/([A-Z]+)([A-Z][a-z])/g, "$1_$2")
        .toLowerCase();
}

export function parseRustSchema(source) {
    const clean = stripLineComments(source);
    const structs = new Map();
    const enums = new Map();
    const constants = new Map();

    for (const match of clean.matchAll(
        /pub\s+const\s+([A-Z0-9_]+)\s*:\s*i32\s*=\s*(-?\d+)\s*;/g,
    )) {
        constants.set(match[1], Number.parseInt(match[2], 10));
    }

    for (const match of clean.matchAll(/pub\s+struct\s+([A-Za-z0-9_]+)\s*\{([^}]*)\}/g)) {
        const [, structName, body] = match;
        const fields = [];
        for (const fieldMatch of body.matchAll(/pub\s+([a-z0-9_]+)\s*:/g)) {
            fields.push(fieldMatch[1]);
        }
        structs.set(structName, fields);
    }

    for (const match of clean.matchAll(
        /#\[serde\(rename_all\s*=\s*"snake_case"\)\]\s*pub\s+enum\s+([A-Za-z0-9_]+)\s*\{([^}]*)\}/g,
    )) {
        const [, enumName, body] = match;
        const variants = [];
        for (const rawLine of body.split("\n")) {
            const trimmed = rawLine.trim();
            if (!trimmed || trimmed.startsWith("#[")) {
                continue;
            }
            const variantMatch = trimmed.match(/^([A-Z][A-Za-z0-9_]*)\s*,?$/);
            if (variantMatch) {
                variants.push(pascalToSnake(variantMatch[1]));
            }
        }
        enums.set(enumName, variants);
    }

    return { structs, enums, constants };
}

export function parseFrontendSchema(source) {
    const clean = stripLineComments(source.replace(/\/\*[\s\S]*?\*\//g, ""));
    const interfaces = new Map();
    const unions = new Map();
    const constants = new Map();

    for (const match of clean.matchAll(
        /export\s+const\s+([A-Z0-9_]+)\s*=\s*(-?\d+)\s*;/g,
    )) {
        constants.set(match[1], Number.parseInt(match[2], 10));
    }

    for (const match of clean.matchAll(/export\s+interface\s+([A-Za-z0-9_]+)\s*\{([^}]*)\}/g)) {
        const [, interfaceName, body] = match;
        const fields = [];
        for (const fieldMatch of body.matchAll(/^\s*([a-z0-9_]+)\??\s*:/gm)) {
            fields.push(fieldMatch[1]);
        }
        interfaces.set(interfaceName, fields);
    }

    for (const match of clean.matchAll(/export\s+type\s+([A-Za-z0-9_]+)\s*=\s*([^;]+);/g)) {
        const [, typeName, rhs] = match;
        const literals = [...rhs.matchAll(/"([^"]+)"/g)].map((item) => item[1]);
        if (literals.length > 0) {
            unions.set(typeName, literals);
        }
    }

    return { interfaces, unions, constants };
}

export function parseSwiftSettings(sources) {
    const structs = new Map();
    const learningCases = new Set();

    for (const source of sources) {
        const clean = stripLineComments(source);
        for (const match of clean.matchAll(
            /(?:private\s+)?struct\s+([A-Za-z0-9_]+)\s*:\s*Decodable\s*\{([^}]*)\}/g,
        )) {
            const [, structName, body] = match;
            const fields = [];
            for (const fieldMatch of body.matchAll(/^\s*let\s+([a-z0-9_]+)\s*:/gm)) {
                fields.push(fieldMatch[1]);
            }
            structs.set(structName, fields);
        }

        const learningFnMatch = clean.match(
            /func\s+learningType\s*\([^)]*\)\s*->\s*LearningType\s*\{([\s\S]*?)^\}/m,
        );
        if (learningFnMatch) {
            for (const caseMatch of learningFnMatch[1].matchAll(/case\s+([^:]+):/g)) {
                for (const literal of caseMatch[1].matchAll(/"([^"]+)"/g)) {
                    learningCases.add(literal[1]);
                }
            }
            // default arm handles "enabled" (normalized default in normalizedLearningMode).
            const defaultModeMatch = clean.match(
                /func\s+normalizedLearningMode[\s\S]*?\(mode\s*\?\?\s*"([^"]+)"\)/,
            );
            if (defaultModeMatch) {
                learningCases.add(defaultModeMatch[1]);
            }
        }
    }

    return { structs, learningCases };
}

function diffSets(expected, actual) {
    const expectedSet = new Set(expected);
    const actualSet = new Set(actual);
    return {
        missing: [...expectedSet].filter((item) => !actualSet.has(item)),
        extra: [...actualSet].filter((item) => !expectedSet.has(item)),
    };
}

export function validateConfigSchemas({ rustSource, frontendSource, swiftSources }) {
    const errors = [];
    const rust = parseRustSchema(rustSource);
    const frontend = parseFrontendSchema(frontendSource);
    const swift = parseSwiftSettings(swiftSources);

    // 1. Validate Rust <-> Frontend structs 1-to-1.
    for (const [structName, rustFields] of rust.structs.entries()) {
        const tsFields = frontend.interfaces.get(structName);
        if (!tsFields) {
            errors.push(`Frontend schema is missing interface '${structName}' defined in Rust.`);
            continue;
        }
        const { missing, extra } = diffSets(rustFields, tsFields);
        if (missing.length > 0) {
            errors.push(
                `Frontend interface '${structName}' is missing Rust fields: ${missing.join(", ")}`,
            );
        }
        if (extra.length > 0) {
            errors.push(
                `Frontend interface '${structName}' has extra fields not in Rust: ${extra.join(", ")}`,
            );
        }
    }
    for (const tsInterface of frontend.interfaces.keys()) {
        if (!rust.structs.has(tsInterface)) {
            errors.push(
                `Frontend interface '${tsInterface}' has no matching struct in Rust schema.rs.`,
            );
        }
    }

    // 2. Validate Rust <-> Frontend enums 1-to-1.
    for (const [enumName, rustVariants] of rust.enums.entries()) {
        const tsVariants = frontend.unions.get(enumName);
        if (!tsVariants) {
            errors.push(`Frontend schema is missing union type '${enumName}' defined in Rust.`);
            continue;
        }
        const { missing, extra } = diffSets(rustVariants, tsVariants);
        if (missing.length > 0) {
            errors.push(
                `Frontend type '${enumName}' is missing Rust variants: ${missing.join(", ")}`,
            );
        }
        if (extra.length > 0) {
            errors.push(
                `Frontend type '${enumName}' has extra variants not in Rust: ${extra.join(", ")}`,
            );
        }
    }

    // 3. Validate shared numeric constants.
    for (const name of CANONICAL_CONSTANTS) {
        const rustValue = rust.constants.get(name);
        const tsValue = frontend.constants.get(name);
        if (rustValue === undefined) {
            errors.push(`Rust schema.rs is missing constant '${name}'.`);
        } else if (tsValue === undefined) {
            errors.push(`Frontend config-schema.ts is missing constant '${name}'.`);
        } else if (rustValue !== tsValue) {
            errors.push(
                `Constant '${name}' mismatch: Rust=${rustValue}, Frontend=${tsValue}.`,
            );
        }
    }

    // 4. Validate Swift Decodable subset against canonical Rust structs.
    for (const [swiftStruct, rustStruct] of SWIFT_TO_RUST_STRUCT_MAP.entries()) {
        const swiftFields = swift.structs.get(swiftStruct);
        const rustFields = rust.structs.get(rustStruct);
        if (!swiftFields) {
            errors.push(`Swift Decodable struct '${swiftStruct}' was not found.`);
            continue;
        }
        if (!rustFields) {
            errors.push(`Rust canonical struct '${rustStruct}' for '${swiftStruct}' was not found.`);
            continue;
        }
        const rustFieldSet = new Set(rustFields);
        const unknown = swiftFields.filter((field) => !rustFieldSet.has(field));
        if (unknown.length > 0) {
            errors.push(
                `Swift struct '${swiftStruct}' decodes fields absent from Rust '${rustStruct}': ${unknown.join(", ")}`,
            );
        }
    }

    // 5. Validate Swift LearningMode coverage against Rust LearningMode variants.
    const rustLearningModes = rust.enums.get("LearningMode") ?? [];
    for (const mode of rustLearningModes) {
        if (!swift.learningCases.has(mode)) {
            errors.push(
                `Swift learningType(for:) does not handle Rust LearningMode variant '${mode}'.`,
            );
        }
    }

    return {
        ok: errors.length === 0,
        errors,
        summary: {
            rustStructs: rust.structs.size,
            rustEnums: rust.enums.size,
            frontendInterfaces: frontend.interfaces.size,
            swiftStructsChecked: SWIFT_TO_RUST_STRUCT_MAP.size,
        },
    };
}

export function validateRepoConfigSchemas(repoRoot = REPO_ROOT) {
    const rustSource = fs.readFileSync(
        path.join(repoRoot, "crates/shared/src/config/schema.rs"),
        "utf8",
    );
    const frontendSource = fs.readFileSync(
        path.join(repoRoot, "frontend/src/lib/config-schema.ts"),
        "utf8",
    );
    const swiftSources = [
        fs.readFileSync(
            path.join(repoRoot, "server-swift/Sources/azookey-server/ServerConfigAndRuntime.swift"),
            "utf8",
        ),
        fs.readFileSync(
            path.join(repoRoot, "server-swift/Sources/azookey-server/LearningState.swift"),
            "utf8",
        ),
        fs.readFileSync(
            path.join(repoRoot, "server-swift/Sources/azookey-server/romaji_table_compiler.swift"),
            "utf8",
        ),
    ];

    return validateConfigSchemas({ rustSource, frontendSource, swiftSources });
}

if (process.argv[1] && path.resolve(process.argv[1]) === __filename) {
    const result = validateRepoConfigSchemas();
    if (!result.ok) {
        console.error("Config schema contract validation failed:");
        for (const error of result.errors) {
            console.error(`  - ${error}`);
        }
        process.exit(1);
    }
    console.log(
        `Config schema contract OK (rustStructs=${result.summary.rustStructs}, rustEnums=${result.summary.rustEnums}, frontendInterfaces=${result.summary.frontendInterfaces}, swiftStructsChecked=${result.summary.swiftStructsChecked}).`,
    );
}
