// src/windows/manual/__tests__/ManualDocumentPanel.test.tsx
// 文稿工作区面板的交互契约：
// - 模式标签 / 阅读方式标签支持方向键切换（ARIA tabs）
// - 空状态给出格式与拖放提示
// - 导入后展示文件卡片（文件名 / 字符数 / 段数 / 页数 / 状态）
// - 进度事件驱动分段流式刷新；每段有独立的复制按钮
// - 清除有进展的任务前必须确认
// - 原生拖放事件导入文档并切到文稿模式

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";
import { ManualTranslateWindow } from "../ManualTranslateWindow";
import { ToastManager } from "@/components/ToastManager";
import { useConfigStore } from "@/stores/configStore";
import type {
  DocumentJobSnapshot,
  DocumentSegmentView,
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
    pauseDocumentJob: vi.fn(async () => true),
    resumeDocumentJob: vi.fn(async () => undefined),
    cancelDocumentJob: vi.fn(async () => undefined),
    retryDocumentJob: vi.fn(async () => true),
    getDocumentJob: vi.fn(),
    getDocumentSegments: vi.fn(async () => []),
    listDocumentJobs: vi.fn(async () => []),
    discardDocumentJob: vi.fn(async () => true),
    exportDocumentToFile: vi.fn(),
    copyToClipboard: vi.fn(async () => undefined),
  };
});

// vi.hoisted：vi.mock 工厂提升到文件顶部，直接引用顶层 const 会落进 TDZ
const { listeners, dragHandlers } = vi.hoisted(() => ({
  listeners: new Map<string, (e: unknown) => void>(),
  dragHandlers: [] as Array<(e: unknown) => void>,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: async (event: string, cb: (e: unknown) => void) => {
    listeners.set(event, cb);
    return () => {};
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
  getDocumentSegments,
  discardDocumentJob,
  exportDocumentToFile,
  copyToClipboard,
} from "@/lib/commands";

const mockedPick = vi.mocked(pickDocumentFile);
const mockedImport = vi.mocked(importDocumentFromPath);
const mockedSegments = vi.mocked(getDocumentSegments);
const mockedDiscard = vi.mocked(discardDocumentJob);
const mockedExport = vi.mocked(exportDocumentToFile);
const mockedCopy = vi.mocked(copyToClipboard);

const INFO: ImportedDocumentInfo = {
  job_id: "job-1",
  file_name: "report.docx",
  format: "docx",
  page_count: 3,
  total_segments: 4,
  translatable_segments: 3,
  total_chars: 1234,
  lossy: false,
  export_extension: "docx",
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
    translatable: 3,
    done: 0,
    failed: 0,
    progress: 0,
    group_index: 1,
    group_count: 1,
    group_size: 3,
    group_processed: 0,
    group_progress: 0,
    file_name: "report.docx",
    target_lang: "zh",
    format: "docx",
    export_extension: "docx",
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

/** 冲刷微任务与 setTimeout(0)：动态 import 与 IPC Promise 都靠它落定。 */
async function flush() {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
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

describe("ManualTranslateWindow 文稿面板", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    vi.clearAllMocks();
    listeners.clear();
    dragHandlers.length = 0;
    useConfigStore.setState({ config: null, isLoaded: false });
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    // 卸载并移出容器：多个用例共用 document 时，残留的同名 id 会让
    // querySelector("#id") 命中旧节点而返回 null。
    act(() => {
      root.unmount();
    });
    container.remove();
  });

  function render() {
    act(() => {
      root.render(<ManualTranslateWindow />);
    });
  }

  function openDocumentTab() {
    const tab = container.querySelector("#workspace-mode-tab-document") as
      | HTMLButtonElement
      | null;
    expect(tab, "文稿模式标签必须存在").toBeTruthy();
    act(() => {
      tab!.click();
    });
  }

  function emitProgress(payload: DocumentJobSnapshot) {
    const handler = listeners.get("document-progress");
    expect(handler, "document-progress 监听器必须已注册").toBeTruthy();
    act(() => {
      handler!({ payload, event: "document-progress", id: 0, channel: null });
    });
  }

  it("模式标签支持方向键切换并维护 aria-selected / tabIndex", () => {
    render();
    const textTab = container.querySelector("#workspace-mode-tab-text") as HTMLButtonElement;
    expect(textTab.getAttribute("aria-selected")).toBe("true");
    expect(textTab.tabIndex).toBe(0);

    act(() => {
      textTab.dispatchEvent(
        new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true })
      );
    });
    const docTab = container.querySelector("#workspace-mode-tab-document") as HTMLButtonElement;
    expect(docTab.getAttribute("aria-selected")).toBe("true");
    expect(docTab.tabIndex).toBe(0);
    expect(textTab.tabIndex).toBe(-1);
    expect(document.activeElement).toBe(docTab);
  });

  it("空状态展示格式、大小与拖放提示", () => {
    render();
    openDocumentTab();
    expect(container.textContent).toContain("将文件拖放到此窗口");
    expect(container.textContent).toContain("32 MB");
    expect(container.textContent).toContain("Word、PDF、PPT、Excel");
    expect(container.textContent).toContain("EPUB");
    expect(container.textContent).toContain("扫描版 PDF 中的图片文字暂不识别");
    expect(container.textContent).toContain("不写入历史记录");
    expect(container.textContent).toContain("选择文件…");
    expect(container.textContent).not.toContain("OCR");
  });

  it("选择文件后展示文件卡片：字符数、段数、页数与状态", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue(INFO);
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    expect(mockedImport).toHaveBeenCalledWith("C:/docs/report.docx", "zh", undefined);
    expect(container.textContent).toContain("report.docx");
    const fileName = Array.from(container.querySelectorAll("p")).find(
      (p) => p.textContent === "report.docx"
    );
    expect(fileName, "文件卡片必须展示文件名").toBeTruthy();
    expect(fileName!.className, "长文件名应换行完整显示").not.toContain("truncate");
    expect(container.textContent).toContain("1,234 字符");
    expect(container.textContent).toContain("0 / 3 段");
    expect(container.textContent).not.toContain("3 段待翻译");
    expect(container.textContent).toContain("共 3 页");
    expect(container.textContent).toContain("DOCX 文件");
    expect(container.textContent).toContain("译为简体中文");
    expect(container.textContent).toContain("导出 DOCX");
    expect(container.textContent).toContain("保留格式与排版");
    expect(container.textContent).toContain(
      "保留字体、样式和排版结构；译文变长时换行或分页可能略有变化，文本框内的长文字可能超出边框。"
    );
    expect(container.textContent).not.toContain("不保留原版式");
    expect(container.textContent).toContain("待开始");
  });

  // 本用例真实挂载 2300 个分段卡片（含每段 CopyButton）：单跑约 2.5s，
  // 全量并行跑时 CPU 争抢会超过默认 5s 超时，且超时中断 act 会连累后续用例。
  // 断言规模不缩水，仅给这一条用例显式放宽超时。
  it("超大文档首屏只拉取窗口前缀并挂载前 300 段，按需扩展不一次拉全量", { timeout: 20_000 }, async () => {
    mockedPick.mockResolvedValue("C:/docs/big.docx");
    mockedImport.mockResolvedValue({
      ...INFO,
      total_segments: 30_000,
      translatable_segments: 30_000,
    });
    const allViews: DocumentSegmentView[] = Array.from({ length: 30_000 }, (_, i) => ({
      index: i,
      status: "done",
      source_text: `source-${i}`,
      translated_text: `译文-${i}`,
      error_code: null,
    }));
    // 按后端语义遵守 offset/limit，验证前端真的传了分页参数
    mockedSegments.mockImplementation(async (_jobId, offset, limit) => {
      const start = offset ?? 0;
      const end = limit === undefined ? allViews.length : start + limit;
      return allViews.slice(start, end);
    });

    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(
      snap({
        revision: 2,
        state: "running",
        total: 30_000,
        translatable: 30_000,
        done: 100,
        progress: 0,
        group_index: 1,
        group_count: 15,
        group_size: 2_000,
        group_processed: 100,
        group_progress: 5,
      })
    );
    await flush();

    expect(mockedSegments).toHaveBeenCalledWith("job-1", 0, 2300);
    expect(mockedSegments.mock.calls.every((c) => typeof c[2] === "number")).toBe(true);
    let articles = container.querySelectorAll("#workspace-view-panel article");
    expect(articles.length, "首屏最多挂载 300 个分段卡片").toBe(300);
    expect(container.textContent).toContain("已显示前 300 段，共 30000 段");
    expect(container.textContent).not.toContain("显示全部");

    mockedSegments.mockClear();
    clickByText(container, "再显示 2000 段");
    await flush();
    expect(mockedSegments).toHaveBeenCalledWith("job-1", 0, 4300);
    articles = container.querySelectorAll("#workspace-view-panel article");
    expect(articles.length).toBe(2300);
    expect(container.textContent).toContain("已显示前 2300 段，共 30000 段");
  });

  it("「复制全部」在点击时拉取最新全量分段，而不是用节流前的旧缓存", async () => {
    mockedPick.mockResolvedValue("C:/docs/big2.docx");
    mockedImport.mockResolvedValue({ ...INFO, total_segments: 500, translatable_segments: 500 });
    const initialViews: DocumentSegmentView[] = Array.from({ length: 500 }, (_, i) => ({
      index: i,
      status: i === 0 ? "done" : "pending",
      source_text: `原文${i}`,
      translated_text: i === 0 ? "首段旧译文" : null,
      error_code: null,
    }));
    mockedSegments.mockResolvedValueOnce(initialViews);
    const fullViews: DocumentSegmentView[] = Array.from({ length: 500 }, (_, i) => ({
      index: i,
      status: "done",
      source_text: `原文${i}`,
      translated_text: `最新译文${i}`,
      error_code: null,
    }));
    mockedSegments.mockResolvedValueOnce(fullViews);

    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(snap({ revision: 2, state: "running", done: 1, progress: 1 }));
    await flush();

    clickByText(container, "复制全部译文");
    await flush();
    await flush();

    const calls = mockedCopy.mock.calls;
    const lastCopy = calls[calls.length - 1]?.[0] as string;
    expect(lastCopy.split("\n\n").length).toBe(500);
    expect(lastCopy).toContain("最新译文499");
    expect(lastCopy).not.toContain("首段旧译文");
  });

  it("进度事件驱动分段流式刷新，每段有独立复制按钮", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue(INFO);
    const views: DocumentSegmentView[] = [
      {
        index: 0,
        status: "done",
        source_text: "Hello",
        translated_text: "你好",
        error_code: null,
      },
      {
        index: 1,
        status: "pending",
        source_text: "World",
        translated_text: null,
        error_code: null,
      },
    ];
    mockedSegments.mockResolvedValue(views);

    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    emitProgress(snap({ revision: 2, state: "running", done: 1, progress: 33 }));
    await flush();

    expect(mockedSegments).toHaveBeenCalledWith("job-1", 0, 4);
    expect(container.textContent).toContain("你好");
    expect(container.textContent).toContain("33%");
    expect(container.textContent).toContain("共 4 段");
    expect(container.textContent).not.toContain("段待翻译");
    // 阅读方式工具条与文件卡片同处 sticky 固定区，正文列表在其外随页面滚动
    const viewTabs = container.querySelector('[aria-label="阅读方式"]')!;
    expect(viewTabs.closest(".sticky")).not.toBeNull();
    expect(
      container.querySelector('[id="workspace-view-panel"]')!.closest(".sticky")
    ).toBeNull();

    // 紧凑固定工具条：主操作与阅读方式在内，版式风险/来源分布等大段详情移到可滚动正文区
    const sticky = viewTabs.closest('[data-testid="doc-sticky-toolbar"]') as HTMLElement | null;
    expect(sticky, "紧凑固定工具条必须存在").not.toBeNull();
    expect(sticky!.querySelector('[role="progressbar"]')).not.toBeNull();
    expect(sticky!.textContent).toContain("清除");
    expect(sticky!.textContent).not.toContain("原文与导出说明");
    expect(sticky!.querySelector('[aria-label="翻译来源分布"]')).toBeNull();

    const segCopy = container.querySelector('button[aria-label="复制第 1 段译文"]');
    expect(segCopy, "第 1 段复制按钮必须存在").toBeTruthy();
    await act(async () => {
      (segCopy as HTMLButtonElement).click();
    });
    expect(mockedCopy).toHaveBeenCalledWith("你好");
  });

  it("复制全部随阅读方式切换：译文视图不混入未翻译的原文", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue(INFO);
    const views: DocumentSegmentView[] = [
      {
        index: 0,
        status: "done",
        source_text: "Hello",
        translated_text: "你好",
        error_code: null,
      },
      {
        index: 1,
        status: "pending",
        source_text: "World",
        translated_text: null,
        error_code: null,
      },
    ];
    mockedSegments.mockResolvedValue(views);

    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(snap({ revision: 2, state: "running", done: 1, progress: 33 }));
    await flush();

    clickByText(container, "复制全部译文");
    await flush();
    expect(mockedCopy).toHaveBeenLastCalledWith("你好");

    clickByText(container, "原文");
    clickByText(container, "复制全部原文");
    await flush();
    expect(mockedCopy).toHaveBeenLastCalledWith("Hello\n\nWorld");

    clickByText(container, "对照");
    clickByText(container, "复制全部对照");
    await flush();
    expect(mockedCopy).toHaveBeenLastCalledWith("你好\nHello\n\nWorld");
  });

  it("清除有进展的任务前弹出确认，确认后丢弃并回到空状态", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue(INFO);
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    emitProgress(snap({ revision: 2, state: "running", done: 1, progress: 33 }));
    await flush();

    clickByText(container, "清除");
    expect(mockedDiscard).not.toHaveBeenCalled();
    expect(container.textContent).toContain("放弃当前文稿的翻译进度？");

    clickByText(container, "放弃翻译");
    await flush();
    expect(mockedDiscard).toHaveBeenCalledWith("job-1");
    expect(container.textContent).toContain("从本机导入文档开始翻译");
  });

  it("失败段展示可读原因而不是原始错误码，全部失败时给出可操作提示", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue(INFO);
    mockedSegments.mockResolvedValue([
      {
        index: 0,
        status: "failed",
        source_text: "Hello",
        translated_text: null,
        error_code: "TIMEOUT",
      },
    ]);
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    emitProgress(
      snap({ revision: 2, state: "failed", done: 0, failed: 3, progress: 0 })
    );
    await flush();

    expect(container.textContent).toContain("此段翻译失败：翻译超时，请重试");
    expect(container.textContent).not.toContain("（TIMEOUT）");
    expect(container.textContent).toContain("所有段落都未翻译成功");
    expect(container.textContent).toContain("重试失败段");
  });

  it("导入失败展示后端给出的具体原因，而不是笼统的配置错误", async () => {
    mockedPick.mockResolvedValue("C:/docs/scan.pdf");
    mockedImport.mockRejectedValue({
      code: "DOCUMENT_IMPORT_FAILED",
      message: "这是扫描版 PDF，没有可编辑的文字内容；图片中的文字暂不支持识别",
    });
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    expect(container.textContent).toContain("图片中的文字暂不支持识别");
    expect(container.textContent).not.toContain("配置错误");
  });

  it("PDF 文本型文档明确展示页面版式保留边界并按原扩展名导出", async () => {
    mockedPick.mockResolvedValue("C:/docs/paper.pdf");
    mockedImport.mockResolvedValue({
      ...INFO,
      job_id: "job-pdf",
      file_name: "paper.pdf",
      format: "pdf",
      page_count: 8,
      total_segments: 12,
      translatable_segments: 12,
      export_extension: "pdf",
      structure_preservation: "partial",
    });
    mockedExport.mockResolvedValue("C:/docs/paper-译文.pdf");
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    expect(container.textContent).toContain(
      "译文放在原位置，较长时自动缩小字号；个别文字仍可能超出页面，导出后请核对。"
    );
    expect(container.textContent).toContain("导出 PDF");
    expect(container.textContent).not.toContain("Tagged PDF");
    expect(container.textContent).toContain("8 页");

    emitProgress(
      snap({
        job_id: "job-pdf",
        revision: 2,
        state: "completed",
        total: 12,
        translatable: 12,
        done: 12,
        progress: 100,
      })
    );
    await flush();
    clickByText(container, "导出 PDF");
    await flush();
    expect(mockedExport).toHaveBeenCalledWith("job-pdf", "paper-译文.pdf");
  });

  it("导出失败展示后端给出的具体原因（如磁盘空间不足），而不是笼统兜底文案", async () => {
    mockedPick.mockResolvedValue("C:/docs/paper.pdf");
    mockedImport.mockResolvedValue({
      ...INFO,
      job_id: "job-export-fail",
      file_name: "paper.pdf",
      format: "pdf",
      page_count: 2,
      total_segments: 3,
      translatable_segments: 3,
      export_extension: "pdf",
      structure_preservation: "partial",
    });
    mockedExport.mockRejectedValue({
      code: "DOCUMENT_EXPORT_FAILED",
      message: "无法写入导出文件：磁盘空间不足，请清理磁盘空间后重试",
    });
    // ToastManager 挂载在窗口根节点（App.tsx）；测试中一并渲染才能看到 toast。
    act(() => {
      root.render(
        <>
          <ManualTranslateWindow />
          <ToastManager />
        </>
      );
    });
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    emitProgress(
      snap({
        job_id: "job-export-fail",
        revision: 2,
        state: "completed",
        total: 3,
        translatable: 3,
        done: 3,
        progress: 100,
        format: "pdf",
        export_extension: "pdf",
      })
    );
    await flush();
    clickByText(container, "导出 PDF");
    await flush();

    expect(container.textContent).toContain("磁盘空间不足，请清理磁盘空间后重试");
    expect(container.textContent).not.toContain(
      "无法导出文档，请确认原文件未被占用且字体/格式受支持"
    );
  });

  it("纯文本回退格式与版式风险在导出前可见，且跳过段数单独展示", async () => {
    mockedPick.mockResolvedValue("C:/docs/note.txt");
    mockedImport.mockResolvedValue({
      ...INFO,
      job_id: "job-txt",
      file_name: "note.txt",
      format: "txt",
      export_extension: "txt",
      structure_preservation: "text_only",
      supports_same_format_export: false,
      lossy: true,
      warnings: [
        {
          code: "plain_text_only",
          message: "仅导出纯文本（.TXT），不保留原版式",
        },
      ],
    });
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    expect(container.textContent).toContain("纯文本 · 导出 TXT");
    expect(container.textContent).toContain("仅导出文字内容，不含字体、颜色与原版式。");
    expect(container.textContent).not.toContain("仅纯文本");
    expect(container.textContent).not.toContain("输出 TXT");
    expect(container.textContent).toContain("原文与导出说明");
    expect(container.textContent).not.toContain("已知版式风险");
    expect(container.textContent).toContain("导出 TXT");

    emitProgress(
      snap({
        job_id: "job-txt",
        revision: 2,
        state: "running",
        total: 5,
        translatable: 4,
        done: 1,
        progress: 25,
      })
    );
    await flush();
    expect(container.textContent).toContain("1 段跳过");
  });

  it("RTF 文档展示结构保留导出而非纯文本回退", async () => {
    mockedPick.mockResolvedValue("C:/docs/note.rtf");
    mockedImport.mockResolvedValue({
      ...INFO,
      job_id: "job-rtf",
      file_name: "note.rtf",
      format: "rtf",
      export_extension: "rtf",
      structure_preservation: "structure_preserved",
      supports_same_format_export: true,
      lossy: false,
      warnings: [
        {
          code: "rtf_reflow",
          message: "保留 RTF 字体、样式、表格与分页控制；译文长度变化可能引起换行与分页变化",
        },
      ],
    });
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    expect(container.textContent).toContain("保留格式与排版");
    expect(container.textContent).toContain(
      "保留字体、样式和排版结构；译文变长时换行或分页可能略有变化，文本框内的长文字可能超出边框。"
    );
    expect(container.textContent).toContain("导出 RTF");
    expect(container.textContent).not.toContain("仅纯文本");
    expect(container.textContent).not.toContain("纯文本 · 导出");
  });

  it("拖放文件：悬停显示落点提示，松开即导入并切到文稿模式", async () => {
    mockedImport.mockResolvedValue(INFO);
    render();
    await flush();
    expect(dragHandlers.length).toBeGreaterThan(0);
    const onDrag = dragHandlers[dragHandlers.length - 1];

    act(() => {
      onDrag({
        payload: { type: "enter", paths: ["C:/docs/a.txt"], position: { x: 0, y: 0 } },
      });
    });
    expect(container.textContent).toContain("松开以导入文档");

    act(() => {
      onDrag({
        payload: { type: "drop", paths: ["C:/docs/a.txt"], position: { x: 0, y: 0 } },
      });
    });
    await flush();

    expect(mockedImport).toHaveBeenCalledWith("C:/docs/a.txt", "zh", undefined);
    expect(container.textContent).toContain("report.docx");
    expect(container.querySelector("#workspace-mode-tab-document")!.getAttribute("aria-selected")).toBe("true");
  });

  it("展示主力源、备用源降级、本地缓存回退分布与单段来源提示", async () => {
    mockedPick.mockResolvedValue("C:/docs/mixed.docx");
    mockedImport.mockResolvedValue(INFO);
    mockedSegments.mockResolvedValue([
      {
        index: 0,
        status: "done",
        source_text: "One",
        translated_text: "一",
        error_code: null,
        provider: "deepl",
      },
      {
        index: 1,
        status: "done",
        source_text: "Two",
        translated_text: "二",
        error_code: null,
        provider: "google",
      },
      {
        index: 2,
        status: "done",
        source_text: "Three",
        translated_text: "三",
        error_code: null,
        provider: "cache",
      },
    ]);

    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    emitProgress(
      snap({
        revision: 2,
        state: "completed",
        done: 3,
        progress: 100,
        primary_provider: "deepl",
        providers: [
          { provider: "deepl", count: 1 },
          { provider: "google", count: 1 },
          { provider: "cache", count: 1 },
        ],
      })
    );
    await flush();

    const summaryBox = container.querySelector('[aria-label="翻译来源分布"]')!;
    expect(summaryBox).not.toBeNull();
    expect(summaryBox.textContent).not.toContain("主力源");
    expect(summaryBox.textContent).toContain("自动切换备选翻译源 1 段");
    expect(summaryBox.textContent).toContain("Google 1");
    expect(summaryBox.textContent).toContain("使用此前翻译结果 1 段");
    expect(summaryBox.textContent).toContain("之前保存的翻译结果");

    const articles = container.querySelectorAll("#workspace-view-panel article");
    expect(articles[0].textContent).not.toContain("备用源");
    expect(articles[1].textContent).toContain("备用源 · Google");
    expect(articles[2].textContent).toContain("本地缓存回退");
  });

  it("分组超过一个时显示组进度与预计请求量，并聚合展示失败原因", async () => {
    mockedPick.mockResolvedValue("C:/docs/huge.docx");
    mockedImport.mockResolvedValue({
      ...INFO,
      total_segments: 30_000,
      translatable_segments: 29_950,
    });
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    emitProgress(
      snap({
        revision: 2,
        state: "running",
        total: 30_000,
        translatable: 29_950,
        done: 4_200,
        failed: 12,
        progress: 14,
        group_index: 3,
        group_count: 15,
        group_size: 2_000,
        group_processed: 212,
        group_progress: 10,
        primary_provider: "tencent",
        error_reasons: [
          { code: "RATE_LIMIT", count: 9 },
          { code: "TIMEOUT", count: 3 },
        ],
      })
    );
    await flush();

    expect(container.textContent).toContain("第 3 / 15 组");
    expect(container.textContent).toContain("本组 212 / 2,000 段已处理");
    expect(container.textContent).toContain("请求过于频繁，请稍后再试（9 段）");
    expect(container.textContent).toContain("翻译超时，请重试（3 段）");

    // ALL_PROVIDERS_FAILED 在文稿里停在终态不会自动续跑，提示手动「重试失败段」
    emitProgress(
      snap({
        revision: 3,
        state: "partial",
        failed: 2,
        error_reasons: [{ code: "ALL_PROVIDERS_FAILED", count: 2 }],
      })
    );
    await flush();
    expect(container.textContent).toContain(
      "暂时无法连接翻译服务，网络恢复后请点击「重试失败段」（2 段）"
    );
    expect(container.textContent).not.toContain("恢复网络后会自动继续工作");

    // 回到待开始（尚未发送）：提示请求规模与可暂停/取消
    emitProgress(
      snap({
        revision: 4,
        state: "pending",
        total: 30_000,
        translatable: 29_950,
        done: 0,
        failed: 0,
        progress: 0,
        group_index: 1,
        group_count: 15,
        group_size: 2_000,
        group_processed: 0,
        group_progress: 0,
      })
    );
    await flush();
    expect(container.textContent).toContain("将按 15 组依次翻译");
    expect(container.textContent).toContain("每组最多 2,000 段");
  });

  it("全部由默认翻译源完成时不展示来源统计框，导入与任务快照的同 code 告警只保留一条", async () => {
    mockedPick.mockResolvedValue("C:/docs/clean.docx");
    mockedImport.mockResolvedValue({
      ...INFO,
      warnings: [{ code: "docx_fields_preserved", message: "页码等自动更新的编号保持原样" }],
    });
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    emitProgress(
      snap({
        revision: 2,
        state: "completed",
        done: 3,
        progress: 100,
        primary_provider: "deepl",
        providers: [{ provider: "deepl", count: 3 }],
        warnings: [
          { code: "docx_fields_preserved", message: "页码等自动更新的编号保持原样（3 处）" },
        ],
      })
    );
    await flush();

    expect(container.querySelector('[aria-label="翻译来源分布"]')).toBeNull();
    expect(container.textContent).not.toContain("主力源");
    const items = Array.from(container.querySelectorAll("li")).filter((li) =>
      li.textContent?.includes("页码等自动更新的编号保持原样")
    );
    expect(items).toHaveLength(1);
    expect(items[0].textContent).toContain("（3 处）");
  });

  it("每份文件固定发出的通用版式重排提示不再与徽标下的版式说明重复展示", async () => {
    mockedPick.mockResolvedValue("C:/docs/note.rtf");
    mockedImport.mockResolvedValue({
      ...INFO,
      file_name: "note.rtf",
      format: "rtf",
      export_extension: "rtf",
      structure_preservation: "structure_preserved",
      warnings: [{ code: "rtf_reflow", message: "保留 RTF 字体、样式、表格与分页控制" }],
    });
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();

    expect(container.textContent).toContain("保留格式与排版 · 导出 RTF");
    expect(container.textContent).toContain("译文变长时换行或分页可能略有变化");
    expect(container.textContent).not.toContain("原文与导出说明");
  });

  it("页签 aria-controls 不悬空，窗口提供 h1 主标题与说明小节 h2 标题层级", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue({
      ...INFO,
      warnings: [{ code: "docx_fields_preserved", message: "页码等自动更新的编号保持原样（2 处）" }],
    });
    render();

    expect(container.querySelector("h1")?.textContent).toBe("翻译工作区");
    const assertControlsResolve = () => {
      const tabs = Array.from(container.querySelectorAll<HTMLElement>('[role="tab"]'));
      expect(tabs.length).toBeGreaterThan(0);
      for (const tab of tabs) {
        const targetId = tab.getAttribute("aria-controls");
        if (!targetId) continue;
        expect(
          document.getElementById(targetId),
          `aria-controls="${targetId}" 必须指向 DOM 中真实存在的元素`
        ).not.toBeNull();
      }
      const selectedModeTab = container.querySelector(
        '[aria-label="翻译模式"] [role="tab"][aria-selected="true"]'
      )!;
      expect(selectedModeTab.getAttribute("aria-controls")).toBeTruthy();
    };

    assertControlsResolve();
    openDocumentTab();
    assertControlsResolve();

    clickByText(container, "选择文件…");
    await flush();
    assertControlsResolve();

    const heading = Array.from(container.querySelectorAll("h2")).find(
      (h) => h.textContent?.trim() === "原文与导出说明"
    );
    expect(heading, "原文与导出说明应为 h2 小节标题").toBeTruthy();
    expect(container.querySelector('[aria-label="翻译来源分布"]')).toBeNull();
  });

  it("文稿尚无分段时保留阅读方式页签骨架并给出方向明确的占位说明", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue(INFO);
    mockedSegments.mockResolvedValue([]);
    render();
    openDocumentTab();

    // 未导入任务时不显示文稿阅读工具条
    expect(container.querySelector('[aria-label="阅读方式"]')).toBeNull();

    clickByText(container, "选择文件…");
    await flush();

    const tablist = container.querySelector('[aria-label="阅读方式"]') as HTMLElement;
    expect(tablist, "待开始态也应保留阅读方式页签骨架").not.toBeNull();
    const viewPanel = container.querySelector("#workspace-view-panel") as HTMLElement;
    expect(viewPanel).not.toBeNull();
    expect(viewPanel.getAttribute("role")).toBe("tabpanel");
    expect(viewPanel.closest(".sticky")).toBeNull();
    for (const tab of Array.from(tablist.querySelectorAll<HTMLElement>('[role="tab"]'))) {
      expect(document.getElementById(tab.getAttribute("aria-controls")!)).toBe(viewPanel);
    }

    // pending 且 0 段：指引去点「开始翻译」；复制全部译文禁用
    expect(viewPanel.textContent).toContain("点上方「开始翻译」，译文会按段落显示在这里。");
    const copyBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "复制全部译文"
    ) as HTMLButtonElement;
    expect(copyBtn.disabled).toBe(true);

    // 运行中但仍未产出首个分段：告知译文将陆续出现，而非保持待开始的措辞
    emitProgress(snap({ revision: 2, state: "running", done: 0, progress: 0 }));
    await flush();
    expect(viewPanel.textContent).toContain("译文会按段落陆续显示在这里。");
    expect(viewPanel.textContent).not.toContain("点上方「开始翻译」");

    // 原文视图下占位措辞跟随当前阅读方式
    clickByText(container, "原文");
    expect(container.querySelector("#workspace-view-panel")!.textContent).toContain(
      "文稿分段会陆续显示在这里。"
    );
  });

  it("暂停说明与字符单位文案与实际按钮名称及上限口径一致", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue(INFO);
    render();
    expect(container.querySelector("#workspace-no-history-hint")!.textContent).toContain(
      "超过 5000 字符的分段翻译本身就不会写入历史。"
    );

    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    expect(container.textContent).toContain("共 1,234 字符");

    emitProgress(snap({ revision: 2, state: "paused", done: 1, progress: 25 }));
    await flush();
    expect(container.textContent).toContain("点「继续翻译」将从下一段接着翻译");
    expect(container.textContent).not.toContain("点「继续」将");
  });

  it("语言标签、字符计数与文稿进度元信息使用 12px 字号（11px 只留给胶囊徽标）", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue(INFO);
    render();

    const sourceLabel = container.querySelector('label[for="workspace-source-lang"]')!;
    const targetLabel = container.querySelector('label[for="workspace-target-lang"]')!;
    const charCount = container.querySelector("#workspace-char-count")!;
    for (const el of [sourceLabel, targetLabel, charCount]) {
      expect(el.className).toContain("text-[12px]");
      expect(el.className).not.toContain("text-[11px]");
    }

    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(
      snap({
        revision: 2,
        state: "paused",
        done: 1,
        failed: 1,
        progress: 25,
        group_count: 3,
        group_size: 2,
        group_processed: 1,
      })
    );
    await flush();

    const progressRow = container.querySelector('[role="progressbar"]')!.parentElement!;
    expect(progressRow.className).toContain("text-[12px]");
    expect(progressRow.className).not.toContain("text-[11px]");

    const groupLine = Array.from(container.querySelectorAll("p")).find((p) =>
      p.textContent?.includes("第 1 / 3 组")
    )!;
    expect(groupLine.className).toContain("text-[12px]");
    expect(groupLine.className).not.toContain("text-[11px]");

    const totalSegSpan = Array.from(container.querySelectorAll("span")).find(
      (s) => s.textContent?.trim() === "共 4 段"
    )!;
    expect(totalSegSpan.className).toContain("text-[12px]");
    expect(totalSegSpan.className).not.toContain("text-[11px]");
  });

  it("分段卡片上的失败原因说明使用 12px 字号而非 11px", async () => {
    mockedPick.mockResolvedValue("C:/docs/report.docx");
    mockedImport.mockResolvedValue(INFO);
    mockedSegments.mockResolvedValue([
      {
        index: 0,
        status: "failed",
        source_text: "Hello",
        translated_text: null,
        error_code: "ALL_PROVIDERS_FAILED",
      },
    ]);
    render();
    openDocumentTab();
    clickByText(container, "选择文件…");
    await flush();
    emitProgress(
      snap({
        revision: 2,
        state: "partial",
        done: 0,
        failed: 1,
        progress: 25,
        error_reasons: [{ code: "ALL_PROVIDERS_FAILED", count: 1 }],
      })
    );
    await flush();

    const failP = Array.from(container.querySelectorAll("#workspace-view-panel p")).find((p) =>
      p.textContent?.startsWith("此段翻译失败：")
    );
    expect(failP).toBeTruthy();
    expect(failP!.className).toContain("text-[12px]");
    expect(failP!.className).not.toContain("text-[11px]");
  });
});
