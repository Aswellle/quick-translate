// XLSX 适配器：只翻译 sharedStrings.xml 的 <si>/<t> 与工作表中的内联字符串
// <is>/<t>。公式、数值、日期、单元格引用、合并单元格、条件格式、图表、
// 数据验证、外部链接与样式关系一律不读取、不修改。

use std::collections::{HashMap, HashSet};

use crate::domain::document_import::DocFormat;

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

pub(crate) static XLSX_ADAPTER: XlsxAdapter = XlsxAdapter;

pub(crate) struct XlsxAdapter;

const SHARED_STRINGS: &str = "xl/sharedStrings.xml";
const SKIP_ELEMENTS: &[&str] = &["rPh", "phoneticPr", "extLst"];

#[derive(Default)]
struct StringBuilder {
    spans: Vec<RawSpan>,
    text: String,
    in_t: bool,
    active: bool,
}

struct XlsxExtractor<'a> {
    part: &'a str,
    id_prefix: &'a str,
    role: TextRole,
    units: Vec<TextUnit>,
    skip_depth: usize,
    current: Option<StringBuilder>,
    shared_index: usize,
    inline_mode: bool,
    cell_inline_stack: Vec<bool>,
    unit_serial: usize,
    phonetic_skipped: usize,
}

impl<'a> XlsxExtractor<'a> {
    fn new(part: &'a str, id_prefix: &'a str, role: TextRole, inline_mode: bool) -> Self {
        Self {
            part,
            id_prefix,
            role,
            units: Vec::new(),
            skip_depth: 0,
            current: None,
            shared_index: 0,
            inline_mode,
            cell_inline_stack: Vec::new(),
            unit_serial: 0,
            phonetic_skipped: 0,
        }
    }

    fn begin_container(&mut self, index: usize) {
        self.current = Some(StringBuilder {
            active: true,
            ..Default::default()
        });
        let _ = index;
    }

    fn flush_container(&mut self, index: usize) {
        let Some(mut builder) = self.current.take() else {
            return;
        };
        if !builder.active {
            return;
        }
        let trimmed = split_ws(&builder.text);
        if trimmed.text.is_empty() || builder.spans.is_empty() {
            return;
        }
        let id = if self.inline_mode {
            unit_id(self.id_prefix, self.part, self.unit_serial)
        } else {
            format!("xlsx:ss:{}", index)
        };
        self.unit_serial += 1;
        let spans = std::mem::take(&mut builder.spans);
        self.units.push(TextUnit::new(
            id,
            self.units.len(),
            self.role.clone(),
            self.part,
            trimmed.text,
            trimmed.leading,
            trimmed.trailing,
            TextAnchor::TextSpans {
                part: self.part.to_string(),
                spans,
            },
        ));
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
                    if local == "rPh" {
                        self.phonetic_skipped += 1;
                    }
                    if !self_closing {
                        self.skip_depth += 1;
                    }
                    return Ok(());
                }
                if local == "c" {
                    let inline = attr_value(&attrs, "t") == Some("inlineStr");
                    if !self_closing {
                        self.cell_inline_stack.push(inline);
                    }
                    return Ok(());
                }
                if self.skip_depth > 0 {
                    return Ok(());
                }
                if !self.inline_mode {
                    match local.as_str() {
                        "si" => {
                            if self_closing {
                                self.shared_index += 1;
                            } else {
                                self.begin_container(self.shared_index);
                            }
                            return Ok(());
                        }
                        "t" => {
                            if !self_closing {
                                if let Some(cur) = self.current.as_mut() {
                                    cur.in_t = true;
                                }
                            }
                            return Ok(());
                        }
                        _ => {}
                    }
                } else {
                    match local.as_str() {
                        "is" => {
                            if !self_closing
                                && self.cell_inline_stack.last().copied().unwrap_or(false)
                            {
                                self.begin_container(0);
                            }
                            return Ok(());
                        }
                        "t" => {
                            if !self_closing {
                                if let Some(cur) = self.current.as_mut() {
                                    cur.in_t = true;
                                }
                            }
                            return Ok(());
                        }
                        _ => {}
                    }
                }
            }
            XmlEvent::End { local, .. } => {
                if SKIP_ELEMENTS.contains(&local.as_str()) {
                    if self.skip_depth > 0 {
                        self.skip_depth -= 1;
                    }
                    return Ok(());
                }
                if local == "c" {
                    self.cell_inline_stack.pop();
                    return Ok(());
                }
                if self.skip_depth > 0 {
                    return Ok(());
                }
                if !self.inline_mode {
                    match local.as_str() {
                        "t" => {
                            if let Some(cur) = self.current.as_mut() {
                                cur.in_t = false;
                            }
                        }
                        "si" => {
                            let idx = self.shared_index;
                            self.shared_index += 1;
                            self.flush_container(idx);
                        }
                        _ => {}
                    }
                } else {
                    match local.as_str() {
                        "t" => {
                            if let Some(cur) = self.current.as_mut() {
                                cur.in_t = false;
                            }
                        }
                        "is" => {
                            self.flush_container(0);
                        }
                        _ => {}
                    }
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.skip_depth > 0 {
                    return Ok(());
                }
                let Some(cur) = self.current.as_mut() else {
                    return Ok(());
                };
                if !cur.in_t {
                    return Ok(());
                }
                let decoded = decode_xml_entities(raw)?;
                cur.spans.push(RawSpan {
                    start,
                    end,
                    raw: raw.to_string(),
                });
                cur.text.push_str(&decoded);
            }
            XmlEvent::CData { .. } => {}
        }
        Ok(())
    }
}

fn is_sheet_path(path: &str) -> bool {
    path.starts_with("xl/worksheets/") && path.ends_with(".xml") && !path.contains("/_rels/")
}

fn sheet_paths(entries: &[PackagePartSummary]) -> Vec<String> {
    let mut paths: Vec<String> = entries
        .iter()
        .filter(|e| e.role != "directory" && is_sheet_path(&e.path))
        .map(|e| e.path.clone())
        .collect();
    paths.sort();
    paths
}

impl DocumentAdapter for XlsxAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Xlsx
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        let mut parts = list_entries(source)?;
        let sheets = sheet_paths(&parts);
        let has_shared = parts
            .iter()
            .any(|p| p.path == SHARED_STRINGS && p.role != "directory");
        let mut has_vba = false;
        let mut has_external = false;
        for p in &mut parts {
            if p.path == SHARED_STRINGS || (is_sheet_path(&p.path) && p.role != "directory") {
                if p.role != "directory" {
                    p.role = "xlsx_xml_text".to_string();
                }
            } else if p.role != "directory" {
                if p.path.ends_with("vbaProject.bin") {
                    has_vba = true;
                }
                if p.path.starts_with("xl/externalLinks/") {
                    has_external = true;
                }
                p.role = "preserved".to_string();
            }
        }
        let mut units = Vec::new();
        let mut warnings = Vec::new();
        let mut phonetic = 0usize;
        if has_shared {
            let sources = read_entries_text(source, &[SHARED_STRINGS.to_string()])?;
            let xml = sources.get(SHARED_STRINGS).unwrap();
            let mut extractor =
                XlsxExtractor::new(SHARED_STRINGS, "xlsx-ss", TextRole::SheetString, false);
            scan_xml(xml, |event| extractor.on_event(event))?;
            phonetic += extractor.phonetic_skipped;
            units.extend(extractor.units);
        }
        if !sheets.is_empty() {
            let sources = read_entries_text(source, &sheets)?;
            for sheet in &sheets {
                let xml = sources.get(sheet).unwrap();
                let mut extractor =
                    XlsxExtractor::new(sheet, "xlsx-inline", TextRole::SheetString, true);
                scan_xml(xml, |event| extractor.on_event(event))?;
                phonetic += extractor.phonetic_skipped;
                units.extend(extractor.units);
            }
        }
        let _ = &mut warnings;
        if phonetic > 0 {
            warnings.push(DocumentWarning::new(
                "xlsx_phonetic_preserved",
                "单元格注音（rPh）保持原样，不参与翻译",
            ));
        }
        if has_vba {
            warnings.push(DocumentWarning::new(
                "xlsx_macros_preserved",
                "工作簿中的宏代码保持原样，不会执行",
            ));
        }
        if has_external {
            warnings.push(DocumentWarning::new(
                "xlsx_external_links_preserved",
                "外部链接保持原样，不会访问外部资源",
            ));
        }
        warnings.push(DocumentWarning::new(
            "xlsx_formulas_preserved",
            "仅翻译共享字符串与内联字符串；公式、数值、日期、合并单元格、条件格式、图表、数据验证与样式保持原样",
        ));
        let caps = base_capabilities(
            "xlsx",
            DocFormat::Xlsx,
            StructurePreservation::Full,
            true,
            true,
            "xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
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
            .filter(|p| p.role == "xlsx_xml_text")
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
            Some("xlsx".to_string())
        } else {
            Some(ext)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{StructuredDocument, UnitResult};
    use std::io::Write;

    fn build_xlsx(entries: &[(&str, &str)], binary: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, content) in entries {
                zip.start_file(*name, options).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
            for (name, data) in binary {
                zip.start_file(*name, options).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn xlsx_only_touches_strings_and_preserves_formulas_charts_and_shared_rich_runs() {
        let shared = r#"<sst xmlns="x"><si><t>Hello &amp; welcome</t></si><si><r><t>Rich </t></r><r><rPr><b/></rPr><t>text</t></r></si><si><t>2</t></si></sst>"#;
        let sheet = r#"<worksheet xmlns="x"><sheetData>
<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><f>SUM(A1:A2)</f><v>10</v></c><c r="C1" t="inlineStr"><is><t>Inline text</t></is></c></row>
<row r="2"><c r="A2" t="s"><v>2</v></c></row>
</sheetData><mergeCells count="1"><mergeCell ref="A1:C1"/></mergeCells><drawing r:id="rId1"/></worksheet>"#;
        let chart = b"<chart>keep me</chart>";
        let bytes = build_xlsx(
            &[
                ("[Content_Types].xml", "<Types/>"),
                ("xl/sharedStrings.xml", shared),
                ("xl/worksheets/sheet1.xml", sheet),
                ("xl/drawings/drawing1.xml", "<xdr:wsDr/>"),
            ],
            &[
                ("xl/charts/chart1.xml", chart),
                ("xl/media/image1.png", &[1, 2, 3]),
            ],
        );
        let doc = StructuredDocument::analyze(&bytes, "book.xlsx").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["Hello & welcome", "Rich text", "2", "Inline text"]
        );
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译:{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
        let mut sheet_out = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("xl/worksheets/sheet1.xml").unwrap(),
            &mut sheet_out,
        )
        .unwrap();
        assert!(sheet_out.contains("<f>SUM(A1:A2)</f>"));
        assert!(sheet_out.contains("<mergeCell ref=\"A1:C1\"/>"));
        assert!(sheet_out.contains("<t>译:Inline text</t>"));
        let mut chart_out = Vec::new();
        std::io::Read::read_to_end(
            &mut archive.by_name("xl/charts/chart1.xml").unwrap(),
            &mut chart_out,
        )
        .unwrap();
        assert_eq!(chart_out, chart);
        let out = StructuredDocument::analyze(&artifact.bytes, "out.xlsx").unwrap();
        let out_texts: Vec<_> = out.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(out_texts.contains(&"译:Hello & welcome"));
        assert!(out_texts.contains(&"译:Rich text"));
    }

    #[test]
    fn xlsx_accepts_strict_ooxml_namespace() {
        let strict_ns = "http://purl.oclc.org/ooxml/spreadsheetml/main";
        let shared = format!(r#"<sst xmlns="{strict_ns}"><si><t>Strict cell</t></si></sst>"#);
        let sheet = format!(
            r#"<worksheet xmlns="{strict_ns}"><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="inlineStr"><is><t>Strict inline</t></is></c></row></sheetData></worksheet>"#
        );
        let bytes = build_xlsx(
            &[
                ("[Content_Types].xml", "<Types/>"),
                ("xl/sharedStrings.xml", &shared),
                ("xl/worksheets/sheet1.xml", &sheet),
            ],
            &[],
        );
        let doc = StructuredDocument::analyze(&bytes, "strict.xlsx").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(texts, vec!["Strict cell", "Strict inline"]);
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译:{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive =
            zip::ZipArchive::new(std::io::Cursor::new(artifact.bytes.as_slice())).unwrap();
        let mut sheet_out = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("xl/worksheets/sheet1.xml").unwrap(),
            &mut sheet_out,
        )
        .unwrap();
        assert!(sheet_out.contains(strict_ns));
        assert!(sheet_out.contains("译:Strict inline"));
        let reanalyzed = StructuredDocument::analyze(&artifact.bytes, "out.xlsx").unwrap();
        let out_texts: Vec<_> = reanalyzed
            .units
            .iter()
            .map(|u| u.source_text.as_str())
            .collect();
        assert!(out_texts.contains(&"译:Strict cell"));
        assert!(out_texts.contains(&"译:Strict inline"));
    }
}
