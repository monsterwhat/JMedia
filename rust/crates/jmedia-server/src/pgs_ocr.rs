//! HDMV PGS subtitle parser + Tesseract OCR (port of `Services/PgsSubtitleParser`,
//! `Services/PgsOcrService` and `Services/TesseractDiscoveryService`).
//!
//! Flow (matches Java): ffmpeg extracts the subtitle stream as `.sup` with original
//! timestamps, the pure-Rust parser decodes each display set into an ARGB bitmap,
//! every bitmap keeps the bright glyph fill (dropping the dark outline), is upscaled
//! 3x with a white border and OCR'd with `tesseract --psm 6 --oem 1`. Cues use the
//! PGS 90 kHz PTS clock; the result is cached in memory and persisted to
//! `pgs-subtitles/` (working-directory relative, like Java) so a restart does not
//! re-run OCR.
//!
//! Test seams:
//! - `JMEDIA_TESSERACT_PATH`: overrides Tesseract executable discovery (trusted as-is).
//! - `JMEDIA_FFMPEG_PATH`: overrides ffmpeg lookup for stream extraction.
//! - `JMEDIA_PGS_VTT_DIR`: overrides the `pgs-subtitles` cache directory.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{debug, error, warn};

const ALPHA_THRESHOLD: u32 = 64;
const LUMINANCE_THRESHOLD: u32 = 100;
const UPSCALE_FACTOR: usize = 3;
const OCR_BORDER: usize = 24;
const PTS_CLOCK: f64 = 90000.0;
/// Working-directory-relative cache folder for generated PGS VTT files.
const PGS_VTT_DIR: &str = "pgs-subtitles";
const OCR_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const FFMPEG_SUP_TIMEOUT: Duration = Duration::from_secs(60);
const TESSERACT_TIMEOUT: Duration = Duration::from_secs(30);

const ENV_TESSERACT_PATH: &str = "JMEDIA_TESSERACT_PATH";
const ENV_FFMPEG_PATH: &str = "JMEDIA_FFMPEG_PATH";
const ENV_PGS_VTT_DIR: &str = "JMEDIA_PGS_VTT_DIR";

// ---------------------------------------------------------------- PGS parser

/// PGS presentation clock rate (ticks per second).
pub const ODS_SEQ_FIRST: u8 = 0x80;
pub const ODS_SEQ_LAST: u8 = 0x40;
pub const ODS_SEQ_FIRST_AND_LAST: u8 = 0xC0;

const SEG_PDS: u8 = 0x14;
const SEG_ODS: u8 = 0x15;
const SEG_PCS: u8 = 0x16;
const SEG_END: u8 = 0x80;

/// One decoded subtitle bitmap (row-major ARGB pixels, `0xAARRGGBB`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgsImage {
    pub width: usize,
    pub height: usize,
    pub argb: Vec<u32>,
}

impl PgsImage {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            argb: vec![0; width.saturating_mul(height)],
        }
    }

    fn set_pixel(&mut self, x: usize, y: usize, argb: u32) {
        if x < self.width && y < self.height {
            self.argb[y * self.width + x] = argb;
        }
    }
}

/// One subtitle display set: start time plus decoded bitmap(s).
#[derive(Debug, Clone)]
pub struct PgsSubtitle {
    /// PTS of the display set, in 90 kHz ticks.
    pub start_ticks: u64,
    /// Start time in seconds.
    pub start_seconds: f64,
    /// Decoded subtitle bitmap(s); usually one per event.
    pub images: Vec<PgsImage>,
}

#[derive(Debug, Clone)]
struct OdsObject {
    width: usize,
    height: usize,
    data: Vec<u8>,
}

/// Parse a complete `.sup` stream into ordered subtitle events.
/// Empty display sets (no bitmap data, screen clears) are skipped.
pub fn parse_sup(data: &[u8]) -> Vec<PgsSubtitle> {
    let mut subtitles: Vec<PgsSubtitle> = Vec::new();
    let mut pos: usize = 0;
    let mut current_start_ticks: u64 = 0;
    let mut in_display_set = false;
    let mut palette: Option<[u32; 256]> = None;
    let mut ods: BTreeMap<u16, OdsObject> = BTreeMap::new();

    while pos + 13 <= data.len() {
        if data[pos] != b'P' || data[pos + 1] != b'G' {
            break; // not a PGS packet — stop (stream may be truncated)
        }
        let pts = read_uint32_be(data, pos + 2) as u64;
        let seg_type = data[pos + 10];
        let size = ((data[pos + 11] as usize) << 8) | data[pos + 12] as usize;
        let seg_start = pos + 13;
        let Some(seg_end) = seg_start.checked_add(size) else {
            break;
        };
        if seg_end > data.len() {
            break; // truncated segment
        }
        let payload = &data[seg_start..seg_end];
        match seg_type {
            SEG_PCS => {
                // A new composition starts a new display set.
                in_display_set = true;
                current_start_ticks = pts;
                palette = None;
                ods.clear();
            }
            SEG_PDS => {
                palette = Some(parse_palette(data, seg_start, size));
            }
            SEG_ODS => {
                if in_display_set {
                    accumulate_ods(payload, &mut ods);
                }
            }
            SEG_END if in_display_set => {
                if let Some(image) = render_objects(&ods, palette.as_ref()) {
                    subtitles.push(PgsSubtitle {
                        start_ticks: current_start_ticks,
                        start_seconds: current_start_ticks as f64 / PTS_CLOCK,
                        images: vec![image],
                    });
                }
                in_display_set = false;
            }
            _ => {
                // Unknown segment type — ignore.
            }
        }
        pos = seg_end;
    }
    subtitles
}

fn read_uint32_be(data: &[u8], off: usize) -> u32 {
    ((data[off] as u32) << 24)
        | ((data[off + 1] as u32) << 16)
        | ((data[off + 2] as u32) << 8)
        | data[off + 3] as u32
}

/// Decode one ODS segment into the accumulation state. A subtitle bitmap may span
/// multiple ODS segments (first / continuation / last); bytes are buffered per
/// object id until the display set ends.
fn accumulate_ods(payload: &[u8], ods: &mut BTreeMap<u16, OdsObject>) {
    let size = payload.len();
    if size < 4 {
        return;
    }
    let object_id = ((payload[0] as u16) << 8) | payload[1] as u16;
    let sequence_type = payload[3];

    if sequence_type == ODS_SEQ_FIRST_AND_LAST || sequence_type == ODS_SEQ_FIRST {
        if size < 11 {
            return;
        }
        let width = ((payload[7] as usize) << 8) | payload[8] as usize;
        let height = ((payload[9] as usize) << 8) | payload[10] as usize;
        let image_bytes = payload[11..].to_vec();
        ods.insert(
            object_id,
            OdsObject {
                width,
                height,
                data: image_bytes,
            },
        );
    } else {
        // Last segment of a split image, or an intermediate continuation segment
        // without FIRST/LAST flags: data only, appended to the buffer.
        let tail = &payload[4..];
        match ods.get_mut(&object_id) {
            Some(existing) => existing.data.extend_from_slice(tail),
            None => {
                ods.insert(
                    object_id,
                    OdsObject {
                        width: 0,
                        height: 0,
                        data: tail.to_vec(),
                    },
                );
            }
        }
    }
}

/// Render all accumulated objects of a display set onto a single ARGB canvas.
/// Returns `None` when the display set contained no bitmap data (screen clear).
fn render_objects(
    ods: &BTreeMap<u16, OdsObject>,
    palette: Option<&[u32; 256]>,
) -> Option<PgsImage> {
    if ods.is_empty() {
        return None;
    }
    let first_meta = ods.values().next()?;
    let width = first_meta.width;
    let height = first_meta.height;
    if width == 0 || height == 0 || width > 4096 || height > 4096 {
        return None;
    }
    let mut canvas = PgsImage::new(width, height);
    for object in ods.values() {
        if object.width == 0 || object.height == 0 {
            continue;
        }
        decode_rle(
            &object.data,
            object.width,
            object.height,
            palette,
            &mut canvas,
            0,
            0,
        );
    }
    Some(canvas)
}

/// Decode PGS RLE image data into `canvas` at `(dest_x, dest_y)`.
///
/// RLE encoding (per Blu-ray spec):
/// - byte with high bit clear: literal palette index pixel
/// - `0x00 next < 0x40`: transparent run of length `next`
/// - `0x00 next < 0x80`: transparent run, length `((next-0x40)<<8) | third`
/// - `0x00 next < 0xC0`: colored run, length `next-0x80`, color `third`
/// - `0x00 next >= 0xC0`: colored run, length `((next-0xC0)<<8) | third`, color `fourth`
pub fn decode_rle(
    rle: &[u8],
    width: usize,
    height: usize,
    palette: Option<&[u32; 256]>,
    canvas: &mut PgsImage,
    dest_x: usize,
    dest_y: usize,
) {
    if width == 0 || height == 0 {
        return;
    }
    let mut x: usize = 0;
    let mut y: usize = 0;
    let mut i: usize = 0;
    while i < rle.len() && y < height {
        let (length, color) = decode_run(rle, i, palette);
        let consumed = consumed_bytes(rle, i);
        i = i.saturating_add(consumed);
        for _ in 0..length {
            if y >= height {
                break;
            }
            let px = dest_x + x;
            let py = dest_y + y;
            canvas.set_pixel(px, py, color);
            x += 1;
            if x >= width {
                x = 0;
                y += 1;
            }
        }
    }
}

fn decode_run(rle: &[u8], i: usize, palette: Option<&[u32; 256]>) -> (usize, u32) {
    let Some(&first) = rle.get(i) else {
        return (0, 0);
    };
    if first != 0 {
        return (1, palette_index_to_argb(palette, first));
    }
    let Some(&second) = rle.get(i + 1) else {
        return (0, 0);
    };
    if second < 0x40 {
        (second as usize, palette_index_to_argb(palette, 0))
    } else if second < 0x80 {
        let third = rle.get(i + 2).copied().unwrap_or(0);
        let length = (((second - 0x40) as usize) << 8) + third as usize;
        (length, palette_index_to_argb(palette, 0))
    } else if second < 0xC0 {
        let third = rle.get(i + 2).copied().unwrap_or(0);
        let length = (second - 0x80) as usize;
        (length, palette_index_to_argb(palette, third))
    } else {
        let third = rle.get(i + 2).copied().unwrap_or(0);
        let fourth = rle.get(i + 3).copied().unwrap_or(0);
        let length = (((second - 0xC0) as usize) << 8) + third as usize;
        (length, palette_index_to_argb(palette, fourth))
    }
}

fn consumed_bytes(rle: &[u8], i: usize) -> usize {
    let Some(&first) = rle.get(i) else {
        return 1;
    };
    if first != 0 {
        return 1;
    }
    let second = rle.get(i + 1).copied().unwrap_or(0);
    if second < 0x40 {
        2
    } else if second < 0xC0 {
        3
    } else {
        4
    }
}

fn palette_index_to_argb(palette: Option<&[u32; 256]>, index: u8) -> u32 {
    match palette {
        Some(p) => p[index as usize],
        // No palette info: render as opaque white so OCR still sees the glyph.
        None => 0xFFFF_FFFF,
    }
}

/// Parse a PDS segment into a 256-entry ARGB palette.
/// Entry layout (5 bytes): index, Y, Cr, Cb, alpha.
fn parse_palette(data: &[u8], off: usize, size: usize) -> [u32; 256] {
    let mut palette = [0u32; 256];
    let entries = size.saturating_sub(2) / 5;
    for e in 0..entries {
        let p = off + 2 + e * 5;
        if p + 5 > off + size || p + 5 > data.len() {
            break;
        }
        let index = data[p] as usize;
        let y = data[p + 1];
        let cr = data[p + 2];
        let cb = data[p + 3];
        let alpha = data[p + 4];
        palette[index] = ycrcb_to_argb(y, cr, cb, alpha);
    }
    palette
}

/// Convert YCrCb (as stored in PGS palettes) to ARGB, BT.601 full-range.
/// Matches Java `Math.round` (`floor(x + 0.5)`).
pub fn ycrcb_to_argb(y: u8, cr: u8, cb: u8, alpha: u8) -> u32 {
    let yf = y as f64;
    let crf = cr as f64 - 128.0;
    let cbf = cb as f64 - 128.0;
    let r = java_round(yf + 1.402 * crf).clamp(0, 255) as u32;
    let g = java_round(yf - 0.344136 * cbf - 0.714136 * crf).clamp(0, 255) as u32;
    let b = java_round(yf + 1.772 * cbf).clamp(0, 255) as u32;
    ((alpha as u32) << 24) | (r << 16) | (g << 8) | b
}

fn java_round(v: f64) -> i32 {
    (v + 0.5).floor() as i32
}

// ---------------------------------------------------------------- OCR raster / PNG

fn binarize_luma(src: &PgsImage, bright: bool) -> Vec<u8> {
    let mut gray = vec![255u8; src.width.saturating_mul(src.height)];
    for (idx, &argb) in src.argb.iter().enumerate() {
        let a = (argb >> 24) & 0xFF;
        let r = (argb >> 16) & 0xFF;
        let g = (argb >> 8) & 0xFF;
        let b = argb & 0xFF;
        let lum = (299 * r + 587 * g + 114 * b) / 1000;
        let opaque = a >= ALPHA_THRESHOLD;
        let text = opaque
            && if bright {
                lum >= LUMINANCE_THRESHOLD
            } else {
                lum < LUMINANCE_THRESHOLD
            };
        if let Some(slot) = gray.get_mut(idx) {
            *slot = if text { 0 } else { 255 };
        }
    }
    gray
}

/// Catmull-Rom cubic kernel (a = -0.5), matching AWT's bicubic interpolation
/// shape closely enough for OCR scaling.
fn cubic_weight(x: f64) -> f64 {
    let x = x.abs();
    if x <= 1.0 {
        1.5 * x * x * x - 2.5 * x * x + 1.0
    } else if x < 2.0 {
        -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0
    } else {
        0.0
    }
}

fn cubic_sample(gray: &[u8], width: usize, height: usize, sx: f64, sy: f64) -> u8 {
    let ix = sx.floor() as isize;
    let iy = sy.floor() as isize;
    let fx = sx - ix as f64;
    let fy = sy - iy as f64;
    let mut total = 0.0f64;
    for j in -1..=2isize {
        let wy = cubic_weight(fy - j as f64);
        if wy == 0.0 {
            continue;
        }
        let py = (iy + j).clamp(0, height as isize - 1) as usize;
        for i in -1..=2isize {
            let wx = cubic_weight(fx - i as f64);
            if wx == 0.0 {
                continue;
            }
            let px = (ix + i).clamp(0, width as isize - 1) as usize;
            total += gray[py * width + px] as f64 * wx * wy;
        }
    }
    (total + 0.5).clamp(0.0, 255.0) as u8
}

/// Binarize dark text on white, upscale 3x with bicubic sampling (matching
/// Java Graphics2D `VALUE_INTERPOLATION_BICUBIC`) and add the white margin
/// Tesseract reads better with.
fn upscale_with_border(
    gray: &[u8],
    width: usize,
    height: usize,
) -> Option<(usize, usize, Vec<u8>)> {
    if width == 0 || height == 0 || gray.len() < width * height {
        return None;
    }
    let scaled_w = width * UPSCALE_FACTOR;
    let scaled_h = height * UPSCALE_FACTOR;
    let up_w = scaled_w + 2 * OCR_BORDER;
    let up_h = scaled_h + 2 * OCR_BORDER;
    let mut rgb = vec![255u8; up_w * up_h * 3];
    for dy in 0..scaled_h {
        let sy = (dy as f64 + 0.5) / UPSCALE_FACTOR as f64 - 0.5;
        for dx in 0..scaled_w {
            let sx = (dx as f64 + 0.5) / UPSCALE_FACTOR as f64 - 0.5;
            let value = cubic_sample(gray, width, height, sx, sy);
            let px = OCR_BORDER + dx;
            let py = OCR_BORDER + dy;
            let off = (py * up_w + px) * 3;
            rgb[off] = value;
            rgb[off + 1] = value;
            rgb[off + 2] = value;
        }
    }
    Some((up_w, up_h, rgb))
}

fn crc32_table() -> &'static [u32; 256] {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        table
    })
}

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    let table = crc32_table();
    for &b in data {
        let idx = ((crc ^ b as u32) & 0xFF) as usize;
        crc = table[idx] ^ (crc >> 8);
    }
    crc
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32_update(crc32_update(0xFFFF_FFFF, kind), data) ^ 0xFFFF_FFFF;
    out.extend_from_slice(&crc.to_be_bytes());
}

const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// Minimal RGB8 PNG encoder (the server crate has no image encoder dependency).
fn encode_png_rgb(width: usize, height: usize, rgb: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || rgb.len() != width.saturating_mul(height).saturating_mul(3) {
        return Err("invalid OCR raster dimensions".to_string());
    }
    let row_bytes = width * 3;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height);
    for y in 0..height {
        raw.push(0); // filter type: None
        let start = y * row_bytes;
        raw.extend_from_slice(&rgb[start..start + row_bytes]);
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&raw)
        .map_err(|e| format!("PNG compression failed: {e}"))?;
    let compressed = encoder
        .finish()
        .map_err(|e| format!("PNG compression failed: {e}"))?;

    let mut out = Vec::new();
    out.extend_from_slice(&PNG_SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(height as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB, deflate, adaptive filters, no interlace
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    write_png_chunk(&mut out, b"IDAT", &compressed);
    write_png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Render one binarization variant of a PGS bitmap as PNG bytes.
fn render_ocr_png(src: &PgsImage, bright: bool) -> Result<Vec<u8>, String> {
    let gray = binarize_luma(src, bright);
    let Some((width, height, rgb)) = upscale_with_border(&gray, src.width, src.height) else {
        return Err("PGS subtitle image has zero dimensions".to_string());
    };
    encode_png_rgb(width, height, &rgb)
}

// ---------------------------------------------------------------- Tesseract TSV

#[derive(Debug, Clone, Default, PartialEq)]
struct OcrResult {
    text: String,
    confidence: f64,
}

/// Parse `tesseract ... tsv` stdout exactly like Java `runTesseract`: skip the
/// header row, keep level-5 word rows, join words of the same block/par/line with
/// spaces and lines with newlines, average non-negative confidences.
fn parse_tesseract_tsv(stdout: &str) -> OcrResult {
    let mut text = String::new();
    let mut conf_sum = 0.0f64;
    let mut word_count: usize = 0;
    let mut last_block: Option<i32> = None;
    let mut last_par: Option<i32> = None;
    let mut last_line: Option<i32> = None;

    let mut lines = stdout.lines();
    let _header = lines.next();
    for line in lines {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 12 {
            continue;
        }
        if cols[0] != "5" {
            continue;
        }
        let word = cols[11].trim();
        if word.is_empty() {
            continue;
        }
        let parsed = (
            cols[2].parse::<i32>(),
            cols[3].parse::<i32>(),
            cols[4].parse::<i32>(),
        );
        let (block, par, ln) = match parsed {
            (Ok(b), Ok(p), Ok(l)) => (b, p, l),
            _ => {
                debug!(
                    "Skipping malformed Tesseract TSV row for track OCR: {}",
                    line
                );
                continue;
            }
        };
        if Some(block) != last_block || Some(par) != last_par || Some(ln) != last_line {
            if !text.is_empty() {
                text.push('\n');
            }
            last_block = Some(block);
            last_par = Some(par);
            last_line = Some(ln);
        } else if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(word);

        let conf = match cols[10].parse::<f64>() {
            Ok(c) => c,
            Err(_) => {
                debug!(
                    "Unparseable Tesseract confidence '{}' for word '{}'",
                    cols[10], word
                );
                0.0
            }
        };
        if conf >= 0.0 {
            conf_sum += conf;
            word_count += 1;
        }
    }
    let result = text.trim().to_string();
    let confidence = if word_count > 0 {
        conf_sum / word_count as f64
    } else {
        0.0
    };
    OcrResult {
        text: result,
        confidence,
    }
}

async fn run_tesseract(
    tesseract: &str,
    png: &Path,
    tessdata_dir: Option<&str>,
) -> Result<OcrResult, String> {
    let mut cmd = Command::new(tesseract);
    cmd.arg(png)
        .arg("stdout")
        .arg("--psm")
        .arg("6")
        .arg("--oem")
        .arg("1")
        .arg("-l")
        .arg("eng")
        .arg("-c")
        .arg("preserve_interword_spaces=1");
    if let Some(dir) = tessdata_dir {
        cmd.arg("--tessdata-dir").arg(dir);
    }
    cmd.arg("tsv");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = match tokio::time::timeout(TESSERACT_TIMEOUT, cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(format!("Tesseract failed to start: {e}")),
        Err(_) => return Err("Tesseract timed out".to_string()),
    };
    let err = String::from_utf8_lossy(&output.stderr)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if !output.status.success() {
        warn!(
            "Tesseract failed (exit {:?}): {}",
            output.status.code(),
            err
        );
        return Ok(OcrResult::default());
    }
    if !err.is_empty() {
        debug!("Tesseract stderr: {}", err);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let result = parse_tesseract_tsv(&stdout);
    debug!(
        "PGS OCR variant read {} chars (mean confidence {:.1})",
        result.text.len(),
        result.confidence
    );
    Ok(result)
}

async fn ocr_variant(
    tesseract: &str,
    src: &PgsImage,
    bright: bool,
    work_dir: &Path,
    tessdata_dir: Option<&str>,
    img_idx: usize,
    nonce: &str,
) -> Result<OcrResult, String> {
    let png_bytes = render_ocr_png(src, bright)?;
    let suffix = if bright { "b" } else { "d" };
    let png_path = work_dir.join(format!("img_{nonce}_{img_idx}_{suffix}.png"));
    if let Err(e) = tokio::fs::write(&png_path, &png_bytes).await {
        return Err(format!(
            "Failed to write PGS OCR image {}: {}",
            png_path.display(),
            e
        ));
    }
    let result = run_tesseract(tesseract, &png_path, tessdata_dir).await;
    if let Err(e) = tokio::fs::remove_file(&png_path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        debug!("Failed to delete PGS OCR png {}: {}", png_path.display(), e);
    }
    result
}

async fn ocr_images(
    images: &[PgsImage],
    work_dir: &Path,
    tesseract: &str,
    tessdata_dir: Option<&str>,
) -> Result<String, String> {
    let mut lines: Vec<String> = Vec::new();
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    for (img_idx, src) in images.iter().enumerate() {
        if src.width == 0 || src.height == 0 {
            continue;
        }
        let bright = ocr_variant(
            tesseract,
            src,
            true,
            work_dir,
            tessdata_dir,
            img_idx,
            &nonce,
        )
        .await?;
        let mut chosen = bright;
        // Bright-on-dark dialogue is the norm. Only fall back to the dark fill
        // when the bright pass read nothing at all.
        if chosen.text.trim().is_empty() {
            let dark = ocr_variant(
                tesseract,
                src,
                false,
                work_dir,
                tessdata_dir,
                img_idx,
                &nonce,
            )
            .await?;
            if !dark.text.trim().is_empty() {
                chosen = dark;
            }
        }
        if !chosen.text.trim().is_empty() {
            lines.push(chosen.text);
        }
    }
    Ok(lines.join("\n"))
}

/// Character confusions the stylized Blu-ray fonts produce. Only standalone
/// tokens are rewritten so real text ("and/or", "N/A") is left alone.
pub fn fix_ocr_confusables(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    fn is_word_char(c: char) -> bool {
        c.is_alphabetic() || c.is_numeric()
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == '|' || c == '/' {
            let prev_ok = i == 0 || !is_word_char(chars[i - 1]);
            let next_ok = i + 1 >= chars.len() || !is_word_char(chars[i + 1]);
            if prev_ok && next_ok {
                out.push('I');
                i += 1;
                continue;
            }
        }
        if c == 'f' && i + 1 < chars.len() && chars[i + 1] == 'o' {
            let prev_ok = i == 0 || !is_word_char(chars[i - 1]);
            let next_ok = i + 2 >= chars.len() || !is_word_char(chars[i + 2]);
            if prev_ok && next_ok {
                out.push_str("To");
                i += 2;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Format seconds as `HH:MM:SS.mmm` using Java `Math.round(seconds * 1000)`.
pub fn format_timestamp(seconds: f64) -> String {
    let total_ms = (seconds * 1000.0 + 0.5).floor() as i64;
    let total_ms = total_ms.max(0);
    let h = total_ms / 3_600_000;
    let m = (total_ms % 3_600_000) / 60_000;
    let s = (total_ms % 60_000) / 1000;
    let ms = total_ms % 1000;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

/// Cue `(start, end)` for subtitle `index`: hold each cue until the next line
/// starts; the last cue lasts 3 s; non-increasing timestamps fall back to +1 s.
pub fn cue_bounds(subs: &[PgsSubtitle], index: usize) -> (f64, f64) {
    let start = subs.get(index).map(|s| s.start_seconds).unwrap_or(0.0);
    let mut end = if index + 1 < subs.len() {
        subs[index + 1].start_seconds
    } else {
        start + 3.0
    };
    if end <= start {
        end = start + 1.0;
    }
    (start, end)
}

async fn build_web_vtt(
    subs: &[PgsSubtitle],
    tesseract: &str,
    tessdata_dir: Option<&str>,
) -> Result<String, String> {
    let work_dir =
        std::env::temp_dir().join(format!("pgs_ocr_png_{}", uuid::Uuid::new_v4().simple()));
    if let Err(e) = tokio::fs::create_dir_all(&work_dir).await {
        return Err(format!("Failed to create PGS OCR work directory: {e}"));
    }
    let result: Result<String, String> = async {
        let mut vtt = String::from("WEBVTT\n\n");
        for (i, sub) in subs.iter().enumerate() {
            if sub.images.is_empty() {
                continue;
            }
            let text = ocr_images(&sub.images, &work_dir, tesseract, tessdata_dir).await?;
            if text.trim().is_empty() {
                continue;
            }
            // Hold each cue until the next line starts (mirrors Java; ending at the
            // PGS clear display set read worse with partial/fade display sets).
            let (start, end) = cue_bounds(subs, i);
            vtt.push_str(&format_timestamp(start));
            vtt.push_str(" --> ");
            vtt.push_str(&format_timestamp(end));
            vtt.push('\n');
            vtt.push_str(&fix_ocr_confusables(&text));
            vtt.push_str("\n\n");
        }
        Ok(vtt)
    }
    .await;
    if let Err(e) = tokio::fs::remove_dir_all(&work_dir).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        debug!(
            "Failed to delete temp PGS OCR directory {}: {}",
            work_dir.display(),
            e
        );
    }
    result
}

async fn tessdata_directory() -> Option<String> {
    let dir = Path::new("tessdata");
    match tokio::fs::metadata(dir.join("eng.traineddata")).await {
        Ok(meta) if meta.is_file() => match std::env::current_dir() {
            Ok(cwd) => Some(cwd.join(dir).to_string_lossy().to_string()),
            Err(e) => {
                debug!("Could not resolve the bundled tessdata directory: {}", e);
                None
            }
        },
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            debug!("Could not resolve the bundled tessdata directory: {}", e);
            None
        }
    }
}

// ---------------------------------------------------------------- discovery helpers

pub fn env_override(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
        Ok(_) => None,
        Err(std::env::VarError::NotPresent) => None,
        Err(e) => {
            debug!("Environment variable {} could not be read: {}", name, e);
            None
        }
    }
}

pub(crate) async fn probe_tool(path: &str, args: &[&str], timeout_secs: u64) -> bool {
    let mut cmd = Command::new(path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.status()).await {
        Ok(Ok(status)) => status.success(),
        Ok(Err(e)) => {
            debug!("Probe failed for {}: {}", path, e);
            false
        }
        Err(_) => {
            debug!("Probe timed out for: {}", path);
            false
        }
    }
}

pub(crate) async fn resolve_via_path_tool(tool: &str) -> Option<String> {
    let (program, label) = if cfg!(windows) {
        ("where", "where.exe")
    } else {
        ("which", "which")
    };
    let mut cmd = Command::new(program);
    cmd.arg(tool)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let line = stdout.lines().next().unwrap_or("").trim().to_string();
            if line.is_empty() { None } else { Some(line) }
        }
        Ok(Ok(_)) => None,
        Ok(Err(e)) => {
            debug!("{} {} failed: {}", label, tool, e);
            None
        }
        Err(_) => {
            debug!("{} {} timed out, process destroyed", label, tool);
            None
        }
    }
}

fn ffmpeg_cache() -> &'static Mutex<Option<String>> {
    static CACHE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Resolve the FFmpeg executable (env override first, then PATH/where/which and
/// common install locations). Successful lookups are cached for the process.
pub async fn resolve_ffmpeg_executable() -> Option<String> {
    if let Some(path) = env_override(ENV_FFMPEG_PATH) {
        return Some(path);
    }
    let cache = ffmpeg_cache();
    let mut guard = cache.lock().await;
    if let Some(path) = guard.as_ref() {
        return Some(path.clone());
    }
    for candidate in ["ffmpeg", "ffmpeg.exe"] {
        if probe_tool(candidate, &["-version"], 10).await {
            *guard = Some(candidate.to_string());
            return Some(candidate.to_string());
        }
    }
    if let Some(resolved) = resolve_via_path_tool("ffmpeg").await
        && probe_tool(&resolved, &["-version"], 10).await
    {
        *guard = Some(resolved.clone());
        return Some(resolved);
    }
    const HARDCODED: &[&str] = &[
        "C:\\ProgramData\\chocolatey\\bin\\ffmpeg.exe",
        "C:\\ProgramData\\chocolatey\\lib\\ffmpeg\\tools\\ffmpeg.exe",
        "C:\\ffmpeg\\bin\\ffmpeg.exe",
        "C:\\Program Files\\FFmpeg\\bin\\ffmpeg.exe",
        "/usr/bin/ffmpeg",
        "/usr/local/bin/ffmpeg",
        "/opt/homebrew/bin/ffmpeg",
    ];
    for candidate in HARDCODED {
        if tokio::fs::metadata(candidate).await.is_ok()
            && probe_tool(candidate, &["-version"], 10).await
        {
            *guard = Some((*candidate).to_string());
            return Some((*candidate).to_string());
        }
    }
    None
}

/// `TesseractDiscoveryService`: PATH lookups, where/which, hardcoded install paths.
pub struct TesseractDiscoveryService {
    cached: Mutex<Option<String>>,
}

impl TesseractDiscoveryService {
    pub fn new() -> Self {
        Self {
            cached: Mutex::new(None),
        }
    }

    pub async fn find_tesseract_executable(&self) -> Option<String> {
        if let Some(path) = env_override(ENV_TESSERACT_PATH) {
            debug!(
                "Using Tesseract override from {}: {}",
                ENV_TESSERACT_PATH, path
            );
            return Some(path);
        }
        let mut guard = self.cached.lock().await;
        if let Some(path) = guard.as_ref() {
            return Some(path.clone());
        }
        for candidate in ["tesseract", "tesseract.exe"] {
            if probe_tool(candidate, &["--version"], 10).await {
                *guard = Some(candidate.to_string());
                return Some(candidate.to_string());
            }
        }
        if let Some(resolved) = resolve_via_path_tool("tesseract").await
            && probe_tool(&resolved, &["--version"], 10).await
        {
            *guard = Some(resolved.clone());
            return Some(resolved);
        }
        const HARDCODED: &[&str] = &[
            "C:\\Program Files\\Tesseract-OCR\\tesseract.exe",
            "C:\\Program Files (x86)\\Tesseract-OCR\\tesseract.exe",
            "C:\\ProgramData\\chocolatey\\bin\\tesseract.exe",
            "/usr/bin/tesseract",
            "/usr/local/bin/tesseract",
            "/opt/homebrew/bin/tesseract",
        ];
        for candidate in HARDCODED {
            if tokio::fs::metadata(candidate).await.is_ok()
                && probe_tool(candidate, &["--version"], 10).await
            {
                *guard = Some((*candidate).to_string());
                return Some((*candidate).to_string());
            }
        }
        warn!("Tesseract not found after all detection attempts");
        None
    }
}

impl Default for TesseractDiscoveryService {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------- PGS OCR service

/// Embedded PGS track description needed for OCR / cache key resolution.
#[derive(Debug, Clone)]
pub struct PgsTrackInput {
    pub id: Option<i64>,
    pub track_index: Option<i64>,
    /// Sidecar / explicit path (embedded tracks normally have none).
    pub full_path: Option<String>,
    /// Owning video's path (absolute or relative to the video library root).
    pub video_path: Option<String>,
    /// Configured video library root used to resolve relative paths.
    pub video_library_path: Option<String>,
}

/// `PgsOcrService.isPgsCodec` (also accepts Rust's normalized `pgs` codec name).
pub fn is_pgs_codec(codec: Option<&str>) -> bool {
    let Some(codec) = codec else {
        return false;
    };
    matches!(
        codec.trim().to_ascii_lowercase().as_str(),
        "hdmv_pgs_subtitle" | "pgssub" | "pgs"
    )
}

/// `PgsOcrService.isPgsCodec(track.codec) || "pgs".equals(track.format)`.
pub fn is_pgs_track_codec_or_format(codec: Option<&str>, format: Option<&str>) -> bool {
    is_pgs_codec(codec) || format.is_some_and(|f| f.trim().eq_ignore_ascii_case("pgs"))
}

/// Cache key (`PgsOcrService.cacheKey`), v5.
pub fn cache_key(
    track_id: Option<i64>,
    full_path: Option<&str>,
    track_index: Option<i64>,
) -> String {
    if let Some(id) = track_id {
        // v5: bright-fill binarization, 3x upscale, white margin, TSV confidence.
        return format!("track_{id}_v5");
    }
    let base = full_path.unwrap_or("unknown");
    format!(
        "{base}#{}_v5",
        track_index
            .map(|i| i.to_string())
            .unwrap_or_else(|| "null".to_string())
    )
}

/// Safe disk file name for a cache key (`key.replaceAll("[^a-zA-Z0-9._-]", "_") + ".vtt"`).
pub fn safe_cache_file_name(key: &str) -> String {
    let mut safe = String::with_capacity(key.len() + 4);
    for c in key.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            safe.push(c);
        } else {
            safe.push('_');
        }
    }
    safe.push_str(".vtt");
    safe
}

struct OcrService {
    mem_cache: Mutex<HashMap<String, String>>,
    key_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    tesseract: TesseractDiscoveryService,
}

fn ocr_service() -> &'static OcrService {
    static SERVICE: OnceLock<OcrService> = OnceLock::new();
    SERVICE.get_or_init(|| OcrService {
        mem_cache: Mutex::new(HashMap::new()),
        key_locks: Mutex::new(HashMap::new()),
        tesseract: TesseractDiscoveryService::new(),
    })
}

fn resolve_library_path(path: &str, library_path: Option<&str>) -> PathBuf {
    let raw = PathBuf::from(path);
    if raw.is_absolute() {
        return raw;
    }
    match library_path.filter(|l| !l.trim().is_empty()) {
        Some(lib) => PathBuf::from(lib).join(raw),
        None => raw,
    }
}

async fn pgs_vtt_dir() -> PathBuf {
    let dir = match env_override(ENV_PGS_VTT_DIR) {
        Some(custom) => PathBuf::from(custom),
        None => PathBuf::from(PGS_VTT_DIR),
    };
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        error!("Error creating PGS VTT directory: {}", e);
        return PathBuf::from(".");
    }
    dir
}

fn disk_file_for_key(dir: &Path, key: &str) -> PathBuf {
    dir.join(safe_cache_file_name(key))
}

async fn read_disk_cache(path: &Path) -> Option<String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(vtt) => Some(fix_ocr_confusables(&vtt)),
            Err(e) => {
                warn!(
                    "Failed to read cached PGS VTT {} - regenerating: {}",
                    path.display(),
                    e
                );
                None
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            warn!(
                "Failed to read cached PGS VTT {} - regenerating: {}",
                path.display(),
                e
            );
            None
        }
    }
}

async fn persist_to_disk(dir: &Path, key: &str, vtt: &str) {
    let target = disk_file_for_key(dir, key);
    let tmp_name = format!(
        "{}.tmp",
        target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| safe_cache_file_name(key))
    );
    let tmp = target.with_file_name(tmp_name);
    let write_result = async {
        tokio::fs::write(&tmp, vtt.as_bytes()).await?;
        tokio::fs::rename(&tmp, &target).await
    }
    .await;
    if let Err(e) = write_result {
        warn!("Failed to persist PGS VTT for {}: {}", key, e);
        if let Err(clean_err) = tokio::fs::remove_file(&tmp).await
            && clean_err.kind() != std::io::ErrorKind::NotFound
        {
            debug!(
                "Failed to delete temp PGS VTT file {}: {}",
                tmp.display(),
                clean_err
            );
        }
    }
}

async fn generate_web_vtt(
    track: &PgsTrackInput,
    ffmpeg_override: Option<&str>,
    service: &OcrService,
) -> Result<String, String> {
    let Some(tesseract) = service.tesseract.find_tesseract_executable().await else {
        return Err(
            "Tesseract OCR is not installed. Install it from Settings > Import Setup.".to_string(),
        );
    };
    let ffmpeg = match ffmpeg_override.filter(|f| !f.trim().is_empty()) {
        Some(f) => f.to_string(),
        None => resolve_ffmpeg_executable()
            .await
            .ok_or_else(|| "FFmpeg is not installed.".to_string())?,
    };
    let Some(track_index) = track.track_index else {
        return Err("PGS track is missing its stream index".to_string());
    };

    let file_path = match track.full_path.as_deref().filter(|p| !p.trim().is_empty()) {
        Some(full_path) => resolve_library_path(full_path, track.video_library_path.as_deref()),
        None => {
            let owner_path = track
                .video_path
                .as_deref()
                .filter(|p| !p.trim().is_empty())
                .ok_or_else(|| {
                    format!(
                        "PGS track {} has no fullPath and no owning video path",
                        track
                            .id
                            .map(|i| i.to_string())
                            .unwrap_or_else(|| "unknown".to_string())
                    )
                })?;
            resolve_library_path(owner_path, track.video_library_path.as_deref())
        }
    };

    let temp_sup =
        std::env::temp_dir().join(format!("pgs_ocr_{}.sup", uuid::Uuid::new_v4().simple()));
    let extraction: Result<Vec<u8>, String> = async {
        let mut cmd = Command::new(&ffmpeg);
        cmd.arg("-v")
            .arg("quiet")
            .arg("-y")
            .arg("-i")
            .arg(&file_path)
            .arg("-map")
            .arg(format!("0:{track_index}"))
            .arg("-c:s")
            .arg("copy")
            .arg("-f")
            .arg("sup")
            .arg(&temp_sup);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let status = match tokio::time::timeout(FFMPEG_SUP_TIMEOUT, cmd.status()).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(format!("FFmpeg failed to extract PGS stream: {e}")),
            Err(_) => return Err("FFmpeg timed out extracting PGS stream".to_string()),
        };
        if !status.success() {
            return Err(format!(
                "FFmpeg failed to extract PGS stream (exit {})",
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            ));
        }
        let data = tokio::fs::read(&temp_sup)
            .await
            .map_err(|e| format!("Failed to read extracted PGS stream: {e}"))?;
        if data.is_empty() {
            return Err("Extracted PGS stream is empty".to_string());
        }
        Ok(data)
    }
    .await;
    if let Err(e) = tokio::fs::remove_file(&temp_sup).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        debug!("Failed to delete temp sup file: {}", temp_sup.display());
    }
    let sup_data = extraction?;

    let subs = parse_sup(&sup_data);
    if subs.is_empty() {
        return Err("No PGS subtitle events found in stream".to_string());
    }
    let tessdata = tessdata_directory().await;
    build_web_vtt(&subs, &tesseract, tessdata.as_deref()).await
}

fn log_ocr_failure(track: &PgsTrackInput, message: &str) {
    let id = track
        .id
        .map(|i| i.to_string())
        .unwrap_or_else(|| "null".to_string());
    let path = track.full_path.as_deref().unwrap_or("null");
    if message.contains("missing stream index or video path") {
        warn!("PGS OCR skipped for track {} ({}): {}", id, path, message);
    } else {
        error!("PGS OCR failed for track {} ({}): {}", id, path, message);
    }
}

/// Return the OCR'd WebVTT for a PGS track, generating (and caching in memory and
/// on disk) it on first use. Mirrors `PgsOcrService.getOrCreateWebVTT`.
///
/// `ffmpeg_override` lets callers pass the already-resolved FFmpeg executable
/// (Java injects `FFmpegDiscoveryService`); when `None`, discovery runs here.
pub async fn get_or_create_web_vtt(
    track: &PgsTrackInput,
    ffmpeg_override: Option<&str>,
) -> Result<String, String> {
    let key = cache_key(track.id, track.full_path.as_deref(), track.track_index);
    let service = ocr_service();
    if let Some(cached) = service.mem_cache.lock().await.get(&key).cloned() {
        return Ok(cached);
    }
    let dir = pgs_vtt_dir().await;
    let disk_file = disk_file_for_key(&dir, &key);
    if let Some(vtt) = read_disk_cache(&disk_file).await {
        service.mem_cache.lock().await.insert(key, vtt.clone());
        return Ok(vtt);
    }

    let key_lock = {
        let mut locks = service.key_locks.lock().await;
        locks
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    let _guard = key_lock.lock().await;
    // Another request may have generated the VTT while we waited for the key lock.
    if let Some(cached) = service.mem_cache.lock().await.get(&key).cloned() {
        return Ok(cached);
    }
    let dir = pgs_vtt_dir().await;
    let disk_file = disk_file_for_key(&dir, &key);
    if let Some(vtt) = read_disk_cache(&disk_file).await {
        service.mem_cache.lock().await.insert(key, vtt.clone());
        return Ok(vtt);
    }

    let generated = match tokio::time::timeout(
        OCR_TIMEOUT,
        generate_web_vtt(track, ffmpeg_override, service),
    )
    .await
    {
        Ok(Ok(vtt)) => vtt,
        Ok(Err(e)) => {
            log_ocr_failure(track, &e);
            return Err(e);
        }
        Err(_) => {
            let message = "PGS OCR failed: timed out after 10 minutes".to_string();
            log_ocr_failure(track, &message);
            return Err(message);
        }
    };
    service
        .mem_cache
        .lock()
        .await
        .insert(key.clone(), generated.clone());
    persist_to_disk(&dir, &key, &generated).await;
    Ok(generated)
}

/// `PgsOcrService.preloadForVideo`: kick off background OCR for every PGS
/// track of a video so the cache is warm before playback requests the VTT.
/// Tracks without a stream index are skipped with a debug log; cached tracks
/// (in-memory or on disk) are not queued again.
pub async fn preload_for_video(state: &crate::AppState, video_id: i64) {
    let tracks = match jmedia_db::video_repo::list_subtitle_tracks(&state.video_db, video_id).await
    {
        Ok(tracks) => tracks,
        Err(e) => {
            warn!(
                "PGS OCR preload: failed to list subtitle tracks for video {}: {}",
                video_id, e
            );
            return;
        }
    };
    if tracks.is_empty() {
        return;
    }
    let library_path = match jmedia_db::settings_repo::get_or_create_settings(
        &state.settings,
        &state.config.default_music_path,
        &state.config.default_video_path,
    )
    .await
    {
        Ok(settings) => settings.video_library_path.filter(|p| !p.trim().is_empty()),
        Err(e) => {
            warn!(
                "PGS OCR preload: failed to load settings for video {}: {}",
                video_id, e
            );
            None
        }
    };
    let needs_video_path = tracks.iter().any(|t| {
        !is_pgs_track_codec_or_format(t.codec.as_deref(), t.format.as_deref())
            || t.track_index.is_none()
            || t.full_path
                .as_deref()
                .map(|p| p.trim().is_empty())
                .unwrap_or(true)
    });
    let video_path = if needs_video_path {
        match jmedia_db::video_repo::find_video(&state.video_db, video_id).await {
            Ok(video) => video.and_then(|v| v.path),
            Err(e) => {
                warn!("PGS OCR preload: failed to load video {}: {}", video_id, e);
                None
            }
        }
    } else {
        None
    };

    for track in tracks {
        if !is_pgs_track_codec_or_format(track.codec.as_deref(), track.format.as_deref()) {
            continue;
        }
        if track.track_index.is_none() {
            debug!(
                "Skipping PGS track {} (id={}): missing stream index",
                "null", track.id
            );
            continue;
        }
        let key = cache_key(
            Some(track.id),
            track.full_path.as_deref(),
            track.track_index,
        );
        let service = ocr_service();
        if service.mem_cache.lock().await.contains_key(&key) {
            continue;
        }
        let dir = pgs_vtt_dir().await;
        let disk_file = disk_file_for_key(&dir, &key);
        match tokio::fs::metadata(&disk_file).await {
            Ok(meta) if meta.is_file() => continue,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                debug!(
                    "PGS OCR preload: could not check cached VTT {}: {}",
                    disk_file.display(),
                    e
                );
            }
        }
        let input = PgsTrackInput {
            id: Some(track.id),
            track_index: track.track_index,
            full_path: track.full_path.clone(),
            video_path: video_path.clone(),
            video_library_path: library_path.clone(),
        };
        let track_id = track.id;
        tokio::spawn(async move {
            if let Err(e) = get_or_create_web_vtt(&input, None).await {
                debug!("PGS OCR preload for track {} failed: {}", track_id, e);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pts: u32, seg_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"PG");
        out.extend_from_slice(&pts.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.push(seg_type);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn ycrcb_conversion_matches_bt601_full_range() {
        assert_eq!(ycrcb_to_argb(235, 128, 128, 255), 0xFFEB_EBEB);
        assert_eq!(ycrcb_to_argb(0, 128, 128, 0), 0x0000_0000);
        // Clamping at both ends (BT.601 matrix applied before clamping).
        assert_eq!(ycrcb_to_argb(255, 255, 255, 255), 0xFFFF_79FF);
        assert_eq!(ycrcb_to_argb(0, 0, 0, 255), 0xFF00_8700);
    }

    #[test]
    fn parses_pgs_display_set_and_rle_pixels() {
        // PCS starts display set at 1.0s (90000 ticks).
        let mut sup = packet(90000, SEG_PCS, &[0u8; 4]);
        // PDS: 2 header bytes + one entry (index 1 -> opaque white-ish).
        sup.extend(packet(90000, SEG_PDS, &[0, 0, 1, 235, 128, 128, 255]));
        // ODS FIRST_AND_LAST: id=0, ver=0, seq=0xC0, data_len, 2x1, RLE literals (2 pixels index 1).
        let ods = [0u8, 0, 0, ODS_SEQ_FIRST_AND_LAST, 0, 0, 2, 0, 2, 0, 1, 1, 1];
        sup.extend(packet(90000, SEG_ODS, &ods));
        sup.extend(packet(90000, SEG_END, &[]));
        // Screen clear display set (PCS + END with no ODS) is skipped.
        sup.extend(packet(180000, SEG_PCS, &[0u8; 4]));
        sup.extend(packet(180000, SEG_END, &[]));

        let subs = parse_sup(&sup);
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].start_ticks, 90000);
        assert!((subs[0].start_seconds - 1.0).abs() < 1e-9);
        assert_eq!(subs[0].images.len(), 1);
        let img = &subs[0].images[0];
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(img.argb, vec![0xFFEB_EBEB, 0xFFEB_EBEB]);
    }

    #[test]
    fn rle_runs_decode_transparent_and_colored_lengths() {
        // 4x2 image, palette index 2 = opaque red-ish.
        let mut palette = [0u32; 256];
        palette[2] = 0xFFFF_0000;
        // Row 0: transparent run of 2 (0x00 0x02), then colored run len 2 color 2 (0x00 0x82 0x02).
        // Row 1: literal pixels 2,2, then long colored run 0xC0 0x00 0x02 color 2? length 0 -> skip.
        let rle = [0x00u8, 0x02, 0x00, 0x82, 0x02, 0x02, 0x02];
        let mut canvas = PgsImage::new(4, 2);
        decode_rle(&rle, 4, 2, Some(&palette), &mut canvas, 0, 0);
        assert_eq!(
            canvas.argb,
            vec![
                0x0000_0000,
                0x0000_0000,
                0xFFFF_0000,
                0xFFFF_0000,
                0xFFFF_0000,
                0xFFFF_0000,
                0x0000_0000,
                0x0000_0000,
            ]
        );
    }

    #[test]
    fn pg_parse_stops_on_truncated_stream() {
        let mut sup = packet(90000, SEG_PCS, &[]);
        let mut truncated = packet(90000, SEG_ODS, &[0u8; 13]);
        truncated.truncate(truncated.len() - 2);
        sup.extend(truncated);
        assert!(parse_sup(&sup).is_empty());
        assert!(parse_sup(b"not a pgs stream").is_empty());
    }

    #[test]
    fn confusable_fixes_only_standalone_tokens() {
        assert_eq!(
            fix_ocr_confusables("leave the estate | fo bar"),
            "leave the estate I To bar"
        );
        assert_eq!(fix_ocr_confusables("and/or N/A"), "and/or N/A");
        assert_eq!(fix_ocr_confusables("foo forest"), "foo forest");
        assert_eq!(fix_ocr_confusables("fo\n|"), "To\nI");
        assert_eq!(fix_ocr_confusables("FO"), "FO");
        assert_eq!(fix_ocr_confusables(""), "");
    }

    #[test]
    fn tsv_parser_joins_words_and_ignores_bad_rows() {
        let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
5\t1\t1\t1\t1\t1\t0\t0\t10\t10\t95.5\tHello\n\
5\t1\t1\t1\t1\t2\t10\t0\t10\t10\t90\tworld\n\
4\t1\t1\t1\t1\t0\t0\t0\t10\t10\t-1\t\n\
5\t1\t1\t1\t2\t1\t0\t20\t10\t10\t80\tnext\n\
5\t1\tx\t1\t2\t2\t0\t20\t10\t10\t99\tbad\n\
5\t1\t1\t1\t2\t2\t0\t20\t10\t10\tbad\tline\n\
5\t1\t1\t1\t2\t3\t0\t20\t10\t10\t-1\tignoredconf\n";
        let parsed = parse_tesseract_tsv(tsv);
        // "bad" row skipped (bad int); "line" has unparseable conf counted as 0;
        // negative-confidence word is still appended but excluded from the mean.
        assert_eq!(parsed.text, "Hello world\nnext line ignoredconf");
        assert!((parsed.confidence - (95.5 + 90.0 + 80.0 + 0.0) / 4.0).abs() < 1e-9);
    }

    #[test]
    fn cue_timing_holds_until_next_line_and_guards_zero_length() {
        let sub = |t: f64| PgsSubtitle {
            start_ticks: (t * PTS_CLOCK) as u64,
            start_seconds: t,
            images: Vec::new(),
        };
        let subs = vec![sub(1.0), sub(2.5), sub(2.5), sub(10.0)];
        assert_eq!(cue_bounds(&subs, 0), (1.0, 2.5));
        // Next start is not greater than this start: fall back to +1 s.
        assert_eq!(cue_bounds(&subs, 1), (2.5, 3.5));
        assert_eq!(cue_bounds(&subs, 2), (2.5, 10.0));
        assert_eq!(cue_bounds(&subs, 3), (10.0, 13.0));
    }

    #[test]
    fn timestamp_formatting_uses_millisecond_rounding() {
        assert_eq!(format_timestamp(0.0), "00:00:00.000");
        assert_eq!(format_timestamp(1.0), "00:00:01.000");
        assert_eq!(format_timestamp(3661.5), "01:01:01.500");
        assert_eq!(format_timestamp(0.0005), "00:00:00.001");
        assert_eq!(format_timestamp(3661.9996), "01:01:02.000");
    }

    #[test]
    fn cache_key_and_safe_filename_match_java() {
        assert_eq!(cache_key(Some(42), None, Some(2)), "track_42_v5");
        assert_eq!(
            cache_key(None, Some("/vids/Movie.en.srt"), Some(3)),
            "/vids/Movie.en.srt#3_v5"
        );
        assert_eq!(cache_key(None, None, None), "unknown#null_v5");
        assert_eq!(safe_cache_file_name("track_42_v5"), "track_42_v5.vtt");
        assert_eq!(
            safe_cache_file_name("/vids/Movie.en.srt#3_v5"),
            "_vids_Movie.en.srt_3_v5.vtt"
        );
    }

    #[test]
    fn png_raster_binarization_and_encoding() {
        // 2x1: one opaque bright pixel, one transparent pixel.
        let img = PgsImage {
            width: 2,
            height: 1,
            argb: vec![0xFFFF_FFFF, 0x0000_0000],
        };
        let bright = binarize_luma(&img, true);
        assert_eq!(bright, vec![0, 255]);
        let dark = binarize_luma(&img, false);
        assert_eq!(dark, vec![255, 255]);

        let png = render_ocr_png(&img, true).expect("png render");
        assert_eq!(&png[..8], PNG_SIGNATURE.as_slice());
        // IHDR data starts at byte 16 (8 sig + 4 len + 4 type).
        let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        assert_eq!(width as usize, 2 * UPSCALE_FACTOR + 2 * OCR_BORDER);
        assert_eq!(height as usize, UPSCALE_FACTOR + 2 * OCR_BORDER);
        // CRC of IHDR must verify.
        let ihdr_crc = u32::from_be_bytes([png[29], png[30], png[31], png[32]]);
        let computed = crc32_update(crc32_update(0xFFFF_FFFF, b"IHDR"), &png[16..29]) ^ 0xFFFF_FFFF;
        assert_eq!(ihdr_crc, computed);
    }

    #[test]
    fn pgs_codec_detection_matches_java() {
        assert!(is_pgs_codec(Some("hdmv_pgs_subtitle")));
        assert!(is_pgs_codec(Some("pgssub")));
        assert!(is_pgs_codec(Some("PGS")));
        assert!(!is_pgs_codec(Some("dvd_subtitle")));
        assert!(!is_pgs_codec(None));
        assert!(is_pgs_track_codec_or_format(None, Some("pgs")));
        assert!(!is_pgs_track_codec_or_format(Some("subrip"), Some("vtt")));
    }
}
