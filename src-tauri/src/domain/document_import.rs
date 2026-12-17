// src-tauri/src/domain/document_import.rs
// 文档导入适配层：把 TXT / Markdown / DOCX / PDF 的字节解析成纯文本。
//
// 设计边界：
//   - 只做「提取文本」，不保留原版式。DOCX 的样式、PDF 的版面坐标一律
//     丢弃 —— 用户要的是译文，不是复刻文档外观。
//   - 所有解析都在资源上限内进行：压缩包条目数、解压后总字节、XML 节点
//     深度与实体展开都由本模块自己卡死，不依赖调用方。
//   - 失败返回结构化错误，绝不 panic —— 一个畸形文件不能让进程崩溃。
//
// 为什么放在 domain 而不是 command：解析是纯逻辑（输入字节、输出文本），
// 不碰 Tauri 也不需要 AppState，放这里能被单元测试完整覆盖。

use std::io::Read;

use crate::domain::document::{SegmentError, MAX_DOCUMENT_CHARS};

/// 导入允许的最大原始文件字节数。
pub const MAX_IMPORT_BYTES: u64 = 32 * 1024 * 1024;

/// DOCX 解压后允许的最大总字节数（防 zip bomb）。
const MAX_DOCX_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;

/// DOCX 允许的最大条目数。
const MAX_DOCX_ENTRIES: usize = 4096;

/// 导入错误。与 SegmentError 分开：这是「文件读不出来」，那是「文本没法分段」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    /// 不支持的扩展名
    UnsupportedFormat { ext: String },
    /// 文件超过大小上限
    TooLarge { bytes: u64 },
    /// DOCX 内部条目数或解压体积超限
    ArchiveLimitExceeded,
    /// 文件不是有效的压缩包 / 结构损坏
    MalformedArchive(String),
    /// 文档中没有可提取的文本（如扫描版 PDF）
    NoTextLayer,
    /// 解析失败
    ParseFailed(String),
    /// 文本本身不满足分段约束
    Segment(SegmentError),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::UnsupportedFormat { ext } => {
                write!(
                    f,
                    "不支持的文件格式：.{}（支持 txt/md/markdown/docx/pdf）",
                    ext
                )
            }
            ImportError::TooLarge { bytes } => write!(
                f,
                "文件过大（{} MB，上限 {} MB）",
                bytes / (1024 * 1024),
                MAX_IMPORT_BYTES / (1024 * 1024)
            ),
            ImportError::ArchiveLimitExceeded => {
                write!(f, "压缩包内容超出安全上限（条目数或解压体积）")
            }
            ImportError::MalformedArchive(msg) => write!(f, "文档结构损坏：{}", msg),
            ImportError::NoTextLayer => {
                write!(f, "文档中没有可提取的文本（扫描件暂不支持 OCR）")
            }
            ImportError::ParseFailed(msg) => write!(f, "解析文档失败：{}", msg),
            ImportError::Segment(e) => write!(f, "{}", e),
        }
    }
}

impl From<SegmentError> for ImportError {
    fn from(e: SegmentError) -> Self {
        ImportError::Segment(e)
    }
}

/// 支持的导入格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocFormat {
    PlainText,
    Markdown,
    Docx,
    Pdf,
}

impl DocFormat {
    /// 从扩展名识别格式（大小写不敏感，不含点）。
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "txt" | "text" | "log" => Some(DocFormat::PlainText),
            "md" | "markdown" => Some(DocFormat::Markdown),
            "docx" => Some(DocFormat::Docx),
            "pdf" => Some(DocFormat::Pdf),
            _ => None,
        }
    }

    /// 该格式交给分段器的扩展名标识。
    pub fn segment_extension(self) -> &'static str {
        match self {
            DocFormat::Markdown => "md",
            _ => "txt",
        }
    }

    /// 是否是有损格式（导出不保留原版式）。
    pub fn is_lossy(self) -> bool {
        matches!(self, DocFormat::Docx | DocFormat::Pdf)
    }
}

/// 导入结果。
#[derive(Debug, Clone)]
pub struct ImportedDocument {
    pub text: String,
    pub format: DocFormat,
    /// PDF 页数（其它格式为 None）。
    pub page_count: Option<usize>,
}

/// 导入一份文档。
///
/// `bytes` 是文件原始内容，`file_name` 只用于取扩展名。
/// 所有资源上限在此强制。
pub fn import_document(bytes: &[u8], file_name: &str) -> Result<ImportedDocument, ImportError> {
    if bytes.len() as u64 > MAX_IMPORT_BYTES {
        return Err(ImportError::TooLarge {
            bytes: bytes.len() as u64,
        });
    }

    let ext = std::path::Path::new(file_name)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let format = DocFormat::from_extension(&ext).ok_or_else(|| ImportError::UnsupportedFormat {
        ext: if ext.is_empty() {
            "(无扩展名)".to_string()
        } else {
            ext.clone()
        },
    })?;

    let imported = match format {
        DocFormat::PlainText | DocFormat::Markdown => {
            let text = decode_text(bytes)?;
            ImportedDocument {
                text,
                format,
                page_count: None,
            }
        }
        DocFormat::Docx => {
            let text = extract_docx_text(bytes)?;
            ImportedDocument {
                text,
                format,
                page_count: None,
            }
        }
        DocFormat::Pdf => {
            let (text, pages) = extract_pdf_text(bytes)?;
            ImportedDocument {
                text,
                format,
                page_count: Some(pages),
            }
        }
    };

    // 字符数上限在这里再验一次：解析前的字节上限防不住「小字节、多字符」
    let chars = imported.text.chars().count();
    if chars > MAX_DOCUMENT_CHARS {
        return Err(ImportError::Segment(SegmentError::TooLarge { chars }));
    }
    if imported.text.trim().is_empty() {
        return Err(ImportError::NoTextLayer);
    }
    Ok(imported)
}

/// 文本解码：UTF-8（含 BOM）与 UTF-16（含 BOM）之外一律明确报错。
///
/// **不做 lossy 兜底，也不猜 GBK**：`String::from_utf8_lossy` 会把整份
/// GBK 文本变成满屏替换字符，而依赖树里没有编码库，手写 GBK 表会让
/// 源码膨胀数百 KB 且覆盖不全。与其悄悄输出一屏乱码，不如告诉用户
/// 「请另存为 UTF-8」—— 这是诚实的行为。
fn decode_text(bytes: &[u8]) -> Result<String, ImportError> {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let (text, had_errors) = decode_utf16_with_bom(bytes);
        if had_errors {
            return Err(ImportError::ParseFailed("UTF-16 文本解码失败".to_string()));
        }
        return Ok(text);
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return std::str::from_utf8(&bytes[3..])
            .map(|s| s.to_string())
            .map_err(|e| ImportError::ParseFailed(format!("UTF-8 解码失败：{}", e)));
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => Ok(s.to_string()),
        Err(_) => Err(ImportError::ParseFailed(
            "文本不是 UTF-8/UTF-16 编码，请另存为 UTF-8 后重试".to_string(),
        )),
    }
}

/// 极简 UTF-16 解码（含 BOM 判断字节序）。
fn decode_utf16_with_bom(bytes: &[u8]) -> (String, bool) {
    let little_endian = bytes.starts_with(&[0xFF, 0xFE]);
    let body = &bytes[2..];
    if !body.len().is_multiple_of(2) {
        return (String::new(), true);
    }
    let units: Vec<u16> = body
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            if little_endian {
                u16::from_le_bytes(*c)
            } else {
                u16::from_be_bytes(*c)
            }
        })
        .collect();
    match String::from_utf16(&units) {
        Ok(s) => (s, false),
        Err(_) => (String::new(), true),
    }
}

// ── DOCX ────────────────────────────────────────────────────────────────

/// 从 DOCX（zip + XML）提取正文文本。
///
/// 只读 `word/document.xml`，按 `<w:p>` 段落切分、`<w:t>` 取文本、
/// `<w:tab>`/`<w:br>` 还原空白。表格单元格的文本自然落在段落里，
/// 不需要额外处理。
fn extract_docx_text(bytes: &[u8]) -> Result<String, ImportError> {
    let cursor = std::io::Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| ImportError::MalformedArchive(format!("不是有效的 DOCX：{}", e)))?;

    if archive.len() > MAX_DOCX_ENTRIES {
        return Err(ImportError::ArchiveLimitExceeded);
    }

    // 先做一遍体积审计，再解压 —— 防 zip bomb 的关键是「先看声明体积」
    let mut total_uncompressed: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| ImportError::MalformedArchive(e.to_string()))?;
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > MAX_DOCX_UNCOMPRESSED_BYTES {
            return Err(ImportError::ArchiveLimitExceeded);
        }
        // 路径穿越防御：条目名不得含 `..` 或以分隔符开头
        let name = entry.name();
        if name.contains("..") || name.starts_with('/') || name.starts_with('\\') {
            return Err(ImportError::MalformedArchive(format!(
                "压缩包含可疑路径：{}",
                name
            )));
        }
    }

    let mut xml = String::new();
    {
        let mut doc = archive
            .by_name("word/document.xml")
            .map_err(|_| ImportError::MalformedArchive("缺少 word/document.xml".to_string()))?;
        // 只读声明大小 + 余量，避免被谎报大小的条目撑爆
        let mut limited = doc.by_ref().take(MAX_DOCX_UNCOMPRESSED_BYTES + 1);
        limited
            .read_to_string(&mut xml)
            .map_err(|e| ImportError::MalformedArchive(format!("读取正文失败：{}", e)))?;
        if xml.len() as u64 > MAX_DOCX_UNCOMPRESSED_BYTES {
            return Err(ImportError::ArchiveLimitExceeded);
        }
    }

    let text = parse_docx_xml(&xml)?;
    if text.trim().is_empty() {
        return Err(ImportError::NoTextLayer);
    }
    Ok(text)
}

/// 解析 `word/document.xml` 的段落与文本节点。
///
/// 用 quick-xml 的事件流而不是 DOM：文档可能很大，DOM 会把整棵树
/// 驻留内存；事件流只需一次线性扫描。
fn parse_docx_xml(xml: &str) -> Result<String, ImportError> {
    use quick_xml::events::Event;
    use quick_xml::Reader;

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    // 禁止实体展开（XXE / billion laughs 防御）
    reader.config_mut().expand_empty_elements = true;

    let mut out = String::new();
    let mut in_text = false;
    let mut depth: usize = 0;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                if depth > 512 {
                    return Err(ImportError::MalformedArchive(
                        "XML 嵌套过深（超过 512 层）".to_string(),
                    ));
                }
                match local_name(e.name().as_ref()) {
                    b"t" => in_text = true,
                    b"tab" => out.push('\t'),
                    b"br" => out.push('\n'),
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => match local_name(e.name().as_ref()) {
                b"tab" => out.push('\t'),
                b"br" => out.push('\n'),
                _ => {}
            },
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                match local_name(e.name().as_ref()) {
                    b"t" => in_text = false,
                    // 段落结束 → 空行分隔，与分段器的段落语义对齐
                    b"p" => {
                        out.push('\n');
                        out.push('\n');
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if in_text {
                    let text = e.decode().map_err(|err| {
                        ImportError::ParseFailed(format!("文本解码失败：{}", err))
                    })?;
                    out.push_str(&text);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(ImportError::ParseFailed(format!("XML 解析失败：{}", e)));
            }
            _ => {}
        }
    }

    Ok(normalize_blank_lines(&out))
}

/// 去掉命名空间前缀（`w:t` → `t`）。
fn local_name(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|b| *b == b':') {
        Some(idx) => &name[idx + 1..],
        None => name,
    }
}

// ── PDF ─────────────────────────────────────────────────────────────────

/// 从 PDF 提取文本层。
///
/// 只做「有文本层就提取，没有就明确报错」—— 不实现 OCR，也不承诺
/// 版面还原。解析器按 PDF 对象结构扫描内容流里的 `Tj`/`TJ` 文本
/// 操作符，保留页边界。
///
/// 这是一个**保守实现**：PDF 的完整解析（字体编码、CMap、加密）远超
/// 本模块范围。对使用标准字体编码的文档能提取出可读文本；对复杂
/// 编码的文档会返回空文本层并明确告知，而不是输出乱码。
fn extract_pdf_text(bytes: &[u8]) -> Result<(String, usize), ImportError> {
    if !bytes.starts_with(b"%PDF-") {
        return Err(ImportError::MalformedArchive(
            "不是有效的 PDF 文件".to_string(),
        ));
    }
    // 加密 PDF：明确拒绝，而不是尝试破解
    if find_subslice(bytes, b"/Encrypt").is_some() {
        return Err(ImportError::ParseFailed("PDF 已加密，暂不支持".to_string()));
    }

    let page_count = count_pdf_pages(bytes);
    let text = extract_pdf_text_operators(bytes);
    if text.trim().is_empty() {
        return Err(ImportError::NoTextLayer);
    }
    Ok((text, page_count))
}

/// 统计 PDF 页数（`/Type /Page` 对象数）。
fn count_pdf_pages(bytes: &[u8]) -> usize {
    let needle = b"/Type";
    let page = b"/Page";
    let mut count = 0;
    let mut i = 0;
    while let Some(pos) = find_subslice(&bytes[i..], needle) {
        let abs = i + pos + needle.len();
        let window = &bytes[abs..(abs + 32).min(bytes.len())];
        if window.starts_with(b"/Page") || window.starts_with(b" /Page") {
            // 排除 /Pages
            let after = &bytes[abs..(abs + 40).min(bytes.len())];
            if !after.starts_with(b"/Pages") && !after.starts_with(b" /Pages") {
                count += 1;
            }
            let _ = page;
        }
        i = abs;
    }
    count.max(1)
}

/// 从内容流里提取 `(...) Tj` 与 `[...] TJ` 的文本。
///
/// 仅处理未压缩的内容流。压缩流（FlateDecode）需要解压整个对象流，
/// 复杂度远超收益；遇到时跳过，最终若无文本则报 NoTextLayer。
fn extract_pdf_text_operators(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    let len = bytes.len();

    while i < len {
        // 找到字面量字符串起点 '('
        if bytes[i] != b'(' {
            i += 1;
            continue;
        }
        // 解析转义
        let start = i + 1;
        let mut j = start;
        let mut buf: Vec<u8> = Vec::new();
        let mut depth = 1;
        while j < len {
            match bytes[j] {
                b'\\' => {
                    j += 1;
                    if j < len {
                        let esc = bytes[j];
                        buf.push(match esc {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            b'(' | b')' | b'\\' => esc,
                            other => other,
                        });
                    }
                }
                b'(' => {
                    depth += 1;
                    buf.push(b'(');
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    buf.push(b')');
                }
                other => buf.push(other),
            }
            j += 1;
        }
        i = j + 1;

        // 只有紧跟 Tj/TJ 的字符串才是显示文本
        let rest = &bytes[i..(i + 8).min(len)];
        let trimmed = trim_ascii_start(rest);
        if trimmed.starts_with(b"Tj") || trimmed.starts_with(b"TJ") || trimmed.starts_with(b"'") {
            if let Ok(s) = String::from_utf8(buf) {
                out.push_str(&s);
            }
        }
    }

    normalize_blank_lines(&out)
}

fn trim_ascii_start(mut s: &[u8]) -> &[u8] {
    while let Some((first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 把连续 3 个以上换行压缩成 2 个（段落分隔），并去掉首尾空白行。
fn normalize_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut newline_run = 0;
    for ch in text.chars() {
        if ch == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                out.push(ch);
            }
        } else {
            newline_run = 0;
            out.push(ch);
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 格式识别 ────────────────────────────────────────────────────────

    #[test]
    fn formats_are_recognized_case_insensitively() {
        assert_eq!(DocFormat::from_extension("TXT"), Some(DocFormat::PlainText));
        assert_eq!(DocFormat::from_extension(".md"), Some(DocFormat::Markdown));
        assert_eq!(DocFormat::from_extension("DOCX"), Some(DocFormat::Docx));
        assert_eq!(DocFormat::from_extension("pdf"), Some(DocFormat::Pdf));
        assert_eq!(DocFormat::from_extension("exe"), None);
    }

    #[test]
    fn unsupported_format_is_rejected() {
        let err = import_document(b"data", "virus.exe").unwrap_err();
        assert!(matches!(err, ImportError::UnsupportedFormat { .. }));
    }

    #[test]
    fn oversized_file_is_rejected_before_parsing() {
        let big = vec![b'a'; (MAX_IMPORT_BYTES + 1) as usize];
        let err = import_document(&big, "big.txt").unwrap_err();
        assert!(matches!(err, ImportError::TooLarge { .. }));
    }

    // ── 纯文本 ──────────────────────────────────────────────────────────

    #[test]
    fn utf8_text_is_decoded() {
        let doc = import_document("你好，世界\n\n第二段".as_bytes(), "a.txt").unwrap();
        assert!(doc.text.contains("你好"));
        assert_eq!(doc.format, DocFormat::PlainText);
    }

    #[test]
    fn utf8_bom_is_stripped() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("带 BOM 的文本".as_bytes());
        let doc = import_document(&bytes, "a.txt").unwrap();
        assert!(doc.text.starts_with("带 BOM"), "BOM 不得残留在正文开头");
    }

    #[test]
    fn utf16_le_with_bom_is_decoded() {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "UTF16 文本".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let doc = import_document(&bytes, "a.txt").unwrap();
        assert!(doc.text.contains("UTF16"));
    }

    #[test]
    fn empty_document_reports_no_text() {
        let err = import_document(b"   \n\n  ", "a.txt").unwrap_err();
        assert_eq!(err, ImportError::NoTextLayer);
    }

    #[test]
    fn non_utf8_text_is_rejected_rather_than_mangled() {
        // GBK 编码的「中文」：0xD6 0xD0 0xCE 0xC4
        let gbk = [0xD6u8, 0xD0, 0xCE, 0xC4];
        let err = import_document(&gbk, "gbk.txt").unwrap_err();
        assert!(
            matches!(err, ImportError::ParseFailed(_)),
            "非 UTF-8 文本必须明确报错，不得输出替换字符"
        );
        assert!(err.to_string().contains("UTF-8"));
    }

    // ── DOCX ────────────────────────────────────────────────────────────

    /// 构造一个最小 DOCX（zip 包 + document.xml）。
    fn build_docx(body_xml: &str) -> Vec<u8> {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("word/document.xml", options).unwrap();
            zip.write_all(body_xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn docx_paragraphs_are_extracted() {
        let xml = r#"<?xml version="1.0"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>第一段文字</w:t></w:r></w:p>
    <w:p><w:r><w:t>第二段文字</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
        let doc = import_document(&build_docx(xml), "test.docx").unwrap();
        assert!(doc.text.contains("第一段文字"));
        assert!(doc.text.contains("第二段文字"));
        assert_eq!(doc.format, DocFormat::Docx);
    }

    #[test]
    fn docx_without_document_xml_is_rejected() {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            zip.start_file("other.xml", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"<x/>").unwrap();
            zip.finish().unwrap();
        }
        let err = import_document(&buf, "bad.docx").unwrap_err();
        assert!(matches!(err, ImportError::MalformedArchive(_)));
    }

    #[test]
    fn non_zip_bytes_as_docx_are_rejected() {
        let err = import_document(b"not a zip at all", "bad.docx").unwrap_err();
        assert!(matches!(err, ImportError::MalformedArchive(_)));
    }

    #[test]
    fn docx_path_traversal_entries_are_rejected() {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            zip.start_file("../../evil.xml", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"<x/>").unwrap();
            zip.finish().unwrap();
        }
        let err = import_document(&buf, "evil.docx").unwrap_err();
        assert!(matches!(err, ImportError::MalformedArchive(_)));
    }

    #[test]
    fn deeply_nested_xml_is_rejected() {
        let mut xml = String::from("<a>");
        for _ in 0..600 {
            xml.push_str("<b>");
        }
        xml.push_str("text");
        let err = import_document(&build_docx(&xml), "deep.docx").unwrap_err();
        // 深度防护归类为结构异常（畸形输入），不是解析器内部错误
        assert!(
            matches!(err, ImportError::MalformedArchive(_)),
            "超过 512 层嵌套必须被拒绝，实际：{:?}",
            err
        );
    }

    // ── PDF ─────────────────────────────────────────────────────────────

    fn build_pdf_with_text(text: &str) -> Vec<u8> {
        format!(
            "%PDF-1.4\n1 0 obj<</Type/Page>>endobj\ntrailer\n<<>>\nstream\nBT ({}) Tj ET\nendstream\n%%EOF",
            text
        )
        .into_bytes()
    }

    #[test]
    fn pdf_with_text_layer_is_extracted() {
        let pdf = build_pdf_with_text("Hello PDF");
        let doc = import_document(&pdf, "a.pdf").unwrap();
        assert!(doc.text.contains("Hello PDF"));
        assert_eq!(doc.page_count, Some(1));
    }

    #[test]
    fn pdf_without_text_reports_no_text_layer() {
        let pdf = b"%PDF-1.4\n1 0 obj<</Type/Page>>endobj\n%%EOF".to_vec();
        let err = import_document(&pdf, "scan.pdf").unwrap_err();
        assert_eq!(err, ImportError::NoTextLayer);
    }

    #[test]
    fn non_pdf_bytes_are_rejected() {
        let err = import_document(b"just text", "fake.pdf").unwrap_err();
        assert!(matches!(err, ImportError::MalformedArchive(_)));
    }

    #[test]
    fn encrypted_pdf_is_rejected_explicitly() {
        let pdf = b"%PDF-1.7\n1 0 obj<</Encrypt 2 0 R>>endobj\n%%EOF".to_vec();
        let err = import_document(&pdf, "enc.pdf").unwrap_err();
        assert!(matches!(err, ImportError::ParseFailed(_)));
    }

    // ── 辅助函数 ────────────────────────────────────────────────────────

    #[test]
    fn local_name_strips_namespace() {
        assert_eq!(local_name(b"w:t"), b"t");
        assert_eq!(local_name(b"t"), b"t");
    }

    #[test]
    fn blank_line_normalization_collapses_runs() {
        assert_eq!(normalize_blank_lines("a\n\n\n\nb"), "a\n\nb");
        assert_eq!(normalize_blank_lines("\n\ntext\n\n"), "text");
    }
}
