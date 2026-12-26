// 字节区间修补工具。
//
// 所有锚点都指向源字符串中的精确字节范围；写回前逐段验证边界、顺序、
// 非重叠与原始字节一致性，验证失败即中止导出，不做猜测式写回。

use super::{AdapterError, RawSpan};

/// 规范化后的文本片段：解码后原文、首部空白、尾部空白。
pub(crate) struct TrimmedText {
    pub text: String,
    pub leading: String,
    pub trailing: String,
}

/// 把解码后的文本拆成首尾空白 + 核心文本。核心文本为空时 `text` 为空。
pub(crate) fn split_ws(decoded: &str) -> TrimmedText {
    let start = decoded
        .char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(i, _)| i)
        .unwrap_or(decoded.len());
    let end = decoded
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(start);
    TrimmedText {
        text: decoded[start..end].to_string(),
        leading: decoded[..start].to_string(),
        trailing: decoded[end..].to_string(),
    }
}

/// 把译文中的换行/制表符折叠为单个空格（跨段落/单元格等单行文本单元使用），
/// 连续的空白串也只保留一个空格，避免「\n  」产生多余空格撑破版面。
pub(crate) fn single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_ws = false;
    for c in text.chars() {
        if c.is_whitespace() {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(c);
            last_ws = false;
        }
    }
    out.trim().to_string()
}

/// 按片段写回一个字符串。`replacements` 与 `spans` 一一对应；
/// 空字符串表示删除该片段内容。
pub(crate) fn apply_spans(
    source: &str,
    spans: &[RawSpan],
    replacements: &[String],
    label: &str,
) -> Result<String, AdapterError> {
    if spans.is_empty() || spans.len() != replacements.len() {
        return Err(AdapterError::InvalidAnchor(format!(
            "{}：片段数量不匹配",
            label
        )));
    }
    let mut out = String::with_capacity(source.len() + 64);
    let mut cursor = 0usize;
    for (span, replacement) in spans.iter().zip(replacements.iter()) {
        if span.start > span.end || span.end > source.len() {
            return Err(AdapterError::InvalidAnchor(format!(
                "{}：片段范围越界（{}..{}）",
                label, span.start, span.end
            )));
        }
        if span.start < cursor {
            return Err(AdapterError::InvalidAnchor(format!(
                "{}：片段重叠或顺序错误",
                label
            )));
        }
        if !source.is_char_boundary(span.start) || !source.is_char_boundary(span.end) {
            return Err(AdapterError::InvalidAnchor(format!(
                "{}：片段边界不在字符边界",
                label
            )));
        }
        let original = &source[span.start..span.end];
        if original != span.raw {
            return Err(AdapterError::InvalidAnchor(format!(
                "{}：源文本与锚点原文不一致",
                label
            )));
        }
        out.push_str(&source[cursor..span.start]);
        out.push_str(replacement);
        cursor = span.end;
    }
    out.push_str(&source[cursor..]);
    Ok(out)
}

/// 生成稳定的单元 id：`prefix:part:index`（part 为空时省略）。
pub(crate) fn unit_id(prefix: &str, part: &str, index: usize) -> String {
    if part.is_empty() {
        format!("{}:{}", prefix, index)
    } else {
        format!("{}:{}:{}", prefix, part, index)
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_spans, single_line, split_ws, unit_id};
    use crate::domain::document_adapter::{AdapterError, RawSpan};

    #[test]
    fn split_ws_separates_unicode_whitespace_and_handles_all_blank() {
        let t = split_ws(" \u{3000}你好 \n");
        assert_eq!(t.text, "你好");
        assert_eq!(t.leading, " \u{3000}");
        assert_eq!(t.trailing, " \n");

        let blank = split_ws(" \t\r\n ");
        assert!(blank.text.is_empty());
        assert_eq!(blank.leading, " \t\r\n ");
        assert!(blank.trailing.is_empty());
    }

    #[test]
    fn single_line_collapses_crlf_tabs_and_trims() {
        assert_eq!(
            single_line("  第一行\r\n\t第二行\n  第三行  "),
            "第一行 第二行 第三行"
        );
        assert_eq!(single_line("\n\r\t"), "");
    }

    #[test]
    fn apply_spans_rejects_overlap_out_of_order_and_stale_raw_text() {
        let src = "alpha beta gamma";
        // 正常多段写回（含删除第二段）
        let spans = vec![
            RawSpan {
                start: 0,
                end: 5,
                raw: "alpha".into(),
            },
            RawSpan {
                start: 6,
                end: 10,
                raw: "beta".into(),
            },
        ];
        assert_eq!(
            apply_spans(src, &spans, &["甲".into(), String::new()], "t").unwrap(),
            "甲  gamma"
        );

        // 乱序（第二个片段起点早于前一个片段末尾）
        let overlapping = vec![
            RawSpan {
                start: 6,
                end: 10,
                raw: "beta".into(),
            },
            RawSpan {
                start: 0,
                end: 5,
                raw: "alpha".into(),
            },
        ];
        assert!(matches!(
            apply_spans(src, &overlapping, &["1".into(), "2".into()], "t"),
            Err(AdapterError::InvalidAnchor(_))
        ));

        // 起点落在多字节字符内部（"α" 占 0..2）
        let mid_char = vec![RawSpan {
            start: 1,
            end: 3,
            raw: "".into(),
        }];
        assert!(apply_spans("αβ", &mid_char, &["x".into()], "t").is_err());

        // 源文本漂移：锚点记录的是 beta，但同位置字节被改成 BETA
        let stale = vec![RawSpan {
            start: 6,
            end: 10,
            raw: "beta".into(),
        }];
        assert!(apply_spans("alpha BETA gamma", &stale, &["乙".into()], "t").is_err());

        // 片段数与替换数不一致 / 空片段
        assert!(apply_spans(src, &spans, &["只给一个".into()], "t").is_err());
        assert!(apply_spans(src, &[], &[], "t").is_err());
    }

    #[test]
    fn unit_id_omits_separator_for_empty_part() {
        assert_eq!(unit_id("p", "", 3), "p:3");
        assert_eq!(
            unit_id("p", "word/document.xml", 0),
            "p:word/document.xml:0"
        );
    }
}
