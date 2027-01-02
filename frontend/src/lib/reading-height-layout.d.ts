export const PREVIEW_CONTAINER_HEIGHT_PX: number;
export const SAMPLE_LINE_TOP_PX: number;
export const SAMPLE_LINE_HEIGHT_PX: number;
export const SAMPLE_LINE_LEFT_PX: number;
export const RUBY_PILL_LEFT_PX: number;
export const RUBY_STEM_HEIGHT_LOGICAL_PX: number;

export interface ReadingPreviewLayoutOptions {
    scaleFactor?: number;
    minAdjustment?: number;
    maxAdjustment?: number;
}

export function normalizeScaleFactor(scaleFactor: number): number;
export function scaleLogicalPx(logicalPx: number, scaleFactor: number): number;
export function readingPreviewStemBottomPx(
    verticalAdjustment: number,
    options?: ReadingPreviewLayoutOptions,
): number;
export function readingPreviewPillBottomPx(
    verticalAdjustment: number,
    options?: ReadingPreviewLayoutOptions,
): number;
