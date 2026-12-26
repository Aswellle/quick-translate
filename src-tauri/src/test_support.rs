// src-tauri/src/test_support.rs
// 仅 `#[cfg(test)]` 编译的共享测试装置：内存 SQLite + 真实 ConfigService /
// HistoryRepository / TranslationCache / PersistenceWriter + 行为可控的 Mock
// 翻译源。commands::translate 与 system::document::engine 的编排测试共用同一
// 份装配，避免两处 rig 漂移。

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use crate::error::AppError;
use crate::types::{ProviderInfo, TranslationResult};

/// Mock 翻译源：正常返回 `[译]<原文>`。
pub(crate) const MOCK_OK: u8 = 0;
/// Mock 翻译源：返回可重试的超时（整条链耗尽后归为 AllProvidersFailed）。
pub(crate) const MOCK_TIMEOUT: u8 = 1;
/// Mock 翻译源：返回 SameLanguage（调用方应转为 provider="none"）。
pub(crate) const MOCK_SAME_LANGUAGE: u8 = 2;

struct MockProvider {
    behavior: Arc<AtomicU8>,
}

#[async_trait::async_trait]
impl crate::domain::translator::TranslationProvider for MockProvider {
    async fn translate(
        &self,
        text: &str,
        target_lang: &str,
    ) -> Result<TranslationResult, AppError> {
        match self.behavior.load(Ordering::Relaxed) {
            MOCK_TIMEOUT => Err(AppError::Timeout { timeout_secs: 1 }),
            MOCK_SAME_LANGUAGE => Err(AppError::SameLanguage {
                lang: target_lang.to_string(),
            }),
            _ => Ok(TranslationResult {
                source_text: text.to_string(),
                translated_text: format!("[译]{}", text),
                detected_source_lang: "en".to_string(),
                target_lang: target_lang.to_string(),
                provider: "google".to_string(),
                duration_ms: 1,
                truncated: false,
            }),
        }
    }

    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: "google".to_string(),
            name: "Google".to_string(),
            requires_api_key: false,
            is_available: true,
        }
    }

    async fn validate_credentials(&self) -> Result<bool, AppError> {
        Ok(true)
    }
}

pub(crate) struct EphemeralTestRig {
    pub(crate) state: crate::state::AppState,
    pub(crate) persistence: Arc<crate::system::persistence::PersistenceWriter>,
    /// 控制 Mock 翻译源行为（MOCK_OK / MOCK_TIMEOUT / MOCK_SAME_LANGUAGE）。
    pub(crate) behavior: Arc<AtomicU8>,
}

impl EphemeralTestRig {
    pub(crate) async fn history_rows(&self) -> i64 {
        self.state
            .history
            .count(None, false, None, None, None)
            .await
            .unwrap()
    }

    pub(crate) async fn cache_stats(&self) -> Vec<(String, i64, i64)> {
        self.state.cache.test_entries().await
    }

    pub(crate) async fn teardown(self) {
        self.persistence.shutdown().await;
    }
}

pub(crate) async fn build_ephemeral_rig() -> EphemeralTestRig {
    use crate::domain::cache::TranslationCache;
    use crate::domain::config::ConfigService;
    use crate::domain::history::HistoryRepository;
    use crate::domain::translator::TranslationEngine;
    use crate::infra::database::{run_migrations, Db};
    use crate::infra::http_client::HttpClient;
    use crate::runtime::status::no_notifier;
    use crate::runtime::RuntimeStatus;
    use crate::system::clipboard::MonitorController;
    use crate::system::persistence::PersistenceWriter;

    let conn = rusqlite::Connection::open_in_memory().unwrap();
    run_migrations(&conn).unwrap();
    let db = Db::available(std::sync::Arc::new(tokio::sync::Mutex::new(conn)));
    let config_svc = {
        let db_for_cfg = db.clone();
        tokio::task::spawn_blocking(move || ConfigService::load(db_for_cfg))
            .await
            .unwrap()
    };
    let config = Arc::new(tokio::sync::RwLock::new(config_svc));
    {
        let mut cfg = config.write().await;
        cfg.set("sensitive_filter_enabled", "false").await.unwrap();
        cfg.set("glossary_enabled", "false").await.unwrap();
    }
    let history = Arc::new(HistoryRepository::new(db.clone()));
    let cache = Arc::new(TranslationCache::new(db.clone()));
    let monitor = Arc::new(MonitorController::new());
    let runtime = RuntimeStatus::new(monitor.clone(), no_notifier());
    let persistence = Arc::new(PersistenceWriter::spawn_without_events(
        history.clone(),
        cache.clone(),
        runtime.clone(),
    ));
    let translator = Arc::new(TranslationEngine::new(Arc::new(HttpClient::new())));
    let behavior = Arc::new(AtomicU8::new(MOCK_OK));
    translator
        .register_provider(Box::new(MockProvider {
            behavior: behavior.clone(),
        }))
        .await;
    translator.set_fallback_enabled(false).await;

    let state = crate::state::AppState {
        translator,
        config,
        history,
        cache,
        persistence: persistence.clone(),
        runtime,
        popup_watch: crate::system::popup_watch::PopupWatch::detached_for_test(),
        http_client: Arc::new(HttpClient::new()),
        coordinator: Arc::new(crate::system::translation::TranslationCoordinator::new()),
        clipboard_monitor: monitor,
        hotkeys: Arc::new(crate::system::hotkeys::HotkeyManager::new()),
        glossary: Arc::new(crate::domain::glossary::GlossaryRepository::new(db.clone())),
        glossary_sync: Arc::new(crate::system::glossary_sync::GlossarySyncStore::new(
            db.clone(),
        )),
        documents: Arc::new(crate::system::document::DocumentJobManager::new(Arc::new(
            |_| {},
        ))),
    };
    EphemeralTestRig {
        state,
        persistence,
        behavior,
    }
}
