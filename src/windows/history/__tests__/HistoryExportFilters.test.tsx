// src/windows/history/__tests__/HistoryExportFilters.test.tsx
// 历史导出契约：确认框写多少条，导出的就是多少条（当前搜索/筛选/收藏下
// 的全部匹配记录，不受分页截断），绝不把筛选后的数字导成全库内容。

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

vi.mock("@/lib/commands", () => ({
  queryHistory: vi.fn(async () => []),
  countHistory: vi.fn(async () => 0),
  clearHistory: vi.fn(async () => {}),
  exportHistory: vi.fn(async () => "[]"),
  exportHistoryToFile: vi.fn(async () => "D:/exports/out.json"),
  deleteHistoryRecord: vi.fn(async () => {}),
  toggleStarRecord: vi.fn(async () => true),
  getHistoryFilterOptions: vi.fn(async () => ({
    language_pairs: ["en→zh", "ja→zh"],
    providers: ["deepl", "google"],
  })),
  getConfig: vi.fn(async () => ({ export_dir: "D:/exports" })),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

import { HistoryWindow } from "../HistoryWindow";
import { exportHistory, exportHistoryToFile, countHistory, queryHistory } from "@/lib/commands";
import { useHistoryStore } from "@/stores/historyStore";

const mockedExport = vi.mocked(exportHistory);
const mockedWrite = vi.mocked(exportHistoryToFile);
const mockedCount = vi.mocked(countHistory);

async function flush() {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
}

function record(id: string, text: string) {
  return {
    id,
    source_text: text,
    translated_text: `[译]${text}`,
    source_lang: "en",
    target_lang: "zh",
    provider: "google",
    created_at: 1700000000000,
    duration_ms: 10,
    is_starred: false,
    source: "clipboard" as const,
  };
}

describe("HistoryWindow 导出按当前筛选范围执行", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(async () => {
    vi.clearAllMocks();
    mockedExport.mockResolvedValue("[]");
    useHistoryStore.setState({
      records: [],
      total: 0,
      isLoading: false,
      searchQuery: "",
      page: 0,
      pageSize: 50,
      starredOnly: false,
      sourceFilter: null,
      languagePairFilter: null,
      providerFilter: null,
      expandedId: null,
    });
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  async function openExportAndConfirm() {
    const exportBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "导出"
    ) as HTMLButtonElement;
    expect(exportBtn).toBeTruthy();
    await act(async () => {
      exportBtn.click();
      await Promise.resolve();
    });
    await flush();

    const dialog = document.body.querySelector('[role="dialog"][aria-label="导出翻译历史"]')!;
    expect(dialog).toBeTruthy();
    const confirm = Array.from(dialog.querySelectorAll("button")).find(
      (b) => b.textContent?.trim() === "开始导出"
    ) as HTMLButtonElement;
    await act(async () => {
      confirm.click();
      await Promise.resolve();
    });
    await flush();
    return dialog.textContent ?? "";
  }

  it("无筛选时导出全部，确认框写明「全部 N 条」", async () => {
    vi.mocked(queryHistory).mockResolvedValueOnce([record("r1", "a"), record("r2", "b")]);
    mockedCount.mockResolvedValueOnce(2);
    useHistoryStore.setState({ records: [record("r1", "a"), record("r2", "b")], total: 2 });
    await act(async () => {
      root.render(<HistoryWindow />);
    });
    await flush();

    const dialogText = await openExportAndConfirm();
    expect(dialogText).toContain("将导出全部 2 条记录");
    expect(mockedExport).toHaveBeenCalledWith(undefined);
  });

  it("搜索 + 来源筛选激活时把筛选条件传给 exportHistory，确认框说明导出匹配范围", async () => {
    vi.mocked(queryHistory).mockResolvedValueOnce([record("r1", "knowledge mountain")]);
    mockedCount.mockResolvedValueOnce(1);
    useHistoryStore.setState({
      records: [record("r1", "knowledge mountain")],
      total: 1,
      searchQuery: "knowledge",
      sourceFilter: "clipboard",
      page: 2, // 第 3 页也绝不能只导当前页
    });
    await act(async () => {
      root.render(<HistoryWindow />);
    });
    await flush();

    const dialogText = await openExportAndConfirm();
    expect(dialogText).toContain("将导出当前筛选匹配的 1 条记录");
    expect(mockedExport).toHaveBeenCalledWith({
      search: "knowledge",
      starred_only: undefined,
      source_type: "clipboard",
      language_pair: undefined,
      provider: undefined,
    });
  });

  it("JSON 导出写入后端落盘的正是 exportHistory 返回的筛选结果", async () => {
    const filteredJson = JSON.stringify([record("r1", "only-one")]);
    mockedExport.mockResolvedValueOnce(filteredJson);
    vi.mocked(queryHistory).mockResolvedValueOnce([record("r1", "only-one")]);
    mockedCount.mockResolvedValueOnce(1);
    useHistoryStore.setState({
      records: [record("r1", "only-one")],
      total: 1,
      starredOnly: true,
      searchQuery: "",
      sourceFilter: null,
      page: 0,
    });
    await act(async () => {
      root.render(<HistoryWindow />);
    });
    await flush();

    // 切换导出格式到 JSON
    const jsonFmt = Array.from(container.querySelectorAll('button[aria-pressed]')).find(
      (b) => b.textContent?.trim() === "JSON"
    ) as HTMLButtonElement;
    await act(async () => {
      jsonFmt.click();
    });

    await openExportAndConfirm();
    expect(mockedExport).toHaveBeenCalledWith(
      expect.objectContaining({ starred_only: true })
    );
    expect(mockedWrite).toHaveBeenCalledWith(expect.stringMatching(/\.json$/), filteredJson);
  });
});
