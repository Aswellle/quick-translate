// DOCX 适配器：修改 word/document.xml、页眉/页脚、脚注/尾注、批注 XML 以及文本框
// （<w:txbxContent>）中的 <w:t> 文本。段落内多个 run 的 <w:t> 合并为一个翻译单元，
// 译文写入首个 <w:t>，其余 <w:t> 清空；mc:AlternateContent 中 Choice 与 Fallback
// 的等价文本框副本共用同一译文；未修改的 OOXML 部件、关系、样式、图片、图形几何
// 与批注扩展元数据原样保留。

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
    "delText",
    "docPart",
    "del",
    "moveFrom",
    "oMath",
    "oMathPara",
    "commentReference",
    "footnoteReference",
    "endnoteReference",
];

/// 绘图/图形容器：其中的非文本框子树仍忽略，但包裹的 <w:txbxContent> 参与翻译。
const DRAWING_CONTAINERS: &[&str] = &["drawing", "pict", "object"];

// 结果随页码、章节号、序号或时间自动变化的域：域结果 <w:t> 不送入翻译，
// 避免把目录页码或页眉页码数字改写、或与相邻标题拼成一个翻译单元。
const NUMERIC_FIELD_KEYWORDS: &[&str] = &[
    "PAGE",
    "PAGEREF",
    "NUMPAGES",
    "SECTIONPAGES",
    "SEQ",
    "DATE",
    "TIME",
    "CREATEDATE",
    "SAVEDATE",
    "PRINTDATE",
    "EDITTIME",
    "LISTNUM",
    "AUTONUM",
    "AUTONUMLGL",
    "AUTONUMOUT",
    "SYMBOL",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldClass {
    Numeric,
    Toc,
    Text,
}

struct FieldFrame {
    simple: bool,
    in_result: bool,
    class: FieldClass,
    after_tab: bool,
    instr: String,
}

fn classify_field(instr: &str) -> FieldClass {
    let trimmed = instr.trim_start();
    if trimmed.starts_with('=') {
        return FieldClass::Numeric;
    }
    let keyword = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    if NUMERIC_FIELD_KEYWORDS.contains(&keyword.as_str()) {
        FieldClass::Numeric
    } else if keyword == "TOC" {
        FieldClass::Toc
    } else {
        FieldClass::Text
    }
}

fn fld_char_type(attrs: &[super::xml_patch::XmlAttr]) -> Option<String> {
    attr_value(attrs, "fldCharType").map(|s| s.to_ascii_lowercase())
}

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

/// 各 XML 部件的正文容器范围：正文/页眉页脚取全部 <w:p>；
/// 脚注尾注跳过 separator/continuationSeparator 等特殊类型条目；
/// 批注只取 <w:comment> 内的段落（Word 的批注回复同样是 comments.xml 中独立的
/// <w:comment> 元素，线程父子关系记录在 commentsExtended.xml，原样保留即可）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum PartMode {
    Body,
    Notes,
    Comments,
}

#[derive(Default)]
struct SdtFrame {
    showing_plc: bool,
    in_pr: bool,
}

struct ParaFrame {
    para: ParaBuilder,
    in_textbox: bool,
}

struct TextBoxFrame {
    prev_ignored: usize,
    start_para: usize,
}

#[derive(Default)]
struct AcFrame {
    /// mc:Choice 分支内文本框单元的区间（[start, end)）。
    choice_range: Option<(usize, usize)>,
    branch: u8,
    branch_start_unit: usize,
}

struct DocxExtractor<'a> {
    part: &'a str,
    header: bool,
    footer: bool,
    mode: PartMode,
    units: Vec<TextUnit>,
    warnings: Vec<DocumentWarning>,
    skip_depth: usize,
    note_skip_depth: usize,
    placeholder_skip_depth: usize,
    comment_depth: usize,
    field_stack: Vec<FieldFrame>,
    in_instr_text: bool,
    sdt_stack: Vec<SdtFrame>,
    placeholder_controls: usize,
    table_depth: usize,
    link_depth: usize,
    paras: Vec<ParaFrame>,
    /// 位于绘图/图形容器内、但不属于 txbxContent 子树的元素嵌套深度。
    ignored_elems: usize,
    txbx_stack: Vec<TextBoxFrame>,
    ac_stack: Vec<AcFrame>,
    field_codes: usize,
    deleted: usize,
}

impl<'a> DocxExtractor<'a> {
    fn new(part: &'a str, header: bool, footer: bool, mode: PartMode) -> Self {
        Self {
            part,
            header,
            footer,
            mode,
            units: Vec::new(),
            warnings: Vec::new(),
            skip_depth: 0,
            note_skip_depth: 0,
            placeholder_skip_depth: 0,
            comment_depth: 0,
            field_stack: Vec::new(),
            in_instr_text: false,
            sdt_stack: Vec::new(),
            placeholder_controls: 0,
            table_depth: 0,
            link_depth: 0,
            paras: Vec::new(),
            ignored_elems: 0,
            txbx_stack: Vec::new(),
            ac_stack: Vec::new(),
            field_codes: 0,
            deleted: 0,
        }
    }

    fn paragraph_allowed(&self) -> bool {
        (self.mode != PartMode::Comments || self.comment_depth > 0)
            && self.skip_depth == 0
            && self.ignored_elems == 0
            && (self.ac_stack.is_empty() || !self.txbx_stack.is_empty())
    }

    fn split_plain_para(&mut self) {
        if self.ignored_elems == 0 {
            self.split_current_para();
        }
    }

    /// 当前位置是否处于不翻译的域区域（域代码区、页码/序号类域结果区、
    /// 或目录条目的页码尾部）。
    fn field_text_suppressed(&self) -> bool {
        self.in_instr_text
            || self.field_stack.iter().any(|f| {
                if f.simple {
                    f.class == FieldClass::Numeric
                } else {
                    !f.in_result
                        || f.class == FieldClass::Numeric
                        || (f.class == FieldClass::Toc && f.after_tab)
                }
            })
    }

    fn in_toc_result(&self) -> bool {
        self.field_stack
            .iter()
            .any(|f| f.class == FieldClass::Toc && f.in_result)
    }

    /// 在域结果或换页/制表边界切分当前段落聚合，避免被跳过的数字结果把前后
    /// 两段文字拼成一个翻译单元。保留原段落的角色属性。
    fn split_current_para(&mut self) {
        let Some(cur) = self.paras.last() else {
            return;
        };
        if cur.para.spans.is_empty() {
            return;
        }
        let heading = cur.para.heading;
        let list = cur.para.list;
        let table = cur.para.table;
        let link = cur.para.link;
        let in_textbox = cur.in_textbox;
        let mut popped = self.paras.pop().unwrap().para;
        Self::flush_para(
            &mut self.units,
            self.part,
            self.header,
            self.footer,
            &mut popped,
            in_textbox,
        );
        self.paras.push(ParaFrame {
            para: ParaBuilder {
                heading,
                list,
                table,
                link,
                ..Default::default()
            },
            in_textbox,
        });
    }

    fn handle_fld_char(&mut self, attrs: &[super::xml_patch::XmlAttr]) {
        match fld_char_type(attrs).as_deref() {
            Some("begin") => {
                self.split_current_para();
                self.field_stack.push(FieldFrame {
                    simple: false,
                    in_result: false,
                    class: FieldClass::Text,
                    after_tab: false,
                    instr: String::new(),
                });
            }
            Some("separate") => {
                if let Some(frame) = self.field_stack.last_mut() {
                    if !frame.simple && !frame.in_result {
                        let class = classify_field(&frame.instr);
                        frame.class = class;
                        frame.in_result = true;
                        self.split_current_para();
                    }
                }
            }
            Some("end") => {
                if let Some(pos) = self.field_stack.iter().rposition(|f| !f.simple) {
                    self.field_stack.truncate(pos);
                    // 域结束时同样切分，避免域后正文被写进域结果的 run（继承超链接等样式）。
                    self.split_current_para();
                }
            }
            _ => {}
        }
    }

    fn flush_para(
        units: &mut Vec<TextUnit>,
        part: &str,
        header: bool,
        footer: bool,
        para: &mut ParaBuilder,
        in_textbox: bool,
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
        let role = if in_textbox {
            TextRole::Shape
        } else if para.heading {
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
        // 占位提示内容控件（showingPlcHdr）整体跳过到对应 sdtContent 结束。
        if self.placeholder_skip_depth > 0 {
            match &event {
                XmlEvent::Start {
                    self_closing: false,
                    ..
                } => self.placeholder_skip_depth += 1,
                XmlEvent::End { .. } => self.placeholder_skip_depth -= 1,
                _ => {}
            }
            return Ok(());
        }
        if self.note_skip_depth > 0 {
            match &event {
                XmlEvent::Start {
                    self_closing: false,
                    ..
                } => {
                    self.note_skip_depth += 1;
                }
                XmlEvent::End { .. } => {
                    self.note_skip_depth -= 1;
                }
                _ => {}
            }
            return Ok(());
        }
        match event {
            XmlEvent::Start {
                name: _,
                local,
                attrs,
                self_closing,
                ..
            } => {
                if local == "instrText" {
                    self.field_codes += 1;
                    self.in_instr_text = !self_closing;
                    return Ok(());
                }
                if self.mode == PartMode::Notes
                    && (local == "footnote" || local == "endnote")
                    && attr_value(&attrs, "type").is_some_and(|t| t != "normal")
                {
                    if !self_closing {
                        self.note_skip_depth = 1;
                    }
                    return Ok(());
                }
                if self.mode == PartMode::Comments && local == "comment" {
                    if !self_closing {
                        self.comment_depth += 1;
                    }
                    return Ok(());
                }
                if local == "sdt" {
                    if !self_closing {
                        self.sdt_stack.push(SdtFrame {
                            showing_plc: false,
                            in_pr: false,
                        });
                    }
                } else if local == "sdtPr" {
                    if let Some(frame) = self.sdt_stack.last_mut() {
                        frame.in_pr = true;
                    }
                    if !self_closing {
                        return Ok(());
                    }
                    if let Some(frame) = self.sdt_stack.last_mut() {
                        frame.in_pr = false;
                    }
                    return Ok(());
                } else if local == "showingPlcHdr" {
                    if let Some(frame) = self.sdt_stack.last_mut() {
                        if frame.in_pr {
                            frame.showing_plc = true;
                        }
                    }
                    return Ok(());
                } else if local == "sdtContent" {
                    let placeholder = self
                        .sdt_stack
                        .last()
                        .map(|f| f.showing_plc)
                        .unwrap_or(false);
                    if placeholder {
                        self.placeholder_controls += 1;
                        self.split_current_para();
                        if !self_closing {
                            self.placeholder_skip_depth = 1;
                        }
                        return Ok(());
                    }
                    if let Some(frame) = self.sdt_stack.last_mut() {
                        frame.in_pr = false;
                    }
                }

                // mc:AlternateContent：跟踪 Choice / Fallback 双分支，仅翻译其
                // 文本框（txbxContent）文字，非文本框内容保持忽略。
                if local == "AlternateContent" {
                    if !self_closing {
                        self.split_plain_para();
                        self.ac_stack.push(AcFrame {
                            branch_start_unit: self.units.len(),
                            ..Default::default()
                        });
                    }
                    return Ok(());
                }
                if local == "Choice" && !self_closing {
                    if let Some(ac) = self.ac_stack.last_mut() {
                        if ac.branch == 0 {
                            ac.branch = 1;
                            ac.branch_start_unit = self.units.len();
                        }
                    }
                    return Ok(());
                }
                if local == "Fallback" && !self_closing {
                    if let Some(ac) = self.ac_stack.last_mut() {
                        if ac.branch == 1 {
                            ac.choice_range = Some((ac.branch_start_unit, self.units.len()));
                            ac.branch = 2;
                            ac.branch_start_unit = self.units.len();
                        }
                    }
                    return Ok(());
                }

                if SKIP_ELEMENTS.contains(&local.as_str()) {
                    if local == "delText" || local == "del" {
                        self.deleted += 1;
                    }
                    if !self_closing {
                        self.skip_depth += 1;
                    }
                    return Ok(());
                }
                if self.skip_depth > 0 {
                    return Ok(());
                }
                if local == "txbxContent" {
                    self.split_plain_para();
                    if !self_closing {
                        let prev_ignored = self.ignored_elems;
                        self.txbx_stack.push(TextBoxFrame {
                            prev_ignored,
                            start_para: self.paras.len(),
                        });
                        self.ignored_elems = 0;
                    }
                    return Ok(());
                }
                if DRAWING_CONTAINERS.contains(&local.as_str()) {
                    if !self_closing {
                        self.ignored_elems = self.ignored_elems.saturating_add(1);
                    }
                    return Ok(());
                }
                if self.ignored_elems > 0 {
                    if !self_closing {
                        self.ignored_elems += 1;
                    }
                    return Ok(());
                }
                // w:ins 与 w:moveTo 显式不在跳过列表中：修订插入和移入的正文
                // 属于用户可见的当前文稿内容，应与上下文一起翻译；
                // w:del / delText / moveFrom 在 SKIP_ELEMENTS 中保持原样。
                if local == "fldChar" {
                    self.handle_fld_char(&attrs);
                    return Ok(());
                }
                if local == "fldSimple" {
                    self.field_codes += 1;
                    self.split_current_para();
                    if !self_closing {
                        let instr = attr_value(&attrs, "instr").unwrap_or("");
                        self.field_stack.push(FieldFrame {
                            simple: true,
                            in_result: true,
                            class: classify_field(instr),
                            after_tab: false,
                            instr: String::new(),
                        });
                    }
                    return Ok(());
                }
                if local == "p" {
                    for frame in &mut self.field_stack {
                        frame.after_tab = false;
                    }
                    if !self_closing && self.paragraph_allowed() {
                        self.paras.push(ParaFrame {
                            para: ParaBuilder {
                                table: self.table_depth > 0,
                                ..Default::default()
                            },
                            in_textbox: !self.txbx_stack.is_empty(),
                        });
                    }
                    return Ok(());
                }
                match local.as_str() {
                    "pStyle" => {
                        if let Some(frame) = self.paras.last_mut() {
                            if let Some(v) = attr_value(&attrs, "val") {
                                let lower = v.to_ascii_lowercase();
                                if lower.starts_with("heading") || lower == "title" {
                                    frame.para.heading = true;
                                }
                            }
                        }
                    }
                    "numPr" => {
                        if let Some(frame) = self.paras.last_mut() {
                            frame.para.list = true;
                        }
                    }
                    "tbl" => {
                        if !self_closing {
                            self.table_depth += 1;
                        }
                    }
                    "hyperlink" => {
                        if let Some(frame) = self.paras.last_mut() {
                            frame.para.link = true;
                        }
                        if !self_closing {
                            self.link_depth += 1;
                        }
                    }
                    "t" => {
                        if !self_closing && !self.field_text_suppressed() {
                            if let Some(frame) = self.paras.last_mut() {
                                frame.para.in_t = true;
                            }
                        }
                    }
                    "br" | "tab" | "cr" => {
                        // 目录条目中的制表符之后是页码区域，标题文字在前半段翻译，
                        // 页码段不并入标题单元。
                        if self.in_toc_result() && local == "tab" {
                            self.split_current_para();
                            for frame in self
                                .field_stack
                                .iter_mut()
                                .filter(|f| f.class == FieldClass::Toc)
                            {
                                frame.after_tab = true;
                            }
                            return Ok(());
                        }
                        // 段落内的换行/制表符保留原标签，在此切分翻译单元，
                        // 避免把译文整体挪到换行符之前。
                        if let Some(frame) = self.paras.last_mut() {
                            if !frame.para.spans.is_empty() {
                                let mut fresh = ParaBuilder {
                                    heading: frame.para.heading,
                                    list: frame.para.list,
                                    table: frame.para.table,
                                    link: frame.para.link,
                                    ..Default::default()
                                };
                                Self::flush_para(
                                    &mut self.units,
                                    self.part,
                                    self.header,
                                    self.footer,
                                    &mut frame.para,
                                    frame.in_textbox,
                                );
                                std::mem::swap(&mut frame.para, &mut fresh);
                            }
                        }
                    }
                    _ => {}
                }
            }
            XmlEvent::End { local, .. } => {
                if local == "instrText" {
                    self.in_instr_text = false;
                    return Ok(());
                }
                if local == "sdt" {
                    if self.placeholder_skip_depth == 0 {
                        self.sdt_stack.pop();
                    }
                    return Ok(());
                }
                if local == "sdtPr" {
                    if let Some(frame) = self.sdt_stack.last_mut() {
                        frame.in_pr = false;
                    }
                    return Ok(());
                }
                if local == "showingPlcHdr" {
                    return Ok(());
                }
                if self.mode == PartMode::Comments && local == "comment" {
                    if self.comment_depth > 0 {
                        self.comment_depth -= 1;
                    }
                    return Ok(());
                }
                if SKIP_ELEMENTS.contains(&local.as_str()) {
                    if self.skip_depth > 0 {
                        self.skip_depth -= 1;
                    }
                    return Ok(());
                }
                if self.skip_depth > 0 {
                    return Ok(());
                }
                if local == "txbxContent" {
                    self.close_textbox();
                    self.split_plain_para();
                    return Ok(());
                }
                if local == "AlternateContent" {
                    if let Some(ac) = self.ac_stack.pop() {
                        let fallback_range = if ac.branch == 2 {
                            Some((ac.branch_start_unit, self.units.len()))
                        } else {
                            None
                        };
                        self.merge_alternate_content_textboxes(ac.choice_range, fallback_range);
                    }
                    self.split_plain_para();
                    return Ok(());
                }
                if local == "Choice" || local == "Fallback" {
                    return Ok(());
                }
                if DRAWING_CONTAINERS.contains(&local.as_str()) {
                    if self.ignored_elems > 0 {
                        self.ignored_elems -= 1;
                    }
                    self.split_plain_para();
                    return Ok(());
                }
                if self.ignored_elems > 0 {
                    self.ignored_elems -= 1;
                    return Ok(());
                }
                if local == "fldSimple" {
                    if let Some(pos) = self.field_stack.iter().rposition(|f| f.simple) {
                        self.field_stack.truncate(pos);
                        self.split_current_para();
                    }
                    return Ok(());
                }
                if local == "p" {
                    if let Some(mut frame) = self.paras.pop() {
                        Self::flush_para(
                            &mut self.units,
                            self.part,
                            self.header,
                            self.footer,
                            &mut frame.para,
                            frame.in_textbox,
                        );
                    }
                    return Ok(());
                }
                match local.as_str() {
                    "t" => {
                        if let Some(frame) = self.paras.last_mut() {
                            frame.para.in_t = false;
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
                if self.placeholder_skip_depth > 0 || self.note_skip_depth > 0 {
                    return Ok(());
                }
                if self.in_instr_text {
                    if let Some(frame) = self.field_stack.last_mut() {
                        if !frame.in_result && frame.instr.len() < 1024 {
                            let decoded = decode_xml_entities(raw)?;
                            let remaining = 1024 - frame.instr.len();
                            frame.instr.extend(decoded.chars().take(remaining));
                        }
                    }
                    return Ok(());
                }
                if self.skip_depth > 0 || self.field_text_suppressed() {
                    return Ok(());
                }
                let in_t = self.paras.last().map(|f| f.para.in_t).unwrap_or(false);
                if !in_t {
                    return Ok(());
                }
                let decoded = decode_xml_entities(raw)?;
                if let Some(frame) = self.paras.last_mut() {
                    frame.para.spans.push(RawSpan {
                        start,
                        end,
                        raw: raw.to_string(),
                    });
                    frame.para.text.push_str(&decoded);
                }
            }
            XmlEvent::CData { .. } => {}
        }
        Ok(())
    }

    fn close_textbox(&mut self) {
        let Some(tb) = self.txbx_stack.pop() else {
            return;
        };
        while self.paras.len() > tb.start_para {
            if let Some(mut frame) = self.paras.pop() {
                Self::flush_para(
                    &mut self.units,
                    self.part,
                    self.header,
                    self.footer,
                    &mut frame.para,
                    true,
                );
            }
        }
        self.ignored_elems = tb.prev_ignored;
    }

    /// 把同一 mc:AlternateContent 下 Choice 与 Fallback 的等价文本框单元合并为
    /// MultiSpans 单元（同一份译文写回两份副本）。区间内的单元只会来自文本框
    /// 段落（非文本框内容在 paragraph_allowed / ignored_elems 中被排除）。
    /// 仅当两份副本单元数相同且对应原文完全一致时按序合并，否则各自独立翻译。
    fn merge_alternate_content_textboxes(
        &mut self,
        choice: Option<(usize, usize)>,
        fallback: Option<(usize, usize)>,
    ) {
        let (Some((cs, ce)), Some((fs, fe))) = (choice, fallback) else {
            return;
        };
        if cs >= ce || ce > fs || fs >= fe || fe > self.units.len() {
            return;
        }
        let choice_items = self.units[cs..ce].to_vec();
        let fallback_items = self.units[fs..fe].to_vec();
        if choice_items.is_empty() || choice_items.len() != fallback_items.len() {
            return;
        }
        for (cu, fu) in choice_items.iter().zip(fallback_items.iter()) {
            let both_spans = matches!(
                (&cu.anchor, &fu.anchor),
                (TextAnchor::TextSpans { .. }, TextAnchor::TextSpans { .. })
            );
            if !both_spans
                || cu.source_text != fu.source_text
                || cu.leading_ws != fu.leading_ws
                || cu.trailing_ws != fu.trailing_ws
            {
                return;
            }
        }
        let mut merged = Vec::with_capacity(choice_items.len());
        for (cu, fu) in choice_items.iter().zip(fallback_items.iter()) {
            let TextAnchor::TextSpans { spans: c_spans, .. } = &cu.anchor else {
                continue;
            };
            let TextAnchor::TextSpans { spans: f_spans, .. } = &fu.anchor else {
                continue;
            };
            merged.push(TextUnit::new(
                cu.id.clone(),
                cs + merged.len(),
                cu.role.clone(),
                &cu.part,
                cu.source_text.clone(),
                cu.leading_ws.clone(),
                cu.trailing_ws.clone(),
                TextAnchor::MultiSpans {
                    part: cu.part.clone(),
                    groups: vec![c_spans.clone(), f_spans.clone()],
                },
            ));
        }
        self.units.truncate(cs);
        self.units.extend(merged);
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
    for note_part in [
        "word/footnotes.xml",
        "word/endnotes.xml",
        "word/comments.xml",
    ] {
        if names.iter().any(|n| n == note_part) {
            text_parts.push(note_part.to_string());
        }
    }
    let mut parts = entries;
    for part in &mut parts {
        if text_parts.contains(&part.path) {
            part.role = "docx_xml_text".to_string();
        } else if part.role != "directory" {
            part.role = "preserved".to_string();
        }
    }
    Ok((text_parts, parts))
}

fn extract_part(
    xml: &str,
    part: &str,
    header: bool,
    footer: bool,
    mode: PartMode,
) -> Result<(Vec<TextUnit>, Vec<DocumentWarning>), AdapterError> {
    let mut extractor = DocxExtractor::new(part, header, footer, mode);
    scan_xml(xml, |event| extractor.on_event(event))?;
    let mut warnings = extractor.warnings;
    if extractor.field_codes > 0 {
        warnings.push(DocumentWarning::new(
            "docx_fields_preserved",
            "域代码及页码/页数/序号等自动编号域的显示结果保持原样，目录标题等普通文字正常翻译",
        ));
    }
    if extractor.placeholder_controls > 0 {
        warnings.push(DocumentWarning::new(
            "docx_placeholder_preserved",
            "内容控件中的占位提示文字保持原样，不参与翻译",
        ));
    }
    if extractor.deleted > 0 {
        warnings.push(DocumentWarning::new(
            "docx_tracked_deletions_preserved",
            "修订删除与移出的内容保持原样；修订插入与移入的文字正常翻译",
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
            let mode = match part.as_str() {
                "word/footnotes.xml" | "word/endnotes.xml" => PartMode::Notes,
                "word/comments.xml" => PartMode::Comments,
                _ => PartMode::Body,
            };
            let _ = i;
            let (part_units, part_warnings) = extract_part(xml, part, header, footer, mode)?;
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
            "脚注与尾注".to_string(),
            "批注与批注回复".to_string(),
            "文本框文字".to_string(),
        ];
        caps.skipped_parts = vec![
            "域代码与页码/序号域结果".to_string(),
            "修订删除/移出内容".to_string(),
            "内容控件占位提示".to_string(),
            "纯图形/嵌入对象（非文本框）".to_string(),
            "样式与图片".to_string(),
        ];
        if parts.iter().any(|p| p.path.ends_with("vbaProject.bin")) {
            warnings.push(DocumentWarning::new(
                "docx_macros_preserved",
                "文档中的宏代码保持原样，不会执行",
            ));
        }
        warnings.push(DocumentWarning::new(
            "docx_reflow",
            "译文长度变化可能引起换行与分页变化；文本框内的长译文也可能超出文本框尺寸，请用 Office 打开核对",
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
        let escaped = escape_xml_text(&single_line(translated));
        match &unit.anchor {
            TextAnchor::TextSpans { part, spans } => {
                if spans.is_empty() {
                    return Err(AdapterError::InvalidAnchor(format!(
                        "单元 {} 缺少文本片段",
                        unit.id
                    )));
                }
                let mut repls = vec![String::new(); spans.len()];
                repls[0] = format!("{}{}{}", unit.leading_ws, escaped, unit.trailing_ws);
                let entry = per_part.entry(part.clone()).or_default();
                entry.0.extend(spans.iter().cloned());
                entry.1.extend(repls);
            }
            TextAnchor::MultiSpans { part, groups } => {
                if groups.is_empty() || groups.iter().any(|g| g.is_empty()) {
                    return Err(AdapterError::InvalidAnchor(format!(
                        "单元 {} 的副本片段组为空",
                        unit.id
                    )));
                }
                let entry = per_part.entry(part.clone()).or_default();
                for group in groups {
                    let mut repls = vec![String::new(); group.len()];
                    repls[0] = format!("{}{}{}", unit.leading_ws, escaped, unit.trailing_ws);
                    entry.0.extend(group.iter().cloned());
                    entry.1.extend(repls);
                }
            }
            _ => {
                return Err(AdapterError::InvalidAnchor(
                    "XML 文本单元锚点类型错误".to_string(),
                ));
            }
        }
    }
    // 文本框副本（AlternateContent Choice/Fallback）在 XML 字节位置与提取顺序
    // 不完全一致；各单元 span 互不重叠，按起始字节升序排序后统一应用。
    for (spans, repls) in per_part.values_mut() {
        let mut pairs: Vec<(usize, RawSpan, String)> = std::mem::take(spans)
            .into_iter()
            .zip(std::mem::take(repls))
            .enumerate()
            .map(|(i, (s, r))| (i, s, r))
            .collect();
        pairs.sort_by_key(|(seq, s, _)| (s.start, *seq));
        for (_, s, r) in pairs {
            spans.push(s);
            repls.push(r);
        }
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
    fn docx_translates_footnotes_endnotes_and_comments_but_preserves_metadata() {
        let document = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
<w:p><w:r><w:t>Body with note</w:t></w:r><w:r><w:footnoteReference w:id="2"/></w:r><w:r><w:t> and endnote</w:t></w:r></w:p>
</w:body></w:document>"#;
        let footnotes = r#"<w:footnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:footnote w:type="separator" w:id="-1"><w:p><w:r><w:separator/></w:r><w:r><w:t>separator label</w:t></w:r></w:p></w:footnote>
<w:footnote w:type="continuationSeparator" w:id="0"><w:p><w:r><w:t>continuation label</w:t></w:r></w:p></w:footnote>
<w:footnote w:id="2"><w:p><w:r><w:t xml:space="preserve"> Footnote body </w:t></w:r></w:p><w:p><w:r><w:t>Second note paragraph</w:t></w:r></w:p></w:footnote>
</w:footnotes>"#;
        let endnotes = r#"<w:endnotes xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:endnote w:type="separator" w:id="-1"><w:p><w:r><w:t>endnote sep</w:t></w:r></w:p></w:endnote>
<w:endnote w:id="3"><w:p><w:r><w:t>Endnote body</w:t></w:r></w:p></w:endnote>
</w:endnotes>"#;
        let comments = r#"<w:comments xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:comment w:id="10" w:author="Alice" w:date="2026-01-01T00:00:00Z"><w:p><w:r><w:t>First thread comment</w:t></w:r></w:p></w:comment>
<w:comment w:id="11" w:author="Bob" w:date="2026-01-02T00:00:00Z"><w:p><w:r><w:t>Reply to first thread</w:t></w:r></w:p></w:comment>
</w:comments>"#;
        let comments_ext = br#"<w15:commentsEx xmlns:w15="http://schemas.microsoft.com/office/word/2012/wordml"><w15:commentEx w15:paraId="11111111"/><w15:commentEx w15:paraId="22222222" w15:paraIdParent="11111111"/></w15:commentsEx>"#;
        let people = br#"<w15:people xmlns:w15="http://schemas.microsoft.com/office/word/2012/wordml"><w15:person w15:author="Alice"/></w15:people>"#;
        let bytes = build_docx(&[
            ("word/document.xml", document.as_bytes()),
            ("word/footnotes.xml", footnotes.as_bytes()),
            ("word/endnotes.xml", endnotes.as_bytes()),
            ("word/comments.xml", comments.as_bytes()),
            ("word/commentsExtended.xml", comments_ext),
            ("word/people.xml", people),
        ]);
        let doc = StructuredDocument::analyze(&bytes, "notes.docx").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Body with note and endnote"));
        assert!(texts.contains(&"Footnote body"));
        assert!(texts.contains(&"Second note paragraph"));
        assert!(texts.contains(&"Endnote body"));
        assert!(texts.contains(&"First thread comment"));
        assert!(texts.contains(&"Reply to first thread"));
        for absent in [
            "separator label",
            "continuation label",
            "endnote sep",
            "Alice",
            "Bob",
        ] {
            assert!(!texts.contains(&absent), "不应提取：{}", absent);
        }
        assert!(!doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "docx_notes_preserved"));
        for part_name in [
            "word/footnotes.xml",
            "word/endnotes.xml",
            "word/comments.xml",
        ] {
            let part = doc
                .manifest
                .parts
                .iter()
                .find(|p| p.path == part_name)
                .unwrap();
            assert_eq!(part.role, "docx_xml_text");
        }
        for part_name in ["word/commentsExtended.xml", "word/people.xml"] {
            let part = doc
                .manifest
                .parts
                .iter()
                .find(|p| p.path == part_name)
                .unwrap();
            assert_eq!(part.role, "preserved");
        }

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[T] {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive =
            zip::ZipArchive::new(std::io::Cursor::new(artifact.bytes.as_slice())).unwrap();
        for (name, expected) in [
            ("word/commentsExtended.xml", comments_ext.as_slice()),
            ("word/people.xml", people.as_slice()),
        ] {
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut archive.by_name(name).unwrap(), &mut data).unwrap();
            assert_eq!(data, expected, "{} 必须逐字节不变", name);
        }
        let mut comments_out = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("word/comments.xml").unwrap(),
            &mut comments_out,
        )
        .unwrap();
        assert!(comments_out.contains(r#"w:author="Alice""#));
        assert!(comments_out.contains("[T] First thread comment"));
        assert!(comments_out.contains("[T] Reply to first thread"));
        drop(archive);

        let footnotes_out = {
            let mut archive =
                zip::ZipArchive::new(std::io::Cursor::new(artifact.bytes.as_slice())).unwrap();
            let mut s = String::new();
            std::io::Read::read_to_string(
                &mut archive.by_name("word/footnotes.xml").unwrap(),
                &mut s,
            )
            .unwrap();
            s
        };
        assert!(footnotes_out.contains("separator label"));
        assert!(footnotes_out.contains("[T] Footnote body"));
        assert!(footnotes_out.contains("> [T] Footnote body </w:t>"));
    }

    #[test]
    fn docx_isolates_numeric_field_results_and_keeps_toc_titles() {
        let document = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
<w:p><w:r><w:t>Page </w:t></w:r><w:r><w:fldChar w:fldCharType="begin"/></w:r><w:r><w:instrText xml:space="preserve"> PAGE </w:instrText></w:r><w:r><w:fldChar w:fldCharType="separate"/></w:r><w:r><w:t>12</w:t></w:r><w:r><w:fldChar w:fldCharType="end"/></w:r><w:r><w:t> of </w:t></w:r><w:r><w:fldSimple w:instr=" NUMPAGES "><w:r><w:t>48</w:t></w:r></w:fldSimple></w:r><w:r><w:t> total</w:t></w:r></w:p>
<w:p><w:r><w:fldChar w:fldCharType="begin"/></w:r><w:r><w:instrText> TOC \o "1-3" </w:instrText></w:r><w:r><w:fldChar w:fldCharType="separate"/></w:r><w:r><w:t>Chapter One</w:t></w:r><w:r><w:tab/></w:r><w:r><w:t>12</w:t></w:r><w:fldChar w:fldCharType="end"/><w:r><w:t>Trailing prose</w:t></w:r></w:p>
<w:p><w:fldSimple w:instr=" PAGEREF _Toc1 \h "><w:r><w:t>99</w:t></w:r></w:fldSimple><w:r><w:t>Heading after ref</w:t></w:r></w:p>
<w:p><w:r><w:t xml:space="preserve">Go to </w:t></w:r><w:fldSimple w:instr=" HYPERLINK &quot;https://example.com&quot; "><w:r><w:t>Visit site</w:t></w:r></w:fldSimple><w:r><w:t xml:space="preserve"> today</w:t></w:r></w:p>
<w:p><w:r><w:fldChar w:fldCharType="begin"/></w:r><w:r><w:instrText> REF _Ref1 \h </w:instrText></w:r><w:r><w:fldChar w:fldCharType="separate"/></w:r><w:r><w:t>see section Alpha</w:t></w:r><w:r><w:fldChar w:fldCharType="end"/></w:r></w:p>
</w:body></w:document>"#;
        let bytes = build_docx(&[("word/document.xml", document.as_bytes())]);
        let doc = StructuredDocument::analyze(&bytes, "fields.docx").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Page"), "页码前文字独立成单元：{texts:?}");
        assert!(
            texts.contains(&"of"),
            "页码与总页数之间的文字独立成单元：{texts:?}"
        );
        assert!(
            texts.contains(&"total"),
            "总页数之后的文字独立成单元：{texts:?}"
        );
        assert!(
            texts.contains(&"Chapter One"),
            "目录标题正常翻译：{texts:?}"
        );
        assert!(texts.contains(&"Trailing prose"));
        assert!(texts.contains(&"Heading after ref"));
        assert!(texts.contains(&"Visit site"));
        assert!(
            texts.contains(&"Go to"),
            "域前正文不与超链接域合并：{texts:?}"
        );
        assert!(
            texts.contains(&"today"),
            "域后正文不与超链接域合并：{texts:?}"
        );
        assert!(!texts.iter().any(|t| t.contains("Visit site today")));
        assert!(texts.contains(&"see section Alpha"));
        for forbidden in [
            "12",
            "48",
            "99",
            "PAGE",
            "NUMPAGES",
            "PAGEREF",
            "Chapter One 12",
        ] {
            assert!(
                !texts
                    .iter()
                    .any(|t| *t == forbidden || t.contains(forbidden)),
                "不应提取域代码或数字结果 {forbidden}：{texts:?}"
            );
        }
        assert!(doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "docx_fields_preserved"));

        // 写回验证：域代码、页码结果完全不动，目录标题被替换。
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译({})", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
        let mut out = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("word/document.xml").unwrap(), &mut out)
            .unwrap();
        assert!(out.contains("<w:instrText xml:space=\"preserve\"> PAGE </w:instrText>"));
        assert!(out.contains("<w:t>12</w:t>"));
        assert!(out.contains("<w:t>48</w:t>"));
        assert!(out.contains("<w:t>99</w:t>"));
        assert!(out.contains("译(Chapter One)"));
        assert!(!out.contains("Chapter One</w:t>"));
        // 重新分析译文文件不报错且不含数字结果
        drop(archive);
        let re = StructuredDocument::analyze(&artifact.bytes, "fields_out.docx").unwrap();
        assert!(re.units.iter().all(|u| u.source_text != "12"));
    }

    #[test]
    fn docx_translates_insertions_and_move_to_but_skips_deletions_and_placeholders() {
        let document = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>
<w:p>
  <w:del><w:r><w:delText>Deleted run</w:delText></w:r></w:del>
  <w:moveFrom><w:r><w:t>Moved from run</w:t></w:r></w:moveFrom>
  <w:ins w:id="2" w:author="A"><w:r><w:t>Inserted sentence</w:t></w:r></w:ins>
  <w:moveTo w:id="3" w:author="A"><w:r><w:t>Moved to sentence</w:t></w:r></w:moveTo>
  <w:r><w:t> Normal text</w:t></w:r>
</w:p>
<w:sdt>
  <w:sdtPr><w:alias w:val="ph"/><w:showingPlcHdr/></w:sdtPr>
  <w:sdtContent><w:p><w:r><w:t>Click here to enter text.</w:t></w:r></w:p></w:sdtContent>
</w:sdt>
<w:sdt>
  <w:sdtPr><w:alias w:val="real"/></w:sdtPr>
  <w:sdtContent><w:p><w:r><w:t>Real control content</w:t></w:r></w:p></w:sdtContent>
</w:sdt>
<w:p><w:r><w:t>After controls</w:t></w:r></w:p>
</w:body></w:document>"#;
        let bytes = build_docx(&[("word/document.xml", document.as_bytes())]);
        let doc = StructuredDocument::analyze(&bytes, "rev.docx").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(
            texts.contains(&"Inserted sentenceMoved to sentence Normal text"),
            "{texts:?}"
        );
        assert!(texts.contains(&"Real control content"));
        assert!(texts.contains(&"After controls"));
        assert!(
            !texts.iter().any(|t| t.contains("Deleted run")),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("Moved from run")),
            "{texts:?}"
        );
        assert!(!texts.iter().any(|t| t.contains("Click here")), "{texts:?}");
        assert!(doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "docx_placeholder_preserved"));

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("<{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&artifact.bytes)).unwrap();
        let mut out = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("word/document.xml").unwrap(), &mut out)
            .unwrap();
        assert!(out.contains("<w:delText>Deleted run</w:delText>"));
        assert!(out.contains("<w:t>Moved from run</w:t>"));
        assert!(out.contains("<w:t>Click here to enter text.</w:t>"));
        assert!(out.contains("<w:showingPlcHdr/>"));
        assert!(out.contains("&lt;Inserted sentenceMoved to sentence Normal text"));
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

    #[test]
    fn docx_translates_vml_and_drawingml_textboxes_and_keeps_geometry() {
        let document = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:v="urn:schemas-microsoft-com:vml" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape">
<w:body>
<w:p><w:r><w:t>Before box</w:t></w:r></w:p>
<w:p><w:r><w:pict><v:shape id="s1" style="position:absolute;width:200pt;height:60pt"><v:textbox><w:txbxContent>
<w:p><w:r><w:t>VML box </w:t></w:r><w:r><w:t>paragraph one.</w:t></w:r></w:p>
<w:p><w:r><w:t>Second line in box</w:t></w:r></w:p>
</w:txbxContent></v:textbox></v:shape></w:pict></w:r></w:p>
<w:p><w:r><w:t>After box</w:t></w:r></w:p>
<w:p><w:drawing><wp:inline><a:graphic><a:graphicData><wps:wsp><wps:txbx><w:txbxContent><w:p><w:r><w:t>DrawingML inline box</w:t></w:r></w:p></w:txbxContent></wps:txbx></wps:wsp></a:graphicData></a:graphic></wp:inline></w:drawing></w:p>
</w:body></w:document>"#;
        let bytes = build_docx(&[("word/document.xml", document.as_bytes())]);
        let doc = StructuredDocument::analyze(&bytes, "boxes.docx").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "Before box",
                "VML box paragraph one.",
                "Second line in box",
                "After box",
                "DrawingML inline box",
            ]
        );
        assert!(
            !doc.manifest
                .warnings
                .iter()
                .any(|w| w.code == "docx_textbox_preserved"),
            "文本框已翻译后不应再报 docx_textbox_preserved"
        );
        assert!(doc
            .manifest
            .capabilities
            .supported_parts
            .iter()
            .any(|p| p == "文本框文字"));

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("译{}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive =
            zip::ZipArchive::new(std::io::Cursor::new(artifact.bytes.as_slice())).unwrap();
        let mut xml = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("word/document.xml").unwrap(), &mut xml)
            .unwrap();
        assert!(xml.contains("译VML box paragraph one."));
        assert!(xml.contains("译Second line in box"));
        assert!(xml.contains("译DrawingML inline box"));
        assert!(xml.contains("译Before box") && xml.contains("译After box"));
        assert!(xml.contains(r#"style="position:absolute;width:200pt;height:60pt""#));
        assert!(xml.contains("<w:t>译VML box paragraph one.</w:t>"));

        let re = StructuredDocument::analyze(&artifact.bytes, "out.docx").unwrap();
        assert_eq!(re.units.len(), doc.units.len());
    }

    #[test]
    fn docx_alternate_content_choice_and_fallback_share_one_translation() {
        let document = r##"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" xmlns:v="urn:schemas-microsoft-com:vml" xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape">
<w:body>
<w:p><w:r><w:t>Lead paragraph</w:t></w:r><mc:AlternateContent>
<mc:Choice Requires="wps"><w:drawing><wps:wsp><wps:txbx><w:txbxContent><w:p><w:r><w:t>Box alpha title</w:t></w:r></w:p><w:p><w:r><w:t>Box alpha body</w:t></w:r></w:p></w:txbxContent></wps:txbx></wps:wsp></w:drawing></mc:Choice>
<mc:Fallback><w:pict><v:shape id="s1"><v:textbox><w:txbxContent><w:p><w:r><w:t>Box alpha title</w:t></w:r></w:p><w:p><w:r><w:t>Box alpha body</w:t></w:r></w:p></w:txbxContent></v:textbox></v:shape></w:pict></mc:Fallback>
</mc:AlternateContent><w:r><w:t>Tail paragraph</w:t></w:r></w:p>
</w:body></w:document>"##;
        let bytes = build_docx(&[("word/document.xml", document.as_bytes())]);
        let doc = StructuredDocument::analyze(&bytes, "ac.docx").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "Lead paragraph",
                "Box alpha title",
                "Box alpha body",
                "Tail paragraph"
            ]
        );
        let results = vec![
            UnitResult::done(&doc.units[0], "导语"),
            UnitResult::done(&doc.units[1], "标题译文"),
            UnitResult::done(&doc.units[2], "正文译文"),
            UnitResult::done(&doc.units[3], "结尾"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        let mut archive =
            zip::ZipArchive::new(std::io::Cursor::new(artifact.bytes.as_slice())).unwrap();
        let mut xml = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("word/document.xml").unwrap(), &mut xml)
            .unwrap();
        assert_eq!(xml.matches("标题译文").count(), 2, "{xml}");
        assert_eq!(xml.matches("正文译文").count(), 2, "{xml}");
        assert_eq!(xml.matches("标题译文").count(), 2);
        let re = StructuredDocument::analyze(&artifact.bytes, "out.docx").unwrap();
        let re_texts: Vec<_> = re.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(re_texts, vec!["导语", "标题译文", "正文译文", "结尾"]);
    }

    #[test]
    fn docx_alternate_content_mismatched_fallback_keeps_independent_units() {
        let document = r##"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" xmlns:v="urn:schemas-microsoft-com:vml" xmlns:wps="http://schemas.microsoft.com/office/word/2010/wordprocessingShape">
<w:body>
<w:p><mc:AlternateContent>
<mc:Choice Requires="wps"><w:drawing><wps:wsp><wps:txbx><w:txbxContent><w:p><w:r><w:t>Primary branch text</w:t></w:r></w:p></w:txbxContent></wps:txbx></wps:wsp></w:drawing></mc:Choice>
<mc:Fallback><w:pict><v:shape id="s1"><v:textbox><w:txbxContent><w:p><w:r><w:t>Different legacy text</w:t></w:r></w:p></w:txbxContent></v:textbox></v:shape></w:pict></mc:Fallback>
</mc:AlternateContent></w:p>
</w:body></w:document>"##;
        let bytes = build_docx(&[("word/document.xml", document.as_bytes())]);
        let doc = StructuredDocument::analyze(&bytes, "ac_diff.docx").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(texts, vec!["Primary branch text", "Different legacy text"]);
        let results = vec![
            UnitResult::done(&doc.units[0], "主分支译文"),
            UnitResult::done(&doc.units[1], "兼容分支译文"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        let re = StructuredDocument::analyze(&artifact.bytes, "out.docx").unwrap();
        let re_texts: Vec<_> = re.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(re_texts, vec!["主分支译文", "兼容分支译文"]);
    }

    #[test]
    fn docx_header_textbox_is_translated_without_geometry_change() {
        let document = r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Main body</w:t></w:r></w:p></w:body></w:document>"#;
        let header = r#"<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:v="urn:schemas-microsoft-com:vml"><w:p><w:r><w:t>Header plain</w:t></w:r><w:r><w:pict><v:rect style="width:100pt"><v:textbox><w:txbxContent><w:p><w:r><w:t>Header banner text</w:t></w:r></w:p></w:txbxContent></v:textbox></v:rect></w:pict></w:r></w:p></w:hdr>"#;
        let bytes = build_docx(&[
            ("word/document.xml", document.as_bytes()),
            ("word/header1.xml", header.as_bytes()),
        ]);
        let doc = StructuredDocument::analyze(&bytes, "h.docx").unwrap();
        let texts: Vec<_> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(texts.contains(&"Header plain"));
        assert!(texts.contains(&"Header banner text"));
        assert!(texts.contains(&"Main body"));
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[T] {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let re = StructuredDocument::analyze(&artifact.bytes, "out.docx").unwrap();
        let re_texts: Vec<_> = re.units.iter().map(|u| u.source_text.as_str()).collect();
        assert!(re_texts.iter().any(|t| t.contains("Header banner text")));
        assert!(re_texts.iter().any(|t| t.contains("Header plain")));
    }
}
