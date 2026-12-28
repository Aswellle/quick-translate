// src-tauri/src/system/workspace_geometry.rs
// 右侧工作区的尺寸契约与贴边定位。
//
// 与 popup_geometry 的分工：
//   - popup 是「跟着光标跑」的被动浮窗，位置由光标锚点决定；
//   - 工作区是「贴住屏幕右边缘、纵向铺满工作区」的输入型停靠面板，位置由工作区决定。
// 两者共享 Rect 与 clamp 思路，但定位策略完全不同，因此分开。
//
// 所有函数都是纯函数（输入工作区与目标尺寸，输出逻辑坐标），因此
// 多显示器负坐标、任务栏在四边、面板比工作区还大都能被穷举测试。

use crate::system::popup_geometry::Rect;

/// 最小宽度（逻辑像素）：再窄就放不下语言选择与任务操作
pub const MIN_WIDTH: f64 = 480.0;
/// 最大宽度（大屏上不无限拉伸，保持左侧主工作区充足）
pub const MAX_WIDTH: f64 = 680.0;

/// 期望宽度相对工作区宽度的上限比例：右侧停靠面板最多占工作区宽度约 36%。
const WIDTH_WORK_AREA_RATIO: f64 = 0.36;
/// 期望宽度相对可用客户区高度的比例（0.80）：矮屏上按比例收窄，避免面板过宽。
const WIDTH_TO_HEIGHT_RATIO: f64 = 0.80;

/// 与工作区边缘的留白。贴边但不压到边框阴影。
const EDGE_GAP: f64 = 0.0;
/// 贴右安全余量（逻辑像素）：吸收 1.5x/1.25x 分数 DPI 下客户区/外框像素取整误差，防止外框右缘超出 1px。
const RIGHT_EDGE_FIT_MARGIN: f64 = 2.0;
/// 底部安全余量（逻辑像素）：吸收分数 DPI 下外框高度四舍五入误差，保证外框底边不越过 work_area.bottom。
const BOTTOM_FIT_MARGIN: f64 = 1.0;

/// 工作区允许的最小可用宽度 —— 低于它就退回「整块可用宽度」而不是硬塞。
const MIN_USABLE_WIDTH: f64 = 320.0;

/// 依据可用客户区空间（已扣掉原生标题栏/DWM 边框厚度）计算面板客户区尺寸（逻辑像素）。
///
/// - 高度：恒等于传入的可用客户区高度（即纵向铺满工作区，扣除了标题栏与外框）。
/// - 宽度：取「可用客户区高度 × 0.80」与「工作区宽度 × 0.36」的较小者，夹在 [MIN_WIDTH, MAX_WIDTH]
///   区间内；工作区极窄时按可用宽度收缩，绝不超出可用客户区宽高。
pub fn panel_size(avail_inner: Rect) -> (f64, f64) {
    let inner_w = avail_inner.width.max(0.0);
    let inner_h = avail_inner.height.max(0.0);

    // 高度先算好，宽度比例基于真实可用内高，保证各分辨率下纵横比协调
    let height = inner_h.round();
    let desired_w = (height * WIDTH_TO_HEIGHT_RATIO).min(inner_w * WIDTH_WORK_AREA_RATIO);
    let width_cap = (inner_w * 0.9).max(MIN_USABLE_WIDTH.min(inner_w));
    let width = desired_w
        .clamp(MIN_WIDTH, MAX_WIDTH)
        .min(width_cap)
        .max(MIN_USABLE_WIDTH.min(inner_w))
        .min(inner_w)
        .round();

    (width, height)
}

/// 依据工作区与面板尺寸计算贴右边位置（逻辑像素）。
///
/// 水平：`x = work_area.right() - width - EDGE_GAP`，并钉进工作区。
/// 垂直：铺满工作区高度（超出时钉在 `work_area.y`）。
pub fn dock_right(work_area: Rect, size: (f64, f64)) -> (f64, f64) {
    let (w, h) = size;
    let max_x = (work_area.right() - w - EDGE_GAP).max(work_area.x);
    let max_y = (work_area.bottom() - h).max(work_area.y);
    let y = work_area.y.min(max_y);
    (max_x, y)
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
/// 保证：外框矩形 `[x, x + inner_w + chrome_w] × [y, y + inner_h + chrome_h]` 精确贴合
/// `work_area` 的纵向区间（顶边 = work_area.y，底边 = work_area.bottom，不压任务栏也不留悬空大空隙），
/// 外框右缘贴住 `work_area.right()`（含安全取整余量）。
pub fn place_workspace_with_chrome(work_area: Rect, chrome: (f64, f64)) -> (f64, f64, f64, f64) {
    let chrome_w = chrome.0.max(0.0);
    let chrome_h = chrome.1.max(0.0);

    // 客户区可用宽高：外框宽高严格等于 work_area 宽高，不超出也不悬空
    let inner_w = (work_area.width - chrome_w - RIGHT_EDGE_FIT_MARGIN).max(0.0);
    let raw_inner_h = (work_area.height - chrome_h - BOTTOM_FIT_MARGIN).max(0.0);
    let (w, h) = panel_size(Rect::new(work_area.x, work_area.y, inner_w, raw_inner_h));

    // 外框宽度 = w + chrome_w，外框右缘贴住 work_area.right()（吸收分数 DPI 取整余量）
    let outer_w = w + chrome_w;
    let max_x = (work_area.right() - outer_w - EDGE_GAP).max(work_area.x);
    // 向下取整：宁可右缘内收零点几个像素，也不能因四舍五入把外框推出工作区右缘
    let x = max_x.floor();

    // 纵向铺满工作区：外框顶边对齐 work_area.y，底边 = y + outer_h ≤ work_area.bottom()
    let y = work_area.y;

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
        assert!(area.right() - (x + w) < 20.0, "面板右缘应紧贴工作区右缘");
        assert!(y >= area.y);
        assert!(y + h <= area.bottom() + 0.01);
    }

    #[test]
    fn panel_fills_work_area_height_without_hanging_gaps() {
        let chrome = (15.0, 37.0);
        for (lw, lh) in [
            (1280.0, 672.0),  // 1920×1080 @150%
            (1920.0, 1040.0), // 1920×1080 @100%
            (1920.0, 1160.0), // 1920×1200 @100%
            (2560.0, 1400.0), // 4K @150%
            (1080.0, 1840.0), // 竖屏
            (2560.0, 1040.0), // 21:9 带鱼屏
        ] {
            let area = Rect::new(0.0, 0.0, lw, lh);
            assert_outer_inside(area, chrome);
            let (_, y, w, h) = place_workspace_with_chrome(area, chrome);
            assert!(y.abs() < 0.01, "顶边应贴合工作区顶部: y={y}");
            let bottom_gap = area.bottom() - (y + h + chrome.1);
            assert!(
                bottom_gap >= -0.01 && bottom_gap <= 5.0,
                "底边应贴合工作区底部（不压任务栏、不悬空）: bottom_gap={bottom_gap}"
            );
            assert!(w >= MIN_WIDTH.min(lw) - 0.01 && w <= MAX_WIDTH + 0.01);
            assert!(
                w <= lw * 0.62,
                "宽度不应过宽占据屏幕主体: w={w} work_w={lw}"
            );
        }
    }

    #[test]
    fn width_adapts_smoothly_to_aspect_ratio() {
        let chrome = (15.0, 37.0);
        // 逻辑工作区 1280×672（150%）：宽度受 MIN_WIDTH 约束
        let w_150 = place_workspace_with_chrome(Rect::new(0.0, 0.0, 1280.0, 672.0), chrome).2;
        // 逻辑工作区 1366×728（1366×768 笔记本）：宽度略高于 MIN_WIDTH
        let w_lap = place_workspace_with_chrome(Rect::new(0.0, 0.0, 1366.0, 728.0), chrome).2;
        // 逻辑工作区 1920×1040（100%）：更宽，受 work.width*0.36=691 与 MAX_WIDTH 共同约束
        let w_100 = place_workspace_with_chrome(Rect::new(0.0, 0.0, 1920.0, 1040.0), chrome).2;
        assert!(w_150 <= w_lap && w_lap <= w_100);
        assert_eq!(w_150, MIN_WIDTH);
        assert!(w_100 <= MAX_WIDTH);
    }

    #[test]
    fn negative_coordinate_monitor_is_handled() {
        let area = Rect::new(-1920.0, 0.0, 1920.0, 1040.0);
        let (x, y, w, h) = place_workspace(area);
        assert!(area.right() - (x + w) < 20.0);
        assert!(x >= area.x - 0.01);
        assert!(y >= area.y - 0.01);
        assert!(y + h <= area.bottom() + 0.01);
    }

    #[test]
    fn narrow_work_area_falls_back_to_full_width() {
        let area = Rect::new(0.0, 0.0, 400.0, 800.0);
        let (x, _, w, _) = place_workspace(area);
        assert!(w <= 400.0 + 0.01);
        assert!(x >= area.x - 0.01);
        assert!(area.right() - (x + w) < 20.0);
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
    fn taskbar_on_top_left_or_right_is_respected() {
        let chrome = (15.0, 37.0);
        assert_outer_inside(Rect::new(0.0, 48.0, 1280.0, 624.0), chrome);
        let left_bar = Rect::new(48.0, 0.0, 1232.0, 672.0);
        assert_outer_inside(left_bar, chrome);
        let (x, _, w, _) = place_workspace_with_chrome(left_bar, chrome);
        assert!(left_bar.right() - (x + w + chrome.0) >= -0.01);
        assert!(left_bar.right() - (x + w + chrome.0) <= 3.0);
        let right_bar = Rect::new(0.0, 0.0, 1224.0, 672.0);
        assert_outer_inside(right_bar, chrome);
        let (x, _, w, _) = place_workspace_with_chrome(right_bar, chrome);
        assert!(right_bar.right() - (x + w + chrome.0) <= 3.0);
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
}
