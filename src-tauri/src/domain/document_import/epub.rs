// src-tauri/src/domain/document_import/epub.rs
// EPUB 电子书纯文本提取。
//
// 按 `META-INF/container.xml` → OPF → spine 阅读顺序逐章读取 XHTML，
// 复用 HTML 提取器压成纯文本。只提取正文，不解析样式、图片与目录页。

use std::collections::HashMap;

use quick_xml::events::Event;
use quick_xml::Reader;

use super::html;
use super::{
    local_name, normalize_blank_lines, open_zip, read_zip_bytes, read_zip_text, resolve_zip_path,
    xml_attr, ImportError,
};

pub(super) fn extract_epub_text(bytes: &[u8]) -> Result<String, ImportError> {
    let mut archive = open_zip(bytes, "EPUB")?;
    let container = read_zip_text(
        &mut archive,
        "META-INF/container.xml",
        "缺少 META-INF/container.xml",
    )?;
    let opf_path = parse_container_rootfile(&container)?;
    let opf_dir = opf_path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
    let opf = read_zip_text(
        &mut archive,
        &opf_path,
        &format!("缺少 EPUB 包文档：{}", opf_path),
    )?;
    let (manifest, spine) = parse_opf(&opf)?;

    let mut chapters = Vec::new();
    for idref in spine {
        let Some(href) = manifest.get(&idref) else {
            return Err(ImportError::MalformedArchive(format!(
                "EPUB spine 引用了不存在的章节：{}",
                idref
            )));
        };
        let path = resolve_zip_path(opf_dir, href)
            .ok_or_else(|| ImportError::MalformedArchive(format!("EPUB 章节路径无效：{}", href)))?;
        if archive.index_for_name(&path).is_none() {
            return Err(ImportError::MalformedArchive(format!(
                "EPUB 缺少章节文件：{}",
                path
            )));
        }
        let chapter_bytes =
            read_zip_bytes(&mut archive, &path, &format!("EPUB 缺少章节文件：{}", path))?;
        let chapter_html = html::decode_html_bytes(&chapter_bytes)?;
        let text = html::extract_html_text(&chapter_html);
        if !text.trim().is_empty() {
            chapters.push(text);
        }
    }

    if chapters.is_empty() {
        return Err(ImportError::NoTextLayer);
    }
    Ok(normalize_blank_lines(&chapters.join("\n\n")))
}

fn parse_container_rootfile(xml: &str) -> Result<String, ImportError> {
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(e.name().as_ref()) == b"rootfile" {
                    if let Some(path) = xml_attr(&e, b"full-path") {
                        if !path.trim().is_empty() {
                            return Ok(path);
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(ImportError::ParseFailed(format!("XML 解析失败：{}", e)));
            }
            _ => {}
        }
    }
    Err(ImportError::MalformedArchive(
        "EPUB 缺少根文档声明（container.xml）".to_string(),
    ))
}

/// 读取 OPF 的 manifest（id → href）与 spine 的 idref 顺序。
fn parse_opf(xml: &str) -> Result<(HashMap<String, String>, Vec<String>), ImportError> {
    let mut manifest = HashMap::new();
    let mut spine = Vec::new();
    let mut reader = Reader::from_str(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => match local_name(e.name().as_ref()) {
                b"item" => {
                    if let (Some(id), Some(href)) = (xml_attr(&e, b"id"), xml_attr(&e, b"href")) {
                        manifest.insert(id, href);
                    }
                }
                b"itemref" => {
                    if let Some(idref) = xml_attr(&e, b"idref") {
                        spine.push(idref);
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(ImportError::ParseFailed(format!("XML 解析失败：{}", e)));
            }
            _ => {}
        }
    }
    if manifest.is_empty() || spine.is_empty() {
        return Err(ImportError::MalformedArchive(
            "EPUB 缺少可读的章节".to_string(),
        ));
    }
    Ok((manifest, spine))
}

#[cfg(test)]
mod tests {
    use super::super::{import_document, DocFormat, ImportError};
    use std::io::Write;

    fn build_epub(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("mimetype", options).unwrap();
            zip.write_all(b"application/epub+zip").unwrap();
            for (name, content) in entries {
                zip.start_file(*name, options).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    fn minimal_epub() -> Vec<u8> {
        let container = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
        let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <manifest>
    <item id="c1" href="Text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="c2" href="Text/ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="c2"/><itemref idref="c1"/></spine>
</package>"#;
        let ch1 = r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>一</title></head><body><h1>第一章</h1><p>内容一</p></body></html>"#;
        let ch2 = r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>二</title></head><body><h1>第二章</h1><p>内容二</p></body></html>"#;
        build_epub(&[
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", opf),
            ("OEBPS/Text/ch1.xhtml", ch1),
            ("OEBPS/Text/ch2.xhtml", ch2),
        ])
    }

    #[test]
    fn epub_spine_chapters_are_extracted_in_order() {
        let doc = import_document(&minimal_epub(), "book.epub").unwrap();
        assert_eq!(doc.format, DocFormat::Epub);
        assert!(doc.text.contains("第一章"));
        assert!(doc.text.contains("内容一"));
        assert!(doc.text.contains("第二章"));
        assert!(!doc.text.contains("一</title>"));
        let pos_ch2 = doc.text.find("第二章").unwrap();
        let pos_ch1 = doc.text.find("第一章").unwrap();
        assert!(pos_ch2 < pos_ch1, "应按 spine 顺序提取");
    }

    #[test]
    fn epub_percent_encoded_href_is_resolved() {
        let container =
            r#"<container><rootfiles><rootfile full-path="OPS/book.opf"/></rootfiles></container>"#;
        let opf = r#"<package><manifest><item id="c1" href="text/ch%201.xhtml"/></manifest><spine><itemref idref="c1"/></spine></package>"#;
        let chapter = r#"<html><body><p>百分号路径章节</p></body></html>"#;
        let bytes = build_epub(&[
            ("META-INF/container.xml", container),
            ("OPS/book.opf", opf),
            ("OPS/text/ch 1.xhtml", chapter),
        ]);
        let doc = import_document(&bytes, "book.epub").unwrap();
        assert!(doc.text.contains("百分号路径章节"));
    }

    #[test]
    fn epub_missing_container_is_rejected() {
        let bytes = build_epub(&[("other.xml", "<x/>")]);
        let err = import_document(&bytes, "bad.epub").unwrap_err();
        assert!(matches!(err, ImportError::MalformedArchive(_)));
    }
}
