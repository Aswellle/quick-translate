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

/// 把译文中的换行统一为空格（跨段落/单元格等单行文本单元使用）。
pub(crate) fn single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_ws = false;
    for c in text.chars() {
        if c == '\r' || c == '\n' || c == '\t' {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(c);
            last_ws = c.is_whitespace();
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
