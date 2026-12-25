// XLSX 适配器：翻译 sharedStrings.xml 的 <si>/<t>、工作表内联字符串 <is>/<t>、
// 传统批注（xl/comments*.xml 的 <comment><text>，跳过 <authors> 作者名）、线程批注
// （xl/threadedComments/threadedComment*.xml 的 <text> 纯文本正文）、图表标题/系列/
// 分类标签文字（xl/charts/chart<N>.xml）以及绘图非链接文本框/形状文字
// （xl/drawings/drawing<N>.xml 的 <xdr:sp> 非 textlink 的 <xdr:txBody>）。
// 公式、数值、日期、单元格引用、合并单元格、条件格式、图表数值与公式引用、
// 批注作者、人员信息、数据验证、外部链接与样式关系一律不读取、不修改。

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

fn read_part_text(source: &[u8], part: &str) -> Result<String, AdapterError> {
    let sources = read_entries_text(source, &[part.to_string()])?;
    sources
        .into_iter()
        .next()
        .map(|(_, v)| v)
        .ok_or_else(|| AdapterError::MalformedArchive(format!("缺少部件：{}", part)))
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

fn is_numbered_part(path: &str, prefix: &str, stem: &str) -> bool {
    if !path.starts_with(prefix) || path.contains("/_rels/") || !path.ends_with(".xml") {
        return false;
    }
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_prefix(stem)
        .and_then(|rest| rest.strip_suffix(".xml"))
        .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
}

fn is_comment_part(path: &str) -> bool {
    is_numbered_part(path, "xl/", "comments")
}

fn is_threaded_comment_part(path: &str) -> bool {
    is_numbered_part(path, "xl/threadedComments/", "threadedComment")
}

fn is_chart_part(path: &str) -> bool {
    is_numbered_part(path, "xl/charts/", "chart")
}

fn is_drawing_part(path: &str) -> bool {
    is_numbered_part(path, "xl/drawings/", "drawing")
}

fn sorted_numbered_paths(paths: Vec<String>) -> Vec<String> {
    let mut numbered: Vec<(u32, String)> = paths
        .into_iter()
        .map(|p| {
            let stem_digits: u32 = p
                .trim_end_matches(".xml")
                .rsplit(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap_or("")
                .parse()
                .unwrap_or(u32::MAX);
            (stem_digits, p)
        })
        .collect();
    numbered.sort();
    numbered.into_iter().map(|(_, p)| p).collect()
}

fn make_spans_unit(
    units: &mut Vec<TextUnit>,
    id_prefix: &str,
    part: &str,
    role: TextRole,
    text: String,
    mut spans: Vec<RawSpan>,
) {
    if spans.is_empty() {
        return;
    }
    let trimmed = split_ws(&text);
    if trimmed.text.is_empty() {
        return;
    }
    let id = unit_id(id_prefix, part, units.len());
    let index = units.len();
    units.push(TextUnit::new(
        id,
        index,
        role,
        part,
        trimmed.text,
        trimmed.leading,
        trimmed.trailing,
        TextAnchor::TextSpans {
            part: part.to_string(),
            spans: std::mem::take(&mut spans),
        },
    ));
}

/// 传统批注（`xl/comments<N>.xml`）：跳过 `<authors>` 作者列表与批注属性，
/// 只聚合 `<comment><text>` 内的 `<t>`（含富文本 `<r><t>` 分段）。
struct LegacyCommentExtractor<'a> {
    part: &'a str,
    units: Vec<TextUnit>,
    skip_depth: usize,
    comment_depth: usize,
    text_depth: usize,
    in_t: bool,
    text: String,
    spans: Vec<RawSpan>,
}

impl<'a> LegacyCommentExtractor<'a> {
    fn new(part: &'a str) -> Self {
        Self {
            part,
            units: Vec::new(),
            skip_depth: 0,
            comment_depth: 0,
            text_depth: 0,
            in_t: false,
            text: String::new(),
            spans: Vec::new(),
        }
    }

    fn flush_text(&mut self) {
        let text = std::mem::take(&mut self.text);
        let spans = std::mem::take(&mut self.spans);
        make_spans_unit(
            &mut self.units,
            "xlsx-comment",
            self.part,
            TextRole::Generic,
            text,
            spans,
        );
    }

    fn on_event(&mut self, event: XmlEvent<'_>) -> Result<(), AdapterError> {
        match event {
            XmlEvent::Start {
                local,
                self_closing,
                ..
            } => {
                if self.skip_depth > 0 {
                    if !self_closing {
                        self.skip_depth += 1;
                    }
                    return Ok(());
                }
                match local.as_str() {
                    "authors" | "extLst" => {
                        if !self_closing {
                            self.skip_depth = 1;
                        }
                    }
                    "comment" => {
                        if !self_closing {
                            self.comment_depth += 1;
                        }
                    }
                    "text" if self.comment_depth > 0 && !self_closing => {
                        self.text_depth += 1;
                        self.text.clear();
                        self.spans.clear();
                    }
                    "t" if self.comment_depth > 0 && self.text_depth > 0 && !self_closing => {
                        self.in_t = true;
                    }
                    _ => {}
                }
            }
            XmlEvent::End { local, .. } => {
                if self.skip_depth > 0 {
                    self.skip_depth -= 1;
                    return Ok(());
                }
                match local.as_str() {
                    "comment" => self.comment_depth = self.comment_depth.saturating_sub(1),
                    "text" if self.text_depth > 0 => {
                        self.text_depth -= 1;
                        self.in_t = false;
                        if self.text_depth == 0 && self.comment_depth > 0 {
                            self.flush_text();
                        }
                    }
                    "t" => self.in_t = false,
                    _ => {}
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.skip_depth > 0 || !self.in_t {
                    return Ok(());
                }
                self.text.push_str(&decode_xml_entities(raw)?);
                self.spans.push(RawSpan {
                    start,
                    end,
                    raw: raw.to_string(),
                });
            }
            XmlEvent::CData { .. } => {}
        }
        Ok(())
    }
}

/// 线程批注（`xl/threadedComments/threadedComment<N>.xml`）：只取
/// `<threadedComment>` 下 `<text>` 纯文本正文，不碰 `<persons>`/作者元数据。
struct ThreadedCommentExtractor<'a> {
    part: &'a str,
    units: Vec<TextUnit>,
    skip_depth: usize,
    comment_depth: usize,
    text_depth: usize,
    text: String,
    spans: Vec<RawSpan>,
}

impl<'a> ThreadedCommentExtractor<'a> {
    fn new(part: &'a str) -> Self {
        Self {
            part,
            units: Vec::new(),
            skip_depth: 0,
            comment_depth: 0,
            text_depth: 0,
            text: String::new(),
            spans: Vec::new(),
        }
    }

    fn on_event(&mut self, event: XmlEvent<'_>) -> Result<(), AdapterError> {
        match event {
            XmlEvent::Start {
                local,
                self_closing,
                ..
            } => {
                if self.skip_depth > 0 {
                    if !self_closing {
                        self.skip_depth += 1;
                    }
                    return Ok(());
                }
                match local.as_str() {
                    "persons" | "person" | "extLst" => {
                        if !self_closing {
                            self.skip_depth = 1;
                        }
                    }
                    "threadedComment" => {
                        if !self_closing {
                            self.comment_depth += 1;
                        }
                    }
                    "text" if self.comment_depth > 0 && !self_closing => {
                        self.text_depth += 1;
                        self.text.clear();
                        self.spans.clear();
                    }
                    _ => {}
                }
            }
            XmlEvent::End { local, .. } => {
                if self.skip_depth > 0 {
                    self.skip_depth -= 1;
                    return Ok(());
                }
                match local.as_str() {
                    "threadedComment" => {
                        self.comment_depth = self.comment_depth.saturating_sub(1);
                    }
                    "text" if self.text_depth > 0 => {
                        self.text_depth -= 1;
                        if self.text_depth == 0 {
                            let text = std::mem::take(&mut self.text);
                            let spans = std::mem::take(&mut self.spans);
                            make_spans_unit(
                                &mut self.units,
                                "xlsx-tc",
                                self.part,
                                TextRole::Generic,
                                text,
                                spans,
                            );
                        }
                    }
                    _ => {}
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.skip_depth > 0 || self.text_depth == 0 || self.comment_depth == 0 {
                    return Ok(());
                }
                self.text.push_str(&decode_xml_entities(raw)?);
                self.spans.push(RawSpan {
                    start,
                    end,
                    raw: raw.to_string(),
                });
            }
            XmlEvent::CData { .. } => {}
        }
        Ok(())
    }
}

/// 图表文字（`xl/charts/chart<N>.xml`）：翻译 `<c:rich>` 富文本（标题、轴标题、
/// 自定义数据标签的 `<a:t>`）以及字符串缓存/字面量与 `<c:tx><c:v>` 系列名中含字母的
/// `<c:v>`；公式 `<c:f>`、数值缓存（含科学计数法）、`<c:formatCode>` 保持原样。
struct ChartTextExtractor<'a> {
    part: &'a str,
    units: Vec<TextUnit>,
    rich_depth: usize,
    str_cache_depth: usize,
    tx_depth: usize,
    v_depth: usize,
    in_t: bool,
    v_text: String,
    v_spans: Vec<RawSpan>,
    para_text: String,
    para_spans: Vec<RawSpan>,
}

impl<'a> ChartTextExtractor<'a> {
    fn new(part: &'a str) -> Self {
        Self {
            part,
            units: Vec::new(),
            rich_depth: 0,
            str_cache_depth: 0,
            tx_depth: 0,
            v_depth: 0,
            in_t: false,
            v_text: String::new(),
            v_spans: Vec::new(),
            para_text: String::new(),
            para_spans: Vec::new(),
        }
    }

    fn on_event(&mut self, event: XmlEvent<'_>) -> Result<(), AdapterError> {
        match event {
            XmlEvent::Start {
                local,
                self_closing,
                ..
            } => {
                if !self_closing {
                    match local.as_str() {
                        "rich" => self.rich_depth += 1,
                        "strCache" | "multiLvlStrCache" | "strLit" => self.str_cache_depth += 1,
                        "tx" => self.tx_depth += 1,
                        "t" if self.rich_depth > 0 => {
                            self.in_t = true;
                        }
                        "v" if self.rich_depth == 0
                            && self.v_depth == 0
                            && (self.str_cache_depth > 0 || self.tx_depth > 0) =>
                        {
                            self.v_depth = 1;
                            self.v_text.clear();
                            self.v_spans.clear();
                            return Ok(());
                        }
                        "p" if self.rich_depth > 0 => {
                            self.para_text.clear();
                            self.para_spans.clear();
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                if self.rich_depth > 0 && local == "br" && !self.para_text.is_empty() {
                    let text = std::mem::take(&mut self.para_text);
                    let spans = std::mem::take(&mut self.para_spans);
                    make_spans_unit(
                        &mut self.units,
                        "xlsx-chart",
                        self.part,
                        TextRole::Shape,
                        text,
                        spans,
                    );
                }
            }
            XmlEvent::End { local, .. } => {
                if local == "v" && self.v_depth > 0 {
                    self.v_depth -= 1;
                    if self.v_depth == 0 {
                        let text = std::mem::take(&mut self.v_text);
                        let spans = std::mem::take(&mut self.v_spans);
                        if text.chars().any(|c| c.is_alphabetic()) {
                            make_spans_unit(
                                &mut self.units,
                                "xlsx-chart",
                                self.part,
                                TextRole::Shape,
                                text,
                                spans,
                            );
                        }
                    }
                    return Ok(());
                }
                if self.rich_depth > 0 {
                    match local.as_str() {
                        "rich" => {
                            self.rich_depth -= 1;
                            return Ok(());
                        }
                        "p" => {
                            let text = std::mem::take(&mut self.para_text);
                            let spans = std::mem::take(&mut self.para_spans);
                            make_spans_unit(
                                &mut self.units,
                                "xlsx-chart",
                                self.part,
                                TextRole::Shape,
                                text,
                                spans,
                            );
                            return Ok(());
                        }
                        "t" => {
                            self.in_t = false;
                            return Ok(());
                        }
                        _ => return Ok(()),
                    }
                }
                match local.as_str() {
                    "strCache" | "multiLvlStrCache" | "strLit" if self.str_cache_depth > 0 => {
                        self.str_cache_depth -= 1;
                    }
                    "tx" if self.tx_depth > 0 => self.tx_depth -= 1,
                    _ => {}
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.v_depth > 0 {
                    self.v_text.push_str(&decode_xml_entities(raw)?);
                    self.v_spans.push(RawSpan {
                        start,
                        end,
                        raw: raw.to_string(),
                    });
                } else if self.rich_depth > 0 && self.in_t {
                    self.para_text.push_str(&decode_xml_entities(raw)?);
                    self.para_spans.push(RawSpan {
                        start,
                        end,
                        raw: raw.to_string(),
                    });
                }
            }
            XmlEvent::CData { .. } => {}
        }
        Ok(())
    }
}

/// 绘图文本框/形状文字（`xl/drawings/drawing<N>.xml`）：只翻译非链接形状
/// （`textlink` 为空的 `<xdr:sp>`）的 `<xdr:txBody>` 中 `<a:p>` 段落；
/// `textlink` 指向单元格的形状文字已在共享字符串中，跳过以避免二次翻译；
/// `<xdr:cNvPr name="...">` 形状名与坐标几何属性保持原样。
struct DrawingTextExtractor<'a> {
    part: &'a str,
    units: Vec<TextUnit>,
    skip_depth: usize,
    sp_linked_stack: Vec<bool>,
    tx_body_depth: usize,
    in_para: bool,
    in_t: bool,
    para_text: String,
    para_spans: Vec<RawSpan>,
}

impl<'a> DrawingTextExtractor<'a> {
    fn new(part: &'a str) -> Self {
        Self {
            part,
            units: Vec::new(),
            skip_depth: 0,
            sp_linked_stack: Vec::new(),
            tx_body_depth: 0,
            in_para: false,
            in_t: false,
            para_text: String::new(),
            para_spans: Vec::new(),
        }
    }

    fn flush_para(&mut self) {
        let text = std::mem::take(&mut self.para_text);
        let spans = std::mem::take(&mut self.para_spans);
        make_spans_unit(
            &mut self.units,
            "xlsx-shape",
            self.part,
            TextRole::Shape,
            text,
            spans,
        );
    }

    fn in_allowed_shape(&self) -> bool {
        !self.sp_linked_stack.is_empty()
            && !self.sp_linked_stack.iter().any(|linked| *linked)
            && self.tx_body_depth > 0
    }

    fn on_event(&mut self, event: XmlEvent<'_>) -> Result<(), AdapterError> {
        match event {
            XmlEvent::Start {
                local,
                attrs,
                self_closing,
                ..
            } => {
                if self.skip_depth > 0 {
                    if !self_closing {
                        self.skip_depth += 1;
                    }
                    return Ok(());
                }
                match local.as_str() {
                    "sp" => {
                        if !self_closing {
                            let linked = attr_value(&attrs, "textlink")
                                .map(|s| !s.trim().is_empty())
                                .unwrap_or(false);
                            self.sp_linked_stack.push(linked);
                        }
                        return Ok(());
                    }
                    "txBody" => {
                        if !self.sp_linked_stack.is_empty() && !self_closing {
                            self.tx_body_depth += 1;
                        }
                        return Ok(());
                    }
                    "nvSpPr" | "spPr" | "style" | "cNvSpPr" | "extLst" => {
                        if !self_closing {
                            self.skip_depth = 1;
                        }
                        return Ok(());
                    }
                    _ => {}
                }
                if !self.in_allowed_shape() {
                    return Ok(());
                }
                match local.as_str() {
                    "p" => {
                        if !self_closing {
                            self.in_para = true;
                            self.para_text.clear();
                            self.para_spans.clear();
                        }
                    }
                    "t" if self.in_para => {
                        if !self_closing {
                            self.in_t = true;
                        }
                    }
                    "br" if self.in_para => {
                        self.flush_para();
                    }
                    _ => {}
                }
            }
            XmlEvent::End { local, .. } => {
                if self.skip_depth > 0 {
                    self.skip_depth -= 1;
                    return Ok(());
                }
                match local.as_str() {
                    "sp" => {
                        self.sp_linked_stack.pop();
                    }
                    "txBody" => {
                        if self.tx_body_depth > 0 {
                            self.tx_body_depth -= 1;
                        }
                    }
                    "p" if self.in_para => {
                        self.in_para = false;
                        self.in_t = false;
                        self.flush_para();
                    }
                    "t" => self.in_t = false,
                    _ => {}
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.skip_depth > 0 || !self.in_allowed_shape() || !self.in_para || !self.in_t {
                    return Ok(());
                }
                self.para_text.push_str(&decode_xml_entities(raw)?);
                self.para_spans.push(RawSpan {
                    start,
                    end,
                    raw: raw.to_string(),
                });
            }
            XmlEvent::CData { .. } => {}
        }
        Ok(())
    }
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
        let mut comment_paths = Vec::new();
        let mut threaded_comment_paths = Vec::new();
        let mut chart_paths = Vec::new();
        let mut drawing_paths = Vec::new();
        for p in &mut parts {
            if p.role == "directory" {
                continue;
            }
            if p.path == SHARED_STRINGS || is_sheet_path(&p.path) {
                p.role = "xlsx_xml_text".to_string();
            } else if is_comment_part(&p.path) {
                p.role = "xlsx_xml_text".to_string();
                comment_paths.push(p.path.clone());
            } else if is_threaded_comment_part(&p.path) {
                p.role = "xlsx_xml_text".to_string();
                threaded_comment_paths.push(p.path.clone());
            } else if is_chart_part(&p.path) {
                p.role = "xlsx_xml_text".to_string();
                chart_paths.push(p.path.clone());
            } else if is_drawing_part(&p.path) {
                p.role = "xlsx_xml_text".to_string();
                drawing_paths.push(p.path.clone());
            } else {
                if p.path.ends_with("vbaProject.bin") {
                    has_vba = true;
                }
                if p.path.starts_with("xl/externalLinks/") {
                    has_external = true;
                }
                p.role = "preserved".to_string();
            }
        }
        let comment_paths = sorted_numbered_paths(comment_paths);
        let threaded_comment_paths = sorted_numbered_paths(threaded_comment_paths);
        let chart_paths = sorted_numbered_paths(chart_paths);
        let drawing_paths = sorted_numbered_paths(drawing_paths);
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
        for p in &comment_paths {
            let xml = read_part_text(source, p)?;
            let mut ex = LegacyCommentExtractor::new(p);
            scan_xml(&xml, |ev| ex.on_event(ev))?;
            units.extend(ex.units);
        }
        for p in &threaded_comment_paths {
            let xml = read_part_text(source, p)?;
            let mut ex = ThreadedCommentExtractor::new(p);
            scan_xml(&xml, |ev| ex.on_event(ev))?;
            units.extend(ex.units);
        }
        for p in &chart_paths {
            let xml = read_part_text(source, p)?;
            let mut ex = ChartTextExtractor::new(p);
            scan_xml(&xml, |ev| ex.on_event(ev))?;
            units.extend(ex.units);
        }
        for p in &drawing_paths {
            let xml = read_part_text(source, p)?;
            let mut ex = DrawingTextExtractor::new(p);
            scan_xml(&xml, |ev| ex.on_event(ev))?;
            units.extend(ex.units);
        }
        if !chart_paths.is_empty() {
            warnings.push(DocumentWarning::new(
                "xlsx_chart_cache_preserved",
                "图表标题、系列名与分类标签已按图表缓存文字翻译；公式引用与数值缓存保持原样，在 Excel 中刷新或编辑数据后图表标签可能按单元格内容刷新",
            ));
        }
        if !comment_paths.is_empty() || !threaded_comment_paths.is_empty() {
            warnings.push(DocumentWarning::new(
                "xlsx_comment_authors_preserved",
                "批注与线程批注正文已翻译；作者姓名、头像与人员信息保持原样",
            ));
        }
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
            "翻译共享字符串、内联字符串、批注与线程批注正文、图表文字及工作表文本框文字；公式、数值、日期、合并单元格、条件格式、数据验证、图表公式引用与数值缓存、作者信息及样式保持原样",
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
    fn xlsx_translates_strings_and_keeps_non_text_chart_and_formulas_intact() {
        let shared = r#"<sst xmlns="x"><si><t>Hello &amp; welcome</t></si><si><r><t>Rich </t></r><r><rPr><b/></rPr><t>text</t></r></si><si><t>2</t></si></sst>"#;
        let sheet = r#"<worksheet xmlns="x"><sheetData>
<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><f>SUM(A1:A2)</f><v>10</v></c><c r="C1" t="inlineStr"><is><t>Inline text</t></is></c></row>
<row r="2"><c r="A2" t="s"><v>2</v></c></row>
</sheetData><mergeCells count="1"><mergeCell ref="A1:C1"/></mergeCells><drawing r:id="rId1"/></worksheet>"#;
        let chart = b"<chartSpace xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\"><c:keep>keep me</c:keep></chartSpace>";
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

    fn read_part(bytes: &[u8], name: &str) -> Vec<u8> {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut archive.by_name(name).unwrap(), &mut out).unwrap();
        out
    }

    #[test]
    fn xlsx_translates_legacy_and_threaded_comments_preserving_authors_and_persons() {
        let comments = r#"<comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><authors><author>{{PERSON_qxhpgc2a}}</author><author>Bob Writer</author></authors><commentList><comment ref="A1" authorId="0"><text><r><rPr><b/></rPr><t>First part </t></r><r><t>second part</t></r></text></comment><comment ref="B2" authorId="1"><text><t>Plain note</t></text></comment></commentList></comments>"#;
        let threaded = r#"<threadedComments xmlns="http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments"><threadedComment ref="C1" dT="2026-01-01T00:00:00Z" personId="{P1}"><text>Threaded body text</text></threadedComment></threadedComments>"#;
        let persons = r#"<persons xmlns="http://schemas.microsoft.com/office/spreadsheetml/2018/threadedcomments"><person displayName="Carol Person" id="{P1}"/></persons>"#;
        let bytes = build_xlsx(
            &[
                ("xl/comments1.xml", comments),
                ("xl/threadedComments/threadedComment1.xml", threaded),
            ],
            &[("xl/persons/person1.xml", persons.as_bytes())],
        );
        let doc = StructuredDocument::analyze(&bytes, "notes.xlsx").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["First part second part", "Plain note", "Threaded body text"]
        );
        assert!(doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "xlsx_comment_authors_preserved"));

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[译] {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let c_out = String::from_utf8(read_part(&artifact.bytes, "xl/comments1.xml")).unwrap();
        assert!(c_out.contains("<author>{{PERSON_qxhpgc2a}}</author>"));
        assert!(c_out.contains("<author>Bob Writer</author>"));
        assert!(c_out.contains("[译] First part second part"));
        assert!(c_out.contains("<t></t>") || !c_out.contains("<t>second part</t>"));

        let tc_out = String::from_utf8(read_part(
            &artifact.bytes,
            "xl/threadedComments/threadedComment1.xml",
        ))
        .unwrap();
        assert!(tc_out.contains("<text>[译] Threaded body text</text>"));
        assert_eq!(
            read_part(&artifact.bytes, "xl/persons/person1.xml"),
            persons.as_bytes()
        );
        let re = StructuredDocument::analyze(&artifact.bytes, "out.xlsx").unwrap();
        assert_eq!(re.units.len(), doc.units.len());
    }

    #[test]
    fn xlsx_preserves_persons_part_and_translates_chart_and_textboxes_only() {
        let chart = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><c:chart><c:title><c:tx><c:rich><a:bodyPr/><a:p><a:r><a:t>Sales Overview</a:t></a:r></a:p></c:rich></c:tx></c:title><c:plotArea><c:barChart><c:ser><c:tx><c:strRef><c:f>Data!$B$1</c:f><c:strCache><c:pt idx="0"><c:v>Revenue</c:v></c:pt></c:strCache></c:strRef></c:tx><c:cat><c:strRef><c:f>{{SECRET_x6m3y6l4}}</c:f><c:strCache><c:pt idx="0"><c:v>Q1 North</c:v></c:pt><c:pt idx="1"><c:v>2026</c:v></c:pt></c:strCache></c:strRef></c:cat><c:val><c:numRef><c:f>{{SECRET_sujxm6xu}}</c:f><c:numCache><c:formatCode>General</c:formatCode><c:pt idx="0"><c:v>1.2E-5</c:v></c:pt></c:numCache></c:numRef></c:val></c:ser></c:barChart></c:plotArea></c:chart></c:chartSpace>"#;
        let drawing = r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><xdr:twoCellAnchor><xdr:from><xdr:col>1</xdr:col><xdr:row>2</xdr:row></xdr:from><xdr:sp macro="" textlink=""><xdr:nvSpPr><xdr:cNvPr id="3" name="文本框 2"/></xdr:nvSpPr><xdr:spPr><a:xfrm><a:off x="100" y="200"/></a:xfrm></xdr:spPr><xdr:txBody><a:bodyPr/><a:p><a:r><a:t>Worksheet callout textbox</a:t></a:r></a:p></xdr:txBody></xdr:sp></xdr:twoCellAnchor><xdr:twoCellAnchor><xdr:sp textlink="Data!$A$1"><xdr:txBody><a:p><a:r><a:t>Linked cell mirror</a:t></a:r></a:p></xdr:txBody></xdr:sp></xdr:twoCellAnchor></xdr:wsDr>"#;
        let style_part = b"<cs:chartStyle xmlns:cs=\"x\"></cs:chartStyle>";
        let persons = br#"<persons displayName="Carol Person"/>"#;
        let bytes = build_xlsx(
            &[
                ("xl/charts/chart1.xml", chart),
                ("xl/drawings/drawing1.xml", drawing),
            ],
            &[
                ("xl/charts/style1.xml", style_part),
                ("xl/persons/person1.xml", persons),
                ("xl/media/image1.png", &[9, 8, 7]),
            ],
        );
        let doc = StructuredDocument::analyze(&bytes, "book.xlsx").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        for expected in [
            "Sales Overview",
            "Revenue",
            "Q1 North",
            "Worksheet callout textbox",
        ] {
            assert!(texts.contains(&expected), "缺少 {expected}：{texts:?}");
        }
        for skipped in [
            "Data!$B$1",
            "{{SECRET_x6m3y6l4}}",
            "2026",
            "1.2E-5",
            "Linked cell mirror",
            "Carol Person",
            "文本框 2",
        ] {
            assert!(
                !texts.contains(&skipped),
                "{skipped} 不应被提取翻译：{texts:?}"
            );
        }
        assert!(doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "xlsx_chart_cache_preserved"));

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[译] {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let c_out = String::from_utf8(read_part(&artifact.bytes, "xl/charts/chart1.xml")).unwrap();
        assert!(c_out.contains("<c:f>Data!$B$1</c:f>"));
        assert!(c_out.contains("<c:v>2026</c:v>"));
        assert!(c_out.contains("<c:v>1.2E-5</c:v>"));
        assert!(c_out.contains("[译] Sales Overview"));

        let d_out =
            String::from_utf8(read_part(&artifact.bytes, "xl/drawings/drawing1.xml")).unwrap();
        assert!(d_out.contains("<a:off x=\"100\" y=\"200\"/>"));
        assert!(d_out.contains("name=\"文本框 2\""));
        assert!(d_out.contains("<a:t>[译] Worksheet callout textbox</a:t>"));
        assert!(d_out.contains("<a:t>Linked cell mirror</a:t>"));

        assert_eq!(
            read_part(&artifact.bytes, "xl/charts/style1.xml"),
            style_part
        );
        assert_eq!(
            read_part(&artifact.bytes, "xl/persons/person1.xml"),
            persons
        );
        assert_eq!(
            read_part(&artifact.bytes, "xl/media/image1.png"),
            vec![9, 8, 7]
        );

        let re = StructuredDocument::analyze(&artifact.bytes, "out.xlsx").unwrap();
        assert_eq!(re.units.len(), doc.units.len());
        assert!(re
            .units
            .iter()
            .any(|u| u.source_text == "[译] Worksheet callout textbox"));
    }
}
