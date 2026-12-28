// src/windows/history/__tests__/HistoryEmptyState.test.tsx
// 历史空态可操作性契约：
// - 来源/语言对/翻译源筛选无结果时，空态必须给出可直接点击的「清除筛选」按钮
//   （与提示文案里说的「点『清除筛选』」一致）；
// - 搜索 + 筛选叠加无结果时提供「清除全部条件」，一次清掉搜索、收藏与三维筛选。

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
    language_pairs: ["en→zh"],
    providers: ["google"],
  })),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

import { HistoryWindow } from "../HistoryWindow";
import { useHistoryStore } from "@/stores/historyStore";

async function flush() {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
}

function findButton(container: HTMLElement, label: string): HTMLButtonElement | undefined {
  return Array.from(container.querySelectorAll("button")).find(
    (b) => (b.textContent ?? "").trim() === label
  );
}

describe("HistoryWindow 空态清除按钮", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(async () => {
    vi.clearAllMocks();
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
    await act(async () => {
      root.render(<HistoryWindow />);
    });
    await flush();
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  it("仅筛选无结果：空态文案提示的「清除筛选」按钮真实存在，点击清空三维筛选", async () => {
    const selects = container.querySelectorAll("select");
    act(() => {
      (selects[0] as HTMLSelectElement).value = "clipboard";
      selects[0].dispatchEvent(new Event("change", { bubbles: true }));
    });
    await flush();

    expect(container.textContent).toContain("没有符合当前条件的记录");
    expect(container.textContent).toContain("或点「清除筛选」");
    // 空态按钮位于历史列表滚动区外层的 relative 容器内
    const listRegion = container.querySelector(".flex-1.overflow-hidden.relative")!;
    const clearBtn = Array.from(listRegion.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "清除筛选"
    ) as HTMLButtonElement | undefined;
    expect(clearBtn).toBeTruthy();

    await act(async () => {
      clearBtn!.click();
    });
    await flush();
    expect(useHistoryStore.getState().sourceFilter).toBeNull();
    expect(container.textContent).toContain("暂无翻译历史");
  });

  it("搜索 + 筛选同时激活：显示「清除全部条件」并一并归零", async () => {
    act(() => {
      useHistoryStore.setState({
        searchQuery: "knowledge",
        sourceFilter: "manual",
        starredOnly: true,
      });
    });
    await flush();

    expect(container.textContent).toContain("没有找到包含「knowledge」的记录");
    const listRegion = container.querySelector(".flex-1.overflow-hidden.relative")!;
    const clearBtn = Array.from(listRegion.querySelectorAll("button")).find(
      (b) => (b.textContent ?? "").trim() === "清除全部条件"
    ) as HTMLButtonElement | undefined;
    expect(clearBtn).toBeTruthy();

    await act(async () => {
      clearBtn!.click();
    });
    await flush();
    const st = useHistoryStore.getState();
    expect(st.searchQuery).toBe("");
    expect(st.sourceFilter).toBeNull();
    expect(st.starredOnly).toBe(false);
    expect(findButton(container, "清除全部条件")).toBeUndefined();
  });
});
