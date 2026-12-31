// src-tauri/src/system/window_effects/windows.rs
// Windows DWM 原生材质适配器
//
// 主路径：Windows 11 Build 22621+ 的 `DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_TRANSIENTWINDOW`
// （Desktop Acrylic）。通过 `DwmSetWindowAttribute` 显式设置并检查 HRESULT，同时用
// `DwmGetWindowAttribute` 读回确认属性已被 DWM 接受；不再经 Tauri `Effect::Acrylic`
// 间接投递（那条路径在 build < 22523 时会退回未文档化 SetWindowCompositionAttribute 卡顿路径，
// 且 Tauri `set_effects` 内层吞掉所有结果）。
//
// 阴影与圆角（均来自本机实机像素与依赖源码核验）：
//   1. tao 对 `decorations(false)` 无边框窗口在 `shadow=true`（Tauri 默认）时设置非客户区 inset，
//      导致 HWND 外框比客户区大 22×13 物理像素（150% DPI 下 622×303 vs 600×290），DWM 背板画满
//      外框、CSS 画在客户区，四角错位发白。因此建窗 builder 显式 `.shadow(false)`。
//   2. 开启 `DWMSBT_TRANSIENTWINDOW` 时，Acrylic 背板是矩形铺满 HWND 的；若用 `DWMWCP_DONOTROUND`
//      或 CSS 圆角比 DWM 圆角大得多，圆角弧线外会残留背板灰三角/双圆角弧。本机实测 DWM 的
//      `DWMWCP_ROUND` 能裁掉背板外三角，与 8 逻辑像素 CSS 圆角叠加时两条曲线基本重合 →
//      原生背板开启时设 `DWMWCP_ROUND`；背板关闭（reduced / fallback）时设 `DWMWCP_DONOTROUND`，
//      此时没有任何矩形背板，圆角外像素 100% 由 WebView 透明通道透出桌面，圆角只由 DOM CSS 一处绘制。
//   3. 显式设置 `DWMWA_BORDER_COLOR = DWMWA_COLOR_NONE`，请求 DWM 不额外叠加窗口外边框。
//
// 主题边界：
//   - `DWMSBT_TRANSIENTWINDOW` 按微软官方定义是 Acrylic 的「brightest variant」（最亮变体），
//     `DWMWA_USE_IMMERSIVE_DARK_MODE` 只是 DWM 暗色提示，不会把最亮 Acrylic 变成深黑玻璃；
//     应用深浅色的最终可读性由应用 theme 对应的 CSS tint 与阅读衬底保证。
//   - 本模块只写受控属性常量，HWND 只取自后端 Tauri `window.hwnd()`，不接受前端传入句柄。

use core::ffi::c_void;
use tauri::WebviewWindow;
use windows_sys::core::HRESULT;
use windows_sys::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW,
    DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
};

use super::{
    cache_key, cache_put, cache_put_entry, MaterialKind, MaterialRequest, MaterialStatus,
    PopupMaterialCapabilities, PopupMaterialReport,
};

const S_OK: HRESULT = 0;
/// Windows 11 22H2（Build 22621）起支持 `DWMWA_SYSTEMBACKDROP_TYPE`。
pub const MIN_BUILD_SYSTEM_BACKDROP: u32 = 22621;
/// Windows 11 21H2（Build 22000）起支持 `DWMWA_USE_IMMERSIVE_DARK_MODE` 与圆角首选项。
pub const MIN_BUILD_IMMERSIVE_DARK: u32 = 22000;

#[repr(C)]
#[derive(Clone, Copy)]
struct OsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

impl Default for OsVersionInfoW {
    fn default() -> Self {
        Self {
            dw_os_version_info_size: 0,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        }
    }
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(lp_version_information: *mut OsVersionInfoW) -> i32;
}

/// 查询真实 OS 版本（不受 manifest 兼容截断影响）。
/// `RtlGetVersion` 返回 `NTSTATUS`（0 为成功），失败时回退 `(10, 0, 0)` 保守视为不支持新材质。
pub fn os_version_tuple() -> (u32, u32, u32) {
    let mut info = OsVersionInfoW {
        dw_os_version_info_size: core::mem::size_of::<OsVersionInfoW>() as u32,
        ..Default::default()
    };
    // SAFETY: info 是指向有效 OSVERSIONINFOW 缓冲区的指针，大小字段已正确初始化。
    let status = unsafe { RtlGetVersion(&mut info) };
    if status >= 0 && info.dw_major_version > 0 {
        (
            info.dw_major_version,
            info.dw_minor_version,
            info.dw_build_number,
        )
    } else {
        (10, 0, 0)
    }
}

/// 纯函数：是否支持 DWM `DWMSBT_TRANSIENTWINDOW`（Windows 11 Build 22621+）。
/// Windows 11 的内部版本号沿用 10.0，build ≥ 22000 是 Win11 的区分特征；这里同时要求
/// `build >= 22621`（Win10 最高 build 为 19045，不会误判）。
pub fn supports_transient_backdrop(major: u32, _minor: u32, build: u32) -> bool {
    major >= 10 && build >= MIN_BUILD_SYSTEM_BACKDROP
}

pub fn supports_immersive_dark(major: u32, build: u32) -> bool {
    major >= 10 && build >= MIN_BUILD_IMMERSIVE_DARK
}

fn format_hresult(hr: HRESULT) -> String {
    format!("0x{:08X}", hr as u32)
}

/// DWM 属性写入并校验（返回 HRESULT）。
/// 所有 `DWM_SYSTEMBACKDROP_TYPE` / `DWM_WINDOW_CORNER_PREFERENCE` 枚举底层均为 `i32`（4 字节），
/// 微软文档与 `windows-sys` 绑定一致。
fn set_i32_attribute(hwnd: isize, attr: i32, value: i32) -> HRESULT {
    let raw: i32 = value;
    // SAFETY: hwnd 来自 Tauri 自身窗口句柄；raw 是 4 字节 i32，cbAttribute 与类型一致。
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attr as u32,
            &raw as *const i32 as *const c_void,
            core::mem::size_of::<i32>() as u32,
        )
    }
}

fn set_u32_attribute(hwnd: isize, attr: i32, value: u32) -> HRESULT {
    let raw: u32 = value;
    // SAFETY: 同上；COLORREF 为 32 位无符号值。
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attr as u32,
            &raw as *const u32 as *const c_void,
            core::mem::size_of::<u32>() as u32,
        )
    }
}

fn get_i32_attribute(hwnd: isize, attr: i32) -> Option<i32> {
    let mut raw: i32 = -1;
    // SAFETY: raw 是可写的 4 字节 i32 缓冲区。
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            attr as u32,
            &mut raw as *mut i32 as *mut c_void,
            core::mem::size_of::<i32>() as u32,
        )
    };
    if hr == S_OK {
        Some(raw)
    } else {
        None
    }
}

/// 纯函数：给定系统 build 与 reduced 状态，决定期望的原生背板属性值。
fn expected_backdrop_value(major: u32, build: u32, reduced: bool) -> i32 {
    if reduced || !supports_transient_backdrop(major, 0, build) {
        DWMSBT_NONE
    } else {
        DWMSBT_TRANSIENTWINDOW
    }
}

pub fn platform_capabilities() -> PopupMaterialCapabilities {
    let (major, minor, build) = os_version_tuple();
    let backdrop_ok = supports_transient_backdrop(major, minor, build);
    let dark_ok = supports_immersive_dark(major, build);
    PopupMaterialCapabilities {
        platform: "windows".to_string(),
        os_version: format!("{major}.{minor}.{build}"),
        preferred_material: if backdrop_ok {
            MaterialKind::WindowsDesktopAcrylic
        } else {
            MaterialKind::CssTintFallback
        },
        fallback_material: MaterialKind::CssTintFallback,
        native_supported: backdrop_ok,
        supports_transient_backdrop: backdrop_ok,
        supports_dark_hint: dark_ok,
    }
}

fn make_report(
    req: MaterialRequest,
    material: MaterialKind,
    status: MaterialStatus,
    hr: Option<HRESULT>,
    diagnostic: Option<&str>,
) -> PopupMaterialReport {
    let caps = platform_capabilities();
    PopupMaterialReport {
        platform: caps.platform,
        os_version: caps.os_version,
        material,
        status,
        native_api_code: hr.map(format_hresult),
        diagnostic_code: diagnostic.map(str::to_string),
        dark: req.dark,
        follow_system: req.follow_system,
        reduced_transparency: req.reduced_transparency,
        native_supported: caps.native_supported,
    }
}

/// 背板请求的判定结果（`from_attempt` 的纯函数输出）：
/// 同时决定报告里的 material / status / diagnostic 与日志分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackdropVerdict {
    /// 减少透明：DWM 已确认背板切到 `DWMSBT_NONE`
    ReducedCleared,
    /// 减少透明：关闭背板失败或读回不是 `DWMSBT_NONE`
    ReducedClearFailed,
    /// 22621+，`DwmSetWindowAttribute` 返回 S_OK 且读回 `DWMSBT_TRANSIENTWINDOW`
    Accepted,
    /// 系统 build 不支持 system backdrop（Win10 / Win11 22000–22620）；
    /// `hr_ok` 区分 DWM 接受了 NONE（unsupported）与调用本身失败（fallback）。
    UnsupportedBuild { hr_ok: bool },
    /// build 满足要求但 API 拒绝或读回不一致
    Rejected,
}

impl BackdropVerdict {
    /// 纯函数：由系统版本、reduced 开关与 `DwmSetWindowAttribute` 的 HRESULT / 读回值判定结果。
    fn from_attempt(
        major: u32,
        build: u32,
        reduced_transparency: bool,
        hr_backdrop: HRESULT,
        readback: Option<i32>,
    ) -> Self {
        let want_transient =
            expected_backdrop_value(major, build, reduced_transparency) == DWMSBT_TRANSIENTWINDOW;
        if reduced_transparency {
            if hr_backdrop == S_OK && readback == Some(DWMSBT_NONE) {
                Self::ReducedCleared
            } else {
                Self::ReducedClearFailed
            }
        } else if want_transient && hr_backdrop == S_OK && readback == Some(DWMSBT_TRANSIENTWINDOW)
        {
            Self::Accepted
        } else if !want_transient {
            Self::UnsupportedBuild {
                hr_ok: hr_backdrop == S_OK,
            }
        } else {
            Self::Rejected
        }
    }

    fn material(self) -> MaterialKind {
        match self {
            Self::Accepted => MaterialKind::WindowsDesktopAcrylic,
            Self::ReducedCleared
            | Self::ReducedClearFailed
            | Self::UnsupportedBuild { .. }
            | Self::Rejected => MaterialKind::CssTintFallback,
        }
    }

    fn status(self) -> MaterialStatus {
        match self {
            Self::ReducedCleared => MaterialStatus::DisabledByUser,
            Self::ReducedClearFailed => MaterialStatus::Failed,
            Self::Accepted => MaterialStatus::ApiAccepted,
            Self::UnsupportedBuild { hr_ok: true } => MaterialStatus::Unsupported,
            Self::UnsupportedBuild { hr_ok: false } => MaterialStatus::Fallback,
            Self::Rejected => MaterialStatus::Fallback,
        }
    }

    fn diagnostic_code(self) -> Option<&'static str> {
        match self {
            Self::ReducedCleared => Some("reduced_transparency_requested"),
            Self::ReducedClearFailed | Self::Rejected => Some("native_api_rejected"),
            Self::Accepted => None,
            Self::UnsupportedBuild { .. } => Some("unsupported_os_version"),
        }
    }
}

/// 应用完整的主题 hint + 背板 + 圆角策略（幂等，调用方按签名去重）。
pub fn platform_apply<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    req: MaterialRequest,
    key: Option<usize>,
) -> PopupMaterialReport {
    let Ok(hwnd_handle) = window.hwnd() else {
        let r = make_report(
            req,
            MaterialKind::CssTintFallback,
            MaterialStatus::Failed,
            None,
            Some("window_handle_unavailable"),
        );
        cache_put(key, req, &r);
        return r;
    };
    let hwnd = hwnd_handle.0 as isize;
    let (major, _minor, build) = os_version_tuple();
    let dark_hint_supported = supports_immersive_dark(major, build);

    // 1. DWM dark-mode hint：属性 20 在 Win11 22000+ 支持；失败不阻断后续材质请求。
    let hr_dark: HRESULT = if dark_hint_supported {
        set_i32_attribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            if req.dark { 1 } else { 0 },
        )
    } else {
        S_OK
    };

    // 2. 决定背板类型（reduce 或系统不支持 → DWMSBT_NONE）。
    let target_backdrop = expected_backdrop_value(major, build, req.reduced_transparency);
    let want_transient = target_backdrop == DWMSBT_TRANSIENTWINDOW;

    let hr_backdrop = set_i32_attribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, target_backdrop);
    let readback = if hr_backdrop == S_OK {
        get_i32_attribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE)
    } else {
        None
    };
    let verdict = BackdropVerdict::from_attempt(
        major,
        build,
        req.reduced_transparency,
        hr_backdrop,
        readback,
    );

    // 3. 圆角策略与背板联动：背板开启用 DWM ROUND 裁切矩形背板；背板关闭用 DONOTROUND，
    //    让 DOM CSS 圆角成为唯一几何源，圆角外完全透明。系统不支持圆角属性（Win10）时忽略返回值。
    let corner_pref: i32 = if want_transient {
        DWMWCP_ROUND
    } else {
        DWMWCP_DONOTROUND
    };
    if supports_immersive_dark(major, build) {
        let _ = set_i32_attribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, corner_pref);
        let _ = set_u32_attribute(hwnd, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE);
    }

    // reduce 路径必须确认背板已切到 NONE；若失败也不能留不可读透明底，前端会用近实色 CSS。
    let report = match verdict {
        BackdropVerdict::ReducedCleared => {
            tracing::info!(
                event = "popup_material_reduced_transparency_enabled",
                window_label = "popup",
                platform = "windows",
                material = verdict.material().as_str(),
                status = verdict.status().as_str(),
                hr = %format_hresult(hr_backdrop),
                "浮窗原生背板已撤除（减少透明效果）"
            );
            make_report(
                req,
                verdict.material(),
                verdict.status(),
                Some(hr_backdrop),
                verdict.diagnostic_code(),
            )
        }
        BackdropVerdict::ReducedClearFailed => {
            tracing::warn!(
                event = "popup_material_apply_failed",
                window_label = "popup",
                platform = "windows",
                hr = %format_hresult(hr_backdrop),
                "关闭 DWM 背板失败，前端保持近实色 CSS 兜底"
            );
            make_report(
                req,
                verdict.material(),
                verdict.status(),
                Some(hr_backdrop),
                verdict.diagnostic_code(),
            )
        }
        BackdropVerdict::Accepted => {
            tracing::info!(
                event = "popup_material_api_accepted",
                window_label = "popup",
                platform = "windows",
                os_version = %format!("{major}.{_minor}.{build}"),
                material = verdict.material().as_str(),
                status = verdict.status().as_str(),
                hr = %format_hresult(hr_backdrop),
                "DWM transient backdrop 已接受（API 级确认，非视觉验收结论）"
            );
            make_report(
                req,
                verdict.material(),
                verdict.status(),
                Some(hr_backdrop),
                verdict.diagnostic_code(),
            )
        }
        BackdropVerdict::UnsupportedBuild { .. } => {
            // Win10 或 Win11 22000–22620：明确不走 legacy Acrylic，使用轻 tint / 半透明回退。
            tracing::info!(
                event = "popup_material_fallback_selected",
                window_label = "popup",
                platform = "windows",
                os_build = build,
                material = verdict.material().as_str(),
                status = verdict.status().as_str(),
                hr = %format_hresult(hr_backdrop),
                "系统 build 不支持 DWM transient backdrop，使用 CSS tint 回退"
            );
            make_report(
                req,
                verdict.material(),
                verdict.status(),
                Some(hr_backdrop),
                verdict.diagnostic_code(),
            )
        }
        BackdropVerdict::Rejected => {
            // build 满足要求但 API 拒绝或读回不一致 → 真实失败，回退 CSS tint。
            tracing::warn!(
                event = "popup_material_apply_failed",
                window_label = "popup",
                platform = "windows",
                os_build = build,
                hr = %format_hresult(hr_backdrop),
                readback = ?readback,
                "DWM transient backdrop 请求被拒绝或读回不一致，降级 CSS tint"
            );
            let _ = set_i32_attribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_NONE);
            make_report(
                req,
                verdict.material(),
                verdict.status(),
                Some(hr_backdrop),
                verdict.diagnostic_code(),
            )
        }
    };

    if hr_dark != S_OK {
        tracing::debug!(
            event = "popup_material_dark_hint_failed",
            hr = %format_hresult(hr_dark),
            "DWM dark-mode 提示未接受（不影响 CSS 主题 tint）"
        );
    }
    cache_put(key, req, &report);
    report
}

/// 清除原生背板（非用户 reduced 语义）：切到 `DWMSBT_NONE` + `DWMWCP_DONOTROUND`，
/// 保留 dark hint 不动，报告 `Fallback` + `material_cleared`，缓存签名置 `None` 以便后续恢复。
pub fn platform_clear<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    key: Option<usize>,
) -> PopupMaterialReport {
    let prev = super::get_popup_material_status(window);
    let req = MaterialRequest {
        dark: prev.dark,
        follow_system: prev.follow_system,
        reduced_transparency: false,
    };
    let Ok(hwnd_handle) = window.hwnd() else {
        let r = make_report(
            req,
            MaterialKind::CssTintFallback,
            MaterialStatus::Failed,
            None,
            Some("window_handle_unavailable"),
        );
        cache_put_entry(key, None, &r);
        return r;
    };
    let hwnd = hwnd_handle.0 as isize;
    let (major, _minor, build) = os_version_tuple();
    let hr_backdrop = set_i32_attribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_NONE);
    if supports_immersive_dark(major, build) {
        let _ = set_i32_attribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND);
        let _ = set_u32_attribute(hwnd, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE);
    }
    let ok = hr_backdrop == S_OK;
    let report = make_report(
        req,
        MaterialKind::CssTintFallback,
        if ok {
            MaterialStatus::Fallback
        } else {
            MaterialStatus::Failed
        },
        Some(hr_backdrop),
        Some(if ok {
            "material_cleared"
        } else {
            "native_api_rejected"
        }),
    );
    cache_put_entry(key, None, &report);
    report
}

/// 只同步 DWM 暗色提示（不重建背板）。
///
/// `follow_system` 参数保留在统一签名中；Windows 上 `dark` 由前端传入与 CSS `.dark` 一致的
/// 计算值，因此即使应用主题与系统主题不一致，CSS tint 仍按应用主题走，`DWMWA_USE_IMMERSIVE_DARK_MODE`
/// 仅作为 DWM 绘制提示。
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

    let Ok(hwnd_handle) = window.hwnd() else {
        let r = make_report(
            req,
            prev.material,
            prev.status,
            None,
            Some("window_handle_unavailable"),
        );
        cache_put(cache_key(window), req, &r);
        return r;
    };
    let hwnd = hwnd_handle.0 as isize;
    let (major, _minor, build) = os_version_tuple();
    let hr = if supports_immersive_dark(major, build) {
        set_i32_attribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            if dark { 1 } else { 0 },
        )
    } else {
        S_OK
    };

    // 若窗口尚未应用过背板（例如前端 effect 先于建窗材质恢复到达），先补齐完整 apply。
    let mut report = if prev.native_api_code.is_none() {
        platform_apply(window, req, cache_key(window))
    } else {
        prev
    };
    report.dark = dark;
    report.follow_system = follow_system;
    if hr != S_OK && supports_immersive_dark(major, build) {
        report.native_api_code = Some(format_hresult(hr));
        tracing::debug!(
            event = "popup_material_theme_sync_failed",
            hr = %format_hresult(hr),
            "DWM 暗色提示设置失败（CSS tint 不受影响）"
        );
    }
    cache_put(cache_key(window), req, &report);
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_backdrop_supported_only_from_win11_22621() {
        // Windows 10 19045 / 22H2 一律不支持
        assert!(!supports_transient_backdrop(10, 0, 19045));
        // Windows 11 21H2 22000 与 22H2 早期 22620 不支持 SYSTEMBACKDROP_TYPE
        assert!(!supports_transient_backdrop(10, 0, 22000));
        assert!(!supports_transient_backdrop(10, 0, 22620));
        // 22621（22H2）与 22631（23H2）支持
        assert!(supports_transient_backdrop(10, 0, 22621));
        assert!(supports_transient_backdrop(10, 0, 22631));
        assert!(supports_transient_backdrop(10, 0, 26100));
    }

    #[test]
    fn immersive_dark_supported_from_win11_22000() {
        assert!(!supports_immersive_dark(10, 19045));
        assert!(supports_immersive_dark(10, 22000));
        assert!(supports_immersive_dark(10, 22621));
    }

    #[test]
    fn backdrop_value_honors_reduced_transparency_and_os_build() {
        assert_eq!(
            expected_backdrop_value(10, 22631, false),
            DWMSBT_TRANSIENTWINDOW
        );
        assert_eq!(expected_backdrop_value(10, 22631, true), DWMSBT_NONE);
        assert_eq!(expected_backdrop_value(10, 19045, false), DWMSBT_NONE);
        assert_eq!(expected_backdrop_value(10, 22000, false), DWMSBT_NONE);
    }

    #[test]
    fn hresult_formatting_is_hex_and_width_stable() {
        assert_eq!(format_hresult(0), "0x00000000");
        assert_eq!(
            format_hresult(windows_sys::Win32::Foundation::E_INVALIDARG),
            "0x80070057"
        );
    }

    #[test]
    fn windows_constants_have_expected_abi_values() {
        assert_eq!(DWMWA_SYSTEMBACKDROP_TYPE, 38);
        assert_eq!(DWMWA_USE_IMMERSIVE_DARK_MODE, 20);
        assert_eq!(DWMWA_WINDOW_CORNER_PREFERENCE, 33);
        assert_eq!(DWMWA_BORDER_COLOR, 34);
        assert_eq!(DWMSBT_NONE, 1);
        assert_eq!(DWMSBT_TRANSIENTWINDOW, 3);
        assert_eq!(DWMWCP_DONOTROUND, 1);
        assert_eq!(DWMWCP_ROUND, 2);
        assert_eq!(DWMWA_COLOR_NONE, 0xFFFFFFFE);
        assert_eq!(core::mem::size_of::<i32>(), 4);
    }

    #[test]
    fn backdrop_verdict_accepts_transient_when_readback_matches() {
        let v = BackdropVerdict::from_attempt(10, 22631, false, S_OK, Some(DWMSBT_TRANSIENTWINDOW));
        assert_eq!(v, BackdropVerdict::Accepted);
        assert_eq!(v.material(), MaterialKind::WindowsDesktopAcrylic);
        assert_eq!(v.status(), MaterialStatus::ApiAccepted);
        assert_eq!(v.diagnostic_code(), None);
    }

    #[test]
    fn backdrop_verdict_rejects_when_api_fails_or_readback_differs() {
        let e_invalidarg = windows_sys::Win32::Foundation::E_INVALIDARG;
        for (hr, readback) in [
            (e_invalidarg, None),
            (S_OK, None),
            (S_OK, Some(DWMSBT_NONE)),
            (S_OK, Some(DWMSBT_TRANSIENTWINDOW + 1)),
        ] {
            let v = BackdropVerdict::from_attempt(10, 22621, false, hr, readback);
            assert_eq!(
                v,
                BackdropVerdict::Rejected,
                "hr={hr:#x} readback={readback:?}"
            );
            assert_eq!(v.material(), MaterialKind::CssTintFallback);
            assert_eq!(v.status(), MaterialStatus::Fallback);
            assert_eq!(v.diagnostic_code(), Some("native_api_rejected"));
        }
    }

    #[test]
    fn backdrop_verdict_marks_old_builds_unsupported_or_fallback_by_hresult() {
        let e_invalidarg = windows_sys::Win32::Foundation::E_INVALIDARG;
        for build in [19045, 22000, 22620] {
            let ok = BackdropVerdict::from_attempt(10, build, false, S_OK, Some(DWMSBT_NONE));
            assert_eq!(
                ok,
                BackdropVerdict::UnsupportedBuild { hr_ok: true },
                "build={build}"
            );
            assert_eq!(ok.material(), MaterialKind::CssTintFallback);
            assert_eq!(ok.status(), MaterialStatus::Unsupported);
            assert_eq!(ok.diagnostic_code(), Some("unsupported_os_version"));

            let failed = BackdropVerdict::from_attempt(10, build, false, e_invalidarg, None);
            assert_eq!(
                failed,
                BackdropVerdict::UnsupportedBuild { hr_ok: false },
                "build={build}"
            );
            assert_eq!(failed.material(), MaterialKind::CssTintFallback);
            assert_eq!(failed.status(), MaterialStatus::Fallback);
            assert_eq!(failed.diagnostic_code(), Some("unsupported_os_version"));
        }
    }

    #[test]
    fn backdrop_verdict_reduced_requires_confirmed_clear() {
        let ok = BackdropVerdict::from_attempt(10, 22631, true, S_OK, Some(DWMSBT_NONE));
        assert_eq!(ok, BackdropVerdict::ReducedCleared);
        assert_eq!(ok.material(), MaterialKind::CssTintFallback);
        assert_eq!(ok.status(), MaterialStatus::DisabledByUser);
        assert_eq!(ok.diagnostic_code(), Some("reduced_transparency_requested"));

        // 旧 build 上 reduced 仍以「背板确认切到 NONE」为准，而不是走 unsupported 分支
        let old_build = BackdropVerdict::from_attempt(10, 19045, true, S_OK, Some(DWMSBT_NONE));
        assert_eq!(old_build, BackdropVerdict::ReducedCleared);

        let e_invalidarg = windows_sys::Win32::Foundation::E_INVALIDARG;
        for (hr, readback) in [
            (e_invalidarg, None),
            (S_OK, None),
            (S_OK, Some(DWMSBT_TRANSIENTWINDOW)),
        ] {
            let failed = BackdropVerdict::from_attempt(10, 22631, true, hr, readback);
            assert_eq!(
                failed,
                BackdropVerdict::ReducedClearFailed,
                "hr={hr:#x} readback={readback:?}"
            );
            assert_eq!(failed.material(), MaterialKind::CssTintFallback);
            assert_eq!(failed.status(), MaterialStatus::Failed);
            assert_eq!(failed.diagnostic_code(), Some("native_api_rejected"));
        }
    }
}
