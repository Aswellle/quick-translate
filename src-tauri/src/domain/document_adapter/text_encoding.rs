// 文本编码保留：解码时记录来源编码，重建时按原编码写回并保留 BOM。

use super::AdapterError;

#[derive(Debug, Clone, Copy)]
pub(crate) enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
    Legacy(&'static encoding_rs::Encoding),
}

impl TextEncoding {
    pub(crate) fn label(self) -> String {
        match self {
            Self::Utf8 => "UTF-8".to_string(),
            Self::Utf8Bom => "UTF-8 BOM".to_string(),
            Self::Utf16Le => "UTF-16LE".to_string(),
            Self::Utf16Be => "UTF-16BE".to_string(),
            Self::Legacy(enc) => enc.name().to_string(),
        }
    }
}

/// 解码文本字节并返回编码信息。legacy 仅在字节不是 UTF-8 且文档显式声明 charset 时使用。
pub(crate) fn decode_text_preserve(bytes: &[u8]) -> Result<(String, TextEncoding), AdapterError> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let text = std::str::from_utf8(&bytes[3..])
            .map_err(|_| AdapterError::ParseFailed("UTF-8 文本解码失败".to_string()))?;
        return Ok((text.to_string(), TextEncoding::Utf8Bom));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let little = bytes.starts_with(&[0xFF, 0xFE]);
        let body = &bytes[2..];
        if !body.len().is_multiple_of(2) {
            return Err(AdapterError::ParseFailed(
                "UTF-16 文本长度不合法".to_string(),
            ));
        }
        let units: Vec<u16> = body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if little {
                    u16::from_le_bytes(*c)
                } else {
                    u16::from_be_bytes(*c)
                }
            })
            .collect();
        let text = String::from_utf16(&units)
            .map_err(|_| AdapterError::ParseFailed("UTF-16 文本解码失败".to_string()))?;
        return Ok((
            text,
            if little {
                TextEncoding::Utf16Le
            } else {
                TextEncoding::Utf16Be
            },
        ));
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok((text.to_string(), TextEncoding::Utf8));
    }
    if let Some(label) = sniff_charset(bytes) {
        if let Some(enc) = encoding_rs::Encoding::for_label(label.as_bytes()) {
            let (text, _, had_errors) = enc.decode(bytes);
            if had_errors {
                return Err(AdapterError::ParseFailed(
                    "文本按声明的编码解码失败，请另存为 UTF-8 后重试".to_string(),
                ));
            }
            return Ok((text.into_owned(), TextEncoding::Legacy(enc)));
        }
    }
    Err(AdapterError::ParseFailed(
        "文本不是 UTF-8/UTF-16 编码，且未找到可识别的 charset 声明；请另存为 UTF-8 后重试"
            .to_string(),
    ))
}

/// 按原编码写回文本；若译文包含目标编码无法表示的字符则明确失败。
pub(crate) fn encode_text_preserve(
    text: &str,
    encoding: TextEncoding,
) -> Result<Vec<u8>, AdapterError> {
    match encoding {
        TextEncoding::Utf8 => Ok(text.as_bytes().to_vec()),
        TextEncoding::Utf8Bom => {
            let mut out = Vec::with_capacity(text.len() + 3);
            out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            out.extend_from_slice(text.as_bytes());
            Ok(out)
        }
        TextEncoding::Utf16Le => {
            let mut out = Vec::with_capacity(text.len() * 2 + 2);
            out.extend_from_slice(&[0xFF, 0xFE]);
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            Ok(out)
        }
        TextEncoding::Utf16Be => {
            let mut out = Vec::with_capacity(text.len() * 2 + 2);
            out.extend_from_slice(&[0xFE, 0xFF]);
            for unit in text.encode_utf16() {
                out.extend_from_slice(&unit.to_be_bytes());
            }
            Ok(out)
        }
        TextEncoding::Legacy(enc) => {
            let (bytes, _, had_unmappable) = enc.encode(text);
            if had_unmappable {
                return Err(AdapterError::ExportFailed(format!(
                    "译文包含 {} 编码无法表示的字符，请改用 UTF-8 源文件或更换译文",
                    enc.name()
                )));
            }
            Ok(bytes.into_owned())
        }
    }
}

fn sniff_charset(bytes: &[u8]) -> Option<String> {
    let head_len = bytes.len().min(4096);
    let head = String::from_utf8_lossy(&bytes[..head_len]).to_ascii_lowercase();
    let raw = head.as_bytes();
    let mut search = 0usize;
    while let Some(rel) = head[search..].find("charset") {
        let mut i = search + rel + "charset".len();
        while i < raw.len() && raw[i].is_ascii_whitespace() {
            i += 1;
        }
        if raw.get(i) == Some(&b'=') {
            i += 1;
            while i < raw.len() && raw[i].is_ascii_whitespace() {
                i += 1;
            }
            let quote = match raw.get(i) {
                Some(b'"') => Some(b'"'),
                Some(b'\'') => Some(b'\''),
                _ => None,
            };
            if quote.is_some() {
                i += 1;
            }
            let start = i;
            while i < raw.len() {
                let b = raw[i];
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

#[cfg(test)]
mod tests {
    use super::{decode_text_preserve, encode_text_preserve, sniff_charset, TextEncoding};

    #[test]
    fn bom_encodings_round_trip_without_losing_bom() {
        for enc in [
            TextEncoding::Utf8Bom,
            TextEncoding::Utf16Le,
            TextEncoding::Utf16Be,
        ] {
            let bytes = encode_text_preserve("Hello 世界", enc).unwrap();
            let (decoded, back) = decode_text_preserve(&bytes).unwrap();
            assert_eq!(decoded, "Hello 世界");
            assert_eq!(back.label(), enc.label());
        }
        // UTF-8 BOM 字节序固定 EF BB BF；UTF-16LE FF FE；BE FE FF
        assert!(encode_text_preserve("a", TextEncoding::Utf8Bom)
            .unwrap()
            .starts_with(&[0xEF, 0xBB, 0xBF]));
        assert!(encode_text_preserve("a", TextEncoding::Utf16Le)
            .unwrap()
            .starts_with(&[0xFF, 0xFE]));
        assert!(encode_text_preserve("a", TextEncoding::Utf16Be)
            .unwrap()
            .starts_with(&[0xFE, 0xFF]));
    }

    #[test]
    fn utf16_odd_length_and_invalid_surrogate_are_rejected() {
        assert!(decode_text_preserve(&[0xFF, 0xFE, 0x61]).is_err());
        // 孤立高代理项 0xD800
        assert!(decode_text_preserve(&[0xFF, 0xFE, 0x00, 0xD8]).is_err());
        assert!(decode_text_preserve(&[0xFF, 0xFE, 0x00]).is_err());
    }

    #[test]
    fn declared_legacy_charset_decodes_and_unmappable_rebuild_fails_explicitly() {
        let gbk_text = "<meta charset=\"gbk\"><p>中文测试</p>";
        let (gbk_bytes, _, had_err) = encoding_rs::GBK.encode(gbk_text);
        assert!(!had_err);
        let (decoded, enc) = decode_text_preserve(&gbk_bytes).unwrap();
        assert_eq!(decoded, gbk_text);
        assert_eq!(enc.label(), "GBK");
        let rebuilt = encode_text_preserve("中文", enc).unwrap();
        let (re_decoded, _, re_err) = encoding_rs::GBK.decode(&rebuilt);
        assert!(!re_err);
        assert_eq!(re_decoded, "中文");

        // 译文含 GBK 无法表示的字符 → 明确报错而不是替换成 '?'
        assert!(encode_text_preserve("🙂", enc).is_err());

        // 声明了不认识的编码：非 UTF-8 字节被拒绝
        let bad_label = b"<meta charset=\"not-an-encoding\">\xff\xfe\xfa";
        assert!(decode_text_preserve(bad_label).is_err());
        // 完全没有 charset 声明且非 UTF-8：报错
        assert!(decode_text_preserve(&[0xC0, 0xAF, 0xFF]).is_err());
    }

    #[test]
    fn sniff_charset_handles_quoted_unquoted_and_bounded_head() {
        assert_eq!(
            sniff_charset(b"<meta http-equiv='Content-Type' content='text/html; charset=UTF-8'>")
                .as_deref(),
            Some("utf-8")
        );
        assert_eq!(
            sniff_charset(b"<meta charset = 'gb2312'><p>x</p>").as_deref(),
            Some("gb2312")
        );
        assert_eq!(sniff_charset(b"<p>charset: none</p>"), None);

        // 超长无意义前缀超过 4096 字节嗅探窗口时不扫描到尾部
        let mut long = vec![b'a'; 4100];
        long.extend_from_slice(b"<meta charset=\"gbk\">");
        assert_eq!(sniff_charset(&long), None);
    }
}
