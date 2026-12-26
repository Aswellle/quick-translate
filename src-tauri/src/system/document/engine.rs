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
    // 这里锁定编排层最容易回归的约定：作用域令牌随上下文变化、SameLanguage
    // 归为 provider="none" 且不写历史/缓存、缓存回退只在 AllProvidersFailed
    // 时生效且不污染历史，以及非缓存类失败如实上报错误码。
    use super::EngineSegmentTranslator;
    use crate::domain::cache::{scope_token, CacheEntry};
    use crate::error::AppError;
    use crate::system::document::manager::SegmentTranslator;
    use crate::test_support::{build_ephemeral_rig, MOCK_SAME_LANGUAGE, MOCK_TIMEOUT};
    use std::sync::atomic::Ordering;

    #[test]
    fn scope_token_changes_with_source_lang_and_glossary() {
        let base = scope_token(None, "", false, None, &[], "");
        let with_src = scope_token(Some("en"), "", false, None, &[], "");
        let with_glossary = scope_token(None, "fp-1", false, None, &[], "");
        assert_ne!(base, with_src);
        assert_ne!(base, with_glossary);
    }

    #[test]
    fn options_for_carries_style_and_term_base_context_into_scope_token() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let rig = build_ephemeral_rig().await;
            {
                let mut cfg = rig.state.config.write().await;
                cfg.set("translation_style", "formal").await.unwrap();
                cfg.set("baidu_use_term_base", "true").await.unwrap();
                cfg.set("youdao_vocab_id", "vocab-1").await.unwrap();
                cfg.set("tencent_term_repo_ids", "repo-a,repo-b")
                    .await
                    .unwrap();
            }
            let translator = EngineSegmentTranslator {
                state: rig.state.clone(),
            };
            let (options, token) = translator.options_for(Some("en"), None).await;
            assert_eq!(options.source_lang.as_deref(), Some("en"));
            assert_eq!(
                options.style,
                crate::domain::translator::TranslationStyle::Formal
            );
            assert!(options.baidu_use_term_base);
            assert_eq!(options.youdao_vocab_id.as_deref(), Some("vocab-1"));
            assert_eq!(
                options.tencent_term_repo_ids,
                vec!["repo-a".to_string(), "repo-b".to_string()]
            );
            let default_token = scope_token(Some("en"), "", false, None, &[], "");
            assert_ne!(token, default_token, "配置变更必须改变缓存作用域令牌");
            rig.teardown().await;
        });
    }

    #[tokio::test]
    async fn online_success_reports_provider_and_never_writes_history_or_cache() {
        let rig = build_ephemeral_rig().await;
        let translator = EngineSegmentTranslator {
            state: rig.state.clone(),
        };
        assert_eq!(
            translator.primary_provider().await.as_deref(),
            Some("google")
        );

        let outcome = translator
            .translate_segment("Hello document", "zh", None)
            .await
            .expect("在线翻译应成功");
        assert_eq!(outcome.translated, "[译]Hello document");
        assert_eq!(outcome.provider.as_deref(), Some("google"));
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert_eq!(rig.history_rows().await, 0, "文稿分段不得写入历史");
        assert_eq!(rig.cache_stats().await.len(), 0, "文稿分段不得写入缓存");
        assert_eq!(rig.state.coordinator.last_text(), None);
        rig.teardown().await;
    }

    #[tokio::test]
    async fn same_language_segment_maps_to_none_provider_without_failure() {
        let rig = build_ephemeral_rig().await;
        rig.behavior.store(MOCK_SAME_LANGUAGE, Ordering::Relaxed);
        let translator = EngineSegmentTranslator {
            state: rig.state.clone(),
        };
        let outcome = translator
            .translate_segment("已经是中文", "zh", None)
            .await
            .expect("同语种是正常结果而非失败");
        assert_eq!(outcome.translated, "已经是中文");
        assert_eq!(outcome.provider.as_deref(), Some("none"));
        assert_eq!(rig.history_rows().await, 0);
        assert_eq!(rig.cache_stats().await.len(), 0);
        rig.teardown().await;
    }

    #[tokio::test]
    async fn all_providers_failed_falls_back_to_cache_without_writing_history_or_new_cache() {
        let rig = build_ephemeral_rig().await;
        let scope = scope_token(None, "", false, None, &[], "");
        rig.state
            .cache
            .put(CacheEntry {
                source_text: "cached paragraph",
                target_lang: "zh",
                translated_text: "缓存里的译文",
                source_lang: "en",
                provider: "deepl",
                scope_token: &scope,
            })
            .await
            .unwrap();
        let before_cache = rig.cache_stats().await;

        rig.behavior.store(MOCK_TIMEOUT, Ordering::Relaxed);
        let translator = EngineSegmentTranslator {
            state: rig.state.clone(),
        };
        let outcome = translator
            .translate_segment("cached paragraph", "zh", None)
            .await
            .expect("全部源失败时应回退到本地缓存");
        assert_eq!(outcome.translated, "缓存里的译文");
        assert_eq!(outcome.provider.as_deref(), Some("cache"));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(rig.history_rows().await, 0);
        assert_eq!(
            rig.cache_stats().await.len(),
            before_cache.len(),
            "缓存回退不得新增缓存条目"
        );

        // 不同作用域（显式源语言变化）不命中旧缓存 → 如实返回 AllProvidersFailed
        let err = translator
            .translate_segment("cached paragraph", "zh", Some("fr"))
            .await
            .expect_err("作用域不同的缓存不得误命中");
        assert!(matches!(err, AppError::AllProvidersFailed { .. }));
        rig.teardown().await;
    }
}
