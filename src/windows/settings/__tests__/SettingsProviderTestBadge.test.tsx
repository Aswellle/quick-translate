// src/windows/settings/__tests__/SettingsProviderTestBadge.test.tsx
// 设置页「测试连接」徽标契约：
// - validateProvider 返回 false（服务商拒绝凭证）→ 卡片显示「凭证无效」；
// - validateProvider 抛网络/超时/限流错误 → 卡片显示「未能连通」，不误标为密钥无效；
// - validateProvider 返回 true → 显示「验证通过」，改凭证输入后徽标失效清除。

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
    getRuntimeStatus: vi.fn(async () => ({})),
    getRuntimeDiagnostics: vi.fn(async () => ({})),
    onRuntimeStatusChanged: vi.fn(async () => () => {}),
    getHotkeyStatus: vi.fn(async () => []),
    getStats: vi.fn(async () => ({ total: 0, days: [] })),
    getStatsRange: vi.fn(async () => ({ total: 0, days: [] })),
    setConfigBatch: vi.fn(async () => undefined),
    validateProvider: vi.fn(),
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

import { getConfig, validateProvider } from "@/lib/commands";

const mockedGetConfig = vi.mocked(getConfig);
const mockedValidate = vi.mocked(validateProvider);

function baseConfig(): AppConfig {
  return {
    target_lang: "zh",
    source_lang: "auto",
    provider: "deepl",
    fallback_enabled: false,
    fallback_providers: ["tencent"],
    deepl_api_key: "********1234",
    tencent_secret_id: "",
    tencent_secret_key: "",
    baidu_app_id: "",
    baidu_secret_key: "",
    youdao_app_key: "",
    youdao_app_secret: "",
    clipboard_monitor_enabled: true,
    sensitive_filter_enabled: true,
    history_limit: 200,
    cache_enabled: true,
    auto_start: false,
    theme: "system",
    reduce_transparency: false,
  } as unknown as AppConfig;
}

async function flush() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("SettingsWindow 测试连接三态徽标", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    vi.clearAllMocks();
    mockedGetConfig.mockResolvedValue(baseConfig());
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  async function mountAndExpandDeepL() {
    await act(async () => {
      root.render(<SettingsWindow initialTab="provider" />);
    });
    await flush();
    const header = container.querySelector<HTMLButtonElement>("#provider-header-deepl");
    expect(header).toBeTruthy();
    await act(async () => {
      header!.click();
    });
    await flush();
  }

  function clickTestConnection() {
    const panel = container.querySelector("#provider-panel-deepl")!;
    const btn = Array.from(panel.querySelectorAll("button")).find(
      (b) => b.textContent?.includes("测试连接")
    ) as HTMLButtonElement | undefined;
    expect(btn).toBeTruthy();
    return act(async () => {
      btn!.click();
      await Promise.resolve();
    });
  }

  it("凭证被服务商拒绝（ok=false）时卡片显示「凭证无效」而非「未能连通」", async () => {
    mockedValidate.mockResolvedValueOnce(false);
    await mountAndExpandDeepL();
    await clickTestConnection();
    await flush();

    const header = container.querySelector("#provider-header-deepl")!;
    expect(header.textContent).toContain("凭证无效");
    expect(header.textContent).not.toContain("未能连通");
    expect(header.textContent).not.toContain("验证失败");
  });

  it("网络不可达抛 CONNECT_ERROR 时卡片显示「未能连通」而不是「验证失败」", async () => {
    mockedValidate.mockRejectedValueOnce({ code: "CONNECT_ERROR", message: "connect failed" });
    await mountAndExpandDeepL();
    await clickTestConnection();
    await flush();

    const header = container.querySelector("#provider-header-deepl")!;
    expect(header.textContent).toContain("未能连通");
    expect(header.textContent).not.toContain("凭证无效");
    expect(header.textContent).not.toContain("验证失败");
  });

  it("连接成功显示「验证通过」，修改凭证字段后徽标清除", async () => {
    mockedValidate.mockResolvedValueOnce(true);
    await mountAndExpandDeepL();
    await clickTestConnection();
    await flush();

    const header = container.querySelector("#provider-header-deepl")!;
    expect(header.textContent).toContain("验证通过");

    const input = container.querySelector<HTMLInputElement>("#provider-panel-deepl input")!;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    act(() => {
      setter.call(input, "new-candidate-key");
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
      await Promise.resolve();
    });
    await flush();

    expect(container.querySelector("#provider-header-deepl")!.textContent).not.toContain("验证通过");
  });
});
