// PDFium 验证组件：仅用于本地/可选校验导出的 PDF，不进入应用生产依赖与安装包。
// 逐页检查：加载、页数、页面尺寸/旋转、文本提取（U+FFFD 与 Unicode 映射错误计数）、
// 可选文本搜索、逐页 96dpi 渲染非空。输出 JSON 报告，用法见 README.md。

use pdfium_render::prelude::*;
use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "\
qt-pdfium-validate — PDFium 验证组件（仅验证用途，不进入应用安装包）

用法:
  qt-pdfium-validate --lib <pdfium 动态库路径> [选项] <file.pdf>...

选项:
  --lib <path>           PDFium 动态库路径；也可用环境变量 PDFIUM_DLL 指定
  --expect-text <text>   要求文档中至少能搜索到一次 <text>（例如回归标记 QTP）
  --no-render            跳过逐页渲染检查
  -h, --help             显示帮助

退出码:
  0  全部通过
  1  存在校验失败
  2  参数错误
  3  PDFium 动态库加载失败
";

struct Options {
    lib_path: PathBuf,
    expect_text: Option<String>,
    render: bool,
    files: Vec<PathBuf>,
}

fn parse_args() -> Result<Options, String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut lib: Option<PathBuf> = None;
    let mut expect_text: Option<String> = None;
    let mut render = true;
    let mut files = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--lib" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--lib 需要一个路径参数".to_string())?;
                lib = Some(PathBuf::from(value));
            }
            "--expect-text" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| "--expect-text 需要一个非空字符串".to_string())?;
                if value.is_empty() {
                    return Err("--expect-text 不能为空".to_string());
                }
                expect_text = Some(value.clone());
            }
            "--no-render" => render = false,
            _ if arg.starts_with("--") => return Err(format!("未知选项：{arg}")),
            _ => files.push(PathBuf::from(arg)),
        }
        i += 1;
    }
    let lib_path = lib
        .or_else(|| env::var_os("PDFIUM_DLL").map(PathBuf::from))
        .ok_or_else(|| "缺少 PDFium 动态库路径：请传 --lib <path> 或设置 PDFIUM_DLL".to_string())?;
    if files.is_empty() {
        return Err("至少需要一个 PDF 文件路径".to_string());
    }
    Ok(Options {
        lib_path,
        expect_text,
        render,
        files,
    })
}

/// 输出 JSON 字符串字段，转义控制字符，避免路径/错误信息破坏报告结构。
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn rotation_label(page: &PdfPage<'_>) -> Result<String, String> {
    match page.rotation() {
        Ok(rotation) => Ok(format!("{rotation:?}")),
        Err(err) => Err(err.to_string()),
    }
}

struct PageReport {
    page: usize,
    width: f32,
    height: f32,
    rotation: Option<String>,
    text_chars: usize,
    replacement_chars: usize,
    unicode_map_errors: usize,
    search_hits: Option<usize>,
    render_checked: bool,
    render_ok: bool,
    non_white_pixels: usize,
    pixels: usize,
    error: Option<String>,
}

impl PageReport {
    fn to_json(&self) -> String {
        let rotation = match &self.rotation {
            Some(value) => json_string(value),
            None => "null".to_string(),
        };
        let search_hits = match self.search_hits {
            Some(value) => value.to_string(),
            None => "null".to_string(),
        };
        let error = match &self.error {
            Some(value) => json_string(value),
            None => "null".to_string(),
        };
        format!(
            "{{\"page\":{},\"width\":{:.2},\"height\":{:.2},\"rotation\":{},\"text_chars\":{},\"replacement_chars\":{},\"unicode_map_errors\":{},\"search_hits\":{},\"render_checked\":{},\"render_ok\":{},\"non_white_pixels\":{},\"pixels\":{},\"error\":{}}}",
            self.page,
            self.width,
            self.height,
            rotation,
            self.text_chars,
            self.replacement_chars,
            self.unicode_map_errors,
            search_hits,
            self.render_checked,
            self.render_ok,
            self.non_white_pixels,
            self.pixels,
            error
        )
    }
}

struct FileReport {
    file: String,
    status: &'static str,
    error: Option<String>,
    page_count: usize,
    elapsed_ms: u128,
    pages: Vec<PageReport>,
}

impl FileReport {
    fn to_json(&self) -> String {
        let error = match &self.error {
            Some(value) => json_string(value),
            None => "null".to_string(),
        };
        let pages: Vec<String> = self.pages.iter().map(PageReport::to_json).collect();
        format!(
            "{{\"file\":{},\"status\":{},\"error\":{},\"page_count\":{},\"elapsed_ms\":{},\"pages\":[{}]}}",
            json_string(&self.file),
            json_string(self.status),
            error,
            self.page_count,
            self.elapsed_ms,
            pages.join(",")
        )
    }
}

fn validate_page(
    page: &PdfPage<'_>,
    index: usize,
    expect_text: Option<&str>,
    render: bool,
) -> PageReport {
    let mut report = PageReport {
        page: index + 1,
        width: page.width().value,
        height: page.height().value,
        rotation: None,
        text_chars: 0,
        replacement_chars: 0,
        unicode_map_errors: 0,
        search_hits: None,
        render_checked: render,
        render_ok: false,
        non_white_pixels: 0,
        pixels: 0,
        error: None,
    };
    let mut errors: Vec<String> = Vec::new();

    match rotation_label(page) {
        Ok(label) => report.rotation = Some(label),
        Err(err) => errors.push(format!("rotation: {err}")),
    }

    match page.text() {
        Ok(text) => {
            // 不用 all()：它在旋转页上按旋转后的页面尺寸裁剪，可能返回空字符串；
            // 逐字符迭代可直接拿到 Unicode 映射结果，同时覆盖旋转页。
            let chars = text.chars();
            for ch in chars.iter() {
                report.text_chars += 1;
                if ch.unicode_char() == Some('\u{FFFD}') {
                    report.replacement_chars += 1;
                }
                if ch.has_unicode_map_error().unwrap_or(false) {
                    report.unicode_map_errors += 1;
                }
            }
            if let Some(needle) = expect_text {
                let mut hits = 0usize;
                match text.search(needle, &PdfSearchOptions::default()) {
                    Ok(search) => {
                        while search.find_next().is_some() {
                            hits += 1;
                        }
                    }
                    Err(err) => errors.push(format!("search: {err}")),
                }
                report.search_hits = Some(hits);
            }
        }
        Err(err) => errors.push(format!("text: {err}")),
    }

    if render {
        match page.render_with_config(&PdfRenderConfig::new().scale_page_by_factor(1.0)) {
            Ok(bitmap) => {
                let bytes = bitmap.as_raw_bytes();
                report.pixels = bytes.len() / 4;
                for px in bytes.as_chunks::<4>().0 {
                    if px[0] != 255 || px[1] != 255 || px[2] != 255 {
                        report.non_white_pixels += 1;
                    }
                }
                report.render_ok = true;
            }
            Err(err) => errors.push(format!("render: {err}")),
        }
    }

    if report.replacement_chars > 0 {
        errors.push(format!(
            "文本提取包含 {} 个 U+FFFD 替换字符",
            report.replacement_chars
        ));
    }
    if render && report.render_ok && report.text_chars > 0 && report.non_white_pixels == 0 {
        errors.push("页面含文本但渲染结果为空".to_string());
    }
    if !errors.is_empty() {
        report.error = Some(errors.join("; "));
    }
    report
}

fn validate_file(
    pdfium: &Pdfium,
    path: &PathBuf,
    expect_text: Option<&str>,
    render: bool,
) -> FileReport {
    let start = Instant::now();
    let display = path.display().to_string();
    let doc = match pdfium.load_pdf_from_file(path, None) {
        Ok(doc) => doc,
        Err(err) => {
            return FileReport {
                file: display,
                status: "load_error",
                error: Some(err.to_string()),
                page_count: 0,
                elapsed_ms: start.elapsed().as_millis(),
                pages: Vec::new(),
            };
        }
    };
    let pages = doc.pages();
    let page_count = pages.len() as usize;
    let mut page_reports = Vec::with_capacity(page_count);
    for (index, page) in pages.iter().enumerate() {
        page_reports.push(validate_page(&page, index, expect_text, render));
    }
    let mut errors: Vec<String> = Vec::new();
    if page_count == 0 {
        errors.push("文档没有页面".to_string());
    }
    for page in &page_reports {
        if let Some(err) = &page.error {
            errors.push(format!("第 {} 页：{}", page.page, err));
        }
    }
    if let Some(needle) = expect_text {
        let total_hits: usize = page_reports
            .iter()
            .filter_map(|page| page.search_hits)
            .sum();
        if total_hits == 0 {
            errors.push(format!("未搜索到期望文本 {needle:?}"));
        }
    }
    FileReport {
        file: display,
        status: if errors.is_empty() { "ok" } else { "failed" },
        error: if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        },
        page_count,
        elapsed_ms: start.elapsed().as_millis(),
        pages: page_reports,
    }
}

fn main() -> ExitCode {
    let options = match parse_args() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("参数错误：{message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let start = Instant::now();
    let bindings = match Pdfium::bind_to_library(&options.lib_path) {
        Ok(bindings) => bindings,
        Err(err) => {
            eprintln!(
                "load_library_error: {} ({})",
                err,
                options.lib_path.display()
            );
            return ExitCode::from(3);
        }
    };
    let pdfium = Pdfium::new(bindings);
    let library_load_ms = start.elapsed().as_millis();

    let reports: Vec<FileReport> = options
        .files
        .iter()
        .map(|path| {
            validate_file(
                &pdfium,
                path,
                options.expect_text.as_deref(),
                options.render,
            )
        })
        .collect();
    let ok = reports.iter().filter(|r| r.status == "ok").count();
    let failed = reports.len() - ok;
    let total_pages: usize = reports.iter().map(|r| r.page_count).sum();
    let expect_text = match &options.expect_text {
        Some(value) => json_string(value),
        None => "null".to_string(),
    };
    let files: Vec<String> = reports.iter().map(FileReport::to_json).collect();
    println!(
        "{{\"tool\":\"qt-pdfium-validate\",\"version\":{},\"library_load_ms\":{},\"expect_text\":{},\"render\":{},\"files\":[{}],\"summary\":{{\"files\":{},\"ok\":{},\"failed\":{},\"pages\":{}}}}}",
        json_string(env!("CARGO_PKG_VERSION")),
        library_load_ms,
        expect_text,
        options.render,
        files.join(","),
        reports.len(),
        ok,
        failed,
        total_pages
    );
    if failed > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
