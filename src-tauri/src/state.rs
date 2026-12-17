// src-tauri/src/state.rs
// 全局共享状态容器，通过 app.manage() 注入，command handler 通过 tauri::State<AppState> 获取

use std::sync::Arc;
use tokio::sync::RwLock;

use crate::domain::cache::TranslationCache;
use crate::domain::config::ConfigService;
use crate::domain::history::HistoryRepository;
use crate::domain::translator::TranslationEngine;
use crate::infra::http_client::HttpClient;
use crate::runtime::RuntimeStatus;
use crate::system::clipboard::MonitorController;
use crate::system::persistence::PersistenceWriter;
use crate::system::translation::TranslationCoordinator;

/// Tauri managed state
///
/// 所有字段均用 Arc 包装，Clone 仅复制引用计数，开销极低。
/// tray.rs 中的 tokio::spawn 闭包需要 'static，通过 clone 传入拥有值。
///
/// history 使用 Arc<HistoryRepository>（无外层 Mutex）：
/// HistoryRepository 内部已通过 Arc<Mutex<Connection>> 序列化所有 DB 操作，
/// 外层再加 Mutex 是多余的双重加锁，会将所有历史命令串行化到单一队列。
#[derive(Clone)]
pub struct AppState {
    pub translator: Arc<TranslationEngine>,
    pub config: Arc<RwLock<ConfigService>>,
    pub history: Arc<HistoryRepository>,
    /// 翻译结果的精确缓存：只在所有翻译源都不可用时才查（计划第 15/16 节），
    /// 让用户在离线时仍能看到之前译过的内容。
    pub cache: Arc<TranslationCache>,
    /// 历史与缓存的落盘入口。有界队列 + 单 worker（计划第 24/41 节），
    /// 调用方只入队、不等数据库。
    pub persistence: Arc<PersistenceWriter>,
    /// 统一的运行时状态：应用「现在到底怎么样」的唯一权威答案（计划第 4 节）。
    /// 界面读它，而不是自己从各种失败迹象去推测。
    pub runtime: Arc<RuntimeStatus>,
    /// 被动态浮窗的关闭看守（Phase 8b）。浮窗不抢焦点，因此失去了
    /// `onFocusChanged` 这条关闭路径，由它按前台窗口变化补上。
    pub popup_watch: Arc<crate::system::popup_watch::PopupWatch>,
    pub http_client: Arc<HttpClient>,
    /// 翻译请求的编排与代际闸门。
    /// 取代此前的 `current_translation: Arc<Mutex<Option<JoinHandle>>>` ——
    /// 单个 JoinHandle 无法回答「这个迟到的结果还属于当前请求吗」，
    /// 因此旧结果可以覆盖新结果。详见 system::translation::coordinator。
    pub coordinator: Arc<TranslationCoordinator>,
    pub clipboard_monitor: Arc<MonitorController>,
    /// 全局快捷键注册状态与动作分发（计划 Task 11）。
    /// 注册失败只记录状态，不影响应用启动。
    pub hotkeys: Arc<crate::system::hotkeys::HotkeyManager>,
    /// 本地术语表（计划 Task 10）：数据管理在此，是否真正应用于翻译
    /// 取决于 Provider 原生 glossary 能力。
    pub glossary: Arc<crate::domain::glossary::GlossaryRepository>,
    /// 语言对 → DeepL glossary_id 的同步映射（术语指纹失效后重建）。
    pub glossary_sync: Arc<crate::system::glossary_sync::GlossarySyncStore>,
    /// 文稿翻译任务管理器。与剪贴板 coordinator 是两套语义（latest-wins
    /// vs 持续推进），因此各有独立注册表；两者共用同一个 TranslationEngine。
    pub documents: Arc<crate::system::document::DocumentJobManager>,
}

impl AppState {
    /// 检查引导向导是否已完成（异步，供 async context 调用）
    pub async fn is_onboarding_complete(&self) -> bool {
        self.config
            .read()
            .await
            .get("onboarding_completed")
            .map(|v| v == "true")
            .unwrap_or(false)
    }
}
