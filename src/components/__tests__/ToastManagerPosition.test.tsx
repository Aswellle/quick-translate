// @vitest-environment jsdom
// ToastManager 位置参数契约：向导等底部有固定操作栏的窗口可以把 Toast 上移。

import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

vi.mock("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

import { ToastManager, toast } from "../ToastManager";

describe("ToastManager positionClassName", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  it("默认停靠在 bottom-4", async () => {
    await act(async () => {
      root.render(<ToastManager />);
    });
    const region = container.querySelector('[aria-live="polite"]')!;
    expect(region.className).toContain("bottom-4");
    expect(region.className).not.toContain("bottom-28");
  });

  it("容器以 inset-x-0 全宽居中，不使用只剩 50vw 可用宽的 left-1/2 收缩定位", async () => {
    await act(async () => {
      root.render(<ToastManager />);
    });
    const region = container.querySelector('[aria-live="polite"]')!;
    const cls = region.className.split(/\s+/);
    expect(cls).toContain("inset-x-0");
    expect(cls).toContain("px-4");
    expect(cls).toContain("pointer-events-none");
    expect(cls).not.toContain("left-1/2");
    expect(cls).not.toContain("-translate-x-1/2");
  });

  it("传入 bottom-28 时 Toast 栈上移，不遮挡底部操作栏", async () => {
    await act(async () => {
      root.render(<ToastManager positionClassName="bottom-28" />);
    });
    await act(async () => {
      toast("凭证验证失败，请检查后重试", "error");
    });
    const region = container.querySelector('[aria-live="polite"]')!;
    expect(region.className).toContain("bottom-28");
    expect(region.className).not.toContain("bottom-4");
    expect(region.textContent).toContain("凭证验证失败");
  });
});
