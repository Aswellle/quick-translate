//! 本地文档性能与大文件边界探针（`cargo run --example document_perf_probe`）。
//!
//! 仅用于本地/CI 性能测量，不进入应用生产路径；不调用真实翻译服务、不使用真实剪贴板。
//! 报告只包含相对路径、字节数、单元计数、耗时、内存峰值与错误代码，不含正文或绝对路径。
//!
//! 用法：
//!   # 批量测量（每个文件在独立子进程中运行，隔离峰值 RSS）
//!   cargo run --release --manifest-path src-tauri/Cargo.toml --example document_perf_probe -- \
//!     --input <目录> --out-dir <输出目录> --report <报告.json> [--timeout-secs 120] [--repeat N]
//!
//!   # 调度器/并发/取消/暂停延迟场景（不依赖网络，使用本地假翻译器）
//!   cargo run --release --manifest-path src-tauri/Cargo.toml --example document_perf_probe -- \
//!     --scenarios --report <调度器报告.json>
//!
//! 子进程 worker 模式由 `--worker-file <路径>` 内部调用，不直接使用。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use quicktranslate_lib::domain::document::{
    DocumentJob, JobSnapshot, JobState, SegmentKind, SegmentSpec,
};
use quicktranslate_lib::domain::document_adapter::{extension_of, StructuredDocument, UnitResult};
use quicktranslate_lib::domain::document_import::{DocFormat, MAX_IMPORT_BYTES};
use quicktranslate_lib::error::AppError;
use quicktranslate_lib::system::document::{
    DocumentJobManager, JobEvent, SegmentOutcome, SegmentTranslator,
};
use serde::Serialize;

#[cfg(windows)]
mod win_mem {
    #[repr(C)]
    pub struct ProcessMemoryCounters {
        pub cb: u32,
        pub page_fault_count: u32,
        pub peak_working_set_size: usize,
        pub working_set_size: usize,
        pub quota_peak_paged_pool_usage: usize,
        pub quota_paged_pool_usage: usize,
        pub quota_peak_non_paged_pool_usage: usize,
        pub quota_non_paged_pool_usage: usize,
        pub pagefile_usage: usize,
        pub peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn K32GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
    }

    pub fn current_and_peak_mb() -> (f64, f64) {
        unsafe {
            let mut counters = ProcessMemoryCounters {
                cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
                page_fault_count: 0,
                peak_working_set_size: 0,
                working_set_size: 0,
                quota_peak_paged_pool_usage: 0,
                quota_paged_pool_usage: 0,
                quota_peak_non_paged_pool_usage: 0,
                quota_non_paged_pool_usage: 0,
                pagefile_usage: 0,
                peak_pagefile_usage: 0,
            };
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) == 0 {
                return (0.0, 0.0);
            }
            let mb = 1024.0 * 1024.0;
            (
                counters.working_set_size as f64 / mb,
                counters.peak_working_set_size as f64 / mb,
            )
        }
    }
}

#[cfg(not(windows))]
mod win_mem {
    pub fn current_and_peak_mb() -> (f64, f64) {
        (0.0, 0.0)
    }
}

#[derive(Debug, Serialize, serde::Deserialize)]
struct PhaseTimings {
    read_ms: u64,
    analyze_ms: u64,
    results_build_ms: u64,
    rebuild_ms: u64,
    write_ms: u64,
    reanalyze_ms: u64,
    wall_ms: u64,
}

#[derive(Debug, Serialize, serde::Deserialize)]
struct WorkerReport {
    worker: bool,
    file: String,
    format: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    file_bytes: u64,
    over_import_limit: bool,
    unit_count: Option<usize>,
    reanalyzed_units: Option<usize>,
    total_chars: Option<usize>,
    export_bytes: Option<usize>,
    source_peak_rss_mb: f64,
    peak_rss_mb: f64,
    rss_after_drop_mb: f64,
    timings: PhaseTimings,
    warnings: Vec<String>,
}

fn error_string<E: std::fmt::Display>(e: E) -> String {
    // 只保留短错误码/通用说明，不回传可能含路径或正文的底层解析细节前 160 字
    let s = e.to_string();
    s.chars().take(160).collect()
}

fn run_worker(file: &Path, out_dir: Option<&Path>, prefix: &str) -> WorkerReport {
    let wall_start = Instant::now();
    let rel = file
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "input".to_string());
    let (_, peak0) = win_mem::current_and_peak_mb();

    let mut timings = PhaseTimings {
        read_ms: 0,
        analyze_ms: 0,
        results_build_ms: 0,
        rebuild_ms: 0,
        write_ms: 0,
        reanalyze_ms: 0,
        wall_ms: 0,
    };

    let t = Instant::now();
    let meta = match std::fs::metadata(file) {
        Ok(m) => m,
        Err(e) => {
            timings.wall_ms = wall_start.elapsed().as_millis() as u64;
            return WorkerReport {
                worker: true,
                file: rel,
                format: extension_of(&file.to_string_lossy()),
                status: "read_error".to_string(),
                error: Some(error_string(e)),
                file_bytes: 0,
                over_import_limit: false,
                unit_count: None,
                reanalyzed_units: None,
                total_chars: None,
                export_bytes: None,
                source_peak_rss_mb: peak0,
                peak_rss_mb: peak0,
                rss_after_drop_mb: peak0,
                timings,
                warnings: Vec::new(),
            };
        }
    };
    let file_bytes = meta.len();
    let format = extension_of(&file.to_string_lossy());
    let over_import_limit = file_bytes > MAX_IMPORT_BYTES;

    // 与 commands::document.rs 入口保持一致：先按文件大小上限拒绝，再读入内存。
    if over_import_limit {
        timings.read_ms = t.elapsed().as_millis() as u64;
        timings.wall_ms = wall_start.elapsed().as_millis() as u64;
        return WorkerReport {
            worker: true,
            file: rel,
            format,
            status: "too_large".to_string(),
            error: Some(format!(
                "文件过大（{} 字节，上限 {} MB）",
                file_bytes,
                MAX_IMPORT_BYTES / (1024 * 1024)
            )),
            file_bytes,
            over_import_limit,
            unit_count: None,
            reanalyzed_units: None,
            total_chars: None,
            export_bytes: None,
            source_peak_rss_mb: peak0,
            peak_rss_mb: peak0,
            rss_after_drop_mb: peak0,
            timings,
            warnings: Vec::new(),
        };
    }

    let mut bytes = Vec::with_capacity(file_bytes as usize);
    let read_res = std::fs::File::open(file).and_then(|mut f| f.read_to_end(&mut bytes));
    timings.read_ms = t.elapsed().as_millis() as u64;
    if let Err(e) = read_res {
        timings.wall_ms = wall_start.elapsed().as_millis() as u64;
        return WorkerReport {
            worker: true,
            file: rel,
            format,
            status: "read_error".to_string(),
            error: Some(error_string(e)),
            file_bytes,
            over_import_limit,
            unit_count: None,
            reanalyzed_units: None,
            total_chars: None,
            export_bytes: None,
            source_peak_rss_mb: peak0,
            peak_rss_mb: peak0,
            rss_after_drop_mb: peak0,
            timings,
            warnings: Vec::new(),
        };
    }

    // 敏感过滤扫描（与 import_document_from_path 相同的前置本地扫描）。
    let file_name = file
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| rel.clone());

    let analyze_start = Instant::now();
    let doc = match StructuredDocument::analyze_owned(bytes, &file_name) {
        Ok(d) => d,
        Err(e) => {
            timings.analyze_ms = analyze_start.elapsed().as_millis() as u64;
            timings.wall_ms = wall_start.elapsed().as_millis() as u64;
            let (_, peak) = win_mem::current_and_peak_mb();
            return WorkerReport {
                worker: true,
                file: rel,
                format,
                status: "analyze_error".to_string(),
                error: Some(error_string(e)),
                file_bytes,
                over_import_limit,
                unit_count: None,
                reanalyzed_units: None,
                total_chars: None,
                export_bytes: None,
                source_peak_rss_mb: peak,
                peak_rss_mb: peak,
                rss_after_drop_mb: peak,
                timings,
                warnings: Vec::new(),
            };
        }
    };
    timings.analyze_ms = analyze_start.elapsed().as_millis() as u64;

    let unit_count = doc.units.len();
    let total_chars: usize = doc
        .units
        .iter()
        .map(|u| u.source_text.chars().count())
        .sum();
    let mut warnings: Vec<String> = doc
        .manifest
        .warnings
        .iter()
        .map(|w| w.code.clone())
        .collect();
    warnings.sort();
    warnings.dedup();

    // 模拟任务构造（`DocumentJob::new_structured` + 敏感扫描文本拼接）的成本
    let t = Instant::now();
    let specs: Vec<SegmentSpec> = doc
        .units
        .iter()
        .map(|u| SegmentSpec {
            kind: SegmentKind::Translate,
            text: u.source_text.clone(),
        })
        .collect();
    let sensitive_text = doc
        .units
        .iter()
        .map(|u| u.source_text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let classify_hit = matches!(
        quicktranslate_lib::domain::clipboard_filter::classify(&sensitive_text),
        quicktranslate_lib::domain::clipboard_filter::FilterDecision::BlockSensitive { .. }
    );
    let _ = classify_hit;
    let structured = std::sync::Arc::new(doc);
    let _job = DocumentJob::new_structured(
        "perf-job".to_string(),
        file_name.clone(),
        "zh".to_string(),
        None,
        specs,
        structured.clone(),
        Some(file.to_path_buf()),
    );
    timings.results_build_ms = t.elapsed().as_millis() as u64;

    let t = Instant::now();
    let results: Vec<UnitResult> = structured
        .units
        .iter()
        .map(|u| UnitResult::done(u, format!("[T] {}", u.source_text)))
        .collect();
    let results_build_only_ms = t.elapsed().as_millis() as u64;
    timings.results_build_ms += results_build_only_ms;

    let t = Instant::now();
    let artifact = match structured.rebuild(&results) {
        Ok(a) => a,
        Err(e) => {
            timings.rebuild_ms = t.elapsed().as_millis() as u64;
            timings.wall_ms = wall_start.elapsed().as_millis() as u64;
            let (_, peak) = win_mem::current_and_peak_mb();
            return WorkerReport {
                worker: true,
                file: rel,
                format,
                status: "rebuild_error".to_string(),
                error: Some(error_string(e)),
                file_bytes,
                over_import_limit,
                unit_count: Some(unit_count),
                reanalyzed_units: None,
                total_chars: Some(total_chars),
                export_bytes: None,
                source_peak_rss_mb: peak0,
                peak_rss_mb: peak,
                rss_after_drop_mb: peak,
                timings,
                warnings,
            };
        }
    };
    timings.rebuild_ms = t.elapsed().as_millis() as u64;
    for w in &artifact.warnings {
        if !warnings.contains(&w.code) {
            warnings.push(w.code.clone());
        }
    }

    let export_bytes = artifact.bytes.len();
    let mut write_ms = 0u64;
    if let Some(dir) = out_dir {
        let _ = std::fs::create_dir_all(dir);
        let out_path = dir.join(format!(
            "{}{}.{}",
            prefix,
            flat_stem(&file_name),
            artifact.extension
        ));
        let t = Instant::now();
        let _ = std::fs::write(&out_path, &artifact.bytes);
        write_ms = t.elapsed().as_millis() as u64;
    }
    timings.write_ms = write_ms;

    let t = Instant::now();
    let rebuilt_name = format!("rebuilt.{}", artifact.extension);
    let reanalyzed = StructuredDocument::analyze(&artifact.bytes, &rebuilt_name);
    timings.reanalyze_ms = t.elapsed().as_millis() as u64;
    let reanalyzed_units = reanalyzed.as_ref().ok().map(|d| d.units.len());
    let reanalyzed_units_val = reanalyzed_units;

    drop(reanalyzed);
    drop(results);
    drop(artifact);
    drop(_job);
    drop(sensitive_text);
    drop(structured);

    // Windows 上归还堆内存给 OS 后读取当前工作集，观察释放后驻留。
    #[cfg(windows)]
    unsafe {
        extern "system" {
            fn GetProcessHeap() -> *mut core::ffi::c_void;
            fn HeapCompact(h: *mut core::ffi::c_void, flags: u32) -> usize;
        }
        let _ = HeapCompact(GetProcessHeap(), 0);
    }
    let (rss_now, peak) = win_mem::current_and_peak_mb();
    timings.wall_ms = wall_start.elapsed().as_millis() as u64;

    WorkerReport {
        worker: true,
        file: rel,
        format: format.clone(),
        status: "ok".to_string(),
        error: None,
        file_bytes,
        over_import_limit,
        unit_count: Some(unit_count),
        reanalyzed_units: reanalyzed_units_val,
        total_chars: Some(total_chars),
        export_bytes: Some(export_bytes),
        source_peak_rss_mb: peak0,
        peak_rss_mb: (peak * 10.0).round() / 10.0,
        rss_after_drop_mb: (rss_now * 10.0).round() / 10.0,
        timings,
        warnings,
    }
}

fn flat_stem(name: &str) -> String {
    let p = Path::new(name);
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "out".to_string());
    match p
        .parent()
        .map(|s| s.to_string_lossy().replace(['/', '\\'], "_"))
    {
        Some(parent) if !parent.is_empty() && parent != "." => format!("{parent}_{stem}"),
        _ => stem,
    }
}

#[derive(Debug, Serialize)]
struct BatchFileResult {
    file: String,
    repeat: usize,
    exit_code: Option<i32>,
    timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker: Option<WorkerReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_tail: Option<String>,
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_files(&path, out);
        } else if let Some(ext) = path
            .extension()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
        {
            if !(ext == "txt"
                && path
                    .file_name()
                    .map(|n| n == "PERMISSION.txt")
                    .unwrap_or(false))
                && DocFormat::from_extension(&ext).is_some()
            {
                out.push(path);
            }
        }
    }
}

fn run_batch(
    input: &Path,
    out_dir: Option<&Path>,
    report: Option<&Path>,
    timeout_secs: u64,
    repeat: usize,
) {
    let mut files = Vec::new();
    collect_files(input, &mut files);
    files.sort();
    let exe = std::env::current_exe().expect("current_exe");
    let mut results = Vec::new();
    for file in &files {
        for r in 0..repeat {
            let mut cmd = Command::new(&exe);
            cmd.arg("--worker-file")
                .arg(file)
                .arg("--prefix")
                .arg("perf-")
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            if let Some(dir) = out_dir {
                cmd.arg("--out-dir").arg(dir);
            }
            let mut child = cmd.spawn().expect("spawn worker");
            let deadline = Instant::now() + Duration::from_secs(timeout_secs);
            let mut timed_out = false;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if Instant::now() > deadline {
                            timed_out = true;
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => break,
                }
            }
            let out = child.wait_with_output().expect("wait_with_output");
            let parsed = serde_json::from_slice::<WorkerReport>(&out.stdout).ok();
            let raw_tail = if parsed.is_none() {
                Some(
                    String::from_utf8_lossy(&out.stdout)
                        .chars()
                        .take(200)
                        .collect(),
                )
            } else {
                None
            };
            results.push(BatchFileResult {
                file: file
                    .strip_prefix(input)
                    .unwrap_or(file)
                    .to_string_lossy()
                    .replace('\\', "/"),
                repeat: r,
                exit_code: out.status.code(),
                timed_out,
                worker: parsed,
                raw_tail,
            });
        }
    }
    let body = serde_json::to_string_pretty(&serde_json::json!({
        "tool": "document_perf_probe",
        "mode": "batch",
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "timeout_secs": timeout_secs,
        "repeat": repeat,
        "results": results,
    }))
    .expect("json");
    if let Some(path) = report {
        std::fs::write(path, &body).expect("write report");
    }
    println!("{body}");
}

// ── 调度器/并发/取消/暂停测量场景 ──────────────────────────────────────

struct FakeTranslator {
    delay_ms: u64,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl SegmentTranslator for FakeTranslator {
    async fn translate_segment(
        &self,
        text: &str,
        _target_lang: &str,
        _source_lang: Option<&str>,
    ) -> Result<SegmentOutcome, AppError> {
        let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(cur, Ordering::SeqCst);
        if self.delay_ms == 0 {
            // delay=0：只 yield 一次，剥离 Windows 默认定时器 15.625ms 粒度对 sleep(1ms) 的影响。
            tokio::task::yield_now().await;
        } else {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok(SegmentOutcome {
            translated: format!("[译] {}", text),
            provider: Some("fake".to_string()),
        })
    }
}

fn job_with_segments(id: &str, n: usize, chars_per_seg: usize) -> DocumentJob {
    let specs = (0..n)
        .map(|i| {
            let mut text = format!("Paragraph {:05} ", i);
            while text.len() < chars_per_seg {
                text.push_str("lorem ipsum dolor sit amet ");
            }
            text.truncate(chars_per_seg);
            SegmentSpec {
                kind: SegmentKind::Translate,
                text,
            }
        })
        .collect();
    DocumentJob::new(
        id.to_string(),
        format!("{}.txt", id),
        "zh".to_string(),
        None,
        specs,
    )
}

async fn wait_state(
    handle: &quicktranslate_lib::system::document::JobHandle,
    pred: impl Fn(&JobSnapshot) -> bool,
    timeout_ms: u64,
) -> bool {
    let start = Instant::now();
    loop {
        let snap = handle.snapshot().await;
        if pred(&snap) {
            return true;
        }
        if start.elapsed() > Duration::from_millis(timeout_ms) {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn sink_noop() -> quicktranslate_lib::system::document::manager::JobEventSink {
    Arc::new(|_ev: JobEvent| {})
}

async fn scenario_snapshot_scaling() -> serde_json::Value {
    let mut rows = Vec::new();
    for n in [100usize, 2_000, 10_000, 20_000] {
        let mgr = DocumentJobManager::new(sink_noop());
        let handle = mgr
            .register(job_with_segments(&format!("scale-{n}"), n, 120))
            .await;
        // 预热
        let _ = handle.snapshot().await;
        let t = Instant::now();
        for _ in 0..20 {
            let _ = handle.snapshot().await;
        }
        let snap_avg_us = t.elapsed().as_micros() as f64 / 20.0;

        let t = Instant::now();
        let mut payload_bytes = 0usize;
        for _ in 0..5 {
            let views = handle.segment_views().await;
            payload_bytes = views
                .iter()
                .map(|v| {
                    v.source_text.len()
                        + v.translated_text.as_deref().map(|s| s.len()).unwrap_or(0)
                        + v.status.len()
                        + v.error_code.as_deref().map(|s| s.len()).unwrap_or(0)
                        + 48
                })
                .sum();
        }
        let seg_views_avg_ms = t.elapsed().as_secs_f64() * 1000.0 / 5.0;

        // 找下一段 + 标记完成循环（纯内存状态机成本）
        let mut job = job_with_segments(&format!("state-{n}"), n, 120);
        job.mark_running();
        let t = Instant::now();
        for i in 0..n {
            let idx = job.next_pending_index().unwrap_or(i);
            job.mark_segment_running(idx);
            job.mark_segment_done(idx, "ok".to_string(), None);
            let _ = job.snapshot();
        }
        let full_state_machine_ms = t.elapsed().as_secs_f64() * 1000.0;

        let t_page = Instant::now();
        for _ in 0..10 {
            let _ = handle.segment_views_range(0, 300).await;
        }
        let page_300_avg_ms = t_page.elapsed().as_secs_f64() * 100.0;

        rows.push(serde_json::json!({
            "segments": n,
            "snapshot_avg_us": snap_avg_us.round(),
            "page_300_views_avg_ms": (page_300_avg_ms * 1000.0).round() / 1000.0,
            "segment_views_ipc_avg_ms": (seg_views_avg_ms * 100.0).round() / 100.0,
            "segment_views_ipc_bytes": payload_bytes,
            "state_machine_and_snapshot_n_steps_ms": (full_state_machine_ms * 100.0).round() / 100.0,
        }));
    }
    serde_json::json!({ "name": "snapshot_scaling", "rows": rows })
}

async fn scenario_scheduler_throughput_and_lock() -> serde_json::Value {
    let mut out = Vec::new();
    for (n, delay) in [(500usize, 1u64), (2_000, 1), (20_000, 0)] {
        let mgr = Arc::new(DocumentJobManager::new(sink_noop()));
        let handle = mgr
            .register(job_with_segments(&format!("thr-{n}-{delay}"), n, 40))
            .await;
        let translator = Arc::new(FakeTranslator {
            delay_ms: delay,
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_in_flight: Arc::new(AtomicUsize::new(0)),
        });
        // 模拟 UI 轮询 / 交互 IPC 获取快照（与剪贴板、手动路径不同的锁）
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let h2 = handle.clone();
        let poller = tokio::spawn(async move {
            let mut latencies = Vec::new();
            while !stop2.load(Ordering::Relaxed) {
                let t = Instant::now();
                let _ = h2.snapshot().await;
                latencies.push(t.elapsed().as_micros() as u64);
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            latencies.sort_unstable();
            let p50 = latencies.get(latencies.len() / 2).copied().unwrap_or(0);
            let p99 = latencies
                .get(latencies.len() * 99 / 100)
                .copied()
                .unwrap_or(0);
            (latencies.len(), p50, p99)
        });
        let t = Instant::now();
        mgr.run_job(handle.clone(), translator.clone()).await;
        let elapsed_ms = t.elapsed().as_millis() as u64;
        stop.store(true, Ordering::Relaxed);
        let (polls, p50_us, p99_us) = poller.await.unwrap();
        out.push(serde_json::json!({
            "segments": n,
            "translator_delay_ms": delay,
            "run_ms": elapsed_ms,
            "ui_snapshot_polls": polls,
            "ui_snapshot_latency_p50_us": p50_us,
            "ui_snapshot_latency_p99_us": p99_us,
            "snapshots_done": handle.snapshot().await.done,
        }));
    }
    serde_json::json!({ "name": "scheduler_throughput_and_lock", "rows": out })
}

async fn scenario_cancel_and_pause_latency() -> serde_json::Value {
    // 1. 在飞请求为可取消 future（30s）：测量 cancel 到 run_job 返回的延迟，以及取消后残留 Running 段数。
    let mgr = Arc::new(DocumentJobManager::new(sink_noop()));
    let handle = mgr
        .register(job_with_segments("cancel-inflight", 50, 40))
        .await;
    let translator = Arc::new(FakeTranslator {
        delay_ms: 30_000,
        in_flight: Arc::new(AtomicUsize::new(0)),
        max_in_flight: Arc::new(AtomicUsize::new(0)),
    });
    let m1 = mgr.clone();
    let h1 = handle.clone();
    let t1 = tokio::spawn(async move { m1.run_job(h1, translator).await });
    let started = wait_state(&handle, |s| s.state == JobState::Running, 2_000).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    let t = Instant::now();
    handle.cancel().await;
    let cancel_call_ms = t.elapsed().as_secs_f64() * 1000.0;
    let _ = tokio::time::timeout(Duration::from_secs(3), t1).await;
    let cancel_total_ms = t.elapsed().as_secs_f64() * 1000.0;
    let views = handle.segment_views().await;
    let stuck_running = views.iter().filter(|v| v.status == "running").count();

    // 2. 暂停在分段边界生效的延迟（在飞段耗时 300ms）。
    let mgr2 = Arc::new(DocumentJobManager::new(sink_noop()));
    let handle2 = mgr2
        .register(job_with_segments("pause-boundary", 20, 40))
        .await;
    let translator2 = Arc::new(FakeTranslator {
        delay_ms: 300,
        in_flight: Arc::new(AtomicUsize::new(0)),
        max_in_flight: Arc::new(AtomicUsize::new(0)),
    });
    let m2 = mgr2.clone();
    let h2 = handle2.clone();
    let t2 = tokio::spawn(async move { m2.run_job(h2, translator2).await });
    let _ = wait_state(&handle2, |s| s.done >= 1, 2_000).await;
    let t = Instant::now();
    let _ = handle2.pause().await;
    tokio::time::timeout(Duration::from_secs(5), t2)
        .await
        .expect("pause should finish within current segment")
        .expect("task join");
    let pause_ms = t.elapsed().as_secs_f64() * 1000.0;
    let paused_state = handle2.snapshot().await.state;

    // 3. 暂停中的任务重复调用 start/resume 是否与暂停循环并发：
    //    两个 run_job 都在运行时 max_in_flight 是否 > 1。
    let mgr3 = Arc::new(DocumentJobManager::new(sink_noop()));
    let handle3 = mgr3.register(job_with_segments("dup-start", 6, 40)).await;
    let inflight = Arc::new(AtomicUsize::new(0));
    let max_inflight = Arc::new(AtomicUsize::new(0));
    let translator3 = Arc::new(FakeTranslator {
        delay_ms: 100,
        in_flight: inflight,
        max_in_flight: max_inflight.clone(),
    });
    let m_a = mgr3.clone();
    let h_a = handle3.clone();
    let t_a = Arc::clone(&translator3) as Arc<dyn SegmentTranslator>;
    let ja = tokio::spawn(async move { m_a.run_job(h_a, t_a).await });
    let _ = wait_state(&handle3, |s| s.state == JobState::Running, 2_000).await;
    // 重复触发 start（模拟双击或重试）：不会额外加 run_lock（锁在第一个 run_job 内持有），
    // 但如果传入不同 manager / 或 mark_running 幂等（Running => true），验证是否会起第二条循环。
    let m_b = mgr3.clone();
    let h_b = handle3.clone();
    let t_b = Arc::clone(&translator3) as Arc<dyn SegmentTranslator>;
    let jb = tokio::spawn(async move { m_b.run_job(h_b, t_b).await });
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        let _ = ja.await;
        let _ = jb.await;
    })
    .await;

    // 4. 排队中的任务（run_lock 被别的任务占着）调用 pause：
    //    检查 pause 是否在拿到 run_lock 后被尊重，以及状态是否保持 Paused。
    let mgr4 = Arc::new(DocumentJobManager::new(sink_noop()));
    let holder = mgr4.register(job_with_segments("holder", 3, 40)).await;
    let queued = mgr4.register(job_with_segments("queued", 3, 40)).await;
    let slow = Arc::new(FakeTranslator {
        delay_ms: 200,
        in_flight: Arc::new(AtomicUsize::new(0)),
        max_in_flight: Arc::new(AtomicUsize::new(0)),
    });
    let mh = mgr4.clone();
    let hh = holder.clone();
    let sh = slow.clone() as Arc<dyn SegmentTranslator>;
    let jh = tokio::spawn(async move { mh.run_job(hh, sh).await });
    let _ = wait_state(&holder, |s| s.state == JobState::Running, 2_000).await;
    let mq = mgr4.clone();
    let hq = queued.clone();
    let sq = slow.clone() as Arc<dyn SegmentTranslator>;
    let jq = tokio::spawn(async move { mq.run_job(hq, sq).await });
    // 给排队任务一点时间进入 run_lock 等待（若它还没进入运行段）
    tokio::time::sleep(Duration::from_millis(50)).await;
    let state_before_pause = queued.snapshot().await.state;
    let _ = queued.pause().await;
    let state_after_pause_call = queued.snapshot().await.state;
    let jh_res = tokio::time::timeout(Duration::from_secs(3), jh)
        .await
        .is_ok();
    let jq_res = tokio::time::timeout(Duration::from_secs(3), jq)
        .await
        .is_ok();
    let queued_final = queued.snapshot().await;

    serde_json::json!({
        "name": "cancel_and_pause_latency",
        "cancel_inflight": {
            "started": started,
            "cancel_call_ms": (cancel_call_ms * 100.0).round() / 100.0,
            "cancel_to_run_return_ms": (cancel_total_ms * 100.0).round() / 100.0,
            "stuck_running_segments_after_cancel": stuck_running,
        },
        "pause_boundary": {
            "pause_to_run_return_ms": (pause_ms * 100.0).round() / 100.0,
            "state": format!("{:?}", paused_state),
        },
        "duplicate_start_same_job": {
            "max_segments_in_flight": max_inflight.load(Ordering::SeqCst),
            "note": "run_lock 为 manager 级互斥；>1 表示同一任务存在并发循环或跨 manager 并发",
        },
        "pause_while_queued": {
            "state_before_pause": format!("{:?}", state_before_pause),
            "state_immediately_after_pause": format!("{:?}", state_after_pause_call),
            "holder_completed": jh_res,
            "queued_task_finished": jq_res,
            "queued_final_state": format!("{:?}", queued_final.state),
            "queued_done": queued_final.done,
        }
    })
}

async fn scenario_concurrent_export_and_interactive() -> serde_json::Value {
    // 模拟后台任务大量运行时，同时做结构导出 + 交互式快照：
    // 测 handle.render_export / build_structured_export 的耗时与锁占用。
    let mgr = Arc::new(DocumentJobManager::new(sink_noop()));
    let mut job = job_with_segments("export-load", 5_000, 200);
    job.mark_running();
    for i in 0..5_000 {
        job.mark_segment_done(i, format!("[译] 第 {} 段译文内容", i), None);
    }
    job.settle();
    let handle = mgr.register(job).await;
    let t = Instant::now();
    let text = handle.render_export().await.expect("render");
    let render_ms = t.elapsed().as_secs_f64() * 1000.0;

    // 在锁被 render_export 占用期间，其它 snapshot/pause 的等待时间
    let h2 = handle.clone();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let j = tokio::spawn(async move {
        let _ = handle.render_export().await;
        let _ = tx.send(());
    });
    let t0 = Instant::now();
    let _ = h2.snapshot().await;
    let snapshot_wait_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let _ = j.await;
    let _ = rx.await;
    let _ = text;
    serde_json::json!({
        "name": "concurrent_export_and_interactive",
        "segments": 5_000,
        "render_export_ms": (render_ms * 100.0).round() / 100.0,
        "snapshot_wait_behind_export_ms": (snapshot_wait_ms * 100.0).round() / 100.0,
    })
}

async fn scenario_large_doc_control_responsiveness() -> serde_json::Value {
    // 20,000 段大任务：模拟每段本地缓存命中（约 1ms/段）的快速推进下，
    // 测量用户点击「取消」和「暂停」的端到端生效延迟，以及并发 UI 快照读取延迟。
    let mut out = Vec::new();

    for mode in ["cancel", "pause"] {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mgr = Arc::new(DocumentJobManager::new(Arc::new(move |ev| {
            if let JobEvent::Progress(s) = ev {
                let _ = tx.send((s.done, s.revision));
            }
        })));
        let handle = mgr
            .register(job_with_segments(&format!("ctrl-{mode}"), 20_000, 200))
            .await;
        let translator = Arc::new(FakeTranslator {
            delay_ms: 1,
            in_flight: Arc::new(AtomicUsize::new(0)),
            max_in_flight: Arc::new(AtomicUsize::new(0)),
        });
        let m1 = mgr.clone();
        let h1 = handle.clone();
        let j = tokio::spawn(async move { m1.run_job(h1, translator).await });

        // 等推进到 1000 段
        while let Ok(Some((done, _))) =
            tokio::time::timeout(Duration::from_secs(5), rx.recv()).await
        {
            if done >= 1_000 {
                break;
            }
        }
        let done_before = handle.snapshot().await.done;
        let t = Instant::now();
        if mode == "cancel" {
            handle.cancel().await;
        } else {
            handle.pause().await;
        }
        let call_ms = t.elapsed().as_secs_f64() * 1000.0;
        tokio::time::timeout(Duration::from_secs(5), j)
            .await
            .expect("run_job must finish after control command")
            .expect("join");
        let total_ms = t.elapsed().as_secs_f64() * 1000.0;
        let snap = handle.snapshot().await;

        // 并发 UI 操作延迟（分页窗口拉取）：模拟修复后前端窗口读取 vs 旧全量读取
        let t_ui = Instant::now();
        let page = handle.segment_views_range(0, 300).await;
        let page_ms = t_ui.elapsed().as_secs_f64() * 1000.0;
        let t_full = Instant::now();
        let all = handle.segment_views().await;
        let full_ms = t_full.elapsed().as_secs_f64() * 1000.0;

        out.push(serde_json::json!({
            "mode": mode,
            "done_before_control": done_before,
            "done_after_control": snap.done,
            "final_state": format!("{:?}", snap.state),
            "control_call_ms": (call_ms * 1000.0).round() / 1000.0,
            "control_to_idle_ms": (total_ms * 100.0).round() / 100.0,
            "stuck_running_segments": handle.segment_views().await.iter().filter(|v| v.status == "running").count(),
            "page_300_views_ms": (page_ms * 1000.0).round() / 1000.0,
            "full_20000_views_ms": (full_ms * 1000.0).round() / 100.0,
            "page_300_count": page.len(),
            "full_count": all.len(),
        }));
    }
    serde_json::json!({ "name": "large_doc_control_responsiveness", "rows": out })
}

async fn scenario_full_large_doc_job_and_concurrent_export(
    out_dir: Option<PathBuf>,
) -> serde_json::Value {
    let path = out_dir
        .as_ref()
        .map(|_| PathBuf::from("../qt-corpus/perf-corpus/near_20k_units_19900.docx"))
        .unwrap_or_else(|| PathBuf::from("../qt-corpus/perf-corpus/near_20k_units_19900.docx"));
    let bytes = std::fs::read(&path).expect("read perf docx");
    let t0 = Instant::now();
    let structured = std::sync::Arc::new(
        StructuredDocument::analyze_owned(bytes.clone(), "near_20k_units_19900.docx")
            .expect("analyze"),
    );
    let analyze_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let n = structured.units.len();
    let specs: Vec<SegmentSpec> = structured
        .units
        .iter()
        .map(|u| SegmentSpec {
            kind: SegmentKind::Translate,
            text: u.source_text.clone(),
        })
        .collect();
    let job = DocumentJob::new_structured(
        "full-e2e-job".to_string(),
        "near_20k_units_19900.docx".to_string(),
        "zh".to_string(),
        None,
        specs,
        structured.clone(),
        None,
    );

    let events = Arc::new(AtomicUsize::new(0));
    let ev2 = events.clone();
    let mgr = Arc::new(DocumentJobManager::new(Arc::new(move |_ev| {
        ev2.fetch_add(1, Ordering::Relaxed);
    })));
    let handle = mgr.register(job).await;

    let translator = Arc::new(FakeTranslator {
        delay_ms: 0,
        in_flight: Arc::new(AtomicUsize::new(0)),
        max_in_flight: Arc::new(AtomicUsize::new(0)),
    });
    let t1 = Instant::now();
    let mgr_run = mgr.clone();
    let h_run = handle.clone();
    let tr_run = translator.clone() as Arc<dyn SegmentTranslator>;
    let job_task = tokio::spawn(async move { mgr_run.run_job(h_run, tr_run).await });

    // 模拟真实用户同时在面板浏览分段（分页 300 条）与查看快照
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let h_poll = handle.clone();
    let poller = tokio::spawn(async move {
        let mut page_ms = Vec::new();
        let mut snap_ms = Vec::new();
        while !stop2.load(Ordering::Relaxed) {
            let t = Instant::now();
            let _ = h_poll.segment_views_range(0, 300).await;
            page_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            let t2 = Instant::now();
            let _ = h_poll.snapshot().await;
            snap_ms.push(t2.elapsed().as_secs_f64() * 1000.0);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        (page_ms, snap_ms)
    });

    job_task.await.expect("job task");
    stop.store(true, Ordering::Relaxed);
    let (mut page_ms, mut snap_ms) = poller.await.expect("poller");
    page_ms.sort_by(|a, b| a.total_cmp(b));
    snap_ms.sort_by(|a, b| a.total_cmp(b));
    let job_run_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let final_state = format!("{:?}", handle.snapshot().await.state);
    let done = handle.snapshot().await.done;

    // 完成后结构保留导出（rebuild + validate_rebuild）
    let t2 = Instant::now();
    let artifact = handle
        .build_structured_export()
        .await
        .expect("export ok")
        .expect("structured artifact");
    let export_ms = t2.elapsed().as_secs_f64() * 1000.0;
    let export_size = artifact.bytes.len();

    // 并发导出压力：4 个导出同时发起，观察耗时与峰值内存（共享同一份 Arc<StructuredDocument> 源）
    let mut joins = Vec::new();
    let t_conc = Instant::now();
    for _ in 0..4 {
        let h = handle.clone();
        joins.push(tokio::spawn(
            async move { h.build_structured_export().await },
        ));
    }
    let mut all_ok = true;
    for j in joins {
        let r = j.await.expect("join export");
        if !r.map(|o| o.is_some()).unwrap_or(false) {
            all_ok = false;
        }
    }
    let concurrent_4x_export_ms = t_conc.elapsed().as_secs_f64() * 1000.0;
    let (_, peak) = win_mem::current_and_peak_mb();

    serde_json::json!({
        "name": "full_large_doc_job_and_concurrent_export",
        "units": n,
        "analyze_ms": (analyze_ms * 100.0).round() / 100.0,
        "job_run_ms_yield_only": (job_run_ms * 100.0).round() / 100.0,
        "events_emitted": events.load(Ordering::Relaxed),
        "done": done,
        "final_state": final_state,
        "concurrent_poll_count": page_ms.len(),
        "ui_page_300_ms_p50": (page_ms.get(page_ms.len() / 2).copied().unwrap_or(0.0) * 1000.0).round() / 1000.0,
        "ui_page_300_ms_max": (page_ms.last().copied().unwrap_or(0.0) * 100.0).round() / 100.0,
        "ui_snapshot_ms_max": (snap_ms.last().copied().unwrap_or(0.0) * 100.0).round() / 100.0,
        "structured_export_single_ms": (export_ms * 100.0).round() / 100.0,
        "structured_export_bytes": export_size,
        "concurrent_4x_export_ms": (concurrent_4x_export_ms * 100.0).round() / 100.0,
        "concurrent_4x_all_ok": all_ok,
        "process_peak_rss_mb": (peak * 10.0).round() / 10.0,
    })
}

async fn run_scenarios(report: Option<&Path>) {
    let scenarios = vec![
        scenario_snapshot_scaling().await,
        scenario_scheduler_throughput_and_lock().await,
        scenario_cancel_and_pause_latency().await,
        scenario_concurrent_export_and_interactive().await,
        scenario_large_doc_control_responsiveness().await,
        scenario_full_large_doc_job_and_concurrent_export(report.map(PathBuf::from)).await,
    ];
    let body = serde_json::to_string_pretty(&serde_json::json!({
        "tool": "document_perf_probe",
        "mode": "scenarios",
        "profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "scenarios": scenarios,
    }))
    .expect("json");
    if let Some(path) = report {
        std::fs::write(path, &body).expect("write scenarios report");
    }
    println!("{body}");
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut input: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut report: Option<PathBuf> = None;
    let mut worker_file: Option<PathBuf> = None;
    let mut prefix = "perf-".to_string();
    let mut timeout_secs = 120u64;
    let mut repeat = 1usize;
    let mut scenarios = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--input" => {
                i += 1;
                input = args.get(i).map(PathBuf::from);
            }
            "--out-dir" => {
                i += 1;
                out_dir = args.get(i).map(PathBuf::from);
            }
            "--report" => {
                i += 1;
                report = args.get(i).map(PathBuf::from);
            }
            "--worker-file" => {
                i += 1;
                worker_file = args.get(i).map(PathBuf::from);
            }
            "--prefix" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    prefix = v.clone();
                }
            }
            "--timeout-secs" => {
                i += 1;
                timeout_secs = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(120);
            }
            "--repeat" => {
                i += 1;
                repeat = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(1);
            }
            "--scenarios" => scenarios = true,
            _ => {}
        }
        i += 1;
    }

    if let Some(file) = worker_file {
        let r = run_worker(&file, out_dir.as_deref(), &prefix);
        println!("{}", serde_json::to_string(&r).unwrap());
        return;
    }
    if scenarios {
        run_scenarios(report.as_deref()).await;
        return;
    }
    if let Some(dir) = input {
        run_batch(
            &dir,
            out_dir.as_deref(),
            report.as_deref(),
            timeout_secs,
            repeat,
        );
    } else {
        eprintln!("请提供 --input <目录> 或 --scenarios");
        std::process::exit(2);
    }
}
