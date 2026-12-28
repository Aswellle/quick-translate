// src-tauri/src/system/workspace_geometry.rs
// 右侧工作区的尺寸契约与贴边定位。
//
// 与 popup_geometry 的分工：
//   - popup 是「跟着光标跑」的被动浮窗，位置由光标锚点决定；
//   - 工作区是「贴住屏幕右边缘」的输入型面板，位置由工作区决定。
// 两者共享 Rect 与 clamp 思路，但定位策略完全不同，因此分开 —— 把
// 「贴右边缘」硬塞进 place_popup 会让那个纯函数同时服务两种语义。
//
// 所有函数都是纯函数（输入工作区与目标尺寸，输出逻辑坐标），因此
// 多显示器负坐标、任务栏在四边、面板比工作区还大都能被穷举测试。

use crate::system::popup_geometry::Rect;

/// 目标宽度（逻辑像素，仅作区间中值参考）。
pub const TARGET_WIDTH: f64 = 520.0;
/// 最小宽度：再窄就放不下语言选择与任务操作
pub const MIN_WIDTH: f64 = 480.0;
/// 最大宽度（大屏上不无限拉伸）
pub const MAX_WIDTH: f64 = 560.0;

/// 目标高度（逻辑像素）。
pub const TARGET_HEIGHT: f64 = 800.0;
/// 最小高度
pub const MIN_HEIGHT: f64 = 480.0;
/// 自动停靠时放宽的最小客户区尺寸下限（不卡死用户手动缩放的灵活度）
pub const MIN_USABLE_WIDTH_FLOOR: f64 = 320.0;
pub const MIN_HEIGHT_FLOOR: f64 = 360.0;
/// 最大高度（防止在超长屏上拉成一条）
pub const MAX_HEIGHT: f64 = 860.0;

/// 期望宽度相对工作区宽度的比例：右侧停靠面板约占工作区四成，左侧仍留给主工作窗口。
const WIDTH_WORK_AREA_RATIO: f64 = 0.42;
/// 期望宽度相对客户区可用高度的上限比例（0.78）：防止矮屏上算出「又宽又扁」的比例。
const WIDTH_TO_HEIGHT_RATIO: f64 = 0.86;
/// 目标外框高度占工作区可用高度的比例：四周留出呼吸边距，底部不顶死任务栏。
const HEIGHT_WORK_AREA_RATIO: f64 = 0.94;

/// 与工作区边缘的留白。贴边但不压到边框阴影。
const EDGE_GAP: f64 = 0.0;
/// 贴右安全余量（逻辑像素）：吸收 1.5x/1.25x 分数 DPI 下客户区/外框像素取整误差，防止外框右缘超出 1px。
const RIGHT_EDGE_FIT_MARGIN: f64 = 2.0;

/// 工作区允许的最小可用宽度 —— 低于它就退回「整块可用宽度」而不是硬塞。
const MIN_USABLE_WIDTH: f64 = 320.0;

/// 依据客户区可用空间计算面板客户区尺寸（逻辑像素）。
///
/// 宽度在 [MIN_WIDTH, MAX_WIDTH] 区间内按工作区宽度比例（42%）与可用高度
/// （高度 × 0.86）共同决定，使不同 DPI / 分辨率 / 长宽比下都保持修长且不过宽；
/// 高度优先取 TARGET_HEIGHT，但不超过可用客户区高度（已按工作区高度留出边距）。
/// 任何情况下返回的宽/高都不会超过传入的可用宽/高。
pub fn panel_size(avail_inner: Rect) -> (f64, f64) {
    let inner_w = avail_inner.width.max(0.0);
    let inner_h = avail_inner.height.max(0.0);

    let desired_w = (inner_w * WIDTH_WORK_AREA_RATIO).min(inner_h * WIDTH_TO_HEIGHT_RATIO);
    let width_cap = (inner_w * 0.9).max(MIN_USABLE_WIDTH.min(inner_w));
    let width = desired_w
        .clamp(MIN_WIDTH, MAX_WIDTH)
        .min(width_cap)
        .max(MIN_USABLE_WIDTH.min(inner_w))
        .min(inner_w)
        .round();

    let height = TARGET_HEIGHT
        .clamp(MIN_HEIGHT, MAX_HEIGHT)
        .min(inner_h)
        .round();

    (width, height)
}

/// 依据工作区与面板尺寸计算贴右边位置（逻辑像素）。
///
/// 水平：`x = work_area.right() - width - EDGE_GAP`，并钉进工作区。
/// 垂直：垂直居中；工作区太矮时从顶部开始。
pub fn dock_right(work_area: Rect, size: (f64, f64)) -> (f64, f64) {
    let (w, h) = size;

    // 宽度超过工作区时贴左缘（与 popup 的 clamp 同思路：钉住而不是溢出）
    let max_x = (work_area.right() - w - EDGE_GAP).max(work_area.x);
    let x = max_x;

    let centered_y = work_area.y + (work_area.height - h) / 2.0;
    let max_y = (work_area.bottom() - h).max(work_area.y);
    let y = centered_y.clamp(work_area.y, max_y);

    (x, y)
}

/// 一次算完：给定工作区返回 (x, y, w, h)。
pub fn place_workspace(work_area: Rect) -> (f64, f64, f64, f64) {
    place_workspace_with_chrome(work_area, (0.0, 0.0))
}

/// 计入窗口非客户区（原生标题栏 + DWM 边框）厚度的工作区定位。
///
/// `chrome` = `(outer_w - inner_w, outer_h - inner_h)`（逻辑像素），由窗口创建后
/// 实测得到。返回 `(x, y, inner_w, inner_h)`：其中 `(x, y)` 是窗口**外框左上角**
/// 逻辑坐标（与 `.position()` / `set_position()` 语义一致），`(inner_w, inner_h)`
/// 是传给 `set_size` 的**客户区**尺寸。
///
/// 保证：外框矩形 `[x, x + inner_w + chrome_w] × [y, y + inner_h + chrome_h]`
/// 完整落在 `work_area` 内（四边均不越界），外框右缘贴住 `work_area.right()`，
/// 且上下各留约 3% 工作区高度的边距，底部与任务栏保持可见间距。
pub fn place_workspace_with_chrome(work_area: Rect, chrome: (f64, f64)) -> (f64, f64, f64, f64) {
    let chrome_w = chrome.0.max(0.0);
    let chrome_h = chrome.1.max(0.0);

    // 客户区可用宽高：先扣掉原生标题栏/DWM 边框，高度再按工作区比例留出呼吸边距。
    // 这样 outer_h = h + chrome_h 恒 ≤ work_area.height，不会把外框推出工作区压任务栏。
    let inner_w = (work_area.width - chrome_w - RIGHT_EDGE_FIT_MARGIN).max(0.0);
    let raw_inner_h = (work_area.height - chrome_h).max(0.0);
    let inner_h = (raw_inner_h * HEIGHT_WORK_AREA_RATIO).min(raw_inner_h);
    let (w, h) = panel_size(Rect::new(work_area.x, work_area.y, inner_w, inner_h));

    // 外框宽度 = w + chrome_w，外框右缘贴住 work_area.right() → 外框左缘 = right - (w + chrome_w)
    let outer_w = w + chrome_w;
    let outer_h = h + chrome_h;
    let max_x = (work_area.right() - outer_w - EDGE_GAP).max(work_area.x);
    // 向下取整：宁可右缘内收零点几个像素，也不能因四舍五入把外框推出工作区右缘
    let x = max_x.floor();

    let centered_y = work_area.y + (work_area.height - outer_h) / 2.0;
    let max_y = (work_area.bottom() - outer_h).max(work_area.y);
    let y = centered_y.clamp(work_area.y, max_y).round();

    (x, y, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hd() -> Rect {
        Rect::new(0.0, 0.0, 1920.0, 1080.0)
    }

    fn hd_with_taskbar() -> Rect {
        // 底部任务栏 40px
        Rect::new(0.0, 0.0, 1920.0, 1040.0)
    }

    fn assert_outer_inside(area: Rect, chrome: (f64, f64)) {
        let (x, y, w, h) = place_workspace_with_chrome(area, chrome);
        let outer_w = w + chrome.0;
        let outer_h = h + chrome.1;
        assert!(x >= area.x - 0.01, "外框左侧越界: x={x} area={area:?}");
        assert!(
            x + outer_w <= area.right() + 0.01,
            "外框右侧越界: {} area={area:?}",
            x + outer_w
        );
        assert!(y >= area.y - 0.01, "外框顶部越界: y={y} area={area:?}");
        assert!(
            y + outer_h <= area.bottom() + 0.01,
            "外框底部压任务栏: {} area={area:?}",
            y + outer_h
        );
    }

    #[test]
    fn panel_is_docked_to_the_right_edge() {
        let area = hd();
        let (x, y, w, h) = place_workspace(area);
        assert!(
            (x + w - area.right()).abs() < 0.01,
            "面板右缘必须贴住工作区右缘"
        );
        assert!(y >= area.y);
        assert!(y + h <= area.bottom() + 0.01);
    }

    #[test]
    fn panel_respects_taskbar_work_area() {
        let area = hd_with_taskbar();
        let (_, y, _, h) = place_workspace(area);
        assert!(
            y + h <= area.bottom() + 0.01,
            "面板不得压到任务栏（工作区已扣掉它）"
        );
    }

    #[test]
    fn width_is_within_target_range() {
        let (_, _, w, _) = place_workspace(hd());
        assert!(
            (MIN_WIDTH..=MAX_WIDTH).contains(&w),
            "宽度 {} 超出目标区间",
            w
        );
    }

    #[test]
    fn height_is_within_target_range() {
        let (_, _, _, h) = place_workspace(hd());
        assert!(
            (MIN_HEIGHT..=MAX_HEIGHT).contains(&h),
            "高度 {} 超出目标区间",
            h
        );
    }

    #[test]
    fn negative_coordinate_monitor_is_handled() {
        // 左侧副屏：x 从 -1920 开始
        let area = Rect::new(-1920.0, 0.0, 1920.0, 1040.0);
        let (x, y, w, h) = place_workspace(area);
        assert!(area.right() - (x + w) >= 0.0 && area.right() - (x + w) < 18.0);
        assert!(x >= area.x - 0.01);
        assert!(y >= area.y - 0.01);
        assert!(y + h <= area.bottom() + 0.01);
    }

    #[test]
    fn narrow_work_area_falls_back_to_full_width() {
        // 只有 400px 宽的工作区：面板不能超过它
        let area = Rect::new(0.0, 0.0, 400.0, 800.0);
        let (x, _, w, _) = place_workspace(area);
        assert!(w <= 400.0 + 0.01, "面板宽度 {} 超过工作区", w);
        assert!(x >= area.x - 0.01);
        assert!(area.right() - (x + w) >= 0.0 && area.right() - (x + w) < 18.0);
    }

    #[test]
    fn short_work_area_clamps_height() {
        let area = Rect::new(0.0, 0.0, 1920.0, 500.0);
        let (_, y, _, h) = place_workspace(area);
        assert!(h <= 500.0 + 0.01);
        assert!(y >= area.y - 0.01);
        assert!(y + h <= area.bottom() + 0.01);
    }

    #[test]
    fn outer_frame_stays_inside_work_area_with_chrome() {
        // 150% DPI Windows 11：逻辑标题栏约 30px、左右 DWM 边框合计约 15px
        let chrome = (15.0, 32.0);
        for area in [
            Rect::new(0.0, 0.0, 1280.0, 672.0),
            hd(),
            hd_with_taskbar(),
            Rect::new(-1920.0, -100.0, 1920.0, 1040.0),
            Rect::new(0.0, 0.0, 400.0, 520.0),
        ] {
            let (x, _, w, _) = place_workspace_with_chrome(area, chrome);
            let outer_w = w + chrome.0;
            assert_outer_inside(area, chrome);
            assert!(
                (area.right() - (x + outer_w)).abs() < 20.0 || area.width <= outer_w,
                "外框右缘应贴住工作区右缘"
            );
        }
    }

    #[test]
    fn leaves_bottom_gap_above_taskbar_and_centers_vertically() {
        // 用户本机 1920×1080 @150%：逻辑工作区 1280×672（底部任务栏 48 逻辑 px）
        let area = Rect::new(0.0, 0.0, 1280.0, 672.0);
        let chrome = (15.0, 37.0);
        let (x, y, w, h) = place_workspace_with_chrome(area, chrome);
        let outer_h = h + chrome.1;
        assert!(
            y + outer_h <= area.bottom() - 16.0,
            "底部必须留出可见间距，不得紧贴任务栏: bottom={} area.bottom={}",
            y + outer_h,
            area.bottom()
        );
        assert!(y >= 16.0, "顶部也应留出边距: y={y}");
        assert!(
            w >= 495.0 && w <= TARGET_WIDTH && w / h > 0.80 && w / h < 0.92,
            "150% 缩放矮工作区下面板应保持修长比例且接近常规宽度: w={w} h={h}"
        );
        assert!(x + w + chrome.0 <= area.right() + 0.01);
    }

    #[test]
    fn adapts_width_to_resolution_and_aspect_ratio() {
        let chrome = (15.0, 37.0);
        // 超宽屏逻辑工作区：宽度更宽时面板可适当加宽至 MAX_WIDTH
        let ultra_wide = place_workspace_with_chrome(Rect::new(0.0, 0.0, 2560.0, 1040.0), chrome);
        // 同工作区宽度但高度更矮：宽度受高度×0.78 约束，保持比例协调
        let short_wide = place_workspace_with_chrome(Rect::new(0.0, 0.0, 2560.0, 600.0), chrome);
        // 竖屏窄工作区
        let portrait = place_workspace_with_chrome(Rect::new(0.0, 0.0, 720.0, 1280.0), chrome);
        assert!(ultra_wide.2 >= short_wide.2);
        assert!(short_wide.2 <= (600.0 - chrome.1) * WIDTH_TO_HEIGHT_RATIO + 1.0);
        assert!(portrait.2 <= 720.0);
        assert_outer_inside(Rect::new(0.0, 0.0, 2560.0, 1040.0), chrome);
        assert_outer_inside(Rect::new(0.0, 0.0, 2560.0, 600.0), chrome);
        assert_outer_inside(Rect::new(0.0, 0.0, 720.0, 1280.0), chrome);
    }

    #[test]
    fn taskbar_on_top_left_or_right_is_respected() {
        let chrome = (15.0, 37.0);
        // 顶部任务栏：work_area.y > 0
        assert_outer_inside(Rect::new(0.0, 48.0, 1280.0, 624.0), chrome);
        // 左侧任务栏：work_area.x > 0，外框右缘仍贴右侧工作区边缘
        let left_bar = Rect::new(48.0, 0.0, 1232.0, 672.0);
        assert_outer_inside(left_bar, chrome);
        let (x, _, w, _) = place_workspace_with_chrome(left_bar, chrome);
        assert!(
            left_bar.right() - (x + w + chrome.0) >= -0.01
                && left_bar.right() - (x + w + chrome.0) <= 3.0
        );
        // 右侧任务栏：work_area.right() < monitor.right()
        let right_bar = Rect::new(0.0, 0.0, 1224.0, 672.0);
        assert_outer_inside(right_bar, chrome);
        let (x, _, w, _) = place_workspace_with_chrome(right_bar, chrome);
        assert!(
            right_bar.right() - (x + w + chrome.0) >= -0.01
                && right_bar.right() - (x + w + chrome.0) <= 3.0
        );
    }

    #[test]
    fn extreme_small_work_area_never_exceeds_bounds() {
        for area in [
            Rect::new(0.0, 0.0, 300.0, 220.0),
            Rect::new(0.0, 0.0, 1280.0, 90.0),
            Rect::new(-100.0, -50.0, 260.0, 180.0),
        ] {
            assert_outer_inside(area, (15.0, 37.0));
        }
    }

    #[test]
    fn chrome_zero_matches_legacy_placement() {
        let area = hd_with_taskbar();
        assert_eq!(
            place_workspace(area),
            place_workspace_with_chrome(area, (0.0, 0.0))
        );
    }

    #[test]
    fn panel_never_extends_beyond_work_area_on_any_side() {
        for area in [
            hd(),
            hd_with_taskbar(),
            Rect::new(-1920.0, -200.0, 1920.0, 1200.0),
            Rect::new(0.0, 0.0, 400.0, 500.0),
        ] {
            let (x, y, w, h) = place_workspace(area);
            assert!(x >= area.x - 0.01, "左侧越界");
            assert!(x + w <= area.right() + 0.01, "右侧越界");
            assert!(y >= area.y - 0.01, "顶部越界");
            assert!(y + h <= area.bottom() + 0.01, "底部越界");
        }
    }
}
