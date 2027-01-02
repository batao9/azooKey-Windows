import { useEffect, useState } from "react";
import {
    DEFAULT_GENERAL_CONFIG,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
} from "@/lib/config-schema";
import {
    PREVIEW_CONTAINER_HEIGHT_PX,
    RUBY_PILL_LEFT_PX,
    SAMPLE_LINE_HEIGHT_PX,
    SAMPLE_LINE_LEFT_PX,
    SAMPLE_LINE_TOP_PX,
    normalizeScaleFactor,
    readingPreviewPillBottomPx,
} from "@/lib/reading-height-layout.js";

function readDevicePixelRatio(): number {
    if (typeof window === "undefined") {
        return 1;
    }
    return normalizeScaleFactor(window.devicePixelRatio);
}

function useDevicePixelRatio(): number {
    const [scaleFactor, setScaleFactor] = useState<number>(readDevicePixelRatio);

    useEffect(() => {
        if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
            return;
        }
        let disposed = false;
        let mediaQuery: MediaQueryList | null = null;
        const handleChange = () => {
            mediaQuery?.removeEventListener("change", handleChange);
            if (disposed) {
                return;
            }
            const next = readDevicePixelRatio();
            setScaleFactor(next);
            listen(next);
        };
        const listen = (ratio: number) => {
            if (disposed) {
                return;
            }
            mediaQuery = window.matchMedia(`(resolution: ${ratio}dppx)`);
            mediaQuery.addEventListener("change", handleChange);
        };
        listen(readDevicePixelRatio());
        return () => {
            disposed = true;
            mediaQuery?.removeEventListener("change", handleChange);
        };
    }, []);

    return scaleFactor;
}

export function ReadingHeightPreview({ value }: { value: number }) {
    const scaleFactor = useDevicePixelRatio();
    const pillBottom = readingPreviewPillBottomPx(value, {
        scaleFactor,
        minAdjustment: LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
        maxAdjustment: LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
    });
    const isDefault = value === DEFAULT_GENERAL_CONFIG.live_conversion_reading_vertical_adjustment;

    return (
        <div
            data-testid="reading-height-preview"
            data-scale-factor={scaleFactor}
            style={{ height: `${PREVIEW_CONTAINER_HEIGHT_PX}px` }}
            className="relative w-full overflow-hidden rounded-md border border-border bg-background/70 px-4 select-none"
            aria-hidden="true"
        >
            <div className="absolute right-2.5 top-2 text-[11px] text-muted-foreground">
                プレビュー{isDefault ? "（既定）" : ""}
            </div>
            <div
                data-testid="reading-height-preview-pill"
                data-adjustment={value}
                style={{
                    top: `${pillBottom}px`,
                    left: `${RUBY_PILL_LEFT_PX}px`,
                    transform: "translateY(-100%)",
                    fontFamily: '"Yu Gothic UI", "Meiryo", sans-serif',
                    filter: "drop-shadow(2px 2px 3px rgba(0, 0, 0, 0.16))",
                }}
                className="pointer-events-none absolute z-10 box-border flex min-h-[30px] min-w-[44px] max-w-[calc(100%-30px)] w-fit items-center overflow-visible rounded-[15px] border border-[#E4E4E4] bg-white px-[12px] py-[4px] text-left text-[16px] leading-[1.35] whitespace-nowrap text-[#111827] dark:border-[#424242] dark:bg-[#1E1E1E] dark:text-white"
            >
                <span className="block max-w-full overflow-hidden text-ellipsis whitespace-nowrap">
                    きょうはいいてんき
                </span>
                <span className="absolute left-1/2 top-full h-[4px] w-px -translate-x-1/2 bg-[#A3A3A3] dark:bg-[#6B7280]" />
            </div>
            <div
                data-testid="reading-height-preview-sample"
                style={{
                    top: `${SAMPLE_LINE_TOP_PX}px`,
                    left: `${SAMPLE_LINE_LEFT_PX}px`,
                    height: `${SAMPLE_LINE_HEIGHT_PX}px`,
                    fontFamily: '"Yu Gothic UI", "Meiryo", sans-serif',
                }}
                className="absolute flex items-center text-[16px] leading-[24px] text-foreground"
            >
                <span className="border-b-2 border-dotted border-foreground/70 pb-0.5">今日はいい天気</span>
                <span className="ml-0.5 inline-block h-[18px] w-[1.5px] bg-foreground/80" />
            </div>
        </div>
    );
}
