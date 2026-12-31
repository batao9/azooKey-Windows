import { DEFAULT_GENERAL_CONFIG } from "@/lib/config-schema";

const SAMPLE_LINE_TOP_PX = 64;
const SAMPLE_LINE_HEIGHT_PX = 24;
const RUBY_PILL_HEIGHT_PX = 30;
const RUBY_STEM_HEIGHT_PX = 4;
const RUBY_Y_GAP_PX = 2;

export function readingPreviewPillTopPx(verticalAdjustment: number): number {
    // Matches crates/ui/src/utils.rs::ruby_window_position for a 24px line box:
    // anchor_offset = max(0, min(target_height / 2, 18) - vertical_adjustment)
    const anchorOffset = Math.max(0, Math.min(SAMPLE_LINE_HEIGHT_PX / 2, 18) - verticalAdjustment);
    return SAMPLE_LINE_TOP_PX + anchorOffset - (RUBY_PILL_HEIGHT_PX + RUBY_STEM_HEIGHT_PX + RUBY_Y_GAP_PX);
}

export function ReadingHeightPreview({ value }: { value: number }) {
    const pillTop = readingPreviewPillTopPx(value);
    const isDefault = value === DEFAULT_GENERAL_CONFIG.live_conversion_reading_vertical_adjustment;

    return (
        <div
            className="relative h-[102px] w-full overflow-hidden rounded-md border border-border bg-background/70 px-4 select-none"
            aria-hidden="true"
        >
            <div className="absolute right-2.5 top-2 text-[11px] text-muted-foreground">
                プレビュー{isDefault ? "（既定）" : ""}
            </div>
            <div
                data-testid="reading-height-preview-pill"
                data-adjustment={value}
                style={{ top: `${pillTop}px` }}
                className="pointer-events-none absolute left-4 z-10 flex h-[30px] items-center rounded-[15px] border border-[#E4E4E4] bg-white px-3 text-[15px] leading-[1.35] text-[#111827] shadow-[2px_2px_3px_rgba(0,0,0,0.16)] dark:border-[#424242] dark:bg-[#1E1E1E] dark:text-white"
            >
                <span className="whitespace-nowrap">きょうはいいてんき</span>
                <span className="absolute left-1/2 top-full h-[4px] w-px -translate-x-1/2 bg-[#A3A3A3] dark:bg-[#6B7280]" />
            </div>
            <div
                style={{ top: `${SAMPLE_LINE_TOP_PX}px`, height: `${SAMPLE_LINE_HEIGHT_PX}px` }}
                className="absolute left-7 flex items-center text-[16px] leading-[24px] text-foreground"
            >
                <span className="border-b-2 border-dotted border-foreground/70 pb-0.5">今日はいい天気</span>
                <span className="ml-0.5 inline-block h-[18px] w-[1.5px] bg-foreground/80" />
            </div>
        </div>
    );
}
