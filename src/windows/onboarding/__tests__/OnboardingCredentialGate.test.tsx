// @vitest-environment jsdom
// 首次向导凭证落盘顺序契约：
// - 候选密钥验证失败时绝不调用 setConfigBatch（不污染已生效的 provider/密钥）；
// - 验证通过后才把密钥与所选默认翻译源批量写入配置；
// - 未验证通过的第三方源不能在「完成」页绕过验证直接落盘退出。

import { describe, expect, it, vi, beforeEach, afterEach } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

const { setConfigBatchMock, validateWithCredsMock, completeOnboardingMock, closeMock } = vi.hoisted(() => ({
  setConfigBatchMock: vi.fn(async (_u: Array<[string, string]>) => undefined),
  validateWithCredsMock: vi.fn(async (_id: string, _c: Record<string, string>) => false),
  completeOnboardingMock: vi.fn(async () => undefined),
  closeMock: vi.fn(async () => undefined),
}));

vi.mock("canvas-confetti", () => {
  const create = () => {
    const fn = () => Promise.resolve();
    (fn as unknown as { reset: () => void }).reset = () => {};
    return fn;
  };
  return { default: { create } };
});

vi.mock("@/lib/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/commands")>();
  return {
    ...actual,
    setConfigBatch: setConfigBatchMock,
    validateProviderWithCredentials: validateWithCredsMock,
    completeOnboarding: completeOnboardingMock,
    openUrl: vi.fn(async () => undefined),
  };
});

vi.mock("@tauri-apps/api/webviewWindow", () => ({
  getCurrentWebviewWindow: () => ({
    onFocusChanged: async () => () => {},
    setFocus: async () => undefined,
    close: closeMock,
  }),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async () => () => {},
}));

import { OnboardingWindow } from "../OnboardingWindow";
import { ToastManager } from "@/components/ToastManager";

function clickByText(container: HTMLElement, text: string) {
  const btn = Array.from(container.querySelectorAll("button")).find((b) =>
    (b.textContent ?? "").includes(text)
  );
  expect(btn, `按钮「${text}」必须存在`).toBeTruthy();
  act(() => {
    (btn as HTMLButtonElement).click();
  });
}

function typeInput(input: HTMLInputElement, value: string) {
  const desc = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!;
  act(() => {
    desc.set!.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

describe("首次向导凭证验证与落盘顺序", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    setConfigBatchMock.mockClear();
    validateWithCredsMock.mockReset();
    completeOnboardingMock.mockClear();
    closeMock.mockClear();
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    vi.clearAllTimers();
    vi.useRealTimers();
    container.remove();
  });

  async function reachDeeplTestStep(candidateKey: string) {
    await act(async () => {
      root.render(
        <>
          <ToastManager positionClassName="bottom-28" />
          <OnboardingWindow />
        </>
      );
    });
    clickByText(container, "开始配置");
    await act(async () => {});
    clickByText(container, "DeepL");
    await act(async () => {});
    clickByText(container, "下一步");
    await act(async () => {});
    const input = container.querySelector<HTMLInputElement>("#onb-deepl_api_key")!;
    expect(input).toBeTruthy();
    typeInput(input, candidateKey);
    clickByText(container, "测试连接");
    await act(async () => {});
  }

  it("候选凭证验证失败时不调用 setConfigBatch，provider 与密钥均不落盘", async () => {
    validateWithCredsMock.mockResolvedValueOnce(false);
    await reachDeeplTestStep("fake-candidate-key");

    clickByText(container, "开始测试");
    await act(async () => {});

    expect(validateWithCredsMock).toHaveBeenCalledTimes(1);
    expect(validateWithCredsMock.mock.calls[0]).toEqual([
      "deepl",
      { deepl_api_key: "fake-candidate-key" },
    ]);
    expect(setConfigBatchMock).not.toHaveBeenCalled();
    expect(container.textContent).toContain("验证未通过");
    expect(container.textContent).toContain("凭证验证失败，请检查后重试");
  });

  it("候选凭证验证通过后才落盘密钥与默认 provider", async () => {
    validateWithCredsMock.mockResolvedValueOnce(true);
    await reachDeeplTestStep("good-candidate-key");

    clickByText(container, "开始测试");
    await act(async () => {});

    expect(validateWithCredsMock.mock.invocationCallOrder[0]).toBeLessThan(
      setConfigBatchMock.mock.invocationCallOrder[0]
    );
    expect(setConfigBatchMock).toHaveBeenCalledTimes(1);
    expect(setConfigBatchMock.mock.calls[0]?.[0]).toEqual([
      ["deepl_api_key", "good-candidate-key"],
      ["provider", "deepl"],
    ]);
    expect(container.textContent).toContain("连接成功！");
  });

  it("向导跳过配置时不带入未验证密钥，仅写 Google 兜底", async () => {
    await reachDeeplTestStep("unverified-key");
    clickByText(container, "← 修改密钥");
    await act(async () => {});
    clickByText(container, "← 返回");
    await act(async () => {});
    clickByText(container, "暂时跳过");
    await act(async () => {});

    expect(setConfigBatchMock).toHaveBeenCalledTimes(1);
    expect(setConfigBatchMock.mock.calls[0]?.[0]).toEqual([["provider", "google"]]);
    expect(completeOnboardingMock).toHaveBeenCalledTimes(1);
    expect(closeMock).toHaveBeenCalledTimes(1);
  });
});
