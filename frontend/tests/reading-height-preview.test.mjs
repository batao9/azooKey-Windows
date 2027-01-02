import test from "node:test";
import assert from "node:assert/strict";

import {
    PREVIEW_CONTAINER_HEIGHT_PX,
    RUBY_STEM_HEIGHT_LOGICAL_PX,
    SAMPLE_LINE_HEIGHT_PX,
    SAMPLE_LINE_TOP_PX,
    normalizeScaleFactor,
    readingPreviewPillBottomPx,
    readingPreviewStemBottomPx,
} from "../src/lib/reading-height-layout.js";

test("preview stem position matches Rust ruby_window_position across full 0..16px range at 100% DPI", () => {
    const at0 = readingPreviewStemBottomPx(0, { scaleFactor: 1 });
    const at4 = readingPreviewStemBottomPx(4, { scaleFactor: 1 });
    const at12 = readingPreviewStemBottomPx(12, { scaleFactor: 1 });
    const at16 = readingPreviewStemBottomPx(16, { scaleFactor: 1 });

    // 24px line -> half = 12, y_gap = 2.
    assert.equal(at0, SAMPLE_LINE_TOP_PX + 10);
    assert.equal(at4, SAMPLE_LINE_TOP_PX + 6);
    assert.equal(at12, SAMPLE_LINE_TOP_PX - 2);
    assert.equal(at16, SAMPLE_LINE_TOP_PX - 6);

    // Every 1px step from 0 through 16 moves strictly upward by 1px.
    for (let value = 0; value < 16; value += 1) {
        const current = readingPreviewStemBottomPx(value, { scaleFactor: 1 });
        const next = readingPreviewStemBottomPx(value + 1, { scaleFactor: 1 });
        assert.equal(current - next, 1);
    }
});

test("preview layout clamps out-of-range values to 0..16px", () => {
    assert.equal(
        readingPreviewStemBottomPx(-12, { scaleFactor: 1 }),
        readingPreviewStemBottomPx(0, { scaleFactor: 1 }),
    );
    assert.equal(
        readingPreviewStemBottomPx(24, { scaleFactor: 1 }),
        readingPreviewStemBottomPx(16, { scaleFactor: 1 }),
    );
});

test("preview layout reproduces monitor DPI physical rounding from Rust utils.rs", () => {
    // 125% DPI: line=30, half=15, adj(4)=5, y_gap=3 -> (15 - 5 - 3) / 1.25 = 5.6 CSS px.
    assert.ok(
        Math.abs(readingPreviewStemBottomPx(4, { scaleFactor: 1.25 }) - (SAMPLE_LINE_TOP_PX + 7 / 1.25)) < 1e-9,
    );
    // 150% DPI: line=36, half=18, adj(4)=6, y_gap=3 -> (18 - 6 - 3) / 1.5 = 6.0 CSS px.
    assert.equal(
        readingPreviewStemBottomPx(4, { scaleFactor: 1.5 }),
        SAMPLE_LINE_TOP_PX + 6,
    );
    // 200% DPI: line=48, half=24, adj(16)=32, y_gap=4 -> (24 - 32 - 4) / 2.0 = -6.0 CSS px.
    assert.equal(
        readingPreviewStemBottomPx(16, { scaleFactor: 2.0 }),
        SAMPLE_LINE_TOP_PX - 6,
    );
});

test("pill bottom coordinate aligns stem tip to sample line origin without border drift", () => {
    for (const scaleFactor of [1, 1.25, 1.5, 2]) {
        for (const value of [0, 4, 12, 16]) {
            const stemBottom = readingPreviewStemBottomPx(value, { scaleFactor });
            const pillBottom = readingPreviewPillBottomPx(value, { scaleFactor });
            assert.ok(Math.abs(pillBottom + RUBY_STEM_HEIGHT_LOGICAL_PX - stemBottom) < 1e-9);
            // Leave room above the pill (approx 32px tall) and inside the preview container.
            assert.ok(pillBottom > 36 && pillBottom < PREVIEW_CONTAINER_HEIGHT_PX);
        }
    }
    assert.ok(SAMPLE_LINE_TOP_PX + SAMPLE_LINE_HEIGHT_PX <= PREVIEW_CONTAINER_HEIGHT_PX);
    assert.equal(normalizeScaleFactor(0), 1);
    assert.equal(normalizeScaleFactor(Number.NaN), 1);
});
