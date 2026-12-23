// ZIP 容器读取与重建：审计条目、解压体积、比例、加密与重名；
// 未修改条目通过 raw_copy_file 原样复制压缩数据，修改条目按原压缩方式重写。

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};

use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::domain::document_import::{
    open_zip, MAX_ARCHIVE_ENTRIES, MAX_ARCHIVE_UNCOMPRESSED_BYTES as MAX_ARCHIVE_LIMIT_BYTES,
};

use super::{AdapterError, PackagePartSummary};

const MAX_COMPRESSION_RATIO: u64 = 1000;
const RATIO_CHECK_MIN_BYTES: u64 = 1024 * 1024;

fn malformed(msg: impl Into<String>) -> AdapterError {
    AdapterError::MalformedArchive(msg.into())
}

/// 拒绝可能被外部解压器当成路径穿越/绝对路径的条目名。
///
/// 本应用从不把文档包解压到磁盘，但导出的副本仍可能被系统压缩工具或
/// Office 打开；在入口拒绝异常名字，避免把恶意包原样复制出去。
fn validate_entry_name(name: &str) -> Result<(), AdapterError> {
    if name.is_empty()
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains('\\')
        || name.chars().any(|c| c.is_control())
    {
        return Err(malformed("压缩包条目名不合法"));
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(malformed("压缩包条目名不能包含盘符"));
    }
    if name.split('/').any(|part| part == ".." || part == ".") {
        return Err(malformed("压缩包含路径穿越条目"));
    }
    Ok(())
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let raw = bytes.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([raw[0], raw[1]]))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let raw = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

/// 直接审计中央目录：zip crate 会把重名条目折叠进索引，单靠 `ZipArchive`
/// 看不到重复项。这里按原始字节核对中央目录与本地文件头，拒绝重复名、
/// 加密标记不一致、本地头与中央目录名字不一致、路径穿越与 Zip64 越界。
fn audit_central_directory(source: &[u8]) -> Result<(), AdapterError> {
    if source.len() < 22 {
        return Err(malformed("压缩包过短，缺少中央目录"));
    }
    let min_pos = source.len().saturating_sub(22 + 65_535);
    let mut eocd = None;
    let mut pos = source.len() - 22;
    loop {
        if read_u32_le(source, pos) == Some(0x0605_4b50) {
            let comment_len = read_u16_le(source, pos + 20).unwrap_or(0) as usize;
            if pos + 22 + comment_len == source.len() {
                eocd = Some(pos);
                break;
            }
        }
        if pos == min_pos {
            break;
        }
        pos -= 1;
    }
    let eocd = eocd.ok_or_else(|| malformed("找不到有效的 ZIP 中央目录结束记录"))?;
    let disk = read_u16_le(source, eocd + 4).unwrap_or(0);
    let cd_disk = read_u16_le(source, eocd + 6).unwrap_or(0);
    let entries_disk = read_u16_le(source, eocd + 8).unwrap_or(0);
    let entries_total = read_u16_le(source, eocd + 10).unwrap_or(0);
    let cd_size = read_u32_le(source, eocd + 12).unwrap_or(0);
    let cd_offset = read_u32_le(source, eocd + 16).unwrap_or(0);
    if disk != 0 || cd_disk != 0 || entries_disk != entries_total {
        return Err(malformed("不支持分卷或多磁盘 ZIP 归档"));
    }
    if entries_total == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Err(malformed("Zip64 归档超出文档导入支持范围"));
    }
    if entries_total as usize > MAX_ARCHIVE_ENTRIES {
        return Err(AdapterError::ArchiveLimitExceeded);
    }
    let cd_start = cd_offset as usize;
    let cd_end = cd_start
        .checked_add(cd_size as usize)
        .ok_or_else(|| malformed("中央目录偏移溢出"))?;
    if cd_end > eocd {
        return Err(malformed("中央目录范围超出归档"));
    }
    let mut cursor = cd_start;
    let mut names = HashSet::new();
    let mut total_uncompressed: u64 = 0;
    for _ in 0..entries_total {
        if cursor + 46 > cd_end || read_u32_le(source, cursor) != Some(0x0201_4b50) {
            return Err(malformed("中央目录条目损坏"));
        }
        let flags = read_u16_le(source, cursor + 8).unwrap_or(0);
        if flags & 0x0001 != 0 {
            return Err(AdapterError::EncryptedDocument);
        }
        let compressed = read_u32_le(source, cursor + 20).unwrap_or(0) as u64;
        let uncompressed = read_u32_le(source, cursor + 24).unwrap_or(0) as u64;
        let name_len = read_u16_le(source, cursor + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(source, cursor + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(source, cursor + 32).unwrap_or(0) as usize;
        if compressed == u32::MAX as u64 || uncompressed == u32::MAX as u64 {
            return Err(malformed("Zip64 条目超出文档导入支持范围"));
        }
        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| malformed("中央目录名字长度溢出"))?;
        let next = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| malformed("中央目录条目长度溢出"))?;
        if next > cd_end {
            return Err(malformed("中央目录条目越界"));
        }
        let name_bytes = &source[name_start..name_end];
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| malformed("压缩包条目名不是有效的 UTF-8"))?;
        validate_entry_name(name)?;
        if !names.insert(name.to_string()) {
            return Err(malformed(format!("压缩包含重名条目：{}", name)));
        }
        if uncompressed >= RATIO_CHECK_MIN_BYTES
            && compressed > 0
            && uncompressed / compressed > MAX_COMPRESSION_RATIO
        {
            return Err(AdapterError::ArchiveLimitExceeded);
        }
        total_uncompressed = total_uncompressed.saturating_add(uncompressed);
        if total_uncompressed > MAX_ARCHIVE_LIMIT_BYTES {
            return Err(AdapterError::ArchiveLimitExceeded);
        }
        let local_offset = read_u32_le(source, cursor + 42).unwrap_or(0);
        if local_offset == u32::MAX {
            return Err(malformed("Zip64 本地头偏移超出文档导入支持范围"));
        }
        let local = local_offset as usize;
        if local + 30 > cd_start || read_u32_le(source, local) != Some(0x0403_4b50) {
            return Err(malformed("本地文件头损坏或越界"));
        }
        let local_flags = read_u16_le(source, local + 6).unwrap_or(0);
        if local_flags & 0x0001 != 0 {
            return Err(AdapterError::EncryptedDocument);
        }
        let local_name_len = read_u16_le(source, local + 26).unwrap_or(0) as usize;
        let local_name_end = local + 30 + local_name_len;
        if local_name_end > source.len() || &source[local + 30..local_name_end] != name_bytes {
            return Err(malformed("本地文件头条目名与中央目录不一致"));
        }
        cursor = next;
    }
    if cursor != cd_end {
        return Err(malformed("中央目录长度与条目不一致"));
    }
    Ok(())
}

fn open_validated(source: &[u8]) -> Result<zip::ZipArchive<Cursor<&[u8]>>, AdapterError> {
    audit_central_directory(source)?;
    let mut archive = open_zip(source, "文档压缩包")?;
    let mut names = HashSet::new();
    let mut declared_total: u64 = 0;
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| malformed(e.to_string()))?;
        if entry.encrypted() {
            return Err(AdapterError::EncryptedDocument);
        }
        let name = entry.name().to_string();
        validate_entry_name(&name)?;
        if !names.insert(name.clone()) {
            return Err(malformed(format!("压缩包含重名条目：{}", name)));
        }
        let size = entry.size();
        let compressed = entry.compressed_size();
        if size >= RATIO_CHECK_MIN_BYTES
            && compressed > 0
            && size / compressed > MAX_COMPRESSION_RATIO
        {
            return Err(AdapterError::ArchiveLimitExceeded);
        }
        declared_total = declared_total.saturating_add(size);
        if declared_total > MAX_ARCHIVE_LIMIT_BYTES {
            return Err(AdapterError::ArchiveLimitExceeded);
        }
    }
    Ok(archive)
}

/// 校验 ODF/EPUB 约定的首条目 mimetype：必须第一项、Stored 未压缩且内容精确。
pub(crate) fn verify_mimetype(source: &[u8], expected: &str) -> Result<(), AdapterError> {
    let mut archive = open_validated(source)?;
    if archive.is_empty() {
        return Err(malformed("压缩包为空"));
    }
    let entry = archive.by_index(0).map_err(|e| malformed(e.to_string()))?;
    if entry.name() != "mimetype" || entry.compression() != CompressionMethod::Stored {
        return Err(malformed(
            "mimetype 必须是压缩包第一个条目且不压缩".to_string(),
        ));
    }
    let mut buf = Vec::new();
    let mut limited = entry.take(256);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| malformed(e.to_string()))?;
    let value =
        String::from_utf8(buf).map_err(|_| malformed("mimetype 不是有效 UTF-8".to_string()))?;
    if value != expected {
        return Err(malformed(format!(
            "mimetype 不匹配：期望 {}，实际 {}",
            expected,
            value.trim()
        )));
    }
    Ok(())
}

/// 列出容器条目（名称、声明解压大小、是否目录）。
pub(crate) fn list_entries(source: &[u8]) -> Result<Vec<PackagePartSummary>, AdapterError> {
    let mut archive = open_validated(source)?;
    let mut parts = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| malformed(e.to_string()))?;
        parts.push(PackagePartSummary {
            path: entry.name().to_string(),
            size: entry.size(),
            role: if entry.is_dir() {
                "directory".to_string()
            } else {
                "preserved".to_string()
            },
        });
    }
    Ok(parts)
}

/// 读取单个条目（受限读取，防止声明大小造假）。
pub(crate) fn read_entry(source: &[u8], name: &str) -> Result<Vec<u8>, AdapterError> {
    let mut archive = open_validated(source)?;
    read_entry_from(&mut archive, name)
}

fn read_entry_from(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    name: &str,
) -> Result<Vec<u8>, AdapterError> {
    let file = archive
        .by_name(name)
        .map_err(|_| malformed(format!("缺少部件：{}", name)))?;
    let declared = file.size();
    let mut buf = Vec::new();
    let mut limited = file.take(declared.min(MAX_ARCHIVE_LIMIT_BYTES) + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| malformed(format!("读取 {} 失败：{}", name, e)))?;
    if buf.len() as u64 > MAX_ARCHIVE_LIMIT_BYTES {
        return Err(AdapterError::ArchiveLimitExceeded);
    }
    if buf.len() as u64 > declared {
        return Err(malformed(format!("部件 {} 解压后超出声明大小", name)));
    }
    Ok(buf)
}

/// 读取 UTF-8 文本条目（严格解码）。
pub(crate) fn read_entries_text(
    source: &[u8],
    names: &[String],
) -> Result<HashMap<String, String>, AdapterError> {
    let mut archive = open_validated(source)?;
    let mut out = HashMap::with_capacity(names.len());
    for name in names {
        let bytes = read_entry_from(&mut archive, name)?;
        let text = String::from_utf8(bytes)
            .map_err(|_| malformed(format!("部件 {} 不是有效的 UTF-8 XML", name)))?;
        out.insert(name.clone(), text);
    }
    Ok(out)
}

/// 用替换部件重建压缩包，其余条目 raw copy。
pub(crate) fn rebuild_zip(
    source: &[u8],
    replacements: &HashMap<String, Vec<u8>>,
) -> Result<Vec<u8>, AdapterError> {
    // 先验证源包并确认所有替换部件存在。
    let check = open_validated(source)?;
    for name in replacements.keys() {
        if check.index_for_name(name).is_none() {
            return Err(AdapterError::InvalidAnchor(format!(
                "找不到待替换部件：{}",
                name
            )));
        }
    }
    drop(check);

    let mut archive = open_validated(source)?;
    let mut out = Vec::with_capacity(source.len().saturating_add(source.len() / 8));
    {
        let mut writer = ZipWriter::new(Cursor::new(&mut out));
        for i in 0..archive.len() {
            let entry = archive.by_index(i).map_err(|e| malformed(e.to_string()))?;
            let name = entry.name().to_string();
            if let Some(new_bytes) = replacements.get(&name) {
                let compression = entry.compression();
                let last_modified = entry.last_modified();
                let unix_mode = entry.unix_mode();
                drop(entry);
                let mut options = SimpleFileOptions::default()
                    .compression_method(compression)
                    .large_file(new_bytes.len() as u64 > u32::MAX as u64);
                if let Some(t) = last_modified {
                    options = options.last_modified_time(t);
                }
                if let Some(mode) = unix_mode {
                    options = options.unix_permissions(mode);
                }
                // 防御：某些异常条目报告不支持的方法，回退为 deflate/stored。
                let options = match compression {
                    CompressionMethod::Stored | CompressionMethod::Deflated => options,
                    _ => options.compression_method(CompressionMethod::Deflated),
                };
                writer.start_file(name.clone(), options).map_err(|e| {
                    AdapterError::ExportFailed(format!("写入 {} 失败：{}", name, e))
                })?;
                writer.write_all(new_bytes).map_err(|e| {
                    AdapterError::ExportFailed(format!("写入 {} 失败：{}", name, e))
                })?;
            } else {
                writer.raw_copy_file(entry).map_err(|e| {
                    AdapterError::ExportFailed(format!("复制 {} 失败：{}", name, e))
                })?;
            }
        }
        writer
            .finish()
            .map_err(|e| AdapterError::ExportFailed(format!("打包失败：{}", e)))?;
    }
    Ok(out)
}

/// 校验重建包：条目列表/顺序一致，未修改条目解压内容逐字节一致，
/// 且 ODT/EPUB 的 mimetype 规则在适配器中额外检查。
pub(crate) fn verify_untouched_parts(
    source: &[u8],
    rebuilt: &[u8],
    modified: &HashSet<String>,
) -> Result<(), AdapterError> {
    let mut original = open_validated(source)?;
    let mut out = open_validated(rebuilt)?;
    if original.len() != out.len() {
        return Err(AdapterError::ExportFailed(
            "重建后的压缩包条目数量发生变化".to_string(),
        ));
    }
    let mut original_names = Vec::with_capacity(original.len());
    for i in 0..original.len() {
        let entry = original.by_index(i).map_err(|e| malformed(e.to_string()))?;
        original_names.push(entry.name().to_string());
    }
    for (i, expected_name) in original_names.iter().enumerate() {
        let out_name = out
            .by_index(i)
            .map_err(|e| malformed(e.to_string()))?
            .name()
            .to_string();
        if &out_name != expected_name {
            return Err(AdapterError::ExportFailed(format!(
                "重建后的条目顺序变化：{}",
                out_name
            )));
        }
        if modified.contains(expected_name) {
            continue;
        }
        let old_hash = entry_sha256(&mut original, i)?;
        let new_hash = entry_sha256(&mut out, i)?;
        if old_hash != new_hash {
            return Err(AdapterError::ExportFailed(format!(
                "未修改部件 {} 的内容发生变化",
                expected_name
            )));
        }
    }
    Ok(())
}

fn entry_sha256(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    index: usize,
) -> Result<[u8; 32], AdapterError> {
    let file = archive
        .by_index(index)
        .map_err(|e| malformed(e.to_string()))?;
    let declared = file.size();
    let mut hasher = Sha256::new();
    let mut limited = file.take(declared.min(MAX_ARCHIVE_LIMIT_BYTES) + 1);
    let mut buf = [0u8; 16 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = limited
            .read(&mut buf)
            .map_err(|e| malformed(e.to_string()))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_ARCHIVE_LIMIT_BYTES {
            return Err(AdapterError::ArchiveLimitExceeded);
        }
        if total > declared {
            return Err(malformed("压缩包条目解压后超出声明大小"));
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn build_zip(entries: &[(&str, &[u8], CompressionMethod)]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            for (name, data, method) in entries {
                let opts = SimpleFileOptions::default().compression_method(*method);
                writer.start_file(*name, opts).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn traversal_and_absolute_names_are_rejected() {
        for bad in [
            "../evil.xml",
            "word/../../evil.xml",
            "/etc/passwd",
            "C:/evil.xml",
            "a\\b.xml",
        ] {
            let bytes = build_zip(&[(bad, b"x", CompressionMethod::Stored)]);
            let err = list_entries(&bytes).unwrap_err();
            assert!(
                matches!(err, AdapterError::MalformedArchive(_)),
                "恶意路径 {} 必须被拒绝，实际 {:?}",
                bad,
                err
            );
        }
    }

    #[test]
    fn duplicate_entries_are_rejected() {
        // zip 写入器拒绝重名，这里用两个等长名字构造成功归档后把前者改成
        // 后者，模拟恶意重名包（中央目录与本地头一并改名，结构仍合法）。
        let mut bytes = build_zip(&[
            ("aaa.txt", b"one", CompressionMethod::Stored),
            ("bbb.txt", b"two", CompressionMethod::Stored),
        ]);
        let needle = b"aaa.txt";
        let mut i = 0;
        while i + needle.len() <= bytes.len() {
            if &bytes[i..i + needle.len()] == needle {
                bytes[i..i + needle.len()].copy_from_slice(b"bbb.txt");
                i += needle.len();
            } else {
                i += 1;
            }
        }
        assert!(matches!(
            list_entries(&bytes).unwrap_err(),
            AdapterError::MalformedArchive(_)
        ));
    }

    #[test]
    fn high_compression_ratio_is_rejected() {
        let zeros = vec![0u8; 4 * 1024 * 1024];
        let bytes = build_zip(&[("word/document.xml", &zeros, CompressionMethod::Deflated)]);
        assert!(matches!(
            list_entries(&bytes).unwrap_err(),
            AdapterError::ArchiveLimitExceeded
        ));
    }

    #[test]
    fn malformed_bytes_do_not_panic() {
        for bytes in [
            b"".as_slice(),
            b"PK".as_slice(),
            b"not a zip at all".as_slice(),
            &[0x50, 0x4b, 0x03, 0x04, 0, 0, 0, 0, 0, 0],
        ] {
            assert!(list_entries(bytes).is_err());
        }
    }

    #[test]
    fn encrypted_archive_is_rejected() {
        let mut bytes = build_zip(&[("a.txt", b"secret", CompressionMethod::Stored)]);
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        bytes[6] |= 0x01;
        let cd = bytes
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("中央目录应存在");
        bytes[cd + 8] |= 0x01;
        assert!(matches!(
            list_entries(&bytes).unwrap_err(),
            AdapterError::EncryptedDocument
        ));
    }

    #[test]
    fn local_header_name_mismatch_is_rejected() {
        let mut bytes = build_zip(&[("aaa.txt", b"x", CompressionMethod::Stored)]);
        assert_eq!(&bytes[30..37], b"aaa.txt");
        bytes[30..37].copy_from_slice(b"bbb.txt");
        assert!(matches!(
            list_entries(&bytes).unwrap_err(),
            AdapterError::MalformedArchive(_)
        ));
    }

    #[test]
    fn mimetype_must_be_stored_and_exact() {
        let ok = build_zip(&[(
            "mimetype",
            b"application/epub+zip",
            CompressionMethod::Stored,
        )]);
        assert!(verify_mimetype(&ok, "application/epub+zip").is_ok());
        let deflated = build_zip(&[(
            "mimetype",
            b"application/epub+zip",
            CompressionMethod::Deflated,
        )]);
        assert!(verify_mimetype(&deflated, "application/epub+zip").is_err());
        let padded = build_zip(&[(
            "mimetype",
            b"application/epub+zip ",
            CompressionMethod::Stored,
        )]);
        assert!(verify_mimetype(&padded, "application/epub+zip").is_err());
    }
}
