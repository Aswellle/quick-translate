// DOCX 适配器：只修改 word/document.xml 与页眉/页脚 XML 中的 <w:t> 文本。
// 段落内多个 run 的 <w:t> 合并为一个翻译单元，译文写入首个 <w:t>，
// 其余 <w:t> 清空；未修改的 OOXML 部件、关系、样式、图片原样保留。

use std::collections::{HashMap, HashSet};

use crate::domain::document_import::DocFormat;

use super::patch::{apply_spans, single_line, split_ws, unit_id};
use super::xml_patch::{attr_value, decode_xml_entities, escape_xml_text, scan_xml, XmlEvent};
use super::zip_patch::{
    list_entries, read_entries_text, read_entry, rebuild_zip, verify_untouched_parts,
};
use super::{
    base_capabilities, dedup_warnings, AdapterAnalysis, AdapterError, DocumentAdapter,
    DocumentManifest, DocumentWarning, ExportArtifact, ExportStats, PackagePartSummary, RawSpan,
    StructurePreservation, TextAnchor, TextRole, TextUnit,
};

pub(crate) static DOCX_ADAPTER: DocxAdapter = DocxAdapter;

pub(crate) struct DocxAdapter;

const MAIN_PART: &str = "word/document.xml";

const SKIP_ELEMENTS: &[&str] = &[
    "instrText",
    "delText",
    "txbxContent",
    "drawing",
    "pict",
    "object",
    "AlternateContent",
    "docPart",
    "del",
    "moveFrom",
    "oMath",
    "oMathPara",
    "commentReference",
    "footnoteReference",
    "endnoteReference",
];

#[derive(Default)]
struct ParaBuilder {
    spans: Vec<RawSpan>,
    text: String,
    heading: bool,
    list: bool,
    table: bool,
    link: bool,
    in_t: bool,
}

struct DocxExtractor<'a> {
    part: &'a str,
    header: bool,
    footer: bool,
    units: Vec<TextUnit>,
    warnings: Vec<DocumentWarning>,
    skip_depth: usize,
    table_depth: usize,
    link_depth: usize,
    paras: Vec<ParaBuilder>,
    dropped_text_boxes: usize,
    field_codes: usize,
    deleted: usize,
}

impl<'a> DocxExtractor<'a> {
    fn new(part: &'a str, header: bool, footer: bool) -> Self {
        Self {
            part,
            header,
            footer,
            units: Vec::new(),
            warnings: Vec::new(),
            skip_depth: 0,
            table_depth: 0,
            link_depth: 0,
            paras: Vec::new(),
            dropped_text_boxes: 0,
            field_codes: 0,
            deleted: 0,
        }
    }

    fn flush_para(
        units: &mut Vec<TextUnit>,
        part: &str,
        header: bool,
        footer: bool,
        para: &mut ParaBuilder,
    ) {
        if para.spans.is_empty() {
            para.text.clear();
            return;
        }
        let trimmed = split_ws(&para.text);
        if trimmed.text.is_empty() {
            para.spans.clear();
            para.text.clear();
            return;
        }
        let role = if para.heading {
            TextRole::Heading
        } else if para.link {
            TextRole::Link
        } else if para.table {
            TextRole::TableCell
        } else if para.list {
            TextRole::ListItem
        } else if header {
            TextRole::Header
        } else if footer {
            TextRole::Footer
        } else {
            TextRole::Body
        };
        let id = unit_id("docx", part, units.len());
        let spans = std::mem::take(&mut para.spans);
        let anchor = TextAnchor::TextSpans {
            part: part.to_string(),
            spans,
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
        para.text.clear();
    }

    fn on_event(&mut self, event: XmlEvent<'_>) -> Result<(), AdapterError> {
        match event {
            XmlEvent::Start {
                local,
                attrs,
                self_closing,
                ..
            } => {
                if SKIP_ELEMENTS.contains(&local.as_str()) {
                    if local == "instrText" {
                        self.field_codes += 1;
                    }
                    if local == "delText" || local == "del" {
                        self.deleted += 1;
                    }
                    if local == "txbxContent" {
                        self.dropped_text_boxes += 1;
                    }
                    if !self_closing {
                        self.skip_depth += 1;
                    }
                    return Ok(());
                }
                if local == "p" {
                    if !self_closing {
                        self.paras.push(ParaBuilder {
                            table: self.table_depth > 0,
                            ..Default::default()
                        });
                    }
                    return Ok(());
                }
                if self.skip_depth > 0 {
                    return Ok(());
                }
                match local.as_str() {
                    "pStyle" => {
                        if let Some(para) = self.paras.last_mut() {
                            if let Some(v) = attr_value(&attrs, "val") {
                                let lower = v.to_ascii_lowercase();
                                if lower.starts_with("heading") || lower == "title" {
                                    para.heading = true;
                                }
                            }
                        }
                    }
                    "numPr" => {
                        if let Some(para) = self.paras.last_mut() {
                            para.list = true;
                        }
                    }
                    "tbl" => {
                        if !self_closing {
                            self.table_depth += 1;
                        }
                    }
                    "hyperlink" => {
                        if let Some(para) = self.paras.last_mut() {
                            para.link = true;
                        }
                        if !self_closing {
                            self.link_depth += 1;
                        }
                    }
                    "t" => {
                        if !self_closing {
                            if let Some(para) = self.paras.last_mut() {
                                para.in_t = true;
                            }
                        }
                    }
                    "br" | "tab" | "cr" => {
                        // 段落内的换行/制表符保留原标签，在此切分翻译单元，
                        // 避免把译文整体挪到换行符之前。
                        if let Some(para) = self.paras.last_mut() {
                            if !para.spans.is_empty() {
                                let mut fresh = ParaBuilder {
                                    heading: para.heading,
                                    list: para.list,
                                    table: para.table,
                                    link: para.link,
                                    ..Default::default()
                                };
                                Self::flush_para(
                                    &mut self.units,
                                    self.part,
                                    self.header,
                                    self.footer,
                                    para,
                                );
                                std::mem::swap(para, &mut fresh);
                                para.heading = fresh.heading;
                                para.list = fresh.list;
                                para.table = fresh.table;
                                para.link = fresh.link;
                            }
                        }
                    }
                    _ => {}
                }
            }
            XmlEvent::End { local, .. } => {
                if SKIP_ELEMENTS.contains(&local.as_str()) {
                    if self.skip_depth > 0 {
                        self.skip_depth -= 1;
                    }
                    return Ok(());
                }
                if local == "p" {
                    if let Some(mut para) = self.paras.pop() {
                        Self::flush_para(
                            &mut self.units,
                            self.part,
                            self.header,
                            self.footer,
                            &mut para,
                        );
                    }
                    return Ok(());
                }
                if self.skip_depth > 0 {
                    return Ok(());
                }
                match local.as_str() {
                    "t" => {
                        if let Some(para) = self.paras.last_mut() {
                            para.in_t = false;
                        }
                    }
                    "tbl" => {
                        self.table_depth = self.table_depth.saturating_sub(1);
                    }
                    "hyperlink" => {
                        self.link_depth = self.link_depth.saturating_sub(1);
                    }
                    _ => {}
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.skip_depth > 0 {
                    return Ok(());
                }
                let in_t = self.paras.last().map(|p| p.in_t).unwrap_or(false);
                if !in_t {
                    return Ok(());
                }
                let decoded = decode_xml_entities(raw)?;
                if let Some(para) = self.paras.last_mut() {
                    para.spans.push(RawSpan {
                        start,
                        end,
                        raw: raw.to_string(),
                    });
                    para.text.push_str(&decoded);
                }
            }
            XmlEvent::CData { .. } => {}
        }
        Ok(())
    }
}

fn discover_parts(source: &[u8]) -> Result<(Vec<String>, Vec<PackagePartSummary>), AdapterError> {
    let entries = list_entries(source)?;
    let mut names: Vec<String> = entries
        .iter()
        .filter(|e| e.role != "directory")
        .map(|e| e.path.clone())
        .collect();
    names.retain(|n| n != MAIN_PART);
    if !entries.iter().any(|e| e.path == MAIN_PART) {
        return Err(AdapterError::MalformedArchive(
            "DOCX 缺少 word/document.xml".to_string(),
        ));
    }
    let mut text_parts = vec![MAIN_PART.to_string()];
    let mut headers = Vec::new();
    for name in &names {
        if name.starts_with("word/header") && name.ends_with(".xml") && !name.contains("_rels/") {
            headers.push(name.clone());
        }
    }
    headers.sort();
    text_parts.extend(headers);
    let mut footers = Vec::new();
    for name in &names {
        if name.starts_with("word/footer") && name.ends_with(".xml") && !name.contains("_rels/") {
            footers.push(name.clone());
        }
    }
    footers.sort();
    text_parts.extend(footers);
    let has_vba = names.iter().any(|n| n.ends_with("vbaProject.bin"));
    let has_notes = names
        .iter()
        .any(|n| n == "word/footnotes.xml" || n == "word/endnotes.xml" || n == "word/comments.xml");
    let mut parts = entries;
    for part in &mut parts {
        if text_parts.contains(&part.path) {
            part.role = "docx_xml_text".to_string();
        } else if part.role != "directory" {
            part.role = "preserved".to_string();
        }
    }
    // 通过主部件角色旁路传递两个附加标记，避免为摘要再包一层结构。
    if has_notes {
        if let Some(p) = parts.iter_mut().find(|p| p.path == MAIN_PART) {
            p.role = "docx_xml_text+notes".to_string();
        }
    }
    if has_vba {
        if let Some(p) = parts.iter_mut().find(|p| p.path == MAIN_PART) {
            p.role.push_str("+vba");
        }
    }
    Ok((text_parts, parts))
}

fn extract_part(
    xml: &str,
    part: &str,
    header: bool,
    footer: bool,
) -> Result<(Vec<TextUnit>, Vec<DocumentWarning>), AdapterError> {
    let mut extractor = DocxExtractor::new(part, header, footer);
    scan_xml(xml, |event| extractor.on_event(event))?;
    let mut warnings = extractor.warnings;
    if extractor.dropped_text_boxes > 0 {
        warnings.push(DocumentWarning::new(
            "docx_textbox_preserved",
            "文本框/图形中的文字保持原样，不参与翻译",
        ));
    }
    if extractor.field_codes > 0 {
        warnings.push(DocumentWarning::new(
            "docx_fields_preserved",
            "域代码保持原样，仅翻译域显示结果",
        ));
    }
    if extractor.deleted > 0 {
        warnings.push(DocumentWarning::new(
            "docx_tracked_deletions_preserved",
            "修订删除内容与批注保持原样，不参与翻译",
        ));
    }
    Ok((extractor.units, warnings))
}

impl DocumentAdapter for DocxAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Docx
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        let (text_parts, parts) = discover_parts(source)?;
        let sources = read_entries_text(source, &text_parts)?;
        let mut units = Vec::new();
        let mut warnings = Vec::new();
        for (i, part) in text_parts.iter().enumerate() {
            let xml = sources
                .get(part)
                .ok_or_else(|| AdapterError::MalformedArchive(format!("缺少部件：{}", part)))?;
            let header = part.starts_with("word/header");
            let footer = part.starts_with("word/footer");
            let _ = i;
            let (part_units, part_warnings) = extract_part(xml, part, header, footer)?;
            units.extend(part_units);
            warnings.extend(part_warnings);
        }
        let mut caps = base_capabilities(
            "docx",
            DocFormat::Docx,
            StructurePreservation::Full,
            true,
            true,
            "docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        );
        caps.supported_parts = vec![
            "正文段落".to_string(),
            "表格".to_string(),
            "列表".to_string(),
            "超链接文字".to_string(),
            "页眉页脚".to_string(),
        ];
        caps.skipped_parts = vec![
            "域代码".to_string(),
            "修订删除内容".to_string(),
            "批注与脚注尾注".to_string(),
            "文本框/图形".to_string(),
            "样式与图片".to_string(),
        ];
        if parts.iter().any(|p| p.role.contains("+vba")) {
            warnings.push(DocumentWarning::new(
                "docx_macros_preserved",
                "文档中的宏代码保持原样，不会执行",
            ));
        }
        if parts.iter().any(|p| p.role.contains("+notes")) {
            warnings.push(DocumentWarning::new(
                "docx_notes_preserved",
                "脚注、尾注与批注保持原样，不参与翻译",
            ));
        }
        warnings.push(DocumentWarning::new(
            "docx_reflow",
            "译文长度变化可能引起换行与分页变化；复杂桌面排版请用 Office 打开核对",
        ));
        Ok(AdapterAnalysis {
            capabilities: caps,
            parts,
            warnings: dedup_warnings(warnings),
            units,
        })
    }

    fn rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        units: &[TextUnit],
        translations: &[Option<String>],
    ) -> Result<ExportArtifact, AdapterError> {
        let mut per_part = group_patches(units, translations)?;
        let part_names: Vec<String> = per_part.keys().cloned().collect();
        let sources = read_entries_text(source, &part_names)?;
        let mut replacements: HashMap<String, Vec<u8>> = HashMap::new();
        for part in part_names {
            let source_xml = sources
                .get(&part)
                .ok_or_else(|| AdapterError::InvalidAnchor(format!("缺少部件：{}", part)))?;
            let (spans, repls) = per_part.remove(&part).unwrap();
            let patched = apply_spans(source_xml, &spans, &repls, &part)?;
            // 写回前验证修订后的 XML 仍然结构完整、无 DTD/实体注入。
            scan_xml(&patched, |_| Ok(()))?;
            replacements.insert(part, patched.into_bytes());
        }
        let bytes = rebuild_zip(source, &replacements)?;
        Ok(ExportArtifact {
            extension: manifest.export_extension.clone(),
            mime_type: manifest.mime_type.clone(),
            bytes,
            structure_preservation: StructurePreservation::Full,
            warnings: manifest.warnings.clone(),
            stats: ExportStats::default_for(units.len()),
        })
    }

    fn validate_rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        rebuilt: &[u8],
    ) -> Result<(), AdapterError> {
        let modified: HashSet<String> = manifest
            .parts
            .iter()
            .filter(|p| p.role.starts_with("docx_xml_text"))
            .map(|p| p.path.clone())
            .collect();
        verify_untouched_parts(source, rebuilt, &modified)?;
        for part in &modified {
            let xml = String::from_utf8(read_entry(rebuilt, part)?)
                .map_err(|_| AdapterError::ExportFailed(format!("{} 不是有效 UTF-8", part)))?;
            scan_xml(&xml, |_| Ok(()))?;
        }
        Ok(())
    }

    fn export_extension(&self, source_name: &str) -> Option<String> {
        let ext = super::extension_of(source_name);
        if ext.is_empty() {
            Some("docx".to_string())
        } else {
            Some(ext)
        }
    }
}

pub(super) type PartPatches = HashMap<String, (Vec<RawSpan>, Vec<String>)>;

pub(super) fn group_patches(
    units: &[TextUnit],
    translations: &[Option<String>],
) -> Result<PartPatches, AdapterError> {
    let mut per_part: PartPatches = HashMap::new();
    for (unit, translation) in units.iter().zip(translations.iter()) {
        let Some(translated) = translation else {
            continue;
        };
        let TextAnchor::TextSpans { part, spans } = &unit.anchor else {
            return Err(AdapterError::InvalidAnchor(
                "XML 文本单元锚点类型错误".to_string(),
            ));
        };
        if spans.is_empty() {
            return Err(AdapterError::InvalidAnchor(format!(
                "单元 {} 缺少文本片段",
                unit.id
            )));
        }
        let escaped = escape_xml_text(&single_line(translated));
        let mut repls = vec![String::new(); spans.len()];
        repls[0] = format!("{}{}{}", unit.leading_ws, escaped, unit.trailing_ws);
        let entry = per_part.entry(part.clone()).or_default();
        entry.0.extend(spans.iter().cloned());
        entry.1.extend(repls);
    }
    Ok(per_part)
}

impl ExportStats {
    pub(super) fn default_for(total_units: usize) -> Self {
        Self {
            total_units,
            translated_units: 0,
            retained_units: 0,
            failed_units: 0,
            bytes: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::StructuredDocument;
    use super::super::UnitResult;
    use std::io::Write;

    fn build_docx(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, content) in entries {
                zip.start_file(*name, options).unwrap();
                zip.write_all(content).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn docx_round_trip_preserves_untouched_parts_and_translates_headers() {
        let document = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Title</w:t></w:r></w:p>
<w:p><w:r><w:t xml:space="preserve">Hello </w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>world</w:t></w:r><w:r><w:t>!</w:t></w:r></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Cell &amp; more</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:p><w:r><w:instrText> PAGE </w:instrText></w:r><w:r><w:t>ignored?</w:t></w:r></w:p>
<w:p><w:del><w:r><w:delText>deleted</w:delText></w:r></w:del><w:r><w:t>kept</w:t></w:r></w:p>
</w:body></w:document>"#;
        let header = r#"<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:p><w:r><w:t>Header text</w:t></w:r></w:p></w:hdr>"#;
        let media = [1u8, 2, 3, 4, 200, 250, 0, 255];
        let bytes = build_docx(&[
            ("[Content_Types].xml", b"<Types/>"),
            ("word/document.xml", document.as_bytes()),
            ("word/header1.xml", header.as_bytes()),
            ("word/_rels/document.xml.rels", b"<Relationships/>"),
            ("word/media/image1.png", &media),
        ]);
        let doc = StructuredDocument::analyze(&bytes, "a.docx").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Title"));
        assert!(texts.contains(&"Hello world!"));
        assert!(texts.contains(&"Cell & more"));
        assert!(texts.contains(&"Header text"));
        assert!(texts.contains(&"kept"));
        assert!(!texts.iter().any(|t| t.contains("PAGE")));
        assert!(!texts.iter().any(|t| t.contains("deleted")));
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译:{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let out = StructuredDocument::analyze(&artifact.bytes, "out.docx").unwrap();
        let out_texts: Vec<_> = out.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(out_texts.contains(&"译:Hello world!"));
        assert!(out_texts.contains(&"译:Header text"));
        // 未修改部件逐字节保留
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(artifact.bytes)).unwrap();
        let mut img = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name("word/media/image1.png").unwrap(),
            &mut img,
        )
        .unwrap();
        assert_eq!(img, media);
        let rels = String::from_utf8({
            let mut v = Vec::new();
            std::io::Read::read_to_end(
                &mut archive.by_name("word/_rels/document.xml.rels").unwrap(),
                &mut v,
            )
            .unwrap();
            v
        })
        .unwrap();
        assert_eq!(rels, "<Relationships/>");
    }

    #[test]
    fn docx_rejects_dtd_and_invalid_anchor() {
        let bad = build_docx(&[("word/document.xml", b"<!DOCTYPE foo><w:document/>")]);
        assert!(StructuredDocument::analyze(&bad, "bad.docx").is_err());

        let good = build_docx(&[(
            "word/document.xml",
            br#"<w:document xmlns:w="x"><w:body><w:p><w:r><w:t>Hi</w:t></w:r></w:p></w:body></w:document>"#,
        )]);
        let doc = StructuredDocument::analyze(&good, "a.docx").unwrap();
        let mut results = vec![UnitResult::done(&doc.units[0], "Hi there")];
        results[0].source_text = "tampered".to_string();
        assert!(doc.rebuild(&results).is_err());
    }

    #[test]
    fn docx_accepts_strict_ooxml_namespace() {
        let strict_ns = "http://purl.oclc.org/ooxml/wordprocessingml/main";
        let document = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="{strict_ns}"><w:body>
<w:p><w:pPr><w:pStyle w:val="Title"/></w:pPr><w:r><w:t>Strict text</w:t></w:r></w:p>
</w:body></w:document>"#
        );
        let content_types = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
        let bytes = build_docx(&[
            ("[Content_Types].xml", content_types.as_bytes()),
            ("word/document.xml", document.as_bytes()),
        ]);
        let doc = StructuredDocument::analyze(&bytes, "strict.docx").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "Strict text");
        let results = vec![UnitResult::done(&doc.units[0], "严格文本")];
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive =
            zip::ZipArchive::new(std::io::Cursor::new(artifact.bytes.as_slice())).unwrap();
        let mut out_xml = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("word/document.xml").unwrap(),
            &mut out_xml,
        )
        .unwrap();
        assert!(out_xml.contains(strict_ns));
        assert!(out_xml.contains("严格文本"));
        let reanalyzed = StructuredDocument::analyze(&artifact.bytes, "out.docx").unwrap();
        assert_eq!(reanalyzed.units[0].source_text, "严格文本");
    }
}
