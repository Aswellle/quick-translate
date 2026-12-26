// src/windows/history/__tests__/ExportDialog.test.tsx
// 导出确认框的模态契约：首焦点落在「取消」、背景 inert 并在关闭后
// 恢复、焦点还给触发元素、格式单选组支持方向键与 roving tabIndex。

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act, useState } from "react";
import { ExportDialog } from "../ExportDialog";

function Harness() {
  const [open, setOpen] = useState(false);
  const [format, setFormat] = useState<"markdown" | "html" | "json">("markdown");
  return (
    <div>
      <main>
        <button id="trigger" onClick={() => setOpen(true)}>
          导出
        </button>
        <p>背景内容</p>
      </main>
      {open && (
        <ExportDialog
          format={format}
          onFormatChange={setFormat}
          count={3}
          destination="每次询问"
          fileName="quicktranslate-history-2026-12-22.md"
          onConfirm={() => setOpen(false)}
          onCancel={() => setOpen(false)}
        />
      )}
    </div>
  );
}

describe("ExportDialog", () => {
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

  function openDialog() {
    act(() => {
      root.render(<Harness />);
    });
    const trigger = container.querySelector("#trigger") as HTMLButtonElement;
    act(() => {
      trigger.focus();
      trigger.click();
    });
  }

  it("打开后首焦点落在取消，背景设为 inert 并在关闭后恢复焦点", () => {
    openDialog();
    const dialog = container.querySelector('[role="dialog"]')!;
    expect(dialog).toBeTruthy();
    expect(dialog.getAttribute("aria-modal")).toBe("true");
    expect((document.activeElement as HTMLElement).textContent).toBe("取消");

    const main = container.querySelector("main")!;
    expect(main.getAttribute("inert")).toBe("");

    const cancel = Array.from(container.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "取消"
    )!;
    act(() => {
      cancel.click();
    });
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(main.getAttribute("inert")).toBeNull();
    expect(document.activeElement).toBe(container.querySelector("#trigger"));
  });

  it("格式单选组使用 roving tabIndex，方向键切换并移动焦点", () => {
    openDialog();
    const radios = Array.from(
      container.querySelectorAll<HTMLButtonElement>('[role="radio"]')
    );
    expect(radios.map((r) => r.getAttribute("tabindex"))).toEqual(["0", "-1", "-1"]);
    expect(radios[0].getAttribute("aria-checked")).toBe("true");

    act(() => {
      radios[0].focus();
      radios[0].dispatchEvent(
        new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true })
      );
    });
    const after = Array.from(
      container.querySelectorAll<HTMLButtonElement>('[role="radio"]')
    );
    expect(after[1].getAttribute("aria-checked")).toBe("true");
    expect(after[1].getAttribute("tabindex")).toBe("0");
    expect(after[0].getAttribute("tabindex")).toBe("-1");
    expect(document.activeElement).toBe(after[1]);
  });

  it("Escape 取消并关闭对话框", () => {
    openDialog();
    act(() => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    });
    expect(container.querySelector('[role="dialog"]')).toBeNull();
  });

  it("未选中格式圆环使用可辨识描边（非 1.14:1 的浅边框），文件名使用高对比二级文字色", () => {
    openDialog();
    const radios = Array.from(container.querySelectorAll('[role="radio"]'));
    expect(radios.length).toBe(3);
    for (const r of radios) {
      const circle = r.querySelector("span.rounded-full") as HTMLElement;
      expect(circle).toBeTruthy();
      const isChecked = r.getAttribute("aria-checked") === "true";
      if (isChecked) {
        expect(circle.className).toContain("border-[var(--system-blue)]");
      } else {
        expect(circle.className).toContain("border-[var(--text-tertiary)]");
        expect(circle.className).not.toContain("border-[var(--border-secondary)]");
      }
    }
    const fnEl = Array.from(container.querySelectorAll("p")).find((p) =>
      (p.textContent ?? "").startsWith("quicktranslate-history-")
    );
    expect(fnEl).toBeTruthy();
    expect(fnEl!.className).toContain("text-[var(--text-secondary)]");
  });
});
