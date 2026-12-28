// 结构保留式文档适配层。
//
// 适配器只做两件事：从原始文档中提取可翻译的文本单元（带原始字节锚点），
// 以及把译文写回这些锚点并重新打包为同一格式。未修改的容器条目原样保留，
// 不解析或执行文档中的脚本、宏、公式与外链。所有重建失败都显式返回，
// 不静默降级成其它扩展名。

use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::domain::document::MAX_DOCUMENT_CHARS;
use crate::domain::document_import::{DocFormat, ImportError, MAX_IMPORT_BYTES};

mod docx;
mod epub;
mod html;
mod markdown;
mod odt;
mod patch;
mod pdf;
mod plain;
mod pptx;
mod rtf;
mod text_encoding;
mod xlsx;
mod xml_patch;
mod zip_patch;

/// 文档格式别名（供结构化模型接口使用）。
pub type DocumentFormat = DocFormat;

/// 适配器实现版本。锚点格式变化时递增，便于排查旧任务/缓存问题。
pub const ADAPTER_VERSION: u32 = 2;

/// 结构保留等级。序列化字符串必须与 `as_str()` 及前端 `StructurePreservation`
/// 联合类型一致（`structure_preserved` / `partial` / `text_only`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StructurePreservation {
    /// 保留原文档结构、样式与资源，译文长度变化可能引起自然换行/分页。
    #[serde(rename = "structure_preserved")]
    Full,
    /// 保留页面与主要结构，但局部文本可能出现缩放/换行等版式变化。
    #[serde(rename = "partial")]
    Partial,
    /// 仅提取文本，导出为纯文本，不保留原版式。
    #[serde(rename = "text_only")]
    TextOnly,
}

impl StructurePreservation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "structure_preserved",
            Self::Partial => "partial",
            Self::TextOnly => "text_only",
        }
    }
}

/// 文本单元在原文中的语义角色（仅用于展示与测试断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextRole {
    Body,
    Heading,
    ListItem,
    Quote,
    TableCell,
    Link,
    Header,
    Footer,
    Caption,
    Shape,
    SheetString,
    MarkdownText,
    Generic,
    /// HTML/EPUB 等标记语言的可见提示属性文字（alt/title/placeholder/aria-label）。
    Attribute,
}

/// 原始文本片段在源文档/容器条目中的字节范围。
///
/// `raw` 保存提取时的原始字节内容（可能含 XML/HTML 实体或 Markdown 转义），
/// 重建前会与源字节逐字比对，发现锚点漂移即拒绝导出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSpan {
    pub start: usize,
    pub end: usize,
    pub raw: String,
}

/// 文本单元的稳定锚点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextAnchor {
    /// 单个文件或容器条目内的一个或多个原始文本片段。
    /// 重建时译文写入第一个片段，其余片段清空（用于聚合同一段落内的多个 run）。
    TextSpans { part: String, spans: Vec<RawSpan> },
    /// 同一文本在文档中存在的多份等价副本（如 OOXML `mc:AlternateContent`
    /// 的 Choice 与 Fallback 分支中的文本框）。每一组 spans 是一个副本；
    /// 重建时把同一份译文写回每一组的首个片段，其余片段清空，保证双分支一致。
    MultiSpans {
        part: String,
        groups: Vec<Vec<RawSpan>>,
    },
    /// PDF 文本对象锚点（由 PDF 适配器解释）。同一行的多个文本显示
    /// 操作聚合成一个单元：译文写入第一个操作，其余操作清空。
    Pdf {
        page: usize,
        ops: Vec<PdfTextOpAnchor>,
    },
}

/// PDF 内容流中一个文本显示操作及其解码原文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfTextOpAnchor {
    pub object_index: usize,
    pub decoded_full: String,
}

/// 一个可翻译文本单元。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextUnit {
    pub id: String,
    pub order: usize,
    pub role: TextRole,
    pub part: String,
    pub source_text: String,
    /// 首尾空白（翻译服务会 trim，写回时保留原文空白）。
    pub leading_ws: String,
    pub trailing_ws: String,
    pub anchor: TextAnchor,
}

impl TextUnit {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<String>,
        order: usize,
        role: TextRole,
        part: impl Into<String>,
        source_text: String,
        leading_ws: String,
        trailing_ws: String,
        anchor: TextAnchor,
    ) -> Self {
        Self {
            id: id.into(),
            order,
            role,
            part: part.into(),
            source_text,
            leading_ws,
            trailing_ws,
            anchor,
        }
    }
}

/// 译文写回时单个单元的结果状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitResultStatus {
    Done,
    Failed,
    Retained,
}

/// 单个文本单元的翻译结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitResult {
    pub unit_id: String,
    pub source_text: String,
    pub translated_text: Option<String>,
    pub status: UnitResultStatus,
}

impl UnitResult {
    pub fn done(unit: &TextUnit, translated: impl Into<String>) -> Self {
        Self {
            unit_id: unit.id.clone(),
            source_text: unit.source_text.clone(),
            translated_text: Some(translated.into()),
            status: UnitResultStatus::Done,
        }
    }

    pub fn retained(unit: &TextUnit, status: UnitResultStatus) -> Self {
        Self {
            unit_id: unit.id.clone(),
            source_text: unit.source_text.clone(),
            translated_text: None,
            status,
        }
    }
}

/// 面向用户的警告项。`code` 稳定，`message` 可直接展示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentWarning {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
}

impl DocumentWarning {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            part: None,
        }
    }

    pub fn with_part(mut self, part: impl Into<String>) -> Self {
        self.part = Some(part.into());
        self
    }
}

/// 容器包内部件摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackagePartSummary {
    pub path: String,
    pub size: u64,
    pub role: String,
}

/// 格式能力与界面文案数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormatCapabilities {
    pub adapter_id: String,
    pub adapter_version: u32,
    pub structure_preservation: StructurePreservation,
    pub supports_same_format_export: bool,
    /// 译文长度变化是否可能引起换行/分页变化。
    pub may_reflow: bool,
    pub export_extension: String,
    pub mime_type: String,
    /// PDF 等分页格式的页数。
    #[serde(default)]
    pub page_count: Option<usize>,
    /// 直接支持的部件/元素类别（简短中文标签）。
    pub supported_parts: Vec<String>,
    /// 已保留但不翻译的部件/元素类别（简短中文标签）。
    pub skipped_parts: Vec<String>,
    /// 对当前文档的补充提示（例如扫描件、加密、部分保留）。
    pub notes: Vec<String>,
}

/// 适配器分析结果。
#[derive(Debug, Clone)]
pub struct AdapterAnalysis {
    pub capabilities: FormatCapabilities,
    pub parts: Vec<PackagePartSummary>,
    pub warnings: Vec<DocumentWarning>,
    pub units: Vec<TextUnit>,
}

/// 结构保留文档清单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentManifest {
    pub format: String,
    pub source_name: String,
    pub source_size: u64,
    pub source_sha256: String,
    pub adapter_id: String,
    pub adapter_version: u32,
    pub capabilities: FormatCapabilities,
    pub export_extension: String,
    pub mime_type: String,
    pub parts: Vec<PackagePartSummary>,
    pub warnings: Vec<DocumentWarning>,
}

/// 导出统计。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportStats {
    pub total_units: usize,
    pub translated_units: usize,
    pub retained_units: usize,
    pub failed_units: usize,
    pub bytes: u64,
}

/// 二进制导出产物。扩展名与 MIME 由适配器决定，调用方不得自行猜测。
#[derive(Debug, Clone)]
pub struct ExportArtifact {
    pub extension: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
    pub structure_preservation: StructurePreservation,
    pub warnings: Vec<DocumentWarning>,
    pub stats: ExportStats,
}

/// 适配器错误。所有失败原因都可直接转成面向用户的提示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterError {
    UnsupportedFormat(String),
    TooLarge { bytes: u64 },
    ArchiveLimitExceeded,
    MalformedArchive(String),
    EncryptedDocument,
    ScannedDocument,
    NoTextLayer,
    ParseFailed(String),
    InvalidAnchor(String),
    ExportFailed(String),
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedFormat(ext) => write!(
                f,
                "不支持 .{} 格式。请选择 Word、PDF、PPT、Excel、TXT、Markdown、HTML 或 EPUB 等文档",
                ext
            ),
            Self::TooLarge { bytes } => write!(
                f,
                "文件过大（约 {} MB），单个文件不能超过 {} MB",
                (bytes + 512 * 1024) / (1024 * 1024),
                MAX_IMPORT_BYTES / (1024 * 1024)
            ),
            Self::ArchiveLimitExceeded => write!(
                f,
                "文档内部包含的内容过多，已超出安全处理上限，请拆分后重试"
            ),
            Self::MalformedArchive(msg) => {
                write!(f, "文档已损坏或不是有效的文档文件（{}）", msg)
            }
            Self::EncryptedDocument => {
                write!(f, "文档已加密或设有打开密码，请先解除密码保护后再导入")
            }
            Self::ScannedDocument => write!(
                f,
                "这是扫描版 PDF，没有可直接翻译的文字；暂不支持识别图片中的文字"
            ),
            Self::NoTextLayer => write!(f, "文档中没有可翻译的文字内容"),
            Self::ParseFailed(msg) => write!(f, "无法读取文档内容：{}", msg),
            Self::InvalidAnchor(_) => {
                write!(
                    f,
                    "文档内部结构在导入后发生变化，无法按原格式导出；请重新导入原文件"
                )
            }
            Self::ExportFailed(msg) => write!(f, "生成导出文件失败：{}", msg),
        }
    }
}

impl From<ImportError> for AdapterError {
    fn from(e: ImportError) -> Self {
        match e {
            ImportError::UnsupportedFormat { ext } => Self::UnsupportedFormat(ext),
            ImportError::TooLarge { bytes } => Self::TooLarge { bytes },
            ImportError::ArchiveLimitExceeded => Self::ArchiveLimitExceeded,
            ImportError::MalformedArchive(msg) => Self::MalformedArchive(msg),
            ImportError::NoTextLayer => Self::NoTextLayer,
            ImportError::ParseFailed(msg) => Self::ParseFailed(msg),
            ImportError::Segment(e) => Self::ParseFailed(e.to_string()),
        }
    }
}

/// 纯文本 PDF 导入路径（`document_import::extract_pdf_text`）在调用
/// `pdf-extract` 前复用同一套对象图内存预算预检，防止低内存下解析大对象
/// PDF 触发分配失败 abort。返回面向用户的纯错误文案（不带重复前缀）。
pub(crate) fn check_pdf_import_memory_budget(source: &[u8]) -> Result<(), String> {
    match pdf::check_pdf_memory_budget(source) {
        Ok(()) => Ok(()),
        Err(AdapterError::ParseFailed(msg)) => Err(msg),
        Err(other) => Err(other.to_string()),
    }
}

/// 格式适配器接口。
pub trait DocumentAdapter: Send + Sync {
    fn format(&self) -> DocFormat;
    fn analyze(&self, source: &[u8], file_name: &str) -> Result<AdapterAnalysis, AdapterError>;

    /// 重建同格式文档。`translations` 与 `analysis.units` 一一对应，空值表示保留原文。
    fn rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        units: &[TextUnit],
        translations: &[Option<String>],
    ) -> Result<ExportArtifact, AdapterError>;

    /// 重建后校验未修改部件与可解析性。
    fn validate_rebuild(
        &self,
        source: &[u8],
        manifest: &DocumentManifest,
        rebuilt: &[u8],
    ) -> Result<(), AdapterError>;

    /// 导出扩展名是否与源格式一致（PDF/RTF 等由适配器覆写）。
    fn export_extension(&self, source_name: &str) -> Option<String> {
        let ext = extension_of(source_name);
        if ext.is_empty() {
            None
        } else {
            Some(ext)
        }
    }
}

/// 已加载源文档的结构化视图（进程内存持有，不落盘）。
#[derive(Debug, Clone)]
pub struct StructuredDocument {
    pub manifest: DocumentManifest,
    pub units: Vec<TextUnit>,
    source: Arc<[u8]>,
}

impl StructuredDocument {
    /// 分析文档并生成结构化清单。格式由扩展名决定，PDF 等格式在此完成扫描/加密探测。
    pub fn analyze(bytes: &[u8], file_name: &str) -> Result<Self, AdapterError> {
        let (manifest, units) = Self::analyze_parts(bytes, file_name)?;
        Ok(Self {
            manifest,
            units,
            source: Arc::from(bytes),
        })
    }

    /// 与 [`analyze`] 相同，但直接持有调用方读入的源字节，避免为大文件再复制一份。
    pub fn analyze_owned(bytes: Vec<u8>, file_name: &str) -> Result<Self, AdapterError> {
        let (manifest, units) = {
            let slice: &[u8] = &bytes;
            Self::analyze_parts(slice, file_name)?
        };
        Ok(Self {
            manifest,
            units,
            source: Arc::from(bytes),
        })
    }

    fn analyze_parts(
        bytes: &[u8],
        file_name: &str,
    ) -> Result<(DocumentManifest, Vec<TextUnit>), AdapterError> {
        if bytes.len() as u64 > MAX_IMPORT_BYTES {
            return Err(AdapterError::TooLarge {
                bytes: bytes.len() as u64,
            });
        }
        let ext = extension_of(file_name);
        let format = DocFormat::from_extension(&ext).ok_or_else(|| {
            AdapterError::UnsupportedFormat(if ext.is_empty() {
                "(无扩展名)".to_string()
            } else {
                ext.clone()
            })
        })?;
        let adapter =
            adapter_for(format).ok_or_else(|| AdapterError::UnsupportedFormat(ext.clone()))?;
        let mut analysis = adapter.analyze(bytes, file_name)?;

        if analysis.units.is_empty() {
            return Err(AdapterError::NoTextLayer);
        }
        if analysis.units.len() > crate::domain::document::MAX_SEGMENTS {
            return Err(AdapterError::ParseFailed(format!(
                "可翻译文本块过多（{} 个，上限 {}），请拆分文档后重试",
                analysis.units.len(),
                crate::domain::document::MAX_SEGMENTS
            )));
        }
        let total_chars: usize = analysis
            .units
            .iter()
            .map(|u| u.source_text.chars().count())
            .sum();
        if total_chars > MAX_DOCUMENT_CHARS {
            return Err(AdapterError::ParseFailed(format!(
                "文档文本过长（{} 字符，上限 {}）",
                total_chars, MAX_DOCUMENT_CHARS
            )));
        }

        // 规范化单元 id/order，并校验唯一性与非空原文。
        let mut seen = HashSet::with_capacity(analysis.units.len());
        for (i, unit) in analysis.units.iter_mut().enumerate() {
            unit.order = i;
            if unit.source_text.trim().is_empty() {
                return Err(AdapterError::ParseFailed(
                    "适配器返回了空文本单元".to_string(),
                ));
            }
            if !seen.insert(unit.id.clone()) {
                return Err(AdapterError::ParseFailed(format!(
                    "适配器生成了重复的文本单元 id：{}",
                    unit.id
                )));
            }
        }

        let export_ext = adapter
            .export_extension(file_name)
            .or_else(|| Some(analysis.capabilities.export_extension.clone()))
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "txt".to_string());
        let supports_same = analysis.capabilities.supports_same_format_export;
        analysis.capabilities.export_extension = export_ext.clone();
        let mime = analysis.capabilities.mime_type.clone();
        let source_name = std::path::Path::new(file_name)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let sha256 = hex_sha256(bytes);
        let manifest = DocumentManifest {
            format: format_key(format).to_string(),
            source_name,
            source_size: bytes.len() as u64,
            source_sha256: sha256,
            adapter_id: analysis.capabilities.adapter_id.clone(),
            adapter_version: analysis.capabilities.adapter_version,
            capabilities: analysis.capabilities,
            export_extension: export_ext,
            mime_type: mime,
            parts: analysis.parts,
            warnings: analysis.warnings,
        };
        let _ = supports_same;
        Ok((manifest, analysis.units))
    }

    pub fn source_bytes(&self) -> &[u8] {
        &self.source
    }

    /// 把源文本单元的子集转换为纯文本（用于旧版预览/文本回退）。
    pub fn plain_text_units(&self) -> Vec<String> {
        self.units.iter().map(|u| u.source_text.clone()).collect()
    }

    /// 用于现有文本导出预览的拼接文本。
    pub fn render_plain_export(&self, results: &[UnitResult]) -> String {
        let mut out = String::new();
        for (i, unit) in self.units.iter().enumerate() {
            if i > 0 {
                out.push_str("\n\n");
            }
            match results.get(i).and_then(|r| r.translated_text.as_deref()) {
                Some(t)
                    if results
                        .get(i)
                        .map(|r| r.status == UnitResultStatus::Done)
                        .unwrap_or(false) =>
                {
                    out.push_str(t)
                }
                _ => {
                    if results
                        .get(i)
                        .map(|r| r.status != UnitResultStatus::Done)
                        .unwrap_or(true)
                    {
                        out.push_str("<!-- 未翻译 -->\n");
                    }
                    out.push_str(&unit.source_text);
                }
            }
        }
        out
    }

    /// 重建文档并完成自校验。
    pub fn rebuild(&self, results: &[UnitResult]) -> Result<ExportArtifact, AdapterError> {
        if results.len() != self.units.len() {
            return Err(AdapterError::InvalidAnchor(format!(
                "结果数量不匹配（期望 {}，实际 {}）",
                self.units.len(),
                results.len()
            )));
        }
        let adapter = adapter_for(
            DocFormat::from_extension(&self.manifest.format)
                .or_else(|| DocFormat::from_extension(&self.manifest.export_extension))
                .ok_or_else(|| AdapterError::UnsupportedFormat(self.manifest.format.clone()))?,
        )
        .ok_or_else(|| AdapterError::UnsupportedFormat(self.manifest.format.clone()))?;

        let mut translations: Vec<Option<String>> = Vec::with_capacity(self.units.len());
        let mut translated_count = 0usize;
        let mut retained_count = 0usize;
        let mut failed_count = 0usize;

        for (unit, result) in self.units.iter().zip(results.iter()) {
            if result.unit_id != unit.id || result.source_text != unit.source_text {
                return Err(AdapterError::InvalidAnchor(format!(
                    "单元 {} 的结果与源文本不匹配",
                    unit.id
                )));
            }
            let done = result.status == UnitResultStatus::Done;
            if !done {
                if result.status == UnitResultStatus::Failed {
                    failed_count += 1;
                } else {
                    retained_count += 1;
                }
                translations.push(None);
                continue;
            }
            match result.translated_text.as_deref() {
                Some(t) if !t.trim().is_empty() => {
                    translated_count += 1;
                    translations.push(Some(t.to_string()));
                }
                _ => {
                    // 空译文不覆盖原文，避免把段落清空。
                    retained_count += 1;
                    translations.push(None);
                }
            }
        }

        let mut artifact =
            adapter.rebuild(&self.source, &self.manifest, &self.units, &translations)?;
        adapter.validate_rebuild(&self.source, &self.manifest, &artifact.bytes)?;

        if retained_count + failed_count > 0 {
            artifact.warnings.push(DocumentWarning::new(
                "untranslated_retained",
                format!(
                    "有 {} 处内容未翻译，导出文件中已保留原文",
                    retained_count + failed_count
                ),
            ));
        }
        artifact.extension = self.manifest.export_extension.clone();
        artifact.mime_type = self.manifest.mime_type.clone();
        artifact.structure_preservation = self.manifest.capabilities.structure_preservation;
        artifact.stats = ExportStats {
            total_units: self.units.len(),
            translated_units: translated_count,
            retained_units: retained_count,
            failed_units: failed_count,
            bytes: artifact.bytes.len() as u64,
        };
        Ok(artifact)
    }
}

fn adapter_for(format: DocFormat) -> Option<&'static dyn DocumentAdapter> {
    Some(match format {
        DocFormat::PlainText => &plain::PLAIN_ADAPTER,
        DocFormat::Rtf => &rtf::RTF_ADAPTER,
        DocFormat::Markdown => &markdown::MARKDOWN_ADAPTER,
        DocFormat::Html => &html::HTML_ADAPTER,
        DocFormat::Docx => &docx::DOCX_ADAPTER,
        DocFormat::Odt => &odt::ODT_ADAPTER,
        DocFormat::Pptx => &pptx::PPTX_ADAPTER,
        DocFormat::Xlsx => &xlsx::XLSX_ADAPTER,
        DocFormat::Epub => &epub::EPUB_ADAPTER,
        DocFormat::Pdf => &pdf::PDF_ADAPTER,
    })
}

pub fn extension_of(file_name: &str) -> String {
    std::path::Path::new(file_name)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn format_key(format: DocFormat) -> &'static str {
    match format {
        DocFormat::PlainText => "txt",
        DocFormat::Markdown => "md",
        DocFormat::Docx => "docx",
        DocFormat::Pdf => "pdf",
        DocFormat::Html => "html",
        DocFormat::Epub => "epub",
        DocFormat::Odt => "odt",
        DocFormat::Rtf => "rtf",
        DocFormat::Pptx => "pptx",
        DocFormat::Xlsx => "xlsx",
    }
}

/// 按格式能力生成基础能力描述。
pub(crate) fn base_capabilities(
    adapter_id: &str,
    format: DocFormat,
    structure_preservation: StructurePreservation,
    supports_same_format_export: bool,
    may_reflow: bool,
    export_extension: &str,
    mime_type: &str,
) -> FormatCapabilities {
    let (supported, skipped) = format_parts(format);
    FormatCapabilities {
        adapter_id: adapter_id.to_string(),
        adapter_version: ADAPTER_VERSION,
        structure_preservation,
        supports_same_format_export,
        may_reflow,
        export_extension: export_extension.to_string(),
        mime_type: mime_type.to_string(),
        page_count: None,
        supported_parts: supported.iter().map(|s| s.to_string()).collect(),
        skipped_parts: skipped.iter().map(|s| s.to_string()).collect(),
        notes: Vec::new(),
    }
}

fn format_parts(format: DocFormat) -> (&'static [&'static str], &'static [&'static str]) {
    match format {
        DocFormat::PlainText => (&["纯文本段落"], &[]),
        DocFormat::Markdown => (
            &["标题", "段落", "列表", "引用", "表格", "链接文字"],
            &[
                "代码块",
                "行内代码",
                "图片",
                "URL",
                "Frontmatter",
                "HTML 块",
            ],
        ),
        DocFormat::Html => (
            &[
                "可见正文文本节点",
                "标题/段落/列表/表格/链接文字",
                "图片替代文字（alt）",
                "提示与无障碍标签（title/aria-label）",
                "输入占位提示（placeholder）",
            ],
            &[
                "标签标记、链接地址与样式属性",
                "脚本与样式",
                "代码块",
                "隐藏元素",
                "SVG/Math",
                "表单控件取值",
            ],
        ),
        DocFormat::Docx => (
            &[
                "正文段落",
                "表格",
                "列表",
                "超链接文字",
                "页眉页脚",
                "脚注与尾注",
                "批注与批注回复",
                "文本框文字",
            ],
            &[
                "域代码与页码/序号域结果",
                "修订删除/移出内容",
                "内容控件占位提示",
                "纯图形/嵌入对象（非文本框）",
                "样式与图片",
            ],
        ),
        DocFormat::Odt => (
            &[
                "正文段落与标题",
                "表格",
                "列表",
                "链接文字",
                "页眉页脚",
                "脚注与尾注正文",
                "批注正文",
                "修订插入文字",
            ],
            &[
                "修订删除的历史原文与修订元数据",
                "脚注/尾注编号与批注作者日期",
                "文本框与嵌入对象",
                "样式与图片",
            ],
        ),
        DocFormat::Pptx => (
            &[
                "幻灯片形状文本",
                "表格文本",
                "演讲者备注",
                "母版/版式非占位固定文字",
                "传统与现代批注及回复",
                "SmartArt 文字",
                "图表文字（标题/系列/分类）",
            ],
            &[
                "母版占位提示文字与主题",
                "页码/日期等域文本",
                "几何与动画",
                "图片与媒体",
                "图表内嵌数据表与数值",
            ],
        ),
        DocFormat::Xlsx => (
            &[
                "共享字符串",
                "单元格内联字符串",
                "批注与线程批注正文",
                "图表文字（标题/系列/分类）",
                "绘图文本框与形状文字",
            ],
            &[
                "公式与数值",
                "日期与布尔值",
                "合并单元格",
                "条件格式",
                "图表内嵌公式引用与数值缓存",
                "批注作者与人员信息",
                "链接单元格的形状",
                "数据验证",
                "外部链接",
                "样式与关系",
            ],
        ),
        DocFormat::Epub => (
            &[
                "Spine XHTML 正文文本",
                "图片替代文字（alt）与提示文字（title/aria-label）",
            ],
            &[
                "OPF/NCX/Nav",
                "CSS",
                "字体",
                "图片",
                "音视频",
                "脚本",
                "链接地址与样式属性",
            ],
        ),
        DocFormat::Pdf => (
            &["数字原生文本对象（页面、图形与资源保留）"],
            &["扫描图像", "注释与链接", "书签", "表单", "矢量图形"],
        ),
        DocFormat::Rtf => (
            &[
                "正文段落与行内文字",
                "表格单元格文字",
                "页眉与页脚文字",
                "超链接与域的显示文字",
            ],
            &[
                "字体表/颜色表/样式表",
                "图片与嵌入对象",
                "域代码指令",
                "批注与书签",
                "列表自动编号",
                "文档信息与自定义属性",
            ],
        ),
    }
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

/// 汇总一组警告（按 code+message 去重，保持插入顺序）。
pub(crate) fn dedup_warnings(items: Vec<DocumentWarning>) -> Vec<DocumentWarning> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for w in items {
        let key = (w.code.clone(), w.message.clone(), w.part.clone());
        if seen.insert(key) {
            out.push(w);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::StructuredDocument;
    use crate::domain::document::MAX_SEGMENTS;

    #[test]
    fn structure_preservation_wire_strings_match_as_str_and_frontend_contract() {
        use super::StructurePreservation;
        for (value, wire) in [
            (StructurePreservation::Full, "structure_preserved"),
            (StructurePreservation::Partial, "partial"),
            (StructurePreservation::TextOnly, "text_only"),
        ] {
            assert_eq!(value.as_str(), wire);
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                serde_json::json!(wire)
            );
            let back: StructurePreservation =
                serde_json::from_value(serde_json::json!(wire)).unwrap();
            assert_eq!(back, value);
        }
    }

    #[test]
    fn analyze_accepts_units_above_legacy_20k_and_rejects_above_cap() {
        let legacy_over = "段落内容\n\n".repeat(25_000);
        let doc = StructuredDocument::analyze(legacy_over.as_bytes(), "long.txt")
            .expect("25,000 单元应可直接分析，不再要求手工拆分");
        assert_eq!(doc.units.len(), 25_000);

        let mut text = String::with_capacity((MAX_SEGMENTS + 1) * 3);
        for _ in 0..=MAX_SEGMENTS {
            text.push_str("x\n\n");
        }
        let err = StructuredDocument::analyze(text.as_bytes(), "many.txt").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("可翻译文本块过多"));
        assert!(message.contains("拆分文档后重试"));
    }
}
