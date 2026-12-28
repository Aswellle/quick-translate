// src/windows/settings/__tests__/SettingsStatusBar.test.tsx
// 设置窗口底部状态栏：inline 保存结果只短暂展示，超时自动恢复默认文案，
// 不在状态栏里永久驻留几小时前的旧提示。

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { SettingsWindow } from "../SettingsWindow";
import type { AppConfig } from "@/lib/commands";

vi.mock("@/lib/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/commands")>();
  return {
    ...actual,
    getConfig: vi.fn(),
    getAutostart: vi.fn(async () => false),
    getCredentialRecoveryNeeded: vi.fn(async () => false),
    getProviderStatus: vi.fn(async () => []),
    getRuntimeStatus: vi.fn(async () => Promise.reject(new Error("skip in unit test"))),
    getRuntimeDiagnostics: vi.fn(async () => Promise.reject(new Error("skip in unit test"))),
    onRuntimeStatusChanged: vi.fn(async () => () => {}),
    getHotkeyStatus: vi.fn(async () => []),
    getStats: vi.fn(async () => ({
      total_records: 0,
      total_chars: 0,
      by_provider: {},
      last_7_days: 0,
      last_30_days: 0,
      last_24h: 0,
      daily: [],
    })),
    getStatsRange: vi.fn(async () => ({
      total_records: 0,
      total_chars: 0,
      by_provider: {},
      last_7_days: 0,
      last_30_days: 0,
      last_24h: 0,
      daily: [],
    })),
    setConfigBatch: vi.fn(async () => undefined),
  };
});

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

vi.mock("@tauri-apps/api/webviewWindow", () => ({
  getCurrentWebviewWindow: () => ({
    onFocusChanged: vi.fn(async () => () => {}),
  }),
}));

import { getConfig, setConfigBatch } from "@/lib/commands";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const mockedGetConfig = vi.mocked(getConfig);
const mockedSetConfigBatch = vi.mocked(setConfigBatch);

async function flush() {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(0);
  });
}

function footerStatus(container: HTMLElement): HTMLElement {
  const bar = container.querySelector('p[role="status"]');
  expect(bar).toBeTruthy();
  return bar as HTMLElement;
}

describe("SettingsWindow 底部状态栏自动复位", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    vi.useFakeTimers();
    vi.clearAllMocks();
    mockedGetConfig.mockResolvedValue({
      target_lang: "zh",
      provider: "google",
      sensitive_filter_enabled: true,
      theme: "light",
    } as unknown as AppConfig);
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.useRealTimers();
  });

  it("inline 提示展示后 3.5 秒恢复「配置更改即时生效」", async () => {
    await act(async () => {
      root.render(<SettingsWindow initialTab="general" />);
    });
    await flush();

    const toggle = container.querySelector<HTMLButtonElement>(
      'button[role="switch"][aria-label="敏感内容过滤"]'
    )!;
    expect(toggle).toBeTruthy();
    act(() => toggle.click());
    await flush();

    expect(mockedSetConfigBatch).toHaveBeenCalledWith([["sensitive_filter_enabled", "false"]]);
    expect(footerStatus(container).textContent).toContain("敏感内容过滤已关闭");

    act(() => {
      vi.advanceTimersByTime(2000);
    });
    expect(footerStatus(container).textContent).toContain("敏感内容过滤已关闭");
    act(() => {
      vi.advanceTimersByTime(1600);
    });
    expect(footerStatus(container).textContent).toBe("配置更改即时生效");
  });
});
