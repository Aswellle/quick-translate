// src/windows/history/__tests__/HistoryFilterSync.test.tsx
// 历史窗口筛选联动集成测试：
// - 切换来源类型 / 语言对 / 翻译源筛选 → store 回到第一页 → 触发 loadHistory，
//   queryHistory 与 countHistory 收到完全一致的过滤条件（否则分页总数与列表对不上）；
// - 文稿翻译绝不写历史（后端保证），来源筛选的 manual 桶只对应手动文本翻译记录。

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

vi.mock("@/lib/commands", () => ({
  queryHistory: vi.fn(async () => []),
  countHistory: vi.fn(async () => 0),
  clearHistory: vi.fn(async () => {}),
  exportHistory: vi.fn(async () => "[]"),
  exportHistoryToFile: vi.fn(async () => null),
  deleteHistoryRecord: vi.fn(async () => {}),
  toggleStarRecord: vi.fn(async () => true),
  getHistoryFilterOptions: vi.fn(async () => ({
    language_pairs: ["en→zh", "ja→zh"],
    providers: ["deepl", "google"],
  })),
}));

const listeners = new Map<string, (e: unknown) => void>();
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (event: string, cb: (e: unknown) => void) => {
    listeners.set(event, cb);
    return () => {};
  }),
}));

import { HistoryWindow } from "../HistoryWindow";
import { countHistory, queryHistory } from "@/lib/commands";
import { useHistoryStore } from "@/stores/historyStore";

async function flush() {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
}

describe("HistoryWindow 筛选条件与查询/计数一致性", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(async () => {
    listeners.clear();
    vi.clearAllMocks();
    vi.mocked(queryHistory).mockResolvedValue([]);
    vi.mocked(countHistory).mockResolvedValue(0);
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
    act(() => {
      root.render(<HistoryWindow />);
    });
    await flush();
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  it("切换来源/语言对/翻译源筛选后 queryHistory 与 countHistory 收到一致的参数", async () => {
    // 先看 FilterBar 实际 select 顺序（source, languagePair, provider）
    const selects = container.querySelectorAll("select");
    expect(selects.length).toBeGreaterThanOrEqual(3);

    // 来源筛选选 manual
    const sourceValues = Array.from(selects[0].querySelectorAll("option")).map((o) => o.value);
    const manualValue = sourceValues.find((v) => v === "manual") ?? "manual";
    act(() => {
      selects[0].value = manualValue;
      selects[0].dispatchEvent(new Event("change", { bubbles: true }));
    });
    await flush();

    // 语言对选 en→zh，翻译源选 google
    act(() => {
      selects[1].value = "en→zh";
      selects[1].dispatchEvent(new Event("change", { bubbles: true }));
    });
    await flush();
    act(() => {
      selects[2].value = "google";
      selects[2].dispatchEvent(new Event("change", { bubbles: true }));
    });
    await flush();

    const q = vi.mocked(queryHistory).mock.calls[vi.mocked(queryHistory).mock.calls.length - 1]?.[0];
    const c = vi.mocked(countHistory).mock.calls[vi.mocked(countHistory).mock.calls.length - 1];
    expect(q).toBeTruthy();
    expect(c).toBeTruthy();
    expect(q!.source_type).toBe("manual");
    expect(q!.language_pair).toBe("en→zh");
    expect(q!.provider).toBe("google");
    expect(q!.offset).toBe(0);
    // countHistory(search, starredOnly, sourceType, languagePair, provider)
    expect(c!).toEqual([undefined, undefined, "manual", "en→zh", "google"]);
  });
});
