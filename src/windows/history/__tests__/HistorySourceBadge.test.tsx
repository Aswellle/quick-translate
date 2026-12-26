// src/windows/history/__tests__/HistorySourceBadge.test.tsx
// 历史列表元信息行必须区分记录来源（record.source）：
// 筛选栏已有「全部来源 / 手动 / 剪贴板」，若列表本身不显示来源，
// 用户在「全部来源」下无法分辨一条记录是手动翻译还是剪贴板自动翻译。

// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRoot, type Root } from "react-dom/client";
import { act } from "react";

vi.mock("@/lib/commands", () => ({
  deleteHistoryRecord: vi.fn(async () => undefined),
  toggleStarRecord: vi.fn(async () => true),
}));

import { HistoryList } from "../HistoryList";
import { useHistoryStore } from "@/stores/historyStore";
import type { TranslationRecord } from "@/lib/commands";

function rec(over: Partial<TranslationRecord>): TranslationRecord {
  return {
    id: "r-1",
    source_text: "hello",
    translated_text: "你好",
    source_lang: "en",
    target_lang: "zh",
    provider: "google",
    created_at: Date.now(),
    duration_ms: 120,
    is_starred: false,
    source: "manual",
    ...over,
  };
}

describe("HistoryList 来源徽标", () => {
  let container: HTMLElement;
  let root: Root;

  beforeEach(() => {
    useHistoryStore.setState({ expandedId: null } as never);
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

  it("manual 记录显示「手动」徽标，clipboard 记录显示「剪贴板」徽标", () => {
    act(() => {
      root.render(
        <HistoryList
          records={[
            rec({ id: "m1", source: "manual", translated_text: "手动译文" }),
            rec({ id: "c1", source: "clipboard", translated_text: "剪贴板译文" }),
          ]}
          searchQuery=""
        />
      );
    });
    const cards = Array.from(container.querySelectorAll("button")).filter((b) =>
      (b.textContent ?? "").includes("Google")
    );
    expect(cards.length).toBe(2);
    expect(cards[0].textContent).toContain("手动");
    expect(cards[0].textContent).not.toContain("剪贴板");
    expect(cards[1].textContent).toContain("剪贴板");
  });
});
