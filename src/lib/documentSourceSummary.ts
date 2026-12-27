// src/lib/documentSourceSummary.ts
// 文稿任务的来源分布与单段来源标签：把后端的增量统计映射成用户能直接读懂的归类。
//
// 归类规则（与产品「降级透明」口径一致）：
//   - `cache`          → 本地缓存回退（所有翻译源不可用时的历史译文，不等于最新在线翻译）
//   - `none`           → 无需翻译（原文已是目标语言，原样保留）
//   - 等于主力源 id     → 主力源完成
//   - 其他翻译源 id     → 备用源降级（主力源限流/配额/熔断后自动切换）
// 未提供主力源 id（如任务尚未运行）时，不虚报降级，把真实翻译源完成量全部算作主力源。

import {
  ERROR_MESSAGES,
  PROVIDER_LABELS,
} from "./constants";
import type {
  DocumentErrorReasonCount,
  DocumentProviderCount,
  DocumentSegmentView,
} from "./commands";

export interface SourceSummary {
  /** 主力源完成段数 */
  primaryCount: number;
  /** 主力源标签（primaryProvider 为空时为 null） */
  primaryLabel: string | null;
  /** 降级到备用源的段数合计 */
  fallbackCount: number;
  /** 各备用源明细（按段数降序） */
  fallbackSources: Array<{ label: string; count: number }>;
  /** 本地缓存回退段数 */
  cacheCount: number;
  /** 无需翻译（原文保留）段数 */
  noneCount: number;
}

export function providerLabel(id: string): string {
  return PROVIDER_LABELS[id] ?? id;
}

export function summarizeSegmentSources(
  providers: DocumentProviderCount[] | undefined,
  primaryProvider: string | null | undefined
): SourceSummary {
  const summary: SourceSummary = {
    primaryCount: 0,
    primaryLabel: primaryProvider ? providerLabel(primaryProvider) : null,
    fallbackCount: 0,
    fallbackSources: [],
    cacheCount: 0,
    noneCount: 0,
  };

  for (const item of providers ?? []) {
    if (item.count <= 0) continue;
    if (item.provider === "cache") {
      summary.cacheCount += item.count;
    } else if (item.provider === "none") {
      summary.noneCount += item.count;
    } else if (primaryProvider && item.provider !== primaryProvider) {
      summary.fallbackCount += item.count;
      summary.fallbackSources.push({
        label: providerLabel(item.provider),
        count: item.count,
      });
    } else {
      summary.primaryCount += item.count;
    }
  }

  summary.fallbackSources.sort(
    (a, b) => b.count - a.count || a.label.localeCompare(b.label, "zh-CN")
  );
  return summary;
}

export interface SegmentSourceBadge {
  text: string;
  tone: "fallback" | "cache";
}

/**
 * 单段卡片上的来源提示：只为降级备用源与本地缓存回退显示徽标。
 *
 * 主力源完成的段占绝大多数，若每段都标一次来源会形成视觉噪音；
 * 常态留给正文，只有「偏离预期来源」时才提示用户（有颜色 + 文字双重线索）。
 */
export function segmentSourceBadge(
  seg: Pick<DocumentSegmentView, "status" | "provider">,
  primaryProvider: string | null | undefined
): SegmentSourceBadge | null {
  if (seg.status !== "done" || !seg.provider) return null;
  if (seg.provider === "cache") {
    return { text: "本地缓存回退", tone: "cache" };
  }
  if (seg.provider === "none" || seg.provider === primaryProvider) return null;
  return {
    text: `备用源 · ${providerLabel(seg.provider)}`,
    tone: "fallback",
  };
}

/** 文稿场景的错误提示：文稿失败段停在终态不会自动续跑，不能沿用剪贴板「自动继续工作」的说法。 */
export function documentErrorMessage(code: string): string {
  if (code === "ALL_PROVIDERS_FAILED") {
    return "暂时无法连接翻译服务，网络恢复后请点击「重试失败段」";
  }
  return ERROR_MESSAGES[code] ?? "翻译失败，请重试";
}

/** 失败原因聚合 → 可读文案列表（按段数降序，文案按文稿场景给出可执行的恢复动作）。 */
export function summarizeErrorReasons(
  errorReasons: DocumentErrorReasonCount[] | undefined
): Array<{ code: string; label: string; count: number }> {
  return (errorReasons ?? [])
    .filter((r) => r.count > 0)
    .map((r) => ({
      code: r.code,
      label: documentErrorMessage(r.code),
      count: r.count,
    }))
    .sort((a, b) => b.count - a.count || a.label.localeCompare(b.label, "zh-CN"));
}
