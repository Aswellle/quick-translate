// src-tauri/src/system/tray.rs
// 系统托盘初始化、菜单构建、动态刷新、事件处理

use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, WebviewUrl, WebviewWindowBuilder,
};

use crate::commands::config::emit_config_changed;
use crate::error::AppError;
use crate::runtime::{ComponentState, RuntimeHealth, RuntimeStatusSnapshot};
use crate::state::AppState;
use crate::types::ProviderInfo;

/// 托盘图标的唯一 ID，用于后续通过 app.tray_by_id() 找回实例
const TRAY_ID: &str = "main";

/// 初始化系统托盘（在 lib.rs setup 中调用一次）
/// setup() 为同步上下文，blocking_read() 在此处安全。
pub fn init(app: &AppHandle) -> Result<(), AppError> {
    let state = app.state::<AppState>();
    let current_provider = state
        .config
        .blocking_read()
        .get("provider")
        .unwrap_or_else(|| "google".to_string());
    let current_lang = state
        .config
        .blocking_read()
        .get("target_lang")
        .unwrap_or_else(|| "zh".to_string());
    let clipboard_enabled = state
        .config
        .blocking_read()
        .get("clipboard_monitor_enabled")
        .map(|v| v == "true")
        .unwrap_or(true);

    // 获取提供者列表以显示可用性（setup 阶段已注册完毕，sync 安全）
    let providers = state.translator.list_providers_sync();
    tracing::info!(
        "[tray::init] clipboard_monitor_enabled={} (from config)",
        clipboard_enabled
    );

    let menu = build_menu(
        app,
        &current_provider,
        &current_lang,
        clipboard_enabled,
        &providers,
    )?;

    // 此前从未给托盘设置图标 —— Windows 的通知区域拿不到 HICON，
    // 托盘位置就一直渲染为一片空白。使用打包时嵌入的默认应用图标
    //（tauri.conf.json bundle.icon 的 icon.ico，随图标更新自动跟随）。
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("QuickTranslate")
        .on_menu_event(|app, event| {
            handle_menu_event(app, event.id.as_ref());
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                // 左键单击托盘图标：打开翻译历史。Windows 用户对托盘图标
                // 的肌肉记忆是左键就有反应 —— 此前这里完全无操作，应用
                // 的全部功能都要先右键才能看到
                if let Some(app) = tray.app_handle().get_webview_window("history") {
                    super::window_util::show_and_focus(&app);
                } else {
                    open_history_window(tray.app_handle());
                }
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder
        .build(app)
        .map_err(|e| AppError::WindowError(format!("托盘初始化失败: {}", e)))?;

    tracing::info!(
        "系统托盘已初始化（clipboard_enabled={}）",
        clipboard_enabled
    );
    Ok(())
}

/// 动态刷新托盘菜单（切换 provider / target_lang 后调用）
///
/// async 版本：避免在 Tokio runtime 线程中调用 blocking_read() 导致 panic。
pub async fn refresh_menu(app: &AppHandle) {
    let state = app.state::<AppState>();
    let cfg = state.config.read().await;
    let current_provider = cfg.get("provider").unwrap_or_else(|| "google".to_string());
    let current_lang = cfg.get("target_lang").unwrap_or_else(|| "zh".to_string());
    let clipboard_enabled = cfg
        .get("clipboard_monitor_enabled")
        .map(|v| v == "true")
        .unwrap_or(true);
    drop(cfg);

    let providers = state.translator.list_providers().await;
    tracing::info!("[refresh_menu] clipboard_enabled={}", clipboard_enabled);

    match build_menu(
        app,
        &current_provider,
        &current_lang,
        clipboard_enabled,
        &providers,
    ) {
        Ok(new_menu) => {
            if let Some(tray) = app.tray_by_id(TRAY_ID) {
                if let Err(e) = tray.set_menu(Some(new_menu)) {
                    tracing::warn!("托盘菜单刷新失败: {}", e);
                } else {
                    tracing::info!("[refresh_menu] 菜单刷新成功");
                }
            }
        }
        Err(e) => {
            tracing::warn!("托盘菜单构建失败: {}", e);
        }
    }
}

/// 构建托盘右键菜单（接收已读好的配置值，不再自行访问 RwLock）
fn build_menu(
    app: &AppHandle,
    current_provider: &str,
    current_lang: &str,
    clipboard_monitor_enabled: bool,
    providers: &[ProviderInfo],
) -> Result<Menu<tauri::Wry>, AppError> {
    // ---- 翻译源子菜单（⚠ 标记需要 API Key 但尚未配置的服务）----
    let providers_meta = [
        ("deepl", "DeepL"),
        ("tencent", "腾讯翻译"),
        ("baidu", "百度翻译"),
        ("youdao", "有道翻译"),
        ("google", "Google Translate"),
    ];

    let provider_items: Vec<MenuItem<tauri::Wry>> = providers_meta
        .iter()
        .map(|(id, label)| {
            let check = if *id == current_provider { "✓" } else { "  " };
            // 找到对应的运行时 provider 信息，判断是否已配置凭证
            let is_unavailable = providers
                .iter()
                .find(|p| p.id == *id)
                .map(|p| p.requires_api_key && !p.is_available)
                .unwrap_or(false);
            let suffix = if is_unavailable { " ⚠" } else { "" };
            let display = format!("{} {}{}", check, label, suffix);
            MenuItem::with_id(app, format!("provider:{}", id), display, true, None::<&str>)
                .map_err(|e| AppError::WindowError(e.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let provider_items_ref: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = provider_items
        .iter()
        .map(|i| i as &dyn tauri::menu::IsMenuItem<tauri::Wry>)
        .collect();

    // 与设置页「翻译源」Tab 同名：同一概念此前在托盘叫「翻译服务」、
    // 设置行叫「默认翻译源」，三种叫法徒增查找成本
    let provider_submenu = Submenu::with_items(app, "翻译源", true, &provider_items_ref)
        .map_err(|e| AppError::WindowError(e.to_string()))?;

    // ---- 目标语言子菜单 ----
    let languages = [
        ("zh", "🇨🇳 简体中文"),
        ("en", "🇺🇸 English"),
        ("ja", "🇯🇵 日本語"),
        ("ko", "🇰🇷 한국어"),
        ("fr", "🇫🇷 Français"),
        ("de", "🇩🇪 Deutsch"),
        ("es", "🇪🇸 Español"),
        ("ru", "🇷🇺 Русский"),
    ];

    let lang_items: Vec<MenuItem<tauri::Wry>> = languages
        .iter()
        .map(|(code, label)| {
            let display = if *code == current_lang {
                format!("✓ {}", label)
            } else {
                format!("   {}", label)
            };
            MenuItem::with_id(app, format!("lang:{}", code), display, true, None::<&str>)
                .map_err(|e| AppError::WindowError(e.to_string()))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let lang_items_ref: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = lang_items
        .iter()
        .map(|i| i as &dyn tauri::menu::IsMenuItem<tauri::Wry>)
        .collect();

    let lang_submenu = Submenu::with_items(app, "目标语言", true, &lang_items_ref)
        .map_err(|e| AppError::WindowError(e.to_string()))?;

    // ---- 状态区（计划第 27 节）----
    //
    // 只读本地运行时状态。托盘菜单里绝不发网络请求 —— 打开菜单是个
    // 高频动作，而状态早就在内存里了。
    let status = app.state::<AppState>().runtime.snapshot();
    let status_item = MenuItem::with_id(
        app,
        "runtime_status",
        status_headline(status.overall),
        false,
        None::<&str>,
    )
    .map_err(|e| AppError::WindowError(e.to_string()))?;

    let mut status_items: Vec<Box<dyn tauri::menu::IsMenuItem<tauri::Wry>>> =
        vec![Box::new(status_item)];
    for line in status_details(&status) {
        status_items.push(Box::new(
            MenuItem::with_id(app, "runtime_detail", line, false, None::<&str>)
                .map_err(|e| AppError::WindowError(e.to_string()))?,
        ));
    }
    let status_separator =
        PredefinedMenuItem::separator(app).map_err(|e| AppError::WindowError(e.to_string()))?;

    // ---- 剪贴板监控开关 ----
    let clip_check = if clipboard_monitor_enabled {
        "✓"
    } else {
        "  "
    };
    let clip_label = format!(
        "{} 剪贴板监控{}",
        clip_check,
        clipboard_suffix(status.clipboard.state)
    );
    let clipboard_item = MenuItem::with_id(
        app,
        "clipboard_monitor_toggle",
        clip_label,
        true,
        None::<&str>,
    )
    .map_err(|e| AppError::WindowError(e.to_string()))?;

    // ---- 主菜单 ----
    // 手动翻译入口（计划 Task 09）：产品不局限于剪贴板自动触发。
    // 打开独立小窗，与剪贴板路径共用同一翻译核心；popup 若在显示，
    // 由 popup_watch 的前台轮询自然关闭（被动窗失焦即退场），无需在此处理。
    let manual_item = MenuItem::with_id(app, "manual_translate", "手动翻译…", true, None::<&str>)
        .map_err(|e| AppError::WindowError(e.to_string()))?;

    let history_item = MenuItem::with_id(app, "history", "翻译历史", true, None::<&str>)
        .map_err(|e| AppError::WindowError(e.to_string()))?;

    let settings_item = MenuItem::with_id(app, "settings", "设置", true, None::<&str>)
        .map_err(|e| AppError::WindowError(e.to_string()))?;

    let separator =
        PredefinedMenuItem::separator(app).map_err(|e| AppError::WindowError(e.to_string()))?;

    let version = app.package_info().version.to_string();
    let about_label = format!("QuickTranslate v{}", version);
    let about_item = MenuItem::with_id(app, "about", about_label, false, None::<&str>)
        .map_err(|e| AppError::WindowError(e.to_string()))?;

    let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)
        .map_err(|e| AppError::WindowError(e.to_string()))?;

    // 配置翻译源的常驻入口（计划第 5 节跳过向导的兜底路径）：
    // 无论用户是否完成了首次向导，托盘里永远有一条直达密钥配置的路。
    let provider_config_item =
        MenuItem::with_id(app, "provider_config", "配置翻译源…", true, None::<&str>)
            .map_err(|e| AppError::WindowError(e.to_string()))?;

    let mut items: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = Vec::new();
    for item in &status_items {
        items.push(item.as_ref());
    }
    items.push(&status_separator);
    items.push(&provider_submenu);
    items.push(&provider_config_item);
    items.push(&lang_submenu);
    items.push(&manual_item);
    items.push(&history_item);
    items.push(&settings_item);
    items.push(&clipboard_item);
    items.push(&separator);
    items.push(&about_item);
    items.push(&quit_item);

    Menu::with_items(app, &items).map_err(|e| AppError::WindowError(e.to_string()))
}

/// 托盘顶部那一行总状态（计划第 27 节）。
///
/// 用「部分功能异常」而不是「已损坏」之类的词：故障的 provider 只该
/// 影响它自己那一行，不该让整个应用看起来像坏了（计划第 28 节的同一条原则）。
fn status_headline(health: RuntimeHealth) -> &'static str {
    match health {
        RuntimeHealth::Healthy => "● 正常运行",
        RuntimeHealth::Degraded => "● 部分功能异常",
        RuntimeHealth::Recovering => "● 正在恢复…",
    }
}

/// 剪贴板开关项上的状态后缀。健康时不加任何字，保持菜单干净。
fn clipboard_suffix(state: ComponentState) -> &'static str {
    match state {
        ComponentState::Degraded => "  ⚠ 暂时异常",
        ComponentState::Recovering => "  ⚠ 自动恢复中…",
        // Disabled 由前面的 ✓ 空格已经表达，健康则无需提示
        ComponentState::Healthy | ComponentState::Disabled => "",
    }
}

/// 出问题时才追加的说明行。健康时返回空 —— 一个正常的应用不该在托盘里
/// 铺满「一切正常」的噪音。
fn status_details(status: &RuntimeStatusSnapshot) -> Vec<String> {
    let mut lines = Vec::new();

    if status.network.state == ComponentState::Degraded {
        lines.push("  ⚠ 翻译服务暂时不可用，将自动恢复".to_string());
    }
    if status.storage.state == ComponentState::Degraded {
        lines.push("  ⚠ 历史记录暂时无法写入".to_string());
    }
    if status.popup.state == ComponentState::Degraded {
        lines.push("  ⚠ 浮窗显示异常".to_string());
    }

    lines
}

/// 处理托盘菜单点击事件
fn handle_menu_event(app: &AppHandle, event_id: &str) {
    tracing::debug!("托盘菜单事件: {}", event_id);

    // setup 阶段注册完毕后同步读取 provider 可用性（与 build_menu 同源）
    fn state_ready_providers(app: &AppHandle) -> Vec<ProviderInfo> {
        app.state::<AppState>().translator.list_providers_sync()
    }

    match event_id {
        "settings" => open_settings_window(app),
        "provider_config" => open_provider_settings(app),
        "manual_translate" => open_manual_translate_window(app),
        "history" => open_history_window(app),
        "quit" => {
            tracing::info!("用户退出应用");
            app.exit(0);
        }
        "about" => { /* 版本号已直接展示在菜单项 label 中，此处无需操作 */ }
        "clipboard_monitor_toggle" => {
            toggle_clipboard_monitor(app.clone());
        }
        id if id.starts_with("provider:") => {
            let provider_id = id["provider:".len()..].to_string();
            // ⚠ 未配置的翻译源不切换：切换成功只会让托盘打上 ✓，随后每次
            // 翻译都静默降级或报认证错误。改为直达它的密钥配置页 —— 用户
            // 点 ⚠ 项的真实意图几乎总是「我想配它」。
            let needs_key_but_unconfigured = state_ready_providers(app)
                .into_iter()
                .find(|p| p.id == provider_id)
                .map(|p| p.requires_api_key && !p.is_available)
                .unwrap_or(false);
            if needs_key_but_unconfigured {
                tracing::info!(
                    "[tray] provider '{}' 未配置凭证，转达配置页而非切换",
                    provider_id
                );
                open_provider_settings(app);
                return;
            }
            switch_provider(app.clone(), provider_id);
        }
        id if id.starts_with("lang:") => {
            let lang_code = id["lang:".len()..].to_string();
            switch_target_lang(app.clone(), lang_code);
        }
        _ => {}
    }
}

pub fn open_settings_window(app: &AppHandle) {
    open_settings_at(app, None);
}

/// 直达「翻译源」配置页：密钥配置的托盘常驻入口。
///
/// 窗口已存在时发 `settings-navigate` 事件让前端切 Tab；不存在时通过
/// URL hash（`#settings/provider`）携带初始 Tab —— 新建窗口的 webview
/// 是异步加载的，事件会跑在订阅之前，hash 是唯一可靠的传递方式。
pub fn open_provider_settings(app: &AppHandle) {
    use tauri::Emitter;
    if let Some(window) = app.get_webview_window("settings") {
        super::window_util::show_and_focus(&window);
        let _ = window.emit(
            "settings-navigate",
            serde_json::json!({ "tab": "provider" }),
        );
        return;
    }
    open_settings_at(app, Some("provider"));
}

fn open_settings_at(app: &AppHandle, tab: Option<&str>) {
    use tauri::Emitter;
    let url = match tab {
        Some(t) => format!("index.html#settings/{}", t),
        None => "index.html#settings".to_string(),
    };
    if let Some(window) = app.get_webview_window("settings") {
        super::window_util::show_and_focus(&window);
        let _ = window.emit(
            "settings-navigate",
            serde_json::json!({ "tab": tab.unwrap_or("general") }),
        );
        return;
    }
    let builder = match crate::isolated_webview_dir() {
        Some(dir) => WebviewWindowBuilder::new(app, "settings", WebviewUrl::App(url.into()))
            .data_directory(dir),
        None => WebviewWindowBuilder::new(app, "settings", WebviewUrl::App(url.into())),
    };
    match builder
        .title("QuickTranslate 设置")
        .additional_browser_args(crate::system::BROWSER_ARGS)
        // 仪表盘（趋势图 + 指标卡）需要纵向空间：480 高的首屏只露得出
        // 健康横幅。640×560 让首屏能完整呈现仪表盘 + 第一组设置项。
        .inner_size(640.0, 560.0)
        .min_inner_size(520.0, 440.0)
        .resizable(true)
        .center()
        .build()
    {
        Ok(w) => {
            let _ = w.show();
        }
        Err(e) => {
            tracing::error!("打开设置面板失败: {}", e);
        }
    }
}

/// 打开翻译工作区（复用 `manual` 窗口身份与 `#manual` 路由）。
///
/// 独立窗口而非复用 popup：popup 的被动交互模型（无焦点、失焦即关）
/// 与文本输入天然冲突。窗口随关闭隐藏而非销毁，上次的输入/结果/任务
/// 保留 —— 连续处理几段内容时不用重来。
///
/// 定位：贴住当前显示器工作区的右边缘（`workspace_geometry`），而不是
/// 居中。居中会把工作区甩到屏幕中间，打断用户正在看的右侧内容。
pub(crate) fn open_manual_translate_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("manual") {
        // 复用已存在窗口时也重新按当前屏幕工作区校正尺寸与停靠位置：
        // 用户可能拖动/缩放过窗口、切换了分辨率或 DPI、或把任务栏挪到了别的边。
        if let Err(e) = place_and_dock_manual_window(&window, true) {
            tracing::warn!("[workspace] 复用窗口重新停靠失败: {}", e);
        }
        super::window_util::show_and_focus(&window);
        return;
    }

    let builder = match crate::isolated_webview_dir() {
        Some(dir) => {
            WebviewWindowBuilder::new(app, "manual", WebviewUrl::App("index.html#manual".into()))
                .data_directory(dir)
        }
        None => {
            WebviewWindowBuilder::new(app, "manual", WebviewUrl::App("index.html#manual".into()))
        }
    };
    match builder
        .title("QuickTranslate 翻译工作区")
        .additional_browser_args(crate::system::BROWSER_ARGS)
        .inner_size(520.0, 800.0)
        // 先隐藏建窗：实测外框/客户区差值（原生标题栏 + DWM 边框）后再精确停靠，
        // 避免「先按 inner_size 顶满工作区、标题栏再把底边推出屏幕」的跳变与越界
        .visible(false)
        .min_inner_size(320.0, 320.0)
        .resizable(true)
        .build()
    {
        Ok(window) => {
            if let Err(e) = place_and_dock_manual_window(&window, false) {
                tracing::warn!("[workspace] 新建窗口停靠失败: {}", e);
            }
            let _ = window.show();
            let _ = window.set_focus();
        }
        Err(e) => {
            tracing::error!("打开翻译工作区失败: {}", e);
        }
    }
}

/// 按窗口所在显示器（或复用前未移动时的光标所在显示器）的工作区，重算客户区尺寸与外框位置。
///
/// `use_cursor_monitor`：复用已存在窗口时优先选光标所在显示器（用户在哪块屏幕操作就在哪块屏幕贴右）；
/// 新建窗口或 DPI 变化回调里则优先留在窗口当前所在显示器，避免无谓跳屏。
fn place_and_dock_manual_window<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    use_cursor_monitor: bool,
) -> Result<(), String> {
    use crate::system::workspace_geometry as geom;

    // 若窗口处于最大化，先退出最大化，否则 set_size/set_position 会被系统忽略
    if window.is_maximized().unwrap_or(false) {
        let _ = window.unmaximize();
    }

    let (area, scale) = manual_target_work_area(window, use_cursor_monitor);
    // 用窗口当前的 DPI scale 计算 chrome（逻辑像素），不要用显示器 scale 硬除
    let win_scale = window.scale_factor().unwrap_or(scale).max(0.1);
    let (mut chrome_w, mut chrome_h) = (15.0_f64, 37.0_f64);
    if let (Ok(outer_sz), Ok(inner_sz)) = (window.outer_size(), window.inner_size()) {
        chrome_w = (outer_sz.width.saturating_sub(inner_sz.width)) as f64 / win_scale;
        chrome_h = (outer_sz.height.saturating_sub(inner_sz.height)) as f64 / win_scale;
    }
    // 隐藏建窗时测得的 chrome 若异常偏小（如 0），回退合理估值
    if chrome_w < 1.0 {
        chrome_w = 15.0;
    }
    if chrome_h < 1.0 {
        chrome_h = 37.0;
    }

    let (x, y, w, h) = geom::place_workspace_with_chrome(area, (chrome_w, chrome_h));
    // 先放宽最小尺寸约束，避免旧 min_size（如 480×480）把更小的目标尺寸顶回去
    let _ = window.set_min_size(Some(tauri::LogicalSize::new(
        geom::MIN_USABLE_WIDTH_FLOOR.min(w).max(240.0),
        geom::MIN_HEIGHT_FLOOR.min(h).max(240.0),
    )));
    window
        .set_size(tauri::LogicalSize::new(w, h))
        .map_err(|e| e.to_string())?;
    // tao 的 set_position 是异步 SWP_ASYNCWINDOWPOS，但随后 show() 会保证落位；
    // 这里再做一次外框实测微调，消除尺寸取整带来的右/下边缘偏差
    let _ = window.set_position(tauri::LogicalPosition::new(x, y));

    tracing::info!(
        event = "workspace_placed",
        "[workspace] 工作区 ({:.0},{:.0}) {:.0}x{:.0}，外框 ({:.0},{:.0}) 客户区 {:.0}x{:.0} chrome=({:.1},{:.1})",
        area.x,
        area.y,
        area.width,
        area.height,
        x,
        y,
        w,
        h,
        chrome_w,
        chrome_h
    );
    Ok(())
}

/// 供窗口事件（DPI 缩放比变化）调用：窗口所在屏或工作区变化后重新贴右停靠。
pub(crate) fn redock_manual_window<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    if let Err(e) = place_and_dock_manual_window(window, false) {
        tracing::warn!("[workspace] DPI 变化重新停靠失败: {}", e);
    }
}

fn manual_target_work_area<R: tauri::Runtime>(
    window: &tauri::WebviewWindow<R>,
    use_cursor_monitor: bool,
) -> (crate::system::popup_geometry::Rect, f64) {
    use crate::system::popup_geometry::Rect;

    let to_rect = |m: &tauri::Monitor| {
        let scale = m.scale_factor().max(0.1);
        let wa = m.work_area();
        (
            Rect::new(
                wa.position.x as f64 / scale,
                wa.position.y as f64 / scale,
                wa.size.width as f64 / scale,
                wa.size.height as f64 / scale,
            ),
            scale,
        )
    };

    let app = window.app_handle();
    // 光标所在显示器优先：get_cursor_position() 返回物理像素
    if use_cursor_monitor {
        let (cx, cy) = crate::system::clipboard::get_cursor_position();
        if let Ok(monitors) = app.available_monitors() {
            if let Some(m) = monitors.iter().find(|m| {
                let pos = m.position();
                let size = m.size();
                (cx >= pos.x as f64)
                    && (cx < (pos.x + size.width as i32) as f64)
                    && (cy >= pos.y as f64)
                    && (cy < (pos.y + size.height as i32) as f64)
            }) {
                return to_rect(m);
            }
        }
    }

    if let Ok(Some(m)) = window.current_monitor() {
        return to_rect(&m);
    }

    app.primary_monitor()
        .ok()
        .flatten()
        .map(|m| to_rect(&m))
        .unwrap_or_else(|| (Rect::new(0.0, 0.0, 1920.0, 1080.0), 1.0))
}

fn open_history_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("history") {
        super::window_util::show_and_focus(&window);
        return;
    }
    let builder = match crate::isolated_webview_dir() {
        Some(dir) => {
            WebviewWindowBuilder::new(app, "history", WebviewUrl::App("index.html#history".into()))
                .data_directory(dir)
        }
        None => {
            WebviewWindowBuilder::new(app, "history", WebviewUrl::App("index.html#history".into()))
        }
    };
    match builder
        .title("翻译历史")
        .additional_browser_args(crate::system::BROWSER_ARGS)
        .inner_size(720.0, 540.0)
        .min_inner_size(600.0, 400.0)
        .resizable(true)
        .center()
        .build()
    {
        Ok(w) => {
            let _ = w.show();
        }
        Err(e) => {
            tracing::error!("打开历史面板失败: {}", e);
        }
    }
}

/// 切换翻译源：先更新翻译引擎（验证合法性），再持久化配置，最后刷新托盘
/// 顺序很关键：引擎更新在前，确保 provider_id 有效；若持久化失败则回滚引擎
fn switch_provider(app: AppHandle, provider_id: String) {
    let state = app.state::<AppState>().inner().clone();
    let app_for_menu = app.clone();

    tauri::async_runtime::spawn(async move {
        // 先更新引擎（会检查 provider_id 是否已注册）
        if let Err(e) = state.translator.set_active_provider(&provider_id).await {
            tracing::error!("切换翻译源失败（未知 provider '{}'）: {}", provider_id, e);
            return;
        }
        // 再持久化到 DB
        if let Err(e) = state
            .config
            .write()
            .await
            .set("provider", &provider_id)
            .await
        {
            tracing::error!("切换翻译源持久化失败: {}", e);
            // 持久化失败时回滚引擎，保持引擎与 DB 一致
            let fallback = state
                .config
                .read()
                .await
                .get("provider")
                .unwrap_or_default();
            let _ = state.translator.set_active_provider(&fallback).await;
            return;
        }
        tracing::info!("已切换翻译源: {}", provider_id);
        refresh_menu(&app_for_menu).await;
        // 设置窗口 hide 而非销毁，广播后它的草稿才能跟上托盘的修改
        emit_config_changed(&app_for_menu, &state.config.read().await.get_all());
    });
}

/// 切换目标语言：更新配置 + 刷新托盘菜单
fn switch_target_lang(app: AppHandle, lang_code: String) {
    let state = app.state::<AppState>().inner().clone();
    let app_for_menu = app.clone();

    tauri::async_runtime::spawn(async move {
        if let Err(e) = state
            .config
            .write()
            .await
            .set("target_lang", &lang_code)
            .await
        {
            tracing::error!("切换目标语言失败: {}", e);
            return;
        }
        tracing::info!("已切换目标语言: {}", lang_code);
        refresh_menu(&app_for_menu).await;
        emit_config_changed(&app_for_menu, &state.config.read().await.get_all());
    });
}

/// 切换剪贴板监控状态：更新配置 + 控制器 + 刷新托盘菜单
fn toggle_clipboard_monitor(app: AppHandle) {
    let state = app.state::<AppState>().inner().clone();
    let app_for_menu = app.clone();

    tauri::async_runtime::spawn(async move {
        // 读-反-写收进同一把写锁：与快捷键 toggle_monitor 同款并发问题，
        // 托盘菜单按配置渲染，交错切换会让配置与菜单显示漂移
        let new_value = {
            let mut cfg = state.config.write().await;
            let current = cfg
                .get("clipboard_monitor_enabled")
                .map(|v| v == "true")
                .unwrap_or(true);
            let new_value = !current;
            tracing::info!(
                "[toggle_clipboard_monitor] 当前值={}, 切换到={}",
                current,
                new_value
            );

            if let Err(e) = cfg
                .set(
                    "clipboard_monitor_enabled",
                    if new_value { "true" } else { "false" },
                )
                .await
            {
                drop(cfg);
                tracing::error!("切换剪贴板监控失败: {}", e);
                return;
            }
            new_value
        };

        if new_value {
            state.clipboard_monitor.resume();
            tracing::info!("[toggle_clipboard_monitor] 已调用 resume()，剪贴板监控已启用");
        } else {
            state.clipboard_monitor.suspend();
            tracing::info!("[toggle_clipboard_monitor] 已调用 suspend()，剪贴板监控已禁用");
        }

        refresh_menu(&app_for_menu).await;
        emit_config_changed(&app_for_menu, &state.config.read().await.get_all());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::ComponentHealth;

    fn comp(state: ComponentState) -> ComponentHealth {
        ComponentHealth {
            state,
            ..ComponentHealth::default()
        }
    }

    fn snapshot(
        overall: RuntimeHealth,
        network: ComponentState,
        storage: ComponentState,
        popup: ComponentState,
    ) -> RuntimeStatusSnapshot {
        RuntimeStatusSnapshot {
            overall,
            uptime_ms: 0,
            clipboard: comp(ComponentState::Healthy),
            network: comp(network),
            popup: comp(popup),
            storage: comp(storage),
        }
    }

    fn healthy() -> RuntimeStatusSnapshot {
        snapshot(
            RuntimeHealth::Healthy,
            ComponentState::Healthy,
            ComponentState::Healthy,
            ComponentState::Healthy,
        )
    }

    // ── 顶部状态行 ───────────────────────────────────────────────────────

    #[test]
    fn headline_covers_every_health_level() {
        assert_eq!(status_headline(RuntimeHealth::Healthy), "● 正常运行");
        assert_eq!(status_headline(RuntimeHealth::Degraded), "● 部分功能异常");
        assert_eq!(status_headline(RuntimeHealth::Recovering), "● 正在恢复…");
    }

    // ── 剪贴板开关的后缀 ─────────────────────────────────────────────────

    /// 健康时不加任何字样 —— 菜单要干净，正常不需要被反复告知
    #[test]
    fn healthy_clipboard_adds_no_noise() {
        assert_eq!(clipboard_suffix(ComponentState::Healthy), "");
    }

    /// 用户自己关掉的，前面那个 ✓ 空格已经说明了，不必再写一遍
    #[test]
    fn disabled_clipboard_adds_no_noise() {
        assert_eq!(clipboard_suffix(ComponentState::Disabled), "");
    }

    #[test]
    fn degraded_and_recovering_clipboard_are_flagged() {
        assert!(clipboard_suffix(ComponentState::Degraded).contains("异常"));
        assert!(clipboard_suffix(ComponentState::Recovering).contains("恢复中"));
    }

    // ── 说明行 ───────────────────────────────────────────────────────────

    /// 一切正常时不该在托盘里铺满「一切正常」的噪音
    #[test]
    fn a_healthy_snapshot_has_no_detail_lines() {
        assert!(status_details(&healthy()).is_empty());
    }

    #[test]
    fn only_the_faulty_components_get_a_line() {
        let s = snapshot(
            RuntimeHealth::Degraded,
            ComponentState::Degraded,
            ComponentState::Healthy,
            ComponentState::Healthy,
        );
        let lines = status_details(&s);

        assert_eq!(lines.len(), 1, "只该有网络那一行：{:?}", lines);
        assert!(lines[0].contains("翻译服务"));
        assert!(
            !lines.iter().any(|l| l.contains("历史")),
            "存储是健康的，不该出现它的说明行"
        );
    }

    /// 计划第 28 节的原则：故障的 provider 不该让整个应用看起来像坏了。
    /// 对应到托盘 —— 说明行只描述出问题的那个组件，不扩散。
    #[test]
    fn one_broken_component_does_not_produce_a_wall_of_warnings() {
        let s = snapshot(
            RuntimeHealth::Degraded,
            ComponentState::Degraded,
            ComponentState::Degraded,
            ComponentState::Healthy,
        );
        let lines = status_details(&s);

        assert_eq!(lines.len(), 2, "只有两个组件有问题：{:?}", lines);
        for line in &lines {
            assert!(line.starts_with("  ⚠ "), "说明行格式应一致: {}", line);
        }
    }

    #[test]
    fn every_faulty_component_gets_exactly_one_line() {
        let s = snapshot(
            RuntimeHealth::Degraded,
            ComponentState::Degraded,
            ComponentState::Degraded,
            ComponentState::Degraded,
        );
        assert_eq!(status_details(&s).len(), 3);
    }
}
