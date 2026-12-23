// HTML 适配器：手写精确字节偏移的线性标记扫描器。
// 只替换可见文本节点，标签、属性、URL、CSS、脚本、代码块、隐藏元素原样保留；
// 不解码/重建 DOM，避免序列化改变原有标记。

use crate::domain::document_import::DocFormat;

use super::patch::{apply_spans, single_line, split_ws, unit_id};
use super::text_encoding::{decode_text_preserve, encode_text_preserve};
use super::{
    base_capabilities, dedup_warnings, AdapterAnalysis, AdapterError, DocumentAdapter,
    DocumentManifest, DocumentWarning, ExportArtifact, ExportStats, PackagePartSummary, RawSpan,
    StructurePreservation, TextAnchor, TextRole, TextUnit,
};

pub(crate) static HTML_ADAPTER: HtmlAdapter = HtmlAdapter;

pub(crate) struct HtmlAdapter;

const SKIP_TAGS: &[&str] = &[
    "script", "style", "noscript", "template", "code", "pre", "kbd", "samp", "textarea", "input",
    "select", "option", "optgroup", "svg", "math", "iframe", "object", "embed", "canvas", "head",
    "title", "meta", "link", "base", "applet",
];

const RAW_TEXT_TAGS: &[&str] = &["script", "style", "textarea", "title"];

const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

struct HtmlFrame {
    name: String,
    skip: bool,
    role: Option<TextRole>,
}

#[derive(Default)]
struct HtmlAttrs {
    hidden: bool,
    aria_hidden: bool,
    style_hidden: bool,
    class_hidden: bool,
}

pub(super) struct Extraction {
    pub(super) units: Vec<TextUnit>,
    pub(super) warnings: Vec<DocumentWarning>,
}

fn tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn find_ci(haystack: &str, start: usize, needle: &str) -> Option<usize> {
    if start >= haystack.len() {
        return None;
    }
    haystack[start..]
        .to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase())
        .map(|i| start + i)
}

fn parse_tag_name(inner: &str) -> (String, usize) {
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' && bytes[i] != b'>'
    {
        i += 1;
    }
    (inner[start..i].to_ascii_lowercase(), i)
}

fn parse_attrs(inner: &str) -> HtmlAttrs {
    let mut attrs = HtmlAttrs::default();
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // 畸形属性中可能残留未配对的 `>`（例如引号内嵌套标签），
        // 必须像空白/斜杠一样跳过，否则下方 name 解析会零进度死循环。
        while i < bytes.len()
            && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/' || bytes[i] == b'>')
        {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = inner[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = inner[start..i].to_string();
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = inner[start..i].to_string();
            }
        }
        let lower = value.to_ascii_lowercase();
        match name.as_str() {
            "hidden" => attrs.hidden = true,
            "aria-hidden" => attrs.aria_hidden = lower.trim() == "true",
            "style" => {
                let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
                attrs.style_hidden =
                    compact.contains("display:none") || compact.contains("visibility:hidden");
            }
            "class" => {
                attrs.class_hidden = lower
                    .split_whitespace()
                    .any(|c| matches!(c, "hidden" | "invisible" | "sr-only"));
            }
            _ => {}
        }
    }
    attrs
}

fn is_hidden(attrs: &HtmlAttrs) -> bool {
    attrs.hidden || attrs.aria_hidden || attrs.style_hidden || attrs.class_hidden
}

fn role_for_tag(name: &str) -> Option<TextRole> {
    match name {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => Some(TextRole::Heading),
        "li" => Some(TextRole::ListItem),
        "blockquote" => Some(TextRole::Quote),
        "td" | "th" => Some(TextRole::TableCell),
        "a" => Some(TextRole::Link),
        "header" => Some(TextRole::Header),
        "footer" => Some(TextRole::Footer),
        "figcaption" | "caption" => Some(TextRole::Caption),
        _ => None,
    }
}

/// 解码常见 HTML 实体；未知实体保留字面形式，不吞内容。
pub(crate) fn decode_html_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        if text.as_bytes()[i] == b'&' {
            if let Some(rel) = text[i + 1..].find(';') {
                if rel > 0 && rel <= 32 {
                    let candidate = &text[i + 1..i + 1 + rel];
                    if let Some(decoded) = decode_one_entity(candidate) {
                        out.push_str(&decoded);
                        i += 1 + rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_one_entity(candidate: &str) -> Option<String> {
    if let Some(num) = candidate.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        if code == 0 {
            return Some("\u{FFFD}".to_string());
        }
        return char::from_u32(code).map(|c| c.to_string());
    }
    let lower = candidate.to_ascii_lowercase();
    let value = match lower.as_str() {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{00A0}",
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "thinsp" => "\u{2009}",
        "shy" => "",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "laquo" => "«",
        "raquo" => "»",
        "bull" => "•",
        "middot" => "·",
        "times" => "×",
        "divide" => "÷",
        "deg" => "°",
        "plusmn" => "±",
        "sect" => "§",
        "para" => "¶",
        "euro" => "€",
        "pound" => "£",
        "yen" => "¥",
        "cent" => "¢",
        "eacute" => "é",
        "egrave" => "è",
        "agrave" => "à",
        "ccedil" => "ç",
        "uuml" => "ü",
        "ouml" => "ö",
        "auml" => "ä",
        "szlig" => "ß",
        "ntilde" => "ñ",
        _ => return None,
    };
    Some(value.to_string())
}

pub(crate) fn escape_html_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

pub(super) fn extract_with_part(
    source: &str,
    part: &str,
    id_prefix: &str,
) -> Result<Extraction, AdapterError> {
    let bytes = source.as_bytes();
    let mut units = Vec::new();
    let mut skipped_hidden = 0usize;
    let mut skipped_code = 0usize;
    let mut stack: Vec<HtmlFrame> = Vec::new();
    let mut pos = 0usize;
    let mut events = 0usize;

    while pos < bytes.len() {
        events += 1;
        if events > 2_000_000 {
            return Err(AdapterError::ParseFailed(
                "HTML 节点数量超出安全上限".to_string(),
            ));
        }
        if bytes[pos] == b'<' {
            if source[pos..].starts_with("<!--") {
                pos = source[pos + 4..]
                    .find("-->")
                    .map(|i| pos + 4 + i + 3)
                    .unwrap_or(bytes.len());
                continue;
            }
            if source[pos..].starts_with("<![CDATA[") {
                pos = source[pos + 9..]
                    .find("]]>")
                    .map(|i| pos + 9 + i + 3)
                    .unwrap_or(bytes.len());
                continue;
            }
            if source[pos..].starts_with("<?") {
                pos = source[pos + 2..]
                    .find("?>")
                    .map(|i| pos + 2 + i + 2)
                    .unwrap_or(bytes.len());
                continue;
            }
            if source[pos..].starts_with("<!") {
                pos = tag_end(bytes, pos + 2).unwrap_or(bytes.len());
                continue;
            }
            if source[pos..].starts_with("</") {
                let end = tag_end(bytes, pos + 2).unwrap_or(bytes.len());
                // 截断在文件末尾的 `</`（end == pos + 2）没有标签体，
                // 不能让 end - 1 落到起点之前。
                let inner_end = end.saturating_sub(1).min(source.len());
                let inner = if inner_end > pos + 2 {
                    &source[pos + 2..inner_end]
                } else {
                    ""
                };
                let (name, _) = parse_tag_name(inner);
                if let Some(idx) = stack.iter().rposition(|f| f.name == name) {
                    stack.truncate(idx);
                }
                pos = end;
                continue;
            }
            let Some(end) = tag_end(bytes, pos + 1) else {
                // 不完整标签：剩余内容作为普通文本处理（若未处于跳过上下文）。
                break;
            };
            let inner = &source[pos + 1..end - 1];
            let (name, name_end) = parse_tag_name(inner);
            if name.is_empty() {
                pos = end;
                continue;
            }
            let self_closing = inner.trim_end().ends_with('/');
            let attrs = parse_attrs(&inner[name_end..]);
            let parent_skip = stack.last().map(|f| f.skip).unwrap_or(false);
            let code_tag = matches!(name.as_str(), "code" | "pre" | "kbd" | "samp");
            let skip_here = SKIP_TAGS.contains(&name.as_str()) || is_hidden(&attrs);
            let skip = parent_skip || skip_here;
            if skip_here && !parent_skip {
                if code_tag {
                    skipped_code += 1;
                } else {
                    skipped_hidden += 1;
                }
            }
            if !self_closing && !VOID_TAGS.contains(&name.as_str()) {
                stack.push(HtmlFrame {
                    name: name.clone(),
                    skip,
                    role: role_for_tag(&name),
                });
                if stack.len() > 512 {
                    return Err(AdapterError::ParseFailed(
                        "HTML 嵌套过深（超过 512 层）".to_string(),
                    ));
                }
            }
            pos = end;
            if !self_closing && RAW_TEXT_TAGS.contains(&name.as_str()) {
                let close_needle = format!("</{}", name);
                if let Some(close_rel) = find_ci(source, pos, &close_needle) {
                    if let Some(close_end) = tag_end(bytes, close_rel + close_needle.len()) {
                        pos = close_end;
                    } else {
                        pos = bytes.len();
                    }
                } else {
                    pos = bytes.len();
                }
                if let Some(idx) = stack.iter().rposition(|f| f.name == name) {
                    stack.truncate(idx);
                }
            }
            continue;
        }
        let end = source[pos..]
            .find('<')
            .map(|i| pos + i)
            .unwrap_or(source.len());
        if end > pos {
            let skip = stack.last().map(|f| f.skip).unwrap_or(false);
            if !skip {
                let raw = &source[pos..end];
                let decoded = decode_html_entities(raw);
                let trimmed = split_ws(&decoded);
                if !trimmed.text.is_empty() {
                    let role = stack
                        .iter()
                        .rev()
                        .find_map(|f| f.role.clone())
                        .unwrap_or(TextRole::Body);
                    let id = unit_id(id_prefix, part, units.len());
                    let anchor = TextAnchor::TextSpans {
                        part: part.to_string(),
                        spans: vec![RawSpan {
                            start: pos,
                            end,
                            raw: raw.to_string(),
                        }],
                    };
                    units.push(TextUnit::new(
                        id,
                        units.len(),
                        role,
                        part,
                        trimmed.text,
                        trimmed.leading,
                        trimmed.trailing,
                        anchor,
                    ));
                }
            }
        }
        pos = end;
    }

    let mut warnings = Vec::new();
    if skipped_hidden > 0 {
        warnings.push(DocumentWarning::new(
            "html_hidden_preserved",
            "脚本、样式、隐藏元素与表单控件等保持原样，不参与翻译",
        ));
    }
    if skipped_code > 0 {
        warnings.push(DocumentWarning::new(
            "html_code_preserved",
            "代码块与预格式化文本保持原样，不参与翻译",
        ));
    }
    Ok(Extraction { units, warnings })
}

fn extract(source: &str) -> Result<Extraction, AdapterError> {
    extract_with_part(source, "", "html")
}

impl DocumentAdapter for HtmlAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Html
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        let (decoded, encoding) = decode_text_preserve(source)?;
        let extracted = extract(&decoded)?;
        let mut caps = base_capabilities(
            "html",
            DocFormat::Html,
            StructurePreservation::Full,
            true,
            true,
            "html",
            "text/html",
        );
        caps.notes.push(format!("源编码：{}", encoding.label()));
        Ok(AdapterAnalysis {
            capabilities: caps,
            parts: vec![PackagePartSummary {
                path: String::new(),
                size: source.len() as u64,
                role: "html".to_string(),
            }],
            warnings: dedup_warnings(extracted.warnings),
            units: extracted.units,
        })
    }

    fn rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        units: &[TextUnit],
        translations: &[Option<String>],
    ) -> Result<ExportArtifact, AdapterError> {
        let (decoded, encoding) = decode_text_preserve(source)?;
        let mut spans = Vec::new();
        let mut replacements = Vec::new();
        for (unit, translation) in units.iter().zip(translations.iter()) {
            let Some(translated) = translation else {
                continue;
            };
            let TextAnchor::TextSpans {
                part,
                spans: unit_spans,
            } = &unit.anchor
            else {
                return Err(AdapterError::InvalidAnchor("HTML 锚点类型错误".to_string()));
            };
            if !part.is_empty() || unit_spans.len() != 1 {
                return Err(AdapterError::InvalidAnchor("HTML 锚点格式错误".to_string()));
            }
            let escaped = escape_html_text(&single_line(translated));
            replacements.push(format!(
                "{}{}{}",
                unit.leading_ws, escaped, unit.trailing_ws
            ));
            spans.push(unit_spans[0].clone());
        }
        let patched = if spans.is_empty() {
            decoded
        } else {
            apply_spans(&decoded, &spans, &replacements, "html")?
        };
        let bytes = encode_text_preserve(&patched, encoding)?;
        let mut warnings = manifest.warnings.clone();
        if let Ok(extracted) = extract(&patched) {
            if extracted.units.is_empty() {
                warnings.push(DocumentWarning::new(
                    "html_no_visible_text",
                    "导出文档中没有可见翻译文本，请检查原文是否位于隐藏或代码元素中",
                ));
            }
        }
        Ok(ExportArtifact {
            extension: manifest.export_extension.clone(),
            mime_type: manifest.mime_type.clone(),
            bytes,
            structure_preservation: StructurePreservation::Full,
            warnings,
            stats: ExportStats {
                total_units: units.len(),
                translated_units: 0,
                retained_units: 0,
                failed_units: 0,
                bytes: 0,
            },
        })
    }

    fn validate_rebuild(
        &self,
        source: &[u8],
        _manifest: &DocumentManifest,
        rebuilt: &[u8],
    ) -> Result<(), AdapterError> {
        let (_, orig_enc) = decode_text_preserve(source)?;
        let (text, new_enc) = decode_text_preserve(rebuilt)?;
        if orig_enc.label() != new_enc.label() {
            return Err(AdapterError::ExportFailed(
                "HTML 导出编码与源文件不一致".to_string(),
            ));
        }
        let _ = extract(&text)?;
        Ok(())
    }

    fn export_extension(&self, source_name: &str) -> Option<String> {
        let ext = super::extension_of(source_name);
        if ext.is_empty() {
            Some("html".to_string())
        } else {
            Some(ext)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::domain::document_adapter::{StructuredDocument, UnitResult};

    #[test]
    fn html_preserves_markup_and_skips_scripts_code_hidden() {
        let src = r#"<!doctype html><html><head><title>Ignore title</title><style>.a{color:red}</style></head><body><h1>Title &amp; more</h1><p class="x">Hello <b>bold</b> <code>keep()</code></p><div hidden>secret</div><p style="display: none">hidden2</p><script>document.write("<p>bad</p>")</script><img src="a.png" alt="pic"></body></html>"#;
        let doc = StructuredDocument::analyze(src.as_bytes(), "page.html").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Title & more"));
        assert!(texts.contains(&"Hello"));
        assert!(texts.contains(&"bold"));
        assert!(!texts.iter().any(|t| t.contains("Ignore")));
        assert!(!texts.iter().any(|t| t.contains("keep")));
        assert!(!texts.iter().any(|t| t.contains("secret")));
        assert!(!texts.iter().any(|t| t.contains("bad")));
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译{}", u.source_text)))
            .collect();
        let out = String::from_utf8(doc.rebuild(&results).unwrap().bytes).unwrap();
        assert!(out.contains("<h1>译Title &amp; more</h1>"));
        assert!(out.contains("<code>keep()</code>"));
        assert!(out.contains("document.write(\"<p>bad</p>\")"));
        assert!(out.contains("<div hidden>secret</div>"));
        assert!(out.contains("alt=\"pic\""));
    }

    #[test]
    fn html_escape_prevents_script_injection() {
        let doc = StructuredDocument::analyze(b"<p>hi</p>", "x.html").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], "<script>alert(1)</script>")];
        let out = String::from_utf8(doc.rebuild(&results).unwrap().bytes).unwrap();
        assert!(out.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(!out.contains("<script>"));
    }

    #[test]
    fn html_malformed_attr_quotes_do_not_loop_forever() {
        // 引号状态错位时 tag 内部可以残留 `>`；属性扫描必须保持前进。
        let src = "<img src=\"pic.png\" alt=\"Image nner::after{content:\"CSS not translated\"}</style>\r\n<script>wialt stays\">tail</body>";
        let result = StructuredDocument::analyze(src.as_bytes(), "malformed.html");
        assert!(result.is_ok());
    }

    #[test]
    fn html_truncated_closing_tag_at_eof_is_safe() {
        let result = StructuredDocument::analyze(b"<p>ok</p></", "truncated.html");
        assert!(result.is_ok());
        let result = StructuredDocument::analyze(b"</", "only-close.html");
        assert!(result.is_err());
    }
}
