// PLAYWRIGHT_MODULE=<path to playwright/index.mjs> node --test crates/ui/tests/layout.browser.mjs
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || "playwright");
const source = name => readFileSync(new URL("../src/" + name, import.meta.url), "utf8");

test("ruby measures each reading generation once even at equal sizes", async t => {
    const browser = await chromium.launch();
    t.after(() => browser.close());
    const page = await browser.newPage();
    await page.evaluate(() => {
        window.messages = [];
        window.ipc = { postMessage: data => messages.push(JSON.parse(data)) };
    });
    await page.setContent(source("ruby.rs").match(/<html>[\s\S]*?<\/html>/)[0]);
    const sizes = await page.evaluate(() => {
        messages.length = 0;
        for (const [id, text] of [[1, "かな"], [2, "かな"], [3, "ながいよみがな"], [4, "な"]]) {
            updateReading(text, id);
            measureRuby();
            measureRuby();
        }
        return messages;
    });
    assert.deepEqual(sizes.map(s => s.requestId), [1, 2, 3, 4]);
    assert.ok(sizes[2].width > sizes[3].width);
});
test("unchanged candidate height produces one notification", async t => {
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
        updateCandidates(Array.from({length: 80}, (_, i) => "変換候補" + i), 54);
        adjustWindowSize();
        adjustWindowSize();
    });
    assert.equal(await page.evaluate(() => messages.filter(m => m.type === "resize").length), 1);
});
