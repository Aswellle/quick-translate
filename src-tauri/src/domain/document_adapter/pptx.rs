// PPTX 适配器：按演示文稿关系顺序读取幻灯片 XML，仅写回 <a:t> 文本节点。
// 除幻灯片外，还翻译演讲者备注正文与母版/版式非占位固定文字；主题、形状几何、
// 动画、关系、媒体、批注与 SmartArt 等其余部件原样保留。

use std::collections::{HashMap, HashSet};

use crate::domain::document_import::{parse_relationships, resolve_zip_path, DocFormat};

use super::docx::group_patches;
use super::patch::{apply_spans, split_ws, unit_id};
use super::xml_patch::{attr_value, decode_xml_entities, scan_xml, XmlEvent};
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

// 不含 "notes"：演讲者备注页根元素 <p:notes> 的本地名即 notes，备注正文由 body_ph 精确限定。
const SKIP_ELEMENTS: &[&str] = &["fld", "endParaRPr"];

#[derive(Default)]
struct ParaBuilder {
    spans: Vec<RawSpan>,
    text: String,
    in_t: bool,
    table: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PptPartKind {
    Slide,
    Notes,
    MasterOrLayout,
}

#[derive(Default)]
struct SpFrame {
    has_ph: bool,
    body_ph: bool,
    in_nv_sp_pr: bool,
    in_tx_body: bool,
}

struct SlideExtractor<'a> {
    part: &'a str,
    kind: PptPartKind,
    units: Vec<TextUnit>,
    warnings: Vec<DocumentWarning>,
    skip_depth: usize,
    table_depth: usize,
    paras: Vec<ParaBuilder>,
    fields: usize,
    sp_stack: Vec<SpFrame>,
    xml_depth: usize,
}

impl<'a> SlideExtractor<'a> {
    fn new(part: &'a str, kind: PptPartKind) -> Self {
        Self {
            part,
            kind,
            units: Vec::new(),
            warnings: Vec::new(),
            skip_depth: 0,
            table_depth: 0,
            paras: Vec::new(),
            fields: 0,
            sp_stack: Vec::new(),
            xml_depth: 0,
        }
    }

    fn accept_shape_para(&self) -> bool {
        match self.kind {
            PptPartKind::Slide => true,
            PptPartKind::Notes => self
                .sp_stack
                .last()
                .is_some_and(|sp| sp.body_ph && sp.in_tx_body),
            PptPartKind::MasterOrLayout => self
                .sp_stack
                .last()
                .is_some_and(|sp| !sp.has_ph && sp.in_tx_body),
        }
    }

    fn flush_para(&mut self, para: &mut ParaBuilder) {
        Self::flush_para_static(&mut self.units, self.part, para, self.kind);
    }

    fn flush_para_static(
        units: &mut Vec<TextUnit>,
        part: &str,
        para: &mut ParaBuilder,
        kind: PptPartKind,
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
        let role = if para.table {
            TextRole::TableCell
        } else if kind == PptPartKind::Notes {
            TextRole::Body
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
                attrs,
                self_closing,
                ..
            } => {
                if !self_closing {
                    self.xml_depth += 1;
                }
                if SKIP_ELEMENTS.contains(&local.as_str()) {
                    if local == "fld" {
                        self.fields += 1;
                    }
                    if !self_closing {
                        self.skip_depth += 1;
                    }
                    return Ok(());
                }
                if self.skip_depth > 0 {
                    return Ok(());
                }

                match self.kind {
                    PptPartKind::Slide | PptPartKind::Notes | PptPartKind::MasterOrLayout => {
                        if local == "sp" {
                            if !self_closing {
                                self.sp_stack.push(SpFrame::default());
                            }
                            return Ok(());
                        }
                        if let Some(top) = self.sp_stack.last_mut() {
                            if local == "nvSpPr" {
                                if !self_closing {
                                    top.in_nv_sp_pr = true;
                                }
                                return Ok(());
                            }
                            if local == "ph" && top.in_nv_sp_pr {
                                top.has_ph = true;
                                if attr_value(&attrs, "type") == Some("body") {
                                    top.body_ph = true;
                                }
                                return Ok(());
                            }
                            if local == "txBody" {
                                if !self_closing {
                                    top.in_tx_body = true;
                                }
                                return Ok(());
                            }
                        }
                        if local == "p" {
                            if !self_closing && self.accept_shape_para() {
                                self.paras.push(ParaBuilder {
                                    table: self.table_depth > 0,
                                    ..Default::default()
                                });
                            }
                            return Ok(());
                        }
                        self.handle_drawingml_common(local, self_closing);
                    }
                }
            }
            XmlEvent::End { local, .. } => {
                if self.skip_depth > 0 {
                    if SKIP_ELEMENTS.contains(&local.as_str()) {
                        self.skip_depth -= 1;
                    }
                    self.xml_depth = self.xml_depth.saturating_sub(1);
                    return Ok(());
                }
                self.xml_depth = self.xml_depth.saturating_sub(1);

                match self.kind {
                    PptPartKind::Slide | PptPartKind::Notes | PptPartKind::MasterOrLayout => {
                        if local == "p" {
                            if let Some(mut para) = self.paras.pop() {
                                self.flush_para(&mut para);
                            }
                            return Ok(());
                        }
                        if let Some(top) = self.sp_stack.last_mut() {
                            if local == "nvSpPr" {
                                top.in_nv_sp_pr = false;
                                return Ok(());
                            }
                            if local == "txBody" {
                                top.in_tx_body = false;
                                return Ok(());
                            }
                        }
                        if local == "sp" {
                            self.sp_stack.pop();
                            return Ok(());
                        }
                        self.end_drawingml_common(local);
                    }
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.skip_depth > 0 {
                    return Ok(());
                }
                self.collect_t_text(start, end, raw)?;
            }
            XmlEvent::CData { .. } => {}
        }
        Ok(())
    }

    fn collect_t_text(&mut self, start: usize, end: usize, raw: &str) -> Result<(), AdapterError> {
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
        Ok(())
    }

    fn handle_drawingml_common(&mut self, local: String, self_closing: bool) {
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
                        Self::flush_para_static(&mut self.units, self.part, para, self.kind);
                        std::mem::swap(para, &mut fresh);
                        para.table = fresh.table;
                    }
                }
            }
            _ => {}
        }
    }

    fn end_drawingml_common(&mut self, local: String) {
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

fn rels_path_for(part: &str) -> String {
    match part.rsplit_once('/') {
        Some((dir, file)) => format!("{}/_rels/{}.rels", dir, file),
        None => format!("_rels/{}.rels", part),
    }
}

fn base_dir_of(part: &str) -> &str {
    part.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

fn is_notes_part(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    !path.contains("_rels/")
        && path.starts_with("ppt/notesSlides/notesSlide")
        && file.ends_with(".xml")
}

fn sorted_part_names(names: Vec<String>) -> Vec<String> {
    let mut numbered: Vec<(u32, String)> = names
        .into_iter()
        .map(|n| (trailing_number(&n).unwrap_or(u32::MAX), n))
        .collect();
    numbered.sort();
    numbered.into_iter().map(|(_, n)| n).collect()
}

fn discover_pptx_parts(
    source: &[u8],
    entries: &[PackagePartSummary],
    slides: &[String],
) -> Result<Vec<(String, PptPartKind)>, AdapterError> {
    let existing: HashSet<&str> = entries
        .iter()
        .filter(|e| e.role != "directory")
        .map(|e| e.path.as_str())
        .collect();
    let mut discovered: Vec<(String, PptPartKind)> = slides
        .iter()
        .map(|s| (s.clone(), PptPartKind::Slide))
        .collect();
    let mut seen: HashSet<String> = slides.iter().cloned().collect();

    // 1) 从每张幻灯片的关系文件解析其演讲者备注部件（保持幻灯片顺序）。
    let rels_paths: Vec<String> = slides
        .iter()
        .map(|s| rels_path_for(s))
        .filter(|p| existing.contains(p.as_str()))
        .collect();
    let rels_sources = read_entries_text(source, &rels_paths)?;
    for slide in slides {
        let rels_path = rels_path_for(slide);
        let Some(xml) = rels_sources.get(&rels_path) else {
            continue;
        };
        let rels =
            parse_relationships(xml).map_err(|e| AdapterError::ParseFailed(e.to_string()))?;
        let mut targets: Vec<String> = rels.into_values().collect();
        targets.sort();
        for target in targets {
            let Some(path) = resolve_zip_path(base_dir_of(slide), &target) else {
                continue;
            };
            if !existing.contains(path.as_str()) || seen.contains(&path) {
                continue;
            }
            if is_notes_part(&path) {
                seen.insert(path.clone());
                discovered.push((path, PptPartKind::Notes));
            }
        }
    }

    // 2) 兜底：未写 slide rels 但存在备注部件时按编号补齐。
    let mut extra_notes = Vec::new();
    for name in existing.iter() {
        if !seen.contains(*name) && is_notes_part(name) {
            extra_notes.push((*name).to_string());
        }
    }
    for path in sorted_part_names(extra_notes) {
        if seen.insert(path.clone()) {
            discovered.push((path, PptPartKind::Notes));
        }
    }

    // 3) 母版与版式：只处理 slideMaster*.xml / slideLayout*.xml。
    let mut masters = Vec::new();
    let mut layouts = Vec::new();
    for name in existing.iter() {
        let file = name.rsplit('/').next().unwrap_or(name);
        if !name.contains("/_rels/") && file.ends_with(".xml") {
            if name.starts_with("ppt/slideMasters/") && file.starts_with("slideMaster") {
                masters.push((*name).to_string());
            } else if name.starts_with("ppt/slideLayouts/") && file.starts_with("slideLayout") {
                layouts.push((*name).to_string());
            }
        }
    }
    for path in sorted_part_names(masters)
        .into_iter()
        .chain(sorted_part_names(layouts))
    {
        if seen.insert(path.clone()) {
            discovered.push((path, PptPartKind::MasterOrLayout));
        }
    }

    Ok(discovered)
}

impl DocumentAdapter for PptxAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Pptx
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        let mut parts = list_entries(source)?;
        let slides = discover_slides(source, &parts)?;
        let discovered = discover_pptx_parts(source, &parts, &slides)?;
        let kinds: HashMap<&str, PptPartKind> =
            discovered.iter().map(|(p, k)| (p.as_str(), *k)).collect();
        let mut has_vba = false;
        for p in &mut parts {
            if kinds.contains_key(p.path.as_str()) {
                p.role = "pptx_xml_text".to_string();
            } else if p.role != "directory" {
                p.role = "preserved".to_string();
            }
            if p.path.ends_with("vbaProject.bin") {
                has_vba = true;
            }
        }
        let part_names: Vec<String> = discovered.iter().map(|(p, _)| p.clone()).collect();
        let sources = read_entries_text(source, &part_names)?;
        let mut units = Vec::new();
        let mut warnings = Vec::new();
        let mut fields = 0usize;
        for (part, kind) in &discovered {
            let xml = sources
                .get(part)
                .ok_or_else(|| AdapterError::MalformedArchive(format!("缺少部件：{}", part)))?;
            let mut extractor = SlideExtractor::new(part, *kind);
            scan_xml(xml, |event| extractor.on_event(event))?;
            fields += extractor.fields;
            units.extend(extractor.units);
            warnings.extend(extractor.warnings);
        }
        if fields > 0 {
            warnings.push(DocumentWarning::new(
                "pptx_fields_preserved",
                "页码/日期等域文本保持原样，不参与翻译",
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
            "翻译幻灯片形状与表格文字、演讲者备注及母版与版式非占位固定文字；批注、SmartArt、主题、几何、动画、媒体与母版占位提示保持原样，译文过长可能溢出文本框或备注页",
        ));
        let mut caps = base_capabilities(
            "pptx",
            DocFormat::Pptx,
            StructurePreservation::Full,
            true,
            true,
            "pptx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        );
        caps.supported_parts = vec![
            "幻灯片形状文本".to_string(),
            "表格文本".to_string(),
            "演讲者备注".to_string(),
            "母版/版式非占位固定文字".to_string(),
        ];
        caps.skipped_parts = vec![
            "母版占位提示文字与主题".to_string(),
            "页码/日期等域文本".to_string(),
            "几何与动画".to_string(),
            "图片与媒体".to_string(),
            "批注与 SmartArt 文字".to_string(),
            "图表文字".to_string(),
        ];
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

    fn read_part(bytes: &[u8], name: &str) -> Vec<u8> {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_name(name).unwrap(), &mut data).unwrap();
        data
    }

    #[test]
    fn pptx_translates_notes_body_and_master_layout_fixed_text() {
        let slide = r#"<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Slide body</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let slide_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml"/><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/></Relationships>"#;
        let notes = r#"<p:notes xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:nvPr><p:ph type="sldImg"/></p:nvPr></p:nvSpPr></p:sp>
<p:sp><p:nvSpPr><p:nvPr><p:ph type="body" idx="1"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Speaker note one.</a:t></a:r><a:r><a:t xml:space="preserve"> More detail</a:t></a:r></a:p><a:p><a:r><a:t>Second note line</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:nvPr><p:ph type="sldNum" idx="5"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:fld type="slidenum"><a:t>1</a:t></a:fld></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:nvPr><p:ph type="ftr"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Slide footer hint</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Notes extra non-body text</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:notes>"#;
        let layout = r#"<p:sldLayout xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="t"/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Master title style prompt</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="7" name="box"/><p:cNvSpPr txBox="1"/><p:nvPr userDrawn="1"/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Fixed layout footer</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:fld type="slidenum"><a:t>1</a:t></a:fld><a:r><a:t> Fixed with field</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:sldLayout>"#;
        let master = r#"<p:sldMaster xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:nvPr><p:ph type="body"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Master body prompt</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Fixed master copyright</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:sldMaster>"#;
        let notes_master = r#"<p:notesMaster xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree><p:sp><p:nvSpPr><p:nvPr/></p:nvSpPr><p:txBody><a:p><a:r><a:t>Notes master fixed</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notesMaster>"#;
        let bytes = build_pptx(
            &[("ppt/slides/slide1.xml", slide)],
            &[
                ("ppt/slides/_rels/slide1.xml.rels", slide_rels.as_bytes()),
                ("ppt/notesSlides/notesSlide1.xml", notes.as_bytes()),
                ("ppt/slideLayouts/slideLayout1.xml", layout.as_bytes()),
                ("ppt/slideMasters/slideMaster1.xml", master.as_bytes()),
                ("ppt/notesMasters/notesMaster1.xml", notes_master.as_bytes()),
            ],
        );
        let doc = StructuredDocument::analyze(&bytes, "notes-master.pptx").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Slide body"), "{texts:?}");
        assert!(
            texts.contains(&"Speaker note one. More detail"),
            "{texts:?}"
        );
        assert!(texts.contains(&"Second note line"), "{texts:?}");
        assert!(texts.contains(&"Fixed layout footer"), "{texts:?}");
        assert!(texts.contains(&"Fixed master copyright"), "{texts:?}");
        assert!(
            texts.contains(&"Fixed with field"),
            "域后普通文本仍应提取：{texts:?}"
        );
        for absent in [
            "1",
            "Slide footer hint",
            "Notes extra non-body text",
            "Master title style prompt",
            "Master body prompt",
            "Notes master fixed",
        ] {
            assert!(!texts.contains(&absent), "不应提取 {}：{texts:?}", absent);
        }

        let notes_unit = doc
            .units
            .iter()
            .find(|u| u.source_text == "Speaker note one. More detail")
            .unwrap();
        assert_eq!(notes_unit.part, "ppt/notesSlides/notesSlide1.xml");
        let master_part = doc
            .manifest
            .parts
            .iter()
            .find(|p| p.path == "ppt/slideMasters/slideMaster1.xml")
            .unwrap();
        assert_eq!(master_part.role, "pptx_xml_text");
        let notes_master_part = doc
            .manifest
            .parts
            .iter()
            .find(|p| p.path == "ppt/notesMasters/notesMaster1.xml")
            .unwrap();
        assert_eq!(notes_master_part.role, "preserved");

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[T] {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert_eq!(
            read_part(&artifact.bytes, "ppt/notesMasters/notesMaster1.xml"),
            notes_master.as_bytes()
        );
        let notes_out = String::from_utf8(read_part(
            &artifact.bytes,
            "ppt/notesSlides/notesSlide1.xml",
        ))
        .unwrap();
        assert!(notes_out.contains("<a:t>[T] Speaker note one. More detail</a:t>"));
        assert!(notes_out.contains("<a:fld type=\"slidenum\"><a:t>1</a:t></a:fld>"));
        let layout_out = String::from_utf8(read_part(
            &artifact.bytes,
            "ppt/slideLayouts/slideLayout1.xml",
        ))
        .unwrap();
        assert!(layout_out.contains("Master title style prompt"));
        assert!(layout_out.contains("[T] Fixed layout footer"));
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
