use shared::{
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
    LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
};
use tao::{
    dpi::{LogicalSize, PhysicalSize},
    window::Window,
};
use windows::Win32::{
    Foundation::{POINT, RECT},
    Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MonitorFromRect, HMONITOR, MONITORINFO,
        MONITOR_DEFAULTTONEAREST,
    },
    UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CandidateRect {
    pub top: i32,
    pub left: i32,
    pub bottom: i32,
    pub right: i32,
}

impl CandidateRect {
    pub fn new(top: i32, left: i32, bottom: i32, right: i32) -> Self {
        Self {
            top,
            left,
            bottom,
            right,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CandidateWindowSize {
    pub width: i32,
    pub height: i32,
}

impl CandidateWindowSize {
    pub fn new(width: i32, height: i32) -> Self {
        Self { width, height }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RubyWindowSize {
    pub width: f64,
    pub height: f64,
}

impl RubyWindowSize {
    pub fn new(width: f64, height: f64) -> Self {
        Self { width, height }
    }
}

const CANDIDATE_X_OFFSET: i32 = 15;
const CANDIDATE_Y_GAP: i32 = 6;
const RUBY_Y_GAP_LOGICAL: f64 = 2.0;
const RUBY_AUTO_ANCHOR_MAX_OFFSET_LOGICAL: f64 = 18.0;
// body left padding (7px) + main border (1px) + main left padding (12px).
const RUBY_READING_LEFT_INSET_LOGICAL: f64 = 20.0;

fn monitor_from_target_start(target_rect: CandidateRect) -> HMONITOR {
    unsafe {
        MonitorFromPoint(
            POINT {
                x: target_rect.left,
                y: target_rect.top,
            },
            MONITOR_DEFAULTTONEAREST,
        )
    }
}

fn candidate_physical_size(logical: LogicalSize<u32>, scale: f64, work: RECT) -> PhysicalSize<u32> {
    let mut size = logical.to_physical::<u32>(scale);
    let width = work.right.saturating_sub(work.left);
    if width > 0 {
        size.width = size.width.min(width as u32);
    }
    size
}

pub fn candidate_layout(
    rect: CandidateRect,
    logical: LogicalSize<u32>,
    ruby: Option<(&Window, i32)>,
) -> ((i32, i32), PhysicalSize<u32>) {
    let bounds = RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    };
    let monitor = unsafe { MonitorFromRect(&bounds, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..MONITORINFO::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(monitor, &mut info);
    }
    // The window may still be on the previous monitor when positioning starts.
    let scale = monitor_scale_factor(monitor);
    let size = candidate_physical_size(logical, scale, info.rcWork);
    let candidate = CandidateWindowSize::new(size.width as i32, size.height as i32);
    let position = if let Some((window, adjustment)) =
        ruby.filter(|_| monitor == monitor_from_target_start(rect))
    {
        let ruby_size = window.inner_size();
        candidate_window_position_with_ruby_clearance(
            rect,
            candidate,
            CandidateWindowSize::new(ruby_size.width as i32, ruby_size.height as i32),
            info.rcWork,
            scale,
            adjustment,
        )
    } else {
        candidate_window_position(rect, candidate, info.rcWork)
    };
    (position, size)
}

pub fn get_ruby_window_position(
    top: i32,
    left: i32,
    bottom: i32,
    right: i32,
    window: &Window,
    vertical_adjustment: i32,
) -> (f64, f64) {
    let target_rect = CandidateRect::new(top, left, bottom, right);
    let monitor = monitor_from_target_start(target_rect);

    let mut monitor_info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..MONITORINFO::default()
    };

    unsafe {
        let _ = GetMonitorInfoW(monitor, &mut monitor_info);
    }

    let size = CandidateWindowSize::new(
        window.inner_size().width as i32,
        window.inner_size().height as i32,
    );
    let scale = monitor_scale_factor(monitor);
    let (x, y) = ruby_window_position(
        target_rect,
        size,
        monitor_info.rcWork,
        scale,
        vertical_adjustment,
    );

    (x as f64, y as f64)
}

pub fn get_ruby_window_size_for_rect(
    rect: CandidateRect,
    measured_width: f64,
    measured_height: f64,
) -> RubyWindowSize {
    let monitor = monitor_from_target_start(rect);

    let mut monitor_info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..MONITORINFO::default()
    };

    unsafe {
        let _ = GetMonitorInfoW(monitor, &mut monitor_info);
    }

    ruby_window_size_for_work_area(
        measured_width,
        measured_height,
        monitor_info.rcWork,
        monitor_scale_factor(monitor),
    )
}

fn monitor_scale_factor(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> f64 {
    let mut dpi_x = 96_u32;
    let mut dpi_y = 96_u32;

    if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
        && dpi_x > 0
    {
        dpi_x as f64 / 96.0
    } else {
        1.0
    }
}

fn normalize_scale_factor(scale_factor: f64) -> f64 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    }
}

fn scale_logical_px(logical_px: f64, scale_factor: f64) -> i32 {
    (logical_px * normalize_scale_factor(scale_factor)).round() as i32
}

fn ruby_reading_left_inset(scale_factor: f64) -> i32 {
    scale_logical_px(RUBY_READING_LEFT_INSET_LOGICAL, scale_factor)
}

pub fn ruby_window_size_for_work_area(
    measured_width: f64,
    measured_height: f64,
    work_area: RECT,
    scale_factor: f64,
) -> RubyWindowSize {
    let scale_factor = normalize_scale_factor(scale_factor);
    let width = if measured_width.is_finite() {
        measured_width.ceil().max(1.0)
    } else {
        1.0
    };
    let height = if measured_height.is_finite() {
        measured_height.ceil().max(1.0)
    } else {
        1.0
    };

    let work_area_width = work_area.right.saturating_sub(work_area.left);
    let max_width = if work_area_width > 0 {
        (work_area_width as f64 / scale_factor).max(1.0)
    } else {
        width
    };

    RubyWindowSize::new(width.min(max_width), height)
}

pub fn candidate_window_position(
    target_rect: CandidateRect,
    window_size: CandidateWindowSize,
    work_area: RECT,
) -> (i32, i32) {
    let x = clamp_start(
        target_rect.left - CANDIDATE_X_OFFSET,
        window_size.width,
        work_area.left,
        work_area.right,
    );

    let below = target_rect.bottom + CANDIDATE_Y_GAP;
    let above = target_rect.top - window_size.height - CANDIDATE_Y_GAP;
    let y = if below + window_size.height <= work_area.bottom {
        below
    } else if above >= work_area.top {
        above
    } else {
        let below_space = work_area.bottom.saturating_sub(target_rect.bottom);
        let above_space = target_rect.top.saturating_sub(work_area.top);
        let preferred = if below_space >= above_space {
            below
        } else {
            above
        };
        clamp_start(
            preferred,
            window_size.height,
            work_area.top,
            work_area.bottom,
        )
    };

    (
        x,
        clamp_start(y, window_size.height, work_area.top, work_area.bottom),
    )
}

pub fn candidate_window_position_with_ruby_clearance(
    target_rect: CandidateRect,
    candidate_window_size: CandidateWindowSize,
    ruby_window_size: CandidateWindowSize,
    work_area: RECT,
    scale_factor: f64,
    vertical_adjustment: i32,
) -> (i32, i32) {
    let (x, y) = candidate_window_position(target_rect, candidate_window_size, work_area);
    let y_gap = scale_logical_px(RUBY_Y_GAP_LOGICAL, scale_factor);
    let (_, ruby_y) = ruby_window_position(
        target_rect,
        ruby_window_size,
        work_area,
        scale_factor,
        vertical_adjustment,
    );
    let ruby_bottom = ruby_y.saturating_add(ruby_window_size.height);
    let ruby_is_below_input = ruby_y >= target_rect.bottom;
    let ruby_is_above_input = ruby_y < target_rect.top;
    let candidate_bottom = y.saturating_add(candidate_window_size.height);
    let candidate_is_below_input = y >= target_rect.bottom;
    let candidate_is_above_input = y < target_rect.top;
    let overlaps_ruby = ruby_y < candidate_bottom && ruby_bottom > y;

    let y = if ruby_is_below_input && candidate_is_below_input && overlaps_ruby {
        let shifted_below_ruby = ruby_bottom.saturating_add(y_gap);
        let candidate_above_input =
            target_rect.top - candidate_window_size.height - CANDIDATE_Y_GAP;
        if shifted_below_ruby.saturating_add(candidate_window_size.height) <= work_area.bottom {
            shifted_below_ruby
        } else if candidate_above_input >= work_area.top {
            candidate_above_input
        } else {
            clamp_start(
                shifted_below_ruby,
                candidate_window_size.height,
                work_area.top,
                work_area.bottom,
            )
        }
    } else if ruby_is_above_input && candidate_is_above_input && overlaps_ruby {
        let shifted_above_ruby = ruby_y - candidate_window_size.height - y_gap;
        let candidate_below_input = target_rect.bottom.saturating_add(CANDIDATE_Y_GAP);
        if shifted_above_ruby >= work_area.top {
            shifted_above_ruby
        } else if candidate_below_input.saturating_add(candidate_window_size.height)
            <= work_area.bottom
        {
            candidate_below_input
        } else {
            clamp_start(
                shifted_above_ruby,
                candidate_window_size.height,
                work_area.top,
                work_area.bottom,
            )
        }
    } else {
        y
    };

    (
        x,
        clamp_start(
            y,
            candidate_window_size.height,
            work_area.top,
            work_area.bottom,
        ),
    )
}

pub fn ruby_window_position(
    target_rect: CandidateRect,
    window_size: CandidateWindowSize,
    work_area: RECT,
    scale_factor: f64,
    vertical_adjustment: i32,
) -> (i32, i32) {
    let reading_left_inset = ruby_reading_left_inset(scale_factor);
    let x = clamp_start(
        target_rect.left.saturating_sub(reading_left_inset.max(0)),
        window_size.width,
        work_area.left,
        work_area.right,
    );

    let target_height = target_rect.bottom.saturating_sub(target_rect.top);
    let vertical_adjustment = vertical_adjustment.clamp(
        LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MIN,
        LIVE_CONVERSION_READING_VERTICAL_ADJUSTMENT_MAX,
    );
    let auto_anchor_max = scale_logical_px(RUBY_AUTO_ANCHOR_MAX_OFFSET_LOGICAL, scale_factor);
    let vertical_adjustment_px = scale_logical_px(vertical_adjustment as f64, scale_factor);
    let y_gap = scale_logical_px(RUBY_Y_GAP_LOGICAL, scale_factor);
    let anchor_offset = (target_height / 2)
        .min(auto_anchor_max)
        .saturating_sub(vertical_adjustment_px);
    let above = target_rect
        .top
        .saturating_add(anchor_offset)
        .saturating_sub(window_size.height)
        .saturating_sub(y_gap);
    let below = target_rect.bottom.saturating_add(y_gap);
    let y = if above >= work_area.top {
        above
    } else {
        clamp_start(below, window_size.height, work_area.top, work_area.bottom)
    };

    (
        x,
        clamp_start(y, window_size.height, work_area.top, work_area.bottom),
    )
}

fn clamp_start(preferred: i32, length: i32, min: i32, max: i32) -> i32 {
    if max <= min || length >= max - min {
        return min;
    }

    preferred.clamp(min, max - length)
}

#[cfg(test)]
mod tests {
    use super::{
        candidate_window_position, candidate_window_position_with_ruby_clearance,
        ruby_reading_left_inset, ruby_window_position, ruby_window_size_for_work_area,
        CandidateRect, CandidateWindowSize, RubyWindowSize,
    };
    use windows::Win32::Foundation::RECT;

    const STANDARD_DPI_SCALE: f64 = 1.0;

    fn work_area() -> RECT {
        RECT {
            left: 0,
            top: 0,
            right: 800,
            bottom: 600,
        }
    }

    #[test]
    fn places_window_below_when_there_is_room() {
        let pos = candidate_window_position(
            CandidateRect::new(100, 100, 120, 180),
            CandidateWindowSize::new(240, 120),
            work_area(),
        );

        assert_eq!(pos, (85, 126));
    }

    #[test]
    fn places_window_above_near_bottom_edge() {
        let pos = candidate_window_position(
            CandidateRect::new(560, 100, 580, 180),
            CandidateWindowSize::new(240, 120),
            work_area(),
        );

        assert_eq!(pos, (85, 434));
    }

    #[test]
    fn clamps_window_to_right_edge() {
        let pos = candidate_window_position(
            CandidateRect::new(100, 760, 120, 780),
            CandidateWindowSize::new(240, 120),
            work_area(),
        );

        assert_eq!(pos, (560, 126));
    }

    #[test]
    fn clamps_window_when_neither_vertical_side_fits() {
        let pos = candidate_window_position(
            CandidateRect::new(280, 100, 320, 180),
            CandidateWindowSize::new(240, 500),
            work_area(),
        );

        assert_eq!(pos, (85, 100));
    }

    #[test]
    fn places_ruby_window_above_input_with_reading_start_aligned() {
        let pos = ruby_window_position(
            CandidateRect::new(100, 100, 120, 180),
            CandidateWindowSize::new(80, 48),
            work_area(),
            STANDARD_DPI_SCALE,
            0,
        );

        assert_eq!(pos, (80, 60));
    }

    #[test]
    fn scales_ruby_reading_left_inset_for_monitor_dpi() {
        assert_eq!(ruby_reading_left_inset(1.0), 20);
        assert_eq!(ruby_reading_left_inset(1.25), 25);
        assert_eq!(ruby_reading_left_inset(1.5), 30);
    }

    #[test]
    fn places_ruby_window_below_when_top_edge_is_too_close() {
        let pos = ruby_window_position(
            CandidateRect::new(20, 100, 40, 180),
            CandidateWindowSize::new(80, 48),
            work_area(),
            STANDARD_DPI_SCALE,
            0,
        );

        assert_eq!(pos, (80, 42));
    }

    #[test]
    fn clamps_ruby_window_to_work_area_edges() {
        let pos = ruby_window_position(
            CandidateRect::new(100, 4, 120, 20),
            CandidateWindowSize::new(80, 48),
            work_area(),
            STANDARD_DPI_SCALE,
            0,
        );

        assert_eq!(pos, (0, 60));
    }

    #[test]
    fn keeps_ruby_window_near_input_start_when_target_rect_is_too_wide() {
        let pos = ruby_window_position(
            CandidateRect::new(100, 100, 120, 760),
            CandidateWindowSize::new(80, 48),
            work_area(),
            STANDARD_DPI_SCALE,
            0,
        );

        assert_eq!(pos, (80, 60));
    }

    #[test]
    fn keeps_ruby_window_horizontally_stable_when_target_width_changes() {
        let window_size = CandidateWindowSize::new(320, 48);
        let narrow = ruby_window_position(
            CandidateRect::new(100, 200, 120, 240),
            window_size,
            work_area(),
            STANDARD_DPI_SCALE,
            0,
        );
        let wide = ruby_window_position(
            CandidateRect::new(100, 200, 120, 600),
            window_size,
            work_area(),
            STANDARD_DPI_SCALE,
            0,
        );

        assert_eq!(narrow, (180, 60));
        assert_eq!(wide, (180, 60));
    }

    #[test]
    fn clamps_left_anchored_ruby_window_to_right_work_area_edge() {
        let pos = ruby_window_position(
            CandidateRect::new(100, 700, 120, 740),
            CandidateWindowSize::new(320, 48),
            work_area(),
            STANDARD_DPI_SCALE,
            0,
        );

        assert_eq!(pos, (480, 60));
    }

    #[test]
    fn positive_ruby_window_vertical_adjustment_moves_window_up_through_full_range() {
        let target = CandidateRect::new(100, 100, 124, 180);
        let size = CandidateWindowSize::new(80, 48);
        assert_eq!(
            ruby_window_position(target, size, work_area(), STANDARD_DPI_SCALE, 0),
            (80, 62)
        );
        assert_eq!(
            ruby_window_position(target, size, work_area(), STANDARD_DPI_SCALE, 4),
            (80, 58)
        );
        assert_eq!(
            ruby_window_position(target, size, work_area(), STANDARD_DPI_SCALE, 12),
            (80, 50)
        );
        assert_eq!(
            ruby_window_position(target, size, work_area(), STANDARD_DPI_SCALE, 16),
            (80, 46)
        );
        assert_eq!(
            ruby_window_position(target, size, work_area(), STANDARD_DPI_SCALE, 24),
            (80, 46)
        );
    }

    #[test]
    fn negative_ruby_window_vertical_adjustment_is_clamped_to_zero() {
        let pos = ruby_window_position(
            CandidateRect::new(100, 100, 120, 180),
            CandidateWindowSize::new(80, 48),
            work_area(),
            STANDARD_DPI_SCALE,
            -8,
        );

        assert_eq!(pos, (80, 60));
    }

    #[test]
    fn ruby_window_position_scales_vertical_metrics_with_monitor_dpi() {
        let work_area = RECT {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        // 125% DPI: 24px logical line -> 30px physical; half = 15, max = 23, y_gap = 3.
        assert_eq!(
            ruby_window_position(
                CandidateRect::new(200, 200, 230, 300),
                CandidateWindowSize::new(100, 50),
                work_area,
                1.25,
                4,
            ),
            (175, 157)
        );
        // 150% DPI: 24px logical line -> 36px physical; half = 18, max = 27, y_gap = 3.
        assert_eq!(
            ruby_window_position(
                CandidateRect::new(200, 200, 236, 300),
                CandidateWindowSize::new(120, 60),
                work_area,
                1.5,
                4,
            ),
            (170, 149)
        );
        // 200% DPI: 24px logical line -> 48px physical; half = 24, max = 36, y_gap = 4.
        assert_eq!(
            ruby_window_position(
                CandidateRect::new(200, 200, 248, 300),
                CandidateWindowSize::new(160, 80),
                work_area,
                2.0,
                16,
            ),
            (160, 108)
        );
    }

    #[test]
    fn keeps_candidate_window_below_ruby_when_ruby_falls_back_under_input() {
        let pos = candidate_window_position_with_ruby_clearance(
            CandidateRect::new(20, 100, 40, 180),
            CandidateWindowSize::new(240, 120),
            CandidateWindowSize::new(80, 48),
            work_area(),
            STANDARD_DPI_SCALE,
            0,
        );

        assert_eq!(pos, (85, 92));
    }

    #[test]
    fn leaves_candidate_window_position_when_ruby_fits_above_input() {
        let pos = candidate_window_position_with_ruby_clearance(
            CandidateRect::new(100, 100, 120, 180),
            CandidateWindowSize::new(240, 120),
            CandidateWindowSize::new(80, 48),
            work_area(),
            STANDARD_DPI_SCALE,
            0,
        );

        assert_eq!(pos, (85, 126));
    }

    #[test]
    fn keeps_candidate_window_above_ruby_when_both_fit_above_input() {
        let pos = candidate_window_position_with_ruby_clearance(
            CandidateRect::new(560, 100, 580, 180),
            CandidateWindowSize::new(240, 120),
            CandidateWindowSize::new(80, 48),
            work_area(),
            STANDARD_DPI_SCALE,
            4,
        );

        assert_eq!(pos, (85, 394));
    }

    #[test]
    fn keeps_candidate_window_above_ruby_at_high_dpi() {
        let work_area = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        let target = CandidateRect::new(1360, 200, 1408, 360);
        let ruby_size = CandidateWindowSize::new(160, 82);
        let candidate_size = CandidateWindowSize::new(450, 240);
        // At 200% DPI: ruby y = 1360 + (24 - 8) - 82 - 4 = 1290, candidate y = 1290 - 240 - 4 = 1046.
        assert_eq!(
            candidate_window_position_with_ruby_clearance(
                target,
                candidate_size,
                ruby_size,
                work_area,
                2.0,
                4,
            ),
            (185, 1046)
        );
    }

    #[test]
    fn keeps_search_taskbar_popups_inside_work_area_with_ruby_clearance() {
        let work_area = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 907,
        };
        let target = CandidateRect::new(914, 94, 940, 164);
        let ruby_size = CandidateWindowSize::new(103, 41);
        let candidate_size = CandidateWindowSize::new(225, 243);

        assert_eq!(
            ruby_window_position(target, ruby_size, work_area, STANDARD_DPI_SCALE, 0),
            (74, 866),
        );
        assert_eq!(
            candidate_window_position_with_ruby_clearance(
                target,
                candidate_size,
                ruby_size,
                work_area,
                STANDARD_DPI_SCALE,
                0,
            ),
            (79, 621),
        );
    }

    #[test]
    fn clamps_popups_when_input_extents_are_outside_work_area() {
        // Include taskbars on either edge and monitors with negative origins.
        for work_area in [
            work_area(),
            RECT {
                left: -800,
                top: -600,
                right: 0,
                bottom: 0,
            },
        ] {
            for top in [work_area.top - 100, work_area.bottom + 100] {
                let target =
                    CandidateRect::new(top, work_area.left + 100, top + 26, work_area.right);
                let candidate_size = CandidateWindowSize::new(225, 243);
                let ruby_size = CandidateWindowSize::new(103, 41);
                for (position, size) in [
                    (
                        candidate_window_position(target, candidate_size, work_area),
                        candidate_size,
                    ),
                    (
                        ruby_window_position(target, ruby_size, work_area, STANDARD_DPI_SCALE, 0),
                        ruby_size,
                    ),
                    (
                        candidate_window_position_with_ruby_clearance(
                            target,
                            candidate_size,
                            ruby_size,
                            work_area,
                            STANDARD_DPI_SCALE,
                            0,
                        ),
                        candidate_size,
                    ),
                ] {
                    assert!(
                        position.0 >= work_area.left && position.0 + size.width <= work_area.right
                    );
                    assert!(
                        position.1 >= work_area.top && position.1 + size.height <= work_area.bottom,
                        "popup {position:?}, size {size:?}, target {target:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn keeps_measured_ruby_width_when_it_fits_work_area() {
        let size = ruby_window_size_for_work_area(320.2, 39.1, work_area(), 1.0);

        assert_eq!(size, RubyWindowSize::new(321.0, 40.0));
    }

    #[test]
    fn clamps_ruby_width_to_work_area_logical_width() {
        let size = ruby_window_size_for_work_area(1000.0, 39.0, work_area(), 1.0);

        assert_eq!(size, RubyWindowSize::new(800.0, 39.0));
    }

    #[test]
    fn clamps_ruby_width_using_monitor_scale_factor() {
        let size = ruby_window_size_for_work_area(1000.0, 39.0, work_area(), 2.0);

        assert_eq!(size, RubyWindowSize::new(400.0, 39.0));
    }
}

#[test]
fn candidate_layout_preserves_logical_width_across_height_and_monitor_changes() {
    let work = RECT {
        left: -900,
        right: 0,
        ..Default::default()
    };
    for (scale, width) in [(1.0, 225), (1.5, 338), (2.0, 450), (1.0, 225)] {
        for height in [60, 240] {
            let size = candidate_physical_size(LogicalSize::new(225, height), scale, work);
            assert_eq!(
                size,
                PhysicalSize::new(width, (height as f64 * scale) as u32)
            );
        }
    }
    assert_eq!(
        candidate_physical_size(LogicalSize::new(640, 60), 2.0, work).width,
        900
    );
}
