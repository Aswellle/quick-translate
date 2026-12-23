// src-tauri/src/domain/document_import/odf.rs
// OpenDocument Text（.odt）纯文本提取。
//
// ODT 是 zip 包 + `content.xml`。只读正文文本节点：`text:p` / `text:h`
// 按段落分隔，`text:s` / `text:tab` / `text:line-break` 还原空白，
// 批注与修订记录整段跳过，避免把非正文内容混进译文。

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

use super::{
    local_name, normalize_blank_lines, open_zip, read_zip_text, xml_ref, xml_text, ImportError,
};

pub(super) fn extract_odt_text(bytes: &[u8]) -> Result<String, ImportError> {
    let mut archive = open_zip(bytes, "ODT")?;
    let xml = read_zip_text(&mut archive, "content.xml", "缺少 content.xml")?;
    let text = parse_odt_xml(&xml)?;
    if text.trim().is_empty() {
        return Err(ImportError::NoTextLayer);
    }
    Ok(text)
}

fn is_skipped_odf(name: &[u8]) -> bool {
    matches!(name, b"annotation" | b"tracked-changes" | b"deletion")
}

fn parse_odt_xml(xml: &str) -> Result<String, ImportError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut out = String::new();
    let mut depth: usize = 0;
    let mut skip_depth: usize = 0;
    let mut para_depth: usize = 0;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                if depth > 512 {
                    return Err(ImportError::MalformedArchive(
                        "XML 嵌套过深（超过 512 层）".to_string(),
                    ));
                }
                if skip_depth > 0 {
                    skip_depth += 1;
                    continue;
                }
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if is_skipped_odf(name) {
                    skip_depth = 1;
                    continue;
                }
                if matches!(name, b"p" | b"h") {
                    para_depth += 1;
                }
            }
            Ok(Event::Empty(e)) => {
                if skip_depth > 0 {
                    continue;
                }
                let qname = e.name();
                let name = local_name(qname.as_ref());
                match name {
                    b"s" => {
                        if para_depth > 0 {
                            let count = attr_space_count(&e);
                            for _ in 0..count {
                                out.push(' ');
                            }
                        }
                    }
                    b"tab" => {
                        if para_depth > 0 {
                            out.push('\t');
                        }
                    }
                    b"line-break" => {
                        if para_depth > 0 {
                            out.push('\n');
                        }
                    }
                    b"p" | b"h" if !out.trim().is_empty() => out.push_str("\n\n"),
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                if skip_depth > 0 {
                    skip_depth -= 1;
                    continue;
                }
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if matches!(name, b"p" | b"h") {
                    para_depth = para_depth.saturating_sub(1);
                    if para_depth == 0 && !out.trim().is_empty() {
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                        if !out.ends_with("\n\n") {
                            out.push('\n');
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if skip_depth == 0 && para_depth > 0 {
                    out.push_str(&xml_text(&e)?);
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if skip_depth == 0 && para_depth > 0 {
                    out.push_str(&xml_ref(&e)?);
                }
            }
            Ok(Event::CData(e)) => {
                if skip_depth == 0 && para_depth > 0 {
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

/// `<text:s text:c="N"/>` 的空格数，默认 1，封顶 64 防止畸形文件撑大正文。
fn attr_space_count(e: &BytesStart<'_>) -> usize {
    for attr in e.attributes().flatten() {
        if local_name(attr.key.as_ref()) == b"c" {
            if let Ok(value) = attr.unescape_value() {
                if let Ok(count) = value.trim().parse::<usize>() {
                    return count.clamp(1, 64);
                }
            }
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::super::{import_document, DocFormat, ImportError};
    use std::io::Write;

    fn build_odt(content_xml: &str) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("mimetype", options).unwrap();
            zip.write_all(b"application/vnd.oasis.opendocument.text")
                .unwrap();
            zip.start_file("content.xml", options).unwrap();
            zip.write_all(content_xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn odt_paragraphs_and_headings_are_extracted() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0">
  <office:body><office:text>
    <text:h text:outline-level="1">标题</text:h>
    <text:p>第一段 &amp; 文本<text:s text:c="2"/>续行<text:line-break/>下一行</text:p>
    <text:p>第二段</text:p>
  </office:text></office:body>
</office:document-content>"#;
        let doc = import_document(&build_odt(xml), "doc.odt").unwrap();
        assert_eq!(doc.format, DocFormat::Odt);
        assert!(doc.text.contains("标题"));
        assert!(doc.text.contains("第一段 & 文本  续行"));
        assert!(doc.text.contains("下一行"));
        assert!(doc.text.contains("第二段"));
    }

    #[test]
    fn odt_annotations_are_skipped() {
        let xml = r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
  xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:text>
  <text:p>正文<office:annotation><text:p>批注不提取</text:p></office:annotation></text:p>
  </office:text></office:body></office:document-content>"#;
        let doc = import_document(&build_odt(xml), "doc.odt").unwrap();
        assert!(doc.text.contains("正文"));
        assert!(!doc.text.contains("批注不提取"));
    }

    #[test]
    fn non_zip_bytes_as_odt_are_rejected() {
        let err = import_document(b"not a zip", "bad.odt").unwrap_err();
        assert!(matches!(err, ImportError::MalformedArchive(_)));
    }
}
