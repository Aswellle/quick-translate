// src/components/__tests__/ToastManagerSync.test.tsx
// 敏感拦截「仍然翻译」Toast 的跨窗口去重与同步移除契约：
//   · 同一业务 key 的提示在每个窗口最多保留一条，连续拦截不叠加
//   · 任一窗口点「仍然翻译」或 × 都通知后端广播，所有窗口同步收起同 key 提示
//   · 后端广播 toast-dismiss（如暂存被新复制作废）时各窗口同步收起
//   · 普通无 key 提示不受影响

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

type EventHandler = (event: { payload: unknown }) => void;

const { listeners, listenMock, invokeMock, translateFilteredTextMock, dismissToastMock } =
  vi.hoisted(() => {
    const listeners = new Map<string, Set<EventHandler>>();
    return {
      listeners,
      listenMock: vi.fn(async (name: string, cb: EventHandler) => {
        if (!listeners.has(name)) listeners.set(name, new Set());
        const set = listeners.get(name)!;
        set.add(cb);
        return () => set.delete(cb);
      }),
      invokeMock: vi.fn(async (cmd: string, args?: { key?: string }) => {
        if (cmd === "dismiss_toast" && args?.key) {
          // 模拟 Rust dismiss_toast：app.emit("toast-dismiss") 广播给所有监听者
          for (const cb of listeners.get("toast-dismiss") ?? []) {
            cb({ payload: { key: args.key } });
          }
        }
        return null;
      }),
      translateFilteredTextMock: vi.fn(async () => true),
      dismissToastMock: vi.fn(async (key: string) => {
        return invokeMock("dismiss_toast", { key });
      }),
    };
  });

vi.mock("@tauri-apps/api/event", () => ({ listen: listenMock }));
vi.mock("@/lib/commands", () => ({
  translateFilteredText: translateFilteredTextMock,
  dismissToast: dismissToastMock,
}));

import { ToastManager } from "../ToastManager";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function emitBackendToast(payload: Record<string, unknown>) {
  for (const cb of listeners.get("toast") ?? []) cb({ payload });
}

function countButtons(rootEl: HTMLElement, label: string) {
  return Array.from(rootEl.querySelectorAll("button")).filter(
    (b) => (b.textContent ?? "").trim() === label
  );
}

describe("ToastManager 敏感拦截提示跨窗口同步", () => {
  let winA: { container: HTMLElement; root: Root };
  let winB: { container: HTMLElement; root: Root };

  async function mountWindow(): Promise<{ container: HTMLElement; root: Root }> {
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    await act(async () => {
      root.render(<ToastManager />);
    });
    return { container, root };
  }

  beforeEach(() => {
    listeners.clear();
    listenMock.mockClear();
    invokeMock.mockClear();
    translateFilteredTextMock.mockClear();
    dismissToastMock.mockClear();
  });

  afterEach(() => {
    act(() => {
      winA?.root.unmount();
      winB?.root.unmount();
    });
    winA?.container.remove();
    winB?.container.remove();
  });

  async function emitFilterToast(reason = "检测到私钥格式内容") {
    await act(async () => {
      emitBackendToast({
        message: reason,
        kind: "warning",
        action: { id: "translate_filtered", label: "仍然翻译" },
        key: "sensitive-filter",
      });
    });
  }

  it("每个窗口同 key 提示最多一条，任一窗口点「仍然翻译」后其它窗口同步消失", async () => {
    winA = await mountWindow();
    winB = await mountWindow();

    await emitFilterToast("第一次拦截");
    await emitFilterToast("第二次拦截");
    for (const w of [winA, winB]) {
      expect(countButtons(w.container, "仍然翻译")).toHaveLength(1);
      expect(w.container.textContent).toContain("第二次拦截");
      expect(w.container.textContent).not.toContain("第一次拦截");
    }

    const btnA = countButtons(winA.container, "仍然翻译")[0];
    await act(async () => {
      btnA.click();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(translateFilteredTextMock).toHaveBeenCalledTimes(1);
    expect(dismissToastMock).toHaveBeenCalledWith("sensitive-filter");
    for (const w of [winA, winB]) {
      expect(countButtons(w.container, "仍然翻译")).toHaveLength(0);
    }
  });

  it("在一个窗口点 × 关闭后，其它窗口的同 key 提示也同步消失", async () => {
    winA = await mountWindow();
    winB = await mountWindow();

    await emitFilterToast();
    const closeA = winA.container.querySelector<HTMLButtonElement>(
      'button[aria-label="关闭通知"]'
    )!;
    await act(async () => {
      closeA.click();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(translateFilteredTextMock).not.toHaveBeenCalled();
    expect(dismissToastMock).toHaveBeenCalledWith("sensitive-filter");
    expect(winB.container.querySelector('button[aria-label="关闭通知"]')).toBeNull();
  });

  it("后端广播 toast-dismiss 时移除同 key 提示，普通无 key 提示保留", async () => {
    winA = await mountWindow();
    await emitFilterToast();
    await act(async () => {
      emitBackendToast({ message: "已复制译文", kind: "success" });
    });
    expect(winA.container.textContent).toContain("检测到私钥");
    expect(winA.container.textContent).toContain("已复制译文");

    await act(async () => {
      for (const cb of listeners.get("toast-dismiss") ?? []) {
        cb({ payload: { key: "sensitive-filter" } });
      }
    });

    expect(winA.container.textContent).not.toContain("检测到私钥");
    expect(winA.container.textContent).toContain("已复制译文");
  });
});
