import { describe, expect, it } from "vitest";
import {
  segmentSourceBadge,
  documentErrorMessage,
  summarizeErrorReasons,
  summarizeSegmentSources,
} from "@/lib/documentSourceSummary";

describe("documentSourceSummary", () => {
  it("区分主力源、备用源降级、本地缓存回退与无需翻译", () => {
    const s = summarizeSegmentSources(
      [
        { provider: "deepl", count: 100 },
        { provider: "tencent", count: 20 },
        { provider: "google", count: 5 },
        { provider: "cache", count: 8 },
        { provider: "none", count: 3 },
      ],
      "deepl"
    );
    expect(s.primaryCount).toBe(100);
    expect(s.primaryLabel).toBe("DeepL");
    expect(s.fallbackCount).toBe(25);
    expect(s.fallbackSources).toEqual([
      { label: "腾讯", count: 20 },
      { label: "Google", count: 5 },
    ]);
    expect(s.cacheCount).toBe(8);
    expect(s.noneCount).toBe(3);
  });

  it("未知主力源时把在线翻译源都归为已完成主力，不虚报降级", () => {
    const s = summarizeSegmentSources(
      [
        { provider: "deepl", count: 10 },
        { provider: "cache", count: 2 },
      ],
      null
    );
    expect(s.primaryCount).toBe(10);
    expect(s.primaryLabel).toBeNull();
    expect(s.fallbackCount).toBe(0);
    expect(s.cacheCount).toBe(2);
  });

  it("只为降级备用源和缓存回退段生成徽标", () => {
    expect(
      segmentSourceBadge({ status: "done", provider: "google" }, "deepl")
    ).toEqual({ text: "备用源 · Google", tone: "fallback" });
    expect(
      segmentSourceBadge({ status: "done", provider: "cache" }, "deepl")
    ).toEqual({ text: "本地缓存回退", tone: "cache" });
    expect(
      segmentSourceBadge({ status: "done", provider: "deepl" }, "deepl")
    ).toBeNull();
    expect(
      segmentSourceBadge({ status: "done", provider: "none" }, "deepl")
    ).toBeNull();
    expect(
      segmentSourceBadge({ status: "failed", provider: "google" }, "deepl")
    ).toBeNull();
  });

  it("失败原因聚合按段数降序并映射为用户文案", () => {
    const items = summarizeErrorReasons([
      { code: "TIMEOUT", count: 3 },
      { code: "RATE_LIMIT", count: 7 },
      { code: "UNKNOWN_CODE_X", count: 0 },
    ]);
    expect(items.map((i) => i.count)).toEqual([7, 3]);
    expect(items[0].label).toBe("请求过于频繁，请稍后再试");
    expect(items[1].label).toBe("翻译超时，请重试");
  });

  it("文稿场景的全源失败提示引导手动重试而非等待自动继续", () => {
    const items = summarizeErrorReasons([{ code: "ALL_PROVIDERS_FAILED", count: 4 }]);
    expect(items[0].label).toBe("暂时无法连接翻译服务，网络恢复后请点击「重试失败段」");
    expect(documentErrorMessage("ALL_PROVIDERS_FAILED")).toBe(
      "暂时无法连接翻译服务，网络恢复后请点击「重试失败段」"
    );
    expect(documentErrorMessage("RATE_LIMIT")).toBe("请求过于频繁，请稍后再试");
    expect(documentErrorMessage("UNKNOWN_CODE_X")).toBe("翻译失败，请重试");
  });
});
