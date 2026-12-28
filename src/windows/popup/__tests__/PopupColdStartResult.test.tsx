// 冷启动首结果组件级契约：
// 浮窗由首笔翻译现场创建时，后端 emit_loading 早于 listen 注册丢失，
// 前端未收到 loading 也必须渲染首个 result / error，同时继续丢弃后续迟到旧代结果。

// @vitest-environment jsdom
import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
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

type Handler = (e: { payload: unknown }) => void;
const handlers = new Map<string, Handler>();

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (event: string, cb: Handler) => {
    handlers.set(event, cb);
    return () => {
      handlers.delete(event);
    };
  }),
}));

import { PopupWindow } from "../PopupWindow";
import { useTranslationStore } from "@/stores/translationStore";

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

function makeResult(translated: string) {
  return {
    source_text: "synthetic cold start input",
    translated_text: translated,
    detected_source_lang: "en",
    target_lang: "zh",
    provider: "cache",
    duration_ms: 12,
    truncated: false,
  };
}

describe("浮窗冷启动首结果不被丢弃", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(async () => {
    installMatchMedia();
    handlers.clear();
    useTranslationStore.getState().reset();
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    await act(async () => {
      root.render(<PopupWindow />);
    });
    // 等 listen() Promise resolve 把回调登记进 handlers
    await act(async () => {
      await Promise.resolve();
    });
    expect(handlers.has("translation-result")).toBe(true);
    expect(handlers.has("translation-loading")).toBe(true);
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
    useTranslationStore.getState().reset();
  });

  it("从未收到 loading（currentRequestId=null）时，首个 translation-result 直接渲染结果卡", async () => {
    await act(async () => {
      handlers.get("translation-result")!({
        payload: { request_id: "req-cold-first", result: makeResult("冷启动首条译文已展示") },
      });
    });
    expect(useTranslationStore.getState().status).toBe("success");
    expect(container.textContent).toContain("冷启动首条译文已展示");
  });

  it("冷启动首结果之后收到其他 request_id 的迟到结果仍被拒绝", async () => {
    await act(async () => {
      handlers.get("translation-result")!({
        payload: { request_id: "req-a", result: makeResult("当前请求译文甲") },
      });
    });
    expect(useTranslationStore.getState().result?.translated_text).toBe("当前请求译文甲");

    await act(async () => {
      handlers.get("translation-result")!({
        payload: { request_id: "req-b-late", result: makeResult("迟到的旧译文乙") },
      });
    });
    expect(useTranslationStore.getState().result?.translated_text).toBe("当前请求译文甲");
    expect(container.textContent).not.toContain("迟到的旧译文乙");
  });

  it("正常路径收到 loading 后仍严格按 request_id 过滤迟到结果", async () => {
    await act(async () => {
      handlers.get("translation-loading")!({
        payload: { request_id: "req-current", position: { x: 0, y: 0, monitor_width: 1920, monitor_height: 1080 } },
      });
    });
    expect(useTranslationStore.getState().status).toBe("loading");

    await act(async () => {
      handlers.get("translation-result")!({
        payload: { request_id: "req-stale", result: makeResult("过期结果") },
      });
    });
    expect(useTranslationStore.getState().status).toBe("loading");

    await act(async () => {
      handlers.get("translation-result")!({
        payload: { request_id: "req-current", result: makeResult("当代最新译文") },
      });
    });
    expect(useTranslationStore.getState().status).toBe("success");
    expect(container.textContent).toContain("当代最新译文");
  });
});
