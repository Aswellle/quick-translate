// src/windows/popup/popupMaterialMode.ts
// 浮窗 CSS 材质档位的纯决策函数（前端唯一材质档位映射）
//
// 后端 window_effects 报告「原生 API 请求状态」，前端据此决定 CSS 该多薄：
//   - native   ：原生材质请求已被接受（api_accepted / requested）→ CSS 薄 tint 让桌面模糊当主角
//   - fallback ：原生材质不可用或调用失败（unsupported / failed / fallback）→ CSS 更实的半透明底色
//   - reduced  ：减少透明效果开启（disabled_by_user 或本地已知 reduce 生效）→ CSS 近实色面板
//
// 注意：即使状态是 api_accepted 也不等于「截图视觉已验收」—— CSS 层始终保留最低限度的
// 阅读衬底与文字对比度保障，不把可读性完全押给原生背板。

import type { PopupMaterialReport } from "@/lib/commands";

export type PopupCssMaterialMode = "native" | "fallback" | "reduced";

export function resolvePopupCssMode(
  report: Pick<PopupMaterialReport, "status" | "reduced_transparency"> | null,
  localReduced: boolean
): PopupCssMaterialMode {
  if (localReduced || report?.reduced_transparency || report?.status === "disabled_by_user") {
    return "reduced";
  }
  if (!report) {
    // 尚未拿到后端报告：保守用更实的 fallback，避免先闪透明板再变实
    return "fallback";
  }
  if (report.status === "api_accepted" || report.status === "requested") {
    return "native";
  }
  return "fallback";
}
