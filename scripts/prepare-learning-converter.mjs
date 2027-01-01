// Build a private copy. Never modify SwiftPM's shared cache or the VM vendor source.
import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../server-swift/", import.meta.url));
const revision = "06dea1a967c0ccde3177fcadbf0ff104f26ff0d4";
const repo = "https://github.com/batao9/AzooKeyKanaKanjiConverter";
const dir = join(root, ".build", "learning", "AzooKeyKanaKanjiConverter");
const git = (...args) => execFileSync("git", args, { cwd: dir, stdio: "inherit" });
mkdirSync(dir, { recursive: true });
if (!existsSync(join(dir, ".git"))) {
    git("clone", "--no-checkout", process.argv[2] ? resolve(process.argv[2]) : repo, ".");
}
git("-c", "core.autocrlf=false", "checkout", "--force", "--detach", revision);
// A Windows checkout can have CRLF even though the pinned sources use LF.
for (const name of ["learning.patch", "zenz-context.patch"]) {
    const patch = readFileSync(join(root, "ConverterSupport", name), "utf8");
    execFileSync("git", ["apply", "-"], { cwd: dir, input: patch.replaceAll("\r\n", "\n") });
}
copyFileSync(join(root, "ConverterSupport", "LearningWriter.swift"),
    join(dir, "Sources", "KanaKanjiConverterModule", "DictionaryManagement", "LearningWriter.swift"));
copyFileSync(join(root, "ConverterSupport", "ZenzInferBackend.swift"),
    join(dir, "Sources", "KanaKanjiConverterModule", "ConversionAlgorithms", "Zenzai", "Zenz", "ZenzInferBackend.swift"));
