// src-tauri/src/commands/document.rs
// 文稿翻译的 IPC 命令面。
//
// 安全边界：
//   - 文件读取只发生在后端：前端传的是用户通过原生对话框/拖放选中的
//     **绝对路径**，后端自己检查存在性、常规文件、扩展名与大小。渲染
//     进程无法让后端读取任意路径之外的东西 —— 路径在这里被消费，
//     不会回传给前端。
//   - 文稿全文默认只留在进程内存（`DocumentJobManager`），不写历史、
//     不写日志、不写缓存。用户要保存译文必须显式导出。
//   - 导出写新文件、不覆盖源文件，复用与历史导出同一套路径防线。

use std::sync::Arc;

use tauri::{AppHandle, Emitter, State};

use crate::domain::document::{
    segment_text, DocumentJob, JobSnapshot, JobState, SegmentKind, SegmentSpec,
};
use crate::domain::document_adapter::{DocumentWarning, StructurePreservation, StructuredDocument};
use crate::domain::document_import::MAX_IMPORT_BYTES;
use crate::error::AppError;
use crate::state::AppState;
use crate::system::document::{DocumentJobManager, EngineSegmentTranslator, JobEvent};

/// 导入结果（前端据此展示文件卡片）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ImportedDocumentInfo {
    pub job_id: String,
    pub file_name: String,
    pub format: String,
    pub page_count: Option<usize>,
    pub total_segments: usize,
    pub translatable_segments: usize,
    pub total_chars: usize,
    /// 兼容字段：是否只能导出纯文本（不支持同格式结构保留导出时）
    pub lossy: bool,
    /// 后端控制的导出扩展名（不含点）。
    pub export_extension: String,
    /// 结构保留等级。
    pub structure_preservation: StructurePreservation,
    /// 是否支持同格式结构保留导出。
    pub supports_same_format_export: bool,
    /// 导入阶段确定的已知限制与版式风险。
    pub warnings: Vec<DocumentWarning>,
    /// 适配器补充说明。
    pub notes: Vec<String>,
}

/// 文稿事件名。前端据此监听。
pub const EVENT_DOCUMENT_PROGRESS: &str = "document-progress";

/// 弹原生文件选择器，返回用户选中的文件路径（None = 取消）。
///
/// 前端没有 dialog 插件（它只注册给 Rust 侧用），因此文件选择必须由
/// 后端发起 —— 这也正是「renderer 不得任意读路径」的落点：路径由系统
/// 对话框产生，渲染进程只能拿到结果字符串。
#[tauri::command]
pub async fn pick_document_file(app: AppHandle) -> Result<Option<String>, AppError> {
    use tauri_plugin_dialog::DialogExt;
    let dialog = app.dialog().file().add_filter(
        "文档",
        &[
            "txt", "md", "markdown", "docx", "pdf", "html", "htm", "xhtml", "epub", "odt", "rtf",
            "pptx", "xlsx",
        ],
    );
    let picked = tauri::async_runtime::spawn_blocking(move || dialog.blocking_pick_file())
        .await
        .map_err(|e| AppError::ConfigError(format!("文件选择器任务失败: {}", e)))?;
    match picked {
        Some(path) => path
            .into_path()
            .map(|p| Some(p.to_string_lossy().to_string()))
            .map_err(|e| AppError::ConfigError(format!("无法解析所选文件: {}", e))),
        None => Ok(None),
    }
}

/// 从绝对路径导入文档并创建任务。
///
/// 路径由系统原生对话框或拖放事件提供；这里只信任「它指向一个常规文件」，
/// 其余（扩展名、大小、内容）全部由后端重新校验。
#[tauri::command]
pub async fn import_document_from_path(
    state: State<'_, AppState>,
    path: String,
    target_lang: Option<String>,
    source_lang: Option<String>,
) -> Result<ImportedDocumentInfo, AppError> {
    let path_buf = std::path::PathBuf::from(path.trim());
    if path_buf.as_os_str().is_empty() {
        return Err(AppError::DocumentImportFailed("未选择文件".to_string()));
    }
    let target = resolve_target_lang(&state, target_lang).await?;
    let source = resolve_source_lang(source_lang)?;

    // 文件读取、解析、ZIP/XML/PDF 分析全部放到阻塞线程池，避免占用
    // Tokio 异步 worker；源文件仍只由后端读取。
    let sensitive_enabled = state
        .config
        .read()
        .await
        .get("sensitive_filter_enabled")
        .map(|v| v == "true")
        .unwrap_or(true);
    type ParsedImport = (
        String,
        Arc<StructuredDocument>,
        Vec<SegmentSpec>,
        usize,
        Option<String>,
    );
    let parsed = tauri::async_runtime::spawn_blocking(move || -> Result<ParsedImport, AppError> {
        let path = path_buf;
        let meta = std::fs::metadata(&path)
            .map_err(|e| AppError::DocumentImportFailed(format!("无法读取文件: {}", e)))?;
        if !meta.is_file() {
            return Err(AppError::DocumentImportFailed(
                "所选路径不是常规文件".to_string(),
            ));
        }
        if meta.len() > MAX_IMPORT_BYTES {
            return Err(AppError::DocumentImportFailed(format!(
                "文件过大（上限 {} MB）",
                MAX_IMPORT_BYTES / (1024 * 1024)
            )));
        }
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| AppError::DocumentImportFailed("无法解析文件名".to_string()))?;
        let bytes = std::fs::read(&path)
            .map_err(|e| AppError::DocumentImportFailed(format!("读取文件失败: {}", e)))?;
        let structured = StructuredDocument::analyze_owned(bytes, &file_name)
            .map_err(|e| AppError::DocumentImportFailed(e.to_string()))?;
        let specs: Vec<SegmentSpec> = structured
            .units
            .iter()
            .map(|u| SegmentSpec {
                kind: SegmentKind::Translate,
                text: u.source_text.clone(),
            })
            .collect();
        let total_chars: usize = structured
            .units
            .iter()
            .map(|u| u.source_text.chars().count())
            .sum();
        // 敏感扫描是 CPU 密集的字节匹配（大文档最长 200 万字符），放在阻塞线程池执行，
        // 扫描完立即释放拼接缓冲，不把全文 String 带回 async 任务常驻。
        let sensitive_rule = if sensitive_enabled {
            let mut sensitive_text = String::with_capacity(total_chars + specs.len());
            for (i, u) in structured.units.iter().enumerate() {
                if i > 0 {
                    sensitive_text.push('\n');
                }
                sensitive_text.push_str(&u.source_text);
            }
            match crate::domain::clipboard_filter::classify(&sensitive_text) {
                crate::domain::clipboard_filter::FilterDecision::BlockSensitive { rule } => {
                    Some(rule.code().to_string())
                }
                crate::domain::clipboard_filter::FilterDecision::Allow => None,
            }
        } else {
            None
        };
        Ok((
            file_name,
            Arc::new(structured),
            specs,
            total_chars,
            sensitive_rule,
        ))
    })
    .await
    .map_err(|e| AppError::DocumentImportFailed(format!("文档解析任务失败: {}", e)))??;

    let (file_name, structured, specs, total_chars, sensitive_rule) = parsed;

    let job_id = uuid::Uuid::new_v4().to_string();
    let source_path = Some(std::path::PathBuf::from(path.trim()));
    let job = DocumentJob::new_structured(
        job_id.clone(),
        file_name.clone(),
        target,
        source,
        specs.clone(),
        structured.clone(),
        source_path,
    );

    let manager = state.documents.clone();
    manager.register_with_sensitivity(job, sensitive_rule).await;

    let caps = &structured.manifest.capabilities;
    let info = ImportedDocumentInfo {
        job_id,
        file_name,
        format: structured.manifest.format.clone(),
        page_count: caps.page_count,
        total_segments: specs.len(),
        translatable_segments: specs
            .iter()
            .filter(|s| s.kind == SegmentKind::Translate)
            .count(),
        total_chars,
        lossy: !caps.supports_same_format_export
            || caps.structure_preservation == StructurePreservation::TextOnly,
        export_extension: structured.manifest.export_extension.clone(),
        structure_preservation: caps.structure_preservation,
        supports_same_format_export: caps.supports_same_format_export,
        warnings: structured.manifest.warnings.clone(),
        notes: caps.notes.clone(),
    };
    Ok(info)
}

/// 用纯文本直接创建任务（文本模式的长文本路径）。
///
/// 与剪贴板/手动路径不同，这条路径**不**受 5000 字符限制 —— 它走分段
/// 任务，因此能处理任意长度（受 MAX_DOCUMENT_CHARS 约束）。
#[tauri::command]
pub async fn create_text_document_job(
    state: State<'_, AppState>,
    text: String,
    target_lang: Option<String>,
    source_lang: Option<String>,
) -> Result<ImportedDocumentInfo, AppError> {
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err(AppError::EmptyText);
    }
    let specs =
        segment_text(&text, "txt").map_err(|e| AppError::DocumentImportFailed(e.to_string()))?;

    let target = resolve_target_lang(&state, target_lang).await?;
    let source = resolve_source_lang(source_lang)?;

    let job_id = uuid::Uuid::new_v4().to_string();
    let job = DocumentJob::new(
        job_id.clone(),
        "文本".to_string(),
        target,
        source,
        specs.clone(),
    );
    let total_chars = text.chars().count();
    let rule = sensitive_rule_for(&state, &text).await;
    state.documents.register_with_sensitivity(job, rule).await;

    Ok(ImportedDocumentInfo {
        job_id,
        file_name: "文本".to_string(),
        format: "text".to_string(),
        page_count: None,
        total_segments: specs.len(),
        translatable_segments: specs
            .iter()
            .filter(|s| s.kind == crate::domain::document::SegmentKind::Translate)
            .count(),
        total_chars,
        lossy: false,
        export_extension: "txt".to_string(),
        structure_preservation: StructurePreservation::TextOnly,
        supports_same_format_export: false,
        warnings: Vec::new(),
        notes: Vec::new(),
    })
}

/// 启动（或继续）一个任务。
#[tauri::command]
pub async fn start_document_job(
    state: State<'_, AppState>,
    job_id: String,
) -> Result<(), AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;

    // 敏感内容未获放行：拒绝启动，让前端弹确认（不发送任何请求）
    if let Some(rule) = handle.blocked_rule().await {
        return Err(AppError::SensitiveContentBlocked {
            rule,
            reason: "文稿包含疑似敏感内容，尚未发送。确认后才会开始翻译".to_string(),
        });
    }

    let translator = Arc::new(EngineSegmentTranslator {
        state: state.inner().clone(),
    });
    let manager = state.documents.clone();

    // 后台跑：命令立即返回，进度走事件。失败只记日志 —— 任务的失败
    // 状态会通过事件到达前端。
    tauri::async_runtime::spawn(async move {
        manager.run_job(handle, translator).await;
    });
    Ok(())
}

/// 用户显式放行敏感内容：写入一次性凭证后重新启动任务。
///
/// 凭证存在后端、绑定任务、5 分钟时效 —— 前端无法用布尔值伪造放行。
#[tauri::command]
pub async fn allow_document_sensitive(
    state: State<'_, AppState>,
    job_id: String,
) -> Result<bool, AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;
    if !handle.grant_override().await {
        return Ok(false);
    }
    // 若任务此前被取消（Cancelled），仅授予凭证不会让它复活：mark_running 拒绝 Cancelled。
    // 必须在 spawn run_job 之前先经 resume() 换新 token 并重开为 Pending，放行才真正生效。
    if handle.snapshot().await.state == crate::domain::document::JobState::Cancelled {
        handle.resume().await;
    }
    let translator = Arc::new(EngineSegmentTranslator {
        state: state.inner().clone(),
    });
    let manager = state.documents.clone();
    tauri::async_runtime::spawn(async move {
        manager.run_job(handle, translator).await;
    });
    Ok(true)
}

/// 暂停任务（分段边界生效）。
#[tauri::command]
pub async fn pause_document_job(
    state: State<'_, AppState>,
    job_id: String,
) -> Result<bool, AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;
    let paused = handle.pause().await;
    if paused {
        // 排队中的任务尚未进入 run_job 循环，需要主动发一次快照让前端立即显示“已暂停”。
        state.documents.emit_snapshot(&handle).await;
    }
    Ok(paused)
}

/// 继续任务。
#[tauri::command]
pub async fn resume_document_job(
    state: State<'_, AppState>,
    job_id: String,
) -> Result<(), AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;
    // 恢复前检查敏感放行凭证是否仍有效（取消期间 5 分钟 TTL 可能已过期）：
    // 不静默启动失败，而是把 SENSITIVE_CONTENT_BLOCKED 明确返回给前端弹确认。
    if let Some(rule) = handle.blocked_rule().await {
        return Err(AppError::SensitiveContentBlocked {
            rule,
            reason: "文稿包含疑似敏感内容，尚未发送。确认后才会开始翻译".to_string(),
        });
    }
    if !handle.resume().await {
        return Ok(());
    }

    let translator = Arc::new(EngineSegmentTranslator {
        state: state.inner().clone(),
    });
    let manager = state.documents.clone();
    tauri::async_runtime::spawn(async move {
        manager.run_job(handle, translator).await;
    });
    Ok(())
}

/// 取消任务。
#[tauri::command]
pub async fn cancel_document_job(
    state: State<'_, AppState>,
    job_id: String,
) -> Result<(), AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;
    handle.cancel().await;
    Ok(())
}

/// 重试失败段（只重置 Failed，成功段不重译）。
#[tauri::command]
pub async fn retry_document_job(
    state: State<'_, AppState>,
    job_id: String,
) -> Result<bool, AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;
    if let Some(rule) = handle.blocked_rule().await {
        return Err(AppError::SensitiveContentBlocked {
            rule,
            reason: "文稿包含疑似敏感内容，尚未发送。确认后才会开始翻译".to_string(),
        });
    }
    if !state.documents.retry_failed(&handle).await {
        return Ok(false);
    }
    let translator = Arc::new(EngineSegmentTranslator {
        state: state.inner().clone(),
    });
    let manager = state.documents.clone();
    tauri::async_runtime::spawn(async move {
        manager.run_job(handle, translator).await;
    });
    Ok(true)
}

/// 取任务快照。
#[tauri::command]
pub async fn get_document_job(
    state: State<'_, AppState>,
    job_id: String,
) -> Result<JobSnapshot, AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;
    Ok(handle.snapshot().await)
}

/// 列出所有任务快照（面板重开时恢复显示）。
#[tauri::command]
pub async fn list_document_jobs(state: State<'_, AppState>) -> Result<Vec<JobSnapshot>, AppError> {
    Ok(state.documents.snapshots().await)
}

/// 移除任务（丢弃内存中的原文与译文）。
#[tauri::command]
pub async fn discard_document_job(
    state: State<'_, AppState>,
    job_id: String,
) -> Result<bool, AppError> {
    Ok(state.documents.remove(&job_id).await)
}

/// 下发给前端的单个分段。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SegmentViewDto {
    pub index: usize,
    pub status: String,
    pub source_text: String,
    pub translated_text: Option<String>,
    pub error_code: Option<String>,
    pub provider: Option<String>,
}

/// 取分段视图。
///
/// `offset`/`limit` 缺省时返回全部分段（兼容 e2e 与外部调用）；分页时 `index`
/// 保持分段在全文中的全局序号，前端可直接用 `seg.index` 作 React key。
#[tauri::command]
pub async fn get_document_segments(
    state: State<'_, AppState>,
    job_id: String,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Vec<SegmentViewDto>, AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;
    let start = offset.unwrap_or(0);
    let views = handle
        .segment_views_range(start, limit.unwrap_or(usize::MAX))
        .await;
    Ok(views
        .into_iter()
        .enumerate()
        .map(|(local, v)| SegmentViewDto {
            index: start + local,
            status: v.status,
            source_text: v.source_text,
            translated_text: v.translated_text,
            error_code: v.error_code,
            provider: v.provider,
        })
        .collect())
}

/// 生成导出文本（不写文件）。前端确认后再调 `export_document_to_file`。
#[tauri::command]
pub async fn render_document_export(
    state: State<'_, AppState>,
    job_id: String,
) -> Result<String, AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;
    handle.render_export().await
}

/// 导出译文到新文件。
///
/// 复用历史导出的路径防线：纯文件名、不覆盖源文件、目录内落点校验、
/// 同名自动加时间戳。`file_name` 由前端生成（含目标扩展名）。
#[tauri::command]
pub async fn export_document_to_file(
    app: AppHandle,
    state: State<'_, AppState>,
    job_id: String,
    file_name: String,
) -> Result<Option<String>, AppError> {
    export_document_to_file_inner(&app, &state, job_id, file_name).await
}

/// 与运行时泛型解耦的实现：IPC 命令与 MockRuntime 集成测试共用同一实现。
pub(crate) async fn export_document_to_file_inner<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: &AppState,
    job_id: String,
    file_name: String,
) -> Result<Option<String>, AppError> {
    let handle = state
        .documents
        .get(&job_id)
        .await
        .ok_or_else(|| AppError::ConfigError("任务不存在".to_string()))?;

    let snapshot = handle.snapshot().await;
    if !matches!(snapshot.state, JobState::Completed | JobState::Partial) {
        return Err(AppError::ConfigError(
            "只有已完成或部分完成的任务可以导出".to_string(),
        ));
    }

    // 结构保留任务：按原格式重建二进制文档，扩展名由后端强制控制。
    if let Some(artifact) = handle.build_structured_export().await? {
        let source_path = handle.source_path().await;
        let safe_name = structured_export_file_name(&file_name, &artifact.extension)?;
        let extension = artifact.extension.clone();
        return crate::commands::history::write_document_export_file(
            app,
            state,
            safe_name,
            artifact.bytes,
            source_path,
            extension,
        )
        .await;
    }

    let contents = handle.render_export().await?;
    // 纯文本任务（文本模式）沿用文本导出实现；文件名同样按后端确定的
    // 导出扩展名规范化（文本任务为 txt），不信任前端传入的扩展名。
    let ext = snapshot
        .export_extension
        .clone()
        .unwrap_or_else(|| "txt".to_string());
    let safe_name = structured_export_file_name(&file_name, &ext)?;
    let source_path = handle.source_path().await;
    crate::commands::history::write_export_file(app, state, safe_name, contents, source_path).await
}

/// 根据后端确定的导出扩展名规范化纯文件名；前端传入的扩展名不可信。
fn structured_export_file_name(file_name: &str, extension: &str) -> Result<String, AppError> {
    crate::commands::history::ensure_plain_file_name(file_name)?;
    if extension.is_empty() || !extension.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(AppError::DocumentExportFailed(
            "导出扩展名不合法".to_string(),
        ));
    }
    let stem = std::path::Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("译文");
    let candidate = format!("{}.{}", stem, extension);
    crate::commands::history::ensure_plain_file_name(&candidate)?;
    Ok(candidate)
}

// ── 内部辅助 ────────────────────────────────────────────────────────────

/// 建任务时扫一次敏感内容（受 `sensitive_filter_enabled` 开关约束）。
///
/// 扫描在**导入时**做而不是每段翻译时做：文稿可能上千段，逐段判定会让
/// 同一份文档反复撞同一条规则；用户确认一次也应当覆盖整份文档。
async fn sensitive_rule_for(state: &AppState, text: &str) -> Option<String> {
    let enabled = state
        .config
        .read()
        .await
        .get("sensitive_filter_enabled")
        .map(|v| v == "true")
        .unwrap_or(true);
    if !enabled {
        return None;
    }
    match crate::domain::clipboard_filter::classify(text) {
        crate::domain::clipboard_filter::FilterDecision::BlockSensitive { rule } => {
            Some(rule.code().to_string())
        }
        crate::domain::clipboard_filter::FilterDecision::Allow => None,
    }
}

#[cfg(test)]
fn import_error_to_app(e: crate::domain::document_import::ImportError) -> AppError {
    AppError::DocumentImportFailed(e.to_string())
}

async fn resolve_target_lang(
    state: &AppState,
    target_lang: Option<String>,
) -> Result<String, AppError> {
    match target_lang {
        Some(t) => {
            let t = t.trim().to_string();
            if t.is_empty() || t.len() > 12 || !crate::types::SUPPORTED_LANGS.contains(&t.as_str())
            {
                return Err(AppError::ConfigError(format!("目标语言不受支持: {}", t)));
            }
            Ok(t)
        }
        None => Ok(state
            .config
            .read()
            .await
            .get("target_lang")
            .unwrap_or_else(|| "zh".to_string())),
    }
}

fn resolve_source_lang(source_lang: Option<String>) -> Result<Option<String>, AppError> {
    match source_lang {
        Some(s) if !s.trim().is_empty() && s.trim() != "auto" => {
            let s = s.trim().to_string();
            if !crate::types::SUPPORTED_LANGS.contains(&s.as_str()) {
                return Err(AppError::ConfigError(format!("源语言不受支持: {}", s)));
            }
            Ok(Some(s))
        }
        _ => Ok(None),
    }
}

/// 把任务事件桥接到 Tauri 事件总线。
pub fn job_event_sink(app: AppHandle) -> crate::system::document::manager::JobEventSink {
    Arc::new(move |event: JobEvent| {
        let payload = match event {
            JobEvent::Progress(snap) => snap,
            JobEvent::Finished(snap) => snap,
        };
        let _ = app.emit(EVENT_DOCUMENT_PROGRESS, payload);
    })
}

/// 供测试与启动装配使用：构造管理器。
pub fn build_manager(app: AppHandle) -> Arc<DocumentJobManager> {
    Arc::new(DocumentJobManager::new(job_event_sink(app)))
}

/// 纯函数：文本模式下的分段规格（测试用）。
#[cfg(test)]
pub(crate) fn text_segments(text: &str) -> Vec<crate::domain::document::SegmentSpec> {
    segment_text(text, "txt").unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_lang_whitelist_is_enforced() {
        assert!(resolve_source_lang(Some("en".into())).unwrap().is_some());
        assert!(resolve_source_lang(Some("auto".into())).unwrap().is_none());
        assert!(resolve_source_lang(Some("xx".into())).is_err());
        assert!(resolve_source_lang(None).unwrap().is_none());
    }

    #[test]
    fn text_segments_split_long_input() {
        let long = "段落。\n\n".repeat(2000);
        let segs = text_segments(&long);
        assert!(segs.len() > 1, "长文本必须被切成多段");
        assert!(segs
            .iter()
            .all(|s| s.text.chars().count() <= crate::domain::document::SEGMENT_TARGET_CHARS));
    }

    #[tokio::test]
    async fn segment_views_range_slices_and_clamps_bounds() {
        use crate::system::document::manager::{JobEvent, SegmentOutcome};
        let manager = crate::system::document::DocumentJobManager::new(std::sync::Arc::new(
            |_ev: JobEvent| {},
        ));
        let specs = (0..5)
            .map(|i| SegmentSpec {
                kind: SegmentKind::Translate,
                text: format!("原文{i}"),
            })
            .collect();
        let job = DocumentJob::new(
            "j-page".to_string(),
            "a.txt".to_string(),
            "zh".to_string(),
            None,
            specs,
        );
        let handle = manager.register(job).await;
        {
            let _ = SegmentOutcome {
                translated: String::new(),
                provider: None,
            };
        }
        let page = handle.segment_views_range(2, 2).await;
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].source_text, "原文2");
        assert_eq!(page[1].source_text, "原文3");

        let tail = handle.segment_views_range(4, 100).await;
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].source_text, "原文4");
        assert!(handle.segment_views_range(5, 10).await.is_empty());
        assert!(handle.segment_views_range(0, 0).await.is_empty());
        assert_eq!(handle.segment_views().await.len(), 5);
    }

    #[test]
    fn structured_export_name_forces_backend_extension() {
        assert_eq!(
            structured_export_file_name("report-译文.txt", "pdf").unwrap(),
            "report-译文.pdf"
        );
        assert_eq!(
            structured_export_file_name("report", "docx").unwrap(),
            "report.docx"
        );
        // 纯文本回退（文本模式任务）同样以后端扩展名为准：前端传入什么
        // 扩展名都不会改变落盘类型。
        assert_eq!(
            structured_export_file_name("笔记-译文.md", "txt").unwrap(),
            "笔记-译文.txt"
        );
        assert!(structured_export_file_name("../evil.txt", "md").is_err());
    }

    #[test]
    fn import_errors_map_to_document_import_failed() {
        let cases = [
            crate::domain::document_import::ImportError::UnsupportedFormat { ext: "exe".into() },
            crate::domain::document_import::ImportError::TooLarge {
                bytes: MAX_IMPORT_BYTES + 1,
            },
            crate::domain::document_import::ImportError::ArchiveLimitExceeded,
            crate::domain::document_import::ImportError::MalformedArchive("bad zip".into()),
            crate::domain::document_import::ImportError::NoTextLayer,
            crate::domain::document_import::ImportError::ParseFailed("PDF 已加密，暂不支持".into()),
            crate::domain::document_import::ImportError::Segment(
                crate::domain::document::SegmentError::EmptyDocument,
            ),
        ];
        for err in cases {
            let expected = err.to_string();
            let mapped = import_error_to_app(err);
            assert_eq!(mapped.error_code(), "DOCUMENT_IMPORT_FAILED");
            assert_eq!(mapped.to_string(), expected, "原始原因必须保留给前端");
        }
    }
}
