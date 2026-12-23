// src-tauri/src/domain/document_import/ooxml.rs
// PowerPoint（.pptx）与 Excel（.xlsx）纯文本提取。
//
// 两种格式都是 zip + OOXML：先按关系表还原阅读顺序（幻灯片顺序、
// 工作表顺序），再提取 `<a:t>` 文本节点 / 工作表的共享字符串与单元格值。
// 只提取文本，不解析样式、图表与嵌入对象。

use quick_xml::events::Event;
use quick_xml::Reader;

use super::{
    local_name, normalize_blank_lines, open_zip, parse_relationships, read_zip_text,
    relationship_id, resolve_zip_path, xml_attr, xml_ref, xml_text, ImportError, ZipBytes,
};

const MAX_XML_DEPTH: usize = 512;

// ── PPTX ────────────────────────────────────────────────────────────────

pub(super) fn extract_pptx_text(bytes: &[u8]) -> Result<String, ImportError> {
    let mut archive = open_zip(bytes, "PPTX")?;
    let slide_paths = pptx_slide_paths(&mut archive)?;
    let mut chunks = Vec::new();
    for path in slide_paths {
        let xml = read_zip_text(&mut archive, &path, &format!("缺少幻灯片：{}", path))?;
        let text = parse_pptx_slide_xml(&xml)?;
        if !text.trim().is_empty() {
            chunks.push(text);
        }
    }
    if chunks.is_empty() {
        return Err(ImportError::NoTextLayer);
    }
    Ok(normalize_blank_lines(&chunks.join("\n\n")))
}

fn pptx_slide_paths(archive: &mut ZipBytes<'_>) -> Result<Vec<String>, ImportError> {
    let mut paths = Vec::new();
    if let Some(presentation) = read_optional_text(archive, "ppt/presentation.xml")? {
        if let Some(rels_xml) = read_optional_text(archive, "ppt/_rels/presentation.xml.rels")? {
            let rels = parse_relationships(&rels_xml)?;
            for rid in slide_rel_ids(&presentation)? {
                if let Some(target) = rels.get(&rid) {
                    if let Some(path) = resolve_zip_path("ppt", target) {
                        if archive.index_for_name(&path).is_some() && !paths.contains(&path) {
                            paths.push(path);
                        }
                    }
                }
            }
        }
    }
    if paths.is_empty() {
        let mut fallback: Vec<(u32, String)> = archive
            .file_names()
            .filter(|name| {
                name.starts_with("ppt/slides/slide")
                    && name.ends_with(".xml")
                    && !name.contains("/_rels/")
            })
            .filter_map(|name| trailing_number(name).map(|number| (number, name.to_string())))
            .collect();
        fallback.sort_by_key(|(number, name)| (*number, name.clone()));
        paths = fallback.into_iter().map(|(_, name)| name).collect();
    }
    if paths.is_empty() {
        return Err(ImportError::MalformedArchive(
            "PPTX 中没有找到幻灯片".to_string(),
        ));
    }
    Ok(paths)
}

/// 从 presentation.xml 的 `<p:sldIdLst>` 取关系 ID 顺序。
fn slide_rel_ids(xml: &str) -> Result<Vec<String>, ImportError> {
    let mut reader = Reader::from_str(xml);
    let mut ids = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(e.name().as_ref()) == b"sldId" {
                    if let Some(id) = relationship_id(&e) {
                        ids.push(id);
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
    Ok(ids)
}

fn parse_pptx_slide_xml(xml: &str) -> Result<String, ImportError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut out = String::new();
    let mut in_text = false;
    let mut depth: usize = 0;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(ImportError::MalformedArchive(
                        "XML 嵌套过深（超过 512 层）".to_string(),
                    ));
                }
                match local_name(e.name().as_ref()) {
                    b"t" => in_text = true,
                    b"br" => push_line_break(&mut out),
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => match local_name(e.name().as_ref()) {
                b"br" => push_line_break(&mut out),
                b"tab" => out.push('\t'),
                _ => {}
            },
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                match local_name(e.name().as_ref()) {
                    b"t" => in_text = false,
                    b"p" => push_paragraph_break(&mut out),
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if in_text {
                    out.push_str(&xml_text(&e)?);
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_text {
                    out.push_str(&xml_ref(&e)?);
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

// ── XLSX ────────────────────────────────────────────────────────────────

pub(super) fn extract_xlsx_text(bytes: &[u8]) -> Result<String, ImportError> {
    let mut archive = open_zip(bytes, "XLSX")?;
    let shared = match read_optional_text(&mut archive, "xl/sharedStrings.xml")? {
        Some(xml) => parse_shared_strings(&xml)?,
        None => Vec::new(),
    };
    let sheet_paths = xlsx_sheet_paths(&mut archive)?;
    let mut chunks = Vec::new();
    for path in sheet_paths {
        let xml = read_zip_text(&mut archive, &path, &format!("缺少工作表：{}", path))?;
        let text = parse_xlsx_sheet_xml(&xml, &shared)?;
        if !text.trim().is_empty() {
            chunks.push(text);
        }
    }
    if chunks.is_empty() {
        return Err(ImportError::NoTextLayer);
    }
    Ok(normalize_blank_lines(&chunks.join("\n\n")))
}

fn xlsx_sheet_paths(archive: &mut ZipBytes<'_>) -> Result<Vec<String>, ImportError> {
    let mut paths = Vec::new();
    if let Some(workbook) = read_optional_text(archive, "xl/workbook.xml")? {
        if let Some(rels_xml) = read_optional_text(archive, "xl/_rels/workbook.xml.rels")? {
            let rels = parse_relationships(&rels_xml)?;
            for rid in workbook_sheet_rel_ids(&workbook)? {
                if let Some(target) = rels.get(&rid) {
                    if let Some(path) = resolve_zip_path("xl", target) {
                        if archive.index_for_name(&path).is_some() && !paths.contains(&path) {
                            paths.push(path);
                        }
                    }
                }
            }
        }
    }
    if paths.is_empty() {
        let mut fallback: Vec<(u32, String)> = archive
            .file_names()
            .filter(|name| {
                name.starts_with("xl/worksheets/sheet")
                    && name.ends_with(".xml")
                    && !name.contains("/_rels/")
            })
            .filter_map(|name| trailing_number(name).map(|number| (number, name.to_string())))
            .collect();
        fallback.sort_by_key(|(number, name)| (*number, name.clone()));
        paths = fallback.into_iter().map(|(_, name)| name).collect();
    }
    if paths.is_empty() {
        return Err(ImportError::MalformedArchive(
            "XLSX 中没有找到工作表".to_string(),
        ));
    }
    Ok(paths)
}

fn workbook_sheet_rel_ids(xml: &str) -> Result<Vec<String>, ImportError> {
    let mut reader = Reader::from_str(xml);
    let mut ids = Vec::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(e.name().as_ref()) == b"sheet" {
                    if let Some(id) = relationship_id(&e) {
                        ids.push(id);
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
    Ok(ids)
}

fn read_optional_text(
    archive: &mut ZipBytes<'_>,
    name: &str,
) -> Result<Option<String>, ImportError> {
    if archive.index_for_name(name).is_none() {
        return Ok(None);
    }
    read_zip_text(archive, name, &format!("缺少 {}", name)).map(Some)
}

fn trailing_number(name: &str) -> Option<u32> {
    let file = name.rsplit('/').next()?.strip_suffix(".xml")?;
    let digits: String = file
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.chars().rev().collect::<String>().parse().ok()
}

/// 读取 `xl/sharedStrings.xml` 的 `<si>` 列表；富文本 `<r><t>` 拼接，
/// 注音 `<rPh>` 整段跳过。
fn parse_shared_strings(xml: &str) -> Result<Vec<String>, ImportError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut shared = Vec::new();
    let mut current = String::new();
    let mut in_si = false;
    let mut in_t = false;
    let mut skip_depth: usize = 0;
    let mut depth: usize = 0;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(ImportError::MalformedArchive(
                        "XML 嵌套过深（超过 512 层）".to_string(),
                    ));
                }
                if skip_depth > 0 {
                    skip_depth += 1;
                    continue;
                }
                let name = local_name(e.name().as_ref()).to_vec();
                match name.as_slice() {
                    b"si" => {
                        in_si = true;
                        current.clear();
                    }
                    b"rPh" => skip_depth = 1,
                    b"t" if in_si => in_t = true,
                    _ => {}
                }
            }
            Ok(Event::Empty(_)) => {}
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                if skip_depth > 0 {
                    skip_depth -= 1;
                    continue;
                }
                match local_name(e.name().as_ref()) {
                    b"t" => in_t = false,
                    b"si" => {
                        in_si = false;
                        shared.push(std::mem::take(&mut current));
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if skip_depth == 0 && in_si && in_t {
                    current.push_str(&xml_text(&e)?);
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if skip_depth == 0 && in_si && in_t {
                    current.push_str(&xml_ref(&e)?);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(ImportError::ParseFailed(format!("XML 解析失败：{}", e)));
            }
            _ => {}
        }
    }
    Ok(shared)
}

fn parse_xlsx_sheet_xml(xml: &str, shared: &[String]) -> Result<String, ImportError> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);

    let mut out = String::new();
    let mut row_cells: Vec<String> = Vec::new();
    let mut cell_type = String::new();
    let mut value_buf = String::new();
    let mut inline_buf = String::new();
    let mut in_cell = false;
    let mut in_value = false;
    let mut in_inline = false;
    let mut in_inline_text = false;
    let mut skip_depth: usize = 0;
    let mut depth: usize = 0;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                if depth > MAX_XML_DEPTH {
                    return Err(ImportError::MalformedArchive(
                        "XML 嵌套过深（超过 512 层）".to_string(),
                    ));
                }
                if skip_depth > 0 {
                    skip_depth += 1;
                    continue;
                }
                let name = local_name(e.name().as_ref()).to_vec();
                match name.as_slice() {
                    b"rPh" => skip_depth = 1,
                    b"c" => {
                        cell_type = xml_attr(&e, b"t").unwrap_or_default();
                        value_buf.clear();
                        inline_buf.clear();
                        in_value = false;
                        in_inline = false;
                        in_inline_text = false;
                        in_cell = true;
                    }
                    b"v" if in_cell => in_value = true,
                    b"is" if in_cell => in_inline = true,
                    b"t" if in_inline => in_inline_text = true,
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                if skip_depth > 0 {
                    continue;
                }
                if local_name(e.name().as_ref()) == b"c" {
                    // 空单元格不贡献文本
                }
            }
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                if skip_depth > 0 {
                    skip_depth -= 1;
                    continue;
                }
                match local_name(e.name().as_ref()) {
                    b"v" => in_value = false,
                    b"t" => in_inline_text = false,
                    b"is" => in_inline = false,
                    b"c" => {
                        if in_cell {
                            let value = match cell_type.as_str() {
                                "s" => {
                                    let index =
                                        value_buf.trim().parse::<usize>().map_err(|_| {
                                            ImportError::ParseFailed(format!(
                                                "XLSX 共享字符串索引无效：{}",
                                                value_buf
                                            ))
                                        })?;
                                    shared.get(index).cloned().ok_or_else(|| {
                                        ImportError::ParseFailed(format!(
                                            "XLSX 共享字符串索引越界：{}",
                                            index
                                        ))
                                    })?
                                }
                                "inlineStr" => {
                                    if inline_buf.is_empty() {
                                        std::mem::take(&mut value_buf)
                                    } else {
                                        inline_buf.clone()
                                    }
                                }
                                _ => value_buf.clone(),
                            };
                            if !value.is_empty() {
                                row_cells.push(value);
                            }
                            cell_type.clear();
                            value_buf.clear();
                            inline_buf.clear();
                            in_cell = false;
                            in_value = false;
                            in_inline = false;
                            in_inline_text = false;
                        }
                    }
                    b"row" if !row_cells.is_empty() => {
                        if !out.is_empty() {
                            out.push_str("\n\n");
                        }
                        out.push_str(&row_cells.join("\t"));
                        row_cells.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if skip_depth == 0 {
                    if in_value {
                        value_buf.push_str(&xml_text(&e)?);
                    } else if in_inline_text {
                        inline_buf.push_str(&xml_text(&e)?);
                    }
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if skip_depth == 0 {
                    if in_value {
                        value_buf.push_str(&xml_ref(&e)?);
                    } else if in_inline_text {
                        inline_buf.push_str(&xml_ref(&e)?);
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
    Ok(normalize_blank_lines(&out))
}

fn push_line_break(out: &mut String) {
    while out.ends_with(' ') || out.ends_with('\t') {
        out.pop();
    }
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
    use std::io::Write;

    fn build_zip(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, content) in entries {
                zip.start_file(*name, options).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn pptx_slides_follow_relationship_order() {
        let pres = r#"<?xml version="1.0"?>
<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"
  xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <p:sldIdLst>
    <p:sldId id="256" r:id="rId2"/>
    <p:sldId id="257" r:id="rId1"/>
  </p:sldIdLst>
</p:presentation>"#;
        let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="slide" Target="slides/slide1.xml"/>
  <Relationship Id="rId2" Type="slide" Target="slides/slide2.xml"/>
</Relationships>"#;
        let slide_first = r#"<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree>
          <p:sp><p:txBody><a:p><a:r><a:t>第一张</a:t></a:r></a:p></p:txBody></p:sp>
        </p:spTree></p:cSld></p:sld>"#;
        let slide_second = r#"<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree>
          <p:sp><p:txBody><a:p><a:r><a:t>第二张</a:t></a:r></a:p></p:txBody></p:sp>
        </p:spTree></p:cSld></p:sld>"#;
        let bytes = build_zip(&[
            ("ppt/presentation.xml", pres),
            ("ppt/_rels/presentation.xml.rels", rels),
            ("ppt/slides/slide1.xml", slide_first),
            ("ppt/slides/slide2.xml", slide_second),
        ]);
        let doc = import_document(&bytes, "deck.pptx").unwrap();
        assert_eq!(doc.format, DocFormat::Pptx);
        let pos_first = doc.text.find("第一张").unwrap();
        let pos_second = doc.text.find("第二张").unwrap();
        assert!(pos_second < pos_first, "应按关系表顺序（第二张在前）");
    }

    #[test]
    fn pptx_without_slides_is_rejected() {
        let bytes = build_zip(&[("docProps/core.xml", "<x/>")]);
        let err = import_document(&bytes, "empty.pptx").unwrap_err();
        assert!(matches!(err, ImportError::MalformedArchive(_)));
    }

    #[test]
    fn xlsx_shared_and_inline_strings_are_extracted() {
        let shared = r#"<?xml version="1.0"?>
<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <si><t>共享文本</t></si>
  <si><r><t>富</t></r><r><t>文本</t></r></si>
  <si><t>带注音</t><rPh sb="0" eb="1"><t>ルビ</t></rPh></si>
</sst>"#;
        let sheet = r#"<?xml version="1.0"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="s"><v>0</v></c>
      <c r="B1" t="s"><v>1</v></c>
      <c r="C1"><v>42</v></c>
    </row>
    <row r="2">
      <c r="A2" t="inlineStr"><is><t>内联文本</t></is></c>
      <c r="B2" t="str"><f>A1</f><v>缓存的字符串</v></c>
      <c r="C2" t="s"><v>2</v></c>
    </row>
  </sheetData>
</worksheet>"#;
        let workbook = r#"<?xml version="1.0"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
  xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        let bytes = build_zip(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", sheet),
        ]);
        let doc = import_document(&bytes, "book.xlsx").unwrap();
        assert_eq!(doc.format, DocFormat::Xlsx);
        assert!(doc.text.contains("共享文本\t富文本\t42"));
        assert!(doc.text.contains("内联文本\t缓存的字符串\t带注音"));
        assert!(!doc.text.contains("ルビ"));
        assert!(!doc.text.contains("A1"));
    }

    #[test]
    fn xlsx_out_of_range_shared_string_is_rejected() {
        let sheet = r#"<worksheet xmlns="x"><sheetData><row r="1"><c r="A1" t="s"><v>9</v></c></row></sheetData></worksheet>"#;
        let bytes = build_zip(&[("xl/worksheets/sheet1.xml", sheet)]);
        let err = import_document(&bytes, "bad.xlsx").unwrap_err();
        assert!(matches!(err, ImportError::ParseFailed(_)));
    }
}
