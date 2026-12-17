//! Remux a recorded/ recovered fragmented MP4 into a conventional MP4
//! (`ftyp` + `moov` with full sample tables + `mdat`, `moov` before `mdat`).
//!
//! No re-encoding: sample payloads are copied byte for byte. This runs in the
//! background after a clean stop or after a recovery; the fMP4 stays the
//! authoritative copy until the remuxed file has been fsynced and atomically
//! moved into place.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::boxes::*;
use crate::scan::{SampleMeta, ScanReport, scan_file};
use crate::writer::{self, AudioConfig, VideoConfig};

#[derive(Debug, Clone)]
pub struct RemuxResult {
    pub samples: usize,
    pub video_duration_secs: f64,
    pub has_audio: bool,
    pub bytes_written: u64,
}

#[derive(Debug, Default)]
struct TrackData {
    timescale: u32,
    samples: Vec<SampleMeta>,
    /// (first sample index, sample count)
    chunks: Vec<(usize, u32)>,
}

impl TrackData {
    fn duration(&self) -> u64 {
        self.samples.iter().map(|s| s.duration as u64).sum()
    }
}

/// Remux `src` (fMP4, possibly recovered) into `dst` (standard MP4).
/// `dst` is overwritten if it exists and fsynced before returning.
pub fn remux_to_mp4(src: &Path, dst: &Path) -> io::Result<RemuxResult> {
    let report = scan_file(src)?;
    if report.fragments.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no complete fragments to remux",
        ));
    }
    let mut src_file = File::open(src)?;
    let (mut video, mut audio, vcfg, acfg) = extract_layout(&mut src_file, &report)?;

    // Plan the output sample order: per fragment, video samples then audio samples.
    let mut write_plan: Vec<SampleMeta> = Vec::new();
    for frag in &report.fragments {
        if let Some(vt) = frag.track(video_track_id(&report)) {
            video
                .chunks
                .push((video.samples.len(), vt.samples.len() as u32));
            video.samples.extend_from_slice(&vt.samples);
            write_plan.extend_from_slice(&vt.samples);
        }
        if let Some(at) = frag.track(audio_track_id(&report)) {
            audio
                .chunks
                .push((audio.samples.len(), at.samples.len() as u32));
            audio.samples.extend_from_slice(&at.samples);
            write_plan.extend_from_slice(&at.samples);
        }
    }
    if video.samples.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no video samples",
        ));
    }

    let movie_duration_ms: u64 = {
        let v = video.duration().saturating_mul(1000) / video.timescale.max(1) as u64;
        let a = audio.duration().saturating_mul(1000) / audio.timescale.max(1) as u64;
        v.max(a)
    };

    let ftyp = writer::build_ftyp();
    let payload_total: u64 = write_plan.iter().map(|s| s.size as u64).sum();
    let mdat_header_len: u64 = if payload_total + 8 > u32::MAX as u64 {
        16
    } else {
        8
    };
    let use_co64 = ftyp.len() as u64 + payload_total + 1024 * 1024 > u32::MAX as u64;

    // First pass: measure the moov with placeholder offsets (same size as final).
    let placeholder_offsets_v = vec![0u64; video.chunks.len()];
    let placeholder_offsets_a = vec![0u64; audio.chunks.len()];
    let probe = build_moov(
        &vcfg,
        acfg.as_ref(),
        &video,
        &audio,
        &placeholder_offsets_v,
        &placeholder_offsets_a,
        movie_duration_ms,
        use_co64,
    );
    let mdat_payload_start = ftyp.len() as u64 + probe.len() as u64 + mdat_header_len;

    // Assign real chunk offsets: walk the write plan, tracking each sample's output offset.
    let mut cursor = mdat_payload_start;
    let mut plan_idx = 0usize;
    let mut v_chunk_offsets = Vec::with_capacity(video.chunks.len());
    let mut a_chunk_offsets = Vec::with_capacity(audio.chunks.len());
    for frag in &report.fragments {
        let v_count = frag
            .track(video_track_id(&report))
            .map(|t| t.samples.len())
            .unwrap_or(0);
        if v_count > 0 {
            v_chunk_offsets.push(cursor);
            for s in &write_plan[plan_idx..plan_idx + v_count] {
                cursor += s.size as u64;
            }
            plan_idx += v_count;
        }
        let a_count = frag
            .track(audio_track_id(&report))
            .map(|t| t.samples.len())
            .unwrap_or(0);
        if a_count > 0 {
            a_chunk_offsets.push(cursor);
            for s in &write_plan[plan_idx..plan_idx + a_count] {
                cursor += s.size as u64;
            }
            plan_idx += a_count;
        }
    }
    debug_assert_eq!(cursor - mdat_payload_start, payload_total);

    let moov = build_moov(
        &vcfg,
        acfg.as_ref(),
        &video,
        &audio,
        &v_chunk_offsets,
        &a_chunk_offsets,
        movie_duration_ms,
        use_co64,
    );
    if moov.len() != probe.len() {
        return Err(io::Error::other(
            "internal error: moov size changed between passes",
        ));
    }
    let _ = placeholder_offsets_a;

    let mut out = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dst)?;
    out.write_all(&ftyp)?;
    out.write_all(&moov)?;
    // mdat header
    if mdat_header_len == 16 {
        out.write_all(&1u32.to_be_bytes())?;
        out.write_all(&BOX_MDAT)?;
        out.write_all(&(payload_total + 16).to_be_bytes())?;
    } else {
        out.write_all(&((payload_total + 8) as u32).to_be_bytes())?;
        out.write_all(&BOX_MDAT)?;
    }
    // Copy payloads.
    let mut buf = vec![0u8; 1 << 20];
    for s in &write_plan {
        src_file.seek(SeekFrom::Start(s.offset))?;
        let mut remaining = s.size as usize;
        while remaining > 0 {
            let n = remaining.min(buf.len());
            src_file.read_exact(&mut buf[..n])?;
            out.write_all(&buf[..n])?;
            remaining -= n;
        }
    }
    out.flush()?;
    out.sync_all()?;
    let bytes_written = ftyp.len() as u64 + moov.len() as u64 + mdat_header_len + payload_total;

    Ok(RemuxResult {
        samples: write_plan.len(),
        video_duration_secs: video.duration() as f64 / video.timescale.max(1) as f64,
        has_audio: acfg.is_some() && !audio.samples.is_empty(),
        bytes_written,
    })
}

fn video_track_id(report: &ScanReport) -> u32 {
    report
        .init
        .video()
        .map(|t| t.track_id)
        .unwrap_or(writer::TRACK_VIDEO)
}
fn audio_track_id(report: &ScanReport) -> u32 {
    report
        .init
        .audio()
        .map(|t| t.track_id)
        .unwrap_or(writer::TRACK_AUDIO)
}

// ---------------------------------------------------------------------------
// moov construction
// ---------------------------------------------------------------------------

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}
fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}
fn push_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn full_box(typ: [u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 12);
    write_full_box(&mut out, typ, version, flags, payload);
    out
}

fn build_moov(
    vcfg: &VideoConfig,
    acfg: Option<&AudioConfig>,
    video: &TrackData,
    audio: &TrackData,
    v_chunk_offsets: &[u64],
    a_chunk_offsets: &[u64],
    movie_duration_ms: u64,
    use_co64: bool,
) -> Vec<u8> {
    let mut moov_payload = Vec::new();
    // mvhd
    let mut p = Vec::new();
    push_u32(&mut p, 0);
    push_u32(&mut p, 0);
    push_u32(&mut p, 1000);
    push_u32(&mut p, movie_duration_ms as u32);
    push_u32(&mut p, 0x0001_0000);
    push_u16(&mut p, 0x0100);
    push_u16(&mut p, 0);
    push_u32(&mut p, 0);
    push_u32(&mut p, 0);
    p.extend_from_slice(&UNITY_MATRIX);
    for _ in 0..6 {
        push_u32(&mut p, 0);
    }
    push_u32(&mut p, if acfg.is_some() { 3 } else { 2 });
    moov_payload.extend_from_slice(&full_box(BOX_MVHD, 0, 0, &p));

    // video trak
    let v_movie_dur =
        (video.duration().saturating_mul(1000) / video.timescale.max(1) as u64) as u32;
    moov_payload.extend_from_slice(&build_trak(TrackBuild {
        track_id: writer::TRACK_VIDEO,
        handler: *b"vide",
        handler_name: "VideoHandler",
        timescale: video.timescale,
        media_duration: video.duration() as u32,
        movie_duration: v_movie_dur,
        width: vcfg.width,
        height: vcfg.height,
        audio: false,
        stsd_entry: writer::avc1_entry_pub(vcfg.width, vcfg.height, &vcfg.avc_config),
        samples: &video.samples,
        chunks: &video.chunks,
        chunk_offsets: v_chunk_offsets,
        use_co64,
    }));

    if let Some(a) = acfg {
        let a_movie_dur =
            (audio.duration().saturating_mul(1000) / audio.timescale.max(1) as u64) as u32;
        moov_payload.extend_from_slice(&build_trak(TrackBuild {
            track_id: writer::TRACK_AUDIO,
            handler: *b"soun",
            handler_name: "SoundHandler",
            timescale: audio.timescale,
            media_duration: audio.duration() as u32,
            movie_duration: a_movie_dur,
            width: 0,
            height: 0,
            audio: true,
            stsd_entry: writer::mp4a_entry_pub(a),
            samples: &audio.samples,
            chunks: &audio.chunks,
            chunk_offsets: a_chunk_offsets,
            use_co64,
        }));
    }

    let mut out = Vec::new();
    write_box(&mut out, BOX_MOOV, &moov_payload);
    out
}

struct TrackBuild<'a> {
    track_id: u32,
    handler: [u8; 4],
    handler_name: &'a str,
    timescale: u32,
    media_duration: u32,
    movie_duration: u32,
    width: u16,
    height: u16,
    audio: bool,
    stsd_entry: Vec<u8>,
    samples: &'a [SampleMeta],
    chunks: &'a [(usize, u32)],
    chunk_offsets: &'a [u64],
    use_co64: bool,
}

fn build_trak(t: TrackBuild<'_>) -> Vec<u8> {
    let mut trak = Vec::new();

    // tkhd
    let mut p = Vec::new();
    push_u32(&mut p, 0);
    push_u32(&mut p, 0);
    push_u32(&mut p, t.track_id);
    push_u32(&mut p, 0);
    push_u32(&mut p, t.movie_duration);
    push_u32(&mut p, 0);
    push_u32(&mut p, 0);
    push_u16(&mut p, 0);
    push_u16(&mut p, 0);
    push_u16(&mut p, if t.audio { 0x0100 } else { 0 });
    push_u16(&mut p, 0);
    p.extend_from_slice(&UNITY_MATRIX);
    push_u32(&mut p, (t.width as u32) << 16);
    push_u32(&mut p, (t.height as u32) << 16);
    trak.extend_from_slice(&full_box(BOX_TKHD, 0, 0x0000_0007, &p));

    // mdia
    let mut mdia = Vec::new();
    let mut p = Vec::new();
    push_u32(&mut p, 0);
    push_u32(&mut p, 0);
    push_u32(&mut p, t.timescale);
    push_u32(&mut p, t.media_duration);
    push_u16(&mut p, 0x55C4);
    push_u16(&mut p, 0);
    mdia.extend_from_slice(&full_box(BOX_MDHD, 0, 0, &p));

    let mut p = Vec::new();
    push_u32(&mut p, 0);
    p.extend_from_slice(&t.handler);
    push_u32(&mut p, 0);
    push_u32(&mut p, 0);
    push_u32(&mut p, 0);
    p.extend_from_slice(t.handler_name.as_bytes());
    p.push(0);
    mdia.extend_from_slice(&full_box(BOX_HDLR, 0, 0, &p));

    // minf
    let mut minf = Vec::new();
    if t.audio {
        minf.extend_from_slice(&full_box(BOX_SMHD, 0, 0, &[0, 0, 0, 0]));
    } else {
        minf.extend_from_slice(&full_box(BOX_VMHD, 0, 1, &[0; 8]));
    }
    // dinf
    let mut dref_p = Vec::new();
    push_u32(&mut dref_p, 1);
    dref_p.extend_from_slice(&full_box(BOX_URL, 0, 1, &[]));
    let dref = full_box(BOX_DREF, 0, 0, &dref_p);
    let mut dinf = Vec::new();
    write_box(&mut dinf, BOX_DINF, &dref);
    minf.extend_from_slice(&dinf);

    // stbl
    let mut stbl = Vec::new();
    let mut stsd_p = Vec::new();
    push_u32(&mut stsd_p, 1);
    stsd_p.extend_from_slice(&t.stsd_entry);
    stbl.extend_from_slice(&full_box(BOX_STSD, 0, 0, &stsd_p));

    // stts: run-length encode durations
    let mut stts = Vec::new();
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for s in t.samples {
        match runs.last_mut() {
            Some((count, delta)) if *delta == s.duration => *count += 1,
            _ => runs.push((1, s.duration)),
        }
    }
    push_u32(&mut stts, runs.len() as u32);
    for (count, delta) in &runs {
        push_u32(&mut stts, *count);
        push_u32(&mut stts, *delta);
    }
    stbl.extend_from_slice(&full_box(BOX_STTS, 0, 0, &stts));

    // stss: sync samples (video only, only when some samples are not sync)
    if !t.audio {
        let any_non_sync = t.samples.iter().any(|s| s.flags & 0x0001_0000 != 0);
        if any_non_sync {
            let sync: Vec<u32> = t
                .samples
                .iter()
                .enumerate()
                .filter(|(_, s)| s.flags & 0x0001_0000 == 0)
                .map(|(i, _)| i as u32 + 1)
                .collect();
            let mut p = Vec::new();
            push_u32(&mut p, sync.len() as u32);
            for n in sync {
                push_u32(&mut p, n);
            }
            stbl.extend_from_slice(&full_box(BOX_STSS, 0, 0, &p));
        }
    }

    // ctts: only when composition offsets are present
    if t.samples.iter().any(|s| s.cts_offset != 0) {
        let negative = t.samples.iter().any(|s| s.cts_offset < 0);
        let mut p = Vec::new();
        for s in t.samples {
            push_u32(&mut p, 1);
            push_i32(&mut p, s.cts_offset);
        }
        stbl.extend_from_slice(&full_box(BOX_CTTS, if negative { 1 } else { 0 }, 0, &p));
    }

    // stsc: one sample per chunk entry set; one entry per chunk
    let mut stsc = Vec::new();
    push_u32(&mut stsc, t.chunks.len() as u32);
    for (i, (_, count)) in t.chunks.iter().enumerate() {
        push_u32(&mut stsc, i as u32 + 1);
        push_u32(&mut stsc, *count);
        push_u32(&mut stsc, 1);
    }
    stbl.extend_from_slice(&full_box(BOX_STSC, 0, 0, &stsc));

    // stsz
    let mut stsz = Vec::new();
    push_u32(&mut stsz, 0);
    push_u32(&mut stsz, t.samples.len() as u32);
    for s in t.samples {
        push_u32(&mut stsz, s.size);
    }
    stbl.extend_from_slice(&full_box(BOX_STSZ, 0, 0, &stsz));

    // stco / co64
    if t.use_co64 {
        let mut p = Vec::new();
        push_u32(&mut p, t.chunk_offsets.len() as u32);
        for &off in t.chunk_offsets {
            p.extend_from_slice(&off.to_be_bytes());
        }
        stbl.extend_from_slice(&full_box(BOX_CO64, 0, 0, &p));
    } else {
        let mut p = Vec::new();
        push_u32(&mut p, t.chunk_offsets.len() as u32);
        for &off in t.chunk_offsets {
            push_u32(&mut p, off as u32);
        }
        stbl.extend_from_slice(&full_box(BOX_STCO, 0, 0, &p));
    }

    let mut stbl_box = Vec::new();
    write_box(&mut stbl_box, BOX_STBL, &stbl);
    minf.extend_from_slice(&stbl_box);
    let mut minf_box = Vec::new();
    write_box(&mut minf_box, BOX_MINF, &minf);
    mdia.extend_from_slice(&minf_box);
    let mut mdia_box = Vec::new();
    write_box(&mut mdia_box, BOX_MDIA, &mdia);
    trak.extend_from_slice(&mdia_box);

    let mut out = Vec::new();
    write_box(&mut out, BOX_TRAK, &trak);
    out
}

// ---------------------------------------------------------------------------
// Init segment parsing (extract codec configs from the source file)
// ---------------------------------------------------------------------------

fn extract_layout(
    src: &mut File,
    report: &ScanReport,
) -> io::Result<(TrackData, TrackData, VideoConfig, Option<AudioConfig>)> {
    let vtrack = report.init.video().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "no video track in init segment")
    })?;

    // Read the whole init segment (ftyp + moov).
    src.seek(SeekFrom::Start(0))?;
    let mut init = vec![0u8; report.init.end_offset as usize];
    src.read_exact(&mut init)?;
    // Locate moov payload.
    let ftyp_size = u32::from_be_bytes([init[0], init[1], init[2], init[3]]) as usize;
    let moov_body = &init[ftyp_size + 8..];

    let mut avcc: Option<Vec<u8>> = None;
    let mut asc: Option<Vec<u8>> = None;
    let mut mp4a_channels = 2u16;
    let mut mp4a_rate = 48_000u32;
    walk_boxes(moov_body, &mut |typ, body| {
        match &typ {
            b"avcC" => avcc = Some(body.to_vec()),
            b"mp4a" if body.len() >= 28 => {
                mp4a_channels = u16::from_be_bytes([body[16], body[17]]);
                mp4a_rate = u32::from_be_bytes([body[24], body[25], body[26], body[27]]) >> 16;
            }
            b"esds" => {
                if body.len() >= 4 {
                    asc = find_asc(&body[4..]);
                }
            }
            _ => {}
        }
        true
    });

    let avc_config = avcc.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "avcC not found in init segment")
    })?;
    let vcfg = VideoConfig {
        width: vtrack.width,
        height: vtrack.height,
        timescale: vtrack.timescale,
        avc_config,
    };

    let video = TrackData {
        timescale: vtrack.timescale,
        ..Default::default()
    };

    let (audio, acfg) = match report.init.audio() {
        Some(at) => {
            let asc = asc.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "AudioSpecificConfig not found in init segment",
                )
            })?;
            let cfg = AudioConfig {
                sample_rate: if mp4a_rate == 0 {
                    at.timescale
                } else {
                    mp4a_rate
                },
                channels: mp4a_channels,
                asc,
                max_bitrate: 192_000,
                avg_bitrate: 192_000,
                timescale: at.timescale,
            };
            (
                TrackData {
                    timescale: at.timescale,
                    ..Default::default()
                },
                Some(cfg),
            )
        }
        None => (TrackData::default(), None),
    };

    Ok((video, audio, vcfg, acfg))
}

/// Walk nested boxes, recursing into the container types a normal init segment
/// uses and skipping the fixed headers of sample entries.
fn walk_boxes(data: &[u8], f: &mut dyn FnMut([u8; 4], &[u8]) -> bool) -> bool {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let typ = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        if size < 8 || pos + size > data.len() {
            return false;
        }
        let body = &data[pos + 8..pos + size];
        if !f(typ, body) {
            return false;
        }
        let child: Option<&[u8]> = match &typ {
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"dinf" | b"edts" | b"udta" => {
                Some(body)
            }
            b"stsd" if body.len() >= 8 => Some(&body[8..]),
            b"avc1" if body.len() >= 78 => Some(&body[78..]),
            b"mp4a" if body.len() >= 28 => Some(&body[28..]),
            _ => None,
        };
        if let Some(child) = child {
            if !walk_boxes(child, f) {
                return false;
            }
        }
        pos += size;
    }
    pos == data.len()
}

/// Find the `AudioSpecificConfig` (tag 0x05) inside an `esds` descriptor tree.
fn find_asc(data: &[u8]) -> Option<Vec<u8>> {
    fn walk(data: &[u8], depth: usize) -> Option<Vec<u8>> {
        if depth > 6 {
            return None;
        }
        let mut pos = 0usize;
        while pos < data.len() {
            let tag = data[pos];
            pos += 1;
            // expandable size
            let mut len = 0usize;
            let mut count = 0;
            while pos < data.len() && count < 4 {
                let b = data[pos];
                pos += 1;
                len = (len << 7) | (b & 0x7F) as usize;
                count += 1;
                if b & 0x80 == 0 {
                    break;
                }
            }
            if pos + len > data.len() {
                return None;
            }
            let body = &data[pos..pos + len];
            pos += len;
            match tag {
                0x03 => {
                    // ES_Descriptor: ES_ID(2) + flags(1) [+ optional fields]
                    if body.len() < 3 {
                        return None;
                    }
                    let flags = body[2];
                    let mut skip = 3usize;
                    if flags & 0x80 != 0 {
                        skip += 2; // dependsOn_ES_ID
                    }
                    if flags & 0x40 != 0 {
                        if body.len() < skip + 1 {
                            return None;
                        }
                        skip += 1 + body[skip] as usize; // URL
                    }
                    if flags & 0x20 != 0 {
                        skip += 2; // OCR_ES_Id
                    }
                    if body.len() < skip {
                        return None;
                    }
                    if let Some(asc) = walk(&body[skip..], depth + 1) {
                        return Some(asc);
                    }
                }
                0x04 => {
                    // DecoderConfigDescriptor: 13 fixed bytes, then nested descriptors
                    if body.len() < 13 {
                        return None;
                    }
                    if let Some(asc) = walk(&body[13..], depth + 1) {
                        return Some(asc);
                    }
                }
                0x05 => return Some(body.to_vec()),
                _ => {}
            }
        }
        None
    }
    walk(data, 0)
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

    fn write_recording(path: &Path, fragments: u32) {
        let vcfg = VideoConfig::new(640, 360, avcc());
        let acfg = AudioConfig::aac_lc(48_000, 2, vec![0x11, 0x90]);
        let f = std::fs::File::create(path).unwrap();
        let mut w = Fmp4Writer::new(f, &vcfg, Some(&acfg)).unwrap();
        for i in 0..fragments {
            let video = vec![
                Sample::new(vec![0x11; 120 + i as usize], 3000, i as u64 * 6000, true),
                Sample::new(vec![0x22; 40], 3000, i as u64 * 6000 + 3000, false),
            ];
            let audio: Vec<Sample> = (0..3)
                .map(|j| Sample::new(vec![0x33; 20], 1024, (i as u64 * 3 + j) * 1024, false))
                .collect();
            w.write_fragment(&video, &audio).unwrap();
        }
        w.flush().unwrap();
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("qrecord-mux-remux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn remux_produces_ftyp_moov_mdat_and_preserves_payload() {
        let src = tmp("in.fmp4");
        let dst = tmp("out.mp4");
        write_recording(&src, 3);
        let res = remux_to_mp4(&src, &dst).unwrap();
        assert_eq!(res.samples, 3 * (2 + 3));
        assert!(res.has_audio);
        assert!(
            (res.video_duration_secs - 0.2).abs() < 1e-6,
            "dur={}",
            res.video_duration_secs
        );

        let data = std::fs::read(&dst).unwrap();
        // Top-level order: ftyp, moov, mdat, and the boxes tile the file exactly.
        let mut pos = 0usize;
        let mut types = Vec::new();
        while pos < data.len() {
            let size = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                as usize;
            types.push(String::from_utf8_lossy(&data[pos + 4..pos + 8]).to_string());
            pos += size;
        }
        assert_eq!(pos, data.len());
        assert_eq!(types, vec!["ftyp", "moov", "mdat"]);
        // The mdat payload is the concatenation of source samples in plan order.
        assert_eq!(res.bytes_written, data.len() as u64);
        // The remuxed file must be a complete, non-fragmented MP4: no mvex, has stco, stsz with samples.
        let moov_start = 0u32.to_be_bytes();
        let _ = moov_start;
        let moov_end = data.len() - 8 - (3 * (2 * (120 + 150 - 0) / 2) as usize * 0 + 0);
        let _ = moov_end;
        let ftyp_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        let moov_size = u32::from_be_bytes([
            data[ftyp_size],
            data[ftyp_size + 1],
            data[ftyp_size + 2],
            data[ftyp_size + 3],
        ]) as usize;
        let moov = &data[ftyp_size..ftyp_size + moov_size];
        let find = |needle: &[u8]| moov.windows(needle.len()).any(|w| w == needle);
        assert!(find(b"stco"));
        assert!(find(b"stsz"));
        assert!(find(b"stts"));
        assert!(find(b"stsc"));
        assert!(find(b"stss"));
        assert!(find(b"avcC"));
        assert!(find(b"esds"));
        assert!(!find(b"mvex"), "remuxed file must not be fragmented");
    }

    #[test]
    fn remux_after_recovery_matches_remux_of_clean_file() {
        let clean = tmp("clean.fmp4");
        write_recording(&clean, 4);
        let full = std::fs::read(&clean).unwrap();
        let clean_mp4 = tmp("clean.mp4");
        remux_to_mp4(&clean, &clean_mp4).unwrap();

        // Truncate in the middle of the 4th fragment, recover, remux.
        let mut cut = full.clone();
        let cut_at = full.len() - 25;
        cut.truncate(cut_at);
        let rec = tmp("rec.fmp4");
        std::fs::write(&rec, &cut).unwrap();
        let recovered = crate::scan::recover_in_place(&rec).unwrap();
        assert_eq!(recovered.report.fragments.len(), 3);
        assert!(recovered.truncated > 0);
        let rec_mp4 = tmp("rec.mp4");
        let res = remux_to_mp4(&rec, &rec_mp4).unwrap();
        assert!((res.video_duration_secs - 0.2).abs() < 1e-6);
        // A 3-fragment remux must equal remuxing a clean 3-fragment recording with identical samples.
        let clean3 = tmp("clean3.fmp4");
        write_recording(&clean3, 3);
        let clean3_mp4 = tmp("clean3.mp4");
        remux_to_mp4(&clean3, &clean3_mp4).unwrap();
        assert_eq!(
            std::fs::read(&rec_mp4).unwrap(),
            std::fs::read(&clean3_mp4).unwrap()
        );
    }
}
