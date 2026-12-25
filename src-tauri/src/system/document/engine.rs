// src-tauri/src/system/document/engine.rs
// 文稿分段的生产翻译器：把 TranslationEngine 接到 SegmentTranslator 上。
//
// 复用范围（不另写 HTTP）：
//   - provider fallback 顺序、熔断、错误分类、8s 总预算；
//   - 控制台术语库（百度/有道/腾讯）与翻译风格；
//   - 显式源语言（有值时 DeepL 术语表才可能生效）；
//   - 离线缓存回退（仅 AllProvidersFailed 时）。
//
// 不复用的：历史记录。文稿默认不把全文写进历史（隐私要求），因此这里
// 不调用 persistence —— 用户要保存译文应走导出。

use crate::domain::cache::{lookup_cached_result, should_fall_back_to_cache};
use crate::domain::translator::{TranslateOptions, TranslationStyle};
use crate::error::AppError;
use crate::state::AppState;
use crate::system::document::manager::{SegmentOutcome, SegmentTranslator};
use crate::system::glossary_sync;

/// 生产实现：每次分段调用一次引擎。
pub struct EngineSegmentTranslator {
    pub state: AppState,
}

impl EngineSegmentTranslator {
    /// 按当前配置构造请求上下文（术语库、风格、缓存作用域令牌）。
    async fn options_for(
        &self,
        source_lang: Option<&str>,
        glossary: Option<&glossary_sync::AppliedGlossary>,
    ) -> (TranslateOptions, String) {
        let cfg = self.state.config.read().await;
        let baidu_use_term_base = cfg
            .get("baidu_use_term_base")
            .map(|v| v == "true")
            .unwrap_or(false);
        let youdao_vocab_id = cfg.get("youdao_vocab_id").filter(|v| !v.is_empty());
        let tencent_term_repo_ids =
            crate::domain::translator::tencent::TencentProvider::parse_term_repo_ids(
                &cfg.get("tencent_term_repo_ids").unwrap_or_default(),
            );
        let style =
            TranslationStyle::from_config(&cfg.get("translation_style").unwrap_or_default());

        let glossary_fingerprint = glossary.map(|g| g.fingerprint.clone()).unwrap_or_default();
        let scope_token = crate::domain::cache::scope_token(
            source_lang,
            &glossary_fingerprint,
            baidu_use_term_base,
            youdao_vocab_id.as_deref(),
            &tencent_term_repo_ids,
            style.as_config_value(),
        );

        let options = TranslateOptions {
            source_lang: source_lang.map(|s| s.to_string()),
            glossary_id: glossary.map(|g| g.glossary_id.clone()),
            glossary_fingerprint: glossary.map(|g| g.fingerprint.clone()),
            baidu_use_term_base,
            youdao_vocab_id,
            tencent_term_repo_ids,
            style,
        };
        (options, scope_token)
    }
}

#[async_trait::async_trait]
impl SegmentTranslator for EngineSegmentTranslator {
    async fn primary_provider(&self) -> Option<String> {
        Some(self.state.translator.active_provider_id().await)
    }

    async fn translate_segment(
        &self,
        text: &str,
        target_lang: &str,
        source_lang: Option<&str>,
    ) -> Result<SegmentOutcome, AppError> {
        // 术语表同步：显式源语言 + DeepL 才真正生效；失败降级为不带术语
        let prepared =
            glossary_sync::prepare_deepl_glossary(&self.state, source_lang, target_lang).await;

        let (options, scope_token) = self.options_for(source_lang, prepared.as_ref()).await;

        let outcome = self
            .state
            .translator
            .translate_with_options(text, target_lang, &options)
            .await;

        // glossary 映射失效：降级为不带术语重试一次（与 translate_text 同语义）
        let outcome = match (&outcome, options.glossary_id.as_ref()) {
            (Err(AppError::ProviderRejected { .. }), Some(_)) => {
                glossary_sync::invalidate_mapping(&self.state, source_lang, target_lang).await;
                let retry = TranslateOptions {
                    glossary_id: None,
                    glossary_fingerprint: None,
                    ..options.clone()
                };
                self.state
                    .translator
                    .translate_with_options(text, target_lang, &retry)
                    .await
            }
            _ => outcome,
        };

        match outcome {
            Ok(result) => Ok(SegmentOutcome {
                translated: result.translated_text,
                provider: Some(result.provider),
            }),
            Err(AppError::SameLanguage { .. }) => {
                // 与剪贴板路径一致：原文已是目标语言属于正常结果而非失败，
                // 原样保留并标记 provider="none"（前端显示「无需翻译」）。
                Ok(SegmentOutcome {
                    translated: text.to_string(),
                    provider: Some("none".to_string()),
                })
            }
            Err(e) => {
                // 离线缓存回退：只对 AllProvidersFailed 生效（与两条既有路径一致）
                if should_fall_back_to_cache(&e) {
                    if let Some(cached) = lookup_cached_result(
                        &self.state.cache,
                        text,
                        target_lang,
                        &scope_token,
                        false,
                    )
                    .await
                    {
                        tracing::info!(
                            event = "document_segment_served_from_cache",
                            "[document] 翻译源均不可用，分段改用本地缓存"
                        );
                        return Ok(SegmentOutcome {
                            translated: cached.translated_text,
                            provider: Some(cached.provider),
                        });
                    }
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // 该适配器只做编排，真正的翻译语义由引擎与 glossary_sync 的测试覆盖。
    // 这里锁定一条最容易回归的约定：缓存作用域令牌必须随显式源语言与
    // 术语指纹变化 —— 否则换语言/换术语后会端出旧译文。
    use crate::domain::cache::scope_token;

    #[test]
    fn scope_token_changes_with_source_lang_and_glossary() {
        let base = scope_token(None, "", false, None, &[], "");
        let with_src = scope_token(Some("en"), "", false, None, &[], "");
        let with_glossary = scope_token(None, "fp-1", false, None, &[], "");
        assert_ne!(base, with_src);
        assert_ne!(base, with_glossary);
    }
}
