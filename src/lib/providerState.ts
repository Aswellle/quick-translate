// src/lib/providerState.ts
// 翻译源运行时状态的展示词表（计划第 28/51 节）。
//
// 用户不需要看到开发者的 Open/HalfOpen 术语 ——「暂时不可用」「认证失败」
// 这类话配上「将自动恢复」就够了。纯函数、无 React 依赖，可单测。

import type { ProviderStatus } from "./commands";

export type ProviderStateTone = "ok" | "warn" | "err" | "muted";

/**
 * 单个翻译源的状态词。配置状态（有没有凭证）优先于健康状态（熔断机），
 * 二者不能混淆：没配凭证时谈「健康」没有意义。
 *
 * 返回 null 表示该源没有独立状态可显示（Google 兜底源永远健康，由
 * 调用方直接展示「始终可用」，不走这里）。
 */
export function providerStateLabel(
  status: ProviderStatus | undefined,
  hasCredentials: boolean
): { text: string; tone: ProviderStateTone } | null {
  if (!status || !hasCredentials) {
    return hasCredentials ? null : { text: "未配置", tone: "muted" };
  }
  switch (status.health_state) {
    case "healthy":
      return { text: "正常", tone: "ok" };
    case "half_open":
      return { text: "正在恢复…", tone: "warn" };
    case "open":
    case "degraded": {
      // 用最近一次错误的类别细分「暂时不可用」的原因
      switch (status.last_error_class) {
        case "auth":
          return { text: "认证失败，请检查凭证", tone: "err" };
        case "quota":
          return { text: "额度已用尽", tone: "err" };
        case "rate_limit":
          return { text: "请求过于频繁，稍后自动恢复", tone: "warn" };
        default:
          return { text: "暂时不可用，将自动恢复", tone: "warn" };
      }
    }
    default:
      return null;
  }
}

export const STATE_TONE_CLASS: Record<ProviderStateTone, string> = {
  ok: "text-[var(--status-success-text)]",
  warn: "text-[var(--status-warning-text)]",
  err: "text-[var(--status-danger-text)]",
  muted: "text-[var(--text-secondary)]",
};

/** 「测试连接」结果三态：区分凭证被服务商拒绝与网络/限流等未能完成验证。 */
export type TestConnectionResult = "ok" | "invalid_key" | "unreachable";

/**
 * 把 `validate_provider` 抛出的错误归类为测试结果。
 * 后端 `validate_credentials` 契约：凭证无效（401/403、AuthError、空密钥）返回 `Ok(false)`，
 * 因此 `Err` 中的 `AUTH_ERROR` 兜底按无效凭证处理，其余（网络不可达、超时、限流、配额）
 * 一律是「未能连通」——服务商并没有否定这把密钥。
 */
export function testConnectionResultFromError(err: unknown): TestConnectionResult {
  if (
    typeof err === "object" &&
    err !== null &&
    "code" in err &&
    String((err as { code?: unknown }).code) === "AUTH_ERROR"
  ) {
    return "invalid_key";
  }
  return "unreachable";
}

/** 测试结果徽标的文案与色调。 */
export function testResultBadge(result: TestConnectionResult): {
  text: string;
  tone: ProviderStateTone;
  title: string;
} {
  switch (result) {
    case "ok":
      return { text: "验证通过", tone: "ok", title: "凭证有效，连接测试通过" };
    case "invalid_key":
      return { text: "凭证无效", tone: "err", title: "服务商拒绝了该密钥，请检查凭证是否正确或有权限" };
    case "unreachable":
      return {
        text: "未能连通",
        tone: "warn",
        title: "未能连上翻译服务（网络不可达、超时或限流），无法判定密钥是否有效，请检查网络后重试",
      };
  }
}
