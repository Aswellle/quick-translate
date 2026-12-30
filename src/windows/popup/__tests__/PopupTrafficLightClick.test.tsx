// src/windows/popup/__tests__/PopupTrafficLightClick.test.tsx
// 红绿灯图标点击契约：
//   · 点黄灯/绿灯的 <svg>/<path> 中心执行折叠/切宽，但不触发「点击外部关闭」
//   · 即使 click 目标在冒泡到 window 前脱离 DOM，也不会被误判为点击外部
//   · 真正点击浮窗外部仍然照常关闭
//   · 点红灯关闭后取消 mouseup 排期的延迟激活，退场期间不再调用 activate_popup

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

vi.mock("@/lib/commands", () => ({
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
  setPopupTransparency: vi.fn(async () => {}),
  getPopupMaterialStatus: vi.fn(async () => null),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ startDragging: vi.fn(async () => {}) }),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

import { PopupWindow } from "../PopupWindow";
import { activatePopup, hidePopup } from "@/lib/commands";
import { useTranslationStore } from "@/stores/translationStore";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function installMatchMedia() {
  Object.defineProperty(window, "matchMedia", {
    writable: true,
    value: (query: string) => ({
      matches: false,
      media: query,
      addEventListener: () => {},
      removeEventListener: () => {},
      addListener: () => {},
      removeListener: () => {},
    }),
  });
}

function clickLikeUser(el: Element) {
  el.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 0, clientX: 10, clientY: 10 }));
  el.dispatchEvent(new MouseEvent("mouseup", { bubbles: true, clientX: 10, clientY: 10 }));
  el.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
}

describe("点击红绿灯图标不误关浮窗", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    vi.useFakeTimers();
    installMatchMedia();
    vi.mocked(hidePopup).mockClear();
    vi.mocked(activatePopup).mockClear();
    useTranslationStore.getState().reset();
    useTranslationStore.getState().setResult({
      source_text: "hello",
      translated_text: "你好",
      detected_source_lang: "en",
      target_lang: "zh",
      provider: "google",
      duration_ms: 20,
      truncated: false,
    });
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    act(() => {
      root.render(<PopupWindow />);
    });
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.useRealTimers();
  });

  it("点击黄灯/绿灯的 SVG 与 path 切换状态且浮窗不进入关闭流程", async () => {
    const collapseBtn = container.querySelector<HTMLButtonElement>(
      'button.traffic-light--collapse'
    )!;
    const wideBtn = container.querySelector<HTMLButtonElement>('button.traffic-light--wide')!;
    const collapseSvg = collapseBtn.querySelector("svg")!;
    const wideSvg = wideBtn.querySelector("svg")!;

    const step = async (target: Element) => {
      await act(async () => {
        clickLikeUser(target);
        vi.advanceTimersByTime(200);
        await Promise.resolve();
      });
      expect(hidePopup).not.toHaveBeenCalled();
      expect(container.firstElementChild?.className ?? "").not.toContain("animate-popup-out");
      expect(collapseBtn.querySelector("svg")).toBe(collapseSvg);
      expect(collapseSvg.isConnected).toBe(true);
      expect(wideBtn.querySelector("svg")).toBe(wideSvg);
      expect(wideSvg.isConnected).toBe(true);
    };

    await step(collapseSvg.querySelector("path")!);
    expect(collapseBtn.getAttribute("aria-expanded")).toBe("false");
    await step(collapseSvg);
    expect(collapseBtn.getAttribute("aria-expanded")).toBe("true");

    await step(wideSvg.querySelector("path")!);
    expect(wideBtn.getAttribute("aria-pressed")).toBe("true");
    await step(wideSvg);
    expect(wideBtn.getAttribute("aria-pressed")).toBe("false");
  });

  it("click 目标在冒泡到 window 前脱离文档时忽略，不误判为点击外部", () => {
    const collapseBtn = container.querySelector<HTMLButtonElement>(
      'button.traffic-light--collapse'
    )!;
    const path = collapseBtn.querySelector("path")!;
    const detachOnBubble = () => path.remove();
    path.addEventListener("click", detachOnBubble, { once: true });

    act(() => {
      clickLikeUser(path);
      vi.advanceTimersByTime(200);
    });

    expect(path.isConnected).toBe(false);
    expect(hidePopup).not.toHaveBeenCalled();
  });

  it("真正点击浮窗外部区域仍然触发延迟关闭", () => {
    act(() => {
      clickLikeUser(document.body);
      vi.advanceTimersByTime(120);
    });
    expect(hidePopup).toHaveBeenCalledTimes(1);
  });

  it("点击红灯关闭后取消待发出的延迟激活，不再调用 activatePopup", () => {
    const closeBtn = container.querySelector<HTMLButtonElement>("button.traffic-light--close")!;
    expect(closeBtn).toBeTruthy();

    act(() => {
      clickLikeUser(closeBtn.querySelector("path") ?? closeBtn);
      vi.advanceTimersByTime(120);
    });

    expect(hidePopup).toHaveBeenCalledTimes(1);
    expect(activatePopup).not.toHaveBeenCalled();
    // 淡出结束后也不应有迟到的激活请求
    act(() => {
      vi.advanceTimersByTime(200);
    });
    expect(activatePopup).not.toHaveBeenCalled();
  });
});
