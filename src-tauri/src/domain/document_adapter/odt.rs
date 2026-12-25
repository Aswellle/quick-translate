// ODT 适配器：在 content.xml 与 styles.xml 的页眉/页脚中，按 <text:p>/<text:h>
// 段落聚合文本节点并写回。除正文、表格、列表、链接、页眉页脚外，也翻译
// 脚注/尾注正文（<text:note-body>）与批注正文（<office:annotation>），插入修订
// 文字位于正文流中随段落翻译；脚注/尾注编号、批注作者/日期、删除修订的历史原文
// 与样式/图片/嵌入对象等保持原样。

use std::collections::{HashMap, HashSet};

use crate::domain::document_import::DocFormat;

use super::docx::group_patches;
use super::patch::{apply_spans, split_ws, unit_id};
use super::xml_patch::{decode_xml_entities, scan_xml, XmlEvent};
use super::zip_patch::{
    list_entries, read_entries_text, read_entry, rebuild_zip, verify_mimetype,
    verify_untouched_parts,
};
use super::{
    base_capabilities, dedup_warnings, AdapterAnalysis, AdapterError, DocumentAdapter,
    DocumentManifest, DocumentWarning, ExportArtifact, RawSpan, StructurePreservation, TextAnchor,
    TextRole, TextUnit,
};

pub(crate) static ODT_ADAPTER: OdtAdapter = OdtAdapter;

pub(crate) struct OdtAdapter;

const ODT_MIMETYPE: &str = "application/vnd.oasis.opendocument.text";
const CONTENT_PART: &str = "content.xml";
const STYLES_PART: &str = "styles.xml";

const SKIP_ELEMENTS: &[&str] = &[
    "tracked-changes",
    "deletion",
    "index-body",
    "table-of-content",
    "alphabetical-index",
    "alphabetical-index-auto-mark-file",
    "illustration-index",
    "object-index",
    "user-index",
    "bibliography",
    "drawing",
    "frame",
    "sequence-decl",
];

/// 批注（<office:annotation>）内部的作者/日期/姓名首字母元数据标签，仅当处于
/// 批注内时跳过，避免修改作者与批注时间戳。
const ANNOTATION_META_ELEMENTS: &[&str] = &["creator", "date", "initials", "creator-initials"];

#[derive(Default)]
struct ParaBuilder {
    spans: Vec<RawSpan>,
    text: String,
    heading: bool,
    table: bool,
    list: bool,
    link: bool,
    header: bool,
    footer: bool,
    note: bool,
    /// 段落创建时所在的批注嵌套深度；文本事件只归入深度一致的段落，避免把
    /// 嵌在外层 <text:p> 里的批注编号/元数据混进正文段落。
    annotation_depth: usize,
}

struct OdtExtractor<'a> {
    part: &'a str,
    styles_part: bool,
    units: Vec<TextUnit>,
    warnings: Vec<DocumentWarning>,
    skip_depth: usize,
    note_body_depth: usize,
    note_citation_depth: usize,
    annotation_depth: usize,
    annotation_meta_depth: usize,
    table_depth: usize,
    list_depth: usize,
    link_depth: usize,
    header_depth: usize,
    footer_depth: usize,
    paras: Vec<ParaBuilder>,
    dropped_frames: usize,
    dropped_tracked_changes: usize,
}

impl<'a> OdtExtractor<'a> {
    fn new(part: &'a str, styles_part: bool) -> Self {
        Self {
            part,
            styles_part,
            units: Vec::new(),
            warnings: Vec::new(),
            skip_depth: 0,
            note_body_depth: 0,
            note_citation_depth: 0,
            annotation_depth: 0,
            annotation_meta_depth: 0,
            table_depth: 0,
            list_depth: 0,
            link_depth: 0,
            header_depth: 0,
            footer_depth: 0,
            paras: Vec::new(),
            dropped_frames: 0,
            dropped_tracked_changes: 0,
        }
    }

    fn flush_para(units: &mut Vec<TextUnit>, part: &str, para: &mut ParaBuilder) {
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
        } else if para.header {
            TextRole::Header
        } else if para.footer {
            TextRole::Footer
        } else {
            TextRole::Body
        };
        let id = unit_id("odt", part, units.len());
        let spans = std::mem::take(&mut para.spans);
        units.push(TextUnit::new(
            id,
            units.len(),
            role,
            part,
            trimmed.text,
            trimmed.leading,
            trimmed.trailing,
            TextAnchor::TextSpans {
                part: part.to_string(),
                spans,
            },
        ));
        para.text.clear();
    }

    fn on_event(&mut self, event: XmlEvent<'_>) -> Result<(), AdapterError> {
        match event {
            XmlEvent::Start {
                local,
                self_closing,
                ..
            } => {
                if SKIP_ELEMENTS.contains(&local.as_str()) {
                    if local == "frame" || local == "drawing" {
                        self.dropped_frames += 1;
                    } else if local == "tracked-changes" || local == "deletion" {
                        self.dropped_tracked_changes += 1;
                    }
                    if !self_closing {
                        self.skip_depth += 1;
                    }
                    return Ok(());
                }
                if self.skip_depth > 0 {
                    return Ok(());
                }
                if !self_closing {
                    match local.as_str() {
                        "note-body" => self.note_body_depth += 1,
                        "note-citation" => self.note_citation_depth += 1,
                        "annotation" => self.annotation_depth += 1,
                        _ => {}
                    }
                }
                if self.annotation_depth > 0 && ANNOTATION_META_ELEMENTS.contains(&local.as_str()) {
                    if !self_closing {
                        self.annotation_meta_depth += 1;
                    }
                    return Ok(());
                }
                if self.annotation_meta_depth > 0 {
                    return Ok(());
                }
                let is_para = local == "p" || local == "h";
                if is_para {
                    if !self_closing {
                        let allow =
                            !self.styles_part || self.header_depth > 0 || self.footer_depth > 0;
                        if allow {
                            self.paras.push(ParaBuilder {
                                heading: local == "h",
                                table: self.table_depth > 0,
                                list: self.list_depth > 0,
                                link: self.link_depth > 0,
                                header: self.header_depth > 0,
                                footer: self.footer_depth > 0,
                                note: self.note_body_depth > 0,
                                annotation_depth: self.annotation_depth,
                                ..Default::default()
                            });
                        } else {
                            // 用占位空段落维持 p/h 的栈深度，避免嵌套错位。
                            self.paras.push(ParaBuilder {
                                heading: false,
                                annotation_depth: self.annotation_depth,
                                ..Default::default()
                            });
                        }
                    }
                    return Ok(());
                }
                match local.as_str() {
                    "table" => {
                        if !self_closing {
                            self.table_depth += 1;
                        }
                    }
                    "list" | "list-item" | "list-header" => {
                        if !self_closing {
                            self.list_depth += 1;
                        }
                    }
                    "a" => {
                        if let Some(para) = self.paras.last_mut() {
                            para.link = true;
                        }
                        if !self_closing {
                            self.link_depth += 1;
                        }
                    }
                    "header" | "header-left" | "header-first" => {
                        if !self_closing && self.styles_part {
                            self.header_depth += 1;
                        }
                    }
                    "footer" | "footer-left" | "footer-first" => {
                        if !self_closing && self.styles_part {
                            self.footer_depth += 1;
                        }
                    }
                    // 空白/制表/换行标签保留原样，在此切分翻译片段。
                    "s" | "tab" | "line-break" if self.paras.len() == 1 => {
                        let Some(para) = self.paras.last_mut() else {
                            return Ok(());
                        };
                        if para.spans.is_empty() {
                            return Ok(());
                        }
                        let mut fresh = ParaBuilder {
                            heading: para.heading,
                            table: para.table,
                            list: para.list,
                            link: para.link,
                            header: para.header,
                            footer: para.footer,
                            note: para.note,
                            annotation_depth: para.annotation_depth,
                            ..Default::default()
                        };
                        Self::flush_para(&mut self.units, self.part, para);
                        std::mem::swap(para, &mut fresh);
                        para.heading = fresh.heading;
                        para.table = fresh.table;
                        para.list = fresh.list;
                        para.link = fresh.link;
                        para.header = fresh.header;
                        para.footer = fresh.footer;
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
                if self.skip_depth > 0 {
                    return Ok(());
                }
                if self.annotation_meta_depth > 0 {
                    if ANNOTATION_META_ELEMENTS.contains(&local.as_str()) {
                        self.annotation_meta_depth -= 1;
                    }
                    return Ok(());
                }
                let is_para = local == "p" || local == "h";
                if is_para {
                    if let Some(mut para) = self.paras.pop() {
                        Self::flush_para(&mut self.units, self.part, &mut para);
                    }
                    return Ok(());
                }
                match local.as_str() {
                    "note-body" => {
                        self.note_body_depth = self.note_body_depth.saturating_sub(1);
                    }
                    "note-citation" => {
                        self.note_citation_depth = self.note_citation_depth.saturating_sub(1);
                    }
                    "annotation" => {
                        self.annotation_depth = self.annotation_depth.saturating_sub(1);
                    }
                    "table" => self.table_depth = self.table_depth.saturating_sub(1),
                    "list" | "list-item" | "list-header" => {
                        self.list_depth = self.list_depth.saturating_sub(1)
                    }
                    "a" => self.link_depth = self.link_depth.saturating_sub(1),
                    "header" | "header-left" | "header-first" => {
                        self.header_depth = self.header_depth.saturating_sub(1)
                    }
                    "footer" | "footer-left" | "footer-first" => {
                        self.footer_depth = self.footer_depth.saturating_sub(1)
                    }
                    _ => {}
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.skip_depth > 0
                    || self.note_citation_depth > 0
                    || self.annotation_meta_depth > 0
                {
                    return Ok(());
                }
                let Some(para) = self.paras.last_mut() else {
                    return Ok(());
                };
                // 外层 <text:p> 中嵌入的脚注正文、批注正文（或反之）不混入当前段落；
                // 脚注编号（note-citation）与批注元数据上面已跳过。
                if para.annotation_depth != self.annotation_depth
                    || (self.note_body_depth > 0) != para.note
                {
                    return Ok(());
                }
                if self.styles_part && self.header_depth == 0 && self.footer_depth == 0 {
                    return Ok(());
                }
                let decoded = decode_xml_entities(raw)?;
                para.spans.push(RawSpan {
                    start,
                    end,
                    raw: raw.to_string(),
                });
                para.text.push_str(&decoded);
            }
            XmlEvent::CData { .. } => {}
        }
        Ok(())
    }
}

fn extract_part(
    xml: &str,
    part: &str,
    styles_part: bool,
) -> Result<(Vec<TextUnit>, Vec<DocumentWarning>), AdapterError> {
    let mut extractor = OdtExtractor::new(part, styles_part);
    scan_xml(xml, |event| extractor.on_event(event))?;
    let mut warnings = extractor.warnings;
    if extractor.dropped_frames > 0 {
        warnings.push(DocumentWarning::new(
            "odt_frames_preserved",
            "文本框、图形与嵌入对象中的内容保持原样，不参与翻译",
        ));
    }
    if extractor.dropped_tracked_changes > 0 {
        warnings.push(DocumentWarning::new(
            "odt_tracked_changes_preserved",
            "修订插入文字随正文翻译；修订删除的历史原文与修订记录元数据保持原样，不参与翻译",
        ));
    }
    Ok((extractor.units, warnings))
}

impl DocumentAdapter for OdtAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Odt
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        verify_mimetype(source, ODT_MIMETYPE)?;
        let mut parts = list_entries(source)?;
        let existing: HashSet<String> = parts
            .iter()
            .filter(|p| p.role != "directory")
            .map(|p| p.path.clone())
            .collect();
        if !existing.contains(CONTENT_PART) {
            return Err(AdapterError::MalformedArchive(
                "ODT 缺少 content.xml".to_string(),
            ));
        }
        let has_styles = existing.contains(STYLES_PART);
        let mut xml_parts = vec![CONTENT_PART.to_string()];
        if has_styles {
            xml_parts.push(STYLES_PART.to_string());
        }
        for p in &mut parts {
            if p.path == CONTENT_PART || p.path == STYLES_PART {
                p.role = "odt_xml_text".to_string();
            } else if p.path == "mimetype" {
                p.role = "odt_mimetype".to_string();
            } else if p.role != "directory" {
                p.role = "preserved".to_string();
            }
        }
        let sources = read_entries_text(source, &xml_parts)?;
        let mut units = Vec::new();
        let mut warnings = Vec::new();
        for part in &xml_parts {
            let xml = sources
                .get(part)
                .ok_or_else(|| AdapterError::MalformedArchive(format!("缺少部件：{}", part)))?;
            let (part_units, part_warnings) = extract_part(xml, part, part == STYLES_PART)?;
            units.extend(part_units);
            warnings.extend(part_warnings);
        }
        warnings.push(DocumentWarning::new(
            "odt_reflow",
            "译文长度变化可能引起换行与分页变化；请用 LibreOffice 或 WPS 打开核对",
        ));
        let caps = base_capabilities(
            "odt",
            DocFormat::Odt,
            StructurePreservation::Full,
            true,
            true,
            "odt",
            ODT_MIMETYPE,
        );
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
            stats: super::ExportStats::default_for(units.len()),
        })
    }

    fn validate_rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        rebuilt: &[u8],
    ) -> Result<(), AdapterError> {
        verify_mimetype(rebuilt, ODT_MIMETYPE)?;
        let modified: HashSet<String> = manifest
            .parts
            .iter()
            .filter(|p| p.role == "odt_xml_text")
            .map(|p| p.path.clone())
            .collect();
        verify_untouched_parts(source, rebuilt, &modified)?;
        for part in &modified {
            if read_rebuilt_part_exists(rebuilt, part)? {
                let xml = String::from_utf8(read_entry(rebuilt, part)?)
                    .map_err(|_| AdapterError::ExportFailed(format!("{} 不是有效 UTF-8", part)))?;
                scan_xml(&xml, |_| Ok(()))?;
            }
        }
        Ok(())
    }

    fn export_extension(&self, source_name: &str) -> Option<String> {
        let ext = super::extension_of(source_name);
        if ext.is_empty() {
            Some("odt".to_string())
        } else {
            Some(ext)
        }
    }
}

fn read_rebuilt_part_exists(source: &[u8], name: &str) -> Result<bool, AdapterError> {
    let entries = list_entries(source)?;
    Ok(entries.iter().any(|e| e.path == name))
}

#[cfg(test)]
mod tests {
    use super::super::{StructuredDocument, UnitResult};
    use std::io::Write;

    fn build_odt(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            // mimetype 必须第一项且不压缩
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            zip.start_file("mimetype", stored).unwrap();
            zip.write_all(b"application/vnd.oasis.opendocument.text")
                .unwrap();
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
    fn odt_round_trip_preserves_structure_and_mimetype() {
        let content = r#"<?xml version="1.0"?><office:document-content xmlns:office="o" xmlns:text="t" xmlns:table="tb"><office:body><office:text>
<text:h text:outline-level="1">Heading</text:h>
<text:p>Hello <text:span>styled</text:span> world</text:p>
<text:list><text:list-item><text:p>Item</text:p></text:list-item></text:list>
<table:table><table:table-row><table:table-cell><text:p>Cell</text:p></table:table-cell></table:table-row></table:table>
<text:p><text:a xlink:href="https://example.com">Link text</text:a></text:p>
<text:p>Before<text:note><text:note-body><text:p>Note</text:p></text:note-body></text:note></text:p>
</office:text></office:body></office:document-content>"#;
        let styles = r#"<office:document-styles xmlns:office="o" xmlns:style="st" xmlns:text="t"><office:styles/><office:master-styles><style:master-page><style:header><text:p>Header</text:p></style:header><style:footer><text:p>Footer</text:p></style:footer></style:master-page></office:master-styles></office:document-styles>"#;
        let bytes = build_odt(&[
            ("content.xml", content),
            ("styles.xml", styles),
            ("Pictures/a.png", "PNGDATA"),
        ]);
        let doc = StructuredDocument::analyze(&bytes, "doc.odt").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Heading"));
        assert!(texts.contains(&"Hello styled world"));
        assert!(texts.contains(&"Item"));
        assert!(texts.contains(&"Cell"));
        assert!(texts.contains(&"Link text"));
        assert!(texts.contains(&"Header"));
        assert!(texts.contains(&"Footer"));
        assert!(texts.contains(&"Note"), "脚注正文应参与翻译：{texts:?}");
        assert!(
            texts.contains(&"Before"),
            "脚注正文不得混入外层正文段落：{texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t.contains("Before") && t.contains("Note")),
            "外层正文与脚注应拆分为独立单元：{texts:?}"
        );
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
        {
            let first = archive.by_index(0).unwrap();
            assert_eq!(first.name(), "mimetype");
            assert_eq!(first.compression(), zip::CompressionMethod::Stored);
        }
        let mut pic = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("Pictures/a.png").unwrap(), &mut pic)
            .unwrap();
        assert_eq!(pic, "PNGDATA");
        let out = StructuredDocument::analyze(&artifact.bytes, "out.odt").unwrap();
        let out_texts: Vec<_> = out.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(out_texts.contains(&"译Heading"));
        assert!(out_texts.contains(&"译Header"));
    }

    #[test]
    fn odt_rejects_wrong_mimetype() {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            zip.start_file("mimetype", stored).unwrap();
            zip.write_all(b"application/zip").unwrap();
            zip.start_file("content.xml", stored).unwrap();
            zip.write_all(b"<x><p>Hi</p></x>").unwrap();
            zip.finish().unwrap();
        }
        assert!(StructuredDocument::analyze(&buf, "bad.odt").is_err());
    }

    fn part_bytes(bytes: &[u8], name: &str) -> Vec<u8> {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut out = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name(name).expect("part should exist"),
            &mut out,
        )
        .unwrap();
        out
    }

    #[test]
    fn odt_translates_footnote_endnote_and_comment_bodies_preserving_citations_and_metadata() {
        let content = r#"<?xml version="1.0"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:meta="urn:oasis:names:tc:opendocument:xmlns:meta:1.0"><office:body><office:text>
<text:p>Intro sentence<text:note text:id="ftn1" text:note-class="footnote"><text:note-citation>1</text:note-citation><text:note-body><text:p>Footnote first para</text:p><text:p>Footnote second para</text:p></text:note-body></text:note> middle<text:note text:id="end1" text:note-class="endnote"><text:note-citation>iv</text:note-citation><text:note-body><text:p>Endnote body text</text:p></text:note-body></text:note> tail.</text:p>
<text:p>With comment<office:annotation office:name="__Anno_1" dc:creator="Alice Reviewer" dc:date="2026-01-02T03:04:05"><meta:creator-initials>AR</meta:creator-initials><text:p>Comment paragraph one</text:p><text:p>Comment paragraph two</text:p></office:annotation> end.</text:p>
</office:text></office:body></office:document-content>"#;
        let bytes = build_odt(&[
            ("content.xml", content),
            ("Pictures/keep.png", "PNG-BYTES"),
            ("settings.xml", "<office:document-settings/>"),
        ]);
        let doc = StructuredDocument::analyze(&bytes, "notes.odt").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        for expected in [
            "Intro sentence middle tail.",
            "Footnote first para",
            "Footnote second para",
            "Endnote body text",
            "With comment end.",
            "Comment paragraph one",
            "Comment paragraph two",
        ] {
            assert!(texts.contains(&expected), "缺少单元 {expected}：{texts:?}");
        }
        for forbidden in ["1", "iv", "Alice Reviewer", "2026-01-02T03:04:05", "AR"] {
            assert!(
                !texts.contains(&forbidden),
                "编号或批注元数据不得进入翻译单元：{forbidden} in {texts:?}"
            );
        }

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[译] {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert_eq!(
            part_bytes(&artifact.bytes, "Pictures/keep.png"),
            b"PNG-BYTES".to_vec()
        );
        assert_eq!(
            part_bytes(&artifact.bytes, "settings.xml"),
            b"<office:document-settings/>".to_vec()
        );
        let out_xml = String::from_utf8(part_bytes(&artifact.bytes, "content.xml")).unwrap();
        assert!(out_xml.contains("<text:note-citation>1</text:note-citation>"));
        assert!(out_xml.contains("<text:note-citation>iv</text:note-citation>"));
        assert!(out_xml.contains("dc:creator=\"Alice Reviewer\""));
        assert!(out_xml.contains("<text:note-body><text:p>[译] Footnote first para</text:p>"));
        assert!(out_xml.contains("dc:date=\"2026-01-02T03:04:05\""));

        let re = StructuredDocument::analyze(&artifact.bytes, "out.odt").unwrap();
        assert_eq!(re.units.len(), doc.units.len());
        assert!(re
            .units
            .iter()
            .any(|u| u.source_text == "[译] Comment paragraph one"));
        assert!(re
            .units
            .iter()
            .any(|u| u.source_text == "[译] Footnote second para"));
    }

    #[test]
    fn odt_translates_inserted_revisions_and_preserves_deletions_with_warning() {
        let content = r#"<?xml version="1.0"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:xml="http://www.w3.org/XML/1998/namespace"><office:body><office:text>
<text:tracked-changes><text:changed-region xml:id="r1"><text:insertion><office:change-info><dc:creator>Rev Author</dc:creator><dc:date>2026-03-01T08:00:00</dc:date></office:change-info></text:insertion></text:changed-region><text:changed-region xml:id="r2"><text:deletion><office:change-info><dc:creator>Rev Author</dc:creator><dc:date>2026-03-01T08:01:00</dc:date></office:change-info><text:p text:style-name="Standard">Deleted historical words</text:p></text:deletion></text:changed-region></text:tracked-changes>
<text:p>Start <text:change-start text:change-id="r1"/>inserted phrase here<text:change-end text:change-id="r1"/> middle <text:change text:change-id="r2"/> tail.</text:p>
<text:change-start text:change-id="r1"/><text:p>Inline inserted paragraph</text:p><text:change-end text:change-id="r1"/>
</office:text></office:body></office:document-content>"#;
        let bytes = build_odt(&[("content.xml", content)]);
        let doc = StructuredDocument::analyze(&bytes, "rev.odt").unwrap();
        assert!(doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "odt_tracked_changes_preserved"));
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(
            texts.iter().any(|t| t.contains("inserted phrase here")),
            "{texts:?}"
        );
        assert!(
            texts.contains(&"Inline inserted paragraph"),
            "插入修订块内段落应翻译：{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("Deleted historical words")),
            "删除修订历史原文不得翻译：{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("Rev Author")),
            "修订作者不得进入翻译单元：{texts:?}"
        );

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[译] {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let out_xml = String::from_utf8(part_bytes(&artifact.bytes, "content.xml")).unwrap();
        assert!(out_xml.contains("<text:deletion>"));
        assert!(out_xml.contains(">Deleted historical words</text:p>"));
        assert!(out_xml.contains("<dc:creator>Rev Author</dc:creator>"));
        assert!(out_xml.contains("<text:change-start text:change-id="));

        let re = StructuredDocument::analyze(&artifact.bytes, "rev-out.odt").unwrap();
        assert_eq!(re.units.len(), doc.units.len());
    }
}
