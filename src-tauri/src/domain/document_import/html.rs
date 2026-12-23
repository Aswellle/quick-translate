// src-tauri/src/domain/document_import/html.rs
// HTML / XHTML 纯文本提取。
//
// 不引入完整 DOM 解析器：手写一个线性状态机，只关心可见文本与块级边界。
// 脚本、样式、head、SVG 等非正文元素整段跳过；实体、注释、CDATA 都按
// 文本语义处理。这样既不需要新增依赖，也不会因恶意嵌套递归爆栈。

use std::borrow::Cow;

use super::{decode_text, normalize_blank_lines, ImportError};

/// 从 HTML 字节提取纯文本（先按声明/编码解码）。
pub(super) fn extract_html_bytes(bytes: &[u8]) -> Result<String, ImportError> {
    let html = decode_html_bytes(bytes)?;
    let text = extract_html_text(&html);
    if text.trim().is_empty() {
        return Err(ImportError::NoTextLayer);
    }
    Ok(text)
}

/// HTML 字节解码：BOM / UTF-8 优先；否则按 `<meta charset>` 声明用
/// encoding_rs 解码（覆盖 GBK/GB18030、Big5、Shift_JIS 等常见中文页面）。
pub(super) fn decode_html_bytes(bytes: &[u8]) -> Result<String, ImportError> {
    if bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
        || bytes.starts_with(&[0xEF, 0xBB, 0xBF])
    {
        return decode_text(bytes);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(text.to_string());
    }
    if let Some(label) = sniff_html_charset(bytes) {
        if let Some(encoding) = encoding_rs::Encoding::for_label(label.as_bytes()) {
            let (text, _, had_errors) = encoding.decode(bytes);
            if had_errors {
                return Err(ImportError::ParseFailed(
                    "HTML 文本按声明的编码解码失败，请另存为 UTF-8 后重试".to_string(),
                ));
            }
            return Ok(text.into_owned());
        }
    }
    Err(ImportError::ParseFailed(
        "HTML 文本不是 UTF-8 编码，且未找到可识别的 charset 声明；请另存为 UTF-8 后重试"
            .to_string(),
    ))
}

/// 从文件前 4 KB 的 `<meta charset="...">` / `content="...; charset=..."` 中取编码名。
fn sniff_html_charset(bytes: &[u8]) -> Option<String> {
    let head_len = bytes.len().min(4096);
    let head = String::from_utf8_lossy(&bytes[..head_len]).to_ascii_lowercase();
    let bytes = head.as_bytes();
    let mut search = 0;
    while let Some(rel) = head[search..].find("charset") {
        let mut i = search + rel + "charset".len();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let quote = match bytes.get(i) {
                Some(b'"') => Some(b'"'),
                Some(b'\'') => Some(b'\''),
                _ => None,
            };
            if quote.is_some() {
                i += 1;
            }
            let start = i;
            while i < bytes.len() {
                let b = bytes[i];
                if let Some(q) = quote {
                    if b == q {
                        break;
                    }
                } else if b.is_ascii_whitespace() || matches!(b, b';' | b'>' | b'/' | b'"' | b'\'')
                {
                    break;
                }
                i += 1;
            }
            if i > start {
                return Some(head[start..i].to_string());
            }
        }
        search += rel + "charset".len();
    }
    None
}

/// 把 HTML 字符串压成按块分隔的纯文本。
pub(super) fn extract_html_text(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out = String::new();
    let mut pos = 0usize;
    // 跳过中的非正文元素（脚本/样式走原始文本快进，其余按同名嵌套计数）
    let mut skip_tag: Option<String> = None;
    let mut skip_nesting = 0usize;
    let mut pre_depth = 0usize;

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            if bytes[pos..].starts_with(b"<!--") {
                pos = find_bytes(bytes, pos + 4, b"-->")
                    .map(|idx| idx + 3)
                    .unwrap_or(bytes.len());
                continue;
            }
            if bytes[pos..].starts_with(b"<![CDATA[") {
                if let Some(end) = find_bytes(bytes, pos + 9, b"]]>") {
                    if skip_tag.is_none() {
                        push_text(&mut out, &html[pos + 9..end], pre_depth > 0);
                    }
                    pos = end + 3;
                } else {
                    pos = bytes.len();
                }
                continue;
            }
            if bytes[pos..].starts_with(b"<!") || bytes[pos..].starts_with(b"<?") {
                pos = find_tag_end(bytes, pos + 2)
                    .map(|end| end + 1)
                    .unwrap_or(bytes.len());
                continue;
            }

            let tag_start = pos + 1;
            let closing = bytes.get(tag_start) == Some(&b'/');
            let name_start = if closing { tag_start + 1 } else { tag_start };
            if !bytes
                .get(name_start)
                .is_some_and(|b| b.is_ascii_alphabetic())
            {
                if skip_tag.is_none() {
                    push_text(&mut out, "<", pre_depth > 0);
                }
                pos += 1;
                continue;
            }
            let Some(tag_end) = find_tag_end(bytes, name_start) else {
                if skip_tag.is_none() {
                    push_text(&mut out, &html[pos..], pre_depth > 0);
                }
                break;
            };
            let inner = &html[name_start..tag_end];
            let self_closing = inner.trim_end().ends_with('/');
            let name = parse_tag_name(inner);
            let lower = name.to_ascii_lowercase();
            let after = tag_end + 1;

            if let Some(skip) = skip_tag.clone() {
                // HTML 允许省略 </head>：遇到 <body> 视为 head 结束并继续处理 body
                if skip == "head" && !closing && lower == "body" {
                    skip_tag = None;
                    skip_nesting = 0;
                } else {
                    if closing {
                        if lower == skip {
                            skip_nesting = skip_nesting.saturating_sub(1);
                            if skip_nesting == 0 {
                                skip_tag = None;
                            }
                        }
                    } else if !self_closing && !is_void(&lower) {
                        if lower == skip {
                            skip_nesting += 1;
                        } else if is_raw_text_tag(&lower) {
                            pos = find_raw_close(bytes, after, &lower).unwrap_or(bytes.len());
                            continue;
                        }
                    }
                    pos = after;
                    continue;
                }
            }

            if closing {
                if lower == "pre" {
                    pre_depth = pre_depth.saturating_sub(1);
                }
                if is_block_tag(&lower) {
                    push_paragraph_break(&mut out);
                }
                pos = after;
                continue;
            }

            // 起始标签
            if !self_closing && is_skipped_tag(&lower) {
                if is_void(&lower) {
                    pos = after;
                    continue;
                }
                if is_raw_text_tag(&lower) {
                    pos = find_raw_close(bytes, after, &lower).unwrap_or(bytes.len());
                    continue;
                }
                skip_tag = Some(lower);
                skip_nesting = 1;
                pos = after;
                continue;
            }
            if is_void(&lower) || self_closing {
                if lower == "br" {
                    push_line_break(&mut out);
                } else if is_block_tag(&lower) {
                    push_paragraph_break(&mut out);
                }
                pos = after;
                continue;
            }
            if has_hidden_attr(&inner[name.len()..]) {
                skip_tag = Some(lower);
                skip_nesting = 1;
                pos = after;
                continue;
            }
            if lower == "pre" {
                pre_depth += 1;
            }
            if is_block_tag(&lower) {
                push_paragraph_break(&mut out);
            }
            pos = after;
        } else {
            let next_lt = bytes[pos..]
                .iter()
                .position(|b| *b == b'<')
                .map(|offset| pos + offset)
                .unwrap_or(bytes.len());
            if skip_tag.is_none() {
                push_text(&mut out, &html[pos..next_lt], pre_depth > 0);
            }
            pos = next_lt;
        }
    }

    normalize_blank_lines(out.trim())
}

fn parse_tag_name(inner: &str) -> &str {
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':'))
    {
        i += 1;
    }
    &inner[..i]
}

fn is_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_raw_text_tag(name: &str) -> bool {
    matches!(name, "script" | "style")
}

fn is_skipped_tag(name: &str) -> bool {
    matches!(
        name,
        "script"
            | "style"
            | "noscript"
            | "template"
            | "head"
            | "title"
            | "svg"
            | "math"
            | "canvas"
            | "iframe"
            | "object"
            | "embed"
            | "audio"
            | "video"
    )
}

fn is_block_tag(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "body"
            | "caption"
            | "center"
            | "dd"
            | "details"
            | "dialog"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}

fn find_bytes(haystack: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || start >= haystack.len() || haystack.len() - start < needle.len() {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| start + offset)
}

fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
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
            return Some(i);
        }
        i += 1;
    }
    None
}

/// 跳过原始文本元素（script/style）到匹配的结束标签之后。
fn find_raw_close(bytes: &[u8], start: usize, tag: &str) -> Option<usize> {
    let needle = format!("</{}", tag);
    let needle = needle.as_bytes();
    let mut search = start;
    while let Some(pos) = find_ignore_ascii_case(bytes, search, needle) {
        let after = pos + needle.len();
        let boundary = bytes
            .get(after)
            .is_none_or(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'));
        if boundary {
            return Some(
                find_tag_end(bytes, after)
                    .map(|end| end + 1)
                    .unwrap_or(bytes.len()),
            );
        }
        search = pos + needle.len();
    }
    None
}

fn find_ignore_ascii_case(haystack: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || start >= haystack.len() || haystack.len() - start < needle.len() {
        return None;
    }
    haystack[start..]
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|offset| start + offset)
}

/// 检查起始标签属性里是否带 `hidden`（布尔属性或任意值都算隐藏）。
fn has_hidden_attr(attrs: &str) -> bool {
    let trimmed = attrs.trim_end();
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }
        let name = &trimmed[start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && matches!(bytes[i], b'"' | b'\'') {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
        }
        if name.eq_ignore_ascii_case("hidden") {
            return true;
        }
    }
    false
}

fn push_text(out: &mut String, text: &str, preserve_ws: bool) {
    let decoded = decode_entities(text);
    if preserve_ws {
        let mut chars = decoded.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' => {
                    if chars.peek() != Some(&'\n') {
                        out.push('\n');
                    }
                }
                _ => out.push(ch),
            }
        }
        return;
    }
    for ch in decoded.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !out.chars().last().is_some_and(char::is_whitespace) {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
}

fn push_line_break(out: &mut String) {
    while out.ends_with(' ') || out.ends_with('\t') || out.ends_with('\r') {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn push_paragraph_break(out: &mut String) {
    while out.ends_with(' ') || out.ends_with('\t') || out.ends_with('\r') {
        out.pop();
    }
    if out.is_empty() {
        return;
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.ends_with("\n\n") {
        out.push('\n');
    }
}

fn decode_entities(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text.as_bytes()[i] == b'&' {
            if let Some(semi_rel) = text[i + 1..].find(';') {
                if semi_rel > 0 && semi_rel <= 32 {
                    let candidate = &text[i + 1..i + 1 + semi_rel];
                    if let Some(decoded) = decode_entity(candidate) {
                        out.push_str(&decoded);
                        i += 1 + semi_rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

fn decode_entity(candidate: &str) -> Option<String> {
    if let Some(num) = candidate.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        if code == 0 {
            return None;
        }
        return char::from_u32(code).map(|ch| ch.to_string());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_blocks_and_inline_text_are_extracted() {
        let html = r#"<!doctype html>
<html><head><title>页面标题</title><style>.x{color:red}</style></head>
<body>
  <h1>主标题</h1>
  <p>第一段 <b>加粗</b> 文本 &amp; 实体</p>
  <ul><li>项目一</li><li>项目二</li></ul>
  <script>if (a < b) { document.write("<p>不应出现</p>"); }</script>
</body></html>"#;
        let text = extract_html_text(html);
        assert!(text.contains("主标题"));
        assert!(text.contains("第一段 加粗 文本 & 实体"));
        assert!(text.contains("项目一"));
        assert!(text.contains("项目二"));
        assert!(!text.contains("页面标题"));
        assert!(!text.contains("不应出现"));
        assert!(!text.contains("color:red"));
    }

    #[test]
    fn html_without_closing_head_still_reads_body() {
        let text =
            extract_html_text("<html><head><meta charset=utf-8><body><p>正文在这里</p></body>");
        assert!(text.contains("正文在这里"));
    }

    #[test]
    fn html_skips_hidden_elements_and_comments() {
        let html = r#"<div hidden>隐藏内容</div><!-- 注释内容 --><p>可见内容<br>第二行</p>"#;
        let text = extract_html_text(html);
        assert!(!text.contains("隐藏内容"));
        assert!(!text.contains("注释内容"));
        assert!(text.contains("可见内容"));
        assert!(text.contains("第二行"));
    }

    #[test]
    fn html_numeric_entities_are_decoded() {
        let text = extract_html_text("<p>&#20320;&#x597d; &mdash; &nbsp;ok</p>");
        assert!(text.contains("你好"));
        assert!(text.contains("—"));
    }

    #[test]
    fn gbk_html_with_charset_meta_is_decoded() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"<html><head><meta charset=\"gbk\"></head><body><p>");
        bytes.extend_from_slice(&[0xD6, 0xD0, 0xCE, 0xC4]);
        bytes.extend_from_slice(b"</p></body></html>");
        let doc = super::super::import_document(&bytes, "page.html").unwrap();
        assert!(doc.text.contains("中文"));
        assert_eq!(doc.format, super::super::DocFormat::Html);
        assert!(doc.format.is_lossy());
    }

    #[test]
    fn non_utf8_html_without_charset_is_rejected() {
        let bytes = vec![0xD6u8, 0xD0, 0xCE, 0xC4];
        let err = super::super::import_document(&bytes, "page.htm").unwrap_err();
        assert!(matches!(err, ImportError::ParseFailed(_)));
    }
}
