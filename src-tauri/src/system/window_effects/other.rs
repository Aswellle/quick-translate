// src-tauri/src/system/window_effects/other.rs
// Linux 及其他非 Windows/macOS 平台的材质适配器
//
// 现实边界（对应 Tauri `set_effects` 与 `window-vibrancy` 文档）：
//   Tauri 不提供通用 Linux 原生 blur/vibrancy 材质；背景模糊完全由桌面合成器（Mutter / KWin 等）
//   决定，跨 GNOME / KDE / X11 / Wayland 不可承诺一致。这里明确返回 `unsupported` + CSS 回退，
//   不谎报原生模糊已启用，也不在本轮引入 KDE 私有属性 `_KDE_NET_WM_BLUR_BEHIND_REGION`
//   （未在真实 KWin 环境验证前不作为正式路径上线）。

use tauri::WebviewWindow;

use super::{
    cache_put, cache_put_entry, MaterialKind, MaterialRequest, MaterialStatus,
    PopupMaterialCapabilities, PopupMaterialReport,
};

pub fn platform_capabilities() -> PopupMaterialCapabilities {
    PopupMaterialCapabilities {
        platform: "linux_or_other".to_string(),
        os_version: std::env::consts::OS.to_string(),
        preferred_material: MaterialKind::CssTintFallback,
        fallback_material: MaterialKind::CssTintFallback,
        native_supported: false,
        supports_transient_backdrop: false,
        supports_dark_hint: false,
    }
}

pub fn platform_apply<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    req: MaterialRequest,
    key: Option<usize>,
) -> PopupMaterialReport {
    let _ = window;
    let caps = platform_capabilities();
    let report = if req.reduced_transparency {
        PopupMaterialReport {
            platform: caps.platform,
            os_version: caps.os_version,
            material: MaterialKind::CssTintFallback,
            status: MaterialStatus::DisabledByUser,
            native_api_code: None,
            diagnostic_code: Some("reduced_transparency_requested".to_string()),
            dark: req.dark,
            follow_system: req.follow_system,
            reduced_transparency: req.reduced_transparency,
            native_supported: false,
        }
    } else {
        PopupMaterialReport {
            platform: caps.platform,
            os_version: caps.os_version,
            material: MaterialKind::CssTintFallback,
            status: MaterialStatus::Unsupported,
            native_api_code: None,
            diagnostic_code: Some("native_material_unsupported".to_string()),
            dark: req.dark,
            follow_system: req.follow_system,
            reduced_transparency: req.reduced_transparency,
            native_supported: false,
        }
    };
    cache_put(key, req, &report);
    report
}

pub fn platform_clear<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    key: Option<usize>,
) -> PopupMaterialReport {
    let prev = super::get_popup_material_status(window);
    let report = PopupMaterialReport {
        platform: prev.platform,
        os_version: prev.os_version,
        material: MaterialKind::CssTintFallback,
        status: MaterialStatus::Unsupported,
        native_api_code: None,
        diagnostic_code: Some("material_cleared".to_string()),
        dark: prev.dark,
        follow_system: prev.follow_system,
        reduced_transparency: false,
        native_supported: false,
    };
    cache_put_entry(key, None, &report);
    report
}

pub fn platform_sync_theme<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    dark: bool,
    follow_system: bool,
) -> PopupMaterialReport {
    let prev = super::get_popup_material_status(window);
    let req = MaterialRequest {
        dark,
        follow_system,
        reduced_transparency: prev.reduced_transparency,
    };
    platform_apply(window, req, super::cache_key(window))
}
