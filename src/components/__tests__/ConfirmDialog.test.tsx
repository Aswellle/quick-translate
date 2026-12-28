// src/components/__tests__/ConfirmDialog.test.tsx
// 确认浮层的可及性契约：
// - 首焦点落在「取消」
// - 标题/说明通过 aria-labelledby / aria-describedby 关联
// - 背景内容设为 inert，关闭后恢复
// - 关闭后焦点还回触发元素

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act, useState } from "react";
import { ConfirmDialog } from "../ConfirmDialog";

function Harness() {
  const [open, setOpen] = useState(false);
  return (
    <div>
      <main>
        <button id="trigger" onClick={() => setOpen(true)}>
          清除记录
        </button>
        <p>背景内容</p>
      </main>
      {open && (
        <ConfirmDialog
          title="清除记录？"
          description="该操作无法恢复。"
          confirmLabel="清除"
          onConfirm={() => setOpen(false)}
          onCancel={() => setOpen(false)}
        />
      )}
    </div>
  );
}

describe("ConfirmDialog", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => {
      root.unmount();
    });
    container.remove();
  });

  function render() {
    act(() => {
      root.render(<Harness />);
    });
  }

  function openDialog() {
    const trigger = container.querySelector("#trigger") as HTMLButtonElement;
    act(() => {
      trigger.focus();
      trigger.click();
    });
  }

  it("用 aria-labelledby / aria-describedby 关联标题与说明，首焦点落在取消", () => {
    render();
    openDialog();

    const dialog = container.querySelector('[role="alertdialog"]')!;
    expect(dialog, "确认框必须出现").toBeTruthy();
    expect(dialog.getAttribute("aria-modal")).toBe("true");
    const titleId = dialog.getAttribute("aria-labelledby");
    const descriptionId = dialog.getAttribute("aria-describedby");
    expect(titleId).toBeTruthy();
    expect(descriptionId).toBeTruthy();
    expect(container.querySelector(`#${titleId}`)!.textContent).toBe("清除记录？");
    expect(container.querySelector(`#${descriptionId}`)!.textContent).toBe(
      "该操作无法恢复。"
    );
    expect((document.activeElement as HTMLElement).textContent).toBe("取消");
  });

  it("背景内容设为 inert，关闭后移除并恢复触发元素焦点", () => {
    render();
    openDialog();

    const main = container.querySelector("main")!;
    expect(main.getAttribute("inert")).toBe("");

    const cancel = Array.from(container.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "取消"
    )!;
    act(() => {
      cancel.click();
    });

    expect(container.querySelector('[role="alertdialog"]')).toBeNull();
    expect(main.getAttribute("inert")).toBeNull();
    expect(document.activeElement).toBe(container.querySelector("#trigger"));
  });

  it("默认 danger 形态为红色危险按钮；tone=warning 时改用琥珀图标与主蓝按钮（知情授权不误导成删除）", () => {
    act(() => {
      root.render(
        <div>
          <ConfirmDialog
            title="删除？"
            description="默认"
            confirmLabel="清除"
            onConfirm={() => {}}
            onCancel={() => {}}
          />
        </div>
      );
    });
    let dlg = container.querySelector('[role="alertdialog"]')!;
    let confirmBtn = Array.from(dlg.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "清除"
    )!;
    expect(confirmBtn.className).toContain("danger-fill");
    expect(dlg.textContent).toContain("默认");

    act(() => {
      root.render(
        <div>
          <ConfirmDialog
            tone="warning"
            title="疑似敏感内容"
            description="尚未发送"
            confirmLabel="仍要翻译"
            onConfirm={() => {}}
            onCancel={() => {}}
          />
        </div>
      );
    });
    dlg = container.querySelector('[role="alertdialog"]')!;
    confirmBtn = Array.from(dlg.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "仍要翻译"
    )!;
    expect(confirmBtn.className).toContain("accent-fill");
    expect(confirmBtn.className).not.toContain("danger-fill");
    expect(dlg.querySelector("svg.text-amber-700")).toBeTruthy();
  });

  it("cancelLabel 自定义取消按钮文案时保留默认「取消」以外的语义", () => {
    const onCancel = () => {};
    act(() => {
      root.render(
        <ConfirmDialog
          tone="warning"
          title="内容包含疑似敏感信息"
          description="尚未发送"
          confirmLabel="仍要翻译"
          cancelLabel="暂不翻译"
          onConfirm={() => {}}
          onCancel={onCancel}
        />
      );
    });
    const labels = Array.from(container.querySelectorAll('[role="alertdialog"] button')).map(
      (b) => (b.textContent ?? "").trim()
    );
    expect(labels).toEqual(["暂不翻译", "仍要翻译"]);
  });
});
