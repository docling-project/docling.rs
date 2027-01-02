//! METS / Google Books backend — a port of docling's `MetsGbsDocumentBackend`.
//!
//! The source is a `.tar.gz` scan package: for each page an hOCR `.html` (word
//! cells with pixel bounding boxes) and a `.tif` page image. Unlike a PDF the
//! text layer is already known (the OCR was done upstream), so we build the
//! per-page cells from the hOCR and run the shared layout + assembly pipeline —
//! no OCR stage. Pages are ordered by their numeric basename.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::OnceLock;

use flate2::read::GzDecoder;
use regex::Regex;
use tar::Archive;

use docling_core::DoclingDocument;

use crate::pdfium_backend::{PdfPage, TextCell};
use crate::PdfError;

pub fn convert_mets_gbs(bytes: &[u8], name: &str) -> Result<DoclingDocument, PdfError> {
    convert_mets_gbs_with_options(
        bytes,
        name,
        false,
        false,
        false,
        crate::EnrichmentOptions::default(),
    )
}

/// Like [`convert_mets_gbs`], but optionally skips loading/running TableFormer
/// (see [`crate::Pipeline::no_table_former`]) and/or layout+OCR+TableFormer
/// entirely (see [`crate::Pipeline::no_ocr`]), and/or enables the enrichment
/// passes (see [`crate::Pipeline::enrichments`]).
pub fn convert_mets_gbs_with_options(
    bytes: &[u8],
    name: &str,
    no_table_former: bool,
    no_ocr: bool,
    no_text_panels: bool,
    enrich: crate::EnrichmentOptions,
) -> Result<DoclingDocument, PdfError> {
    let mut pipeline = crate::Pipeline::new()?
        .no_table_former(no_table_former)
        .no_text_panels(no_text_panels)
        .no_ocr(no_ocr)
        .enrichments(enrich);
    convert_mets_gbs_with_pipeline(bytes, name, &mut pipeline)
}

/// Like [`convert_mets_gbs_with_options`], but driving a caller-configured
/// [`crate::Pipeline`] — the growth path for pipeline options (#244's
/// `skip_ocr` and whatever comes next) without another signature change.
pub fn convert_mets_gbs_with_pipeline(
    bytes: &[u8],
    name: &str,
    pipeline: &mut crate::Pipeline,
) -> Result<DoclingDocument, PdfError> {
    let (pages, skipped) = mets_pages(bytes)?;
    let mut doc = pipeline.process_numbered_pages(pages, name)?;
    // docling's `PARTIAL_SUCCESS` with `Page N failed to parse.` (#1147).
    doc.notices.extend(
        skipped
            .into_iter()
            .map(|(page_no, why)| docling_core::Notice::page_skipped(page_no, why)),
    );
    Ok(doc)
}

/// Parse a METS-GBS archive (tar.gz of per-page hOCR + TIFF) into pipeline
/// pages, numbered in page order, and the pages left out with the reason
/// (docling#5484, #1147): one whose image does not decode, or whose image
/// or hOCR page size is over the image cap — `DOCLING_RS_MAX_IMAGE_PIXELS`
/// per side, where docling caps `max_image_pixels` (89.5 MP) in total.
/// The hOCR size was never checked: a page declaring 20000 × 20000 was
/// converted with geometry its image contradicts. One bad page used to fail
/// the whole archive; the others now convert.
type MetsPages = (Vec<(usize, PdfPage)>, Vec<(usize, String)>);

/// docling#5606: the most one pax / GNU long-name header's payload may hold
/// (1 MiB), and all of them in one archive (16 MiB).
const MAX_TAR_EXTENSION_BYTES: u64 = 1 << 20;
const MAX_TAR_EXTENSION_TOTAL: u64 = 16 << 20;

/// What a METS package may make the reader hold: regular members, bytes
/// per member, bytes in all — the ZIP-input knobs' defaults and variables
/// (`DOCLING_RS_ZIP_MAX_ENTRIES` 10 000, `_MAX_ENTRY_MB` 256, `_MAX_TOTAL_MB`
/// 1024), checked on each member's declared size before it is read.
struct TarLimits {
    max_members: usize,
    max_member_bytes: u64,
    max_total_bytes: u64,
}

impl TarLimits {
    fn from_env() -> Self {
        let mb = |var: &str, default: u64| {
            docling_core::env::parse::<u64>(var)
                .unwrap_or(default)
                .saturating_mul(1 << 20)
        };
        Self {
            max_members: docling_core::env::parse("DOCLING_RS_ZIP_MAX_ENTRIES").unwrap_or(10_000),
            max_member_bytes: mb("DOCLING_RS_ZIP_MAX_ENTRY_MB", 256),
            max_total_bytes: mb("DOCLING_RS_ZIP_MAX_TOTAL_MB", 1024),
        }
    }
}

/// The `path` record of a pax extended header (`<len> path=<value>\n`).
fn pax_path(payload: &[u8]) -> Option<String> {
    let mut rest = payload;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ')?;
        let len: usize = std::str::from_utf8(&rest[..space]).ok()?.parse().ok()?;
        let record = rest.get(space + 1..len)?;
        if let Some(value) = record.strip_prefix(b"path=") {
            let value = value.strip_suffix(b"\n").unwrap_or(value);
            return Some(String::from_utf8_lossy(value).into_owned());
        }
        rest = &rest[len..];
    }
    None
}

fn mets_pages(bytes: &[u8]) -> Result<MetsPages, PdfError> {
    let mut html: BTreeMap<String, String> = BTreeMap::new();
    let mut tiff: BTreeMap<String, Vec<u8>> = BTreeMap::new();

    let tar_err = |e: std::io::Error| PdfError::Document(format!("mets tar: {e}"));
    let limits = TarLimits::from_env();
    let mut archive = Archive::new(GzDecoder::new(bytes));
    // Raw entries: the extension headers (GNU long names, pax records) come
    // through as entries of their own, so their payloads are read here under
    // a cap (docling#5606) — the tar crate reads them whole into memory.
    let entries = archive.entries().map_err(tar_err)?.raw(true);
    let mut long_name: Option<String> = None;
    let mut extension_bytes = 0u64;
    let mut members = 0usize;
    let mut total = 0u64;
    for entry in entries {
        let mut entry = entry.map_err(tar_err)?;
        let kind = entry.header().entry_type();
        let size = entry.header().size().map_err(tar_err)?;
        if kind.is_gnu_sparse() {
            return Err(PdfError::Document(
                "mets tar: GNU sparse members are not supported".into(),
            ));
        }
        if kind.is_gnu_longname()
            || kind.is_gnu_longlink()
            || kind.is_pax_local_extensions()
            || kind.is_pax_global_extensions()
        {
            extension_bytes = extension_bytes.saturating_add(size);
            if size > MAX_TAR_EXTENSION_BYTES || extension_bytes > MAX_TAR_EXTENSION_TOTAL {
                return Err(PdfError::Document(format!(
                    "mets tar: extension headers over {MAX_TAR_EXTENSION_BYTES} bytes each \
                     or {MAX_TAR_EXTENSION_TOTAL} in all"
                )));
            }
            let mut payload = Vec::with_capacity(size as usize);
            (&mut entry)
                .take(MAX_TAR_EXTENSION_BYTES)
                .read_to_end(&mut payload)
                .map_err(tar_err)?;
            if kind.is_gnu_longname() {
                let end = payload
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(payload.len());
                long_name = Some(String::from_utf8_lossy(&payload[..end]).into_owned());
            } else if kind.is_pax_local_extensions() {
                if let Some(path) = pax_path(&payload) {
                    long_name = Some(path);
                }
            }
            continue;
        }
        let path = match long_name.take() {
            Some(name) => name,
            None => entry
                .path()
                .map_err(tar_err)?
                .to_string_lossy()
                .into_owned(),
        };
        if !kind.is_file() {
            continue;
        }
        members += 1;
        total = total.saturating_add(size);
        if members > limits.max_members
            || size > limits.max_member_bytes
            || total > limits.max_total_bytes
        {
            return Err(PdfError::Document(format!(
                "mets tar: over the archive limits ({} members, {} bytes each, {} bytes in all; \
                 DOCLING_RS_ZIP_MAX_ENTRIES / _MAX_ENTRY_MB / _MAX_TOTAL_MB)",
                limits.max_members, limits.max_member_bytes, limits.max_total_bytes
            )));
        }
        let base = path.rsplit('/').next().unwrap_or(&path);
        if let Some(stem) = base
            .strip_suffix(".html")
            .or_else(|| base.strip_suffix(".hocr"))
        {
            let mut s = String::new();
            if entry.read_to_string(&mut s).is_ok() {
                html.insert(stem.to_string(), s);
            }
        } else if let Some(stem) = base
            .strip_suffix(".tif")
            .or_else(|| base.strip_suffix(".tiff"))
        {
            let mut v = Vec::new();
            if entry.read_to_end(&mut v).is_ok() {
                tiff.insert(stem.to_string(), v);
            }
        }
    }

    // BTreeMap iterates stems in sorted (page) order.
    let mut pages = Vec::new();
    let mut skipped = Vec::new();
    let max_side = crate::max_image_side();
    let mut page_no = 0usize;
    for (stem, hocr) in &html {
        let Some(img_bytes) = tiff.get(stem) else {
            continue;
        };
        page_no += 1;
        let image = match crate::decode_image_limited(img_bytes) {
            Ok(image) => image,
            Err(e) => {
                let why = format!("image {stem} cannot be read: {e}");
                eprintln!("docling: mets-gbs: page {page_no}: {why}; skipped");
                skipped.push((page_no, why));
                continue;
            }
        };
        let (width, height, cells) = parse_hocr(hocr, &image);
        if width > max_side as f32 || height > max_side as f32 {
            let why = format!(
                "hOCR page of {width}x{height} pixels exceeds the limit of {max_side} \
                 pixels per side (DOCLING_RS_MAX_IMAGE_PIXELS)"
            );
            eprintln!("docling: mets-gbs: page {page_no}: {why}; skipped");
            skipped.push((page_no, why));
            continue;
        }
        pages.push((
            page_no,
            PdfPage {
                width,
                height,
                scale: 1.0,
                cells,
                code_cells: Vec::new(),
                checkboxes: Vec::new(),
                bitmaps: Vec::new(),
                shapes: Default::default(),
                line_styles: None,
                word_cells: Vec::new(),
                image,
                image_layout: None,
                links: Vec::new(),
                rotation: 0,
                keep_typography: false,
                ocr_read: false,
                #[cfg(feature = "ml")]
                dropped_layer: None,
                #[cfg(feature = "render")]
                embedded_images: Vec::new(),
                #[cfg(feature = "ml")]
                pending_image: None,
            },
        ));
    }
    if pages.is_empty() {
        return Err(PdfError::Document(match skipped.first() {
            Some((n, why)) => format!("mets: no page could be read (page {n}: {why})"),
            None => "mets: no hOCR/TIFF page pairs found in archive".into(),
        }));
    }
    Ok((pages, skipped))
}

/// Parse an hOCR page: the `ocr_page` bbox gives the page geometry (cells are in
/// those pixel coordinates, top-left origin) and each `ocrx_word` is a cell.
fn parse_hocr(hocr: &str, image: &image::RgbImage) -> (f32, f32, Vec<TextCell>) {
    static PAGE_RE: OnceLock<Regex> = OnceLock::new();
    static WORD_RE: OnceLock<Regex> = OnceLock::new();
    let page_re = PAGE_RE
        .get_or_init(|| Regex::new(r"ocr_page[^>]*?bbox\s+\d+\s+\d+\s+(\d+)\s+(\d+)").unwrap());
    let word_re = WORD_RE.get_or_init(|| {
        Regex::new(r"ocrx_word[^>]*?bbox\s+(\d+)\s+(\d+)\s+(\d+)\s+(\d+)[^>]*>([^<]*)</").unwrap()
    });

    let mut width = image.width() as f32;
    let mut height = image.height() as f32;
    if let Some(c) = page_re.captures(hocr) {
        width = c[1].parse().unwrap_or(width);
        height = c[2].parse().unwrap_or(height);
    }

    let mut cells = Vec::new();
    for c in word_re.captures_iter(hocr) {
        let text = unescape(&c[5]);
        if text.trim().is_empty() {
            continue;
        }
        cells.push(TextCell {
            text,
            l: c[1].parse().unwrap_or(0.0),
            t: c[2].parse().unwrap_or(0.0),
            r: c[3].parse().unwrap_or(0.0),
            b: c[4].parse().unwrap_or(0.0),
        });
    }
    (width, height, cells)
}

fn unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gzipped tar from raw 512-byte header blocks: `(name, type, payload)`.
    fn targz(members: &[(&str, u8, Vec<u8>)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, kind, data) in members {
            let mut h = tar::Header::new_gnu();
            h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            h.set_size(data.len() as u64);
            h.set_entry_type(tar::EntryType::new(*kind));
            h.set_mode(0o644);
            h.set_cksum();
            tar.extend_from_slice(h.as_bytes());
            tar.extend_from_slice(data);
            tar.resize(tar.len().div_ceil(512) * 512, 0);
        }
        tar.extend_from_slice(&[0u8; 1024]);
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &tar).unwrap();
        gz.finish().unwrap()
    }

    /// #1297 (docling#5606): a GNU long-name payload over 1 MiB and a GNU
    /// sparse member are refused; a long name within the cap names the
    /// member that follows it.
    #[test]
    fn tar_extension_headers_are_capped() {
        let big = targz(&[("././@LongLink", b'L', vec![b'a'; (1 << 20) + 1])]);
        let Err(err) = mets_pages(&big) else {
            panic!("accepted")
        };
        let err = err.to_string();
        assert!(err.contains("extension headers"), "{err}");
        // Refused, whether by the tar reader (an incomplete sparse map) or
        // by the explicit check.
        let sparse = targz(&[("p.tif", b'S', Vec::new())]);
        assert!(mets_pages(&sparse).is_err());
        let long = format!("{}/0001", "d".repeat(150));
        let ok = targz(&[
            ("././@LongLink", b'L', format!("{long}.html\0").into_bytes()),
            (
                "short.html",
                b'0',
                b"<div class='ocr_page' title='bbox 0 0 10 10'></div>".to_vec(),
            ),
            ("././@LongLink", b'L', format!("{long}.tif\0").into_bytes()),
            ("short.tif", b'0', b"not a tiff".to_vec()),
        ]);
        // The pages are named by the long names: `0001`, whose image is not
        // readable, so the package has no page.
        let Err(err) = mets_pages(&ok) else {
            panic!("accepted")
        };
        assert!(
            err.to_string().contains("image 0001 cannot be read"),
            "{err}"
        );
        assert_eq!(pax_path(b"19 path=a/b/c.html\n"), Some("a/b/c.html".into()));
    }

    #[test]
    fn parse_hocr_extracts_page_geometry_and_word_cells() {
        let hocr = "<div class='ocr_page' title='bbox 0 0 100 200;ppageno 1'>\
            <span class='ocrx_word' title='bbox 10 20 30 40;x_wconf 99'>Hello</span>\
            <span class='ocrx_word' title='bbox 35 20 60 40'>R&amp;D</span>\
            <span class='ocrx_word' title='bbox 1 1 2 2'>   </span></div>";
        let img = image::RgbImage::new(50, 50);
        let (w, h, cells) = parse_hocr(hocr, &img);
        // page geometry comes from ocr_page, not the (differently sized) image
        assert_eq!((w, h), (100.0, 200.0));
        // the whitespace-only word is dropped; entities are unescaped
        assert_eq!(cells.len(), 2);
        assert_eq!(cells[0].text, "Hello");
        assert_eq!(
            (cells[0].l, cells[0].t, cells[0].r, cells[0].b),
            (10.0, 20.0, 30.0, 40.0)
        );
        assert_eq!(cells[1].text, "R&D");
    }
}
