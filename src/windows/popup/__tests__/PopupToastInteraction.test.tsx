// src/windows/popup/__tests__/PopupToastInteraction.test.tsx
// 浮窗窗口内 Toast 交互契约：
//   · ToastManager 挂在 App 根节点（popupRef 容器外、同一浮窗窗口内），
//     点击「仍然翻译」触发覆盖翻译且不触发「点击浮窗外部关闭」
//   · 点击 Toast 自身的关闭 × 只收起通知，不隐藏结果浮窗
//   · 点击 Toast 之外的窗口外部空白仍按原契约关闭浮窗

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

type EventHandler = (event: { payload: unknown }) => void;

const {
  listeners,
  listenMock,
  translateFilteredTextMock,
  dismissToastMock,
  hidePopupMock,
} = vi.hoisted(() => {
  const listeners = new Map<string, Set<EventHandler>>();
  return {
    listeners,
    listenMock: vi.fn(async (name: string, cb: EventHandler) => {
      if (!listeners.has(name)) listeners.set(name, new Set());
      const set = listeners.get(name)!;
      set.add(cb);
      return () => set.delete(cb);
    }),
    translateFilteredTextMock: vi.fn(async () => true),
    dismissToastMock: vi.fn(async (_key: string) => {}),
    hidePopupMock: vi.fn(async () => {}),
  };
});

vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ startDragging: vi.fn(async () => {}) }),
}));
vi.mock("@/lib/commands", () => ({
  translateFilteredText: translateFilteredTextMock,
  dismissToast: dismissToastMock,
  hidePopup: hidePopupMock,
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

import { PopupWindow } from "../PopupWindow";
import { ToastManager } from "@/components/ToastManager";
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

function emitToast(payload: Record<string, unknown>) {
  for (const cb of listeners.get("toast") ?? []) cb({ payload });
}

function clickLikeUser(el: Element) {
  el.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, button: 0, clientX: 10, clientY: 10 }));
  el.dispatchEvent(new MouseEvent("mouseup", { bubbles: true, clientX: 10, clientY: 10 }));
  el.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
}

describe("浮窗窗口内的 Toast 点击不误关结果浮窗", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(async () => {
    vi.useFakeTimers();
    installMatchMedia();
    listeners.clear();
    translateFilteredTextMock.mockClear();
    dismissToastMock.mockClear();
    hidePopupMock.mockClear();
    useTranslationStore.getState().reset();
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    await act(async () => {
      root.render(
        <div className="w-full h-full">
          <ToastManager />
          <PopupWindow />
        </div>
      );
      await Promise.resolve();
    });
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.useRealTimers();
  });

  it("点击 Toast「仍然翻译」触发 translateFilteredText 而不触发 hidePopup", async () => {
    act(() => {
      emitToast({
        message: "检测到敏感内容",
        kind: "warning",
        action: { id: "translate_filtered", label: "仍然翻译" },
        key: "sensitive-filter",
      });
    });
    const btn = Array.from(document.querySelectorAll("button")).find(
      (b) => (b.textContent || "").trim() === "仍然翻译"
    )!;
    expect(btn).toBeDefined();

    await act(async () => {
      clickLikeUser(btn);
      vi.advanceTimersByTime(400);
      await Promise.resolve();
    });

    expect(translateFilteredTextMock).toHaveBeenCalledTimes(1);
    expect(hidePopupMock).not.toHaveBeenCalled();
  });

  it("点击 Toast 关闭 × 只关闭通知，不隐藏浮窗", async () => {
    act(() => {
      emitToast({
        message: "普通提示",
        kind: "info",
        key: "info-key",
      });
    });
    const closeBtn = document.querySelector('button[aria-label="关闭通知"]')!;
    expect(closeBtn).not.toBeNull();

    await act(async () => {
      clickLikeUser(closeBtn);
      vi.advanceTimersByTime(400);
      await Promise.resolve();
    });

    expect(dismissToastMock).toHaveBeenCalledWith("info-key");
    expect(hidePopupMock).not.toHaveBeenCalled();
  });

  it("点击 Toast 之外的窗口外部区域仍然触发延迟关闭", async () => {
    act(() => {
      emitToast({ message: "普通提示", kind: "info" });
    });
    await act(async () => {
      clickLikeUser(document.body);
      vi.advanceTimersByTime(120);
      await Promise.resolve();
    });
    expect(hidePopupMock).toHaveBeenCalledTimes(1);
  });
});
