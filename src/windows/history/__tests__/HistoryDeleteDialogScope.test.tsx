// src/windows/history/__tests__/HistoryDeleteDialogScope.test.tsx
// 单条删除确认框的遮罩范围契约：与「清空所有历史」一致，挂在窗口根层级、
// 覆盖标题栏与搜索/筛选栏（背景 inert），而不是只遮住下方列表滚动区。

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

vi.mock("@/lib/commands", () => ({
  queryHistory: vi.fn(async () => []),
  countHistory: vi.fn(async () => 0),
  clearHistory: vi.fn(async () => {}),
  deleteHistoryRecord: vi.fn(async () => {}),
  exportHistory: vi.fn(async () => "[]"),
  exportHistoryToFile: vi.fn(async () => null),
  toggleStarRecord: vi.fn(async () => true),
  getHistoryFilterOptions: vi.fn(async () => ({ language_pairs: [], providers: [] })),
  getConfig: vi.fn(async () => ({ export_dir: "" })),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => {}),
}));

import { HistoryWindow } from "../HistoryWindow";
import { deleteHistoryRecord, queryHistory } from "@/lib/commands";
import { useHistoryStore } from "@/stores/historyStore";
import type { TranslationRecord } from "@/lib/commands";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const mockedDelete = vi.mocked(deleteHistoryRecord);

function makeRecord(id: string, text: string): TranslationRecord {
  return {
    id,
    source_text: text,
    translated_text: `译文-${text}`,
    source_lang: "en",
    target_lang: "zh",
    provider: "google",
    created_at: 1700000000000,
    duration_ms: 10,
    is_starred: false,
    source: "clipboard",
  };
}

async function flush() {
  await act(async () => {
    await new Promise((r) => setTimeout(r, 0));
  });
}

function findButton(rootEl: ParentNode, label: string): HTMLButtonElement {
  const btn = Array.from(rootEl.querySelectorAll("button")).find(
    (b) => (b.textContent ?? "").trim() === label
  );
  expect(btn, `按钮「${label}」必须存在`).toBeTruthy();
  return btn as HTMLButtonElement;
}

describe("HistoryWindow 单条删除确认框作用域", () => {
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
    vi.mocked(queryHistory).mockResolvedValue([makeRecord("r1", "alpha"), makeRecord("r2", "beta")]);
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

  async function openDeleteForFirst() {
    const cardHeader = container.querySelector<HTMLButtonElement>(
      'button[aria-controls="history-record-panel-r1"]'
    )!;
    if (cardHeader.getAttribute("aria-expanded") !== "true") {
      await act(async () => {
        cardHeader.click();
      });
      await flush();
    }
    await act(async () => {
      findButton(container, "删除").click();
    });
    await flush();
  }

  it("确认框位于窗口根而非列表容器内，全窗背景设 inert；取消不删除、确认才删除", async () => {
    await openDeleteForFirst();

    const dialog = container.querySelector('[role="alertdialog"]')!;
    expect(dialog).toBeTruthy();
    const backdrop = dialog.parentElement as HTMLElement;
    const listRegion = container.querySelector(".flex-1.overflow-hidden.relative")!;
    expect(listRegion.contains(backdrop)).toBe(false);
    expect(backdrop.parentElement).toBe(container.firstElementChild);

    // 标题栏 / 搜索框 / 筛选栏所在容器被 inert 冻结（不再只冻结列表区）
    const searchInput = container.querySelector('input[placeholder="搜索原文或译文…"]')!;
    let searchSection: HTMLElement | null = searchInput as HTMLElement;
    while (searchSection && searchSection.getAttribute("inert") === null) {
      searchSection = searchSection.parentElement;
    }
    expect(searchSection).toBeTruthy();

    // 取消：不调删除接口，焦点归还与 inert 解除
    await act(async () => {
      findButton(dialog, "取消").click();
    });
    await flush();
    expect(mockedDelete).not.toHaveBeenCalled();
    expect(container.querySelector('[role="alertdialog"]')).toBeNull();
    expect(searchInput.closest("[inert]")).toBeNull();

    // 确认：调 deleteHistoryRecord 一次并移除对应记录
    await openDeleteForFirst();
    await act(async () => {
      findButton(container.querySelector('[role="alertdialog"]')!, "确认删除").click();
      await Promise.resolve();
    });
    await flush();
    expect(mockedDelete).toHaveBeenCalledTimes(1);
    expect(mockedDelete).toHaveBeenCalledWith("r1");
    expect(useHistoryStore.getState().records.map((r) => r.id)).toEqual(["r2"]);
  });
});
