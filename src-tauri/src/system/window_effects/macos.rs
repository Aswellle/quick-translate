// src-tauri/src/system/window_effects/macos.rs
// macOS 原生材质适配器（Liquid Glass + Popover 回退）
//
// 设计要点（均与依赖源码核对）：
//   - macOS 26+ 使用 Tauri `Effect::LiquidGlassRegular`；macOS 15 及以下由 Tauri 在
//     Liquid Glass 返回 `UnsupportedPlatformVersion` 时自动回退到同配置里的 `Effect::Popover`。
//     不新增 `window-vibrancy` 依赖，复用 Tauri 现有 effects 管线。
//   - `EffectState::FollowsWindowActiveState` 只对 Popover 等 NSVisualEffectView 材质生效；
//     Tauri 的 Liquid Glass 分支明确忽略 `state`（tauri-2.12.5/src/vibrancy/macos.rs），
//     因此不能把它解释成「让 Liquid Glass 变淡」的开关。
//   - Tauri `set_effects` 每次调用都会先 `clear_effects`（移除并重建 NSGlassEffectView 子视图），
//     因此必须严格幂等：只有首次、reduced 开关变化或材质本身需要恢复时才投递 `set_effects`；
//     主题明暗变化只改 popup 自己的 `NSWindow` appearance，不重建玻璃视图。
//   - appearance 只作用于 popup `NSWindow`，绝不动应用级 `NSApplication` appearance（否则会污染
//     设置页与历史窗口）；`follow_system = true` 恢复 `nil`（不能设成当前静态明暗，否则会钉死
//     WebView 的 `prefers-color-scheme` 让「跟随系统」失效）。
//   - 子视图存在性可通过 tag 读回确认（Liquid Glass tag = 96945937，Visual Effect blur tag = 91376254，
//     与 window-vibrancy 0.8 的 tag 常量一致），区分「已投递请求」与「原生材质子视图已挂载」。

use std::sync::mpsc;
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAppKitVersionNumber, NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua,
    NSAppearanceNameDarkAqua, NSWindow,
};
use tauri::WebviewWindow;

use super::{
    cache_key, cache_put, cache_put_entry, MaterialKind, MaterialRequest, MaterialStatus,
    PopupMaterialCapabilities, PopupMaterialReport,
};

// 与 window-vibrancy 0.8 一致的视图 tag（只读校验用，不依赖其私有类型）
const NS_VIEW_TAG_GLASS_VIEW: isize = 96_945_937;
const NS_VIEW_TAG_BLUR_VIEW: isize = 91_376_254;
const MIN_APPKIT_VERSION_LIQUID_GLASS: f64 = 2685.0;

/// 纯函数：appearance 决策（system 优先于 dark，保持 `nil`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppearanceChoice {
    FollowSystem,
    ForceDark,
    ForceLight,
}

pub fn appearance_choice(dark: bool, follow_system: bool) -> AppearanceChoice {
    match (follow_system, dark) {
        (true, _) => AppearanceChoice::FollowSystem,
        (false, true) => AppearanceChoice::ForceDark,
        (false, false) => AppearanceChoice::ForceLight,
    }
}

pub fn platform_capabilities() -> PopupMaterialCapabilities {
    // 与 window-vibrancy 0.8 一致的 AppKit 版本门槛：Liquid Glass 需要 NSAppKitVersionNumber >= 2685（macOS 26）
    let appkit_ver = unsafe { NSAppKitVersionNumber };
    let is_liquid_glass_supported = appkit_ver >= MIN_APPKIT_VERSION_LIQUID_GLASS;
    PopupMaterialCapabilities {
        platform: "macos".to_string(),
        os_version: format!("appkit:{appkit_ver:.0}"),
        preferred_material: if is_liquid_glass_supported {
            MaterialKind::MacLiquidGlassRegular
        } else {
            MaterialKind::MacPopover
        },
        fallback_material: MaterialKind::MacPopover,
        native_supported: true,
        supports_transient_backdrop: false,
        supports_dark_hint: true,
    }
}

/// 测试用的 `tauri::test::MockRuntime` 在 macOS 上返回的 AppKit 窗口句柄是指向占位单元的
/// 伪造指针（`NonNull::from(&()).cast()`），对其调用 `set_effects` 或 `ns_window()` 会解引用
/// 伪造指针直接 SIGSEGV。单元测试只校验 IPC 与命令契约，不触碰原生窗口；真实运行时恒为 false。
#[cfg(test)]
fn is_mock_runtime<R: tauri::Runtime>(_window: &WebviewWindow<R>) -> bool {
    std::any::TypeId::of::<R>() == std::any::TypeId::of::<tauri::test::MockRuntime>()
}

#[cfg(not(test))]
fn is_mock_runtime<R: tauri::Runtime>(_window: &WebviewWindow<R>) -> bool {
    false
}

/// 读取 `NSWindow` 的 Retained 强引用（必须在主线程）。
fn retain_ns_window<R: tauri::Runtime>(window: &WebviewWindow<R>) -> Option<Retained<NSWindow>> {
    if is_mock_runtime(window) {
        return None;
    }
    MainThreadMarker::new()?;
    let ptr = match window.ns_window() {
        Ok(p) if !p.is_null() => p,
        _ => return None,
    };
    // SAFETY: ptr 为本窗口的有效 NSWindow 指针；在主线程 retain +1，作用域结束自动 release。
    let any = unsafe { Retained::retain(ptr as *mut AnyObject) }?;
    any.downcast::<NSWindow>().ok()
}

/// 主线程内设置 popup appearance。`appearance` 只能作用于 NSWindow，不能作用于 NSApplication。
fn apply_appearance_on_main(ns_window: &NSWindow, dark: bool, follow_system: bool) {
    match appearance_choice(dark, follow_system) {
        AppearanceChoice::FollowSystem => {
            // nil：让窗口跟随系统外观，WebView 的 prefers-color-scheme 保持可被系统变化刷新
            ns_window.setAppearance(None);
        }
        AppearanceChoice::ForceDark => {
            let name = unsafe { NSAppearanceNameDarkAqua };
            if let Some(app) = NSAppearance::appearanceNamed(name) {
                ns_window.setAppearance(Some(&app));
            }
        }
        AppearanceChoice::ForceLight => {
            let name = unsafe { NSAppearanceNameAqua };
            if let Some(app) = NSAppearance::appearanceNamed(name) {
                ns_window.setAppearance(Some(&app));
            }
        }
    }
}

/// 只读探测材质子视图当前是否仍挂在 contentView 下（不修改任何视图）。
fn has_material_subview_on_main<R: tauri::Runtime>(window: &WebviewWindow<R>) -> bool {
    matches!(
        detect_material_kind_on_main(window, false).1,
        MaterialStatus::ApiAccepted
    )
}

/// 在原生视图层级中只读探测已挂载的材质视图种类（不修改任何视图）。
fn detect_material_kind_on_main<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    clear_mode: bool,
) -> (MaterialKind, MaterialStatus) {
    if clear_mode {
        return (
            MaterialKind::CssTintFallback,
            MaterialStatus::DisabledByUser,
        );
    }
    let ptr = match window.ns_window() {
        Ok(p) if !p.is_null() => p,
        _ => return (MaterialKind::CssTintFallback, MaterialStatus::Requested),
    };
    let Some(any) = (unsafe { Retained::retain(ptr as *mut AnyObject) }) else {
        return (MaterialKind::CssTintFallback, MaterialStatus::Requested);
    };
    let Ok(ns_window) = any.downcast::<NSWindow>() else {
        return (MaterialKind::CssTintFallback, MaterialStatus::Requested);
    };
    // tao 传给 window-vibrancy 的 ns_view 即 contentView（tao-0.37.1 window.rs），
    // 材质子视图通过 `addSubview_positioned_relativeTo(..., Below, None)` 挂在它下面。
    let Some(content) = ns_window.contentView() else {
        return (MaterialKind::CssTintFallback, MaterialStatus::Requested);
    };
    let tag_check = |tag: isize| -> bool { content.viewWithTag(tag).is_some() };
    if tag_check(NS_VIEW_TAG_GLASS_VIEW) {
        (
            MaterialKind::MacLiquidGlassRegular,
            MaterialStatus::ApiAccepted,
        )
    } else if tag_check(NS_VIEW_TAG_BLUR_VIEW) {
        (MaterialKind::MacPopover, MaterialStatus::ApiAccepted)
    } else {
        // 视图层级里找不到玻璃/模糊子视图时，不能报 `Requested`（`Requested` 属于 native active，
        // 会让前端切薄 tint CSS 而屏幕实际没有原生模糊）。如实报 `Fallback` 走更实的 CSS 底色。
        (MaterialKind::CssTintFallback, MaterialStatus::Fallback)
    }
}

pub fn platform_apply<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    req: MaterialRequest,
    key: Option<usize>,
) -> PopupMaterialReport {
    if is_mock_runtime(window) {
        // MockRuntime 的 AppKit 句柄是伪造指针，不能投递 set_effects 或读取 ns_window；
        // 测试只校验 IPC 契约与命令成功返回，不触碰原生材质。
        let report = PopupMaterialReport {
            platform: "macos".to_string(),
            os_version: platform_capabilities().os_version,
            material: MaterialKind::CssTintFallback,
            status: if req.reduced_transparency {
                MaterialStatus::DisabledByUser
            } else {
                MaterialStatus::Requested
            },
            native_api_code: None,
            diagnostic_code: Some("mock_runtime_skipped".to_string()),
            dark: req.dark,
            follow_system: req.follow_system,
            reduced_transparency: req.reduced_transparency,
            native_supported: true,
        };
        cache_put(key, req, &report);
        return report;
    }
    let prev = super::get_popup_material_status(window);
    let prev_reduced = prev.reduced_transparency;
    let already_applied = prev.native_api_code.is_some() && prev.status.is_native_material_active();

    // 幂等保护：状态未变时不重复调用 set_effects（避免每次 clear + 重建玻璃子视图闪烁）。
    if req.reduced_transparency && prev_reduced && prev.status == MaterialStatus::DisabledByUser {
        return prev;
    }
    if !req.reduced_transparency && !prev_reduced && already_applied {
        // 不重复调用 set_effects；只在主线程做一次只读 tag 探测，确认玻璃子视图仍在。
        // 若子视图被外部移除或窗口已更换，会继续往下走重新挂载分支。
        let probe = if MainThreadMarker::new().is_some() {
            Some(has_material_subview_on_main(window))
        } else {
            let (tx, rx) = mpsc::channel::<bool>();
            let w_dispatch = window.clone();
            let w_inside = window.clone();
            let dispatched = w_dispatch.run_on_main_thread(move || {
                let alive = has_material_subview_on_main(&w_inside);
                let _ = tx.send(alive);
            });
            if dispatched.is_ok() {
                rx.recv_timeout(Duration::from_millis(500)).ok()
            } else {
                None
            }
        };
        if probe == Some(true) {
            let mut r = prev.clone();
            r.dark = req.dark;
            r.follow_system = req.follow_system;
            sync_appearance_inline(window, req);
            cache_put(key, req, &r);
            return r;
        }
    }

    let reduced = req.reduced_transparency;
    // Tauri `set_effects` 内部同样调用 `run_on_main_thread`：已在主线程时同步执行完
    // vibrancy 子视图挂载/撤除，因此同一主线程闭包里紧接着读回 tag 是准确的（无需再排一次队列）。
    let apply_on_main = move |w: &WebviewWindow<R>| -> (MaterialKind, MaterialStatus) {
        if let Some(ns_window) = retain_ns_window(w) {
            apply_appearance_on_main(&ns_window, req.dark, req.follow_system);
        }
        let effects = if reduced {
            None
        } else {
            Some(crate::system::translation_flow::popup_effects())
        };
        let _ = w.set_effects(effects);
        detect_material_kind_on_main(w, reduced)
    };

    let outcome = if MainThreadMarker::new().is_some() {
        Some(apply_on_main(window))
    } else {
        let (tx, rx) = mpsc::channel::<(MaterialKind, MaterialStatus)>();
        let w_main = window.clone();
        match window.run_on_main_thread(move || {
            let res = apply_on_main(&w_main);
            let _ = tx.send(res);
        }) {
            Ok(()) => rx.recv_timeout(Duration::from_millis(2000)).ok(),
            Err(_) => None,
        }
    };

    let (material, status, native_api_code, diagnostic_code) = match outcome {
        Some((material, status)) => {
            let native_active = status.is_native_material_active();
            let diagnostic = if reduced {
                Some("reduced_transparency_requested".to_string())
            } else if !native_active {
                Some("material_subview_not_found".to_string())
            } else {
                None
            };
            let code = if native_active || reduced {
                Some("tauri_set_effects_dispatched".to_string())
            } else {
                None
            };
            (material, status, code, diagnostic)
        }
        None => (
            MaterialKind::CssTintFallback,
            MaterialStatus::Failed,
            None,
            Some("main_thread_dispatch_failed".to_string()),
        ),
    };

    let report = PopupMaterialReport {
        platform: "macos".to_string(),
        os_version: platform_capabilities().os_version,
        material,
        status,
        native_api_code,
        diagnostic_code,
        dark: req.dark,
        follow_system: req.follow_system,
        reduced_transparency: req.reduced_transparency,
        native_supported: true,
    };

    tracing::info!(
        event = "popup_material_apply_requested",
        window_label = "popup",
        platform = "macos",
        material = report.material.as_str(),
        status = report.status.as_str(),
        reduced = reduced,
        "macOS 浮窗原生材质请求已处理"
    );
    cache_put(key, req, &report);
    report
}

/// 清除原生材质子视图（非用户 reduced 语义）：撤除 vibrancy 子视图、保留当前 appearance，
/// 报告 `Fallback` + `material_cleared`，缓存签名置 `None` 以便后续恢复。
pub fn platform_clear<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    key: Option<usize>,
) -> PopupMaterialReport {
    let prev = super::get_popup_material_status(window);
    let report = if is_mock_runtime(window) {
        PopupMaterialReport {
            platform: "macos".to_string(),
            os_version: platform_capabilities().os_version,
            material: MaterialKind::CssTintFallback,
            status: MaterialStatus::Fallback,
            native_api_code: None,
            diagnostic_code: Some("material_cleared".to_string()),
            dark: prev.dark,
            follow_system: prev.follow_system,
            reduced_transparency: false,
            native_supported: true,
        }
    } else {
        let w_main = window.clone();
        let clear_on_main = move |w: &WebviewWindow<R>| {
            // `run_on_main_thread` 闭包执行时已在主线程；Tauri `set_effects` 在主线程同步内联执行
            // vibrancy clear（tauri-runtime-wry `send_user_message` 按 `main_thread_id` 判断内联）。
            let _ = w.set_effects(None);
        };
        let dispatched = if MainThreadMarker::new().is_some() {
            clear_on_main(window);
            true
        } else {
            window
                .run_on_main_thread(move || clear_on_main(&w_main))
                .is_ok()
        };
        PopupMaterialReport {
            platform: "macos".to_string(),
            os_version: platform_capabilities().os_version,
            material: MaterialKind::CssTintFallback,
            status: if dispatched {
                MaterialStatus::Fallback
            } else {
                MaterialStatus::Failed
            },
            native_api_code: None,
            diagnostic_code: Some(
                if dispatched {
                    "material_cleared"
                } else {
                    "main_thread_dispatch_failed"
                }
                .to_string(),
            ),
            dark: prev.dark,
            follow_system: prev.follow_system,
            reduced_transparency: false,
            native_supported: true,
        }
    };
    cache_put_entry(key, None, &report);
    report
}

/// 在主线程安全同步外观：如果调用者已在主线程直接执行，否则投递（不阻塞主题切换响应）。
fn sync_appearance_inline<R: tauri::Runtime>(window: &WebviewWindow<R>, req: MaterialRequest) {
    if MainThreadMarker::new().is_some() {
        if let Some(ns_window) = retain_ns_window(window) {
            apply_appearance_on_main(&ns_window, req.dark, req.follow_system);
        }
        return;
    }
    let w = window.clone();
    let _ = window.run_on_main_thread(move || {
        if let Some(ns_window) = retain_ns_window(&w) {
            apply_appearance_on_main(&ns_window, req.dark, req.follow_system);
        }
    });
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
    sync_appearance_inline(window, req);
    let mut report = prev;
    report.dark = dark;
    report.follow_system = follow_system;
    cache_put(cache_key(window), req, &report);
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use tauri::window::{Effect, EffectState};

    #[test]
    fn liquid_glass_and_popover_both_declared_in_order() {
        let cfg = crate::system::translation_flow::popup_effects();
        assert_eq!(
            cfg.effects,
            vec![Effect::LiquidGlassRegular, Effect::Popover],
            "只留 LiquidGlassRegular 会让 macOS 15 及以下完全没有原生材质"
        );
        assert_eq!(cfg.state, Some(EffectState::FollowsWindowActiveState));
    }

    #[test]
    fn appearance_choice_never_pins_follow_system() {
        assert_eq!(
            appearance_choice(false, true),
            AppearanceChoice::FollowSystem
        );
        assert_eq!(
            appearance_choice(true, true),
            AppearanceChoice::FollowSystem
        );
        assert_eq!(appearance_choice(true, false), AppearanceChoice::ForceDark);
        assert_eq!(
            appearance_choice(false, false),
            AppearanceChoice::ForceLight
        );
    }
}
