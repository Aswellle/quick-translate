// src-tauri/src/system/translation_flow.rs
// 浮窗的呈现层：建窗、定位、loading / result / error 事件。
//
// Phase 3 起，请求编排（代际、取消、结果闸门、历史入队）已移入
// `system::translation::coordinator`。本模块现在只回答「显示在哪里」，
// 不再回答「这个结果还该不该显示」—— 后者的答案只有一个地方能给，
// 就是 coordinator 的代际闸门。
//
// 依赖方向单向：coordinator → translation_flow，反向没有任何引用。

#[cfg(target_os = "macos")]
use tauri::utils::config::WindowEffectsConfig;
#[cfg(target_os = "macos")]
use tauri::window::{Effect, EffectState, EffectsBuilder};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::system::{popup_geometry, window_effects};
use crate::types::{
    PopupPosition, TranslationErrorPayload, TranslationLoadingPayload, TranslationResult,
    TranslationResultPayload,
};

pub(crate) const POPUP_LABEL: &str = "popup";

/// 浮窗初始逻辑尺寸 —— 取自 popup_geometry（尺寸契约唯一来源，C3）
const POPUP_LOGICAL_W: f64 = popup_geometry::WIDTH_NORMAL;
const POPUP_LOGICAL_H: f64 = popup_geometry::HEIGHT_INITIAL;

/// 浮窗的系统级材质声明（仅 macOS 使用；Windows 由 `window_effects` 直接下发 DWM 属性）。
///
/// 为什么 Windows 不走 `Effect::Acrylic`：
///   1. `window-vibrancy` 的 `apply_acrylic` 在 build ≥ 22523 时虽然也会设
///      `DWMSBT_TRANSIENTWINDOW`，但 Tauri `set_effects` 内层是 `let _ = ...` 丢弃错误，
///      调用方拿不到任何 HRESULT；build < 22523 时它还会退回未文档化的
///      `SetWindowCompositionAttribute`（拖动 / resize 卡顿的已知来源）。
///   2. 直接由 `window_effects` 调 `DwmSetWindowAttribute` 可以拿到真实 HRESULT、读回
///      属性值并显式降级。
///
/// 为什么 Windows builder 也不传 `.effects(...)`：
///   builder 的 effects 与直接 DWM 属性并用会产生两个负责方（builder 先投递一次 Acrylic，
///   之后 reduce 清除时又走另一套 clear 逻辑）。统一由 `window_effects` 一个入口负责。
#[cfg(target_os = "macos")]
pub(crate) fn popup_effects() -> WindowEffectsConfig {
    EffectsBuilder::new()
        // macOS 26+ 的原生 Liquid Glass
        .effect(Effect::LiquidGlassRegular)
        // 回退档：tauri 在 Liquid Glass 返回 UnsupportedPlatformVersion
        // （macOS 15 及以下）时会自动改用这一项。两项必须同时声明，
        // 否则旧系统上窗口完全没有材质
        .effect(Effect::Popover)
        // 注意：EffectState 对 Liquid Glass 无效（Tauri 文档明确 Ignored for Liquid Glass），
        // 只对回退档 Popover（NSVisualEffectView）生效；浮窗 focusable(false) 不是 key window，
        // 跟随窗口活跃态时 Popover 保持 inactive 的较柔和观感。
        .state(EffectState::FollowsWindowActiveState)
        .radius(popup_geometry::POPUP_CORNER_RADIUS)
        .build()
}

/// 从 `AppState.config` 读取 `(theme, reduce_transparency)`（同步非 async 上下文使用，
/// 例如 `on_window_event` 与 `setup`；与 `lib.rs` 中 `config.blocking_read()` 同一纪律）。
pub(crate) fn read_material_theme_config(app: &AppHandle) -> Option<(String, bool)> {
    let state = app.try_state::<crate::state::AppState>()?;
    let cfg = state.config.blocking_read();
    Some((
        cfg.get("theme").unwrap_or_else(|| "system".to_string()),
        cfg.get("reduce_transparency").as_deref() == Some("true"),
    ))
}

/// `read_material_theme_config` 的 async 版本：在 `async fn show_popup_window` 等 Tokio 任务
/// 内用 `.await` 读取 `RwLock`，绝不在 Tokio 运行时上下文里调 `blocking_read()`。
pub(crate) async fn read_material_theme_config_async(app: &AppHandle) -> Option<(String, bool)> {
    let state = app.try_state::<crate::state::AppState>()?;
    let cfg = state.config.read().await;
    Some((
        cfg.get("theme").unwrap_or_else(|| "system".to_string()),
        cfg.get("reduce_transparency").as_deref() == Some("true"),
    ))
}

/// 由 `(theme, reduce_transparency)` 构造初始/同步材质请求。
/// `follow_system` 时 `dark` 取 `system_dark`（窗口当前 OS 主题，tao 在未 `set_theme` 时
/// 返回 `should_use_dark_mode()` / `get_ns_theme()` 的系统结果）。
pub(crate) fn material_request_from_theme_config(
    theme_cfg: Option<(String, bool)>,
    system_dark: bool,
) -> window_effects::MaterialRequest {
    match theme_cfg {
        Some((theme, reduce)) => {
            window_effects::MaterialRequest::from_theme_and_reduced(&theme, reduce, system_dark)
        }
        None => window_effects::MaterialRequest::default_startup(),
    }
}

fn webview_system_is_dark(window: &WebviewWindow) -> bool {
    window.theme().ok() == Some(tauri::Theme::Dark)
}

/// 浮窗窗口的唯一构建入口。
///
/// 三条创建路径（ensure_popup_window / show_popup_window / 未来新增）
/// 共用同一份属性集：透明、无装饰、置顶、免激活。
///
/// 圆角与阴影的唯一几何源约定（本机实机像素验证）：
///   - Windows：builder 显式 `.shadow(false)`。tao 在 `shadow=true` 时会为无边框窗口保留
///     非客户边框 inset（150% DPI 下外框 622×303、客户区 600×290，偏移 +11,+2），DWM 材质画
///     满外框而 CSS 画在客户区，四角叠出白/灰边与错位双圆角；关闭 native shadow 后外框与
///     客户区逐像素重合。窗口外轮廓由 DWM `DWMWCP_ROUND`（原生材质开启时）与 CSS 同源圆角
///     裁切，不依赖 DWM 对自定义透明窗的自动圆角猜测。
///   - 建窗一律先隐藏（`visible(false)`），随后同步应用材质/主题 hint，最后才按需 `show()`，
///     避免「窗口先亮出来、材质后画上去」的首帧透明板。
///   - 各平台 builder 都不传 `.effects(...)`，原生材质统一只由 `window_effects` 一处下发，
///     避免 macOS 创建期 `effects` 与随后 `apply` 两次 clear + 重建玻璃子视图。
fn build_popup_window(
    app: &AppHandle,
    position: (f64, f64),
    visible: bool,
) -> tauri::Result<WebviewWindow> {
    // e2e 隔离：设置 QUICKTRANSLATE_APP_DATA_DIR 时 WebView2 用户数据
    // 落到隔离目录（未启用时 data_directory 不设，行为不变）
    let builder = match crate::isolated_webview_dir() {
        Some(dir) => {
            WebviewWindowBuilder::new(app, POPUP_LABEL, WebviewUrl::App("index.html#popup".into()))
                .data_directory(dir)
        }
        None => {
            WebviewWindowBuilder::new(app, POPUP_LABEL, WebviewUrl::App("index.html#popup".into()))
        }
    };
    // 建窗初始位置属于程序性定位，不能被 WindowEvent::Moved 误记为用户拖拽
    popup_geometry::note_programmatic_position(position.0, position.1);
    let builder = builder
        .title("QuickTranslate")
        .additional_browser_args(crate::system::BROWSER_ARGS)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        // 非激活窗口（Windows 上即 WS_EX_NOACTIVATE）：显示时不抢焦点，
        // 不把用户从正在编辑的地方带走（Phase 8b）
        .focusable(false)
        // 始终隐藏建窗，保证材质先于可见落位
        .visible(false)
        .resizable(false)
        // 透明背景：OS 材质与 CSS 圆角共同生效的前提
        .transparent(true)
        // 显式关闭 native shadow（Windows 下消除 1px 白边与非客户区尺寸偏移）
        .shadow(false)
        .inner_size(POPUP_LOGICAL_W, POPUP_LOGICAL_H)
        .position(position.0, position.1);

    let window = builder.build()?;

    // 在隐藏状态下同步原生材质与主题 hint（Windows 直接同步 DWM 调用；macOS 统一在此投递 set_effects）
    let req = material_request_from_theme_config(
        read_material_theme_config(app),
        webview_system_is_dark(&window),
    );
    let report = window_effects::apply_popup_material_force(&window, req);
    tracing::info!(
        event = "popup_material_capability_detected",
        platform = %report.platform,
        os_version = %report.os_version,
        material = report.material.as_str(),
        status = report.status.as_str(),
        hr = report.native_api_code.as_deref().unwrap_or("-"),
        diagnostic = report.diagnostic_code.as_deref().unwrap_or("-"),
        "浮窗创建时原生材质初始化完成（API 状态，非视觉验收结论）"
    );

    if visible {
        let _ = window.show();
    }

    Ok(window)
}

/// 确保 popup 浮窗已预创建且处于隐藏状态（onboarding 关闭后调用）。
///
/// 只预创建窗口句柄供后续翻译复用、并让 E2E 能拿到主窗口 target；绝不能
/// 在无翻译请求时把浮窗显示在屏幕中央——否则用户跳过向导后会看到一个
/// 空白「等待翻译…」浮窗悬在桌面上。
pub fn ensure_popup_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(POPUP_LABEL) {
        tracing::info!("[ensure_popup] popup 已存在，保持隐藏待命");
        if let Err(e) = window.hide() {
            tracing::warn!("[ensure_popup] 隐藏已有浮窗失败: {}", e);
        }
        return;
    }
    tracing::info!("[ensure_popup] popup 不存在，预创建隐藏浮窗");
    let fallback_pos = compute_popup_position_dpi(app, 400.0, 400.0);
    if let Err(e) = build_popup_window(app, (fallback_pos.x, fallback_pos.y), false) {
        tracing::error!("[ensure_popup] 创建浮窗失败: {}", e);
        app.state::<crate::state::AppState>().runtime.report_popup(
            crate::runtime::ComponentState::Degraded,
            Some("POPUP_CREATE_FAILED"),
        );
    }
}

/// 创建或复用浮窗并显示。**只做窗口操作，不发事件。**
///
/// 事件提交已上移到 `coordinator::commit_popup_show` 的代际闸门内
/// （QT-003）：loading 事件携带 request id，会改变前端的当前请求身份，
/// 因此「发不发」必须由代际闸门原子裁决；本函数只回答「窗口是否显示成功」。
///
/// 失败语义（QT-007）：`show()` 是核心可见性操作 —— 失败必须如实上报
/// （返回 false，运行时层据此置 Degraded），绝不能吞掉后假装显示成功。
/// `set_position` / `set_focusable` 是非关键优化：失败只降级为「位置沿用
/// 上一次 / 焦点态未复位」，浮窗仍然可见，记录 warn 即可，不值得为它们
/// 放弃整次显示。
///
/// 注意 `show()` 返回 Ok 的含义是「显示请求已提交到主线程队列」，而非
/// 「此刻已可见」—— tauri 的窗口操作从非主线程调用时是排队投递的。
/// 立即反查 `is_visible()` 会得到竞态假阴性，因此成功路径以「已提交」
/// 为准，由 `popup_show_passive` 事件与关闭看守在时间线上观测真实可见性。
///
/// 返回 false 表示浮窗没能显示出来 —— 调用方据此上报浮窗组件的健康状态。
pub(crate) async fn show_popup_window(app: &AppHandle, position: &PopupPosition) -> bool {
    // 位置策略：用户拖拽过窗口就沿用拖拽位置，否则按光标锚点重算。
    //
    // 这是「拖到任意位置后被下次翻译冲掉」的修复点。此前每次显示都无条件
    // set_position(光标锚点)，用户摆好的位置在下次复制时立刻失效 —— 对
    // 于习惯把浮窗固定在一角的用户，这等于每次都要重新拖一次。
    // 拖拽位置是显式用户意图，优先级高于「跟着光标跑」的默认行为。
    let target = match popup_geometry::dragged_position() {
        Some(pos) if dragged_position_is_visible(app, pos) => {
            tracing::info!(
                "[show_popup_window] 沿用用户拖拽位置 ({}, {})",
                pos.0,
                pos.1
            );
            pos
        }
        Some(pos) => {
            // 显示器被拔掉/重排后，旧坐标可能落在所有工作区之外。继续复用
            // 会让浮窗出现在看不见的地方；丢弃记忆并回到光标锚点。
            tracing::warn!(
                event = "popup_dragged_position_off_screen",
                "[show_popup_window] 拖拽位置 ({}, {}) 已不在任何显示器工作区，改为光标定位",
                pos.0,
                pos.1
            );
            popup_geometry::forget_dragged();
            (position.x, position.y)
        }
        None => (position.x, position.y),
    };

    if let Some(window) = app.get_webview_window(POPUP_LABEL) {
        tracing::info!("[show_popup_window] 找到 popup，设置位置={:?}", target);
        // 复用已存在窗口也走统一幂等材质入口（签名未变时零原生调用直接返回缓存）。
        let req = material_request_from_theme_config(
            read_material_theme_config_async(app).await,
            webview_system_is_dark(&window),
        );
        window_effects::apply_popup_material(&window, req);
        popup_geometry::note_programmatic_position(target.0, target.1);
        if let Err(e) = window.set_position(tauri::LogicalPosition::new(target.0, target.1)) {
            // 位置失败不阻断显示：浮窗沿用上一次的位置，仍然可见
            tracing::warn!(
                event = "popup_reposition_degraded",
                code = "POPUP_SET_POSITION_FAILED",
                "[show_popup_window] 定位失败（沿用旧位置）: {}",
                e
            );
        }
        // 每次显示都复位为非激活：用户上一次点过浮窗的话，窗口仍是可激活的，
        // 不复位就会在这一轮直接抢走焦点（Phase 8b）
        if let Err(e) = window.set_focusable(false) {
            tracing::warn!(
                event = "popup_reposition_degraded",
                code = "POPUP_SET_FOCUSABLE_FAILED",
                "[show_popup_window] 焦点态复位失败: {}",
                e
            );
        }
        return submit_show(|| window.show());
    }

    tracing::info!("[show_popup_window] popup 不存在，创建新窗口并立即 show()");
    match build_popup_window(app, target, false) {
        Ok(window) => {
            tracing::info!("[show_popup_window] 新窗口创建成功，调用 show()");
            submit_show(|| window.show())
        }
        Err(e) => {
            tracing::error!(
                event = "popup_show_failed",
                code = "POPUP_CREATE_FAILED",
                "[show_popup_window] 创建浮窗失败: {}",
                e
            );
            false
        }
    }
}

/// 提交 show 请求并如实回报结果（QT-007）。
///
/// 失败必须带稳定错误码落地日志 —— 此前的 `let _ = window.show()` 会让
/// 「用户看不到浮窗」与「运行时报告 healthy」同时成立，排查无从下手。
fn submit_show(show: impl FnOnce() -> Result<(), tauri::Error>) -> bool {
    match show() {
        Ok(()) => true,
        Err(e) => {
            tracing::error!(
                event = "popup_show_failed",
                code = "POPUP_SHOW_FAILED",
                "[show_popup_window] show() 提交失败: {}",
                e
            );
            false
        }
    }
}

/// 发送 loading 事件。**必须经 coordinator 的代际闸门调用** ——
/// 本函数不做任何「该不该显示」的判断。
pub(crate) fn emit_loading(app: &AppHandle, position: &PopupPosition, request_id: &str) {
    let _ = app.emit(
        "translation-loading",
        TranslationLoadingPayload {
            position: position.clone(),
            request_id: request_id.to_string(),
        },
    );
}

/// 下发翻译结果。**调用方必须已通过 coordinator 的代际闸门** ——
/// 本函数不做任何「该不该显示」的判断。
pub(crate) fn emit_result(app: &AppHandle, result: &TranslationResult, request_id: &str) {
    let _ = app.emit(
        "translation-result",
        TranslationResultPayload {
            result: result.clone(),
            request_id: request_id.to_string(),
        },
    );
}

pub(crate) fn emit_error(app: &AppHandle, code: &str, message: &str, request_id: &str) {
    let _ = app.emit(
        "translation-error",
        TranslationErrorPayload {
            code: code.to_string(),
            message: message.to_string(),
            request_id: request_id.to_string(),
        },
    );
}

/// DPI 感知的浮窗位置计算（公开，供 coordinator 调用）
///
/// cursor_x/y 是 OS 原生物理像素坐标（GetCursorPos 返回物理像素）。
/// Tauri WebviewWindowBuilder.position() 接受逻辑像素。
/// 必须除以 scale_factor 才能在高 DPI 屏幕（150%/200%）上正确定位。
///
/// 定位策略：计算光标四周可用空间，选择面积最大的方向放置浮窗，
/// 避免遮挡光标附近的目标文本。
///
/// 边界保证全部交给 `popup_geometry::place_popup` —— 那是个纯函数，
/// 多显示器负坐标、任务栏在四边、浮窗比工作区还大都在那里被穷举测试过。
/// 本函数只做三件事：找显示器、把物理坐标换成逻辑坐标、取出工作区。
pub(crate) fn compute_popup_position_dpi(
    app: &AppHandle,
    cursor_x: f64,
    cursor_y: f64,
) -> PopupPosition {
    // 记住锚点：resize 之后要按同一个锚点重新定位，否则结果变高时
    // 窗口只会往下长、下半截跑出屏幕
    popup_geometry::remember_anchor((cursor_x, cursor_y));

    let (scale, monitor_logical, work_area) = desktop_for(app, (cursor_x, cursor_y));
    let popup = popup_geometry::actual_size();

    let (x, y) =
        popup_geometry::place_popup((cursor_x / scale, cursor_y / scale), work_area, popup);

    tracing::info!(
        "[compute_popup_position] cursor=({:.0},{:.0}) work=({:.0},{:.0},{:.0}x{:.0}) popup={:.0}x{:.0} → ({:.0},{:.0})",
        cursor_x / scale,
        cursor_y / scale,
        work_area.x,
        work_area.y,
        work_area.width,
        work_area.height,
        popup.0,
        popup.1,
        x,
        y
    );

    PopupPosition {
        x,
        y,
        monitor_width: monitor_logical.0 as u32,
        monitor_height: monitor_logical.1 as u32,
    }
}

/// 找出光标所在显示器，返回 (scale_factor, 显示器逻辑尺寸, 工作区逻辑矩形)。
///
/// 用 `work_area()` 而不是 `size()`：工作区已经扣掉任务栏等保留区域。
/// 拿整块屏幕定位，浮窗就会压在任务栏底下 —— 这正是此前那个
/// `mon_max_y - 60.0` 想兜住、但只对「底部任务栏 + 100% DPI」成立的场景。
fn desktop_for(app: &AppHandle, cursor: (f64, f64)) -> (f64, (f64, f64), popup_geometry::Rect) {
    let (cursor_x, cursor_y) = cursor;

    let monitor = app.available_monitors().ok().and_then(|monitors| {
        monitors.into_iter().find(|m| {
            let pos = m.position();
            let size = m.size();
            let (mx, my) = (pos.x as f64, pos.y as f64);
            let (mw, mh) = (size.width as f64, size.height as f64);
            cursor_x >= mx && cursor_x < mx + mw && cursor_y >= my && cursor_y < my + mh
        })
    });

    match monitor.as_ref() {
        Some(m) => {
            let s = m.scale_factor();
            let size = m.size();
            let wa = m.work_area();
            (
                s,
                (size.width as f64 / s, size.height as f64 / s),
                popup_geometry::Rect::new(
                    wa.position.x as f64 / s,
                    wa.position.y as f64 / s,
                    wa.size.width as f64 / s,
                    wa.size.height as f64 / s,
                ),
            )
        }
        // 取不到显示器信息（理论上不会发生）：退回一个保守的主屏工作区，
        // 而不是让整条翻译流程失败
        None => (
            1.0,
            (1920.0, 1080.0),
            popup_geometry::Rect::new(0.0, 0.0, 1920.0, 1080.0),
        ),
    }
}

/// 记住的拖拽位置是否仍落在某个显示器工作区内。
///
/// 查询失败时保守返回 true —— 拿不到显示器信息不代表位置失效，宁可沿用
/// 用户位置，也不要在一次查询失败后丢掉它。
fn dragged_position_is_visible(app: &AppHandle, pos: (f64, f64)) -> bool {
    let Ok(monitors) = app.available_monitors() else {
        return true;
    };
    let areas: Vec<popup_geometry::Rect> = monitors
        .iter()
        .map(|m| {
            let s = m.scale_factor();
            let wa = m.work_area();
            popup_geometry::Rect::new(
                wa.position.x as f64 / s,
                wa.position.y as f64 / s,
                wa.size.width as f64 / s,
                wa.size.height as f64 / s,
            )
        })
        .collect();
    areas.is_empty() || popup_geometry::position_on_any_area(pos, &areas)
}

/// 尺寸变化后重新定位：沿用拖拽记忆位置（优先），否则按光标锚点。
///
/// 前端量高 → resize_popup → 窗口变高，此时**必须重新定位**（或确认仍在
/// 工作区内）：Loading 160px 变 Result 480px 时，无论按锚点还是拖拽位置，
/// 都不能让下半截跑到屏幕外。位置优先级与 `show_popup_window` 完全一致。
///
/// 返回 false 表示没有可用位置依据（既无拖拽记忆也无锚点），此时不动作。
pub(crate) fn reposition_popup(app: &AppHandle, width: f64, height: f64) -> bool {
    let Some(window) = app.get_webview_window(POPUP_LABEL) else {
        return false;
    };

    let dragged = match popup_geometry::dragged_position() {
        Some(pos) if dragged_position_is_visible(app, pos) => Some(pos),
        Some(pos) => {
            tracing::warn!(
                event = "popup_dragged_position_off_screen",
                "[reposition_popup] 拖拽位置 ({}, {}) 已不在任何显示器工作区，回退光标定位",
                pos.0,
                pos.1
            );
            popup_geometry::forget_dragged();
            None
        }
        None => None,
    };

    let areas: Vec<popup_geometry::Rect> = app
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| {
            let s = m.scale_factor();
            let wa = m.work_area();
            popup_geometry::Rect::new(
                wa.position.x as f64 / s,
                wa.position.y as f64 / s,
                wa.size.width as f64 / s,
                wa.size.height as f64 / s,
            )
        })
        .collect();

    let (cursor_logical, cursor_area) = match popup_geometry::anchor() {
        Some(cursor) => {
            let (scale, _, work_area) = desktop_for(app, cursor);
            (Some((cursor.0 / scale, cursor.1 / scale)), Some(work_area))
        }
        None => (None, None),
    };

    let Some((x, y)) = popup_geometry::reposition_target(
        dragged,
        cursor_logical,
        cursor_area,
        &areas,
        (width, height),
    ) else {
        return false;
    };

    popup_geometry::note_programmatic_position(x, y);
    if let Err(e) = window.set_position(tauri::LogicalPosition::new(x, y)) {
        tracing::warn!("[reposition_popup] 重新定位失败: {}", e);
        return false;
    }

    tracing::info!(
        event = "popup_repositioned",
        "[reposition_popup] 尺寸 {:.0}x{:.0} → 位置 ({:.0},{:.0})",
        width,
        height,
        x,
        y
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// macOS 必须同时声明 Liquid Glass 与 Popover 回退，且与 window_effects 恢复路径共用同一声明。
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_declares_liquid_glass_with_popover_fallback() {
        let config = popup_effects();
        assert_eq!(
            config.effects,
            vec![Effect::LiquidGlassRegular, Effect::Popover]
        );
        assert_eq!(config.state, Some(EffectState::FollowsWindowActiveState));
        assert_eq!(config.radius, Some(popup_geometry::POPUP_CORNER_RADIUS));
    }

    /// 各平台 builder 均不声明 `.effects(`，原生材质只由 `window_effects` 一处下发，
    /// 且建窗首帧请求来自真实配置而非硬编码 `default_startup()`。
    #[test]
    fn builder_does_not_double_declare_effects_and_uses_config_request() {
        let src = include_str!("translation_flow.rs");
        assert!(src.contains(".shadow(false)"));
        assert!(src.contains("window_effects::apply_popup_material_force"));
        assert!(src.contains("read_material_theme_config(app)"));
        // 排除注释与测试断言字符串本身：builder 链式调用处不得出现 `.effects(`。
        let builder_call = src
            .split("let builder = builder")
            .nth(1)
            .expect("存在 builder 链式调用")
            .split("let window = builder.build()?")
            .next()
            .expect("builder 链式调用闭合");
        assert!(
            !builder_call.contains(".effects("),
            "builder 不得声明 effects，避免与 window_effects 双重投递"
        );
    }

    #[test]
    fn initial_material_request_follows_theme_and_reduce_config() {
        use crate::system::window_effects::MaterialRequest;
        assert_eq!(
            material_request_from_theme_config(Some(("dark".into(), true)), false),
            MaterialRequest {
                dark: true,
                follow_system: false,
                reduced_transparency: true,
            }
        );
        assert_eq!(
            material_request_from_theme_config(Some(("light".into(), false)), true),
            MaterialRequest {
                dark: false,
                follow_system: false,
                reduced_transparency: false,
            }
        );
        assert_eq!(
            material_request_from_theme_config(Some(("system".into(), false)), true),
            MaterialRequest {
                dark: true,
                follow_system: true,
                reduced_transparency: false,
            }
        );
        assert_eq!(
            material_request_from_theme_config(None, true),
            MaterialRequest::default_startup()
        );
    }
}
