//! Pure ISO-BMFF / fragmented-MP4 box walker (port of
//! `Utils/FragmentedMp4Seeker.java`).
//!
//! Maps the video timeline of a fragmented MP4 (fMP4) to byte offsets, probes
//! the file's end time, computes truncation boundaries, concatenates fragment
//! chains with per-track `tfdt` shifting, and exposes the streaming
//! `FragmentAppender` used when a killed transcode is resumed into an existing
//! segment.
//!
//! Timeline contract: every time-based function takes seconds relative to the
//! file's own 0-based timeline. Segments carry a fresh 0-based timeline, so
//! callers subtract the segment's `startSeconds` before probing. All reads are
//! defensive toward growing/partially-written files: a short read stops the
//! walk at the last complete structure and never panics.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Defensive cap on how much of a single container (moov/moof) payload is read.
pub const MAX_CONTAINER_PAYLOAD: usize = 1 << 26; // 64 MiB
/// Chunk size for streaming copies (tfdt-shifted concat).
const COPY_CHUNK_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct FragmentInfo {
    pub track_id: u32,
    pub timescale: u32,
    pub decode_time: i64,
    pub duration: i64,
    pub end_time_seconds: f64,
    pub fragment_count: usize,
}

#[derive(Debug, Clone, Copy)]
struct TrackInfo {
    track_id: u32,
    timescale: u32,
    video: bool,
}

#[derive(Debug, Clone, Copy)]
struct MediaInfo {
    timescale: u32,
    video: bool,
}

#[derive(Debug, Clone, Copy)]
struct Fragment {
    decode_time: i64,
    duration: i64,
}

#[derive(Debug, Clone, Copy)]
struct TfhdInfo {
    track_id: u32,
    default_duration: Option<i64>,
}

#[derive(Debug, Clone, Copy)]
struct TrunInfo {
    sample_count: i64,
    has_sample_durations: bool,
    duration_sum: i64,
}

#[derive(Debug, Clone, Copy)]
struct BoxHeader {
    offset: u64,
    size: u64,
    header_len: u64,
    box_type: [u8; 4],
}

impl BoxHeader {
    fn is_type(&self, t: &[u8; 4]) -> bool {
        &self.box_type == t
    }
}

#[derive(Debug, Clone, Copy)]
struct MemBox {
    size: u64,
    box_type: [u8; 4],
    payload_offset: usize,
    payload_len: usize,
}

impl MemBox {
    fn is_type(&self, t: &[u8; 4]) -> bool {
        &self.box_type == t
    }
}

/// Wrapper whose reads report short reads instead of throwing on EOF.
struct RandomAccess {
    file: File,
    file_len: u64,
}

impl RandomAccess {
    fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        Ok(Self { file, file_len })
    }

    fn length(&self) -> u64 {
        self.file_len
    }

    /// Reads up to `buf.len()` bytes at `pos`, returning how many were read.
    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.file.seek(SeekFrom::Start(pos))?;
        let mut n = 0usize;
        while n < buf.len() {
            match self.file.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(got) => n += got,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(n)
    }
}

fn tag(bytes: &[u8]) -> [u8; 4] {
    [bytes[0], bytes[1], bytes[2], bytes[3]]
}

// ── Public timeline API ────────────────────────────────────────────────

/// Byte offset of the first `moof` whose video `tfdt` decode time is >=
/// `target_seconds * timescale`. Returns `None` when the target is beyond the
/// written end; a target inside the LAST complete fragment returns that last
/// fragment's moof offset.
pub fn byte_offset_for_time(path: &Path, target_seconds: f64) -> io::Result<Option<u64>> {
    let mut raf = RandomAccess::open(path)?;
    let Some(track) = read_video_track(&mut raf)? else {
        return Ok(None);
    };
    let Some(first) = first_fragment_offset_internal(&mut raf)? else {
        return Ok(None);
    };
    let target_ticks = target_seconds * track.timescale as f64;
    let mut pos = first;
    let mut last_moof_offset: Option<u64> = None;
    let mut last_end_ticks: Option<i64> = None;
    while let Some(box_) = read_top_box(&mut raf, pos)? {
        if box_.is_type(b"moof")
            && let Some(frag) = read_fragment(&mut raf, &box_, track.track_id)?
        {
            last_moof_offset = Some(pos);
            last_end_ticks = Some(frag.decode_time + frag.duration);
            if frag.decode_time as f64 >= target_ticks {
                return Ok(Some(pos));
            }
        }
        if box_.size == 0 {
            break;
        }
        pos = pos.saturating_add(box_.size);
    }
    if let (Some(moof), Some(end_ticks)) = (last_moof_offset, last_end_ticks)
        && end_ticks as f64 > target_ticks
    {
        return Ok(Some(moof));
    }
    Ok(None)
}

/// Decode time (seconds, 0-based) of the fragment starting at `offset`, or a
/// negative value when the box at that offset is not a readable moof.
pub fn fragment_time_at(path: &Path, offset: u64) -> io::Result<f64> {
    let mut raf = RandomAccess::open(path)?;
    let Some(track) = read_video_track(&mut raf)? else {
        return Ok(-1.0);
    };
    let Some(box_) = read_top_box(&mut raf, offset)? else {
        return Ok(-1.0);
    };
    if !box_.is_type(b"moof") {
        return Ok(-1.0);
    }
    let Some(frag) = read_fragment(&mut raf, &box_, track.track_id)? else {
        return Ok(-1.0);
    };
    Ok(frag.decode_time as f64 / track.timescale as f64)
}

/// End of the written timeline: decode time + duration of the last fragment.
pub fn end_time_seconds(path: &Path) -> io::Result<f64> {
    let mut raf = RandomAccess::open(path)?;
    let Some(track) = read_video_track(&mut raf)? else {
        return Ok(0.0);
    };
    let Some(first) = first_fragment_offset_internal(&mut raf)? else {
        return Ok(0.0);
    };
    let mut pos = first;
    let mut last_end_ticks: Option<i64> = None;
    while let Some(box_) = read_top_box(&mut raf, pos)? {
        if box_.is_type(b"moof")
            && let Some(frag) = read_fragment(&mut raf, &box_, track.track_id)?
        {
            last_end_ticks = Some(frag.decode_time + frag.duration);
        }
        if box_.size == 0 {
            break;
        }
        pos = pos.saturating_add(box_.size);
    }
    Ok(match last_end_ticks {
        Some(ticks) => ticks as f64 / track.timescale as f64,
        None => 0.0,
    })
}

/// Resume point derived from the last complete fragment; `None` when the file
/// has no parseable moov, no fragments, or no intact fragment.
pub fn last_fragment_info(path: &Path) -> io::Result<Option<FragmentInfo>> {
    let mut raf = RandomAccess::open(path)?;
    let Some(track) = read_video_track(&mut raf)? else {
        return Ok(None);
    };
    let Some(first) = first_fragment_offset_internal(&mut raf)? else {
        return Ok(None);
    };
    let mut pos = first;
    let mut last_decode_time: Option<i64> = None;
    let mut last_duration: Option<i64> = None;
    let mut fragment_count = 0usize;
    while let Some(box_) = read_top_box(&mut raf, pos)? {
        if box_.is_type(b"moof")
            && let Some(frag) = read_fragment(&mut raf, &box_, track.track_id)?
        {
            last_decode_time = Some(frag.decode_time);
            last_duration = Some(frag.duration);
            fragment_count += 1;
        }
        if box_.size == 0 {
            break;
        }
        pos = pos.saturating_add(box_.size);
    }
    let Some(decode_time) = last_decode_time else {
        return Ok(None);
    };
    let duration = last_duration.unwrap_or(0).max(0);
    let end_ticks = decode_time + duration;
    Ok(Some(FragmentInfo {
        track_id: track.track_id,
        timescale: track.timescale,
        decode_time,
        duration,
        end_time_seconds: end_ticks as f64 / track.timescale as f64,
        fragment_count,
    }))
}

/// Byte length truncated at the first moof whose tfdt >= target. Returns the
/// whole file length when no moof qualifies or the file is unparseable.
pub fn truncate_length_at_time(path: &Path, target_seconds: f64) -> io::Result<u64> {
    let mut raf = RandomAccess::open(path)?;
    let file_len = raf.length();
    let Some(track) = read_video_track(&mut raf)? else {
        return Ok(file_len);
    };
    let Some(first) = first_fragment_offset_internal(&mut raf)? else {
        return Ok(file_len);
    };
    let target_ticks = target_seconds * track.timescale as f64;
    let mut pos = first;
    while let Some(box_) = read_top_box(&mut raf, pos)? {
        if box_.is_type(b"moof")
            && let Some(frag) = read_fragment(&mut raf, &box_, track.track_id)?
            && frag.decode_time as f64 >= target_ticks
        {
            return Ok(pos);
        }
        if box_.size == 0 {
            break;
        }
        pos = pos.saturating_add(box_.size);
    }
    Ok(file_len)
}

/// Length of the file truncated just past the last fully-written top-level box.
pub fn complete_length(path: &Path) -> io::Result<u64> {
    let mut raf = RandomAccess::open(path)?;
    let file_len = raf.length();
    let mut pos = 0u64;
    loop {
        let Some(box_) = read_top_box(&mut raf, pos)? else {
            return Ok(pos);
        };
        if box_.size > 0 && pos.saturating_add(box_.size) > file_len {
            return Ok(pos);
        }
        if box_.size == 0 {
            return Ok(file_len);
        }
        pos = pos.saturating_add(box_.size);
    }
}

/// Byte offset of the first `moof` box (end of ftyp+moov), or the file size.
pub fn first_fragment_offset(path: &Path) -> io::Result<u64> {
    let mut raf = RandomAccess::open(path)?;
    match first_fragment_offset_internal(&mut raf)? {
        Some(off) => Ok(off),
        None => Ok(raf.length()),
    }
}

/// Timescale of every trak in the moov, keyed by track ID.
pub fn read_track_timescales(path: &Path) -> io::Result<HashMap<u32, u32>> {
    let mut timescales = HashMap::new();
    let mut raf = RandomAccess::open(path)?;
    let mut pos = 0u64;
    while let Some(box_) = read_top_box(&mut raf, pos)? {
        if box_.is_type(b"moov") {
            let moov = read_payload(&mut raf, &box_)?;
            let limit = moov.len();
            let mut p = 0usize;
            while let Some(trak) = mem_box(&moov, limit, p) {
                if trak.is_type(b"trak") {
                    let mut track_id: Option<u32> = None;
                    let mut timescale: Option<u32> = None;
                    let trak_end = trak.payload_offset + trak.payload_len;
                    let mut q = trak.payload_offset;
                    while let Some(sub) = mem_box(&moov, trak_end, q) {
                        if sub.is_type(b"tkhd") {
                            track_id = read_tkhd_track_id(&moov, &sub);
                        } else if sub.is_type(b"mdia")
                            && let Some(m) = scan_mdia(&moov, &sub)
                        {
                            timescale = Some(m.timescale);
                        }
                        if sub.size == 0 {
                            break;
                        }
                        q += sub.size as usize;
                    }
                    if let (Some(id), Some(ts)) = (track_id, timescale) {
                        timescales.insert(id, ts);
                    }
                }
                if trak.size == 0 {
                    break;
                }
                p += trak.size as usize;
            }
            break;
        }
        if box_.size == 0 {
            break;
        }
        pos = pos.saturating_add(box_.size);
    }
    Ok(timescales)
}

/// Copies `length` bytes at `offset` to `out`, adding `delta_seconds` (per
/// track timescale) to every traf tfdt and rebasing data offsets. Returns bytes
/// written.
#[allow(clippy::too_many_arguments)]
pub fn copy_fragments_shifted<W: Write>(
    path: &Path,
    offset: u64,
    length: u64,
    delta_seconds: f64,
    track_timescales: &HashMap<u32, u32>,
    out: &mut W,
    out_start_pos: u64,
) -> io::Result<u64> {
    if length == 0 {
        return Ok(0);
    }
    let mut raf = RandomAccess::open(path)?;
    let end = offset.saturating_add(length);
    let mut pos = offset;
    let mut out_pos = out_start_pos;
    let mut chunk = vec![0u8; COPY_CHUNK_SIZE];
    while pos < end {
        match read_top_box(&mut raf, pos)? {
            None => {
                let remaining = end - pos;
                copy_raw(&mut raf, out, pos, remaining, &mut chunk)?;
                out_pos += remaining;
                break;
            }
            Some(box_) if box_.size == 0 || pos.saturating_add(box_.size) > end => {
                let remaining = end - pos;
                copy_raw(&mut raf, out, pos, remaining, &mut chunk)?;
                out_pos += remaining;
                break;
            }
            Some(box_) => {
                if box_.is_type(b"moof") {
                    write_moof_shifted(
                        &mut raf,
                        &box_,
                        out_pos,
                        delta_seconds,
                        track_timescales,
                        out,
                        &mut chunk,
                    )?;
                } else {
                    copy_raw(&mut raf, out, pos, box_.size, &mut chunk)?;
                }
                pos += box_.size;
                out_pos += box_.size;
            }
        }
    }
    Ok(out_pos - out_start_pos)
}

#[allow(clippy::too_many_arguments)]
fn write_moof_shifted<W: Write>(
    raf: &mut RandomAccess,
    moof: &BoxHeader,
    moof_out_pos: u64,
    delta_seconds: f64,
    track_timescales: &HashMap<u32, u32>,
    out: &mut W,
    chunk: &mut [u8],
) -> io::Result<()> {
    let mut payload = read_payload(raf, moof)?;
    let limit = payload.len();
    let mut pos = 0usize;
    while let Some(box_) = mem_box(&payload, limit, pos) {
        if box_.is_type(b"traf") {
            let traf_end = box_.payload_offset + box_.payload_len;
            let mut q = box_.payload_offset;
            let mut track_id: Option<u32> = None;
            let mut tfdt_version: Option<u8> = None;
            let mut tfdt_field_offset: Option<usize> = None;
            while let Some(sub) = mem_box(&payload, traf_end, q) {
                if sub.is_type(b"tfhd") {
                    let info = read_tfhd(&payload, &sub);
                    if let Some(info) = info {
                        track_id = Some(info.track_id);
                    }
                    let tfhd_flags = u32_at(&payload, sub.payload_offset) & 0x00FF_FFFF;
                    if tfhd_flags & 0x01 != 0 {
                        let orig_base = i64_at(&payload, sub.payload_offset + 8);
                        put_i64(
                            &mut payload,
                            sub.payload_offset + 8,
                            moof_out_pos as i64 + (orig_base - moof.offset as i64),
                        );
                    } else {
                        let flags = u32_at(&payload, sub.payload_offset) | 0x0002_0000;
                        put_u32(&mut payload, sub.payload_offset, flags);
                    }
                } else if sub.is_type(b"tfdt") && sub.payload_len >= 8 {
                    tfdt_version = Some(payload[sub.payload_offset]);
                    tfdt_field_offset = Some(sub.payload_offset + 4);
                }
                if sub.size == 0 {
                    break;
                }
                q += sub.size as usize;
            }
            if let (Some(track_id), Some(field_offset), Some(version)) =
                (track_id, tfdt_field_offset, tfdt_version)
                && delta_seconds != 0.0
                && let Some(&timescale) = track_timescales.get(&track_id)
                && timescale > 0
            {
                let delta_ticks = (delta_seconds * timescale as f64).round() as i64;
                if delta_ticks != 0 {
                    if version == 1 {
                        let current = i64_at(&payload, field_offset);
                        put_i64(
                            &mut payload,
                            field_offset,
                            current.wrapping_add(delta_ticks),
                        );
                    } else {
                        let shifted = u32_at(&payload, field_offset) as i64 + delta_ticks;
                        if shifted <= 0xFFFF_FFFF {
                            put_u32(&mut payload, field_offset, shifted as u32);
                        }
                    }
                }
            }
        }
        if box_.size == 0 {
            break;
        }
        pos += box_.size as usize;
    }
    copy_raw(raf, out, moof.offset, moof.header_len, chunk)?;
    out.write_all(&payload[..limit])?;
    Ok(())
}

fn copy_raw<W: Write>(
    raf: &mut RandomAccess,
    out: &mut W,
    offset: u64,
    length: u64,
    chunk: &mut [u8],
) -> io::Result<()> {
    let mut remaining = length;
    let mut pos = offset;
    while remaining > 0 {
        let want = (chunk.len() as u64).min(remaining) as usize;
        let got = raf.read_at(pos, &mut chunk[..want])?;
        if got == 0 {
            break;
        }
        out.write_all(&chunk[..got])?;
        pos += got as u64;
        remaining -= got as u64;
    }
    Ok(())
}

// ── Top-level box walking ──────────────────────────────────────────────

fn first_fragment_offset_internal(raf: &mut RandomAccess) -> io::Result<Option<u64>> {
    let mut pos = 0u64;
    while let Some(box_) = read_top_box(raf, pos)? {
        if box_.is_type(b"moof") {
            return Ok(Some(pos));
        }
        if box_.size == 0 {
            break;
        }
        pos = pos.saturating_add(box_.size);
    }
    Ok(None)
}

fn read_video_track(raf: &mut RandomAccess) -> io::Result<Option<TrackInfo>> {
    let mut pos = 0u64;
    while let Some(box_) = read_top_box(raf, pos)? {
        if box_.is_type(b"moov") {
            let moov = read_payload(raf, &box_)?;
            return Ok(scan_moov(&moov));
        }
        if box_.size == 0 {
            break;
        }
        pos = pos.saturating_add(box_.size);
    }
    Ok(None)
}

fn scan_moov(moov: &[u8]) -> Option<TrackInfo> {
    let limit = moov.len();
    let mut pos = 0usize;
    let mut first: Option<TrackInfo> = None;
    let mut video: Option<TrackInfo> = None;
    while let Some(box_) = mem_box(moov, limit, pos) {
        if box_.is_type(b"trak")
            && let Some(t) = scan_trak(moov, &box_)
        {
            if first.is_none() {
                first = Some(t);
            }
            if t.video {
                video = Some(t);
            }
        }
        if box_.size == 0 {
            break;
        }
        pos += box_.size as usize;
    }
    video.or(first)
}

fn scan_trak(trak: &[u8], trak_box: &MemBox) -> Option<TrackInfo> {
    let limit = trak_box.payload_offset + trak_box.payload_len;
    let mut pos = trak_box.payload_offset;
    let mut track_id: Option<u32> = None;
    let mut timescale: Option<u32> = None;
    let mut video = false;
    while let Some(box_) = mem_box(trak, limit, pos) {
        if box_.is_type(b"tkhd") {
            if let Some(id) = read_tkhd_track_id(trak, &box_) {
                track_id = Some(id);
            }
        } else if box_.is_type(b"mdia")
            && let Some(m) = scan_mdia(trak, &box_)
        {
            timescale = Some(m.timescale);
            video = m.video;
        }
        if box_.size == 0 {
            break;
        }
        pos += box_.size as usize;
    }
    match (track_id, timescale) {
        (Some(track_id), Some(timescale)) => Some(TrackInfo {
            track_id,
            timescale,
            video,
        }),
        _ => None,
    }
}

fn scan_mdia(mdia: &[u8], mdia_box: &MemBox) -> Option<MediaInfo> {
    let limit = mdia_box.payload_offset + mdia_box.payload_len;
    let mut pos = mdia_box.payload_offset;
    let mut timescale: Option<u32> = None;
    let mut video = false;
    while let Some(box_) = mem_box(mdia, limit, pos) {
        if box_.is_type(b"mdhd") {
            if let Some(ts) = read_mdhd_timescale(mdia, &box_) {
                timescale = Some(ts);
            }
        } else if box_.is_type(b"hdlr")
            && let Some(handler) = read_hdlr_type(mdia, &box_)
        {
            video = &handler == b"vide";
        }
        if box_.size == 0 {
            break;
        }
        pos += box_.size as usize;
    }
    timescale.map(|timescale| MediaInfo { timescale, video })
}

// ── Fragment walking ───────────────────────────────────────────────────

fn read_fragment(
    raf: &mut RandomAccess,
    moof: &BoxHeader,
    track_id: u32,
) -> io::Result<Option<Fragment>> {
    let buf = read_payload(raf, moof)?;
    let limit = buf.len();
    let mut pos = 0usize;
    let mut decode_time: Option<i64> = None;
    let mut tfhd_default: Option<i64> = None;
    let mut trun_duration_sum: i64 = 0;
    let mut total_sample_count: i64 = 0;
    let mut any_trun_durations = false;
    while let Some(box_) = mem_box(&buf, limit, pos) {
        if box_.is_type(b"traf") {
            let traf_end = box_.payload_offset + box_.payload_len;
            let mut q = box_.payload_offset;
            let mut traf_track_id: Option<u32> = None;
            let mut traf_default: Option<i64> = None;
            while let Some(sub) = mem_box(&buf, traf_end, q) {
                if sub.is_type(b"tfhd") {
                    if let Some(info) = read_tfhd(&buf, &sub) {
                        traf_track_id = Some(info.track_id);
                        traf_default = info.default_duration;
                    }
                    break;
                }
                if sub.size == 0 {
                    break;
                }
                q += sub.size as usize;
            }
            if traf_track_id == Some(track_id) {
                if let Some(d) = traf_default {
                    tfhd_default = Some(d);
                }
                q = box_.payload_offset;
                while let Some(sub) = mem_box(&buf, traf_end, q) {
                    if sub.is_type(b"tfdt") {
                        if let Some(d) = read_tfdt(&buf, &sub)
                            && decode_time.is_none()
                        {
                            decode_time = Some(d);
                        }
                    } else if sub.is_type(b"trun")
                        && let Some(tr) = read_trun(&buf, &sub)
                    {
                        total_sample_count += tr.sample_count;
                        if tr.has_sample_durations {
                            any_trun_durations = true;
                            trun_duration_sum += tr.duration_sum;
                        }
                    }
                    if sub.size == 0 {
                        break;
                    }
                    q += sub.size as usize;
                }
            }
        }
        if box_.size == 0 {
            break;
        }
        pos += box_.size as usize;
    }
    let Some(decode_time) = decode_time else {
        return Ok(None);
    };
    let duration = if let Some(default) = tfhd_default {
        if total_sample_count > 0 {
            default.saturating_mul(total_sample_count)
        } else {
            default
        }
    } else if any_trun_durations {
        trun_duration_sum
    } else {
        0
    };
    Ok(Some(Fragment {
        decode_time,
        duration,
    }))
}

// ── Leaf box readers ───────────────────────────────────────────────────

fn read_tkhd_track_id(b: &[u8], box_: &MemBox) -> Option<u32> {
    if box_.payload_len < 4 {
        return None;
    }
    let version = b[box_.payload_offset];
    let need = if version == 1 { 24 } else { 16 };
    if box_.payload_len < need {
        return None;
    }
    let off = box_.payload_offset + if version == 1 { 20 } else { 12 };
    Some(u32_at(b, off))
}

fn read_mdhd_timescale(b: &[u8], box_: &MemBox) -> Option<u32> {
    if box_.payload_len < 4 {
        return None;
    }
    let version = b[box_.payload_offset];
    let need = if version == 1 { 24 } else { 16 };
    if box_.payload_len < need {
        return None;
    }
    let off = box_.payload_offset + if version == 1 { 20 } else { 12 };
    Some(u32_at(b, off))
}

fn read_hdlr_type(b: &[u8], box_: &MemBox) -> Option<[u8; 4]> {
    if box_.payload_len < 12 {
        return None;
    }
    let off = box_.payload_offset + 8;
    b.get(off..off + 4).map(tag)
}

fn read_tfhd(b: &[u8], box_: &MemBox) -> Option<TfhdInfo> {
    if box_.payload_len < 8 {
        return None;
    }
    let flags = u32_at(b, box_.payload_offset) & 0x00FF_FFFF;
    let track_id = u32_at(b, box_.payload_offset + 4);
    let mut off = box_.payload_offset + 8;
    let end = box_.payload_offset + box_.payload_len;
    if flags & 0x01 != 0 {
        off += 8;
    }
    if flags & 0x02 != 0 {
        off += 4;
    }
    let mut default_duration = None;
    if flags & 0x08 != 0 {
        if off + 4 > end {
            return None;
        }
        default_duration = Some(u32_at(b, off) as i64);
    }
    Some(TfhdInfo {
        track_id,
        default_duration,
    })
}

fn read_tfdt(b: &[u8], box_: &MemBox) -> Option<i64> {
    if box_.payload_len < 8 {
        return None;
    }
    let version = b[box_.payload_offset];
    if version == 1 {
        if box_.payload_len < 12 {
            return None;
        }
        return Some(i64_at(b, box_.payload_offset + 4));
    }
    Some(u32_at(b, box_.payload_offset + 4) as i64)
}

fn read_trun(b: &[u8], box_: &MemBox) -> Option<TrunInfo> {
    if box_.payload_len < 8 {
        return None;
    }
    let flags = u32_at(b, box_.payload_offset) & 0x00FF_FFFF;
    let sample_count = u32_at(b, box_.payload_offset + 4) as i64;
    let mut off = box_.payload_offset + 8;
    let end = box_.payload_offset + box_.payload_len;
    if flags & 0x01 != 0 {
        off += 4;
    }
    if flags & 0x04 != 0 {
        off += 4;
    }
    let has_durations = flags & 0x100 != 0;
    if !has_durations {
        return Some(TrunInfo {
            sample_count,
            has_sample_durations: false,
            duration_sum: 0,
        });
    }
    let mut per_sample = 4usize;
    if flags & 0x200 != 0 {
        per_sample += 4;
    }
    if flags & 0x400 != 0 {
        per_sample += 4;
    }
    if flags & 0x800 != 0 {
        per_sample += 4;
    }
    let mut sum: i64 = 0;
    let mut remaining = sample_count;
    while remaining > 0 {
        if off + per_sample > end {
            break;
        }
        sum += u32_at(b, off) as i64;
        off += per_sample;
        remaining -= 1;
    }
    Some(TrunInfo {
        sample_count,
        has_sample_durations: true,
        duration_sum: sum,
    })
}

// ── I/O and box-header primitives ──────────────────────────────────────

fn read_top_box(raf: &mut RandomAccess, pos: u64) -> io::Result<Option<BoxHeader>> {
    let mut h = [0u8; 8];
    if raf.read_at(pos, &mut h)? < 8 {
        return Ok(None);
    }
    let mut size = u32_be(&h, 0) as u64;
    let box_type = tag(&h[4..8]);
    let mut header_len = 8u64;
    if size == 1 {
        let mut big = [0u8; 8];
        if raf.read_at(pos.saturating_add(8), &mut big)? < 8 {
            return Ok(None);
        }
        size = u64_be(&big, 0);
        header_len = 16;
    } else if size == 0 {
        size = raf.length().saturating_sub(pos);
    }
    if size < header_len {
        return Ok(None);
    }
    Ok(Some(BoxHeader {
        offset: pos,
        size,
        header_len,
        box_type,
    }))
}

fn read_payload(raf: &mut RandomAccess, box_: &BoxHeader) -> io::Result<Vec<u8>> {
    let len = box_.size.saturating_sub(box_.header_len);
    if len == 0 || len > MAX_CONTAINER_PAYLOAD as u64 {
        return Ok(Vec::new());
    }
    let mut buf = vec![0u8; len as usize];
    let got = raf.read_at(box_.offset + box_.header_len, &mut buf)?;
    buf.truncate(got);
    Ok(buf)
}

fn mem_box(buf: &[u8], limit: usize, pos: usize) -> Option<MemBox> {
    if pos.checked_add(8)? > limit {
        return None;
    }
    let mut size = u32_be(buf, pos) as u64;
    let box_type = tag(buf.get(pos + 4..pos + 8)?);
    let mut header_len = 8u64;
    if size == 1 {
        if pos + 16 > limit {
            return None;
        }
        size = u64_be(buf, pos + 8);
        header_len = 16;
    } else if size == 0 {
        size = (limit - pos) as u64;
    }
    if size < header_len {
        return None;
    }
    let avail = (limit - pos) as u64;
    if size > avail {
        size = avail;
    }
    Some(MemBox {
        size,
        box_type,
        payload_offset: pos + header_len as usize,
        payload_len: (size - header_len) as usize,
    })
}

fn u32_be(b: &[u8], off: usize) -> u32 {
    let mut v = 0u32;
    for i in 0..4 {
        v = (v << 8) | *b.get(off + i).unwrap_or(&0) as u32;
    }
    v
}

fn u64_be(b: &[u8], off: usize) -> u64 {
    ((u32_be(b, off) as u64) << 32) | u32_be(b, off + 4) as u64
}

fn i64_be(b: &[u8], off: usize) -> i64 {
    ((u32_be(b, off) as i32 as i64) << 32) | u32_be(b, off + 4) as i64
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32_be(b, off)
}

fn i64_at(b: &[u8], off: usize) -> i64 {
    i64_be(b, off)
}

fn put_u32(b: &mut [u8], off: usize, v: u32) {
    if off + 4 <= b.len() {
        b[off] = (v >> 24) as u8;
        b[off + 1] = (v >> 16) as u8;
        b[off + 2] = (v >> 8) as u8;
        b[off + 3] = v as u8;
    }
}

fn put_i64(b: &mut [u8], off: usize, v: i64) {
    let u = v as u64;
    put_u32(b, off, (u >> 32) as u32);
    put_u32(b, off + 4, u as u32);
}

// ── Streaming resume appender ──────────────────────────────────────────

/// Appends an ffmpeg-produced fMP4 stdout stream onto an existing fragment
/// chain (resume mode). Drops the duplicate init (ftyp/moov before the first
/// moof), shifts every appended fragment's per-track tfdt by a fixed delta and
/// rebases moof data offsets. Output bytes are accumulated and drained with
/// [`FragmentAppender::take_output`] so callers can write them asynchronously.
pub struct FragmentAppender {
    delta_seconds: f64,
    track_timescales: HashMap<u32, u32>,
    header: [u8; 16],
    header_len: usize,
    box_type: Option<[u8; 4]>,
    box_size: Option<u64>,
    payload_remaining: u64,
    moof_data: Option<Vec<u8>>,
    moof_len: usize,
    moof_out_pos: u64,
    moof_stream_pos: u64,
    in_init: bool,
    degraded: bool,
    stream_pos: u64,
    out_pos: u64,
    out: Vec<u8>,
}

impl FragmentAppender {
    pub fn new(delta_seconds: f64, track_timescales: HashMap<u32, u32>) -> Self {
        Self {
            delta_seconds,
            track_timescales,
            header: [0u8; 16],
            header_len: 0,
            box_type: None,
            box_size: None,
            payload_remaining: 0,
            moof_data: None,
            moof_len: 0,
            moof_out_pos: 0,
            moof_stream_pos: 0,
            in_init: true,
            degraded: false,
            stream_pos: 0,
            out_pos: 0,
            out: Vec::new(),
        }
    }

    /// Feed a chunk of ffmpeg stdout; transformed bytes accumulate internally.
    pub fn write(&mut self, buf: &[u8]) {
        if buf.is_empty() {
            return;
        }
        if self.degraded {
            self.out.extend_from_slice(buf);
            self.out_pos += buf.len() as u64;
            return;
        }
        let mut pos = 0usize;
        let end = buf.len();
        while pos < end {
            if self.box_size.is_none() {
                if self.header_len < 8 {
                    let take = (8 - self.header_len).min(end - pos);
                    self.header[self.header_len..self.header_len + take]
                        .copy_from_slice(&buf[pos..pos + take]);
                    self.header_len += take;
                    pos += take;
                    if self.header_len < 8 {
                        continue;
                    }
                }
                let mut size = u32_be(&self.header, 0) as u64;
                let btype = tag(&self.header[4..8]);
                let mut hlen = 8u64;
                if size == 1 {
                    if self.header_len < 16 {
                        let take = (16 - self.header_len).min(end - pos);
                        self.header[self.header_len..self.header_len + take]
                            .copy_from_slice(&buf[pos..pos + take]);
                        self.header_len += take;
                        pos += take;
                        if self.header_len < 16 {
                            continue;
                        }
                    }
                    size = u64_be(&self.header, 8);
                    hlen = 16;
                } else if size == 0 {
                    size = u64::MAX;
                }
                if size < hlen {
                    self.degraded = true;
                    self.out.extend_from_slice(&buf[pos..]);
                    self.out_pos += (end - pos) as u64;
                    return;
                }
                self.stream_pos += hlen;
                self.box_type = Some(btype);
                self.box_size = Some(size);
                self.payload_remaining = size - hlen;
                if &btype == b"moof" {
                    self.in_init = false;
                    let cap = (self.payload_remaining.min(1 << 16) as usize).max(16);
                    let mut data = vec![0u8; cap];
                    self.moof_out_pos = self.out_pos;
                    let stream_start = self.stream_pos - hlen;
                    self.moof_stream_pos = stream_start;
                    data[..hlen as usize].copy_from_slice(&self.header[..hlen as usize]);
                    self.moof_data = Some(data);
                    self.moof_len = hlen as usize;
                    if self.payload_remaining == 0 {
                        self.write_buffered_moof();
                        self.reset_box();
                    }
                } else if self.in_init {
                    // Duplicate init box (ftyp/moov/free before the first moof): drop.
                    self.moof_data = None;
                } else {
                    // Fragment-phase non-moof box: emit header, stream payload.
                    let hlen_usize = hlen as usize;
                    self.out.extend_from_slice(&self.header[..hlen_usize]);
                    self.out_pos += hlen;
                    self.moof_data = None;
                }
                continue;
            }
            let take = self.payload_remaining.min((end - pos) as u64) as usize;
            if let Some(data) = self.moof_data.as_mut() {
                if self.moof_len + take > data.len() {
                    if self.moof_len + take > MAX_CONTAINER_PAYLOAD {
                        self.degraded = true;
                        self.out.extend_from_slice(&data[..self.moof_len]);
                        self.out_pos += self.moof_len as u64;
                        self.out.extend_from_slice(&buf[pos..]);
                        self.out_pos += (end - pos) as u64;
                        return;
                    }
                    let mut new_cap = data.len().max(16);
                    while new_cap < self.moof_len + take {
                        new_cap <<= 1;
                    }
                    data.resize(new_cap, 0);
                }
                data[self.moof_len..self.moof_len + take].copy_from_slice(&buf[pos..pos + take]);
                self.moof_len += take;
            } else if self.box_type.is_some() && !self.in_init {
                self.out.extend_from_slice(&buf[pos..pos + take]);
                self.out_pos += take as u64;
            }
            self.payload_remaining -= take as u64;
            pos += take;
            self.stream_pos += take as u64;
            if self.payload_remaining == 0 {
                if self.moof_data.is_some() {
                    self.write_buffered_moof();
                }
                self.reset_box();
            }
        }
    }

    /// Flush the stream tail: a fully-buffered moof is written; a partial moof
    /// is dropped. A partial trailing mdat is repaired by the caller's trim.
    pub fn finish(&mut self) {
        if self.degraded {
            return;
        }
        if self.moof_data.is_some() && self.payload_remaining == 0 {
            self.write_buffered_moof();
        }
        self.reset_box();
    }

    /// Drain transformed output produced so far.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    fn reset_box(&mut self) {
        self.header_len = 0;
        self.box_type = None;
        self.box_size = None;
        self.payload_remaining = 0;
        self.moof_data = None;
        self.moof_len = 0;
    }

    fn write_buffered_moof(&mut self) {
        self.transform_moof();
        if let Some(data) = self.moof_data.as_ref() {
            self.out.extend_from_slice(&data[..self.moof_len]);
            self.out_pos += self.moof_len as u64;
        }
    }

    fn transform_moof(&mut self) {
        let Some(mut data) = self.moof_data.take() else {
            return;
        };
        let limit = self.moof_len;
        // moofData holds the complete moof box (header + payload). Descend into
        // its payload to reach the traf boxes (Java's helper intended this but
        // scanned top-level boxes, which never contain a top-level traf).
        let Some(moof_box) = mem_box(&data, limit, 0) else {
            self.moof_data = Some(data);
            return;
        };
        let moof_end = moof_box.payload_offset + moof_box.payload_len;
        let mut pos = moof_box.payload_offset;
        while let Some(box_) = mem_box(&data, moof_end, pos) {
            if box_.is_type(b"traf") {
                let traf_end = box_.payload_offset + box_.payload_len;
                let mut q = box_.payload_offset;
                let mut track_id: Option<u32> = None;
                let mut tfdt_version: Option<u8> = None;
                let mut tfdt_field_offset: Option<usize> = None;
                while let Some(sub) = mem_box(&data, traf_end, q) {
                    if sub.is_type(b"tfhd") {
                        if let Some(info) = read_tfhd(&data, &sub) {
                            track_id = Some(info.track_id);
                        }
                        let tfhd_flags = u32_at(&data, sub.payload_offset) & 0x00FF_FFFF;
                        if tfhd_flags & 0x01 != 0 {
                            let orig_base = i64_at(&data, sub.payload_offset + 8);
                            put_i64(
                                &mut data,
                                sub.payload_offset + 8,
                                self.moof_out_pos as i64
                                    + (orig_base - self.moof_stream_pos as i64),
                            );
                        } else {
                            let flags = u32_at(&data, sub.payload_offset) | 0x0002_0000;
                            put_u32(&mut data, sub.payload_offset, flags);
                        }
                    } else if sub.is_type(b"tfdt") && sub.payload_len >= 8 {
                        tfdt_version = Some(data[sub.payload_offset]);
                        tfdt_field_offset = Some(sub.payload_offset + 4);
                    }
                    if sub.size == 0 {
                        break;
                    }
                    q += sub.size as usize;
                }
                if let (Some(track_id), Some(field_offset), Some(version)) =
                    (track_id, tfdt_field_offset, tfdt_version)
                    && self.delta_seconds != 0.0
                    && let Some(&timescale) = self.track_timescales.get(&track_id)
                    && timescale > 0
                {
                    let delta_ticks = (self.delta_seconds * timescale as f64).round() as i64;
                    if delta_ticks != 0 {
                        if version == 1 {
                            let current = i64_at(&data, field_offset);
                            put_i64(&mut data, field_offset, current.wrapping_add(delta_ticks));
                        } else {
                            let shifted = u32_at(&data, field_offset) as i64 + delta_ticks;
                            if shifted <= 0xFFFF_FFFF {
                                put_u32(&mut data, field_offset, shifted as u32);
                            }
                        }
                    }
                }
            }
            if box_.size == 0 {
                break;
            }
            pos += box_.size as usize;
        }
        self.moof_data = Some(data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn mk_box(btype: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(btype);
        out.extend_from_slice(payload);
        out
    }

    fn ftyp() -> Vec<u8> {
        mk_box(b"ftyp", b"isom\0\0\0\0isom")
    }

    fn moov(timescale: u32) -> Vec<u8> {
        let mut tkhd_payload = vec![0u8; 24];
        tkhd_payload[12..16].copy_from_slice(&1u32.to_be_bytes());
        let tkhd = mk_box(b"tkhd", &tkhd_payload);
        let mut mdhd_payload = vec![0u8; 24];
        mdhd_payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        let mdhd = mk_box(b"mdhd", &mdhd_payload);
        let mut hdlr_payload = vec![0u8; 24];
        hdlr_payload[8..12].copy_from_slice(b"vide");
        let hdlr = mk_box(b"hdlr", &hdlr_payload);
        let mut mdia_payload = Vec::new();
        mdia_payload.extend_from_slice(&mdhd);
        mdia_payload.extend_from_slice(&hdlr);
        let mdia = mk_box(b"mdia", &mdia_payload);
        let mut trak_payload = Vec::new();
        trak_payload.extend_from_slice(&tkhd);
        trak_payload.extend_from_slice(&mdia);
        let trak = mk_box(b"trak", &trak_payload);
        mk_box(b"moov", &trak)
    }

    fn moof(track_id: u32, decode_ticks: u32, sample_duration: u32) -> Vec<u8> {
        let mut tfhd_payload = vec![0u8; 12];
        let flags: u32 = 0x0002_0008; // default-base-is-moof + default_sample_duration
        tfhd_payload[0..4].copy_from_slice(&flags.to_be_bytes());
        tfhd_payload[4..8].copy_from_slice(&track_id.to_be_bytes());
        tfhd_payload[8..12].copy_from_slice(&sample_duration.to_be_bytes());
        let tfhd = mk_box(b"tfhd", &tfhd_payload);
        let mut tfdt_payload = vec![0u8; 8];
        tfdt_payload[4..8].copy_from_slice(&decode_ticks.to_be_bytes());
        let tfdt = mk_box(b"tfdt", &tfdt_payload);
        let mut trun_payload = vec![0u8; 8];
        trun_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        let trun = mk_box(b"trun", &trun_payload);
        let mut traf_payload = Vec::new();
        traf_payload.extend_from_slice(&tfhd);
        traf_payload.extend_from_slice(&tfdt);
        traf_payload.extend_from_slice(&trun);
        let traf = mk_box(b"traf", &traf_payload);
        mk_box(b"moof", &traf)
    }

    fn sample_file() -> (std::path::PathBuf, u64, u64) {
        let mut data = Vec::new();
        data.extend_from_slice(&ftyp());
        data.extend_from_slice(&moov(1000));
        let first_moof = data.len() as u64;
        data.extend_from_slice(&moof(1, 0, 1000));
        data.extend_from_slice(&mk_box(b"mdat", &[1u8; 16]));
        let second_moof = data.len() as u64;
        data.extend_from_slice(&moof(1, 1000, 1000));
        data.extend_from_slice(&mk_box(b"mdat", &[2u8; 16]));
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!("jmedia-seg-fmp4-test-{nanos}.mp4"));
        let mut f = File::create(&path).expect("create test file");
        f.write_all(&data).expect("write test file");
        (path, first_moof, second_moof)
    }

    #[tokio::test]
    async fn walks_fragments_times_offsets_and_truncation() {
        let (path, first_moof, second_moof) = sample_file();
        assert_eq!(first_fragment_offset(&path).unwrap(), first_moof);
        assert_eq!(end_time_seconds(&path).unwrap(), 2.0);
        assert_eq!(
            last_fragment_info(&path).unwrap().unwrap().fragment_count,
            2
        );
        let info = last_fragment_info(&path).unwrap().unwrap();
        assert_eq!(info.track_id, 1);
        assert_eq!(info.timescale, 1000);
        assert_eq!(info.decode_time, 1000);
        assert_eq!(info.duration, 1000);
        assert_eq!(info.end_time_seconds, 2.0);

        assert_eq!(byte_offset_for_time(&path, 0.0).unwrap(), Some(first_moof));
        assert_eq!(byte_offset_for_time(&path, 0.5).unwrap(), Some(second_moof));
        assert_eq!(byte_offset_for_time(&path, 1.5).unwrap(), Some(second_moof));
        assert_eq!(byte_offset_for_time(&path, 3.0).unwrap(), None);
        assert_eq!(fragment_time_at(&path, first_moof).unwrap(), 0.0);
        assert_eq!(fragment_time_at(&path, second_moof).unwrap(), 1.0);
        assert_eq!(truncate_length_at_time(&path, 1.0).unwrap(), second_moof);
        let timescales = read_track_timescales(&path).unwrap();
        assert_eq!(timescales.get(&1), Some(&1000));
        let total = std::fs::File::open(&path)
            .unwrap()
            .metadata()
            .unwrap()
            .len();
        assert_eq!(complete_length(&path).unwrap(), total);

        // Truncating the file mid-way through the last mdat reports the start
        // of that incomplete box.
        let mdat_start = total - (8 + 16);
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(mdat_start + 5).unwrap();
        drop(f);
        assert_eq!(complete_length(&path).unwrap(), mdat_start);
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[tokio::test]
    async fn shifted_fragment_copy_adds_delta_to_tfdt() {
        let (path, _first, second) = sample_file();
        let total = std::fs::File::open(&path)
            .unwrap()
            .metadata()
            .unwrap()
            .len();
        let length = total - second;
        let timescales = read_track_timescales(&path).unwrap();
        let mut out = Vec::new();
        let written =
            copy_fragments_shifted(&path, second, length, 1.5, &timescales, &mut out, 0).unwrap();
        assert_eq!(written, length);
        // moof header 8 + traf header 8 + tfhd box 20 + tfdt header 8 + version/flags 4
        // => decode at 48..52
        let decode = u32::from_be_bytes([out[48], out[49], out[50], out[51]]);
        assert_eq!(decode, 2500);
        let _ = tokio::fs::remove_file(&path).await;
    }

    #[test]
    fn fragment_appender_drops_init_and_shifts_tfdt() {
        let mut timescales = HashMap::new();
        timescales.insert(1u32, 1000u32);
        let mut appender = FragmentAppender::new(2.0, timescales);
        let mut stream = Vec::new();
        stream.extend_from_slice(&ftyp());
        stream.extend_from_slice(&moov(1000));
        let moof_bytes = moof(1, 1000, 1000);
        stream.extend_from_slice(&moof_bytes);
        stream.extend_from_slice(&mk_box(b"mdat", &[3u8; 8]));
        appender.write(&stream);
        appender.finish();
        let out = appender.take_output();
        // init boxes dropped: output starts directly with the moof.
        assert_eq!(&out[4..8], b"moof");
        let decode = u32::from_be_bytes([out[48], out[49], out[50], out[51]]);
        assert_eq!(decode, 3000);
        assert_eq!(out.len(), moof_bytes.len() + 8 + 8);
    }
}
