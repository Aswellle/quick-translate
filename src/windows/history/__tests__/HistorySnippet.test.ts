// src/windows/history/__tests__/HistorySnippet.test.ts
// 命中感知截断契约：长文本搜索结果里，高亮命中词必须落在折叠视图的
// 可见区开头，不被单行 truncate / 两行 line-clamp 裁掉。

import { describe, expect, it } from "vitest";
import { truncateAround } from "../HistoryList";

describe("truncateAround", () => {
  it("无搜索词时取前 len 字并加省略号", () => {
    const text = "a".repeat(200);
    const out = truncateAround(text, "", 110);
    expect(out).toBe("a".repeat(110) + "…");
  });

  it("命中出现在长文本后部时，高亮词贴近窗口开头且完整保留", () => {
    const query = "季度报告";
    const text = "前".repeat(300) + query + "后".repeat(300);
    const out = truncateAround(text, query, 110);
    const idx = out.indexOf(query);
    expect(idx).toBeGreaterThanOrEqual(0);
    // 开头只留一个省略号 + 12 字上下文，命中词落在单行可见区
    expect(idx).toBeLessThanOrEqual(1 + 12);
    expect(out.startsWith("…")).toBe(true);
    expect(out.endsWith("…")).toBe(true);
  });

  it("搜索词本身很长时也不会被窗口末尾截断", () => {
    const query = "x".repeat(90);
    const text = "前".repeat(200) + query + "后".repeat(200);
    const out = truncateAround(text, query, 110);
    expect(out).toContain(query);
  });

  it("大小写不敏感匹配", () => {
    const text = "a".repeat(200) + "QuickTranslate" + "b".repeat(200);
    const out = truncateAround(text, "quicktranslate", 110);
    expect(out.toLowerCase()).toContain("quicktranslate");
  });
});
