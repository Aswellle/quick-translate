// src-tauri/src/domain/document.rs
// 文稿翻译的领域模型：块解析、分段、任务状态机与进度不变量。
//
// 本模块刻意不含任何 I/O、Tauri 或网络依赖 —— 分段规则、状态迁移和
// 进度语义都能在纯单元测试里穷举。真正调用翻译引擎、发事件、落盘的
// 是 system::document::manager，它只消费这里的结论。
//
// 为什么单独一套状态机：剪贴板路径的 coordinator 是「latest-wins」语义
// （新请求直接作废旧请求），而文稿任务要的是「同一份文稿持续推进、可
// 暂停可续传、失败段可单独重试」。把文稿塞进 coordinator 会让两种语义
// 互相污染，因此文稿任务有独立的任务身份与代际。

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;

use crate::domain::document_adapter::{
    AdapterError, ExportArtifact, StructuredDocument, UnitResult, UnitResultStatus,
};
use crate::system::translation::request::MAX_TEXT_CHARS;

/// 单个分段的目标字符上限（Unicode scalar values）。
///
/// 引擎单段硬上限是 MAX_TEXT_CHARS（5000）；分段目标取 3500，给术语、
/// 上下文前缀等留出余量，同时保证任何一段都不会撞上引擎截断。
pub const SEGMENT_TARGET_CHARS: usize = 3500;

/// 编译期硬约束：分段目标绝不能超过引擎单段上限。
///
/// 这是整个分段策略的安全边界 —— 靠运行期断言意味着一条错误常量能
/// 悄悄上线；`const` 断言让编译直接失败。
const _: () = assert!(SEGMENT_TARGET_CHARS <= MAX_TEXT_CHARS);

/// 单个文稿允许的最大字符数（解析后合计）。超出直接拒绝导入，
/// 避免一次导入把内存和任务队列撑爆。
pub const MAX_DOCUMENT_CHARS: usize = 8_000_000;

/// 单个文稿允许的最大分段数（单元数）。防御异常输入产生海量分段，
/// 同时覆盖数百页标准（如 NIST SP 800-53 约 3 万单元）而无需手工拆分。
pub const MAX_SEGMENTS: usize = 100_000;

/// 自动分组推进时每个分组包含的可翻译段数。
///
/// 分组只是调度与进度展示的粒度：导出仍在全部段处理完后一次性按锚点重建，
/// 用户无需拆分原文件，也不会因为分组而产生多份导出文件。
pub const SEGMENTS_PER_GROUP: usize = 2_000;

/// 块的类型。决定是否参与翻译，以及导出时如何还原。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    /// 普通段落
    Paragraph,
    /// Markdown 标题
    Heading,
    /// 列表项
    ListItem,
    /// 引用块
    Quote,
    /// 代码围栏（整块保留，不翻译）
    CodeFence,
    /// YAML frontmatter（保留，不翻译）
    FrontMatter,
}

impl BlockKind {
    /// 代码围栏与 frontmatter 是结构标记，翻译会破坏其语义，整块原样保留。
    pub fn is_translatable(self) -> bool {
        !matches!(self, BlockKind::CodeFence | BlockKind::FrontMatter)
    }
}

/// 解析后的一个结构块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub kind: BlockKind,
    /// 原文（含必要的行内标记，如 `#`、`- `、`> `）。
    pub text: String,
}

impl Block {
    pub fn new(kind: BlockKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
        }
    }

    /// 该块是否参与翻译。
    pub fn translatable(&self) -> bool {
        self.kind.is_translatable()
    }
}

/// 分段的来源：要么是若干可翻译块合并，要么是一个原样保留块。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentKind {
    /// 需要送翻译的正文
    Translate,
    /// 结构标记，原样回填（代码围栏/frontmatter）
    Preserve,
}

/// 一个待翻译分段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentSpec {
    pub kind: SegmentKind,
    /// 送翻译的文本（Preserve 段即原文本身）。
    pub text: String,
}

/// 段落在任务中的处理状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentStatus {
    /// 尚未处理
    Pending,
    /// 正在处理
    Running,
    /// 成功
    Done,
    /// 失败（可单独重试）
    Failed,
    /// 结构标记，无需翻译（原样回填）
    Preserved,
}

impl SegmentStatus {
    /// 是否已到达终态（不会再被处理）。
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            SegmentStatus::Done | SegmentStatus::Failed | SegmentStatus::Preserved
        )
    }

    /// 是否计入「已完成进度」。失败段不计入 —— 进度条只反映真正完成的内容。
    pub fn counts_as_done(self) -> bool {
        matches!(self, SegmentStatus::Done | SegmentStatus::Preserved)
    }
}

/// 任务整体状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// 已创建，尚未开始
    Pending,
    /// 正在处理
    Running,
    /// 用户暂停（在分段边界生效）
    Paused,
    /// 全部可翻译段成功
    Completed,
    /// 部分段失败，其余成功（可导出，但需标注未翻译内容）
    Partial,
    /// 用户取消
    Cancelled,
    /// 无法继续（如无可用翻译源且无可重试项）
    Failed,
}

impl JobState {
    /// 是否允许导出。
    pub fn allows_export(self) -> bool {
        matches!(self, JobState::Completed | JobState::Partial)
    }

    /// 是否是终态（不会再推进）。
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JobState::Completed | JobState::Partial | JobState::Cancelled | JobState::Failed
        )
    }
}

/// 一个分段在任务里的运行时记录。
#[derive(Debug, Clone)]
pub struct Segment {
    pub status: SegmentStatus,
    pub spec: SegmentSpec,
    /// 译文（Done 时有效；Preserve 段等于原文）。
    pub translated_text: Option<String>,
    /// 失败原因代码（不含原文）。
    pub error_code: Option<String>,
    /// 本次实际使用的翻译源（诊断用）。
    pub provider: Option<String>,
    /// 所属自动分组（0-based；Preserve 段为 `usize::MAX`，固定不变）。
    pub group: usize,
}

impl Segment {
    fn new(spec: SegmentSpec) -> Self {
        let status = if spec.kind == SegmentKind::Preserve {
            SegmentStatus::Preserved
        } else {
            SegmentStatus::Pending
        };
        let translated_text = if status == SegmentStatus::Preserved {
            Some(spec.text.clone())
        } else {
            None
        };
        Self {
            status,
            spec,
            translated_text,
            error_code: None,
            provider: None,
            group: usize::MAX,
        }
    }

    /// 该段最终呈现的文本（译文优先，未完成时为 None）。
    pub fn display_text(&self) -> Option<&str> {
        self.translated_text.as_deref()
    }
}

/// 分段错误：输入本身不合法（不是任务执行期错误）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentError {
    /// 文档为空（没有可翻译内容）
    EmptyDocument,
    /// 文档超过字符上限
    TooLarge { chars: usize },
    /// 分段数超过上限
    TooManySegments { segments: usize },
}

impl std::fmt::Display for SegmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SegmentError::EmptyDocument => write!(f, "文稿没有可翻译的内容"),
            SegmentError::TooLarge { chars } => {
                write!(f, "文稿过大（{} 字符，上限 {}）", chars, MAX_DOCUMENT_CHARS)
            }
            SegmentError::TooManySegments { segments } => {
                write!(f, "分段过多（{} 段，上限 {}）", segments, MAX_SEGMENTS)
            }
        }
    }
}

/// 把纯文本按空行切成段落块。
///
/// 保留段落内的换行（不把一段内的软换行拆开）—— 句子跨行时拆开会
/// 让翻译失去上下文。空行是唯一的分段依据。
pub fn parse_plain_text(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut current = String::new();

    for line in text.lines() {
        if line.trim().is_empty() {
            if !current.trim().is_empty() {
                blocks.push(Block::new(
                    BlockKind::Paragraph,
                    current.trim_end().to_string(),
                ));
            }
            current.clear();
        } else {
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(line);
        }
    }
    if !current.trim().is_empty() {
        blocks.push(Block::new(
            BlockKind::Paragraph,
            current.trim_end().to_string(),
        ));
    }
    blocks
}

/// 解析 Markdown：识别 frontmatter、代码围栏、标题、引用、列表与普通段落。
///
/// 只做「保留结构所需」的最小识别 —— 不实现完整 CommonMark。目标是让
/// 代码与标记不被送去翻译，而不是做 Markdown 渲染器。
pub fn parse_markdown(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut lines = text.lines().peekable();
    let mut paragraph = String::new();

    let flush_paragraph = |paragraph: &mut String, blocks: &mut Vec<Block>| {
        if !paragraph.trim().is_empty() {
            blocks.push(Block::new(
                BlockKind::Paragraph,
                paragraph.trim_end().to_string(),
            ));
        }
        paragraph.clear();
    };

    // frontmatter：文档开头以 --- 包裹的块
    if let Some(first) = lines.peek() {
        if first.trim() == "---" {
            let mut fm = String::from("---\n");
            lines.next();
            let mut closed = false;
            for line in lines.by_ref() {
                fm.push_str(line);
                fm.push('\n');
                if line.trim() == "---" {
                    closed = true;
                    break;
                }
            }
            if closed {
                blocks.push(Block::new(
                    BlockKind::FrontMatter,
                    fm.trim_end().to_string(),
                ));
            } else {
                // 没有闭合：当成普通段落，避免吞掉正文
                flush_paragraph(&mut fm, &mut blocks);
            }
        }
    }

    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();

        // 代码围栏：整块原样保留到闭合围栏
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            flush_paragraph(&mut paragraph, &mut blocks);
            let fence: &str = if trimmed.starts_with("```") {
                "```"
            } else {
                "~~~"
            };
            let mut code = String::new();
            code.push_str(line);
            code.push('\n');
            for inner in lines.by_ref() {
                code.push_str(inner);
                code.push('\n');
                if inner.trim_start().starts_with(fence) {
                    break;
                }
            }
            blocks.push(Block::new(
                BlockKind::CodeFence,
                code.trim_end().to_string(),
            ));
            continue;
        }

        if line.trim().is_empty() {
            flush_paragraph(&mut paragraph, &mut blocks);
            continue;
        }

        // 标题
        if trimmed.starts_with('#') {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(Block::new(BlockKind::Heading, line.to_string()));
            continue;
        }

        // 引用
        if trimmed.starts_with('>') {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(Block::new(BlockKind::Quote, line.to_string()));
            continue;
        }

        // 列表项（- * + 或 1. 1) 开头）
        if is_list_item(trimmed) {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(Block::new(BlockKind::ListItem, line.to_string()));
            continue;
        }

        if !paragraph.is_empty() {
            paragraph.push('\n');
        }
        paragraph.push_str(line);
    }
    flush_paragraph(&mut paragraph, &mut blocks);

    blocks
}

fn is_list_item(trimmed: &str) -> bool {
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    // 有序列表：数字 + . 或 ) + 空格
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        let rest = &trimmed[digits.len()..];
        return rest.starts_with(". ") || rest.starts_with(") ");
    }
    false
}

/// 把块合并成待翻译分段。
///
/// 规则：
/// - 不可翻译块（代码围栏/frontmatter）单独成 Preserve 段；
/// - 连续可翻译块按 `SEGMENT_TARGET_CHARS` 贪心合并，段间用空行连接；
/// - 任何单段都绝不超 `SEGMENT_TARGET_CHARS`，也就绝不会超 `MAX_TEXT_CHARS`；
/// - 单个块本身超过目标时按字符切分（保留所有字符，不丢内容）。
pub fn build_segments(blocks: &[Block]) -> Vec<SegmentSpec> {
    let mut segments = Vec::new();
    let mut buffer: Vec<&Block> = Vec::new();
    let mut buffer_chars = 0usize;

    let flush =
        |buffer: &mut Vec<&Block>, buffer_chars: &mut usize, segments: &mut Vec<SegmentSpec>| {
            if buffer.is_empty() {
                return;
            }
            let joined = buffer
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            segments.push(SegmentSpec {
                kind: SegmentKind::Translate,
                text: joined,
            });
            buffer.clear();
            *buffer_chars = 0;
        };

    for block in blocks {
        if !block.translatable() {
            flush(&mut buffer, &mut buffer_chars, &mut segments);
            segments.push(SegmentSpec {
                kind: SegmentKind::Preserve,
                text: block.text.clone(),
            });
            continue;
        }

        let block_chars = block.text.chars().count();

        // 单块本身超长：先冲刷缓冲，再把该块按目标切分
        if block_chars > SEGMENT_TARGET_CHARS {
            flush(&mut buffer, &mut buffer_chars, &mut segments);
            for chunk in split_by_chars(&block.text, SEGMENT_TARGET_CHARS) {
                segments.push(SegmentSpec {
                    kind: SegmentKind::Translate,
                    text: chunk,
                });
            }
            continue;
        }

        // 合并后会超目标：先冲刷，再放入该块
        let separator = if buffer.is_empty() { 0 } else { 2 };
        if buffer_chars + separator + block_chars > SEGMENT_TARGET_CHARS {
            flush(&mut buffer, &mut buffer_chars, &mut segments);
        }

        let separator = if buffer.is_empty() { 0 } else { 2 };
        buffer_chars += separator + block_chars;
        buffer.push(block);
    }
    flush(&mut buffer, &mut buffer_chars, &mut segments);

    segments
}

/// 按 Unicode scalar 数把文本切成不超过 `max_chars` 的块。
///
/// 优先在换行处断开，让切分落在语义边界上；没有换行才硬切。
/// 绝不在字符中间切断（按 `char` 迭代，天然安全）。
pub fn split_by_chars(text: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;

    for line in text.split_inclusive('\n') {
        let line_chars = line.chars().count();
        if current_chars + line_chars > max_chars && !current.is_empty() {
            out.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        if line_chars > max_chars {
            // 单行超长：按字符硬切
            for ch in line.chars() {
                if current_chars == max_chars {
                    out.push(std::mem::take(&mut current));
                    current_chars = 0;
                }
                current.push(ch);
                current_chars += 1;
            }
        } else {
            current.push_str(line);
            current_chars += line_chars;
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// 解析文本为分段（按格式选择解析器）。
///
/// `extension` 是文件扩展名（小写、不含点）。未知格式按纯文本处理。
pub fn segment_text(text: &str, extension: &str) -> Result<Vec<SegmentSpec>, SegmentError> {
    let chars = text.chars().count();
    if chars == 0 || text.trim().is_empty() {
        return Err(SegmentError::EmptyDocument);
    }
    if chars > MAX_DOCUMENT_CHARS {
        return Err(SegmentError::TooLarge { chars });
    }

    let blocks = match extension {
        "md" | "markdown" => parse_markdown(text),
        _ => parse_plain_text(text),
    };
    let segments = build_segments(&blocks);

    // 没有任何可翻译段（例如整个文件都是代码围栏）
    if !segments.iter().any(|s| s.kind == SegmentKind::Translate) {
        return Err(SegmentError::EmptyDocument);
    }
    if segments.len() > MAX_SEGMENTS {
        return Err(SegmentError::TooManySegments {
            segments: segments.len(),
        });
    }
    Ok(segments)
}

/// 一个文稿翻译任务。
///
/// `revision` 单调递增：每次状态变化都会 +1，所有对外事件都携带它，
/// 前端据此丢弃过时事件。`segments` 的下标即稳定分段 id。
#[derive(Debug, Clone)]
pub struct DocumentJob {
    pub id: String,
    pub revision: u64,
    pub state: JobState,
    pub segments: Vec<Segment>,
    /// 源文件名（不含路径；仅用于展示与导出命名）。
    pub file_name: String,
    /// 目标语言（应用内代码）。
    pub target_lang: String,
    /// 显式源语言（None = 自动检测）。
    pub source_lang: Option<String>,
    /// 结构保留文档（导入时分析，仅存进程内存；None 表示纯文本任务）。
    pub structured: Option<Arc<StructuredDocument>>,
    /// 导入源文件路径（仅用于导出时防止覆盖源文件；不向前端回传）。
    pub source_path: Option<std::path::PathBuf>,
    // ── 增量计数缓存：避免每次快照/next_pending_index 全表 O(N) 扫描 ──
    // 大文档可达数万段，若每次快照遍历全部段，单段事件会使调度总成本
    // 变成 O(N²)（2 万段实测 release 纯状态机耗时 >3s）。
    translatable_count: usize,
    done_count: usize,
    failed_count: usize,
    /// 已完成（Done）分段按实际来源计数（如 `deepl` / `cache` / `none`）。
    /// 成功段永不重译，只会单调增加，不会漂移。
    provider_counts: BTreeMap<String, usize>,
    /// 当前失败段按错误码计数（仅 Failed 段；成功或重试重置时同步扣减）。
    error_counts: BTreeMap<String, usize>,
    /// 本次任务参照的主力翻译源 id（用于把结果归入「主力源 / 备用源 / 本地缓存 / 无需翻译」）。
    primary_provider: Option<String>,
    /// 每个分组包含的可翻译段数（创建时固定）。
    group_sizes: Vec<usize>,
    /// 每个分组已送翻处理（离开 Pending）的可翻译段数：Running 时 +1，
    /// 取消退回 Pending 时 -1，重试重置时统一重算。
    group_processed: Vec<usize>,
    /// 单调推进的待办游标，配合 `pending_rescan` 在取消/重试后回扫一次。
    pending_cursor: usize,
    pending_rescan: bool,
    /// 缓存自 `structured.manifest.warnings`（任务生命周期内不变，避免每次快照深克隆）。
    cached_warnings: Vec<crate::domain::document_adapter::DocumentWarning>,
}

impl DocumentJob {
    /// 由分段规格创建一个 Pending 任务。
    pub fn new(
        id: String,
        file_name: String,
        target_lang: String,
        source_lang: Option<String>,
        specs: Vec<SegmentSpec>,
    ) -> Self {
        let mut segments: Vec<Segment> = specs.into_iter().map(Segment::new).collect();
        let mut group_sizes: Vec<usize> = Vec::new();
        let mut seen_translatable = 0usize;
        for seg in segments.iter_mut() {
            if seg.spec.kind == SegmentKind::Translate {
                let g = seen_translatable / SEGMENTS_PER_GROUP;
                if group_sizes.len() <= g {
                    group_sizes.push(0);
                }
                group_sizes[g] += 1;
                seg.group = g;
                seen_translatable += 1;
            }
        }
        let translatable_count = seen_translatable;
        let group_processed = vec![0; group_sizes.len()];
        Self {
            id,
            revision: 1,
            state: JobState::Pending,
            segments,
            file_name,
            target_lang,
            source_lang,
            structured: None,
            source_path: None,
            translatable_count,
            done_count: 0,
            failed_count: 0,
            provider_counts: BTreeMap::new(),
            error_counts: BTreeMap::new(),
            primary_provider: None,
            group_sizes,
            group_processed,
            pending_cursor: 0,
            pending_rescan: false,
            cached_warnings: Vec::new(),
        }
    }

    /// 由结构化文档与逐单元分段规格创建任务。
    pub fn new_structured(
        id: String,
        file_name: String,
        target_lang: String,
        source_lang: Option<String>,
        specs: Vec<SegmentSpec>,
        structured: Arc<StructuredDocument>,
        source_path: Option<std::path::PathBuf>,
    ) -> Self {
        let mut job = Self::new(id, file_name, target_lang, source_lang, specs);
        job.cached_warnings = structured.manifest.warnings.clone();
        job.structured = Some(structured);
        job.source_path = source_path;
        job
    }

    /// 递增 revision（每次可观测状态变化都要调用）。
    pub fn bump_revision(&mut self) {
        self.revision = self.revision.saturating_add(1);
    }

    /// 总段数。
    pub fn total_segments(&self) -> usize {
        self.segments.len()
    }

    /// 需要翻译的段数（不含 Preserve）。
    pub fn translatable_segments(&self) -> usize {
        self.translatable_count
    }

    /// 已完成的可翻译段数（仅 Translate 且 Done）。
    ///
    /// 与 `translatable_segments()` 同口径：Preserve 段从创建起就是终态，
    /// 若计入 done 会出现 `done > translatable`（例如 3/2 段）。
    pub fn done_segments(&self) -> usize {
        self.done_count
    }

    /// 失败段数。
    pub fn failed_segments(&self) -> usize {
        self.failed_count
    }

    /// 当前自动分组进度（0-based 组号、组内已处理段数、当前组大小、总组数）。
    ///
    /// 「当前组」定义为第一个尚未把全部可翻译段送翻一遍的组；所有组都送翻过
    /// （终态或仅余失败段待重试）时指向最后一组，便于完成摘要定位。
    /// 最多扫描 `MAX_SEGMENTS / SEGMENTS_PER_GROUP`（50）个整数桶，成本 O(1)。
    pub fn group_progress_info(&self) -> (usize, usize, usize, usize) {
        let total_groups = self.group_sizes.len();
        if total_groups == 0 {
            return (0, 0, 0, 0);
        }
        for g in 0..total_groups {
            if self.group_processed[g] < self.group_sizes[g] {
                return (
                    g,
                    self.group_processed[g],
                    self.group_sizes[g],
                    total_groups,
                );
            }
        }
        let last = total_groups - 1;
        (
            last,
            self.group_sizes[last],
            self.group_sizes[last],
            total_groups,
        )
    }

    /// 记录本次任务的主力翻译源（用于快照归类）。
    pub fn set_primary_provider(&mut self, provider: Option<String>) {
        self.primary_provider = provider;
    }

    /// 当前参照的主力翻译源。
    pub fn primary_provider(&self) -> Option<&str> {
        self.primary_provider.as_deref()
    }

    fn bump_provider_count(&mut self, provider: &str, delta: isize) {
        if delta >= 0 {
            *self
                .provider_counts
                .entry(provider.to_string())
                .or_insert(0) += delta as usize;
        } else if let Some(entry) = self.provider_counts.get_mut(provider) {
            *entry = entry.saturating_sub((-delta) as usize);
            if *entry == 0 {
                self.provider_counts.remove(provider);
            }
        }
    }

    fn bump_error_count(&mut self, code: &str, delta: isize) {
        if delta >= 0 {
            *self.error_counts.entry(code.to_string()).or_insert(0) += delta as usize;
        } else if let Some(entry) = self.error_counts.get_mut(code) {
            *entry = entry.saturating_sub((-delta) as usize);
            if *entry == 0 {
                self.error_counts.remove(code);
            }
        }
    }

    /// 各翻译来源的完成段数（按段数降序、同数按名称升序，稳定可测）。
    pub fn provider_distribution(&self) -> Vec<ProviderCount> {
        let mut items: Vec<ProviderCount> = self
            .provider_counts
            .iter()
            .map(|(provider, count)| ProviderCount {
                provider: provider.clone(),
                count: *count,
            })
            .collect();
        items.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.provider.cmp(&b.provider))
        });
        items
    }

    /// 失败原因聚合计数（按段数降序、同数按错误码升序）。
    pub fn error_distribution(&self) -> Vec<SegmentErrorCount> {
        let mut items: Vec<SegmentErrorCount> = self
            .error_counts
            .iter()
            .map(|(code, count)| SegmentErrorCount {
                code: code.clone(),
                count: *count,
            })
            .collect();
        items.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.code.cmp(&b.code)));
        items
    }

    /// 进度百分比（0..=100）。分母只算可翻译段，Preserve 段不计入分母。
    pub fn progress_percent(&self) -> u32 {
        let translatable = self.translatable_segments();
        if translatable == 0 {
            return 100;
        }
        let done = self.done_segments();
        ((done * 100) / translatable) as u32
    }

    /// 下一个待处理段的下标（**只含 Pending**）。
    ///
    /// 刻意不包含 Failed：失败段属于终态，同一次运行里重试它会形成
    /// 无限循环（失败 → 立刻再选中 → 再失败）。失败段只能由用户显式
    /// 触发 `retry_failed`（把 Failed 重置为 Pending）后再被处理。
    pub fn next_pending_index(&self) -> Option<usize> {
        self.segments
            .iter()
            .position(|s| s.status == SegmentStatus::Pending)
    }

    /// 运行循环专用：取下一个 Pending 段并原地标记 Running，摊还 O(1)。
    /// 游标单调向后推进；只有发生取消回退或重试重置时才回扫一次前缀，
    /// 避免 20,000 段文档每轮从头 `position()` 造成 O(N²) 扫描。
    pub fn take_next_pending(&mut self) -> Option<usize> {
        let n = self.segments.len();
        let start = self.pending_cursor.min(n);
        for idx in start..n {
            if self.segments[idx].status == SegmentStatus::Pending {
                self.pending_cursor = idx + 1;
                self.mark_segment_running(idx);
                return Some(idx);
            }
        }
        if self.pending_rescan {
            self.pending_rescan = false;
            for idx in 0..start.min(n) {
                if self.segments[idx].status == SegmentStatus::Pending {
                    self.pending_cursor = idx + 1;
                    self.mark_segment_running(idx);
                    return Some(idx);
                }
            }
        }
        self.pending_cursor = n;
        None
    }

    /// 重试或取消后恢复前调用：按当前分段状态同步 `failed_count` 与失败原因桶，
    /// 重算组进度并要求前缀回扫。仍为 `Failed` 的段必须保留对应原因桶，
    /// 否则顶部失败总数与下方原因分布合计不一致。
    pub fn recount_after_retry_reset(&mut self) {
        let mut failed = 0usize;
        let mut error_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut group_processed = vec![0usize; self.group_sizes.len()];
        for seg in self.segments.iter() {
            if seg.status == SegmentStatus::Failed {
                failed += 1;
                if let Some(code) = seg.error_code.as_ref() {
                    *error_counts.entry(code.clone()).or_insert(0) += 1;
                }
            }
            if seg.spec.kind == SegmentKind::Translate && seg.status != SegmentStatus::Pending {
                group_processed[seg.group] += 1;
            }
        }
        self.failed_count = failed;
        self.group_processed = group_processed;
        self.error_counts = error_counts;
        // 重试按原始文档顺序从头补译重置段，避免游标停在后段导致先补后段再回扫前段。
        self.reset_pending_cursor();
    }

    /// 是否还有待处理段。
    pub fn has_pending(&self) -> bool {
        self.next_pending_index().is_some()
    }

    /// 是否存在尚未完成的可翻译段（Pending 或 Running 或 Failed）。
    ///
    /// 与 `has_pending()` 区分：cancel 已把 Running 退回 Pending，重试把 Failed 退回 Pending；
    /// 此方法供恢复/重试前判断「还有活要干」，排除全部成功 Completed 或全部保留的空任务。
    pub fn has_unfinished_translate(&self) -> bool {
        self.segments.iter().any(|s| {
            s.spec.kind == SegmentKind::Translate
                && matches!(
                    s.status,
                    SegmentStatus::Pending | SegmentStatus::Running | SegmentStatus::Failed
                )
        })
    }

    /// 标记开始运行。
    ///
    /// 允许从 Pending/Paused/Partial 进入 Running；已在 Running 时幂等
    /// 成功（`resume()` 会先置 Running，运行循环再次调用不能因此拒跑）。
    /// 已终态的任务不能复活 —— 要重新翻译必须创建新任务。
    pub fn mark_running(&mut self) -> bool {
        match self.state {
            JobState::Pending | JobState::Paused | JobState::Partial => {
                self.state = JobState::Running;
                self.bump_revision();
                true
            }
            JobState::Running => true,
            _ => false,
        }
    }

    /// 标记某段开始处理。
    pub fn mark_segment_running(&mut self, index: usize) -> bool {
        let Some(seg) = self.segments.get_mut(index) else {
            return false;
        };
        // 只有 Pending 段能开始处理：Done/Preserved 永不重译，Failed 必须先经 retry_failed。
        if seg.status != SegmentStatus::Pending {
            return false;
        }
        seg.status = SegmentStatus::Running;
        if seg.group < self.group_processed.len() {
            self.group_processed[seg.group] += 1;
        }
        self.bump_revision();
        true
    }

    /// 记录某段成功。返回 false 表示该段已终态、本次结果应丢弃。
    pub fn mark_segment_done(
        &mut self,
        index: usize,
        translated: String,
        provider: Option<String>,
    ) -> bool {
        let Some(seg) = self.segments.get_mut(index) else {
            return false;
        };
        if seg.status.counts_as_done() {
            return false;
        }
        let was_failed = seg.status == SegmentStatus::Failed;
        let prev_error = seg.error_code.clone();
        seg.status = SegmentStatus::Done;
        seg.translated_text = Some(translated);
        seg.error_code = None;
        seg.provider = provider;
        if seg.spec.kind == SegmentKind::Translate {
            self.done_count += 1;
            let bucket = seg.provider.clone().unwrap_or_default();
            self.bump_provider_count(&bucket, 1);
        }
        if was_failed {
            self.failed_count = self.failed_count.saturating_sub(1);
            if let Some(code) = prev_error {
                self.bump_error_count(&code, -1);
            }
        }
        self.bump_revision();
        true
    }

    /// 记录某段失败。
    pub fn mark_segment_failed(&mut self, index: usize, code: String) -> bool {
        let Some(seg) = self.segments.get_mut(index) else {
            return false;
        };
        if seg.status.counts_as_done() {
            return false;
        }
        let was_failed = seg.status == SegmentStatus::Failed;
        let prev_error = seg.error_code.clone();
        seg.status = SegmentStatus::Failed;
        seg.error_code = Some(code.clone());
        if !was_failed {
            self.failed_count += 1;
            self.bump_error_count(&code, 1);
        } else if prev_error.as_deref() != Some(code.as_str()) {
            if let Some(prev) = prev_error {
                self.bump_error_count(&prev, -1);
            }
            self.bump_error_count(&code, 1);
        }
        self.bump_revision();
        true
    }

    /// 依据当前分段状态收束任务终态。
    ///
    /// - 全部成功 → Completed
    /// - 有失败且有成功 → Partial
    /// - 有失败且无成功 → Failed
    pub fn settle(&mut self) {
        if self.state == JobState::Cancelled {
            return;
        }
        let failed = self.failed_segments();
        let done = self.done_segments();
        let translatable = self.translatable_segments();

        self.state = if failed == 0 && done == translatable {
            JobState::Completed
        } else if done > 0 {
            JobState::Partial
        } else {
            JobState::Failed
        };
        self.bump_revision();
    }

    /// 为重试失败段重新打开任务。
    ///
    /// Partial/Failed 与「用户取消后改主意重试失败段」的 Cancelled 可重开 ——
    /// 失败段会被 `retry_failed` 重置为 Pending，任务同时回到可运行态，否则
    /// `mark_running` 会以「终态不可复活」拒绝启动，重试变成空操作（历史 bug：
    /// `manager::retry_failed` 放行了 Cancelled，但这里曾拒绝导致假重试）。
    /// Completed 不可重开（无失败段可重试）。
    pub fn reopen_for_retry(&mut self) -> bool {
        match self.state {
            JobState::Partial | JobState::Failed | JobState::Cancelled => {
                self.state = JobState::Pending;
                self.reset_pending_cursor();
                true
            }
            _ => false,
        }
    }

    fn reset_pending_cursor(&mut self) {
        self.pending_cursor = 0;
        self.pending_rescan = false;
    }

    /// 标记暂停。只在 Running 时生效。
    /// 标记暂停。Running 或仍在排队的 Pending 状态都允许进入 Paused，
    /// 避免排队任务点了暂停后状态停在 Pending、拿到锁后又变成 Running。
    pub fn mark_paused(&mut self) -> bool {
        if matches!(self.state, JobState::Running | JobState::Pending) {
            self.state = JobState::Paused;
            self.bump_revision();
            true
        } else {
            false
        }
    }

    /// 标记取消（任何非终态都可取消）。
    ///
    /// 同时把仍处于 Running 的分段退回 Pending：取消后 `segment_views` 不得残留
    /// 永远不结束的“翻译中”分段，后续恢复/重试也能重新调度这些未完成段。
    pub fn mark_cancelled(&mut self) -> bool {
        if self.state.is_terminal() {
            return false;
        }
        let mut changed = self.state != JobState::Cancelled;
        self.state = JobState::Cancelled;
        for seg in self.segments.iter_mut() {
            if seg.status == SegmentStatus::Running {
                seg.status = SegmentStatus::Pending;
                if seg.group < self.group_processed.len() {
                    self.group_processed[seg.group] =
                        self.group_processed[seg.group].saturating_sub(1);
                }
                self.pending_rescan = true;
                changed = true;
            }
        }
        if changed {
            self.bump_revision();
        }
        true
    }

    /// 导出前校验：只有 Completed/Partial 允许，且必须有内容。
    pub fn ensure_exportable(&self) -> Result<(), SegmentError> {
        if !self.state.allows_export() {
            return Err(SegmentError::EmptyDocument);
        }
        Ok(())
    }

    /// 把分段结果映射为结构单元的翻译结果（顺序与后续重试状态保持稳定）。
    pub fn unit_results(&self) -> Vec<UnitResult> {
        let Some(structured) = self.structured.as_ref() else {
            return Vec::new();
        };
        structured
            .units
            .iter()
            .enumerate()
            .filter_map(|(i, unit)| {
                let seg = self.segments.get(i)?;
                match seg.status {
                    SegmentStatus::Done => seg
                        .translated_text
                        .as_ref()
                        .filter(|t| !t.trim().is_empty())
                        .map(|t| UnitResult::done(unit, t.clone()))
                        .or_else(|| Some(UnitResult::retained(unit, UnitResultStatus::Retained))),
                    SegmentStatus::Failed => {
                        Some(UnitResult::retained(unit, UnitResultStatus::Failed))
                    }
                    _ => Some(UnitResult::retained(unit, UnitResultStatus::Retained)),
                }
            })
            .collect()
    }

    /// 生成结构保留导出产物；纯文本任务返回 None。
    pub fn build_structured_export(&self) -> Option<Result<ExportArtifact, AdapterError>> {
        let structured = self.structured.as_ref()?;
        let results = self.unit_results();
        if results.len() != structured.units.len() {
            return Some(Err(AdapterError::InvalidAnchor(
                "任务分段与文档单元数量不一致".to_string(),
            )));
        }
        Some(structured.rebuild(&results))
    }

    /// 汇总为可导出的全文。
    ///
    /// Partial 状态下，未翻译段回填原文并附加显式标记，避免用户误以为
    /// 那部分已经译好。
    pub fn render_export(&self) -> String {
        if let Some(structured) = self.structured.as_ref() {
            return structured.render_plain_export(&self.unit_results());
        }
        let mut out = String::new();
        for (i, seg) in self.segments.iter().enumerate() {
            if i > 0 {
                out.push_str("\n\n");
            }
            match seg.status {
                SegmentStatus::Done => {
                    out.push_str(seg.translated_text.as_deref().unwrap_or(&seg.spec.text));
                }
                SegmentStatus::Preserved => {
                    out.push_str(&seg.spec.text);
                }
                _ => {
                    out.push_str("<!-- 未翻译 -->\n");
                    out.push_str(&seg.spec.text);
                }
            }
        }
        out
    }

    /// 面向前端的事件快照。
    pub fn snapshot(&self) -> JobSnapshot {
        let (g_idx, g_processed, g_size, g_count) = self.group_progress_info();
        let group_progress = (g_processed * 100).checked_div(g_size).unwrap_or(100) as u32;
        JobSnapshot {
            job_id: self.id.clone(),
            revision: self.revision,
            state: self.state,
            total: self.total_segments(),
            translatable: self.translatable_segments(),
            done: self.done_segments(),
            failed: self.failed_segments(),
            progress: self.progress_percent(),
            group_index: if g_count == 0 { 0 } else { g_idx + 1 },
            group_count: g_count,
            group_size: g_size,
            group_processed: g_processed,
            group_progress,
            file_name: self.file_name.clone(),
            target_lang: self.target_lang.clone(),
            format: self.structured.as_ref().map(|s| s.manifest.format.clone()),
            export_extension: self
                .structured
                .as_ref()
                .map(|s| s.manifest.export_extension.clone()),
            structure_preservation: self
                .structured
                .as_ref()
                .map(|s| s.manifest.capabilities.structure_preservation),
            supports_same_format_export: self
                .structured
                .as_ref()
                .map(|s| s.manifest.capabilities.supports_same_format_export)
                .unwrap_or(false),
            warnings: self.cached_warnings.clone(),
            total_chars: self
                .segments
                .iter()
                .map(|s| s.spec.text.chars().count())
                .sum(),
            page_count: self
                .structured
                .as_ref()
                .and_then(|st| st.manifest.capabilities.page_count),
            primary_provider: self.primary_provider.clone(),
            providers: self.provider_distribution(),
            error_reasons: self.error_distribution(),
        }
    }
}

/// 单个翻译来源的已完成段数（`provider` 为 `"cache"` 表示本地缓存回退，`"none"` 表示无需翻译）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderCount {
    pub provider: String,
    pub count: usize,
}

/// 单个失败原因（`AppError::error_code`）的段数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SegmentErrorCount {
    pub code: String,
    pub count: usize,
}

/// 下发给前端的任务进度快照。
#[derive(Debug, Clone, Serialize)]
pub struct JobSnapshot {
    pub job_id: String,
    pub revision: u64,
    pub state: JobState,
    pub total: usize,
    pub translatable: usize,
    pub done: usize,
    pub failed: usize,
    pub progress: u32,
    /// 当前正在推进的自动分组序号（1-based；纯保留任务为 0）。
    pub group_index: usize,
    /// 自动分组总数（每组最多 `SEGMENTS_PER_GROUP` 个可翻译段）。
    pub group_count: usize,
    /// 当前分组的可翻译段总数。
    pub group_size: usize,
    /// 当前分组已送翻处理的段数（含成功与失败，重试时回到待处理会扣减）。
    pub group_processed: usize,
    /// 当前分组处理进度（0..=100）。
    pub group_progress: u32,
    pub file_name: String,
    pub target_lang: String,
    /// 结构保留格式标识（纯文本任务为 None）。
    pub format: Option<String>,
    /// 后端控制的导出扩展名（不含点）。
    pub export_extension: Option<String>,
    /// 结构保留等级（snake_case：structure_preserved / partial / text_only）。
    pub structure_preservation: Option<crate::domain::document_adapter::StructurePreservation>,
    pub supports_same_format_export: bool,
    /// 导入时确定的已知版式限制提示。
    pub warnings: Vec<crate::domain::document_adapter::DocumentWarning>,
    /// 全文字符数（用于面板重开恢复卡片时展示「N 字符」，避免退化成 0）。
    pub total_chars: usize,
    /// 页数（PDF 等有页数概念的格式；其余为 None）。
    pub page_count: Option<usize>,
    /// 本次任务参照的主力翻译源 id（未运行过为 None）。
    pub primary_provider: Option<String>,
    /// 已完成段按来源分布（增量维护，桶数不超过翻译源数量级，快照为 O(1)）。
    pub providers: Vec<ProviderCount>,
    /// 失败段按错误码聚合（不含原文）。
    pub error_reasons: Vec<SegmentErrorCount>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs_for(text: &str, ext: &str) -> Vec<SegmentSpec> {
        segment_text(text, ext).expect("应能分段")
    }

    // ── 纯文本分段 ──────────────────────────────────────────────────────

    #[test]
    fn blank_lines_split_paragraphs() {
        let blocks = parse_plain_text("第一段\n\n第二段\n\n\n第三段");
        assert_eq!(blocks.len(), 3);
        assert!(blocks.iter().all(|b| b.kind == BlockKind::Paragraph));
        assert_eq!(blocks[1].text, "第二段");
    }

    #[test]
    fn soft_line_breaks_stay_in_one_paragraph() {
        let blocks = parse_plain_text("句子跨行\n仍在同一段\n\n下一段");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].text, "句子跨行\n仍在同一段");
    }

    #[test]
    fn empty_text_is_rejected() {
        assert_eq!(
            segment_text("   \n\n ", "txt"),
            Err(SegmentError::EmptyDocument)
        );
    }

    // ── Markdown 结构保护 ───────────────────────────────────────────────

    #[test]
    fn markdown_code_fence_is_preserved_verbatim() {
        let md = "前文\n\n```rust\nfn main() {}\n```\n\n后文";
        let specs = specs_for(md, "md");
        let preserve: Vec<_> = specs
            .iter()
            .filter(|s| s.kind == SegmentKind::Preserve)
            .collect();
        assert_eq!(preserve.len(), 1);
        assert!(preserve[0].text.contains("fn main()"));
        assert!(preserve[0].text.starts_with("```rust"));
    }

    #[test]
    fn markdown_frontmatter_is_preserved() {
        let md = "---\ntitle: 测试\n---\n\n正文内容";
        let specs = specs_for(md, "md");
        assert!(specs
            .iter()
            .any(|s| s.kind == SegmentKind::Preserve && s.text.contains("title: 测试")));
        assert!(specs
            .iter()
            .any(|s| s.kind == SegmentKind::Translate && s.text.contains("正文内容")));
    }

    #[test]
    fn markdown_heading_and_list_are_recognized() {
        let blocks = parse_markdown("# 标题\n\n- 项目一\n- 项目二\n\n1. 有序");
        assert!(blocks.iter().any(|b| b.kind == BlockKind::Heading));
        assert!(blocks.iter().any(|b| b.kind == BlockKind::ListItem));
    }

    #[test]
    fn unclosed_frontmatter_is_treated_as_text() {
        let md = "---\n这不是 frontmatter\n正文";
        let specs = specs_for(md, "md");
        assert!(specs
            .iter()
            .any(|s| s.kind == SegmentKind::Translate && s.text.contains("正文")));
    }

    #[test]
    fn document_of_only_code_is_rejected_as_empty() {
        let md = "```\ncode only\n```";
        assert_eq!(segment_text(md, "md"), Err(SegmentError::EmptyDocument));
    }

    // ── 分段长度约束 ────────────────────────────────────────────────────

    #[test]
    fn segments_never_exceed_target() {
        let text = (0..50)
            .map(|i| format!("第{}段。{}", i, "内容".repeat(300)))
            .collect::<Vec<_>>()
            .join("\n\n");
        let specs = specs_for(&text, "txt");
        for spec in &specs {
            assert!(
                spec.text.chars().count() <= SEGMENT_TARGET_CHARS,
                "分段长度 {} 超过目标 {}",
                spec.text.chars().count(),
                SEGMENT_TARGET_CHARS
            );
        }
    }

    #[test]
    fn segments_never_exceed_engine_limit() {
        // 即使目标常量将来被调高，也绝不能越过引擎上限
        assert!(SEGMENT_TARGET_CHARS <= MAX_TEXT_CHARS);
    }

    #[test]
    fn oversized_single_block_is_split_without_losing_text() {
        let long = "字".repeat(SEGMENT_TARGET_CHARS * 2 + 500);
        let specs = specs_for(&long, "txt");
        let total: usize = specs.iter().map(|s| s.text.chars().count()).sum();
        assert_eq!(total, long.chars().count(), "切分不得丢字");
        assert!(specs.len() >= 3);
    }

    #[test]
    fn split_by_chars_respects_limit_and_preserves_content() {
        let text = "abc\ndef\nghi";
        let parts = split_by_chars(text, 4);
        assert!(parts.iter().all(|p| p.chars().count() <= 4));
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn split_never_breaks_multibyte_chars() {
        let text = "中文测试".repeat(100);
        let parts = split_by_chars(&text, 7);
        for p in &parts {
            assert!(p.chars().all(|c| "中文测试".contains(c)));
        }
        assert_eq!(parts.concat(), text);
    }

    // ── 状态机不变量 ────────────────────────────────────────────────────

    fn sample_job() -> DocumentJob {
        let specs = vec![
            SegmentSpec {
                kind: SegmentKind::Translate,
                text: "一".into(),
            },
            SegmentSpec {
                kind: SegmentKind::Translate,
                text: "二".into(),
            },
            SegmentSpec {
                kind: SegmentKind::Translate,
                text: "三".into(),
            },
        ];
        DocumentJob::new("job-1".into(), "a.txt".into(), "en".into(), None, specs)
    }

    #[test]
    fn revision_is_monotonic() {
        let mut job = sample_job();
        let start = job.revision;
        job.mark_running();
        assert!(job.revision > start);
        let after = job.revision;
        job.mark_segment_running(0);
        assert!(job.revision > after);
    }

    #[test]
    fn done_segment_never_returns_to_pending() {
        let mut job = sample_job();
        job.mark_running();
        assert!(job.mark_segment_done(0, "译一".into(), Some("google".into())));
        // 再次标 Running 必须被拒
        assert!(!job.mark_segment_running(0));
        // 再次标 Done 必须被拒（迟到结果丢弃）
        assert!(!job.mark_segment_done(0, "覆盖".into(), None));
        assert_eq!(job.segments[0].translated_text.as_deref(), Some("译一"));
    }

    #[test]
    fn progress_only_counts_successful_segments() {
        let mut job = sample_job();
        job.mark_running();
        assert_eq!(job.progress_percent(), 0);
        job.mark_segment_done(0, "x".into(), None);
        assert_eq!(job.progress_percent(), 33);
        job.mark_segment_failed(1, "TIMEOUT".into());
        assert_eq!(job.progress_percent(), 33, "失败段不计入进度");
        job.mark_segment_done(2, "z".into(), None);
        assert_eq!(job.progress_percent(), 66);
    }

    #[test]
    fn repeated_events_do_not_inflate_progress() {
        let mut job = sample_job();
        job.mark_running();
        job.mark_segment_done(0, "x".into(), None);
        let p = job.progress_percent();
        // 重复的成功事件被拒绝，进度不变
        job.mark_segment_done(0, "x".into(), None);
        job.mark_segment_done(0, "x".into(), None);
        assert_eq!(job.progress_percent(), p);
        assert_eq!(job.done_segments(), 1);
    }

    #[test]
    fn settle_all_done_is_completed() {
        let mut job = sample_job();
        job.mark_running();
        for i in 0..3 {
            job.mark_segment_done(i, "x".into(), None);
        }
        job.settle();
        assert_eq!(job.state, JobState::Completed);
        assert!(job.state.allows_export());
    }

    #[test]
    fn settle_mixed_is_partial() {
        let mut job = sample_job();
        job.mark_running();
        job.mark_segment_done(0, "x".into(), None);
        job.mark_segment_failed(1, "TIMEOUT".into());
        job.mark_segment_failed(2, "TIMEOUT".into());
        job.settle();
        assert_eq!(job.state, JobState::Partial);
        assert!(job.state.allows_export());
    }

    #[test]
    fn settle_all_failed_is_failed() {
        let mut job = sample_job();
        job.mark_running();
        for i in 0..3 {
            job.mark_segment_failed(i, "TIMEOUT".into());
        }
        job.settle();
        assert_eq!(job.state, JobState::Failed);
        assert!(!job.state.allows_export());
    }

    #[test]
    fn reopen_for_retry_only_from_partial_or_failed() {
        let mut job = sample_job();
        job.mark_running();
        for i in 0..3 {
            job.mark_segment_failed(i, "TIMEOUT".into());
        }
        job.settle();
        assert_eq!(job.state, JobState::Failed);
        assert!(job.reopen_for_retry());
        assert_eq!(job.state, JobState::Pending);

        // Completed 不可重开
        let mut done = sample_job();
        done.mark_running();
        for i in 0..3 {
            done.mark_segment_done(i, "x".into(), None);
        }
        done.settle();
        assert!(!done.reopen_for_retry());

        // Cancelled 含失败段时可重开（与 manager::retry_failed 的契约一致）
        let mut cancelled = sample_job();
        cancelled.mark_running();
        cancelled.mark_segment_failed(1, "TIMEOUT".into());
        cancelled.mark_cancelled();
        assert!(cancelled.reopen_for_retry());
        assert_eq!(cancelled.state, JobState::Pending);
    }

    #[test]
    fn cancelled_job_cannot_be_settled_into_completed() {
        let mut job = sample_job();
        job.mark_running();
        job.mark_segment_done(0, "x".into(), None);
        job.mark_cancelled();
        job.settle();
        assert_eq!(job.state, JobState::Cancelled, "取消后不得被 settle 复活");
    }

    #[test]
    fn terminal_job_cannot_restart() {
        let mut job = sample_job();
        job.mark_running();
        for i in 0..3 {
            job.mark_segment_done(i, "x".into(), None);
        }
        job.settle();
        assert_eq!(job.state, JobState::Completed);
        assert!(!job.mark_running(), "已完成任务不能重新运行");
    }

    #[test]
    fn pause_resume_preserves_done_segments() {
        let mut job = sample_job();
        job.mark_running();
        job.mark_segment_done(0, "x".into(), None);
        assert!(job.mark_paused());
        assert_eq!(job.state, JobState::Paused);
        // 恢复时只处理未完成段
        assert_eq!(job.next_pending_index(), Some(1));
        assert!(job.mark_running());
        assert_eq!(
            job.segments[0].status,
            SegmentStatus::Done,
            "成功段不得重译"
        );
    }

    #[test]
    fn next_pending_index_skips_done_and_preserved() {
        let specs = vec![
            SegmentSpec {
                kind: SegmentKind::Preserve,
                text: "```code```".into(),
            },
            SegmentSpec {
                kind: SegmentKind::Translate,
                text: "一".into(),
            },
            SegmentSpec {
                kind: SegmentKind::Translate,
                text: "二".into(),
            },
        ];
        let mut job = DocumentJob::new("j".into(), "a.md".into(), "en".into(), None, specs);
        // Preserve 段是终态，next 应指向第一个 Translate
        assert_eq!(job.next_pending_index(), Some(1));
        job.mark_running();
        job.mark_segment_done(1, "x".into(), None);
        assert_eq!(job.next_pending_index(), Some(2));
    }

    /// 失败段不得被 `next_pending_index` 选中。
    ///
    /// 这是「无限重试」缺陷的回归测试：曾把 Failed 也当作待处理，运行
    /// 循环会在同一段上反复失败、永不结束。
    #[test]
    fn failed_segment_is_not_pending() {
        let mut job = sample_job();
        job.mark_running();
        job.mark_segment_failed(0, "TIMEOUT".into());
        assert_eq!(
            job.next_pending_index(),
            Some(1),
            "失败段是终态，下一个待办必须是 1 而不是 0"
        );
        // 全部失败后没有待办 → 运行循环正常收束
        job.mark_segment_failed(1, "TIMEOUT".into());
        job.mark_segment_failed(2, "TIMEOUT".into());
        assert_eq!(job.next_pending_index(), None);
    }

    #[test]
    fn preserved_segment_starts_as_terminal_with_original_text() {
        let specs = vec![SegmentSpec {
            kind: SegmentKind::Preserve,
            text: "代码".into(),
        }];
        let job = DocumentJob::new("j".into(), "a.md".into(), "en".into(), None, specs);
        assert_eq!(job.segments[0].status, SegmentStatus::Preserved);
        assert_eq!(job.segments[0].display_text(), Some("代码"));
    }

    #[test]
    fn export_marks_untranslated_segments_in_partial() {
        let mut job = sample_job();
        job.mark_running();
        job.mark_segment_done(0, "译一".into(), None);
        job.mark_segment_failed(1, "TIMEOUT".into());
        job.mark_segment_done(2, "译三".into(), None);
        job.settle();
        let out = job.render_export();
        assert!(out.contains("译一"));
        assert!(out.contains("未翻译"), "部分结果必须标注未翻译内容");
        assert!(out.contains("二"), "未翻译段应回填原文");
        assert!(out.contains("译三"));
    }

    #[test]
    fn export_is_refused_for_cancelled_job() {
        let mut job = sample_job();
        job.mark_running();
        job.mark_cancelled();
        assert!(job.ensure_exportable().is_err());
    }

    #[test]
    fn snapshot_reports_consistent_numbers() {
        let mut job = sample_job();
        job.mark_running();
        job.mark_segment_done(0, "x".into(), None);
        let snap = job.snapshot();
        assert_eq!(snap.total, 3);
        assert_eq!(snap.translatable, 3);
        assert_eq!(snap.done, 1);
        assert_eq!(snap.progress, 33);
        assert_eq!(snap.job_id, "job-1");
    }

    #[test]
    fn preserved_segments_do_not_inflate_done_count() {
        let specs = vec![
            SegmentSpec {
                kind: SegmentKind::Preserve,
                text: "```code```".into(),
            },
            SegmentSpec {
                kind: SegmentKind::Translate,
                text: "一".into(),
            },
            SegmentSpec {
                kind: SegmentKind::Preserve,
                text: "---".into(),
            },
            SegmentSpec {
                kind: SegmentKind::Translate,
                text: "二".into(),
            },
        ];
        let mut job = DocumentJob::new("j".into(), "a.md".into(), "en".into(), None, specs);
        let snap = job.snapshot();
        assert_eq!(snap.total, 4);
        assert_eq!(snap.translatable, 2);
        assert_eq!(snap.done, 0, "Preserved 段不计入 done");
        assert_eq!(snap.progress, 0);
        assert!(snap.done <= snap.translatable);

        job.mark_running();
        job.mark_segment_done(1, "译一".into(), None);
        let snap = job.snapshot();
        assert_eq!(snap.done, 1);
        assert_eq!(snap.progress, 50);
        assert!(snap.done <= snap.translatable);
    }

    #[test]
    fn structured_job_exports_same_format_and_retains_failed_units() {
        use crate::domain::document_adapter::StructuredDocument;
        use std::sync::Arc;
        let source = b"# Title\n\nBody paragraph\n\n```\ncode()\n```\n";
        let structured =
            Arc::new(StructuredDocument::analyze(source, "note.md").expect("解析 Markdown"));
        let specs: Vec<SegmentSpec> = structured
            .units
            .iter()
            .map(|u| SegmentSpec {
                kind: SegmentKind::Translate,
                text: u.source_text.clone(),
            })
            .collect();
        let mut job = DocumentJob::new_structured(
            "job-md".into(),
            "note.md".into(),
            "zh".into(),
            None,
            specs,
            structured.clone(),
            None,
        );
        let snap = job.snapshot();
        assert_eq!(snap.format.as_deref(), Some("md"));
        assert_eq!(snap.export_extension.as_deref(), Some("md"));
        assert!(snap.supports_same_format_export);
        assert_eq!(snap.translatable, 2);

        job.mark_running();
        job.mark_segment_done(0, "标题".into(), None);
        job.mark_segment_failed(1, "TIMEOUT".into());
        job.settle();
        assert_eq!(job.state, JobState::Partial);
        let artifact = job
            .build_structured_export()
            .expect("结构化任务应返回产物")
            .expect("部分完成仍可导出");
        assert_eq!(artifact.extension, "md");
        assert_eq!(artifact.stats.translated_units, 1);
        assert_eq!(artifact.stats.failed_units, 1);
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "untranslated_retained"));
        let out = String::from_utf8(artifact.bytes).unwrap();
        assert!(out.contains("# 标题"));
        assert!(out.contains("Body paragraph"), "失败单元必须保留原文");
        assert!(out.contains("```\ncode()\n```"), "代码块必须原样保留");
    }

    #[test]
    fn preserved_only_job_is_immediately_complete() {
        let specs = vec![SegmentSpec {
            kind: SegmentKind::Preserve,
            text: "```code```".into(),
        }];
        let mut job = DocumentJob::new("j".into(), "a.md".into(), "en".into(), None, specs);
        let snap = job.snapshot();
        assert_eq!(snap.translatable, 0);
        assert_eq!(snap.done, 0);
        assert_eq!(snap.progress, 100);
        job.mark_running();
        job.settle();
        assert_eq!(job.state, JobState::Completed);
    }

    #[test]
    fn provider_and_error_distributions_track_lifecycle_without_drift() {
        let mut job = sample_job();
        job.set_primary_provider(Some("deepl".to_string()));
        job.mark_running();

        assert!(job.mark_segment_done(0, "甲".into(), Some("deepl".into())));
        assert!(job.mark_segment_done(1, "乙".into(), Some("cache".into())));
        assert!(job.mark_segment_failed(2, "TIMEOUT".into()));

        let snap = job.snapshot();
        assert_eq!(snap.primary_provider.as_deref(), Some("deepl"));
        assert_eq!(
            snap.providers,
            vec![
                ProviderCount {
                    provider: "cache".into(),
                    count: 1,
                },
                ProviderCount {
                    provider: "deepl".into(),
                    count: 1,
                },
            ]
        );
        assert_eq!(
            snap.error_reasons,
            vec![SegmentErrorCount {
                code: "TIMEOUT".into(),
                count: 1,
            }]
        );

        // 成功段不可重译或重复失败：provider 与 error 计数均不变
        assert!(!job.mark_segment_done(0, "覆盖".into(), Some("baidu".into())));
        assert!(!job.mark_segment_failed(0, "TIMEOUT".into()));
        assert_eq!(job.snapshot().providers.len(), 2);

        // 同一失败段重复标记不同错误码：失败总数仍为 1，原因桶替换
        assert!(job.mark_segment_failed(2, "NETWORK_ERROR".into()));
        let snap = job.snapshot();
        assert_eq!(snap.failed, 1);
        assert_eq!(
            snap.error_reasons,
            vec![SegmentErrorCount {
                code: "NETWORK_ERROR".into(),
                count: 1,
            }]
        );

        // retry_failed 重置失败段后：error_reasons 清空，重试成功后计入新 provider
        for seg in job.segments.iter_mut() {
            if seg.status == SegmentStatus::Failed {
                seg.status = SegmentStatus::Pending;
                seg.error_code = None;
                seg.provider = None;
            }
        }
        job.recount_after_retry_reset();
        assert!(job.snapshot().error_reasons.is_empty());
        job.mark_segment_done(2, "丙".into(), Some("tencent".into()));
        let snap = job.snapshot();
        assert_eq!(
            snap.providers,
            vec![
                ProviderCount {
                    provider: "cache".into(),
                    count: 1,
                },
                ProviderCount {
                    provider: "deepl".into(),
                    count: 1,
                },
                ProviderCount {
                    provider: "tencent".into(),
                    count: 1,
                },
            ]
        );
    }

    #[test]
    fn recount_after_retry_reset_keeps_buckets_for_unreset_failed_segments() {
        let specs = (0..4)
            .map(|i| SegmentSpec {
                kind: SegmentKind::Translate,
                text: format!("段{i}"),
            })
            .collect();
        let mut job = DocumentJob::new("j".into(), "a.txt".into(), "en".into(), None, specs);
        assert!(job.mark_running());
        assert!(job.mark_segment_failed(0, "NETWORK_ERROR".into()));
        assert!(job.mark_segment_failed(1, "NETWORK_ERROR".into()));
        assert!(job.mark_segment_failed(2, "TIMEOUT".into()));
        assert!(job.mark_segment_running(3));
        assert!(job.mark_cancelled());

        // 取消只把 Running 退回 Pending，失败段仍是 Failed：recount 后桶必须与失败段一致
        job.recount_after_retry_reset();
        assert!(job.reopen_for_retry());
        let snap = job.snapshot();
        assert_eq!(snap.failed, 3);
        assert_eq!(snap.error_reasons.iter().map(|r| r.count).sum::<usize>(), 3);

        // 续跑中剩余 Pending 段再次以相同错误码失败：失败总数与原因桶同步 +1
        assert!(job.mark_segment_running(3));
        assert!(job.mark_segment_failed(3, "NETWORK_ERROR".into()));
        let snap = job.snapshot();
        assert_eq!(snap.failed, 4);
        assert_eq!(
            snap.error_reasons,
            vec![
                SegmentErrorCount {
                    code: "NETWORK_ERROR".into(),
                    count: 3,
                },
                SegmentErrorCount {
                    code: "TIMEOUT".into(),
                    count: 1,
                },
            ]
        );
        // NETWORK_ERROR 3 + TIMEOUT 1 = 4
        assert_eq!(
            snap.error_reasons.iter().map(|r| r.count).sum::<usize>(),
            snap.failed
        );
    }

    #[test]
    fn mark_done_from_failed_moves_error_bucket_to_provider_bucket() {
        let specs = (0..2)
            .map(|i| SegmentSpec {
                kind: SegmentKind::Translate,
                text: format!("段{i}"),
            })
            .collect();
        let mut job = DocumentJob::new("j".into(), "a.txt".into(), "en".into(), None, specs);
        assert!(job.mark_segment_failed(0, "RATE_LIMIT".into()));
        assert_eq!(job.failed_segments(), 1);
        assert_eq!(job.snapshot().error_reasons[0].count, 1);

        // 直接进入 mark_segment_done（如测试或恢复路径）：须同时扣减 failed 与 error_counts
        assert!(job.mark_segment_done(0, "ok".into(), Some("none".into())));
        let snap = job.snapshot();
        assert_eq!(snap.failed, 0);
        assert!(snap.error_reasons.is_empty());
        assert_eq!(
            snap.providers,
            vec![ProviderCount {
                provider: "none".into(),
                count: 1,
            }]
        );
    }

    #[test]
    fn long_document_above_legacy_caps_is_accepted_within_new_caps() {
        // 文本路径按 SEGMENT_TARGET_CHARS 合并，2.1M 字符（旧 2M 上限之外）应正常分段；
        // 8M 字符（新字符上限）对应的段数也必须低于 MAX_SEGMENTS。
        let above_old_chars = "a".repeat(2_100_000);
        let specs = segment_text(&above_old_chars, "txt").expect("2.1M 字符低于新 8M 上限");
        assert!(specs.len() < MAX_SEGMENTS);

        // 结构化文档单元数直接构造成 25,000（如 25,000 个 <w:p>）：分组数为 13
        let job = DocumentJob::new(
            "long".into(),
            "long.docx".into(),
            "zh".into(),
            None,
            (0..25_000)
                .map(|i| SegmentSpec {
                    kind: SegmentKind::Translate,
                    text: format!("段落 {i}"),
                })
                .collect(),
        );
        let s = job.snapshot();
        assert_eq!(s.translatable, 25_000);
        assert_eq!(s.group_count, 13);
        assert_eq!(s.group_index, 1);
    }

    #[test]
    fn group_progress_tracks_running_cancel_and_retry_reset() {
        let n = SEGMENTS_PER_GROUP * 2 + 500;
        let specs = (0..n)
            .map(|i| SegmentSpec {
                kind: SegmentKind::Translate,
                text: format!("段{i}"),
            })
            .collect();
        let mut job = DocumentJob::new("g".into(), "big.txt".into(), "zh".into(), None, specs);

        let s0 = job.snapshot();
        assert_eq!(
            (s0.group_index, s0.group_count, s0.group_size),
            (1, 3, SEGMENTS_PER_GROUP)
        );
        assert_eq!((s0.group_processed, s0.group_progress), (0, 0));

        // 第一组全部失败（不触发完成），取完第一组后再取一段进入第二组
        for _ in 0..SEGMENTS_PER_GROUP {
            let idx = job.take_next_pending().expect("有待处理段");
            assert!(job.mark_segment_failed(idx, "TIMEOUT".into()));
        }
        let s1 = job.snapshot();
        assert_eq!(
            (s1.group_index, s1.group_processed, s1.group_size),
            (2, 0, SEGMENTS_PER_GROUP)
        );
        assert_eq!(s1.group_progress, 0);
        assert_eq!(s1.done, 0);

        // 第二组取两段在飞后取消：Running 退回 Pending，组内 processed 回退
        let i1 = job.take_next_pending().unwrap();
        let i2 = job.take_next_pending().unwrap();
        assert_eq!(job.snapshot().group_processed, 2);
        assert!(job.mark_cancelled());
        let sc = job.snapshot();
        assert_eq!((sc.group_index, sc.group_processed), (2, 0));
        assert!(job.mark_segment_running(i1));
        assert!(job.mark_segment_running(i2));
        assert_eq!(job.snapshot().group_processed, 2);

        // 重试失败段：只有第 1 组全部 2000 个失败段重置回 Pending，第 2 组游标回扫后优先补第 1 组
        job.state = JobState::Partial;
        for seg in job.segments.iter_mut() {
            if seg.status == SegmentStatus::Failed {
                seg.status = SegmentStatus::Pending;
            }
        }
        job.recount_after_retry_reset();
        let sr = job.snapshot();
        assert_eq!(
            sr.group_index, 1,
            "第 1 组重置回待处理后当前组必须回到第 1 组"
        );
        assert_eq!(sr.group_processed, 0);
        assert_eq!(job.take_next_pending(), Some(0));
    }
}
