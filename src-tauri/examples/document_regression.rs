//! 本地文档语料回归工具（`cargo run --example document_regression`）。
//!
//! 用法：
//!   cargo run --manifest-path src-tauri/Cargo.toml --example document_regression -- \
//!     --input <语料目录> [--out-dir <输出目录>] [--report <报告.json>] \
//!     [--prefix <输出文件名前缀>] [--mode prefix|ascii|expand] \
//!     [--ext pdf,docx] [--max-files N] [--allow-failures]
//!
//! 对目录内每个受支持的文档执行：
//!   1. `StructuredDocument::analyze` 解析为文本单元；
//!   2. 为每个单元生成确定性的合成译文（不调用翻译服务，不使用真实译文）；
//!   3. `rebuild` 写回并完成内置校验，可选写入 `--out-dir`；
//!   4. 重新 `analyze` 导出字节，记录单元数是否一致与告警代码。
//!
//! 单个文件 panic 会被捕获并记录为 `panic`，不会中断整批回归；请使用默认的
//! debug 构建运行（release profile 配置了 `panic = "abort"`，无法捕获 panic）。
//! 报告只包含相对路径、哈希、计数、错误信息与告警代码，不包含文档正文或绝对路径。
//! 该工具仅用于本地/CI 回归，不进入应用生产路径。

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use quicktranslate_lib::domain::document_adapter::{extension_of, StructuredDocument, UnitResult};
use quicktranslate_lib::domain::document_import::{DocFormat, MAX_IMPORT_BYTES};
use serde::Serialize;

const USAGE: &str = "\
文档语料回归工具（本地/CI 使用，不进入应用生产路径）

用法：
  cargo run --manifest-path src-tauri/Cargo.toml --example document_regression -- [选项]

选项：
  --input <目录>        必填，待回归的文档目录（递归扫描，不跟随符号链接）
  --out-dir <目录>      可选，写入重建后的导出文件
  --report <文件>       可选，把 JSON 报告写入文件（stdout 始终输出 JSON）
  --prefix <前缀>       输出文件名前缀，默认 regression-
  --mode <模式>         prefix（默认，[译] 前缀）/ ascii（[T] 前缀）/ expand（重复一次原文）
  --ext <列表>          仅处理指定扩展名，逗号分隔，例如 pdf,docx
  --max-files <数量>    最多处理多少个文件
  --allow-failures      存在失败文件时仍返回退出码 0
  -h, --help            显示本帮助
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Prefix,
    Ascii,
    Expand,
}

impl Mode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "prefix" => Some(Self::Prefix),
            "ascii" => Some(Self::Ascii),
            "expand" => Some(Self::Expand),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Prefix => "prefix",
            Self::Ascii => "ascii",
            Self::Expand => "expand",
        }
    }

    /// 确定性合成译文：只依赖原文与模式，保证同一语料每次回归结果一致。
    fn synthesize(self, source: &str) -> String {
        match self {
            Self::Prefix => format!("[译] {source}"),
            Self::Ascii => format!("[T] {source}"),
            Self::Expand => format!("[译] {source} {source} [译]"),
        }
    }
}

struct Options {
    input: PathBuf,
    out_dir: Option<PathBuf>,
    report: Option<PathBuf>,
    prefix: String,
    mode: Mode,
    ext_filter: Option<HashSet<String>>,
    max_files: Option<usize>,
    allow_failures: bool,
}

fn take_value(args: &[String], index: &mut usize, name: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{name} 缺少参数值"))
}

fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut input: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut report: Option<PathBuf> = None;
    let mut prefix = "regression-".to_string();
    let mut mode = Mode::Prefix;
    let mut ext_filter: Option<HashSet<String>> = None;
    let mut max_files: Option<usize> = None;
    let mut allow_failures = false;

    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--input" => input = Some(PathBuf::from(take_value(args, &mut index, "--input")?)),
            "--out-dir" => {
                out_dir = Some(PathBuf::from(take_value(args, &mut index, "--out-dir")?))
            }
            "--report" => report = Some(PathBuf::from(take_value(args, &mut index, "--report")?)),
            "--prefix" => prefix = take_value(args, &mut index, "--prefix")?,
            "--mode" => {
                let value = take_value(args, &mut index, "--mode")?;
                mode = Mode::parse(&value).ok_or_else(|| {
                    format!("未知 --mode：{value}（可选 prefix / ascii / expand）")
                })?;
            }
            "--ext" => {
                let value = take_value(args, &mut index, "--ext")?;
                let set: HashSet<String> = value
                    .split(',')
                    .map(|item| item.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|item| !item.is_empty())
                    .collect();
                if set.is_empty() {
                    return Err("--ext 不能为空".to_string());
                }
                ext_filter = Some(set);
            }
            "--max-files" => {
                let value = take_value(args, &mut index, "--max-files")?;
                max_files = Some(
                    value
                        .parse::<usize>()
                        .map_err(|_| format!("--max-files 不是有效数字：{value}"))?,
                );
            }
            "--allow-failures" => allow_failures = true,
            other => return Err(format!("未知参数：{other}")),
        }
        index += 1;
    }

    let input = input.ok_or_else(|| "缺少必填参数 --input".to_string())?;
    Ok(Options {
        input,
        out_dir,
        report,
        prefix,
        mode,
        ext_filter,
        max_files,
        allow_failures,
    })
}

/// 递归收集文件（按名称排序保证顺序稳定），不跟随符号链接。
fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_files(&path, out)?;
        } else if file_type.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn push_unique(target: &mut Vec<String>, value: String) {
    if !target.contains(&value) {
        target.push(value);
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

#[derive(Default)]
struct FileOutcome {
    status: &'static str,
    error: Option<String>,
    format: Option<String>,
    adapter_id: Option<String>,
    structure_preservation: Option<String>,
    source_sha256: Option<String>,
    unit_count: Option<usize>,
    translated_units: Option<usize>,
    export_extension: Option<String>,
    export_bytes: Option<u64>,
    warnings: Vec<String>,
    reanalyzed_units: Option<usize>,
    unit_count_match: Option<bool>,
    output: Option<String>,
}

impl FileOutcome {
    fn error(status: &'static str, message: String) -> Self {
        Self {
            status,
            error: Some(message),
            ..Self::default()
        }
    }
}

#[derive(Serialize)]
struct FileReport {
    file: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    adapter_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structure_preservation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    translated_units: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    export_extension: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    export_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reanalyzed_units: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit_count_match: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    elapsed_ms: u64,
}

impl FileReport {
    fn new(file: &str, outcome: FileOutcome, elapsed_ms: u64) -> Self {
        Self {
            file: file.to_string(),
            status: outcome.status,
            error: outcome.error,
            format: outcome.format,
            adapter_id: outcome.adapter_id,
            structure_preservation: outcome.structure_preservation,
            source_sha256: outcome.source_sha256,
            unit_count: outcome.unit_count,
            translated_units: outcome.translated_units,
            export_extension: outcome.export_extension,
            export_bytes: outcome.export_bytes,
            warnings: outcome.warnings,
            reanalyzed_units: outcome.reanalyzed_units,
            unit_count_match: outcome.unit_count_match,
            output: outcome.output,
            elapsed_ms,
        }
    }
}

/// 扁平化相对路径（去掉源扩展名），用于输出文件名，避免在输出目录下建子目录。
fn flat_output_stem(rel: &str) -> String {
    let path = Path::new(rel);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let parent = path
        .parent()
        .map(|p| p.to_string_lossy().replace(['/', '\\'], "_"))
        .unwrap_or_default();
    if parent.is_empty() || parent == "." {
        stem
    } else {
        format!("{parent}_{stem}")
    }
}

fn process_file(path: &Path, rel: &str, options: &Options) -> FileOutcome {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) => {
            return FileOutcome::error("read_error", format!("读取文件信息失败：{err}"));
        }
    };
    if metadata.len() > MAX_IMPORT_BYTES {
        return FileOutcome::error(
            "skipped_too_large",
            format!("文件超过导入上限（{} 字节）", MAX_IMPORT_BYTES),
        );
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => return FileOutcome::error("read_error", format!("读取文件失败：{err}")),
    };
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let doc = match StructuredDocument::analyze_owned(bytes, &file_name) {
        Ok(doc) => doc,
        Err(err) => return FileOutcome::error("analyze_error", err.to_string()),
    };

    let mut outcome = FileOutcome {
        status: "ok",
        format: Some(doc.manifest.format.clone()),
        adapter_id: Some(doc.manifest.adapter_id.clone()),
        structure_preservation: Some(
            doc.manifest
                .capabilities
                .structure_preservation
                .as_str()
                .to_string(),
        ),
        source_sha256: Some(doc.manifest.source_sha256.clone()),
        unit_count: Some(doc.units.len()),
        export_extension: Some(doc.manifest.export_extension.clone()),
        ..FileOutcome::default()
    };
    for warning in &doc.manifest.warnings {
        push_unique(&mut outcome.warnings, format!("analyze:{}", warning.code));
    }

    let results: Vec<UnitResult> = doc
        .units
        .iter()
        .map(|unit| UnitResult::done(unit, options.mode.synthesize(&unit.source_text)))
        .collect();
    let artifact = match doc.rebuild(&results) {
        Ok(artifact) => artifact,
        Err(err) => {
            outcome.status = "rebuild_error";
            outcome.error = Some(err.to_string());
            return outcome;
        }
    };
    outcome.translated_units = Some(artifact.stats.translated_units);
    outcome.export_extension = Some(artifact.extension.clone());
    outcome.export_bytes = Some(artifact.bytes.len() as u64);
    for warning in &artifact.warnings {
        push_unique(&mut outcome.warnings, format!("export:{}", warning.code));
    }

    let mut write_error: Option<String> = None;
    if let Some(out_dir) = &options.out_dir {
        let out_name = format!(
            "{}{}.{}",
            options.prefix,
            flat_output_stem(rel),
            artifact.extension
        );
        let out_path = out_dir.join(&out_name);
        let same_file = match (
            std::fs::canonicalize(path),
            std::fs::canonicalize(&out_path),
        ) {
            (Ok(source), Ok(target)) => source == target,
            _ => path == out_path.as_path(),
        };
        if same_file {
            write_error = Some("输出路径与源文件相同，已拒绝覆盖".to_string());
        } else if let Err(err) = std::fs::create_dir_all(out_dir)
            .and_then(|_| std::fs::write(&out_path, &artifact.bytes))
        {
            write_error = Some(format!("写入输出文件失败：{err}"));
        } else {
            outcome.output = Some(out_name);
        }
    }

    let rebuilt_name = format!("rebuilt.{}", artifact.extension);
    match StructuredDocument::analyze(&artifact.bytes, &rebuilt_name) {
        Ok(reanalyzed) => {
            outcome.reanalyzed_units = Some(reanalyzed.units.len());
            outcome.unit_count_match = Some(reanalyzed.units.len() == doc.units.len());
            if let Some(message) = write_error {
                outcome.status = "output_write_error";
                outcome.error = Some(message);
            }
        }
        Err(err) => {
            outcome.status = "reanalyze_error";
            outcome.error = Some(err.to_string());
        }
    }
    outcome
}

fn run_file(path: &Path, rel: &str, options: &Options) -> FileReport {
    let start = Instant::now();
    let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        process_file(path, rel, options)
    })) {
        Ok(outcome) => outcome,
        Err(payload) => FileOutcome::error("panic", panic_message(payload)),
    };
    FileReport::new(rel, outcome, start.elapsed().as_millis() as u64)
}

#[derive(Serialize)]
struct Summary {
    tool: &'static str,
    version: &'static str,
    mode: &'static str,
    prefix: String,
    total: usize,
    ok: usize,
    failed: usize,
    skipped_unsupported: usize,
    skipped_filtered: usize,
    skipped_too_large: usize,
    unit_count_mismatch: usize,
    files: Vec<FileReport>,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let options = match parse_args(&args) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("参数错误：{message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if !options.input.is_dir() {
        eprintln!("输入目录不存在或不是目录：{}", options.input.display());
        return ExitCode::from(2);
    }

    let mut all_files = Vec::new();
    if let Err(err) = collect_files(&options.input, &mut all_files) {
        eprintln!("扫描输入目录失败：{err}");
        return ExitCode::from(2);
    }

    let mut skipped_unsupported = 0usize;
    let mut skipped_filtered = 0usize;
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    for path in all_files {
        let Ok(relative) = path.strip_prefix(&options.input) else {
            continue;
        };
        let rel = relative.to_string_lossy().replace('\\', "/");
        let ext = extension_of(&rel);
        if DocFormat::from_extension(&ext).is_none() {
            skipped_unsupported += 1;
            continue;
        }
        if let Some(filter) = &options.ext_filter {
            if !filter.contains(&ext) {
                skipped_filtered += 1;
                continue;
            }
        }
        candidates.push((path, rel));
        if let Some(limit) = options.max_files {
            if candidates.len() >= limit {
                break;
            }
        }
    }

    // 捕获 panic 时静默默认 hook，避免 stderr 混入回溯；panic 信息写入报告。
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let files: Vec<FileReport> = candidates
        .iter()
        .map(|(path, rel)| run_file(path, rel, &options))
        .collect();
    std::panic::set_hook(previous_hook);

    let ok = files.iter().filter(|f| f.status == "ok").count();
    let skipped_too_large = files
        .iter()
        .filter(|f| f.status == "skipped_too_large")
        .count();
    let failed = files.len() - ok - skipped_too_large;
    let unit_count_mismatch = files
        .iter()
        .filter(|f| f.unit_count_match == Some(false))
        .count();
    let summary = Summary {
        tool: "document_regression",
        version: env!("CARGO_PKG_VERSION"),
        mode: options.mode.as_str(),
        prefix: options.prefix.clone(),
        total: files.len(),
        ok,
        failed,
        skipped_unsupported,
        skipped_filtered,
        skipped_too_large,
        unit_count_mismatch,
        files,
    };
    let json = match serde_json::to_string_pretty(&summary) {
        Ok(json) => json,
        Err(err) => {
            eprintln!("生成 JSON 报告失败：{err}");
            return ExitCode::from(2);
        }
    };
    println!("{json}");
    if let Some(report_path) = &options.report {
        if let Some(parent) = report_path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(err) = std::fs::create_dir_all(parent) {
                    eprintln!("创建报告目录失败：{err}");
                    return ExitCode::from(2);
                }
            }
        }
        if let Err(err) = std::fs::write(report_path, format!("{json}\n")) {
            eprintln!("写入报告失败：{err}");
            return ExitCode::from(2);
        }
    }
    eprintln!(
        "文档回归完成：共 {} 个文件，成功 {}，失败 {}，超限跳过 {}，单元数不一致 {}，不支持的扩展名 {}",
        summary.total,
        summary.ok,
        summary.failed,
        summary.skipped_too_large,
        summary.unit_count_mismatch,
        summary.skipped_unsupported
    );
    if failed > 0 && !options.allow_failures {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
