// src/windows/settings/__tests__/CredentialField.test.tsx
// 凭证输入的显示/隐藏与显式保存契约（计划 Task 08 实施 4：「凭证输入默认隐藏，
// 支持显示/隐藏」）。
//
// 关键交互：切换「显示密钥」、失焦都不能把半截密钥提交出去 —— 只有
// Enter / 「保存」才落库，Esc / 「取消」丢弃草稿。

// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";
import { createRoot } from "react-dom/client";
import { act } from "react";
import { CredentialField } from "../SettingsWindow";
import { PROVIDERS } from "@/lib/constants";

// 真实字段条目：类型与运行时行为都和线上一致
const secretField = PROVIDERS.find((p) => p.id === "deepl")!.credentialFields[0];
const textField = PROVIDERS.find((p) => p.id === "tencent")!.credentialFields[0];

type CredentialFieldSpec = (typeof PROVIDERS)[number]["credentialFields"][number];

function render(
  field: CredentialFieldSpec = secretField,
  onCommit = vi.fn()
) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  act(() => {
    root.render(
      <CredentialField field={field} value="" configured={false} onCommit={onCommit} />
    );
  });
  return { container, root, onCommit };
}

function typeValue(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    "value"
  )!.set!;
  act(() => {
    setter.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

describe("CredentialField 显示/隐藏", () => {
  it("密钥框默认隐藏，切换按钮暴露 aria 状态", () => {
    const { container } = render();
    const input = container.querySelector("input")!;
    expect(input.getAttribute("type")).toBe("password");

    const toggle = container.querySelector<HTMLButtonElement>("button")!;
    expect(toggle.getAttribute("aria-label")).toBe("显示密钥");
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
  });

  it("点击切换后明文显示，状态与文案同步翻转", () => {
    const { container } = render();
    const input = container.querySelector("input")!;
    const toggle = container.querySelector<HTMLButtonElement>("button")!;

    act(() => {
      toggle.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(input.getAttribute("type")).toBe("text");
    expect(toggle.getAttribute("aria-label")).toBe("隐藏密钥");
    expect(toggle.getAttribute("aria-pressed")).toBe("true");

    act(() => {
      toggle.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(input.getAttribute("type")).toBe("password");
  });

  it("输入半截密钥后切换显示不提交，失焦也保留草稿", () => {
    const { container, onCommit } = render();
    const input = container.querySelector("input")!;
    const toggle = container.querySelector<HTMLButtonElement>("button")!;

    typeValue(input, "sk-half-typed");
    act(() => {
      toggle.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(onCommit).not.toHaveBeenCalled();
    expect(input.value).toBe("sk-half-typed");

    act(() => {
      input.focus();
      input.blur();
    });
    expect(onCommit).not.toHaveBeenCalled();
    expect(input.value).toBe("sk-half-typed");
  });

  it("Enter 显式保存去掉首尾空白后的凭证", () => {
    const { container, onCommit } = render();
    const input = container.querySelector("input")!;
    typeValue(input, "  sk-full-key  ");
    act(() => {
      input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    });
    expect(onCommit).toHaveBeenCalledTimes(1);
    expect(onCommit).toHaveBeenCalledWith("sk-full-key");
    expect(input.value).toBe("");
  });

  it("Escape 丢弃草稿；取消按钮同样不提交", () => {
    const { container, onCommit } = render();
    const input = container.querySelector("input")!;
    typeValue(input, "sk-half-typed");
    act(() => {
      input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onCommit).not.toHaveBeenCalled();
    expect(input.value).toBe("");

    typeValue(input, "sk-another");
    const buttons = [...container.querySelectorAll("button")];
    const cancel = buttons.find((b) => b.textContent === "取消")!;
    act(() => {
      cancel.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(onCommit).not.toHaveBeenCalled();
    expect(input.value).toBe("");
  });

  it("保存按钮在草稿非空时提交，空白草稿禁用", () => {
    const { container, onCommit } = render();
    const input = container.querySelector("input")!;
    typeValue(input, "   ");
    let save = [...container.querySelectorAll("button")].find((b) => b.textContent === "保存")!;
    expect(save.disabled).toBe(true);

    typeValue(input, "sk-saved");
    save = [...container.querySelectorAll("button")].find((b) => b.textContent === "保存")!;
    expect(save.disabled).toBe(false);
    act(() => {
      save.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(onCommit).toHaveBeenCalledWith("sk-saved");
  });

  it("输入框有显式 label 关联，显示切换按钮指向同一输入框", () => {
    const { container } = render();
    const input = container.querySelector("input")!;
    const label = container.querySelector("label")!;
    const id = input.getAttribute("id");
    expect(id).toBe("setting-deepl_api_key");
    expect(label.getAttribute("for")).toBe(id);
    expect(label.textContent).toBe("API Key");
    const toggle = container.querySelector<HTMLButtonElement>("button")!;
    expect(toggle.getAttribute("aria-controls")).toBe(id);
  });

  it("文本型字段（SecretId 等）没有切换按钮，恒为明文", () => {
    const { container } = render(textField);
    const input = container.querySelector("input")!;
    expect(input.getAttribute("type")).toBe("text");
    expect(container.querySelector("button")).toBeNull();
  });

  it("已配置字段的占位符说明留空即保持不变", () => {
    const container = document.createElement("div");
    document.body.appendChild(container);
    const root = createRoot(container);
    act(() => {
      root.render(
        <CredentialField field={secretField} value="" configured={true} onCommit={vi.fn()} />
      );
    });
    const input = container.querySelector("input")!;
    expect(input.getAttribute("placeholder")).toBe(
      "已配置（留空保持不变，输入新值覆盖）"
    );
  });
});
