// src-tauri/src/system/clipboard/worker.rs
// 剪贴板轮询 worker。
//
// 自 system/clipboard_monitor.rs 的 clipboard_monitor_thread() 平移，轮询、
// 防抖、app 写入吸收、序列号判定的语义**逐字保留** —— 那些行为背后都有
// 已修复的 bug（F4 / F5 / F8 / C6），不是可以顺手重构的东西。
//
// 与重构前的两点差别：
//   1. 启动句柄由 supervisor 传入（backend trait），失败不再就地 return，
//      而是由 supervisor 观察到并重建；
//   2. 暂时性读取失败会退避重试并计入健康快照，而不再是全静默的 `Err(_) => continue`。

use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use super::backend::{ClipboardBackend, ClipboardErrorKind, ClipboardRead};
use super::backoff::transient_backoff;
use super::controller::MonitorController;

/// worker 的可调时序。生产用 Default，测试用毫秒级值以便秒级跑完。
#[derive(Debug, Clone, Copy)]
pub struct WorkerTiming {
    pub poll_interval: Duration,
    pub debounce_delay: Duration,
    pub transient_backoff_initial: Duration,
    pub transient_backoff_max: Duration,
}

impl Default for WorkerTiming {
    fn default() -> Self {
        Self {
            // 与重构前一致：200ms 轮询 / 300ms 防抖
            poll_interval: Duration::from_millis(200),
            debounce_delay: Duration::from_millis(300),
            transient_backoff_initial: Duration::from_millis(200),
            transient_backoff_max: Duration::from_secs(30),
        }
    }
}

/// 触发翻译的出口。
///
/// 抽出 trait 是为了让 worker 不必持有 AppHandle —— 生产实现包 AppHandle
/// 并在其中做 onboarding 检查与异步派发，测试实现只记录调用。没有这一层，
/// worker 的故障路径就无法在没有 Tauri runtime 的情况下被测试（计划第 34 节）。
pub trait TranslationSink: Send {
    fn emit(&self, text: &str);
}

/// worker 的退出原因。仅在收到停机请求或致命错误时返回 —— 暂时性失败不会退出。
#[derive(Debug)]
pub enum WorkerExit {
    /// 收到停机请求（进程退出，或测试场景结束）
    Shutdown,
    /// 致命错误：句柄已不可用，必须由 supervisor 重建后再试
    Fatal(super::backend::ClipboardBackendError),
}

/// 吸收当前剪贴板内容，返回 (要记为 last_text 的内容, 当时的序列号)。
///
/// 吸收语义（QT-002 修订）：**无论序列号是否可用都读取并记录当前文本**。
/// 记录的目的只有一个 —— 让「关闭浮窗」这个动作本身不会造成重新触发：
/// 吸收后 `last_text` 与剪贴板现状一致，下一轮轮询判定为「原地未动」。
///
/// 序列号可用（Windows / macOS changeCount）时同时记录序列号，
/// 「同文本 + 序列号变化 = 用户重新复制」仍然触发（F8 / 计划 34.4）。
///
/// 序列号不可用的平台上存在**显式降级**：无法区分「重新复制了完全相同的
/// 文本」与「文本原地未动」，此时选择关闭优先 —— 同文本再次复制不触发，
/// 直到剪贴板内容发生变化。这与旧实现（`last_text = None`，关闭后残留
/// 内容约 1 秒后自动重新弹出）相反：旧实现保住了「重复复制仍能触发」，
/// 却让关闭动作自身变成重新触发的扳机，违反「关闭就是关闭」这条更根本
/// 的产品承诺。
/// 返回 `None` 表示读取失败（此时调用方应保留原有 `last_text`，绝不能
/// 把它当成「剪贴板为空」而清掉基线）。`Some((None, seq))` 才是真正的空剪贴板。
fn absorb_current(backend: &mut dyn ClipboardBackend) -> Option<(Option<String>, Option<u32>)> {
    let seq = backend.seq();
    match backend.get_text() {
        Ok(ClipboardRead::Text(t)) => Some((Some(t), seq)),
        Ok(ClipboardRead::Empty) => Some((None, seq)),
        Err(_) => None,
    }
}

/// 「这次读取是不是一段新内容」的判定（计划第 54 节：核心算法纯函数化）。
///
/// 抽成纯函数而不留在轮询循环里，是因为 34.4 那条「同文本重新复制仍要触发」
/// 的判定依赖序列号对比，在连续轮询的时序下无法确定性地驱动 —— 纯函数
/// 不用启动任何线程就能把每条分支都测到。
///
/// - 文本变化 → 新内容；
/// - 文本相同但序列号变化 → 用户重新复制了同一段文本，同样是新内容
///   （这是关闭浮窗后重复复制仍能触发翻译的依据，F8 / 计划 34.4）；
/// - 序列号不可用（非 Windows）：不做「重新复制」推断，避免恒真/恒假误判。
fn is_new_content(
    last_text: Option<&str>,
    last_seq: Option<u32>,
    current_normalized: &str,
    current_seq: Option<u32>,
) -> bool {
    match last_text {
        Some(prev) => {
            let prev_norm = super::normalize_text(prev);
            let text_changed = current_normalized != prev_norm;
            let recopied = match (current_seq, last_seq) {
                (Some(cur), Some(last)) => cur != last,
                _ => false,
            };
            text_changed || recopied
        }
        None => true,
    }
}

/// 防抖挂起的一份复制（QT-009）。
///
/// `request_text` 是送给翻译源的文本（结构保真整理）。去重不依赖它：
/// 每轮的 is_new 判定独立用 normalize_text 键比较（见 run_worker），
/// pending 只需要记住「最终要发送什么」和「从什么时候等起」。
#[derive(Debug, Clone)]
struct PendingCopy {
    request_text: String,
    since: Instant,
}

impl PendingCopy {
    fn new(raw: &str) -> Self {
        Self {
            request_text: super::build_request_text(raw),
            since: Instant::now(),
        }
    }
}

/// worker 主循环。除非收到停机请求或命中致命错误，否则永不返回。
pub fn run_worker(
    mut backend: Box<dyn ClipboardBackend>,
    controller: &MonitorController,
    sink: &dyn TranslationSink,
    timing: WorkerTiming,
) -> WorkerExit {
    // 启动基线：进程启动时剪贴板里已经存在的内容不是「用户刚刚复制」，
    // 不能触发翻译。先吸收当前快照；若首次读取失败，则等第一次成功读取
    // 时补吸收（下面的 startup_absorb_pending），期间照常走读取退避。
    let initial = absorb_current(backend.as_mut());
    let mut last_text: Option<String> = initial.as_ref().and_then(|(text, _)| text.clone());
    // 上次判定时的剪贴板序列号，用于识别「同一段文本被重新复制」。
    // None = 平台不提供序列号，走 seq 不可用时的降级策略（见 is_new 判定）
    let mut last_seq: Option<u32> = initial
        .as_ref()
        .and_then(|(_, seq)| *seq)
        .or_else(|| backend.seq());
    let mut startup_absorb_pending = initial.is_none();
    // 防抖挂起项：请求文本（QT-009 的结构保真版本）+ 入队时刻 +
    // 去重键（normalize_text 的折叠键，与 last_text 的比较语义一致）。
    // 此前 pending 只存归一化键并把键直接当翻译输入 —— 终端日志与代码
    // 的空白结构在进入翻译源之前就被折叠掉了。
    let mut pending: Option<PendingCopy> = None;

    loop {
        if controller.is_shutdown_requested() {
            tracing::info!("[clipboard] worker 收到停机请求，退出");
            return WorkerExit::Shutdown;
        }

        // 暂停时等待，不消耗 CPU。
        // 暂停不杀 worker、不重建句柄 —— 恢复时直接继续用同一个 backend。
        if controller.is_suspended() {
            thread::sleep(timing.poll_interval);
            pending = None;
            continue;
        }

        // 处理 hide_popup 发出的重置请求。
        //
        // 此前这里把 last_text 置为 None，意图是「关闭后再次复制相同文本仍能触发」。
        // 但剪贴板里那段文本并没有消失，下一轮轮询就把它当成全新内容，防抖到期后
        // 立刻重新翻译 —— 浮窗关掉约 1 秒又自己弹回来，红色按钮/空格键看起来失效。
        //
        // 改为「吸收」当前剪贴板内容并记录剪贴板序列号：
        //   同文本 + 同序列号 → 原地未动，不触发（浮窗保持关闭）
        //   同文本 + 序列号变化 → 用户真的重新复制了一次，正常触发
        if controller.reset_requested.swap(false, Ordering::SeqCst) {
            if let Some((absorbed, seq)) = absorb_current(backend.as_mut()) {
                last_seq = seq;
                last_text = absorbed;
                pending = None;
                tracing::info!(
                    "[clipboard] hide_popup 触发：seq={:?} absorbed={}",
                    last_seq,
                    last_text.is_some()
                );
            } else {
                // 读取失败时保留旧基线，并且把重置请求放回去：不能继续
                // 往下走「正常读取」，否则一旦下次读取成功，会把关闭前
                // 的旧内容/新复制直接送进翻译，绕过关闭语义。
                controller.reset_requested.store(true, Ordering::SeqCst);
                tracing::warn!(
                    event = "clipboard_hide_absorb_failed",
                    "[clipboard] hide_popup 吸收读取失败，保留旧基线并重试"
                );
                thread::sleep(timing.poll_interval);
                continue;
            }
        }

        // 从暂停恢复：吸收当前内容，避免翻译暂停期间用户复制的东西。
        // 与上面的 hide_popup 路径共用吸收语义，只是日志事件不同。
        if controller.take_absorb_request() {
            if let Some((absorbed, seq)) = absorb_current(backend.as_mut()) {
                last_seq = seq;
                last_text = absorbed;
                pending = None;
                tracing::info!(
                    event = "clipboard_resume_absorbed",
                    "[clipboard] resume 触发：seq={:?} absorbed={}",
                    last_seq,
                    last_text.is_some()
                );
            } else {
                // 读取失败：把吸收请求放回去，下一轮再试；保留旧基线。
                // 必须 continue，不能在同轮继续读——否则成功读取会把
                // 暂停期间复制的内容直接翻译，恢复吸收形同虚设。
                controller.request_absorb();
                tracing::warn!(
                    event = "clipboard_resume_absorb_failed",
                    "[clipboard] resume 吸收读取失败，下一轮重试"
                );
                thread::sleep(timing.poll_interval);
                continue;
            }
        }

        thread::sleep(timing.poll_interval);

        // 暂停检测（避免在 sleep 期间被暂停导致丢失一轮检测）
        if controller.is_suspended() {
            pending = None;
            continue;
        }

        let current = match backend.get_text() {
            Ok(ClipboardRead::Text(t)) => {
                if controller.note_success() {
                    tracing::info!(
                        event = "clipboard_worker_recovered",
                        "[clipboard] 剪贴板读取已恢复"
                    );
                }
                t
            }
            // 剪贴板为空，或内容是图片等非文本格式 —— 这是正常状态，不是故障。
            // 不计入失败、不触发退避；pending 保持不动，与重构前
            // `Err(_) => continue` 的语义一致，避免「复制图片把监控打进退避」。
            Ok(ClipboardRead::Empty) => {
                controller.note_success();
                continue;
            }
            Err(e) => {
                let kind = e.kind;
                let code = e.code;
                let failures = controller.note_failure(code);

                if kind == ClipboardErrorKind::Fatal {
                    // 致命错误不在这里空转：退出，把重建句柄的职责交还 supervisor。
                    // 这正是重构前缺失的一环 —— 那时这里直接 return，没人观察。
                    controller.note_worker_exit(code);
                    tracing::error!(
                        event = "clipboard_worker_failed",
                        code,
                        "[clipboard] 剪贴板致命错误，worker 退出交由 supervisor 重建: {}",
                        e.message
                    );
                    return WorkerExit::Fatal(e);
                }

                let backoff = crate::util::backoff::with_jitter(
                    transient_backoff(
                        failures,
                        timing.transient_backoff_initial,
                        timing.transient_backoff_max,
                    ),
                    &mut rand::thread_rng(),
                );
                // 读不到内容就不可能匹配 app 写入期望：这一轮按「已尝试匹配」
                // 对待，刷新期望登记的存活时刻，避免长退避（最长 30s）把
                // 3s TTL 的期望在有机会匹配之前过期掉
                controller.touch_expected_write();
                tracing::warn!(
                    event = "clipboard_worker_failed",
                    code,
                    consecutive = failures,
                    backoff_ms = backoff.as_millis() as u64,
                    "[clipboard] 读取失败，退避后重试: {}",
                    e.message
                );
                thread::sleep(backoff);
                continue;
            }
        };

        let current_normalized = super::normalize_text(&current);
        // 变化代数提前到 app 写入吸收之前读取：期望登记要靠「代数是否
        // 从基线前进」判断写入是否落地（QT-013）
        let current_seq = backend.seq();

        // 启动时首次读取失败过：第一次成功读到的内容作为基线吸收，
        // 不触发翻译（它与「启动前就在剪贴板里」无法区分）。
        if startup_absorb_pending {
            startup_absorb_pending = false;
            last_text = Some(current);
            last_seq = current_seq;
            pending = None;
            tracing::info!(
                event = "clipboard_startup_absorbed",
                "[clipboard] 启动后首次成功读取，吸收现有内容作为基线"
            );
            continue;
        }

        // app 主动写入剪贴板（复制译文/原文）：哈希匹配 + 代数前进才吸收。
        // 文本相同但代数未前进 = 写入尚未落地，保留登记且不触发翻译；
        // 用户抢先复制的新内容因哈希不匹配会正常走翻译流程，不再被误吞。
        if controller.consume_if_expected(&current_normalized, current_seq) {
            tracing::info!(
                "[clipboard] 检测到 app 写入（哈希匹配），已吸收 len={}",
                current_normalized.len()
            );
            last_text = Some(current);
            // 同步序列号：app 的写入本身会让序列号自增，若不同步则下一轮
            // 会因「文本相同但序列号变化」被误判成用户重新复制
            last_seq = backend.seq();
            pending = None;
            continue;
        }

        // 跳过空白或极短内容（按字符计数：单个汉字为 3 字节，字节判定会漏放）
        if current_normalized.trim().chars().count() < 2 {
            pending = None;
            continue;
        }

        // 检测是否是新内容（纯函数，见 is_new_content 的文档）。
        let is_new = is_new_content(
            last_text.as_deref(),
            last_seq,
            &current_normalized,
            current_seq,
        );

        if is_new {
            pending = Some(PendingCopy::new(&current));
            last_text = Some(current);
            // 同步去重的序列号基线 —— 漏掉它会让「同文本 + 序列号已同步」
            // 的下一轮仍被判为重新复制，pending 被无限替换、永不防抖
            last_seq = current_seq;
        } else if let Some(p) = pending.as_ref() {
            if p.since.elapsed() >= timing.debounce_delay {
                // 内容未变且防抖到期 → 触发翻译（发送的是结构保真的请求文本）
                let text_clone = pending
                    .take()
                    .expect("pending.is_some() checked")
                    .request_text;
                tracing::info!(
                    event = "translation_request_started",
                    len = text_clone.chars().count(),
                    "[clipboard] 防抖到期，触发翻译"
                );
                sink.emit(&text_clone);
            }
        }
    }
}

#[cfg(test)]
impl WorkerTiming {
    /// 毫秒级时序，让单条测试在秒级内跑完完整的轮询 / 防抖 / 退避路径。
    pub(crate) fn fast() -> Self {
        Self {
            poll_interval: Duration::from_millis(1),
            debounce_delay: Duration::from_millis(2),
            transient_backoff_initial: Duration::from_millis(1),
            transient_backoff_max: Duration::from_millis(4),
        }
    }
}

/// 记录被触发的文本，供测试断言「到底有没有触发翻译」。
/// 达到 `stop_after` 条后请求停机，让 worker / supervisor 返回。
#[cfg(test)]
pub(crate) struct RecordingSink {
    /// Arc 包一层，让 sink 被装进 Box<dyn TranslationSink> 之后，
    /// 测试仍能持有句柄读回记录（supervisor 测试需要这个）。
    emitted: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    controller: std::sync::Arc<MonitorController>,
    stop_after: usize,
}

#[cfg(test)]
impl RecordingSink {
    pub(crate) fn new(controller: std::sync::Arc<MonitorController>, stop_after: usize) -> Self {
        Self {
            emitted: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            controller,
            stop_after,
        }
    }

    /// 不因触发而停机 —— 由测试自行决定何时结束。
    pub(crate) fn never_stops(controller: std::sync::Arc<MonitorController>) -> Self {
        Self::new(controller, usize::MAX)
    }

    /// 记录缓冲区句柄，可在 sink 被装箱后继续读取。
    pub(crate) fn log(&self) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        self.emitted.clone()
    }

    pub(crate) fn emitted(&self) -> Vec<String> {
        self.emitted.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl TranslationSink for RecordingSink {
    fn emit(&self, text: &str) {
        let mut v = self.emitted.lock().unwrap();
        v.push(text.to_string());
        let done = v.len() >= self.stop_after;
        drop(v);
        if done {
            self.controller.request_shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::system::clipboard::backend::mock::{MockClipboardBackend, Step};
    use crate::system::clipboard::health::HealthState;

    /// 在后台线程里跑 worker，返回共享的 sink 以便事后断言。
    /// sink 留在外部，测试才能在 worker 结束后检查「到底有没有触发翻译」。
    fn spawn(
        backend: MockClipboardBackend,
        controller: &Arc<MonitorController>,
        stop_after: usize,
    ) -> (Arc<RecordingSink>, thread::JoinHandle<WorkerExit>) {
        let sink = Arc::new(RecordingSink::new(controller.clone(), stop_after));
        let sink_in_thread = sink.clone();
        let controller_in_thread = controller.clone();
        let handle = thread::spawn(move || {
            run_worker(
                Box::new(backend),
                &controller_in_thread,
                sink_in_thread.as_ref(),
                WorkerTiming::fast(),
            )
        });
        (sink, handle)
    }

    /// 在 `timeout` 内轮询等待条件成立，避免用固定 sleep 造成偶发失败。
    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        cond()
    }

    /// 跑 worker 直到 sink 收到 `stop_after` 条文本后自行停机。
    fn run(
        backend: MockClipboardBackend,
        stop_after: usize,
    ) -> (Vec<String>, Arc<MonitorController>) {
        let controller = Arc::new(MonitorController::new());
        let sink = RecordingSink::new(controller.clone(), stop_after);
        let exit = run_worker(Box::new(backend), &controller, &sink, WorkerTiming::fast());
        assert!(
            matches!(exit, WorkerExit::Shutdown),
            "测试应通过停机请求结束"
        );
        (sink.emitted(), controller)
    }

    // ── 启动基线：已有剪贴板内容不得被当成新复制 ──────────────────────

    #[test]
    fn startup_existing_clipboard_is_absorbed_without_translating() {
        let controller = Arc::new(MonitorController::new());
        let backend = MockClipboardBackend::new_with_existing_clipboard(vec![Step::Text(
            "pre-existing clipboard",
        )]);
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        thread::sleep(Duration::from_millis(40));
        controller.request_shutdown();
        let exit = handle.join().unwrap();

        assert!(matches!(exit, WorkerExit::Shutdown));
        assert!(
            sink.emitted().is_empty(),
            "启动前就在剪贴板里的内容不能触发翻译"
        );
    }

    #[test]
    fn startup_read_failure_absorbs_the_first_successful_snapshot() {
        let controller = Arc::new(MonitorController::new());
        let backend = MockClipboardBackend::new_with_existing_clipboard(vec![
            Step::Transient("CLIPBOARD_OCCUPIED"),
            Step::Text("pre-existing clipboard"),
        ]);
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        thread::sleep(Duration::from_millis(40));
        controller.request_shutdown();
        let exit = handle.join().unwrap();

        assert!(matches!(exit, WorkerExit::Shutdown));
        assert!(
            sink.emitted().is_empty(),
            "启动读取失败后的首个成功快照也只能作为基线"
        );
    }

    // ── 计划 34.2：连续读取失败后自动恢复 ────────────────────────────────

    #[test]
    fn worker_survives_consecutive_transient_failures() {
        let backend = MockClipboardBackend::new(vec![
            Step::Transient("CLIPBOARD_OCCUPIED"),
            Step::Transient("CLIPBOARD_OCCUPIED"),
            Step::Transient("CLIPBOARD_OCCUPIED"),
            Step::Text("hello"),
        ]);

        let (emitted, controller) = run(backend, 1);

        assert_eq!(emitted, vec!["hello"], "连续失败后仍应恢复并翻译");
        let h = controller.health_snapshot();
        assert_eq!(h.state, HealthState::Healthy, "恢复后必须回到 Healthy");
        assert_eq!(h.consecutive_failures, 0);
        assert_eq!(h.last_error_code, Some("CLIPBOARD_OCCUPIED"));
        assert!(h.last_recovery_at_ms.is_some(), "必须记录恢复时刻");
    }

    #[test]
    fn worker_goes_degraded_while_failing() {
        let controller = Arc::new(MonitorController::new());
        // 持续失败（单步脚本会重复），健康状态应稳定停在 Degraded
        let backend = MockClipboardBackend::new(vec![Step::Transient("CLIPBOARD_OCCUPIED")]);
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        assert!(
            wait_until(Duration::from_secs(2), || controller
                .health_snapshot()
                .consecutive_failures
                >= 2),
            "worker 未在期限内记录失败"
        );
        assert_eq!(controller.health_state(), HealthState::Degraded);

        controller.request_shutdown();
        let _ = handle.join().unwrap();
        assert!(
            sink.emitted().is_empty(),
            "持续读失败期间绝不能产生翻译事件"
        );
    }

    // ── 致命错误必须退出，交给 supervisor 重建 ───────────────────────────

    #[test]
    fn fatal_error_exits_worker_with_reason() {
        let controller = Arc::new(MonitorController::new());
        let backend = MockClipboardBackend::new(vec![Step::Fatal("CLIPBOARD_NOT_SUPPORTED")]);
        let sink = RecordingSink::new(controller.clone(), usize::MAX);

        let exit = run_worker(Box::new(backend), &controller, &sink, WorkerTiming::fast());

        match exit {
            WorkerExit::Fatal(e) => assert_eq!(e.code, "CLIPBOARD_NOT_SUPPORTED"),
            other => panic!("致命错误应让 worker 退出，实际: {:?}", other),
        }
        assert_eq!(controller.health_state(), HealthState::Recovering);
    }

    // ── 空剪贴板不是故障 ─────────────────────────────────────────────────

    #[test]
    fn empty_clipboard_does_not_degrade_health() {
        let backend = MockClipboardBackend::new(vec![Step::Empty, Step::Empty, Step::Text("hi")]);
        let (emitted, controller) = run(backend, 1);

        assert_eq!(emitted, vec!["hi"]);
        let h = controller.health_snapshot();
        assert_eq!(h.state, HealthState::Healthy);
        assert_eq!(h.last_error_code, None, "空剪贴板不该被记成错误");
    }

    // ── 防抖：同一段文本只触发一次 ───────────────────────────────────────

    #[test]
    fn same_text_triggers_exactly_once() {
        let backend = MockClipboardBackend::new(vec![Step::Text("stable")]);
        let (emitted, _) = run(backend, 1);
        assert_eq!(emitted, vec!["stable"]);
    }

    // ── 计划 34.3：pending 期间新复制到达 → 只触发最新内容（latest-wins）──

    /// 防抖窗口内用户连续复制 A、B：A 尚未触发就被 B 覆盖，只有 B 触发翻译。
    /// 这是「新复制内容优先；旧请求绝不能覆盖新结果」在剪贴板层的直接体现。
    #[test]
    fn pending_is_replaced_by_newer_copy_latest_wins() {
        let backend = MockClipboardBackend::new(vec![Step::Text("copy A"), Step::Text("copy B")]);
        let (emitted, _) = run(backend, 1);
        assert_eq!(
            emitted,
            vec!["copy B"],
            "防抖窗口内的新复制必须取代未触发的旧 pending"
        );
    }

    // ── 计划 34.4：重复复制相同文本仍要触发（序列号判定，纯函数）──────────

    /// 文本不变但剪贴板序列号变化 = 用户真的重新复制了一次，必须视为新内容。
    #[test]
    fn recopied_same_text_is_new_via_seq() {
        assert!(
            is_new_content(Some("same text"), Some(1), "same text", Some(2)),
            "同文本 + 序列号变化必须判为新内容（关闭浮窗后重复复制的依据）"
        );
        assert!(
            !is_new_content(Some("same text"), Some(2), "same text", Some(2)),
            "同文本 + 同序列号 = 原地未动，不得再次触发"
        );
    }

    /// 序列号不可用的平台（非 Windows）没有「重新复制」推断能力：
    /// 文本不变就不算新内容，不能靠恒真误判刷爆翻译。
    #[test]
    fn same_text_without_seq_is_not_new() {
        assert!(
            !is_new_content(Some("stable"), None, "stable", None),
            "序列号不可用时同文本不得反复触发"
        );
    }

    /// 文本变化始终是新内容 —— 与序列号无关
    #[test]
    fn changed_text_is_always_new() {
        assert!(is_new_content(Some("a"), Some(1), "b", Some(1)));
        assert!(is_new_content(Some("a"), None, "b", None));
    }

    /// 归一化在判定内完成：CRLF 与 LF 视为同一段文本
    /// （契约：`current_normalized` 必须是调用方先 normalize 过的值）
    #[test]
    fn newline_normalization_applies_to_comparison() {
        let raw = "line1\r\nline2";
        let current_normalized = crate::system::clipboard::normalize_text(raw);
        assert!(!is_new_content(
            Some(raw),
            Some(1),
            &current_normalized,
            Some(1)
        ));
    }

    #[test]
    fn empty_and_short_text_never_triggers() {
        // 单个字符被 trim().len() < 2 挡掉
        let controller = Arc::new(MonitorController::new());
        let backend = MockClipboardBackend::new(vec![Step::Text("x")]);
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        thread::sleep(Duration::from_millis(50));
        controller.request_shutdown();
        let _ = handle.join().unwrap();

        assert!(sink.emitted().is_empty(), "过短内容不该触发翻译");
    }

    // ── app 写入吸收（F4 / F5）───────────────────────────────────────────

    #[test]
    fn app_write_is_absorbed_and_does_not_trigger() {
        let controller = Arc::new(MonitorController::new());
        // 模拟「复制译文」按钮：app 先登记期望，再把内容写进剪贴板
        controller.mark_app_write("translated", None);
        let backend = MockClipboardBackend::new(vec![Step::Text("translated")]);
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        thread::sleep(Duration::from_millis(50));
        controller.request_shutdown();
        let _ = handle.join().unwrap();

        assert!(
            sink.emitted().is_empty(),
            "app 自己写入剪贴板绝不能触发二次翻译（F4）"
        );
    }

    // ── 暂停期间不产生翻译事件 ───────────────────────────────────────────

    #[test]
    fn suspended_worker_emits_nothing() {
        let controller = Arc::new(MonitorController::new());
        controller.suspend();
        let backend = MockClipboardBackend::new(vec![Step::Text("while paused")]);
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        thread::sleep(Duration::from_millis(50));
        controller.request_shutdown();
        let _ = handle.join().unwrap();

        assert!(sink.emitted().is_empty(), "暂停期间不得触发翻译");
    }

    // ── 恢复时吸收（Phase 2 新增：修「恢复后立刻弹窗」）──────────────────

    /// 覆盖启动路径：config 里 clipboard_monitor_enabled=false 时 lib.rs 会先
    /// 调 suspend()，用户在设置里一开启就 resume()。此时剪贴板里的旧内容
    /// 不该被立刻翻译。
    #[test]
    fn resume_absorbs_preexisting_clipboard_content() {
        let controller = Arc::new(MonitorController::new());
        controller.suspend();
        // 暂停期间剪贴板里已经躺着一段文字
        let backend = MockClipboardBackend::new(vec![Step::Text("copied while paused")]);
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        thread::sleep(Duration::from_millis(20));
        controller.resume();

        // 等到 worker 确实消费掉吸收请求为止，再给它足够时间「犯错」
        assert!(
            wait_until(Duration::from_secs(2), || !controller.absorb_is_pending()),
            "恢复请求应被 worker 消费"
        );
        thread::sleep(Duration::from_millis(60));

        controller.request_shutdown();
        let _ = handle.join().unwrap();

        assert!(
            sink.emitted().is_empty(),
            "恢复后不得因暂停期间已有的剪贴板内容弹窗翻译"
        );
    }

    /// 恢复之后，用户真正的新复制必须照常触发 —— 别把「吸收」做成永久静音。
    ///
    /// 注意本用例与 `resume_absorbs_preexisting_clipboard_content` 覆盖的是不同侧面：
    /// 那条断言「恢复后不弹旧内容」（负向），这条断言「恢复后仍能工作」（正向）。
    /// 两条都需要，因为只做吸收不做恢复检测的实现能骗过其中任意一条。
    #[test]
    fn real_copy_after_resume_still_triggers() {
        let controller = Arc::new(MonitorController::new());
        controller.suspend();
        let backend = MockClipboardBackend::new(vec![
            Step::Text("copied while paused"),
            Step::Text("brand new copy"),
        ]);
        let (sink, handle) = spawn(backend, &controller, 1);

        thread::sleep(Duration::from_millis(20));
        controller.resume();

        assert!(
            wait_until(Duration::from_secs(2), || !sink.emitted().is_empty()),
            "恢复后的新复制必须触发翻译"
        );
        let _ = handle.join().unwrap();

        assert_eq!(sink.emitted(), vec!["brand new copy"]);
    }

    // ── QT-002：关闭浮窗后旧内容不得再次触发 ─────────────────────────────

    /// 核心回归（QT-002）：平台不提供序列号时，hide_popup 的吸收必须记录
    /// 当前文本 —— 否则关闭动作本身会把未变化的旧内容重新变成「新复制」，
    /// 浮窗关掉约 1 秒后自己弹回来。
    ///
    /// 旧实现的吸收分支在 seq == None 时返回 (None, None)，`is_new_content`
    /// 对 None 恒判新 —— 本测试在旧代码上会观察到第二次触发而失败。
    #[test]
    fn close_does_not_retrigger_without_change_token() {
        let controller = Arc::new(MonitorController::new());
        // with_seq(None)：模拟修复前 macOS 的「无变化代数」平台
        let backend = MockClipboardBackend::new(vec![Step::Text("stable")]).with_seq(None);
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        // 首次复制正常触发一次（浮窗显示）
        assert!(
            wait_until(Duration::from_secs(2), || sink.emitted().len() == 1),
            "首次复制必须正常触发"
        );

        // 用户关闭浮窗 → hide_popup 请求吸收
        controller.reset_last_text();
        // 给 worker 足够多的轮次去「犯错」（旧代码在这里会再次弹出）
        thread::sleep(Duration::from_millis(120));

        controller.request_shutdown();
        let _ = handle.join().unwrap();

        assert_eq!(
            sink.emitted(),
            vec!["stable"],
            "关闭浮窗后，未变化的剪贴板内容不得自动再次触发（关闭就是关闭）"
        );
    }

    /// 行为保持：有序列号的平台（Windows / macOS changeCount），关闭后
    /// 同文本 + 同序列号同样不得再次触发 —— 吸收语义修订不得波及 Windows。
    #[test]
    fn close_does_not_retrigger_with_stable_token() {
        let controller = Arc::new(MonitorController::new());
        // 默认 seq = Some(1)：Windows 路径
        let backend = MockClipboardBackend::new(vec![Step::Text("stable")]);
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        assert!(
            wait_until(Duration::from_secs(2), || sink.emitted().len() == 1),
            "首次复制必须正常触发"
        );

        controller.reset_last_text();
        thread::sleep(Duration::from_millis(120));

        controller.request_shutdown();
        let _ = handle.join().unwrap();

        assert_eq!(
            sink.emitted(),
            vec!["stable"],
            "同文本 + 同序列号 = 原地未动，关闭后不得再次触发"
        );
    }

    // ── QT-013：复制原文按钮与已有同文本剪贴板的竞态 ─────────────────────

    /// 核心回归（QT-013）：用户点「复制原文」时剪贴板里躺着的就是同一段
    /// 原文。完整时序（与真实路径一致，共享代数精确控制写入落地时机）：
    ///
    ///   1. 复制文本 → 触发翻译（emit#1）
    ///   2. 关闭浮窗 → 吸收（last = 同文本，seq 5）
    ///   3. 点复制原文 → mark_app_write(同文本, baseline=5)，写入尚未落地
    ///      —— worker 多轮读到的都是同文本 + seq 5：不得消费期望、不得触发
    ///   4. 应用写入落地（seq 6）→ 期望匹配 + 代数前进 → 吸收，不再翻译
    ///
    /// 旧实现只看哈希：第 3 步就把期望消费掉，第 4 步的同文本被误判成
    /// 「用户重新复制」而再次翻译（本测试在旧代码上会观察到 emit#2）。
    #[test]
    fn copy_original_with_identical_clipboard_does_not_retranslate() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let controller = Arc::new(MonitorController::new());
        let shared_seq = Arc::new(AtomicU32::new(5));
        // 脚本只有一步：内容停在「复制原文之前的原文」，代数由测试动态控制
        let backend =
            MockClipboardBackend::new(vec![Step::Text("same")]).with_shared_seq(shared_seq.clone());
        let (sink, handle) = spawn(backend, &controller, usize::MAX);

        // 1. 首次复制正常触发
        assert!(
            wait_until(Duration::from_secs(2), || sink.emitted().len() == 1),
            "首次复制必须正常触发"
        );

        // 2. 关闭浮窗 → 吸收当前内容（seq 5）
        controller.reset_last_text();
        thread::sleep(Duration::from_millis(20));

        // 3. 点复制原文：基线 = 登记时刻的代数（5）；写入尚未落地
        controller.mark_app_write("same", Some(5));
        // 给 worker 足够多轮次去「犯错」：代数未前进期间不得消费、不得触发
        thread::sleep(Duration::from_millis(40));
        assert!(
            controller.expectation_pending_for_test(),
            "写入未落地（代数未前进）时期望必须保留"
        );
        assert_eq!(sink.emitted().len(), 1, "写入落地前不得重复触发翻译");

        // 4. 应用写入落地（代数前进到 6）→ 期望消费 + 吸收，不再翻译
        shared_seq.store(6, Ordering::SeqCst);
        assert!(
            wait_until(Duration::from_secs(2), || !controller
                .expectation_pending_for_test()),
            "写入落地后期望应被消费"
        );
        thread::sleep(Duration::from_millis(60));

        controller.request_shutdown();
        let _ = handle.join().unwrap();

        assert_eq!(
            sink.emitted(),
            vec!["same"],
            "复制原文按钮绝不能让同一段内容被再次翻译弹出"
        );
    }

    /// 行为保持：同文本 + 序列号变化 = 用户真的重新复制了一次，必须再次
    /// 触发（F8 / 计划 34.4 —— 「关闭浮窗后重复复制仍能翻译」的依据）。
    ///
    /// 脚本时序：初始内容稳定超过防抖窗口（先触发一次）→ 序列号变化
    /// （重新复制）→ 序列号稳定（再次触发后停机）。
    #[test]
    fn recopied_same_text_with_changed_token_retriggers() {
        let backend = MockClipboardBackend::new(vec![
            Step::Text("stable"),
            Step::Text("stable"),
            Step::Text("stable"),
            Step::Text("stable"),
            Step::TextAndSeq("stable", 2),
        ]);
        let (emitted, _) = run(backend, 2);

        assert_eq!(
            emitted,
            vec!["stable", "stable"],
            "同文本被重新复制（序列号变化）必须再次触发翻译"
        );
    }
}
