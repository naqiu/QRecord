//! Fragmented MP4 writer.
//!
//! Layout produced:
//!
//! ```text
//! ftyp
//! moov  (init: mvhd, trak video, trak audio?, mvex/trex)
//! moof  (mfhd seq, traf video: tfhd/tfdt/trun, traf audio: tfhd/tfdt/trun)
//! mdat  (video samples, then audio samples)
//! moof / mdat ...        one pair per GOP / fragment
//! ```
//!
//! Every `tfhd` sets `default-base-is-moof`, so `trun.data_offset` is relative
//! to its own `moof`. No absolute file offset is ever stored in a fragment,
//! which is what lets the recovery scanner truncate the tail safely.

use std::io::{self, Write};

use crate::boxes::*;

pub const TRACK_VIDEO: u32 = 1;
pub const TRACK_AUDIO: u32 = 2;

#[derive(Debug, Clone)]
pub struct VideoConfig {
    pub width: u16,
    pub height: u16,
    /// Media timescale. 90 kHz is the MP4 convention for H.264.
    pub timescale: u32,
    /// Raw `AVCDecoderConfigurationRecord` (contents of the `avcC` box):
    /// SPS/PPS and profile information.
    pub avc_config: Vec<u8>,
}

impl VideoConfig {
    pub fn new(width: u16, height: u16, avc_config: Vec<u8>) -> Self {
        Self {
            width,
            height,
            timescale: 90_000,
            avc_config,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub channels: u16,
    /// AAC `AudioSpecificConfig` (2 bytes for AAC-LC).
    pub asc: Vec<u8>,
    pub max_bitrate: u32,
    pub avg_bitrate: u32,
    /// Media timescale, normally the sample rate (48 kHz).
    pub timescale: u32,
}

impl AudioConfig {
    pub fn aac_lc(sample_rate: u32, channels: u16, asc: Vec<u8>) -> Self {
        Self {
            sample_rate,
            channels,
            asc,
            max_bitrate: 192_000,
            avg_bitrate: 192_000,
            timescale: sample_rate,
        }
    }
}

/// One encoded sample (already compressed: an H.264 access unit or an AAC frame).
#[derive(Debug, Clone)]
pub struct Sample {
    pub data: Vec<u8>,
    /// Duration in the track's timescale units.
    pub duration: u32,
    /// Decode timestamp in the track's timescale units. For fragments the first
    /// sample's `dts` becomes `tfdt.baseMediaDecodeTime`.
    pub dts: u64,
    /// Presentation offset (PTS - DTS), signed. Zero when B-frames are disabled.
    pub cts_offset: i32,
    /// Keyframe / sync sample flag.
    pub is_sync: bool,
}

impl Sample {
    pub fn new(data: Vec<u8>, duration: u32, dts: u64, is_sync: bool) -> Self {
        Self {
            data,
            duration,
            dts,
            cts_offset: 0,
            is_sync,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragmentStats {
    pub seq: u32,
    pub moof_offset: u64,
    pub bytes: u64,
    pub video_samples: usize,
    pub audio_samples: usize,
}

// ---------------------------------------------------------------------------
// Serialization helpers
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
fn push_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// Expandable descriptor length (ISO 14496-1): 7 bits per byte, top bit = more.
fn push_desc_len(out: &mut Vec<u8>, mut len: usize) {
    let mut tmp = [0u8; 4];
    let mut n = 0;
    tmp[n] = (len & 0x7F) as u8;
    n += 1;
    len >>= 7;
    while len > 0 {
        tmp[n] = ((len & 0x7F) as u8) | 0x80;
        n += 1;
        len >>= 7;
    }
    for i in (0..n).rev() {
        out.push(tmp[i]);
    }
}

fn descriptor(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 5);
    out.push(tag);
    push_desc_len(&mut out, payload.len());
    out.extend_from_slice(payload);
    out
}

// ---------------------------------------------------------------------------
// Init segment: ftyp + moov
// ---------------------------------------------------------------------------

pub fn build_ftyp() -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(b"isom");
    push_u32(&mut p, 0x0000_0200);
    for brand in [b"isom", b"iso6", b"mp41", b"iso5", b"dash"] {
        p.extend_from_slice(brand);
    }
    let mut out = Vec::with_capacity(p.len() + 8);
    write_box(&mut out, BOX_FTYP, &p);
    out
}

fn mvhd(next_track_id: u32) -> Vec<u8> {
    let mut p = Vec::new();
    push_u32(&mut p, 0); // creation_time
    push_u32(&mut p, 0); // modification_time
    push_u32(&mut p, 1000); // timescale
    push_u32(&mut p, 0); // duration (fragmented: unknown here)
    push_u32(&mut p, 0x0001_0000); // rate 1.0
    push_u16(&mut p, 0x0100); // volume 1.0
    push_u16(&mut p, 0); // reserved
    push_u32(&mut p, 0); // reserved
    push_u32(&mut p, 0); // reserved
    p.extend_from_slice(&UNITY_MATRIX);
    for _ in 0..6 {
        push_u32(&mut p, 0); // pre_defined
    }
    push_u32(&mut p, next_track_id);
    let mut out = Vec::new();
    write_full_box(&mut out, BOX_MVHD, 0, 0, &p);
    out
}

fn tkhd(track_id: u32, duration: u32, width: u16, height: u16, audio: bool) -> Vec<u8> {
    let mut p = Vec::new();
    push_u32(&mut p, 0); // creation_time
    push_u32(&mut p, 0); // modification_time
    push_u32(&mut p, track_id);
    push_u32(&mut p, 0); // reserved
    push_u32(&mut p, duration); // in movie timescale
    push_u32(&mut p, 0); // reserved
    push_u32(&mut p, 0); // reserved
    push_u16(&mut p, 0); // layer
    push_u16(&mut p, 0); // alternate_group
    push_u16(&mut p, if audio { 0x0100 } else { 0 }); // volume
    push_u16(&mut p, 0); // reserved
    p.extend_from_slice(&UNITY_MATRIX);
    push_u32(&mut p, (width as u32) << 16);
    push_u32(&mut p, (height as u32) << 16);
    let mut out = Vec::new();
    write_full_box(&mut out, BOX_TKHD, 0, 0x0000_0007, &p);
    out
}

fn mdhd(timescale: u32, duration: u64) -> Vec<u8> {
    let mut p = Vec::new();
    push_u32(&mut p, 0); // creation_time
    push_u32(&mut p, 0); // modification_time
    push_u32(&mut p, timescale);
    push_u32(&mut p, duration as u32); // version 0; durations are < 2^32 ticks in practice
    push_u16(&mut p, 0x55C4); // language "und"
    push_u16(&mut p, 0); // pre_defined
    let mut out = Vec::new();
    write_full_box(&mut out, BOX_MDHD, 0, 0, &p);
    out
}

fn hdlr(handler: [u8; 4], name: &str) -> Vec<u8> {
    let mut p = Vec::new();
    push_u32(&mut p, 0); // pre_defined
    p.extend_from_slice(&handler);
    push_u32(&mut p, 0);
    push_u32(&mut p, 0);
    push_u32(&mut p, 0);
    p.extend_from_slice(name.as_bytes());
    p.push(0);
    let mut out = Vec::new();
    write_full_box(&mut out, BOX_HDLR, 0, 0, &p);
    out
}

fn dinf() -> Vec<u8> {
    let mut url = Vec::new();
    write_full_box(&mut url, BOX_URL, 0, 1, &[]); // self-contained
    let mut p = Vec::new();
    push_u32(&mut p, 1); // entry_count
    p.extend_from_slice(&url);
    let mut dref = Vec::new();
    write_full_box(&mut dref, BOX_DREF, 0, 0, &p);
    let mut out = Vec::new();
    write_box(&mut out, BOX_DINF, &dref);
    out
}

fn empty_stbl(stsd: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    // stsd: fullbox + entry_count + entries
    let mut stsd_payload = Vec::new();
    push_u32(&mut stsd_payload, 1);
    stsd_payload.extend_from_slice(stsd);
    let mut stsd_box = Vec::new();
    write_full_box(&mut stsd_box, BOX_STSD, 0, 0, &stsd_payload);
    p.extend_from_slice(&stsd_box);

    let mut b = Vec::new();
    write_full_box(&mut b, BOX_STTS, 0, 0, &0u32.to_be_bytes());
    p.extend_from_slice(&b);

    let mut b = Vec::new();
    write_full_box(&mut b, BOX_STSC, 0, 0, &0u32.to_be_bytes());
    p.extend_from_slice(&b);

    let mut sz = Vec::new();
    push_u32(&mut sz, 0); // sample_size (0 = per-sample table)
    push_u32(&mut sz, 0); // sample_count
    let mut b = Vec::new();
    write_full_box(&mut b, BOX_STSZ, 0, 0, &sz);
    p.extend_from_slice(&b);

    let mut b = Vec::new();
    write_full_box(&mut b, BOX_STCO, 0, 0, &0u32.to_be_bytes());
    p.extend_from_slice(&b);

    let mut out = Vec::new();
    write_box(&mut out, BOX_STBL, &p);
    out
}

fn avc1_entry(width: u16, height: u16, avc_config: &[u8]) -> Vec<u8> {
    let mut e = Vec::new();
    e.extend_from_slice(&[0u8; 6]); // reserved
    push_u16(&mut e, 1); // data_reference_index
    push_u16(&mut e, 0); // pre_defined
    push_u16(&mut e, 0); // reserved
    for _ in 0..3 {
        push_u32(&mut e, 0); // pre_defined
    }
    push_u16(&mut e, width);
    push_u16(&mut e, height);
    push_u32(&mut e, 0x0048_0000); // horizresolution 72 dpi
    push_u32(&mut e, 0x0048_0000); // vertresolution 72 dpi
    push_u32(&mut e, 0); // reserved
    push_u16(&mut e, 1); // frame_count
    e.extend_from_slice(&[0u8; 32]); // compressorname (first byte = length 0)
    push_u16(&mut e, 0x0018); // depth
    push_u16(&mut e, 0xFFFF); // pre_defined = -1
    let mut avcc = Vec::new();
    write_box(&mut avcc, BOX_AVCC, avc_config);
    e.extend_from_slice(&avcc);
    let mut out = Vec::new();
    write_box(&mut out, BOX_AVC1, &e);
    out
}

/// Public wrapper used by the remuxer to rebuild the same `avc1` sample entry.
pub(crate) fn avc1_entry_pub(width: u16, height: u16, avc_config: &[u8]) -> Vec<u8> {
    avc1_entry(width, height, avc_config)
}

/// Public wrapper used by the remuxer to rebuild the same `mp4a` sample entry.
pub(crate) fn mp4a_entry_pub(cfg: &AudioConfig) -> Vec<u8> {
    mp4a_entry(cfg)
}

fn esds_payload(asc: &[u8], max_bitrate: u32, avg_bitrate: u32) -> Vec<u8> {
    // DecoderSpecificInfo
    let dsi = descriptor(0x05, asc);
    // DecoderConfigDescriptor
    let mut dcd = Vec::new();
    dcd.push(0x40); // objectTypeIndication: MPEG-4 Audio
    dcd.push(0x15); // streamType=audio (5<<2) | upStream=0 | reserved=1
    dcd.extend_from_slice(&[0x00, 0x18, 0x00]); // bufferSizeDB (3 bytes)
    push_u32(&mut dcd, max_bitrate);
    push_u32(&mut dcd, avg_bitrate);
    dcd.extend_from_slice(&dsi);
    let dcd = descriptor(0x04, &dcd);
    // SLConfigDescriptor
    let sl = descriptor(0x06, &[0x02]);
    // ES_Descriptor
    let mut es = Vec::new();
    push_u16(&mut es, 1); // ES_ID
    es.push(0x00); // flags
    es.extend_from_slice(&dcd);
    es.extend_from_slice(&sl);
    descriptor(0x03, &es)
}

fn mp4a_entry(cfg: &AudioConfig) -> Vec<u8> {
    let mut e = Vec::new();
    e.extend_from_slice(&[0u8; 6]); // reserved
    push_u16(&mut e, 1); // data_reference_index
    e.extend_from_slice(&[0u8; 8]); // reserved
    push_u16(&mut e, cfg.channels);
    push_u16(&mut e, 16); // samplesize
    push_u16(&mut e, 0); // pre_defined
    push_u16(&mut e, 0); // reserved
    push_u32(&mut e, cfg.sample_rate.min(0xFFFF) << 16);
    let mut esds = Vec::new();
    write_full_box(
        &mut esds,
        BOX_ESDS,
        0,
        0,
        &esds_payload(&cfg.asc, cfg.max_bitrate, cfg.avg_bitrate),
    );
    e.extend_from_slice(&esds);
    let mut out = Vec::new();
    write_box(&mut out, BOX_MP4A, &e);
    out
}

fn video_trak(cfg: &VideoConfig) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&tkhd(TRACK_VIDEO, 0, cfg.width, cfg.height, false));

    // mdia
    let mut mdia = Vec::new();
    mdia.extend_from_slice(&mdhd(cfg.timescale, 0));
    mdia.extend_from_slice(&hdlr(*b"vide", "VideoHandler"));
    let mut minf = Vec::new();
    let mut vmhd = Vec::new();
    write_full_box(&mut vmhd, BOX_VMHD, 0, 1, &[0, 0, 0, 0, 0, 0, 0, 0]);
    minf.extend_from_slice(&vmhd);
    minf.extend_from_slice(&dinf());
    minf.extend_from_slice(&empty_stbl(&avc1_entry(
        cfg.width,
        cfg.height,
        &cfg.avc_config,
    )));
    let mut minf_box = Vec::new();
    write_box(&mut minf_box, BOX_MINF, &minf);
    mdia.extend_from_slice(&minf_box);
    let mut mdia_box = Vec::new();
    write_box(&mut mdia_box, BOX_MDIA, &mdia);
    p.extend_from_slice(&mdia_box);

    let mut out = Vec::new();
    write_box(&mut out, BOX_TRAK, &p);
    out
}

fn audio_trak(cfg: &AudioConfig) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&tkhd(TRACK_AUDIO, 0, 0, 0, true));

    let mut mdia = Vec::new();
    mdia.extend_from_slice(&mdhd(cfg.timescale, 0));
    mdia.extend_from_slice(&hdlr(*b"soun", "SoundHandler"));
    let mut minf = Vec::new();
    let mut smhd = Vec::new();
    write_full_box(&mut smhd, BOX_SMHD, 0, 0, &[0, 0, 0, 0]);
    minf.extend_from_slice(&smhd);
    minf.extend_from_slice(&dinf());
    minf.extend_from_slice(&empty_stbl(&mp4a_entry(cfg)));
    let mut minf_box = Vec::new();
    write_box(&mut minf_box, BOX_MINF, &minf);
    mdia.extend_from_slice(&minf_box);
    let mut mdia_box = Vec::new();
    write_box(&mut mdia_box, BOX_MDIA, &mdia);
    p.extend_from_slice(&mdia_box);

    let mut out = Vec::new();
    write_box(&mut out, BOX_TRAK, &p);
    out
}

fn trex(track_id: u32) -> Vec<u8> {
    let mut p = Vec::new();
    push_u32(&mut p, track_id);
    push_u32(&mut p, 1); // default_sample_description_index
    push_u32(&mut p, 0); // default_sample_duration
    push_u32(&mut p, 0); // default_sample_size
    push_u32(&mut p, 0); // default_sample_flags
    let mut out = Vec::new();
    write_full_box(&mut out, BOX_TREX, 0, 0, &p);
    out
}

/// Build the init segment (`ftyp` + `moov` with empty sample tables and `mvex`).
pub fn build_init_segment(video: &VideoConfig, audio: Option<&AudioConfig>) -> Vec<u8> {
    let mut moov_payload = Vec::new();
    moov_payload.extend_from_slice(&mvhd(if audio.is_some() { 3 } else { 2 }));
    moov_payload.extend_from_slice(&video_trak(video));
    if let Some(a) = audio {
        moov_payload.extend_from_slice(&audio_trak(a));
    }
    let mut mvex_payload = Vec::new();
    mvex_payload.extend_from_slice(&trex(TRACK_VIDEO));
    if audio.is_some() {
        mvex_payload.extend_from_slice(&trex(TRACK_AUDIO));
    }
    let mut mvex = Vec::new();
    write_box(&mut mvex, BOX_MVEX, &mvex_payload);
    moov_payload.extend_from_slice(&mvex);

    let mut out = build_ftyp();
    write_box(&mut out, BOX_MOOV, &moov_payload);
    out
}

// ---------------------------------------------------------------------------
// Fragments
// ---------------------------------------------------------------------------

fn video_traf_payload(samples: &[Sample], data_offset: u32) -> Vec<u8> {
    let mut pay = Vec::new();
    // tfhd
    let mut tfhd = Vec::new();
    push_u32(&mut tfhd, TRACK_VIDEO);
    write_full_box(&mut pay, BOX_TFHD, 0, TFHD_DEFAULT_BASE_IS_MOOF, &tfhd);

    // tfdt (version 1: 64-bit baseMediaDecodeTime)
    let mut tfdt = Vec::new();
    push_u64(&mut tfdt, samples.first().map(|s| s.dts).unwrap_or(0));
    write_full_box(&mut pay, BOX_TFDT, 1, 0, &tfdt);

    // trun version 1 so composition offsets are signed
    let flags = TRUN_DATA_OFFSET
        | TRUN_SAMPLE_DURATION
        | TRUN_SAMPLE_SIZE
        | TRUN_SAMPLE_FLAGS
        | TRUN_SAMPLE_CTS_OFFSET;
    let mut trun = Vec::new();
    push_u32(&mut trun, samples.len() as u32);
    push_u32(&mut trun, data_offset);
    for s in samples {
        push_u32(&mut trun, s.duration);
        push_u32(&mut trun, s.data.len() as u32);
        push_u32(
            &mut trun,
            if s.is_sync {
                SAMPLE_FLAGS_SYNC
            } else {
                SAMPLE_FLAGS_NON_SYNC
            },
        );
        push_i32(&mut trun, s.cts_offset);
    }
    write_full_box(&mut pay, BOX_TRUN, 1, flags, &trun);
    pay
}

fn audio_traf_payload(samples: &[Sample], data_offset: u32) -> Vec<u8> {
    let mut pay = Vec::new();
    let mut tfhd = Vec::new();
    push_u32(&mut tfhd, TRACK_AUDIO);
    write_full_box(&mut pay, BOX_TFHD, 0, TFHD_DEFAULT_BASE_IS_MOOF, &tfhd);

    let mut tfdt = Vec::new();
    push_u64(&mut tfdt, samples.first().map(|s| s.dts).unwrap_or(0));
    write_full_box(&mut pay, BOX_TFDT, 1, 0, &tfdt);

    let flags = TRUN_DATA_OFFSET | TRUN_SAMPLE_DURATION | TRUN_SAMPLE_SIZE;
    let mut trun = Vec::new();
    push_u32(&mut trun, samples.len() as u32);
    push_u32(&mut trun, data_offset);
    for s in samples {
        push_u32(&mut trun, s.duration);
        push_u32(&mut trun, s.data.len() as u32);
    }
    write_full_box(&mut pay, BOX_TRUN, 0, flags, &trun);
    pay
}

fn traf_box(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    write_box(&mut out, BOX_TRAF, payload);
    out
}

/// Size in bytes of the `moof` box for the given sample counts.
fn moof_size_for(video_samples: usize, audio_samples: usize) -> usize {
    let mut size = 8 + 16; // moof header + mfhd
    if video_samples > 0 {
        // traf header + tfhd(16) + tfdt(20) + trun(8 + 4 + 8 + 16*n)
        size += 8 + 16 + 20 + 20 + 16 * video_samples;
    }
    if audio_samples > 0 {
        size += 8 + 16 + 20 + 20 + 8 * audio_samples;
    }
    size
}

/// Build one `moof` + `mdat` pair. The returned bytes are self-contained: all
/// offsets inside are relative to the start of the returned buffer.
pub fn build_fragment(seq: u32, video: &[Sample], audio: &[Sample]) -> Vec<u8> {
    let video_payload_len: usize = video.iter().map(|s| s.data.len()).sum();
    let audio_payload_len: usize = audio.iter().map(|s| s.data.len()).sum();
    let mdat_payload_len = video_payload_len + audio_payload_len;
    let mdat_header_len = if mdat_payload_len as u64 + 8 > u32::MAX as u64 {
        16
    } else {
        8
    };

    let moof_size = moof_size_for(video.len(), audio.len());
    let video_data_offset = (moof_size + mdat_header_len) as u32;
    let audio_data_offset = (moof_size + mdat_header_len + video_payload_len) as u32;

    let mut moof_payload = Vec::new();
    let mut mfhd = Vec::new();
    push_u32(&mut mfhd, seq);
    write_full_box(&mut moof_payload, BOX_MFHD, 0, 0, &mfhd);
    if !video.is_empty() {
        moof_payload.extend_from_slice(&traf_box(&video_traf_payload(video, video_data_offset)));
    }
    if !audio.is_empty() {
        moof_payload.extend_from_slice(&traf_box(&audio_traf_payload(audio, audio_data_offset)));
    }

    let mut out = Vec::with_capacity(moof_size + mdat_header_len + mdat_payload_len);
    write_box(&mut out, BOX_MOOF, &moof_payload);
    debug_assert_eq!(out.len(), moof_size);

    // mdat (64-bit header only when a single fragment exceeds 4 GiB)
    if mdat_header_len == 16 {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&BOX_MDAT);
        out.extend_from_slice(&((mdat_payload_len as u64) + 16).to_be_bytes());
    } else {
        out.extend_from_slice(&(((mdat_payload_len as u64) + 8) as u32).to_be_bytes());
        out.extend_from_slice(&BOX_MDAT);
    }
    for s in video {
        out.extend_from_slice(&s.data);
    }
    for s in audio {
        out.extend_from_slice(&s.data);
    }
    out
}

/// Streaming writer over any `Write`. Sequence numbers start at 1.
pub struct Fmp4Writer<W: Write> {
    inner: W,
    next_seq: u32,
    bytes_written: u64,
    audio: bool,
}

impl<W: Write> Fmp4Writer<W> {
    /// Writes the init segment immediately. The caller is responsible for
    /// making the underlying sink durable (`sync_all` on a `File`) before the
    /// first fragment is written.
    pub fn new(mut inner: W, video: &VideoConfig, audio: Option<&AudioConfig>) -> io::Result<Self> {
        let init = build_init_segment(video, audio);
        inner.write_all(&init)?;
        Ok(Self {
            inner,
            next_seq: 1,
            bytes_written: init.len() as u64,
            audio: audio.is_some(),
        })
    }

    pub fn next_sequence(&self) -> u32 {
        self.next_seq
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn has_audio(&self) -> bool {
        self.audio
    }

    pub fn inner(&self) -> &W {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    /// Write one fragment. At least one video sample is required; audio may be
    /// empty. Returns stats including the fragment's offset in the stream.
    pub fn write_fragment(
        &mut self,
        video: &[Sample],
        audio: &[Sample],
    ) -> io::Result<FragmentStats> {
        if video.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a fragment needs at least one video sample",
            ));
        }
        if !audio.is_empty() && !self.audio {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "audio samples written to a video-only file",
            ));
        }
        let moof_offset = self.bytes_written;
        let bytes = build_fragment(self.next_seq, video, audio);
        self.inner.write_all(&bytes)?;
        let stats = FragmentStats {
            seq: self.next_seq,
            moof_offset,
            bytes: bytes.len() as u64,
            video_samples: video.len(),
            audio_samples: audio.len(),
        };
        self.bytes_written += bytes.len() as u64;
        self.next_seq += 1;
        Ok(stats)
    }

    /// Flush the underlying writer (does not fsync; the durability wrapper does).
    pub fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn fake_avcc() -> Vec<u8> {
        // Structurally valid AVCDecoderConfigurationRecord with tiny SPS/PPS.
        vec![
            0x01, 0x42, 0x00, 0x1F, 0xFF, 0xE1, 0x00, 0x08, 0x67, 0x42, 0x00, 0x1F, 0xAA, 0xBB,
            0xCC, 0xDD, 0x01, 0x00, 0x04, 0x68, 0xCE, 0x3C, 0x80,
        ]
    }

    pub fn video_cfg() -> VideoConfig {
        VideoConfig::new(1920, 1080, fake_avcc())
    }

    pub fn audio_cfg() -> AudioConfig {
        AudioConfig::aac_lc(48_000, 2, vec![0x11, 0x90])
    }

    fn sample(len: usize, dur: u32, dts: u64, sync: bool) -> Sample {
        Sample::new(vec![0xAB; len], dur, dts, sync)
    }

    #[test]
    fn init_segment_has_expected_boxes() {
        let init = build_init_segment(&video_cfg(), Some(&audio_cfg()));
        assert_eq!(&init[4..8], &BOX_FTYP);
        // top-level ftyp followed by moov spanning the rest
        let ftyp_size = u32::from_be_bytes([init[0], init[1], init[2], init[3]]) as usize;
        assert_eq!(&init[ftyp_size + 4..ftyp_size + 8], &BOX_MOOV);
        let moov_size = u32::from_be_bytes([
            init[ftyp_size],
            init[ftyp_size + 1],
            init[ftyp_size + 2],
            init[ftyp_size + 3],
        ]) as usize;
        assert_eq!(ftyp_size + moov_size, init.len());
    }

    #[test]
    fn fragment_offsets_are_consistent() {
        let video = vec![sample(100, 3000, 0, true), sample(50, 3000, 3000, false)];
        let audio = vec![sample(20, 1024, 0, true), sample(20, 1024, 1024, true)];
        let frag = build_fragment(7, &video, &audio);
        let moof_size = u32::from_be_bytes([frag[0], frag[1], frag[2], frag[3]]) as usize;
        assert_eq!(&frag[4..8], &BOX_MOOF);
        assert_eq!(&frag[moof_size + 4..moof_size + 8], &BOX_MDAT);
        let mdat_size = u32::from_be_bytes([
            frag[moof_size],
            frag[moof_size + 1],
            frag[moof_size + 2],
            frag[moof_size + 3],
        ]) as usize;
        assert_eq!(mdat_size, 8 + 100 + 50 + 20 + 20);
        assert_eq!(moof_size + mdat_size, frag.len());
    }

    #[test]
    fn writer_numbers_fragments_from_one() {
        let mut buf = Vec::new();
        {
            let mut w = Fmp4Writer::new(&mut buf, &video_cfg(), Some(&audio_cfg())).unwrap();
            for i in 0..3u32 {
                let v = vec![sample(64, 3000, i as u64 * 3000, true)];
                let a = vec![sample(16, 1024, i as u64 * 3072, true)];
                let s = w.write_fragment(&v, &a).unwrap();
                assert_eq!(s.seq, i + 1);
            }
            w.flush().unwrap();
        }
        assert!(!buf.is_empty());
    }
}
