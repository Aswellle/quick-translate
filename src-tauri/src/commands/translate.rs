// src-tauri/src/commands/translate.rs
// 翻译 command handler（前端手动触发，如设置面板"测试翻译"）
// 注意：快捷键触发的翻译通过 system::translation_flow::execute() 执行，不经过此 command

use tauri::{AppHandle, State};

use crate::domain::cache::{lookup_cached_result, should_fall_back_to_cache};
use crate::error::AppError;
use crate::state::AppState;
use crate::system::translation::request::MAX_TEXT_CHARS;
use crate::types::{ProviderStatus, TranslationRecord, TranslationResult};

/// 手动覆盖敏感过滤：翻译最近一条被拦截的剪贴板内容。
///
/// 唯一的触发源是用户在浮窗/toast 上的显式点击 —— 本命令不主动拉取
/// 剪贴板，也不接受前端传入的文本，只能消费 coordinator 暂存的那一条。
/// 返回 false 表示没有待覆盖的内容（已被新复制取代或已覆盖过一次）。
#[tauri::command]
pub async fn translate_filtered_text(app: AppHandle) -> Result<bool, AppError> {
    Ok(crate::system::translation::translate_filtered_text(&app).await)
}

/// 手动路径的敏感内容过滤判定（评审整改）：与剪贴板路径执行同一套规则，
/// 且同样必须发生在任何网络请求之前。命中且未获用户确认 → Err；
/// 用户显式确认（force）或过滤开关关闭 → 放行。纯逻辑，单测锁定
/// 「先过滤」「确认放行」「开关尊重」三个语义。
fn manual_filter_check(text: &str, enabled: bool, force: bool) -> Result<(), AppError> {
    if force || !enabled {
        return Ok(());
    }
    match crate::domain::clipboard_filter::classify(text) {
        crate::domain::clipboard_filter::FilterDecision::Allow => Ok(()),
        crate::domain::clipboard_filter::FilterDecision::BlockSensitive { rule } => {
            Err(AppError::SensitiveContentBlocked {
                rule: rule.code().to_string(),
                reason: rule.reason().to_string(),
            })
        }
    }
}

/// 显式目标语言的校验（纯函数，便于测试）：白名单 + 长度上限。
/// target_lang 进缓存键、历史列与请求参数 —— 校验面由接收方兜住，
/// 不信任调用方（纵深防御：前端是第一方代码，但异常渲染进程不应能
/// 借它写入任意长字符串或发起无意义的 provider 请求）。
fn resolve_explicit_target_lang(t: String) -> Result<String, AppError> {
    let t = t.trim().to_string();
    if t.len() > 12 || !crate::types::SUPPORTED_LANGS.contains(&t.as_str()) {
        return Err(AppError::ConfigError(format!("目标语言不受支持: {}", t)));
    }
    Ok(t)
}

/// 前端手动触发翻译
/// 用于：设置面板的"测试翻译"按钮与文本翻译工作区。
/// 注意：返回值直接给前端，不通过 event。
/// `no_history` 为 true 时本次翻译不写入历史、不写入缓存、不覆盖「上一次翻译」，
/// 离线回退读取既有缓存也不刷新 LRU 命中记录（工作区「不存历史」开关）。
#[tauri::command]
pub async fn translate_text(
    state: State<'_, AppState>,
    text: String,
    target_lang: Option<String>,
    source_lang: Option<String>,
    force: Option<bool>,
    no_history: Option<bool>,
) -> Result<TranslationResult, AppError> {
    translate_text_inner(
        &state,
        text,
        target_lang,
        source_lang,
        force,
        no_history.unwrap_or(false),
    )
    .await
}

pub(crate) async fn translate_text_inner(
    state: &AppState,
    text: String,
    target_lang: Option<String>,
    source_lang: Option<String>,
    force: Option<bool>,
    no_history: bool,
) -> Result<TranslationResult, AppError> {
    // 参数验证
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(AppError::EmptyText);
    }

    // 敏感内容过滤：手动路径与剪贴板路径同一套规则，且都在任何网络请求
    // （包括术语表同步）之前完成。命中时返回结构化错误，前端确认后以
    // force=true 重试 —— 过滤已完成、用户显式知情，与浮窗「仍然翻译」
    // 同一语义。被拦截的文本不记为「上一次翻译」。
    let filter_enabled = state
        .config
        .read()
        .await
        .get("sensitive_filter_enabled")
        .map(|v| v == "true")
        .unwrap_or(true);
    let force = force.unwrap_or(false);
    if filter_enabled {
        if force {
            // force 必须绑定「后端刚刚拦截并暂存的那一版文本」。前端布尔值
            // 可以被异常渲染进程伪造，不能作为放行凭证。
            if !state.coordinator.take_manual_filtered(&text) {
                return Err(AppError::SensitiveContentBlocked {
                    rule: "MANUAL_OVERRIDE_UNCONFIRMED".to_string(),
                    reason: "未找到待确认的敏感内容，请重新发起翻译并确认".to_string(),
                });
            }
        } else {
            // 新的手动请求使旧的放行资格失效。
            state.coordinator.clear_manual_filtered();
            if let Err(e) = manual_filter_check(&text, true, false) {
                if let AppError::SensitiveContentBlocked { .. } = &e {
                    state.coordinator.record_manual_filtered(&text);
                }
                tracing::info!(
                    event = "manual_translate_filtered",
                    rule = match &e {
                        AppError::SensitiveContentBlocked { rule, .. } => rule.as_str(),
                        _ => "unknown",
                    },
                    len = text.len(),
                    "[translate_text] 手动翻译命中敏感内容过滤，等待用户确认"
                );
                return Err(e);
            }
        }
    } else {
        state.coordinator.clear_manual_filtered();
    }

    // 显式源语言（可空 = 自动检测）。术语表只在这条路径上可能生效 ——
    // DeepL 不支持「术语表 + 源语言自动检测」。
    let source_lang = match source_lang {
        Some(s) if !s.trim().is_empty() && s.trim() != "auto" => {
            let s = s.trim().to_string();
            if !crate::types::SUPPORTED_LANGS.contains(&s.as_str()) {
                return Err(AppError::ConfigError(format!("源语言不受支持: {}", s)));
            }
            Some(s)
        }
        _ => None,
    };

    // 截断超长文本（与剪贴板路径共用同一上限，避免两处漂移）
    let (text_to_translate, truncated) = if text.chars().count() > MAX_TEXT_CHARS {
        (text.chars().take(MAX_TEXT_CHARS).collect::<String>(), true)
    } else {
        (text.clone(), false)
    };

    // 获取目标语言（参数 > 配置 > 默认值）
    // 必须用 .read().await，不能用 blocking_read()：此函数是 async fn，
    // 在 Tokio worker 线程上运行，blocking_read() 会 panic + abort 整进程
    //
    // target_lang 与 source_lang 同一白名单：它进缓存键、历史列与请求
    // 参数，一个异常渲染进程不应能借它写入任意长字符串或发起无意义的
    // provider 请求（纵深防御：前端是第一方代码，但校验面由接收方兜住）
    let target = match target_lang {
        Some(t) => resolve_explicit_target_lang(t)?,
        None => state
            .config
            .read()
            .await
            .get("target_lang")
            .unwrap_or_else(|| "zh".to_string()),
    };

    // 记为「上一次翻译」，供快捷键重试（存实际发送的截断后文本）。
    // 「不存历史」模式下不覆盖上一次记录，避免快捷键重试把本次私密原文发出去。
    if !no_history {
        state.coordinator.remember_text(&text_to_translate);
    }

    // 术语表：仅在「开启 + 当前翻译源是 DeepL + 显式源语言 + 该语言对有
    // 条目」时同步并应用。同步失败返回 None（翻译继续，不假装生效）。
    let applied_glossary = crate::system::glossary_sync::prepare_deepl_glossary(
        state,
        source_lang.as_deref(),
        &target,
    )
    .await;
    let mut glossary_fingerprint = applied_glossary
        .as_ref()
        .map(|g| g.fingerprint.clone())
        .unwrap_or_default();
    // 控制台术语库引用（百度/有道）与翻译风格：随请求读取，改配置立即生效。
    let (baidu_use_term_base, youdao_vocab_id, tencent_term_repo_ids, style) = {
        let cfg = state.config.read().await;
        (
            cfg.get("baidu_use_term_base")
                .map(|v| v == "true")
                .unwrap_or(false),
            cfg.get("youdao_vocab_id").filter(|v| !v.is_empty()),
            crate::domain::translator::tencent::TencentProvider::parse_term_repo_ids(
                &cfg.get("tencent_term_repo_ids").unwrap_or_default(),
            ),
            crate::domain::translator::TranslationStyle::from_config(
                &cfg.get("translation_style").unwrap_or_default(),
            ),
        )
    };
    // 缓存作用域令牌：显式源语言/术语指纹/控制台术语库/风格上下文进键。
    // 查询与写入用同一把钥匙 —— 用户切换语言、术语或风格配置后，旧上下文
    // 的缓存译文不会再被端出来（domain/cache.rs::scope_token）。
    let mut scope_token = crate::domain::cache::scope_token(
        source_lang.as_deref(),
        &glossary_fingerprint,
        baidu_use_term_base,
        youdao_vocab_id.as_deref(),
        &tencent_term_repo_ids,
        style.as_config_value(),
    );
    let options = crate::domain::translator::TranslateOptions {
        source_lang: source_lang.clone(),
        glossary_id: applied_glossary.as_ref().map(|g| g.glossary_id.clone()),
        glossary_fingerprint: applied_glossary.as_ref().map(|g| g.fingerprint.clone()),
        baidu_use_term_base,
        youdao_vocab_id: youdao_vocab_id.clone(),
        tencent_term_repo_ids: tencent_term_repo_ids.clone(),
        style,
    };

    // 调用翻译引擎（带上下文：显式源语言 + 已同步的 glossary）
    let mut engine_outcome = state
        .translator
        .translate_with_options(&text_to_translate, &target, &options)
        .await;

    // glossary 自愈：映射失效（换 key 前的残留、远端 glossary 被删除）会让
    // 携带 glossary_id 的请求被 400 拒绝并归为 Permanent —— 整条翻译直接
    // 失败且不 fallback。失效本地映射并降级为「本次不带术语」重试一次；
    // 重试仍失败则沿用原错误（fallback/缓存语义不变）。
    if let (Err(AppError::ProviderRejected { .. }), Some(_)) =
        (&engine_outcome, options.glossary_id.as_ref())
    {
        crate::system::glossary_sync::invalidate_mapping(state, source_lang.as_deref(), &target)
            .await;
        let retry_options = crate::domain::translator::TranslateOptions {
            glossary_id: None,
            glossary_fingerprint: None,
            ..options.clone()
        };
        match state
            .translator
            .translate_with_options(&text_to_translate, &target, &retry_options)
            .await
        {
            Ok(r) => {
                tracing::info!(
                    event = "glossary_invalidated_retry_without_terms",
                    "[translate_text] glossary 映射已失效，本次降级为不带术语翻译"
                );
                // 本次实际未应用术语：缓存读写的作用域键必须与之一致
                glossary_fingerprint = String::new();
                scope_token = crate::domain::cache::scope_token(
                    source_lang.as_deref(),
                    &glossary_fingerprint,
                    baidu_use_term_base,
                    youdao_vocab_id.as_deref(),
                    &tencent_term_repo_ids,
                    style.as_config_value(),
                );
                engine_outcome = Ok(r);
            }
            Err(retry_err) => {
                tracing::warn!(
                    event = "glossary_retry_without_terms_failed",
                    "[translate_text] 不带术语的重试仍失败，沿用原错误: {}",
                    retry_err
                );
            }
        }
    }

    // 与剪贴板路径一致：翻译源健康结论交给运行时层（计划第 4 节），
    // 无论成功失败都上报 —— coordinator 在 outcome 分支之前上报。
    state
        .runtime
        .report_providers_health(state.translator.providers_health().await);

    // 全部翻译源失败 → 回退本地缓存（与 coordinator 的剪贴板路径同一语义，
    // 判定与查询逻辑见 domain/cache.rs）。缓存结果不再落盘：条目本来就来自
    // 上一次翻译，重复入队只会多出一条重复的历史记录。
    // 缓存按「实际应用的术语指纹」查：术语变化后不会端出旧译法。
    let mut result = match engine_outcome {
        Ok(r) => r,
        Err(e) => {
            if should_fall_back_to_cache(&e) {
                let cached = if no_history {
                    crate::domain::cache::lookup_cached_result_readonly(
                        &state.cache,
                        &text_to_translate,
                        &target,
                        &scope_token,
                        truncated,
                    )
                    .await
                } else {
                    lookup_cached_result(
                        &state.cache,
                        &text_to_translate,
                        &target,
                        &scope_token,
                        truncated,
                    )
                    .await
                };
                if let Some(cached) = cached {
                    tracing::info!(
                        event = "translation_served_from_cache",
                        "[translate_text] 翻译源均不可用，改用本地缓存"
                    );
                    return Ok(cached);
                }
            }
            return Err(e);
        }
    };
    result.truncated = truncated;

    if no_history {
        tracing::info!(
            event = "manual_translate_ephemeral",
            provider = %result.provider,
            "[translate_text] 不存历史模式：跳过历史与缓存写入"
        );
        return Ok(result);
    }

    // 落盘走有界队列 + 单 worker（计划第 24/41 节），与剪贴板路径同一条管道。
    // 此前这里是「每请求 spawn 一个游离历史写任务」—— 计划第 41 节明确禁止的
    // 唯一残留形态。入队失败只丢一次历史/缓存写入，不影响返回给前端的结果。
    //
    // 历史记录存截断后的原文：与实际翻译内容一致（超长输入是先截断再送翻译
    // 的），HISTORY_LIMIT_MAX 对入库字节数也因此真正有效 —— 存截断前全文
    // 的话，一次粘贴几 MB 文本就绕过了保留上限。与缓存条目同源。
    let record = TranslationRecord::from_result(
        &result,
        &text_to_translate,
        &target,
        crate::types::RECORD_SOURCE_MANUAL,
    );
    let job = crate::system::persistence::PersistJob {
        history_limit: state
            .config
            .read()
            .await
            .get("history_limit")
            .and_then(|v| v.parse().ok())
            .unwrap_or(200i64),
        record,
        cache_entry: crate::system::persistence::OwnedCacheEntry {
            source_text: text_to_translate.clone(),
            target_lang: target.clone(),
            translated_text: result.translated_text.clone(),
            source_lang: result.detected_source_lang.clone(),
            provider: result.provider.clone(),
            scope_token,
        },
    };
    if !state.persistence.enqueue(job) {
        tracing::warn!(
            event = "persistence_queue_full",
            "[translate_text] 落盘队列已满，本次历史与缓存写入被丢弃（翻译结果不受影响）"
        );
    }

    Ok(result)
}

/// 获取所有已注册翻译源列表
#[tauri::command]
pub async fn list_providers(
    state: State<'_, AppState>,
) -> Result<Vec<crate::types::ProviderInfo>, AppError> {
    Ok(state.translator.list_providers().await)
}

/// 验证指定翻译源的 API Key（调用 validate_credentials，不消耗翻译配额）
#[tauri::command]
pub async fn validate_provider(
    state: State<'_, AppState>,
    provider_id: String,
) -> Result<bool, AppError> {
    state
        .translator
        .validate_provider_credentials(&provider_id)
        .await
}

/// 用候选凭证临时验证指定翻译源，不写入配置、不切换默认源、不影响熔断状态。
///
/// 首次向导在验证通过前绝不能持久化密钥或改默认源：否则假密钥一旦验证
/// 失败就已经污染了用户正在使用的配置。缺失的凭证字段按空串处理。
#[tauri::command]
pub async fn validate_provider_with_credentials(
    state: State<'_, AppState>,
    provider_id: String,
    credentials: std::collections::HashMap<String, String>,
) -> Result<bool, AppError> {
    // 只接受 CREDENTIAL_KEYS 声明过的凭证键名，拒绝任意键注入
    let allowed: &[&str] = crate::domain::translator::CREDENTIAL_KEYS
        .iter()
        .find(|(id, _)| *id == provider_id)
        .map(|(_, keys)| *keys)
        .ok_or_else(|| AppError::ConfigError(format!("未知翻译源: {}", provider_id)))?;

    let mut filtered = std::collections::HashMap::new();
    for key in allowed {
        if let Some(val) = credentials.get(*key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !crate::domain::config::is_masked_credential(key, trimmed) {
                filtered.insert((*key).to_string(), trimmed.to_string());
            }
        }
    }

    let provider = crate::domain::translator::build_provider(
        &provider_id,
        &filtered,
        state.http_client.clone(),
    )?;
    provider.validate_credentials().await
}

/// 枚举调试名 → 前端契约的 snake_case。
///
/// `ProviderStatus.health_state` / `last_error_class` 的前端契约是小写
/// snake_case（`"half_open"`、`"rate_limit"`，见 types.rs 与 commands.ts
/// 注释）。此前 `format!("{:?}", ...)` 直接下发 PascalCase（"HalfOpen"），
/// 设置页的状态词表 switch 全部落进 default，健康状态从未显示过；
/// `RateLimit` 小写后是 "ratelimit"，也命不中前端的 "rate_limit" 分支。
/// 与 `RuntimeHealth`/`ComponentState` 的 `#[serde(rename_all =
/// "snake_case")]` 保持同一命名约定。
fn to_snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, ch) in name.chars().enumerate() {
        if ch.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(ch.to_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// 获取所有翻译源的运行时健康状态（用于托盘菜单与诊断）
#[tauri::command]
pub async fn get_provider_status(
    state: State<'_, AppState>,
) -> Result<Vec<ProviderStatus>, AppError> {
    let providers = state.translator.list_providers().await;
    let mut result = Vec::new();
    for info in providers {
        let health_state = state
            .translator
            .provider_health(&info.id)
            .await
            .map(|s| to_snake_case(&format!("{:?}", s)))
            .unwrap_or_else(|| "unknown".to_string());
        let last_error_class = state
            .translator
            .provider_last_error_class(&info.id)
            .await
            .map(|c| to_snake_case(&format!("{:?}", c)));
        result.push(ProviderStatus {
            id: info.id,
            name: info.name,
            requires_api_key: info.requires_api_key,
            is_available: info.is_available,
            health_state,
            last_error_class,
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::manual_filter_check;
    use super::resolve_explicit_target_lang;
    use super::to_snake_case;
    use crate::error::AppError;

    /// 手动路径与剪贴板路径共用同一套规则：命中即拦，且解释文案
    /// 不回显原文（错误里只有规则代码与静态解释）。
    #[test]
    fn manual_filter_blocks_sensitive_content_before_any_network() {
        let sample = "Authorization: Bearer sk-test-1234567890";
        let err = manual_filter_check(sample, true, false).expect_err("必须被拦截");
        match &err {
            AppError::SensitiveContentBlocked { rule, reason } => {
                assert_eq!(rule, "SENSITIVE_AUTH_HEADER");
                assert!(!reason.contains(sample), "解释文案不得回显原文");
                assert!(!reason.contains("sk-test"), "解释文案不得回显原文片段");
            }
            other => panic!("应为 SensitiveContentBlocked，实际: {:?}", other),
        }
        assert_eq!(err.error_code(), "SENSITIVE_CONTENT_BLOCKED");
    }

    /// 用户显式确认（force）后放行 —— 过滤已执行、知情由前端确认承担，
    /// 与浮窗「仍然翻译」同一语义。
    #[test]
    fn manual_filter_allows_after_explicit_confirmation() {
        let sample = "Authorization: Bearer sk-test-1234567890";
        assert!(manual_filter_check(sample, true, true).is_ok());
    }

    /// 过滤开关关闭时手动路径同样不拦（与剪贴板门控开关语义一致）。
    #[test]
    fn manual_filter_respects_disabled_switch() {
        let sample = "Authorization: Bearer sk-test-1234567890";
        assert!(manual_filter_check(sample, false, false).is_ok());
    }

    /// 正常文本不受影响。
    #[test]
    fn manual_filter_allows_plain_text() {
        assert!(manual_filter_check("Hello, world!", true, false).is_ok());
    }

    /// 前端契约（SettingsWindow::providerStateLabel 的 switch 值）：
    /// 这组值一旦漂移，设置页的健康状态词表会整体静默消失。
    #[test]
    fn snake_case_matches_frontend_contract() {
        use crate::domain::translator::error_class::ErrorClass;
        use crate::domain::translator::health::ProviderHealthState;

        assert_eq!(
            to_snake_case(&format!("{:?}", ProviderHealthState::Healthy)),
            "healthy"
        );
        assert_eq!(
            to_snake_case(&format!("{:?}", ProviderHealthState::Degraded)),
            "degraded"
        );
        assert_eq!(
            to_snake_case(&format!("{:?}", ProviderHealthState::Open)),
            "open"
        );
        assert_eq!(
            to_snake_case(&format!("{:?}", ProviderHealthState::HalfOpen)),
            "half_open"
        );

        assert_eq!(
            to_snake_case(&format!("{:?}", ErrorClass::Transient)),
            "transient"
        );
        assert_eq!(
            to_snake_case(&format!("{:?}", ErrorClass::RateLimit)),
            "rate_limit"
        );
        assert_eq!(to_snake_case(&format!("{:?}", ErrorClass::Auth)), "auth");
        assert_eq!(to_snake_case(&format!("{:?}", ErrorClass::Quota)), "quota");
        assert_eq!(
            to_snake_case(&format!("{:?}", ErrorClass::Permanent)),
            "permanent"
        );
        assert_eq!(
            to_snake_case(&format!("{:?}", ErrorClass::SameLanguage)),
            "same_language"
        );
    }

    /// 显式目标语言：白名单外拒绝、超长拒绝、合法值放行、首尾空白折叠。
    #[test]
    fn explicit_target_lang_is_validated() {
        assert!(resolve_explicit_target_lang("zh".to_string()).is_ok());
        assert!(resolve_explicit_target_lang("  ja  ".to_string()).is_ok());
        assert!(resolve_explicit_target_lang("xx-yy".to_string()).is_err());
        assert!(resolve_explicit_target_lang("a".repeat(64).to_string()).is_err());
    }

    use crate::test_support::{build_ephemeral_rig, MOCK_TIMEOUT};

    /// 「不存历史」模式：真实跑完后端翻译流程后，SQLite 历史与缓存表零新增、
    /// 已有缓存行的 LRU 命中计数不变、「上一次翻译」不被覆盖；关闭开关后恢复正常落盘。
    #[tokio::test]
    async fn no_history_mode_writes_nothing_to_db_cache_or_last_text() {
        let rig = build_ephemeral_rig().await;

        // 基线：普通模式先产生一条历史与一条缓存，并记为「上一次翻译」
        let r0 = super::translate_text_inner(
            &rig.state,
            "baseline text".to_string(),
            Some("zh".to_string()),
            Some("en".to_string()),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(r0.translated_text, "[译]baseline text");
        // 等待后台 worker 消费基线入队任务
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(rig.history_rows().await, 1, "基线模式应写入 1 条历史");
        assert_eq!(rig.cache_stats().await.len(), 1, "基线模式应写入 1 条缓存");

        // 1) no_history = true：不写历史、不写缓存、不覆盖 last_text
        let r1 = super::translate_text_inner(
            &rig.state,
            "private secret note".to_string(),
            Some("zh".to_string()),
            Some("en".to_string()),
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(r1.translated_text, "[译]private secret note");
        // 给 worker 充分时间处理可能存在的错误入队
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(rig.history_rows().await, 1, "不存历史模式不得新增历史");
        assert_eq!(rig.cache_stats().await.len(), 1, "不存历史模式不得新增缓存");
        assert_eq!(
            rig.state.coordinator.last_text().as_deref(),
            Some("baseline text"),
            "不存历史模式不得覆盖「重新翻译上一次」"
        );

        // 2) no_history = true 且翻译源全部失败：回退到既有缓存，但不改 LRU 计数
        rig.behavior
            .store(MOCK_TIMEOUT, std::sync::atomic::Ordering::Relaxed);
        let before_cache = rig.cache_stats().await;
        let r2 = super::translate_text_inner(
            &rig.state,
            "baseline text".to_string(),
            Some("zh".to_string()),
            Some("en".to_string()),
            None,
            true,
        )
        .await
        .expect("翻译源失败时应可从只读缓存回退");
        assert_eq!(r2.provider, "cache");
        assert_eq!(r2.translated_text, "[译]baseline text");
        assert_eq!(
            rig.cache_stats().await,
            before_cache,
            "只读缓存回退不得刷新 last_hit_at 或 hit_count"
        );
        assert_eq!(rig.history_rows().await, 1);
        assert_eq!(
            rig.state.coordinator.last_text().as_deref(),
            Some("baseline text")
        );

        // 3) 关闭开关后恢复正常写历史与缓存
        rig.behavior.store(
            crate::test_support::MOCK_OK,
            std::sync::atomic::Ordering::Relaxed,
        );
        super::translate_text_inner(
            &rig.state,
            "normal again".to_string(),
            Some("zh".to_string()),
            Some("en".to_string()),
            None,
            false,
        )
        .await
        .unwrap();
        rig.persistence.shutdown().await;
        assert_eq!(rig.history_rows().await, 2, "关闭开关后应恢复写入历史");
        assert_eq!(rig.cache_stats().await.len(), 2, "关闭开关后应恢复写入缓存");
        assert_eq!(
            rig.state.coordinator.last_text().as_deref(),
            Some("normal again")
        );
        rig.teardown().await;
    }
}

#[cfg(test)]
mod credential_validation_ipc_tests {
    use serde_json::{json, Value};
    use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};

    #[test]
    fn validate_with_credentials_uses_temp_instance_without_touching_config() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let rig = rt.block_on(crate::test_support::build_ephemeral_rig());
        let state = rig.state.clone();

        rt.block_on(async {
            let mut cfg = state.config.write().await;
            cfg.set("deepl_api_key", "saved-key-1234").await.unwrap();
            cfg.set("provider", "google").await.unwrap();
        });

        let app = mock_builder()
            .manage(state.clone())
            .invoke_handler(tauri::generate_handler![
                crate::commands::translate::validate_provider_with_credentials,
                crate::commands::config::get_config,
            ])
            .build(mock_context(noop_assets()))
            .expect("build mock app");
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("build mock webview");

        let call_cmd = |cmd: &str, args: Value| {
            let url = if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            };
            get_ipc_response(
                &webview,
                tauri::webview::InvokeRequest {
                    cmd: cmd.to_string(),
                    callback: tauri::ipc::CallbackFn(0),
                    error: tauri::ipc::CallbackFn(1),
                    url: url.parse().unwrap(),
                    body: tauri::ipc::InvokeBody::Json(args),
                    headers: Default::default(),
                    invoke_key: INVOKE_KEY.to_string(),
                },
            )
            .map(|b| b.deserialize::<Value>().unwrap())
        };
        let call = |args: Value| call_cmd("validate_provider_with_credentials", args);

        // camelCase 参数映射正确（snake_case provider_id 应报参数缺失）
        assert!(call(json!({ "provider_id": "deepl", "credentials": {} })).is_err());

        // 空凭证 -> false，且绝不回退到已保存的 Key 去发请求（否则真实 Key 非空会走网络）
        assert_eq!(
            call(json!({ "providerId": "deepl", "credentials": { "deepl_api_key": "" } })).unwrap(),
            json!(false)
        );
        // 掩码值不当作真实 Key 发送 -> 同样判空返回 false（即便含尾部 1234）
        assert_eq!(
            call(
                json!({ "providerId": "deepl", "credentials": { "deepl_api_key": "********1234" } })
            )
            .unwrap(),
            json!(false)
        );
        // 未知 provider 拒绝并返回 CONFIG_ERROR
        let e = call(json!({ "providerId": "nope", "credentials": {} }))
            .expect_err("未知翻译源必须报错");
        assert_eq!(e.get("code").and_then(Value::as_str), Some("CONFIG_ERROR"));

        // 配置未被修改：get_config 返回的 deepl_api_key 仍是已保存 Key 的掩码
        let masked_cfg = call_cmd("get_config", json!({})).unwrap();
        let deepl_masked = masked_cfg
            .get("deepl_api_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            deepl_masked.ends_with("1234") && deepl_masked.contains('*'),
            "已保存 Key 不应被覆盖: {deepl_masked}"
        );
        assert_eq!(
            masked_cfg.get("provider").and_then(Value::as_str),
            Some("google")
        );

        drop(webview);
        drop(app);
        rt.block_on(async { rig.teardown().await });
    }
}
