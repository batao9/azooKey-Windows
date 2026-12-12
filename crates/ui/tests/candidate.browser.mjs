// PLAYWRIGHT_MODULE=<path to playwright/index.mjs> node --test crates/ui/tests/candidate.browser.mjs
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright");
const source = name => readFileSync(new URL("../src/" + name, import.meta.url), "utf8");

test("virtual rows keep absolute indices, selection and list identity", async t => {
    const browser = await chromium.launch();
    t.after(() => browser.close());
    const page = await browser.newPage({ viewport: { width: 320, height: 250 }, deviceScaleFactor: 1.5 });
    await page.evaluate(() => {
        window.messages = [];
        window.ipc = { postMessage: data => messages.push(JSON.parse(data)) };
    });
    const html = source("candidate.rs").match(/<html>[\s\S]*?<\/html>/)[0];
    await page.setContent(html.replace("__CANDIDATE_SCROLLER_SCRIPT__", source("candidate_scroller.js")));
    await page.evaluate(() => {
        updateCandidates(Array.from({length: 80}, (_, i) => "変換候補" + i), 54, 1);
        adjustWindowSize();
        adjustWindowSize();
    });
    const list = page.getByRole("listbox", { name: "変換候補" });
    const selected = list.getByRole("option", { selected: true });
    assert.equal(await selected.getAttribute("aria-posinset"), "55");
    assert.equal(await selected.getAttribute("aria-setsize"), "80");
    assert.ok(await selected.evaluate(li => li.scrollHeight <= li.clientHeight));
    const target = list.getByRole("option").filter({ hasText: "変換候補53" });
    const old = await target.elementHandle();
    await target.click();
    await page.evaluate(() => {
        updateSelection(53);
        updateCandidates(["あ", "い"], 1, 2);
        adjustWindowSize();
    });
    await old.evaluate(li => li.click());
    assert.equal(await selected.textContent(), "い");
    assert.deepEqual(await page.evaluate(() => messages.filter(m => m.type === "select")),
        [{ type: "select", id: 1, index: 53 }]);
});
