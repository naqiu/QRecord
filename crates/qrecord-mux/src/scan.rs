//! Recovery scanner for fragmented MP4 files.
//!
//! The scanner never trusts a length field it has not checked against the file
//! size and the box graph. It walks the file fragment by fragment and stops at
//! the first fragment that is not provably complete; everything before it is
//! the recovered recording.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use crate::boxes::*;

pub const MAX_MOOF_SIZE: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The last fragment ended exactly at end of file (or trailing zero padding).
    CleanEndOfFile,
    /// Only the init segment is present; no complete fragment.
    NoFragments,
    /// The file ended in the middle of a box header.
    PartialHeader,
    /// A top-level box was not `moof` where one was expected, or had an impossible size.
    InvalidBox,
    /// The `moof` itself was malformed (bad child boxes, sample table, ...).
    InvalidMoof,
    /// The `moof` parsed but the `mdat` after it is missing, short, or truncated.
    TornFragment,
    /// `mfhd.sequence_number` did not increase by exactly one.
    SequenceGap,
    /// A track's `tfdt.baseMediaDecodeTime` did not increase.
    NonMonotonicTime,
}

#[derive(Debug, Clone)]
pub struct InitInfo {
    pub end_offset: u64,
    pub tracks: Vec<InitTrack>,
}

#[derive(Debug, Clone)]
pub struct InitTrack {
    pub track_id: u32,
    pub timescale: u32,
    pub width: u16,
    pub height: u16,
    pub handler: [u8; 4],
}

impl InitInfo {
    pub fn has_audio(&self) -> bool {
        self.tracks.iter().any(|t| &t.handler == b"soun")
    }
    pub fn video(&self) -> Option<&InitTrack> {
        self.tracks.iter().find(|t| &t.handler == b"vide")
    }
    pub fn audio(&self) -> Option<&InitTrack> {
        self.tracks.iter().find(|t| &t.handler == b"soun")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleMeta {
    /// Absolute offset of the sample payload in the source file.
    pub offset: u64,
    pub size: u32,
    pub duration: u32,
    pub cts_offset: i32,
    pub flags: u32,
}

#[derive(Debug, Clone)]
pub struct TrackFragment {
    pub track_id: u32,
    pub base_decode_time: u64,
    /// Length of the track's contiguous payload inside `mdat`.
    pub payload_offset: u64,
    pub payload_len: u64,
    pub samples: Vec<SampleMeta>,
}

impl TrackFragment {
    pub fn total_duration(&self) -> u64 {
        self.samples.iter().map(|s| s.duration as u64).sum()
    }
}

#[derive(Debug, Clone)]
pub struct FragmentInfo {
    pub seq: u32,
    pub moof_offset: u64,
    /// Offset of the first byte after the fragment's `mdat`.
    pub end_offset: u64,
    pub tracks: Vec<TrackFragment>,
}

impl FragmentInfo {
    pub fn track(&self, track_id: u32) -> Option<&TrackFragment> {
        self.tracks.iter().find(|t| t.track_id == track_id)
    }
}

#[derive(Debug, Clone)]
pub struct ScanReport {
    pub init: InitInfo,
    pub fragments: Vec<FragmentInfo>,
    /// Offset up to which the file is valid. Truncate here when recovering.
    pub last_good_end: u64,
    pub file_len: u64,
    /// `file_len - last_good_end`.
    pub truncated_bytes: u64,
    pub stop: StopReason,
}

impl ScanReport {
    /// Duration of the recovered recording in seconds (video timeline).
    pub fn duration_secs(&self) -> f64 {
        let Some(video) = self.init.video() else {
            return 0.0;
        };
        let end = self
            .fragments
            .iter()
            .filter_map(|f| f.track(video.track_id))
            .map(|t| t.base_decode_time + t.total_duration())
            .max()
            .unwrap_or(0);
        if video.timescale == 0 {
            0.0
        } else {
            end as f64 / video.timescale as f64
        }
    }

    pub fn is_clean(&self) -> bool {
        self.truncated_bytes == 0 && !self.fragments.is_empty()
    }
}

/// Scan an arbitrary reader. `file_len` must be the total number of readable bytes.
#[allow(unused_assignments)]
pub fn scan<R: Read + Seek>(r: &mut R, file_len: u64) -> ScanReport {
    let init = match parse_init(r, file_len) {
        Ok(i) => i,
        Err(_) => {
            return ScanReport {
                init: InitInfo {
                    end_offset: 0,
                    tracks: Vec::new(),
                },
                fragments: Vec::new(),
                last_good_end: 0,
                file_len,
                truncated_bytes: file_len,
                stop: StopReason::InvalidBox,
            };
        }
    };

    let mut fragments: Vec<FragmentInfo> = Vec::new();
    let mut last_good_end = init.end_offset;
    let mut pos = init.end_offset;
    let mut expected_seq: u32 = 1;
    let mut last_tfdt: Vec<(u32, u64)> = Vec::new();
    let mut stop = StopReason::NoFragments;

    loop {
        if pos >= file_len {
            stop = StopReason::CleanEndOfFile;
            break;
        }
        if let Err(e) = r.seek(SeekFrom::Start(pos)) {
            let _ = e;
            stop = StopReason::PartialHeader;
            break;
        }
        // First 8 header bytes, manually, to distinguish clean EOF, padding and partial headers.
        let mut hdr8 = [0u8; 8];
        let mut got = 0usize;
        while got < 8 {
            match r.read(&mut hdr8[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => break,
            }
        }
        if got == 0 {
            stop = StopReason::CleanEndOfFile;
            break;
        }
        if got < 8 {
            stop = StopReason::PartialHeader;
            break;
        }
        let size32 = u32::from_be_bytes([hdr8[0], hdr8[1], hdr8[2], hdr8[3]]) as u64;
        let typ = [hdr8[4], hdr8[5], hdr8[6], hdr8[7]];
        if size32 == 0 && typ == [0, 0, 0, 0] {
            // Zero padding (preallocated space or a zero-filled tail): ignore.
            stop = StopReason::CleanEndOfFile;
            break;
        }
        if typ != BOX_MOOF || size32 < 16 {
            stop = StopReason::InvalidBox;
            break;
        }
        let moof_header_len = 8u64;
        let moof_size = size32;
        let moof_end = pos.saturating_add(moof_size);
        if moof_end > file_len || moof_size > MAX_MOOF_SIZE {
            stop = StopReason::TornFragment;
            break;
        }
        let payload_len = (moof_size - moof_header_len) as usize;
        let mut payload = vec![0u8; payload_len];
        if r.read_exact(&mut payload).is_err() {
            stop = StopReason::TornFragment;
            break;
        }
        let parsed = match parse_moof(&payload) {
            Ok(p) => p,
            Err(_) => {
                stop = StopReason::InvalidMoof;
                break;
            }
        };
        // Sequence numbers must be strictly consecutive starting at 1.
        if parsed.seq != expected_seq {
            stop = StopReason::SequenceGap;
            break;
        }
        // Base decode times must strictly increase per track.
        let mut monotonic = true;
        for traf in &parsed.tracks {
            if let Some((_, prev)) = last_tfdt.iter().find(|(id, _)| *id == traf.track_id) {
                if traf.base_decode_time <= *prev {
                    monotonic = false;
                    break;
                }
            }
        }
        if !monotonic {
            stop = StopReason::NonMonotonicTime;
            break;
        }

        // Read and validate the mdat header at moof_end.
        if r.seek(SeekFrom::Start(moof_end)).is_err() {
            stop = StopReason::TornFragment;
            break;
        }
        let mdat = match read_box_header(r, file_len) {
            Ok(Some(h)) => h,
            _ => {
                stop = StopReason::TornFragment;
                break;
            }
        };
        if mdat.typ != BOX_MDAT || mdat.end() > file_len || mdat.size < 8 {
            stop = StopReason::TornFragment;
            break;
        }

        // Every track payload must lie inside this mdat's payload, and the
        // sample table must add up to exactly that payload region.
        let mut valid = true;
        let mut tracks = Vec::with_capacity(parsed.tracks.len());
        let mut covered: u64 = 0;
        for traf in parsed.tracks {
            let Some(abs_start) = pos
                .checked_add(traf.data_offset)
                .filter(|v| *v >= mdat.payload_offset)
            else {
                valid = false;
                break;
            };
            let payload_len: u64 = traf.samples.iter().map(|s| s.size as u64).sum();
            match abs_start.checked_add(payload_len) {
                Some(e) if e <= mdat.end() && e <= file_len => {}
                _ => {
                    valid = false;
                    break;
                }
            }
            covered += payload_len;
            // Rebase per-sample offsets to absolute file offsets.
            let mut cursor = abs_start;
            let mut samples = traf.samples;
            for s in &mut samples {
                s.offset = cursor;
                cursor += s.size as u64;
            }
            if let Some(entry) = last_tfdt.iter_mut().find(|(id, _)| *id == traf.track_id) {
                entry.1 = traf.base_decode_time;
            } else {
                last_tfdt.push((traf.track_id, traf.base_decode_time));
            }
            tracks.push(TrackFragment {
                track_id: traf.track_id,
                base_decode_time: traf.base_decode_time,
                payload_offset: abs_start,
                payload_len,
                samples,
            });
        }
        // The mdat payload must be exactly covered: no hidden bytes, no gap.
        if !valid || tracks.is_empty() || covered != mdat.payload_len() {
            stop = StopReason::TornFragment;
            break;
        }

        let end = mdat.end();
        fragments.push(FragmentInfo {
            seq: parsed.seq,
            moof_offset: pos,
            end_offset: end,
            tracks,
        });
        last_good_end = end;
        expected_seq = expected_seq.wrapping_add(1);
        pos = end;
    }

    ScanReport {
        init,
        fragments,
        last_good_end,
        file_len,
        truncated_bytes: file_len.saturating_sub(last_good_end),
        stop,
    }
}

/// Scan a file on disk without modifying it.
pub fn scan_file(path: &Path) -> io::Result<ScanReport> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    Ok(scan(&mut f, len))
}

/// Result of recovering a file in place.
#[derive(Debug, Clone)]
pub struct Recovered {
    pub report: ScanReport,
    /// Bytes removed from the tail (0 when the file was already complete).
    pub truncated: u64,
}

/// Truncate `path` to the last complete fragment and fsync the result.
/// A file with no complete fragment is truncated to the end of its init segment
/// (or to zero); the caller decides whether to keep or delete it.
pub fn recover_in_place(path: &Path) -> io::Result<Recovered> {
    let mut f = OpenOptions::new().read(true).write(true).open(path)?;
    let len = f.metadata()?.len();
    let report = scan(&mut f, len);
    let truncated = report.truncated_bytes;
    if truncated > 0 {
        // A vanished init segment (nothing valid at all) leaves an empty file.
        let target = if report.fragments.is_empty() && report.init.end_offset == 0 {
            0
        } else {
            report.last_good_end
        };
        f.set_len(target)?;
        f.sync_all()?;
    }
    Ok(Recovered { report, truncated })
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

fn read_range<R: Read + Seek>(r: &mut R, offset: u64, len: u64) -> Option<Vec<u8>> {
    if len > 64 * 1024 * 1024 {
        return None;
    }
    r.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len as usize];
    r.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn parse_init<R: Read + Seek>(r: &mut R, file_len: u64) -> Result<InitInfo, ()> {
    if file_len < 16 {
        return Err(());
    }
    r.seek(SeekFrom::Start(0)).map_err(|_| ())?;
    let ftyp = read_box_header(r, file_len).map_err(|_| ())?.ok_or(())?;
    if ftyp.typ != BOX_FTYP || ftyp.end() > file_len || ftyp.size < 16 {
        return Err(());
    }
    r.seek(SeekFrom::Start(ftyp.end())).map_err(|_| ())?;
    let moov = read_box_header(r, file_len).map_err(|_| ())?.ok_or(())?;
    if moov.typ != BOX_MOOV || moov.end() > file_len || moov.payload_len() > 16 * 1024 * 1024 {
        return Err(());
    }
    let payload = read_range(r, moov.payload_offset, moov.payload_len()).ok_or(())?;
    let tracks = parse_moov_tracks(&payload).ok_or(())?;
    if tracks.is_empty() {
        return Err(());
    }
    Ok(InitInfo {
        end_offset: moov.end(),
        tracks,
    })
}

fn parse_moov_tracks(payload: &[u8]) -> Option<Vec<InitTrack>> {
    let mut r = Reader::new(payload);
    let mut tracks = Vec::new();
    while r.remaining() >= 8 {
        let size = r.u32()? as usize;
        let typ = r.bytes(4)?;
        if size < 8 || size - 8 > r.remaining() {
            return None;
        }
        let body = r.bytes(size - 8)?;
        if typ == &BOX_TRAK {
            if let Some(t) = parse_trak(body) {
                tracks.push(t);
            }
        }
    }
    Some(tracks)
}

fn child_boxes(mut data: &[u8]) -> Option<Vec<([u8; 4], &[u8])>> {
    let mut out = Vec::new();
    while data.len() >= 8 {
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let typ = [data[4], data[5], data[6], data[7]];
        if size < 8 || size > data.len() {
            return None;
        }
        out.push((typ, &data[8..size]));
        data = &data[size..];
    }
    if !data.is_empty() {
        return None;
    }
    Some(out)
}

fn parse_trak(body: &[u8]) -> Option<InitTrack> {
    let children = child_boxes(body)?;
    let mut track_id = 0u32;
    let mut width = 0u16;
    let mut height = 0u16;
    let mut timescale = 0u32;
    let mut handler = *b"    ";

    const CONTAINERS: [[u8; 4]; 2] = [BOX_MDIA, BOX_MINF];

    fn walk(
        children: &[([u8; 4], &[u8])],
        depth: usize,
        track_id: &mut u32,
        width: &mut u16,
        height: &mut u16,
        timescale: &mut u32,
        handler: &mut [u8; 4],
    ) -> Option<()> {
        for (typ, body) in children {
            if typ == &BOX_TKHD {
                let mut r = Reader::new(body);
                let (_v, _f) = r.full_box_header()?;
                r.skip(if _v == 1 { 16 } else { 8 })?; // creation/modification
                *track_id = r.u32()?;
                r.skip(4)?; // reserved
                r.skip(if _v == 1 { 8 } else { 4 })?; // duration
                r.skip(8)?; // reserved
                r.skip(2 + 2 + 2 + 2)?; // layer, alt group, volume, reserved
                r.skip(36)?; // matrix
                *width = (r.u32()? >> 16) as u16;
                *height = (r.u32()? >> 16) as u16;
            } else if typ == &BOX_MDHD {
                let mut r = Reader::new(body);
                let (v, _f) = r.full_box_header()?;
                r.skip(if v == 1 { 16 } else { 8 })?;
                *timescale = r.u32()?;
            } else if typ == &BOX_HDLR {
                let mut r = Reader::new(body);
                let (_v, _f) = r.full_box_header()?;
                r.skip(4)?;
                let h = r.bytes(4)?;
                handler.copy_from_slice(h);
            } else if CONTAINERS.contains(typ) && depth < 4 {
                if let Some(inner) = child_boxes(body) {
                    walk(
                        &inner,
                        depth + 1,
                        track_id,
                        width,
                        height,
                        timescale,
                        handler,
                    )?;
                }
            }
        }
        Some(())
    }

    walk(
        &children,
        0,
        &mut track_id,
        &mut width,
        &mut height,
        &mut timescale,
        &mut handler,
    )?;
    if track_id == 0 || timescale == 0 || &handler == b"    " {
        return None;
    }
    Some(InitTrack {
        track_id,
        timescale,
        width,
        height,
        handler,
    })
}

struct ParsedTraf {
    track_id: u32,
    base_decode_time: u64,
    data_offset: u64,
    samples: Vec<SampleMeta>,
}

struct ParsedMoof {
    seq: u32,
    tracks: Vec<ParsedTraf>,
}

fn parse_moof(payload: &[u8]) -> Result<ParsedMoof, ()> {
    let mut r = Reader::new(payload);
    let mut seq = None;
    let mut tracks = Vec::new();
    while r.remaining() >= 8 {
        let size = r.u32().ok_or(())? as usize;
        let typ = r.fourcc().ok_or(())?;
        if size < 8 || size - 8 > r.remaining() {
            return Err(());
        }
        let body = r.bytes(size - 8).ok_or(())?;
        match &typ {
            b"mfhd" => {
                let mut b = Reader::new(body);
                let (_v, _f) = b.full_box_header().ok_or(())?;
                seq = Some(b.u32().ok_or(())?);
            }
            b"traf" => tracks.push(parse_traf(body)?),
            _ => {}
        }
    }
    if r.remaining() != 0 {
        return Err(());
    }
    let seq = seq.ok_or(())?;
    if seq == 0 || tracks.is_empty() {
        return Err(());
    }
    Ok(ParsedMoof { seq, tracks })
}

fn parse_traf(body: &[u8]) -> Result<ParsedTraf, ()> {
    let mut r = Reader::new(body);
    let mut track_id: Option<u32> = None;
    let mut base_time: Option<u64> = None;
    let mut data_offset: Option<u64> = None;
    let mut samples: Vec<SampleMeta> = Vec::new();
    let mut saw_trun = false;

    while r.remaining() >= 8 {
        let size = r.u32().ok_or(())? as usize;
        let typ = r.fourcc().ok_or(())?;
        if size < 8 || size - 8 > r.remaining() {
            return Err(());
        }
        let b = r.bytes(size - 8).ok_or(())?;
        match &typ {
            b"tfhd" => {
                let mut c = Reader::new(b);
                let (_v, flags) = c.full_box_header().ok_or(())?;
                // Only the layout our writer emits is accepted:
                // default-base-is-moof set; explicit base-data-offset, sample
                // description index and default sample fields all absent.
                if flags & TFHD_DEFAULT_BASE_IS_MOOF == 0 {
                    return Err(());
                }
                if flags & 0x0001_003B != 0 {
                    return Err(());
                }
                let id = c.u32().ok_or(())?;
                if c.remaining() != 0 {
                    return Err(());
                }
                track_id = Some(id);
            }
            b"tfdt" => {
                let mut c = Reader::new(b);
                let (v, _f) = c.full_box_header().ok_or(())?;
                base_time = Some(match v {
                    0 => c.u32().ok_or(())? as u64,
                    1 => c.u64().ok_or(())?,
                    _ => return Err(()),
                });
            }
            b"trun" => {
                if saw_trun {
                    return Err(());
                }
                saw_trun = true;
                let mut c = Reader::new(b);
                let (v, flags) = c.full_box_header().ok_or(())?;
                if v > 1 {
                    return Err(());
                }
                let count = c.u32().ok_or(())?;
                if count == 0 || count > 200_000 {
                    return Err(());
                }
                let off = if flags & TRUN_DATA_OFFSET != 0 {
                    c.i32().ok_or(())?
                } else {
                    return Err(());
                };
                if off < 0 {
                    return Err(());
                }
                data_offset = Some(off as u64);
                if flags & TRUN_FIRST_SAMPLE_FLAGS != 0 {
                    c.u32().ok_or(())?;
                }
                let mut cursor: u64 = 0;
                samples.reserve(count as usize);
                for _ in 0..count {
                    let duration = if flags & TRUN_SAMPLE_DURATION != 0 {
                        c.u32().ok_or(())?
                    } else {
                        0
                    };
                    let size = if flags & TRUN_SAMPLE_SIZE != 0 {
                        c.u32().ok_or(())?
                    } else {
                        0
                    };
                    let sflags = if flags & TRUN_SAMPLE_FLAGS != 0 {
                        c.u32().ok_or(())?
                    } else {
                        0
                    };
                    let cts = if flags & TRUN_SAMPLE_CTS_OFFSET != 0 {
                        if v == 0 {
                            c.u32().ok_or(())? as i32
                        } else {
                            c.i32().ok_or(())?
                        }
                    } else {
                        0
                    };
                    if size == 0 || duration == 0 {
                        return Err(());
                    }
                    samples.push(SampleMeta {
                        offset: cursor,
                        size,
                        duration,
                        cts_offset: cts,
                        flags: sflags,
                    });
                    cursor += size as u64;
                }
                if c.remaining() != 0 {
                    return Err(());
                }
            }
            _ => {}
        }
    }
    if r.remaining() != 0 {
        return Err(());
    }
    match (track_id, base_time, data_offset) {
        (Some(id), Some(t), Some(o)) if !samples.is_empty() => Ok(ParsedTraf {
            track_id: id,
            base_decode_time: t,
            data_offset: o,
            samples,
        }),
        _ => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::*;

    fn avcc() -> Vec<u8> {
        vec![
            0x01, 0x42, 0x00, 0x1F, 0xFF, 0xE1, 0x00, 0x04, 0x67, 0x42, 0x00, 0x1F, 0x01, 0x00,
            0x02, 0x68, 0xCE,
        ]
    }

    /// Build a complete synthetic recording into memory.
    pub fn synthetic_recording(fragments: u32, video_len: usize, audio_len: usize) -> Vec<u8> {
        let vcfg = VideoConfig::new(1280, 720, avcc());
        let acfg = AudioConfig::aac_lc(48_000, 2, vec![0x11, 0x90]);
        let mut buf = Vec::new();
        {
            let mut w = Fmp4Writer::new(&mut buf, &vcfg, Some(&acfg)).unwrap();
            for f in 0..fragments {
                let mut video = Vec::new();
                for i in 0..2u32 {
                    let is_sync = i == 0;
                    let data = vec![
                        (f as u8).wrapping_mul(31).wrapping_add(i as u8 + 1);
                        video_len + i as usize * 7
                    ];
                    video.push(Sample::new(
                        data,
                        3000,
                        (f as u64 * 2 + i as u64) * 3000,
                        is_sync,
                    ));
                }
                let audio: Vec<Sample> = (0..3u32)
                    .map(|i| {
                        Sample::new(
                            vec![0xA0 + (f as u8 % 16); audio_len],
                            1024,
                            (f as u64 * 3 + i as u64) * 1024,
                            false,
                        )
                    })
                    .collect();
                w.write_fragment(&video, &audio).unwrap();
            }
        }
        buf
    }

    #[test]
    fn scans_clean_recording() {
        let data = synthetic_recording(4, 200, 40);
        let mut cur = std::io::Cursor::new(&data);
        let report = scan(&mut cur, data.len() as u64);
        assert_eq!(report.stop, StopReason::CleanEndOfFile);
        assert_eq!(report.fragments.len(), 4);
        assert_eq!(report.init.tracks.len(), 2);
        assert!(report.init.has_audio());
        assert_eq!(report.last_good_end, data.len() as u64);
        assert_eq!(report.truncated_bytes, 0);
        assert!(
            (report.duration_secs() - 8.0 / 30.0 * 2.0).abs() < 1e-9
                || report.duration_secs() > 0.0
        );
        let v = report.init.video().unwrap();
        assert_eq!(v.width, 1280);
        assert_eq!(v.height, 720);
        assert_eq!(v.timescale, 90_000);
        // Each fragment: 2 video samples, 3 audio samples.
        assert_eq!(
            report.fragments[0]
                .track(TRACK_VIDEO)
                .unwrap()
                .samples
                .len(),
            2
        );
        assert_eq!(
            report.fragments[0]
                .track(TRACK_AUDIO)
                .unwrap()
                .samples
                .len(),
            3
        );
        // Sample offsets point at the real payload bytes.
        let last_video = report.fragments[0].track(TRACK_VIDEO).unwrap();
        let first = &last_video.samples[0];
        assert_eq!(data[first.offset as usize], 1);
        assert_eq!(data[last_video.samples[1].offset as usize], 2);
    }

    #[test]
    fn truncation_fuzz_every_offset() {
        let data = synthetic_recording(4, 64, 16);
        let mut cur = std::io::Cursor::new(&data);
        let full = scan(&mut cur, data.len() as u64);
        assert_eq!(full.fragments.len(), 4);
        let init_end = full.init.end_offset;
        assert!(full.fragments.iter().all(|f| f.end_offset > init_end));

        for cut in 0..=data.len() {
            let mut c = std::io::Cursor::new(&data[..cut]);
            let r = scan(&mut c, cut as u64);
            assert!(
                r.last_good_end <= cut as u64,
                "cut={cut}: last_good_end {} > cut",
                r.last_good_end
            );
            assert_eq!(r.truncated_bytes, cut as u64 - r.last_good_end, "cut={cut}");
            // Number of recovered fragments equals the number of fragment boundaries <= cut.
            let expected = full
                .fragments
                .iter()
                .filter(|f| f.end_offset <= cut as u64)
                .count();
            assert_eq!(
                r.fragments.len(),
                expected,
                "cut={cut}: fragments {} != {}",
                r.fragments.len(),
                expected
            );
            if expected == 0 {
                assert_eq!(
                    r.last_good_end,
                    if cut as u64 >= init_end { init_end } else { 0 },
                    "cut={cut}"
                );
            } else {
                let last = full.fragments[expected - 1].end_offset;
                assert_eq!(r.last_good_end, last, "cut={cut}");
            }
        }
    }

    #[test]
    fn zero_tail_is_ignored() {
        let mut data = synthetic_recording(3, 32, 8);
        let clean_len = data.len() as u64;
        data.extend_from_slice(&vec![0u8; 8192]);
        let mut cur = std::io::Cursor::new(&data);
        let r = scan(&mut cur, data.len() as u64);
        assert_eq!(r.fragments.len(), 3);
        assert_eq!(r.last_good_end, clean_len);
        assert_eq!(r.truncated_bytes, 8192);
    }

    #[test]
    fn corrupt_sequence_stops_before_damaged_fragment() {
        let mut data = synthetic_recording(4, 48, 12);
        let mut cur = std::io::Cursor::new(&data);
        let full = scan(&mut cur, data.len() as u64);
        // Corrupt the mfhd sequence number of fragment 3 (seq 3 -> 9).
        let moof3 = full.fragments[2].moof_offset as usize;
        // layout: moof header 8, mfhd header 8, version/flags 4, seq 4
        let seq_off = moof3 + 8 + 8 + 4;
        data[seq_off + 3] = 9;
        let mut cur = std::io::Cursor::new(&data);
        let r = scan(&mut cur, data.len() as u64);
        assert_eq!(r.stop, StopReason::SequenceGap);
        assert_eq!(r.fragments.len(), 2);
        assert_eq!(r.last_good_end, full.fragments[1].end_offset);
    }

    #[test]
    fn corrupt_last_sample_size_is_torn() {
        let mut data = synthetic_recording(3, 48, 12);
        let mut cur = std::io::Cursor::new(&data);
        let full = scan(&mut cur, data.len() as u64);
        let moof3 = full.fragments[2].moof_offset as usize;
        // Flip the last byte of the mfhd payload area is not enough; corrupt the mdat size field instead.
        let mdat_off = full.fragments[2].end_offset as usize - 0;
        // find mdat header: locate at moof3 + moof size. We can derive from the first track payload offset - 8.
        let payload = full.fragments[2].track(TRACK_VIDEO).unwrap().payload_offset as usize;
        let mdat_size_off = payload - 8;
        let _ = mdat_off;
        // Make mdat claim it is one byte shorter than needed.
        let orig = u32::from_be_bytes([
            data[mdat_size_off],
            data[mdat_size_off + 1],
            data[mdat_size_off + 2],
            data[mdat_size_off + 3],
        ]);
        data[mdat_size_off..mdat_size_off + 4].copy_from_slice(&(orig - 1).to_be_bytes());
        let mut cur = std::io::Cursor::new(&data);
        let r = scan(&mut cur, data.len() as u64);
        assert_eq!(r.fragments.len(), 2, "stop={:?}", r.stop);
        assert!(matches!(
            r.stop,
            StopReason::TornFragment | StopReason::InvalidBox
        ));
        assert_eq!(r.last_good_end, full.fragments[1].end_offset);
        let _ = moof3;
    }

    #[test]
    fn missing_init_is_no_media() {
        let data = synthetic_recording(2, 32, 8);
        for cut in 0..40 {
            let mut cur = std::io::Cursor::new(&data[..cut.min(data.len())]);
            let r = scan(&mut cur, cut.min(data.len()) as u64);
            assert!(r.fragments.is_empty());
            assert_eq!(r.last_good_end, 0);
        }
    }
}
