export const PREVIEW_CONTAINER_HEIGHT_PX = 112;
export const SAMPLE_LINE_TOP_PX = 68;
export const SAMPLE_LINE_HEIGHT_PX = 24;
export const SAMPLE_LINE_LEFT_PX = 28;
// Matches crates/ui/src/ruby.rs: main left border (1px) + main left padding (12px).
export const RUBY_PILL_LEFT_PX = SAMPLE_LINE_LEFT_PX - 13;
export const RUBY_STEM_HEIGHT_LOGICAL_PX = 4;

const RUBY_Y_GAP_LOGICAL_PX = 2;
const RUBY_AUTO_ANCHOR_MAX_OFFSET_LOGICAL_PX = 18;

export function normalizeScaleFactor(scaleFactor) {
    return Number.isFinite(scaleFactor) && scaleFactor > 0 ? scaleFactor : 1;
}

export function scaleLogicalPx(logicalPx, scaleFactor) {
    return Math.round(logicalPx * normalizeScaleFactor(scaleFactor));
}

/**
 * Matches crates/ui/src/utils.rs::ruby_window_position including monitor DPI rounding.
 * Returns the CSS logical Y coordinate of the ruby stem tip inside the preview padding box.
 */
export function readingPreviewStemBottomPx(
    verticalAdjustment,
    { scaleFactor = 1, minAdjustment = 0, maxAdjustment = 16 } = {},
) {
    const scale = normalizeScaleFactor(scaleFactor);
    const roundedAdjustment = Number.isFinite(verticalAdjustment)
        ? Math.round(verticalAdjustment)
        : minAdjustment;
    const clamped = Math.min(maxAdjustment, Math.max(minAdjustment, roundedAdjustment));
    const targetHeightPhys = scaleLogicalPx(SAMPLE_LINE_HEIGHT_PX, scale);
    const autoAnchorMaxPhys = scaleLogicalPx(RUBY_AUTO_ANCHOR_MAX_OFFSET_LOGICAL_PX, scale);
    const adjustmentPhys = scaleLogicalPx(clamped, scale);
    const yGapPhys = scaleLogicalPx(RUBY_Y_GAP_LOGICAL_PX, scale);
    const anchorOffsetPhys =
        Math.min(Math.trunc(targetHeightPhys / 2), autoAnchorMaxPhys) - adjustmentPhys;
    return SAMPLE_LINE_TOP_PX + (anchorOffsetPhys - yGapPhys) / scale;
}

/**
 * CSS logical Y coordinate of the ruby pill's bottom border relative to the same top
 * padding-box origin as SAMPLE_LINE_TOP_PX. Placing the pill with `top: pillBottomPx`
 * and `transform: translateY(-100%)` keeps the pill-bottom-to-sample-top distance exact
 * regardless of container border thickness or rendered pill height.
 */
export function readingPreviewPillBottomPx(verticalAdjustment, options) {
    return readingPreviewStemBottomPx(verticalAdjustment, options) - RUBY_STEM_HEIGHT_LOGICAL_PX;
}
