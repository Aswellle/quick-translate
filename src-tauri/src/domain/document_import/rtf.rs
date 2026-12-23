// src-tauri/src/domain/document_import/rtf.rs
// RTF 纯文本提取。
//
// RTF 是分组 + 控制字的文本格式。这里只关心正文：跳过 fonttbl/colortbl/
// stylesheet/info/pict 等目的地组，还原 \par/\line/\tab/\uN/\'hh，
// 其余格式控制字一律忽略。旧式编码按文档自己的 \ansicpg 声明解码，
// 不靠猜。

use super::{normalize_blank_lines, ImportError};

pub(super) fn extract_rtf_text(bytes: &[u8]) -> Result<String, ImportError> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if !starts_with_rtf(bytes) {
        return Err(ImportError::MalformedArchive(
            "不是有效的 RTF 文件".to_string(),
        ));
    }
    let text = parse_rtf(bytes)?;
    if text.trim().is_empty() {
        return Err(ImportError::NoTextLayer);
    }
    Ok(text)
}

fn starts_with_rtf(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    bytes[i..].starts_with(b"{\\rtf")
}

#[derive(Clone, Copy)]
struct RtfGroup {
    skip: bool,
    /// `\ucN`：`\uN` 之后需要跳过的回退字符数（默认 1）。
    uc: usize,
}

/// 已知的非正文目的地组：进入后整组忽略。
fn is_destination(word: &[u8]) -> bool {
    matches!(
        word,
        b"fonttbl"
            | b"colortbl"
            | b"stylesheet"
            | b"info"
            | b"pict"
            | b"object"
            | b"header"
            | b"headerl"
            | b"headerr"
            | b"headerf"
            | b"footer"
            | b"footerl"
            | b"footerr"
            | b"footerf"
            | b"listtable"
            | b"listoverridetable"
            | b"listtext"
            | b"pntext"
            | b"revtbl"
            | b"rsidtbl"
            | b"generator"
            | b"themedata"
            | b"colorschememapping"
            | b"datastore"
            | b"latentstyles"
            | b"mmathPr"
            | b"filetbl"
            | b"xmlnstbl"
            | b"pgdsctbl"
            | b"shppict"
            | b"nonshppict"
            | b"fldinst"
            | b"annotation"
    )
}

fn parse_rtf(bytes: &[u8]) -> Result<String, ImportError> {
    let mut out = String::new();
    let mut byte_buf: Vec<u8> = Vec::new();
    let mut stack: Vec<RtfGroup> = vec![RtfGroup { skip: false, uc: 1 }];
    let mut codepage: u16 = 1252;
    let mut fallback_skip: usize = 0;
    let mut pending_high: Option<u16> = None;
    let mut depth: usize = 0;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        let current_skip = stack.last().is_none_or(|group| group.skip);

        match b {
            b'{' => {
                flush_bytes(&mut byte_buf, codepage, &mut out);
                depth += 1;
                if depth > 512 {
                    return Err(ImportError::MalformedArchive(
                        "RTF 嵌套过深（超过 512 层）".to_string(),
                    ));
                }
                let parent = *stack.last().unwrap();
                stack.push(RtfGroup {
                    skip: parent.skip,
                    uc: parent.uc,
                });
                i += 1;
            }
            b'}' => {
                flush_bytes(&mut byte_buf, codepage, &mut out);
                if stack.len() > 1 {
                    stack.pop();
                }
                depth = depth.saturating_sub(1);
                fallback_skip = 0;
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                let next = bytes[i];
                if next.is_ascii_alphabetic() {
                    let word_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                        i += 1;
                    }
                    let word = &bytes[word_start..i];
                    let param_start = i;
                    if i < bytes.len() && (bytes[i] == b'-' || bytes[i].is_ascii_digit()) {
                        if bytes[i] == b'-' {
                            i += 1;
                        }
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                    let param = if i > param_start {
                        std::str::from_utf8(&bytes[param_start..i])
                            .ok()
                            .and_then(|s| s.parse::<i32>().ok())
                    } else {
                        None
                    };
                    // 控制字后的单个空格是分隔符，不属于正文
                    if i < bytes.len() && bytes[i] == b' ' {
                        i += 1;
                    }

                    if is_destination(word) {
                        if let Some(group) = stack.last_mut() {
                            group.skip = true;
                        }
                        continue;
                    }

                    let skip = current_skip;
                    match word {
                        b"ansicpg" => {
                            if let Some(cp) = param {
                                flush_bytes(&mut byte_buf, codepage, &mut out);
                                codepage = cp.clamp(0, 65001) as u16;
                            }
                        }
                        b"uc" => {
                            if let Some(group) = stack.last_mut() {
                                group.uc = param.unwrap_or(1).clamp(0, 32) as usize;
                            }
                        }
                        b"bin" => {
                            if let Some(n) = param {
                                if n > 0 {
                                    i = i.saturating_add(n as usize).min(bytes.len());
                                }
                            }
                        }
                        b"u" => {
                            if !skip {
                                if let Some(n) = param {
                                    flush_bytes(&mut byte_buf, codepage, &mut out);
                                    let unit = if n < 0 {
                                        (n + 65536) as u16
                                    } else {
                                        (n & 0xFFFF) as u16
                                    };
                                    push_rtf_unicode(&mut out, &mut pending_high, unit);
                                    fallback_skip = stack.last().map_or(1, |group| group.uc);
                                }
                            }
                        }
                        _ if skip => {}
                        _ => {
                            flush_bytes(&mut byte_buf, codepage, &mut out);
                            match word {
                                b"par" | b"sect" | b"page" => push_paragraph_break(&mut out),
                                b"line" => push_line_break(&mut out),
                                b"tab" => out.push('\t'),
                                b"cell" => out.push('\t'),
                                b"row" => {
                                    while out.ends_with('\t') || out.ends_with(' ') {
                                        out.pop();
                                    }
                                    if !out.is_empty() && !out.ends_with('\n') {
                                        out.push('\n');
                                    }
                                }
                                b"emdash" => out.push('—'),
                                b"endash" => out.push('–'),
                                b"bullet" => out.push('•'),
                                b"lquote" => out.push('‘'),
                                b"rquote" => out.push('’'),
                                b"ldblquote" => out.push('“'),
                                b"rdblquote" => out.push('”'),
                                _ => {}
                            }
                        }
                    }
                } else if next == b'\'' {
                    if i + 2 < bytes.len() {
                        if let (Some(high), Some(low)) =
                            (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
                        {
                            i += 3;
                            if current_skip {
                                continue;
                            }
                            if fallback_skip > 0 {
                                fallback_skip -= 1;
                                continue;
                            }
                            byte_buf.push((high << 4) | low);
                            continue;
                        }
                    }
                    i += 1;
                } else {
                    i += 1;
                    if next == b'*' {
                        if let Some(group) = stack.last_mut() {
                            group.skip = true;
                        }
                        continue;
                    }
                    if current_skip {
                        continue;
                    }
                    if fallback_skip > 0 {
                        fallback_skip -= 1;
                        continue;
                    }
                    match next {
                        b'\\' | b'{' | b'}' => byte_buf.push(next),
                        b'~' => {
                            flush_bytes(&mut byte_buf, codepage, &mut out);
                            out.push('\u{00A0}');
                        }
                        b'_' => {
                            flush_bytes(&mut byte_buf, codepage, &mut out);
                            out.push('-');
                        }
                        // \- 可选连字符、\<换行> 行延续及其它控制符号：不产生文本
                        _ => {}
                    }
                }
            }
            b'\r' | b'\n' | b'\t' => {
                // RTF 源文件里的换行/制表只是控制字分隔符，不是正文
                i += 1;
            }
            _ => {
                i += 1;
                if current_skip {
                    continue;
                }
                if fallback_skip > 0 {
                    fallback_skip -= 1;
                    continue;
                }
                byte_buf.push(b);
            }
        }
    }

    flush_bytes(&mut byte_buf, codepage, &mut out);
    if pending_high.is_some() {
        out.push('\u{FFFD}');
    }
    Ok(normalize_blank_lines(&out))
}

fn push_rtf_unicode(out: &mut String, pending_high: &mut Option<u16>, unit: u16) {
    if let Some(high) = pending_high.take() {
        if (0xDC00..=0xDFFF).contains(&unit) {
            let codepoint = 0x1_0000 + (((high as u32 - 0xD800) << 10) | (unit as u32 - 0xDC00));
            if let Some(ch) = char::from_u32(codepoint) {
                out.push(ch);
                return;
            }
        }
        out.push('\u{FFFD}');
    }
    if (0xD800..=0xDBFF).contains(&unit) {
        *pending_high = Some(unit);
    } else if (0xDC00..=0xDFFF).contains(&unit) {
        out.push('\u{FFFD}');
    } else if let Some(ch) = char::from_u32(unit as u32) {
        out.push(ch);
    }
}

fn flush_bytes(buf: &mut Vec<u8>, codepage: u16, out: &mut String) {
    if buf.is_empty() {
        return;
    }
    let encoding = rtf_encoding(codepage);
    let (decoded, _, _) = encoding.decode(buf);
    out.push_str(&decoded);
    buf.clear();
}

fn rtf_encoding(codepage: u16) -> &'static encoding_rs::Encoding {
    let label: Option<&'static str> = match codepage {
        65001 => Some("utf-8"),
        936 => Some("gbk"),
        950 => Some("big5"),
        932 => Some("shift_jis"),
        949 => Some("euc-kr"),
        874 => Some("windows-874"),
        1250 => Some("windows-1250"),
        1251 => Some("windows-1251"),
        1252 => Some("windows-1252"),
        1253 => Some("windows-1253"),
        1254 => Some("windows-1254"),
        1255 => Some("windows-1255"),
        1256 => Some("windows-1256"),
        1257 => Some("windows-1257"),
        1258 => Some("windows-1258"),
        _ => None,
    };
    label
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::WINDOWS_1252)
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn push_line_break(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn push_paragraph_break(out: &mut String) {
    while out.ends_with(' ') || out.ends_with('\t') {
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

#[cfg(test)]
mod tests {
    use super::super::{import_document, DocFormat, ImportError};

    #[test]
    fn basic_rtf_text_and_destinations() {
        let rtf = br"{\rtf1\ansi\deff0{\fonttbl{\f0 Arial;}}{\stylesheet{\s0 Normal;}}{\info{\title T}} Hello \b world\b0!\par Second \line line\par}";
        let doc = import_document(rtf, "a.rtf").unwrap();
        assert_eq!(doc.format, DocFormat::Rtf);
        assert!(doc.text.contains("Hello world!"));
        assert!(doc.text.contains("Second"));
        assert!(doc.text.contains("line"));
        assert!(!doc.text.contains("Arial"));
        assert!(!doc.text.contains("Normal"));
    }

    #[test]
    fn rtf_unicode_and_gbk_escapes_are_decoded() {
        let unicode = br"{\rtf1\ansi\deff0 \u20320?\u22909?\par}";
        let doc = import_document(unicode, "u.rtf").unwrap();
        assert_eq!(doc.text, "你好");

        let gbk = br"{\rtf1\ansi\ansicpg936 \'d6\'d0\'ce\'c4\par}";
        let doc = import_document(gbk, "g.rtf").unwrap();
        assert_eq!(doc.text, "中文");
    }

    #[test]
    fn rtf_ignorable_destination_groups_are_skipped() {
        let rtf = r#"{\rtf1{\*\generator TestGen;}{\*\fldinst HYPERLINK \"x\"}{\fldrslt \u21487?\u35265?\u25991?\u26412?}\par}"#.as_bytes();
        let doc = import_document(rtf, "f.rtf").unwrap();
        assert!(doc.text.contains("可见文本"));
        assert!(!doc.text.contains("TestGen"));
        assert!(!doc.text.contains("HYPERLINK"));
    }

    #[test]
    fn non_rtf_bytes_are_rejected() {
        let err = import_document(b"hello world", "bad.rtf").unwrap_err();
        assert!(matches!(err, ImportError::MalformedArchive(_)));
    }
}
