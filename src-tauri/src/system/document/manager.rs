// src-tauri/src/system/document/manager.rs
// 文稿任务的运行时管理器。
//
// 设计要点：
//
// 1. **每个任务单段在飞**：`run_job` 是串行循环，上一段结束后才处理下一段。
//    这既是「有界工作」的要求，也让进度语义简单（done 数单调增）。
// 2. **任务之间串行**：全局 `run_lock` 保证同一时刻只有一个文稿在打 provider。
//    交互式单段翻译（剪贴板/手动）走别的路径，不受这把锁影响，因此不会被
//    后台文稿饿死。
// 3. **取消能中止网络请求**：`tokio::select!` 在 CancellationToken 与翻译
//    future 之间竞争。取消后迟到的结果不会被写回任务（循环已退出）。
// 4. **暂停在分段边界生效**：每段开始前检查暂停标志；正在飞的那一段
//    会跑完（不中断已发出的请求），符合「暂停不丢失已完成工作」的语义。
// 5. **事件携带 job_id + revision**：前端据此丢弃过时事件。
//
// 可测试性：真正的翻译调用被抽象成 `SegmentTranslator` trait，测试注入
// 假实现，无需 Tauri 运行时或网络。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

use crate::domain::document::{DocumentJob, JobSnapshot, JobState, SegmentStatus};
use crate::error::AppError;

/// 单个分段的翻译结果。
#[derive(Debug, Clone)]
pub struct SegmentOutcome {
    pub translated: String,
    pub provider: Option<String>,
}

/// 分段翻译抽象：生产实现调用 TranslationEngine，测试注入假实现。
#[async_trait::async_trait]
pub trait SegmentTranslator: Send + Sync {
    async fn translate_segment(
        &self,
        text: &str,
        target_lang: &str,
        source_lang: Option<&str>,
    ) -> Result<SegmentOutcome, AppError>;

    /// 当前配置的主力翻译源 id（用于把非主力源的成功结果标为降级）。
    /// 测试替身默认返回 None（快照不归主力/降级，按 provider 原值展示）。
    async fn primary_provider(&self) -> Option<String> {
        None
    }
}

/// 文稿任务对外事件。
#[derive(Debug, Clone)]
pub enum JobEvent {
    /// 进度/状态变化（含分段完成）
    Progress(JobSnapshot),
    /// 任务进入终态
    Finished(JobSnapshot),
}

/// 事件接收器。生产实现 emit 到 Tauri；测试收集到 Vec。
pub type JobEventSink = Arc<dyn Fn(JobEvent) + Send + Sync>;

/// 一次性放行凭证的有效期。
const OVERRIDE_TTL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// 一个任务的可变运行时状态。
struct JobRuntime {
    job: DocumentJob,
    cancel: CancellationToken,
    paused: AtomicBool,
    /// 建任务时扫到的敏感规则代码（None = 未命中）。
    ///
    /// 在**创建任务时**扫描而不是每段翻译时扫描：文稿可能上千段，逐段
    /// 判定会让同一份文档反复撞同一条规则；而且用户确认一次应当覆盖
    /// 整份文档，而不是每段弹一次。
    sensitive_rule: Option<String>,
    /// 一次性放行凭证的过期时刻。None = 未放行。
    ///
    /// 这是「不得仅信任前端 force=true」的落点：凭证存在后端，绑定任务，
    /// 消费一次即失效，且有 5 分钟时效。
    override_until: Option<std::time::Instant>,
    /// 防止同一任务有多个 run_job 同时挂在全局 run_lock 上：
    /// 第一个循环退出前若收到暂停后又快速恢复，第二个循环不得并发启动。
    run_generation: u64,
}

/// 任务句柄：注册表里存的就是它。
pub struct JobHandle {
    runtime: Mutex<JobRuntime>,
    /// 同一任务串行运行：避免重复 start/resume 派生出多个等待 run_lock 的循环。
    run_guard: Mutex<()>,
}

impl JobHandle {
    /// 取任务快照。
    pub async fn snapshot(&self) -> JobSnapshot {
        self.runtime.lock().await.job.snapshot()
    }

    /// 任务 id。
    pub async fn id(&self) -> String {
        self.runtime.lock().await.job.id.clone()
    }

    /// 请求取消。
    pub async fn cancel(&self) {
        // 先在锁内取消 token：立即唤醒 `tokio::select!` 中的在飞请求，
        // 不需要等待 `runtime` 锁以外的其它异步操作。
        let mut rt = self.runtime.lock().await;
        rt.cancel.cancel();
        rt.paused.store(false, Ordering::SeqCst);
        rt.job.mark_cancelled();
    }

    /// 请求暂停（分段边界生效；仍在排队的 Pending 任务也可进入 Paused）。
    pub async fn pause(&self) -> bool {
        let mut rt = self.runtime.lock().await;
        let changed = rt.job.mark_paused();
        // 即使 job 已进入 Paused（例如排队时 paused），也确保原子标志同步。
        if changed {
            rt.paused.store(true, Ordering::SeqCst);
            // 广播一次进度事件由调用方/循环负责；这里直接通知 sink 不可见（无 sink），
            // 依靠下一次循环或调用方返回的快照同步前端。为让排队任务的暂停立即反映到 UI，
            // 由 pause_document_job 读取快照后触发一次 emit（见 manager.emit_snapshot）。
        }
        changed
    }

    /// 恢复执行：清除暂停标志并允许从 Paused/Pending/Partial 进入 Running。
    ///
    /// 对 Cancelled 且仍有未完成段的任务（用户取消后改主意继续剩余段落），
    /// 必须同时更换 CancellationToken 并 `reopen_for_retry()` 回到 Pending，否则
    /// 旧 token 已 cancelled 会让新循环一启动就退出。Done/Preserved 段绝不重译。
    pub async fn resume(&self) -> bool {
        let mut rt = self.runtime.lock().await;
        if rt.job.state == JobState::Cancelled {
            if !rt.job.has_pending() {
                return false;
            }
            rt.cancel = CancellationToken::new();
            rt.paused.store(false, Ordering::SeqCst);
            rt.job.recount_after_retry_reset();
            rt.job.reopen_for_retry();
            rt.job.bump_revision();
            rt.run_generation = rt.run_generation.wrapping_add(1);
            return true;
        }
        rt.paused.store(false, Ordering::SeqCst);
        rt.job.mark_running()
    }

    /// 分段视图（全量）：复制全部、兼容旧调用或测试使用。
    pub async fn segment_views(&self) -> Vec<SegmentView> {
        self.segment_views_range(0, usize::MAX).await
    }

    /// 分段视图（分页）：只在锁内克隆请求窗口的字符串，避免大文档每次 IPC
    /// 都深拷贝全部 20,000 段的原文与译文。
    pub async fn segment_views_range(&self, offset: usize, limit: usize) -> Vec<SegmentView> {
        let rt = self.runtime.lock().await;
        if offset >= rt.job.segments.len() || limit == 0 {
            return Vec::new();
        }
        let end = offset.saturating_add(limit).min(rt.job.segments.len());
        rt.job.segments[offset..end]
            .iter()
            .map(|seg| SegmentView {
                status: status_name(seg.status),
                source_text: seg.spec.text.clone(),
                translated_text: seg.translated_text.clone(),
                error_code: seg.error_code.clone(),
                provider: seg.provider.clone(),
            })
            .collect()
    }

    /// 渲染导出文本；任务状态不允许导出时返回明确原因（不误报成「文稿为空」）。
    pub async fn render_export(&self) -> Result<String, AppError> {
        let rt = self.runtime.lock().await;
        if !rt.job.state.allows_export() {
            return Err(AppError::ConfigError(
                "只有已完成或部分完成的任务可以导出".to_string(),
            ));
        }
        rt.job
            .ensure_exportable()
            .map_err(|e| AppError::ConfigError(e.to_string()))?;
        Ok(rt.job.render_export())
    }

    /// 是否为结构保留任务。
    pub async fn is_structured(&self) -> bool {
        self.runtime.lock().await.job.structured.is_some()
    }

    /// 源文件路径（仅用于导出时禁止覆盖源文件；不回传前端）。
    pub async fn source_path(&self) -> Option<std::path::PathBuf> {
        self.runtime.lock().await.job.source_path.clone()
    }

    /// 生成结构保留导出产物；纯文本任务返回 None。
    pub async fn build_structured_export(
        &self,
    ) -> Result<Option<crate::domain::document_adapter::ExportArtifact>, AppError> {
        // 锁内只取轻量输入（Arc 源文档 + 结果快照），ZIP/XML/PDF 重建与
        // 校验放到阻塞线程池，避免压缩大文档时占住 Tokio 异步 worker。
        let input = {
            let rt = self.runtime.lock().await;
            rt.job
                .ensure_exportable()
                .map_err(|e| AppError::DocumentExportFailed(e.to_string()))?;
            rt.job
                .structured
                .clone()
                .map(|structured| (structured, rt.job.unit_results()))
        };
        let Some((structured, results)) = input else {
            return Ok(None);
        };
        let artifact = tokio::task::spawn_blocking(move || structured.rebuild(&results))
            .await
            .map_err(|e| {
                tracing::warn!(event = "export_rebuild_join_failed", error = %e, "文档重建任务异常结束");
                AppError::DocumentExportFailed("生成导出文件时内部处理中断，请重新导入文档后重试".to_string())
            })?;
        match artifact {
            Ok(artifact) => Ok(Some(artifact)),
            Err(e) => Err(AppError::DocumentExportFailed(e.to_string())),
        }
    }

    /// 该任务是否需要用户显式放行才能开始翻译。
    ///
    /// 返回 Some(规则代码) 表示建任务时扫到了敏感形态，且当前没有有效的
    /// 放行凭证。调用方（启动命令）据此拒绝启动并让前端弹确认。
    pub async fn blocked_rule(&self) -> Option<String> {
        let rt = self.runtime.lock().await;
        let rule = rt.sensitive_rule.as_ref()?;
        match rt.override_until {
            Some(until) if std::time::Instant::now() < until => None,
            _ => Some(rule.clone()),
        }
    }

    /// 用户显式放行：写入一次性凭证（绑定任务、5 分钟时效）。
    pub async fn grant_override(&self) -> bool {
        let mut rt = self.runtime.lock().await;
        if rt.sensitive_rule.is_none() {
            return false;
        }
        rt.override_until = Some(std::time::Instant::now() + OVERRIDE_TTL);
        true
    }
}

/// 一个分段的前端视图。
#[derive(Debug, Clone)]
pub struct SegmentView {
    pub status: String,
    pub source_text: String,
    pub translated_text: Option<String>,
    pub error_code: Option<String>,
    pub provider: Option<String>,
}

fn status_name(s: SegmentStatus) -> String {
    match s {
        SegmentStatus::Pending => "pending",
        SegmentStatus::Running => "running",
        SegmentStatus::Done => "done",
        SegmentStatus::Failed => "failed",
        SegmentStatus::Preserved => "preserved",
    }
    .to_string()
}

/// 文稿任务管理器。
pub struct DocumentJobManager {
    jobs: RwLock<HashMap<String, Arc<JobHandle>>>,
    /// 全局串行锁：同一时刻只有一个文稿任务在处理分段。
    run_lock: Mutex<()>,
    sink: JobEventSink,
}

impl DocumentJobManager {
    pub fn new(sink: JobEventSink) -> Self {
        Self {
            jobs: RwLock::new(HashMap::new()),
            run_lock: Mutex::new(()),
            sink,
        }
    }

    /// 注册一个新任务，返回句柄。
    pub async fn register(&self, job: DocumentJob) -> Arc<JobHandle> {
        self.register_with_sensitivity(job, None).await
    }

    /// 注册任务，并带上建任务时扫到的敏感规则。
    ///
    /// 敏感扫描在**导入时**做一次：文稿可能有上千段，逐段判定会让同一份
    /// 文档反复撞同一条规则；而且用户确认一次应当覆盖整份文档。
    pub async fn register_with_sensitivity(
        &self,
        job: DocumentJob,
        sensitive_rule: Option<String>,
    ) -> Arc<JobHandle> {
        let handle = Arc::new(JobHandle {
            runtime: Mutex::new(JobRuntime {
                job,
                cancel: CancellationToken::new(),
                paused: AtomicBool::new(false),
                sensitive_rule,
                override_until: None,
                run_generation: 0,
            }),
            run_guard: Mutex::new(()),
        });
        let id = handle.id().await;
        self.jobs.write().await.insert(id, handle.clone());
        handle
    }

    /// 取消所有任务（应用退出时调用，避免退出被在途网络请求拖住）。
    ///
    /// **async 而非 blocking_read**：退出回调在主线程，若某个任务正持有
    /// 锁并处于 await，`blocking_read` 会永久卡死主线程。这里用 async
    /// 版本，由调用方 `block_on` —— 锁只被短暂持有，不会跨 await。
    pub async fn cancel_all(&self) {
        let handles: Vec<_> = self.jobs.read().await.values().cloned().collect();
        for handle in handles {
            handle.runtime.lock().await.cancel.cancel();
        }
    }

    /// 按 id 取句柄。
    pub async fn get(&self, job_id: &str) -> Option<Arc<JobHandle>> {
        self.jobs.read().await.get(job_id).cloned()
    }

    /// 移除任务（取消并丢弃）。
    pub async fn remove(&self, job_id: &str) -> bool {
        if let Some(handle) = self.jobs.write().await.remove(job_id) {
            handle.cancel().await;
            true
        } else {
            false
        }
    }

    /// 所有任务的快照（用于面板重开时恢复显示）。
    ///
    /// 底层 `jobs` 是 HashMap，遍历顺序随机；这里按 `job_id` 字典序稳定排序，
    /// 保证调用方看到的列表顺序跨调用一致（前端再按状态优先级 + revision 选最新任务）。
    pub async fn snapshots(&self) -> Vec<JobSnapshot> {
        let handles: Vec<_> = self.jobs.read().await.values().cloned().collect();
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            let snap = handle.snapshot().await;
            out.push((snap.job_id.clone(), snap));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.into_iter().map(|(_, snap)| snap).collect()
    }

    fn emit(&self, event: JobEvent) {
        (self.sink)(event);
    }

    /// 控制命令（暂停）改变状态后主动推送一次快照，使排队中的任务也能立即通知前端。
    pub async fn emit_snapshot(&self, handle: &Arc<JobHandle>) {
        self.emit(JobEvent::Progress(handle.snapshot().await));
    }

    /// 执行任务：串行处理每个待办分段，直到完成/取消/暂停。
    ///
    /// 返回任务结束时的快照。取消或暂停时不推进任务终态（暂停保留
    /// Partial/Running 语义，取消已是 Cancelled）。
    pub async fn run_job(&self, handle: Arc<JobHandle>, translator: Arc<dyn SegmentTranslator>) {
        // 同一任务同一时刻只允许一个 run_job 实例在运行或排队等 run_lock：
        // 后到者在 `try_lock` 失败时直接返回，不再往全局 run_lock 队列里堆积。
        // 唯一例外：任务当前处于 Paused（排队暂停后恢复）时，旧循环可能即将退出；
        // 由于旧循环在暂停检查前释放 runtime 锁并立刻 return，这里先 try_lock 失败
        // 的场景由 `resume` 侧重新 spawn 保证推进。
        // 防并发双循环：正常情况下后到的重复 run_job 直接退出。
        // 例外：cancel 后立刻 resume/retry 的场景——旧循环正握着 run_guard 在
        // cancelled() 分支收尾（只需一次锁交接，微秒级），而新任务状态已被置回 Pending。
        // 此时若直接 return，新循环就永远丢了这个任务。因此仅当「state 是 Pending 且
        // token 未取消」时短暂自旋等待旧循环释放 run_guard（上限 500ms），拿到锁后仍走
        // 下面完整的取消/敏感门/暂停复查，绝不会出现两条并行循环。
        let _job_guard = {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            loop {
                match handle.run_guard.try_lock() {
                    Ok(g) => break g,
                    Err(_) => {
                        let should_wait = {
                            let rt = handle.runtime.lock().await;
                            rt.job.state == JobState::Pending
                                && !rt.cancel.is_cancelled()
                                && !rt.paused.load(Ordering::SeqCst)
                        };
                        if !should_wait || std::time::Instant::now() >= deadline {
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                }
            }
        };

        // 排队等全局 run_lock 时也监听取消，避免任务排在长任务后面却被用户取消后
        // 仍阻塞等到前面任务跑完才退出。
        let wait_cancel = {
            let rt = handle.runtime.lock().await;
            rt.cancel.clone()
        };
        let _serial = tokio::select! {
            biased;
            _ = wait_cancel.cancelled() => return,
            guard = self.run_lock.lock() => guard,
        };

        let my_generation = {
            let mut rt = handle.runtime.lock().await;
            // 拿到全局锁后立刻复查取消：取消在排队期间发生时状态已是 Cancelled，
            // 上面的 `mark_running` 会拒绝（终态），此处也提前退出。
            if rt.cancel.is_cancelled() {
                return;
            }
            // 敏感内容未获放行：拒绝启动，让前端弹确认（不发送任何请求）
            if let Some(rule) = rt.sensitive_rule.clone() {
                let allowed = matches!(
                    rt.override_until,
                    Some(until) if std::time::Instant::now() < until
                );
                if !allowed {
                    tracing::info!(
                        event = "document_sensitive_blocked",
                        rule = rule.as_str(),
                        "[document] 文稿命中敏感内容，等待用户显式放行"
                    );
                    return;
                }
            }
            // 排队时被暂停：拿到锁也不能变成 Running。
            if rt.paused.load(Ordering::SeqCst) || rt.job.state == JobState::Paused {
                rt.paused.store(true, Ordering::SeqCst);
                let snap = rt.job.snapshot();
                drop(rt);
                self.emit(JobEvent::Progress(snap));
                return;
            }
            if !rt.job.mark_running() {
                return;
            }
            rt.run_generation = rt.run_generation.wrapping_add(1);
            rt.run_generation
        };
        self.emit(JobEvent::Progress(handle.snapshot().await));

        loop {
            // 取消 / 暂停 / 取下一段合并到同一把 runtime 锁内完成（游标 O(1) 推进）。
            let next = {
                let mut rt = handle.runtime.lock().await;
                if rt.cancel.is_cancelled() {
                    let snap = rt.job.snapshot();
                    // 在仍持有 runtime 锁时先释放 run_guard：后续 resume/retry 必须拿到
                    // runtime 锁，因此不可能在 run_guard 已释放而本循环尚未退出的窗口内误判。
                    drop(_job_guard);
                    drop(rt);
                    self.emit(JobEvent::Finished(snap));
                    return;
                }
                if rt.paused.load(Ordering::SeqCst) {
                    // 若被并发的重复 start 调用了 mark_running（状态暂时变回 Running），
                    // 在退出前恢复 Paused，杜绝前端永远显示“翻译中”但不再推进。
                    rt.job.mark_paused();
                    let snap = rt.job.snapshot();
                    drop(_job_guard);
                    drop(rt);
                    self.emit(JobEvent::Progress(snap));
                    return;
                }
                if rt.run_generation != my_generation {
                    return;
                }
                match rt.job.take_next_pending() {
                    Some(idx) => {
                        // 段开始不单独发 Progress 事件：state 与 done 均未变化，
                        // 前端不会因它刷新分段视图，20,000 段可省掉一半事件与锁开销。
                        let text = rt.job.segments[idx].spec.text.clone();
                        let target_lang = rt.job.target_lang.clone();
                        let source_lang = rt.job.source_lang.clone();
                        let cancel_token = rt.cancel.clone();
                        Some((idx, text, target_lang, source_lang, cancel_token))
                    }
                    None => {
                        rt.job.settle();
                        let snap = rt.job.snapshot();
                        drop(rt);
                        self.emit(JobEvent::Finished(snap));
                        return;
                    }
                }
            };

            let Some((index, text, target_lang, source_lang, cancel_token)) = next else {
                continue;
            };

            // 取消与翻译竞争：取消会立刻放弃这次请求；外部 cancel() 已把 Running 段退回 Pending。
            let outcome = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    let rt = handle.runtime.lock().await;
                    // 若旧 token 被取消后用户已立刻发起重试（更换了新 token），
                    // 本循环退出即可，不得把新任务状态广播成 Finished(Cancelled)。
                    let snap = rt.job.snapshot();
                    let emit_finished = rt.cancel.is_cancelled();
                    drop(_job_guard);
                    drop(rt);
                    if emit_finished {
                        self.emit(JobEvent::Finished(snap));
                    }
                    return;
                }
                result = translator.translate_segment(
                    &text,
                    &target_lang,
                    source_lang.as_deref(),
                ) => result,
            };

            // 写回结果
            {
                let primary_provider = translator.primary_provider().await;
                let mut rt = handle.runtime.lock().await;
                // 取消后到达的结果必须丢弃（不写入、不推进进度）
                if rt.cancel.is_cancelled() {
                    let snap = rt.job.snapshot();
                    drop(_job_guard);
                    drop(rt);
                    self.emit(JobEvent::Finished(snap));
                    return;
                }
                if primary_provider.is_some() {
                    rt.job.set_primary_provider(primary_provider);
                }
                match outcome {
                    Ok(SegmentOutcome {
                        translated,
                        provider,
                    }) => {
                        rt.job.mark_segment_done(index, translated, provider);
                    }
                    Err(e) => {
                        rt.job
                            .mark_segment_failed(index, e.error_code().to_string());
                    }
                }
            }
            self.emit(JobEvent::Progress(handle.snapshot().await));
        }
    }

    /// 重试所有失败段：把 Failed 重置为 Pending 后重新运行。
    ///
    /// 只重置失败段 —— 成功段永不重译（这是状态机的硬不变量）。
    pub async fn retry_failed(&self, handle: &Arc<JobHandle>) -> bool {
        {
            let mut rt = handle.runtime.lock().await;
            // 允许重试的状态：Partial（部分失败）、Failed（全部失败）、
            // Cancelled（用户取消后改主意）。Completed 是唯一不允许的终态 ——
            // 全部成功时没有失败段或剩余段可重试。
            match rt.job.state {
                JobState::Completed | JobState::Running | JobState::Paused => return false,
                _ => {}
            }
            let mut any = false;
            for seg in rt.job.segments.iter_mut() {
                if seg.status == SegmentStatus::Failed {
                    seg.status = SegmentStatus::Pending;
                    seg.error_code = None;
                    seg.provider = None;
                    any = true;
                }
            }
            if !any {
                // 取消任务时若在飞段与剩余段都退回 Pending（无 Failed 段），
                // 只要还有未完成可翻译段仍允许恢复执行（补跑剩余段），成功段不重译。
                if !(rt.job.state == JobState::Cancelled && rt.job.has_unfinished_translate()) {
                    return false;
                }
            }
            // 同步修正 failed_count 缓存与游标（失败段重置后可能排在游标之前）。
            rt.job.recount_after_retry_reset();
            // 取消任务重试时必须换新的 CancellationToken：旧 token 已 cancelled，
            // 不更换会在 run_job 第一轮立刻取消退出（历史隐藏 bug）。
            rt.cancel = CancellationToken::new();
            rt.paused.store(false, Ordering::SeqCst);
            // 任务本身也要回到可运行态：Failed/Partial 都是终态，不重置的话
            // `mark_running` 会拒绝启动，重试就变成空操作。
            rt.job.reopen_for_retry();
            rt.job.bump_revision();
            // 使仍挂在旧请求上的上一轮循环在醒来后直接退出，不与新循环并发。
            rt.run_generation = rt.run_generation.wrapping_add(1);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::document::{SegmentKind, SegmentSpec};
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    /// 记录调用并返回固定译文的假翻译器。
    struct FakeTranslator {
        calls: AtomicUsize,
        fail_from: Option<usize>,
        delay: Duration,
    }

    impl FakeTranslator {
        fn ok() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                fail_from: None,
                delay: Duration::ZERO,
            }
        }

        fn failing_from(n: usize) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                fail_from: Some(n),
                delay: Duration::ZERO,
            }
        }

        fn slow(delay: Duration) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                fail_from: None,
                delay,
            }
        }
    }

    #[async_trait::async_trait]
    impl SegmentTranslator for FakeTranslator {
        async fn translate_segment(
            &self,
            text: &str,
            _target_lang: &str,
            _source_lang: Option<&str>,
        ) -> Result<SegmentOutcome, AppError> {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(limit) = self.fail_from {
                if n >= limit {
                    return Err(AppError::Timeout { timeout_secs: 3 });
                }
            }
            Ok(SegmentOutcome {
                translated: format!("[{}]", text),
                provider: Some("fake".to_string()),
            })
        }
    }

    fn job_with(n: usize) -> DocumentJob {
        job_with_id(&format!("job-{}", n), n)
    }

    /// 显式 id 的任务构造：`jobs_are_serialized` 需要两个**不同 id** 的
    /// 任务，否则注册表按 id 覆盖、后一个顶掉前一个。
    fn job_with_id(id: &str, n: usize) -> DocumentJob {
        let specs = (0..n)
            .map(|i| SegmentSpec {
                kind: SegmentKind::Translate,
                text: format!("段{}", i),
            })
            .collect();
        DocumentJob::new(
            id.to_string(),
            "a.txt".to_string(),
            "en".to_string(),
            None,
            specs,
        )
    }

    fn collect_sink() -> (JobEventSink, Arc<Mutex<Vec<JobEvent>>>) {
        let store = Arc::new(Mutex::new(Vec::new()));
        let s = store.clone();
        let sink: JobEventSink = Arc::new(move |ev| {
            // 同步收集：测试里用 try_lock 避免阻塞异步运行时
            if let Ok(mut guard) = s.try_lock() {
                guard.push(ev);
            }
        });
        (sink, store)
    }

    #[tokio::test]
    async fn all_segments_succeed_completes_the_job() {
        let (sink, events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(3)).await;
        let translator = Arc::new(FakeTranslator::ok());

        mgr.run_job(handle.clone(), translator).await;

        let snap = handle.snapshot().await;
        assert_eq!(snap.state, JobState::Completed);
        assert_eq!(snap.done, 3);
        assert_eq!(snap.progress, 100);

        let evs = events.lock().await;
        assert!(
            evs.iter()
                .any(|e| matches!(e, JobEvent::Finished(s) if s.state == JobState::Completed)),
            "必须发出 Finished 事件"
        );
    }

    #[tokio::test]
    async fn one_failure_yields_partial_and_keeps_successes() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(3)).await;
        let translator = Arc::new(FakeTranslator::failing_from(1));

        mgr.run_job(handle.clone(), translator).await;

        let snap = handle.snapshot().await;
        assert_eq!(snap.state, JobState::Partial);
        assert_eq!(snap.done, 1);
        assert_eq!(snap.failed, 2);
    }

    #[tokio::test]
    async fn cancel_stops_the_run_and_marks_job_cancelled() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(5)).await;
        let translator = Arc::new(FakeTranslator::slow(Duration::from_millis(200)));

        let h = handle.clone();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            h.cancel().await;
        });

        mgr.run_job(handle.clone(), translator).await;
        cancel_task.await.unwrap();

        let snap = handle.snapshot().await;
        assert_eq!(snap.state, JobState::Cancelled);
        assert!(snap.done < 5, "取消后不应继续处理全部段");
    }

    #[tokio::test]
    async fn pause_takes_effect_at_segment_boundary() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(4)).await;
        let translator = Arc::new(FakeTranslator::slow(Duration::from_millis(30)));

        let h = handle.clone();
        let pause_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(45)).await;
            h.pause().await;
        });

        mgr.run_job(handle.clone(), translator).await;
        pause_task.await.unwrap();

        let snap = handle.snapshot().await;
        assert_eq!(snap.state, JobState::Paused, "暂停后任务应停在 Paused");
        assert!(snap.done >= 1, "已完成段必须保留");
        assert!(snap.done < 4, "暂停后不得继续处理全部段");
    }

    #[tokio::test]
    async fn resume_does_not_retranslate_done_segments() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(4)).await;
        let translator = Arc::new(FakeTranslator::slow(Duration::from_millis(20)));

        let h = handle.clone();
        let pause_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            h.pause().await;
        });
        mgr.run_job(handle.clone(), translator.clone()).await;
        pause_task.await.unwrap();

        let done_before = handle.snapshot().await.done;
        assert!(done_before >= 1);

        // 恢复并跑完
        handle.resume().await;
        mgr.run_job(handle.clone(), translator).await;

        let snap = handle.snapshot().await;
        assert_eq!(snap.state, JobState::Completed);
        assert_eq!(snap.done, 4);
    }

    #[tokio::test]
    async fn retry_failed_only_resets_failed_segments() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(3)).await;
        let translator = Arc::new(FakeTranslator::failing_from(1));
        mgr.run_job(handle.clone(), translator).await;

        let before = handle.snapshot().await;
        assert_eq!(before.done, 1);
        assert_eq!(before.failed, 2);

        assert!(mgr.retry_failed(&handle).await);

        // 重试成功后全部完成
        let translator = Arc::new(FakeTranslator::ok());
        mgr.run_job(handle.clone(), translator).await;
        let after = handle.snapshot().await;
        assert_eq!(after.state, JobState::Completed);
        assert_eq!(after.done, 3);
    }

    #[tokio::test]
    async fn retry_is_refused_for_completed_job() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(2)).await;
        mgr.run_job(handle.clone(), Arc::new(FakeTranslator::ok()))
            .await;
        assert!(!mgr.retry_failed(&handle).await, "已完成任务不得重试");
    }

    #[tokio::test]
    async fn jobs_are_serialized() {
        let (sink, _events) = collect_sink();
        let mgr = Arc::new(DocumentJobManager::new(sink));
        let a = mgr.register(job_with_id("job-a", 2)).await;
        let b = mgr.register(job_with_id("job-b", 2)).await;

        let m1 = mgr.clone();
        let m2 = mgr.clone();
        let t1 = tokio::spawn(async move {
            m1.run_job(a, Arc::new(FakeTranslator::slow(Duration::from_millis(20))))
                .await;
        });
        let t2 = tokio::spawn(async move {
            m2.run_job(b, Arc::new(FakeTranslator::slow(Duration::from_millis(20))))
                .await;
        });
        t1.await.unwrap();
        t2.await.unwrap();
        // 两个任务都完成，且没有并发交错导致的重复处理
        let snaps = mgr.snapshots().await;
        assert_eq!(snaps.len(), 2);
        assert!(snaps.iter().all(|s| s.state == JobState::Completed));
    }

    #[tokio::test]
    async fn cancel_after_done_does_not_rewrite_results() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(1)).await;
        mgr.run_job(handle.clone(), Arc::new(FakeTranslator::ok()))
            .await;
        let snap = handle.snapshot().await;
        assert_eq!(snap.state, JobState::Completed);

        // 取消已完成任务：mark_cancelled 应被拒绝
        handle.cancel().await;
        assert_eq!(
            handle.snapshot().await.state,
            JobState::Completed,
            "已完成任务不得被取消改写"
        );
    }

    // ── 敏感内容放行 ──────────────────────────────────────────────────

    #[tokio::test]
    async fn sensitive_job_refuses_to_run_without_override() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr
            .register_with_sensitivity(job_with(2), Some("SENSITIVE_JWT".to_string()))
            .await;

        assert_eq!(
            handle.blocked_rule().await.as_deref(),
            Some("SENSITIVE_JWT")
        );

        // 未放行就运行：不得发起任何分段翻译
        let translator = Arc::new(FakeTranslator::ok());
        mgr.run_job(handle.clone(), translator).await;

        let snap = handle.snapshot().await;
        assert_eq!(snap.state, JobState::Pending, "未放行的任务不得开始");
        assert_eq!(snap.done, 0);
    }

    #[tokio::test]
    async fn grant_override_unblocks_the_job() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr
            .register_with_sensitivity(job_with(2), Some("SENSITIVE_JWT".to_string()))
            .await;

        assert!(handle.grant_override().await);
        assert_eq!(handle.blocked_rule().await, None, "放行后不得再拦截");

        mgr.run_job(handle.clone(), Arc::new(FakeTranslator::ok()))
            .await;
        assert_eq!(handle.snapshot().await.state, JobState::Completed);
    }

    #[tokio::test]
    async fn clean_job_needs_no_override() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(1)).await;
        assert_eq!(handle.blocked_rule().await, None);
        assert!(
            !handle.grant_override().await,
            "无敏感内容的任务不该有放行凭证"
        );
    }

    #[tokio::test]
    async fn retry_works_after_full_failure() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(2)).await;
        mgr.run_job(handle.clone(), Arc::new(FakeTranslator::failing_from(0)))
            .await;
        assert_eq!(handle.snapshot().await.state, JobState::Failed);
        assert!(mgr.retry_failed(&handle).await, "全部失败后必须允许重试");
        mgr.run_job(handle.clone(), Arc::new(FakeTranslator::ok()))
            .await;
        assert_eq!(handle.snapshot().await.state, JobState::Completed);
    }

    #[tokio::test]
    async fn retry_is_refused_while_running() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(2)).await;
        {
            let mut rt = handle.runtime.lock().await;
            rt.job.mark_running();
        }
        assert!(!mgr.retry_failed(&handle).await, "运行中不得重试");
    }

    #[tokio::test]
    async fn cancel_all_stops_every_job() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let a = mgr.register(job_with_id("job-a", 3)).await;
        let b = mgr.register(job_with_id("job-b", 3)).await;
        mgr.cancel_all().await;
        // 取消后运行不得推进
        mgr.run_job(a.clone(), Arc::new(FakeTranslator::ok())).await;
        mgr.run_job(b.clone(), Arc::new(FakeTranslator::ok())).await;
        assert_eq!(a.snapshot().await.done, 0);
        assert_eq!(b.snapshot().await.done, 0);
    }

    #[tokio::test]
    async fn cancel_resets_in_flight_segment_back_to_pending() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(5)).await;
        let translator = Arc::new(FakeTranslator::slow(Duration::from_millis(5_000)));

        let m1 = mgr.run_job(handle.clone(), translator);
        let h = handle.clone();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            h.cancel().await;
        });
        tokio::time::timeout(Duration::from_millis(500), m1)
            .await
            .expect("取消必须在 500ms 内中止 5s 的在飞请求并返回");
        cancel_task.await.unwrap();

        let snap = handle.snapshot().await;
        assert_eq!(snap.state, JobState::Cancelled);
        assert_eq!(snap.done, 0);
        assert!(
            handle
                .segment_views()
                .await
                .iter()
                .all(|v| v.status != "running"),
            "取消后不得残留 running 分段"
        );
        assert_eq!(
            handle.segment_views().await[0].status,
            "pending",
            "被取消的在飞段应退回 pending"
        );
    }

    #[tokio::test]
    async fn pause_while_queued_enters_paused_and_never_runs_until_resume() {
        let (sink, _events) = collect_sink();
        let mgr = Arc::new(DocumentJobManager::new(sink));
        let holder = mgr.register(job_with_id("holder-p", 3)).await;
        let queued = mgr.register(job_with_id("queued-p", 4)).await;
        let translator = Arc::new(FakeTranslator::slow(Duration::from_millis(60)));

        let mh = mgr.clone();
        let t_h = translator.clone();
        let jh = tokio::spawn(async move { mh.run_job(holder, t_h).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let mq = mgr.clone();
        let hq = queued.clone();
        let t_q = translator.clone();
        let jq = tokio::spawn(async move { mq.run_job(hq, t_q).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(queued.pause().await, "排队中的 Pending 任务必须允许暂停");
        assert_eq!(queued.snapshot().await.state, JobState::Paused);

        jh.await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), jq)
            .await
            .expect("暂停的排队任务拿到锁后应立即退出，不得卡在 run_job")
            .unwrap();

        let snap = queued.snapshot().await;
        assert_eq!(
            snap.state,
            JobState::Paused,
            "排队暂停后任务不得变成 Running 空转"
        );
        assert_eq!(snap.done, 0, "暂停期间不得翻译任何分段");

        // 恢复后从第一段接着跑完
        assert!(queued.resume().await);
        mgr.run_job(queued.clone(), translator).await;
        assert_eq!(queued.snapshot().await.state, JobState::Completed);
        assert_eq!(queued.snapshot().await.done, 4);
    }

    #[tokio::test]
    async fn retry_failed_after_cancel_resets_cancellation_token() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(4)).await;

        // 第 0 段成功、第 1 段起失败 -> Partial；或者用失败 + 取消：
        // 先让前 1 段失败、第 2 段在飞时取消，使任务同时含 Failed 段和 Cancelled 状态。
        struct FailFirstOne(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl SegmentTranslator for FailFirstOne {
            async fn translate_segment(
                &self,
                text: &str,
                _t: &str,
                _s: Option<&str>,
            ) -> Result<SegmentOutcome, AppError> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Err(AppError::Timeout { timeout_secs: 3 });
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(SegmentOutcome {
                    translated: text.to_string(),
                    provider: None,
                })
            }
        }
        let t = Arc::new(FailFirstOne(Arc::new(AtomicUsize::new(0))));
        let m1 = mgr.run_job(handle.clone(), t);
        let h = handle.clone();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            h.cancel().await;
        });
        tokio::time::timeout(Duration::from_secs(2), m1)
            .await
            .expect("cancel returns");
        cancel_task.await.unwrap();
        assert_eq!(handle.snapshot().await.state, JobState::Cancelled);
        assert_eq!(handle.snapshot().await.failed, 1);

        assert!(
            mgr.retry_failed(&handle).await,
            "Cancelled 且含失败段时 retry_failed 必须可执行"
        );
        mgr.run_job(handle.clone(), Arc::new(FakeTranslator::ok()))
            .await;

        let snap = handle.snapshot().await;
        assert_eq!(
            snap.state,
            JobState::Completed,
            "取消后重试必须更换 CancellationToken 并真正执行，不得停在 Cancelled"
        );
        assert_eq!(snap.done, 4);
        assert_eq!(snap.failed, 0);
    }

    #[tokio::test]
    async fn resume_after_cancel_keeps_failed_count_and_reason_buckets_consistent() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(5)).await;

        // 前 1 段失败（NETWORK_ERROR），第 2 段在飞时取消：Cancelled 且保留 1 个 Failed 段。
        struct FailFirstThenHang(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl SegmentTranslator for FailFirstThenHang {
            async fn translate_segment(
                &self,
                text: &str,
                _t: &str,
                _s: Option<&str>,
            ) -> Result<SegmentOutcome, AppError> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Err(AppError::NetworkError("offline".into()));
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(SegmentOutcome {
                    translated: text.to_string(),
                    provider: None,
                })
            }
        }
        let m1 = mgr.run_job(
            handle.clone(),
            Arc::new(FailFirstThenHang(Arc::new(AtomicUsize::new(0)))),
        );
        let h = handle.clone();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            h.cancel().await;
        });
        tokio::time::timeout(Duration::from_secs(2), m1)
            .await
            .expect("cancel returns");
        cancel_task.await.unwrap();
        let before = handle.snapshot().await;
        assert_eq!(before.state, JobState::Cancelled);
        assert_eq!(before.failed, 1);
        assert_eq!(
            before.error_reasons.iter().map(|r| r.count).sum::<usize>(),
            1
        );

        // 「继续翻译」只补跑剩余 Pending 段，保留的 Failed 段不重跑；
        // 续跑段再次失败时，失败总数与失败原因桶合计必须一致。
        assert!(handle.resume().await);
        mgr.run_job(handle.clone(), Arc::new(FailingAll)).await;

        let after = handle.snapshot().await;
        assert_eq!(after.failed, 5);
        assert_eq!(
            after.error_reasons.iter().map(|r| r.count).sum::<usize>(),
            after.failed,
            "失败原因桶合计必须等于失败段总数"
        );
    }

    struct FailingAll;
    #[async_trait::async_trait]
    impl SegmentTranslator for FailingAll {
        async fn translate_segment(
            &self,
            _text: &str,
            _t: &str,
            _s: Option<&str>,
        ) -> Result<SegmentOutcome, AppError> {
            Err(AppError::NetworkError("offline".into()))
        }
    }

    #[tokio::test]
    async fn duplicate_run_job_calls_do_not_spawn_parallel_loops() {
        let (sink, events) = collect_sink();
        let mgr = Arc::new(DocumentJobManager::new(sink));
        let handle = mgr.register(job_with_id("dup-guard", 10)).await;
        let calls = Arc::new(AtomicUsize::new(0));
        struct Counting(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl SegmentTranslator for Counting {
            async fn translate_segment(
                &self,
                text: &str,
                _t: &str,
                _s: Option<&str>,
            ) -> Result<SegmentOutcome, AppError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                Ok(SegmentOutcome {
                    translated: text.to_string(),
                    provider: None,
                })
            }
        }
        let t_a: Arc<dyn SegmentTranslator> = Arc::new(Counting(calls.clone()));
        let t_b = t_a.clone();
        let m_a = mgr.clone();
        let m_b = mgr.clone();
        let h_a = handle.clone();
        let h_b = handle.clone();
        let ja = tokio::spawn(async move { m_a.run_job(h_a, t_a).await });
        tokio::time::sleep(Duration::from_millis(8)).await;
        let jb = tokio::spawn(async move { m_b.run_job(h_b, t_b).await });
        ja.await.unwrap();
        jb.await.unwrap();

        assert_eq!(
            calls.load(Ordering::SeqCst),
            10,
            "重复 run_job 不得产生第二条循环重复处理或排队空转"
        );
        assert_eq!(handle.snapshot().await.state, JobState::Completed);
        drop(events);
    }

    #[tokio::test]
    async fn cancel_with_zero_failed_segments_can_resume_remaining_via_retry_or_resume() {
        // 场景（真机已复现的缺口）：多段任务在只有成功段、0 失败段时被取消，
        // 在飞段与剩余段都是 Pending；旧 retry_failed 因 !any 直接返回 false，
        // 旧 resume 被 mark_running 拒绝 Cancelled —— 剩余段永远补不回来。
        let (sink, _events) = collect_sink();
        let mgr = Arc::new(DocumentJobManager::new(sink));
        let handle = mgr.register(job_with_id("cancel-resume", 6)).await;

        // 第 1 段 20ms 完成，后续段慢到 5s 供取消打断
        struct SlowAfterFirst(AtomicUsize);
        #[async_trait::async_trait]
        impl SegmentTranslator for SlowAfterFirst {
            async fn translate_segment(
                &self,
                text: &str,
                _t: &str,
                _s: Option<&str>,
            ) -> Result<SegmentOutcome, AppError> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return Ok(SegmentOutcome {
                        translated: format!("[done]{text}"),
                        provider: None,
                    });
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok(SegmentOutcome {
                    translated: format!("[done]{text}"),
                    provider: None,
                })
            }
        }
        let slow = Arc::new(SlowAfterFirst(AtomicUsize::new(0)));
        let m1 = {
            let mgr = mgr.clone();
            let h = handle.clone();
            tokio::spawn(async move { mgr.run_job(h, slow).await })
        };
        // 等第 1 段完成
        for _ in 0..50 {
            if handle.snapshot().await.done >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle.cancel().await;
        tokio::time::timeout(Duration::from_secs(2), m1)
            .await
            .expect("取消必须让第一轮循环退出")
            .unwrap();
        let cancelled = handle.snapshot().await;
        assert_eq!(cancelled.state, JobState::Cancelled);
        assert_eq!(cancelled.failed, 0);
        let done_before = cancelled.done;
        assert!(done_before >= 1 && done_before < 6);

        // 路径 A：resume() 直接恢复 Cancelled（模拟用户点「继续翻译」→ resume_document_job）
        assert!(
            handle.resume().await,
            "Cancelled 有未完成段时 resume 必须返回 true"
        );
        tokio::time::timeout(
            Duration::from_secs(3),
            mgr.run_job(handle.clone(), Arc::new(FakeTranslator::ok())),
        )
        .await
        .expect("恢复后 3 秒内必须跑完剩余段");
        let done_after = handle.snapshot().await;
        assert_eq!(done_after.state, JobState::Completed);
        assert_eq!(done_after.done, 6);
        assert_eq!(done_after.failed, 0);

        // 已完成任务 resume / retry_failed 均拒绝（Completed 不可重开不变量）
        assert!(!handle.resume().await);
        assert!(!mgr.retry_failed(&handle).await);

        // 路径 B：全部失败 0 成功后取消，再用 retry_failed 恢复（Failed 段重置路径）
        let h2 = mgr.register(job_with_id("cancel-retry-b", 4)).await;
        h2.cancel().await;
        assert!(
            mgr.retry_failed(&h2).await,
            "Cancelled 无失败段但有未完成段时 retry_failed 应返回 true"
        );
        mgr.run_job(h2.clone(), Arc::new(FakeTranslator::ok()))
            .await;
        assert_eq!(h2.snapshot().await.state, JobState::Completed);

        // 路径 C：真实并发竞态——在旧循环尚未完全退出时立刻 retry_failed + run_job，
        // run_guard 短自旋必须接住旧循环释放锁，不丢任务也不起并行循环
        let h3 = mgr.register(job_with_id("cancel-immediate-retry", 5)).await;
        let calls = Arc::new(AtomicUsize::new(0));
        struct SlowCount(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl SegmentTranslator for SlowCount {
            async fn translate_segment(
                &self,
                text: &str,
                _t: &str,
                _s: Option<&str>,
            ) -> Result<SegmentOutcome, AppError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(SegmentOutcome {
                    translated: format!("[t]{text}"),
                    provider: None,
                })
            }
        }
        let m_slow = {
            let mgr = mgr.clone();
            let h = h3.clone();
            tokio::spawn(async move { mgr.run_job(h, Arc::new(SlowCount(calls.clone()))).await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        h3.cancel().await;
        // 不等 m_slow 完全退出就立即 retry + 新一轮 run_job（复现用户「取消后马上点继续」）
        assert!(mgr.retry_failed(&h3).await);
        let m_fast = {
            let mgr = mgr.clone();
            let h = h3.clone();
            tokio::spawn(async move { mgr.run_job(h, Arc::new(FakeTranslator::ok())).await })
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            m_slow.await.unwrap();
            m_fast.await.unwrap();
        })
        .await
        .expect("立即重试不得死锁或丢循环");
        let s3 = h3.snapshot().await;
        assert_eq!(s3.state, JobState::Completed);
        assert_eq!(s3.done, 5);
        assert_eq!(s3.failed, 0);
    }

    #[tokio::test]
    async fn snapshots_are_sorted_by_job_id_and_carry_recovery_metadata() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        for id in ["z-last", "a-first", "m-mid"] {
            // 混合 Translate + Preserve 段验证 total_chars 统计与快照恢复字段
            let j = DocumentJob::new(
                id.to_string(),
                format!("{id}.html"),
                "zh".to_string(),
                Some("en".to_string()),
                vec![
                    SegmentSpec {
                        kind: SegmentKind::Translate,
                        text: "Hello world".to_string(),
                    },
                    SegmentSpec {
                        kind: SegmentKind::Preserve,
                        text: "   ".to_string(),
                    },
                ],
            );
            mgr.register(j).await;
        }
        let snaps = mgr.snapshots().await;
        let ids: Vec<_> = snaps.iter().map(|s| s.job_id.as_str()).collect();
        assert_eq!(ids, vec!["a-first", "m-mid", "z-last"]);
        for s in &snaps {
            assert_eq!(s.total_chars, 14, "Hello world 11 + 3 空格 = 14 字符");
            assert_eq!(s.page_count, None);
        }
    }

    #[tokio::test]
    async fn render_export_non_terminal_state_reports_not_exportable_not_empty_doc() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let h = mgr.register(job_with(2)).await;
        let err = h.render_export().await.unwrap_err();
        assert_eq!(err.error_code(), "CONFIG_ERROR");
        assert_eq!(
            err.to_string(),
            "配置错误：只有已完成或部分完成的任务可以导出"
        );
        assert!(!err.to_string().contains("没有可翻译的内容"));
    }

    #[tokio::test]
    async fn remove_drops_the_job() {
        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(1)).await;
        let id = handle.id().await;
        assert!(mgr.get(&id).await.is_some());
        assert!(mgr.remove(&id).await);
        assert!(mgr.get(&id).await.is_none());
        assert!(!mgr.remove(&id).await);
    }

    #[tokio::test]
    async fn snapshots_and_segment_views_expose_source_and_fallback_distribution() {
        struct MixedTranslator {
            calls: AtomicUsize,
            fail_third_once: AtomicBool,
            primary: Option<String>,
        }
        #[async_trait::async_trait]
        impl SegmentTranslator for MixedTranslator {
            async fn primary_provider(&self) -> Option<String> {
                self.primary.clone()
            }

            async fn translate_segment(
                &self,
                text: &str,
                _target_lang: &str,
                _source_lang: Option<&str>,
            ) -> Result<SegmentOutcome, AppError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if text == "段0" {
                    Ok(SegmentOutcome {
                        translated: format!("D:{}", text),
                        provider: Some("deepl".to_string()),
                    })
                } else if text == "段1" {
                    Ok(SegmentOutcome {
                        translated: format!("G:{}", text),
                        provider: Some("google".to_string()),
                    })
                } else if text == "段2" {
                    Ok(SegmentOutcome {
                        translated: format!("C:{}", text),
                        provider: Some("cache".to_string()),
                    })
                } else if text == "段3" {
                    if self.fail_third_once.swap(false, Ordering::SeqCst) {
                        Err(AppError::Timeout { timeout_secs: 3 })
                    } else {
                        Ok(SegmentOutcome {
                            translated: text.to_string(),
                            provider: Some("none".to_string()),
                        })
                    }
                } else {
                    Ok(SegmentOutcome {
                        translated: format!("D:{}", text),
                        provider: Some("deepl".to_string()),
                    })
                }
            }
        }

        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);
        let handle = mgr.register(job_with(5)).await;
        let translator = Arc::new(MixedTranslator {
            calls: AtomicUsize::new(0),
            fail_third_once: AtomicBool::new(true),
            primary: Some("deepl".to_string()),
        });

        mgr.run_job(handle.clone(), translator.clone()).await;
        let snap = handle.snapshot().await;
        assert_eq!(snap.state, JobState::Partial);
        assert_eq!(snap.primary_provider.as_deref(), Some("deepl"));
        assert_eq!(snap.done, 4);
        assert_eq!(snap.failed, 1);
        assert!(snap
            .providers
            .iter()
            .any(|p| p.provider == "cache" && p.count == 1));
        assert!(snap
            .providers
            .iter()
            .any(|p| p.provider == "google" && p.count == 1));
        assert!(snap
            .providers
            .iter()
            .any(|p| p.provider == "deepl" && p.count == 2));
        assert_eq!(snap.error_reasons.len(), 1);
        assert_eq!(snap.error_reasons[0].code, "TIMEOUT");
        assert_eq!(snap.error_reasons[0].count, 1);

        let views = handle.segment_views().await;
        assert_eq!(views[0].provider.as_deref(), Some("deepl"));
        assert_eq!(views[1].provider.as_deref(), Some("google"));
        assert_eq!(views[2].provider.as_deref(), Some("cache"));
        assert_eq!(views[3].provider, None);
        assert_eq!(views[3].status, "failed");
        assert_eq!(views[4].status, "done");

        // 重试失败段后按无需翻译（原文保留）成功，分布同步迁移
        assert!(mgr.retry_failed(&handle).await);
        mgr.run_job(handle.clone(), translator).await;
        let after = handle.snapshot().await;
        assert_eq!(after.state, JobState::Completed);
        assert_eq!(after.failed, 0);
        assert!(after.error_reasons.is_empty());
        assert!(after
            .providers
            .iter()
            .any(|p| p.provider == "none" && p.count == 1));
        assert!(after
            .providers
            .iter()
            .any(|p| p.provider == "deepl" && p.count == 2));
    }

    #[tokio::test]
    async fn long_docx_above_twenty_thousand_units_runs_in_groups_and_exports_once() {
        use crate::domain::document_adapter::StructuredDocument;
        use std::io::{Read, Write};

        // 构造 25,000 个段落的真实 DOCX（对应 NIST 级别数百页文档规模）。
        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
        );
        for i in 0..25_000 {
            xml.push_str(&format!(
                "<w:p><w:r><w:t>Source paragraph {i:05}</w:t></w:r></w:p>"
            ));
        }
        xml.push_str("</w:body></w:document>");

        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(b"<Types/>").unwrap();
            zip.start_file("word/document.xml", opts).unwrap();
            zip.write_all(xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }

        let structured = std::sync::Arc::new(
            StructuredDocument::analyze(&buf, "long.docx").expect("25,000 单元必须可分析"),
        );
        assert_eq!(structured.units.len(), 25_000);
        let specs: Vec<crate::domain::document::SegmentSpec> = structured
            .units
            .iter()
            .map(|u| crate::domain::document::SegmentSpec {
                kind: crate::domain::document::SegmentKind::Translate,
                text: u.source_text.clone(),
            })
            .collect();
        let job = DocumentJob::new_structured(
            "long-docx".to_string(),
            "long.docx".to_string(),
            "zh".to_string(),
            None,
            specs,
            structured,
            None,
        );

        let (sink, _events) = collect_sink();
        let mgr = DocumentJobManager::new(sink);

        struct GroupAwareTranslator {
            calls: AtomicUsize,
            pause_at: usize,
            handle: tokio::sync::OnceCell<Arc<JobHandle>>,
        }
        #[async_trait::async_trait]
        impl SegmentTranslator for GroupAwareTranslator {
            async fn primary_provider(&self) -> Option<String> {
                Some("deepl".to_string())
            }

            async fn translate_segment(
                &self,
                text: &str,
                _t: &str,
                _s: Option<&str>,
            ) -> Result<SegmentOutcome, AppError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                // 第 2 组（下标 2000..）前 40 段走备用源降级、随后 30 段走缓存回退
                let provider = if (2_000..2_040).contains(&n) {
                    "google"
                } else if (2_040..2_070).contains(&n) {
                    "cache"
                } else {
                    "deepl"
                };
                // 在第 2 组内请求一次暂停：暂停在当前段边界生效
                if n + 1 == self.pause_at {
                    if let Some(h) = self.handle.get() {
                        h.pause().await;
                    }
                }
                tokio::task::yield_now().await;
                Ok(SegmentOutcome {
                    translated: format!("[译]{text}"),
                    provider: Some(provider.to_string()),
                })
            }
        }

        let handle = mgr.register(job).await;
        let translator = Arc::new(GroupAwareTranslator {
            calls: AtomicUsize::new(0),
            pause_at: 2_100,
            handle: {
                let c = tokio::sync::OnceCell::new();
                let _ = c.set(handle.clone());
                c
            },
        });

        mgr.run_job(handle.clone(), translator.clone()).await;
        let paused = handle.snapshot().await;
        assert_eq!(paused.state, JobState::Paused, "第 2 组内应触发暂停");
        assert_eq!(paused.group_index, 2, "当前组应停留在第 2 组");
        assert_eq!(paused.group_count, 13, "25,000 段按 2,000 段/组应为 13 组");
        assert_eq!(
            paused.done, 2_100,
            "已完成的段包含第 1 组 2000 段与第 2 组 100 段"
        );

        // 恢复并跑完剩余分段
        assert!(handle.resume().await);
        mgr.run_job(handle.clone(), translator).await;

        let finished = handle.snapshot().await;
        assert_eq!(finished.state, JobState::Completed);
        assert_eq!(finished.done, 25_000);
        assert_eq!(finished.progress, 100);
        assert!(finished
            .providers
            .iter()
            .any(|p| p.provider == "google" && p.count == 40));
        assert!(finished
            .providers
            .iter()
            .any(|p| p.provider == "cache" && p.count == 30));
        assert!(finished
            .providers
            .iter()
            .any(|p| p.provider == "deepl" && p.count == 24_930));

        // 一次性按锚点重建并自校验：首尾段以及降级/缓存段全部写回
        let artifact = handle
            .build_structured_export()
            .await
            .expect("structured job")
            .expect("export artifact");
        assert_eq!(artifact.stats.translated_units, 25_000);
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
        let mut rebuilt_xml = String::new();
        archive
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut rebuilt_xml)
            .unwrap();
        assert!(rebuilt_xml.contains("[译]Source paragraph 00000"));
        assert!(rebuilt_xml.contains("[译]Source paragraph 02020"));
        assert!(rebuilt_xml.contains("[译]Source paragraph 02050"));
        assert!(rebuilt_xml.contains("[译]Source paragraph 24999"));
        // 对导出结果重新分析，25,000 个单元仍全部有效且顺序未变
        let reanalyzed =
            StructuredDocument::analyze(&artifact.bytes, "out.docx").expect("导出后可重分析");
        assert_eq!(reanalyzed.units.len(), 25_000);
        assert_eq!(
            reanalyzed.units[24_999].source_text,
            "[译]Source paragraph 24999"
        );
    }
}
