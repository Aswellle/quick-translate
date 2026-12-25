// PDF 适配器（纯 Rust 保守路径，不捆绑 PDFium 动态库）。
//
// 按同一基线分组数字原生 PDF 页面内容流中的文本显示操作（Tj / TJ / ' / "），
// 保留页面尺寸、旋转、资源、图片、矢量图形、注释与书签等对象。文本优先按
// 原字体的 ToUnicode / 嵌入式 CMap 流 / 预定义 Unicode 或旧式 CJK CMap /
// 嵌入 TrueType/OpenType 字体 cmap 反查 / WinAnsi / MacRoman / ASCII 编码安全
// 写回；原字体无法表示译文时改用 PDF 标准替代字体（Helvetica，或非嵌入中文
// CID 字体；竖排原字体使用对应 `-V` 竖排 CMap 与 `/DW2`、`/W2`），可能带来
// 字体样式与文字宽度变化，并在导出警告中明确提示。
// 扫描版 PDF 会在分析阶段被识别并拒绝，不伪造布局转换；OCR/图像清理不在
// 默认流程内。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::panic::{catch_unwind, AssertUnwindSafe};

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use crate::domain::document_import::DocFormat;

use super::patch::{single_line, split_ws, unit_id};
use super::{
    base_capabilities, dedup_warnings, AdapterAnalysis, AdapterError, DocumentAdapter,
    DocumentManifest, DocumentWarning, ExportArtifact, PackagePartSummary, PdfTextOpAnchor,
    StructurePreservation, TextAnchor, TextRole, TextUnit,
};

pub(crate) static PDF_ADAPTER: PdfAdapter = PdfAdapter;

pub(crate) struct PdfAdapter;

#[derive(Debug, Clone)]
enum FontCodec {
    ToUnicode {
        code_len: usize,
        decode: HashMap<u32, String>,
        encode: HashMap<char, u32>,
    },
    /// Type0 预定义 Unicode CMap（Uni*-UCS2-H / Uni*-UTF16-H 及对应的 -V
    /// 竖排 CMap）按 UTF-16BE 直接映射 Unicode；用来读写标准替代字体的文本。
    Utf16Be,
    /// 旧式 CJK 编码 CMap（GBK/GB18030/Big5/Shift_JIS/EUC-JP/EUC-KR 及其竖排
    /// 变体）；用于解码/重编码内容流文本字节。
    Legacy(&'static encoding_rs::Encoding),
    WinAnsi,
    MacRoman,
    Ascii,
    Unsupported,
}

impl FontCodec {
    fn decode(&self, bytes: &[u8]) -> Option<String> {
        match self {
            Self::ToUnicode {
                code_len, decode, ..
            } => {
                if *code_len == 0 || !bytes.len().is_multiple_of(*code_len) {
                    return None;
                }
                let mut out = String::new();
                for chunk in bytes.chunks(*code_len) {
                    let mut code = 0u32;
                    for b in chunk {
                        code = (code << 8) | u32::from(*b);
                    }
                    out.push_str(decode.get(&code)?);
                }
                Some(out)
            }
            Self::Utf16Be => {
                if !bytes.len().is_multiple_of(2) {
                    return None;
                }
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|chunk| u16::from_be_bytes(*chunk))
                    .collect();
                String::from_utf16(&units).ok()
            }
            Self::Legacy(encoding) => {
                let (text, _, had_errors) = encoding.decode(bytes);
                if had_errors {
                    return None;
                }
                Some(text.into_owned())
            }
            Self::WinAnsi => {
                let (text, _, had_errors) = encoding_rs::WINDOWS_1252.decode(bytes);
                if had_errors {
                    return None;
                }
                Some(text.into_owned())
            }
            Self::MacRoman => {
                let (text, _, had_errors) = encoding_rs::MACINTOSH.decode(bytes);
                if had_errors {
                    return None;
                }
                Some(text.into_owned())
            }
            Self::Ascii => {
                if bytes.iter().all(|b| *b < 0x80) {
                    Some(bytes.iter().map(|b| *b as char).collect())
                } else {
                    None
                }
            }
            Self::Unsupported => None,
        }
    }

    fn encode(&self, text: &str) -> Option<Vec<u8>> {
        match self {
            Self::ToUnicode {
                code_len, encode, ..
            } => {
                if *code_len == 0 || *code_len > 4 {
                    return None;
                }
                let mut out = Vec::with_capacity(text.len() * *code_len);
                for ch in text.chars() {
                    let code = *encode.get(&ch)?;
                    for shift in (0..*code_len).rev() {
                        out.push(((code >> (shift * 8)) & 0xFF) as u8);
                    }
                }
                Some(out)
            }
            Self::Utf16Be => {
                let mut out = Vec::with_capacity(text.len() * 2);
                for unit in text.encode_utf16() {
                    out.extend_from_slice(&unit.to_be_bytes());
                }
                Some(out)
            }
            Self::Legacy(encoding) => {
                let (bytes, _, had_unmappable) = encoding.encode(text);
                if had_unmappable {
                    None
                } else {
                    Some(bytes.into_owned())
                }
            }
            Self::WinAnsi => {
                let (bytes, _, had_unmappable) = encoding_rs::WINDOWS_1252.encode(text);
                if had_unmappable {
                    None
                } else {
                    Some(bytes.into_owned())
                }
            }
            Self::MacRoman => {
                let (bytes, _, had_unmappable) = encoding_rs::MACINTOSH.encode(text);
                if had_unmappable {
                    None
                } else {
                    Some(bytes.into_owned())
                }
            }
            Self::Ascii => {
                if text.is_ascii() {
                    Some(text.as_bytes().to_vec())
                } else {
                    None
                }
            }
            Self::Unsupported => None,
        }
    }
}

/// 加密 PDF 的 `/Encrypt` 既可能是间接引用（lopdf `is_encrypted` 可识别），
/// 也可能直接内联在 trailer 中；两者都必须拒绝，不能误报为无页面。
fn pdf_is_encrypted(doc: &Document) -> bool {
    doc.is_encrypted() || doc.trailer.get(b"Encrypt").is_ok()
}

/// PDF 结构保留加载与分析的对象图内存安全预算。
///
/// 背景（2026-12-24 实测）：NIST SP 800-53r5 PDF 文件本身只有 6.07MB，ObjStm 解压后仅
/// 4.84MB，但 lopdf 把它展开成 58,432 个小 Dictionary 和 60,997 条索引后工作集暴涨到
/// ~165–173MB（BTreeMap/HashMap 小对象结构性放大约 35 倍）。当进程可用内存 / Job Object
/// commit 限额低于该峰值时，Rust 全局分配器分配失败直接 abort（Windows `0xC0000409`），
/// 来不及转成 `Result` 错误返回给前端。
///
/// 因此在调用 lopdf 之前：
/// 1. 预估对象图展开内存峰值（trailer `/Size`、ObjStm `/N`），与本进程真实可用内存/commit
///    余量对比；余量不足时直接返回明确 `ParseFailed`，绝不进入 lopdf 分配阶段。
/// 2. 对所有普通流（页面内容/Form/CMap/嵌入字体/CIDToGIDMap）采用有界解压
///    （`bounded_stream_bytes`），拦截小 PDF 夹带的 FlateDecode 解压炸弹。
const MAX_ESTIMATED_OBJECT_HEAP_BYTES: u64 = 384 * 1024 * 1024;
/// 预估峰值与剩余可用内存的安全比例：只允许占用当前增量可用余量的 70%
/// （headroom 已按当前进程私有 commit 扣除运行中开销，剩余 30% 留给后续分段与分析峰值）。
const MEMORY_BUDGET_SAFETY_NUM: u64 = 70;
const MEMORY_BUDGET_SAFETY_DEN: u64 = 100;

/// 内容流解压上限（单页）：64MB 纯文本算符足以覆盖大页面；超过则明确拒绝。
const MAX_PAGE_CONTENT_STREAM_BYTES: usize = 64 * 1024 * 1024;
/// 字体程序（FontFile2/3）解压上限：256MB。
const MAX_FONT_STREAM_BYTES: usize = 256 * 1024 * 1024;
/// ToUnicode / 嵌入 CMap 流解压上限：32MB。
const MAX_CMAP_STREAM_BYTES: usize = 32 * 1024 * 1024;
/// Form XObject 递归内容流解压上限：32MB。
const MAX_FORM_STREAM_BYTES: usize = 32 * 1024 * 1024;
/// CIDToGIDMap 流解压上限：最大 65536 个 u16 = 128KB，留余量给冗余字节（最多 1MB）。
const MAX_CID_TO_GID_STREAM_BYTES: usize = 1024 * 1024;

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_dict_int(dict: &[u8], key: &[u8]) -> Option<usize> {
    let idx = find_subslice(dict, key)?;
    let mut i = idx + key.len();
    while i < dict.len() && dict[i].is_ascii_whitespace() {
        i += 1;
    }
    let start = i;
    while i < dict.len() && dict[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return None;
    }
    std::str::from_utf8(&dict[start..i]).ok()?.parse().ok()
}

/// 从 trailer `/Size`（交叉引用对象号空间上界）与 ObjStm `/N` 声明值预估间接对象规模。
///
/// 只线性扫描原始字节，不做完整 PDF 解析，几 MB 文件耗时 <2ms、额外分配可忽略。
fn estimate_pdf_object_count(source: &[u8]) -> usize {
    let mut trailer_size = 0usize;
    let mut cursor = 0usize;
    while cursor + 5 < source.len() {
        let Some(rel) = find_subslice(&source[cursor..], b"/Size") else {
            break;
        };
        let mut i = cursor + rel + 5;
        while i < source.len() && source[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while i < source.len() && source[i].is_ascii_digit() {
            i += 1;
        }
        if i > start {
            if let Ok(n) = std::str::from_utf8(&source[start..i])
                .unwrap_or("")
                .parse::<usize>()
            {
                trailer_size = trailer_size.max(n);
            }
        }
        cursor = i.max(cursor + 5);
    }

    // ObjStm 累加 `/N`（应对非规范文件 trailer /Size 偏小的情况）
    let mut objstm_declared = 0usize;
    cursor = 0;
    while cursor + 8 < source.len() {
        let Some(rel) = find_subslice(&source[cursor..], b" obj") else {
            break;
        };
        let after_obj = cursor + rel + 4;
        let mut i = after_obj;
        while i < source.len() && source[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 2 >= source.len() || &source[i..i + 2] != b"<<" {
            cursor = after_obj;
            continue;
        }
        let dict_end_limit = (i + 16 * 1024).min(source.len());
        let mut depth = 0usize;
        let mut j = i;
        let mut dict_end = None;
        while j + 1 < dict_end_limit {
            if source[j] == b'<' && source[j + 1] == b'<' {
                depth += 1;
                j += 2;
                continue;
            }
            if source[j] == b'>' && source[j + 1] == b'>' {
                depth = depth.saturating_sub(1);
                j += 2;
                if depth == 0 {
                    dict_end = Some(j);
                    break;
                }
                continue;
            }
            j += 1;
        }
        let Some(de) = dict_end else {
            cursor = after_obj;
            continue;
        };
        let dict_slice = &source[i..de];
        let mut k = de;
        while k < source.len() && source[k].is_ascii_whitespace() {
            k += 1;
        }
        if k + 6 <= source.len() && &source[k..k + 6] == b"stream" {
            let length_val = parse_dict_int(dict_slice, b"/Length");
            if find_subslice(dict_slice, b"/ObjStm").is_some() {
                if let Some(n) = parse_dict_int(dict_slice, b"/N").filter(|v| *v > 0) {
                    objstm_declared = objstm_declared.saturating_add(n);
                }
            }
            if let Some(len) = length_val.filter(|v| *v > 0) {
                cursor = k.saturating_add(6).saturating_add(len);
                if cursor >= source.len() {
                    break;
                }
                continue;
            }
        }
        cursor = de;
    }
    trailer_size.max(objstm_declared)
}

/// 预估 lopdf 展开 PDF 对象图所需工作集（字节）：固定开销 + 对象数结构开销 + 源字节驻留。
///
/// 实测校准（Job Object PeakJobMemoryUsed 峰值私有 commit）：
/// - NIST：60,997 对象，完整分析增量 commit ≈ 175MB（不含进程基础开销）；
/// - local_pindou_appstore：2,123 对象，完整分析增量 commit ≈ 37MB。
///
/// 线性拟合公式：56MB 固定对象图/解码器骨架 + 对象数 × 1,900 字节。
/// NIST 估 ≈ 166MB、2,123 对象估 ≈ 60MB（对中小文件略保守，对 NIST 略保守，不会误杀正常内存下的文档）。
fn estimate_pdf_load_bytes(source: &[u8]) -> u64 {
    const FIXED_LOAD_OVERHEAD: u64 = 56 * 1024 * 1024;
    const BYTES_PER_OBJECT: u64 = 1_900;
    FIXED_LOAD_OVERHEAD.saturating_add(estimate_pdf_object_count(source) as u64 * BYTES_PER_OBJECT)
}

/// 当前进程可用于 PDF 加载的剩余内存余量（字节）。
///
/// Windows：取系统可用 commit（`GlobalMemoryStatusEx` 的 `ullAvailPageFile`）与当前进程所在
/// Job Object 的内存限额剩余（若受限，按当前私有 commit `PagefileUsage` 扣减）中的较小值。
/// 非 Windows：返回 None，仅用绝对上限 MAX_ESTIMATED_OBJECT_HEAP_BYTES 兜底。
#[cfg(windows)]
fn available_pdf_memory_headroom() -> Option<u64> {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct MemoryStatusEx {
        dwLength: u32,
        dwMemoryLoad: u32,
        ullTotalPhys: u64,
        ullAvailPhys: u64,
        ullTotalPageFile: u64,
        ullAvailPageFile: u64,
        ullTotalVirtual: u64,
        ullAvailVirtual: u64,
        ullAvailExtendedVirtual: u64,
    }
    #[repr(C)]
    #[allow(non_snake_case)]
    struct JobBasicLimit {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }
    #[repr(C)]
    struct IoCounters {
        counters: [u64; 6],
    }
    #[repr(C)]
    #[allow(non_snake_case)]
    struct JobExtendedLimit {
        basic: JobBasicLimit,
        io: IoCounters,
        ProcessMemoryLimit: usize,
        JobMemoryLimit: usize,
        PeakProcessMemoryUsed: usize,
        PeakJobMemoryUsed: usize,
    }
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool: usize,
        quota_paged_pool: usize,
        quota_peak_non_paged: usize,
        quota_non_paged: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32;
        fn QueryInformationJobObject(
            hjob: *mut core::ffi::c_void,
            info_class: i32,
            info: *mut core::ffi::c_void,
            info_len: u32,
            return_len: *mut u32,
        ) -> i32;
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let mut m = MemoryStatusEx {
        dwLength: std::mem::size_of::<MemoryStatusEx>() as u32,
        dwMemoryLoad: 0,
        ullTotalPhys: 0,
        ullAvailPhys: 0,
        ullTotalPageFile: 0,
        ullAvailPageFile: 0,
        ullTotalVirtual: 0,
        ullAvailVirtual: 0,
        ullAvailExtendedVirtual: 0,
    };
    let mut sys_avail_commit = None;
    if unsafe { GlobalMemoryStatusEx(&mut m) } != 0 && m.ullAvailPageFile > 0 {
        sys_avail_commit = Some(m.ullAvailPageFile);
    }

    let mut job_headroom = None;
    unsafe {
        let mut j = std::mem::zeroed::<JobExtendedLimit>();
        let size = std::mem::size_of::<JobExtendedLimit>() as u32;
        if QueryInformationJobObject(
            std::ptr::null_mut(),
            9,
            &mut j as *mut _ as *mut core::ffi::c_void,
            size,
            std::ptr::null_mut(),
        ) != 0
        {
            const LIMIT_PROCESS_MEMORY: u32 = 0x0100;
            const LIMIT_JOB_MEMORY: u32 = 0x0200;
            let pmc_limit = (j.basic.limit_flags & LIMIT_PROCESS_MEMORY != 0)
                .then_some(j.ProcessMemoryLimit as u64)
                .filter(|v| *v > 0);
            let job_limit = (j.basic.limit_flags & LIMIT_JOB_MEMORY != 0)
                .then_some(j.JobMemoryLimit as u64)
                .filter(|v| *v > 0);
            let effective_limit = match (pmc_limit, job_limit) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) | (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            if let Some(limit) = effective_limit {
                let mut pmc = std::mem::zeroed::<ProcessMemoryCounters>();
                pmc.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
                let mut used = 0u64;
                if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
                    used = pmc.pagefile_usage as u64;
                }
                job_headroom = Some(limit.saturating_sub(used));
            }
        }
    }

    match (sys_avail_commit, job_headroom) {
        (Some(sys), Some(job)) => Some(sys.min(job)),
        (Some(sys), None) => Some(sys),
        (None, job) => job,
    }
}

#[cfg(not(windows))]
fn available_pdf_memory_headroom() -> Option<u64> {
    None
}

pub(crate) fn check_pdf_memory_budget(source: &[u8]) -> Result<(), AdapterError> {
    check_pdf_memory_budget_with(source, available_pdf_memory_headroom(), None)
}

/// 可注入内存余量与预估峰值的纯函数核心，便于单元测试模拟任意低内存环境。
fn check_pdf_memory_budget_with(
    source: &[u8],
    headroom: Option<u64>,
    estimated_override: Option<u64>,
) -> Result<(), AdapterError> {
    let estimated = estimated_override.unwrap_or_else(|| estimate_pdf_load_bytes(source));
    let allowed_by_cap = MAX_ESTIMATED_OBJECT_HEAP_BYTES;
    let allowed_by_system =
        headroom.map(|h| h * MEMORY_BUDGET_SAFETY_NUM / MEMORY_BUDGET_SAFETY_DEN);
    let limit = match allowed_by_system {
        Some(sys_limit) => allowed_by_cap.min(sys_limit),
        None => allowed_by_cap,
    };
    if estimated > limit {
        let est_mb = estimated.div_ceil(1024 * 1024);
        let budget_mb = limit.div_ceil(1024 * 1024);
        return Err(AdapterError::ParseFailed(format!(
            "该 PDF 内部对象规模过大，解析预计需要约 {} MB 内存，超过当前安全可用预算（约 {} MB）；为避免内存耗尽导致程序崩溃已停止加载，请关闭其他占用内存的大型应用后重试，或将文档拆分后导入",
            est_mb, budget_mb
        )));
    }
    Ok(())
}

fn load_pdf(source: &[u8]) -> Result<Document, AdapterError> {
    if !source.starts_with(b"%PDF-") {
        return Err(AdapterError::MalformedArchive(
            "不是有效的 PDF 文件".to_string(),
        ));
    }
    check_pdf_memory_budget(source)?;
    // catch_unwind 只在 unwind 构建（debug / 测试）里能兜住第三方解析器对
    // 畸形输入的 panic；release 配置为 panic = "abort"，无法捕获。该路径在
    // release 下的防线是上面的内存预算预检与有界流解压（bounded_stream_bytes），
    // 以及 lopdf 自身返回的结构化错误。
    let loaded = catch_unwind(AssertUnwindSafe(|| Document::load_mem(source)));
    match loaded {
        Ok(Ok(doc)) => Ok(doc),
        Ok(Err(e)) => Err(AdapterError::MalformedArchive(format!(
            "PDF 解析失败：{}",
            e
        ))),
        Err(_) => Err(AdapterError::MalformedArchive(
            "PDF 结构损坏，解析中断".to_string(),
        )),
    }
}

fn dict_is_signature(dict: &Dictionary) -> bool {
    let is_type_sig = matches!(
        dict.get(b"Type"),
        Ok(Object::Name(name)) if name.as_slice() == b"Sig"
    );
    let is_field_sig = matches!(
        dict.get(b"FT"),
        Ok(Object::Name(name)) if name.as_slice() == b"Sig"
    );
    is_type_sig || is_field_sig || (dict.get(b"ByteRange").is_ok() && dict.get(b"Contents").is_ok())
}

/// 分析 preflight：检测常见数字签名对象或 AcroForm 签名标志。
/// 修改任何已签名 PDF 都会使签名失效，必须在导出前明确提示。
fn pdf_has_signature(doc: &Document) -> bool {
    if let Ok(catalog) = doc.catalog() {
        if let Ok(acro) = catalog.get(b"AcroForm") {
            let form = match doc.dereference(acro) {
                Ok((_, Object::Dictionary(form))) => Some(form),
                _ => match acro {
                    Object::Dictionary(form) => Some(form),
                    _ => None,
                },
            };
            if let Some(form) = form {
                let flags = form
                    .get(b"SigFlags")
                    .ok()
                    .and_then(|obj| match obj {
                        Object::Reference(id) => doc.get_object(*id).ok(),
                        other => Some(other),
                    })
                    .and_then(|obj| match obj {
                        Object::Integer(v) => Some(*v),
                        _ => None,
                    });
                if flags.unwrap_or(0) != 0 {
                    return true;
                }
            }
        }
    }
    doc.objects.values().any(|obj| match obj {
        Object::Dictionary(dict) => dict_is_signature(dict),
        _ => false,
    })
}

fn deref_object<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    match obj {
        Object::Reference(id) => doc.get_object(*id).unwrap_or(obj),
        other => other,
    }
}

fn deref_stream<'a>(doc: &'a Document, obj: &'a Object) -> Option<&'a Stream> {
    match deref_object(doc, obj) {
        Object::Stream(stream) => Some(stream),
        _ => None,
    }
}

fn xmp_pdfaid_value(xmp: &str, field: &str) -> Option<String> {
    let needle = format!("pdfaid:{field}");
    let mut search = 0usize;
    while let Some(rel) = xmp[search..].find(&needle) {
        let after_key = search + rel + needle.len();
        let rest = xmp[after_key..].trim_start();
        let value = if let Some(after_eq) = rest.strip_prefix('=') {
            let after_eq = after_eq.trim_start();
            match after_eq.chars().next() {
                Some(q @ ('"' | '\'')) => after_eq[q.len_utf8()..].split(q).next(),
                Some(_) => after_eq
                    .split(|c: char| c.is_whitespace() || matches!(c, '/' | '>' | '<'))
                    .next(),
                None => None,
            }
        } else if let Some(after_gt) = rest.strip_prefix('>') {
            after_gt.split('<').next()
        } else {
            None
        };
        if let Some(raw) = value {
            let cleaned = raw.trim();
            if !cleaned.is_empty()
                && cleaned.len() <= 8
                && cleaned.chars().all(|c| c.is_ascii_alphanumeric())
            {
                return Some(cleaned.to_string());
            }
        }
        search = after_key;
    }
    None
}

/// 检测 PDF/A 归档声明：XMP `pdfaid:part`/`conformance` 或 Catalog
/// `OutputIntents` 中的 `GTS_PDFA1` 输出意图。返回用于警告文案的描述片段。
fn pdf_archive_descriptor(doc: &Document) -> Option<String> {
    let catalog = doc.catalog().ok()?;
    let mut part: Option<String> = None;
    let mut conformance: Option<String> = None;
    if let Ok(meta) = catalog.get(b"Metadata") {
        if let Some(stream) = deref_stream(doc, meta) {
            if let Some(xmp) = stream_text_lossy(stream) {
                part = xmp_pdfaid_value(&xmp, "part")
                    .filter(|value| matches!(value.as_str(), "1" | "2" | "3" | "4"));
                conformance = xmp_pdfaid_value(&xmp, "conformance")
                    .filter(|value| matches!(value.as_str(), "A" | "B" | "U"));
            }
        }
    }
    let has_output_intent = catalog
        .get(b"OutputIntents")
        .ok()
        .map(|obj| deref_object(doc, obj))
        .is_some_and(|obj| match obj {
            Object::Array(items) => items.iter().any(|item| match deref_object(doc, item) {
                Object::Dictionary(dict) => {
                    matches!(
                        dict.get(b"S").map(|s| deref_object(doc, s)),
                        Ok(Object::Name(name)) if name.as_slice() == b"GTS_PDFA1"
                    )
                }
                _ => false,
            }),
            _ => false,
        });
    if let Some(part) = part {
        let mut descriptor = format!("PDF/A-{part}");
        if let Some(conformance) = conformance {
            descriptor.push_str(&conformance);
        }
        return Some(format!("{descriptor} 归档格式"));
    }
    if has_output_intent {
        return Some("PDF/A 归档（GTS_PDFA1 输出意图）".to_string());
    }
    None
}

fn pdf_is_tagged(doc: &Document, catalog: &Dictionary) -> bool {
    let has_struct_root = catalog
        .get(b"StructTreeRoot")
        .ok()
        .is_some_and(|obj| !matches!(deref_object(doc, obj), Object::Null));
    let marked = catalog
        .get(b"MarkInfo")
        .ok()
        .map(|obj| deref_object(doc, obj))
        .and_then(|obj| match obj {
            Object::Dictionary(dict) => dict.get(b"Marked").ok(),
            _ => None,
        })
        .is_some_and(|obj| matches!(deref_object(doc, obj), Object::Boolean(true)));
    has_struct_root || marked
}

fn format_page_list(pages: &[usize]) -> String {
    const MAX_LISTED: usize = 12;
    if pages.len() <= MAX_LISTED {
        return format!(
            "第 {} 页",
            pages
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join("、")
        );
    }
    let head = pages[..MAX_LISTED]
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join("、");
    format!("第 {} 页等共 {} 页", head, pages.len())
}

fn parse_hex_bytes(token: &str) -> Option<Vec<u8>> {
    let hex: String = token.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        out.push(u8::from_str_radix(&hex[i..i + 2], 16).ok()?);
    }
    Some(out)
}

fn utf16be_to_string(bytes: &[u8]) -> Option<String> {
    if bytes.len() == 1 {
        return Some((bytes[0] as char).to_string());
    }
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_be_bytes(*c))
        .collect();
    String::from_utf16(&units).ok()
}

#[derive(Debug)]
enum CmapToken {
    Hex(String),
    LBracket,
    RBracket,
}

fn tokenize_cmap(text: &str) -> Vec<CmapToken> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'<' if i + 1 < bytes.len() && bytes[i + 1] != b'<' => {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end] != b'>' {
                    end += 1;
                }
                if end < bytes.len() {
                    tokens.push(CmapToken::Hex(text[start..end].to_string()));
                    i = end + 1;
                } else {
                    break;
                }
            }
            b'[' => {
                tokens.push(CmapToken::LBracket);
                i += 1;
            }
            b']' => {
                tokens.push(CmapToken::RBracket);
                i += 1;
            }
            _ => i += 1,
        }
    }
    tokens
}

fn parse_tounicode_cmap(text: &str, default_code_len: usize) -> Option<FontCodec> {
    // 逐块解析：保留原始文本可以准确识别块边界。
    let mut map: HashMap<u32, String> = HashMap::new();
    let mut lengths: HashSet<usize> = HashSet::new();
    let mut source_lengths: HashSet<usize> = HashSet::new();
    for (tag, end_tag) in [
        ("begincodespacerange", "endcodespacerange"),
        ("beginbfchar", "endbfchar"),
        ("beginbfrange", "endbfrange"),
    ] {
        let mut search = 0usize;
        while let Some(rel) = text[search..].find(tag) {
            let start = search + rel + tag.len();
            let Some(end_rel) = text[start..].find(end_tag) else {
                break;
            };
            let block = &text[start..start + end_rel];
            let btokens = tokenize_cmap(block);
            match tag {
                "begincodespacerange" => {
                    let mut j = 0usize;
                    while j + 1 < btokens.len() {
                        if let (CmapToken::Hex(lo), CmapToken::Hex(_)) =
                            (&btokens[j], &btokens[j + 1])
                        {
                            let len = parse_hex_bytes(lo).map(|b| b.len()).unwrap_or(0);
                            if len > 0 {
                                lengths.insert(len);
                            }
                        }
                        j += 2;
                    }
                }
                "beginbfchar" => {
                    let mut j = 0usize;
                    while j + 1 < btokens.len() {
                        if let (CmapToken::Hex(src), CmapToken::Hex(dst)) =
                            (&btokens[j], &btokens[j + 1])
                        {
                            if let (Some(sb), Some(db)) =
                                (parse_hex_bytes(src), parse_hex_bytes(dst))
                            {
                                if !sb.is_empty() {
                                    source_lengths.insert(sb.len());
                                    let mut code = 0u32;
                                    for b in &sb {
                                        code = (code << 8) | u32::from(*b);
                                    }
                                    if let Some(unicode) = utf16be_to_string(&db) {
                                        map.entry(code).or_insert(unicode);
                                    }
                                }
                            }
                        }
                        j += 2;
                    }
                }
                "beginbfrange" => {
                    let mut j = 0usize;
                    while j + 2 < btokens.len() {
                        let (CmapToken::Hex(lo), CmapToken::Hex(hi), dst_tok) =
                            (&btokens[j], &btokens[j + 1], &btokens[j + 2])
                        else {
                            j += 1;
                            continue;
                        };
                        let (Some(lob), Some(hib)) = (parse_hex_bytes(lo), parse_hex_bytes(hi))
                        else {
                            j += 3;
                            continue;
                        };
                        if lob.is_empty() || lob.len() != hib.len() {
                            j += 3;
                            continue;
                        }
                        source_lengths.insert(lob.len());
                        let mut lo_code = 0u32;
                        let mut hi_code = 0u32;
                        for b in &lob {
                            lo_code = (lo_code << 8) | u32::from(*b);
                        }
                        for b in &hib {
                            hi_code = (hi_code << 8) | u32::from(*b);
                        }
                        if hi_code < lo_code || hi_code - lo_code > 65535 {
                            j += 3;
                            continue;
                        }
                        match dst_tok {
                            CmapToken::Hex(dst) => {
                                if let Some(db) = parse_hex_bytes(dst) {
                                    let mut cur = db;
                                    for code in lo_code..=hi_code {
                                        if let Some(unicode) = utf16be_to_string(&cur) {
                                            map.entry(code).or_insert(unicode);
                                        }
                                        if !increment_bytes(&mut cur) {
                                            break;
                                        }
                                    }
                                }
                                j += 3;
                            }
                            CmapToken::LBracket => {
                                let mut k = j + 3;
                                let mut code = lo_code;
                                while k < btokens.len() {
                                    match &btokens[k] {
                                        CmapToken::RBracket => {
                                            k += 1;
                                            break;
                                        }
                                        CmapToken::Hex(dst) => {
                                            if let Some(db) = parse_hex_bytes(dst) {
                                                if let Some(unicode) = utf16be_to_string(&db) {
                                                    map.entry(code).or_insert(unicode);
                                                }
                                            }
                                            code = code.saturating_add(1);
                                            k += 1;
                                        }
                                        _ => k += 1,
                                    }
                                }
                                j = k;
                            }
                            CmapToken::RBracket => j += 1,
                        }
                    }
                }
                _ => {}
            }
            search = start + end_rel + end_tag.len();
        }
    }
    if map.is_empty() {
        return None;
    }
    // 简单字体（TrueType/Type1）按规范总是单字节码。不少 PDF 生成器会在
    // ToUnicode 里写通用的 2 字节 codespacerange（如 <0000> <FFFF>），但
    // bfchar/bfrange 的源码实际都是 ASCII 单字节；此时必须按简单字体语义
    // 选 1，否则内容流会被误判为长度不匹配。
    let chosen_len = if default_code_len == 1 && map.keys().all(|code| *code <= 0xFF) {
        1
    } else if source_lengths.len() == 1 {
        *source_lengths.iter().next().unwrap_or(&default_code_len)
    } else if lengths.len() == 1 {
        *lengths.iter().next().unwrap_or(&default_code_len)
    } else if (1..=4).contains(&default_code_len) {
        default_code_len
    } else {
        return None;
    };
    if chosen_len == 0 || chosen_len > 4 {
        return None;
    }
    let mut decode = HashMap::new();
    let mut encode = HashMap::new();
    for (code, unicode) in map {
        // 只接受长度匹配的码点
        if chosen_len < 4 && code >= (1u32 << (chosen_len * 8)) {
            continue;
        }
        let mut chars = unicode.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            encode.entry(ch).or_insert(code);
        }
        decode.insert(code, unicode);
    }
    if decode.is_empty() {
        return None;
    }
    Some(FontCodec::ToUnicode {
        code_len: chosen_len,
        decode,
        encode,
    })
}

fn increment_bytes(bytes: &mut [u8]) -> bool {
    for b in bytes.iter_mut().rev() {
        if *b == 0xFF {
            *b = 0;
        } else {
            *b = b.wrapping_add(1);
            return true;
        }
    }
    false
}

fn stream_text_lossy(stream: &Stream) -> Option<String> {
    let data = bounded_stream_bytes(stream, MAX_CMAP_STREAM_BYTES);
    if data.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&data).into_owned())
    }
}

/// 有界流解压：替代 lopdf 无上限的 `decompressed_content`。
///
/// 输出被 `max_bytes` 硬封顶：达到上限立即中止解压并回退原始压缩字节，
/// 调用方按无法解码处理或返回明确错误，不会把几 GB 解压数据读进 `Vec`。
fn bounded_stream_bytes(stream: &Stream, max_bytes: usize) -> Vec<u8> {
    let Ok(filters) = stream.filters() else {
        return stream.content.clone();
    };
    let mut input = stream.content.clone();
    let params = stream
        .dict
        .get(b"DecodeParms")
        .ok()
        .and_then(|o| o.as_dict().ok());
    for filter in filters {
        let next = match filter {
            b"FlateDecode" => decode_flate_bounded(&input, max_bytes)
                .and_then(|v| apply_png_predictor_bounded(v, params, max_bytes)),
            b"ASCII85Decode" => decode_ascii85_bounded(&input, max_bytes),
            _ => None,
        };
        match next {
            Some(bytes) if bytes.len() <= max_bytes => input = bytes,
            _ => return stream.content.clone(),
        }
    }
    input
}

fn decode_flate_bounded(input: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    use flate2::read::{DeflateDecoder, ZlibDecoder};
    if input.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity((input.len() * 2).min(1024 * 1024).min(max_bytes));
    let mut z = ZlibDecoder::new(input).take(max_bytes as u64 + 1);
    match z.read_to_end(&mut out) {
        Ok(_) if out.len() <= max_bytes => Some(out),
        Ok(_) => None,
        Err(_) => {
            // 与 lopdf 一致：zlib 头/校验和损坏时尝试跳过前 2 字节按裸 deflate 解码（同样限长）。
            out.clear();
            if input.len() <= 2 {
                return None;
            }
            let mut raw = DeflateDecoder::new(&input[2..]).take(max_bytes as u64 + 1);
            match raw.read_to_end(&mut out) {
                Ok(_) if out.len() <= max_bytes => Some(out),
                _ => None,
            }
        }
    }
}

fn decode_ascii85_bounded(input: &[u8], max_bytes: usize) -> Option<Vec<u8>> {
    if input.len() > max_bytes.saturating_mul(5) / 4 + 8 {
        return None;
    }
    let mut out = Vec::with_capacity(input.len().min(max_bytes));
    let mut group = [0u8; 5];
    let mut count = 0usize;
    for &b in input {
        if b.is_ascii_whitespace() || b == b'<' {
            continue;
        }
        if b == b'~' {
            break;
        }
        if b == b'z' {
            if count != 0 {
                // ASCII85 规范：z 只能出现在完整组之间
                return None;
            }
            if out.len() + 4 > max_bytes {
                return None;
            }
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(33..=117).contains(&b) {
            return None;
        }
        group[count] = b - 33;
        count += 1;
        if count == 5 {
            let v = (u32::from(group[0]) << 28)
                | (u32::from(group[1]) << 21)
                | (u32::from(group[2]) << 14)
                | (u32::from(group[3]) << 7)
                | u32::from(group[4]);
            let bytes = v.to_be_bytes();
            if out.len() + 4 > max_bytes {
                return None;
            }
            out.extend_from_slice(&bytes);
            count = 0;
        }
    }
    if count > 0 {
        for slot in group.iter_mut().skip(count) {
            *slot = 84;
        }
        let v = (u32::from(group[0]) << 28)
            | (u32::from(group[1]) << 21)
            | (u32::from(group[2]) << 14)
            | (u32::from(group[3]) << 7)
            | u32::from(group[4]);
        let bytes = v.to_be_bytes();
        let n = count - 1;
        if out.len() + n > max_bytes {
            return None;
        }
        out.extend_from_slice(&bytes[..n]);
    }
    Some(out)
}

fn apply_png_predictor_bounded(
    data: Vec<u8>,
    params: Option<&Dictionary>,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let Some(params) = params else {
        return Some(data);
    };
    let predictor = params
        .get(b"Predictor")
        .and_then(Object::as_i64)
        .unwrap_or(1);
    if !(10..=15).contains(&predictor) {
        return Some(data);
    }
    let colors = params
        .get(b"Colors")
        .and_then(Object::as_i64)
        .unwrap_or(1)
        .max(1) as usize;
    let bits = params
        .get(b"BitsPerComponent")
        .and_then(Object::as_i64)
        .unwrap_or(8)
        .max(8) as usize;
    let columns = params
        .get(b"Columns")
        .and_then(Object::as_i64)
        .unwrap_or(1)
        .max(1) as usize;
    if columns > max_bytes || colors > max_bytes || bits > 64 {
        return None;
    }
    // 与 lopdf `decompress_predictor` 参数语义完全一致：传 bytes_per_pixel = colors * bits / 8、
    // pixels_per_row = columns；每行实际字节数 = bpp * columns，外加 1 字节滤波器标记。
    let bpp = (colors.saturating_mul(bits) / 8).max(1);
    let row_bytes = bpp.saturating_mul(columns);
    if row_bytes > max_bytes {
        return None;
    }
    let stride = row_bytes.saturating_add(1);
    if stride == 0 || !data.len().is_multiple_of(stride) {
        return None;
    }
    let decoded_est = data.len() / stride * row_bytes;
    if decoded_est > max_bytes {
        return None;
    }
    lopdf::filters::png::decode_frame(&data, bpp, columns).ok()
}

/// 预定义 CMap 名称 → 编解码器：Unicode CMap 按 UTF-16BE，旧式 CJK CMap
/// 交给 encoding_rs。`Identity-H/V` 等不携带 Unicode 映射的名称返回 None。
fn predefined_cmap_codec(name: &[u8]) -> Option<FontCodec> {
    let lower = String::from_utf8_lossy(name).to_ascii_lowercase();
    if lower.contains("ucs2") || lower.contains("utf16") {
        return Some(FontCodec::Utf16Be);
    }
    if lower.contains("gbk2k") || lower.contains("gb18030") {
        return Some(FontCodec::Legacy(encoding_rs::GB18030));
    }
    if lower.contains("gbk")
        || lower.contains("gb-euc")
        || lower.contains("gbpc-euc")
        || lower.contains("gb2312")
    {
        return Some(FontCodec::Legacy(encoding_rs::GBK));
    }
    if lower.contains("etens")
        || lower.contains("eteb")
        || lower.contains("big5")
        || lower.contains("hkbig")
        || lower.contains("hk-euc")
    {
        return Some(FontCodec::Legacy(encoding_rs::BIG5));
    }
    if lower.contains("rksj")
        || lower.contains("sjis")
        || lower.contains("shift_jis")
        || lower.contains("shift-jis")
        || lower.contains("90ms")
        || lower.contains("90pv")
        || lower.contains("83pv")
    {
        return Some(FontCodec::Legacy(encoding_rs::SHIFT_JIS));
    }
    if lower.contains("euc-jp") || lower.contains("eucjp") || lower == "euc-h" || lower == "euc-v" {
        return Some(FontCodec::Legacy(encoding_rs::EUC_JP));
    }
    if lower.contains("ksc") || lower.contains("uhc") || lower.contains("korean") {
        return Some(FontCodec::Legacy(encoding_rs::EUC_KR));
    }
    None
}

fn cmap_key_name(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<Vec<u8>> {
    let obj = dict.get(key).ok()?;
    let resolved = deref_or(doc, obj);
    resolved.as_name().ok().map(|name| name.to_vec())
}

/// 从 CMap 流文本中读取 `/<key> /Name`（如 `/CMapName /UniGB-UCS2-V`）。
fn parse_cmap_key_name(text: &str, key: &str) -> Option<String> {
    let mut search = 0usize;
    while let Some(rel) = text[search..].find(key) {
        let idx = search + rel;
        let after = &text[idx + key.len()..];
        let trimmed = after.trim_start();
        if let Some(rest) = trimmed.strip_prefix('/') {
            let end = rest
                .find(|c: char| {
                    c.is_whitespace()
                        || matches!(c, '/' | '<' | '>' | '[' | ']' | '(' | ')' | '{' | '}')
                })
                .unwrap_or(rest.len());
            if end > 0 {
                return Some(rest[..end].to_string());
            }
        }
        search = idx + key.len();
    }
    None
}

/// 读取 CMap 文本里的 `/Base usecmap` 基 CMap 名称（可能跨行）。
fn parse_cmap_usecmap_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut search = 0usize;
    while let Some(rel) = text[search..].find("usecmap") {
        let idx = search + rel;
        let before = text[..idx].trim_end();
        if let Some(slash) = before.rfind('/') {
            let name = &before[slash + 1..];
            if !name.is_empty()
                && !name.contains(char::is_whitespace)
                && !name.contains(['/', '<', '>', '[', ']', '(', ')', '{', '}'])
            {
                names.push(name.to_string());
            }
        }
        search = idx + "usecmap".len();
    }
    names
}

/// 解析嵌入式 CMap（Encoding 流或其字典）为编解码器：
/// 先尝试流内的 Unicode 映射（bfchar/bfrange），再依次追 `UseCMap`/`usecmap`
/// 与 `CMapName` 指向的预定义 Unicode/旧式 CJK CMap。
fn embedded_cmap_codec(doc: &Document, stream: &Stream, depth: usize) -> Option<FontCodec> {
    if depth > 4 {
        return None;
    }
    let text = stream_text_lossy(stream);
    if let Some(text) = text.as_deref() {
        if text.contains("beginbfchar") || text.contains("beginbfrange") {
            if let Some(codec) = parse_tounicode_cmap(text, 2) {
                return Some(codec);
            }
        }
    }
    if let Some(codec) = cmap_use_cmap_codec(doc, &stream.dict, text.as_deref(), depth) {
        return Some(codec);
    }
    let names = [
        cmap_key_name(doc, &stream.dict, b"CMapName"),
        text.as_deref()
            .and_then(|text| parse_cmap_key_name(text, "/CMapName"))
            .map(String::into_bytes),
    ];
    for name in names.into_iter().flatten() {
        if let Some(codec) = predefined_cmap_codec(&name) {
            return Some(codec);
        }
    }
    None
}

fn cmap_use_cmap_codec(
    doc: &Document,
    dict: &Dictionary,
    text: Option<&str>,
    depth: usize,
) -> Option<FontCodec> {
    if let Ok(use_obj) = dict.get(b"UseCMap") {
        let resolved = deref_or(doc, use_obj);
        match resolved {
            Object::Name(name) => {
                if let Some(codec) = predefined_cmap_codec(name) {
                    return Some(codec);
                }
            }
            Object::Stream(stream) => {
                if let Some(codec) = embedded_cmap_codec(doc, stream, depth + 1) {
                    return Some(codec);
                }
            }
            Object::Dictionary(dict) => {
                if let Some(codec) = cmap_dict_codec(doc, dict, depth + 1) {
                    return Some(codec);
                }
            }
            _ => {}
        }
    }
    let text_names = text
        .map(parse_cmap_usecmap_names)
        .unwrap_or_default()
        .into_iter()
        .chain(text.and_then(|text| parse_cmap_key_name(text, "/UseCMap")));
    for name in text_names {
        if let Some(codec) = predefined_cmap_codec(name.as_bytes()) {
            return Some(codec);
        }
    }
    None
}

fn cmap_dict_codec(doc: &Document, dict: &Dictionary, depth: usize) -> Option<FontCodec> {
    if depth > 4 {
        return None;
    }
    if let Some(codec) = cmap_use_cmap_codec(doc, dict, None, depth) {
        return Some(codec);
    }
    cmap_key_name(doc, dict, b"CMapName").and_then(|name| predefined_cmap_codec(&name))
}

fn type0_encoding_codec(doc: &Document, font: &Dictionary) -> Option<FontCodec> {
    let encoding = font.get(b"Encoding").ok()?;
    match deref_or(doc, encoding) {
        Object::Name(name) => predefined_cmap_codec(name),
        Object::Stream(stream) => embedded_cmap_codec(doc, stream, 0),
        Object::Dictionary(dict) => cmap_dict_codec(doc, dict, 0),
        _ => None,
    }
}

#[derive(Debug)]
enum CidToken {
    Hex(Vec<u8>),
    Int(i64),
}

fn tokenize_cid_block(block: &str) -> Vec<CidToken> {
    let bytes = block.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'<' if i + 1 < bytes.len() && bytes[i + 1] != b'<' => {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len() && bytes[end] != b'>' {
                    end += 1;
                }
                if end >= bytes.len() {
                    break;
                }
                if let Some(hex) = std::str::from_utf8(&bytes[start..end])
                    .ok()
                    .and_then(parse_hex_bytes)
                {
                    tokens.push(CidToken::Hex(hex));
                }
                i = end + 1;
            }
            b'<' => i += 2,
            b'>' => {
                i += if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    2
                } else {
                    1
                };
            }
            b if b.is_ascii_digit()
                || ((b == b'-' || b == b'+')
                    && i + 1 < bytes.len()
                    && bytes[i + 1].is_ascii_digit()) =>
            {
                let start = i;
                if b == b'-' || b == b'+' {
                    i += 1;
                }
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if let Ok(value) = std::str::from_utf8(&bytes[start..i])
                    .unwrap_or("")
                    .parse::<i64>()
                {
                    tokens.push(CidToken::Int(value));
                }
            }
            _ => i += 1,
        }
    }
    tokens
}

fn cmap_blocks<'a>(text: &'a str, tag: &str, end_tag: &str) -> Vec<&'a str> {
    let mut blocks = Vec::new();
    let mut search = 0usize;
    while let Some(rel) = text[search..].find(tag) {
        let start = search + rel + tag.len();
        let Some(end_rel) = text[start..].find(end_tag) else {
            break;
        };
        blocks.push(&text[start..start + end_rel]);
        search = start + end_rel + end_tag.len();
    }
    blocks
}

fn hex_code(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || bytes.len() > 4 {
        return None;
    }
    let mut code = 0u32;
    for byte in bytes {
        code = (code << 8) | u32::from(*byte);
    }
    Some(code)
}

fn cid_token_u16(token: &CidToken) -> Option<u16> {
    match token {
        CidToken::Int(value) => u16::try_from(*value).ok(),
        CidToken::Hex(bytes) if bytes.len() == 2 => Some(u16::from_be_bytes([bytes[0], bytes[1]])),
        CidToken::Hex(bytes) if bytes.len() == 1 => Some(u16::from(bytes[0])),
        _ => None,
    }
}

fn parse_cid_code_map(text: &str) -> (Option<usize>, Vec<(u32, usize, u16)>) {
    const MAX_CID_MAP_ENTRIES: usize = 131_072;
    let mut codespace_len: Option<usize> = None;
    for block in cmap_blocks(text, "begincodespacerange", "endcodespacerange") {
        let tokens = tokenize_cid_block(block);
        let mut j = 0usize;
        while j + 1 < tokens.len() {
            if let (CidToken::Hex(lo), CidToken::Hex(hi)) = (&tokens[j], &tokens[j + 1]) {
                if lo.len() == hi.len() && !lo.is_empty() && lo.len() <= 4 {
                    codespace_len = Some(codespace_len.map_or(lo.len(), |cur| cur.min(lo.len())));
                }
            }
            j += 2;
        }
    }
    let mut entries: Vec<(u32, usize, u16)> = Vec::new();
    for block in cmap_blocks(text, "begincidchar", "endcidchar") {
        let tokens = tokenize_cid_block(block);
        let mut j = 0usize;
        while j + 1 < tokens.len() && entries.len() < MAX_CID_MAP_ENTRIES {
            if let (CidToken::Hex(src), Some(cid)) = (&tokens[j], cid_token_u16(&tokens[j + 1])) {
                if let Some(code) = hex_code(src) {
                    entries.push((code, src.len(), cid));
                }
            }
            j += 2;
        }
    }
    for block in cmap_blocks(text, "begincidrange", "endcidrange") {
        if entries.len() >= MAX_CID_MAP_ENTRIES {
            break;
        }
        let tokens = tokenize_cid_block(block);
        let mut j = 0usize;
        while j + 2 < tokens.len() && entries.len() < MAX_CID_MAP_ENTRIES {
            let (CidToken::Hex(lo), CidToken::Hex(hi), Some(start_cid)) =
                (&tokens[j], &tokens[j + 1], cid_token_u16(&tokens[j + 2]))
            else {
                j += 1;
                continue;
            };
            let (Some(lo_code), Some(hi_code)) = (hex_code(lo), hex_code(hi)) else {
                j += 3;
                continue;
            };
            if lo.len() != hi.len() || lo.is_empty() || hi_code < lo_code {
                j += 3;
                continue;
            }
            if hi_code - lo_code > 0xFFFF {
                j += 3;
                continue;
            }
            for offset in 0..=(hi_code - lo_code) {
                if entries.len() >= MAX_CID_MAP_ENTRIES {
                    break;
                }
                let Some(cid) = u32::from(start_cid)
                    .checked_add(offset)
                    .and_then(|value| u16::try_from(value).ok())
                else {
                    break;
                };
                entries.push((lo_code + offset, lo.len(), cid));
            }
            j += 3;
        }
    }
    (codespace_len, entries)
}

#[derive(Debug)]
enum CidToGid {
    Identity,
    Table(Vec<u16>),
}

impl CidToGid {
    fn gid_for(&self, cid: u16) -> Option<u16> {
        match self {
            Self::Identity => Some(cid),
            Self::Table(table) => table.get(usize::from(cid)).copied(),
        }
    }
}

#[derive(Debug)]
struct CidMapping {
    code_len: usize,
    identity: bool,
    inherited: Option<Box<CidMapping>>,
    map: HashMap<u32, u16>,
}

fn cid_mapping_from_name(name: &[u8]) -> Option<CidMapping> {
    let lower = String::from_utf8_lossy(name).to_ascii_lowercase();
    if lower == "identity-h" || lower == "identity-v" {
        Some(CidMapping {
            code_len: 2,
            identity: true,
            inherited: None,
            map: HashMap::new(),
        })
    } else {
        None
    }
}

fn cid_mapping_base(
    doc: &Document,
    dict: &Dictionary,
    text: Option<&str>,
    depth: usize,
) -> Option<CidMapping> {
    if depth > 4 {
        return None;
    }
    if let Ok(use_obj) = dict.get(b"UseCMap") {
        let found = match deref_or(doc, use_obj) {
            Object::Name(name) => cid_mapping_from_name(name),
            Object::Stream(stream) => cid_mapping_stream(doc, stream, depth + 1),
            Object::Dictionary(sub) => cid_mapping_dict(doc, sub, depth + 1),
            _ => None,
        };
        if found.is_some() {
            return found;
        }
    }
    if let Some(text) = text {
        for name in parse_cmap_usecmap_names(text)
            .into_iter()
            .chain(parse_cmap_key_name(text, "/UseCMap"))
        {
            if let Some(base) = cid_mapping_from_name(name.as_bytes()) {
                return Some(base);
            }
        }
    }
    let cmap_name = cmap_key_name(doc, dict, b"CMapName").or_else(|| {
        text.and_then(|text| parse_cmap_key_name(text, "/CMapName"))
            .map(String::into_bytes)
    });
    cmap_name.and_then(|name| cid_mapping_from_name(&name))
}

fn cid_mapping_dict(doc: &Document, dict: &Dictionary, depth: usize) -> Option<CidMapping> {
    if depth > 4 {
        return None;
    }
    cid_mapping_base(doc, dict, None, depth)
}

fn cid_mapping_stream(doc: &Document, stream: &Stream, depth: usize) -> Option<CidMapping> {
    if depth > 4 {
        return None;
    }
    let text = stream_text_lossy(stream)?;
    cid_mapping_from_text(doc, &stream.dict, &text, depth)
}

fn cid_mapping_from_text(
    doc: &Document,
    dict: &Dictionary,
    text: &str,
    depth: usize,
) -> Option<CidMapping> {
    let inherited = cid_mapping_base(doc, dict, Some(text), depth);
    let (codespace_len, entries) = parse_cid_code_map(text);
    if entries.is_empty() && inherited.is_none() {
        return None;
    }
    let mut length_counts: HashMap<usize, usize> = HashMap::new();
    for (_, len, _) in &entries {
        *length_counts.entry(*len).or_insert(0) += 1;
    }
    let entry_len = length_counts
        .into_iter()
        .max_by_key(|(len, count)| (*count, *len))
        .map(|(len, _)| len);
    let code_len = entry_len
        .or(codespace_len)
        .or_else(|| {
            inherited
                .as_ref()
                .map(|base| base.code_len)
                .filter(|len| *len > 0)
        })
        .unwrap_or(2);
    let mut map = HashMap::new();
    for (code, len, cid) in entries {
        if len == code_len {
            map.insert(code, cid);
        }
    }
    if map.is_empty() && inherited.is_none() {
        return None;
    }
    Some(CidMapping {
        code_len,
        identity: false,
        inherited: inherited.map(Box::new),
        map,
    })
}

fn cid_mapping_for_encoding(doc: &Document, encoding: &Object, depth: usize) -> Option<CidMapping> {
    if depth > 4 {
        return None;
    }
    match deref_or(doc, encoding) {
        Object::Name(name) => cid_mapping_from_name(name),
        Object::Stream(stream) => cid_mapping_stream(doc, stream, depth),
        Object::Dictionary(dict) => cid_mapping_dict(doc, dict, depth),
        _ => None,
    }
}

fn parse_cid_to_gid(doc: &Document, cid: &Dictionary) -> Option<CidToGid> {
    let Ok(map_obj) = cid.get(b"CIDToGIDMap") else {
        // CIDFontType2 未声明时按规范等价于 /Identity。
        return Some(CidToGid::Identity);
    };
    match deref_or(doc, map_obj) {
        Object::Name(name) if name.eq_ignore_ascii_case(b"Identity") => Some(CidToGid::Identity),
        Object::Stream(stream) => {
            let data = bounded_stream_bytes(stream, MAX_CID_TO_GID_STREAM_BYTES);
            if data.is_empty() || !data.len().is_multiple_of(2) {
                return None;
            }
            let table = data
                .as_chunks::<2>()
                .0
                .iter()
                .take(usize::from(u16::MAX) + 1)
                .map(|chunk| u16::from_be_bytes(*chunk))
                .collect();
            Some(CidToGid::Table(table))
        }
        _ => None,
    }
}

fn embedded_font_program(doc: &Document, cid: &Dictionary) -> Option<Vec<u8>> {
    let descriptor_obj = cid.get(b"FontDescriptor").ok()?;
    let descriptor = deref_or(doc, descriptor_obj).as_dict().ok()?;
    for key in [b"FontFile2".as_slice(), b"FontFile3".as_slice()] {
        if let Ok(file_obj) = descriptor.get(key) {
            if let Ok(stream) = deref_or(doc, file_obj).as_stream() {
                let data = bounded_stream_bytes(stream, MAX_FONT_STREAM_BYTES);
                if !data.is_empty() {
                    return Some(data);
                }
            }
        }
    }
    None
}

fn be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn cmap_code_to_char(code: u32) -> Option<char> {
    if code < 0x20 || (0xD800..=0xDFFF).contains(&code) || code == 0xFFFD || code > 0x10FFFF {
        return None;
    }
    char::from_u32(code)
}

fn embedded_font_cmap_table(font: &[u8]) -> Option<&[u8]> {
    let num_tables = usize::from(be_u16(font, 4)?);
    for index in 0..num_tables.min(256) {
        let record = 12 + index * 16;
        if font.get(record..record + 4) != Some(b"cmap") {
            continue;
        }
        let offset = be_u32(font, record + 8)? as usize;
        let length = be_u32(font, record + 12)? as usize;
        return font.get(offset..offset.checked_add(length)?);
    }
    None
}

fn parse_cmap_format12(cmap: &[u8], offset: usize) -> HashMap<u16, char> {
    let mut out = HashMap::new();
    let groups = be_u32(cmap, offset + 12).unwrap_or(0) as usize;
    let mut budget = 200_000usize;
    for index in 0..groups.min(65_536) {
        if budget == 0 {
            break;
        }
        let base = offset + 16 + index * 12;
        let (Some(start), Some(end), Some(start_gid)) = (
            be_u32(cmap, base),
            be_u32(cmap, base + 4),
            be_u32(cmap, base + 8),
        ) else {
            break;
        };
        if end < start {
            continue;
        }
        let mut code = start;
        let mut gid = start_gid;
        while code <= end && budget > 0 {
            budget -= 1;
            if (1..=0xFFFF).contains(&gid) {
                if let Some(ch) = cmap_code_to_char(code) {
                    out.entry(gid as u16).or_insert(ch);
                }
            }
            if code == u32::MAX {
                break;
            }
            code += 1;
            gid = gid.saturating_add(1);
        }
    }
    out
}

fn parse_cmap_format4(cmap: &[u8], offset: usize) -> HashMap<u16, char> {
    let mut out = HashMap::new();
    let seg_count = usize::from(be_u16(cmap, offset + 6).unwrap_or(0)) / 2;
    if seg_count == 0 {
        return out;
    }
    let end_codes = offset + 14;
    let start_codes = end_codes + seg_count * 2 + 2;
    let id_deltas = start_codes + seg_count * 2;
    let id_range_offsets = id_deltas + seg_count * 2;
    let mut budget = 200_000usize;
    for index in 0..seg_count {
        if budget == 0 {
            break;
        }
        let Some(end) = be_u16(cmap, end_codes + index * 2) else {
            break;
        };
        let Some(start) = be_u16(cmap, start_codes + index * 2) else {
            break;
        };
        let delta = be_u16(cmap, id_deltas + index * 2).unwrap_or(0);
        let range_offset = usize::from(be_u16(cmap, id_range_offsets + index * 2).unwrap_or(0));
        if start > end {
            continue;
        }
        for code in start..=end {
            if budget == 0 {
                break;
            }
            budget -= 1;
            if code == 0xFFFF {
                continue;
            }
            let gid = if range_offset == 0 {
                code.wrapping_add(delta)
            } else {
                let glyph_pos =
                    id_range_offsets + index * 2 + range_offset + 2 * usize::from(code - start);
                match be_u16(cmap, glyph_pos) {
                    Some(0) | None => continue,
                    Some(raw) => raw.wrapping_add(delta),
                }
            };
            if gid == 0 {
                continue;
            }
            if let Some(ch) = cmap_code_to_char(u32::from(code)) {
                out.entry(gid).or_insert(ch);
            }
        }
        if start == 0xFFFF {
            break;
        }
    }
    out
}

fn embedded_font_gid_to_unicode(font: &[u8]) -> HashMap<u16, char> {
    let Some(cmap) = embedded_font_cmap_table(font) else {
        return HashMap::new();
    };
    let num_records = usize::from(be_u16(cmap, 2).unwrap_or(0));
    let mut candidates: Vec<(u8, usize)> = Vec::new();
    for index in 0..num_records.min(256) {
        let record = 4 + index * 8;
        let platform = be_u16(cmap, record).unwrap_or(0);
        let encoding = be_u16(cmap, record + 2).unwrap_or(0);
        let offset = be_u32(cmap, record + 4).unwrap_or(u32::MAX) as usize;
        if platform == 3 && encoding == 0 {
            continue;
        }
        let format = be_u16(cmap, offset).unwrap_or(0);
        let rank = match (platform, encoding, format) {
            (3, 10, 12) => 0,
            (0, _, 12) => 1,
            (_, _, 12) => 2,
            (3, 1, 4) => 3,
            (0, _, 4) => 4,
            (_, _, 4) => 5,
            _ => continue,
        };
        candidates.push((rank, offset));
    }
    candidates.sort_by_key(|(rank, _)| *rank);
    for (_, offset) in candidates {
        let format = be_u16(cmap, offset).unwrap_or(0);
        let map = match format {
            12 => parse_cmap_format12(cmap, offset),
            4 => parse_cmap_format4(cmap, offset),
            _ => continue,
        };
        if !map.is_empty() {
            return map;
        }
    }
    HashMap::new()
}

fn apply_cid_mapping(
    mapping: &CidMapping,
    gid_to_chars: &HashMap<u16, char>,
    cid_to_gid: &CidToGid,
    decode: &mut HashMap<u32, String>,
) {
    if let Some(base) = &mapping.inherited {
        apply_cid_mapping(base, gid_to_chars, cid_to_gid, decode);
    }
    if mapping.identity {
        match cid_to_gid {
            CidToGid::Identity => {
                for (&gid, &ch) in gid_to_chars {
                    decode.insert(u32::from(gid), ch.to_string());
                }
            }
            CidToGid::Table(table) => {
                for (index, &gid) in table.iter().enumerate() {
                    let Ok(cid) = u16::try_from(index) else {
                        break;
                    };
                    if gid == 0 {
                        continue;
                    }
                    if let Some(&ch) = gid_to_chars.get(&gid) {
                        decode
                            .entry(u32::from(cid))
                            .or_insert_with(|| ch.to_string());
                    }
                }
            }
        }
    }
    for (&code, &cid) in &mapping.map {
        decode.remove(&code);
        let Some(gid) = cid_to_gid.gid_for(cid) else {
            continue;
        };
        if gid == 0 {
            continue;
        }
        if let Some(&ch) = gid_to_chars.get(&gid) {
            decode.insert(code, ch.to_string());
        }
    }
}

/// 对没有 ToUnicode 且 Encoding 为 Identity-H/V 或自定义 CID CMap 的 Type0
/// CIDFontType2，从嵌入 TrueType/OpenType 字体的 cmap 表反查 GID → Unicode，
/// 再经 CMap 的 code → CID 与 `/CIDToGIDMap` 还原内容流码 → 字符映射。
fn embedded_font_codec(doc: &Document, font: &Dictionary) -> Option<FontCodec> {
    let descendants_obj = font.get(b"DescendantFonts").ok()?;
    let descendants = deref_or(doc, descendants_obj).as_array().ok()?;
    let cid = deref_or(doc, descendants.first()?).as_dict().ok()?;
    let subtype = cid.get(b"Subtype").ok()?.as_name().ok()?;
    if !subtype.eq_ignore_ascii_case(b"CIDFontType2") {
        return None;
    }
    let font_program = embedded_font_program(doc, cid)?;
    let gid_to_chars = embedded_font_gid_to_unicode(&font_program);
    if gid_to_chars.is_empty() {
        return None;
    }
    let cid_to_gid = parse_cid_to_gid(doc, cid)?;
    let encoding = font.get(b"Encoding").ok()?;
    let mapping = cid_mapping_for_encoding(doc, encoding, 0)?;
    let code_len = if (1..=4).contains(&mapping.code_len) {
        mapping.code_len
    } else {
        2
    };
    let mut decode = HashMap::new();
    apply_cid_mapping(&mapping, &gid_to_chars, &cid_to_gid, &mut decode);
    if code_len < 4 {
        let max_code = 1u32 << (code_len * 8);
        decode.retain(|code, _| *code < max_code);
    }
    if decode.is_empty() {
        return None;
    }
    let mut encode = HashMap::new();
    for (&code, unicode) in &decode {
        let mut chars = unicode.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            let entry = encode.entry(ch).or_insert(code);
            if code < *entry {
                *entry = code;
            }
        }
    }
    Some(FontCodec::ToUnicode {
        code_len,
        decode,
        encode,
    })
}

fn font_codec(doc: &Document, font: &Dictionary) -> FontCodec {
    let subtype = font
        .get(b"Subtype")
        .ok()
        .and_then(|o| o.as_name().ok())
        .map(|n| n.to_ascii_lowercase());
    let default_len = if subtype.as_deref() == Some(&b"type0"[..]) {
        2
    } else {
        1
    };
    if let Ok(to_unicode_obj) = font.get(b"ToUnicode") {
        if let Ok((_, obj)) = doc.dereference(to_unicode_obj) {
            if let Ok(stream) = obj.as_stream() {
                let data = bounded_stream_bytes(stream, MAX_CMAP_STREAM_BYTES);
                if let Ok(text) = String::from_utf8(data) {
                    if let Some(codec) = parse_tounicode_cmap(&text, default_len) {
                        return codec;
                    }
                }
            }
        }
    }
    if subtype.as_deref() == Some(&b"type0"[..]) {
        if let Some(codec) = type0_encoding_codec(doc, font) {
            return codec;
        }
        if let Some(codec) = embedded_font_codec(doc, font) {
            return codec;
        }
        return FontCodec::Unsupported;
    }
    match font.get(b"Encoding") {
        Ok(Object::Name(name)) => {
            let lower = String::from_utf8_lossy(name).to_ascii_lowercase();
            if lower.contains("winansiencoding") {
                FontCodec::WinAnsi
            } else if lower.contains("macromanencoding") {
                FontCodec::MacRoman
            } else {
                FontCodec::Ascii
            }
        }
        Ok(Object::Dictionary(dict)) => {
            if dict.get(b"Differences").is_ok() {
                FontCodec::Unsupported
            } else {
                match dict.get(b"BaseEncoding").and_then(|o| o.as_name()) {
                    Ok(name) if name.eq_ignore_ascii_case(b"WinAnsiEncoding") => FontCodec::WinAnsi,
                    Ok(name) if name.eq_ignore_ascii_case(b"MacRomanEncoding") => {
                        FontCodec::MacRoman
                    }
                    _ => FontCodec::Ascii,
                }
            }
        }
        Ok(Object::Reference(_)) => FontCodec::Unsupported,
        _ => FontCodec::Ascii,
    }
}

fn page_font_codecs(doc: &Document, page_id: ObjectId) -> (BTreeMap<Vec<u8>, FontCodec>, usize) {
    let mut codecs = BTreeMap::new();
    let mut unsupported = 0usize;
    if let Ok(fonts) = doc.get_page_fonts(page_id) {
        for (name, dict) in fonts {
            let codec = font_codec(doc, dict);
            if matches!(codec, FontCodec::Unsupported) {
                unsupported += 1;
            }
            codecs.insert(name, codec);
        }
    }
    (codecs, unsupported)
}

fn add_cid_width(codec: &FontCodec, cid: i64, width: f64, out: &mut HashMap<char, f64>) {
    if width <= 0.0 || !(0..=0xFFFF).contains(&cid) {
        return;
    }
    if let Some(text) = codec.decode(&(cid as u16).to_be_bytes()) {
        for ch in text.chars() {
            out.entry(ch).or_insert(width);
        }
    }
}

fn parse_cid_widths(
    doc: &Document,
    array: &[Object],
    codec: &FontCodec,
    out: &mut HashMap<char, f64>,
) {
    let mut i = 0usize;
    while i < array.len() {
        let Some(first) = object_number(doc, &array[i]).map(|v| v.round() as i64) else {
            i += 1;
            continue;
        };
        if i + 1 >= array.len() {
            break;
        }
        let next = deref_or(doc, &array[i + 1]);
        if let Ok(list) = next.as_array() {
            for (offset, item) in list.iter().enumerate() {
                let width = object_number(doc, item).unwrap_or(0.0) / 1000.0;
                add_cid_width(codec, first + offset as i64, width, out);
            }
            i += 2;
        } else if i + 2 < array.len() {
            let Some(last) = object_number(doc, &array[i + 1]).map(|v| v.round() as i64) else {
                i += 1;
                continue;
            };
            let width = object_number(doc, &array[i + 2]).unwrap_or(0.0) / 1000.0;
            if last >= first && last - first <= 0xFFFF {
                for cid in first..=last {
                    add_cid_width(codec, cid, width, out);
                }
            }
            i += 3;
        } else {
            break;
        }
    }
}

/// PDF 规范 `/DW2` 默认值 `[880 -1000]`：`v_y` 与垂直位移 `w1_y`。
const DEFAULT_DW2_V_Y: f64 = 880.0;
const DEFAULT_DW2_W1_Y: f64 = -1000.0;
/// 竖排字形相对水平基线的近似上伸高度（1 em 的 0.88），
/// 与 `/DW2` 默认 `v_y` 一致，用于由位置向量推导字形起点偏移。
const DEFAULT_VERTICAL_ASCENT_EM: f64 = 0.88;

#[derive(Debug, Clone, Copy, PartialEq)]
struct VerticalGlyphMetric {
    advance_em: f64,
    v_x_em: f64,
    v_y_em: f64,
}

fn cmap_name_is_vertical(name: &[u8]) -> bool {
    String::from_utf8_lossy(name)
        .to_ascii_lowercase()
        .ends_with("-v")
}

fn cmap_dict_is_vertical(doc: &Document, dict: &Dictionary, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    if wmode_is_vertical(doc, dict) {
        return true;
    }
    if cmap_key_name(doc, dict, b"CMapName").is_some_and(|name| cmap_name_is_vertical(&name)) {
        return true;
    }
    if let Ok(use_obj) = dict.get(b"UseCMap") {
        match deref_or(doc, use_obj) {
            Object::Name(name) => return cmap_name_is_vertical(name),
            Object::Stream(stream) => return cmap_stream_is_vertical(doc, stream, depth + 1),
            Object::Dictionary(dict) => return cmap_dict_is_vertical(doc, dict, depth + 1),
            _ => {}
        }
    }
    false
}

fn cmap_stream_is_vertical(doc: &Document, stream: &Stream, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    if cmap_dict_is_vertical(doc, &stream.dict, depth) {
        return true;
    }
    let Some(text) = stream_text_lossy(stream) else {
        return false;
    };
    if cmap_text_wmode_vertical(&text) {
        return true;
    }
    if parse_cmap_key_name(&text, "/CMapName")
        .is_some_and(|name| cmap_name_is_vertical(name.as_bytes()))
    {
        return true;
    }
    parse_cmap_usecmap_names(&text)
        .iter()
        .any(|name| cmap_name_is_vertical(name.as_bytes()))
}

fn font_is_vertical(doc: &Document, font: &Dictionary) -> bool {
    let Ok(encoding) = font.get(b"Encoding") else {
        return false;
    };
    match deref_or(doc, encoding) {
        Object::Name(name) => cmap_name_is_vertical(name),
        Object::Stream(stream) => cmap_stream_is_vertical(doc, stream, 0),
        Object::Dictionary(dict) => cmap_dict_is_vertical(doc, dict, 0),
        _ => false,
    }
}

fn cmap_text_wmode_vertical(text: &str) -> bool {
    let mut search = 0usize;
    while let Some(rel) = text[search..].find("/WMode") {
        let idx = search + rel;
        let after = text[idx + "/WMode".len()..].trim_start();
        let num: String = after
            .chars()
            .take_while(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))
            .collect();
        if num
            .parse::<f64>()
            .is_ok_and(|mode| mode.is_finite() && mode.round() == 1.0)
        {
            return true;
        }
        search = idx + "/WMode".len();
    }
    false
}

fn wmode_is_vertical(doc: &Document, dict: &Dictionary) -> bool {
    dict.get(b"WMode")
        .ok()
        .and_then(|obj| object_number(doc, obj))
        .is_some_and(|mode| mode.is_finite() && mode.round() == 1.0)
}

fn add_cid_vertical_metric(
    codec: &FontCodec,
    cid: i64,
    w1_y: f64,
    v_x: f64,
    v_y: f64,
    out: &mut HashMap<char, VerticalGlyphMetric>,
) {
    let advance_em = w1_y.abs() / 1000.0;
    if !advance_em.is_finite() || advance_em <= 0.0 || !(0..=0xFFFF).contains(&cid) {
        return;
    }
    let v_x_em = if v_x.is_finite() { v_x / 1000.0 } else { 0.5 };
    let v_y_em = if v_y.is_finite() {
        v_y / 1000.0
    } else {
        DEFAULT_DW2_V_Y / 1000.0
    };
    if let Some(text) = codec.decode(&(cid as u16).to_be_bytes()) {
        for ch in text.chars() {
            out.entry(ch).or_insert(VerticalGlyphMetric {
                advance_em,
                v_x_em,
                v_y_em,
            });
        }
    }
}

/// 解析 `/W2` 竖排度量（`c [w1_y v_x v_y ...]` 或
/// `c_first c_last w1_y v_x v_y`），完整保留垂直位移与位置向量 `(v_x, v_y)`；
/// `v_x`/`v_y` 用于估算竖排字形相对文本位置的起点偏移。
fn parse_cid_vertical_metrics(
    doc: &Document,
    array: &[Object],
    codec: &FontCodec,
    out: &mut HashMap<char, VerticalGlyphMetric>,
) {
    let mut i = 0usize;
    while i < array.len() {
        let Some(first) = object_number(doc, &array[i]).map(|v| v.round() as i64) else {
            i += 1;
            continue;
        };
        if i + 1 >= array.len() {
            break;
        }
        let next = deref_or(doc, &array[i + 1]);
        if let Ok(list) = next.as_array() {
            let mut cid = first;
            let mut j = 0usize;
            while j + 2 < list.len() {
                if let Some(w1_y) = object_number(doc, &list[j]) {
                    let v_x = object_number(doc, &list[j + 1]).unwrap_or(f64::NAN);
                    let v_y = object_number(doc, &list[j + 2]).unwrap_or(f64::NAN);
                    add_cid_vertical_metric(codec, cid, w1_y, v_x, v_y, out);
                }
                cid += 1;
                j += 3;
            }
            i += 2;
        } else if i + 4 < array.len() {
            let Some(last) = object_number(doc, &array[i + 1]).map(|v| v.round() as i64) else {
                i += 1;
                continue;
            };
            if let Some(w1_y) = object_number(doc, &array[i + 2]) {
                let v_x = object_number(doc, &array[i + 3]).unwrap_or(f64::NAN);
                let v_y = object_number(doc, &array[i + 4]).unwrap_or(f64::NAN);
                if last >= first && last.saturating_sub(first) <= 0xFFFF {
                    for cid in first..=last {
                        add_cid_vertical_metric(codec, cid, w1_y, v_x, v_y, out);
                    }
                }
            }
            i += 5;
        } else {
            break;
        }
    }
}

/// 读取 PDF 字体自带的字宽表（简单字体 `/Widths`、Type0 `/W`/`/DW`），
/// 竖排字体同时读取 `/W2`/`/DW2`；缺失时返回空表，由 Helvetica/CJK 近似估算兜底。
fn font_metrics(doc: &Document, font: &Dictionary, codec: &FontCodec) -> FontMetrics {
    let subtype = font
        .get(b"Subtype")
        .ok()
        .and_then(|o| o.as_name().ok())
        .map(|n| n.to_ascii_lowercase());
    let base = font
        .get(b"BaseFont")
        .ok()
        .and_then(|o| o.as_name().ok())
        .map(|n| String::from_utf8_lossy(n).to_ascii_lowercase())
        .unwrap_or_default();
    let mut metrics = FontMetrics::default();
    let is_type0 = subtype.as_deref() == Some(&b"type0"[..]);
    metrics.is_type0 = is_type0;
    read_font_ascent(doc, font, is_type0, &mut metrics);
    if is_type0 {
        metrics.vertical = font_is_vertical(doc, font);
        if let Ok(descendants) = font.get(b"DescendantFonts") {
            if let Ok(array) = deref_or(doc, descendants).as_array() {
                if let Some(first) = array.first() {
                    if let Ok(cid) = deref_or(doc, first).as_dict() {
                        let dw = cid
                            .get(b"DW")
                            .ok()
                            .and_then(|o| object_number(doc, o))
                            .unwrap_or(1000.0)
                            / 1000.0;
                        if dw > 0.0 {
                            metrics.default_width = Some(dw);
                        }
                        if let Ok(w_obj) = cid.get(b"W") {
                            if let Ok(w_array) = deref_or(doc, w_obj).as_array() {
                                parse_cid_widths(doc, w_array, codec, &mut metrics.widths);
                            }
                        }
                        if metrics.vertical {
                            let dw2 = cid
                                .get(b"DW2")
                                .ok()
                                .and_then(|o| deref_or(doc, o).as_array().ok());
                            let default_v_y = dw2
                                .and_then(|arr| arr.first())
                                .and_then(|o| object_number(doc, o))
                                .filter(|value| value.is_finite())
                                .unwrap_or(DEFAULT_DW2_V_Y);
                            let default_w1_y = dw2
                                .and_then(|arr| arr.get(1))
                                .and_then(|o| object_number(doc, o))
                                .filter(|value| value.is_finite())
                                .unwrap_or(DEFAULT_DW2_W1_Y);
                            let default_width = default_w1_y.abs() / 1000.0;
                            metrics.default_vertical_width = Some(if default_width.is_finite() {
                                default_width
                            } else {
                                1.0
                            });
                            metrics.default_vertical_v_y = Some(if default_v_y.is_finite() {
                                default_v_y / 1000.0
                            } else {
                                DEFAULT_DW2_V_Y / 1000.0
                            });
                            if let Ok(w2_obj) = cid.get(b"W2") {
                                if let Ok(w2_array) = deref_or(doc, w2_obj).as_array() {
                                    parse_cid_vertical_metrics(
                                        doc,
                                        w2_array,
                                        codec,
                                        &mut metrics.vertical_metrics,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        return metrics;
    }

    let first_char = font
        .get(b"FirstChar")
        .ok()
        .and_then(|o| object_number(doc, o))
        .map(|v| v.round() as i64);
    let widths = font
        .get(b"Widths")
        .ok()
        .and_then(|o| deref_or(doc, o).as_array().ok());
    if let (Some(first), Some(list)) = (first_char, widths) {
        for (offset, item) in list.iter().enumerate() {
            let code = first + offset as i64;
            if !(0..=255).contains(&code) {
                continue;
            }
            let width = object_number(doc, item).unwrap_or(0.0) / 1000.0;
            if width <= 0.0 {
                continue;
            }
            if let Some(text) = codec.decode(&[code as u8]) {
                for ch in text.chars() {
                    metrics.widths.entry(ch).or_insert(width);
                }
            }
        }
    }
    if let Ok(descriptor) = font.get(b"FontDescriptor") {
        if let Ok(dict) = deref_or(doc, descriptor).as_dict() {
            if let Some(missing) = dict
                .get(b"MissingWidth")
                .ok()
                .and_then(|o| object_number(doc, o))
            {
                if missing > 0.0 {
                    metrics.default_width = Some(missing / 1000.0);
                }
            }
        }
    }
    if base.contains("courier") {
        metrics.monospace = true;
    }
    metrics
}

fn page_font_metrics(
    doc: &Document,
    page_id: ObjectId,
    codecs: &BTreeMap<Vec<u8>, FontCodec>,
) -> BTreeMap<Vec<u8>, FontMetrics> {
    let mut out = BTreeMap::new();
    if let Ok(fonts) = doc.get_page_fonts(page_id) {
        for (name, dict) in fonts {
            if let Some(codec) = codecs.get(&name) {
                out.insert(name, font_metrics(doc, dict, codec));
            }
        }
    }
    out
}

enum ShowKind {
    Single,
    Array,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FallbackKind {
    Helvetica(&'static str),
    CjkUcs2,
    CjkUtf16,
    CjkUcs2Vertical,
    CjkUtf16Vertical,
}

impl FallbackKind {
    fn is_vertical(&self) -> bool {
        matches!(self, Self::CjkUcs2Vertical | Self::CjkUtf16Vertical)
    }

    fn encode(&self, text: &str) -> Vec<u8> {
        match self {
            Self::Helvetica(_) => {
                let (bytes, _, _) = encoding_rs::WINDOWS_1252.encode(text);
                bytes.into_owned()
            }
            Self::CjkUcs2 | Self::CjkUcs2Vertical => {
                let mut out = Vec::with_capacity(text.len() * 2);
                for ch in text.chars() {
                    let code = if (ch as u32) <= 0xFFFF {
                        ch as u32
                    } else {
                        u32::from('?')
                    };
                    out.extend_from_slice(&(code as u16).to_be_bytes());
                }
                out
            }
            Self::CjkUtf16 | Self::CjkUtf16Vertical => {
                let mut out = Vec::with_capacity(text.len() * 2);
                for unit in text.encode_utf16() {
                    out.extend_from_slice(&unit.to_be_bytes());
                }
                out
            }
        }
    }
}

fn helvetica_variant(base_font: Option<&[u8]>) -> &'static str {
    let lower = base_font
        .map(|b| String::from_utf8_lossy(b).to_ascii_lowercase())
        .unwrap_or_default();
    let bold = lower.contains("bold");
    let italic = lower.contains("italic") || lower.contains("oblique");
    match (bold, italic) {
        (true, true) => "Helvetica-BoldOblique",
        (true, false) => "Helvetica-Bold",
        (false, true) => "Helvetica-Oblique",
        (false, false) => "Helvetica",
    }
}

fn cjk_fallback_kind(text: &str, vertical: bool) -> FallbackKind {
    if text.chars().all(|ch| u32::from(ch) <= 0xFFFF) {
        if vertical {
            FallbackKind::CjkUcs2Vertical
        } else {
            FallbackKind::CjkUcs2
        }
    } else if vertical {
        FallbackKind::CjkUtf16Vertical
    } else {
        FallbackKind::CjkUtf16
    }
}

fn fallback_encoding(
    text: &str,
    base_font: Option<&[u8]>,
    vertical: bool,
) -> (FallbackKind, Vec<u8>) {
    // 竖排原字体的译文必须继续沿文本空间 -y 排布；Helvetica 无法竖排，
    // 因此即使译文可编码为 WinAnsi 也使用带 -V CMap 的垂直中文 CID 字体。
    if vertical {
        let kind = cjk_fallback_kind(text, true);
        return (kind, kind.encode(text));
    }
    let (bytes, _, had_unmappable) = encoding_rs::WINDOWS_1252.encode(text);
    if !had_unmappable {
        let kind = FallbackKind::Helvetica(helvetica_variant(base_font));
        return (kind, bytes.into_owned());
    }
    let kind = cjk_fallback_kind(text, false);
    (kind, kind.encode(text))
}

/// 字号缩放下限：低于原字号 60% 时不再继续缩小，改为保留最小字号并给出
/// 溢出风险警告。仅在无法确认安全换行区域（旋转/竖排/下方行距不足等）时才退到只缩放。
const MIN_FONT_SCALE: f64 = 0.6;
/// 宽度估算保留 2% 安全余量，避免不同阅读器字宽取整造成贴边裁切。
const WIDTH_SAFETY: f64 = 0.98;
/// 保守自动换行的上限折行数：最多在原单行下方新增 3 行，避免极端长译文无限向下铺开。
const MAX_WRAP_LINES: usize = 4;
/// 相邻行基线之间的最小行距倍数（相对当前有效字号），低于此值说明行距过密，不换行。
const MIN_WRAP_LEADING_EM: f64 = 1.35;

/// Helvetica 标准字宽（ASCII 32..=126，单位 1/1000 em）。
/// 仅用于版式估算，不改变 PDF 字体资源；其它字符使用保守近似。
const HELVETICA_ASCII_WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, // 32..41
    389, 584, 278, 333, 278, 278, 556, 556, 556, 556, // 42..51
    556, 556, 556, 556, 556, 556, 278, 278, 584, 584, // 52..61
    584, 556, 1015, 667, 667, 722, 722, 667, 611, 778, // 62..71
    722, 278, 500, 667, 556, 833, 722, 778, 667, 778, // 72..81
    722, 667, 611, 722, 667, 944, 667, 667, 611, 278, // 82..91
    278, 278, 469, 556, 333, 556, 556, 500, 556, 556, // 92..101
    278, 556, 556, 222, 222, 500, 222, 833, 556, 556, // 102..111
    556, 556, 333, 500, 278, 556, 500, 722, 500, 500, // 112..121
    500, 334, 260, 334, 584, // 122..126
];

fn is_wide_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFD
    )
}

impl FontCodec {
    fn is_type0(&self) -> bool {
        matches!(
            self,
            Self::Utf16Be | Self::Legacy(_) | Self::ToUnicode { code_len: 2.., .. }
        )
    }
}

fn char_width_em(ch: char, fallback: Option<FallbackKind>) -> f64 {
    match fallback {
        Some(FallbackKind::Helvetica(_)) => {
            let code = ch as u32;
            if (32..=126).contains(&code) {
                f64::from(HELVETICA_ASCII_WIDTHS[(code - 32) as usize]) / 1000.0
            } else if is_wide_char(ch) {
                1.0
            } else {
                0.556
            }
        }
        Some(FallbackKind::CjkUcs2) | Some(FallbackKind::CjkUtf16) => {
            if ch.is_ascii() {
                0.5
            } else {
                1.0
            }
        }
        // 竖排标准 CJK 替代字体按全角 1em 前进，ASCII 保持直立并与
        // 其它字符同列等距，避免半角前进导致字形在列内上下重叠。
        Some(FallbackKind::CjkUcs2Vertical) | Some(FallbackKind::CjkUtf16Vertical) => 1.0,
        None => {
            let code = ch as u32;
            if (32..=126).contains(&code) {
                f64::from(HELVETICA_ASCII_WIDTHS[(code - 32) as usize]) / 1000.0
            } else if is_wide_char(ch) {
                1.0
            } else {
                0.556
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct FontMetrics {
    widths: HashMap<char, f64>,
    default_width: Option<f64>,
    vertical_metrics: HashMap<char, VerticalGlyphMetric>,
    default_vertical_width: Option<f64>,
    default_vertical_v_y: Option<f64>,
    ascent_em: Option<f64>,
    vertical: bool,
    monospace: bool,
    is_type0: bool,
}

/// 从 `/FontDescriptor`（简单字体直接挂在字体字典上，Type0 挂在其 `/DescendantFonts`
/// 首个 CIDFont 上）读取字体 ascent（`/Ascent`，缺失时回退 `/FontBBox` 顶边 ymax）。
/// 单位从 1/1000 em 换算为 em；明显越界或非有限值忽略，由默认近似值兜底。
fn read_font_ascent(doc: &Document, font: &Dictionary, is_type0: bool, metrics: &mut FontMetrics) {
    let descriptor_obj = if is_type0 {
        font.get(b"DescendantFonts")
            .ok()
            .and_then(|obj| deref_or(doc, obj).as_array().ok())
            .and_then(|array| array.first())
            .and_then(|first| deref_or(doc, first).as_dict().ok())
            .and_then(|cid| cid.get(b"FontDescriptor").ok())
    } else {
        font.get(b"FontDescriptor").ok()
    };
    let Some(dict) = descriptor_obj.and_then(|obj| deref_or(doc, obj).as_dict().ok()) else {
        return;
    };
    if let Some(ascent) = dict
        .get(b"Ascent")
        .ok()
        .and_then(|o| object_number(doc, o))
        .filter(|value| value.is_finite() && (100.0..=2500.0).contains(value))
    {
        metrics.ascent_em = Some(ascent / 1000.0);
    } else if let Some(ymax) = dict
        .get(b"FontBBox")
        .ok()
        .and_then(|obj| deref_or(doc, obj).as_array().ok())
        .and_then(|array| array.get(3))
        .and_then(|o| object_number(doc, o))
        .filter(|value| value.is_finite() && (200.0..=2500.0).contains(value))
    {
        metrics.ascent_em = Some(ymax / 1000.0);
    }
}

impl FontMetrics {
    fn horizontal_width_em(&self, ch: char) -> Option<f64> {
        if let Some(width) = self.widths.get(&ch) {
            return Some(*width);
        }
        if self.monospace {
            return Some(if is_wide_char(ch) { 1.0 } else { 0.6 });
        }
        self.default_width
    }

    /// 竖排字符的完整度量：优先 `/W2`，缺失时按 `/DW2` 与水平字宽推导
    /// （默认 `v_x` 为水平前进宽度的一半，符合 ISO 32000 9.7.4.3）。
    fn vertical_glyph_metric(&self, ch: char) -> VerticalGlyphMetric {
        if let Some(metric) = self.vertical_metrics.get(&ch) {
            return *metric;
        }
        let advance_em = self.default_vertical_width.unwrap_or(1.0);
        let horizontal_width = self.horizontal_width_em(ch).unwrap_or(1.0);
        VerticalGlyphMetric {
            advance_em,
            v_x_em: horizontal_width * 0.5,
            v_y_em: self
                .default_vertical_v_y
                .unwrap_or(DEFAULT_DW2_V_Y / 1000.0),
        }
    }

    fn width_em(&self, ch: char) -> Option<f64> {
        if self.vertical {
            return Some(self.vertical_glyph_metric(ch).advance_em);
        }
        self.horizontal_width_em(ch)
    }

    fn ascent_em(&self) -> f64 {
        self.ascent_em.unwrap_or(DEFAULT_VERTICAL_ASCENT_EM)
    }
}

/// 竖排字形盒相对文本位置（竖排原点，origin 1）的起点偏移。
/// 位置向量 `v = (v_x, v_y)` 从水平原点指向竖排原点；水平基线原点位于
/// 文本位置左侧 `v_x`、下方 `v_y`，字形盒顶边位于 `ascent - v_y`。
/// 返回字形盒左上角在用户空间中的坐标；水平文本原样返回文本位置。
fn vertical_box_start(
    matrix: [f64; 6],
    font_size: f64,
    vertical: bool,
    metrics: Option<&FontMetrics>,
    first_char: Option<char>,
) -> (f64, f64) {
    if !vertical || !font_size.is_finite() || !matrix.iter().all(|value| value.is_finite()) {
        return (matrix[4], matrix[5]);
    }
    let Some(ch) = first_char else {
        return (matrix[4], matrix[5]);
    };
    let default_metric = VerticalGlyphMetric {
        advance_em: 1.0,
        v_x_em: 0.5,
        v_y_em: DEFAULT_DW2_V_Y / 1000.0,
    };
    let ascent_em = metrics.map_or(DEFAULT_VERTICAL_ASCENT_EM, FontMetrics::ascent_em);
    let metric = metrics
        .map(|m| m.vertical_glyph_metric(ch))
        .unwrap_or(default_metric);
    let off_x_em = -metric.v_x_em;
    let off_y_em = ascent_em - metric.v_y_em;
    let dx = font_size * (matrix[0] * off_x_em + matrix[2] * off_y_em);
    let dy = font_size * (matrix[1] * off_x_em + matrix[3] * off_y_em);
    if dx.is_finite() && dy.is_finite() {
        (matrix[4] + dx, matrix[5] + dy)
    } else {
        (matrix[4], matrix[5])
    }
}

/// 竖排文本首尾字符位置向量不同导致的总长度修正（em）：
/// 首字符起点按 `v_y_first` 平移后，尾字符的底边相应按 `v_y_last - v_y_first`
/// 伸缩，保持整体字形盒包围范围。
fn vertical_box_adjust_em(text: &str, metrics: Option<&FontMetrics>) -> f64 {
    let Some(metrics) = metrics.filter(|m| m.vertical) else {
        return 0.0;
    };
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return 0.0;
    };
    let last = chars.next_back().unwrap_or(first);
    let first_v_y = metrics.vertical_glyph_metric(first).v_y_em;
    let last_v_y = metrics.vertical_glyph_metric(last).v_y_em;
    let adjust = last_v_y - first_v_y;
    if adjust.is_finite() {
        adjust
    } else {
        0.0
    }
}

/// 计算文本前进方向（用户空间单位向量）与方向缩放。
/// 水平字体沿文本空间 +x（`matrix[0..2]`）；竖排字体沿文本空间 -y
/// （默认 `w1_y = -1000`，在用户空间中随 `matrix[2..4]` 反向推进）。
fn advance_direction(matrix: [f64; 6], vertical: bool) -> Option<(f64, f64, f64)> {
    if !matrix.iter().all(|value| value.is_finite()) {
        return None;
    }
    let (raw_x, raw_y) = if vertical {
        (-matrix[2], -matrix[3])
    } else {
        (matrix[0], matrix[1])
    };
    let scale = (raw_x * raw_x + raw_y * raw_y).sqrt();
    if !scale.is_finite() || scale <= 0.01 {
        return None;
    }
    let dx = raw_x / scale;
    let dy = raw_y / scale;
    if !dx.is_finite() || !dy.is_finite() {
        return None;
    }
    Some((dx, dy, scale))
}

fn deref_or<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    match doc.dereference(obj) {
        Ok((_, value)) => value,
        Err(_) => obj,
    }
}

/// 文本间距与水平缩放参数（ISO 32000 9.3.3）：字距 `Tc`、词距 `Tw`（仅作用于未编码
/// 为双字节字符的 0x20 空格）与水平缩放 `Tz`（百分数）。三者都属于图形状态（随
/// `q/Q` 保存恢复）。竖排字体不适用词距 `Tw`，水平缩放按 1.0 处理（竖排前进方向由 `/W2` 决定）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct TextSpacing {
    char_spacing: f64,
    word_spacing: f64,
    horizontal_scaling: f64,
}

impl Default for TextSpacing {
    fn default() -> Self {
        Self {
            char_spacing: 0.0,
            word_spacing: 0.0,
            horizontal_scaling: 1.0,
        }
    }
}

impl TextSpacing {
    fn sanitized(char_spacing: f64, word_spacing: f64, horizontal_scaling_pct: f64) -> Self {
        let finite_or_zero = |v: f64| if v.is_finite() { v } else { 0.0 };
        let th = horizontal_scaling_pct / 100.0;
        Self {
            char_spacing: finite_or_zero(char_spacing).clamp(-1000.0, 1000.0),
            word_spacing: finite_or_zero(word_spacing).clamp(-1000.0, 1000.0),
            horizontal_scaling: if th.is_finite() && (0.05..=20.0).contains(&th) {
                th
            } else {
                1.0
            },
        }
    }
}

/// 把文本宽度拆为「随字号缩放的字宽部分（em 之和）」与「绝对间距部分（文本空间 pt）」。
/// `Tc`/`Tw` 是文本空间绝对值，不随 `Tf` 字号变化；`Tw` 只作用于单字节 0x20 空格。
fn text_advance_parts(
    text: &str,
    fallback: Option<FallbackKind>,
    metrics: Option<&FontMetrics>,
    spacing: TextSpacing,
    is_type0: bool,
) -> (f64, f64) {
    let mut em_sum = 0.0;
    let mut char_count = 0usize;
    let mut spaces = 0usize;
    for ch in text.chars() {
        em_sum += metrics
            .and_then(|m| m.width_em(ch))
            .unwrap_or_else(|| char_width_em(ch, fallback));
        char_count += 1;
        if ch == ' ' && !is_type0 {
            spaces += 1;
        }
    }
    let fixed = spacing.char_spacing * char_count as f64 + spacing.word_spacing * spaces as f64;
    (em_sum, fixed)
}

fn text_is_type0(fallback: Option<FallbackKind>, metrics: Option<&FontMetrics>) -> bool {
    metrics.map_or(
        matches!(
            fallback,
            Some(FallbackKind::CjkUcs2 | FallbackKind::CjkUtf16)
        ),
        |m| m.is_type0,
    )
}

/// 估算文本在用户空间前进方向上的长度（pt）。
/// `font_size` 为 Tf 字号，`direction_scale` 为 `Tm*CTM` 沿前进方向的缩放系数；
/// 用户空间宽度 = `(Σ字宽em * font_size + 绝对间距) * Th * direction_scale`。
/// 竖排字体沿文本空间 -y 推进，不使用 `Tz`，也不适用 `Tw`。
fn estimate_text_width(
    text: &str,
    font_size: f64,
    direction_scale: f64,
    fallback: Option<FallbackKind>,
    metrics: Option<&FontMetrics>,
    spacing: TextSpacing,
) -> f64 {
    let is_type0 = text_is_type0(fallback, metrics);
    let (em_sum, fixed) = text_advance_parts(text, fallback, metrics, spacing, is_type0);
    if metrics.is_some_and(|m| m.vertical) {
        (em_sum * font_size + spacing.char_spacing * text.chars().count() as f64) * direction_scale
    } else {
        (em_sum * font_size + fixed) * spacing.horizontal_scaling * direction_scale
    }
}

/// 估算文本包围范围：在前进宽度基础上计入竖排首尾字符位置向量修正。
fn estimate_text_extent(
    text: &str,
    font_size: f64,
    direction_scale: f64,
    fallback: Option<FallbackKind>,
    metrics: Option<&FontMetrics>,
    spacing: TextSpacing,
) -> f64 {
    estimate_text_width(text, font_size, direction_scale, fallback, metrics, spacing)
        + vertical_box_adjust_em(text, metrics) * font_size * direction_scale
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TextFit {
    scale: f64,
    overflow: bool,
}

/// 页面用户空间边界（CropBox 优先，缺失时回退到 MediaBox）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct PageBox {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

/// 沿文本前进方向估算当前行到页面边界的可用距离，返回字号缩放比例。
/// 水平/旋转/斜排文本以 `matrix[0..2]` 为前进方向；竖排字体（垂直 CMap）
/// 沿文本空间 -y 推进，以 `-matrix[2..4]` 为前进方向；起点按首字符的
/// `/W2` 位置向量 `(v_x, v_y)` 偏移到字形盒左上角，再沿该方向射线与页面盒
/// 边界求交；缺少有效页面边界或起点不在页面盒内时返回 None（保持原样）。
fn fit_text_scale(
    text: &str,
    font_size: f64,
    matrix: [f64; 6],
    page_box: Option<PageBox>,
    fallback: Option<FallbackKind>,
    metrics: Option<&FontMetrics>,
    spacing: TextSpacing,
) -> Option<TextFit> {
    if !font_size.is_finite() || font_size <= 0.0 {
        return None;
    }
    let bounds = page_box?;
    let vertical =
        metrics.is_some_and(|m| m.vertical) || fallback.is_some_and(|kind| kind.is_vertical());
    let (dx, dy, direction_scale) = advance_direction(matrix, vertical)?;
    let (start_x, start_y) =
        vertical_box_start(matrix, font_size, vertical, metrics, text.chars().next());
    if start_x < bounds.min_x - 0.01
        || start_x > bounds.max_x + 0.01
        || start_y < bounds.min_y - 0.01
        || start_y > bounds.max_y + 0.01
    {
        return None;
    }
    const AXIS_EPSILON: f64 = 1e-6;
    let mut distance = f64::INFINITY;
    if dx > AXIS_EPSILON {
        distance = distance.min((bounds.max_x - start_x) / dx);
    } else if dx < -AXIS_EPSILON {
        distance = distance.min((bounds.min_x - start_x) / dx);
    }
    if dy > AXIS_EPSILON {
        distance = distance.min((bounds.max_y - start_y) / dy);
    } else if dy < -AXIS_EPSILON {
        distance = distance.min((bounds.min_y - start_y) / dy);
    }
    if !distance.is_finite() || distance <= 1.0 {
        return None;
    }
    // 预留页面边缘安全余量；即使原文本身已超出页面，也按页面可用宽度缩小译文。
    let limit = distance * WIDTH_SAFETY;
    if limit <= 1.0 {
        return None;
    }
    let width = estimate_text_extent(text, font_size, direction_scale, fallback, metrics, spacing);
    if !width.is_finite() {
        return None;
    }
    if width <= limit + 0.01 {
        return Some(TextFit {
            scale: 1.0,
            overflow: false,
        });
    }
    // Tc/Tw 是绝对间距，不随 Tf 字号缩放：width(r) = glyph_part * r + spacing_part，
    // 用线性关系反解字号比例，避免按整体比例缩放后仍因 Tc 超宽。
    let is_vertical = metrics.is_some_and(|m| m.vertical);
    let is_type0 = text_is_type0(fallback, metrics);
    let (em_sum, fixed) = text_advance_parts(text, fallback, metrics, spacing, is_type0);
    let th = if is_vertical {
        1.0
    } else {
        spacing.horizontal_scaling
    };
    let glyph_part =
        (em_sum + vertical_box_adjust_em(text, metrics)) * font_size * th * direction_scale;
    let spacing_part = if is_vertical {
        spacing.char_spacing * text.chars().count() as f64 * direction_scale
    } else {
        fixed * th * direction_scale
    };
    let ratio = if glyph_part > 0.0 {
        ((limit - spacing_part) / glyph_part).max(0.0)
    } else {
        0.0
    };
    let overflow = ratio < MIN_FONT_SCALE;
    Some(TextFit {
        scale: ratio.clamp(MIN_FONT_SCALE, 1.0),
        overflow,
    })
}

/// 保守自动换行方案：每一行在用户空间从原行起点沿局部 x 方向排布，
/// 第 `k` 行基线相对原行基线沿文本局部 -y 下移 `k * line_step`。
#[derive(Default)]
struct OpInsertion {
    prefix: Vec<Operation>,
    suffix: Vec<Operation>,
    /// 若设置，用该操作替换原显示操作（例如折行第 0 行或保留前进量的纯数字 TJ）。
    replacement: Option<Operation>,
}

impl OpInsertion {
    fn from_pair(prefix: Option<Operation>, suffix: Option<Operation>) -> Self {
        Self {
            prefix: prefix.into_iter().collect(),
            suffix: suffix.into_iter().collect(),
            replacement: None,
        }
    }
}

struct WrapPlan {
    lines: Vec<String>,
    line_step: f64,
    scale: f64,
}

/// 行首禁则标点（不允许出现在新行行首的收尾标点）。
fn is_closing_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '？'
            | '！'
            | '）'
            | '】'
            | '》'
            | '”'
            | '’'
            | ','
            | '.'
            | ';'
            | ':'
            | '?'
            | '!'
            | ')'
            | ']'
            | '}'
    )
}

fn is_opening_punctuation(ch: char) -> bool {
    matches!(ch, '（' | '【' | '《' | '“' | '‘' | '(' | '[' | '{')
}

/// 按给定行宽把文本贪心折行：
///
/// - 拉丁文本只在空白边界换行，绝不从单词中间硬断；
/// - CJK/全角字符之间允许换行，并遵循行首收尾标点、行尾开括号的禁则；
/// - 最多折成 `max_lines` 行，超过或单字/单词放不下返回 None。
fn greedy_wrap_lines(
    text: &str,
    max_width: f64,
    char_widths: &[f64],
    max_lines: usize,
) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() != char_widths.len() || max_lines < 2 {
        return None;
    }
    let mut prefix = Vec::with_capacity(chars.len() + 1);
    prefix.push(0.0f64);
    for w in char_widths {
        if !w.is_finite() || *w < 0.0 {
            return None;
        }
        prefix.push(prefix.last().copied().unwrap_or(0.0) + w);
    }

    let skip_ws = |mut idx: usize| -> usize {
        while idx < chars.len() && chars[idx].is_whitespace() {
            idx += 1;
        }
        idx
    };

    let mut lines: Vec<String> = Vec::new();
    let mut start = skip_ws(0);
    while start < chars.len() {
        if lines.len() >= max_lines {
            return None;
        }
        // 能放下的最右字符位置 end（不含）
        let mut end = start;
        while end < chars.len() && prefix[end + 1] - prefix[start] <= max_width {
            end += 1;
        }
        if end == start {
            // 第一个非空白字符本身就超宽，行宽不足以安全换行。
            return None;
        }
        if end == chars.len() {
            let line: String = chars[start..end].iter().collect();
            let trimmed = line.trim_end();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_string());
            }
            break;
        }

        // 优先选择空白断点，其次 CJK/全角字符边界；均不得违反标点禁则。
        let valid_break = |b: usize| -> bool {
            if b <= start || b >= chars.len() {
                return false;
            }
            if is_closing_punctuation(chars[b]) || is_opening_punctuation(chars[b - 1]) {
                return false;
            }
            chars[b - 1].is_whitespace() || is_wide_char(chars[b - 1]) || is_wide_char(chars[b])
        };
        let is_ws_break = |b: usize| {
            b > start && b < chars.len() && chars[b - 1].is_whitespace() && valid_break(b)
        };

        let ws_break = (start + 1..=end).rev().find(|&b| is_ws_break(b));
        let chosen = ws_break.or_else(|| (start + 1..=end).rev().find(|&b| valid_break(b)));
        let Some(b) = chosen else {
            // 该段内没有合法断点（例如超长英文单词超出可用行宽），不换行。
            return None;
        };
        let line: String = chars[start..b].iter().collect();
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            return None;
        }
        lines.push(trimmed.to_string());
        start = skip_ws(b);
    }

    if lines.len() < 2 || lines.len() > max_lines {
        return None;
    }
    Some(lines)
}

/// 用户空间中的水平文本障碍物矩形（含上下字形高度），用于验证折行后不压到任何其它文字。
struct TextObstacle {
    x0: f64,
    x1: f64,
    y_top: f64,
    y_bottom: f64,
}

fn obstacles_collide(
    rect_left: f64,
    rect_right: f64,
    rect_top: f64,
    rect_bottom: f64,
    obstacles: &[TextObstacle],
) -> bool {
    const TOUCH_EPS: f64 = 0.5;
    obstacles.iter().any(|o| {
        o.x1 > rect_left + TOUCH_EPS
            && o.x0 < rect_right - TOUCH_EPS
            && o.y_bottom < rect_top - TOUCH_EPS
            && o.y_top > rect_bottom + TOUCH_EPS
    })
}

fn text_ascent_em(metrics: Option<&FontMetrics>, fallback: Option<FallbackKind>) -> f64 {
    if let Some(m) = metrics {
        return m.ascent_em().clamp(0.5, 1.5);
    }
    match fallback {
        Some(FallbackKind::CjkUcs2 | FallbackKind::CjkUtf16) => 0.88,
        _ => 0.9,
    }
}

/// 页面细线框约束（表格框线/分隔线/栏线）：
/// - `h_lines`：细水平线（厚度 ≤ 3pt，长度 ≥ 20pt）的 `(x0, x1, y)`；
/// - `v_lines`：细垂直线（厚度 ≤ 3pt，高度 ≥ 20pt）的 `(x, y0, y1)`。
#[derive(Default)]
struct PageRules {
    h_lines: Vec<(f64, f64, f64)>,
    v_lines: Vec<(f64, f64, f64)>,
}

/// 扫描页面内容流中的矢量路径绘制操作，提取表格/分栏的细水平线与细垂直线。
/// 忽略大面积背景填充与整页外框，避免把页面装饰误判为单元格边界。
fn collect_page_rules(content: &Content<Vec<Operation>>, page_box: Option<PageBox>) -> PageRules {
    let mut rules = PageRules::default();
    let mut ctm = IDENTITY;
    let mut ctm_stack: Vec<[f64; 6]> = Vec::new();
    let mut path_min = [f64::INFINITY; 2];
    let mut path_max = [f64::NEG_INFINITY; 2];

    let add_point = |x: f64, y: f64, ctm: &[f64; 6], min: &mut [f64; 2], max: &mut [f64; 2]| {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let ux = ctm[0] * x + ctm[2] * y + ctm[4];
        let uy = ctm[1] * x + ctm[3] * y + ctm[5];
        if ux.is_finite() && uy.is_finite() {
            min[0] = min[0].min(ux);
            min[1] = min[1].min(uy);
            max[0] = max[0].max(ux);
            max[1] = max[1].max(uy);
        }
    };

    let record_rect = |min: [f64; 2], max: [f64; 2], rules: &mut PageRules| {
        if !min[0].is_finite() || !max[0].is_finite() {
            return;
        }
        let w = max[0] - min[0];
        let h = max[1] - min[1];
        if w < 0.0 || h < 0.0 || !w.is_finite() || !h.is_finite() {
            return;
        }
        if let Some(pb) = page_box {
            let page_w = (pb.max_x - pb.min_x).max(1.0);
            let page_h = (pb.max_y - pb.min_y).max(1.0);
            // 忽略整页边框或背景块（宽度接近整页的横线若为页眉/页脚装饰可能误伤，不忽略细横线；仅忽略宽大色块）
            if w > page_w * 0.9 && h > page_h * 0.4 {
                return;
            }
        }
        if h <= 3.0 && w >= 20.0 {
            rules
                .h_lines
                .push((min[0], max[0], (min[1] + max[1]) * 0.5));
        } else if w <= 3.0 && h >= 20.0 {
            rules
                .v_lines
                .push(((min[0] + max[0]) * 0.5, min[1], max[1]));
        }
    };

    for op in &content.operations {
        match op.operator.as_str() {
            "q" => ctm_stack.push(ctm),
            "Q" => ctm = ctm_stack.pop().unwrap_or(IDENTITY),
            "cm" => {
                if let Some(m) = operand_matrix(op) {
                    ctm = matrix_mul(m, ctm);
                }
            }
            "m" | "l" => {
                if op.operands.len() >= 2 {
                    if let (Some(x), Some(y)) = (
                        op.operands.first().and_then(operand_number),
                        op.operands.get(1).and_then(operand_number),
                    ) {
                        add_point(x, y, &ctm, &mut path_min, &mut path_max);
                    }
                }
            }
            "re" => {
                if op.operands.len() >= 4 {
                    let vals: Vec<f64> =
                        op.operands[..4].iter().filter_map(operand_number).collect();
                    if vals.len() == 4 {
                        let (x, y, w, h) = (vals[0], vals[1], vals[2], vals[3]);
                        add_point(x, y, &ctm, &mut path_min, &mut path_max);
                        add_point(x + w, y + h, &ctm, &mut path_min, &mut path_max);
                    }
                }
            }
            "c" | "v" | "y" => {
                for pair in op.operands.chunks(2) {
                    if pair.len() == 2 {
                        if let (Some(x), Some(y)) =
                            (operand_number(&pair[0]), operand_number(&pair[1]))
                        {
                            add_point(x, y, &ctm, &mut path_min, &mut path_max);
                        }
                    }
                }
            }
            "h" => {
                // closepath 不改变包围盒上限（起止点已在 path_min/max 内）
            }
            "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" => {
                // 对纯路径线段，包围盒用所有顶点准确计算；带曲线的路径用控制点近似（只会略大，偏保守）。
                record_rect(path_min, path_max, &mut rules);
                path_min = [f64::INFINITY; 2];
                path_max = [f64::NEG_INFINITY; 2];
            }
            "n" => {
                path_min = [f64::INFINITY; 2];
                path_max = [f64::NEG_INFINITY; 2];
            }
            _ => {}
        }
    }
    rules
}

/// 保守自动换行规划：只处理页面未旋转（/Rotate = 0）且文本沿用户空间 +x 水平正向排布的文本
/// （Tagged PDF 在调用侧已排除，以免拆乱 StructTree 的 ActualText 映射）。依次尝试原字号（1.0）
/// 及 0.9/0.8/0.7/0.6 比例，选择第一个满足以下全部条件的方案：
///
/// 1. 折行数为 2..=MAX_WRAP_LINES，每行估算宽度不超过可用行宽；
/// 2. 第 1..N 行（新增行）的包围矩形不与页面上任何其它文本障碍物相交（第 0 行保持在原位置不动）；
/// 3. 所有行完整落在页面 CropBox/MediaBox 内部，且不跨越下方最近的横向表格线/下边框；
/// 4. 新行之间以及与下方最近同栏文本之间均保持不小于最小行距的统一行距，不挤入原有行距造成交错。
///
/// Tc/Tw 为绝对间距不随 Tf 字号缩小，字宽部分随字号比例缩放。
#[allow(clippy::too_many_arguments)]
fn plan_conservative_wrap(
    text: &str,
    font_size: f64,
    matrix: [f64; 6],
    page_box: Option<PageBox>,
    fallback: Option<FallbackKind>,
    metrics: Option<&FontMetrics>,
    spacing: TextSpacing,
    line_width_limit: f64,
    line_step: f64,
    obstacles: &[TextObstacle],
    h_rules: &[(f64, f64, f64)],
    below_pitch: Option<f64>,
    min_row_gap: f64,
) -> Option<WrapPlan> {
    let bounds = page_box?;
    if !font_size.is_finite() || font_size <= 0.0 || !line_step.is_finite() || line_step <= 0.0 {
        return None;
    }
    if !line_width_limit.is_finite() || line_width_limit <= 0.0 {
        return None;
    }
    let direction_scale = (matrix[0] * matrix[0] + matrix[1] * matrix[1]).sqrt();
    if direction_scale <= 0.01
        || matrix[1].abs() > 0.02 * direction_scale
        || matrix[0] <= 0.0
        || matrix[3] <= 0.0
    {
        return None;
    }
    if metrics.is_some_and(|m| m.vertical) || fallback.is_some_and(|k| k.is_vertical()) {
        return None;
    }

    let is_type0 = text_is_type0(fallback, metrics);
    let start_x = matrix[4];
    let baseline_y = matrix[5];
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 2 {
        return None;
    }
    let th = spacing.horizontal_scaling;

    for ratio in [1.0, 0.9, 0.8, 0.7, 0.6] {
        let user_glyph_size = font_size * direction_scale * ratio;
        let user_tc = spacing.char_spacing * direction_scale * th;
        let user_tw = spacing.word_spacing * direction_scale * th;
        let char_widths: Vec<f64> = chars
            .iter()
            .map(|&ch| {
                let w_em = metrics
                    .and_then(|m| m.width_em(ch))
                    .unwrap_or_else(|| char_width_em(ch, fallback));
                (w_em * user_glyph_size
                    + user_tc
                    + if ch == ' ' && !is_type0 { user_tw } else { 0.0 })
                .max(0.0)
            })
            .collect();

        let Some(lines) = greedy_wrap_lines(text, line_width_limit, &char_widths, MAX_WRAP_LINES)
        else {
            continue;
        };
        if line_step < min_row_gap {
            continue;
        }
        // 均匀行距节奏约束：最后一行新增基线与下方最近原文本基线之间也必须保持至少 min_row_gap，
        // 绝不把新行挤进原有行间距中形成疏密交错的排版。
        if let Some(pitch) = below_pitch {
            let last_new_baseline_drop = (lines.len() - 1) as f64 * line_step;
            if last_new_baseline_drop + min_row_gap > pitch + 0.01 {
                continue;
            }
        }

        let ascent = text_ascent_em(metrics, fallback) * user_glyph_size;
        let descent = 0.25 * user_glyph_size;
        // 单元格下边框约束：任何严格低于原行基线的横向框线（含紧贴原行基线的底线）都可能构成单元格下边界。
        // 取这些框线中最接近基线（位置最高）的一条作为下边界，新增行字形底边不得低于它上方安全距离。
        let mut floor_y = bounds.min_y;
        for &(hx0, hx1, hy) in h_rules {
            if hy < baseline_y - 0.5 {
                let crosses = hx1 > start_x + 2.0 && hx0 < start_x + line_width_limit * 0.5;
                if crosses && hy + 0.4 * user_glyph_size > floor_y {
                    floor_y = hy + 0.4 * user_glyph_size;
                }
            }
        }
        let mut all_ok = true;
        for (k, line) in lines.iter().enumerate().skip(1) {
            let y_k = baseline_y - k as f64 * line_step;
            let width = line
                .chars()
                .map(|ch| {
                    let w_em = metrics
                        .and_then(|m| m.width_em(ch))
                        .unwrap_or_else(|| char_width_em(ch, fallback));
                    (w_em * user_glyph_size
                        + user_tc
                        + if ch == ' ' && !is_type0 { user_tw } else { 0.0 })
                    .max(0.0)
                })
                .sum::<f64>();
            if !width.is_finite() || width > line_width_limit + 0.01 {
                all_ok = false;
                break;
            }
            let pad_x = 0.2 * user_glyph_size;
            let left = start_x - pad_x;
            let right = start_x + width + pad_x;
            let top = y_k + ascent;
            let bottom = y_k - descent;
            if left < bounds.min_x || right > bounds.max_x || top > bounds.max_y || bottom < floor_y
            {
                all_ok = false;
                break;
            }
            if obstacles_collide(left, right, top, bottom, obstacles) {
                all_ok = false;
                break;
            }
            // 横向表格线/分隔线不得切入新行的字形高度带（基线下方 descent 到基线上方 ascent 之间）。
            let rule_band_top = y_k + (0.35 * user_glyph_size);
            let rule_band_bottom = y_k - (0.35 * user_glyph_size);
            for &(hx0, hx1, hy) in h_rules {
                let overlap =
                    hx1 > start_x + 1.0 && hx0 < start_x + width.max(user_glyph_size) - 1.0;
                if overlap && hy >= rule_band_bottom && hy <= rule_band_top {
                    all_ok = false;
                    break;
                }
            }
            if !all_ok {
                break;
            }
        }
        if all_ok {
            return Some(WrapPlan {
                lines,
                line_step,
                scale: ratio,
            });
        }
    }
    None
}

/// 提取原显示操作中 `TJ` 数字造成的额外位移（em 为单位；正数把文本拉近即负位移，负数拉开即正位移）。
fn op_tj_kerning_shift(op: &Operation, kind: &ShowKind) -> f64 {
    match kind {
        ShowKind::Single => 0.0,
        ShowKind::Array => match op.operands.last() {
            Some(Object::Array(items)) => items
                .iter()
                .filter_map(operand_number)
                .filter(|v| v.is_finite())
                .map(|num| -num / 1000.0)
                .sum(),
            _ => 0.0,
        },
    }
}

/// 把被折行单元的后续文本显示操作替换为「纯数字 TJ」：
/// 不绘制任何字形，只让 `Tm` 前进与原操作完全相同的距离（含 `Tc`/`Tw`/`TJ` 数字位移），
/// 且保持 `Tlm` 不变（与 `Tj`/`TJ`/`'` 之外的普通显示操作一致）。
/// 把被折行单元的后续文本显示操作替换为「纯数字 TJ」：
/// 不绘制任何字形，只让 `Tm` 前进与原操作完全相同的距离（含 `Tc`/`Tw`/`TJ` 数字位移），
/// 且保持 `Tlm` 不变（`Th` 在 TJ 推进与原字宽推进中同时相乘，计算 `n` 时抵消）。
#[allow(clippy::too_many_arguments)]
fn advance_preserving_show_op(
    text: &str,
    font_size: f64,
    spacing: TextSpacing,
    is_type0: bool,
    kern_shift_em: f64,
    metrics: Option<&FontMetrics>,
    fallback: Option<FallbackKind>,
) -> Option<Operation> {
    let (em_sum, fixed) = text_advance_parts(text, fallback, metrics, spacing, is_type0);
    let advance_local = em_sum * font_size + fixed + kern_shift_em * font_size;
    if !advance_local.is_finite() || font_size <= 0.0 {
        return None;
    }
    let n = -advance_local / font_size * 1000.0;
    if !n.is_finite() {
        return None;
    }
    Some(Operation::new(
        "TJ",
        vec![Object::Array(vec![real_operand(n)])],
    ))
}

fn real_operand(value: f64) -> Object {
    // 保留 4 位小数，保证 Tm/TJ 恢复位置精度到亚像素（远低于 0.001pt）。
    let rounded = (value * 10000.0).round() / 10000.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        Object::Integer(rounded.round() as i64)
    } else {
        Object::Real(rounded as f32)
    }
}

fn matrix_operands(matrix: [f64; 6]) -> Vec<Object> {
    matrix.iter().map(|&v| real_operand(v)).collect()
}

fn show_string_op(encoded: Vec<u8>, hexadecimal: bool) -> Operation {
    let format = if hexadecimal {
        lopdf::StringFormat::Hexadecimal
    } else {
        lopdf::StringFormat::Literal
    };
    Operation::new("Tj", vec![Object::String(encoded, format)])
}

/// 为单个文本显示操作构造折行写回所需的插入操作（prefix 与 suffix）。
/// 结构约定：调用方把原 `op` 的内容改为 `lines[0]`（位于原行起点），本函数生成：
///
/// - `prefix`：需要时插入缩小字号/替代字体的 `Tf`；
/// - `suffix`：对第 1..N 行依次插入 `Tm(第 k 行矩阵)` + `Tj(第 k 行编码字节)`，
///   随后恢复原 `Tf`（若插入过 `Tf`），最后用 `Tm(tlm_at_op)` + 纯数字 `TJ[n]`
///   把 `Tlm` 与 `Tm` 精确恢复到原操作刚执行完时的状态（后续 `T*`/`Td`/`Tj` 位置零偏移）。
///
/// `restore_advance_local` 为原替换文本（含首尾空白与原文 TJ 字距）在文本空间未乘 `Th` 的总前进量。
#[allow(clippy::too_many_arguments)]
fn build_wrap_insertion(
    tlm_at_op: [f64; 6],
    combined_at_op: [f64; 6],
    font_size: f64,
    wrap_font_name: &[u8],
    original_font_name: Option<&Vec<u8>>,
    original_size_obj: Option<&Object>,
    restore_advance_local: f64,
    lines: &[String],
    line_step: f64,
    scale: f64,
    encode_line: &dyn Fn(&str) -> Option<Vec<u8>>,
    hexadecimal: bool,
    first_kind_array: bool,
) -> Option<OpInsertion> {
    if lines.len() < 2 || !font_size.is_finite() || font_size <= 0.0 {
        return None;
    }
    let mut encoded_rest: Vec<Vec<u8>> = Vec::with_capacity(lines.len() - 1);
    for line in lines.iter().skip(1) {
        let enc = encode_line(line)?;
        if enc.is_empty() {
            return None;
        }
        encoded_rest.push(enc);
    }

    let scaled_size = (font_size * scale) as f32;
    let mut prefix: Vec<Operation> = Vec::new();
    let mut suffix: Vec<Operation> = Vec::new();
    let orig_font_bytes = original_font_name.map(|v| v.as_slice()).unwrap_or(&[]);
    let changed_font_or_size = scale < 0.999 || wrap_font_name != orig_font_bytes;

    if changed_font_or_size {
        if original_font_name.is_none() || original_size_obj.is_none() {
            return None;
        }
        prefix.push(Operation::new(
            "Tf",
            vec![
                Object::Name(wrap_font_name.to_vec()),
                Object::Real(scaled_size),
            ],
        ));
    }

    // 解 C*(dx_local, dy_local) = (0, -line_step)，其中 C 是 combined = CTM×Tm 的 2×2 线性部分，
    // 使得第 k 行基线恰好在用户空间中沿 (0, -k*line_step) 平移（x 方向零漂移，兼容斜切矩阵）。
    let c0 = combined_at_op[0];
    let c2 = combined_at_op[2];
    let det = c0 * combined_at_op[3] - c2 * combined_at_op[1];
    if !det.is_finite() || det.abs() < 1e-6 {
        return None;
    }

    suffix.reserve(encoded_rest.len() * 2 + 4);
    for (idx, encoded) in encoded_rest.into_iter().enumerate() {
        let step = (idx + 1) as f64 * line_step;
        let dx_local = (c2 * step) / det;
        let dy_local = (-c0 * step) / det;
        let line_tm = matrix_mul(matrix_translate(dx_local, dy_local), tlm_at_op);
        if !line_tm.iter().all(|v| v.is_finite()) {
            return None;
        }
        suffix.push(Operation::new("Tm", matrix_operands(line_tm)));
        suffix.push(show_string_op(encoded, hexadecimal));
    }

    if changed_font_or_size {
        if let (Some(orig_font), Some(orig_size)) = (original_font_name, original_size_obj) {
            suffix.push(Operation::new(
                "Tf",
                vec![Object::Name(orig_font.clone()), orig_size.clone()],
            ));
        }
    }

    // 此时字号已恢复原字号 font_size（或未改过字号，本来就是 font_size）。
    // TJ[n] 在局部 x 方向推进 -n/1000*font_size*Th，与 restore_advance_local*Th 相等 -> n = -restore_advance_local/font_size*1000。
    let n = -restore_advance_local / font_size * 1000.0;
    if !n.is_finite() {
        return None;
    }
    suffix.push(Operation::new("Tm", matrix_operands(tlm_at_op)));
    suffix.push(Operation::new(
        "TJ",
        vec![Object::Array(vec![real_operand(n)])],
    ));
    let first_enc = encode_line(&lines[0])?;
    let first_fmt = if hexadecimal {
        lopdf::StringFormat::Hexadecimal
    } else {
        lopdf::StringFormat::Literal
    };
    let replacement = match first_kind_array {
        true => Operation::new(
            "TJ",
            vec![Object::Array(vec![Object::String(first_enc, first_fmt)])],
        ),
        false => Operation::new("Tj", vec![Object::String(first_enc, first_fmt)]),
    };
    Some(OpInsertion {
        prefix,
        suffix,
        replacement: Some(replacement),
    })
}

/// 保守自动换行的上下文参数（避免辅助函数参数过多）。
struct WrapContext<'a> {
    page_box: Option<PageBox>,
    matrix_at_op: [f64; 6],
    tlm_at_op: [f64; 6],
    kind_at_op: ShowKind,
    rules: &'a PageRules,
    page_rotation: i64,
    obstacles: &'a [(usize, TextObstacle)],
    font_size: f64,
    spacing: TextSpacing,
    leading: f64,
    original_font_name: Option<&'a Vec<u8>>,
    original_size_obj: Option<&'a Object>,
    op0_source_text: &'a str,
}

/// 尝试为当前文本显示操作规划并构造保守自动换行插入序列。
/// 只有满足以下条件才返回 Some：
/// - 操作符为 `Tj` 或 `TJ`（`'`/`"` 自带换行动作，不介入）；
/// - 文本沿用户空间 +x 水平正向排布（非旋转、非竖排、非镜像）；
/// - 在可用行宽（页面右边界与同基线右侧邻居共同限定）内可折成 2..=MAX_WRAP_LINES 行；
/// - 每一折行后的行包围矩形都不与页面上其它文本障碍物相交，且完整落在页面盒内。
#[allow(clippy::too_many_arguments)]
fn try_wrap_at_op(
    op: &Operation,
    text: &str,
    own_op_indices: &[usize],
    own_span_advance: f64,
    ctx: &WrapContext<'_>,
    encode_line: &dyn Fn(&str) -> Option<Vec<u8>>,
    hexadecimal: bool,
    fallback: Option<FallbackKind>,
    metrics: Option<&FontMetrics>,
    wrap_font_name: &[u8],
    kern_shift_em: f64,
) -> Option<(OpInsertion, f64)> {
    if !matches!(op.operator.as_str(), "Tj" | "TJ") {
        return None;
    }
    if ctx.page_rotation % 360 != 0 {
        return None;
    }
    if !ctx.font_size.is_finite() || ctx.font_size <= 0.0 {
        return None;
    }
    let bounds = ctx.page_box?;
    let combined = ctx.matrix_at_op;
    let x_scale = (combined[0] * combined[0] + combined[1] * combined[1]).sqrt();
    if x_scale <= 0.01
        || combined[0] <= 0.0
        || combined[1].abs() > 0.02 * x_scale
        || combined[3] <= 0.0
    {
        return None;
    }
    if metrics.is_some_and(|m| m.vertical) || fallback.is_some_and(|k| k.is_vertical()) {
        return None;
    }

    let start_x = combined[4];
    let baseline_y = combined[5];
    if !start_x.is_finite() || !baseline_y.is_finite() {
        return None;
    }
    let effective_size = ctx.font_size * x_scale;

    // 行宽上限：页面右边界安全距离、同基线右侧其它单元起点、竖向表格框线。
    let mut limit = (bounds.max_x - start_x) * WIDTH_SAFETY;
    for (op_idx, o) in ctx.obstacles.iter() {
        if own_op_indices.contains(op_idx) {
            continue;
        }
        if o.y_bottom >= baseline_y - effective_size * 0.4 - 0.5
            && o.y_bottom <= baseline_y + 0.5
            && o.y_top >= baseline_y + effective_size * 0.4
        {
            // 排除位于自身原文跨度内的其它操作（例如本单元后续碎片的起点），防止自我限宽。
            if o.x0 <= start_x + own_span_advance + 1.0 {
                continue;
            }
            if o.x0 >= start_x + effective_size * 0.5 {
                let neighbor_limit = o.x0 - start_x - (effective_size * 0.5).max(2.0);
                if neighbor_limit > 0.0 {
                    limit = limit.min(neighbor_limit);
                } else {
                    return None;
                }
            }
        }
    }
    for &(vx, vy0, vy1) in &ctx.rules.v_lines {
        if vx > start_x + 1.0 && vy0 <= baseline_y + 1.0 && vy1 >= baseline_y + effective_size * 0.6
        {
            let v_limit = vx - start_x - (effective_size * 0.4).max(2.0);
            if v_limit > 0.0 {
                limit = limit.min(v_limit);
            } else {
                return None;
            }
        }
    }
    if !limit.is_finite() || limit < effective_size * 2.5 {
        return None;
    }

    let min_row_gap = effective_size * MIN_WRAP_LEADING_EM;
    // 查找当前基线下方、与本栏水平范围重叠的最近原文本基线间距：
    // 用来确认下方确实是段落末尾的大空白，而不是紧邻的下一行正文。
    let mut nearest_below_pitch: Option<f64> = None;
    for (op_idx, o) in ctx.obstacles.iter() {
        if own_op_indices.contains(op_idx) {
            continue;
        }
        let horiz_overlap = o.x1 > start_x + 1.0 && o.x0 < start_x + effective_size * 3.0;
        if horiz_overlap {
            let lower_baseline = o.y_bottom + effective_size * 0.25;
            let dist = baseline_y - lower_baseline;
            if dist > effective_size * 0.5 {
                if let Some(best) = nearest_below_pitch {
                    if dist < best {
                        nearest_below_pitch = Some(dist);
                    }
                } else {
                    nearest_below_pitch = Some(dist);
                }
            }
        }
    }

    let mut step_candidates: Vec<f64> = Vec::new();
    if ctx.leading.is_finite() {
        let user_leading = ctx.leading.abs() * x_scale;
        if user_leading >= min_row_gap && user_leading <= effective_size * 2.2 {
            step_candidates.push(user_leading);
        }
    }
    step_candidates.push(effective_size * 1.4);
    let mut valid_steps: Vec<f64> = Vec::new();
    for step in step_candidates {
        if !valid_steps.iter().any(|s| (*s - step).abs() < 0.5) {
            valid_steps.push(step);
        }
    }

    let mut foreign_obstacles: Vec<TextObstacle> = Vec::with_capacity(ctx.obstacles.len());
    for (op_idx, o) in ctx.obstacles.iter() {
        if !own_op_indices.contains(op_idx) {
            foreign_obstacles.push(TextObstacle {
                x0: o.x0,
                x1: o.x1,
                y_top: o.y_top,
                y_bottom: o.y_bottom,
            });
        }
    }

    for line_step in valid_steps {
        let Some(plan) = plan_conservative_wrap(
            text,
            ctx.font_size,
            combined,
            Some(bounds),
            fallback,
            metrics,
            ctx.spacing,
            limit,
            line_step,
            &foreign_obstacles,
            &ctx.rules.h_lines,
            nearest_below_pitch,
            min_row_gap,
        ) else {
            continue;
        };

        // 恢复原操作 op0 刚执行完时的 (Tlm, Tm)：Tlm 为 tlm_at_op，Tm 为 tlm_at_op 加上 op0 原文本的前进量。
        // 后续属于同一单元的原显示操作（seg>0）在原内容流位置继续执行其原有的 Td/Tm/T* 相对位移，
        // 且其文本替换为「只推进 Tm、不改变 Tlm」的纯数字 TJ（数值等于该操作原文的前进量），
        // 因此整组操作执行完毕后 Tm 与 Tlm 与原文 100% 一致，后续未翻译文本位置零漂移。
        let op0_text = ctx.op0_source_text;
        let is_type0 = text_is_type0(fallback, metrics);
        let (em_sum, fixed) =
            text_advance_parts(op0_text, fallback, metrics, ctx.spacing, is_type0);
        let restore_advance_local = em_sum * ctx.font_size + fixed + kern_shift_em * ctx.font_size;
        if !restore_advance_local.is_finite() || restore_advance_local <= 0.0 {
            continue;
        }

        if let Some(ins) = build_wrap_insertion(
            ctx.tlm_at_op,
            combined,
            ctx.font_size,
            wrap_font_name,
            ctx.original_font_name,
            ctx.original_size_obj,
            restore_advance_local,
            &plan.lines,
            plan.line_step,
            plan.scale,
            encode_line,
            hexadecimal,
            matches!(ctx.kind_at_op, ShowKind::Array),
        ) {
            return Some((ins, plan.scale));
        }
    }
    None
}

fn object_number(doc: &Document, obj: &Object) -> Option<f64> {
    match doc.dereference(obj) {
        Ok((_, value)) => operand_number(value),
        Err(_) => operand_number(obj),
    }
}

fn box_bounds(doc: &Document, obj: &Object) -> Option<PageBox> {
    let resolved = match doc.dereference(obj) {
        Ok((_, value)) => value,
        Err(_) => obj,
    };
    let array = resolved.as_array().ok()?;
    if array.len() < 4 {
        return None;
    }
    let x1 = object_number(doc, &array[0])?;
    let y1 = object_number(doc, &array[1])?;
    let x2 = object_number(doc, &array[2])?;
    let y2 = object_number(doc, &array[3])?;
    if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
        return None;
    }
    Some(PageBox {
        min_x: x1.min(x2),
        min_y: y1.min(y2),
        max_x: x1.max(x2),
        max_y: y1.max(y2),
    })
}

/// 读取页面 CropBox/MediaBox（含 Parent 继承）的完整边界。
fn page_box_bounds(doc: &Document, page_id: ObjectId) -> Option<PageBox> {
    let mut current = doc.get_dictionary(page_id).ok()?.clone();
    let mut seen = HashSet::new();
    for _ in 0..64 {
        for key in [b"CropBox".as_slice(), b"MediaBox".as_slice()] {
            if let Ok(obj) = current.get(key) {
                if let Some(bounds) = box_bounds(doc, obj) {
                    return Some(bounds);
                }
            }
        }
        let Some(parent) = current
            .get(b"Parent")
            .ok()
            .and_then(|o| o.as_reference().ok())
        else {
            break;
        };
        if !seen.insert(parent) {
            break;
        }
        let Ok(parent_dict) = doc.get_dictionary(parent) else {
            break;
        };
        current = parent_dict.clone();
    }
    None
}

/// 读取页面旋转角度（`/Rotate`，含 Parent 继承），归一化到 `[0, 360)`。
fn page_rotation(doc: &Document, page_id: ObjectId) -> i64 {
    let Ok(mut current) = doc.get_dictionary(page_id).cloned() else {
        return 0;
    };
    let mut seen = HashSet::new();
    for _ in 0..64 {
        if let Ok(obj) = current.get(b"Rotate") {
            if let Some(value) = object_number(doc, obj) {
                if value.is_finite() {
                    let deg = (value.round() as i64).rem_euclid(360);
                    return deg;
                }
            }
        }
        let Some(parent) = current
            .get(b"Parent")
            .ok()
            .and_then(|o| o.as_reference().ok())
        else {
            break;
        };
        if !seen.insert(parent) {
            break;
        }
        let Ok(parent_dict) = doc.get_dictionary(parent) else {
            break;
        };
        current = parent_dict.clone();
    }
    0
}

fn set_show_text(
    op: &mut lopdf::content::Operation,
    kind: &ShowKind,
    encoded: Vec<u8>,
    hexadecimal: bool,
) -> bool {
    match kind {
        ShowKind::Single => {
            if let Some(Object::String(data, format)) = op.operands.last_mut() {
                *data = encoded;
                if hexadecimal {
                    *format = lopdf::StringFormat::Hexadecimal;
                }
                true
            } else {
                false
            }
        }
        ShowKind::Array => {
            // 用单个字符串替换整个 TJ 数组，丢弃原有字距数字，避免旧数字
            // 在译文之后继续推进文本矩阵造成位置偏移。
            let format = if hexadecimal {
                lopdf::StringFormat::Hexadecimal
            } else {
                lopdf::StringFormat::Literal
            };
            match op.operands.last_mut() {
                Some(last) => {
                    *last = Object::Array(vec![Object::String(encoded, format)]);
                    true
                }
                None => false,
            }
        }
    }
}

fn page_font_base_fonts(doc: &Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut out = BTreeMap::new();
    if let Ok(fonts) = doc.get_page_fonts(page_id) {
        for (name, dict) in fonts {
            if let Ok(base) = dict.get(b"BaseFont").and_then(Object::as_name) {
                out.insert(name, base.to_vec());
            }
        }
    }
    out
}

fn create_fallback_font(doc: &mut Document, kind: FallbackKind) -> ObjectId {
    use lopdf::StringFormat;
    match kind {
        FallbackKind::Helvetica(base) => {
            let mut font = Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type1".to_vec()));
            font.set("BaseFont", Object::Name(base.as_bytes().to_vec()));
            font.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
            doc.add_object(Object::Dictionary(font))
        }
        FallbackKind::CjkUcs2
        | FallbackKind::CjkUtf16
        | FallbackKind::CjkUcs2Vertical
        | FallbackKind::CjkUtf16Vertical => {
            let vertical = kind.is_vertical();
            let ucs2 = matches!(kind, FallbackKind::CjkUcs2 | FallbackKind::CjkUcs2Vertical);
            let cmap = match (ucs2, vertical) {
                (true, false) => b"UniGB-UCS2-H".as_slice(),
                (false, false) => b"UniGB-UTF16-H".as_slice(),
                (true, true) => b"UniGB-UCS2-V".as_slice(),
                (false, true) => b"UniGB-UTF16-V".as_slice(),
            };
            let mut descriptor = Dictionary::new();
            descriptor.set("Type", Object::Name(b"FontDescriptor".to_vec()));
            descriptor.set("FontName", Object::Name(b"STSong-Light".to_vec()));
            descriptor.set("Flags", Object::Integer(6));
            descriptor.set(
                "FontBBox",
                Object::Array(vec![
                    Object::Integer(-25),
                    Object::Integer(-254),
                    Object::Integer(1000),
                    Object::Integer(880),
                ]),
            );
            descriptor.set("ItalicAngle", Object::Integer(0));
            descriptor.set("Ascent", Object::Integer(880));
            descriptor.set("Descent", Object::Integer(-120));
            descriptor.set("CapHeight", Object::Integer(880));
            descriptor.set("StemV", Object::Integer(93));
            let descriptor_id = doc.add_object(Object::Dictionary(descriptor));

            let mut cid = Dictionary::new();
            cid.set("Type", Object::Name(b"Font".to_vec()));
            cid.set("Subtype", Object::Name(b"CIDFontType0".to_vec()));
            cid.set("BaseFont", Object::Name(b"STSong-Light".to_vec()));
            let mut csi = Dictionary::new();
            csi.set(
                "Registry",
                Object::String(b"Adobe".to_vec(), StringFormat::Literal),
            );
            csi.set(
                "Ordering",
                Object::String(b"GB1".to_vec(), StringFormat::Literal),
            );
            csi.set("Supplement", Object::Integer(4));
            cid.set("CIDSystemInfo", Object::Dictionary(csi));
            cid.set("FontDescriptor", Object::Reference(descriptor_id));
            cid.set("DW", Object::Integer(1000));
            cid.set(
                "W",
                Object::Array(vec![
                    Object::Integer(1),
                    Object::Integer(95),
                    Object::Integer(500),
                ]),
            );
            if vertical {
                // 与 -V CMap 配套的竖排度量：全角与 ASCII 均以 1em 沿列前进，
                // ASCII（CID 1..95）位置向量取半宽 250、默认高度 880。
                cid.set(
                    "DW2",
                    Object::Array(vec![Object::Integer(880), Object::Integer(-1000)]),
                );
                cid.set(
                    "W2",
                    Object::Array(vec![
                        Object::Integer(1),
                        Object::Integer(95),
                        Object::Integer(-1000),
                        Object::Integer(250),
                        Object::Integer(880),
                    ]),
                );
            }
            let cid_id = doc.add_object(Object::Dictionary(cid));

            let mut font = Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type0".to_vec()));
            font.set("BaseFont", Object::Name(b"STSong-Light".to_vec()));
            font.set("Encoding", Object::Name(cmap.to_vec()));
            font.set(
                "DescendantFonts",
                Object::Array(vec![Object::Reference(cid_id)]),
            );
            doc.add_object(Object::Dictionary(font))
        }
    }
}

fn install_page_font_resources(
    doc: &mut Document,
    page_id: ObjectId,
    entries: &[(Vec<u8>, ObjectId)],
) -> Result<(), AdapterError> {
    let page = doc
        .get_dictionary(page_id)
        .map_err(|e| AdapterError::ExportFailed(format!("读取页面失败：{}", e)))?
        .clone();
    let mut resources = resolve_page_resources(doc, &page);
    let mut fonts = match resources.get(b"Font") {
        Ok(Object::Reference(id)) => doc
            .get_dictionary(*id)
            .map_err(|e| AdapterError::ExportFailed(format!("读取页面字体表失败：{}", e)))?
            .clone(),
        Ok(Object::Dictionary(dict)) => dict.clone(),
        _ => Dictionary::new(),
    };
    for (name, object_id) in entries {
        fonts.set(name.clone(), Object::Reference(*object_id));
    }
    resources.set("Font", Object::Dictionary(fonts));
    let page_mut = doc
        .get_dictionary_mut(page_id)
        .map_err(|e| AdapterError::ExportFailed(format!("更新页面失败：{}", e)))?;
    page_mut.set("Resources", Object::Dictionary(resources));
    Ok(())
}

fn resolve_page_resources(doc: &Document, page: &Dictionary) -> Dictionary {
    let mut current = page.clone();
    let mut seen = HashSet::new();
    for _ in 0..64 {
        if let Ok(res) = current.get(b"Resources") {
            match res {
                Object::Reference(id) => {
                    if let Ok(dict) = doc.get_dictionary(*id) {
                        return dict.clone();
                    }
                }
                Object::Dictionary(dict) => return dict.clone(),
                _ => {}
            }
        }
        let Some(parent) = current
            .get(b"Parent")
            .ok()
            .and_then(|o| o.as_reference().ok())
        else {
            break;
        };
        if !seen.insert(parent) {
            break;
        }
        let Ok(parent_dict) = doc.get_dictionary(parent) else {
            break;
        };
        current = parent_dict.clone();
    }
    Dictionary::new()
}

fn show_kind(operator: &str) -> Option<ShowKind> {
    match operator {
        "Tj" | "'" | "\"" => Some(ShowKind::Single),
        "TJ" => Some(ShowKind::Array),
        _ => None,
    }
}

fn op_string_bytes(op: &lopdf::content::Operation) -> Option<Vec<u8>> {
    match op.operands.last()? {
        Object::String(bytes, _) => Some(bytes.clone()),
        _ => None,
    }
}

fn op_text_bytes(op: &lopdf::content::Operation, kind: &ShowKind) -> Option<Vec<u8>> {
    match kind {
        ShowKind::Single => op_string_bytes(op),
        ShowKind::Array => match op.operands.last()? {
            Object::Array(items) => {
                let mut out = Vec::new();
                for item in items {
                    if let Object::String(bytes, _) = item {
                        out.extend_from_slice(bytes);
                    }
                }
                Some(out)
            }
            _ => None,
        },
    }
}

struct PageTextLine {
    text: String,
    leading: String,
    trailing: String,
    ops: Vec<PdfTextOpAnchor>,
}

const IDENTITY: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
const LINE_TOLERANCE: f64 = 0.75;

fn matrix_mul(m: [f64; 6], n: [f64; 6]) -> [f64; 6] {
    [
        m[0] * n[0] + m[1] * n[2],
        m[0] * n[1] + m[1] * n[3],
        m[2] * n[0] + m[3] * n[2],
        m[2] * n[1] + m[3] * n[3],
        m[4] * n[0] + m[5] * n[2] + n[4],
        m[4] * n[1] + m[5] * n[3] + n[5],
    ]
}

fn matrix_translate(tx: f64, ty: f64) -> [f64; 6] {
    [1.0, 0.0, 0.0, 1.0, tx, ty]
}

fn operand_number(obj: &Object) -> Option<f64> {
    obj.as_float().ok().map(f64::from)
}

fn operand_matrix(op: &lopdf::content::Operation) -> Option<[f64; 6]> {
    if op.operands.len() < 6 {
        return None;
    }
    let mut out = [0.0f64; 6];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = operand_number(&op.operands[i])?;
    }
    Some(out)
}

struct LineGroup {
    y: f64,
    x_end: f64,
    ops: Vec<(usize, String)>,
}

struct CollisionLine<'a> {
    along: f64,
    perp: f64,
    id: &'a str,
}

#[derive(Debug, Clone)]
struct TextOpPosition {
    matrix: [f64; 6],
    vertical: bool,
    font: Option<Vec<u8>>,
    font_size: f64,
    spacing: TextSpacing,
    /// 该显示操作在用户空间前进方向上的估算长度（pt）。
    advance: f64,
}

/// 只跟踪文本矩阵、字体与字号状态，记录每个文本显示操作最终的
/// `Tm * CTM` 矩阵、是否竖排字体以及字体名称/字号，用于在写回前获取每个
/// 文本单元字形起点与前进方向，检测译文是否侵入同一行/列上的相邻文本。
/// 矩阵状态迁移必须与 `extract_page_ops` 保持一致。
fn collect_text_op_positions(
    content: &Content<Vec<Operation>>,
    fonts: &BTreeMap<Vec<u8>, FontCodec>,
    metrics: &BTreeMap<Vec<u8>, FontMetrics>,
) -> HashMap<usize, TextOpPosition> {
    let mut positions = HashMap::new();
    let mut ctm = IDENTITY;
    let mut ctm_stack: Vec<[f64; 6]> = Vec::new();
    let mut font: Option<Vec<u8>> = None;
    let mut font_size = 12.0f64;
    let mut text_spacing = TextSpacing::default();
    let mut font_stack: Vec<(Option<Vec<u8>>, f64, TextSpacing)> = Vec::new();
    let mut tm = IDENTITY;
    let mut tlm = IDENTITY;
    let mut leading = 0.0f64;

    for (op_index, op) in content.operations.iter().enumerate() {
        match op.operator.as_str() {
            "q" => {
                ctm_stack.push(ctm);
                font_stack.push((font.clone(), font_size, text_spacing));
                continue;
            }
            "Q" => {
                ctm = ctm_stack.pop().unwrap_or(IDENTITY);
                let (restored_font, restored_size, restored_spacing) = font_stack
                    .pop()
                    .unwrap_or((None, 12.0, TextSpacing::default()));
                font = restored_font;
                font_size = restored_size;
                text_spacing = restored_spacing;
                continue;
            }
            "cm" => {
                if let Some(m) = operand_matrix(op) {
                    ctm = matrix_mul(m, ctm);
                }
                continue;
            }
            "BT" => {
                tm = IDENTITY;
                tlm = IDENTITY;
                continue;
            }
            "Tf" => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    font = Some(name.clone());
                }
                if let Some(size) = op.operands.get(1).and_then(operand_number) {
                    if size.is_finite() && size > 0.0 {
                        font_size = size;
                    }
                }
                continue;
            }
            "Tm" => {
                if let Some(m) = operand_matrix(op) {
                    tm = m;
                    tlm = m;
                }
                continue;
            }
            "Td" | "TD" => {
                let tx = op.operands.first().and_then(operand_number);
                let ty = op.operands.get(1).and_then(operand_number);
                if let (Some(tx), Some(ty)) = (tx, ty) {
                    tlm = matrix_mul(matrix_translate(tx, ty), tlm);
                    tm = tlm;
                    if op.operator == "TD" {
                        leading = -ty;
                    }
                }
                continue;
            }
            "Tc" => {
                if let Some(value) = op.operands.first().and_then(operand_number) {
                    text_spacing = TextSpacing::sanitized(
                        value,
                        text_spacing.word_spacing,
                        text_spacing.horizontal_scaling * 100.0,
                    );
                }
                continue;
            }
            "Tw" => {
                if let Some(value) = op.operands.first().and_then(operand_number) {
                    text_spacing = TextSpacing::sanitized(
                        text_spacing.char_spacing,
                        value,
                        text_spacing.horizontal_scaling * 100.0,
                    );
                }
                continue;
            }
            "Tz" => {
                if let Some(value) = op.operands.first().and_then(operand_number) {
                    text_spacing = TextSpacing::sanitized(
                        text_spacing.char_spacing,
                        text_spacing.word_spacing,
                        value,
                    );
                }
                continue;
            }
            "TL" => {
                if let Some(value) = op.operands.first().and_then(operand_number) {
                    leading = value;
                }
                continue;
            }
            "T*" | "'" | "\"" => {
                tlm = matrix_mul(matrix_translate(0.0, -leading), tlm);
                tm = tlm;
                if op.operator == "T*" {
                    continue;
                }
            }
            "Tj" | "TJ" => {}
            _ => continue,
        }
        if let Some(kind) = show_kind(&op.operator) {
            let font_metrics = font.as_ref().and_then(|name| metrics.get(name));
            let vertical = font_metrics.is_some_and(|m| m.vertical);
            let advance = op_text_bytes(op, &kind)
                .and_then(|bytes| {
                    font.as_ref()
                        .and_then(|name| fonts.get(name))
                        .and_then(|codec| codec.decode(&bytes))
                })
                .map(|decoded| {
                    let matrix = matrix_mul(tm, ctm);
                    let (_, _, direction_scale) =
                        advance_direction(matrix, vertical).unwrap_or((1.0, 0.0, 1.0));
                    estimate_text_width(
                        &decoded,
                        font_size,
                        direction_scale,
                        None,
                        font_metrics,
                        text_spacing,
                    )
                })
                .unwrap_or(0.0);
            positions.insert(
                op_index,
                TextOpPosition {
                    matrix: matrix_mul(tm, ctm),
                    vertical,
                    font: font.clone(),
                    font_size,
                    spacing: text_spacing,
                    advance: if advance.is_finite() {
                        advance.max(0.0)
                    } else {
                        0.0
                    },
                },
            );
        }
    }
    positions
}

/// 遍历一页内容流，按文本显示操作提取单元（需先获得页面字体表）。
/// 同一基线（同一行）上的连续文本显示操作聚合为一个可翻译单元，避免把
/// PDF 的单词/字距切分成碎片导致逐片翻译和写回重叠；同一基线上水平间隔
/// 过大（例如双栏同一行）时拆分为独立单元，避免两栏文字被合并后丢失一栏。
fn extract_page_ops(
    doc: &Document,
    page_id: ObjectId,
    page_number: usize,
    fonts: &BTreeMap<Vec<u8>, FontCodec>,
    metrics: &BTreeMap<Vec<u8>, FontMetrics>,
    content: &Content<Vec<lopdf::content::Operation>>,
) -> (Vec<PageTextLine>, usize) {
    let mut groups: Vec<LineGroup> = Vec::new();
    let mut unmapped = 0usize;
    let mut current_font: Option<Vec<u8>> = None;
    let mut current_size = 12.0f64;
    let mut text_spacing = TextSpacing::default();
    let mut font_stack: Vec<(Option<Vec<u8>>, f64, TextSpacing)> = Vec::new();
    let mut ctm = IDENTITY;
    let mut ctm_stack: Vec<[f64; 6]> = Vec::new();
    let mut tm = IDENTITY;
    let mut tlm = IDENTITY;
    let mut leading = 0.0f64;

    for (op_index, op) in content.operations.iter().enumerate() {
        match op.operator.as_str() {
            "q" => {
                font_stack.push((current_font.clone(), current_size, text_spacing));
                ctm_stack.push(ctm);
                continue;
            }
            "Q" => {
                let (font, size, restored_text_spacing) =
                    font_stack
                        .pop()
                        .unwrap_or((None, 12.0, TextSpacing::default()));
                current_font = font;
                current_size = size;
                text_spacing = restored_text_spacing;
                ctm = ctm_stack.pop().unwrap_or(IDENTITY);
                continue;
            }
            "cm" => {
                if let Some(m) = operand_matrix(op) {
                    ctm = matrix_mul(m, ctm);
                }
                continue;
            }
            "BT" => {
                tm = IDENTITY;
                tlm = IDENTITY;
                continue;
            }
            "Tf" => {
                if let Some(Object::Name(name)) = op.operands.first() {
                    current_font = Some(name.clone());
                }
                if let Some(size) = op.operands.get(1).and_then(operand_number) {
                    if size.is_finite() && size > 0.0 {
                        current_size = size;
                    }
                }
                continue;
            }
            "Tm" => {
                if let Some(m) = operand_matrix(op) {
                    tm = m;
                    tlm = m;
                }
                continue;
            }
            "Td" | "TD" => {
                let tx = op.operands.first().and_then(operand_number);
                let ty = op.operands.get(1).and_then(operand_number);
                if let (Some(tx), Some(ty)) = (tx, ty) {
                    tlm = matrix_mul(matrix_translate(tx, ty), tlm);
                    tm = tlm;
                    if op.operator == "TD" {
                        leading = -ty;
                    }
                }
                continue;
            }
            "TL" => {
                if let Some(value) = op.operands.first().and_then(operand_number) {
                    leading = value;
                }
                continue;
            }
            "Tc" => {
                if let Some(value) = op.operands.first().and_then(operand_number) {
                    text_spacing = TextSpacing::sanitized(
                        value,
                        text_spacing.word_spacing,
                        text_spacing.horizontal_scaling * 100.0,
                    );
                }
                continue;
            }
            "Tw" => {
                if let Some(value) = op.operands.first().and_then(operand_number) {
                    text_spacing = TextSpacing::sanitized(
                        text_spacing.char_spacing,
                        value,
                        text_spacing.horizontal_scaling * 100.0,
                    );
                }
                continue;
            }
            "Tz" => {
                if let Some(value) = op.operands.first().and_then(operand_number) {
                    text_spacing = TextSpacing::sanitized(
                        text_spacing.char_spacing,
                        text_spacing.word_spacing,
                        value,
                    );
                }
                continue;
            }
            "T*" | "'" | "\"" => {
                if op.operator != "T*" {
                    // "'" 和 """ 先执行 T* 再显示文本。
                    tlm = matrix_mul(matrix_translate(0.0, -leading), tlm);
                    tm = tlm;
                }
                if op.operator == "T*" {
                    tlm = matrix_mul(matrix_translate(0.0, -leading), tlm);
                    tm = tlm;
                    continue;
                }
            }
            "Tj" | "TJ" => {}
            _ => continue,
        }

        let Some(kind) = show_kind(&op.operator) else {
            continue;
        };
        let Some(bytes) = op_text_bytes(op, &kind) else {
            continue;
        };
        let Some(codec) = current_font.as_ref().and_then(|name| fonts.get(name)) else {
            unmapped += 1;
            continue;
        };
        let Some(decoded) = codec.decode(&bytes) else {
            unmapped += 1;
            continue;
        };
        let _ = (page_id, page_number, doc);
        let vertical_font = current_font
            .as_ref()
            .and_then(|name| metrics.get(name))
            .is_some_and(|m| m.vertical);
        let spacing = split_ws(&decoded);
        if spacing.text.is_empty() && decoded.is_empty() {
            continue;
        }
        let combined = matrix_mul(tm, ctm);
        let baseline_y = combined[5];
        let start_x = combined[4];
        let current_metrics = current_font.as_ref().and_then(|name| metrics.get(name));
        let horizontal = !vertical_font
            && combined[0].is_finite()
            && combined[0].abs() > 0.01
            && combined[1].abs() <= 0.05;
        let effective_size = if horizontal {
            current_size * combined[0].abs()
        } else {
            0.0
        };
        let width = if horizontal {
            estimate_text_width(
                &decoded,
                current_size,
                combined[0].abs(),
                None,
                current_metrics,
                text_spacing,
            )
        } else {
            0.0
        };
        let x_end = start_x + width;
        let gap_limit = (effective_size * 1.5).max(12.0);
        let is_whitespace_only = spacing.text.is_empty();
        // 竖排字体按列自上而下推进，不同列可能共享同一顶部基线；
        // 不做水平行合并，避免把相邻竖排列误并为同一翻译单元。
        if !vertical_font {
            if let Some(group) = groups.last_mut() {
                let same_line = (baseline_y - group.y).abs() <= LINE_TOLERANCE;
                let close_enough = !horizontal || start_x - group.x_end <= gap_limit;
                if same_line && close_enough {
                    group.x_end = group.x_end.max(x_end);
                    group.ops.push((op_index, decoded));
                    continue;
                }
            }
        }
        if is_whitespace_only {
            continue;
        }
        groups.push(LineGroup {
            y: baseline_y,
            x_end,
            ops: vec![(op_index, decoded)],
        });
    }

    let mut lines = Vec::with_capacity(groups.len());
    for LineGroup { ops, .. } in groups {
        let mut raw = String::new();
        for (_, decoded) in &ops {
            raw.push_str(decoded);
        }
        let trimmed = split_ws(&raw);
        if trimmed.text.is_empty() {
            continue;
        }
        lines.push(PageTextLine {
            text: trimmed.text,
            leading: trimmed.leading,
            trailing: trimmed.trailing,
            ops: ops
                .into_iter()
                .map(|(object_index, decoded_full)| PdfTextOpAnchor {
                    object_index,
                    decoded_full,
                })
                .collect(),
        });
    }
    (lines, unmapped)
}

fn page_content(
    doc: &Document,
    page_id: ObjectId,
) -> Result<Content<Vec<lopdf::content::Operation>>, AdapterError> {
    let mut bytes = Vec::new();
    for object_id in doc.get_page_contents(page_id) {
        let Ok(stream) = doc.get_object(object_id).and_then(Object::as_stream) else {
            continue;
        };
        let data = bounded_stream_bytes(stream, MAX_PAGE_CONTENT_STREAM_BYTES);
        if data.len() > MAX_PAGE_CONTENT_STREAM_BYTES
            || bytes.len().saturating_add(data.len()) > MAX_PAGE_CONTENT_STREAM_BYTES
        {
            return Err(AdapterError::ParseFailed(
                "PDF 单页内容流解压后体积超过安全上限（64MB），已停止解析以避免内存耗尽"
                    .to_string(),
            ));
        }
        bytes.extend_from_slice(&data);
        bytes.push(b'\n');
    }
    Content::decode(&bytes)
        .map_err(|e| AdapterError::MalformedArchive(format!("PDF 内容流解析失败：{}", e)))
}

const MAX_XOBJECT_IMAGE_DEPTH: usize = 4;

#[derive(Default)]
struct ImageScanState {
    memo: HashMap<ObjectId, bool>,
    visiting: HashSet<ObjectId>,
}

/// 判断内容流是否实际绘制了图像：内联图像，或通过 `Do` 调用的图像/表单 XObject。
fn content_draws_image(
    doc: &Document,
    content: &Content<Vec<Operation>>,
    resources: &Dictionary,
    depth: usize,
    state: &mut ImageScanState,
) -> bool {
    if content
        .operations
        .iter()
        .any(|op| matches!(op.operator.as_str(), "BI" | "ID" | "EI"))
    {
        return true;
    }
    let Some(xobjects) = resources
        .get(b"XObject")
        .ok()
        .and_then(|obj| deref_or(doc, obj).as_dict().ok())
    else {
        return false;
    };
    content.operations.iter().any(|op| {
        if op.operator != "Do" {
            return false;
        }
        let Some(Object::Name(name)) = op.operands.first() else {
            return false;
        };
        let Ok(child) = xobjects.get(name) else {
            return false;
        };
        xobject_draws_image(doc, child, resources, depth + 1, state)
    })
}

/// 判断被调用的 XObject 是否绘制图像（含 Form XObject 内嵌图像），限制递归深度。
/// 只对被实际调用且带有自身 Resources 的对象做 memo，避免共享表单被反复遍历。
fn xobject_draws_image(
    doc: &Document,
    obj: &Object,
    parent_resources: &Dictionary,
    depth: usize,
    state: &mut ImageScanState,
) -> bool {
    if depth > MAX_XOBJECT_IMAGE_DEPTH {
        return false;
    }
    let object_id = obj.as_reference().ok();
    if let Some(id) = object_id {
        if let Some(cached) = state.memo.get(&id) {
            return *cached;
        }
        if !state.visiting.insert(id) {
            return false;
        }
    }
    let mut cacheable = true;
    let result = match deref_or(doc, obj) {
        Object::Stream(stream) => {
            let subtype = stream
                .dict
                .get(b"Subtype")
                .ok()
                .map(|value| deref_or(doc, value))
                .and_then(|value| value.as_name().ok().map(|name| name.to_vec()));
            if subtype.as_deref() == Some(b"Image") {
                true
            } else if subtype.as_deref() == Some(b"Form") {
                let own_resources = stream
                    .dict
                    .get(b"Resources")
                    .ok()
                    .and_then(|value| deref_or(doc, value).as_dict().ok());
                if own_resources.is_none() {
                    cacheable = false;
                }
                let resources = own_resources.unwrap_or(parent_resources);
                let data = bounded_stream_bytes(stream, MAX_FORM_STREAM_BYTES);
                match Content::decode(&data) {
                    Ok(content) => content_draws_image(doc, &content, resources, depth, state),
                    Err(_) => false,
                }
            } else {
                false
            }
        }
        _ => false,
    };
    if let Some(id) = object_id {
        state.visiting.remove(&id);
        if cacheable {
            state.memo.insert(id, result);
        }
    }
    result
}

/// 判断页面内容流是否实际绘制了图片/扫描内容。
fn page_has_image(
    doc: &Document,
    page_id: ObjectId,
    content: &Content<Vec<lopdf::content::Operation>>,
    state: &mut ImageScanState,
) -> bool {
    let Ok(page) = doc.get_dictionary(page_id) else {
        return false;
    };
    let resources = resolve_page_resources(doc, page);
    content_draws_image(doc, content, &resources, 0, state)
}

impl DocumentAdapter for PdfAdapter {
    fn format(&self) -> DocFormat {
        DocFormat::Pdf
    }

    fn analyze(&self, source: &[u8], _file_name: &str) -> Result<AdapterAnalysis, AdapterError> {
        let doc = load_pdf(source)?;
        if pdf_is_encrypted(&doc) {
            return Err(AdapterError::EncryptedDocument);
        }
        let pages = doc.get_pages();
        if pages.is_empty() {
            return Err(AdapterError::MalformedArchive("PDF 中没有页面".to_string()));
        }
        let mut units = Vec::new();
        let mut warnings = Vec::new();
        let mut unmapped_total = 0usize;
        let mut unsupported_font_names = 0usize;
        let mut no_text_pages: Vec<usize> = Vec::new();
        let mut image_only_pages: Vec<usize> = Vec::new();
        let mut empty_pages: Vec<usize> = Vec::new();
        let mut text_only_pages = 0usize;
        let mut mixed_page_nums: Vec<usize> = Vec::new();
        let signed = pdf_has_signature(&doc);
        let archive_descriptor = pdf_archive_descriptor(&doc);
        let tagged = doc
            .catalog()
            .ok()
            .is_some_and(|catalog| pdf_is_tagged(&doc, catalog));
        let mut image_scan = ImageScanState::default();
        for (page_num, page_id) in &pages {
            let content = page_content(&doc, *page_id)?;
            let (fonts, unsupported) = page_font_codecs(&doc, *page_id);
            let metrics = page_font_metrics(&doc, *page_id, &fonts);
            unsupported_font_names += unsupported;
            let (page_ops, unmapped) = extract_page_ops(
                &doc,
                *page_id,
                *page_num as usize,
                &fonts,
                &metrics,
                &content,
            );
            unmapped_total += unmapped;
            let has_text = !page_ops.is_empty() || unmapped > 0;
            let has_image = page_has_image(&doc, *page_id, &content, &mut image_scan);
            if has_text && has_image {
                mixed_page_nums.push(*page_num as usize);
            } else if has_text {
                text_only_pages += 1;
            } else {
                no_text_pages.push(*page_num as usize);
                if has_image {
                    image_only_pages.push(*page_num as usize);
                } else {
                    empty_pages.push(*page_num as usize);
                }
            }
            for line in page_ops {
                let id = unit_id("pdf", "", units.len());
                units.push(TextUnit::new(
                    id,
                    units.len(),
                    TextRole::Body,
                    "",
                    line.text,
                    line.leading,
                    line.trailing,
                    TextAnchor::Pdf {
                        page: *page_num as usize,
                        ops: line.ops,
                    },
                ));
            }
        }
        if units.is_empty() {
            if unmapped_total > 0 {
                return Err(AdapterError::ParseFailed(
                    "PDF 文本字体缺少 Unicode 映射，无法安全定位并写回文本".to_string(),
                ));
            }
            return Err(AdapterError::ScannedDocument);
        }
        if unmapped_total > 0 {
            warnings.push(DocumentWarning::new(
                "pdf_unmapped_text_preserved",
                format!(
                    "有 {} 个文本对象因字体缺少 Unicode 映射而未纳入翻译，已保留原文",
                    unmapped_total
                ),
            ));
        }
        if unsupported_font_names > 0 {
            warnings.push(DocumentWarning::new(
                "pdf_unsupported_font_preserved",
                "部分 PDF 字体编码（如带 Differences 的编码）暂不支持安全重写，对应文字已保留原文",
            ));
        }
        if !no_text_pages.is_empty() {
            let mut details = Vec::new();
            if !image_only_pages.is_empty() {
                details.push(format!(
                    "图片/扫描页 {} 页：{}",
                    image_only_pages.len(),
                    format_page_list(&image_only_pages)
                ));
            }
            if !empty_pages.is_empty() {
                details.push(format!(
                    "无图片的空白/纯图形页 {} 页：{}",
                    empty_pages.len(),
                    format_page_list(&empty_pages)
                ));
            }
            let ocr_note = if image_only_pages.is_empty() {
                ""
            } else {
                "；图片/扫描页未启用 OCR，图像中的文字保持原样"
            };
            warnings.push(DocumentWarning::new(
                "pdf_pages_without_text",
                format!(
                    "有 {} 页未检测到可翻译文本：{}，这些页面保持原样{}",
                    no_text_pages.len(),
                    details.join("；"),
                    ocr_note
                ),
            ));
        }
        if !mixed_page_nums.is_empty() {
            warnings.push(DocumentWarning::new(
                "pdf_mixed_pages",
                format!(
                    "有 {} 页同时包含文本与图片（{}）；仅翻译可提取的文本层，页面图片及图片内文字保持原样（未启用 OCR）",
                    mixed_page_nums.len(),
                    format_page_list(&mixed_page_nums)
                ),
            ));
        }
        if let Some(archive) = archive_descriptor {
            warnings.push(DocumentWarning::new(
                "pdf_archive_conformance_risk",
                format!(
                    "检测到 {}；导出会写回译文并可能替换字体，PDF/A 归档一致性可能失效，请保留原件并在导出后用 PDF/A 校验器复核",
                    archive
                ),
            ));
        }
        if tagged {
            warnings.push(DocumentWarning::new(
                "pdf_tagged_structure_preserved",
                "检测到 Tagged PDF 逻辑结构（StructTreeRoot/MarkInfo）；导出会保留原结构对象，但不会重建标记内容与 StructTree 映射，译文与原标记的对应关系、阅读顺序和无障碍语义可能变化",
            ));
        }
        if signed {
            warnings.push(DocumentWarning::new(
                "pdf_signature_detected",
                "检测到 PDF 数字签名或签名域；导出会写回译文并使原签名失效，导出的文件不再具有有效签名，请另存文件并在需要时重新签名",
            ));
        }
        warnings.push(DocumentWarning::new(
            "pdf_layout_partial",
            "PDF 页面版式保留（文本型文件，译文保持原位置；非 Tagged PDF 的水平文本极长且最小缩放字号仍放不下、下方又有足够空白区域时会自动换行（最多 4 行、避开相邻文字与表格线），其余情况自动缩小字号至原字号的 60% 下限，仍可能超出页面或邻近文字）；原字体无法表示译文时改用 PDF 标准替代字体，不保证像素级一致",
        ));
        let parts = vec![PackagePartSummary {
            path: String::new(),
            size: source.len() as u64,
            role: "pdf".to_string(),
        }];
        let mut caps = base_capabilities(
            "pdf-lopdf",
            DocFormat::Pdf,
            StructurePreservation::Partial,
            true,
            true,
            "pdf",
            "application/pdf",
        );
        caps.page_count = Some(pages.len());
        caps.notes.push(format!("页数：{}", pages.len()));
        caps.notes.push(format!(
            "页面分类：文本页 {}、混合（文本+图片）页 {}、图片/扫描页 {}、空白/纯图形页 {}",
            text_only_pages,
            mixed_page_nums.len(),
            image_only_pages.len(),
            empty_pages.len()
        ));
        caps.notes.push(
            "扫描版 PDF 不支持 OCR/图像文字清理；原字体无法表示译文时改用 PDF 标准替代字体"
                .to_string(),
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
        struct PageUpdate {
            page_id: ObjectId,
            content: Vec<u8>,
            fallbacks: Vec<(FallbackKind, Vec<u8>)>,
        }

        let mut doc = load_pdf(source)?;
        if pdf_is_encrypted(&doc) {
            return Err(AdapterError::EncryptedDocument);
        }
        let pages = doc.get_pages();
        // Tagged PDF 内容流含 BDC/EMC 与 StructTree /ActualText 映射，折行会把标记内容与绘制文本对应关系拆乱，
        // 因此保守折行只对非 Tagged 文本型 PDF 启用（Tagged PDF 维持原缩放策略）。
        let tagged_pdf = doc
            .catalog()
            .ok()
            .is_some_and(|catalog| pdf_is_tagged(&doc, catalog));
        let mut by_page: HashMap<usize, Vec<(&TextUnit, &String)>> = HashMap::new();
        let mut units_by_page: HashMap<usize, Vec<&TextUnit>> = HashMap::new();
        for (unit, translation) in units.iter().zip(translations.iter()) {
            if let TextAnchor::Pdf { page, .. } = &unit.anchor {
                units_by_page.entry(*page).or_default().push(unit);
            }
            let Some(translated) = translation else {
                continue;
            };
            let TextAnchor::Pdf { page, .. } = &unit.anchor else {
                return Err(AdapterError::InvalidAnchor("PDF 锚点类型错误".to_string()));
            };
            by_page.entry(*page).or_default().push((unit, translated));
        }

        let mut patched_units = 0usize;
        let mut fallback_units = 0usize;
        let mut attempted_units = 0usize;
        let mut scaled_units = 0usize;
        let mut overflow_units = 0usize;
        let mut unscaled_long_units = 0usize;
        let mut collision_units = 0usize;
        let mut wrapped_units = 0usize;
        let mut wrapped_unit_ids: HashSet<&str> = HashSet::new();
        let mut min_scale = 1.0f64;
        let mut page_updates: Vec<PageUpdate> = Vec::new();

        for (page_num, page_id) in &pages {
            let Some(items) = by_page.get(&(*page_num as usize)) else {
                continue;
            };
            let mut content = page_content(&doc, *page_id)?;
            let (fonts, _) = page_font_codecs(&doc, *page_id);
            let metrics = page_font_metrics(&doc, *page_id, &fonts);
            let positions = collect_text_op_positions(&content, &fonts, &metrics);
            let mut collision_groups: HashMap<(i64, i64), Vec<CollisionLine<'_>>> = HashMap::new();
            if let Some(page_units) = units_by_page.get(&(*page_num as usize)) {
                for unit in page_units {
                    let TextAnchor::Pdf { ops, .. } = &unit.anchor else {
                        continue;
                    };
                    let Some(first_op) = ops.first() else {
                        continue;
                    };
                    let Some(position) = positions.get(&first_op.object_index) else {
                        continue;
                    };
                    let Some((dir_x, dir_y, _)) =
                        advance_direction(position.matrix, position.vertical)
                    else {
                        continue;
                    };
                    let origin_metrics = position.font.as_ref().and_then(|name| metrics.get(name));
                    let (origin_x, origin_y) = vertical_box_start(
                        position.matrix,
                        position.font_size,
                        position.vertical,
                        origin_metrics,
                        unit.source_text.chars().next(),
                    );
                    let key = (
                        (dir_x * 1000.0).round() as i64,
                        (dir_y * 1000.0).round() as i64,
                    );
                    collision_groups
                        .entry(key)
                        .or_default()
                        .push(CollisionLine {
                            along: dir_x * origin_x + dir_y * origin_y,
                            perp: dir_x * origin_y - dir_y * origin_x,
                            id: unit.id.as_str(),
                        });
                }
            }
            let mut collision_limits: HashMap<&str, f64> = HashMap::new();
            let mut buckets: HashMap<i64, Vec<&CollisionLine<'_>>> = HashMap::new();
            for group in collision_groups.values() {
                buckets.clear();
                for line in group {
                    let bucket = (line.perp / LINE_TOLERANCE).floor() as i64;
                    buckets.entry(bucket).or_default().push(line);
                }
                for bucket_lines in buckets.values_mut() {
                    bucket_lines.sort_by(|a, b| a.along.total_cmp(&b.along));
                }
                for line in group {
                    let bucket = (line.perp / LINE_TOLERANCE).floor() as i64;
                    let mut next_start: Option<f64> = None;
                    for candidate_bucket in [bucket - 1, bucket, bucket + 1] {
                        let Some(candidates) = buckets.get(&candidate_bucket) else {
                            continue;
                        };
                        let start = candidates
                            .partition_point(|candidate| candidate.along <= line.along + 0.01);
                        for candidate in &candidates[start..] {
                            let distance = candidate.along - line.along;
                            if next_start.is_some_and(|best| distance >= best) {
                                break;
                            }
                            if candidate.id != line.id
                                && (candidate.perp - line.perp).abs() <= LINE_TOLERANCE
                            {
                                next_start = Some(distance);
                                break;
                            }
                        }
                    }
                    if let Some(distance) = next_start {
                        collision_limits.insert(line.id, distance);
                    }
                }
            }
            let base_fonts = page_font_base_fonts(&doc, *page_id);
            // 页面边界与文本前进方向共同决定可用宽度；旋转页面和竖排/斜排文本
            // 一律在用户空间中沿基线方向求交，不依赖视觉旋转后的坐标轴。
            let page_box = page_box_bounds(&doc, *page_id);
            let page_rotation = page_rotation(&doc, *page_id);
            let page_rules = collect_page_rules(&content, page_box);
            let mut used_names: std::collections::BTreeSet<Vec<u8>> =
                fonts.keys().cloned().collect();
            let mut next_fallback_name = 1usize;
            let mut fallbacks: Vec<(FallbackKind, Vec<u8>)> = Vec::new();
            let mut insertions: HashMap<usize, OpInsertion> = HashMap::new();
            let mut current_font: Option<Vec<u8>> = None;
            let mut current_size: Option<Object> = None;
            let mut text_spacing = TextSpacing::default();
            let mut font_stack: Vec<(Option<Vec<u8>>, Option<Object>, TextSpacing)> = Vec::new();
            let mut ctm = IDENTITY;
            let mut ctm_stack: Vec<[f64; 6]> = Vec::new();
            let mut tm = IDENTITY;
            let mut tlm = IDENTITY;
            let mut leading = 0.0f64;
            let mut applied_here = false;
            let mut op_units: HashMap<usize, (usize, &TextUnit, &String)> = HashMap::new();
            for (unit, translated) in items {
                let TextAnchor::Pdf { ops, .. } = &unit.anchor else {
                    return Err(AdapterError::InvalidAnchor("PDF 锚点类型错误".to_string()));
                };
                if ops.is_empty() {
                    return Err(AdapterError::InvalidAnchor(format!(
                        "PDF 单元 {} 缺少文本操作锚点",
                        unit.id
                    )));
                }
                for (segment_index, segment) in ops.iter().enumerate() {
                    if op_units
                        .insert(segment.object_index, (segment_index, *unit, *translated))
                        .is_some()
                    {
                        return Err(AdapterError::InvalidAnchor(format!(
                            "PDF 单元 {} 的文本操作重复归属",
                            unit.id
                        )));
                    }
                }
            }

            // 页面用户空间障碍物矩形：包含页面上所有文本显示操作（含未翻译/未映射字体文本），
            // 用于验证折行后的每一行都不与任何相邻文字重叠。
            let mut all_obstacles: Vec<(usize, TextObstacle)> = Vec::new();
            if page_box.is_some() {
                for (op_idx, pos) in &positions {
                    if pos.matrix.iter().all(|v| v.is_finite())
                        && pos.font_size.is_finite()
                        && pos.font_size > 0.0
                        && pos.advance.is_finite()
                    {
                        let m = pos.matrix;
                        let eff_h = (m[0] * m[0] + m[1] * m[1]).sqrt() * pos.font_size;
                        let (left, right, top, bottom) = if pos.vertical {
                            let ascent = metrics
                                .get(pos.font.as_deref().unwrap_or(&[]))
                                .map(|m| m.ascent_em())
                                .unwrap_or(0.88);
                            (
                                m[4] - 0.2 * eff_h,
                                m[4] + (1.0 - ascent + 0.2) * eff_h,
                                m[5] + 0.3 * eff_h,
                                m[5] - pos.advance - 0.2 * eff_h,
                            )
                        } else {
                            let size_h = eff_h.max(1.0);
                            let w = pos.advance.max(size_h * 0.5);
                            (
                                m[4] - 0.1 * size_h,
                                m[4] + w + 0.1 * size_h,
                                m[5] + 0.95 * size_h,
                                m[5] - 0.25 * size_h,
                            )
                        };
                        if left.is_finite()
                            && right.is_finite()
                            && top.is_finite()
                            && bottom.is_finite()
                            && right > left
                            && top > bottom
                        {
                            all_obstacles.push((
                                *op_idx,
                                TextObstacle {
                                    x0: left,
                                    x1: right,
                                    y_top: top,
                                    y_bottom: bottom,
                                },
                            ));
                        }
                    }
                }
            }

            for (op_index, op) in content.operations.iter_mut().enumerate() {
                match op.operator.as_str() {
                    "q" => {
                        font_stack.push((current_font.clone(), current_size.clone(), text_spacing));
                        ctm_stack.push(ctm);
                        continue;
                    }
                    "Q" => {
                        let (font, size, restored_text_spacing) =
                            font_stack
                                .pop()
                                .unwrap_or((None, None, TextSpacing::default()));
                        current_font = font;
                        current_size = size;
                        text_spacing = restored_text_spacing;
                        ctm = ctm_stack.pop().unwrap_or(IDENTITY);
                        continue;
                    }
                    "cm" => {
                        if let Some(m) = operand_matrix(op) {
                            ctm = matrix_mul(m, ctm);
                        }
                        continue;
                    }
                    "BT" => {
                        tm = IDENTITY;
                        tlm = IDENTITY;
                        continue;
                    }
                    "Tf" => {
                        if let Some(Object::Name(name)) = op.operands.first() {
                            current_font = Some(name.clone());
                        }
                        if let Some(size) = op.operands.get(1) {
                            current_size = Some(size.clone());
                        }
                        continue;
                    }
                    "Tm" => {
                        if let Some(m) = operand_matrix(op) {
                            tm = m;
                            tlm = m;
                        }
                        continue;
                    }
                    "Td" | "TD" => {
                        let tx = op.operands.first().and_then(operand_number);
                        let ty = op.operands.get(1).and_then(operand_number);
                        if let (Some(tx), Some(ty)) = (tx, ty) {
                            tlm = matrix_mul(matrix_translate(tx, ty), tlm);
                            tm = tlm;
                            if op.operator == "TD" {
                                leading = -ty;
                            }
                        }
                        continue;
                    }
                    "TL" => {
                        if let Some(value) = op.operands.first().and_then(operand_number) {
                            leading = value;
                        }
                        continue;
                    }
                    "Tc" => {
                        if let Some(value) = op.operands.first().and_then(operand_number) {
                            text_spacing = TextSpacing::sanitized(
                                value,
                                text_spacing.word_spacing,
                                text_spacing.horizontal_scaling * 100.0,
                            );
                        }
                        continue;
                    }
                    "Tw" => {
                        if let Some(value) = op.operands.first().and_then(operand_number) {
                            text_spacing = TextSpacing::sanitized(
                                text_spacing.char_spacing,
                                value,
                                text_spacing.horizontal_scaling * 100.0,
                            );
                        }
                        continue;
                    }
                    "Tz" => {
                        if let Some(value) = op.operands.first().and_then(operand_number) {
                            text_spacing = TextSpacing::sanitized(
                                text_spacing.char_spacing,
                                text_spacing.word_spacing,
                                value,
                            );
                        }
                        continue;
                    }
                    "T*" => {
                        tlm = matrix_mul(matrix_translate(0.0, -leading), tlm);
                        tm = tlm;
                        continue;
                    }
                    "'" | "\"" => {
                        tlm = matrix_mul(matrix_translate(0.0, -leading), tlm);
                        tm = tlm;
                    }
                    _ => {}
                }
                let Some(kind) = show_kind(&op.operator) else {
                    continue;
                };
                let Some((segment_index, unit, translated)) = op_units.get(&op_index) else {
                    continue;
                };
                let TextAnchor::Pdf {
                    ops: anchor_ops, ..
                } = &unit.anchor
                else {
                    continue;
                };
                let Some(anchor_op) = anchor_ops.get(*segment_index) else {
                    return Err(AdapterError::InvalidAnchor(format!(
                        "PDF 单元 {} 对应的文本操作不存在",
                        unit.id
                    )));
                };
                let Some(bytes) = op_text_bytes(op, &kind) else {
                    return Err(AdapterError::InvalidAnchor(format!(
                        "PDF 单元 {} 对应的文本操作不存在",
                        unit.id
                    )));
                };
                let codec = current_font
                    .as_ref()
                    .and_then(|name| fonts.get(name))
                    .cloned()
                    .unwrap_or(FontCodec::Unsupported);
                let Some(decoded) = codec.decode(&bytes) else {
                    return Err(AdapterError::InvalidAnchor(format!(
                        "PDF 单元 {} 的字体编码无法复现原文",
                        unit.id
                    )));
                };
                if decoded != anchor_op.decoded_full {
                    return Err(AdapterError::InvalidAnchor(format!(
                        "PDF 单元 {} 的原文与内容流不一致",
                        unit.id
                    )));
                }
                if *segment_index > 0 {
                    // 若本单元已在前首个操作处折行写回，则把当前碎片替换为「保留原推进量的纯数字 TJ」，
                    // 既不绘制碎片文字，又精确保持原 Tm/Tlm 轨迹，使后续文本位置零漂移。
                    if wrapped_unit_ids.contains(unit.id.as_str())
                        && matches!(op.operator.as_str(), "Tj" | "TJ")
                    {
                        let pos_info = positions.get(&op_index);
                        let f_size = pos_info.map(|p| p.font_size).unwrap_or(12.0);
                        let sp = pos_info.map(|p| p.spacing).unwrap_or(text_spacing);
                        let kern = op_tj_kerning_shift(op, &kind);
                        let adv_op = advance_preserving_show_op(
                            &decoded,
                            f_size,
                            sp,
                            codec.is_type0(),
                            kern,
                            current_font.as_ref().and_then(|n| metrics.get(n)),
                            None,
                        );
                        if let Some(new_op) = adv_op {
                            *op = new_op;
                            applied_here = true;
                        } else if set_show_text(op, &kind, Vec::new(), true) {
                            applied_here = true;
                        }
                    } else if set_show_text(op, &kind, Vec::new(), true) {
                        applied_here = true;
                    }
                    continue;
                }
                attempted_units += 1;
                let replacement_text = format!(
                    "{}{}{}",
                    unit.leading_ws,
                    single_line(translated),
                    unit.trailing_ws
                );
                let combined = matrix_mul(tm, ctm);
                let current_size_num = current_size.as_ref().and_then(operand_number);
                let current_metrics = current_font.as_ref().and_then(|name| metrics.get(name));
                let current_vertical = current_metrics.is_some_and(|m| m.vertical);
                let direction_scale = advance_direction(combined, current_vertical)
                    .map(|(_, _, scale)| scale)
                    .unwrap_or(0.0);
                let collision_limit = collision_limits.get(unit.id.as_str()).copied();
                let collision_size = current_size_num.unwrap_or(12.0);
                let collision_risk = |width: f64| {
                    collision_limit.is_some_and(|limit| {
                        direction_scale.is_finite()
                            && direction_scale > 0.01
                            && collision_size.is_finite()
                            && collision_size > 0.0
                            && width.is_finite()
                            && width > limit + 0.01
                    })
                };
                let fit_for = |fallback: Option<FallbackKind>,
                               metrics: Option<&FontMetrics>|
                 -> Option<TextFit> {
                    let size = current_size_num?;
                    current_size.as_ref()?;
                    fit_text_scale(
                        &replacement_text,
                        size,
                        combined,
                        page_box,
                        fallback,
                        metrics,
                        text_spacing,
                    )
                };
                if fit_for(None, current_metrics).is_none() {
                    if let Some(size_val) = current_size_num {
                        if direction_scale.is_finite() && direction_scale > 0.01 {
                            let source_width = estimate_text_extent(
                                &unit.source_text,
                                size_val,
                                direction_scale,
                                None,
                                current_metrics,
                                text_spacing,
                            );
                            let translated_width = estimate_text_extent(
                                &replacement_text,
                                size_val,
                                direction_scale,
                                None,
                                current_metrics,
                                text_spacing,
                            );
                            if translated_width > source_width * 1.05 + 0.01 {
                                unscaled_long_units += 1;
                            }
                        }
                    }
                }
                // 对超宽文本单元先尝试保守自动换行；不满足安全条件再走原缩放策略。
                let needs_wrap_check =
                    fit_for(None, current_metrics).is_some_and(|fit| fit.overflow);
                if needs_wrap_check && !tagged_pdf {
                    if let Some(size_val) = current_size_num {
                        let own_indices: Vec<usize> =
                            anchor_ops.iter().map(|a| a.object_index).collect();
                        // 估算本单元原文跨度宽度，避免同单元后续碎片被误判为外部邻居限宽。
                        let own_span_advance = estimate_text_extent(
                            &unit.source_text,
                            size_val,
                            direction_scale.max(1.0),
                            None,
                            current_metrics,
                            text_spacing,
                        )
                        .max(0.0);
                        let kern_shift_em = op_tj_kerning_shift(op, &kind);
                        let ctx = WrapContext {
                            page_box,
                            matrix_at_op: combined,
                            tlm_at_op: tlm,
                            kind_at_op: match kind {
                                ShowKind::Array => ShowKind::Array,
                                ShowKind::Single => ShowKind::Single,
                            },
                            rules: &page_rules,
                            page_rotation,
                            obstacles: &all_obstacles,
                            font_size: size_val,
                            spacing: text_spacing,
                            leading,
                            original_font_name: current_font.as_ref(),
                            original_size_obj: current_size.as_ref(),
                            op0_source_text: &anchor_op.decoded_full,
                        };
                        let orig_encodable = codec.encode(&replacement_text).is_some();
                        if orig_encodable {
                            let enc_closure =
                                |line: &str| -> Option<Vec<u8>> { codec.encode(line) };
                            let cur_font_slice = current_font.as_deref().unwrap_or(&[]);
                            if let Some((ins, scale_used)) = try_wrap_at_op(
                                op,
                                &replacement_text,
                                &own_indices,
                                own_span_advance,
                                &ctx,
                                &enc_closure,
                                false,
                                None,
                                current_metrics,
                                cur_font_slice,
                                kern_shift_em,
                            ) {
                                insertions.insert(op_index, ins);
                                wrapped_unit_ids.insert(unit.id.as_str());
                                applied_here = true;
                                patched_units += 1;
                                wrapped_units += 1;
                                if scale_used < 0.999 {
                                    scaled_units += 1;
                                    min_scale = min_scale.min(scale_used);
                                }
                                continue;
                            }
                        } else {
                            let base = current_font
                                .as_ref()
                                .and_then(|name| base_fonts.get(name))
                                .map(|v| v.as_slice());
                            let (fallback_kind, _) =
                                fallback_encoding(&replacement_text, base, current_vertical);
                            let fallback_name = if let Some((_, existing)) =
                                fallbacks.iter().find(|(k, _)| *k == fallback_kind)
                            {
                                existing.clone()
                            } else {
                                let name = loop {
                                    let candidate =
                                        format!("QTF{}", next_fallback_name).into_bytes();
                                    next_fallback_name += 1;
                                    if used_names.insert(candidate.clone()) {
                                        break candidate;
                                    }
                                };
                                fallbacks.push((fallback_kind, name.clone()));
                                name
                            };
                            let enc_closure = |line: &str| -> Option<Vec<u8>> {
                                Some(fallback_kind.encode(line))
                            };
                            if let Some((ins, scale_used)) = try_wrap_at_op(
                                op,
                                &replacement_text,
                                &own_indices,
                                own_span_advance,
                                &ctx,
                                &enc_closure,
                                true,
                                Some(fallback_kind),
                                None,
                                &fallback_name,
                                kern_shift_em,
                            ) {
                                insertions.insert(op_index, ins);
                                wrapped_unit_ids.insert(unit.id.as_str());
                                applied_here = true;
                                patched_units += 1;
                                fallback_units += 1;
                                wrapped_units += 1;
                                if scale_used < 0.999 {
                                    scaled_units += 1;
                                    min_scale = min_scale.min(scale_used);
                                }
                                continue;
                            }
                        }
                    }
                }
                if let Some(encoded) = codec.encode(&replacement_text) {
                    let mut fit: Option<(f64, TextFit)> = None;
                    if let (Some(size_val), Some(result)) =
                        (current_size_num, fit_for(None, current_metrics))
                    {
                        if result.scale < 0.999 {
                            fit = Some((size_val, result));
                        }
                    }
                    if set_show_text(op, &kind, encoded, false) {
                        applied_here = true;
                        patched_units += 1;
                        let final_scale = fit.map(|(_, result)| result.scale).unwrap_or(1.0);
                        if collision_risk(estimate_text_extent(
                            &replacement_text,
                            collision_size * final_scale,
                            direction_scale,
                            None,
                            current_metrics,
                            text_spacing,
                        )) {
                            collision_units += 1;
                        }
                        if let (Some(font_name), Some((size_val, result))) =
                            (current_font.clone(), fit)
                        {
                            let new_size = (size_val * result.scale) as f32;
                            let prefix = Operation::new(
                                "Tf",
                                vec![Object::Name(font_name.clone()), Object::Real(new_size)],
                            );
                            let suffix = current_size.clone().map(|orig| {
                                Operation::new("Tf", vec![Object::Name(font_name), orig])
                            });
                            insertions
                                .insert(op_index, OpInsertion::from_pair(Some(prefix), suffix));
                            scaled_units += 1;
                            min_scale = min_scale.min(result.scale);
                            if result.overflow {
                                overflow_units += 1;
                            }
                        }
                    }
                    continue;
                }

                // 原字体无法表示译文时，使用 PDF 标准替代字体（Helvetica 或
                // 预定义 CMap 的中文 CID 字体；竖排原字体使用 -V 竖排 CMap
                // 与 /DW2、/W2 竖排度量），仅替换字体与文本操作数，
                // 不改动页面尺寸、图形或其它对象。
                let base = current_font
                    .as_ref()
                    .and_then(|name| base_fonts.get(name))
                    .map(|v| v.as_slice());
                let (fallback_kind, encoded) =
                    fallback_encoding(&replacement_text, base, current_vertical);
                let fit = fit_for(Some(fallback_kind), None);
                let fallback_name = if let Some((_, existing)) =
                    fallbacks.iter().find(|(k, _)| *k == fallback_kind)
                {
                    existing.clone()
                } else {
                    let name = loop {
                        let candidate = format!("QTF{}", next_fallback_name).into_bytes();
                        next_fallback_name += 1;
                        if used_names.insert(candidate.clone()) {
                            break candidate;
                        }
                    };
                    fallbacks.push((fallback_kind, name.clone()));
                    name
                };
                if set_show_text(op, &kind, encoded, true) {
                    let final_scale = fit.map(|result| result.scale).unwrap_or(1.0);
                    if collision_risk(estimate_text_extent(
                        &replacement_text,
                        collision_size * final_scale,
                        direction_scale,
                        Some(fallback_kind),
                        None,
                        text_spacing,
                    )) {
                        collision_units += 1;
                    }
                    let (size, scaled) = match fit {
                        Some(result) if result.scale < 0.999 => {
                            let base_size = current_size_num.unwrap_or(12.0);
                            (
                                Object::Real((base_size * result.scale) as f32),
                                Some(result),
                            )
                        }
                        _ => (current_size.clone().unwrap_or(Object::Integer(12)), None),
                    };
                    let prefix = Operation::new("Tf", vec![Object::Name(fallback_name), size]);
                    let suffix = match (&current_font, &current_size) {
                        (Some(font), Some(size)) => Some(Operation::new(
                            "Tf",
                            vec![Object::Name(font.clone()), size.clone()],
                        )),
                        _ => None,
                    };
                    insertions.insert(op_index, OpInsertion::from_pair(Some(prefix), suffix));
                    applied_here = true;
                    patched_units += 1;
                    fallback_units += 1;
                    if let Some(result) = scaled {
                        scaled_units += 1;
                        min_scale = min_scale.min(result.scale);
                        if result.overflow {
                            overflow_units += 1;
                        }
                    }
                }
            }

            if !insertions.is_empty() {
                let extra_ops: usize = insertions
                    .values()
                    .map(|ins| ins.prefix.len() + ins.suffix.len())
                    .sum();
                let old_ops = std::mem::take(&mut content.operations);
                let mut rebuilt_ops = Vec::with_capacity(old_ops.len() + extra_ops);
                for (idx, op) in old_ops.into_iter().enumerate() {
                    if let Some(ins) = insertions.remove(&idx) {
                        rebuilt_ops.extend(ins.prefix);
                        if let Some(replacement) = ins.replacement {
                            rebuilt_ops.push(replacement);
                        } else {
                            rebuilt_ops.push(op);
                        }
                        rebuilt_ops.extend(ins.suffix);
                    } else {
                        rebuilt_ops.push(op);
                    }
                }
                content.operations = rebuilt_ops;
            }
            if applied_here {
                let encoded_content = content.encode().map_err(|e| {
                    AdapterError::ExportFailed(format!("PDF 内容流编码失败：{}", e))
                })?;
                page_updates.push(PageUpdate {
                    page_id: *page_id,
                    content: encoded_content,
                    fallbacks,
                });
            }
        }

        if patched_units == 0 {
            return Err(AdapterError::ExportFailed(if attempted_units > 0 {
                "原 PDF 文本对象无法安全写回".to_string()
            } else {
                "没有可写回的 PDF 文本对象".to_string()
            }));
        }

        let mut created_fonts: HashMap<FallbackKind, ObjectId> = HashMap::new();
        for update in page_updates {
            if !update.fallbacks.is_empty() {
                let mut entries = Vec::new();
                for (kind, name) in &update.fallbacks {
                    let id = if let Some(id) = created_fonts.get(kind) {
                        *id
                    } else {
                        let id = create_fallback_font(&mut doc, *kind);
                        created_fonts.insert(*kind, id);
                        id
                    };
                    entries.push((name.clone(), id));
                }
                install_page_font_resources(&mut doc, update.page_id, &entries)?;
            }
            let new_id = doc.add_object(Object::Stream(Stream::new(
                Dictionary::new(),
                update.content,
            )));
            let page = doc
                .get_dictionary_mut(update.page_id)
                .map_err(|e| AdapterError::ExportFailed(format!("更新页面失败：{}", e)))?;
            page.set("Contents", Object::Reference(new_id));
        }

        let mut out = Vec::new();
        doc.save_to(&mut out)
            .map_err(|e| AdapterError::ExportFailed(format!("写入 PDF 失败：{}", e)))?;

        let mut warnings = manifest.warnings.clone();
        if fallback_units > 0 {
            warnings.push(DocumentWarning::new(
                "pdf_fallback_font_used",
                format!(
                    "有 {} 个文本单元无法用原字体表示，已改用 PDF 标准替代字体；字体样式与文字宽度可能局部变化",
                    fallback_units
                ),
            ));
        }
        if scaled_units > 0 {
            warnings.push(DocumentWarning::new(
                "pdf_text_scaled",
                format!(
                    "有 {} 个文本单元因译文较长已自动缩小字号（最小至原字号的 {}%）",
                    scaled_units,
                    (min_scale * 100.0).round() as u32
                ),
            ));
        }
        if wrapped_units > 0 {
            warnings.push(DocumentWarning::new(
                "pdf_text_wrapped",
                format!(
                    "有 {} 个文本单元因译文较长已在下方空白区域自动换行（每处最多 {} 行，不改动原图形与其它文字位置），如折行超出所在文本框边界请导出后检查版式",
                    wrapped_units,
                    MAX_WRAP_LINES
                ),
            ));
        }
        if overflow_units > 0 {
            warnings.push(DocumentWarning::new(
                "pdf_text_overflow_risk",
                format!(
                    "有 {} 个文本单元在最小字号下仍可能超出页面可用宽度，已按最小字号输出，请导出后检查版式",
                    overflow_units
                ),
            ));
        }
        if unscaled_long_units > 0 {
            warnings.push(DocumentWarning::new(
                "pdf_text_unscaled_risk",
                format!(
                    "有 {} 个文本单元因缺少有效页面边界或文本方向异常未参与自动缩小字号，译文较长时可能超出页面，请导出后检查版式",
                    unscaled_long_units
                ),
            ));
        }
        if collision_units > 0 {
            warnings.push(DocumentWarning::new(
                "pdf_text_collision_risk",
                format!(
                    "有 {} 个文本单元因译文较长，沿文本方向估算宽度超过同一基线上相邻文本的起始位置，可能与相邻栏/单元格文字重叠，请导出后检查版式",
                    collision_units
                ),
            ));
        }
        Ok(ExportArtifact {
            extension: manifest.export_extension.clone(),
            mime_type: manifest.mime_type.clone(),
            bytes: out,
            structure_preservation: StructurePreservation::Partial,
            warnings,
            stats: super::ExportStats::default_for(units.len()),
        })
    }

    fn validate_rebuild(
        &self,
        source: &[u8],
        _manifest: &DocumentManifest,
        rebuilt: &[u8],
    ) -> Result<(), AdapterError> {
        let orig = load_pdf(source)?;
        let new = load_pdf(rebuilt)?;
        let orig_pages = orig.get_pages();
        let new_pages = new.get_pages();
        if orig_pages.len() != new_pages.len() {
            return Err(AdapterError::ExportFailed(
                "导出 PDF 的页数发生变化".to_string(),
            ));
        }
        for ((n1, id1), (n2, id2)) in orig_pages.iter().zip(new_pages.iter()) {
            if n1 != n2 {
                return Err(AdapterError::ExportFailed("PDF 页面顺序变化".to_string()));
            }
            let _ = page_content(&new, *id2)?;
            let d1 = orig
                .get_dictionary(*id1)
                .map_err(|_| AdapterError::ExportFailed("PDF 源页面对象损坏".to_string()))?;
            let d2 = new
                .get_dictionary(*id2)
                .map_err(|_| AdapterError::ExportFailed("PDF 导出页面对象损坏".to_string()))?;
            for key in [
                b"MediaBox".as_slice(),
                b"CropBox",
                b"Rotate",
                b"UserUnit",
                b"StructParents",
                b"Tabs",
            ] {
                let a = d1.get(key).ok();
                let b = d2.get(key).ok();
                if !objects_equivalent(&orig, a, &new, b) {
                    return Err(AdapterError::ExportFailed(format!(
                        "PDF 页面属性 {} 发生变化",
                        String::from_utf8_lossy(key)
                    )));
                }
            }
            let annotations_orig = annotation_objects(&orig, d1)?;
            let annotations_new = annotation_objects(&new, d2)?;
            if annotations_orig.len() != annotations_new.len() {
                return Err(AdapterError::ExportFailed(
                    "PDF 注释/链接对象数量发生变化".to_string(),
                ));
            }
            if !annotation_lists_equivalent(&annotations_orig, &annotations_new) {
                return Err(AdapterError::ExportFailed(
                    "PDF 注释/链接对象内容发生变化".to_string(),
                ));
            }
        }
        let outlines_orig = outline_object(&orig);
        let outlines_new = outline_object(&new);
        let outlines_equal = match (&outlines_orig, &outlines_new) {
            (Some(a), Some(b)) => values_numerically_equal(a, b),
            (None, None) => true,
            _ => false,
        };
        if !outlines_equal {
            return Err(AdapterError::ExportFailed(
                "PDF 书签/大纲发生变化".to_string(),
            ));
        }
        let catalog_orig = pdf_catalog(&orig)?;
        let catalog_new = pdf_catalog(&new)?;
        for key in [
            b"AcroForm".as_slice(),
            b"StructTreeRoot",
            b"MarkInfo",
            b"Metadata",
            b"OutputIntents",
            b"Lang",
        ] {
            let a = catalog_orig.get(key).ok();
            let b = catalog_new.get(key).ok();
            if !objects_equivalent(&orig, a, &new, b) {
                return Err(AdapterError::ExportFailed(format!(
                    "PDF 文档结构 {} 发生变化",
                    String::from_utf8_lossy(key)
                )));
            }
        }
        Ok(())
    }

    fn export_extension(&self, source_name: &str) -> Option<String> {
        let ext = super::extension_of(source_name);
        if ext.is_empty() {
            Some("pdf".to_string())
        } else {
            Some(ext)
        }
    }
}

fn objects_equivalent(
    a_doc: &Document,
    a: Option<&Object>,
    b_doc: &Document,
    b: Option<&Object>,
) -> bool {
    let resolve = |doc: &Document, obj: Option<&Object>| -> Option<Object> {
        let obj = obj?;
        doc.dereference(obj).ok().map(|(_, value)| value.clone())
    };
    match (resolve(a_doc, a), resolve(b_doc, b)) {
        (Some(x), Some(y)) => values_numerically_equal(&x, &y),
        (None, None) => true,
        _ => false,
    }
}

fn annotation_lists_equivalent(a: &[Object], b: &[Object]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| values_numerically_equal(x, y))
}

/// PDF 数字写回再解析时 0.0 常变成整数 0；结构校验按数值语义比较，
/// 避免把等价数字误报成版式变化。
fn values_numerically_equal(a: &Object, b: &Object) -> bool {
    match (a, b) {
        (Object::Integer(x), Object::Integer(y)) => x == y,
        (Object::Real(x), Object::Real(y)) => {
            let scale = 1.0 + x.abs().max(y.abs());
            (x - y).abs() <= 1e-5 * scale
        }
        (Object::Integer(x), Object::Real(y)) | (Object::Real(y), Object::Integer(x)) => {
            let xf = *x as f64;
            let yf = *y as f64;
            let scale = 1.0 + xf.abs().max(yf.abs());
            (xf - yf).abs() <= 1e-5 * scale
        }
        (Object::Array(xs), Object::Array(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| values_numerically_equal(x, y))
        }
        (Object::Dictionary(xs), Object::Dictionary(ys)) => {
            xs.len() == ys.len()
                && xs.iter().all(|(key, x)| {
                    ys.get(key)
                        .map(|y| values_numerically_equal(x, y))
                        .unwrap_or(false)
                })
        }
        (Object::String(xs, fx), Object::String(ys, fy)) => xs == ys && fx == fy,
        _ => a == b,
    }
}

fn annotation_objects(doc: &Document, page: &Dictionary) -> Result<Vec<Object>, AdapterError> {
    let array = match page.get(b"Annots") {
        Ok(Object::Array(arr)) => arr.clone(),
        Ok(Object::Reference(id)) => match doc.get_object(*id) {
            Ok(Object::Array(arr)) => arr.clone(),
            _ => return Ok(Vec::new()),
        },
        _ => return Ok(Vec::new()),
    };
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        match item {
            Object::Reference(id) => {
                let reference = Object::Reference(id);
                let (_, value) = doc
                    .dereference(&reference)
                    .map_err(|_| AdapterError::ExportFailed("PDF 注释对象损坏".to_string()))?;
                out.push(value.clone());
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

fn outline_object(doc: &Document) -> Option<Object> {
    let root = doc.trailer.get(b"Root").ok()?;
    let (_, catalog) = doc.dereference(root).ok()?;
    let outlines = catalog.as_dict().ok()?.get(b"Outlines").ok()?;
    doc.dereference(outlines).ok().map(|(_, v)| v.clone())
}

fn pdf_catalog(doc: &Document) -> Result<Dictionary, AdapterError> {
    let root = doc
        .trailer
        .get(b"Root")
        .map_err(|_| AdapterError::ExportFailed("PDF 缺少 Catalog".to_string()))?;
    let (_, value) = doc
        .dereference(root)
        .map_err(|_| AdapterError::ExportFailed("PDF Catalog 损坏".to_string()))?;
    value
        .as_dict()
        .cloned()
        .map_err(|_| AdapterError::ExportFailed("PDF Catalog 类型错误".to_string()))
}

#[cfg(test)]
mod tests {
    use super::super::{StructuredDocument, UnitResult};

    fn build_pdf(content: &str) -> Vec<u8> {
        let objects: Vec<String> = vec![
            "1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Outlines 6 0 R >>\nendobj\n".to_string(),
            "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n".to_string(),
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Rotate 0 /Annots [7 0 R] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n".to_string(),
            "4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>\nendobj\n".to_string(),
            format!(
                "5 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
                content.len(),
                content
            ),
            "6 0 obj\n<< /Type /Outlines /First 8 0 R /Last 8 0 R /Count 1 >>\nendobj\n".to_string(),
            "7 0 obj\n<< /Type /Annot /Subtype /Link /Rect [72 700 200 730] /Border [0 0 0] /A << /S /URI /URI (https://example.invalid/doc) >> >>\nendobj\n".to_string(),
            "8 0 obj\n<< /Title (Chapter One) /Parent 6 0 R /Dest [3 0 R /Fit] >>\nendobj\n".to_string(),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for obj in &objects {
            offsets.push(out.len());
            out.extend_from_slice(obj.as_bytes());
        }
        let xref_pos = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets {
            out.extend_from_slice(format!("{:010} 00000 n \n", off).as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                objects.len() + 1,
                xref_pos
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn pdf_digital_text_round_trip_preserves_page_boxes() {
        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Hello PDF) Tj ET");
        let doc = StructuredDocument::analyze(&pdf, "sample.pdf").unwrap();
        assert_eq!(
            doc.manifest.capabilities.structure_preservation,
            super::StructurePreservation::Partial
        );
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "Hello PDF");
        let results = vec![UnitResult::done(&doc.units[0], "Bonjour PDF")];
        let artifact = doc.rebuild(&results).unwrap();
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "Bonjour PDF");
        // 页面尺寸/旋转未变
        let orig_doc = lopdf::Document::load_mem(&pdf).unwrap();
        let new_doc = lopdf::Document::load_mem(&artifact.bytes).unwrap();
        let op = orig_doc.get_dictionary(orig_doc.get_pages()[&1]).unwrap();
        let np = new_doc.get_dictionary(new_doc.get_pages()[&1]).unwrap();
        assert_eq!(op.get(b"MediaBox").unwrap(), np.get(b"MediaBox").unwrap());
    }

    #[test]
    fn pdf_memory_budget_rejects_when_headroom_is_too_small() {
        // 构造 trailer /Size = 61000 的对象规模（与实测 NIST /Size=60998 同级）。
        let mut pdf = b"%PDF-1.7\n".to_vec();
        pdf.extend_from_slice(b"trailer\n<< /Root 1 0 R /Size 61000 >>\nstartxref\n9\n%%EOF\n");
        let estimated = super::estimate_pdf_load_bytes(&pdf);
        assert_eq!(super::estimate_pdf_object_count(&pdf), 61_000);
        assert!(
            estimated > 150 * 1024 * 1024,
            "6.1 万对象预估内存应超过 150MB（模型估值约 {}MB）",
            estimated / 1048576
        );

        // 正常可用内存充足（如 8GB commit 余量）：内存预算放行（交由后续 2 万单元等业务上限判断）。
        assert!(
            super::check_pdf_memory_budget_with(&pdf, Some(8 * 1024 * 1024 * 1024), None).is_ok()
        );

        // Job Object / 系统可用内存受限（例如 160MB 余量，安全预算 55% = 88MB）：在加载前拒绝，
        // 绝不进入 lopdf 分配对象图，因此不会触发分配失败 abort。
        let err =
            super::check_pdf_memory_budget_with(&pdf, Some(160 * 1024 * 1024), None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("解析预计需要约"), "实际错误：{}", msg);
        assert!(
            msg.contains("为避免内存耗尽导致程序崩溃已停止加载"),
            "实际错误：{}",
            msg
        );
        assert!(msg.contains("拆分后导入"), "实际错误：{}", msg);

        // 非 Windows 无系统余量查询（None）：绝对对象图预算 384MB 仍生效。
        let huge = super::check_pdf_memory_budget_with(&pdf, None, Some(500 * 1024 * 1024));
        assert!(huge.is_err());
        assert!(super::check_pdf_memory_budget_with(&pdf, None, Some(100 * 1024 * 1024)).is_ok());
    }

    #[test]
    fn pdf_memory_budget_counts_objstm_declared_n() {
        let pdf = b"%PDF-1.7\n1 0 obj\n<< /Type /ObjStm /N 65000 /First 100 /Length 200 >>\nstream\nxxxxxxxxxx\nendstream\nendobj\n";
        assert_eq!(super::estimate_pdf_object_count(pdf), 65_000);
        // 小 N 不应误伤普通小 PDF
        let small =
            super::estimate_pdf_object_count(&build_pdf("BT /F1 12 Tf 72 720 Td (Hi) Tj ET"));
        assert!(small < 100, "普通单页 PDF 对象规模应很小，实际 {}", small);
    }

    #[test]
    fn bounded_stream_stops_flate_decompression_bomb() {
        use flate2::{write::ZlibEncoder, Compression};
        use lopdf::{Dictionary, Object, Stream};
        use std::io::Write;

        // 16MB 全零字节压缩后仅 ~16KB，超 1MB 上限：必须回退原始字节且输出长度不超过 1MB。
        let raw = vec![0u8; 16 * 1024 * 1024];
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(&raw).unwrap();
        let compressed = encoder.finish().unwrap();
        assert!(compressed.len() < 64 * 1024);

        let mut dict = Dictionary::new();
        dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let stream = Stream::new(dict, compressed.clone());
        let out = super::bounded_stream_bytes(&stream, 1024 * 1024);
        assert_eq!(out, compressed, "超限时回退压缩字节，不展开炸弹内容");
        assert!(out.len() < 64 * 1024);

        // 正常压缩文本在限额内照常解码
        let small_raw = b"BT /F1 12 Tf 72 720 Td (Hello PDF) Tj ET";
        let mut enc2 = ZlibEncoder::new(Vec::new(), Compression::default());
        enc2.write_all(small_raw).unwrap();
        let comp2 = enc2.finish().unwrap();
        let mut d2 = Dictionary::new();
        d2.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let s2 = Stream::new(d2, comp2);
        assert_eq!(super::bounded_stream_bytes(&s2, 1024), small_raw);
    }

    #[test]
    fn bounded_stream_decodes_ascii85_and_png_predictor() {
        use lopdf::{Dictionary, Object, Stream};

        let mut d = Dictionary::new();
        d.set("Filter", Object::Name(b"ASCII85Decode".to_vec()));
        let s = Stream::new(d, b"87cURD_*#TDf+!C~>".to_vec());
        // 使用简短合法串核对：测试长度不超上限
        let mut d_ok = Dictionary::new();
        d_ok.set("Filter", Object::Name(b"ASCII85Decode".to_vec()));
        let s_ok = Stream::new(d_ok, b"z~>".to_vec());
        assert_eq!(super::bounded_stream_bytes(&s_ok, 128), vec![0, 0, 0, 0]);
        let _ = s;

        // PNG Sub predictor (12)：原始 2 行 3 字节，每行首字节为滤波器类型 0
        let raw_rows = vec![0u8, 10, 20, 30, 0u8, 40, 50, 60];
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        use std::io::Write;
        enc.write_all(&raw_rows).unwrap();
        let comp = enc.finish().unwrap();
        let mut dict = Dictionary::new();
        dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
        let mut params = Dictionary::new();
        params.set("Predictor", Object::Integer(12));
        params.set("Colors", Object::Integer(3));
        params.set("BitsPerComponent", Object::Integer(8));
        params.set("Columns", Object::Integer(1));
        dict.set("DecodeParms", Object::Dictionary(params));
        let st = Stream::new(dict, comp);
        assert_eq!(
            super::bounded_stream_bytes(&st, 64),
            vec![10, 20, 30, 40, 50, 60]
        );
    }

    #[test]
    fn pdf_analyze_still_succeeds_with_normal_memory_budget() {
        // 确认预检不阻断正常小文件（默认系统余量路径 + load_pdf）。
        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Normal memory) Tj ET");
        let doc = StructuredDocument::analyze(&pdf, "normal.pdf").unwrap();
        assert_eq!(doc.units[0].source_text, "Normal memory");
    }

    #[test]
    fn pdf_scan_without_text_is_rejected() {
        let pdf = build_pdf("BT /F1 12 Tf ET");
        let err = StructuredDocument::analyze(&pdf, "scan.pdf").unwrap_err();
        assert_eq!(err, super::AdapterError::ScannedDocument);
    }

    #[test]
    fn pdf_reports_signature_and_pages_without_text() {
        use lopdf::{Dictionary, Object, StringFormat};

        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Signed Hello) Tj ET");
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();

        let mut sig = Dictionary::new();
        sig.set("Type", Object::Name(b"Sig".to_vec()));
        sig.set(
            "ByteRange",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(10),
                Object::Integer(20),
                Object::Integer(10),
            ]),
        );
        sig.set(
            "Contents",
            Object::String(vec![0u8; 8], StringFormat::Hexadecimal),
        );
        let sig_id = doc.add_object(Object::Dictionary(sig));

        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(vec![Object::Reference(sig_id)]));
        acro.set("SigFlags", Object::Integer(3));
        doc.catalog_mut()
            .unwrap()
            .set("AcroForm", Object::Dictionary(acro));

        // 第二页没有任何文本/字体操作，模拟纯图片页或空白页。
        let mut blank = Dictionary::new();
        blank.set("Type", Object::Name(b"Page".to_vec()));
        blank.set("Parent", Object::Reference((2, 0)));
        blank.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(612),
                Object::Integer(792),
            ]),
        );
        blank.set("Resources", Object::Dictionary(Dictionary::new()));
        let blank_id = doc.add_object(Object::Dictionary(blank));
        {
            let pages = doc.get_dictionary_mut((2, 0)).unwrap();
            pages.set(
                "Kids",
                Object::Array(vec![Object::Reference((3, 0)), Object::Reference(blank_id)]),
            );
            pages.set("Count", Object::Integer(2));
        }

        let mut signed_bytes = Vec::new();
        doc.save_to(&mut signed_bytes).unwrap();

        let analyzed = StructuredDocument::analyze(&signed_bytes, "signed.pdf").unwrap();
        assert_eq!(analyzed.units.len(), 1);
        let signature = analyzed
            .manifest
            .warnings
            .iter()
            .find(|w| w.code == "pdf_signature_detected")
            .expect("应提示数字签名");
        assert!(signature.message.contains("原签名失效"));
        assert!(signature.message.contains("不再具有有效签名"));
        assert!(signature.message.contains("另存文件"));
        assert!(analyzed
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pdf_pages_without_text" && w.message.contains("第 2 页")));

        let results = vec![UnitResult::done(&analyzed.units[0], "Hallo")];
        let artifact = analyzed.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_signature_detected"));
    }

    #[test]
    fn pdf_reports_pdfa_warning_from_xmp_and_output_intent_and_allows_export() {
        use lopdf::{Dictionary, Object, Stream, StringFormat};

        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Archive Hello) Tj ET");
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();
        let xmp = br#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
 <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <rdf:Description rdf:about="" xmlns:pdfaid="http://www.aiim.org/pdfa/ns/id/">
   <pdfaid:part>2</pdfaid:part>
   <pdfaid:conformance>B</pdfaid:conformance>
  </rdf:Description>
 </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
        let mut meta_dict = Dictionary::new();
        meta_dict.set("Type", Object::Name(b"Metadata".to_vec()));
        meta_dict.set("Subtype", Object::Name(b"XML".to_vec()));
        let meta_id = doc.add_object(Object::Stream(Stream::new(meta_dict, xmp.to_vec())));
        let mut intent = Dictionary::new();
        intent.set("Type", Object::Name(b"OutputIntent".to_vec()));
        intent.set("S", Object::Name(b"GTS_PDFA1".to_vec()));
        intent.set(
            "OutputConditionIdentifier",
            Object::String(b"sRGB".to_vec(), StringFormat::Literal),
        );
        let intent_id = doc.add_object(Object::Dictionary(intent));
        {
            let catalog = doc.catalog_mut().unwrap();
            catalog.set("Metadata", Object::Reference(meta_id));
            catalog.set(
                "OutputIntents",
                Object::Array(vec![Object::Reference(intent_id)]),
            );
        }
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        let analyzed = StructuredDocument::analyze(&bytes, "pdfa.pdf").unwrap();
        let archive = analyzed
            .manifest
            .warnings
            .iter()
            .find(|w| w.code == "pdf_archive_conformance_risk")
            .expect("应提示 PDF/A 归档一致性风险");
        assert!(
            archive.message.contains("PDF/A-2B"),
            "实际提示：{}",
            archive.message
        );
        assert!(!analyzed
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pdf_tagged_structure_preserved"));

        let results = vec![UnitResult::done(&analyzed.units[0], "Bonjour")];
        let artifact = analyzed.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_archive_conformance_risk"));
        let out = lopdf::Document::load_mem(&artifact.bytes).unwrap();
        let catalog = out.catalog().unwrap();
        assert!(catalog.get(b"OutputIntents").is_ok());
        assert!(catalog.get(b"Metadata").is_ok());
    }

    #[test]
    fn pdf_detects_pdfa_from_output_intent_without_xmp() {
        use lopdf::{Dictionary, Object, StringFormat};

        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Archive Hello) Tj ET");
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();
        let mut intent = Dictionary::new();
        intent.set("Type", Object::Name(b"OutputIntent".to_vec()));
        intent.set("S", Object::Name(b"GTS_PDFA1".to_vec()));
        intent.set(
            "OutputConditionIdentifier",
            Object::String(b"sRGB".to_vec(), StringFormat::Literal),
        );
        let intent_id = doc.add_object(Object::Dictionary(intent));
        doc.catalog_mut().unwrap().set(
            "OutputIntents",
            Object::Array(vec![Object::Reference(intent_id)]),
        );
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        let analyzed = StructuredDocument::analyze(&bytes, "pdfa-intent.pdf").unwrap();
        let archive = analyzed
            .manifest
            .warnings
            .iter()
            .find(|w| w.code == "pdf_archive_conformance_risk")
            .expect("应提示 PDF/A 输出意图");
        assert!(
            archive.message.contains("GTS_PDFA1"),
            "实际提示：{}",
            archive.message
        );
    }

    #[test]
    fn pdf_reports_tagged_structure_warning_and_preserves_structure() {
        use lopdf::{Dictionary, Object};

        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Tagged Hello) Tj ET");
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();
        let mut mark = Dictionary::new();
        mark.set("Marked", Object::Boolean(true));
        let mut struct_root = Dictionary::new();
        struct_root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        struct_root.set("K", Object::Array(Vec::new()));
        {
            let catalog = doc.catalog_mut().unwrap();
            catalog.set("MarkInfo", Object::Dictionary(mark));
            catalog.set("StructTreeRoot", Object::Dictionary(struct_root));
        }
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        let analyzed = StructuredDocument::analyze(&bytes, "tagged.pdf").unwrap();
        assert!(analyzed
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pdf_tagged_structure_preserved"));
        assert!(!analyzed
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pdf_archive_conformance_risk"));

        let results = vec![UnitResult::done(&analyzed.units[0], "Bonjour")];
        let artifact = analyzed.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_tagged_structure_preserved"));
        let out = lopdf::Document::load_mem(&artifact.bytes).unwrap();
        let catalog = out.catalog().unwrap();
        assert!(catalog.get(b"StructTreeRoot").is_ok());
        assert!(catalog.get(b"MarkInfo").is_ok());
    }

    #[test]
    fn pdf_pages_without_text_classifies_image_and_blank_pages() {
        use lopdf::{Dictionary, Object, Stream};

        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Hello) Tj ET");
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();

        let mut image_dict = Dictionary::new();
        image_dict.set("Type", Object::Name(b"XObject".to_vec()));
        image_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        image_dict.set("Width", Object::Integer(1));
        image_dict.set("Height", Object::Integer(1));
        image_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        image_dict.set("BitsPerComponent", Object::Integer(8));
        image_dict.set("Length", Object::Integer(1));
        let image_id = doc.add_object(Object::Stream(Stream::new(image_dict, vec![0u8])));

        // 第 1 页只有文本与实际未使用的图片资源，不应被归类为混合页。
        let page1_id = doc.get_pages()[&1];
        let mut page1_xobjects = Dictionary::new();
        page1_xobjects.set("Im1", Object::Reference(image_id));
        let mut page1_fonts = Dictionary::new();
        page1_fonts.set("F1", Object::Reference((4, 0)));
        let mut page1_resources = Dictionary::new();
        page1_resources.set("Font", Object::Dictionary(page1_fonts));
        page1_resources.set("XObject", Object::Dictionary(page1_xobjects));
        doc.get_dictionary_mut(page1_id)
            .unwrap()
            .set("Resources", Object::Dictionary(page1_resources.clone()));

        let image_content_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            b"q 100 0 0 100 10 10 cm /Im1 Do Q".to_vec(),
        )));
        let mut image_page = Dictionary::new();
        image_page.set("Type", Object::Name(b"Page".to_vec()));
        image_page.set("Parent", Object::Reference((2, 0)));
        image_page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(300),
                Object::Integer(200),
            ]),
        );
        let mut xobjects = Dictionary::new();
        xobjects.set("Im1", Object::Reference(image_id));
        let mut resources = Dictionary::new();
        resources.set("XObject", Object::Dictionary(xobjects));
        image_page.set("Resources", Object::Dictionary(resources));
        image_page.set("Contents", Object::Reference(image_content_id));
        let image_page_id = doc.add_object(Object::Dictionary(image_page));

        let mut blank_page = Dictionary::new();
        blank_page.set("Type", Object::Name(b"Page".to_vec()));
        blank_page.set("Parent", Object::Reference((2, 0)));
        blank_page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(300),
                Object::Integer(200),
            ]),
        );
        blank_page.set("Resources", Object::Dictionary(Dictionary::new()));
        let blank_page_id = doc.add_object(Object::Dictionary(blank_page));

        // 第 4 页同时包含文本并实际绘制图片，归类为混合（文本+图片）页。
        let mixed_content_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 720 Td (Mixed) Tj ET q 10 0 0 10 10 10 cm /Im1 Do Q".to_vec(),
        )));
        let mut mixed_page = Dictionary::new();
        mixed_page.set("Type", Object::Name(b"Page".to_vec()));
        mixed_page.set("Parent", Object::Reference((2, 0)));
        mixed_page.set(
            "MediaBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(300),
                Object::Integer(200),
            ]),
        );
        mixed_page.set("Resources", Object::Dictionary(page1_resources));
        mixed_page.set("Contents", Object::Reference(mixed_content_id));
        let mixed_page_id = doc.add_object(Object::Dictionary(mixed_page));

        {
            let pages = doc.get_dictionary_mut((2, 0)).unwrap();
            pages.set(
                "Kids",
                Object::Array(vec![
                    Object::Reference((3, 0)),
                    Object::Reference(image_page_id),
                    Object::Reference(blank_page_id),
                    Object::Reference(mixed_page_id),
                ]),
            );
            pages.set("Count", Object::Integer(4));
        }
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        let analyzed = StructuredDocument::analyze(&bytes, "mixed.pdf").unwrap();
        let warning = analyzed
            .manifest
            .warnings
            .iter()
            .find(|w| w.code == "pdf_pages_without_text")
            .expect("应提示无文本页面");
        assert!(
            warning.message.contains("图片/扫描页 1 页：第 2 页"),
            "实际提示：{}",
            warning.message
        );
        assert!(
            warning
                .message
                .contains("无图片的空白/纯图形页 1 页：第 3 页"),
            "实际提示：{}",
            warning.message
        );
        assert!(warning.message.contains("未启用 OCR"));
        assert!(!warning.message.contains("第 1 页"));
        assert!(!warning.message.contains("第 4 页"));
        let mixed = analyzed
            .manifest
            .warnings
            .iter()
            .find(|w| w.code == "pdf_mixed_pages")
            .expect("应提示混合页图片文字保持原样");
        assert!(
            mixed.message.contains("第 4 页"),
            "实际提示：{}",
            mixed.message
        );
        assert!(mixed.message.contains("未启用 OCR"));
        assert!(!mixed.message.contains("第 1 页"));
        assert!(!mixed.message.contains("第 2 页"));
        assert!(analyzed.manifest.capabilities.notes.iter().any(|note| note
            == "页面分类：文本页 1、混合（文本+图片）页 1、图片/扫描页 1、空白/纯图形页 1"));
    }

    #[test]
    fn pdf_form_xobject_image_is_classified_as_mixed() {
        use lopdf::{Dictionary, Object, Stream};

        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Hello) Tj ET");
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();

        let mut image_dict = Dictionary::new();
        image_dict.set("Type", Object::Name(b"XObject".to_vec()));
        image_dict.set("Subtype", Object::Name(b"Image".to_vec()));
        image_dict.set("Width", Object::Integer(1));
        image_dict.set("Height", Object::Integer(1));
        image_dict.set("ColorSpace", Object::Name(b"DeviceGray".to_vec()));
        image_dict.set("BitsPerComponent", Object::Integer(8));
        image_dict.set("Length", Object::Integer(1));
        let image_id = doc.add_object(Object::Stream(Stream::new(image_dict, vec![0u8])));

        let mut form_xobjects = Dictionary::new();
        form_xobjects.set("Im1", Object::Reference(image_id));
        let mut form_resources = Dictionary::new();
        form_resources.set("XObject", Object::Dictionary(form_xobjects));
        let mut form_dict = Dictionary::new();
        form_dict.set("Type", Object::Name(b"XObject".to_vec()));
        form_dict.set("Subtype", Object::Name(b"Form".to_vec()));
        form_dict.set(
            "BBox",
            Object::Array(vec![
                Object::Integer(0),
                Object::Integer(0),
                Object::Integer(10),
                Object::Integer(10),
            ]),
        );
        form_dict.set("Resources", Object::Dictionary(form_resources));
        let form_id = doc.add_object(Object::Stream(Stream::new(
            form_dict,
            b"q 10 0 0 10 0 0 cm /Im1 Do Q".to_vec(),
        )));

        let page_id = doc.get_pages()[&1];
        let resources = doc
            .get_dictionary(page_id)
            .unwrap()
            .get(b"Resources")
            .unwrap()
            .as_dict()
            .unwrap()
            .clone();
        let mut resources = resources;
        let mut page_xobjects = Dictionary::new();
        page_xobjects.set("Fm1", Object::Reference(form_id));
        resources.set("XObject", Object::Dictionary(page_xobjects));
        let content_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            b"BT /F1 12 Tf 72 720 Td (Hello) Tj ET q /Fm1 Do Q".to_vec(),
        )));
        let page = doc.get_dictionary_mut(page_id).unwrap();
        page.set("Resources", Object::Dictionary(resources));
        page.set("Contents", Object::Reference(content_id));

        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let analyzed = StructuredDocument::analyze(&bytes, "form.pdf").unwrap();
        assert_eq!(analyzed.units.len(), 1);
        assert!(analyzed
            .manifest
            .warnings
            .iter()
            .any(|w| { w.code == "pdf_mixed_pages" && w.message.contains("第 1 页") }));
        assert!(analyzed.manifest.capabilities.notes.iter().any(|note| note
            == "页面分类：文本页 0、混合（文本+图片）页 1、图片/扫描页 0、空白/纯图形页 0"));
    }

    #[test]
    fn pdf_line_grouping_combines_adjacent_ops_and_clears_remainder() {
        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Hel) Tj 10 0 Td (lo) Tj ET");
        let doc = StructuredDocument::analyze(&pdf, "grouped.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "Hello");
        match &doc.units[0].anchor {
            super::TextAnchor::Pdf { ops, .. } => assert_eq!(ops.len(), 2),
            other => panic!("锚点类型错误：{:?}", other),
        }
        let results = vec![UnitResult::done(&doc.units[0], "Hallo")];
        let artifact = doc.rebuild(&results).unwrap();
        let reanalyzed = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(reanalyzed.units.len(), 1);
        assert_eq!(reanalyzed.units[0].source_text, "Hallo");
    }

    #[test]
    fn pdf_cjk_translation_uses_standard_fallback_font() {
        let pdf = build_pdf("BT /F1 12 Tf (Hello) Tj ET");
        let doc = StructuredDocument::analyze(&pdf, "sample.pdf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], "你好世界")];
        let artifact = doc.rebuild(&results).unwrap();
        assert_eq!(artifact.stats.translated_units, 1);
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_fallback_font_used"));
        let reanalyzed = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert!(reanalyzed
            .units
            .iter()
            .any(|u| u.source_text.contains("你好世界")));
        let orig = lopdf::Document::load_mem(&pdf).unwrap();
        let new = lopdf::Document::load_mem(&artifact.bytes).unwrap();
        let orig_box = orig
            .get_dictionary(orig.get_pages()[&1])
            .unwrap()
            .get(b"MediaBox")
            .unwrap()
            .clone();
        let new_box = new
            .get_dictionary(new.get_pages()[&1])
            .unwrap()
            .get(b"MediaBox")
            .unwrap()
            .clone();
        assert_eq!(orig_box, new_box);
    }

    #[test]
    fn pdf_latin_translation_falls_back_to_helvetica_when_original_font_lacks_glyphs() {
        let mut raw = lopdf::Document::load_mem(&build_pdf("BT /F1 12 Tf (Hello) Tj ET")).unwrap();
        let font = raw.get_object_mut((4, 0)).unwrap().as_dict_mut().unwrap();
        font.set(
            "Encoding",
            lopdf::Object::Name(b"MacRomanEncoding".to_vec()),
        );
        let mut pdf = Vec::new();
        raw.save_to(&mut pdf).unwrap();
        let doc = StructuredDocument::analyze(&pdf, "sample.pdf").unwrap();
        // MacRoman 原字体不能表示 Š，但 WinAnsi 可以，应回退到 Helvetica。
        let results = vec![UnitResult::done(&doc.units[0], "Bonjour Š")];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_fallback_font_used"));
        let reanalyzed = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert!(reanalyzed
            .units
            .iter()
            .any(|u| u.source_text.contains("Bonjour Š")));
    }

    #[test]
    fn pdf_preserves_links_annotations_and_bookmarks() {
        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Hello PDF) Tj ET");
        let doc = StructuredDocument::analyze(&pdf, "annotated.pdf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], "Bonjour PDF")];
        let artifact = doc.rebuild(&results).unwrap();
        let orig = lopdf::Document::load_mem(&pdf).unwrap();
        let new = lopdf::Document::load_mem(&artifact.bytes).unwrap();
        let page_orig = orig.get_dictionary(orig.get_pages()[&1]).unwrap();
        let page_new = new.get_dictionary(new.get_pages()[&1]).unwrap();
        assert_eq!(
            super::annotation_objects(&orig, page_orig).unwrap(),
            super::annotation_objects(&new, page_new).unwrap(),
            "链接注释必须原样保留"
        );
        let annots = super::annotation_objects(&new, page_new).unwrap();
        let link = annots[0].as_dict().unwrap();
        let action = link.get(b"A").unwrap().as_dict().unwrap();
        match action.get(b"URI").unwrap() {
            super::Object::String(bytes, _) => {
                assert_eq!(bytes, b"https://example.invalid/doc")
            }
            other => panic!("URI 应为字符串：{:?}", other),
        }
        let outlines = super::outline_object(&new).unwrap();
        assert_eq!(outlines, super::outline_object(&orig).unwrap());
        assert_eq!(page_new.get(b"Rotate").unwrap().as_i64().unwrap(), 0);
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "Bonjour PDF");
    }

    #[test]
    fn pdf_tj_array_is_aggregated_and_rewritten() {
        let pdf = build_pdf("BT /F1 12 Tf [(Hel) -20 (lo)] TJ ET");
        let doc = StructuredDocument::analyze(&pdf, "kerning.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "Hello");
        let results = vec![UnitResult::done(&doc.units[0], "Hallo")];
        let artifact = doc.rebuild(&results).unwrap();
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "Hallo");
    }

    fn pdf_with_media_box(content: &str, media_box: [i64; 4]) -> Vec<u8> {
        let base = build_pdf(content);
        let mut doc = lopdf::Document::load_mem(&base).unwrap();
        let page_id = doc.get_pages()[&1];
        doc.get_dictionary_mut(page_id).unwrap().set(
            "MediaBox",
            lopdf::Object::Array(media_box.into_iter().map(lopdf::Object::Integer).collect()),
        );
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn pdf_with_vertical_type0_font(
        content: &str,
        media_box: [i64; 4],
        dw2: [i64; 2],
        w2: Vec<lopdf::Object>,
    ) -> Vec<u8> {
        use lopdf::{Dictionary, Object};

        let base = build_pdf(content);
        let mut doc = lopdf::Document::load_mem(&base).unwrap();
        let mut cid = Dictionary::new();
        cid.set("Type", Object::Name(b"Font".to_vec()));
        cid.set("Subtype", Object::Name(b"CIDFontType2".to_vec()));
        cid.set("BaseFont", Object::Name(b"TestCJK".to_vec()));
        cid.set("DW", Object::Integer(500));
        cid.set(
            "W",
            Object::Array(vec![
                Object::Integer(65),
                Object::Array(vec![Object::Integer(500)]),
            ]),
        );
        cid.set(
            "DW2",
            Object::Array(dw2.into_iter().map(Object::Integer).collect()),
        );
        cid.set("W2", Object::Array(w2));
        let cid_id = doc.add_object(Object::Dictionary(cid));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type0".to_vec()));
        font.set("BaseFont", Object::Name(b"TestCJK".to_vec()));
        font.set("Encoding", Object::Name(b"UniGB-UCS2-V".to_vec()));
        font.set(
            "DescendantFonts",
            Object::Array(vec![Object::Reference(cid_id)]),
        );
        doc.objects.insert((4, 0), Object::Dictionary(font));
        let page_id = doc.get_pages()[&1];
        doc.get_dictionary_mut(page_id).unwrap().set(
            "MediaBox",
            Object::Array(media_box.into_iter().map(Object::Integer).collect()),
        );
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn pdf_with_vertical_tounicode_font(
        content: &str,
        media_box: [i64; 4],
        to_unicode: &str,
        dw2: [i64; 2],
        w2: Vec<lopdf::Object>,
    ) -> Vec<u8> {
        use lopdf::{Dictionary, Object, Stream};

        let base = build_pdf(content);
        let mut doc = lopdf::Document::load_mem(&base).unwrap();
        let mut cid = Dictionary::new();
        cid.set("Type", Object::Name(b"Font".to_vec()));
        cid.set("Subtype", Object::Name(b"CIDFontType2".to_vec()));
        cid.set("BaseFont", Object::Name(b"TestCJK".to_vec()));
        cid.set("DW", Object::Integer(500));
        cid.set(
            "W",
            Object::Array(vec![
                Object::Integer(65),
                Object::Array(vec![Object::Integer(500)]),
            ]),
        );
        cid.set(
            "DW2",
            Object::Array(dw2.into_iter().map(Object::Integer).collect()),
        );
        cid.set("W2", Object::Array(w2));
        let cid_id = doc.add_object(Object::Dictionary(cid));
        let to_unicode_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            to_unicode.as_bytes().to_vec(),
        )));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type0".to_vec()));
        font.set("BaseFont", Object::Name(b"TestCJK".to_vec()));
        font.set("Encoding", Object::Name(b"UniGB-UCS2-V".to_vec()));
        font.set("ToUnicode", Object::Reference(to_unicode_id));
        font.set(
            "DescendantFonts",
            Object::Array(vec![Object::Reference(cid_id)]),
        );
        doc.objects.insert((4, 0), Object::Dictionary(font));
        let page_id = doc.get_pages()[&1];
        doc.get_dictionary_mut(page_id).unwrap().set(
            "MediaBox",
            Object::Array(media_box.into_iter().map(Object::Integer).collect()),
        );
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn pdf_with_embedded_cmap_stream(
        content: &str,
        media_box: [i64; 4],
        cmap_text: &str,
        wmode_in_dict: Option<i64>,
        use_cmap: Option<&str>,
        to_unicode: Option<&str>,
    ) -> Vec<u8> {
        use lopdf::{Dictionary, Object, Stream};

        let base = build_pdf(content);
        let mut doc = lopdf::Document::load_mem(&base).unwrap();
        let mut cmap_dict = Dictionary::new();
        cmap_dict.set("Type", Object::Name(b"CMap".to_vec()));
        if let Some(mode) = wmode_in_dict {
            cmap_dict.set("WMode", Object::Integer(mode));
        }
        if let Some(name) = use_cmap {
            cmap_dict.set("UseCMap", Object::Name(name.as_bytes().to_vec()));
        }
        let cmap_id = doc.add_object(Object::Stream(Stream::new(
            cmap_dict,
            cmap_text.as_bytes().to_vec(),
        )));
        let mut cid = Dictionary::new();
        cid.set("Type", Object::Name(b"Font".to_vec()));
        cid.set("Subtype", Object::Name(b"CIDFontType2".to_vec()));
        cid.set("BaseFont", Object::Name(b"TestCJK".to_vec()));
        cid.set("DW", Object::Integer(1000));
        cid.set(
            "W",
            Object::Array(vec![
                Object::Integer(1),
                Object::Integer(95),
                Object::Integer(500),
            ]),
        );
        let cid_id = doc.add_object(Object::Dictionary(cid));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type0".to_vec()));
        font.set("BaseFont", Object::Name(b"TestCJK".to_vec()));
        font.set("Encoding", Object::Reference(cmap_id));
        if let Some(text) = to_unicode {
            let to_unicode_id = doc.add_object(Object::Stream(Stream::new(
                Dictionary::new(),
                text.as_bytes().to_vec(),
            )));
            font.set("ToUnicode", Object::Reference(to_unicode_id));
        }
        font.set(
            "DescendantFonts",
            Object::Array(vec![Object::Reference(cid_id)]),
        );
        doc.objects.insert((4, 0), Object::Dictionary(font));
        let page_id = doc.get_pages()[&1];
        doc.get_dictionary_mut(page_id).unwrap().set(
            "MediaBox",
            Object::Array(media_box.into_iter().map(Object::Integer).collect()),
        );
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn minimal_sfnt_with_cmap(cmap: &[u8]) -> Vec<u8> {
        let mut font = Vec::new();
        font.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        font.extend_from_slice(&1u16.to_be_bytes());
        font.extend_from_slice(&0u16.to_be_bytes());
        font.extend_from_slice(&0u16.to_be_bytes());
        font.extend_from_slice(&0u16.to_be_bytes());
        font.extend_from_slice(b"cmap");
        font.extend_from_slice(&0u32.to_be_bytes());
        font.extend_from_slice(&28u32.to_be_bytes());
        font.extend_from_slice(&(cmap.len() as u32).to_be_bytes());
        font.extend_from_slice(cmap);
        font
    }

    fn minimal_ttf_with_format12_cmap(pairs: &[(u32, u16)]) -> Vec<u8> {
        let mut groups = pairs.to_vec();
        groups.sort_by_key(|(code, _)| *code);
        let sub_len = 16 + groups.len() * 12;
        let cmap_len = 12 + sub_len;
        let mut cmap = Vec::with_capacity(cmap_len);
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&3u16.to_be_bytes());
        cmap.extend_from_slice(&10u16.to_be_bytes());
        cmap.extend_from_slice(&12u32.to_be_bytes());
        cmap.extend_from_slice(&12u16.to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&(sub_len as u32).to_be_bytes());
        cmap.extend_from_slice(&0u32.to_be_bytes());
        cmap.extend_from_slice(&(groups.len() as u32).to_be_bytes());
        for (code, gid) in &groups {
            cmap.extend_from_slice(&code.to_be_bytes());
            cmap.extend_from_slice(&code.to_be_bytes());
            cmap.extend_from_slice(&u32::from(*gid).to_be_bytes());
        }
        minimal_sfnt_with_cmap(&cmap)
    }

    fn minimal_ttf_with_format4_cmap(pairs: &[(u16, u16)]) -> Vec<u8> {
        let mut entries = pairs.to_vec();
        entries.sort_by_key(|(code, _)| *code);
        entries.push((0xFFFF, 0));
        let seg_count = entries.len() as u16;
        let seg_count_x2 = seg_count * 2;
        let sub_len = 16 + usize::from(seg_count) * 8;
        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&3u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&12u32.to_be_bytes());
        cmap.extend_from_slice(&4u16.to_be_bytes());
        cmap.extend_from_slice(&(sub_len as u16).to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&seg_count_x2.to_be_bytes());
        cmap.extend_from_slice(&seg_count_x2.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        for (code, _) in &entries {
            cmap.extend_from_slice(&code.to_be_bytes());
        }
        cmap.extend_from_slice(&0u16.to_be_bytes());
        for (code, _) in &entries {
            cmap.extend_from_slice(&code.to_be_bytes());
        }
        for (code, gid) in &entries {
            let delta = gid.wrapping_sub(*code);
            cmap.extend_from_slice(&delta.to_be_bytes());
        }
        for _ in &entries {
            cmap.extend_from_slice(&0u16.to_be_bytes());
        }
        minimal_sfnt_with_cmap(&cmap)
    }

    fn pdf_with_embedded_cidfont(
        content: &str,
        encoding_name: Option<&str>,
        cmap_text: Option<&str>,
        cid_to_gid_map: Option<&[u8]>,
        cmap_pairs: &[(u32, u16)],
    ) -> Vec<u8> {
        use lopdf::{Dictionary, Object, Stream};

        let base = build_pdf(content);
        let mut doc = lopdf::Document::load_mem(&base).unwrap();
        let font_file_id = doc.add_object(Object::Stream(Stream::new(
            Dictionary::new(),
            minimal_ttf_with_format12_cmap(cmap_pairs),
        )));
        let mut descriptor = Dictionary::new();
        descriptor.set("Type", Object::Name(b"FontDescriptor".to_vec()));
        descriptor.set("FontName", Object::Name(b"TestEmbedded".to_vec()));
        descriptor.set("FontFile2", Object::Reference(font_file_id));
        let descriptor_id = doc.add_object(Object::Dictionary(descriptor));
        let mut cid = Dictionary::new();
        cid.set("Type", Object::Name(b"Font".to_vec()));
        cid.set("Subtype", Object::Name(b"CIDFontType2".to_vec()));
        cid.set("BaseFont", Object::Name(b"TestEmbedded".to_vec()));
        cid.set("FontDescriptor", Object::Reference(descriptor_id));
        cid.set("DW", Object::Integer(1000));
        cid.set(
            "DW2",
            Object::Array(vec![Object::Integer(880), Object::Integer(-1000)]),
        );
        match cid_to_gid_map {
            Some(bytes) => {
                let map_id = doc.add_object(Object::Stream(Stream::new(
                    Dictionary::new(),
                    bytes.to_vec(),
                )));
                cid.set("CIDToGIDMap", Object::Reference(map_id));
            }
            None => cid.set("CIDToGIDMap", Object::Name(b"Identity".to_vec())),
        }
        let cid_id = doc.add_object(Object::Dictionary(cid));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type0".to_vec()));
        font.set("BaseFont", Object::Name(b"TestEmbedded".to_vec()));
        if let Some(name) = encoding_name {
            font.set("Encoding", Object::Name(name.as_bytes().to_vec()));
        } else if let Some(text) = cmap_text {
            let cmap_id = doc.add_object(Object::Stream(Stream::new(
                Dictionary::new(),
                text.as_bytes().to_vec(),
            )));
            font.set("Encoding", Object::Reference(cmap_id));
        }
        font.set(
            "DescendantFonts",
            Object::Array(vec![Object::Reference(cid_id)]),
        );
        doc.objects.insert((4, 0), Object::Dictionary(font));
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn tf_sizes(pdf: &[u8]) -> Vec<f64> {
        let doc = lopdf::Document::load_mem(pdf).unwrap();
        let page_id = doc.get_pages()[&1];
        let content = doc.get_page_content(page_id).unwrap();
        let content = lopdf::content::Content::decode(&content).unwrap();
        content
            .operations
            .iter()
            .filter(|op| op.operator == "Tf")
            .filter_map(|op| op.operands.get(1).and_then(|o| o.as_float().ok()))
            .map(f64::from)
            .collect()
    }

    #[test]
    fn pdf_long_translation_scales_font_to_fit_page() {
        let pdf = pdf_with_media_box("BT /F1 12 Tf 10 100 Td (Hi) Tj ET", [0, 0, 300, 200]);
        let doc = StructuredDocument::analyze(&pdf, "narrow.pdf").unwrap();
        let translated = "translated words repeated to fit the page width nicely now";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_overflow_risk"));
        let sizes = tf_sizes(&artifact.bytes);
        assert!(
            sizes.iter().any(|s| *s < 11.9 && *s > 7.2),
            "应插入缩小后的字号，实际 Tf 字号：{sizes:?}"
        );
        assert!(
            sizes.iter().any(|s| (*s - 12.0).abs() < 0.01),
            "后续文本应恢复原字号：{sizes:?}"
        );
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, translated);
    }

    #[test]
    fn pdf_very_long_translation_reports_overflow_risk() {
        let pdf = pdf_with_media_box("BT /F1 12 Tf 10 100 Td (Hi) Tj ET", [0, 0, 200, 200]);
        let doc = StructuredDocument::analyze(&pdf, "narrow.pdf").unwrap();
        let translated = "overflow ".repeat(40);
        let translated = translated.trim();
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_overflow_risk"));
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
        let sizes = tf_sizes(&artifact.bytes);
        assert!(
            sizes.iter().any(|s| (*s - 7.2).abs() < 0.05),
            "应停在 60% 字号下限，实际 Tf 字号：{sizes:?}"
        );
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, translated);
    }

    #[test]
    fn pdf_fallback_cjk_long_translation_scales_font() {
        let pdf = pdf_with_media_box("BT /F1 12 Tf 10 100 Td (Hello) Tj ET", [0, 0, 300, 200]);
        let doc = StructuredDocument::analyze(&pdf, "narrow.pdf").unwrap();
        let translated = "这是一段较长的中文译文用于验证回退字体在页面宽度不足时会自动缩小字号";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_fallback_font_used"));
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
        let sizes = tf_sizes(&artifact.bytes);
        assert!(
            sizes.iter().any(|s| *s < 11.9 && *s > 7.2),
            "回退字体也应缩小字号，实际 Tf 字号：{sizes:?}"
        );
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert!(out.units.iter().any(|u| u.source_text.contains(translated)));
    }

    #[test]
    fn pdf_crop_box_bounds_font_scaling() {
        let pdf = pdf_with_media_box("BT /F1 12 Tf 10 100 Td (Hi) Tj ET", [0, 0, 612, 200]);
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();
        let page_id = doc.get_pages()[&1];
        doc.get_dictionary_mut(page_id).unwrap().set(
            "CropBox",
            lopdf::Object::Array(
                [0, 0, 250, 200]
                    .into_iter()
                    .map(lopdf::Object::Integer)
                    .collect(),
            ),
        );
        let mut cropped = Vec::new();
        doc.save_to(&mut cropped).unwrap();

        let translated = "Translated words repeated on page width now";
        let doc = StructuredDocument::analyze(&cropped, "cropped.pdf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));

        // 相同译文在更宽的 MediaBox 下不需要缩小，证明 CropBox 参与了边界计算。
        let wide = pdf_with_media_box("BT /F1 12 Tf 10 100 Td (Hi) Tj ET", [0, 0, 612, 200]);
        let doc = StructuredDocument::analyze(&wide, "wide.pdf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
    }

    #[test]
    fn pdf_rotated_page_scales_along_user_space_bounds() {
        let pdf = pdf_with_media_box("BT /F1 12 Tf 10 100 Td (Hi) Tj ET", [0, 0, 300, 200]);
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();
        let page_id = doc.get_pages()[&1];
        doc.get_dictionary_mut(page_id)
            .unwrap()
            .set("Rotate", lopdf::Object::Integer(90));
        let mut rotated = Vec::new();
        doc.save_to(&mut rotated).unwrap();

        let doc = StructuredDocument::analyze(&rotated, "rotated.pdf").unwrap();
        let translated = "translated words repeated to fit the page width nicely now";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_unscaled_risk"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_overflow_risk"));
        let sizes = tf_sizes(&artifact.bytes);
        assert!(
            sizes.iter().any(|size| *size < 11.9 && *size > 7.2),
            "旋转页面应沿用户空间边界缩小字号，实际 Tf 字号：{sizes:?}"
        );
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, translated);
    }

    #[test]
    fn pdf_vertical_text_matrix_scales_along_advance_direction() {
        let pdf = pdf_with_media_box(
            "BT /F1 12 Tf 0 1 -1 0 100 100 Tm (Hi) Tj ET",
            [0, 0, 300, 200],
        );
        let doc = StructuredDocument::analyze(&pdf, "vertical.pdf").unwrap();
        let translated = "translated words repeated to fit the page width nicely now";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_overflow_risk"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_unscaled_risk"));
        let sizes = tf_sizes(&artifact.bytes);
        assert!(
            sizes.iter().any(|size| (*size - 7.2).abs() < 0.05),
            "竖排文本应沿页面高度缩小至 60% 下限，实际 Tf 字号：{sizes:?}"
        );
    }

    #[test]
    fn pdf_encrypted_document_is_rejected() {
        let pdf = String::from_utf8(build_pdf("BT /F1 12 Tf 72 720 Td (Hello) Tj ET")).unwrap();
        let encrypted = pdf.replace("/Root 1 0 R >>", "/Root 1 0 R /Encrypt 4 0 R >>");
        let err = StructuredDocument::analyze(encrypted.as_bytes(), "encrypted.pdf").unwrap_err();
        assert_eq!(err, super::AdapterError::EncryptedDocument);

        // 部分生成器把 /Encrypt 字典直接内联在 trailer 中。
        let inline = pdf.replace(
            "/Root 1 0 R >>",
            "/Root 1 0 R /Encrypt << /Filter /Standard /V 1 /R 2 >> >>",
        );
        let err =
            StructuredDocument::analyze(inline.as_bytes(), "encrypted-inline.pdf").unwrap_err();
        assert_eq!(err, super::AdapterError::EncryptedDocument);
    }

    #[test]
    fn pdf_overflowing_source_line_reports_overflow_risk() {
        // 下方密集排满文本行：不满足保守自动换行的净空条件，只能按 60% 下限缩放并报告溢出风险。
        let pdf = pdf_with_media_box(
            concat!(
                "BT /F1 12 Tf 10 100 Td (This source line is already wider than the narrow page) Tj ET ",
                "1 0 0 1 10 88 Tm (Row below one) Tj 1 0 0 1 10 76 Tm (Row below two) Tj ",
                "1 0 0 1 10 64 Tm (Row below three) Tj 1 0 0 1 10 52 Tm (Row below four) Tj ET"
            ),
            [0, 0, 100, 200],
        );
        let doc = StructuredDocument::analyze(&pdf, "narrow.pdf").unwrap();
        assert_eq!(doc.units.len(), 5);
        let translated = "Translated words repeated to fit the page width nicely now and more";
        let results: Vec<UnitResult> = doc
            .units
            .iter()
            .enumerate()
            .map(|(i, u)| {
                if i == 0 {
                    UnitResult::done(u, translated)
                } else {
                    UnitResult::done(u, u.source_text.clone())
                }
            })
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_overflow_risk"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_wrapped"));
    }

    #[test]
    fn pdf_quote_operators_with_leading_are_separate_lines() {
        let pdf = build_pdf(
            "BT /F1 12 Tf 14 TL 72 720 Td (First line) Tj (Second line) ' 0 0 (Third line) \" ET",
        );
        let doc = StructuredDocument::analyze(&pdf, "quotes.pdf").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(texts, vec!["First line", "Second line", "Third line"]);
        let results = vec![
            UnitResult::done(&doc.units[0], "Uno"),
            UnitResult::done(&doc.units[1], "Dos"),
            UnitResult::done(&doc.units[2], "Tres"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        let texts: Vec<&str> = out.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(texts, vec!["Uno", "Dos", "Tres"]);
    }

    #[test]
    fn pdf_vertical_text_collision_reports_risk() {
        let pdf = pdf_with_media_box(
            "BT /F1 12 Tf 0 1 -1 0 100 100 Tm (Low) Tj 0 1 -1 0 100 150 Tm (High) Tj ET",
            [0, 0, 300, 200],
        );
        let doc = StructuredDocument::analyze(&pdf, "vertical-collide.pdf").unwrap();
        assert_eq!(doc.units.len(), 2);
        let results = vec![
            UnitResult::done(
                &doc.units[0],
                "translated vertical text repeated beyond neighbor",
            ),
            UnitResult::done(&doc.units[1], "High"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_collision_risk"));
    }

    #[test]
    fn pdf_two_columns_on_same_baseline_stay_separate() {
        let pdf = build_pdf(
            "BT /F1 12 Tf 1 0 0 1 72 720 Tm (Left one) Tj 1 0 0 1 350 720 Tm (Right one) Tj \
             1 0 0 1 72 706 Tm (Left two) Tj 1 0 0 1 350 706 Tm (Right two) Tj ET",
        );
        let doc = StructuredDocument::analyze(&pdf, "columns.pdf").unwrap();
        let texts: Vec<&str> = doc.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["Left one", "Right one", "Left two", "Right two"]
        );
        let results: Vec<UnitResult> = doc
            .units
            .iter()
            .map(|u| UnitResult::done(u, format!("T {}", u.source_text)))
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_collision_risk"));
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        let texts: Vec<&str> = out.units.iter().map(|u| u.source_text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["T Left one", "T Right one", "T Left two", "T Right two"]
        );
    }

    #[test]
    fn pdf_long_translation_colliding_with_same_line_neighbor_warns() {
        let pdf =
            build_pdf("BT /F1 12 Tf 1 0 0 1 72 720 Tm (Left) Tj 1 0 0 1 120 720 Tm (Right) Tj ET");
        let doc = StructuredDocument::analyze(&pdf, "collide.pdf").unwrap();
        assert_eq!(doc.units.len(), 2);
        let results = vec![
            UnitResult::done(
                &doc.units[0],
                "Left cell translated far beyond its right neighbor",
            ),
            UnitResult::done(&doc.units[1], "Right"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        let warning = artifact
            .warnings
            .iter()
            .find(|w| w.code == "pdf_text_collision_risk")
            .expect("译文越过同一基线上的右侧文本时应发出碰撞风险警告");
        assert!(warning.message.contains("1 个文本单元"));
    }

    #[test]
    fn pdf_fallback_cjk_translation_collision_reports_risk() {
        let pdf =
            build_pdf("BT /F1 12 Tf 1 0 0 1 72 720 Tm (Left) Tj 1 0 0 1 120 720 Tm (Right) Tj ET");
        let doc = StructuredDocument::analyze(&pdf, "collide-cjk.pdf").unwrap();
        let results = vec![
            UnitResult::done(
                &doc.units[0],
                "左侧单元格的中文译文很长可能覆盖右侧单元格文字",
            ),
            UnitResult::done(&doc.units[1], "Right"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_fallback_font_used"));
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_collision_risk"));
    }

    #[test]
    fn pdf_preserves_tagged_structure_and_form_fields() {
        use lopdf::{Dictionary, Object, StringFormat};

        let pdf = build_pdf("BT /F1 12 Tf 72 720 Td (Hello PDF) Tj ET");
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();
        let page_id = doc.get_pages()[&1];

        let mut field = Dictionary::new();
        field.set("Type", Object::Name(b"Annot".to_vec()));
        field.set("Subtype", Object::Name(b"Widget".to_vec()));
        field.set("FT", Object::Name(b"Tx".to_vec()));
        field.set("T", Object::String(b"Name".to_vec(), StringFormat::Literal));
        field.set(
            "Rect",
            Object::Array(vec![
                Object::Integer(72),
                Object::Integer(600),
                Object::Integer(240),
                Object::Integer(620),
            ]),
        );
        field.set("P", Object::Reference(page_id));
        let field_id = doc.add_object(Object::Dictionary(field));

        let mut acro = Dictionary::new();
        acro.set("Fields", Object::Array(vec![Object::Reference(field_id)]));
        let mut mark = Dictionary::new();
        mark.set("Marked", Object::Boolean(true));
        let mut struct_root = Dictionary::new();
        struct_root.set("Type", Object::Name(b"StructTreeRoot".to_vec()));
        struct_root.set("K", Object::Array(Vec::new()));
        {
            let catalog = doc.catalog_mut().unwrap();
            catalog.set("AcroForm", Object::Dictionary(acro));
            catalog.set(
                "Lang",
                Object::String(b"en-US".to_vec(), StringFormat::Literal),
            );
            catalog.set("MarkInfo", Object::Dictionary(mark));
            catalog.set("StructTreeRoot", Object::Dictionary(struct_root));
        }
        {
            let page = doc.get_dictionary_mut(page_id).unwrap();
            page.set("StructParents", Object::Integer(0));
            page.set("Tabs", Object::Name(b"S".to_vec()));
            page.set(
                "Annots",
                Object::Array(vec![Object::Reference((7, 0)), Object::Reference(field_id)]),
            );
        }
        let mut tagged = Vec::new();
        doc.save_to(&mut tagged).unwrap();

        let analyzed = StructuredDocument::analyze(&tagged, "tagged.pdf").unwrap();
        let results = vec![UnitResult::done(&analyzed.units[0], "Bonjour PDF")];
        let artifact = analyzed.rebuild(&results).unwrap();

        let out = lopdf::Document::load_mem(&artifact.bytes).unwrap();
        let catalog = out.catalog().unwrap();
        assert_eq!(catalog.get(b"Lang").unwrap().as_str().unwrap(), b"en-US");
        assert!(catalog.get(b"AcroForm").is_ok());
        assert!(catalog.get(b"StructTreeRoot").is_ok());
        assert!(catalog.get(b"MarkInfo").is_ok());
        let page = out.get_dictionary(out.get_pages()[&1]).unwrap();
        assert_eq!(page.get(b"StructParents").unwrap().as_i64().unwrap(), 0);
        assert_eq!(page.get(b"Tabs").unwrap().as_name().unwrap(), b"S");
        let out_doc = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out_doc.units[0].source_text, "Bonjour PDF");
    }

    #[test]
    fn pdf_scaling_uses_font_width_table() {
        let pdf = pdf_with_media_box("BT /F1 12 Tf 10 100 Td (Hi) Tj ET", [0, 0, 100, 200]);
        let mut raw = lopdf::Document::load_mem(&pdf).unwrap();
        {
            let font = raw.get_object_mut((4, 0)).unwrap().as_dict_mut().unwrap();
            let mut widths = vec![lopdf::Object::Integer(500); 34];
            widths[0] = lopdf::Object::Integer(500); // H (72)
            widths[33] = lopdf::Object::Integer(1000); // i (105)
            font.set("FirstChar", lopdf::Object::Integer(72));
            font.set("Widths", lopdf::Object::Array(widths));
        }
        let mut with_widths = Vec::new();
        raw.save_to(&mut with_widths).unwrap();

        let translated = "iiiiiiii";
        let doc = StructuredDocument::analyze(&with_widths, "widths.pdf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
        let sizes = tf_sizes(&artifact.bytes);
        assert!(
            sizes.iter().any(|s| *s < 11.9 && *s > 7.2),
            "真实字宽表应触发缩小，实际 Tf 字号：{sizes:?}"
        );

        // 缺少 /Widths 时按 Helvetica 近似估算，同一译文不会触发缩小。
        let plain = pdf_with_media_box("BT /F1 12 Tf 10 100 Td (Hi) Tj ET", [0, 0, 100, 200]);
        let doc = StructuredDocument::analyze(&plain, "plain.pdf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
    }

    #[test]
    fn pdf_font_metrics_reads_cid_widths() {
        use lopdf::{Dictionary, Object};

        let mut doc = lopdf::Document::new();
        let mut cid = Dictionary::new();
        cid.set("Type", Object::Name(b"Font".to_vec()));
        cid.set("Subtype", Object::Name(b"CIDFontType2".to_vec()));
        cid.set("DW", Object::Integer(1000));
        cid.set(
            "W",
            Object::Array(vec![
                Object::Integer(65),
                Object::Array(vec![Object::Integer(500), Object::Integer(1000)]),
                Object::Integer(90),
                Object::Integer(92),
                Object::Integer(250),
            ]),
        );
        let cid_id = doc.add_object(Object::Dictionary(cid));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type0".to_vec()));
        font.set("Encoding", Object::Name(b"UniGB-UCS2-H".to_vec()));
        font.set(
            "DescendantFonts",
            Object::Array(vec![Object::Reference(cid_id)]),
        );
        let font_id = doc.add_object(Object::Dictionary(font));
        let font_dict = doc.get_dictionary(font_id).unwrap();

        let metrics = super::font_metrics(&doc, font_dict, &super::FontCodec::Utf16Be);
        assert_eq!(metrics.width_em('A'), Some(0.5));
        assert_eq!(metrics.width_em('B'), Some(1.0));
        assert_eq!(metrics.width_em('Z'), Some(0.25));
        assert_eq!(metrics.width_em('['), Some(0.25));
        // 未列出的 CID 使用 /DW 默认宽度。
        assert_eq!(metrics.width_em('C'), Some(1.0));
    }

    #[test]
    fn pdf_font_metrics_reads_font_descriptor_ascent() {
        use lopdf::{Dictionary, Object};

        // 简单字体：/FontDescriptor /Ascent
        let base = build_pdf("BT /F1 12 Tf 10 100 Td (Hi) Tj ET");
        let mut doc = lopdf::Document::load_mem(&base).unwrap();
        let mut descriptor = Dictionary::new();
        descriptor.set("Ascent", Object::Integer(760));
        let desc_id = doc.add_object(Object::Dictionary(descriptor));
        doc.get_object_mut((4, 0))
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("FontDescriptor", Object::Reference(desc_id));
        let font_dict = doc.get_dictionary((4, 0)).unwrap();
        let metrics = super::font_metrics(&doc, font_dict, &super::FontCodec::Ascii);
        assert_eq!(metrics.ascent_em, Some(0.76));

        // /Ascent 缺失时回退 /FontBBox 顶边 ymax
        doc.get_object_mut(desc_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .remove(b"Ascent");
        doc.get_object_mut(desc_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set(
                "FontBBox",
                Object::Array(
                    [0, -200, 1000, 910]
                        .into_iter()
                        .map(Object::Integer)
                        .collect(),
                ),
            );
        let font_dict = doc.get_dictionary((4, 0)).unwrap();
        let metrics = super::font_metrics(&doc, font_dict, &super::FontCodec::Ascii);
        assert_eq!(metrics.ascent_em, Some(0.91));

        // 越界值忽略，回退默认 0.88
        doc.get_object_mut(desc_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set(
                "FontBBox",
                Object::Array(
                    [0, -200, 1000, 9999]
                        .into_iter()
                        .map(Object::Integer)
                        .collect(),
                ),
            );
        let font_dict = doc.get_dictionary((4, 0)).unwrap();
        let metrics = super::font_metrics(&doc, font_dict, &super::FontCodec::Ascii);
        assert_eq!(metrics.ascent_em, None);
        assert!((metrics.ascent_em() - 0.88).abs() < 1e-9);

        // Type0：/FontDescriptor 位于 DescendantFonts[0] 的 CIDFont 上
        let pdf = pdf_with_vertical_type0_font(
            "BT /F1 12 Tf 1 0 0 1 10 190 Tm <0041> Tj ET",
            [0, 0, 300, 200],
            [880, -1000],
            Vec::new(),
        );
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();
        let descendants = doc
            .get_dictionary((4, 0))
            .unwrap()
            .get(b"DescendantFonts")
            .unwrap()
            .as_array()
            .unwrap()
            .clone();
        let cid_id = descendants[0].as_reference().unwrap();
        let mut descriptor = Dictionary::new();
        descriptor.set("Ascent", Object::Integer(840));
        let desc_id = doc.add_object(Object::Dictionary(descriptor));
        doc.get_object_mut(cid_id)
            .unwrap()
            .as_dict_mut()
            .unwrap()
            .set("FontDescriptor", Object::Reference(desc_id));
        let font_dict = doc.get_dictionary((4, 0)).unwrap();
        let metrics = super::font_metrics(&doc, font_dict, &super::FontCodec::Utf16Be);
        assert_eq!(metrics.ascent_em, Some(0.84));

        // 竖排字形盒起点使用真实 ascent：ascent 0.84、v_y 0.88 → 上移 -0.04em（-0.48pt）
        let (x, y) = super::vertical_box_start(
            [1.0, 0.0, 0.0, 1.0, 100.0, 100.0],
            12.0,
            true,
            Some(&metrics),
            Some('A'),
        );
        assert!((x - (100.0 - metrics.vertical_glyph_metric('A').v_x_em * 12.0)).abs() < 1e-6);
        assert!((y - 99.52).abs() < 1e-6, "应按 /Ascent 计算字形盒顶边：{y}");
    }

    #[test]
    fn pdf_char_word_spacing_and_horizontal_scaling_affect_fit() {
        // 字号 12pt、页面宽 140pt、起点 x=10 → 可用宽度 (130)*0.98 ≈ 127.4pt。
        // "iiiiiiiiiiii" 默认宽约 8*12*0.222 = 21.3pt；加 Tc=10 后每字符多 10pt → 超过可用宽度触发缩放。
        let plain_pdf = pdf_with_media_box("BT /F1 12 Tf 10 100 Td (Hi) Tj ET", [0, 0, 140, 200]);
        let doc = StructuredDocument::analyze(&plain_pdf, "sp0.pdf").unwrap();
        let translated = "iiiiiiiiiiii";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));

        let spaced_pdf =
            pdf_with_media_box("BT /F1 12 Tf 10 Tc 10 100 Td (Hi) Tj ET", [0, 0, 140, 200]);
        let doc = StructuredDocument::analyze(&spaced_pdf, "sp1.pdf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(
            artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_scaled"),
            "Tc=10 的字距应计入宽度估算并触发缩放"
        );

        // Tw=30 对空格生效；下方放相邻文本行阻止自动换行，验证超宽时缩小字号。
        let word_spaced = pdf_with_media_box(
            concat!(
                "BT /F1 12 Tf 30 Tw 10 100 Td (Hi) Tj ET ",
                "1 0 0 1 10 86 Tm (Row two text) Tj 1 0 0 1 10 72 Tm (Row three text) Tj ET"
            ),
            [0, 0, 150, 200],
        );
        let doc = StructuredDocument::analyze(&word_spaced, "sp2.pdf").unwrap();
        let translated_words = "i i i i i i";
        let results = vec![
            UnitResult::done(&doc.units[0], translated_words),
            UnitResult::done(&doc.units[1], "Row two text"),
            UnitResult::done(&doc.units[2], "Row three text"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(
            artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_scaled"),
            "Tw=30 词距应计入空格宽度并触发缩放"
        );
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_wrapped"));

        let condensed = pdf_with_media_box(
            "BT /F1 12 Tf 10 Tc 60 Tz 10 100 Td (Hi) Tj ET",
            [0, 0, 140, 200],
        );
        let doc = StructuredDocument::analyze(&condensed, "sp3.pdf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(
            !artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_scaled"),
            "Tz=60 应缩短估算宽度从而避免不必要的缩小字号"
        );

        // q/Q 保存并恢复 Tc：Q 之后的文本不继承 q 块内的 Tc，不触发缩放。
        let scoped = pdf_with_media_box(
            "BT /F1 12 Tf q 10 Tc 1 0 0 1 10 100 Tm (Hi) Tj Q 1 0 0 1 10 50 Tm (Ho) Tj ET",
            [0, 0, 140, 200],
        );
        let doc = StructuredDocument::analyze(&scoped, "sp4.pdf").unwrap();
        assert_eq!(doc.units.len(), 2);
        let results = vec![
            UnitResult::done(&doc.units[0], translated),
            UnitResult::done(&doc.units[1], translated),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        let sizes = tf_sizes(&artifact.bytes);
        assert_eq!(
            sizes.iter().filter(|s| **s < 11.9).count(),
            1,
            "只有 q 块内带 Tc 的单元应缩小字号，Q 后的单元保持原字号：{sizes:?}"
        );
    }

    #[test]
    fn pdf_char_spacing_is_not_scaled_down_with_font_size() {
        // Tc=6 的字距不随 Tf 字号缩小：按真实公式 width(r) = 66.72*r + 60，
        // 可用宽度 limit = 110*0.98 = 107.8pt 时，精确比例 r = (107.8-60)/66.72 ≈ 0.7164。
        // 若错误地把 Tc 也一起按比例缩小，会解出 r ≈ 0.85，实际仍超宽。
        let spacing = super::TextSpacing {
            char_spacing: 6.0,
            word_spacing: 0.0,
            horizontal_scaling: 1.0,
        };
        let text = "aaaaaaaaaa";
        let fit = super::fit_text_scale(
            text,
            12.0,
            [1.0, 0.0, 0.0, 1.0, 10.0, 100.0],
            Some(super::PageBox {
                min_x: 0.0,
                min_y: 0.0,
                max_x: 120.0,
                max_y: 200.0,
            }),
            None,
            None,
            spacing,
        )
        .unwrap();
        assert!(!fit.overflow, "Tc=6 在 60% 以上应能放下，实际 {fit:?}");
        let final_width =
            super::estimate_text_width(text, 12.0 * fit.scale, 1.0, None, None, spacing);
        assert!(
            (final_width - 107.8).abs() < 0.2,
            "缩放后真实宽度（含未缩放 Tc）应贴合页面可用宽度 107.8pt，实际 {final_width}（scale={}）",
            fit.scale
        );
    }

    #[test]
    fn pdf_font_metrics_reads_cid_vertical_metrics() {
        use lopdf::{Dictionary, Object, Stream};

        fn metrics_with_encoding(encoding: &[u8]) -> super::FontMetrics {
            let mut doc = lopdf::Document::new();
            let mut cid = Dictionary::new();
            cid.set("Type", Object::Name(b"Font".to_vec()));
            cid.set("Subtype", Object::Name(b"CIDFontType2".to_vec()));
            cid.set("DW", Object::Integer(500));
            cid.set(
                "W",
                Object::Array(vec![
                    Object::Integer(65),
                    Object::Array(vec![Object::Integer(250)]),
                    Object::Integer(66),
                    Object::Integer(67),
                    Object::Integer(250),
                ]),
            );
            cid.set(
                "DW2",
                Object::Array(vec![Object::Integer(700), Object::Integer(-1500)]),
            );
            cid.set(
                "W2",
                Object::Array(vec![
                    Object::Integer(65),
                    Object::Array(vec![
                        Object::Integer(-500),
                        Object::Integer(250),
                        Object::Integer(880),
                        Object::Integer(-1200),
                        Object::Integer(250),
                        Object::Integer(880),
                    ]),
                    Object::Integer(67),
                    Object::Integer(68),
                    Object::Integer(-900),
                    Object::Integer(250),
                    Object::Integer(880),
                ]),
            );
            let cid_id = doc.add_object(Object::Dictionary(cid));
            let mut font = Dictionary::new();
            font.set("Type", Object::Name(b"Font".to_vec()));
            font.set("Subtype", Object::Name(b"Type0".to_vec()));
            font.set("Encoding", Object::Name(encoding.to_vec()));
            font.set(
                "DescendantFonts",
                Object::Array(vec![Object::Reference(cid_id)]),
            );
            let font_id = doc.add_object(Object::Dictionary(font));
            let font_dict = doc.get_dictionary(font_id).unwrap();
            super::font_metrics(&doc, font_dict, &super::FontCodec::Utf16Be)
        }

        let vertical = metrics_with_encoding(b"UniGB-UCS2-V");
        assert!(vertical.vertical);
        // /W2 数组形式：A = -500，B = -1200（单位 1/1000 em）。
        assert_eq!(vertical.width_em('A'), Some(0.5));
        assert_eq!(vertical.width_em('B'), Some(1.2));
        // /W2 范围形式：C、D = -900。
        assert_eq!(vertical.width_em('C'), Some(0.9));
        assert_eq!(vertical.width_em('D'), Some(0.9));
        // 未列出的字符使用 /DW2 第二个元素（-1500）。
        assert_eq!(vertical.width_em('E'), Some(1.5));
        // 位置向量 (v_x, v_y) 完整保留（单位转为 em）。
        let metric_a = vertical.vertical_glyph_metric('A');
        assert_eq!(metric_a.v_x_em, 0.25);
        assert_eq!(metric_a.v_y_em, 0.88);
        let metric_b = vertical.vertical_glyph_metric('B');
        assert_eq!(metric_b.v_x_em, 0.25);
        assert_eq!(metric_b.v_y_em, 0.88);
        // 未列出字符的 v_y 取 /DW2 第一个元素（700），v_x 取水平宽度一半
        // （/DW 500 → 0.25 em）。
        let metric_e = vertical.vertical_glyph_metric('E');
        assert_eq!(metric_e.v_y_em, 0.7);
        assert_eq!(metric_e.v_x_em, 0.25);
        // 水平 /DW 仍被读取，但竖排前进宽度不使用它。
        assert_eq!(vertical.default_width, Some(0.5));

        // 同样带 /W2 /DW2 的水平字体仍按水平 /W /DW 取宽。
        let horizontal = metrics_with_encoding(b"UniGB-UCS2-H");
        assert!(!horizontal.vertical);
        assert_eq!(horizontal.width_em('A'), Some(0.25));
        assert_eq!(horizontal.width_em('B'), Some(0.25));
        assert_eq!(horizontal.width_em('D'), Some(0.5));

        // 嵌入式 CMap 流以 /WMode 1 标记竖排。
        let mut doc = lopdf::Document::new();
        let mut cid = Dictionary::new();
        cid.set("Type", Object::Name(b"Font".to_vec()));
        cid.set("Subtype", Object::Name(b"CIDFontType2".to_vec()));
        let cid_id = doc.add_object(Object::Dictionary(cid));
        let mut cmap = Dictionary::new();
        cmap.set("WMode", Object::Integer(1));
        let cmap_id = doc.add_object(Object::Stream(Stream::new(cmap, Vec::new())));
        let mut font = Dictionary::new();
        font.set("Type", Object::Name(b"Font".to_vec()));
        font.set("Subtype", Object::Name(b"Type0".to_vec()));
        font.set("Encoding", Object::Reference(cmap_id));
        font.set(
            "DescendantFonts",
            Object::Array(vec![Object::Reference(cid_id)]),
        );
        let font_id = doc.add_object(Object::Dictionary(font));
        let font_dict = doc.get_dictionary(font_id).unwrap();
        let metrics = super::font_metrics(&doc, font_dict, &super::FontCodec::Utf16Be);
        assert!(metrics.vertical);
        assert_eq!(metrics.width_em('X'), Some(1.0));
    }

    /// 导出 PDF 后统计每个原始文本单元的起笔用户空间矩阵（按内容流顺序），
    /// 用于验证折行后相邻未翻译文本的位置分毫不动。
    fn positions_by_text(pdf: &[u8], expected_texts: &[&str]) -> Vec<[f64; 6]> {
        let doc = lopdf::Document::load_mem(pdf).unwrap();
        let page_id = doc.get_pages()[&1];
        let content = super::page_content(&doc, page_id).unwrap();
        let (fonts, _) = super::page_font_codecs(&doc, page_id);
        let metrics = super::page_font_metrics(&doc, page_id, &fonts);
        let positions = super::collect_text_op_positions(&content, &fonts, &metrics);
        let mut found = Vec::new();
        let mut cur_font: Option<Vec<u8>> = None;
        for (idx, op) in content.operations.iter().enumerate() {
            if op.operator == "Tf" {
                if let Some(lopdf::Object::Name(n)) = op.operands.first() {
                    cur_font = Some(n.clone());
                }
            }
            let Some(kind) = super::show_kind(&op.operator) else {
                continue;
            };
            if let Some(pos) = positions.get(&idx) {
                if let Some(name) = &cur_font {
                    if let Some(codec) = fonts.get(name) {
                        if let Some(bytes) = super::op_text_bytes(op, &kind) {
                            if let Some(text) = codec.decode(&bytes) {
                                if expected_texts.contains(&text.as_str()) && !text.is_empty() {
                                    found.push((text, pos.matrix));
                                }
                            }
                        }
                    }
                }
            }
        }
        expected_texts
            .iter()
            .filter_map(|target| found.iter().find(|(t, _)| t == *target).map(|(_, m)| *m))
            .collect()
    }

    fn rebuild_translations_for_first(
        pdf: &[u8],
        translated: &str,
    ) -> super::super::ExportArtifact {
        let doc = StructuredDocument::analyze(pdf, "wrap-test.pdf").unwrap();
        let results: Vec<UnitResult> = doc
            .units
            .iter()
            .enumerate()
            .map(|(i, u)| {
                if i == 0 {
                    UnitResult::done(u, translated)
                } else {
                    UnitResult::done(u, u.source_text.clone())
                }
            })
            .collect();
        doc.rebuild(&results).unwrap()
    }

    #[test]
    fn pdf_long_horizontal_line_wraps_into_blank_space_below() {
        // 窄栏（宽 120pt），第一行在 y=180，下方 y=10..70 留有充足空白（仅在 y=60 和 y=40 放远处的其它文本或留空）。
        // 译文很长：60% 最小字号下也远超 110pt 行宽，但下方 70pt 空白足够折 2 行。
        let pdf = pdf_with_media_box("BT /F1 10 Tf 10 180 Td (Hi) Tj ET", [0, 0, 120, 220]);
        let doc = StructuredDocument::analyze(&pdf, "wrap.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        let translated = "Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(
            artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "下方空白充足且 60% 缩放仍放不下时应自动换行，实际警告：{:?}",
            artifact.warnings
        );
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_overflow_risk"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_collision_risk"));

        // 导出的 PDF 重新提取的文本（按空格拼接）应包含完整译文单词（不丢字、不重复）。
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        let rejoined: String = out
            .units
            .iter()
            .map(|u| u.source_text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let orig_words: Vec<&str> = translated.split_whitespace().collect();
        let re_words: Vec<&str> = rejoined.split_whitespace().collect();
        assert_eq!(
            re_words, orig_words,
            "折行后重新提取的词序与词集合必须完全一致：{re_words:?}"
        );

        // 每一折行均不超过页面右边界 120pt：通过重建时的障碍检测已经保证，这里再验证 PDF 可正常解析渲染字节非空。
        assert!(artifact.bytes.starts_with(b"%PDF"));
    }

    #[test]
    fn pdf_wrap_preserves_following_tstar_quote_and_td_positions() {
        // 第一行在窄栏 x=10, y=180；后续未翻译文本用绝对 Tm 放在 x=85（右栏，不在折行区域内），
        // 再在其下方用相对 Td / T* / ' 排布，验证折行后后续所有相对定位的 Tm 与 Tlm 都不漂移。
        let content = concat!(
            "BT /F1 10 Tf 14 TL 1 0 0 1 10 220 Tm (Hi) Tj ",
            "1 0 0 1 10 90 Tm (RightA) Tj (RightB) ' 0 -14 Td (BelowTd) Tj T* (StarLine) Tj ET"
        );
        let pdf = pdf_with_media_box(content, [0, 0, 110, 340]);
        let before_pos = positions_by_text(&pdf, &["RightA", "RightB", "BelowTd", "StarLine"]);
        assert_eq!(before_pos.len(), 4, "应能定位到四个后续文本的位置");

        let translated = "Alpha beta gamma delta epsilon zeta eta theta";
        let doc = StructuredDocument::analyze(&pdf, "wrap-t.pdf").unwrap();
        let results: Vec<UnitResult> = doc
            .units
            .iter()
            .map(|u| {
                if u.source_text == "Hi" {
                    UnitResult::done(u, translated)
                } else {
                    UnitResult::done(u, u.source_text.clone())
                }
            })
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert!(
            artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "右侧栏不影响左栏下方空白换行：{:?}",
            artifact.warnings
        );
        let after_pos = positions_by_text(
            &artifact.bytes,
            &["RightA", "RightB", "BelowTd", "StarLine"],
        );
        assert_eq!(after_pos.len(), 4);
        for (i, (b, a)) in before_pos.iter().zip(after_pos.iter()).enumerate() {
            for k in 0..6 {
                assert!(
                    (b[k] - a[k]).abs() < 0.05,
                    "第 {} 个后续文本的矩阵分量 {} 不应漂移：原 {:?}，导出 {:?}",
                    i,
                    k,
                    b,
                    a
                );
            }
        }
    }

    #[test]
    fn pdf_wrap_does_not_overlap_text_below_or_right_neighbor() {
        // 右邻栏（x=70 起有 RightCol1 / RightCol2 两行）紧贴当前行右侧：
        // 折行后的行宽被限制在 x < 70，若右邻太远放不下则折行本身也不压到右邻。
        let content = concat!(
            "BT /F1 10 Tf 1 0 0 1 10 180 Tm (Hi) Tj ",
            "1 0 0 1 110 180 Tm (Right one) Tj ",
            "1 0 0 1 110 166 Tm (Right two) Tj ",
            "1 0 0 1 110 152 Tm (Right three) Tj ET"
        );
        let pdf = pdf_with_media_box(content, [0, 0, 230, 220]);
        let artifact = rebuild_translations_for_first(
            &pdf,
            "Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron",
        );
        assert!(
            artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "左栏下方空白足够时应在不超过右栏边界的行宽内换行：{:?}",
            artifact.warnings
        );
        assert!(
            !artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_collision_risk"),
            "折行不应产生碰撞风险警告：{:?}",
            artifact.warnings
        );

        // 检查折行后所有文本行起笔 x 坐标：折行新增行必须在 x=10 处起笔（与左栏对齐），且宽度估算不超过右栏 x=70。
        let doc = lopdf::Document::load_mem(&artifact.bytes).unwrap();
        let page_id = doc.get_pages()[&1];
        let content_out = super::page_content(&doc, page_id).unwrap();
        let (fonts, _) = super::page_font_codecs(&doc, page_id);
        let metrics = super::page_font_metrics(&doc, page_id, &fonts);
        let positions = super::collect_text_op_positions(&content_out, &fonts, &metrics);
        for (idx, pos) in &positions {
            // 跳过内容流靠后的纯定位恢复 TJ（advance 为 0 或偏移）
            if pos.matrix[4] < 108.0 && pos.matrix[5] < 179.0 && pos.matrix[5] > 100.0 {
                // 找对应文本判断是否属于折行新行（属于译文的行，且 x 应 ≈ 10）
                let is_restore = content_out.operations.get(*idx).is_some_and(|op| {
                    if op.operator == "TJ" {
                        if let Some(lopdf::Object::Array(items)) = op.operands.last() {
                            return items.iter().all(|it| it.as_float().is_ok());
                        }
                    }
                    false
                });
                if !is_restore {
                    assert!(
                        (pos.matrix[4] - 10.0).abs() < 1.5,
                        "折行新增行应与原左栏左边界对齐（x≈10），实际 x={}",
                        pos.matrix[4]
                    );
                }
            }
        }
    }

    #[test]
    fn pdf_wrap_rejected_when_crowded_below_or_rotated_or_quote_operator() {
        // 1) 下方紧贴多行文字：换行会压到下方文字，保持不换行。
        let crowded = pdf_with_media_box(
            concat!(
                "BT /F1 10 Tf 10 180 Td (Hi) Tj ET ",
                "BT /F1 10 Tf 10 169 Td (Next para line one) Tj ET ",
                "BT /F1 10 Tf 10 158 Td (Next para line two) Tj ET"
            ),
            [0, 0, 120, 220],
        );
        let artifact = rebuild_translations_for_first(
            &crowded,
            "Alpha beta gamma delta epsilon zeta eta theta iota kappa",
        );
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_wrapped"));

        // 2) 页面 /Rotate = 90：视觉方向旋转，不参与自动折行。
        let rotated = pdf_with_media_box("BT /F1 10 Tf 10 180 Td (Hi) Tj ET", [0, 0, 120, 220]);
        let mut raw = lopdf::Document::load_mem(&rotated).unwrap();
        let page_id = raw.get_pages()[&1];
        raw.get_dictionary_mut(page_id)
            .unwrap()
            .set("Rotate", lopdf::Object::Integer(90));
        let mut rotated_bytes = Vec::new();
        raw.save_to(&mut rotated_bytes).unwrap();
        let artifact = rebuild_translations_for_first(
            &rotated_bytes,
            "Alpha beta gamma delta epsilon zeta eta theta iota kappa",
        );
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_wrapped"));

        // 3) 使用 ' 引号操作符（自带换行语义）时不介入折行。
        let quote_pdf = pdf_with_media_box(
            "BT /F1 10 Tf 14 TL 10 180 Td (Prev) Tj (Hi) ' ET",
            [0, 0, 120, 220],
        );
        let doc = StructuredDocument::analyze(&quote_pdf, "quote.pdf").unwrap();
        let hi_unit = doc.units.iter().find(|u| u.source_text == "Hi").unwrap();
        let results: Vec<UnitResult> = doc
            .units
            .iter()
            .map(|u| {
                if u.id == hi_unit.id {
                    UnitResult::done(u, "Alpha beta gamma delta epsilon zeta eta theta iota")
                } else {
                    UnitResult::done(u, u.source_text.clone())
                }
            })
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_wrapped"));
    }

    #[test]
    fn pdf_wrap_respects_horizontal_table_rule_below() {
        // 当前行下方 y=165 处有一条横向表格线（从 x=5 到 x=115，长 110pt 跨过本行）：
        // 折行后的新行不得跨过该表格线，因此折行应被拒绝，退回缩放/溢出警告。
        let pdf = pdf_with_media_box(
            concat!(
                "BT /F1 10 Tf 10 180 Td (Hi) Tj ET ",
                "q 1 w 5 165 m 115 165 l S Q"
            ),
            [0, 0, 120, 220],
        );
        let artifact = rebuild_translations_for_first(
            &pdf,
            "Alpha beta gamma delta epsilon zeta eta theta iota kappa",
        );
        assert!(
            !artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "下方存在横向表格线时不应折行跨越表格线：{:?}",
            artifact.warnings
        );
    }

    #[test]
    fn pdf_wrap_cjk_fallback_font_into_blank_space() {
        // 原 Helvetica 字体无法编码中文 → 走回退 CJK 字体，同时在窄栏下方空白处折行。
        let pdf = pdf_with_media_box("BT /F1 10 Tf 10 180 Td (Hi) Tj ET", [0, 0, 150, 220]);
        let doc = StructuredDocument::analyze(&pdf, "wrap-cjk.pdf").unwrap();
        let translated = "这是一段足够长的中文译文内容用来验证窄栏下方空白区域自动换行功能是否正常写入回退字体与折行操作";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_fallback_font_used"));
        assert!(
            artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "中文回退字体在下方空白充足时也应支持自动换行：{:?}",
            artifact.warnings
        );
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        let all_text: String = out.units.iter().map(|u| u.source_text.as_str()).collect();
        let compact: String = all_text.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(
            compact, translated,
            "折行后重新拼接的 CJK 文本应与译文完全一致"
        );
    }

    #[test]
    fn pdf_wrap_with_tj_kerning_and_tc_restores_positions_exactly() {
        // 原操作带 TJ 字距数字与 Tc=1，首行 op0 用 TJ 写入，后续同行片段由 Tj 写入，
        // 折行后验证同基线右侧的其它未翻译文本位置分毫不差。
        let pdf = pdf_with_media_box(
            concat!(
                "BT /F1 10 Tf 1 Tc 14 TL 1 0 0 1 10 180 Tm [(Hi) -200 ( there)] TJ ",
                "1 0 0 1 10 60 Tm (FarRight) Tj ET"
            ),
            [0, 0, 120, 240],
        );
        let doc = StructuredDocument::analyze(&pdf, "tj-kern.pdf").unwrap();
        let target = doc
            .units
            .iter()
            .find(|u| u.source_text.contains("Hi"))
            .unwrap();
        let super::TextAnchor::Pdf { ops, .. } = &target.anchor else {
            panic!("expected pdf anchor");
        };
        assert_eq!(ops.len(), 1);
        let before = positions_by_text(&pdf, &["FarRight"]);
        assert_eq!(before.len(), 1);

        let translated =
            "Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi";
        let results: Vec<UnitResult> = doc
            .units
            .iter()
            .map(|u| {
                if u.id == target.id {
                    UnitResult::done(u, translated)
                } else {
                    UnitResult::done(u, u.source_text.clone())
                }
            })
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert!(
            artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "TJ 与 Tc 文本超宽时应可折行：{:?}",
            artifact.warnings
        );
        let after = positions_by_text(&artifact.bytes, &["FarRight"]);
        assert_eq!(after.len(), 1);
        for k in 0..6 {
            assert!(
                (before[0][k] - after[0][k]).abs() < 0.05,
                "FarRight 位置不应漂移：before={:?}, after={:?}",
                before[0],
                after[0]
            );
        }
        // 校验折行后完整译文没有丢词
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        let joined: String = out
            .units
            .iter()
            .map(|u| u.source_text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        for word in translated.split_whitespace() {
            assert!(joined.contains(word), "折行后缺少单词 {}：{}", word, joined);
        }
    }

    #[test]
    fn pdf_wrap_multi_op_unit_preserves_subsequent_relative_positions() {
        // 同一行两个相邻 Tj 操作聚合成一个单元："Hi" + " there"（第二个 op 起点紧接第一个 op）。
        // 折行写回后，后续用 `10 0 Td` 和 `T*` 定位的未翻译文本起笔矩阵必须与原文完全一致。
        let pdf = pdf_with_media_box(
            concat!(
                "BT /F1 10 Tf 14 TL 1 0 0 1 10 180 Tm (Hi) Tj ( there) Tj ",
                "1 0 0 1 10 80 Tm (NextAfterTd) Tj T* (NextStar) Tj ET"
            ),
            [0, 0, 130, 260],
        );
        let doc = StructuredDocument::analyze(&pdf, "multi-op-wrap.pdf").unwrap();
        assert_eq!(doc.units.len(), 3);
        let first = &doc.units[0];
        let super::TextAnchor::Pdf { ops, .. } = &first.anchor else {
            panic!("expected pdf anchor");
        };
        assert_eq!(ops.len(), 2, "首个单元应包含 2 个显示操作");

        let before = positions_by_text(&pdf, &["NextAfterTd", "NextStar"]);
        assert_eq!(before.len(), 2);

        let translated = "Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu";
        let results: Vec<UnitResult> = doc
            .units
            .iter()
            .map(|u| {
                if u.id == first.id {
                    UnitResult::done(u, translated)
                } else {
                    UnitResult::done(u, u.source_text.clone())
                }
            })
            .collect();
        let artifact = doc.rebuild(&results).unwrap();
        assert!(
            artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "多操作单元在下方空白充足时也应能折行：{:?}",
            artifact.warnings
        );
        let after = positions_by_text(&artifact.bytes, &["NextAfterTd", "NextStar"]);
        assert_eq!(after.len(), 2);
        for (i, (b, a)) in before.iter().zip(after.iter()).enumerate() {
            for k in 0..6 {
                assert!(
                    (b[k] - a[k]).abs() < 0.05,
                    "后续文本 {} 矩阵分量 {} 漂移：before={:?}, after={:?}",
                    i,
                    k,
                    b,
                    a
                );
            }
        }
    }

    #[test]
    fn pdf_wrap_respects_table_cell_right_and_bottom_borders() {
        // 表格单元格：左右竖线 x=192.6 / x=300.6（跨多行），上下横线 y=652.75 / y=639.35；
        // 原文本在单元格左下角附近 (198.1, 642.05)，非常靠近底线（仅 2.7pt 间距）——没有任何新增行空间！
        let mut ops = String::from("BT /F1 11 Tf 1 0 0 1 198.1 642.05 Tm (R5C1 R5C1) Tj ET\n");
        for y in [652.75, 639.35, 626.0] {
            ops.push_str(&format!(
                "q 0.5 w {} {} m {} {} l S Q\n",
                84.85, y, 516.35, y
            ));
        }
        for x in [192.6, 300.6] {
            ops.push_str(&format!("q 0.5 w {} 639.6 m {} 719.5 l S Q\n", x, x));
        }
        let pdf = pdf_with_media_box(&ops, [0, 0, 612, 792]);
        let artifact = rebuild_translations_for_first(&pdf, "[T] R5C1 R5C1 [T] R5C1 R5C1 [T]");
        assert!(
            !artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "紧贴底框线的单元格内没有下方空间，不应折行出框：{:?}",
            artifact.warnings
        );
    }

    #[test]
    fn pdf_tagged_document_keeps_single_line_scaling_without_wrap() {
        let pdf = pdf_with_media_box("BT /F1 10 Tf 10 180 Td (Hi) Tj ET", [0, 0, 120, 220]);
        let mut raw = lopdf::Document::load_mem(&pdf).unwrap();
        {
            let catalog = raw.catalog_mut().unwrap();
            let mut mark = lopdf::Dictionary::new();
            mark.set("Marked", lopdf::Object::Boolean(true));
            catalog.set("MarkInfo", lopdf::Object::Dictionary(mark));
        }
        let mut tagged_bytes = Vec::new();
        raw.save_to(&mut tagged_bytes).unwrap();

        let doc = StructuredDocument::analyze(&tagged_bytes, "tagged.pdf").unwrap();
        let translated =
            "Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_tagged_structure_preserved"));
        assert!(
            !artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "Tagged PDF 应保持单行缩放策略、不做自动折行：{:?}",
            artifact.warnings
        );
    }

    #[test]
    fn pdf_wrap_not_triggered_by_narrow_neighbor_when_page_has_room() {
        // 左单元在 x=10，右邻在 x=95；左栏译文在页面边界内按原字号缩小（80%+）就能放下，
        // 只是会越过右邻起点（触发碰撞告警或缩放），按保守策略绝不因此自动折行侵入下方版面。
        let pdf = pdf_with_media_box(
            concat!(
                "BT /F1 10 Tf 1 0 0 1 10 180 Tm (Hi) Tj ",
                "1 0 0 1 95 180 Tm (Neighbor right here) Tj ET"
            ),
            [0, 0, 600, 260],
        );
        let doc = StructuredDocument::analyze(&pdf, "neighbor-squeeze.pdf").unwrap();
        let results = vec![
            UnitResult::done(&doc.units[0], "Left cell translated with moderate length"),
            UnitResult::done(&doc.units[1], "Neighbor right here"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(
            !artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "仅因右邻较近、页面边界本身可容纳时不应自动换行：{:?}",
            artifact.warnings
        );
    }

    #[test]
    fn pdf_wrap_tight_cell_bottom_rule_blocks_wrap_with_cjk_fallback() {
        // 与真实回归导出几何一致：原行基线 y=642.05，表格底线 y=639.35（仅 2.7pt 间距），
        // 单元格左右竖线 x=192.6 / x=300.6；CJK 回退译文超宽，但单元格底部紧贴框线，不允许折出格子。
        let mut ops = String::from("BT /F1 11 Tf 1 0 0 1 198.1 642.05 Tm (R5C1) Tj ET\n");
        for y in [652.75, 639.35] {
            ops.push_str(&format!("q 0.5 w 84.85 {} m 516.35 {} l S Q\n", y, y));
        }
        for x in [192.6, 300.6] {
            ops.push_str(&format!("q 0.5 w {} 639.6 m {} 719.5 l S Q\n", x, x));
        }
        let pdf = pdf_with_media_box(&ops, [0, 0, 612, 792]);
        let doc = StructuredDocument::analyze(&pdf, "tight-cell.pdf").unwrap();
        let results = vec![UnitResult::done(&doc.units[0], "[译] R5C1 R5C1 [译]")];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(
            !artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_text_wrapped"),
            "紧贴下框线（间距小于字高）的表格单元格禁止折行出框：{:?}",
            artifact.warnings
        );
    }

    #[test]
    fn pdf_greedy_wrap_breaks_on_spaces_and_respects_punctuation() {
        // 直接测试折行函数：窄宽度下拉丁单词不被拆开，中英文标点禁则生效。
        let s = "alpha beta gamma delta";
        let widths = vec![1.0; s.chars().count()];
        let lines = super::greedy_wrap_lines(s, 7.0, &widths, 4).unwrap();
        assert_eq!(lines, vec!["alpha", "beta", "gamma", "delta"]);

        // 超长单词无空格断点时返回 None（不硬拆英文单词）。
        let long_word = "supercalifragilisticexpialidocious";
        let lw = vec![1.0; long_word.chars().count()];
        assert!(super::greedy_wrap_lines(long_word, 10.0, &lw, 4).is_none());

        // 中文收尾标点不出现在行首：两行断点应在“，”之前或把“，”留在上一行。
        let zh = "你好世界，今天天气很好";
        let zw = vec![1.0; zh.chars().count()];
        // 宽度 4.5：第一行放“你好世界”（宽4），下一字是“，”超宽 -> 按禁则应把“，”并入第一行或回退；
        // 检查所有行首都不是收尾标点。
        if let Some(lines) = super::greedy_wrap_lines(zh, 4.5, &zw, 4) {
            for line in &lines {
                let first = line.chars().next().unwrap();
                assert!(
                    !super::is_closing_punctuation(first),
                    "行首禁则违规：{lines:?}"
                );
            }
        }
    }

    #[test]
    fn pdf_vertical_font_uses_vertical_metrics_for_scaling() {
        use lopdf::Object;

        // 内容为 "AB"（UTF-16BE），矩阵位于页面左上附近；
        // /DW2 默认 0.5em，/W2 为小写字母设置 2em 前进宽度（范围形式）。
        let pdf = pdf_with_vertical_type0_font(
            "BT /F1 12 Tf 1 0 0 1 10 190 Tm <00410042> Tj ET",
            [0, 0, 300, 200],
            [880, -500],
            vec![
                Object::Integer(97),
                Object::Integer(122),
                Object::Integer(-2000),
                Object::Integer(250),
                Object::Integer(880),
            ],
        );
        let doc = StructuredDocument::analyze(&pdf, "vertical-font.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "AB");
        let translated = "vertical";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        // 沿文本列向下可用高度 190pt，安全余量后 186.2pt；
        // 8 个字符按 2em 计算宽 192pt（12pt 字号），理论缩放约 0.9698。
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_overflow_risk"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_unscaled_risk"));
        let sizes = tf_sizes(&artifact.bytes);
        assert!(
            sizes.iter().any(|size| (*size - 11.6375).abs() < 0.05),
            "竖排字体应按 /W2 与纵向可用高度缩小，实际 Tf 字号：{sizes:?}"
        );
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, translated);
    }

    #[test]
    fn pdf_vertical_font_columns_stay_separate() {
        let pdf = pdf_with_vertical_type0_font(
            "BT /F1 12 Tf 1 0 0 1 150 180 Tm <00410042> Tj ET \
             BT /F1 12 Tf 1 0 0 1 120 180 Tm <00430044> Tj ET",
            [0, 0, 300, 200],
            [880, -1000],
            Vec::new(),
        );
        let doc = StructuredDocument::analyze(&pdf, "vertical-columns.pdf").unwrap();
        assert_eq!(doc.units.len(), 2, "相邻竖排列不应合并为同一单元");
        assert_eq!(doc.units[0].source_text, "AB");
        assert_eq!(doc.units[1].source_text, "CD");
    }

    #[test]
    fn pdf_vertical_font_collision_reports_risk() {
        let pdf = pdf_with_vertical_type0_font(
            "BT /F1 12 Tf 1 0 0 1 100 180 Tm <00410042> Tj ET \
             BT /F1 12 Tf 1 0 0 1 100 120 Tm <00430044> Tj ET",
            [0, 0, 300, 200],
            [880, -1000],
            Vec::new(),
        );
        let doc = StructuredDocument::analyze(&pdf, "vertical-font-collide.pdf").unwrap();
        assert_eq!(doc.units.len(), 2);
        let results = vec![
            UnitResult::done(
                &doc.units[0],
                "translated vertical column repeated beyond lower neighbor",
            ),
            UnitResult::done(&doc.units[1], "CD"),
        ];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_collision_risk"));
    }

    #[test]
    fn pdf_vertical_position_vector_offsets_glyph_start_and_scaling() {
        use lopdf::Object;

        let pdf = pdf_with_vertical_type0_font(
            "BT /F1 12 Tf 1 0 0 1 10 190 Tm <00410042> Tj ET",
            [0, 0, 300, 200],
            [880, -500],
            vec![
                Object::Integer(97),
                Object::Integer(122),
                Object::Integer(-2000),
                Object::Integer(250),
                Object::Integer(500),
            ],
        );
        let doc = StructuredDocument::analyze(&pdf, "vertical-v.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "AB");
        let translated = "vertical";
        let results = vec![UnitResult::done(&doc.units[0], translated)];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_scaled"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_overflow_risk"));
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_text_unscaled_risk"));
        // 首字符 v_y=0.5em、v_x=0.25em：字形盒起点上移 0.38em（4.56pt），
        // 可用高度 194.56pt*0.98=190.6688pt，8×2em 宽 192pt，
        // 缩放约 0.9931，字号约 11.9168。
        let sizes = tf_sizes(&artifact.bytes);
        assert!(
            sizes.iter().any(|size| (*size - 11.9168).abs() < 0.05),
            "应按 /W2 位置向量偏移起点后缩放，实际 Tf 字号：{sizes:?}"
        );
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, translated);

        let mut metrics = super::FontMetrics::default();
        metrics.vertical = true;
        metrics.vertical_metrics.insert(
            'A',
            super::VerticalGlyphMetric {
                advance_em: 1.0,
                v_x_em: 0.25,
                v_y_em: 0.5,
            },
        );
        metrics.default_vertical_width = Some(1.0);
        metrics.default_vertical_v_y = Some(0.88);
        let (x, y) = super::vertical_box_start(
            [1.0, 0.0, 0.0, 1.0, 100.0, 100.0],
            12.0,
            true,
            Some(&metrics),
            Some('A'),
        );
        assert!((x - 97.0).abs() < 1e-6, "v_x 应把字形左边界左移：{x}");
        assert!((y - 104.56).abs() < 1e-6, "v_y 应把字形起点上移：{y}");
    }

    #[test]
    fn pdf_vertical_fallback_uses_vertical_cmap_and_metrics() {
        use lopdf::Object;

        let to_unicode = "1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
            2 beginbfchar\n<0041> <0041>\n<0042> <0042>\nendbfchar\n";
        let pdf = pdf_with_vertical_tounicode_font(
            "BT /F1 12 Tf 1 0 0 1 10 190 Tm <00410042> Tj ET",
            [0, 0, 300, 200],
            to_unicode,
            [880, -1000],
            Vec::new(),
        );
        let doc = StructuredDocument::analyze(&pdf, "vertical-fallback.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "AB");
        for translation in ["你好", "Hello"] {
            let results = vec![UnitResult::done(&doc.units[0], translation)];
            let artifact = doc.rebuild(&results).unwrap();
            assert!(artifact
                .warnings
                .iter()
                .any(|w| w.code == "pdf_fallback_font_used"));
            let new_doc = lopdf::Document::load_mem(&artifact.bytes).unwrap();
            let page_id = new_doc.get_pages()[&1];
            let page = new_doc.get_dictionary(page_id).unwrap();
            let resources = match page.get(b"Resources").unwrap() {
                Object::Dictionary(dict) => dict.clone(),
                Object::Reference(id) => new_doc.get_dictionary(*id).unwrap().clone(),
                _ => panic!("页面资源类型错误"),
            };
            let fonts = match resources.get(b"Font").unwrap() {
                Object::Dictionary(dict) => dict.clone(),
                Object::Reference(id) => new_doc.get_dictionary(*id).unwrap().clone(),
                _ => panic!("字体资源类型错误"),
            };
            let (_, font_ref) = fonts
                .iter()
                .find(|(name, _)| name.as_slice().starts_with(b"QTF"))
                .expect("应创建竖排标准替代字体");
            let font = new_doc
                .get_object(font_ref.as_reference().unwrap())
                .unwrap()
                .as_dict()
                .unwrap();
            assert_eq!(font.get(b"Subtype").unwrap().as_name().unwrap(), b"Type0");
            assert_eq!(
                font.get(b"Encoding").unwrap().as_name().unwrap(),
                b"UniGB-UCS2-V"
            );
            let descendants = font.get(b"DescendantFonts").unwrap().as_array().unwrap();
            let cid = new_doc
                .get_dictionary(descendants[0].as_reference().unwrap())
                .unwrap();
            let dw2 = cid.get(b"DW2").unwrap().as_array().unwrap();
            assert_eq!(dw2[0].as_i64().unwrap(), 880);
            assert_eq!(dw2[1].as_i64().unwrap(), -1000);
            let w2 = cid.get(b"W2").unwrap().as_array().unwrap();
            assert_eq!(w2.len(), 5);
            assert_eq!(w2[2].as_i64().unwrap(), -1000);
            assert_eq!(w2[3].as_i64().unwrap(), 250);
            let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
            assert!(
                out.units.iter().any(|unit| unit.source_text == translation),
                "输出应能回读译文：{:?}",
                out.units.iter().map(|u| &u.source_text).collect::<Vec<_>>()
            );
        }
        let (kind, _) = super::fallback_encoding("Hello", None, true);
        assert_eq!(kind, super::FallbackKind::CjkUcs2Vertical);
    }

    #[test]
    fn pdf_embedded_cmap_stream_decodes_known_cmaps() {
        // CMapName 指向预定义 Unicode 竖排 CMap，/WMode 1 写在流内容中。
        let cmap = "begincmap\n/CMapName /UniGB-UCS2-V def\n/WMode 1 def\n\
            1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\nendcmap\n";
        let pdf = pdf_with_embedded_cmap_stream(
            "BT /F1 12 Tf 1 0 0 1 10 180 Tm <00410042> Tj ET",
            [0, 0, 300, 200],
            cmap,
            None,
            None,
            None,
        );
        let doc = StructuredDocument::analyze(&pdf, "cmap-unicode.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "AB");
        let results = vec![UnitResult::done(&doc.units[0], "你好")];
        let artifact = doc.rebuild(&results).unwrap();
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "你好");

        // 嵌入式 CMap 通过 usecmap 继承旧式 GBK 编码。
        let (gbk, _, had_unmappable) = encoding_rs::GBK.encode("你好");
        assert!(!had_unmappable);
        let hex: String = gbk.iter().map(|byte| format!("{:02X}", byte)).collect();
        let content = format!("BT /F1 12 Tf 50 100 Td <{hex}> Tj ET");
        let cmap = "begincmap\n/CMapName /Custom-GBK-H def\n/WMode 0 def\n\
            1 begincodespacerange\n<00> <FF>\nendcodespacerange\n\
            /GBK-EUC-H usecmap\nendcmap\n";
        let pdf = pdf_with_embedded_cmap_stream(&content, [0, 0, 300, 200], cmap, None, None, None);
        let doc = StructuredDocument::analyze(&pdf, "cmap-gbk.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "你好");
        let results = vec![UnitResult::done(&doc.units[0], "Bonjour")];
        let artifact = doc.rebuild(&results).unwrap();
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "Bonjour");

        // 嵌入式 Encoding 流自身携带 bfchar 映射。
        let content = "BT /F1 12 Tf 1 0 0 1 10 180 Tm <00010002> Tj ET";
        let cmap = "begincmap\n/WMode 1 def\n1 begincodespacerange\n<0000> <FFFF>\n\
            endcodespacerange\n2 beginbfchar\n<0001> <4F60>\n<0002> <597D>\n\
            endbfchar\nendcmap\n";
        let pdf = pdf_with_embedded_cmap_stream(content, [0, 0, 300, 200], cmap, None, None, None);
        let doc = StructuredDocument::analyze(&pdf, "cmap-bfchar.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "你好");
        let results = vec![UnitResult::done(&doc.units[0], "好你")];
        let artifact = doc.rebuild(&results).unwrap();
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "好你");

        // CMap 流字典通过 /UseCMap 指向预定义竖排 CMap。
        let cmap = "begincmap\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\nendcmap\n";
        let pdf = pdf_with_embedded_cmap_stream(
            "BT /F1 12 Tf 1 0 0 1 10 180 Tm <00410042> Tj ET",
            [0, 0, 300, 200],
            cmap,
            None,
            Some("UniGB-UCS2-V"),
            None,
        );
        let doc = StructuredDocument::analyze(&pdf, "cmap-use.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "AB");
        let results = vec![UnitResult::done(&doc.units[0], "CD")];
        let artifact = doc.rebuild(&results).unwrap();
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "CD");
    }

    #[test]
    fn pdf_embedded_cmap_without_unicode_mapping_keeps_original_with_warnings() {
        use lopdf::{Dictionary, Object};

        let cmap = "begincmap\n/CMapName /Custom-Identity-H def\n/WMode 0 def\n\
            1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
            1 begincidrange\n<0000> <FFFF> 0\nendcidrange\nendcmap\n";
        let content = "BT /F1 12 Tf 10 180 Td <00010002> Tj ET \
             BT /F2 12 Tf 10 100 Td (Hello) Tj ET";
        let pdf = pdf_with_embedded_cmap_stream(content, [0, 0, 300, 200], cmap, None, None, None);
        let mut doc = lopdf::Document::load_mem(&pdf).unwrap();
        let mut helvetica = Dictionary::new();
        helvetica.set("Type", Object::Name(b"Font".to_vec()));
        helvetica.set("Subtype", Object::Name(b"Type1".to_vec()));
        helvetica.set("BaseFont", Object::Name(b"Helvetica".to_vec()));
        helvetica.set("Encoding", Object::Name(b"WinAnsiEncoding".to_vec()));
        let helvetica_id = doc.add_object(Object::Dictionary(helvetica));
        let page_id = doc.get_pages()[&1];
        super::install_page_font_resources(&mut doc, page_id, &[(b"F2".to_vec(), helvetica_id)])
            .unwrap();
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        let analyzed = StructuredDocument::analyze(&bytes, "unmapped-cmap.pdf").unwrap();
        assert_eq!(analyzed.units.len(), 1);
        assert_eq!(analyzed.units[0].source_text, "Hello");
        assert!(analyzed
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pdf_unmapped_text_preserved"));
        assert!(analyzed
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pdf_unsupported_font_preserved"));
    }

    #[test]
    fn embedded_font_cmap_format4_reverse_maps_gid_to_unicode() {
        let font = minimal_ttf_with_format4_cmap(&[(0x0041, 1), (0x0042, 2), (0x4F60, 3)]);
        let map = super::embedded_font_gid_to_unicode(&font);
        assert_eq!(map.get(&1), Some(&'A'));
        assert_eq!(map.get(&2), Some(&'B'));
        assert_eq!(map.get(&3), Some(&'你'));
        assert_eq!(map.len(), 3);

        // idRangeOffset 指向 glyphIdArray 的格式 4 子表。
        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&3u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&12u32.to_be_bytes());
        cmap.extend_from_slice(&4u16.to_be_bytes());
        cmap.extend_from_slice(&38u16.to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&4u16.to_be_bytes());
        cmap.extend_from_slice(&4u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&0x0043u16.to_be_bytes());
        cmap.extend_from_slice(&0xFFFFu16.to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&0x0041u16.to_be_bytes());
        cmap.extend_from_slice(&0xFFFFu16.to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        cmap.extend_from_slice(&1u16.to_be_bytes());
        cmap.extend_from_slice(&4u16.to_be_bytes());
        cmap.extend_from_slice(&0u16.to_be_bytes());
        for gid in [5u16, 6, 7] {
            cmap.extend_from_slice(&gid.to_be_bytes());
        }
        let font = minimal_sfnt_with_cmap(&cmap);
        let map = super::embedded_font_gid_to_unicode(&font);
        assert_eq!(map.get(&5), Some(&'A'));
        assert_eq!(map.get(&6), Some(&'B'));
        assert_eq!(map.get(&7), Some(&'C'));
        assert_eq!(map.len(), 3);
    }

    #[test]
    fn pdf_embedded_font_cmap_recovers_unicode_for_identity_encoding() {
        let content = "BT /F1 12 Tf 1 0 0 1 100 700 Tm <000100020003> Tj ET";
        let pdf = pdf_with_embedded_cidfont(
            content,
            Some("Identity-V"),
            None,
            None,
            &[(0x4F60, 1), (0x597D, 2), (0x0041, 3)],
        );
        let doc = StructuredDocument::analyze(&pdf, "embedded-identity.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "你好A");
        assert!(!doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pdf_unmapped_text_preserved"));
        assert!(!doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pdf_unsupported_font_preserved"));

        let results = vec![UnitResult::done(&doc.units[0], "好你")];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_fallback_font_used"));
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "好你");

        // 嵌入字体 cmap 未覆盖的译文仍回退竖排标准字体安全写回。
        let results = vec![UnitResult::done(&doc.units[0], "Hello")];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_fallback_font_used"));
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "Hello");
    }

    #[test]
    fn pdf_embedded_font_cmap_recovers_unicode_for_custom_cid_cmap() {
        let cmap = "begincmap\n/CMapName /Custom-V def\n/WMode 1 def\n\
            1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n\
            1 begincidrange\n<0001> <0002> 10\nendcidrange\n\
            1 begincidchar\n<0005> 12\nendcidchar\nendcmap\n";
        let mut cid_to_gid = vec![0u8; 13 * 2];
        for (cid, gid) in [(10u16, 1u16), (11, 2), (12, 3)] {
            let at = usize::from(cid) * 2;
            cid_to_gid[at..at + 2].copy_from_slice(&gid.to_be_bytes());
        }
        let content = "BT /F1 12 Tf 1 0 0 1 100 700 Tm <000100020005> Tj ET";
        let pdf = pdf_with_embedded_cidfont(
            content,
            None,
            Some(cmap),
            Some(&cid_to_gid),
            &[(0x4F60, 1), (0x597D, 2), (0x0041, 3)],
        );
        let doc = StructuredDocument::analyze(&pdf, "embedded-cmap.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "你好A");
        assert!(!doc
            .manifest
            .warnings
            .iter()
            .any(|w| w.code == "pdf_unmapped_text_preserved"));
        let results = vec![UnitResult::done(&doc.units[0], "好你")];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_fallback_font_used"));
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "好你");

        // 自定义 CMap 流通过 usecmap 继承 Identity-V，码位直接等于 CID。
        let cmap = "begincmap\n/Identity-V usecmap\n\
            1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\nendcmap\n";
        let pdf = pdf_with_embedded_cidfont(
            "BT /F1 12 Tf 1 0 0 1 100 700 Tm <00010002> Tj ET",
            None,
            Some(cmap),
            None,
            &[(0x4F60, 1), (0x597D, 2)],
        );
        let doc = StructuredDocument::analyze(&pdf, "embedded-usecmap.pdf").unwrap();
        assert_eq!(doc.units.len(), 1);
        assert_eq!(doc.units[0].source_text, "你好");
        let results = vec![UnitResult::done(&doc.units[0], "好你")];
        let artifact = doc.rebuild(&results).unwrap();
        assert!(!artifact
            .warnings
            .iter()
            .any(|w| w.code == "pdf_fallback_font_used"));
        let out = StructuredDocument::analyze(&artifact.bytes, "out.pdf").unwrap();
        assert_eq!(out.units[0].source_text, "好你");
    }

    #[test]
    fn pdf_page_list_truncates_long_lists() {
        assert_eq!(super::format_page_list(&[2, 3]), "第 2、3 页");
        let many: Vec<usize> = (2..=15).collect();
        let listed = super::format_page_list(&many);
        assert!(listed.contains("第 2、3、4、5、6、7、8、9、10、11、12、13 页"));
        assert!(listed.ends_with("等共 14 页"));
    }
}
