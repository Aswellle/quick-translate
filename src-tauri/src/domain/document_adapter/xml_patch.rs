// 轻量 XML 线性扫描器：只为提取精确的文本节点字节区间与元素上下文。
//
// 不解析 DTD/实体定义，拒绝 DOCTYPE / ENTITY；限制嵌套深度与事件数量；
// 不递归，避免深层嵌套导致栈溢出。文本与属性值在提取时解码实体。

use super::AdapterError;

const MAX_XML_DEPTH: usize = 512;
const MAX_XML_EVENTS: usize = 2_000_000;
const MAX_XML_ATTRS: usize = 256;

#[derive(Debug, Clone)]
pub(crate) struct XmlAttr {
    pub name: String,
    pub local: String,
    pub value: String,
}

#[derive(Debug)]
#[allow(dead_code)]
pub(crate) enum XmlEvent<'a> {
    Start {
        name: String,
        local: String,
        attrs: Vec<XmlAttr>,
        self_closing: bool,
        start: usize,
        end: usize,
    },
    End {
        name: String,
        local: String,
        start: usize,
        end: usize,
    },
    Text {
        start: usize,
        end: usize,
        raw: &'a str,
    },
    CData {
        start: usize,
        end: usize,
        raw: &'a str,
    },
}

pub(crate) fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// 扫描 XML 字符串，按顺序触发事件。回调返回错误时立即停止。
pub(crate) fn scan_xml<'a>(
    xml: &'a str,
    mut on_event: impl FnMut(XmlEvent<'a>) -> Result<(), AdapterError>,
) -> Result<(), AdapterError> {
    let bytes = xml.as_bytes();
    let mut pos = 0usize;
    let mut stack: Vec<String> = Vec::new();
    let mut events = 0usize;

    while pos < bytes.len() {
        events += 1;
        if events > MAX_XML_EVENTS {
            return Err(AdapterError::ParseFailed(
                "XML 节点数量超出安全上限".to_string(),
            ));
        }
        if bytes[pos] == b'<' {
            if xml[pos..].starts_with("<!--") {
                let end = xml[pos + 4..]
                    .find("-->")
                    .map(|i| pos + 4 + i + 3)
                    .ok_or_else(|| AdapterError::MalformedArchive("XML 注释未闭合".to_string()))?;
                pos = end;
                continue;
            }
            if xml[pos..].starts_with("<![CDATA[") {
                let end = xml[pos + 9..]
                    .find("]]>")
                    .map(|i| pos + 9 + i)
                    .ok_or_else(|| {
                        AdapterError::MalformedArchive("XML CDATA 未闭合".to_string())
                    })?;
                on_event(XmlEvent::CData {
                    start: pos + 9,
                    end,
                    raw: &xml[pos + 9..end],
                })?;
                pos = end + 3;
                continue;
            }
            if xml[pos..].starts_with("<?") {
                let end = xml[pos + 2..]
                    .find("?>")
                    .map(|i| pos + 2 + i + 2)
                    .ok_or_else(|| {
                        AdapterError::MalformedArchive("XML 处理指令未闭合".to_string())
                    })?;
                pos = end;
                continue;
            }
            if xml[pos..].starts_with("<!") {
                let upper = xml[pos..]
                    .chars()
                    .take(16)
                    .collect::<String>()
                    .to_ascii_uppercase();
                if upper.starts_with("<!DOCTYPE") || upper.starts_with("<!ENTITY") {
                    return Err(AdapterError::ParseFailed(
                        "文档包含 DTD/实体定义，已拒绝解析".to_string(),
                    ));
                }
                let end = xml[pos..]
                    .find('>')
                    .map(|i| pos + i + 1)
                    .ok_or_else(|| AdapterError::MalformedArchive("XML 声明未闭合".to_string()))?;
                pos = end;
                continue;
            }
            if xml[pos..].starts_with("</") {
                let name_start = pos + 2;
                let mut i = name_start;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                let name = xml[name_start..i].to_string();
                if name.is_empty() {
                    return Err(AdapterError::MalformedArchive(
                        "XML 结束标签为空".to_string(),
                    ));
                }
                let end = xml[i..].find('>').map(|j| i + j + 1).ok_or_else(|| {
                    AdapterError::MalformedArchive("XML 结束标签未闭合".to_string())
                })?;
                let top = stack.pop().ok_or_else(|| {
                    AdapterError::MalformedArchive("XML 结束标签没有匹配的开始标签".to_string())
                })?;
                if top != name {
                    return Err(AdapterError::MalformedArchive(format!(
                        "XML 标签嵌套不匹配：期望 </{}>，实际 </{}>",
                        top, name
                    )));
                }
                let local = local_name(&name).to_string();
                on_event(XmlEvent::End {
                    name,
                    local,
                    start: pos,
                    end,
                })?;
                pos = end;
                continue;
            }

            // 开始标签：找到考虑引号的 `>`。
            let tag_start = pos;
            let mut i = pos + 1;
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
                    break;
                }
                i += 1;
            }
            if i >= bytes.len() {
                return Err(AdapterError::MalformedArchive(
                    "XML 开始标签未闭合".to_string(),
                ));
            }
            let tag_end = i + 1;
            let mut inner = &xml[tag_start + 1..i];
            let self_closing = inner.trim_end().ends_with('/');
            if self_closing {
                let trimmed = inner.trim_end();
                inner = &trimmed[..trimmed.len() - 1];
            }
            let (name, attrs) = parse_start_tag(inner)?;
            let local = local_name(&name).to_string();
            if !self_closing {
                stack.push(name.clone());
                if stack.len() > MAX_XML_DEPTH {
                    return Err(AdapterError::ParseFailed(
                        "XML 嵌套过深（超过 512 层）".to_string(),
                    ));
                }
            }
            on_event(XmlEvent::Start {
                name,
                local,
                attrs,
                self_closing,
                start: tag_start,
                end: tag_end,
            })?;
            pos = tag_end;
            continue;
        }

        let end = xml[pos..].find('<').map(|i| pos + i).unwrap_or(xml.len());
        if end > pos {
            on_event(XmlEvent::Text {
                start: pos,
                end,
                raw: &xml[pos..end],
            })?;
        }
        pos = end;
    }

    if !stack.is_empty() {
        return Err(AdapterError::MalformedArchive(format!(
            "XML 标签未闭合：<{}>",
            stack.last().cloned().unwrap_or_default()
        )));
    }
    Ok(())
}

fn parse_start_tag(inner: &str) -> Result<(String, Vec<XmlAttr>), AdapterError> {
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let name_start = i;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' && bytes[i] != b'>'
    {
        i += 1;
    }
    if i == name_start {
        return Err(AdapterError::MalformedArchive("XML 标签名为空".to_string()));
    }
    let name = inner[name_start..i].to_string();
    if !valid_xml_name(&name) {
        return Err(AdapterError::MalformedArchive(format!(
            "XML 标签名不合法：{}",
            name
        )));
    }
    let mut attrs = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let attr_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        if i == attr_start {
            return Err(AdapterError::MalformedArchive("XML 属性名为空".to_string()));
        }
        let attr_name = inner[attr_start..i].to_string();
        if !valid_xml_name(&attr_name) {
            return Err(AdapterError::MalformedArchive(format!(
                "XML 属性名不合法：{}",
                attr_name
            )));
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(AdapterError::MalformedArchive(format!(
                "XML 属性缺少取值：{}",
                attr_name
            )));
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let quote = match bytes.get(i) {
            Some(b'"') => b'"',
            Some(b'\'') => b'\'',
            _ => {
                return Err(AdapterError::MalformedArchive(format!(
                    "XML 属性值必须加引号：{}",
                    attr_name
                )))
            }
        };
        i += 1;
        let value_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(AdapterError::MalformedArchive(format!(
                "XML 属性值未闭合：{}",
                attr_name
            )));
        }
        let raw_value = &inner[value_start..i];
        let value = decode_xml_entities(raw_value)?;
        attrs.push(XmlAttr {
            local: local_name(&attr_name).to_string(),
            name: attr_name,
            value,
        });
        i += 1;
        if attrs.len() > MAX_XML_ATTRS {
            return Err(AdapterError::ParseFailed(
                "XML 属性数量超出安全上限".to_string(),
            ));
        }
    }
    Ok((name, attrs))
}

fn valid_xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' || c == ':' || !c.is_ascii() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':') || !c.is_ascii())
}

/// 解码 XML 文本/属性中的字符与预定义实体。未知实体或非法字符直接报错。
pub(crate) fn decode_xml_entities(raw: &str) -> Result<String, AdapterError> {
    if !raw.contains('&') {
        validate_xml_chars(raw)?;
        return Ok(raw.to_string());
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        validate_xml_chars(&rest[..idx])?;
        let after = &rest[idx + 1..];
        let semi = after
            .find(';')
            .ok_or_else(|| AdapterError::MalformedArchive("XML 实体缺少分号".to_string()))?;
        let entity = &after[..semi];
        let decoded = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                let code = u32::from_str_radix(&entity[2..], 16).map_err(|_| {
                    AdapterError::MalformedArchive("XML 十六进制字符引用不合法".to_string())
                })?;
                char::from_u32(code).ok_or_else(|| {
                    AdapterError::MalformedArchive("XML 字符引用超出 Unicode 范围".to_string())
                })?
            }
            _ if entity.starts_with('#') => {
                let code = entity[1..].parse::<u32>().map_err(|_| {
                    AdapterError::MalformedArchive("XML 字符引用不合法".to_string())
                })?;
                char::from_u32(code).ok_or_else(|| {
                    AdapterError::MalformedArchive("XML 字符引用超出 Unicode 范围".to_string())
                })?
            }
            _ => {
                return Err(AdapterError::ParseFailed(format!(
                    "不支持或未知的 XML 实体：&{};",
                    entity
                )))
            }
        };
        if !valid_xml_char(decoded) {
            return Err(AdapterError::ParseFailed(
                "XML 字符引用指向非法控制字符".to_string(),
            ));
        }
        out.push(decoded);
        rest = &after[semi + 1..];
    }
    validate_xml_chars(rest)?;
    out.push_str(rest);
    Ok(out)
}

fn validate_xml_chars(s: &str) -> Result<(), AdapterError> {
    if s.chars().all(valid_xml_char) {
        Ok(())
    } else {
        Err(AdapterError::ParseFailed(
            "XML 文本包含非法的控制字符".to_string(),
        ))
    }
}

fn valid_xml_char(c: char) -> bool {
    matches!(c as u32, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

/// 转义写入 XML 文本节点的译文，并移除 XML 1.0 禁止的控制字符。
pub(crate) fn escape_xml_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        if !valid_xml_char(c) {
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// 从属性列表中取本地名属性值。
pub(crate) fn attr_value<'a>(attrs: &'a [XmlAttr], local: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|a| a.local == local)
        .map(|a| a.value.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(xml: &str) -> Result<Vec<String>, AdapterError> {
        let mut texts = Vec::new();
        scan_xml(xml, |ev| {
            if let XmlEvent::Text { raw, .. } = ev {
                texts.push(decode_xml_entities(raw)?);
            }
            Ok(())
        })?;
        Ok(texts)
    }

    #[test]
    fn dtd_and_entity_declarations_are_rejected() {
        for xml in [
            "<!DOCTYPE foo [<!ENTITY x \"y\">]><a>x</a>",
            "<!ENTITY x \"y\"><a>x</a>",
        ] {
            let err = collect(xml).unwrap_err();
            assert!(matches!(err, AdapterError::ParseFailed(_)));
        }
    }

    #[test]
    fn unknown_entities_and_bad_references_are_rejected() {
        for xml in [
            "<a>&unknown;</a>",
            "<a>&#x110000;</a>",
            "<a>&#0;</a>",
            "<a>&amp</a>",
        ] {
            assert!(collect(xml).is_err(), "应拒绝: {}", xml);
        }
    }

    #[test]
    fn entities_decode_and_text_escapes_back() {
        assert_eq!(
            decode_xml_entities("a &amp; b &lt;c&gt; &#x4F60;&#22909;").unwrap(),
            "a & b <c> 你好"
        );
        let escaped = escape_xml_text("x & <y> \u{0001}z");
        assert_eq!(escaped, "x &amp; &lt;y&gt; z");
    }

    #[test]
    fn deep_nesting_is_rejected_without_stack_overflow() {
        let depth = MAX_XML_DEPTH + 1;
        let xml = format!("{}{}", "<a>".repeat(depth), "</a>".repeat(depth));
        let err = collect(&xml).unwrap_err();
        assert!(matches!(err, AdapterError::ParseFailed(_)));
    }

    #[test]
    fn malformed_xml_fails_closed() {
        for xml in [
            "<a><b></a></b>",
            "<a>",
            "<a x='1' x=2></a>",
            "<a><![CDATA[broken</a>",
            "<a",
        ] {
            assert!(collect(xml).is_err(), "应拒绝: {}", xml);
        }
    }
}
