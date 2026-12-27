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

/// 目标宽度（逻辑像素）。
pub const TARGET_WIDTH: f64 = 520.0;
/// 最小宽度：再窄就放不下语言选择与任务操作
pub const MIN_WIDTH: f64 = 480.0;
/// 最大宽度（大屏上不无限拉伸）
pub const MAX_WIDTH: f64 = 560.0;

/// 目标高度（逻辑像素）。
pub const TARGET_HEIGHT: f64 = 800.0;
/// 最小高度
pub const MIN_HEIGHT: f64 = 480.0;
/// 最大高度（防止在超长屏上拉成一条）
pub const MAX_HEIGHT: f64 = 860.0;

/// 与工作区边缘的留白。贴边但不压到边框阴影。
const EDGE_GAP: f64 = 0.0;

/// 工作区允许的最小可用宽度 —— 低于它就退回「整块工作区」而不是硬塞。
const MIN_USABLE_WIDTH: f64 = 320.0;

/// 依据工作区计算面板尺寸。
///
/// 宽度优先取 TARGET_WIDTH，但不小于 MIN_WIDTH、不大于 MAX_WIDTH，
/// 且不超过工作区宽度的 90%（小屏上不能占满整屏）。高度同理。
pub fn panel_size(work_area: Rect) -> (f64, f64) {
    let width_cap = (work_area.width * 0.9).max(MIN_USABLE_WIDTH);
    let width = TARGET_WIDTH
        .clamp(MIN_WIDTH, MAX_WIDTH)
        .min(width_cap)
        .max(MIN_USABLE_WIDTH.min(work_area.width));

    let height = TARGET_HEIGHT
        .clamp(MIN_HEIGHT, MAX_HEIGHT)
        .min(work_area.height);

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
/// 完整落在 `work_area` 内，且外框右缘贴住 `work_area.right()`（避免 `.inner_size`
/// 把面板高度顶满工作区后，原生标题栏再把外框推出工作区压到任务栏）。
pub fn place_workspace_with_chrome(work_area: Rect, chrome: (f64, f64)) -> (f64, f64, f64, f64) {
    let chrome_w = chrome.0.max(0.0);
    let chrome_h = chrome.1.max(0.0);

    // 客户区可用高度必须扣掉原生标题栏与上下边框厚度
    let inner_avail_h = (work_area.height - chrome_h).max(120.0);
    let capped_area = Rect::new(work_area.x, work_area.y, work_area.width, inner_avail_h);
    let (w, h) = panel_size(capped_area);

    // 外框宽度 = w + chrome_w，外框右缘贴住 work_area.right() → 外框左缘 = right - (w + chrome_w)
    let outer_w = w + chrome_w;
    let outer_h = h + chrome_h;
    let max_x = (work_area.right() - outer_w - EDGE_GAP).max(work_area.x);
    let x = max_x;

    let centered_y = work_area.y + (work_area.height - outer_h) / 2.0;
    let max_y = (work_area.bottom() - outer_h).max(work_area.y);
    let y = centered_y.clamp(work_area.y, max_y);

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
        assert!((x + w - area.right()).abs() < 0.01);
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
        assert!((x + w - area.right()).abs() < 0.01);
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
            let (x, y, w, h) = place_workspace_with_chrome(area, chrome);
            let outer_w = w + chrome.0;
            let outer_h = h + chrome.1;
            assert!(x >= area.x - 0.01, "外框左侧越界: x={x}");
            assert!(
                x + outer_w <= area.right() + 0.01,
                "外框右侧越界: {}",
                x + outer_w
            );
            assert!(y >= area.y - 0.01, "外框顶部越界");
            assert!(
                y + outer_h <= area.bottom() + 0.01,
                "外框底部压任务栏: {}",
                y + outer_h
            );
            assert!(
                (x + outer_w - area.right()).abs() < 0.01 || area.width <= outer_w,
                "外框右缘应贴住工作区右缘"
            );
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
