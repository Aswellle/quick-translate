// PPTX 适配器：按演示文稿关系顺序读取幻灯片 XML，仅写回 <a:t> 文本节点。
// 母版、版式、主题、形状几何、动画、关系、媒体与图表等所有其它部件原样保留。

use std::collections::{HashMap, HashSet};

use crate::domain::document_import::{parse_relationships, resolve_zip_path, DocFormat};

use super::docx::group_patches;
use super::patch::{apply_spans, split_ws, unit_id};
use super::xml_patch::{decode_xml_entities, scan_xml, XmlEvent};
use super::zip_patch::{
    list_entries, read_entries_text, read_entry, rebuild_zip, verify_untouched_parts,
};
use super::{
    base_capabilities, dedup_warnings, AdapterAnalysis, AdapterError, DocumentAdapter,
    DocumentManifest, DocumentWarning, ExportArtifact, PackagePartSummary, RawSpan,
    StructurePreservation, TextAnchor, TextRole, TextUnit,
};

pub(crate) static PPTX_ADAPTER: PptxAdapter = PptxAdapter;

pub(crate) struct PptxAdapter;

const SKIP_ELEMENTS: &[&str] = &["fld", "endParaRPr", "notes"];

#[derive(Default)]
struct ParaBuilder {
    spans: Vec<RawSpan>,
    text: String,
    in_t: bool,
    table: bool,
}

struct SlideExtractor<'a> {
    part: &'a str,
    units: Vec<TextUnit>,
    warnings: Vec<DocumentWarning>,
    skip_depth: usize,
    table_depth: usize,
    paras: Vec<ParaBuilder>,
    fields: usize,
}

impl<'a> SlideExtractor<'a> {
    fn new(part: &'a str) -> Self {
        Self {
            part,
            units: Vec::new(),
            warnings: Vec::new(),
            skip_depth: 0,
            table_depth: 0,
            paras: Vec::new(),
            fields: 0,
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
        let role = if para.table {
            TextRole::TableCell
        } else {
            TextRole::Shape
        };
        let id = unit_id("pptx", part, units.len());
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
                    if local == "fld" {
                        self.fields += 1;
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
                    "tbl" => {
                        if !self_closing {
                            self.table_depth += 1;
                        }
                    }
                    "t" => {
                        if !self_closing {
                            if let Some(para) = self.paras.last_mut() {
                                para.in_t = true;
                            }
                        }
                    }
                    "br" => {
                        if let Some(para) = self.paras.last_mut() {
                            if !para.spans.is_empty() {
                                let mut fresh = ParaBuilder {
                                    table: para.table,
                                    ..Default::default()
                                };
                                Self::flush_para(&mut self.units, self.part, para);
                                std::mem::swap(para, &mut fresh);
                                para.table = fresh.table;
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
                        Self::flush_para(&mut self.units, self.part, &mut para);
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
                    _ => {}
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.skip_depth > 0 {
                    return Ok(());
                }
                if !self.paras.last().map(|p| p.in_t).unwrap_or(false) {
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

fn trailing_number(name: &str) -> Option<u32> {
    let stem = name.strip_suffix(".xml")?;
    let digits: String = stem
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.chars().rev().collect::<String>().parse().ok()
    }
}

fn discover_slides(
    source: &[u8],
    entries: &[PackagePartSummary],
) -> Result<Vec<String>, AdapterError> {
    let existing: HashSet<&str> = entries
        .iter()
        .filter(|e| e.role != "directory")
        .map(|e| e.path.as_str())
        .collect();
    let mut slides = Vec::new();
    if existing.contains("ppt/presentation.xml")
        && existing.contains("ppt/_rels/presentation.xml.rels")
    {
        let pres = read_entries_text(source, &["ppt/presentation.xml".to_string()])?;
        let rels_text =
            read_entries_text(source, &["ppt/_rels/presentation.xml.rels".to_string()])?;
        let rels = parse_relationships(
            rels_text
                .get("ppt/_rels/presentation.xml.rels")
                .map(|s| s.as_str())
                .unwrap_or(""),
        )?;
        let pres_xml = pres
            .get("ppt/presentation.xml")
            .map(|s| s.as_str())
            .unwrap_or("");
        let mut rel_ids = Vec::new();
        scan_xml(pres_xml, |event| {
            if let XmlEvent::Start { local, attrs, .. } = event {
                if local == "sldId" {
                    if let Some(attr) = attrs
                        .iter()
                        .find(|a| a.name.ends_with(":id") || a.name == "r:id")
                    {
                        rel_ids.push(attr.value.clone());
                    }
                }
            }
            Ok(())
        })?;
        for rid in rel_ids {
            let Some(target) = rels.get(&rid) else {
                continue;
            };
            let Some(path) = resolve_zip_path("ppt", target) else {
                continue;
            };
            if existing.contains(path.as_str()) && !slides.contains(&path) {
                slides.push(path);
            }
        }
    }
    if slides.is_empty() {
        let mut fallback: Vec<(u32, String)> = entries
            .iter()
            .filter(|e| {
                let n = e.path.as_str();
                n.starts_with("ppt/slides/slide")
                    && n.ends_with(".xml")
                    && !n.contains("/_rels/")
                    && e.role != "directory"
            })
            .filter_map(|e| trailing_number(&e.path).map(|num| (num, e.path.clone())))
            .collect();
        fallback.sort();
        slides = fallback.into_iter().map(|(_, n)| n).collect();
    }
    if slides.is_empty() {
        return Err(AdapterError::MalformedArchive(
            "PPTX 中没有找到幻灯片".to_string(),
        ));
    }
    Ok(slides)
}

impl DocumentAdapter for PptxAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Pptx
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        let mut parts = list_entries(source)?;
        let slides = discover_slides(source, &parts)?;
        let slide_set: HashSet<&str> = slides.iter().map(|s| s.as_str()).collect();
        let mut has_vba = false;
        for p in &mut parts {
            if slide_set.contains(p.path.as_str()) {
                p.role = "pptx_xml_text".to_string();
            } else if p.role != "directory" {
                if p.path.ends_with("vbaProject.bin") {
                    has_vba = true;
                }
                p.role = "preserved".to_string();
            }
        }
        let sources = read_entries_text(source, &slides)?;
        let mut units = Vec::new();
        let mut warnings = Vec::new();
        let mut fields = 0usize;
        for slide in &slides {
            let xml = sources
                .get(slide)
                .ok_or_else(|| AdapterError::MalformedArchive(format!("缺少幻灯片：{}", slide)))?;
            let mut extractor = SlideExtractor::new(slide);
            scan_xml(xml, |event| extractor.on_event(event))?;
            fields += extractor.fields;
            units.extend(extractor.units);
            warnings.extend(extractor.warnings);
        }
        if fields > 0 {
            warnings.push(DocumentWarning::new(
                "pptx_fields_preserved",
                "幻灯片页码/日期等域文本保持原样，不参与翻译",
            ));
        }
        if has_vba {
            warnings.push(DocumentWarning::new(
                "pptx_macros_preserved",
                "演示文稿中的宏代码保持原样，不会执行",
            ));
        }
        warnings.push(DocumentWarning::new(
            "pptx_layout_reflow",
            "仅翻译形状内文本；母版、版式、主题、几何、动画与媒体保持原样，译文过长可能溢出文本框",
        ));
        let caps = base_capabilities(
            "pptx",
            DocFormat::Pptx,
            StructurePreservation::Full,
            true,
            true,
            "pptx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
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
        let modified: HashSet<String> = manifest
            .parts
            .iter()
            .filter(|p| p.role == "pptx_xml_text")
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
            Some("pptx".to_string())
        } else {
            Some(ext)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{StructuredDocument, UnitResult};
    use std::io::Write;

    fn build_pptx(slides: &[(&str, &str)], extra: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            let mut pres = String::from("<p:presentation xmlns:p=\"p\" xmlns:r=\"r\"><p:sldIdLst>");
            let mut rels = String::from("<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">");
            for (i, (path, _)) in slides.iter().enumerate() {
                pres.push_str(&format!(
                    "<p:sldId id=\"{}\" r:id=\"rId{}\"/>",
                    256 + i,
                    i + 1
                ));
                let target = path.strip_prefix("ppt/").unwrap_or(path);
                rels.push_str(&format!(
                    "<Relationship Id=\"rId{}\" Type=\"slide\" Target=\"{}\"/>",
                    i + 1,
                    target
                ));
            }
            pres.push_str("</p:sldIdLst></p:presentation>");
            rels.push_str("</Relationships>");
            zip.start_file("ppt/presentation.xml", options).unwrap();
            zip.write_all(pres.as_bytes()).unwrap();
            zip.start_file("ppt/_rels/presentation.xml.rels", options)
                .unwrap();
            zip.write_all(rels.as_bytes()).unwrap();
            for (path, xml) in slides {
                zip.start_file(*path, options).unwrap();
                zip.write_all(xml.as_bytes()).unwrap();
            }
            for (path, data) in extra {
                zip.start_file(*path, options).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn pptx_translates_paragraphs_and_preserves_media_and_masters() {
        let slide = r#"<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Hello </a:t></a:r><a:r><a:t>slide</a:t></a:r></a:p></p:txBody></p:sp><p:graphicFrame><a:graphic><a:graphicData><a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>Cell</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame></p:spTree></p:cSld></p:sld>"#;
        let theme = b"<theme>do not touch</theme>";
        let bytes = build_pptx(
            &[("ppt/slides/slide1.xml", slide)],
            &[("ppt/theme/theme1.xml", theme)],
        );
        let doc = StructuredDocument::analyze(&bytes, "deck.pptx").unwrap();
        assert_eq!(doc.units.len(), 2);
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pptx").unwrap();
        let texts: Vec<_> = out.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"译Hello slide"));
        assert!(texts.contains(&"译Cell"));
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(artifact.bytes)).unwrap();
        let mut t = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name("ppt/theme/theme1.xml").unwrap(),
            &mut t,
        )
        .unwrap();
        assert_eq!(t, theme);
    }

    #[test]
    fn pptx_accepts_strict_ooxml_namespace() {
        let p_ns = "http://purl.oclc.org/ooxml/presentationml/main";
        let a_ns = "http://purl.oclc.org/ooxml/drawingml/main";
        let r_ns = "http://purl.oclc.org/ooxml/officeDocument/relationships";
        let presentation = format!(
            r#"<p:presentation xmlns:p="{p_ns}" xmlns:r="{r_ns}"><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst></p:presentation>"#
        );
        let rels = format!(
            r#"<Relationships xmlns="{r_ns}"><Relationship Id="rId1" Type="{r_ns}/slide" Target="slides/slide1.xml"/></Relationships>"#
        );
        let slide = format!(
            r#"<p:sld xmlns:p="{p_ns}" xmlns:a="{a_ns}"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Strict slide</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
        );
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, content) in [
                ("ppt/presentation.xml", presentation.as_str()),
                ("ppt/_rels/presentation.xml.rels", rels.as_str()),
                ("ppt/slides/slide1.xml", slide.as_str()),
            ] {
                zip.start_file(name, options).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        let doc = StructuredDocument::analyze(&buf, "strict.pptx").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "Strict slide");
        let results = vec![UnitResult::done(&doc.units[0], "严格幻灯片")];
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive =
            zip::ZipArchive::new(std::io::Cursor::new(artifact.bytes.as_slice())).unwrap();
        let mut slide_out = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("ppt/slides/slide1.xml").unwrap(),
            &mut slide_out,
        )
        .unwrap();
        assert!(slide_out.contains(p_ns));
        assert!(slide_out.contains("严格幻灯片"));
        let reanalyzed = StructuredDocument::analyze(&artifact.bytes, "out.pptx").unwrap();
        assert_eq!(reanalyzed.units[0].source_text, "严格幻灯片");
    }
}
