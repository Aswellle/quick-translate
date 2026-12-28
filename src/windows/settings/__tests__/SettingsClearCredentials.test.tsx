// src/windows/settings/__tests__/SettingsClearCredentials.test.tsx
// 设置页「清除已存密钥」显式入口契约：
// - 仅当后端存有该 provider 任一凭证时显示按钮；
// - 点击先弹二次确认，对话框挂在设置窗口根层级（背景内容整体 inert）；
// - 取消不调用后端、不清已存密钥；确认调用 clearProviderCredentials(providerId)，
//   只清除目标 provider 的已配置标记、输入草稿与测试徽标，不影响其它 provider；
// - 清除失败时给出错误反馈且不误报成功。

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { SettingsWindow } from "../SettingsWindow";
import { ToastManager } from "@/components/ToastManager";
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
    clearProviderCredentials: vi.fn(async () => undefined),
    validateProvider: vi.fn(async () => true),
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

import { clearProviderCredentials, getConfig, validateProvider } from "@/lib/commands";

const mockedGetConfig = vi.mocked(getConfig);
const mockedClear = vi.mocked(clearProviderCredentials);
const mockedValidate = vi.mocked(validateProvider);

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function baseConfig(): AppConfig {
  return {
    target_lang: "zh",
    source_lang: "auto",
    provider: "deepl",
    fallback_enabled: true,
    fallback_providers: ["tencent"],
    deepl_api_key: "********1234",
    tencent_secret_id: "********5678",
    tencent_secret_key: "",
    baidu_app_id: "",
    baidu_secret_key: "",
    youdao_app_key: "",
    youdao_app_secret: "",
    clipboard_monitor_enabled: false,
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

describe("SettingsWindow 清除已存密钥入口", () => {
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

  async function mountProviderTab() {
    await act(async () => {
      root.render(
        <>
          <SettingsWindow initialTab="provider" />
          <ToastManager />
        </>
      );
    });
    await flush();
  }

  async function expand(providerId: string) {
    const header = container.querySelector<HTMLButtonElement>(`#provider-header-${providerId}`)!;
    if (header.getAttribute("aria-expanded") !== "true") {
      await act(async () => {
        header.click();
      });
      await flush();
    }
  }

  function clearBtn(providerId: string) {
    return container.querySelector<HTMLButtonElement>(`[data-testid="clear-credentials-${providerId}"]`);
  }

  it("仅对后端存有凭证的 provider 显示按钮，取消确认不调用清除", async () => {
    await mountProviderTab();
    await expand("deepl");
    await expand("tencent");
    await expand("baidu");

    expect(clearBtn("deepl")).toBeTruthy();
    // 腾讯只存了 SecretId（半套残留）也提供一键清除整套入口
    expect(clearBtn("tencent")).toBeTruthy();
    expect(clearBtn("baidu")).toBeNull();

    await act(async () => {
      clearBtn("deepl")!.click();
    });
    await flush();

    const dialog = container.querySelector('[role="alertdialog"]');
    expect(dialog).toBeTruthy();
    expect(dialog!.textContent).toContain("清除 DeepL 的已存密钥？");
    expect(dialog!.textContent).toContain("其它翻译源密钥、配置与历史记录均不受影响");

    // 对话框遮罩直接挂在窗口根容器直下（覆盖全窗），Tab 面板整体 inert
    const rootBox = container.querySelector(".relative.flex.flex-col.h-screen")!;
    const overlay = dialog!.parentElement as HTMLElement;
    expect(overlay.className).toContain("inset-0");
    expect(overlay.parentElement).toBe(rootBox);
    expect(rootBox.contains(dialog)).toBe(true);
    const tabpanel = container.querySelector("#settings-tabpanel-provider")!;
    expect(tabpanel.getAttribute("inert")).not.toBeNull();

    const cancel = Array.from(dialog!.querySelectorAll("button")).find(
      (b) => b.textContent === "取消"
    )!;
    await act(async () => {
      cancel.click();
    });
    await flush();

    expect(mockedClear).not.toHaveBeenCalled();
    expect(container.querySelector('[role="alertdialog"]')).toBeNull();
    expect(tabpanel.getAttribute("inert")).toBeNull();
    expect(clearBtn("deepl")).toBeTruthy();
  });

  it("确认清除后只重置目标 provider 的已配置状态、草稿与测试徽标", async () => {
    await mountProviderTab();
    await expand("deepl");

    // 先让 DeepL 出现一个「验证通过」徽标，并在输入框留下未提交草稿
    const panel = container.querySelector("#provider-panel-deepl")!;
    const testBtn = Array.from(panel.querySelectorAll("button")).find(
      (b) => b.textContent?.includes("测试连接")
    ) as HTMLButtonElement;
    mockedValidate.mockResolvedValueOnce(true);
    await act(async () => {
      testBtn.click();
      await Promise.resolve();
    });
    await flush();
    expect(container.querySelector("#provider-header-deepl")!.textContent).toContain("验证通过");

    const input = panel.querySelector("input")!;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    act(() => {
      setter.call(input, "unsaved-draft-key");
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(input.value).toBe("unsaved-draft-key");

    await act(async () => {
      clearBtn("deepl")!.click();
    });
    await flush();

    const confirm = Array.from(
      container.querySelectorAll<HTMLButtonElement>('[role="alertdialog"] button')
    ).find((b) => b.textContent?.includes("确认清除密钥"))!;
    await act(async () => {
      confirm.click();
      await Promise.resolve();
    });
    await flush();

    expect(mockedClear).toHaveBeenCalledTimes(1);
    expect(mockedClear).toHaveBeenCalledWith("deepl");

    // 目标 provider：徽标消失、按钮消失、草稿清空、占位符不再显示「已配置」
    expect(container.querySelector("#provider-header-deepl")!.textContent).not.toContain("验证通过");
    expect(clearBtn("deepl")).toBeNull();
    expect(input.value).toBe("");
    expect(input.getAttribute("placeholder")).toBe("xxxx-xxxx-xxxx:fx");
    expect(container.querySelector("#provider-header-deepl")!.textContent).toContain("未配置");

    // 其它 provider（腾讯）的已存密钥完全不受影响
    await expand("tencent");
    expect(clearBtn("tencent")).toBeTruthy();
    expect(
      container.querySelector<HTMLInputElement>("#provider-panel-tencent input")!.getAttribute("placeholder")
    ).toContain("已配置");

    // Toast 与底部状态栏给出明确成功反馈
    expect(container.textContent).toContain("已清除 DeepL 的已存密钥");
  });

  it("清除失败时不误报成功，保留已配置状态与清除入口", async () => {
    mockedClear.mockRejectedValueOnce({ code: "STORAGE_UNAVAILABLE", message: "disk full" });
    await mountProviderTab();
    await expand("deepl");

    await act(async () => {
      clearBtn("deepl")!.click();
    });
    await flush();
    const confirm = Array.from(
      container.querySelectorAll<HTMLButtonElement>('[role="alertdialog"] button')
    ).find((b) => b.textContent?.includes("确认清除密钥"))!;
    await act(async () => {
      confirm.click();
      await Promise.resolve();
    });
    await flush();

    expect(mockedClear).toHaveBeenCalledWith("deepl");
    expect(container.textContent).toContain("清除 DeepL 密钥失败，请重试");
    expect(container.textContent).not.toContain("已清除 DeepL 的已存密钥");
    expect(clearBtn("deepl")).toBeTruthy();
    expect(container.querySelector('[role="alertdialog"]')).toBeNull();
  });
});
