// src-tauri/src/domain/translator/policy.rs
// Provider 请求策略与整体时间预算（计划第 13 节）。
//
// 要解决的问题：
//
//     DeepL 超时(5s) → Tencent 超时(5s) → Baidu 超时(5s)
//       → Youdao 超时(5s) → Google 超时(5s)  =  用户干等 25 秒
//
// 重构前每个 provider 各自跑满全局 5 秒超时，五个源都坏掉时用户要等二十几秒。
// 正确做法是给**整次翻译**一个总预算，每个 provider 只能花掉剩余部分，
// 耗尽即停并返回一个可恢复错误（计划第 13 节末）。

use std::time::{Duration, Instant};

use super::error_class::ErrorClass;

/// 一次翻译的总预算。
///
/// 计划第 13 节给的量级是 8 秒（Provider A 2.5s + retry 0.5s + B 2.0s + C 1.5s）。
pub const TOTAL_BUDGET: Duration = Duration::from_secs(8);

/// 单个 provider 的请求策略（计划第 13 节）。
#[derive(Debug, Clone, Copy)]
pub struct RequestPolicy {
    /// 单次尝试的超时（含连接与读取）。
    /// 由引擎用 `tokio::time::timeout` 施加，实际值还会被剩余预算进一步压低。
    pub attempt_timeout: Duration,
    /// 连接超时。reqwest 不支持按请求覆盖连接超时，因此这个值描述的是
    /// 预建客户端（`HttpClient`）上的客户端级 connect_timeout —— 两档
    /// 策略现在统一为 3s、共享同一份客户端（两档的差异只保留在重试
    /// 额度上），此处与 `HttpClient::build` 的实际配置互为文档，
    /// 改动任一侧必须同步另一侧。
    pub connect_timeout: Duration,
    /// 该 provider 最多尝试几次（含首次）。计划第 30 节：<= 2。
    pub max_attempts: u32,
    /// 首次重试前的退避
    pub backoff_base: Duration,
    /// 退避上限
    pub max_backoff: Duration,
    /// 非官方兜底源标记（目前只有 Google）。
    /// 供诊断使用；Phase 9 的 Tray/设置页会据此把它标注为「备用服务」。
    pub best_effort: bool,
}

impl RequestPolicy {
    /// 官方 API：允许一次重试。
    pub const fn official() -> Self {
        Self {
            attempt_timeout: Duration::from_secs(3),
            connect_timeout: Duration::from_secs(3),
            max_attempts: 2,
            backoff_base: Duration::from_millis(200),
            max_backoff: Duration::from_secs(1),
            best_effort: false,
        }
    }

    /// 非官方兜底源（Google）。
    ///
    /// 超时与重试额度的定依据（2026-10 实测日志）：走代理的网络到 Google 的
    /// 正常请求耗时就有 1.4~1.9s，冷启动（连接池无保温连接、TLS 全握手）
    /// 普遍超过 2s。此前的 2s 超时 + 禁止重试让「网络明明可用」的请求被
    /// 成批判为超时失败，三次就把唯一可用的源熔断进 10 分钟冷却 ——
    /// 这正是「暂时无法连接翻译服务，恢复网络后会自动继续工作」误报的根因。
    ///
    /// 重试仍然只对 Transient 生效（`should_retry`）：429/RateLimit 走
    /// fallback 不原地重撞，非公开接口被限流的风险不变。
    pub const fn best_effort() -> Self {
        Self {
            attempt_timeout: Duration::from_secs(4),
            connect_timeout: Duration::from_secs(3),
            max_attempts: 2,
            backoff_base: Duration::from_millis(200),
            max_backoff: Duration::from_secs(1),
            best_effort: true,
        }
    }

    /// 该错误类别是否值得立刻再试一次**同一个** provider（计划第 8 节）。
    ///
    /// Retry 与 Fallback 是两件事，这里只回答前者。Auth/Quota 试一万次也
    /// 不会好；Permanent 是请求本身的问题；SameLanguage 根本不是失败。
    ///
    /// **RateLimit 也刻意不在此列。** 计划第 8 节写的是「按 Retry-After
    /// 重试最多一次」—— 但服务端让等 30~60 秒时，8 秒总预算根本装不下
    /// 这次等待；立即再撞则是无视服务端指示的盲目重试。所以对 429 的
    /// 正确响应是**立刻换源**（fallback），而 `Retry-After` 已被解析并
    /// 用于延长熔断冷却（见 `ProviderHealth::record_failure_with_wait`），
    /// 保证冷却期内不再撞击该源。这比原地等待更符合计划的本意。
    pub fn should_retry(self, class: ErrorClass) -> bool {
        matches!(class, ErrorClass::Transient)
    }

    /// 第 `attempt` 次尝试失败后的退避（attempt 从 1 起）。
    ///
    /// 与 `crate::util::backoff::exponential_backoff` 同一条曲线，只是这里
    /// 以「第几次尝试」为参数而非「2 的几次幂」，因此就地展开三行而不是
    /// 绕一层调用。
    pub fn backoff_after(self, attempt: u32) -> Duration {
        let exp = attempt.saturating_sub(1);
        let scaled = self
            .backoff_base
            .saturating_mul(2u32.saturating_pow(exp.min(31)));
        scaled.min(self.max_backoff)
    }
}

/// 按 provider id 取策略。
pub fn policy_for(provider_id: &str) -> RequestPolicy {
    match provider_id {
        "google" => RequestPolicy::best_effort(),
        _ => RequestPolicy::official(),
    }
}

/// 一次翻译的时间预算。
///
/// 用 `Instant` 而非 wall-clock：系统时间被调整不该让预算凭空变长或变短。
pub struct TranslationBudget {
    started_at: Instant,
    total: Duration,
}

impl TranslationBudget {
    /// 以当前时刻为起点开一个新预算。
    pub fn new(total: Duration) -> Self {
        Self {
            started_at: Instant::now(),
            total,
        }
    }

    /// 直接指定起点（供测试构造「已耗尽」或「只剩一点」的预算）
    pub fn starting_at(started_at: Instant, total: Duration) -> Self {
        Self { started_at, total }
    }

    /// 剩余预算。已耗尽时为 0，不会 panic 也不会回绕。
    pub fn remaining(&self) -> Duration {
        self.total.saturating_sub(self.started_at.elapsed())
    }

    pub fn is_exhausted(&self) -> bool {
        self.remaining().is_zero()
    }

    /// 本次尝试实际可用的超时：策略值与剩余预算取小。
    ///
    /// 这是「总预算」真正生效的地方 —— 最后一个 provider 不会拿到完整的
    /// attempt_timeout，而是只剩多少用多少。
    pub fn attempt_timeout(&self, policy: RequestPolicy) -> Duration {
        policy.attempt_timeout.min(self.remaining())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// connect_timeout 与 HTTP 客户端档位一致：现在两档策略统一使用 3s
    /// 连接超时（同一份预建客户端），这张表若再分档必须与
    /// `HttpClient` 的实际配置保持一致 —— 否则字段就成了没人执行的死文档。
    #[test]
    fn connect_timeout_matches_the_client_tier() {
        let official = RequestPolicy::official();
        let best_effort = RequestPolicy::best_effort();
        assert_eq!(official.connect_timeout, Duration::from_secs(3));
        assert!(!official.best_effort);
        assert_eq!(best_effort.connect_timeout, Duration::from_secs(3));
        assert!(best_effort.best_effort);
    }

    #[test]
    fn official_policy_allows_one_retry() {
        let p = RequestPolicy::official();
        assert_eq!(
            p.max_attempts, 2,
            "计划第 30 节：per-provider attempts <= 2"
        );
        assert!(!p.best_effort);
    }

    #[test]
    fn best_effort_policy_retries_only_transient() {
        let p = RequestPolicy::best_effort();
        assert_eq!(p.max_attempts, 2, "超时类瞬时失败允许一次原地重试");
        assert!(p.best_effort);
        // 非公开接口被限流的风险不变：429 仍然不原地重试
        assert!(!p.should_retry(ErrorClass::RateLimit));
        assert!(p.should_retry(ErrorClass::Transient));
    }

    #[test]
    fn google_is_the_only_best_effort_provider() {
        assert!(policy_for("google").best_effort);
        for id in ["deepl", "tencent", "baidu", "youdao"] {
            assert!(!policy_for(id).best_effort, "{} 是官方 API", id);
        }
    }

    // ── 重试判定（计划第 8 节表格）───────────────────────────────────────

    #[test]
    fn only_transient_failures_are_retried_in_place() {
        let p = RequestPolicy::official();
        assert!(p.should_retry(ErrorClass::Transient));

        for class in [
            ErrorClass::Auth,
            ErrorClass::Quota,
            ErrorClass::Permanent,
            ErrorClass::InputTooLong,
            ErrorClass::SameLanguage,
            // 未解析 Retry-After 之前重试 429 只是盲目重试，见 should_retry 的说明
            ErrorClass::RateLimit,
        ] {
            assert!(!p.should_retry(class), "{:?} 不该在原地重试", class);
        }
    }

    // ── 重试退避 ─────────────────────────────────────────────────────────

    #[test]
    fn retry_backoff_starts_at_base_then_caps() {
        let p = RequestPolicy {
            backoff_base: Duration::from_millis(200),
            max_backoff: Duration::from_millis(500),
            ..RequestPolicy::official()
        };
        assert_eq!(p.backoff_after(1), Duration::from_millis(200));
        assert_eq!(p.backoff_after(2), Duration::from_millis(400));
        assert_eq!(p.backoff_after(3), Duration::from_millis(500), "应封顶");
        assert_eq!(p.backoff_after(50), Duration::from_millis(500), "不应溢出");
    }

    // ── 预算 ─────────────────────────────────────────────────────────────

    #[test]
    fn fresh_budget_is_not_exhausted() {
        let b = TranslationBudget::new(TOTAL_BUDGET);
        assert!(!b.is_exhausted());
        assert!(b.remaining() <= TOTAL_BUDGET);
    }

    #[test]
    fn expired_budget_reports_zero_remaining() {
        // 起点在预算长度之前 → 已耗尽
        let b = TranslationBudget::starting_at(
            Instant::now() - TOTAL_BUDGET - Duration::from_secs(1),
            TOTAL_BUDGET,
        );
        assert!(b.is_exhausted());
        assert_eq!(b.remaining(), Duration::ZERO);
    }

    /// 总预算真正生效的地方：最后一个 provider 只能拿到剩余部分
    #[test]
    fn attempt_timeout_is_clamped_by_remaining_budget() {
        let policy = RequestPolicy::official(); // attempt_timeout = 3s

        let plenty = TranslationBudget::new(TOTAL_BUDGET);
        assert_eq!(
            plenty.attempt_timeout(policy),
            Duration::from_secs(3),
            "预算充足时应使用策略值"
        );

        // 只剩 500ms
        let tight = TranslationBudget::starting_at(
            Instant::now() - (TOTAL_BUDGET - Duration::from_millis(500)),
            TOTAL_BUDGET,
        );
        let t = tight.attempt_timeout(policy);
        assert!(
            t <= Duration::from_millis(500) && t > Duration::from_millis(300),
            "剩余预算应压低单次超时，实际 {:?}",
            t
        );
    }

    #[test]
    fn exhausted_budget_yields_zero_attempt_timeout() {
        let b = TranslationBudget::starting_at(Instant::now() - TOTAL_BUDGET * 2, TOTAL_BUDGET);
        assert_eq!(b.attempt_timeout(RequestPolicy::official()), Duration::ZERO);
    }
}
