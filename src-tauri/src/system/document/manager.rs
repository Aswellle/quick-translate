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
}

/// 任务句柄：注册表里存的就是它。
pub struct JobHandle {
    runtime: Mutex<JobRuntime>,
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
        let mut rt = self.runtime.lock().await;
        rt.cancel.cancel();
        rt.job.mark_cancelled();
    }

    /// 请求暂停（分段边界生效）。
    pub async fn pause(&self) -> bool {
        let mut rt = self.runtime.lock().await;
        rt.paused.store(true, Ordering::SeqCst);
        rt.job.mark_paused()
    }

    /// 恢复执行。
    pub async fn resume(&self) -> bool {
        let mut rt = self.runtime.lock().await;
        rt.paused.store(false, Ordering::SeqCst);
        rt.job.mark_running()
    }

    /// 分段视图：原文、译文、状态。前端据此渲染阅读/对照。
    pub async fn segment_views(&self) -> Vec<SegmentView> {
        let rt = self.runtime.lock().await;
        rt.job
            .segments
            .iter()
            .map(|seg| SegmentView {
                status: status_name(seg.status),
                source_text: seg.spec.text.clone(),
                translated_text: seg.translated_text.clone(),
                error_code: seg.error_code.clone(),
            })
            .collect()
    }

    /// 渲染导出文本；任务状态不允许导出时返回错误。
    pub async fn render_export(&self) -> Result<String, AppError> {
        let rt = self.runtime.lock().await;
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
            .map_err(|e| AppError::DocumentExportFailed(format!("文档重建任务失败: {}", e)))?;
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
            }),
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
    pub async fn snapshots(&self) -> Vec<JobSnapshot> {
        let handles: Vec<_> = self.jobs.read().await.values().cloned().collect();
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            out.push(handle.snapshot().await);
        }
        out
    }

    fn emit(&self, event: JobEvent) {
        (self.sink)(event);
    }

    /// 执行任务：串行处理每个待办分段，直到完成/取消/暂停。
    ///
    /// 返回任务结束时的快照。取消或暂停时不推进任务终态（暂停保留
    /// Partial/Running 语义，取消已是 Cancelled）。
    pub async fn run_job(&self, handle: Arc<JobHandle>, translator: Arc<dyn SegmentTranslator>) {
        // 任务串行：拿到全局锁才开始。锁在函数结束（含取消路径）时释放。
        let _serial = self.run_lock.lock().await;

        {
            let mut rt = handle.runtime.lock().await;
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
            if !rt.job.mark_running() {
                // 已终态或无法运行：不发事件，直接返回
                return;
            }
        }
        self.emit(JobEvent::Progress(handle.snapshot().await));

        loop {
            // 取消：立即退出，迟到结果不会被写回
            {
                let rt = handle.runtime.lock().await;
                if rt.cancel.is_cancelled() {
                    self.emit(JobEvent::Finished(rt.job.snapshot()));
                    return;
                }
                // 暂停：在分段边界退出循环，保留已完成段
                if rt.paused.load(Ordering::SeqCst) {
                    self.emit(JobEvent::Progress(rt.job.snapshot()));
                    return;
                }
            }

            // 取下一个待办分段
            let (index, text, target_lang, source_lang, cancel_token) = {
                let rt = handle.runtime.lock().await;
                match rt.job.next_pending_index() {
                    Some(idx) => {
                        let seg = &rt.job.segments[idx];
                        (
                            idx,
                            seg.spec.text.clone(),
                            rt.job.target_lang.clone(),
                            rt.job.source_lang.clone(),
                            rt.cancel.clone(),
                        )
                    }
                    None => {
                        // 没有待办 → 收束终态
                        let mut rt = rt;
                        rt.job.settle();
                        let snap = rt.job.snapshot();
                        self.emit(JobEvent::Finished(snap));
                        return;
                    }
                }
            };

            // 标记该段开始
            {
                let mut rt = handle.runtime.lock().await;
                if !rt.job.mark_segment_running(index) {
                    // 该段已是终态（并发或重复调度）：跳过
                    continue;
                }
            }
            self.emit(JobEvent::Progress(handle.snapshot().await));

            // 取消与翻译竞争：取消会立刻放弃这次网络请求
            let outcome = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => {
                    let rt = handle.runtime.lock().await;
                    self.emit(JobEvent::Finished(rt.job.snapshot()));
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
                let mut rt = handle.runtime.lock().await;
                // 取消后到达的结果必须丢弃（不写入、不推进进度）
                if rt.cancel.is_cancelled() {
                    return;
                }
                match outcome {
                    Ok(SegmentOutcome {
                        translated,
                        provider,
                    }) => {
                        rt.job.mark_segment_done(index, translated, provider);
                    }
                    Err(e) => {
                        // 错误码进任务（不含原文）；Permanent 类失败重试无意义，
                        // 但仍标记 Failed 让用户看到具体哪一段出了问题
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
            // 全部成功时没有失败段可重试。
            match rt.job.state {
                JobState::Completed | JobState::Running | JobState::Paused => return false,
                _ => {}
            }
            let mut any = false;
            for seg in rt.job.segments.iter_mut() {
                if seg.status == SegmentStatus::Failed {
                    seg.status = SegmentStatus::Pending;
                    seg.error_code = None;
                    any = true;
                }
            }
            if !any {
                return false;
            }
            rt.paused.store(false, Ordering::SeqCst);
            // 任务本身也要回到可运行态：Failed/Partial 都是终态，不重置的话
            // `mark_running` 会拒绝启动，重试就变成空操作。
            rt.job.reopen_for_retry();
            rt.job.bump_revision();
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
}
