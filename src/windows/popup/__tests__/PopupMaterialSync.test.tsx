// src/windows/popup/__tests__/PopupMaterialSync.test.tsx
// 浮窗材质状态与 CSS 玻璃层契约测试
//
// 覆盖三层：
//   1. resolvePopupCssMode 纯函数：原生请求被接受 vs 回退 vs 减少透明
//   2. PopupWindow 挂载时的同步顺序：reduced 先切 CSS 实色再撤原生；退出 reduced 先恢复原生再切薄 tint
// （CSS 玻璃外壳结构契约由 Rust include_str! 单元测试直接读 globals.css 原文验证）

// @vitest-environment jsdom
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

const mocks = vi.hoisted(() => ({
  hidePopup: vi.fn(async () => {}),
  resizePopup: vi.fn(async () => {}),
  getPopupGeometry: vi.fn(async () => ({
    width_normal: 400,
    width_wide: 520,
    height_collapsed: 44,
    height_loading: 160,
    min_width: 280,
    max_width: 520,
    min_height: 40,
    max_height: 480,
  })),
  activatePopup: vi.fn(async () => {}),
  rememberPopupPosition: vi.fn(async () => {}),
  setPopupTheme: vi.fn(async () => {}),
  setPopupTransparency: vi.fn(async (_enhanced: boolean) => {}),
  getPopupMaterialStatus: vi.fn(async (): Promise<import('@/lib/commands').PopupMaterialReport | null> => ({
    platform: "windows",
    os_version: "10.0.22631",
    material: "windows_desktop_acrylic",
    status: "api_accepted",
    native_api_code: "0x00000000",
    diagnostic_code: null,
    dark: false,
    follow_system: true,
    reduced_transparency: false,
    native_supported: true,
  })),
}));

vi.mock("@/lib/commands", () => mocks);

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ startDragging: vi.fn(async () => {}) }),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

import { PopupWindow } from "../PopupWindow";
import { resolvePopupCssMode } from "../popupMaterialMode";
import { useConfigStore } from "@/stores/configStore";
import type { AppConfig } from "@/lib/commands";
function installMatchMedia(matchesReduced = false) {
  Object.defineProperty(window, "matchMedia", {
    writable: true,
    value: (query: string) => ({
      matches: query.includes("prefers-reduced-transparency") ? matchesReduced : false,
      media: query,
      addEventListener: () => {},
      removeEventListener: () => {},
      addListener: () => {},
      removeListener: () => {},
    }),
  });
}

function setConfigTheme(theme: "system" | "light" | "dark", reduceTransparency = false) {
  const base = useConfigStore.getState().config;
  useConfigStore.setState({
    config: {
      ...(base ?? ({} as AppConfig)),
      theme,
      reduce_transparency: reduceTransparency,
    } as AppConfig,
  });
}

describe("resolvePopupCssMode 材质档位决策", () => {
  it("原生请求被接受时使用 native（薄 tint 让 OS 材质当主角）", () => {
    expect(resolvePopupCssMode({ status: "api_accepted", reduced_transparency: false }, false)).toBe("native");
    expect(resolvePopupCssMode({ status: "requested", reduced_transparency: false }, false)).toBe("native");
  });

  it("原生不支持或失败时使用更实的 fallback，绝不按 OS 版本硬猜", () => {
    for (const status of ["unsupported", "failed", "fallback"] as const) {
      expect(resolvePopupCssMode({ status, reduced_transparency: false }, false)).toBe("fallback");
    }
    expect(resolvePopupCssMode(null, false)).toBe("fallback");
  });

  it("减少透明优先于一切原生状态（含本地开关或报告字段）", () => {
    expect(resolvePopupCssMode({ status: "api_accepted", reduced_transparency: true }, false)).toBe("reduced");
    expect(resolvePopupCssMode({ status: "disabled_by_user", reduced_transparency: false }, false)).toBe("reduced");
    expect(resolvePopupCssMode({ status: "api_accepted", reduced_transparency: false }, true)).toBe("reduced");
  });
});

describe("PopupWindow 原生材质同步顺序", () => {
  let container: HTMLDivElement;
  let root: Root;
  let originalOrder: string[];

  beforeEach(() => {
    vi.clearAllMocks();
    installMatchMedia(false);
    originalOrder = [];
    document.documentElement.removeAttribute("data-popup-material");
    setConfigTheme("light", false);
    mocks.getPopupMaterialStatus.mockResolvedValue({
      platform: "windows",
      os_version: "10.0.22631",
      material: "windows_desktop_acrylic",
      status: "api_accepted",
      native_api_code: "0x00000000",
      diagnostic_code: null,
      dark: false,
      follow_system: true,
      reduced_transparency: false,
      native_supported: true,
    });
    mocks.setPopupTheme.mockImplementation(async () => {
      originalOrder.push("theme");
    });
    mocks.setPopupTransparency.mockImplementation(async (enhanced: boolean) => {
      originalOrder.push(`transparency:${enhanced}`);
    });
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
    document.documentElement.removeAttribute("data-popup-material");
    setConfigTheme("system", false);
  });

  it("正常模式在原生材质请求被接受后把 CSS 切到 native 薄 tint", async () => {
    await act(async () => {
      root.render(<PopupWindow />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(mocks.setPopupTheme).toHaveBeenCalled();
    expect(mocks.setPopupTransparency).toHaveBeenCalledWith(false);
    expect(document.documentElement.getAttribute("data-popup-material")).toBe("native");
  });

  it("原生 API 报告 unsupported 时前端 CSS 使用 fallback 而非薄 tint", async () => {
    mocks.getPopupMaterialStatus.mockResolvedValue({
      platform: "windows",
      os_version: "10.0.19045",
      material: "css_tint_fallback",
      status: "unsupported",
      native_api_code: "0x00000000",
      diagnostic_code: "unsupported_os_version",
      dark: false,
      follow_system: true,
      reduced_transparency: false,
      native_supported: false,
    });
    await act(async () => {
      root.render(<PopupWindow />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(document.documentElement.getAttribute("data-popup-material")).toBe("fallback");
  });

  it("开启减少透明时先把 CSS 切为 reduced 再撤除原生材质", async () => {
    setConfigTheme("dark", true);
    mocks.getPopupMaterialStatus.mockResolvedValue({
      platform: "windows",
      os_version: "10.0.22631",
      material: "css_tint_fallback",
      status: "disabled_by_user",
      native_api_code: "0x00000000",
      diagnostic_code: "reduced_transparency_requested",
      dark: true,
      follow_system: false,
      reduced_transparency: true,
      native_supported: true,
    });
    mocks.setPopupTransparency.mockImplementation(async (enhanced: boolean) => {
      originalOrder.push(`transparency:${enhanced}|css=${document.documentElement.getAttribute("data-popup-material")}`);
    });

    await act(async () => {
      root.render(<PopupWindow />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    expect(mocks.setPopupTransparency).toHaveBeenCalledWith(true);
    const tIdx = originalOrder.findIndex((s) => s.startsWith("transparency:true|css=reduced"));
    expect(tIdx).toBeGreaterThanOrEqual(0);
    expect(document.documentElement.getAttribute("data-popup-material")).toBe("reduced");
  });

  it("后端 IPC 失败时保持安全回退 CSS 不崩溃", async () => {
    mocks.setPopupTransparency.mockRejectedValue(new Error("ipc failed"));
    await act(async () => {
      root.render(<PopupWindow />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(document.documentElement.getAttribute("data-popup-material")).toBe("fallback");
  });

  it("纯明暗主题切换只同步主题，不重设透明度/背板，也不改变材质档位", async () => {
    await act(async () => {
      root.render(<PopupWindow />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(document.documentElement.getAttribute("data-popup-material")).toBe("native");

    mocks.setPopupTheme.mockClear();
    mocks.setPopupTransparency.mockClear();
    mocks.getPopupMaterialStatus.mockClear();
    originalOrder.length = 0;

    // 模拟 `.dark` class 变化（MutationObserver 触发）与 config 同步变化
    await act(async () => {
      document.documentElement.classList.add("dark");
      setConfigTheme("dark", false);
      await new Promise((r) => setTimeout(r, 30));
    });

    expect(mocks.setPopupTheme).toHaveBeenCalledTimes(1);
    expect(mocks.setPopupTheme).toHaveBeenCalledWith(true, false);
    expect(mocks.setPopupTransparency).not.toHaveBeenCalled();
    expect(mocks.getPopupMaterialStatus).not.toHaveBeenCalled();
    expect(document.documentElement.getAttribute("data-popup-material")).toBe("native");
  });

  it("运行中反复设置相同减少透明状态不会重复发送透明度 IPC", async () => {
    await act(async () => {
      root.render(<PopupWindow />);
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });
    mocks.setPopupTransparency.mockClear();

    // 切到 reduced=true 一次：恰好一次透明度 IPC
    await act(async () => {
      setConfigTheme("light", true);
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(mocks.setPopupTransparency).toHaveBeenCalledTimes(1);
    expect(mocks.setPopupTransparency).toHaveBeenLastCalledWith(true);

    // 同值重复写入 store：不再产生透明度 IPC
    await act(async () => {
      setConfigTheme("light", true);
      useConfigStore.setState({
        config: { ...useConfigStore.getState().config!, reduce_transparency: true },
      });
      await new Promise((r) => setTimeout(r, 30));
    });
    expect(mocks.setPopupTransparency).toHaveBeenCalledTimes(1);

    // 退出 reduced：只多一次透明度 IPC，并恢复 native CSS
    await act(async () => {
      setConfigTheme("light", false);
      await new Promise((r) => setTimeout(r, 30));
    });
    expect(mocks.setPopupTransparency).toHaveBeenCalledTimes(2);
    expect(mocks.setPopupTransparency).toHaveBeenLastCalledWith(false);
    expect(document.documentElement.getAttribute("data-popup-material")).toBe("native");
  });
});
