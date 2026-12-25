// PPTX 适配器：按演示文稿关系顺序读取幻灯片 XML，仅写回 <a:t> 文本节点。
// 除幻灯片外，还翻译演讲者备注正文、母版/版式非占位固定文字、传统/现代批注、
// SmartArt 数据模型文字与图表文字（c:rich 富文本与字符串缓存 c:strCache/c:strLit 的 c:v）；
// 主题、形状几何、动画、关系、媒体、批注作者列表、SmartArt 绘制缓存与图表内嵌
// 数据工作簿/公式引用/数值缓存等其余部件原样保留。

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
    Comment,
    SmartArt,
    Chart,
}

#[derive(Default)]
struct SpFrame {
    has_ph: bool,
    body_ph: bool,
    in_nv_sp_pr: bool,
    in_tx_body: bool,
}

// 批注正文提取状态：传统批注 <p:cm> 的正文在直接子元素 <p:text>（纯文本）；
// 现代批注 <p188:cm> 与回复在 <txBody><a:p>…<a:t> 中（DrawingML 段落）；
// 线程批注 <threadedComment> 若带 <text> 纯文本子元素同样处理。
// 位置、作者、时间、状态属性以及回复列表以外的元数据都不触碰。
struct CommentItem {
    item_depth: usize,
    plain_text_depth: Option<usize>,
    tx_body_depth: usize,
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
    dgm_t_depth: usize,
    xml_depth: usize,
    comment_items: Vec<CommentItem>,
    /// 图表 `<c:rich>` 富文本块深度（0 = 不在富文本块内）。
    chart_rich_depth: usize,
    /// 图表字符串缓存块（`c:strCache`/`c:multiLvlStrCache`/`c:strLit`）深度。
    chart_str_cache_depth: usize,
    /// 图表系列名块 `<c:tx>` 深度（仅用于覆盖 `<c:tx><c:v>` 字面量系列名）。
    chart_tx_depth: usize,
    /// 当前收集中的 `<c:v>` 文本块深度（`c:pt/c:v` 或 `c:tx/c:v`），用于配对 End。
    chart_v_depth: usize,
    /// `<c:v>` 内聚合的解码文本与片段（处理实体或分段文本事件）。
    chart_v_text: String,
    chart_v_spans: Vec<RawSpan>,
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
            dgm_t_depth: 0,
            xml_depth: 0,
            comment_items: Vec::new(),
            chart_rich_depth: 0,
            chart_str_cache_depth: 0,
            chart_tx_depth: 0,
            chart_v_depth: 0,
            chart_v_text: String::new(),
            chart_v_spans: Vec::new(),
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
            PptPartKind::Comment | PptPartKind::SmartArt | PptPartKind::Chart => false,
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
                    PptPartKind::Comment => self.on_comment_start(local, self_closing),
                    PptPartKind::SmartArt => {
                        if local == "t" {
                            if self.dgm_t_depth == 0 {
                                // <dgm:t> 是文本容器，本地名也是 t；真正的 <a:t> 位于 <a:p> 内。
                                if !self_closing {
                                    self.dgm_t_depth = 1;
                                }
                            } else {
                                // 内层 <a:t>：计入深度以保持 </a:t> 与 </dgm:t> 严格配对。
                                if !self_closing {
                                    self.dgm_t_depth += 1;
                                }
                                self.handle_drawingml_common(local, self_closing);
                            }
                            return Ok(());
                        }
                        if self.dgm_t_depth == 0 {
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
                        self.handle_drawingml_common(local, self_closing);
                    }
                    PptPartKind::Chart => self.on_chart_start(local, self_closing),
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
                    PptPartKind::Comment => self.on_comment_end(local),
                    PptPartKind::SmartArt => {
                        if local == "p" {
                            if self.dgm_t_depth > 0 {
                                if let Some(mut para) = self.paras.pop() {
                                    self.flush_para(&mut para);
                                }
                            }
                            return Ok(());
                        }
                        if local == "t" {
                            if self.dgm_t_depth > 0 {
                                self.dgm_t_depth -= 1;
                                self.end_drawingml_common(local);
                            }
                            return Ok(());
                        }
                        if self.dgm_t_depth > 0 {
                            self.end_drawingml_common(local);
                        }
                    }
                    PptPartKind::Chart => self.on_chart_end(local),
                }
            }
            XmlEvent::Text { start, end, raw } => {
                if self.skip_depth > 0 {
                    return Ok(());
                }
                match self.kind {
                    PptPartKind::SmartArt if self.dgm_t_depth == 0 => return Ok(()),
                    PptPartKind::Chart => self.collect_chart_text(start, end, raw)?,
                    _ => self.collect_t_text(start, end, raw)?,
                }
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

    fn on_comment_start(&mut self, local: String, self_closing: bool) {
        if local == "cm" || local == "threadedComment" {
            if self.comment_items.is_empty() && !self_closing {
                self.comment_items.push(CommentItem {
                    item_depth: self.xml_depth,
                    plain_text_depth: None,
                    tx_body_depth: 0,
                });
            }
            return;
        }
        // 现代批注回复在 replyLst/reply 下；reply 自身的 txBody 内 <a:p> 已由
        // tx_body_depth 覆盖，无需另建 CommentItem。
        if local == "reply" {
            return;
        }
        let Some(item) = self.comment_items.last_mut() else {
            return;
        };
        if item.plain_text_depth.is_some() {
            return;
        }
        if local == "text" {
            // 批注项内的直接 <text> 子元素（传统 p:text 或线程批注的纯文本正文）。
            if self.xml_depth == item.item_depth + 1 && !self_closing {
                item.plain_text_depth = Some(self.xml_depth);
                self.paras.push(ParaBuilder {
                    table: false,
                    in_t: true,
                    ..Default::default()
                });
            }
            return;
        }
        if local == "txBody" {
            if !self_closing {
                item.tx_body_depth += 1;
            }
            return;
        }
        if item.tx_body_depth == 0 {
            return;
        }
        if local == "p" {
            if !self_closing {
                self.paras.push(ParaBuilder {
                    table: false,
                    ..Default::default()
                });
            }
            return;
        }
        self.handle_drawingml_common(local, self_closing);
    }

    fn on_comment_end(&mut self, local: String) {
        if local == "cm" || local == "threadedComment" {
            if self
                .comment_items
                .last()
                .is_some_and(|item| item.item_depth == self.xml_depth + 1)
            {
                self.comment_items.pop();
                self.paras.clear();
            }
            return;
        }
        let Some(item) = self.comment_items.last_mut() else {
            return;
        };
        if let Some(d) = item.plain_text_depth {
            if d == self.xml_depth + 1 {
                item.plain_text_depth = None;
                if let Some(mut para) = self.paras.pop() {
                    self.flush_para(&mut para);
                }
            }
            return;
        }
        if local == "txBody" {
            item.tx_body_depth = item.tx_body_depth.saturating_sub(1);
            return;
        }
        if item.tx_body_depth == 0 {
            return;
        }
        if local == "p" {
            if let Some(mut para) = self.paras.pop() {
                self.flush_para(&mut para);
            }
            return;
        }
        self.end_drawingml_common(local);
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

    fn on_chart_start(&mut self, local: String, self_closing: bool) {
        // 不翻译图表缓存中的公式引用（c:f）或数字缓存（c:numCache/c:numLit），
        // 也不修改 c:formatCode。
        if !self_closing {
            match local.as_str() {
                "rich" => self.chart_rich_depth += 1,
                "strCache" | "multiLvlStrCache" | "strLit" => self.chart_str_cache_depth += 1,
                "tx" => self.chart_tx_depth += 1,
                _ => {}
            }
        }
        if self.chart_rich_depth > 0 {
            if local == "p" {
                if !self_closing {
                    self.paras.push(ParaBuilder {
                        table: false,
                        ..Default::default()
                    });
                }
                return;
            }
            self.handle_drawingml_common(local, self_closing);
            return;
        }
        if self.chart_v_depth > 0 {
            if local == "v" && !self_closing {
                self.chart_v_depth += 1;
            }
            return;
        }
        // 只采集字符串缓存/字面量或系列名（c:tx）里的 <c:v>；数值缓存 c:numCache
        // 中的科学计数法（如 "1.2E-5"）含字母 E，不能被误当文本翻译。
        if local == "v"
            && !self_closing
            && (self.chart_str_cache_depth > 0 || self.chart_tx_depth > 0)
        {
            self.chart_v_depth = 1;
            self.chart_v_text.clear();
            self.chart_v_spans.clear();
        }
    }

    fn on_chart_end(&mut self, local: String) {
        if self.chart_rich_depth > 0 {
            match local.as_str() {
                "rich" => {
                    self.chart_rich_depth -= 1;
                    return;
                }
                "p" => {
                    if let Some(mut para) = self.paras.pop() {
                        self.flush_para(&mut para);
                    }
                    return;
                }
                _ => {
                    self.end_drawingml_common(local);
                    return;
                }
            }
        }
        if local == "v" && self.chart_v_depth > 0 {
            self.chart_v_depth -= 1;
            if self.chart_v_depth == 0 {
                self.flush_chart_v();
            }
            return;
        }
        match local.as_str() {
            "strCache" | "multiLvlStrCache" | "strLit" if self.chart_str_cache_depth > 0 => {
                self.chart_str_cache_depth -= 1;
            }
            "tx" if self.chart_tx_depth > 0 => {
                self.chart_tx_depth -= 1;
            }
            _ => {}
        }
    }

    fn collect_chart_text(
        &mut self,
        start: usize,
        end: usize,
        raw: &str,
    ) -> Result<(), AdapterError> {
        if self.chart_rich_depth > 0 {
            self.collect_t_text(start, end, raw)?;
        } else if self.chart_v_depth > 0 {
            self.chart_v_text.push_str(&decode_xml_entities(raw)?);
            self.chart_v_spans.push(RawSpan {
                start,
                end,
                raw: raw.to_string(),
            });
        }
        Ok(())
    }

    fn flush_chart_v(&mut self) {
        let text = std::mem::take(&mut self.chart_v_text);
        let spans = std::mem::take(&mut self.chart_v_spans);
        let trimmed = split_ws(&text);
        // 只翻译含字母的文本缓存（系列名、分类名、自定义标签）；纯数字/日期/
        // 编号轴刻度或空字符串保持原样，避免把坐标轴数值改成中文/乱格式。
        if trimmed.text.is_empty() || spans.is_empty() {
            return;
        }
        if !trimmed.text.chars().any(|c| c.is_alphabetic()) {
            return;
        }
        // 典型的纯数值格式标签（如 "1,234"、"12.5%"、"2026-01-01"）上面已被
        // is_alphabetic 排除；纯 CJK/拉丁分类名与系列名均含字母。
        let id = unit_id("pptx-chart", self.part, self.units.len());
        self.units.push(TextUnit::new(
            id,
            self.units.len(),
            TextRole::Shape,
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

fn classify_related_part(path: &str) -> Option<PptPartKind> {
    let file = path.rsplit('/').next().unwrap_or(path);
    if !path.contains("_rels/")
        && path.starts_with("ppt/notesSlides/notesSlide")
        && file.ends_with(".xml")
    {
        return Some(PptPartKind::Notes);
    }
    if path.starts_with("ppt/comments/") && file.ends_with(".xml") {
        // 兼容传统 comment1.xml、comment2.xml 与新版 Office 写出的
        // modernComment_100_xxxx.xml；作者列表 commentAuthors.xml 保持原样。
        if (file.starts_with("comment") || file.starts_with("modernComment"))
            && file != "commentAuthors.xml"
        {
            return Some(PptPartKind::Comment);
        }
    }
    if path.starts_with("ppt/threadedComments/")
        && file.starts_with("threadedComment")
        && file.ends_with(".xml")
        && !file.starts_with("threadedCommentEx")
    {
        return Some(PptPartKind::Comment);
    }
    None
}

/// 图表数据与显示 XML：`ppt/charts/chart<N>.xml`（或 Strict 常见同位置命名），
/// 排除 `chartStyle*.xml`、`chartColors*.xml`、`colors*.xml`、`style*.xml`。
fn is_chart_part(path: &str) -> bool {
    if !path.starts_with("ppt/charts/") || path.contains("/_rels/") || !path.ends_with(".xml") {
        return false;
    }
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_prefix("chart")
        .and_then(|rest| rest.strip_suffix(".xml"))
        .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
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

    // 1) 从每张幻灯片的关系文件解析其演讲者备注与批注部件（保持幻灯片顺序）。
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
            if let Some(kind) = classify_related_part(&path) {
                seen.insert(path.clone());
                discovered.push((path, kind));
            }
        }
    }

    // 2) 兜底：某些非标准生成器未写 slide rels 但存在备注/批注部件时，按编号补齐。
    let mut extra_notes = Vec::new();
    let mut extra_comments = Vec::new();
    for name in existing.iter() {
        if seen.contains(*name) {
            continue;
        }
        match classify_related_part(name) {
            Some(PptPartKind::Notes) => extra_notes.push((*name).to_string()),
            Some(PptPartKind::Comment) => extra_comments.push((*name).to_string()),
            _ => {}
        }
    }
    for path in sorted_part_names(extra_notes)
        .into_iter()
        .chain(sorted_part_names(extra_comments))
    {
        if seen.insert(path.clone()) {
            let kind = classify_related_part(&path).unwrap();
            discovered.push((path, kind));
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

    // 4) SmartArt 数据模型（ppt/diagrams/data*.xml）；drawing*.xml 绘制缓存保持原样。
    let mut diagrams = Vec::new();
    for name in existing.iter() {
        let file = name.rsplit('/').next().unwrap_or(name);
        if name.starts_with("ppt/diagrams/") && file.starts_with("data") && file.ends_with(".xml") {
            diagrams.push((*name).to_string());
        }
    }
    for path in sorted_part_names(diagrams) {
        if seen.insert(path.clone()) {
            discovered.push((path, PptPartKind::SmartArt));
        }
    }

    // 5) 图表：ppt/charts/chart*.xml（仅含数字编号的图表部件）。
    let mut charts: Vec<String> = existing
        .iter()
        .filter(|name| !seen.contains(**name) && is_chart_part(name))
        .map(|s| (*s).to_string())
        .collect();
    charts = sorted_part_names(charts);
    for path in charts {
        if seen.insert(path.clone()) {
            discovered.push((path, PptPartKind::Chart));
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
        let mut has_smartart_drawing_cache = false;
        for p in &mut parts {
            if kinds.contains_key(p.path.as_str()) {
                p.role = "pptx_xml_text".to_string();
            } else if p.role != "directory" {
                p.role = "preserved".to_string();
            }
            if p.path.ends_with("vbaProject.bin") {
                has_vba = true;
            }
            if p.path.starts_with("ppt/diagrams/drawing") && p.path.ends_with(".xml") {
                has_smartart_drawing_cache = true;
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
        if has_smartart_drawing_cache {
            warnings.push(DocumentWarning::new(
                "pptx_smartart_cache_preserved",
                "SmartArt 文字已按数据模型翻译；其 drawing 缓存绘制副本保持原样，PowerPoint 打开时会自动刷新，个别预览工具在刷新前可能仍显示缓存旧文字",
            ));
        }
        if discovered.iter().any(|(_, k)| *k == PptPartKind::Chart) {
            warnings.push(DocumentWarning::new(
                "pptx_chart_cache_preserved",
                "图表标题、系列名与分类标签已按图表缓存文字翻译；内嵌数据表与公式引用保持原样，在 PowerPoint 中执行「编辑数据」后标签可能按数据表刷新",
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
            "翻译幻灯片形状与表格文字、演讲者备注、母版与版式非占位固定文字、批注、SmartArt 文字及图表文字；主题、几何、动画、媒体、母版占位提示与图表内嵌数据表保持原样，译文过长可能溢出文本框或备注页",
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
            "传统与现代批注及回复".to_string(),
            "SmartArt 文字".to_string(),
            "图表文字（标题/系列/分类）".to_string(),
        ];
        caps.skipped_parts = vec![
            "母版占位提示文字与主题".to_string(),
            "页码/日期等域文本".to_string(),
            "几何与动画".to_string(),
            "图片与媒体".to_string(),
            "图表内嵌数据表与数值".to_string(),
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

    #[test]
    fn pptx_dedupes_shared_comment_parts_and_handles_strict_custom_prefixes() {
        let p_ns = "http://purl.oclc.org/ooxml/presentationml/main";
        let a_ns = "http://purl.oclc.org/ooxml/drawingml/main";
        let slide1 = format!(
            r#"<pres:sld xmlns:pres="{p_ns}" xmlns:draw="{a_ns}"><pres:cSld><pres:spTree><pres:sp><pres:txBody><draw:p><draw:r><draw:t>Strict slide</draw:t></draw:r></draw:p></pres:txBody></pres:sp></pres:spTree></pres:cSld></pres:sld>"#
        );
        let slide2 = slide1.replace("Strict slide", "Second slide");
        let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments" Target="../comments/comment1.xml"/>
<Relationship Id="rId8" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide2.xml"/>
</Relationships>"#;
        let comment = r#"<legacy:cmLst xmlns:legacy="http://purl.oclc.org/ooxml/presentationml/main"><legacy:cm idx="1" authorId="0"><legacy:text>Shared comment</legacy:text></legacy:cm></legacy:cmLst>"#;
        let notes2 = r#"<pres:notes xmlns:pres="http://purl.oclc.org/ooxml/presentationml/main" xmlns:draw="http://purl.oclc.org/ooxml/drawingml/main"><pres:cSld><pres:spTree><pres:sp><pres:nvSpPr><pres:nvPr><pres:ph type="body"/></pres:nvPr></pres:nvSpPr><pres:txBody><draw:p><draw:r><draw:t>Strict note body</draw:t></draw:r></draw:p></pres:txBody></pres:sp></pres:spTree></pres:cSld></pres:notes>"#;
        let bytes = build_pptx(
            &[
                ("ppt/slides/slide1.xml", &slide1),
                ("ppt/slides/slide2.xml", &slide2),
            ],
            &[
                ("ppt/slides/_rels/slide1.xml.rels", rels.as_bytes()),
                ("ppt/slides/_rels/slide2.xml.rels", rels.as_bytes()),
                ("ppt/comments/comment1.xml", comment.as_bytes()),
                ("ppt/notesSlides/notesSlide2.xml", notes2.as_bytes()),
            ],
        );
        let doc = StructuredDocument::analyze(&bytes, "multi-strict.pptx").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            texts.iter().filter(|t| **t == "Shared comment").count(),
            1,
            "同一批注部件被多张幻灯片引用时只翻译一次：{texts:?}"
        );
        assert!(texts.contains(&"Strict slide"));
        assert!(texts.contains(&"Second slide"));
        assert!(texts.contains(&"Strict note body"));
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[译] {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let comment_out =
            String::from_utf8(read_part(&artifact.bytes, "ppt/comments/comment1.xml")).unwrap();
        assert!(comment_out.contains("[译] Shared comment"));
        assert!(comment_out.contains("legacy:cm"));
        let notes_out = String::from_utf8(read_part(
            &artifact.bytes,
            "ppt/notesSlides/notesSlide2.xml",
        ))
        .unwrap();
        assert!(notes_out.contains("[译] Strict note body"));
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
    fn pptx_translates_legacy_modern_and_threaded_comments_preserving_authors() {
        let slide = r#"<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>S</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let slide_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId10" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/comments" Target="../comments/comment1.xml"/>
<Relationship Id="rId11" Type="http://schemas.microsoft.com/office/2018/10/relationships/comments" Target="../comments/modernComment_100_ABC.xml"/>
<Relationship Id="rId12" Type="http://schemas.microsoft.com/office/2018/10/relationships/threadedComment" Target="../threadedComments/threadedComment1.xml"/>
</Relationships>"#;
        let legacy = r#"<p:cmLst xmlns:p="p"><p:cm authorId="0" dt="2026-01-01T00:00:00" idx="1"><p:pos x="10" y="20"/><p:text>Legacy comment text</p:text></p:cm></p:cmLst>"#;
        let modern = r#"<p188:cmLst xmlns:p188="http://schemas.microsoft.com/office/powerpoint/2018/8/main" xmlns:pc="http://schemas.microsoft.com/office/powerpoint/2013/main/command" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
<p188:cm id="{A}" authorId="{B}" created="2026-01-01T00:00:00Z" status="active">
<pc:sldMkLst><pc:docMk/><pc:sldMk cId="123" sldId="256"/></pc:sldMkLst>
<p188:pos x="100" y="200"/>
<p188:replyLst><p188:reply id="{C}" authorId="{D}" created="2026-01-02T00:00:00Z"><p188:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>Modern reply body</a:t></a:r></a:p></p188:txBody></p188:reply></p188:replyLst>
<p188:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>Modern main body</a:t></a:r></a:p><a:p><a:fld type="slidenum"><a:t>5</a:t></a:fld></a:p></p188:txBody>
</p188:cm>
</p188:cmLst>"#;
        let threaded = r#"<threadedComments xmlns="http://schemas.microsoft.com/office/2017/10/threadedcomments"><threadedComment id="{TC}" personId="{P}" dT="2026-01-03T00:00:00Z" ref="A1"><text>Threaded body</text></threadedComment></threadedComments>"#;
        let authors = br#"<p:cmAuthorLst xmlns:p="p"><p:cmAuthor id="0" name="Author Name" initials="AN" lastIdx="1"/></p:cmAuthorLst>"#;
        let authors2 = br#"<p188:authorLst xmlns:p188="http://schemas.microsoft.com/office/powerpoint/2018/8/main"><p188:author id="{B}" name="Modern Author"/></p188:authorLst>"#;
        let bytes = build_pptx(
            &[("ppt/slides/slide1.xml", slide)],
            &[
                ("ppt/slides/_rels/slide1.xml.rels", slide_rels.as_bytes()),
                ("ppt/comments/comment1.xml", legacy.as_bytes()),
                ("ppt/comments/modernComment_100_ABC.xml", modern.as_bytes()),
                (
                    "ppt/threadedComments/threadedComment1.xml",
                    threaded.as_bytes(),
                ),
                ("ppt/comments/commentAuthors.xml", authors),
                ("ppt/authors.xml", authors2),
            ],
        );
        let doc = StructuredDocument::analyze(&bytes, "comments.pptx").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Legacy comment text"), "{texts:?}");
        assert!(texts.contains(&"Modern main body"), "{texts:?}");
        assert!(texts.contains(&"Modern reply body"), "{texts:?}");
        assert!(texts.contains(&"Threaded body"), "{texts:?}");
        assert!(!texts.contains(&"5"), "{texts:?}");
        assert!(!texts.iter().any(|t| t.contains("Author")), "{texts:?}");

        for part in [
            "ppt/comments/comment1.xml",
            "ppt/comments/modernComment_100_ABC.xml",
            "ppt/threadedComments/threadedComment1.xml",
        ] {
            let p = doc.manifest.parts.iter().find(|p| p.path == part).unwrap();
            assert_eq!(p.role, "pptx_xml_text");
        }

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译:{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert_eq!(
            read_part(&artifact.bytes, "ppt/comments/commentAuthors.xml"),
            authors
        );
        assert_eq!(read_part(&artifact.bytes, "ppt/authors.xml"), authors2);
        let modern_out = String::from_utf8(read_part(
            &artifact.bytes,
            "ppt/comments/modernComment_100_ABC.xml",
        ))
        .unwrap();
        assert!(modern_out.contains("译:Modern main body"));
        assert!(modern_out.contains("译:Modern reply body"));
        assert!(modern_out.contains("<a:t>5</a:t>"));
        assert!(modern_out.contains(r#"status="active""#));
        let legacy_out =
            String::from_utf8(read_part(&artifact.bytes, "ppt/comments/comment1.xml")).unwrap();
        assert!(legacy_out.contains("<p:text>译:Legacy comment text</p:text>"));
        assert!(legacy_out.contains("<p:pos x=\"10\" y=\"20\"/>"));
    }

    #[test]
    fn pptx_translates_smartart_data_text_and_preserves_drawing_cache_and_props() {
        let slide = r#"<p:sld xmlns:p="p" xmlns:a="a" xmlns:dgm="d" xmlns:r="r"><p:cSld><p:spTree><p:graphicFrame><a:graphic><a:graphicData><dgm:relIds r:dm="rId4"/></a:graphicData></a:graphic></p:graphicFrame></p:spTree></p:cSld></p:sld>"#;
        let slide_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/diagramData" Target="../diagrams/data1.xml"/></Relationships>"#;
        let data = r#"<dgm:dataModel xmlns:dgm="http://schemas.openxmlformats.org/drawingml/2006/diagram" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
<dgm:ptLst>
<dgm:pt modelId="{1}" type="doc"><dgm:prSet phldr="1"/><dgm:t><a:bodyPr/><a:lstStyle/><a:p><a:endParaRPr lang="en-US"/></a:p></dgm:t></dgm:pt>
<dgm:pt modelId="{2}"><dgm:prSet phldrT="[文本]"/><dgm:t><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US"/><a:t>Node one</a:t></a:r><a:r><a:t xml:space="preserve"> alpha</a:t></a:r></a:p><a:p><a:r><a:t>Node one second para</a:t></a:r></a:p></dgm:t></dgm:pt>
<dgm:pt modelId="{3}"><dgm:prSet phldrT="[文本]"/><dgm:t><a:p><a:r><a:t>Node two &amp; more</a:t></a:r></a:p></dgm:t></dgm:pt>
</dgm:ptLst>
<dgm:cxnLst><dgm:cxn modelId="{9}" srcId="{2}" destId="{3}" type="parTrans"/></dgm:cxnLst>
</dgm:dataModel>"#;
        let drawing = b"<dsp:drawing><a:t>Cached old node text</a:t></dsp:drawing>";
        let bytes = build_pptx(
            &[("ppt/slides/slide1.xml", slide)],
            &[
                ("ppt/slides/_rels/slide1.xml.rels", slide_rels.as_bytes()),
                ("ppt/diagrams/data1.xml", data.as_bytes()),
                ("ppt/diagrams/drawing1.xml", drawing),
            ],
        );
        let doc = StructuredDocument::analyze(&bytes, "smartart.pptx").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["Node one alpha", "Node one second para", "Node two & more"],
            "SmartArt 只提取内容节点文本：{texts:?}"
        );
        assert!(doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pptx_smartart_cache_preserved"));

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[中]{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert_eq!(
            read_part(&artifact.bytes, "ppt/diagrams/drawing1.xml"),
            drawing,
            "drawing 绘制缓存必须逐字节不变"
        );
        let data_out =
            String::from_utf8(read_part(&artifact.bytes, "ppt/diagrams/data1.xml")).unwrap();
        assert!(
            data_out.contains(
                r#"<a:t>[中]Node one alpha</a:t></a:r><a:r><a:t xml:space="preserve"></a:t></a:r>"#
            ),
            "首个 <a:t> 写译文、后续清空，标签保留：{data_out}"
        );
        assert!(data_out.contains(r#"phldrT="[文本]""#));
        assert!(data_out
            .contains(r#"<dgm:cxn modelId="{9}" srcId="{2}" destId="{3}" type="parTrans"/>"#));
        assert!(data_out.contains("<a:t>[中]Node two &amp; more</a:t>"));

        let re = StructuredDocument::analyze(&artifact.bytes, "smartart_out.pptx").unwrap();
        let re_texts: Vec<&str> = re.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            re_texts,
            vec![
                "[中]Node one alpha",
                "[中]Node one second para",
                "[中]Node two & more"
            ]
        );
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

    #[test]
    fn pptx_translates_chart_text_and_preserves_formulas_numbers_and_workbook() {
        let slide = r#"<p:sld xmlns:p="p" xmlns:a="a" xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:cSld><p:spTree><p:graphicFrame><a:graphic><a:graphicData><c:chart r:id="rId5"/></a:graphicData></a:graphic></p:graphicFrame></p:spTree></p:cSld></p:sld>"#;
        let chart = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
<c:chart>
<c:title><c:tx><c:rich><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>Quarterly Revenue</a:t></a:r></a:p><a:p><a:r><a:t>Annual Summary</a:t></a:r></a:p></c:rich></c:tx></c:title>
<c:plotArea><c:barChart><c:ser>
<c:tx><c:strRef><c:f>Sheet1!$B$1</c:f><c:strCache><c:ptCount val="1"/><c:pt idx="0"><c:v>Alpha Series</c:v></c:pt></c:strCache></c:strRef></c:tx>
<c:cat><c:strRef><c:f>Sheet1!$A$2:$A$3</c:f><c:strCache><c:ptCount val="2"/><c:pt idx="0"><c:v>North Region</c:v></c:pt><c:pt idx="1"><c:v>South Region</c:v></c:pt></c:strCache></c:strRef></c:cat>
<c:val><c:numRef><c:f>Sheet1!$B$2:$B$3</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val="3"/><c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>20</c:v></c:pt><c:pt idx="2"><c:v>1.2E-5</c:v></c:pt></c:numCache></c:numRef></c:val>
</c:ser></c:barChart></c:plotArea>
<c:legend><c:legendPos val="r"/></c:legend>
</c:chart>
<c:externalData r:id="rId1"><c:autoUpdate val="0"/></c:externalData>
</c:chartSpace>"#;
        let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId5" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart" Target="../charts/chart1.xml"/></Relationships>"#;
        let style_part = b"<cs:chartStyle xmlns:cs=\"http://schemas.microsoft.com/office/drawing/2012/chartStyle\"></cs:chartStyle>";
        let workbook = b"PK-fake-xlsx-bytes-kept-byte-identical";
        let bytes = build_pptx(
            &[("ppt/slides/slide1.xml", slide)],
            &[
                ("ppt/slides/_rels/slide1.xml.rels", rels.as_bytes()),
                ("ppt/charts/chart1.xml", chart.as_bytes()),
                ("ppt/charts/chartStyle1.xml", style_part),
                ("ppt/embeddings/Microsoft_Excel_Worksheet1.xlsx", workbook),
            ],
        );
        let doc = StructuredDocument::analyze(&bytes, "chart.pptx").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Quarterly Revenue"), "{texts:?}");
        assert!(texts.contains(&"Annual Summary"));
        assert!(texts.contains(&"Alpha Series"));
        assert!(texts.contains(&"North Region"));
        assert!(texts.contains(&"South Region"));
        assert!(
            !texts
                .iter()
                .any(|t| t.contains("Sheet1") || *t == "10" || *t == "20" || *t == "1.2E-5"),
            "公式与数值缓存不得进入翻译单元：{texts:?}"
        );
        assert!(doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pptx_chart_cache_preserved"));

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[译] {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let c_out = String::from_utf8(read_part(&artifact.bytes, "ppt/charts/chart1.xml")).unwrap();
        assert!(c_out.contains("[译] Quarterly Revenue"), "{c_out}");
        assert!(c_out.contains("[译] Alpha Series"));
        assert!(c_out.contains("[译] North Region"));
        assert!(c_out.contains("<c:f>Sheet1!$B$1</c:f>"));
        assert!(c_out.contains("<c:f>Sheet1!$B$2:$B$3</c:f>"));
        assert!(c_out.contains("<c:v>10</c:v>") && c_out.contains("<c:v>20</c:v>"));
        assert!(c_out.contains("<c:v>1.2E-5</c:v>"));
        assert!(c_out.contains("<c:formatCode>General</c:formatCode>"));
        assert_eq!(
            read_part(
                &artifact.bytes,
                "ppt/embeddings/Microsoft_Excel_Worksheet1.xlsx"
            ),
            workbook
        );
        assert_eq!(
            read_part(&artifact.bytes, "ppt/charts/chartStyle1.xml"),
            style_part
        );

        let re = StructuredDocument::analyze(&artifact.bytes, "out.pptx").unwrap();
        assert_eq!(re.units.len(), doc.units.len());
        assert!(re
            .units
            .iter()
            .any(|u| u.source_text == "[译] Alpha Series"));
    }

    #[test]
    fn pptx_chart_strlit_and_custom_dlbls_translate_numeric_categories_skip() {
        let chart = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
<c:chart><c:plotArea><c:pieChart><c:ser>
<c:cat><c:strLit><c:pt idx="0"><c:v>春季</c:v></c:pt><c:pt idx="1"><c:v>2026</c:v></c:pt></c:strLit></c:cat>
<c:dLbls><c:dLbl><c:idx val="0"/><c:tx><c:rich><a:bodyPr/><a:p><a:r><a:t>Custom label</a:t></a:r></a:p></c:rich></c:tx></c:dLbl></c:dLbls>
</c:ser></c:pieChart></c:plotArea></c:chart></c:chartSpace>"#;
        let slide = r#"<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree/></p:cSld></p:sld>"#;
        let bytes = build_pptx(
            &[("ppt/slides/slide1.xml", slide)],
            &[("ppt/charts/chart2.xml", chart.as_bytes())],
        );
        let doc = StructuredDocument::analyze(&bytes, "pie.pptx").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"春季"));
        assert!(!texts.contains(&"2026"), "纯数字标签不翻译：{texts:?}");
        assert!(texts.contains(&"Custom label"));
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let out = String::from_utf8(read_part(&artifact.bytes, "ppt/charts/chart2.xml")).unwrap();
        assert!(out.contains("<c:v>译春季</c:v>"));
        assert!(out.contains("<c:v>2026</c:v>"));
        assert!(out.contains("译Custom label"));
    }
}
