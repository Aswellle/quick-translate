// src-tauri/src/lib.rs
// 库 crate 入口（Tauri 2 标准结构要求）
// [lib] 声明要求此文件存在；main.rs 调用 run() 启动应用

pub mod commands;
pub mod domain;
pub mod error;
pub mod infra;
pub mod runtime;
pub mod state;
pub mod system;
pub mod types;
pub mod util;

#[cfg(test)]
pub(crate) mod test_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::Manager;
use tokio::sync::{Mutex, RwLock};

use domain::config::ConfigService;
use domain::history::HistoryRepository;
use domain::translator::{build_provider, TranslationEngine, CREDENTIAL_KEYS};
use infra::{crypto, database, http_client::HttpClient};
use state::AppState;

/// 应用主入口，由 main.rs 的 fn main() 调用
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 安装 panic hook，将 panic 信息写入日志（日志系统尚未初始化时 eprintln 兜底）
    std::panic::set_hook(Box::new(|info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown location".to_string());
        tracing::error!("PANIC at {}: {}", location, payload);
        eprintln!("PANIC at {}: {}", location, payload);
    }));

    let builder = tauri::Builder::default()
        // ── 单实例保护（必须最先注册）──────────────────────────────────────
        // 两个实例会争用同一个 WebView2 用户数据目录：安装器「运行程序」
        // 勾选项启动新实例时，若旧实例仍在（更新安装、手动双击、自启重叠），
        // 向导/浮窗等窗口创建会偶发失败。第二个实例在此回调后自动退出。
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(wizard) = app.get_webview_window("onboarding") {
                system::window_util::show_and_focus(&wizard);
            }
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![]),
        ));
    // 原生文件/目录对话框：历史导出的保存路径选择（Rust 侧调用，不暴露
    // 前端 invoke 面）。插件经 rfd/muda 静态导入 TaskDialogIndirect，依赖
    // Common-Controls v6 清单——测试可执行文件的清单由 build.rs 统一提供，
    // 这里保持无条件注册。
    let builder = builder.plugin(tauri_plugin_dialog::init());
    // 全局快捷键（计划 Task 11）：Rust 侧注册与分发，前端只编辑加速键并
    // 读取注册状态。具体注册在 setup 中按配置执行 —— 单个快捷键被占用
    // 只记录状态，不影响应用启动。
    let builder = builder.plugin(tauri_plugin_global_shortcut::Builder::new().build());
    builder
        // ── 关闭窗口时隐藏而非退出进程 ──────────────────────────────────────
        // Tauri 2 默认：最后一个窗口关闭 → 进程退出。
        // QuickTranslate 是系统托盘应用，窗口仅是辅助 UI，不应控制进程生命周期。
        // on_window_close_requested 返回 false 阻止关闭，改为 hide()。
        .on_window_event(|window, event| {
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    let label = window.label();
                    if label == "onboarding" {
                        // 向导窗口关闭时预创建 popup 窗口句柄（保持隐藏，后续翻译时再显示）
                        tracing::info!("[on_window_event] onboarding 关闭，准备隐藏态 popup 窗口");
                        let app_h = window.app_handle();
                        system::translation_flow::ensure_popup_window(app_h);
                        let _ = window.close();
                        tracing::info!("[on_window_event] onboarding 已关闭");
                    } else {
                        // popup 窗口正常关闭（由 hide_popup command 控制），
                        // settings/history 窗口 × 按钮 → 隐藏而非销毁
                        tracing::info!(
                            "[on_window_event] {} 窗口 close 请求，prevent_close+hide",
                            label
                        );
                        api.prevent_close();
                        let _ = window.hide();
                    }
                }
                tauri::WindowEvent::ScaleFactorChanged { .. } if window.label() == "manual" => {
                    // 跨 DPI 显示器拖动或系统缩放变化：若窗口当前可见则重新按工作区贴右，
                    // 防止沿用旧显示器像素尺寸导致高度超出新工作区、底部压到任务栏。
                    if window.is_visible().unwrap_or(false) {
                        if let Some(wv) = window.app_handle().get_webview_window("manual") {
                            system::tray::redock_manual_window(&wv);
                        }
                    }
                }
                tauri::WindowEvent::ScaleFactorChanged { .. } if window.label() == "popup" => {
                    // 跨 DPI 显示器或系统缩放变化：走统一幂等材质入口（签名未变零原生写入，
                    // 若配置已在别处变化则顺手同步；不改动 popup 的位置/尺寸看守逻辑）。
                    let app_h = window.app_handle();
                    if let Some(wv) = app_h.get_webview_window("popup") {
                        let req = system::translation_flow::material_request_from_theme_config(
                            system::translation_flow::read_material_theme_config(app_h),
                            wv.theme().ok() == Some(tauri::Theme::Dark),
                        );
                        system::window_effects::apply_popup_material(&wv, req);
                    }
                }
                tauri::WindowEvent::ThemeChanged(os_theme) if window.label() == "popup" => {
                    // 系统深浅色变化：仅当应用主题为「跟随系统」时同步原生 dark hint / appearance
                    // （前端 `.dark` 由 matchMedia 与轮询自行维护，后端不覆盖应用指定主题）。
                    let app_h = window.app_handle();
                    if let Some(wv) = app_h.get_webview_window("popup") {
                        if let Some((theme_cfg, _)) =
                            system::translation_flow::read_material_theme_config(app_h)
                        {
                            if theme_cfg == "system" {
                                system::window_effects::sync_popup_theme(
                                    &wv,
                                    *os_theme == tauri::Theme::Dark,
                                    true,
                                );
                            }
                        }
                    }
                }
                tauri::WindowEvent::Moved(pos) if window.label() == "popup" => {
                    // Windows 模态拖拽吞掉 WebView mouseup，纯拖拽无法依赖前端
                    // 上报；统一在 Moved 里捕获用户拖动（程序性 set_position 已排除）
                    let scale = window.scale_factor().unwrap_or(1.0);
                    system::popup_geometry::on_window_moved((
                        pos.x as f64 / scale,
                        pos.y as f64 / scale,
                    ));
                }
                _ => {}
            }
        })
        .setup(|app| {
            let app_handle = app.handle().clone();

            // ── 数据目录解析（e2e/开发隔离）─────────────────────────────────
            // 设置 QUICKTRANSLATE_APP_DATA_DIR 时，应用数据（SQLite/日志/
            // 密钥/配置）与 WebView2 用户数据全部落在指定目录 —— 测试进程
            // 与真实用户数据彻底隔离；不设置时行为与从前完全一致。
            let isolated_root = isolated_data_root();

            // ── Step 0: WebView2 用户数据目录清理 ─────────────────────────────
            // 必须在任何 webview 进程创建之前执行（否则缓存文件被锁定删不掉）。
            // EBWebView 下 GPU/磁盘缓存无上限累积（Tauri#8145 / WebView2Feedback#4410），
            // 长期使用可膨胀至数 GB；这些目录全部可再生，删除无损。
            let ebwebview_dir = match &isolated_root {
                Some(root) => root.join("EBWebView"),
                None => app
                    .path()
                    .app_local_data_dir()
                    .expect("无法获取 Local Data 目录")
                    .join("EBWebView"),
            };
            cleanup_webview_cache(&ebwebview_dir);

            // ── Step 1: 初始化基础设施层 ──────────────────────────────────────
            let app_data_dir = match &isolated_root {
                Some(root) => root.clone(),
                None => app.path().app_data_dir().expect("无法获取 App Data 目录"),
            };

            // 日志系统需要 app_data_dir，在此初始化
            init_logging(&app_data_dir);

            tracing::info!("App Data 目录: {:?}", app_data_dir);

            // ── 启动韧性分级（计划第 26 节）────────────────────────────────
            // 数据库初始化失败是 Recoverable 故障：log + 降级 + 继续启动。
            // 历史与缓存功能降级（读空、写拒绝），翻译主链路完全不受影响。
            // 真正 Critical 的只有 Tauri runtime 本身起不来。
            let db = match database::init_db(&app_data_dir) {
                Ok(conn) => {
                    let db = database::Db::available(Arc::new(Mutex::new(conn)));
                    tracing::info!("[setup] 数据库初始化成功");
                    db
                }
                Err(e) => {
                    tracing::error!(
                        event = "database_init_failed",
                        "数据库初始化失败，历史/缓存功能降级，进程继续启动: {}",
                        e
                    );
                    database::Db::unavailable()
                }
            };
            let http_client = Arc::new(HttpClient::new());

            // 初始化机器绑定随机密钥（必须在 ConfigService::load 之前，确保
            // 加解密使用新版密钥；旧密钥数据会在 load 中自动迁移）。
            // 密钥文件损坏/不可写由 init 内部降级处理（重新生成或临时密钥），
            // 不再用 expect 中止启动。
            if let Err(e) = crypto::init_per_install_secret(&app_data_dir) {
                tracing::error!(
                    event = "machine_secret_init_failed",
                    "机器密钥初始化失败（加密功能降级）: {}",
                    e
                );
            }

            // ── Step 2: 初始化 Domain 层 ─────────────────────────────────────
            let config = ConfigService::load(db.clone());
            let config = Arc::new(RwLock::new(config));
            // 无外层 Mutex：HistoryRepository 内部已有 Arc<Mutex<Connection>>，双重加锁无益
            let history = Arc::new(HistoryRepository::new(db.clone()));
            let cache = Arc::new(domain::cache::TranslationCache::new(db.clone()));
            // 缓存开关是持久化配置：按已保存的值初始化活体实例。
            // 键缺失（升级上来的旧库）按默认开启处理，与 AppConfig::default 一致。
            cache.set_enabled(
                config.blocking_read().get("cache_enabled").as_deref() != Some("false"),
            );

            // ── Step 3: 注册翻译源 ────────────────────────────────────────────
            let translator = TranslationEngine::new(http_client.clone());

            // 凭证按 CREDENTIAL_KEYS 统一取；注册顺序即 fallback 默认优先级。
            // 与设置面板改 Key 的路径共用同一份字段定义，不会出现「加了字段
            // 却只改了一处」。CREDENTIAL_KEYS 的字段名就是配置 key。
            let creds_by_provider: Vec<(String, std::collections::HashMap<String, String>)> = {
                let cfg = config.blocking_read();
                CREDENTIAL_KEYS
                    .iter()
                    .map(|(id, keys)| {
                        let creds = keys
                            .iter()
                            .map(|k| ((*k).to_string(), cfg.get_credential(k)))
                            .collect();
                        ((*id).to_string(), creds)
                    })
                    .collect()
            };

            tauri::async_runtime::block_on(async {
                for (id, creds) in creds_by_provider {
                    match build_provider(&id, &creds, http_client.clone()) {
                        Ok(provider) => translator.register_provider(provider).await,
                        Err(e) => {
                            // 单个翻译源构造失败不该拖垮启动：跳过它，其余照常注册
                            tracing::error!("翻译源 {} 构造失败，已跳过: {}", id, e);
                        }
                    }
                }

                let active_provider = config
                    .read()
                    .await
                    .get("provider")
                    .unwrap_or_else(|| "google".to_string());
                let _ = translator.set_active_provider(&active_provider).await;

                let fallback = config
                    .read()
                    .await
                    .get("fallback_enabled")
                    .map(|v| v == "true")
                    .unwrap_or(true);
                translator.set_fallback_enabled(fallback).await;
            });

            let translator = Arc::new(translator);

            // ── Step 4: 组装全局状态 ─────────────────────────────────────────
            // 启动剪贴板监控（读取配置决定初始是否暂停）
            let clipboard_monitor_enabled = config
                .blocking_read()
                .get("clipboard_monitor_enabled")
                .map(|v| v == "true")
                .unwrap_or(true);
            tracing::info!(
                "[setup] clipboard_monitor_enabled={} (from config)",
                clipboard_monitor_enabled
            );
            let monitor = Arc::new(system::clipboard::start_monitor(app_handle.clone()));
            if !clipboard_monitor_enabled {
                tracing::info!("[setup] 调用 monitor.suspend()（config 为 false）");
                monitor.suspend();
            }

            // ── Step 4.5: 运行时状态层（计划第 4 节）────────────────────────
            // 构造顺序有依赖：runtime 需要 controller 才能派生剪贴板健康，
            // 而 controller 需要在 runtime 建好之后才能接上（二者互相引用）。
            let runtime = runtime::RuntimeStatus::new(monitor.clone(), {
                let handle = app_handle.clone();
                Arc::new(move |snapshot: &runtime::RuntimeStatusSnapshot| {
                    use tauri::Emitter;
                    let _ = handle.emit("runtime-status-changed", snapshot);

                    // 托盘菜单一旦设定就是静态的，状态变了必须重建 ——
                    // 否则用户看到的永远是上一次重建时的状态。
                    // 这里只会在状态**真的变了**时被调到（RuntimeStatus
                    // 内部有指纹去重），所以不会变成高频重建。
                    let tray_handle = handle.clone();
                    tauri::async_runtime::spawn(async move {
                        system::tray::refresh_menu(&tray_handle).await;
                    });
                })
            });
            monitor.attach_runtime(runtime.clone());

            // 存储降级也要让运行时层知道：托盘/设置显示「部分功能异常」，
            // 而不是让用户从「历史是空的」自行猜测（计划第 4/26 节）。
            if !db.is_available() {
                runtime.report_storage(
                    crate::runtime::ComponentState::Degraded,
                    Some("STORAGE_UNAVAILABLE"),
                );
            }

            // 历史与缓存的写入统一走这一条有界队列 + 单 worker（计划第 24 节）
            let persistence = Arc::new(system::persistence::PersistenceWriter::spawn(
                app_handle.clone(),
                history.clone(),
                cache.clone(),
                runtime.clone(),
            ));

            // 被动态浮窗的关闭看守（Phase 8b）：浮窗不抢焦点后就失去了
            // onFocusChanged 这条关闭路径，由它按前台窗口变化补上。
            // 一条常驻线程，未显示浮窗时不动作。
            let popup_watch = system::popup_watch::PopupWatch::start(app_handle.clone());

            let hotkeys = Arc::new(system::hotkeys::HotkeyManager::new());
            let glossary = Arc::new(domain::glossary::GlossaryRepository::new(db.clone()));
            let glossary_sync = Arc::new(system::glossary_sync::GlossarySyncStore::new(db.clone()));
            // 文稿任务管理器：事件直接桥到 Tauri 事件总线（job_id + revision）
            let documents = commands::document::build_manager(app_handle.clone());

            let app_state = AppState {
                translator,
                config: config.clone(),
                history,
                cache,
                persistence,
                runtime,
                popup_watch,
                http_client,
                coordinator: Arc::new(system::translation::TranslationCoordinator::new()),
                clipboard_monitor: monitor,
                hotkeys: hotkeys.clone(),
                glossary,
                glossary_sync,
                documents,
            };
            app.manage(app_state);

            // 全局快捷键按持久化配置注册：单个注册失败（被其他应用占用、
            // 语法非法）只写状态与日志，绝不影响启动（计划 Task 11）。
            {
                let cfg = config.blocking_read().get_all();
                hotkeys.register_from_config(&app_handle, &cfg);
            }

            // 托盘初始化失败同样是 Recoverable（计划第 26 节）：
            // 托盘是入口之一，但翻译、剪贴板、浮窗不依赖它。log + 继续启动，
            // 用户仍可通过浮窗完成翻译，重启后托盘通常能恢复。
            if let Err(e) = system::tray::init(&app_handle) {
                tracing::error!(
                    event = "tray_init_failed",
                    "系统托盘初始化失败，功能降级（翻译/浮窗不受影响）: {}",
                    e
                );
            }

            // 启动后 5s 后台静默检查更新
            let update_handle = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                system::updater::check_and_notify(&update_handle).await;
            });

            // 首次启动：立即显示居中向导窗口（独立于剪贴板状态，popup 窗口
            // 此时通常尚未创建，App.tsx 的挂载检查鞭长莫及）。
            // 此前是一次性 spawn 且 `let _ =` 吞掉创建失败 —— 向导窗口偶发
            // 创建失败时首启就永远没有向导，也没有日志可查。这里改为有限
            // 重试：每次都记录结果，向导真正打开（或确认已完成）才停止。
            let onboarding_handle = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                for attempt in 1..=3u32 {
                    // 递增间隔：给托盘/窗口初始化让路，也错开与前端并发检测的竞争
                    tokio::time::sleep(std::time::Duration::from_millis(300 * u64::from(attempt)))
                        .await;
                    let complete = onboarding_handle
                        .state::<crate::state::AppState>()
                        .is_onboarding_complete()
                        .await;
                    if complete {
                        tracing::info!("[setup] onboarding 已完成，无需打开向导");
                        return;
                    }
                    match commands::system::open_onboarding_window(onboarding_handle.clone()).await
                    {
                        Ok(()) => {
                            tracing::info!("[setup] 引导向导窗口已打开（第 {} 次尝试）", attempt);
                            return;
                        }
                        Err(e) => {
                            tracing::error!("[setup] 打开引导向导失败（第 {} 次）: {}", attempt, e);
                        }
                    }
                }
            });

            tracing::info!("QuickTranslate 初始化完成，剪贴板监控已启动");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::translate::translate_text,
            commands::translate::translate_filtered_text,
            commands::translate::list_providers,
            commands::translate::get_provider_status,
            commands::translate::validate_provider,
            commands::translate::validate_provider_with_credentials,
            commands::config::get_config,
            commands::config::get_credential_recovery_needed,
            commands::config::set_config,
            commands::config::set_config_batch,
            commands::config::clear_provider_credentials,
            commands::history::query_history,
            commands::history::count_history,
            commands::history::get_history_filter_options,
            commands::history::clear_history,
            commands::history::clear_translation_cache,
            commands::history::delete_history_record,
            commands::history::toggle_star_record,
            commands::history::export_history,
            commands::history::get_stats,
            commands::history::get_stats_range,
            commands::history::export_history_to_file,
            commands::history::choose_export_dir,
            commands::system::copy_to_clipboard,
            commands::system::hide_popup,
            commands::system::activate_popup,
            commands::system::remember_popup_position_now,
            commands::system::reset_popup_position,
            commands::system::set_popup_theme,
            commands::system::set_popup_transparency,
            commands::system::get_popup_material_status,
            commands::system::resize_popup,
            commands::system::get_app_version,
            commands::system::notify_toast,
            commands::system::dismiss_toast,
            commands::system::get_autostart,
            commands::system::set_autostart,
            commands::system::check_onboarding,
            commands::system::complete_onboarding,
            commands::system::open_onboarding_window,
            commands::system::open_url,
            commands::system::open_settings_window,
            commands::system::open_manual_window,
            commands::system::set_clipboard_monitor_enabled,
            commands::system::get_popup_geometry,
            commands::system::get_hotkey_status,
            commands::glossary::list_glossary_entries,
            commands::glossary::create_glossary_entry,
            commands::glossary::update_glossary_entry,
            commands::glossary::delete_glossary_entry,
            commands::glossary::clear_glossary,
            commands::glossary::import_glossary_json,
            commands::glossary::import_glossary_csv,
            commands::glossary::export_glossary_json,
            commands::glossary::export_glossary_csv,
            commands::system::get_runtime_status,
            commands::system::get_runtime_diagnostics,
            commands::document::pick_document_file,
            commands::document::import_document_from_path,
            commands::document::create_text_document_job,
            commands::document::start_document_job,
            commands::document::allow_document_sensitive,
            commands::document::pause_document_job,
            commands::document::resume_document_job,
            commands::document::cancel_document_job,
            commands::document::retry_document_job,
            commands::document::get_document_job,
            commands::document::list_document_jobs,
            commands::document::discard_document_job,
            commands::document::get_document_segments,
            commands::document::render_document_export,
            commands::document::export_document_to_file,
        ])
        .build(tauri::generate_context!())
        .expect("QuickTranslate 启动失败")
        .run(|app_handle, event| {
            // 正常退出前给落盘队列一个排空机会：Tokio runtime 可能先于
            // worker 销毁，最后一次翻译的历史/缓存会丢。2s 超时由
            // PersistenceWriter::shutdown 内部兜底。
            if let tauri::RunEvent::Exit = event {
                let state = app_handle.state::<crate::state::AppState>();
                let persistence = state.persistence.clone();
                // 文稿任务先取消：它们可能在等一个网络请求，不取消的话
                // 退出会被拖到请求超时（最长 8s 预算）。取消是同步的
                // （CancellationToken），不需要等待任务结束 —— 迟到结果
                // 本来就会被丢弃。
                tauri::async_runtime::block_on(async {
                    state.documents.cancel_all().await;
                    persistence.shutdown().await;
                });
            }
        });
}

/// e2e/开发隔离根目录：环境变量 QUICKTRANSLATE_APP_DATA_DIR 非空时返回
/// Some(目录)，应用数据（SQLite/日志/密钥/配置）与 WebView2 用户数据都
/// 落在其下；None = 正常路径，行为与从前一致。测试进程绝不能碰真实
/// 用户数据 —— 这一个开关就是隔离的全部。
pub(crate) fn isolated_data_root() -> Option<PathBuf> {
    resolve_isolated_root(std::env::var("QUICKTRANSLATE_APP_DATA_DIR").ok())
}

/// 纯函数形态（便于测试）：非空白值 → 归一化的目录路径。
///
/// **隔离失败必须 fail closed**：环境变量已显式要求隔离，却无法创建目录时，
/// 绝不能回退到真实用户数据目录。回退会让测试进程读写真实 SQLite、日志、
/// 机器密钥与 WebView2 配置 —— 一次目录权限错误就足以污染用户数据。
/// 这里直接 panic，让测试/开发进程立即失败并暴露问题。
fn resolve_isolated_root(env_value: Option<String>) -> Option<PathBuf> {
    let trimmed = env_value?.trim().to_string();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(&trimmed);
    if let Err(e) = std::fs::create_dir_all(&path) {
        tracing::error!(
            event = "isolated_data_dir_create_failed",
            "[e2e] 隔离数据目录创建失败，拒绝回退真实用户数据目录: {}",
            e
        );
        panic!(
            "[e2e] 隔离数据目录创建失败，拒绝回退真实用户数据目录: {} ({})",
            path.display(),
            e
        );
    }
    Some(path)
}

/// WebView2 用户数据目录：隔离模式下落在隔离根下（与 setup 的清理目标
/// 一致），否则 None（用 Tauri 默认位置）。窗口构建点用它决定是否调用
/// `data_directory`。
pub(crate) fn isolated_webview_dir() -> Option<PathBuf> {
    isolated_data_root().map(|root| root.join("EBWebView"))
}

/// 删除 WebView2 用户数据目录下可再生的缓存子目录（磁盘体积控制）。
///
/// 必须在任何 webview 创建之前调用；删除失败（文件被占用）只告警不阻塞启动。
/// 保留 `Default/` 根目录下的 profile 数据（Local Storage 等），只清纯缓存。
fn cleanup_webview_cache(ebwebview_dir: &Path) {
    const VOLATILE_DIRS: &[&str] = &[
        "GrShaderCache",
        "ShaderCache",
        "GPUCache",
        "BrowserMetrics",
        "GPUPersistentCache",
        "DawnWebGPUCache",
        "DawnGraphiteCache",
        "Default/Cache",
        "Default/Code Cache",
        "Default/GPUCache",
        "Default/DawnWebGPUCache",
        "Default/DawnGraphiteCache",
    ];
    for rel in VOLATILE_DIRS {
        let dir = ebwebview_dir.join(rel);
        if !dir.exists() {
            continue;
        }
        match std::fs::remove_dir_all(&dir) {
            Ok(_) => tracing::info!("[cleanup_webview_cache] 已删除缓存目录: {}", rel),
            Err(e) => tracing::warn!("[cleanup_webview_cache] 删除 {} 失败: {}", rel, e),
        }
    }
}

/// 初始化日志系统（stdout + 持久化滚动文件）
fn init_logging(app_data_dir: &Path) {
    use tracing_appender::rolling;
    use tracing_subscriber::{fmt, layer::SubscriberExt, EnvFilter, Registry};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let stdout_layer = fmt::layer()
        .with_target(false)
        .with_thread_ids(false)
        .compact();

    let logs_dir = app_data_dir.join("logs");
    // 用 Builder 显式限定 max_log_files：`rolling::daily()` 简写永不清理旧日志，
    // 日滚动文件会无限累积。保留最近 14 天。
    //
    // 日志文件是诊断增强，不是启动前提：目录不可写（只读用户目录、磁盘满）
    // 时降级为 stdout-only，不能让整个应用在 setup 阶段 panic。
    let file_layer = match rolling::Builder::new()
        .rotation(rolling::Rotation::DAILY)
        .filename_prefix("quicktranslate.log")
        .max_log_files(14)
        .build(&logs_dir)
    {
        Ok(file_appender) => {
            let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
            // guard 必须活到进程结束；泄漏是刻意的，避免析构时丢弃队列
            std::mem::forget(guard);
            Some(
                fmt::layer()
                    .with_target(true)
                    .with_thread_ids(true)
                    .with_ansi(false)
                    .with_writer(non_blocking),
            )
        }
        Err(e) => {
            eprintln!(
                "[logging] 无法创建日志文件（{}），本次运行仅输出到 stdout: {}",
                logs_dir.display(),
                e
            );
            None
        }
    };

    let subscriber = Registry::default()
        .with(filter)
        .with(stdout_layer)
        .with(file_layer);

    if let Err(e) = tracing::subscriber::set_global_default(subscriber) {
        // 测试或嵌入场景可能已安装 subscriber；保持启动而不是 panic。
        eprintln!("[logging] 无法安装全局日志订阅器，继续启动: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 隔离目录解析：非空值归一化为路径，空白值与未设置退回正常路径。
    /// （env 的全局性使直接 set_var 在并行测试里会互相污染 —— 覆盖面
    /// 由纯函数形态承担。）
    #[test]
    fn resolve_isolated_root_normalizes_and_falls_back() {
        assert_eq!(
            resolve_isolated_root(Some("  D:/tmp/qt-e2e  ".to_string())),
            Some(PathBuf::from("D:/tmp/qt-e2e"))
        );
        assert_eq!(resolve_isolated_root(Some("   ".to_string())), None);
        assert_eq!(resolve_isolated_root(None), None);
    }

    /// 隔离目录无法创建时必须 fail closed：panic 好过回退到真实用户数据。
    #[test]
    fn resolve_isolated_root_fails_closed_when_directory_cannot_be_created() {
        let dir = std::env::temp_dir().join(format!("qt_isolated_fail_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let not_a_dir = dir.join("blocked");
        std::fs::write(&not_a_dir, b"x").unwrap();

        let result = std::panic::catch_unwind(|| {
            resolve_isolated_root(Some(not_a_dir.to_string_lossy().to_string()))
        });

        assert!(
            result.is_err(),
            "隔离目录创建失败时必须终止启动，而不是回退真实路径"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 运行时创建的每个窗口都必须在默认 capability 的 windows 列表里，
    /// 否则该窗口拿不到 core:event:allow-listen 等权限。手动翻译窗口曾因此
    /// 收不到 config-changed / toast。
    #[test]
    fn default_capability_covers_every_runtime_window_label() {
        let raw = include_str!("../capabilities/default.json");
        let value: serde_json::Value = serde_json::from_str(raw).unwrap();
        let windows: Vec<&str> = value["windows"]
            .as_array()
            .expect("capability.windows 必须是数组")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for label in ["popup", "settings", "history", "onboarding", "manual"] {
            assert!(
                windows.contains(&label),
                "capability 缺少窗口 {label}，该窗口将没有事件/窗口权限"
            );
        }

        let permissions: Vec<&str> = value["permissions"]
            .as_array()
            .expect("capability.permissions 必须是数组")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(permissions.contains(&"core:event:allow-listen"));
        assert!(
            !permissions.contains(&"core:default"),
            "core:default 会展开出 core:event:default（含 allow-emit），必须显式列举"
        );
        assert!(
            !permissions.contains(&"core:event:allow-emit")
                && !permissions.contains(&"core:event:allow-emit-to"),
            "前端没有 emit 需求；保留该权限会让任意窗口伪造全局事件"
        );
    }
}
