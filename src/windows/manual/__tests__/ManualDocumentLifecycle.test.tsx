// src/windows/manual/__tests__/ManualDocumentLifecycle.test.tsx
// 文稿任务生命周期与工作区跨会话联动的补全测试（与 ManualDocumentPanel.test.tsx
// 互补，覆盖此前没有用例断言的分支）：
// - 挂载恢复 listDocumentJobs：切到文稿页即可见恢复的任务，且多个任务并存时
//   优先恢复活跃任务（running > paused > partial > pending），而不是依赖
//   后端 HashMap 遍历顺序下标 [-1] 的随机结果；
// - 文稿敏感门：命中 SENSITIVE_CONTENT_BLOCKED 弹确认框 → 确认调
//   allowDocumentSensitive(jobId)，取消不发请求也不调放行接口；
// - 文稿控制按钮：暂停 / 继续 / 取消 / 重试失败段 调用对应 IPC 且传入正确 jobId；
// - 替换已有任务确认：取消不丢弃不导入，确认先 discard 再 import；
// - 导出成功：文件名 `${base}-译文.${ext}` 并弹出成功 toast；
// - 「不存历史」不写配置（保持内存态），组件卸载重挂载后恢复默认关闭。

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { ManualTranslateWindow } from "../ManualTranslateWindow";
import { ToastManager } from "@/components/ToastManager";
import { useConfigStore } from "@/stores/configStore";
import type {
  DocumentJobSnapshot,
  ImportedDocumentInfo,
} from "@/lib/commands";

vi.mock("@/lib/commands", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/commands")>();
  return {
    ...actual,
    translateText: vi.fn(),
    pickDocumentFile: vi.fn(),
    importDocumentFromPath: vi.fn(),
    createTextDocumentJob: vi.fn(),
    startDocumentJob: vi.fn(async () => undefined),
    allowDocumentSensitive: vi.fn(async () => true),
    pauseDocumentJob: vi.fn(async () => true),
    resumeDocumentJob: vi.fn(async () => undefined),
    cancelDocumentJob: vi.fn(async () => undefined),
    retryDocumentJob: vi.fn(async () => true),
    getDocumentJob: vi.fn(),
    getDocumentSegments: vi.fn(async () => []),
    listDocumentJobs: vi.fn(async () => []),
    discardDocumentJob: vi.fn(async () => true),
    exportDocumentToFile: vi.fn(async () => null),
    setConfigBatch: vi.fn(async () => undefined),
    copyToClipboard: vi.fn(async () => undefined),
  };
});

const { listeners, dragHandlers } = vi.hoisted(() => ({
  listeners: new Map<string, (e: unknown) => void>(),
  dragHandlers: [] as Array<(e: unknown) => void>,
}));

vi.mock("@tauri-apps/api/event", () => ({
  // 同步登记回调、异步返回 unlisten：避免前一次卸载组件迟到的 listen()
  // 在 beforeEach 清空 Map 之后覆盖新挂载组件的监听器。
  listen: (event: string, cb: (e: unknown) => void) => {
    listeners.set(event, cb);
    return Promise.resolve(() => {});
  },
}));

vi.mock("@tauri-apps/api/webviewWindow", () => ({
  getCurrentWebviewWindow: () => ({
    onDragDropEvent: async (cb: (e: unknown) => void) => {
      dragHandlers.push(cb);
      return () => {};
    },
  }),
}));

import {
  pickDocumentFile,
  importDocumentFromPath,
  startDocumentJob,
  allowDocumentSensitive,
  pauseDocumentJob,
  resumeDocumentJob,
  cancelDocumentJob,
  retryDocumentJob,
  getDocumentSegments,
  listDocumentJobs,
  discardDocumentJob,
  exportDocumentToFile,
  setConfigBatch,
} from "@/lib/commands";

const mockedPick = vi.mocked(pickDocumentFile);
const mockedImport = vi.mocked(importDocumentFromPath);
const mockedStart = vi.mocked(startDocumentJob);
const mockedAllow = vi.mocked(allowDocumentSensitive);
const mockedPause = vi.mocked(pauseDocumentJob);
const mockedResume = vi.mocked(resumeDocumentJob);
const mockedCancel = vi.mocked(cancelDocumentJob);
const mockedRetry = vi.mocked(retryDocumentJob);
const mockedSegments = vi.mocked(getDocumentSegments);
const mockedList = vi.mocked(listDocumentJobs);
const mockedDiscard = vi.mocked(discardDocumentJob);
const mockedExport = vi.mocked(exportDocumentToFile);
const mockedSetConfigBatch = vi.mocked(setConfigBatch);

const INFO: ImportedDocumentInfo = {
  job_id: "job-1",
  file_name: "notes.rtf",
  format: "rtf",
  page_count: null,
  total_segments: 4,
  translatable_segments: 4,
  total_chars: 100,
  lossy: false,
  export_extension: "rtf",
  structure_preservation: "structure_preserved",
  supports_same_format_export: true,
  warnings: [],
  notes: [],
};

function snap(over: Partial<DocumentJobSnapshot> = {}): DocumentJobSnapshot {
  return {
    job_id: "job-1",
    revision: 1,
    state: "pending",
    total: 4,
    translatable: 4,
    done: 0,
    failed: 0,
    progress: 0,
    group_index: 1,
    group_count: 1,
    group_size: 4,
    group_processed: 0,
    group_progress: 0,
    file_name: "notes.rtf",
    target_lang: "zh",
    format: "rtf",
    export_extension: "rtf",
    structure_preservation: "structure_preserved",
    supports_same_format_export: true,
    warnings: [],
    total_chars: 100,
    page_count: null,
    primary_provider: null,
    providers: [],
    error_reasons: [],
    ...over,
  };
}

async function flush() {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
}

function toastTexts(): string[] {
  const rootEl = document.querySelector("[data-qt-toast-root]");
  if (!rootEl) return [];
  return Array.from(
    rootEl.querySelectorAll("button[aria-label='关闭通知']")
  ).map((btn) => btn.parentElement?.textContent ?? "");
}

function clickByText(container: HTMLElement, text: string) {
  const button = Array.from(container.querySelectorAll("button")).find(
    (b) => (b.textContent ?? "").trim() === text
  );
  expect(button, `按钮「${text}」必须存在`).toBeTruthy();
  act(() => {
    button!.click();
  });
}

describe("ManualTranslateWindow 文稿生命周期补全测试", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    vi.clearAllMocks();
    listeners.clear();
    dragHandlers.length = 0;
    useConfigStore.setState({ config: null, isLoaded: false });
    mockedList.mockResolvedValue([]);
    mockedImport.mockResolvedValue(INFO);
    mockedPick.mockResolvedValue("C:/synthetic/notes.rtf");
    mockedStart.mockResolvedValue(undefined);
    mockedAllow.mockResolvedValue(true);
    mockedPause.mockResolvedValue(true);
    mockedRetry.mockResolvedValue(true);
    mockedDiscard.mockResolvedValue(true);
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
  });

  function render(withToast = false) {
    act(() => {
      root.render(
        withToast ? (
          <>
            <ManualTranslateWindow />
            <ToastManager />
          </>
        ) : (
          <ManualTranslateWindow />
        )
      );
    });
  }

  function openDocumentTab() {
    clickByText(container, "文稿翻译");
  }

  function emitProgress(payload: DocumentJobSnapshot) {
    const handler = listeners.get("document-progress");
    expect(handler).toBeTruthy();
    act(() => {
      handler!({ payload, event: "document-progress", id: 0, channel: null });
    });
  }

  it("挂载恢复 listDocumentJobs：确定性挑选活跃任务（不受数组顺序影响），自动切到文稿页并补全 format/字符数", async () => {
    const doneOld = snap({
      job_id: "job-old",
      file_name: "old.txt",
      format: null,
      export_extension: "txt",
      total_chars: 42,
      state: "completed",
      done: 4,
      progress: 100,
      revision: 99,
    });
    const running = snap({
      job_id: "job-running",
      file_name: "current.html",
      format: "html",
      export_extension: "html",
      total_chars: 1234,
      state: "running",
      done: 2,
      progress: 50,
      revision: 7,
    });
    // 故意把活跃任务放在数组开头：旧代码取 jobs[jobs.length - 1] 会错选已完成的 old.txt
    mockedList.mockResolvedValue([running, doneOld]);
    render();
    await flush();

    // 无需手动点 Tab：恢复文稿任务应自动切到文稿模式
    expect(
      container.querySelector("#workspace-mode-tab-document")?.getAttribute("aria-selected")
    ).toBe("true");
    expect(container.textContent).toContain("current.html");
    expect(container.textContent).not.toContain("old.txt");
    expect(container.textContent).toContain("2 / 4 段");
    expect(container.textContent).toContain("共 1,234 字符");
    expect(container.textContent).toContain("HTML 文件");
    expect(container.textContent).toContain("保留格式与排版");

    // 运行中点「暂停」→ 调 pauseDocumentJob(job-running)
    clickByText(container, "暂停");
    await flush();
    expect(mockedPause).toHaveBeenCalledWith("job-running");

    // paused 状态点「继续」→ resumeDocumentJob
    emitProgress(snap({ job_id: "job-running", state: "paused", done: 2, progress: 50, revision: 8 }));
    clickByText(container, "继续翻译");
    await flush();
    expect(mockedResume).toHaveBeenCalledWith("job-running");

    // running 状态点「取消」→ cancelDocumentJob
    emitProgress(snap({ job_id: "job-running", state: "running", done: 3, progress: 75, revision: 9 }));
    clickByText(container, "取消");
    await flush();
    expect(mockedCancel).toHaveBeenCalledWith("job-running");
  });

  it("有任务时提供「导入新文档」按钮，按钮或拖放均触发替换确认；取消不丢弃，确认先 discard 再 import", async () => {
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(snap({ job_id: "job-1", state: "running", done: 1, progress: 25, revision: 2 }));
    mockedImport.mockClear();

    // 已有任务时不显示空态的「选择文件…」，但提供功能等价的「导入新文档」入口
    expect(
      Array.from(container.querySelectorAll("button")).some(
        (b) => (b.textContent ?? "").trim() === "选择文件…"
      )
    ).toBe(false);
    expect(
      Array.from(container.querySelectorAll("button")).some(
        (b) => (b.textContent ?? "").trim() === "导入新文档"
      )
    ).toBe(true);

    // 点击「导入新文档」按钮（非拖放）也应弹出替换确认
    clickByText(container, "导入新文档");
    await flush();
    expect(container.querySelector('[role="alertdialog"]')?.textContent).toContain(
      "用新文档替换当前文稿？"
    );
    clickByText(container, "取消");
    await flush();
    expect(mockedDiscard).not.toHaveBeenCalled();

    // 通过原生拖放触发 requestImport(path) → replace 确认框
    expect(dragHandlers.length).toBeGreaterThan(0);
    act(() => {
      dragHandlers[dragHandlers.length - 1]({
        payload: { type: "drop", paths: ["C:/synthetic/second.html"] },
      });
    });
    await flush();

    const dialog = container.querySelector('[role="alertdialog"]');
    expect(dialog).toBeTruthy();
    expect(dialog!.textContent).toContain("用新文档替换当前文稿？");
    expect(mockedDiscard).not.toHaveBeenCalled();
    expect(mockedImport).not.toHaveBeenCalled();

    // 取消替换：不丢弃也不导入
    const cancelBtn = Array.from(dialog!.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "取消"
    )!;
    act(() => cancelBtn.click());
    await flush();
    expect(mockedDiscard).not.toHaveBeenCalled();
    expect(mockedImport).not.toHaveBeenCalled();

    // 再次拖放 → 确认「丢弃并导入」→ 先 discard(job-1) 再 import
    act(() => {
      dragHandlers[dragHandlers.length - 1]({
        payload: { type: "drop", paths: ["C:/synthetic/second.html"] },
      });
    });
    await flush();
    mockedImport.mockResolvedValueOnce({ ...INFO, job_id: "job-2", file_name: "second.html", format: "html", export_extension: "html" });
    clickByText(container, "丢弃并导入新文档");
    await flush();
    expect(mockedDiscard).toHaveBeenCalledWith("job-1");
    expect(mockedImport).toHaveBeenCalledWith("C:/synthetic/second.html", expect.any(String), undefined);
    expect(mockedStart).toHaveBeenLastCalledWith("job-2");
  });

  it("文稿敏感门：命中 SENSITIVE_CONTENT_BLOCKED 弹确认框，确认调 allowDocumentSensitive，取消不调用", async () => {
    mockedStart.mockRejectedValueOnce({
      code: "SENSITIVE_CONTENT_BLOCKED",
      message: "文稿包含疑似敏感内容，尚未发送。确认后才会开始翻译",
    });
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    expect(mockedStart).toHaveBeenCalledWith("job-1");
    const dialog = container.querySelector('[role="alertdialog"]');
    expect(dialog).toBeTruthy();
    expect(dialog!.textContent).toContain("文稿包含疑似敏感信息");

    // 暂不翻译：不调用 allowDocumentSensitive，对话框关闭
    const cancelInDialog = Array.from(dialog!.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "暂不翻译"
    )!;
    act(() => cancelInDialog.click());
    await flush();
    expect(mockedAllow).not.toHaveBeenCalled();
    expect(container.querySelector('[role="alertdialog"]')).toBeNull();

    // 修复 F1：取消放行后任务停在「待开始」，但卡片提供「开始翻译」恢复入口
    expect(container.textContent).toContain("0 / 4 段");
    const startBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "开始翻译"
    );
    expect(startBtn, "取消敏感确认后必须出现「开始翻译」按钮").toBeTruthy();

    // 再次点「开始翻译」命中敏感门 → 重新弹出确认框（本次 tone="warning" 非红色危险按钮）；
    // 后端放行后用 allowDocumentSensitive 或直接 start 成功均可进入运行态
    mockedStart.mockRejectedValueOnce({
      code: "SENSITIVE_CONTENT_BLOCKED",
      message: "文稿包含疑似敏感内容，尚未发送",
    });
    act(() => startBtn!.click());
    await flush();
    const dlg2 = container.querySelector('[role="alertdialog"]')!;
    expect(dlg2).toBeTruthy();
    expect(dlg2.textContent).toContain("文稿包含疑似敏感信息");
    const confirmBtn = Array.from(dlg2.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "仍要翻译"
    )!;
    expect(confirmBtn.className).toContain("accent-fill");
    expect(confirmBtn.className).not.toContain("danger-fill");

    // 确认放行：调用 allowDocumentSensitive
    act(() => confirmBtn.click());
    await flush();
    expect(mockedAllow).toHaveBeenCalledWith("job-1");
  });

  it("从未启动的 pending 任务点「清除」直接丢弃，不弹「正在进行的翻译会被停止」误导确认框", async () => {
    mockedList.mockResolvedValue([
      snap({ job_id: "job-pend", state: "pending", done: 0, failed: 0, revision: 3 }),
    ]);
    render();
    await flush();
    expect(container.textContent).toContain("待开始");
    clickByText(container, "清除");
    await flush();
    expect(container.querySelector('[role="alertdialog"]')).toBeNull();
    expect(mockedDiscard).toHaveBeenCalledWith("job-pend");
  });

  it("敏感放行过期后点「继续翻译」或「开始翻译」收到 SENSITIVE_CONTENT_BLOCKED 时重新弹出放行确认框", async () => {
    mockedResume.mockRejectedValueOnce({
      code: "SENSITIVE_CONTENT_BLOCKED",
      message: "文稿包含疑似敏感内容，尚未发送",
    });
    mockedList.mockResolvedValue([
      snap({
        job_id: "job-exp",
        state: "cancelled",
        total: 4,
        translatable: 4,
        done: 1,
        failed: 0,
        progress: 25,
        revision: 5,
      }),
    ]);
    render();
    await flush();
    clickByText(container, "继续翻译");
    await flush();
    const dlg = container.querySelector('[role="alertdialog"]');
    expect(dlg).toBeTruthy();
    expect(dlg!.textContent).toContain("文稿包含疑似敏感信息");
  });

  it("已取消任务剩余未译段显示「继续翻译」并调 resumeDocumentJob；全部已处理则不显示", async () => {
    mockedList.mockResolvedValue([
      snap({
        job_id: "job-cancelled",
        file_name: "part.html",
        state: "cancelled",
        total: 6,
        translatable: 6,
        done: 1,
        failed: 0,
        progress: 17,
        revision: 5,
      }),
    ]);
    render();
    await flush();
    expect(container.textContent).toContain("接着处理剩余段落");
    clickByText(container, "继续翻译");
    await flush();
    expect(mockedResume).toHaveBeenCalledWith("job-cancelled");

    emitProgress(
      snap({
        job_id: "job-cancelled",
        state: "cancelled",
        total: 6,
        translatable: 6,
        done: 6,
        failed: 0,
        progress: 100,
        revision: 6,
      })
    );
    expect(
      Array.from(container.querySelectorAll("button")).some(
        (b) => (b.textContent ?? "").trim() === "继续翻译"
      )
    ).toBe(false);
  });

  it("重试失败段按钮传入当前任务 id；返回 false 时提示「当前没有需要重试的段落」", async () => {
    mockedRetry.mockResolvedValueOnce(false);
    render(true);
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(snap({ job_id: "job-1", state: "partial", done: 2, failed: 2, progress: 50, revision: 3 }));

    clickByText(container, "重试失败段");
    await flush();
    expect(mockedRetry).toHaveBeenCalledWith("job-1");
    expect(document.body.textContent).toContain("当前没有需要重试的段落");

    mockedRetry.mockResolvedValueOnce(true);
    clickByText(container, "重试失败段");
    await flush();
    expect(mockedRetry).toHaveBeenCalledTimes(2);
  });

  it("导出成功使用 base-译文.ext 文件名并弹出成功提示", async () => {
    mockedExport.mockResolvedValueOnce("C:\\exports\\notes-译文.rtf");
    render(true);
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(snap({ job_id: "job-1", state: "completed", done: 4, progress: 100, revision: 5 }));

    clickByText(container, "导出 RTF");
    await flush();
    expect(mockedExport).toHaveBeenCalledWith("job-1", "notes-译文.rtf");
    // 成功提示必须交代落点（导出目录窗口内不可见），但只给末级目录，不铺完整路径
    expect(document.body.textContent).toContain(
      "已导出到「exports」文件夹：notes-译文.rtf"
    );
    expect(document.body.textContent).not.toContain("C:\\exports");
  });

  it("「不存历史」只驻留内存：不写配置，重挂载后恢复默认关闭", async () => {
    render();
    const checkbox = Array.from(container.querySelectorAll('input[type="checkbox"]')).find(
      (el) => el.parentElement?.textContent?.includes("不保存到历史")
    ) as HTMLInputElement | undefined;
    expect(checkbox).toBeTruthy();
    act(() => checkbox!.click());
    expect(checkbox!.checked).toBe(true);
    expect(mockedSetConfigBatch).not.toHaveBeenCalled();
    const hint = container.querySelector("#workspace-no-history-hint");
    expect(hint?.textContent).toContain("关闭窗口再打开仍保留勾选");
    expect(hint?.textContent).toContain("重启应用后自动关闭");
    expect(checkbox!.closest("label")?.getAttribute("title")).toContain("重启应用后恢复关闭");

    // 卸载再重新挂载（模拟关闭重开窗口组件）
    act(() => root.unmount());
    root = createRoot(container);
    render();
    const checkbox2 = Array.from(container.querySelectorAll('input[type="checkbox"]')).find(
      (el) => el.parentElement?.textContent?.includes("不保存到历史")
    ) as HTMLInputElement;
    expect(checkbox2.checked).toBe(false);
  });

  it("暂停或取消 IPC 失败时弹出错误 toast 说明原因，不再静默吞掉", async () => {
    mockedPause.mockRejectedValueOnce({ code: "CONFIG_ERROR", message: "backend busy" });
    mockedCancel.mockRejectedValueOnce({ code: "UNKNOWN", message: "cancel failed" });
    render(true);
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(snap({ job_id: "job-1", state: "running", done: 1, progress: 25, revision: 2 }));

    clickByText(container, "暂停");
    await flush();
    expect(mockedPause).toHaveBeenCalledWith("job-1");
    expect(toastTexts()).toContain("操作未能完成，请重试");
    expect(container.textContent).toContain("翻译中");

    // 关闭错误 toast（error 类型常驻不自动消失），再验证取消失败
    const closeBtns = Array.from(
      document.querySelectorAll("[data-qt-toast-root] button[aria-label='关闭通知']")
    );
    act(() => closeBtns.forEach((b) => (b as HTMLButtonElement).click()));
    await flush();
    expect(toastTexts()).toEqual([]);

    clickByText(container, "取消");
    await flush();
    expect(mockedCancel).toHaveBeenCalledWith("job-1");
    expect(toastTexts()).toContain("翻译失败，请重试");
  });

  it("清除确认按终态是否可导出给出真实出路：可导出指引导出、不可导出指引复制全部、无译文不提导出", async () => {
    mockedList.mockResolvedValue([
      snap({ job_id: "job-completed", state: "completed", done: 4, progress: 100, revision: 1 }),
    ]);
    render();
    await flush();

    // completed：有「导出 RTF」按钮，文案指引导出
    clickByText(container, "清除");
    await flush();
    let dlg = container.querySelector('[role="alertdialog"]')!;
    expect(dlg.textContent).toContain("请先点击导出");
    expect(dlg.textContent).not.toContain("复制全部译文");
    clickByText(container, "取消");
    await flush();

    // cancelled 且已有部分译文：没有导出按钮，指引复制全部译文，且复制按钮可用
    // 后端为已取消任务保留已完成分段视图，工具条据此渲染「复制全部译文」
    mockedSegments.mockResolvedValueOnce([
      { index: 0, status: "done", source_text: "One", translated_text: "一", error_code: null },
      { index: 1, status: "done", source_text: "Two", translated_text: "二", error_code: null },
    ]);
    emitProgress(
      snap({
        job_id: "job-completed",
        state: "cancelled",
        done: 2,
        failed: 0,
        progress: 50,
        revision: 2,
      })
    );
    await flush();
    expect(
      Array.from(container.querySelectorAll("button")).some(
        (b) => (b.textContent ?? "").trim().startsWith("导出 ")
      )
    ).toBe(false);
    clickByText(container, "清除");
    await flush();
    dlg = container.querySelector('[role="alertdialog"]')!;
    expect(dlg.textContent).toContain("请先用「复制全部译文」");
    expect(dlg.textContent).not.toContain("请先点击导出");
    // 对话框内不得只说不给路：背景工具条里的「复制全部译文」必须真实可用
    const copyAll = Array.from(container.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "复制全部译文"
    ) as HTMLButtonElement | undefined;
    expect(copyAll).toBeTruthy();
    expect(copyAll!.disabled).toBe(false);
    clickByText(container, "取消");
    await flush();

    // failed 且 0 段完成（但有失败段，属于有进展任务会弹确认）：不得指引任何不存在的导出/复制出口
    emitProgress(
      snap({
        job_id: "job-completed",
        state: "failed",
        done: 0,
        failed: 4,
        progress: 0,
        revision: 3,
      })
    );
    clickByText(container, "清除");
    await flush();
    dlg = container.querySelector('[role="alertdialog"]')!;
    expect(dlg).toBeTruthy();
    expect(dlg.textContent).toContain("当前的任务记录将被清除且无法恢复");
    expect(dlg.textContent).not.toContain("导出");
    expect(dlg.textContent).not.toContain("复制全部");
    clickByText(container, "取消");
    await flush();

    // cancelled 且 0 完成 0 失败（jobHasWork=false）：无值得保留的进展，直接丢弃不弹确认框
    mockedDiscard.mockClear();
    emitProgress(
      snap({
        job_id: "job-completed",
        state: "cancelled",
        done: 0,
        failed: 0,
        progress: 0,
        revision: 4,
      })
    );
    clickByText(container, "清除");
    await flush();
    expect(container.querySelector('[role="alertdialog"]')).toBeNull();
    expect(mockedDiscard).toHaveBeenCalledWith("job-completed");
  });

  it("导出路径无目录段时退化为「已导出 文件名」，不拼出空文件夹名", async () => {
    mockedExport.mockResolvedValueOnce("notes-译文.rtf");
    render(true);
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(snap({ job_id: "job-1", state: "completed", done: 4, progress: 100, revision: 5 }));

    clickByText(container, "导出 RTF");
    await flush();
    expect(toastTexts()).toContain("已导出 notes-译文.rtf");
    expect(document.body.textContent).not.toContain("「」");
  });
});
