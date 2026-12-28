// src-tauri/src/commands/history.rs
// 历史记录 command handlers
// history 字段现为 Arc<HistoryRepository>（无外层 Mutex），直接调用即可

use tauri::{Emitter, State};

use crate::error::AppError;
use crate::state::AppState;
use crate::types::{HistoryFilterOptions, HistoryQuery, StatsResult, TranslationRecord};

/// 历史数据发生变化后通知前端窗口刷新。
///
/// 落盘 worker 的写入路径由 system::persistence 广播同一条事件；这里
/// 覆盖用户直接驱动的变更（清空/删除/收藏切换）——它们不经过落盘
/// worker，不广播的话设置仪表盘的统计会停留在旧值。
fn notify_history_changed(app: &tauri::AppHandle) {
    let _ = app.emit("history-changed", ());
}

/// 查询历史记录（支持全文搜索 + 分页 + starred_only 过滤）
#[tauri::command]
pub async fn query_history(
    state: State<'_, AppState>,
    params: HistoryQuery,
) -> Result<Vec<TranslationRecord>, AppError> {
    state.history.query(&params).await
}

/// 筛选下拉的可选项：库内实际出现过的语言对与翻译源。
///
/// 选项从数据本身派生（而不是硬编码语言清单）——用户只翻过 en→zh 和
/// ja→zh 时，列表里就只有这两项，不会出现一堆永远查不出结果的死选项。
#[tauri::command]
pub async fn get_history_filter_options(
    state: State<'_, AppState>,
) -> Result<HistoryFilterOptions, AppError> {
    state.history.filter_options().await
}

/// 获取历史记录总数（用于前端分页计算；过滤条件与 query_history 同构，
/// 否则总数与列表对不上）
#[tauri::command]
pub async fn count_history(
    state: State<'_, AppState>,
    search: Option<String>,
    starred_only: Option<bool>,
    source_type: Option<String>,
    language_pair: Option<String>,
    provider: Option<String>,
) -> Result<i64, AppError> {
    state
        .history
        .count(
            search.as_deref(),
            starred_only.unwrap_or(false),
            source_type.as_deref(),
            language_pair.as_deref(),
            provider.as_deref(),
        )
        .await
}

/// 清空所有历史记录
#[tauri::command]
pub async fn clear_history(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<(), AppError> {
    state.history.clear_all().await?;
    notify_history_changed(&app);
    Ok(())
}

/// 清空翻译缓存（独立于历史：缓存含原文与译文，用户必须能单独清除）。
#[tauri::command]
pub async fn clear_translation_cache(state: State<'_, AppState>) -> Result<i64, AppError> {
    let deleted = state.cache.clear_and_count().await?;
    Ok(deleted)
}

/// 删除单条历史记录
#[tauri::command]
pub async fn delete_history_record(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), AppError> {
    state.history.delete_by_id(&id).await?;
    notify_history_changed(&app);
    Ok(())
}

/// 切换收藏状态，返回新的收藏状态（true = 已收藏）
#[tauri::command]
pub async fn toggle_star_record(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<bool, AppError> {
    let starred = state.history.toggle_star(&id).await?;
    notify_history_changed(&app);
    Ok(starred)
}

/// 导出历史记录为 JSON 字符串。
///
/// 传入 `params` 时按当前搜索 / 来源 / 语言对 / 翻译源 / 收藏筛选导出全部
/// 匹配记录（忽略分页参数），与前端列表同一筛选口径，保证确认框里的条数与
/// 实际写出的记录一致；不传 `params` 保持导出全部，兼容旧调用。
#[tauri::command]
pub async fn export_history(
    state: State<'_, AppState>,
    params: Option<HistoryQuery>,
) -> Result<String, AppError> {
    let records = match params {
        Some(query) => state.history.export_filtered(&query).await?,
        None => state.history.export_all().await?,
    };
    serde_json::to_string_pretty(&records).map_err(|e| AppError::SerdeError(e.to_string()))
}

/// 导出文件允许的最大体积（防御性上限：内容来自自家前端，但仍不该
/// 让一次异常调用把磁盘写满）
const EXPORT_MAX_BYTES: usize = 64 * 1024 * 1024;

/// 历史导出允许的扩展名（与 `export_history_to_file` 的入参约定一致）。
const HISTORY_EXPORT_EXTENSIONS: &[&str] = &["json", "md", "html"];

/// 文本（历史 / 纯文本文稿）导出允许的扩展名，与保存对话框过滤器一致。
const TEXT_EXPORT_EXTENSIONS: &[&str] = &["json", "md", "html", "txt"];

/// 提取 `file_name` 的小写扩展名并校验白名单。
///
/// 扩展名决定落盘文件类型：后端只接受白名单内的扩展名，内容与扩展名
/// 不会静默错配，也不会降级成其它扩展名。
fn export_extension_for(file_name: &str, allowed: &[&str]) -> Result<String, AppError> {
    let ext = std::path::Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if ext.is_empty() || !allowed.contains(&ext.as_str()) {
        return Err(AppError::DocumentExportFailed(format!(
            "不支持的导出文件名: {}",
            file_name
        )));
    }
    Ok(ext)
}

/// 把历史导出内容写入文件。
///
/// 路径解析（`export_dir` 配置，问题反馈 2026-10-29）：
/// - 已设置 → 直接写 `export_dir/<file_name>`，不再弹框；同名文件已存在时
///   在扩展名前插入时间戳，绝不静默覆盖已有导出；
/// - 未设置（默认）→ 弹原生保存对话框，预填 `file_name`，用户取消返回 None。
///
/// 写盘与结构保留文档导出共用同一防线：同目录临时文件 + flush + sync +
/// 原子 rename，失败清理临时文件并返回 `DocumentExportFailed`；对话框返回
/// 的路径强制规范为 `file_name` 的扩展名，不会出现内容是 Markdown、文件名
/// 却是 `.txt` 的错配。
///
/// 返回 `Some(最终写入路径)` 供前端 toast 展示；`None` = 用户取消了对话框。
#[tauri::command]
pub async fn export_history_to_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    file_name: String,
    contents: String,
) -> Result<Option<String>, AppError> {
    export_extension_for(&file_name, HISTORY_EXPORT_EXTENSIONS)?;
    write_export_file(&app, &state, file_name, contents, None).await
}

/// 导出写文件的唯一实现（历史与文稿共用）。
///
/// 路径防线只有这一份：大小上限 → 纯文件名 → 扩展名白名单 → 目录内落点
/// 校验 → 不覆盖源文件 → 同名自动加时间戳 → 原子写。任何新的导出命令都
/// 必须走这里，否则防线会在第二处悄悄漏掉。
pub(crate) async fn write_export_file<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    file_name: String,
    contents: String,
    source_path: Option<std::path::PathBuf>,
) -> Result<Option<String>, AppError> {
    use tauri_plugin_dialog::DialogExt;

    if contents.len() > EXPORT_MAX_BYTES {
        return Err(AppError::DocumentExportFailed(
            "导出内容超出大小上限".to_string(),
        ));
    }
    ensure_plain_file_name(&file_name)?;
    let export_ext = export_extension_for(&file_name, TEXT_EXPORT_EXTENSIONS)?;

    let export_dir = state
        .config
        .read()
        .await
        .get("export_dir")
        .unwrap_or_default();

    let target = if export_dir.trim().is_empty() {
        // 每次询问：原生保存对话框。blocking API 会 park 调用它的线程直到
        // 用户关闭对话框——包进 spawn_blocking 让这次 park 落在阻塞线程池，
        // 不占住异步执行器的 worker
        let dialog = app
            .dialog()
            .file()
            .add_filter("导出文件", &[export_ext.as_str()])
            .set_file_name(&file_name);
        let picked = tauri::async_runtime::spawn_blocking(move || dialog.blocking_save_file())
            .await
            .map_err(|e| {
            tracing::warn!(event = "export_dialog_join_failed", error = %e, "导出保存对话框任务异常");
            AppError::DocumentExportFailed("保存对话框未能正常打开，请稍后重试".to_string())
        })?;
        let picked_path = match picked {
            Some(path) => path
                .into_path()
                .map_err(|e| AppError::DocumentExportFailed(format!("无法解析所选路径: {}", e)))?,
            None => return Ok(None),
        };
        // 扩展名由后端强制：用户手输无扩展名或其它扩展名时改写为该导出
        // 格式的扩展名，绝不静默写出「内容与扩展名不符」的文件。
        let picked_path = with_expected_extension(picked_path, &export_ext);
        if let Some(src) = &source_path {
            if same_path(&picked_path, src) {
                return Err(AppError::DocumentExportFailed(
                    "不能覆盖源文件，请选择其它保存位置".to_string(),
                ));
            }
        }
        dedupe_path(picked_path)
    } else {
        let target = std::path::Path::new(&export_dir).join(&file_name);
        // join 的语义会被 file_name 翻转：绝对路径整体替换基路径、`..`
        // 可以上跳。file_name 已经由 ensure_plain_file_name 卡死为纯文件名，
        // 这里再断言一次落点确实在导出目录之内 —— 写入面的边界必须由
        // 接收方自己兜住，而不是信任调用方。
        if !target.starts_with(&export_dir) {
            return Err(AppError::DocumentExportFailed(
                "导出路径越出保存目录".to_string(),
            ));
        }
        let target = dedupe_path(target);
        if let Some(src) = &source_path {
            if same_path(&target, src) {
                return Err(AppError::DocumentExportFailed(
                    "不能覆盖源文件，请更换导出文件名或导出目录".to_string(),
                ));
            }
        }
        target
    };

    let bytes_len = contents.len();
    let write_target = target.clone();
    tauri::async_runtime::spawn_blocking(move || {
        atomic_write_file(&write_target, contents.as_bytes())
    })
    .await
    .map_err(|e| {
        tracing::warn!(event = "export_write_join_failed", error = %e, "导出写入任务异常结束");
        AppError::DocumentExportFailed("无法写入导出文件，请稍后重试".to_string())
    })??;

    let written = target.to_string_lossy().to_string();
    tracing::info!(
        event = "export_written",
        bytes = bytes_len,
        extension = export_ext.as_str(),
        "[export] 已导出文件"
    );
    Ok(Some(written))
}

/// 结构保留文档导出的体积上限（含压缩容器重新打包后的字节）。
const DOCUMENT_EXPORT_MAX_BYTES: usize = 128 * 1024 * 1024;

/// 写出结构保留文档的二进制产物。
///
/// 与历史导出一致：纯文件名校验、目录内落点校验、同名自动加时间戳、
/// 绝不覆盖已有文件或源文件；写入采用同目录临时文件 + flush + sync +
/// 原子 rename，失败时清理临时文件。日志不记录绝对路径。
pub(crate) async fn write_document_export_file<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    file_name: String,
    bytes: Vec<u8>,
    source_path: Option<std::path::PathBuf>,
    dialog_extension: String,
) -> Result<Option<String>, AppError> {
    use tauri_plugin_dialog::DialogExt;

    if bytes.len() > DOCUMENT_EXPORT_MAX_BYTES {
        return Err(AppError::DocumentExportFailed(
            "导出文件超出大小上限".to_string(),
        ));
    }
    ensure_plain_file_name(&file_name)?;

    let export_dir = state
        .config
        .read()
        .await
        .get("export_dir")
        .unwrap_or_default();

    let target = if export_dir.trim().is_empty() {
        let ext = dialog_extension.clone();
        let dialog = app
            .dialog()
            .file()
            .add_filter("导出文档", &[ext.as_str()])
            .set_file_name(&file_name);
        let picked = tauri::async_runtime::spawn_blocking(move || dialog.blocking_save_file())
            .await
            .map_err(|e| {
            tracing::warn!(event = "export_dialog_join_failed", error = %e, "导出保存对话框任务异常");
            AppError::DocumentExportFailed("保存对话框未能正常打开，请稍后重试".to_string())
        })?;
        let picked_path = match picked {
            Some(path) => path
                .into_path()
                .map_err(|e| AppError::DocumentExportFailed(format!("无法解析所选路径: {}", e)))?,
            None => return Ok(None),
        };
        // 扩展名由后端强制：用户手输无扩展名或其它扩展名时改写为产物扩展名，
        // 绝不出现「内容是 DOCX、文件名却是 .txt」的静默错配。
        let picked_path = with_expected_extension(picked_path, &dialog_extension);
        if let Some(src) = &source_path {
            if same_path(&picked_path, src) {
                return Err(AppError::DocumentExportFailed(
                    "不能覆盖源文件，请选择其它保存位置".to_string(),
                ));
            }
        }
        dedupe_path(picked_path)
    } else {
        let target = std::path::Path::new(&export_dir).join(&file_name);
        if !target.starts_with(&export_dir) {
            return Err(AppError::DocumentExportFailed(
                "导出路径越出保存目录".to_string(),
            ));
        }
        let target = dedupe_path(target);
        if let Some(src) = &source_path {
            if same_path(&target, src) {
                return Err(AppError::DocumentExportFailed(
                    "不能覆盖源文件，请更换导出文件名或导出目录".to_string(),
                ));
            }
        }
        target
    };

    let bytes_len = bytes.len();
    let write_target = target.clone();
    tauri::async_runtime::spawn_blocking(move || atomic_write_file(&write_target, &bytes))
        .await
        .map_err(|e| {
            tracing::warn!(event = "export_write_join_failed", error = %e, "导出写入任务异常结束");
            AppError::DocumentExportFailed("无法写入导出文件，请稍后重试".to_string())
        })??;
    tracing::info!(
        event = "document_export_written",
        bytes = bytes_len,
        extension = dialog_extension.as_str(),
        "[export] 结构保留文档已导出"
    );
    Ok(Some(target.to_string_lossy().to_string()))
}

fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    fn norm(p: &std::path::Path) -> Option<std::path::PathBuf> {
        if let Ok(c) = std::fs::canonicalize(p) {
            return Some(c);
        }
        let parent = p.parent().and_then(|d| std::fs::canonicalize(d).ok())?;
        Some(parent.join(p.file_name()?))
    }
    let (Some(na), Some(nb)) = (norm(a), norm(b)) else {
        return false;
    };
    if na == nb {
        return true;
    }
    cfg!(windows)
        && na
            .to_string_lossy()
            .eq_ignore_ascii_case(&nb.to_string_lossy())
}

/// 把保存对话框返回的路径规范成后端产物扩展名；大小写不敏感比较。
fn with_expected_extension(path: std::path::PathBuf, extension: &str) -> std::path::PathBuf {
    if path
        .extension()
        .map(|e| e.to_string_lossy().eq_ignore_ascii_case(extension))
        .unwrap_or(false)
    {
        return path;
    }
    path.with_extension(extension)
}

fn atomic_write_file(target: &std::path::Path, bytes: &[u8]) -> Result<(), AppError> {
    use std::io::Write;
    atomic_write_with(target, |temp| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })
}

/// 写入临时文件后原子重命名。`write_temp` 负责创建并完整写入临时文件；
/// 任一步失败都由本函数统一清理临时文件并映射为 `DocumentExportFailed`。
/// 拆出该函数便于用注入的写入错误模拟磁盘写满（`StorageFull`/ENOSPC）。
fn atomic_write_with<F>(target: &std::path::Path, write_temp: F) -> Result<(), AppError>
where
    F: FnOnce(&std::path::Path) -> Result<(), std::io::Error>,
{
    let parent = target
        .parent()
        .ok_or_else(|| AppError::DocumentExportFailed("导出路径没有父目录".to_string()))?;
    let temp = parent.join(format!(".qt-export-{}.tmp", uuid::Uuid::new_v4()));
    let result = write_temp(&temp).and_then(|()| std::fs::rename(&temp, target));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&temp);
        // 不把底层 io::Error 的 "os error N" 拼给普通用户；按错误性质给出中文恢复建议，
        // 具体系统错误只留在上方 tracing 日志与诊断链路之外（此处不写内容，仅分类）。
        let reason = match e.kind() {
            std::io::ErrorKind::StorageFull => "磁盘空间不足，请清理磁盘空间后重试",
            std::io::ErrorKind::PermissionDenied => {
                "没有写入权限或文件正被其他程序打开，请更换保存位置或关闭占用该文件的程序后重试"
            }
            std::io::ErrorKind::NotFound => "保存位置不存在或已被移除，请重新选择导出目录",
            _ => "请检查磁盘空间、目录权限，或换一个保存位置后重试",
        };
        tracing::warn!(
            event = "export_write_failed",
            error_kind = ?e.kind(),
            "导出文件写入失败"
        );
        return Err(AppError::DocumentExportFailed(format!(
            "无法写入导出文件：{}",
            reason
        )));
    }
    Ok(())
}

/// 校验 file_name 是纯文件名（不含任何路径分量）。
///
/// `Path::join` 对绝对路径参数会整体替换基路径、对 `..\` 分量可目录穿越、
/// Windows 下 `:` 还可写 ADS——contents 虽来自自家前端，但写入面一旦
/// 暴露成 IPC 命令，边界就必须卡死在这里。
pub(crate) fn ensure_plain_file_name(file_name: &str) -> Result<(), AppError> {
    let path = std::path::Path::new(file_name);
    let plain = path.file_name().is_some()
        && path.file_name() == Some(std::ffi::OsStr::new(file_name))
        && !file_name.contains(['/', '\\', ':']);
    if !plain {
        return Err(AppError::ConfigError(format!(
            "导出文件名必须是纯文件名: {}",
            file_name
        )));
    }

    // Windows 设备名（CON/NUL/COM1…）即使带扩展名也会被重定向到设备，
    // 写入行为不受普通文件路径约束。导出名虽由自家前端生成，但 IPC 写入
    // 面不能假设调用方可信。
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let reserved = matches!(
        stem.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    );
    if reserved {
        return Err(AppError::ConfigError(format!(
            "导出文件名不能使用系统设备名: {}",
            file_name
        )));
    }
    Ok(())
}

/// 目标文件已存在时在扩展名前插入时间戳（`report.md` → `report-20261029-183000.md`），
/// 避免静默覆盖用户此前的导出。
fn dedupe_path(path: std::path::PathBuf) -> std::path::PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    // 同一毫秒内连续导出、或用户目录里恰好已有同时间戳文件时，单次
    // dedupe 仍会撞名并静默覆盖。循环到真正不存在的名字；上限只是防御
    // 异常文件系统，正常一次就命中。
    for attempt in 0..1000u32 {
        let suffix = if attempt == 0 {
            local_timestamp()
        } else {
            format!("{}-{}", local_timestamp(), attempt)
        };
        let candidate = path.with_file_name(format!("{}-{}.{}", stem, suffix, ext));
        if !candidate.exists() {
            return candidate;
        }
    }

    // 极端情况下用 UUID 兜底，绝不覆盖已有导出。
    path.with_file_name(format!("{}-{}.{}", stem, uuid::Uuid::new_v4(), ext))
}

/// 本地时间戳（复用已在依赖树中的 `time` crate，不为此新增依赖）。
/// 精确到毫秒：秒级粒度在同秒内连续两次导出时会生成同名文件、静默
/// 覆盖第一份——与 dedupe_path「绝不覆盖」的承诺相悖。
fn local_timestamp() -> String {
    let now = crate::types::now_unix_ms();
    let t = time::OffsetDateTime::from_unix_timestamp(now.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let local =
        t.to_offset(time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC));
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}{:03}",
        local.year(),
        local.month() as u8,
        local.day(),
        local.hour(),
        local.minute(),
        local.second(),
        local.nanosecond() / 1_000_000
    )
}

/// 弹原生目录选择器，返回用户选择的目录（None = 取消）。
/// 供设置页设置/修改导出默认保存位置。
#[tauri::command]
pub async fn choose_export_dir(app: tauri::AppHandle) -> Result<Option<String>, AppError> {
    use tauri_plugin_dialog::DialogExt;
    let dialog = app.dialog().file();
    let picked = tauri::async_runtime::spawn_blocking(move || dialog.blocking_pick_folder())
        .await
        .map_err(|e| AppError::ConfigError(format!("目录选择器任务失败: {}", e)))?;
    match picked {
        Some(path) => path
            .into_path()
            .map(|p| Some(p.to_string_lossy().to_string()))
            .map_err(|e| AppError::ConfigError(format!("无法解析所选目录: {}", e))),
        None => Ok(None),
    }
}

/// 获取使用统计数据（`days`：逐日趋势覆盖的天数，1..=90，缺省 7）
#[tauri::command]
pub async fn get_stats(
    state: State<'_, AppState>,
    days: Option<u32>,
) -> Result<StatsResult, AppError> {
    state.history.get_stats(days).await
}

/// 获取自定义区间的使用统计（两端均含其所在本地日；区间跨度 ≤90 天）
#[tauri::command]
pub async fn get_stats_range(
    state: State<'_, AppState>,
    start_ms: i64,
    end_ms: i64,
) -> Result<StatsResult, AppError> {
    state.history.get_stats_range(start_ms, end_ms).await
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── ensure_plain_file_name：写入面的路径分量防线 ────────────────────

    #[test]
    fn plain_file_names_pass_the_gate() {
        for name in [
            "report.json",
            "quicktranslate-history-2026-10-30.md",
            "x.html",
        ] {
            ensure_plain_file_name(name).expect("纯文件名应放行");
        }
    }

    #[test]
    fn path_components_are_rejected() {
        // 绝对路径：Path::join 会整体替换基路径
        ensure_plain_file_name(r"C:\Temp\evil.json").unwrap_err();
        ensure_plain_file_name("/etc/evil.json").unwrap_err();
        // 目录穿越与分隔符
        ensure_plain_file_name(r"..\evil.json").unwrap_err();
        ensure_plain_file_name("a/b.json").unwrap_err();
        ensure_plain_file_name(r"a\b.json").unwrap_err();
        // Windows ADS 与设备名形态
        ensure_plain_file_name("f.json:ads").unwrap_err();
        for device in ["CON.json", "nul.md", "com1.html", "LPT9.json"] {
            ensure_plain_file_name(device).unwrap_err();
        }
        // 仅完整设备名才拒绝，含设备名前缀的普通文件名应放行
        ensure_plain_file_name("console.json").unwrap();
        // 「.」与「..」本身没有 file_name 分量
        ensure_plain_file_name(".").unwrap_err();
        ensure_plain_file_name("..").unwrap_err();
    }

    // ── dedupe_path：已存在的导出不静默覆盖 ─────────────────────────────

    #[test]
    fn dialog_extension_is_forced_to_backend_artifact() {
        assert_eq!(
            with_expected_extension(std::path::PathBuf::from("report"), "docx"),
            std::path::PathBuf::from("report.docx")
        );
        assert_eq!(
            with_expected_extension(std::path::PathBuf::from("report.txt"), "pdf"),
            std::path::PathBuf::from("report.pdf")
        );
        assert_eq!(
            with_expected_extension(std::path::PathBuf::from("report.DOCX"), "docx"),
            std::path::PathBuf::from("report.DOCX")
        );
    }

    // ── 扩展名白名单：导出文件类型不会被静默转换 ────────────────────────

    #[test]
    fn export_extension_whitelist_guards_file_type() {
        assert_eq!(
            export_extension_for("report.json", HISTORY_EXPORT_EXTENSIONS).unwrap(),
            "json"
        );
        assert_eq!(
            export_extension_for("report.MD", HISTORY_EXPORT_EXTENSIONS).unwrap(),
            "md"
        );
        assert_eq!(
            export_extension_for("report.html", HISTORY_EXPORT_EXTENSIONS).unwrap(),
            "html"
        );
        // 历史导出不接受 .txt；纯文本文稿导出允许
        assert!(matches!(
            export_extension_for("report.txt", HISTORY_EXPORT_EXTENSIONS).unwrap_err(),
            AppError::DocumentExportFailed(_)
        ));
        assert_eq!(
            export_extension_for("note.txt", TEXT_EXPORT_EXTENSIONS).unwrap(),
            "txt"
        );
        for bad in ["report", "report.exe", "report.md.exe", ".md", "report."] {
            let err = export_extension_for(bad, TEXT_EXPORT_EXTENSIONS).unwrap_err();
            assert!(
                matches!(err, AppError::DocumentExportFailed(_)),
                "{bad} 应被拒绝: {err:?}"
            );
        }
    }

    /// 写盘失败不破坏上一份成功导出：目标保持旧内容、不产生半截文件、
    /// 不遗留临时文件。
    #[test]
    fn atomic_write_failure_keeps_previous_export_intact() {
        let dir = std::env::temp_dir().join(format!("qt-atomic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("report.md");
        std::fs::write(&target, b"old export").unwrap();
        let err = atomic_write_with(&target, |temp| {
            std::fs::write(temp, b"partial")?;
            Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
        })
        .unwrap_err();
        assert!(matches!(err, AppError::DocumentExportFailed(_)));
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"old export",
            "失败的导出不得破坏上一份文件"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".qt-export-"))
            .collect();
        assert!(leftovers.is_empty(), "失败导出不应遗留临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_replaces_target_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("qt-atomic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("report.pdf");
        atomic_write_file(&target, b"new content").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new content");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".qt-export-"))
            .collect();
        assert!(leftovers.is_empty(), "成功导出不应遗留临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_cleans_temp_when_target_cannot_be_replaced() {
        let dir = std::env::temp_dir().join(format!("qt-atomic-{}", uuid::Uuid::new_v4()));
        let target = dir.join("occupied");
        std::fs::create_dir_all(&target).unwrap();
        let err = atomic_write_file(&target, b"data").unwrap_err();
        assert!(matches!(err, AppError::DocumentExportFailed(_)));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".qt-export-"))
            .collect();
        assert!(leftovers.is_empty(), "失败导出必须清理临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows ACL 只读目录故障注入：用系统 `icacls` 拒绝当前用户的写权限，
    /// 验证真实 OS 权限错误会映射为 `DocumentExportFailed` 且不遗留临时文件。
    #[cfg(windows)]
    #[test]
    fn atomic_write_reports_permission_denied_when_directory_is_read_only() {
        struct AclGuard {
            dir: std::path::PathBuf,
            sid: String,
        }
        impl Drop for AclGuard {
            fn drop(&mut self) {
                let icacls = std::path::Path::new(
                    &std::env::var_os("SystemRoot").expect("SystemRoot 应存在"),
                )
                .join("System32")
                .join("icacls.exe");
                let rule = format!("*{}", self.sid);
                let _ = std::process::Command::new(icacls)
                    .arg(&self.dir)
                    .args(["/remove:d", rule.as_str()])
                    .output();
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let system_root = std::env::var_os("SystemRoot").expect("SystemRoot 应存在");
        let whoami = std::path::Path::new(&system_root)
            .join("System32")
            .join("whoami.exe");
        let icacls = std::path::Path::new(&system_root)
            .join("System32")
            .join("icacls.exe");
        let who = std::process::Command::new(&whoami)
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .expect("应能调用 whoami 获取当前用户 SID");
        let stdout = String::from_utf8_lossy(&who.stdout);
        let sid = stdout
            .lines()
            .next()
            .and_then(|line| line.split(',').nth(1))
            .map(|s| s.trim().trim_matches('"').to_string())
            .filter(|s| s.starts_with("S-1-"))
            .expect("whoami 输出应包含当前用户 SID");

        let dir = std::env::temp_dir().join(format!("qt-acl-deny-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = AclGuard {
            dir: dir.clone(),
            sid: sid.clone(),
        };
        let status = std::process::Command::new(&icacls)
            .arg(&dir)
            .args(["/deny", &format!("*{}:(OI)(CI)(WD,AD,WEA,WA)", sid)])
            .output()
            .expect("应能调用 icacls 设置拒绝写 ACL");
        assert!(status.status.success(), "icacls 设置拒绝写 ACL 应成功");

        // 先确认故障注入生效：普通创建也被系统拒绝。
        let probe = std::fs::write(dir.join("probe.tmp"), b"x");
        assert!(
            matches!(probe, Err(ref e) if e.kind() == std::io::ErrorKind::PermissionDenied),
            "只读目录应拒绝文件创建: {probe:?}"
        );

        let target = dir.join("report.pdf");
        let err = atomic_write_file(&target, b"data").unwrap_err();
        match err {
            AppError::DocumentExportFailed(message) => {
                assert!(
                    message.contains("无法写入导出文件"),
                    "权限错误应带明确的导出失败说明: {message}"
                );
            }
            other => panic!("期望 DocumentExportFailed，得到 {other:?}"),
        }
        assert!(!target.exists(), "失败时不应创建目标文件");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".qt-export-"))
            .collect();
        assert!(leftovers.is_empty(), "权限失败时不应遗留临时文件");
    }

    /// 磁盘写满故障注入：写入临时文件过程中返回 `StorageFull`（ENOSPC），
    /// 验证错误映射为 `DocumentExportFailed`、目标文件不产生、临时文件被清理。
    #[test]
    fn atomic_write_reports_disk_full_without_leaving_temp_file() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!("qt-enospc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("report.pdf");
        let err = atomic_write_with(&target, |temp| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(temp)?;
            // 模拟部分数据已写入后磁盘写满。
            file.write_all(b"partial")?;
            Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
        })
        .unwrap_err();
        match err {
            AppError::DocumentExportFailed(message) => {
                assert!(
                    message.contains("无法写入导出文件") && message.contains("磁盘空间"),
                    "磁盘写满应带明确的导出失败与磁盘空间提示: {message}"
                );
            }
            other => panic!("期望 DocumentExportFailed，得到 {other:?}"),
        }
        assert!(!target.exists(), "磁盘写满时不应创建目标文件");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".qt-export-"))
            .collect();
        assert!(leftovers.is_empty(), "磁盘写满时不应遗留临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_target_keeps_its_name() {
        let dir = std::env::temp_dir().join(format!("qt-dedupe-{}", uuid::Uuid::new_v4()));
        let path = dir.join("report.json");
        assert_eq!(dedupe_path(path.clone()), path, "不存在的目标不改名");
    }

    #[test]
    fn existing_target_gets_a_timestamped_sibling() {
        let dir = std::env::temp_dir().join(format!("qt-dedupe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("report.md");
        std::fs::write(&path, b"old").unwrap();

        let deduped = dedupe_path(path.clone());
        assert_ne!(deduped, path, "已存在的目标必须改名");
        let name = deduped.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.starts_with("report-") && name.ends_with(".md"),
            "应保留词干与扩展名并插入时间戳: {}",
            name
        );
        assert_eq!(deduped.parent(), path.parent(), "仍在同一目录内");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_dedupe_never_overwrites_an_existing_sibling() {
        let dir = std::env::temp_dir().join(format!("qt-dedupe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("report.md");
        std::fs::write(&path, b"original").unwrap();

        let first = dedupe_path(path.clone());
        std::fs::write(&first, b"first export").unwrap();
        let second = dedupe_path(path.clone());

        assert_ne!(second, path);
        assert_ne!(second, first, "第二次去重不能复用已存在的兄弟文件");
        assert!(!second.exists(), "返回的路径必须尚不存在");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 走真实 MockRuntime IPC 链验证 `export_history` 的筛选导出契约：
    /// 传 `params` 时按搜索/来源/语言对/翻译源/收藏过滤且忽略分页；
    /// 不传 `params` 时保持导出全部，与列表计数口径一致。
    #[test]
    fn export_history_ipc_respects_filters_and_defaults_to_all() {
        use serde_json::{json, Value};
        use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let rig = rt.block_on(crate::test_support::build_ephemeral_rig());
        let state = rig.state.clone();
        let app = mock_builder()
            .manage(state.clone())
            .invoke_handler(tauri::generate_handler![super::export_history])
            .build(mock_context(noop_assets()))
            .expect("build mock app");
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("build mock webview");
        let url = if cfg!(windows) {
            "http://tauri.localhost"
        } else {
            "tauri://localhost"
        };

        let mk = |id: &str, src: &str, lang: &str, provider: &str, starred: bool, source: &str| {
            crate::types::TranslationRecord {
                id: id.to_string(),
                source_text: src.to_string(),
                translated_text: format!("[译]{src}"),
                source_lang: lang.split('→').next().unwrap_or("en").to_string(),
                target_lang: lang.split('→').nth(1).unwrap_or("zh").to_string(),
                provider: provider.to_string(),
                created_at: 1_700_000_000_000,
                duration_ms: Some(10),
                is_starred: starred,
                source: source.to_string(),
            }
        };
        rt.block_on(async {
            state
                .history
                .insert(&mk(
                    "r1",
                    "Knowledge mountain",
                    "en→zh",
                    "deepl",
                    true,
                    "clipboard",
                ))
                .await
                .unwrap();
            state
                .history
                .insert(&mk(
                    "r2",
                    "Knowledge river",
                    "en→zh",
                    "google",
                    false,
                    "manual",
                ))
                .await
                .unwrap();
            state
                .history
                .insert(&mk("r3", "Sunshine", "ja→zh", "deepl", false, "clipboard"))
                .await
                .unwrap();
        });

        let call = |args: Value| -> Vec<Value> {
            let body = get_ipc_response(
                &webview,
                tauri::webview::InvokeRequest {
                    cmd: "export_history".to_string(),
                    callback: tauri::ipc::CallbackFn(0),
                    error: tauri::ipc::CallbackFn(1),
                    url: url.parse().unwrap(),
                    body: tauri::ipc::InvokeBody::Json(args),
                    headers: Default::default(),
                    invoke_key: INVOKE_KEY.to_string(),
                },
            )
            .unwrap_or_else(|e| panic!("export_history IPC 失败: {e}"));
            let text: String = body.deserialize().unwrap();
            serde_json::from_str(&text).unwrap()
        };

        assert_eq!(call(json!({})).len(), 3, "不传 params 仍导出全库");
        assert_eq!(
            call(json!({ "params": { "search": "knowledge", "limit": 0, "offset": 0 } })).len(),
            2
        );
        let manual = call(json!({
            "params": { "limit": 0, "offset": 0, "source_type": "manual" }
        }));
        assert_eq!(manual.len(), 1);
        assert_eq!(manual[0]["id"], "r2");
        let starred = call(json!({
            "params": { "limit": 0, "offset": 0, "starred_only": true }
        }));
        assert_eq!(starred.len(), 1);
        assert_eq!(starred[0]["id"], "r1");
        // 分页参数被忽略：limit=1 仍导出全部匹配项
        let all_deepl = call(json!({
            "params": { "limit": 1, "offset": 0, "provider": "deepl" }
        }));
        assert_eq!(all_deepl.len(), 2);
        let count = rt
            .block_on(
                state
                    .history
                    .count(Some("knowledge"), false, None, None, Some("deepl")),
            )
            .unwrap();
        let matched = call(json!({
            "params": { "limit": 0, "offset": 0, "search": "knowledge", "provider": "deepl" }
        }));
        assert_eq!(matched.len() as i64, count);

        rt.block_on(rig.teardown());
    }
}
