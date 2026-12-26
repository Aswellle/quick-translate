// RTF 结构保留适配器：字节级扫描 RTF 组与控制字，聚合段内跨行内格式控制字的文字，
// 写回时只替换文本 token 所在的精确字节区间，原样保留所有组括号、字体表、颜色表、
// 样式表、图片、对象、域指令、批注以及 `\par`/`\line`/`\tab`/`\cell` 等排版控制字。
//
// 同一组内的行内格式控制字（`\b`、`\i`、`\fN`、`\fsN` 等）只切分物理文本片段而不结束
// 逻辑翻译单元；组边界与段落/换行/制表/单元格等结构控制字处结束当前单元，保证局部格式
// 与排版位置不被打乱。
//
// 非 ASCII 译文统一编码为 `\uN<fallback>`（按所在组的 `\ucN` 补齐 `uc` 个 `?` 回退字符，
// 避免阅读器把回退字符之外的内容误吞），ASCII 字符原样输出并转义 `\`/`{`/`}`。
// 原文件可以包含非 UTF-8 的字节（如 `\ansicpg936` 的 GBK 字节），因此补丁与锚点校验
// 一律在 `&[u8]` 上进行，不经过整文件 UTF-8 字符串转换。

use std::collections::{HashMap, HashSet};

use sha2::{Digest, Sha256};

use crate::domain::document_import::DocFormat;

use super::patch::{single_line, split_ws, unit_id};
use super::{
    base_capabilities, dedup_warnings, AdapterAnalysis, AdapterError, DocumentAdapter,
    DocumentManifest, DocumentWarning, ExportArtifact, PackagePartSummary, RawSpan,
    StructurePreservation, TextAnchor, TextRole, TextUnit,
};

pub(crate) static RTF_ADAPTER: RtfAdapter = RtfAdapter;

pub(crate) struct RtfAdapter;

const RTF_MIME: &str = "application/rtf";
const MAX_RTF_DEPTH: usize = 512;

/// 非正文目的地组（控制字统一小写后比较）：整组原样保留，不进入翻译单元。
/// 页眉页脚（header*/footer*）与超链接域显示结果（fldrslt）不在此列，属于可见文字。
fn is_destination(word_lower: &str) -> bool {
    matches!(
        word_lower,
        "fonttbl"
            | "colortbl"
            | "stylesheet"
            | "info"
            | "pict"
            | "object"
            | "objdata"
            | "datafield"
            | "listtable"
            | "listoverridetable"
            | "listtext"
            | "pntext"
            | "revtbl"
            | "rsidtbl"
            | "generator"
            | "themedata"
            | "colorschememapping"
            | "datastore"
            | "latentstyles"
            | "mmathpr"
            | "filetbl"
            | "xmlnstbl"
            | "pgdsctbl"
            | "shppict"
            | "nonshppict"
            | "fldinst"
            | "annotation"
            | "bkmkstart"
            | "bkmkend"
    )
}

#[derive(Clone)]
struct GroupState {
    skip: bool,
    /// `\ucN`：`\uN` 后跟随的回退字符数（默认 1）。
    uc: usize,
    role: Option<TextRole>,
    /// 当前组 `{` 的字节偏移（根组为 `usize::MAX`）。
    open_pos: usize,
}

/// 一个物理连续文本片段：区间内只含纯文本字节、`\'hh`、转义字符或单个 `\uN`（含回退字节），
/// 不含括号与格式控制字。
struct PhysicalSpan {
    start: usize,
    end: usize,
    /// 用于按代码页解码的字节流（`\uN` 片段不进此缓冲，直接产生 Unicode 字符）。
    byte_buf: Vec<u8>,
}

/// 当前逻辑翻译单元的聚合缓冲：由同一组内多个物理片段组成。
#[derive(Default)]
struct UnitBuilder {
    text: String,
    /// `(start, end)` 字节区间列表，升序且不重叠。
    spans: Vec<(usize, usize)>,
}

struct RtfScan {
    units: Vec<TextUnit>,
    /// 每个物理文本片段 `(start, end)` 对应的生效 `\ucN` 值，写回编码时逐片段精确查取。
    span_uc: HashMap<(usize, usize), usize>,
    /// 外层非翻译目的地组（父组未被跳过、自身被跳过）的完整原始字节切片，供导出校验。
    preserved_groups: Vec<Vec<u8>>,
    warnings: Vec<DocumentWarning>,
}

fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

fn rtf_encoding(codepage: u16) -> &'static encoding_rs::Encoding {
    let label: Option<&'static str> = match codepage {
        65001 => Some("utf-8"),
        936 => Some("gbk"),
        950 => Some("big5"),
        932 => Some("shift_jis"),
        949 => Some("euc-kr"),
        874 => Some("windows-874"),
        1250 => Some("windows-1250"),
        1251 => Some("windows-1251"),
        1252 => Some("windows-1252"),
        1253 => Some("windows-1253"),
        1254 => Some("windows-1254"),
        1255 => Some("windows-1255"),
        1256 => Some("windows-1256"),
        1257 => Some("windows-1257"),
        1258 => Some("windows-1258"),
        _ => None,
    };
    label
        .and_then(|l| encoding_rs::Encoding::for_label(l.as_bytes()))
        .unwrap_or(encoding_rs::WINDOWS_1252)
}

/// 计算 `\uN` 后紧跟的 `uc` 个回退字符在源字节中占到的结束位置（不越界吞括号/控制字）。
fn fallback_end(bytes: &[u8], mut pos: usize, uc: usize) -> usize {
    let mut left = uc;
    while pos < bytes.len() && left > 0 {
        match bytes[pos] {
            b'{' | b'}' => break,
            b'\\' => {
                if pos + 1 >= bytes.len() {
                    break;
                }
                let n = bytes[pos + 1];
                if n.is_ascii_alphabetic() {
                    break;
                } else if n == b'\'' && pos + 3 < bytes.len() {
                    // `\'hh` 回退字符：占 4 个字节。
                    pos += 4;
                    left -= 1;
                } else {
                    // `\?`、`\~` 等控制符号：占 2 个字节。
                    pos += 2;
                    left -= 1;
                }
            }
            _ => {
                pos += 1;
                left -= 1;
            }
        }
    }
    pos
}

/// 解析 `\` 之后的控制字：返回 `(小写控制字名, 数值参数, 解析结束位置（已消费一个分隔空格）)`。
fn read_control_word(bytes: &[u8], slash_pos: usize) -> (String, Option<i32>, usize) {
    let mut i = slash_pos + 1;
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    let word = String::from_utf8_lossy(&bytes[start..i]).to_ascii_lowercase();
    let param_start = i;
    if i < bytes.len() && (bytes[i] == b'-' || bytes[i].is_ascii_digit()) {
        if bytes[i] == b'-' {
            i += 1;
        }
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    let param = if i > param_start {
        std::str::from_utf8(&bytes[param_start..i])
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
    } else {
        None
    };
    // 控制字后的单个空格是分隔符，不属于正文。
    if i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    (word, param, i)
}

struct RtfScanner<'a> {
    source: &'a [u8],
    units: Vec<TextUnit>,
    span_uc: HashMap<(usize, usize), usize>,
    preserved_groups: Vec<Vec<u8>>,
    stack: Vec<GroupState>,
    open: Option<PhysicalSpan>,
    builder: UnitBuilder,
    /// 已读到 UTF-16 高代理项、等待下一个 `\uN` 低代理项配对。
    pending_high: Option<u16>,
    codepage: u16,
    in_table: bool,
    depth: usize,
    saw_header_footer: bool,
    skipped_any_destination: bool,
}

impl<'a> RtfScanner<'a> {
    fn new(source: &'a [u8]) -> Self {
        Self {
            source,
            units: Vec::new(),
            span_uc: HashMap::new(),
            preserved_groups: Vec::new(),
            stack: vec![GroupState {
                skip: false,
                uc: 1,
                role: None,
                open_pos: usize::MAX,
            }],
            open: None,
            builder: UnitBuilder::default(),
            pending_high: None,
            codepage: 1252,
            in_table: false,
            depth: 0,
            saw_header_footer: false,
            skipped_any_destination: false,
        }
    }

    fn current(&self) -> GroupState {
        self.stack.last().cloned().unwrap_or(GroupState {
            skip: false,
            uc: 1,
            role: None,
            open_pos: usize::MAX,
        })
    }

    /// 关闭当前物理片段：把其中缓冲的字节流按当前代码页解码追加到逻辑单元文本，
    /// 并把物理区间登记到 `builder.spans` 与 `span_uc`。
    fn close_physical_span(&mut self) {
        let Some(span) = self.open.take() else {
            return;
        };
        if span.start >= span.end {
            return;
        }
        if !span.byte_buf.is_empty() {
            let (decoded, _, _) = rtf_encoding(self.codepage).decode(&span.byte_buf);
            self.builder.text.push_str(&decoded);
        }
        self.builder.spans.push((span.start, span.end));
        self.span_uc
            .insert((span.start, span.end), self.current().uc);
    }

    fn resolve_pending_high(&mut self) {
        if self.pending_high.take().is_some() {
            self.builder.text.push('\u{FFFD}');
        }
    }

    fn push_u16(&mut self, unit: u16) {
        if let Some(high) = self.pending_high.take() {
            if (0xDC00..=0xDFFF).contains(&unit) {
                let cp = 0x1_0000 + (((high as u32 - 0xD800) << 10) | (unit as u32 - 0xDC00));
                if let Some(ch) = char::from_u32(cp) {
                    self.builder.text.push(ch);
                    return;
                }
            }
            self.builder.text.push('\u{FFFD}');
        }
        if (0xD800..=0xDBFF).contains(&unit) {
            self.pending_high = Some(unit);
        } else if (0xDC00..=0xDFFF).contains(&unit) {
            self.builder.text.push('\u{FFFD}');
        } else if let Some(ch) = char::from_u32(unit as u32) {
            self.builder.text.push(ch);
        }
    }

    /// 结束当前逻辑翻译单元，生成 `TextUnit`（原文 = 全部物理片段解码文本的拼接）。
    /// 不含任何字母/书写文字（纯数字、编号、纯标点）的片段不送翻，避免把表格数值与自动编号改掉。
    fn flush_unit(&mut self) {
        self.close_physical_span();
        self.resolve_pending_high();
        let raw_text = std::mem::take(&mut self.builder.text);
        let spans = std::mem::take(&mut self.builder.spans);
        let trimmed = split_ws(&raw_text);
        if trimmed.text.is_empty()
            || !trimmed.text.chars().any(|c| c.is_alphabetic())
            || spans.is_empty()
        {
            return;
        }
        let role = self.current().role.unwrap_or(if self.in_table {
            TextRole::TableCell
        } else {
            TextRole::Body
        });
        let index = self.units.len();
        let id = unit_id("rtf", "", index);
        let raw_spans: Vec<RawSpan> = spans
            .iter()
            .map(|(start, end)| RawSpan {
                start: *start,
                end: *end,
                raw: String::new(), // RTF 片段可能是非 UTF-8 代码页字节，锚点按区间键查 span_uc 校验。
            })
            .collect();
        self.units.push(TextUnit::new(
            id,
            index,
            role,
            "",
            trimmed.text,
            trimmed.leading,
            trimmed.trailing,
            TextAnchor::TextSpans {
                part: String::new(),
                spans: raw_spans,
            },
        ));
    }

    fn scan(&mut self, start: usize) -> Result<(), AdapterError> {
        let bytes: &'a [u8] = self.source;
        let mut i = start;
        while i < bytes.len() {
            let b = bytes[i];
            let current = self.current();
            let current_skip = current.skip;
            match b {
                b'{' => {
                    self.flush_unit();
                    self.stack.push(GroupState {
                        open_pos: i,
                        ..current
                    });
                    self.depth += 1;
                    if self.depth > MAX_RTF_DEPTH || self.stack.len() > MAX_RTF_DEPTH + 2 {
                        return Err(AdapterError::ParseFailed(
                            "RTF 嵌套过深（超过 512 层）".to_string(),
                        ));
                    }
                    i += 1;
                }
                b'}' => {
                    self.flush_unit();
                    if self.stack.len() <= 1 {
                        // 根 `}` 之外的孤立闭括号按平衡错误拒绝（宽松解析器也不应接受结构破损）。
                        return Err(AdapterError::ParseFailed(
                            "RTF 闭括号多于开括号".to_string(),
                        ));
                    }
                    let popped = self.stack.pop().unwrap();
                    self.depth = self.depth.saturating_sub(1);
                    i += 1;
                    let now_skip = self.current().skip;
                    if popped.skip && !now_skip && popped.open_pos < i {
                        self.preserved_groups
                            .push(bytes[popped.open_pos..i].to_vec());
                    }
                }
                b'\\' => {
                    if i + 1 >= bytes.len() {
                        return Err(AdapterError::ParseFailed(
                            "RTF 以孤立反斜杠结尾".to_string(),
                        ));
                    }
                    let next = bytes[i + 1];
                    if next.is_ascii_alphabetic() {
                        let (word, param, next_i) = read_control_word(bytes, i);
                        let mut j = next_i;

                        // `\binN`：跳过 N 个原始二进制字节，即使在跳过组内也必须处理，
                        // 防止二进制负载里的 `{`/`}` 破坏括号配对。
                        if word == "bin" {
                            if let Some(n) = param {
                                if n > 0 {
                                    j = j.saturating_add(n as usize).min(bytes.len());
                                }
                            }
                            if !current_skip {
                                self.flush_unit();
                            }
                            i = j;
                            continue;
                        }

                        if is_destination(&word) {
                            if !current_skip {
                                self.flush_unit();
                                self.skipped_any_destination = true;
                            }
                            if let Some(g) = self.stack.last_mut() {
                                g.skip = true;
                            }
                            i = j;
                            continue;
                        }

                        if current_skip {
                            i = j;
                            continue;
                        }

                        let uc_now = self.current().uc;
                        match word.as_str() {
                            "ansicpg" => {
                                self.close_physical_span();
                                if let Some(cp) = param {
                                    self.codepage = cp.clamp(0, 65001) as u16;
                                }
                            }
                            "uc" => {
                                self.close_physical_span();
                                if let Some(g) = self.stack.last_mut() {
                                    g.uc = param.unwrap_or(1).clamp(0, 32) as usize;
                                }
                            }
                            "u" => {
                                self.close_physical_span();
                                if let Some(n) = param {
                                    let unit = if n < 0 {
                                        (n + 0x1_0000).clamp(0, 0xFFFF) as u16
                                    } else {
                                        n.clamp(0, 0xFFFF) as u16
                                    };
                                    // `\uN` 连同它的 `uc` 个回退字节作为一个物理片段被译文整体替换。
                                    let end_pos = fallback_end(bytes, j, uc_now);
                                    self.push_u16(unit);
                                    self.builder.spans.push((i, end_pos));
                                    self.span_uc.insert((i, end_pos), uc_now);
                                    j = end_pos;
                                }
                            }
                            "header" | "headerl" | "headerr" | "headerf" => {
                                self.flush_unit();
                                if let Some(g) = self.stack.last_mut() {
                                    g.role = Some(TextRole::Header);
                                }
                                self.saw_header_footer = true;
                            }
                            "footer" | "footerl" | "footerr" | "footerf" => {
                                self.flush_unit();
                                if let Some(g) = self.stack.last_mut() {
                                    g.role = Some(TextRole::Footer);
                                }
                                self.saw_header_footer = true;
                            }
                            "trowd" | "intbl" => {
                                self.flush_unit();
                                self.in_table = true;
                            }
                            "row" | "pard" => {
                                self.flush_unit();
                                self.in_table = false;
                            }
                            "par" | "sect" | "page" | "line" | "cell" | "tab" | "emdash"
                            | "endash" | "bullet" | "lquote" | "rquote" | "ldblquote"
                            | "rdblquote" => {
                                self.flush_unit();
                            }
                            _ => {
                                // 普通行内格式控制字（\b、\i、\ul、\fN、\fsN、\cfN 等）：
                                // 切分物理片段但保留逻辑单元，让同一段落跨格式 run 合并送翻。
                                self.close_physical_span();
                            }
                        }
                        i = j;
                    } else {
                        // 控制符号（2 字节）
                        i += 2;
                        match next {
                            b'*' => {
                                if !current_skip {
                                    self.flush_unit();
                                    self.skipped_any_destination = true;
                                    if let Some(g) = self.stack.last_mut() {
                                        g.skip = true;
                                    }
                                }
                            }
                            b'\'' => {
                                if i + 1 < bytes.len()
                                    && bytes[i].is_ascii_hexdigit()
                                    && bytes[i + 1].is_ascii_hexdigit()
                                {
                                    let val = (hex_val(bytes[i]) << 4) | hex_val(bytes[i + 1]);
                                    i += 2;
                                    if !current_skip {
                                        self.resolve_pending_high();
                                        let span = self.open.get_or_insert_with(|| PhysicalSpan {
                                            start: i - 4,
                                            end: i,
                                            byte_buf: Vec::new(),
                                        });
                                        span.end = i;
                                        span.byte_buf.push(val);
                                    }
                                } else if !current_skip {
                                    // 畸形 `\'` 未跟两位十六进制：不当作正文消费，继续解析后续字节。
                                    self.close_physical_span();
                                }
                            }
                            _ if current_skip => {}
                            b'\\' | b'{' | b'}' => {
                                self.resolve_pending_high();
                                let span = self.open.get_or_insert_with(|| PhysicalSpan {
                                    start: i - 2,
                                    end: i,
                                    byte_buf: Vec::new(),
                                });
                                span.end = i;
                                span.byte_buf.push(next);
                            }
                            _ => {
                                // `\~` 不换行空格、`\-` 可选连字符、`\_` 不断字连字符、
                                // 以及其它不可见控制符号：保留原控制符号，切开单元。
                                self.flush_unit();
                            }
                        }
                    }
                }
                b'\r' | b'\n' | b'\t' => {
                    // RTF 源文件自身的换行/制表只是排版分隔符，不属于正文。
                    if !current_skip {
                        self.close_physical_span();
                    }
                    i += 1;
                }
                _ => {
                    i += 1;
                    if current_skip {
                        continue;
                    }
                    self.resolve_pending_high();
                    let span = self.open.get_or_insert_with(|| PhysicalSpan {
                        start: i - 1,
                        end: i,
                        byte_buf: Vec::new(),
                    });
                    span.end = i;
                    span.byte_buf.push(b);
                }
            }
        }
        Ok(())
    }
}

fn scan_rtf(source: &[u8]) -> Result<RtfScan, AdapterError> {
    let bytes = source.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(source);
    let bom_offset = source.len() - bytes.len();
    let mut lead = 0usize;
    while lead < bytes.len() && bytes[lead].is_ascii_whitespace() {
        lead += 1;
    }
    if !bytes[lead..].starts_with(b"{\\rtf") {
        return Err(AdapterError::ParseFailed("不是有效的 RTF 文件".to_string()));
    }

    let mut scanner = RtfScanner::new(source);
    scanner.scan(bom_offset + lead)?;
    scanner.flush_unit();
    if scanner.depth != 0 || scanner.stack.len() != 1 {
        return Err(AdapterError::ParseFailed(
            "RTF 分组括号未闭合（花括号不平衡）".to_string(),
        ));
    }

    let mut warnings = Vec::new();
    if scanner.skipped_any_destination {
        warnings.push(DocumentWarning::new(
            "rtf_parts_preserved",
            "字体表、颜色表、样式表、图片/嵌入对象、域代码、书签与批注保持原样，不参与翻译",
        ));
    }
    if scanner.saw_header_footer {
        warnings.push(DocumentWarning::new(
            "rtf_header_footer_translated",
            "页眉与页脚中的文字会一并翻译并保留在原位置",
        ));
    }
    warnings.push(DocumentWarning::new(
        "rtf_reflow",
        "保留 RTF 字体、样式、表格与分页控制；译文长度变化可能引起换行与分页变化，建议导出后用 Word 或 LibreOffice 核对",
    ));

    Ok(RtfScan {
        units: scanner.units,
        span_uc: scanner.span_uc,
        preserved_groups: scanner.preserved_groups,
        warnings,
    })
}

/// 把译文编码为可安全嵌入 RTF 正文的序列：
/// - 可打印 ASCII（0x20..=0x7E）直接输出，转义 `\`、`{`、`}`；其余 C0 控制字符跳过。
/// - 非 ASCII 输出 `\uN`（有符号 i16 十进制）后接 `uc` 个 `?` 回退字符；
///   若 `uc == 0` 则补一个空格分隔符，避免阅读器把后续数字并入控制字参数。
/// - 增补平面字符（emoji 等）拆成 UTF-16 代理对分别输出两个 `\uN`。
fn encode_rtf_text(text: &str, uc: usize) -> String {
    let fallback = if uc == 0 {
        " ".to_string()
    } else {
        "?".repeat(uc.min(32))
    };
    let mut out = String::with_capacity(text.len() + 16);
    for ch in text.chars() {
        let code = ch as u32;
        if (0x20..=0x7E).contains(&code) {
            match ch {
                '\\' => out.push_str("\\\\"),
                '{' => out.push_str("\\{"),
                '}' => out.push_str("\\}"),
                _ => out.push(ch),
            }
        } else if code >= 0x80 {
            let mut units = [0u16; 2];
            for u in ch.encode_utf16(&mut units).iter() {
                let signed = *u as i16;
                out.push_str(&format!("\\u{}", signed));
                out.push_str(&fallback);
            }
        }
    }
    out
}

/// 对原始 RTF 字节做非重叠替换。
fn apply_byte_patches(
    source: &[u8],
    patches: &[(usize, usize, Vec<u8>)],
) -> Result<Vec<u8>, AdapterError> {
    if patches.is_empty() {
        return Ok(source.to_vec());
    }
    let mut out = Vec::with_capacity(source.len() + 1024);
    let mut cursor = 0usize;
    for (start, end, replacement) in patches {
        if start > end || *end > source.len() || *start < cursor {
            return Err(AdapterError::InvalidAnchor(format!(
                "RTF 文本区间越界或重叠（{}..{}）",
                start, end
            )));
        }
        out.extend_from_slice(&source[cursor..*start]);
        out.extend_from_slice(replacement);
        cursor = *end;
    }
    out.extend_from_slice(&source[cursor..]);
    Ok(out)
}

impl DocumentAdapter for RtfAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Rtf
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        let scan = scan_rtf(source)?;
        let mut caps = base_capabilities(
            "rtf",
            DocFormat::Rtf,
            StructurePreservation::Full,
            true,
            true,
            "rtf",
            RTF_MIME,
        );
        caps.notes.push(
            "按原字节锚点保留 RTF 字体、颜色、样式、表格与分页结构；非 ASCII 译文以 Unicode 控制字写回"
                .to_string(),
        );
        Ok(AdapterAnalysis {
            capabilities: caps,
            parts: vec![PackagePartSummary {
                path: String::new(),
                size: source.len() as u64,
                role: "rtf".to_string(),
            }],
            warnings: dedup_warnings(scan.warnings),
            units: scan.units,
        })
    }

    fn rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        units: &[TextUnit],
        translations: &[Option<String>],
    ) -> Result<ExportArtifact, AdapterError> {
        let digest = format!("{:x}", Sha256::digest(source));
        if digest != manifest.source_sha256 {
            return Err(AdapterError::InvalidAnchor(
                "RTF 源文件字节与导入时不一致，拒绝写回".to_string(),
            ));
        }

        // 重扫一次原字节，拿到每个合法物理片段的精确 `uc` 上下文与文本单元，
        // 同时作为锚点真实性校验（不在原文扫描结果中的区间一律拒绝）。
        let reference_scan = scan_rtf(source)?;
        let mut valid_spans: HashSet<(usize, usize)> = HashSet::new();
        let mut reference_units: HashMap<(usize, usize), &TextUnit> = HashMap::new();
        for reference in &reference_scan.units {
            if let TextAnchor::TextSpans { spans, .. } = &reference.anchor {
                for s in spans {
                    valid_spans.insert((s.start, s.end));
                }
                if let Some(first) = spans.first() {
                    reference_units.insert((first.start, first.end), reference);
                }
            }
        }

        let mut patches: Vec<(usize, usize, Vec<u8>)> = Vec::new();
        for (unit, translation) in units.iter().zip(translations.iter()) {
            let TextAnchor::TextSpans { part, spans } = &unit.anchor else {
                return Err(AdapterError::InvalidAnchor("RTF 锚点类型错误".to_string()));
            };
            if !part.is_empty() || spans.is_empty() {
                return Err(AdapterError::InvalidAnchor("RTF 锚点格式错误".to_string()));
            }
            let unit_spans: Vec<(usize, usize)> = spans.iter().map(|s| (s.start, s.end)).collect();
            if unit_spans.iter().any(|s| !valid_spans.contains(s)) {
                return Err(AdapterError::InvalidAnchor(
                    "RTF 锚点区间与源文件扫描结果不一致".to_string(),
                ));
            }
            let Some(reference) = reference_units.get(&unit_spans[0]) else {
                return Err(AdapterError::InvalidAnchor(
                    "RTF 文本单元与源文件扫描结果不一致".to_string(),
                ));
            };
            let reference_spans: Vec<(usize, usize)> = match &reference.anchor {
                TextAnchor::TextSpans { spans, .. } => {
                    spans.iter().map(|s| (s.start, s.end)).collect()
                }
                _ => Vec::new(),
            };
            if reference.source_text != unit.source_text
                || reference.leading_ws != unit.leading_ws
                || reference.trailing_ws != unit.trailing_ws
                || reference_spans != unit_spans
            {
                return Err(AdapterError::InvalidAnchor(
                    "RTF 文本单元与源文件扫描结果不一致".to_string(),
                ));
            }
            let Some(translated) = translation else {
                continue;
            };
            let line = single_line(translated);
            if line.is_empty() {
                continue;
            }
            for (idx, span) in spans.iter().enumerate() {
                let repl = if idx == 0 {
                    let uc = *reference_scan.span_uc.get(&unit_spans[0]).unwrap_or(&1);
                    format!(
                        "{}{}{}",
                        encode_rtf_text(&unit.leading_ws, uc),
                        encode_rtf_text(&line, uc),
                        encode_rtf_text(&unit.trailing_ws, uc)
                    )
                    .into_bytes()
                } else {
                    Vec::new()
                };
                patches.push((span.start, span.end, repl));
            }
        }

        patches.sort_by_key(|(start, _, _)| *start);
        let bytes = apply_byte_patches(source, &patches)?;
        Ok(ExportArtifact {
            extension: manifest.export_extension.clone(),
            mime_type: manifest.mime_type.clone(),
            bytes,
            structure_preservation: StructurePreservation::Full,
            warnings: manifest.warnings.clone(),
            stats: super::ExportStats {
                total_units: units.len(),
                translated_units: 0,
                retained_units: 0,
                failed_units: 0,
                bytes: 0,
            },
        })
    }

    fn validate_rebuild(
        &self,
        source: &[u8],
        _manifest: &DocumentManifest,
        rebuilt: &[u8],
    ) -> Result<(), AdapterError> {
        let scan = scan_rtf(rebuilt)
            .map_err(|e| AdapterError::ExportFailed(format!("导出的 RTF 结构校验未通过：{}", e)))?;
        // 原文非翻译目的地组（字体表/颜色表/样式表/图片/域代码等）必须按多重集计数逐字节保留。
        let orig = scan_rtf(source)?;
        let mut present: HashMap<&[u8], usize> = HashMap::new();
        for g in &scan.preserved_groups {
            *present.entry(g.as_slice()).or_insert(0) += 1;
        }
        for group in &orig.preserved_groups {
            let entry = present.entry(group.as_slice()).or_insert(0);
            if *entry == 0 {
                return Err(AdapterError::ExportFailed(
                    "导出的 RTF 丢失或改动了未翻译的字体/样式/图片/域容器组".to_string(),
                ));
            }
            *entry -= 1;
        }

        // 通过标准纯文本导入器重解析：确保阅读器视角同样能读出非空正文。
        match crate::domain::document_import::import_document(rebuilt, "check.rtf") {
            Ok(doc) if !doc.text.trim().is_empty() => Ok(()),
            Ok(_) | Err(crate::domain::document_import::ImportError::NoTextLayer) => {
                if !scan.units.is_empty() {
                    Ok(())
                } else {
                    Err(AdapterError::ExportFailed(
                        "导出的 RTF 没有可读取的正文文本".to_string(),
                    ))
                }
            }
            Err(e) => Err(AdapterError::ExportFailed(format!(
                "导出的 RTF 重解析失败：{}",
                e
            ))),
        }
    }

    fn export_extension(&self, source_name: &str) -> Option<String> {
        let ext = super::extension_of(source_name);
        if ext.is_empty() {
            Some("rtf".to_string())
        } else {
            Some(ext)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::domain::document_adapter::{
        AdapterError, DocumentAdapter, StructuredDocument, TextRole, UnitResult, UnitResultStatus,
    };
    use crate::domain::document_import::import_document;

    use super::{encode_rtf_text, RTF_ADAPTER};

    #[test]
    fn encode_rtf_text_handles_ascii_escaping_unicode_and_surrogates() {
        assert_eq!(encode_rtf_text("a\\b{c}d", 1), "a\\\\b\\{c\\}d");
        assert_eq!(encode_rtf_text("你好", 1), "\\u20320?\\u22909?");
        assert_eq!(encode_rtf_text("你好", 0), "\\u20320 \\u22909 ");
        assert_eq!(encode_rtf_text("你好", 2), "\\u20320??\\u22909??");
        assert_eq!(encode_rtf_text("😀", 1), "\\u-10179?\\u-8704?");
        assert_eq!(encode_rtf_text("a\nb", 1), "ab");

        // 编码结果必须能被纯文本导入器按同一 uc 规则正确读回。
        let encoded = format!(
            "{{\\rtf1\\ansi\\uc1 {}\\par}}",
            encode_rtf_text("你好 😀", 1)
        );
        let doc = import_document(encoded.as_bytes(), "x.rtf").unwrap();
        assert_eq!(doc.text, "你好 😀");
    }

    #[test]
    fn rtf_round_trip_preserves_formatting_groups_and_paragraph_breaks() {
        let src = br"{\rtf1\ansi\ansicpg1252\deff0{\fonttbl{\f0 Arial;}}{\colortbl;\red0\green0\blue0;}{\stylesheet{\s0 Normal;}}{\info{\title Title}}\pard\plain\fs24 Hello \b bold\b0  world\par Second paragraph.\par}";
        let doc = StructuredDocument::analyze(src, "note.rtf").unwrap();
        assert_eq!(
            doc.manifest.capabilities.structure_preservation,
            crate::domain::document_adapter::StructurePreservation::Full
        );
        assert_eq!(doc.manifest.export_extension, "rtf");
        assert!(doc.manifest.capabilities.supports_same_format_export);
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(texts, vec!["Hello bold world", "Second paragraph."]);

        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, "译文"))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert_eq!(artifact.extension, "rtf");
        assert_eq!(
            artifact.structure_preservation,
            crate::domain::document_adapter::StructurePreservation::Full
        );
        let out = String::from_utf8(artifact.bytes.clone()).unwrap();
        assert!(out.contains("{\\fonttbl{\\f0 Arial;}}"));
        assert!(out.contains("{\\colortbl;\\red0\\green0\\blue0;}"));
        assert!(out.contains("{\\stylesheet{\\s0 Normal;}}"));
        assert!(out.contains("{\\info{\\title Title}}"));
        // 行内格式控制字保留，译文写入首个片段、其余片段清空。
        assert!(out.contains("\\b \\b0 \\par"));
        let imported = import_document(&artifact.bytes, "out.rtf").unwrap();
        assert_eq!(imported.text, "译文\n\n译文");
    }

    #[test]
    fn rtf_decodes_and_reencodes_gbk_and_unicode_escapes() {
        let gbk = br"{\rtf1\ansi\ansicpg936 \'d6\'d0\'ce\'c4\par}";
        let doc = StructuredDocument::analyze(gbk, "g.rtf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "中文");
        let results = vec![UnitResult::done(&doc.units[0], "中文测试")];
        let artifact = doc.rebuild(&results).unwrap();
        let out = String::from_utf8(artifact.bytes.clone()).unwrap();
        assert!(!out.contains("\\'d6"));
        let imported = import_document(&artifact.bytes, "g.rtf").unwrap();
        assert_eq!(imported.text, "中文测试");

        let unicode = br"{\rtf1\ansi Hello \u20320?\u22909?\par Emoji \u-10179?\u-8704?\par}";
        let doc = StructuredDocument::analyze(unicode, "u.rtf").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(texts, vec!["Hello 你好", "Emoji 😀"]);
        let results = vec![
            UnitResult::done(&doc.units[0], "Hi 世界"),
            UnitResult::done(&doc.units[1], "表情 🚀"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        let imported = import_document(&artifact.bytes, "u.rtf").unwrap();
        assert_eq!(imported.text, "Hi 世界\n\n表情 🚀");
    }

    #[test]
    fn rtf_preserves_escaped_literals_tables_and_untranslated_text() {
        let src = br"{\rtf1\ansi A \{brace\} and \\ slash\par\trowd\cellx2000\cellx4000 A1\cell 123\cell\row\pard 999\par Kept original\par}";
        let doc = StructuredDocument::analyze(src, "t.rtf").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(texts, vec!["A {brace} and \\ slash", "A1", "Kept original"]);
        assert_eq!(doc.units[0].role, TextRole::Body);
        assert_eq!(doc.units[1].role, TextRole::TableCell);

        let results = vec![
            UnitResult::done(&doc.units[0], "译文 {括号} 与 \\ 斜杠"),
            UnitResult::done(&doc.units[1], "甲一"),
            UnitResult::retained(&doc.units[2], UnitResultStatus::Retained),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        let out = String::from_utf8(artifact.bytes.clone()).unwrap();
        assert!(out.contains("\\{"));
        assert!(out.contains("\\}"));
        assert!(out.contains("\\\\ "));
        assert!(out.contains("\\trowd\\cellx2000\\cellx4000 "));
        assert!(out.contains("\\cell "));
        assert!(out.contains("\\row\\pard "));
        assert!(out.contains("123"));
        assert!(out.contains("999"));
        assert!(out.contains("Kept original"));
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "untranslated_retained"));

        let imported = import_document(&artifact.bytes, "t.rtf").unwrap();
        assert!(imported.text.contains("译文 {括号} 与 \\ 斜杠"));
        assert!(imported.text.contains("甲一"));
        assert!(imported.text.contains("Kept original"));
    }

    #[test]
    fn rtf_translates_headers_footers_and_field_results() {
        let src = br#"{\rtf1\ansi{\header \pard\plain Header text\par}{\footer Footer text\par}{\field{\*\fldinst HYPERLINK "https://example.com"}{\fldrslt Visit site}}\par\pard\plain Body text\par}"#;
        let doc = StructuredDocument::analyze(src, "h.rtf").unwrap();
        let pairs: Vec<(TextRole, &str)> = doc
            .units
            .iter()
            .map(|u| (u.role.clone(), u.source_text.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                (TextRole::Header, "Header text"),
                (TextRole::Footer, "Footer text"),
                (TextRole::Body, "Visit site"),
                (TextRole::Body, "Body text"),
            ]
        );
        let results: Vec<_> = doc
            .units
            .iter()
            .enumerate()
            .map(|(i, u)| UnitResult::done(u, format!("译文{}", i + 1)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let out = String::from_utf8(artifact.bytes.clone()).unwrap();
        assert!(out.contains("{\\*\\fldinst HYPERLINK \"https://example.com\"}"));
        assert!(!out.contains("Header text"));
        assert!(!out.contains("Footer text"));
        assert!(!out.contains("Visit site"));
        assert!(!out.contains("Body text"));
        let imported = import_document(&artifact.bytes, "h.rtf").unwrap();
        assert!(!imported.text.contains("HYPERLINK"));
        assert!(imported.text.contains("译文3"));
        assert!(imported.text.contains("译文4"));
        // 页眉页脚属于可见文字，告警中明确说明会翻译。
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "rtf_header_footer_translated"));
    }

    #[test]
    fn rtf_respects_uc_scope_when_reencoding() {
        let src = br"{\rtf1\ansi\uc2 \u20320??\u22909??\uc0 \u20320 \u22909 \par}";
        let doc = StructuredDocument::analyze(src, "uc.rtf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "你好你好");
        let results = vec![UnitResult::done(&doc.units[0], "你好世界")];
        let artifact = doc.rebuild(&results).unwrap();
        let out = String::from_utf8(artifact.bytes.clone()).unwrap();
        // 首个 span 位于 `\uc2` 作用域内，写回时按 2 个回退字符补齐。
        assert!(out.contains("\\u19990??"));
        assert!(out.contains("\\u30028??"));
        let imported = import_document(&artifact.bytes, "uc.rtf").unwrap();
        assert_eq!(imported.text, "你好世界");
    }

    #[test]
    fn rtf_skips_binary_data_and_keeps_text_after_it() {
        let src = br"{\rtf1\ansi{\pict\bin4 }{}x}Before\par After\par}";
        let doc = StructuredDocument::analyze(src, "b.rtf").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(texts, vec!["Before", "After"]);
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, "译文"))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        let out = String::from_utf8(artifact.bytes.clone()).unwrap();
        assert!(out.contains("{\\pict\\bin4 }{}x}"));
        let imported = import_document(&artifact.bytes, "b.rtf").unwrap();
        assert!(imported.text.contains("译文"));
    }

    #[test]
    fn rtf_rejects_invalid_or_unbalanced_input() {
        assert!(StructuredDocument::analyze(b"plain text", "bad.rtf").is_err());
        assert!(StructuredDocument::analyze(br"{\rtf1\ansi unclosed", "bad.rtf").is_err());
        assert!(StructuredDocument::analyze(br"{\rtf1\ansi text\par}}", "bad.rtf").is_err());
        assert!(
            StructuredDocument::analyze(br"{\rtf1\ansi{\fonttbl{\f0 Arial;}}}", "empty.rtf")
                .is_err()
        );
    }

    #[test]
    fn rtf_control_symbols_and_inline_formatting_do_not_shatter_words() {
        // 不跨分组边界的 \b 控制字只切物理 run，合并为一个逻辑单元；
        // 分组 `}` 与 \tab/\line/\emdash 切分逻辑单元并保留控制字。
        let src = br"{\rtf1\ansi \b Hello \b0 world\tab After tab\line Second line\emdash End\par}";
        let doc = StructuredDocument::analyze(src, "sym.rtf").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["Hello world", "After tab", "Second line", "End"],
            "{texts:?}"
        );
        // 花括号分组闭合处同样切分逻辑单元（避免不同格式作用域混成一段）
        let grouped = br"{\rtf1\ansi {\b Bold part }plain tail\par}";
        let gdoc = StructuredDocument::analyze(grouped, "g.rtf").unwrap();
        let gtexts: Vec<&str> = gdoc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(gtexts, vec!["Bold part", "plain tail"], "{gtexts:?}");
        let results: Vec<_> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("[{}]", u.source_text)))
            .collect();
        let out = String::from_utf8(doc.rebuild(&results).unwrap().bytes).unwrap();
        for ctrl in [r"\b ", r"\tab ", r"\line ", r"\emdash ", r"\par"] {
            assert!(out.contains(ctrl), "控制字 {ctrl} 必须原样保留: {out}");
        }
    }

    #[test]
    fn rtf_validate_rebuild_rejects_tampered_groups_and_source_mismatch() {
        let src = br"{\rtf1\ansi{\fonttbl{\f0 Arial;}}Hello\par}";
        let doc = StructuredDocument::analyze(src, "v.rtf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], "你好")];
        let artifact = doc.rebuild(&results).unwrap();
        let tampered = String::from_utf8(artifact.bytes.clone())
            .unwrap()
            .replace("Arial", "ArialX");
        let err = RTF_ADAPTER
            .validate_rebuild(src, &doc.manifest, tampered.as_bytes())
            .unwrap_err();
        assert!(matches!(err, AdapterError::ExportFailed(_)));

        let other = br"{\rtf1\ansi{\fonttbl{\f0 Arial;}}Hello there\par}";
        let err = RTF_ADAPTER
            .rebuild(
                other,
                &doc.manifest,
                &doc.units,
                &[Some("你好".to_string())],
            )
            .unwrap_err();
        assert!(matches!(err, AdapterError::InvalidAnchor(_)));
    }
}
