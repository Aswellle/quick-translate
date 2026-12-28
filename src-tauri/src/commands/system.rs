// src-tauri/src/commands/system.rs
// 系统操作 command handlers（剪贴板、浮窗控制、Toast、开机自启动）

use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_autostart::ManagerExt;

use crate::error::AppError;
use crate::system::clipboard;
use crate::types::ToastPayload;

/// 将文本写入剪贴板（前端"复制"按钮触发）
///
/// 写入前标记 clipboard_monitor：下次监控轮询检测到此内容时静默吸收，
/// 不触发二次翻译。顺序刻意为"先标记后写入"（写后再标记会开出一个
/// 监控在间隙读到新内容而误翻译的反向竞态窗口）；写入失败则撤销标记，
/// 避免残留标志吞掉用户下一次真实复制（F5）。
#[tauri::command]
pub async fn copy_to_clipboard(app: AppHandle, text: String) -> Result<(), AppError> {
    let state = app.state::<crate::state::AppState>();
    // 基线代数必须在写入之前读取：期望的判据是「代数从登记时刻前进」
    let baseline_seq = clipboard::clipboard_seq();
    state.clipboard_monitor.mark_app_write(&text, baseline_seq);
    let result = clipboard::write_clipboard_text(&text);
    if result.is_err() {
        state.clipboard_monitor.unmark_app_write();
    }
    result
}

/// 读取全局快捷键注册状态（设置页「快捷键」分组）。
///
/// 返回每个动作的配置值、当前真正注册成功的值、最近一次失败原因 ——
/// 界面如实显示「已保存但未生效」的冲突，而不是假设注册一定成功。
#[tauri::command]
pub async fn get_hotkey_status(
    state: tauri::State<'_, crate::state::AppState>,
) -> Result<Vec<crate::system::hotkeys::HotkeyStatus>, AppError> {
    Ok(state.hotkeys.snapshot())
}

/// 隐藏翻译浮窗，并重置剪贴板监控的 last_text
///
/// 与看守线程共用同一条关闭路径（`hide_popup_now`）—— 那条路径里的每一步
/// （复位 focusable、停看守、重置 last_text）漏掉任何一步都有具体后果，
/// 见其文档注释。
#[tauri::command]
pub async fn hide_popup(app: AppHandle) -> Result<(), AppError> {
    crate::system::popup_watch::hide_popup_now(&app);
    Ok(())
}

/// 用户点击浮窗后把它转为可交互（Phase 8b / 计划第 19 节）。
///
/// 浮窗默认是**非激活**窗口：显示不抢焦点，但代价是它也收不到键盘事件，
/// Esc / 空格 / Enter 全部失效。只有用户真的点了它，才把窗口设为可激活
/// 并聚焦，这批快捷键才重新可用。
///
/// 关闭不再交给前端的 `onFocusChanged`：激活链路（set_focusable 异步落
/// 标志 + startDragging 模态循环 + set_focus）交错产生的瞬时 blur 会让
/// 浮窗在激活后 ~96ms 自关（popup_activated_by_user → popup_hidden 实录）。
/// 看守切换到交互态判定继续工作 —— 浮窗自己是前台时绝不关，用户点进
/// 其他应用才关。150ms 轮询对瞬时焦点抖动天然免疫。
#[tauri::command]
pub async fn activate_popup(app: AppHandle) -> Result<(), AppError> {
    let Some(window) = app.get_webview_window("popup") else {
        return Ok(());
    };

    // 浮窗已隐藏时整条激活链路都是无意义操作：红叉的 click 先发出
    // hide_popup，前端 mouseup 延迟排期的 activatePopup 才到期——不早退
    // 的话，隐藏窗口会被 set_focusable(true) 改成可激活、set_focus 打向
    // 一个看不见的窗口，看守也以交互态重新武装。激活只为「可见的浮窗」
    // 服务，其余一律早退。
    if !window.is_visible().unwrap_or(false) {
        tracing::info!(
            event = "popup_activate_skipped_hidden",
            "[popup] 浮窗已隐藏，跳过激活"
        );
        return Ok(());
    }

    let popup_watch = app.state::<crate::state::AppState>().popup_watch.clone();
    popup_watch.enter_interactive();

    // 顺手记住当前位置：用户点浮窗往往伴随拖动，把「此刻窗口在哪」固化
    // 下来，下次翻译直接回到这里，而不是被光标锚点冲掉
    remember_popup_position(&window);

    window
        .set_focusable(true)
        .map_err(|e: tauri::Error| AppError::WindowError(e.to_string()))?;

    if let Err(e) = window.set_focus() {
        // fail-safe（计划第 20 节）：聚焦失败时窗口已可激活却拿不到焦点，
        // 键盘事件不可用，交互态看守虽然兜着关闭，但空格这条路断了 ——
        // 退回被动态（用户可点红叉/点外部关闭），并如实报错。
        //
        // 退回必须**完整**：focusable 也要复位。只 begin() 不复位的话，
        // 窗口仍是可激活的 —— 用户的下一次点击会在 OS 层直接激活窗口，
        // 而 enter_interactive 要等 mouseup + IPC，150ms 轮询落在这个
        // 间隙里走被动分支就会把浮窗在点击中途关掉；且窗口在此后的
        // 生命周期里变成「点击抢焦点」窗口，违反 Phase 8b 的承诺。
        let _ = window.set_focusable(false);
        tracing::warn!(
            event = "popup_activate_focus_failed",
            "set_focus 失败，退回被动态: {}",
            e
        );
        popup_watch.begin(&app);
        return Err(AppError::WindowError(e.to_string()));
    }

    tracing::info!(
        event = "popup_activated_by_user",
        "[popup] 用户点击，进入交互态"
    );
    Ok(())
}

/// 把窗口当前位置固化进拖拽位置记忆（逻辑像素）。
///
/// 读取失败（窗口刚销毁等）只跳过 —— 位置记忆是锦上添花，不该阻断交互。
fn remember_popup_position(window: &tauri::WebviewWindow) {
    if let (Ok(pos), Ok(scale)) = (window.outer_position(), window.scale_factor()) {
        let logical_x = pos.x as f64 / scale;
        let logical_y = pos.y as f64 / scale;
        crate::system::popup_geometry::remember_dragged(logical_x, logical_y);
        tracing::info!(
            event = "popup_position_remembered",
            "[popup] 记住当前位置 ({:.0}, {:.0})",
            logical_x,
            logical_y
        );
    }
}

/// 前端在拖拽结束后主动上报窗口位置。
#[tauri::command]
pub async fn remember_popup_position_now(app: AppHandle) -> Result<(), AppError> {
    if let Some(window) = app.get_webview_window("popup") {
        remember_popup_position(&window);
    }
    Ok(())
}

/// 让浮窗的原生材质跟随应用主题明暗（统一走 `window_effects` 适配器）。
///
/// Windows：`DWMWA_USE_IMMERSIVE_DARK_MODE` 只是 DWM 窗口框架的暗色绘制提示，
/// 不等同于完整深色 Acrylic（`DWMSBT_TRANSIENTWINDOW` 官方定义为 Acrylic 最亮变体），
/// 应用主题的最终色调由 CSS `.dark` 对应的 tint 与阅读衬底决定。
///
/// macOS：只改浮窗自己的 `NSWindow` appearance，`follow_system=true` 时恢复 `nil`，
/// 不影响设置页与历史窗口，也不会把 WebView 的 `prefers-color-scheme` 钉死。
#[tauri::command]
pub async fn set_popup_theme(
    app: AppHandle,
    dark: bool,
    follow_system: bool,
) -> Result<(), AppError> {
    set_popup_theme_inner(&app, dark, follow_system)
}

pub(crate) fn set_popup_theme_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    dark: bool,
    follow_system: bool,
) -> Result<(), AppError> {
    if let Some(window) = app.get_webview_window("popup") {
        crate::system::window_effects::sync_popup_theme(&window, dark, follow_system);
    }
    Ok(())
}

/// 用户开启「减少透明效果」（或系统媒体查询命中）时清除浮窗原生材质，关闭时按当前主题恢复。
///
/// 参数保留 `enhanced` 兼容既有 IPC 契约：`enhanced = true` 表示减少透明效果生效。
/// 材质恢复复用 `window_effects` 同一个适配器，不再由前端或第二处代码复制材质参数。
#[tauri::command]
pub async fn set_popup_transparency(app: AppHandle, enhanced: bool) -> Result<(), AppError> {
    set_popup_transparency_inner(&app, enhanced)
}

pub(crate) fn set_popup_transparency_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    enhanced: bool,
) -> Result<(), AppError> {
    if let Some(window) = app.get_webview_window("popup") {
        let report = crate::system::window_effects::sync_popup_transparency(&window, enhanced);
        tracing::debug!(
            event = "popup_transparency_toggle",
            enhanced = enhanced,
            status = report.status.as_str(),
            material = report.material.as_str(),
            hr = report.native_api_code.as_deref().unwrap_or("-"),
            "[set_popup_transparency] 原生材质请求已提交"
        );
    }
    Ok(())
}

/// 查询浮窗当前原生材质报告（平台、材质类型、API 状态、HRESULT/诊断码、主题与减少透明状态）。
///
/// 前端用它设置 `<html data-popup-material="native|fallback|reduced">`，让 CSS 只在确认原生材质
/// 请求已被接受时切换为「薄 tint 让原生材质当主角」；若 API 失败或系统不支持，自动使用更实的
/// CSS 半透明回退以保证可读性。返回值只代表 API 层状态，不代表实机截图视觉已验证。
#[tauri::command]
pub fn get_popup_material_status(
    app: AppHandle,
) -> Option<crate::system::window_effects::PopupMaterialReport> {
    crate::system::window_effects::get_popup_window(&app)
        .map(|w| crate::system::window_effects::get_popup_material_status(&w))
}

/// 清除拖拽位置记忆，回到「跟随光标」的默认行为。
#[tauri::command]
pub async fn reset_popup_position() -> Result<(), AppError> {
    crate::system::popup_geometry::forget_dragged();
    tracing::info!("[popup] 位置记忆已清除，恢复跟随光标");
    Ok(())
}

/// 动态调整翻译浮窗尺寸（根据内容自适应）
#[tauri::command]
pub async fn resize_popup(app: AppHandle, width: f64, height: f64) -> Result<(), AppError> {
    if let Some(window) = app.get_webview_window("popup") {
        // 边界来自 popup_geometry —— 尺寸契约的唯一来源（C3）
        let (w, h) = crate::system::popup_geometry::clamp_size(width, height);
        window
            .set_size(tauri::LogicalSize::new(w, h))
            .map_err(|e: tauri::Error| AppError::WindowError(e.to_string()))?;

        // 记下真实尺寸：定位必须以它为准，而不是一个估算常数（Phase 8a）。
        let previous = crate::system::popup_geometry::actual_size();
        crate::system::popup_geometry::record_actual_size(w, h);

        // 尺寸变了就必须重新定位。此前只 resize 不重定位，于是
        // Loading→Result 变高时浮窗下半截会直接跑出屏幕。
        if (w - previous.0).abs() > 0.5 || (h - previous.1).abs() > 0.5 {
            crate::system::translation_flow::reposition_popup(&app, w, h);
        }
    }
    Ok(())
}

/// 下发浮窗尺寸契约，供前端替代硬编码常量（C3）
#[tauri::command]
pub fn get_popup_geometry() -> crate::system::popup_geometry::PopupGeometry {
    crate::system::popup_geometry::PopupGeometry::current()
}

/// 读取统一运行时状态（计划第 50 节）。
///
/// 界面用它回答「应用现在怎么样」，而不是从各种失败迹象自行推测。
/// 需要事件时监听 `runtime-status-changed` —— 那个事件只在状态**变化**时
/// 发出，不会按固定频率推送。
/// 本地诊断快照（计划第 33 节）：debug / support 用，不参与状态广播，不上传。
#[tauri::command]
pub async fn get_runtime_diagnostics(
    state: tauri::State<'_, crate::state::AppState>,
) -> Result<crate::runtime::lifecycle::RuntimeDiagnostics, AppError> {
    let mut d = state.runtime.diagnostics();
    d.fallback_count = state.translator.fallback_count();
    d.echo_count = state.translator.echo_count();
    Ok(d)
}

#[tauri::command]
pub async fn get_runtime_status(
    app: AppHandle,
) -> Result<crate::runtime::RuntimeStatusSnapshot, AppError> {
    Ok(app.state::<crate::state::AppState>().runtime.snapshot())
}

/// 获取应用版本号
#[tauri::command]
pub fn get_app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

/// 向所有已打开窗口广播 Toast 通知（前端监听 "toast" 事件）
#[tauri::command]
pub async fn notify_toast(app: AppHandle, payload: ToastPayload) -> Result<(), AppError> {
    emit_toast(&app, payload);
    Ok(())
}

/// 内部函数：广播 Toast 事件（供 Rust 其他模块直接调用）
pub fn emit_toast(app: &AppHandle, payload: ToastPayload) {
    let _ = app.emit("toast", &payload);
}

/// 向所有窗口广播移除某个业务 key 的 Toast（后端内部路径也会调用）。
pub fn emit_toast_dismiss(app: &AppHandle, key: &str) {
    let _ = app.emit("toast-dismiss", serde_json::json!({ "key": key }));
}

/// 用户在一个窗口点掉或处理了带 `key` 的共享 Toast：广播给所有窗口同步移除。
///
/// 前端没有 `core:event:allow-emit` 权限，跨窗口广播必须经后端转发。
/// 这里只移除提示 UI；敏感拦截暂存内容的单次消费语义仍由
/// `translate_filtered_text` 自身保证（重复触发返回 `false`）。
#[tauri::command]
pub async fn dismiss_toast(app: AppHandle, key: String) -> Result<(), AppError> {
    dismiss_toast_inner(&app, &key)
}

pub(crate) fn dismiss_toast_inner<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    key: &str,
) -> Result<(), AppError> {
    let _ = app.emit("toast-dismiss", serde_json::json!({ "key": key }));
    Ok(())
}

/// 获取开机自启动状态
#[tauri::command]
pub async fn get_autostart(app: AppHandle) -> Result<bool, AppError> {
    app.autolaunch()
        .is_enabled()
        .map_err(|e| AppError::ConfigError(format!("获取自启动状态失败: {}", e)))
}

/// 设置开机自启动（Windows 注册表 / macOS LaunchAgent，由插件处理平台差异）
#[tauri::command]
pub async fn set_autostart(app: AppHandle, enabled: bool) -> Result<(), AppError> {
    let autolaunch = app.autolaunch();
    if enabled {
        autolaunch
            .enable()
            .map_err(|e| AppError::ConfigError(format!("启用自启动失败: {}", e)))?;
    } else {
        // 仅在当前确实已启用时才执行 disable，
        // 避免注册表项不存在时 disable() 返回 os error 2
        let is_enabled = autolaunch.is_enabled().unwrap_or(false);
        if is_enabled {
            autolaunch
                .disable()
                .map_err(|e| AppError::ConfigError(format!("禁用自启动失败: {}", e)))?;
        }
    }

    // 同步到配置数据库
    let state = app.state::<crate::state::AppState>();
    state
        .config
        .write()
        .await
        .set("auto_start", if enabled { "true" } else { "false" })
        .await?;

    Ok(())
}

/// 检查是否需要显示首次引导向导
#[tauri::command]
pub async fn check_onboarding(app: AppHandle) -> Result<bool, AppError> {
    let state = app.state::<crate::state::AppState>();
    let completed = state
        .config
        .read()
        .await
        .get("onboarding_completed")
        .map(|v| v == "true")
        .unwrap_or(false);
    Ok(!completed)
}

/// 使用系统默认浏览器打开指定 URL（QT-004）。
///
/// 安全面：URL 先经标准 parser 解析，scheme 白名单只放行 http/https；
/// `file:`、`javascript:`、`data:` 等一律拒绝。随后按平台调用系统打开器，
/// URL 作为**单个参数**传递 —— 任何平台都不经过 shell 字符串拼接，
/// `&`、`|`、空格等字符没有被执行语义。
///
/// 平台打开器：Windows `explorer`、macOS `open`、其余 `xdg-open`。
/// 此前的实现硬编码 `explorer`，macOS 上打开项目页 / 支持链接会直接失败。
#[tauri::command]
pub fn open_url(url: String) -> Result<(), AppError> {
    let parsed = validate_openable_url(&url)?;

    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let program = "xdg-open";

    std::process::Command::new(program)
        .arg(parsed.as_str())
        .spawn()
        .map_err(|e| AppError::WindowError(format!("打开链接失败: {}", e)))?;
    Ok(())
}

/// 校验并返回允许打开的 URL（QT-004）。
///
/// 只接受能被标准 parser 解析、scheme 为 http/https、且带主机名的绝对
/// URL（无 host 的 `https:/path` 无法定位任何资源，一并拒绝）。
/// 大小写不敏感（`HTTPS://` 与 `https://` 等效 —— parser 会把 scheme
/// 归一化为小写）。scheme 比对基于 `Url::scheme()`，`split("://")` 那种
/// 「找得到 http 字样就放行」的近似判断在 `http:/path`、`javascript://x`
/// 这类输入上会走错分支。
fn validate_openable_url(raw: &str) -> Result<url::Url, AppError> {
    let parsed =
        url::Url::parse(raw).map_err(|_| AppError::WindowError("无法解析的链接".to_string()))?;
    match parsed.scheme() {
        "http" | "https" if parsed.host_str().is_some() => Ok(parsed),
        _ => Err(AppError::WindowError("仅支持 http/https 链接".to_string())),
    }
}

#[cfg(test)]
mod open_url_tests {
    use super::validate_openable_url;

    fn err_of(raw: &str) -> String {
        validate_openable_url(raw).unwrap_err().to_string()
    }

    #[test]
    fn http_and_https_are_allowed() {
        assert!(validate_openable_url("https://example.com").is_ok());
        assert!(validate_openable_url("http://example.com/path?q=1&r=2").is_ok());
        // scheme 大小写不敏感，parser 归一化为小写
        assert!(validate_openable_url("HTTPS://EXAMPLE.COM/PAGE").is_ok());
        // 端口、查询、片段
        assert!(validate_openable_url("https://example.com:8443/a?b=c#d").is_ok());
    }

    /// 危险 scheme 必须全部拒绝 —— 这些正是浏览器里可执行/可读本地文件的
    /// 入口，绝不能交给系统打开器。
    #[test]
    fn dangerous_schemes_are_rejected() {
        for raw in [
            "file:///C:/Windows/system32/config",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:msgbox",
            "ftp://example.com/pub",
            "chrome://settings",
            "about:blank",
        ] {
            assert!(validate_openable_url(raw).is_err(), "{raw} 必须被拒绝");
        }
    }

    /// 畸形输入：解析本身失败（含空串、无 scheme、纯路径），同样拒绝。
    #[test]
    fn malformed_inputs_are_rejected() {
        for raw in ["", "   ", "example.com", "/local/path"] {
            assert!(validate_openable_url(raw).is_err(), "{raw} 必须被拒绝");
        }
    }

    /// WHATWG 标准对 http/https 等特殊 scheme 容忍单斜杠：
    /// `https:/missing-slashes` 与 `https://missing-slashes` 等价，
    /// parser 的裁决是「合法 https」—— 契约与标准对齐，不做二次收紧。
    #[test]
    fn special_scheme_single_slash_follows_whatwg() {
        let parsed = validate_openable_url("https:/missing-slashes").unwrap();
        assert_eq!(parsed.host_str(), Some("missing-slashes"));
    }

    /// 回归：旧的 `split("://")` 近似判断放行不了的分支，现在由 parser 精确裁决；
    /// 而 `javascript://` 这类**含 :// 的危险输入**旧判断会把它当成 scheme
    /// 「javascript」拒绝，新判断同样拒绝 —— 两层防线都必须在。
    #[test]
    fn colon_slash_slash_tricks_do_not_pass() {
        assert!(err_of("javascript://alert(1)").contains("http"));
        assert!(err_of("data://text/html,x").contains("http"));
        assert!(err_of("file://C:/Windows").contains("http"));
    }

    /// 校验返回的是归一化后的 URL：交给系统打开器的是 parser 重建的串，
    /// 不是原始输入（多余空白已被 parser 拒绝/清洗）。
    #[test]
    fn validated_url_is_normalized() {
        let parsed = validate_openable_url("https://EXAMPLE.com/Path").unwrap();
        assert_eq!(parsed.as_str(), "https://example.com/Path");
    }
}

/// 设置剪贴板监控开关状态
#[tauri::command]
pub async fn set_clipboard_monitor_enabled(app: AppHandle, enabled: bool) -> Result<(), AppError> {
    let state = app.state::<crate::state::AppState>();
    tracing::info!("[set_clipboard_monitor_enabled] enabled={}", enabled);

    // 更新配置数据库
    state
        .config
        .write()
        .await
        .set(
            "clipboard_monitor_enabled",
            if enabled { "true" } else { "false" },
        )
        .await?;

    // 更新监控线程状态
    if enabled {
        state.clipboard_monitor.resume();
        tracing::info!("[set_clipboard_monitor_enabled] 已调用 resume()，监控已启用");
    } else {
        state.clipboard_monitor.suspend();
        tracing::info!("[set_clipboard_monitor_enabled] 已调用 suspend()，监控已禁用");
    }

    Ok(())
}

/// 标记引导向导已完成
#[tauri::command]
pub async fn complete_onboarding(app: AppHandle) -> Result<(), AppError> {
    tracing::info!("[complete_onboarding] 开始设置 onboarding_completed=true");
    let state = app.state::<crate::state::AppState>();
    let result = state
        .config
        .write()
        .await
        .set("onboarding_completed", "true")
        .await;
    tracing::info!("[complete_onboarding] 设置完成: {:?}", result.is_ok());
    result
}

/// 打开设置窗口（可选直达某个 Tab）。
///
/// 供浮窗错误视图的「前往设置」复用托盘同款路径：窗口已存在时发
/// `settings-navigate` 切 Tab，不存在时经 URL hash 携带初始 Tab。
/// `tab` 目前支持 "provider"（翻译源配置）与 "general"。
#[tauri::command]
pub async fn open_settings_window(app: AppHandle, tab: Option<String>) -> Result<(), AppError> {
    match tab.as_deref() {
        Some("provider") => crate::system::tray::open_provider_settings(&app),
        _ => crate::system::tray::open_settings_window(&app),
    }
    Ok(())
}

/// 打开翻译工作区（贴右边缘的 `manual` 窗口）。
///
/// 存在的理由与 open_settings_window 相同：让前端与 e2e 有一条**命令级**
/// 入口，而不是只能靠托盘菜单点击 —— 托盘点击在 e2e 里不可达。
#[tauri::command]
pub async fn open_manual_window(app: AppHandle) -> Result<(), AppError> {
    crate::system::tray::open_manual_translate_window(&app);
    Ok(())
}

/// 打开居中的引导向导窗口（独立窗口，不复用 popup webview）
#[tauri::command]
pub async fn open_onboarding_window(app: AppHandle) -> Result<(), AppError> {
    // 若向导窗口已存在，则聚焦显示
    if let Some(window) = app.get_webview_window("onboarding") {
        crate::system::window_util::show_and_focus(&window);
        return Ok(());
    }

    // 隐藏 popup 窗口（它被创建在光标位置，不应用于向导）
    if let Some(popup) = app.get_webview_window("popup") {
        tracing::info!("[open_onboarding] 隐藏现有 popup");
        let _ = popup.hide();
    } else {
        tracing::info!("[open_onboarding] popup 不存在，无需隐藏");
    }

    // 创建居中的向导窗口
    let builder = match crate::isolated_webview_dir() {
        Some(dir) => tauri::WebviewWindowBuilder::new(
            &app,
            "onboarding",
            tauri::WebviewUrl::App("index.html#onboarding".into()),
        )
        .data_directory(dir),
        None => tauri::WebviewWindowBuilder::new(
            &app,
            "onboarding",
            tauri::WebviewUrl::App("index.html#onboarding".into()),
        ),
    };
    match builder
        .title("QuickTranslate 设置向导")
        .additional_browser_args(crate::system::BROWSER_ARGS)
        .inner_size(480.0, 600.0)
        .min_inner_size(400.0, 500.0)
        .resizable(true)
        .center()
        .build()
    {
        Ok(window) => {
            let _ = window.show();
            // 由安装器「运行程序」拉起时进程可能没有前台权限，显式抢一次
            let _ = window.set_focus();
            tracing::info!("引导向导窗口已打开（居中）");
            Ok(())
        }
        Err(e) => {
            tracing::error!("创建引导向导窗口失败: {}", e);
            Err(AppError::WindowError(format!("创建向导窗口失败: {}", e)))
        }
    }
}

#[cfg(test)]
mod toast_dismiss_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tauri::test::{mock_builder, mock_context, noop_assets, INVOKE_KEY};
    use tauri::Listener;

    #[test]
    fn sensitive_filter_toast_carries_global_key_while_plain_toasts_do_not() {
        let warn =
            ToastPayload::warning_with_action("命中敏感规则", "translate_filtered", "仍然翻译");
        assert_eq!(
            warn.key.as_deref(),
            Some(crate::types::SENSITIVE_FILTER_TOAST_KEY)
        );
        assert!(ToastPayload::info("普通提示").key.is_none());

        let json = serde_json::to_value(&warn).unwrap();
        assert_eq!(
            json.get("key").and_then(|v| v.as_str()),
            Some(crate::types::SENSITIVE_FILTER_TOAST_KEY)
        );
        // 普通提示不输出 key 字段，前端按 undefined 处理
        let plain = serde_json::to_value(ToastPayload::info("普通提示")).unwrap();
        assert!(plain.get("key").is_none());
    }

    #[tauri::command(rename = "dismiss_toast")]
    async fn dismiss_toast_for_ipc_test(
        app: tauri::AppHandle<tauri::test::MockRuntime>,
        key: String,
    ) -> Result<(), AppError> {
        super::dismiss_toast_inner(&app, &key)
    }

    #[test]
    fn dismiss_toast_broadcasts_key_to_all_windows_over_ipc() {
        let app = mock_builder()
            .invoke_handler(tauri::generate_handler![dismiss_toast_for_ipc_test])
            .build(mock_context(noop_assets()))
            .expect("build mock app");
        let webview_a = tauri::WebviewWindowBuilder::new(&app, "settings", Default::default())
            .build()
            .expect("build settings window");
        let webview_b = tauri::WebviewWindowBuilder::new(&app, "popup", Default::default())
            .build()
            .expect("build popup window");

        let received_a: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let received_b: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let a_clone = received_a.clone();
        let b_clone = received_b.clone();
        let _h1 = webview_a.listen_any("toast-dismiss", move |ev| {
            let v: serde_json::Value = serde_json::from_str(ev.payload()).unwrap();
            a_clone
                .lock()
                .unwrap()
                .push(v["key"].as_str().unwrap().to_string());
        });
        let _h2 = webview_b.listen_any("toast-dismiss", move |ev| {
            let v: serde_json::Value = serde_json::from_str(ev.payload()).unwrap();
            b_clone
                .lock()
                .unwrap()
                .push(v["key"].as_str().unwrap().to_string());
        });

        let url = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };
        let res = tauri::test::get_ipc_response(
            &webview_a,
            tauri::webview::InvokeRequest {
                cmd: "dismiss_toast".to_string(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: url.parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(serde_json::json!({
                    "key": crate::types::SENSITIVE_FILTER_TOAST_KEY
                })),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        );
        res.expect("dismiss_toast IPC 应成功");

        assert_eq!(
            received_a.lock().unwrap().as_slice(),
            &[crate::types::SENSITIVE_FILTER_TOAST_KEY.to_string()]
        );
        assert_eq!(
            received_b.lock().unwrap().as_slice(),
            &[crate::types::SENSITIVE_FILTER_TOAST_KEY.to_string()],
            "其它窗口必须收到同 key 的关闭广播"
        );
    }
}

#[cfg(test)]
mod popup_material_ipc_tests {
    use super::*;
    use serde_json::json;
    use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};
    #[tauri::command(rename = "set_popup_transparency")]
    async fn set_popup_transparency_for_ipc_test(
        app: tauri::AppHandle<tauri::test::MockRuntime>,
        enhanced: bool,
    ) -> Result<(), AppError> {
        super::set_popup_transparency_inner(&app, enhanced)
    }

    #[tauri::command(rename = "set_popup_theme")]
    async fn set_popup_theme_for_ipc_test(
        app: tauri::AppHandle<tauri::test::MockRuntime>,
        dark: bool,
        follow_system: bool,
    ) -> Result<(), AppError> {
        super::set_popup_theme_inner(&app, dark, follow_system)
    }

    #[test]
    fn popup_material_commands_preserve_camel_case_ipc_contract() {
        let app = mock_builder()
            .invoke_handler(tauri::generate_handler![
                set_popup_transparency_for_ipc_test,
                set_popup_theme_for_ipc_test,
            ])
            .build(mock_context(noop_assets()))
            .expect("build mock app");
        let webview = tauri::WebviewWindowBuilder::new(&app, "popup", Default::default())
            .build()
            .expect("build popup window");
        let url = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };

        for body in [json!({"enhanced": true}), json!({"enhanced": false})] {
            let res = get_ipc_response(
                &webview,
                tauri::webview::InvokeRequest {
                    cmd: "set_popup_transparency".to_string(),
                    callback: tauri::ipc::CallbackFn(0),
                    error: tauri::ipc::CallbackFn(1),
                    url: url.parse().unwrap(),
                    body: tauri::ipc::InvokeBody::Json(body),
                    headers: Default::default(),
                    invoke_key: INVOKE_KEY.to_string(),
                },
            );
            res.expect("set_popup_transparency IPC 应成功");
        }

        // followSystem 必须按 camelCase 接收（下划线版应失败）
        let ok = get_ipc_response(
            &webview,
            tauri::webview::InvokeRequest {
                cmd: "set_popup_theme".to_string(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: url.parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(json!({"dark": true, "followSystem": false})),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        );
        ok.expect("set_popup_theme 正确 followSystem 参数应成功");

        let err = get_ipc_response(
            &webview,
            tauri::webview::InvokeRequest {
                cmd: "set_popup_theme".to_string(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: url.parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(json!({"dark": true, "follow_system": false})),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        );
        assert!(err.is_err(), "错误的 snake_case IPC 参数名必须被拒绝");
    }
}
