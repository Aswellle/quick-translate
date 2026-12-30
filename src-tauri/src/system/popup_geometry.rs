// src-tauri/src/system/popup_geometry.rs
// 浮窗尺寸与位置的唯一来源（C3）
//
// 此前同一套尺寸散布三处且仅靠注释同步：
//   - 前端 PopupWindow.tsx 常量（400 / 520 / 44 / 160）
//   - 后端 resize_popup 的 clamp 边界（280–520 / 40–480）
//   - translation_flow.rs 的初始创建尺寸（400 / 300）
// 改宽度上限时若漏改一处，resize_popup 会静默裁剪，无任何报错。
//
// 现在后端持有权威值，前端启动时通过 get_popup_geometry 查询。
// 后端是唯一真正强制执行的一方（clamp 会裁剪），因此权威归属于此。
//
// Phase 8a 起，**定位**也归到这里：位置计算的边界保证此前靠两个魔数
// （估算高度 300、底部留白 60），与真实窗口尺寸和工作区都无关。

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

/// 标准宽度
pub const WIDTH_NORMAL: f64 = 400.0;
/// 阅读宽度（绿灯切换）
pub const WIDTH_WIDE: f64 = 520.0;
/// 折叠态高度（仅红绿灯标题栏）
pub const HEIGHT_COLLAPSED: f64 = 44.0;
/// 加载态骨架屏高度
pub const HEIGHT_LOADING: f64 = 160.0;
/// 新建窗口时的初始高度（内容到达后由前端量算覆盖）
pub const HEIGHT_INITIAL: f64 = 300.0;

/// clamp 边界：下限刻意略低于 HEIGHT_COLLAPSED，留出边框/缩放余量
pub const MIN_WIDTH: f64 = 280.0;
pub const MAX_WIDTH: f64 = WIDTH_WIDE;
pub const MIN_HEIGHT: f64 = 40.0;
pub const MAX_HEIGHT: f64 = 480.0;

/// 浮窗圆角（逻辑像素）—— 与 globals.css 的 `--qt-popup-radius` 保持一致。
///
/// 为什么从 14 调整为 8：Windows 11 的 DWM `DWMWCP_ROUND`（裁切 Acrylic 矩形背板的原生
/// 圆角）实测曲率约为 8 逻辑像素。若 CSS 用 14px，两条圆弧半径不一致会叠出双重圆角亮边；
/// 统一为 8px 后，DWM 裁切边界与 CSS 圆角重合，四角落点是干净的真实桌面。macOS 的
/// Liquid Glass / Popover 材质层与 CSS 也读取同一个圆角值。
pub const POPUP_CORNER_RADIUS: f64 = 8.0;

/// 浮窗与光标之间的距离
const OFFSET: f64 = 14.0;
/// 所有方向都放不下时的内缩量
const INSET: f64 = 10.0;

/// 下发给前端的尺寸契约
#[derive(Serialize, Clone, Copy)]
pub struct PopupGeometry {
    pub width_normal: f64,
    pub width_wide: f64,
    pub height_collapsed: f64,
    pub height_loading: f64,
    pub min_width: f64,
    pub max_width: f64,
    pub min_height: f64,
    pub max_height: f64,
}

impl PopupGeometry {
    pub const fn current() -> Self {
        Self {
            width_normal: WIDTH_NORMAL,
            width_wide: WIDTH_WIDE,
            height_collapsed: HEIGHT_COLLAPSED,
            height_loading: HEIGHT_LOADING,
            min_width: MIN_WIDTH,
            max_width: MAX_WIDTH,
            min_height: MIN_HEIGHT,
            max_height: MAX_HEIGHT,
        }
    }
}

/// 将任意请求尺寸钳制到合法范围
pub fn clamp_size(width: f64, height: f64) -> (f64, f64) {
    (
        width.clamp(MIN_WIDTH, MAX_WIDTH),
        height.clamp(MIN_HEIGHT, MAX_HEIGHT),
    )
}

// ── 定位 ────────────────────────────────────────────────────────────────

/// 一个矩形（逻辑像素）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> f64 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f64 {
        self.y + self.height
    }
}

/// 把 `(x, y)` 钉进工作区的横轴范围。
///
/// 浮窗比工作区还宽时上界会小于下界 —— 直接 `clamp` 会 panic。
/// 用 `.max(area.x)` 把它钉在工作区左缘，比崩溃合理。
fn clamp_x(x: f64, width: f64, area: Rect) -> f64 {
    x.clamp(area.x, (area.right() - width).max(area.x))
}

fn clamp_y(y: f64, height: f64, area: Rect) -> f64 {
    y.clamp(area.y, (area.bottom() - height).max(area.y))
}

/// 光标位置 + 工作区 + **真实**浮窗尺寸 → 最终位置（逻辑像素）。
///
/// 纯函数（计划第 54 节要求 `clamp_popup_position` 纯函数化）：不碰 Tauri、
/// 不碰 Win32，因此每条边界都能单独断言 —— 多显示器负坐标、任务栏在四边、
/// 浮窗比工作区还大。
///
/// `work_area` 必须是**工作区**而不是整块屏幕。任务栏占用的区域不该用来
/// 放浮窗，否则浮窗会有一截压在任务栏底下。
///
/// `popup` 必须是真实宽高而不是估算值：前端会按内容量高再 resize，
/// 用固定常数参与定位决策，结果一变高下半截就会跑出屏幕。
/// 位置是否落在任一工作区内（左上角判定）。
///
/// 用于校验「用户拖拽后记住的位置」：显示器被拔掉/重排后，旧坐标可能
/// 落在所有屏幕之外，直接复用会让浮窗出现在看不见的地方。
pub fn position_on_any_area(pos: (f64, f64), areas: &[Rect]) -> bool {
    areas
        .iter()
        .any(|a| pos.0 >= a.x && pos.0 < a.right() && pos.1 >= a.y && pos.1 < a.bottom())
}

/// 把浮窗左上角 `(x, y)` 收拢进指定工作区，保证给定尺寸下不越出屏幕/任务栏。
pub fn clamp_into_work_area(pos: (f64, f64), work_area: Rect, popup: (f64, f64)) -> (f64, f64) {
    (
        clamp_x(pos.0, popup.0, work_area),
        clamp_y(pos.1, popup.1, work_area),
    )
}

fn area_containing(pos: (f64, f64), areas: &[Rect]) -> Option<Rect> {
    areas
        .iter()
        .find(|a| pos.0 >= a.x && pos.0 < a.right() && pos.1 >= a.y && pos.1 < a.bottom())
        .copied()
}

/// 尺寸变化后重新定位的目标位置（逻辑像素，纯函数）。
///
/// 与 `show_popup_window` 保持同一位置优先级契约：用户拖拽/点击固化的
/// 位置优先于光标锚点。前端收到 `translation-loading` 后会立刻 `resizePopup`，
/// 若这里只按光标锚点重算，刚恢复出来的拖拽位置会在几十毫秒内被拉回鼠标旁。
///
/// - `dragged` 由调用方先做「仍在可见工作区内」校验（不可见时应已清除记忆）；
///   命中所属工作区时仅做防越界收拢，取不到对应工作区时原样保留坐标；
/// - 无拖拽位置时才按光标锚点 `cursor`（逻辑像素）与 `cursor_area` 计算；
/// - 两者都不可用返回 `None`（调用方不动位置）。
pub fn reposition_target(
    dragged: Option<(f64, f64)>,
    cursor: Option<(f64, f64)>,
    cursor_area: Option<Rect>,
    areas: &[Rect],
    popup: (f64, f64),
) -> Option<(f64, f64)> {
    if let Some(pos) = dragged {
        let target = area_containing(pos, areas)
            .map(|a| clamp_into_work_area(pos, a, popup))
            .unwrap_or(pos);
        return Some(target);
    }
    match (cursor, cursor_area) {
        (Some(c), Some(area)) => Some(place_popup(c, area, popup)),
        _ => None,
    }
}

pub fn place_popup(cursor: (f64, f64), work_area: Rect, popup: (f64, f64)) -> (f64, f64) {
    let (cx, cy) = cursor;
    let (w, h) = popup;

    let can_right = work_area.right() - (cx + OFFSET) >= w;
    let can_left = cx - OFFSET - work_area.x >= w;
    let can_below = work_area.bottom() - (cy + OFFSET) >= h;
    let can_above = cy - OFFSET - work_area.y >= h;

    // 优先方向：右下 → 右上 → 左下 → 左上 → 下方 → 上方 → 右方 → 左方
    let (lx, ly) = if can_right && can_below {
        (cx + OFFSET, cy + OFFSET)
    } else if can_right && can_above {
        (cx + OFFSET, cy - OFFSET - h)
    } else if can_left && can_below {
        (cx - OFFSET - w, cy + OFFSET)
    } else if can_left && can_above {
        (cx - OFFSET - w, cy - OFFSET - h)
    } else if can_below {
        (clamp_x(cx - w / 2.0, w, work_area), cy + OFFSET)
    } else if can_above {
        (clamp_x(cx - w / 2.0, w, work_area), cy - OFFSET - h)
    } else if can_right {
        (cx + OFFSET, clamp_y(cy - h / 2.0, h, work_area))
    } else if can_left {
        (cx - OFFSET - w, clamp_y(cy - h / 2.0, h, work_area))
    } else {
        // 所有方向都放不下 —— 钉在工作区左上角
        (work_area.x + INSET, work_area.y + INSET)
    };

    (clamp_x(lx, w, work_area), clamp_y(ly, h, work_area))
}

// ── 当前浮窗的实际几何 ──────────────────────────────────────────────────
//
// 定位必须以**真实**尺寸与**真实**锚点为准，所以这两项要记下来。
// 放在这里而不是 AppState：它们就是「当前浮窗几何」本身，
// 与尺寸契约同属一个关注点。

/// 最近一次实际生效的浮窗尺寸（逻辑像素，已过 clamp）
static ACTUAL_SIZE: Mutex<Option<(f64, f64)>> = Mutex::new(None);
/// 本次浮窗的定位锚点（屏幕物理像素，与 GetCursorPos 同坐标系）
static ANCHOR: Mutex<Option<(f64, f64)>> = Mutex::new(None);
/// 用户手动拖拽后的窗口位置（逻辑像素）。
///
/// 与 ANCHOR 的区别是语义：ANCHOR 是「这次翻译该出现在哪」的光标依据，
/// DRAGGED 是「用户把它挪到哪了」。用户一旦拖过窗口，后续出现就不该再
/// 按光标重算 —— 那会把用户精心摆好的位置每次复制都冲掉。
static DRAGGED: Mutex<Option<(f64, f64)>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 记录 resize_popup 实际应用下去的尺寸。
pub fn record_actual_size(width: f64, height: f64) {
    *lock(&ACTUAL_SIZE) = Some((width, height));
}

/// 当前浮窗尺寸。还没 resize 过就返回新建窗口时的初始尺寸。
pub fn actual_size() -> (f64, f64) {
    lock(&ACTUAL_SIZE).unwrap_or((WIDTH_NORMAL, HEIGHT_INITIAL))
}

/// 记录本次浮窗的定位锚点（触发翻译时的光标位置）。
pub fn remember_anchor(cursor: (f64, f64)) {
    *lock(&ANCHOR) = Some(cursor);
}

/// 本次浮窗的锚点。浮动窗从未显示过则为 None。
pub fn anchor() -> Option<(f64, f64)> {
    *lock(&ANCHOR)
}

/// 记住用户拖拽后的窗口位置（逻辑像素）。
///
/// 由 `on_window_moved`（窗口移动事件）与 `activate_popup` / 拖拽结束路径调用。
/// 一旦记录，后续浮窗出现优先使用它而不是光标重算 —— 用户摆好的位置比
/// 「跟着光标跑」更符合预期。
pub fn remember_dragged(x: f64, y: f64) {
    *lock(&DRAGGED) = Some((x, y));
}

/// 用户最近一次拖拽到的位置（逻辑像素）。从未拖过则为 None。
pub fn dragged_position() -> Option<(f64, f64)> {
    *lock(&DRAGGED)
}

/// 清除拖拽位置记忆（浮窗被销毁/重建时调用，避免沿用失效坐标）。
pub fn forget_dragged() {
    *lock(&DRAGGED) = None;
}

// ── 用户拖拽位置捕获（WindowEvent::Moved）─────────────────────────────────
//
// 背景：前端只在 WebView 的 `mouseup` 里调 `remember_popup_position_now`，
// 但 Windows 的 `startDragging()` 进入 OS 模态窗口移动循环后，松开左键的
// `WM_LBUTTONUP` 被模态循环直接消费，WebView 根本收不到 `mouseup`（实机
// 事件追踪只有 `mousedown` 和若干 `mousemove`）。结果纯拖拽（拖完不点浮窗）
// 从不写 DRAGGED，下一次触发又回到光标旁。
//
// 因此在后端直接监听浮窗 `WindowEvent::Moved`：凡是真实移动（非后端自己
// set_position / 建窗定位）都写入 DRAGGED。难点是排除程序性定位的移动事件，
// 且 tao 用 `SWP_ASYNCWINDOWPOS` 异步移动窗口、同一目标可能派发多条 Moved，
// 若只消费一次匹配项，紧随的重复 Moved 就会把程序性定位误写成用户拖拽，
// 让浮窗永远卡在原地不再跟随光标。

/// 程序性定位抑制窗口时长：覆盖主线程消息队列延迟与 resize 重定位回波。
const PROGRAMMATIC_MOVE_TTL: Duration = Duration::from_millis(1500);
/// 命中程序性目标的容差（逻辑像素）：吸收「逻辑×缩放四舍五入成物理像素」误差。
const PROGRAMMATIC_MATCH_TOLERANCE: f64 = 2.0;
/// 拖拽记忆日志的最小步长（逻辑像素），避免 OS 模态拖拽逐帧刷日志。
const DRAGGED_LOG_STEP: f64 = 24.0;

static PROGRAMMATIC_GUARD: Mutex<ProgrammaticMoveGuard> = Mutex::new(ProgrammaticMoveGuard::new());
static LAST_DRAG_LOG: Mutex<Option<(f64, f64)>> = Mutex::new(None);

/// 区分「后端程序性定位」与「用户拖动窗口」的状态（可注入时钟，便于纯单测）。
struct ProgrammaticMoveGuard {
    target: Option<((f64, f64), Instant)>,
}

impl ProgrammaticMoveGuard {
    const fn new() -> Self {
        Self { target: None }
    }

    fn note(&mut self, target: (f64, f64), now: Instant) {
        self.target = Some((target, now));
    }

    /// 判断一次 `Moved` 是否属于程序性定位：
    /// - 命中未过期目标（容差内）→ `true`，并**保留**目标记录直到过期，
    ///   以吸收同一程序性定位派发的多条 Moved；
    /// - 偏离目标或已过期 → `false`（视为用户移动），同时清除目标记录，
    ///   保证用户一开始拖动后续位置立刻被记忆。
    fn is_programmatic(&mut self, pos: (f64, f64), now: Instant) -> bool {
        match self.target {
            Some((target, at))
                if now.saturating_duration_since(at) <= PROGRAMMATIC_MOVE_TTL
                    && (pos.0 - target.0).abs() <= PROGRAMMATIC_MATCH_TOLERANCE
                    && (pos.1 - target.1).abs() <= PROGRAMMATIC_MATCH_TOLERANCE =>
            {
                true
            }
            _ => {
                self.target = None;
                false
            }
        }
    }
}

/// 后端调用 `set_position` / 建窗指定位置前登记预期目标（逻辑像素）。
pub fn note_programmatic_position(x: f64, y: f64) {
    lock(&PROGRAMMATIC_GUARD).note((x, y), Instant::now());
}

/// 处理浮窗 `WindowEvent::Moved`（`pos` 为换算后的逻辑像素坐标）。
///
/// 非程序性定位的移动写入拖拽位置记忆并按位移步长限频记录日志。
pub fn on_window_moved(pos: (f64, f64)) {
    on_window_moved_at(pos, Instant::now());
}

fn on_window_moved_at(pos: (f64, f64), now: Instant) {
    if lock(&PROGRAMMATIC_GUARD).is_programmatic(pos, now) {
        return;
    }
    remember_dragged(pos.0, pos.1);

    let mut last_log = lock(&LAST_DRAG_LOG);
    let should_log = match *last_log {
        Some(prev) => {
            (prev.0 - pos.0).abs() >= DRAGGED_LOG_STEP || (prev.1 - pos.1).abs() >= DRAGGED_LOG_STEP
        }
        None => true,
    };
    if should_log {
        *last_log = Some(pos);
        tracing::info!(
            event = "popup_position_remembered",
            "[popup] 记住拖拽位置 ({:.0}, {:.0})",
            pos.0,
            pos.1
        );
    }
}

/// 测试用：清掉跨用例残留的全局状态。
///
/// 这些 static 是进程级的，测试并行跑时互相污染 —— 每个涉及它们的用例
/// 开头都要清一次。
#[cfg(test)]
pub fn reset_state_for_test() {
    *lock(&ACTUAL_SIZE) = None;
    *lock(&ANCHOR) = None;
    *lock(&DRAGGED) = None;
    *lock(&PROGRAMMATIC_GUARD) = ProgrammaticMoveGuard::new();
    *lock(&LAST_DRAG_LOG) = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一块 1920×1080、无任务栏遮挡的工作区
    fn hd() -> Rect {
        Rect::new(0.0, 0.0, 1920.0, 1080.0)
    }

    fn inside(pos: (f64, f64), area: Rect, popup: (f64, f64)) -> bool {
        pos.0 >= area.x - 0.001
            && pos.1 >= area.y - 0.001
            && pos.0 + popup.0 <= area.right() + 0.001
            && pos.1 + popup.1 <= area.bottom() + 0.001
    }

    // ── 契约自洽性（原有）────────────────────────────────────────────────

    /// 前端会用到的每个尺寸都必须能通过 clamp 原样通过，
    /// 否则窗口会被静默裁剪成与前端布局不符的尺寸（C3 要防的正是这个）
    #[test]
    fn frontend_sizes_survive_clamp() {
        for w in [WIDTH_NORMAL, WIDTH_WIDE] {
            for h in [HEIGHT_COLLAPSED, HEIGHT_LOADING, HEIGHT_INITIAL] {
                assert_eq!(
                    clamp_size(w, h),
                    (w, h),
                    "尺寸 {}x{} 被 clamp 改写，前后端契约不一致",
                    w,
                    h
                );
            }
        }
    }

    #[test]
    fn position_on_any_area_handles_edges_and_negative_monitors() {
        let hd = hd();
        assert!(position_on_any_area((0.0, 0.0), &[hd]));
        assert!(position_on_any_area((1919.0, 1079.0), &[hd]));
        assert!(!position_on_any_area((1920.0, 0.0), &[hd]));
        assert!(!position_on_any_area((-1.0, 0.0), &[hd]));
        assert!(!position_on_any_area((100.0, 100.0), &[]));

        let left = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);
        assert!(position_on_any_area((-100.0, 100.0), &[hd, left]));
    }

    #[test]
    fn clamp_bounds_are_ordered() {
        assert!(MIN_WIDTH < MAX_WIDTH);
        assert!(MIN_HEIGHT < MAX_HEIGHT);
        assert!(MIN_HEIGHT <= HEIGHT_COLLAPSED);
    }

    #[test]
    fn clamp_rejects_out_of_range() {
        assert_eq!(clamp_size(100.0, 10.0), (MIN_WIDTH, MIN_HEIGHT));
        assert_eq!(clamp_size(9999.0, 9999.0), (MAX_WIDTH, MAX_HEIGHT));
    }

    // ── 定位：优选方向 ───────────────────────────────────────────────────

    #[test]
    fn room_below_right_places_it_below_right() {
        let pos = place_popup((500.0, 500.0), hd(), (400.0, 300.0));
        assert_eq!(pos, (500.0 + OFFSET, 500.0 + OFFSET));
    }

    /// 右下都放不下 → 翻到左上
    #[test]
    fn bottom_right_corner_flips_to_above_left() {
        let a = hd();
        let popup = (400.0, 300.0);
        let pos = place_popup((a.right() - 5.0, a.bottom() - 5.0), a, popup);
        assert!(inside(pos, a, popup), "{:?} 跑出工作区", pos);
    }

    #[test]
    fn near_right_edge_flips_left() {
        let a = hd();
        let popup = (400.0, 200.0);
        let pos = place_popup((a.right() - 50.0, 400.0), a, popup);
        assert!(
            pos.0 + popup.0 <= a.right() + 0.001,
            "右侧放不下时应翻到左侧，实际 x={}",
            pos.0
        );
    }

    #[test]
    fn near_bottom_edge_flips_above() {
        let a = hd();
        let popup = (400.0, 300.0);
        let pos = place_popup((500.0, a.bottom() - 50.0), a, popup);
        assert!(
            pos.1 + popup.1 <= a.bottom() + 0.001,
            "下方放不下时应翻到上方，实际 y={}",
            pos.1
        );
    }

    // ── 定位：工作区而非整块屏幕 ─────────────────────────────────────────

    /// 任务栏在下方：工作区底边低于屏幕底边，浮窗绝不能压到任务栏上
    #[test]
    fn never_overlaps_a_bottom_taskbar() {
        // 1920×1080 屏幕，底部 48px 任务栏 → 工作区高 1032
        let a = Rect::new(0.0, 0.0, 1920.0, 1032.0);
        let popup = (400.0, 480.0); // 浮窗顶到最大高度

        for cursor_y in [900.0, 1000.0, 1030.0] {
            let pos = place_popup((800.0, cursor_y), a, popup);
            assert!(
                pos.1 + popup.1 <= a.bottom() + 0.001,
                "cursor_y={} 时浮窗压到了任务栏：y={} h={}",
                cursor_y,
                pos.1,
                popup.1
            );
        }
    }

    /// 任务栏在左侧：工作区左缘 x=80，浮窗不能跑到负 x 去
    #[test]
    fn never_overlaps_a_left_taskbar() {
        let a = Rect::new(80.0, 0.0, 1840.0, 1080.0);
        let popup = (400.0, 300.0);
        let pos = place_popup((100.0, 500.0), a, popup);
        assert!(pos.0 >= a.x, "浮窗压到了左侧任务栏：x={}", pos.0);
        assert!(inside(pos, a, popup));
    }

    /// 任务栏在上方：工作区顶边 y=40
    #[test]
    fn never_overlaps_a_top_taskbar() {
        let a = Rect::new(0.0, 40.0, 1920.0, 1040.0);
        let popup = (400.0, 300.0);
        let pos = place_popup((500.0, 45.0), a, popup);
        assert!(pos.1 >= a.y, "浮窗压到了上方任务栏：y={}", pos.1);
        assert!(inside(pos, a, popup));
    }

    /// 任务栏在右侧：工作区右缘 1840（计划第 21 节矩阵中此前缺的一格）。
    /// 光标贴近右缘时浮窗必须翻到左侧或被 clamp 回工作区内。
    #[test]
    fn never_overlaps_a_right_taskbar() {
        let a = Rect::new(0.0, 0.0, 1840.0, 1080.0);
        let popup = (400.0, 300.0);
        for cursor_x in [1700.0, 1800.0, 1838.0] {
            let pos = place_popup((cursor_x, 500.0), a, popup);
            assert!(
                pos.0 + popup.0 <= a.right() + 0.001,
                "cursor_x={} 时浮窗压到了右侧任务栏：x={} w={}",
                cursor_x,
                pos.0,
                popup.0
            );
            assert!(inside(pos, a, popup));
        }
    }

    // ── 定位：多显示器负坐标 ─────────────────────────────────────────────

    /// 左侧副屏：工作区整体位于负坐标。此前的实现假设 `0 <= x < screen_width`，
    /// 在这种布局下会把浮窗强制拉回主屏。
    #[test]
    fn works_on_a_negative_coordinate_monitor() {
        let a = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let popup = (400.0, 300.0);

        let pos = place_popup((-1000.0, 500.0), a, popup);

        assert!(inside(pos, a, popup), "{:?} 跑出了负坐标工作区", pos);
        assert!(
            pos.0 < 0.0,
            "浮窗应留在副屏上，实际 x={}（被拉回主屏了）",
            pos.0
        );
    }

    /// 副屏在主屏右侧
    #[test]
    fn works_on_a_monitor_to_the_right() {
        let a = Rect::new(1920.0, 0.0, 2560.0, 1440.0);
        let popup = (400.0, 300.0);
        let pos = place_popup((2400.0, 700.0), a, popup);
        assert!(inside(pos, a, popup));
        assert!(pos.0 >= 1920.0);
    }

    // ── 定位：退化情形 ───────────────────────────────────────────────────

    /// 浮窗比工作区还大：必须钉在左上角，绝不能 panic 也不能跑到外面
    #[test]
    fn popup_larger_than_the_work_area_is_pinned_not_panicking() {
        let tiny = Rect::new(0.0, 0.0, 200.0, 100.0);
        let popup = (400.0, 300.0);

        let pos = place_popup((100.0, 50.0), tiny, popup);

        assert_eq!(pos, (tiny.x, tiny.y), "放不下时应钉在工作区左上角");
        // 注意：此时浮窗必然超出工作区 —— 那是工作区太小的客观事实，
        // 能保证的是位置不越界、且不 panic
        assert!(pos.0 >= tiny.x && pos.1 >= tiny.y);
    }

    /// 极端情形：光标在工作区外的负坐标（多屏交界的瞬间）
    #[test]
    fn cursor_outside_the_work_area_still_yields_a_valid_position() {
        let a = hd();
        let popup = (400.0, 300.0);
        for cursor in [(-500.0, -500.0), (5000.0, 5000.0), (-1.0, 500.0)] {
            let pos = place_popup(cursor, a, popup);
            assert!(
                inside(pos, a, popup),
                "cursor={:?} → {:?} 越界",
                cursor,
                pos
            );
        }
    }

    /// 穷举一批光标位置，任何情况下都不能越界
    #[test]
    fn position_is_always_inside_the_work_area() {
        let areas = [
            hd(),
            Rect::new(-1920.0, 0.0, 1920.0, 1080.0),
            Rect::new(0.0, 0.0, 1920.0, 1032.0),
            Rect::new(80.0, 40.0, 1840.0, 1000.0),
        ];
        let popups = [
            (WIDTH_NORMAL, HEIGHT_COLLAPSED),
            (WIDTH_NORMAL, HEIGHT_INITIAL),
            (WIDTH_NORMAL, MAX_HEIGHT),
            (WIDTH_WIDE, MAX_HEIGHT),
        ];

        for area in areas {
            for popup in popups {
                for cx in [
                    -2000.0,
                    area.x,
                    area.x + 1.0,
                    area.right() / 2.0,
                    area.right(),
                    3000.0,
                ] {
                    for cy in [
                        area.y,
                        area.y + 1.0,
                        area.bottom() / 2.0,
                        area.bottom(),
                        3000.0,
                    ] {
                        let pos = place_popup((cx, cy), area, popup);
                        assert!(
                            inside(pos, area, popup),
                            "area={:?} popup={:?} cursor=({},{}) → {:?} 越界",
                            area,
                            popup,
                            cx,
                            cy,
                            pos
                        );
                    }
                }
            }
        }
    }

    // ── 实际尺寸记账 ─────────────────────────────────────────────────────

    #[test]
    fn actual_size_defaults_to_the_initial_window_size() {
        reset_state_for_test();
        assert_eq!(actual_size(), (WIDTH_NORMAL, HEIGHT_INITIAL));
    }

    #[test]
    fn recorded_size_is_returned() {
        reset_state_for_test();
        record_actual_size(400.0, 236.0);
        assert_eq!(actual_size(), (400.0, 236.0));
        reset_state_for_test();
    }

    #[test]
    fn anchor_is_none_until_recorded() {
        reset_state_for_test();
        assert_eq!(anchor(), None);
        remember_anchor((123.0, 456.0));
        assert_eq!(anchor(), Some((123.0, 456.0)));
        reset_state_for_test();
    }

    // ── resize 后重定位：拖拽记忆优先于光标锚点 ──────────────────────────

    #[test]
    fn reposition_keeps_dragged_position_instead_of_jumping_to_cursor() {
        let a = hd();
        let dragged = (260.0, 192.0);
        let cursor = (920.0, 257.0); // 用户点「仍然翻译」或快捷键触发处的光标
        let target = reposition_target(
            Some(dragged),
            Some(cursor),
            Some(a),
            &[a],
            (WIDTH_WIDE, HEIGHT_LOADING),
        );
        assert_eq!(target, Some(dragged), "resize 不得把拖拽位置拉回光标旁");
    }

    #[test]
    fn reposition_clamps_growing_dragged_window_away_from_bottom_edge() {
        let a = Rect::new(0.0, 0.0, 1920.0, 1032.0);
        // 靠近底边的拖拽位置：Loading 160 放得下，Result 480 会把底边顶出工作区
        let dragged = (300.0, 1000.0 - 160.0);
        let target = reposition_target(
            Some(dragged),
            Some((1200.0, 300.0)),
            Some(a),
            &[a],
            (WIDTH_WIDE, 480.0),
        )
        .expect("有拖拽位置必有目标");
        assert!(inside(target, a, (WIDTH_WIDE, 480.0)));
        assert!(target.0 >= a.x);
    }

    #[test]
    fn reposition_uses_cursor_anchor_when_no_dragged_position() {
        let a = hd();
        let target = reposition_target(None, Some((500.0, 500.0)), Some(a), &[a], (400.0, 300.0));
        assert_eq!(target, Some(place_popup((500.0, 500.0), a, (400.0, 300.0))));
    }

    #[test]
    fn reposition_returns_none_without_dragged_or_anchor() {
        let a = hd();
        assert_eq!(
            reposition_target(None, None, None, &[a], (400.0, 300.0)),
            None
        );
        assert_eq!(
            reposition_target(None, Some((500.0, 500.0)), None, &[a], (400.0, 300.0)),
            None
        );
    }

    // ── WindowEvent::Moved 区分程序性定位与用户拖拽 ─────────────────────────

    #[test]
    fn programmatic_guard_ignores_target_and_its_duplicate_echoes() {
        let mut guard = ProgrammaticMoveGuard::new();
        let t0 = Instant::now();
        guard.note((699.0, 374.0), t0);

        // 同一程序性定位在窗口期内派发多条 Moved（含物理像素取整 ±1 偏差）
        // 都必须忽略，且不能把目标记录提前消费掉。
        assert!(guard.is_programmatic((699.0, 374.0), t0 + Duration::from_millis(10)));
        assert!(guard.is_programmatic((700.0, 373.0), t0 + Duration::from_millis(40)));
        assert!(guard.is_programmatic((699.0, 374.0), t0 + Duration::from_millis(800)));
        // 没有用户拖动时拖拽记忆保持为空
        assert!(guard.is_programmatic((700.0, 375.0), t0 + Duration::from_millis(1499)));
    }

    #[test]
    fn programmatic_guard_releases_immediately_when_user_drags_away() {
        let mut guard = ProgrammaticMoveGuard::new();
        let t0 = Instant::now();
        guard.note((699.0, 374.0), t0);

        // 用户在抑制窗口期内开始拖动：偏离目标超过容差即视为用户移动，
        // 且后续位置即使回到目标附近也不再被当作程序性回波忽略。
        assert!(!guard.is_programmatic((710.0, 374.0), t0 + Duration::from_millis(30)));
        assert!(!guard.is_programmatic((699.0, 374.0), t0 + Duration::from_millis(60)));
        assert!(!guard.is_programmatic((701.0, 375.0), t0 + Duration::from_millis(80)));
    }

    #[test]
    fn programmatic_guard_expires_after_ttl() {
        let mut guard = ProgrammaticMoveGuard::new();
        let t0 = Instant::now();
        guard.note((100.0, 200.0), t0);

        assert!(guard.is_programmatic((100.0, 200.0), t0 + PROGRAMMATIC_MOVE_TTL));
        assert!(!guard.is_programmatic(
            (100.0, 200.0),
            t0 + PROGRAMMATIC_MOVE_TTL + Duration::from_millis(1)
        ));
    }

    #[test]
    fn on_window_moved_records_user_drag_but_not_programmatic_set_position() {
        reset_state_for_test();
        let t0 = Instant::now();

        // 后端 set_position 到光标锚点 → 不写入 DRAGGED
        lock(&PROGRAMMATIC_GUARD).note((1090.0, 690.0), t0);
        on_window_moved_at((1090.0, 690.0), t0 + Duration::from_millis(5));
        assert_eq!(dragged_position(), None);

        // 用户纯拖拽到另一处（OS 模态循环吞掉前端 mouseup，也没有 activate）→ 写入 DRAGGED
        on_window_moved_at((538.0, 259.0), t0 + Duration::from_millis(600));
        assert_eq!(dragged_position(), Some((538.0, 259.0)));

        reset_state_for_test();
    }

    #[test]
    fn reposition_keeps_dragged_on_secondary_monitor_when_cursor_on_main() {
        let main = hd();
        let left = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let dragged = (-1500.0, 200.0);
        let target = reposition_target(
            Some(dragged),
            Some((900.0, 500.0)),
            Some(main),
            &[main, left],
            (WIDTH_WIDE, 480.0),
        );
        assert_eq!(
            target,
            Some(dragged),
            "副屏上的拖拽位置不能被拉进主屏工作区"
        );
    }
}
