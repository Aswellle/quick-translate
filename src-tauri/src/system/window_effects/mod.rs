// src-tauri/src/system/window_effects/mod.rs
// 浮窗跨平台原生材质适配层（单一来源）
//
// 职责边界：
//   - OS 原生层负责真正的桌面采样与模糊（Windows DWM system backdrop / macOS Liquid Glass / Popover）；
//     Linux 无通用原生模糊能力，如实返回 unsupported，由 CSS tint 承担可读性。
//   - CSS 层负责应用主题色调（tint）、唯一圆角、单一边缘描线与正文阅读衬底。
//   - `set_effects` 或 `DwmSetWindowAttribute` 返回成功只代表「API 接受了请求」，不代表截图观感已达标；
//     因此报告显式区分 `api_accepted` / `requested` / `unsupported` / `failed` / `disabled_by_user` /
//     `fallback`，视觉验收由实机截图另行确认。
//
// 幂等与调用纪律：
//   - macOS 的 Tauri `set_effects` 每次会先 clear 再重建玻璃子视图（见 tauri-2.12.5/src/vibrancy/macos.rs），
//     必须严格按状态签名去重，只在首次、reduced 开关切换或材质变化时调用。
//   - Windows 的 `DwmSetWindowAttribute` 是微秒级同步调用，重设幂等；缓存用于在「主题 dark hint 单变」时
//     只改提示位而不重设背板，同时保存最近一次报告供前端 `get_popup_material_status` 查询。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use tauri::{Manager, WebviewWindow};

pub const POPUP_WINDOW_LABEL: &str = "popup";

/// 原生材质标识（下发给前端作为 `data-popup-material` 值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterialKind {
    /// Windows 11 Build 22621+ 的 DWM `DWMSBT_TRANSIENTWINDOW`（Desktop Acrylic）
    WindowsDesktopAcrylic,
    /// macOS 26+ Tauri `Effect::LiquidGlassRegular`
    MacLiquidGlassRegular,
    /// macOS 15 及以下 Tauri `Effect::Popover` 回退
    MacPopover,
    /// CSS 主题半透明/近实色回退（Win10、Win11 22000–22620、Linux、API 失败或旧系统回退）
    CssTintFallback,
}

impl MaterialKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WindowsDesktopAcrylic => "windows_desktop_acrylic",
            Self::MacLiquidGlassRegular => "mac_liquid_glass_regular",
            Self::MacPopover => "mac_popover",
            Self::CssTintFallback => "css_tint_fallback",
        }
    }
}

/// 材质请求在原生 API 层的真实状态（不含「视觉已验证」这种只能由截图得出的结论）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterialStatus {
    /// DWM 返回 S_OK 且读回值一致（仅代表原生属性已被接受，不代表视觉截图已验收）
    ApiAccepted,
    /// 已提交请求（如 macOS Tauri `set_effects` 投递到主线程队列成功，内部结果不可直接读回）
    Requested,
    /// 当前 OS 版本或平台不支持该原生材质
    Unsupported,
    /// 原生 API 明确返回失败
    Failed,
    /// 用户或系统开启了减少透明效果，原生材质已主动撤除
    DisabledByUser,
    /// 正在使用 CSS 回退（API 失败后降级、旧系统降级等）
    Fallback,
}

impl MaterialStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApiAccepted => "api_accepted",
            Self::Requested => "requested",
            Self::Unsupported => "unsupported",
            Self::Failed => "failed",
            Self::DisabledByUser => "disabled_by_user",
            Self::Fallback => "fallback",
        }
    }

    /// 前端是否启用「原生材质承担模糊、CSS 只加薄 tint」模式。
    pub const fn is_native_material_active(self) -> bool {
        matches!(self, Self::ApiAccepted | Self::Requested)
    }
}

/// 浮窗材质能力快照。
#[derive(Debug, Clone, Serialize)]
pub struct PopupMaterialCapabilities {
    pub platform: String,
    pub os_version: String,
    pub preferred_material: MaterialKind,
    pub fallback_material: MaterialKind,
    pub native_supported: bool,
    pub supports_transient_backdrop: bool,
    pub supports_dark_hint: bool,
}

/// 一次材质应用或状态查询的报告。
#[derive(Debug, Clone, Serialize)]
pub struct PopupMaterialReport {
    pub platform: String,
    pub os_version: String,
    pub material: MaterialKind,
    pub status: MaterialStatus,
    /// 关键原生 API 的返回码（Windows 为 `0x00000000` 形式的 HRESULT；无原生调用为 None）
    pub native_api_code: Option<String>,
    /// 降级或撤除原因码（如 `unsupported_os_version` / `reduced_transparency_requested` /
    /// `native_api_rejected` / `window_handle_unavailable`）
    pub diagnostic_code: Option<String>,
    pub dark: bool,
    pub follow_system: bool,
    pub reduced_transparency: bool,
    pub native_supported: bool,
}

impl PopupMaterialReport {
    pub fn css_mode(&self) -> &'static str {
        if self.reduced_transparency || self.status == MaterialStatus::DisabledByUser {
            "reduced"
        } else if self.status.is_native_material_active() {
            "native"
        } else {
            "fallback"
        }
    }
}

/// 材质调用的完整输入（也是幂等判重的签名）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterialRequest {
    pub dark: bool,
    pub follow_system: bool,
    pub reduced_transparency: bool,
}

impl MaterialRequest {
    pub const fn default_startup() -> Self {
        Self {
            dark: false,
            follow_system: true,
            reduced_transparency: false,
        }
    }

    /// 由应用主题配置与减少透明开关构造请求。
    ///
    /// `theme` 取值 `"light" | "dark" | "system"`；`"system"` 时 `follow_system = true`
    /// 且 `dark` 取系统当前明暗（`system_dark`），避免首帧原生 hint 硬编码浅色。
    pub fn from_theme_and_reduced(
        theme: &str,
        reduce_transparency: bool,
        system_dark: bool,
    ) -> Self {
        Self {
            dark: match theme {
                "dark" => true,
                "light" => false,
                _ => system_dark,
            },
            follow_system: theme == "system",
            reduced_transparency: reduce_transparency,
        }
    }
}

struct MaterialCacheEntry {
    /// 产生该报告的材质请求；`None` 表示由 `clear_popup_material` 主动撤除，
    /// 后续 `apply` 不得按签名去重跳过恢复。
    request: Option<MaterialRequest>,
    report: PopupMaterialReport,
}

fn cache() -> &'static Mutex<HashMap<usize, MaterialCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<usize, MaterialCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 按原生句柄（Windows HWND）或窗口标签哈希（macOS/Linux）取得稳定缓存键。
/// 窗口销毁重建后 Windows 句柄地址由 DWM 属性直接重设（幂等），macOS 通过标签哈希区分单实例浮窗。
pub(crate) fn cache_key<R: tauri::Runtime>(window: &WebviewWindow<R>) -> Option<usize> {
    #[cfg(target_os = "windows")]
    {
        window.hwnd().ok().map(|h| h.0 as usize)
    }
    #[cfg(not(target_os = "windows"))]
    {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        window.label().hash(&mut h);
        Some(h.finish() as usize)
    }
}

pub(crate) fn cache_get(
    key: Option<usize>,
) -> Option<(Option<MaterialRequest>, PopupMaterialReport)> {
    let k = key?;
    let c = cache().lock().ok()?;
    c.get(&k).map(|e| (e.request, e.report.clone()))
}

pub(crate) fn cache_put(key: Option<usize>, req: MaterialRequest, report: &PopupMaterialReport) {
    cache_put_entry(key, Some(req), report);
}

pub(crate) fn cache_put_entry(
    key: Option<usize>,
    request: Option<MaterialRequest>,
    report: &PopupMaterialReport,
) {
    if let (Some(k), Ok(mut c)) = (key, cache().lock()) {
        c.insert(
            k,
            MaterialCacheEntry {
                request,
                report: report.clone(),
            },
        );
    }
}

pub(crate) fn cache_invalidate(key: Option<usize>) {
    if let (Some(k), Ok(mut c)) = (key, cache().lock()) {
        c.remove(&k);
    }
}

/// 查询平台与当前 OS 的能力快照（不触碰窗口）。
pub fn capabilities() -> PopupMaterialCapabilities {
    platform_capabilities()
}

/// 读取浮窗最近一次材质报告（尚未 apply 时基于默认启动状态给出推断快照）。
pub fn get_popup_material_status<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
) -> PopupMaterialReport {
    if let Some((_, report)) = cache_get(cache_key(window)) {
        return report;
    }
    build_initial_report(MaterialRequest::default_startup())
}

pub fn build_initial_report(req: MaterialRequest) -> PopupMaterialReport {
    let caps = platform_capabilities();
    if req.reduced_transparency {
        return PopupMaterialReport {
            platform: caps.platform,
            os_version: caps.os_version,
            material: MaterialKind::CssTintFallback,
            status: MaterialStatus::DisabledByUser,
            native_api_code: None,
            diagnostic_code: Some("reduced_transparency_requested".to_string()),
            dark: req.dark,
            follow_system: req.follow_system,
            reduced_transparency: req.reduced_transparency,
            native_supported: caps.native_supported,
        };
    }
    PopupMaterialReport {
        platform: caps.platform,
        os_version: caps.os_version,
        // material 与 status 保持自洽：native_supported 时目标材质即 preferred_material
        // （尚未 apply 的状态为 Requested）；不支持时 preferred_material 本身就是 CssTintFallback。
        material: caps.preferred_material,
        status: if caps.native_supported {
            MaterialStatus::Requested
        } else {
            MaterialStatus::Unsupported
        },
        native_api_code: None,
        diagnostic_code: if caps.native_supported {
            None
        } else {
            Some("native_material_unsupported".to_string())
        },
        dark: req.dark,
        follow_system: req.follow_system,
        reduced_transparency: req.reduced_transparency,
        native_supported: caps.native_supported,
    }
}

/// 应用或同步浮窗原生材质（幂等：完全相同的请求签名直接返回缓存报告，不重复构造原生效果）。
pub fn apply_popup_material<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    req: MaterialRequest,
) -> PopupMaterialReport {
    let key = cache_key(window);
    if let Some((prev_req, prev_report)) = cache_get(key) {
        if prev_req == Some(req) {
            return prev_report;
        }
    }
    platform_apply(window, req, key)
}

/// 强制重新应用（忽略幂等缓存）：用于窗口创建后首帧 show 前确保落位，或恢复路径。
pub fn apply_popup_material_force<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    req: MaterialRequest,
) -> PopupMaterialReport {
    cache_invalidate(cache_key(window));
    apply_popup_material(window, req)
}

/// 同步主题明暗：只改主题相关原生属性（Windows dark hint / macOS NSWindow appearance），
/// 不重建背板或玻璃子视图；缓存报告同步更新，保证后续 apply 不丢主题状态。
pub fn sync_popup_theme<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    dark: bool,
    follow_system: bool,
) -> PopupMaterialReport {
    let key = cache_key(window);
    let prev_entry = cache_get(key);
    if let Some((Some(prev_req), prev_report)) = &prev_entry {
        if prev_req.dark == dark && prev_req.follow_system == follow_system {
            return prev_report.clone();
        }
    }
    let was_cleared = prev_entry.as_ref().is_some_and(|(req, _)| req.is_none());
    let report = platform_sync_theme(window, dark, follow_system);
    if was_cleared {
        // clear 状态在主题同步后仍保持「已撤除」：仅刷新主题字段，不把请求签名写成可 apply 去重的形态。
        cache_put_entry(key, None, &report);
    }
    report
}

/// 同步减少透明效果（`enhanced = true` 表示开启「减少透明效果」）。
/// 与 `apply_popup_material` 共用同一签名幂等入口，避免重复写 DWM 属性与重复日志。
pub fn sync_popup_transparency<R: tauri::Runtime>(
    window: &WebviewWindow<R>,
    enhanced: bool,
) -> PopupMaterialReport {
    let prev = get_popup_material_status(window);
    apply_popup_material(
        window,
        MaterialRequest {
            dark: prev.dark,
            follow_system: prev.follow_system,
            reduced_transparency: enhanced,
        },
    )
}

/// 清除浮窗原生材质并降级为 CSS 半透明回退底色。
///
/// 与「用户开启减少透明」（`DisabledByUser`）区分：这里返回 `Fallback` + `material_cleared`，
/// 且缓存请求签名为 `None`，后续显式 `apply_popup_material` / `sync_popup_transparency` 可正常恢复原生材质。
pub fn clear_popup_material<R: tauri::Runtime>(window: &WebviewWindow<R>) -> PopupMaterialReport {
    platform_clear(window, cache_key(window))
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod other;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "macos")]
use macos::{platform_apply, platform_capabilities, platform_clear, platform_sync_theme};
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
use other::{platform_apply, platform_capabilities, platform_clear, platform_sync_theme};
#[cfg(target_os = "windows")]
use windows::{platform_apply, platform_capabilities, platform_clear, platform_sync_theme};

/// Linux 及其他非 Windows/macOS 平台的 CSS tint 回退决策（纯函数）。
///
/// `other.rs` 只做窗口参数透传与缓存读写，报告构造全部落在这里：这样即使在 Windows/macOS 宿主上
/// 也能跨平台编译并运行单测，覆盖「如实上报 unsupported、不谎报原生材质」的回退契约。
/// 非 Linux/macOS 的非测试构建不引用本模块，故仅在测试或回退平台下编译，避免 dead_code 告警。
#[cfg(any(test, not(any(target_os = "windows", target_os = "macos"))))]
mod css_fallback {
    use super::{
        MaterialKind, MaterialRequest, MaterialStatus, PopupMaterialCapabilities,
        PopupMaterialReport,
    };

    pub(crate) fn capabilities(os_version: &str) -> PopupMaterialCapabilities {
        PopupMaterialCapabilities {
            platform: "linux_or_other".to_string(),
            os_version: os_version.to_string(),
            preferred_material: MaterialKind::CssTintFallback,
            fallback_material: MaterialKind::CssTintFallback,
            native_supported: false,
            supports_transient_backdrop: false,
            supports_dark_hint: false,
        }
    }

    /// 非减少透明：`unsupported` + `native_material_unsupported`；
    /// 减少透明：`disabled_by_user` + `reduced_transparency_requested`。
    pub(crate) fn apply_report(
        caps: &PopupMaterialCapabilities,
        req: MaterialRequest,
    ) -> PopupMaterialReport {
        let (status, diagnostic) = if req.reduced_transparency {
            (
                MaterialStatus::DisabledByUser,
                "reduced_transparency_requested",
            )
        } else {
            (MaterialStatus::Unsupported, "native_material_unsupported")
        };
        PopupMaterialReport {
            platform: caps.platform.clone(),
            os_version: caps.os_version.clone(),
            material: MaterialKind::CssTintFallback,
            status,
            native_api_code: None,
            diagnostic_code: Some(diagnostic.to_string()),
            dark: req.dark,
            follow_system: req.follow_system,
            reduced_transparency: req.reduced_transparency,
            native_supported: false,
        }
    }

    /// 主动撤除材质：保留主题字段、清掉 reduced 标志，诊断码 `material_cleared`，
    /// 使前端回到普通 CSS 回退档位。
    pub(crate) fn clear_report(prev: &PopupMaterialReport) -> PopupMaterialReport {
        PopupMaterialReport {
            platform: prev.platform.clone(),
            os_version: prev.os_version.clone(),
            material: MaterialKind::CssTintFallback,
            status: MaterialStatus::Unsupported,
            native_api_code: None,
            diagnostic_code: Some("material_cleared".to_string()),
            dark: prev.dark,
            follow_system: prev.follow_system,
            reduced_transparency: false,
            native_supported: false,
        }
    }

    /// 主题同步沿用上一条报告的减少透明开关，避免只切主题时误恢复原生/普通档位。
    pub(crate) fn sync_theme_request(
        prev: &PopupMaterialReport,
        dark: bool,
        follow_system: bool,
    ) -> MaterialRequest {
        MaterialRequest {
            dark,
            follow_system,
            reduced_transparency: prev.reduced_transparency,
        }
    }
}

// 浮窗圆角半径唯一来源为 `popup_geometry::POPUP_CORNER_RADIUS`（CSS `--qt-popup-radius` 同步锁定），
// 本模块不再额外暴露第二份圆角访问器，避免多处读取入口漂移。

/// 供 Tauri command 按 label 查找浮窗（找不到时返回 None，不报错阻断翻译）。
pub fn get_popup_window(app: &tauri::AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(POPUP_WINDOW_LABEL)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn material_kind_wire_strings_are_stable() {
        assert_eq!(
            MaterialKind::WindowsDesktopAcrylic.as_str(),
            "windows_desktop_acrylic"
        );
        assert_eq!(
            MaterialKind::MacLiquidGlassRegular.as_str(),
            "mac_liquid_glass_regular"
        );
        assert_eq!(MaterialKind::MacPopover.as_str(), "mac_popover");
        assert_eq!(MaterialKind::CssTintFallback.as_str(), "css_tint_fallback");

        assert_eq!(
            serde_json::to_value(MaterialKind::WindowsDesktopAcrylic).unwrap(),
            serde_json::json!("windows_desktop_acrylic")
        );
        assert_eq!(
            serde_json::to_value(MaterialStatus::DisabledByUser).unwrap(),
            serde_json::json!("disabled_by_user")
        );
    }

    #[test]
    fn status_strings_distinguish_acceptance_from_visual_verification() {
        assert_eq!(MaterialStatus::ApiAccepted.as_str(), "api_accepted");
        assert_eq!(MaterialStatus::Requested.as_str(), "requested");
        assert_eq!(MaterialStatus::Unsupported.as_str(), "unsupported");
        assert_eq!(MaterialStatus::Failed.as_str(), "failed");
        assert_eq!(MaterialStatus::DisabledByUser.as_str(), "disabled_by_user");
        assert_eq!(MaterialStatus::Fallback.as_str(), "fallback");

        assert!(MaterialStatus::ApiAccepted.is_native_material_active());
        assert!(MaterialStatus::Requested.is_native_material_active());
        assert!(!MaterialStatus::Unsupported.is_native_material_active());
        assert!(!MaterialStatus::Failed.is_native_material_active());
        assert!(!MaterialStatus::DisabledByUser.is_native_material_active());
        assert!(!MaterialStatus::Fallback.is_native_material_active());
    }

    #[test]
    fn reduced_request_takes_css_reduced_mode_and_css_fallback() {
        let req = MaterialRequest {
            dark: true,
            follow_system: false,
            reduced_transparency: true,
        };
        let r = build_initial_report(req);
        assert_eq!(r.status, MaterialStatus::DisabledByUser);
        assert_eq!(r.material, MaterialKind::CssTintFallback);
        assert_eq!(r.css_mode(), "reduced");
        assert_eq!(
            r.diagnostic_code.as_deref(),
            Some("reduced_transparency_requested")
        );
    }

    #[test]
    fn report_serializes_expected_fields() {
        let r = build_initial_report(MaterialRequest::default_startup());
        let v = serde_json::to_value(&r).unwrap();
        for key in [
            "platform",
            "os_version",
            "material",
            "status",
            "native_api_code",
            "diagnostic_code",
            "dark",
            "follow_system",
            "reduced_transparency",
            "native_supported",
        ] {
            assert!(v.get(key).is_some(), "缺少字段 {key}");
        }
    }

    #[test]
    fn capabilities_report_platform_consistently() {
        let caps = capabilities();
        if cfg!(target_os = "windows") {
            assert_eq!(caps.platform, "windows");
            assert_eq!(caps.fallback_material, MaterialKind::CssTintFallback);
        } else if cfg!(target_os = "macos") {
            assert_eq!(caps.platform, "macos");
            assert!(caps.native_supported);
        } else {
            assert_eq!(caps.platform, "linux_or_other");
            assert!(!caps.native_supported);
            assert_eq!(caps.preferred_material, MaterialKind::CssTintFallback);
        }
    }

    #[test]
    fn capabilities_serializes_expected_fields() {
        let v = serde_json::to_value(capabilities()).unwrap();
        for key in [
            "platform",
            "os_version",
            "preferred_material",
            "fallback_material",
            "native_supported",
            "supports_transient_backdrop",
            "supports_dark_hint",
        ] {
            assert!(v.get(key).is_some(), "缺少能力字段 {key}");
        }
    }

    #[test]
    fn request_from_theme_and_reduced_resolves_dark_and_follow_system() {
        for (theme, system_dark, expected_dark, expected_follow) in [
            ("light", true, false, false),
            ("dark", false, true, false),
            ("system", true, true, true),
            ("system", false, false, true),
            ("unknown", true, true, false),
        ] {
            for reduced in [false, true] {
                let req = MaterialRequest::from_theme_and_reduced(theme, reduced, system_dark);
                assert_eq!(req.dark, expected_dark, "theme={theme}");
                assert_eq!(req.follow_system, expected_follow, "theme={theme}");
                assert_eq!(req.reduced_transparency, reduced);
            }
        }
    }

    #[test]
    fn initial_report_non_reduced_material_matches_status() {
        let caps = capabilities();
        let r = build_initial_report(MaterialRequest::default_startup());
        assert_eq!(r.material, caps.preferred_material);
        if caps.native_supported {
            assert_eq!(r.status, MaterialStatus::Requested);
            assert_eq!(r.css_mode(), "native");
        } else {
            assert_eq!(r.status, MaterialStatus::Unsupported);
            assert_eq!(r.material, MaterialKind::CssTintFallback);
            assert_eq!(r.css_mode(), "fallback");
        }
    }

    #[test]
    fn globals_css_popup_shell_follows_single_radius_and_single_edge_contract() {
        // 直接读前端 globals.css 原文（绕过 bundler 的 CSS 模块转换，与源码契约测试同理）
        let css = include_str!("../../../../src/styles/globals.css");

        // 1. 圆角唯一 token 存在，且与 Rust 常量一致（POPUP_CORNER_RADIUS = 8px）
        assert!(css.contains("--qt-popup-radius:     8px"));
        assert_eq!(crate::system::popup_geometry::POPUP_CORNER_RADIUS, 8.0);

        // 2. .popup-container 基础规则：唯一圆角、无 backdrop-filter、无外 box-shadow 变量
        let start = css
            .find(".popup-container {")
            .expect("存在 .popup-container 基础规则");
        let end = css[start..].find('}').expect("规则闭合") + start;
        let rule = &css[start..end];
        assert!(rule.contains("border-radius: var(--qt-popup-radius)"));
        assert!(
            !rule.contains("backdrop-filter:"),
            ".popup-container 不应常驻 backdrop-filter"
        );
        assert!(!rule.contains("box-shadow: var(--popup-glass-shadow)"));

        // 3. ::after 双内圈描边已关闭；::before 无 radial 强白斑与 inset 亮线
        assert!(
            css.contains(".popup-container::after {\n  content: none;")
                || css.contains(".popup-container::after {\r\n  content: none;")
        );
        let b_start = css.find(".popup-container::before {").unwrap();
        let b_end = css[b_start..].find('}').unwrap() + b_start;
        let b_rule = &css[b_start..b_end];
        assert!(!b_rule.contains("radial-gradient"));
        assert!(!b_rule.contains("inset 0 1px"));

        // 4. 红绿灯焦点环内缩 2px 不被裁切，且 reduced-motion 下关闭位移/缩放
        assert!(css.contains("outline-offset: -2px"));
        let rm = css.find("@media (prefers-reduced-motion: reduce)").unwrap();
        let rm_slice: String = css[rm..].chars().take(700).collect();
        assert!(rm_slice.contains(".traffic-light"));
        assert!(rm_slice.contains("transform: none !important"));

        // 5. 后端报告驱动的 CSS 档位规则唯一、不重复堆叠（避免改一处漏一处）
        assert!(css.contains(
            ":root:where([data-popup-material=\"fallback\"]):where(:not(.reduce-transparency)) .popup-container"
        ));
        assert_eq!(
            css.matches(
                ":root[data-popup-material=\"reduced\"]:not(.reduce-transparency) .popup-container"
            )
            .count(),
            1
        );

        // 6. 三条 reduced 路径（@media / .reduce-transparency / data-popup-material）底色 alpha 一致，
        //    切换路径时不得出现 0.94 → 0.96 之类的底色闪变。
        assert!(!css.contains("rgba(255, 255, 255, 0.96)"));
        assert!(!css.contains("rgba(28, 28, 30, 0.95)"));
        assert!(css.contains("background: rgba(255, 255, 255, 0.94);"));
        assert!(css.contains("background: rgba(28, 28, 30, 0.92);"));

        // 7. 浅色 native 浮窗三级文字 token：实测最差玻璃底（纯黑背景下约 152 灰）需 ≥4.5:1。
        //    #3A3A3E 在该底色上只有 3.93:1；#2C2C30 为 4.82:1。
        assert!(css.contains("--text-tertiary: #2C2C30;"));
        let lin = |c: f64| {
            let c = c / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        let lum = |r: u8, g: u8, b: u8| {
            0.2126 * lin(r as f64) + 0.7152 * lin(g as f64) + 0.0722 * lin(b as f64)
        };
        let fg = lum(0x2C, 0x2C, 0x30);
        let bg = lum(152, 152, 152);
        let ratio = (bg + 0.05) / (fg + 0.05);
        assert!(ratio >= 4.5, "浅色 tertiary 在最差玻璃底上仅 {ratio:.2}:1");
    }

    // ── Linux / 其他平台 CSS 回退（other.rs 委托给 css_fallback，跨平台可测） ──

    #[test]
    fn css_fallback_capabilities_report_no_native_material() {
        let caps = css_fallback::capabilities("linux");
        assert_eq!(caps.platform, "linux_or_other");
        assert_eq!(caps.os_version, "linux");
        assert_eq!(caps.preferred_material, MaterialKind::CssTintFallback);
        assert_eq!(caps.fallback_material, MaterialKind::CssTintFallback);
        assert!(!caps.native_supported);
        assert!(!caps.supports_transient_backdrop);
        assert!(!caps.supports_dark_hint);
    }

    #[test]
    fn css_fallback_apply_reports_unsupported_without_native_api() {
        let caps = css_fallback::capabilities("linux");
        let req = MaterialRequest {
            dark: true,
            follow_system: false,
            reduced_transparency: false,
        };
        let r = css_fallback::apply_report(&caps, req);
        assert_eq!(r.platform, "linux_or_other");
        assert_eq!(r.os_version, "linux");
        assert_eq!(r.material, MaterialKind::CssTintFallback);
        assert_eq!(r.status, MaterialStatus::Unsupported);
        assert_eq!(r.native_api_code, None);
        assert_eq!(
            r.diagnostic_code.as_deref(),
            Some("native_material_unsupported")
        );
        assert!(r.dark);
        assert!(!r.follow_system);
        assert!(!r.reduced_transparency);
        assert!(!r.native_supported);
        assert_eq!(r.css_mode(), "fallback");
    }

    #[test]
    fn css_fallback_reduced_reports_disabled_by_user() {
        let caps = css_fallback::capabilities("linux");
        let req = MaterialRequest {
            dark: false,
            follow_system: true,
            reduced_transparency: true,
        };
        let r = css_fallback::apply_report(&caps, req);
        assert_eq!(r.material, MaterialKind::CssTintFallback);
        assert_eq!(r.status, MaterialStatus::DisabledByUser);
        assert_eq!(r.native_api_code, None);
        assert_eq!(
            r.diagnostic_code.as_deref(),
            Some("reduced_transparency_requested")
        );
        assert!(r.reduced_transparency);
        assert!(!r.native_supported);
        assert_eq!(r.css_mode(), "reduced");
    }

    #[test]
    fn css_fallback_clear_keeps_theme_and_resets_reduced() {
        let caps = css_fallback::capabilities("linux");
        let prev = css_fallback::apply_report(
            &caps,
            MaterialRequest {
                dark: true,
                follow_system: false,
                reduced_transparency: true,
            },
        );
        let r = css_fallback::clear_report(&prev);
        assert_eq!(r.platform, prev.platform);
        assert_eq!(r.os_version, prev.os_version);
        assert_eq!(r.material, MaterialKind::CssTintFallback);
        assert_eq!(r.status, MaterialStatus::Unsupported);
        assert_eq!(r.native_api_code, None);
        assert_eq!(r.diagnostic_code.as_deref(), Some("material_cleared"));
        assert!(r.dark);
        assert!(!r.follow_system);
        assert!(!r.reduced_transparency);
        assert!(!r.native_supported);
        assert_eq!(r.css_mode(), "fallback");
    }

    #[test]
    fn css_fallback_sync_theme_preserves_reduced_flag() {
        let caps = css_fallback::capabilities("linux");
        let prev = css_fallback::apply_report(
            &caps,
            MaterialRequest {
                dark: false,
                follow_system: false,
                reduced_transparency: true,
            },
        );
        let req = css_fallback::sync_theme_request(&prev, true, true);
        assert!(req.dark);
        assert!(req.follow_system);
        assert!(req.reduced_transparency);
        let report = css_fallback::apply_report(&caps, req);
        assert_eq!(report.status, MaterialStatus::DisabledByUser);
        assert_eq!(report.css_mode(), "reduced");
    }

    #[test]
    fn css_fallback_cache_roundtrip_allows_restore_after_clear() {
        let key = Some(usize::MAX - 0x5f);
        let caps = css_fallback::capabilities("linux");
        let req = MaterialRequest {
            dark: false,
            follow_system: true,
            reduced_transparency: false,
        };
        let applied = css_fallback::apply_report(&caps, req);
        cache_put(key, req, &applied);
        let (cached_req, cached_report) = cache_get(key).expect("apply 后缓存命中");
        assert_eq!(cached_req, Some(req));
        assert_eq!(cached_report.status, MaterialStatus::Unsupported);

        let cleared = css_fallback::clear_report(&cached_report);
        cache_put_entry(key, None, &cleared);
        let (cached_req, cached_report) = cache_get(key).expect("clear 后缓存命中");
        assert_eq!(
            cached_req, None,
            "clear 后请求签名必须为 None 才能阻止幂等跳过"
        );
        assert_eq!(cached_report.status, MaterialStatus::Unsupported);
        assert_eq!(
            cached_report.diagnostic_code.as_deref(),
            Some("material_cleared")
        );

        // 后续再次 apply 仍能正常写回并恢复 fallback 档位
        cache_put(key, req, &applied);
        let (cached_req, cached_report) = cache_get(key).expect("恢复后缓存命中");
        assert_eq!(cached_req, Some(req));
        assert_eq!(cached_report.css_mode(), "fallback");
        cache_invalidate(key);
        assert!(cache_get(key).is_none());
    }
}
