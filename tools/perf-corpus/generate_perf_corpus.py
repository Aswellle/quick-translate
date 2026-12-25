# -*- coding: utf-8 -*-
"""Generate synthetic large/near-limit documents for §8.2.6 performance probing.

Outputs into qt-corpus/perf-corpus/ (kept separate from docs/ regression corpus).
Only standard library is used; no external packages, no personal documents.
"""
import os
import pathlib
import random
import zipfile
import zlib

import sys

OUT = (
    pathlib.Path(sys.argv[1]).resolve()
    if len(sys.argv) > 1
    else pathlib.Path(__file__).resolve().parents[3] / "qt-corpus" / "perf-corpus"
)
OUT.mkdir(parents=True, exist_ok=True)
rng = random.Random(20261224)

WORDS = (
    "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima "
    "mike november oscar papa quebec romeo sierra tango uniform victor whiskey "
    "xray yankee zulu market service network document chapter result analysis "
    "window system process value sample method object structure segment table"
).split()


def sentence(n_words: int) -> str:
    return " ".join(rng.choice(WORDS) for _ in range(n_words)) + "."


def write_zip(path: pathlib.Path, entries, compress=True):
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED if compress else zipfile.ZIP_STORED) as z:
        for name, data in entries:
            z.writestr(name, data)
    print(f"{path.name}: {path.stat().st_size:,} bytes")


def make_docx_near_segments():
    # Keep below both MAX_SEGMENTS (20,000) and MAX_DOCUMENT_CHARS (2,000,000):
    # stop at whichever of 19,800 paragraphs or 1,890,000 chars comes first.
    paras = []
    chars = 0
    i = 0
    while i < 19_800:
        s = f"S{i:05d} " + sentence(12)
        if chars + len(s) > 1_890_000:
            s = s[:max(20, 1_890_000 - chars)]
        paras.append(f"<w:p><w:r><w:t>{s}</w:t></w:r></w:p>")
        chars += len(s)
        i += 1
        if i >= 19_200 and chars >= 1_880_000:
            break
    doc = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        f"<w:body>{''.join(paras)}</w:body></w:document>"
    )
    write_zip(OUT / "near_20k_units_19900.docx", [
        ("[Content_Types].xml", b'<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/></Types>'),
        ("word/document.xml", doc.encode("utf-8")),
    ])


def make_docx_near_32mb():
    # ~30.5 MB stored uncompressed media (random bytes, incompressible) + ~1.4M chars text.
    # Media is STORED so ZIP stays ~31 MB < 32 MiB import limit while XML deflates.
    paras = [f"<w:p><w:r><w:t>Paragraph {i:05d} " + sentence(12) + "</w:t></w:r></w:p>" for i in range(14_000)]
    doc = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        f"<w:body>{''.join(paras)}</w:body></w:document>"
    )
    blob = rng.randbytes(31 * 1024 * 1024)
    path = OUT / "near_32mb_media_31mb.docx"
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/></Types>')
        z.writestr("word/media/embed.bin", blob, compress_type=zipfile.ZIP_STORED)
        z.writestr("word/document.xml", doc.encode("utf-8"))
    print(f"{path.name}: {path.stat().st_size:,} bytes")
    del blob


def make_over_32mb():
    path = OUT / "reject_over_32mb.docx"
    blob = rng.randbytes(33 * 1024 * 1024)
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", "<Types/>")
        z.writestr("word/media/blob.bin", blob, compress_type=zipfile.ZIP_STORED)
        z.writestr("word/document.xml", "<w:document><w:body><w:p><w:r><w:t>Hi</w:t></w:r></w:p></w:body></w:document>")
    print(f"{path.name}: {path.stat().st_size:,} bytes (expect immediate size rejection)")
    del blob


def make_over_segments_and_chars():
    # NIST SP 800-53 scale (~30,000 units): previously rejected at 20,000, now accepted
    paras = [f"<w:p><w:r><w:t>Row {i:05d} short text value</w:t></w:r></w:p>" for i in range(30_000)]
    doc = (
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        f"<w:body>{''.join(paras)}</w:body></w:document>"
    )
    write_zip(OUT / "nist_scale_30000_units.docx", [
        ("[Content_Types].xml", "<Types/>"),
        ("word/document.xml", doc),
    ])
    # >100,000 units (100,050 short paragraphs) — still rejected at the segment cap
    big_paras = [f"<w:p><w:r><w:t>Row {i:06d} short</w:t></w:r></w:p>" for i in range(100_050)]
    big_doc = (
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        f"<w:body>{''.join(big_paras)}</w:body></w:document>"
    )
    write_zip(OUT / "reject_over_100k_units.docx", [
        ("[Content_Types].xml", "<Types/>"),
        ("word/document.xml", big_doc),
    ])
    # >8M characters in plain text (~8.2M chars, ~2,300 segments < 100,000)
    txt = ("\n\n".join(sentence(90) for _ in range(12_000)))[:8_200_000]
    (OUT / "reject_over_8m_chars.txt").write_text(txt, encoding="utf-8")
    print(f"reject_over_8m_chars.txt: {(OUT / 'reject_over_8m_chars.txt').stat().st_size:,} bytes, chars={len(txt):,}")


def make_near_20k_pdf():
    # ~1,000 pages x 20 lines = 20,000... use 19,800 lines on 990 pages so both unit and char limits pass.
    # Each line ~85 chars => ~1.68M chars. Plain uncompressed PDF streams so xref is trivial.
    objs = []
    page_ids = []
    content_ids = []
    n_pages = 990
    lines_per_page = 20
    # 1 catalog, 2 pages root, 3 font
    for p in range(n_pages):
        pid = len(objs) + 4
        cid = len(objs) + 5
        page_ids.append(pid)
        content_ids.append(cid)
        ops = ["BT /F1 10 Tf"]
        for j in range(lines_per_page):
            line = f"P{p:04d}L{j:02d} " + sentence(10)
            line = line.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")
            ops.append(f"1 0 0 1 36 {760 - j * 34} Tm ({line}) Tj")
        ops.append("ET")
        stream = "\n".join(ops).encode("latin-1")
        objs.append(f"{pid} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {cid} 0 R >>\nendobj\n".encode("latin-1"))
        objs.append(f"{cid} 0 obj\n<< /Length {len(stream)} >>\nstream\n".encode("latin-1") + stream + b"\nendstream\nendobj\n")

    header = b"%PDF-1.4\n"
    buf = bytearray(header)
    all_objs = [
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        f"2 0 obj\n<< /Type /Pages /Kids [{' '.join(f'{pid} 0 R' for pid in page_ids)}] /Count {n_pages} >>\nendobj\n".encode("latin-1"),
        b"3 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>\nendobj\n",
    ] + objs
    offsets = {}
    for obj in all_objs:
        num = int(obj.split(b" ", 1)[0])
        offsets[num] = len(buf)
        buf.extend(obj)
    xref_pos = len(buf)
    max_obj = max(offsets)
    buf.extend(f"xref\n0 {max_obj + 1}\n0000000000 65535 f \n".encode("latin-1"))
    for i in range(1, max_obj + 1):
        buf.extend(f"{offsets[i]:010d} 00000 n \n".encode("latin-1"))
    buf.extend(f"trailer\n<< /Size {max_obj + 1} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode("latin-1"))
    path = OUT / "near_20k_units_19800.pdf"
    path.write_bytes(buf)
    print(f"{path.name}: {path.stat().st_size:,} bytes, expected units={n_pages * lines_per_page}")


def make_near_32mb_scan_mixed_pdf():
    # Near-32MB mixed scan+text PDF: 2 text pages (80 lines each) + 5 scanned-like
    # image pages (1650x1300 RGB pseudo-random noise, FlateDecode level 0 so the
    # file is ~31 MB, just under the 32 MiB import limit). Random noise models a
    # high-resolution scan that does not compress; text pages keep real translatable
    # units so analyze/rebuild/reanalyze exercise the whole pipeline.
    lines_per_page = 80
    n_text_pages = 2
    img_w, img_h = 1650, 1300
    n_images = 5
    next_id = 4  # 1 catalog, 2 pages root, 3 font
    page_ids = []
    body_objs = []

    def add_page(resources: bytes, content: bytes):
        nonlocal next_id
        page_id = next_id
        content_id = next_id + 1
        next_id += 2
        page_ids.append(page_id)
        body_objs.append((
            page_id,
            f"{page_id} 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources {resources.decode('latin-1')} /Contents {content_id} 0 R >>\nendobj\n".encode("latin-1"),
        ))
        body_objs.append((
            content_id,
            f"{content_id} 0 obj\n<< /Length {len(content)} >>\nstream\n".encode("latin-1") + content + b"\nendstream\nendobj\n",
        ))

    for p in range(n_text_pages):
        ops = ["BT /F1 10 Tf"]
        for j in range(lines_per_page):
            line = f"ScanPage{p:02d}L{j:02d} " + sentence(10)
            line = line.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")
            ops.append(f"1 0 0 1 36 {760 - j * 9} Tm ({line}) Tj")
        ops.append("ET")
        add_page(b"<< /Font << /F1 3 0 R >> >>", "\n".join(ops).encode("latin-1"))

    for _ in range(n_images):
        img_id = next_id
        next_id += 1
        pixels = rng.randbytes(img_w * img_h * 3)
        stream = zlib.compress(pixels, 0)
        del pixels
        body_objs.append((
            img_id,
            (
                f"{img_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {img_w} /Height {img_h} "
                f"/ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {len(stream)} >>\nstream\n"
            ).encode("latin-1") + stream + b"\nendstream\nendobj\n",
        ))
        draw = b"q 612 0 0 792 0 0 cm /Im1 Do Q"
        add_page(f"<< /XObject << /Im1 {img_id} 0 R >> >>".encode("latin-1"), draw)

    all_objs = [
        (1, b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n"),
        (2, f"2 0 obj\n<< /Type /Pages /Kids [{' '.join(f'{pid} 0 R' for pid in page_ids)}] /Count {len(page_ids)} >>\nendobj\n".encode("latin-1")),
        (3, b"3 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>\nendobj\n"),
    ] + body_objs

    buf = bytearray(b"%PDF-1.4\n")
    offsets = {}
    for obj_id, data in all_objs:
        offsets[obj_id] = len(buf)
        buf.extend(data)
    xref_pos = len(buf)
    max_obj = max(offsets)
    buf.extend(f"xref\n0 {max_obj + 1}\n0000000000 65535 f \n".encode("latin-1"))
    for i in range(1, max_obj + 1):
        buf.extend(f"{offsets[i]:010d} 00000 n \n".encode("latin-1"))
    buf.extend(f"trailer\n<< /Size {max_obj + 1} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n".encode("latin-1"))
    assert len(buf) < 32 * 1024 * 1024, f"sample must stay under 32 MiB, got {len(buf)}"
    path = OUT / "near_32mb_scan_mixed.pdf"
    path.write_bytes(buf)
    print(f"{path.name}: {path.stat().st_size:,} bytes, expected units={n_text_pages * lines_per_page}")


def make_30mb_txt():
    # Plain TXT cannot have uncompressed media, so ~30 MB of text necessarily hits 2M char limit first.
    # Verify that boundary explicitly: 30 MB text file -> hits 2M char limit cleanly.
    line = (sentence(100) + "\n\n").encode("utf-8")
    buf = bytearray()
    while len(buf) < 30 * 1024 * 1024:
        buf.extend(line)
    path = OUT / "text_30mb_over_char_limit.txt"
    path.write_bytes(buf[:30 * 1024 * 1024])
    print(f"{path.name}: {path.stat().st_size:,} bytes (expect 2M char limit rejection)")


if __name__ == "__main__":
    make_docx_near_segments()
    make_docx_near_32mb()
    make_over_32mb()
    make_over_segments_and_chars()
    make_near_20k_pdf()
    make_30mb_txt()
    make_near_32mb_scan_mixed_pdf()
    # Ensure >8M chars sample exceeds 8,200,000 characters regardless of word choice
    txt = (OUT / "reject_over_8m_chars.txt").read_text(encoding="utf-8")
    if len(txt) <= 8_200_000:
        extra = "\n\n" + "\n\n".join("Row " + sentence(80) for _ in range(500))
        while len(txt) <= 8_200_000:
            txt += extra
        (OUT / "reject_over_8m_chars.txt").write_text(txt, encoding="utf-8")
        print(f"reject_over_8m_chars.txt adjusted to {len(txt):,} chars")
    (OUT / "PERMISSION.txt").write_text(
        "All files in perf-corpus/ are synthetically generated by tools/perf-corpus/generate_perf_corpus.py "
        "(standard library random words and pseudo-random byte blobs) solely for local performance/boundary measurements. "
        "No personal documents, licenses or sensitive content are included. Do not commit.\n",
        encoding="utf-8",
    )
