// src-tauri/src/system/window_effects/other.rs
// Linux 及其他非 Windows/macOS 平台的材质适配器
//
// 现实边界（对应 Tauri `set_effects` 与 `window-vibrancy` 文档）：
//   Tauri 不提供通用 Linux 原生 blur/vibrancy 材质；背景模糊完全由桌面合成器（Mutter / KWin 等）
//   决定，跨 GNOME / KDE / X11 / Wayland 不可承诺一致。这里明确返回 `unsupported` + CSS 回退，
//   不谎报原生模糊已启用，也不在本轮引入 KDE 私有属性 `_KDE_NET_WM_BLUR_BEHIND_REGION`
//   （未在真实 KWin 环境验证前不作为正式路径上线）。
//
// 报告构造的纯决策在 `super::css_fallback` 中（跨平台可测），本文件只保留窗口参数透传与缓存写入。

use tauri::WebviewWindow;

use super::{
    cache_put, cache_put_entry, css_fallback, PopupMaterialCapabilities, PopupMaterialReport,
};

pub fn platform_capabilities() -> PopupMaterialCapabilities {
    css_fallback::capabilities(std::env::consts::OS)
}

pub fn platform_apply<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    req: super::MaterialRequest,
    key: Option<usize>,
) -> PopupMaterialReport {
    let _ = window;
    let report = css_fallback::apply_report(&platform_capabilities(), req);
    cache_put(key, req, &report);
    report
}

pub fn platform_clear<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    key: Option<usize>,
) -> PopupMaterialReport {
    let prev = super::get_popup_material_status(window);
    let report = css_fallback::clear_report(&prev);
    cache_put_entry(key, None, &report);
    report
}

pub fn platform_sync_theme<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    dark: bool,
    follow_system: bool,
) -> PopupMaterialReport {
    let prev = super::get_popup_material_status(window);
    let req = css_fallback::sync_theme_request(&prev, dark, follow_system);
    platform_apply(window, req, super::cache_key(window))
}
