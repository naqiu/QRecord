//! Video recording session: captured BGRA frames → NV12 → H.264 MFT → fMP4
//! fragments fsynced at every keyframe (`qrecord-mux::RecordingFile`).
//!
//! Timeline is derived from the capture timestamps, not from frame counts, so
//! dropped capture frames or a slow consumer stretch the sample durations
//! instead of speeding the recording up.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use qrecord_capture::FrameData;
use qrecord_mux::scan::scan_file;
use qrecord_mux::{AudioConfig, RecordingFile, Sample, VideoConfig};

use crate::audio::{
    AAC_FRAME_SAMPLES, AAC_LC_48K_STEREO_ASC, AUDIO_CHANNELS, AUDIO_RATE, AudioRecorder,
};
use crate::convert::{bgra_region_to_nv12, bgra_to_nv12};
use crate::encoder::{EncodedPacket, H264Encoder, VIDEO_TIMESCALE};

#[derive(Debug, Clone)]
pub struct RecordOptions {
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Keyframe interval in seconds. Also the maximum footage lost on a power cut.
    pub keyframe_s: u32,
    pub prefer_hardware: bool,
    /// Capture the default render endpoint (system audio) via WASAPI loopback.
    pub with_audio: bool,
    /// Also capture the default microphone and mix it into the recording.
    pub with_mic: bool,
    /// Write the microphone to this 48 kHz stereo PCM WAV instead of mixing it
    /// into the main AAC track. Samples use the same block clock as the video.
    pub mic_wav: Option<PathBuf>,
    /// Optional region to record, in source (monitor) pixels: `[x, y, w, h]`.
    /// The capture session still grabs the whole monitor; the crop happens in
    /// the BGRA→NV12 conversion so the encoder only receives the region.
    pub crop: Option<[u32; 4]>,
}

impl Default for RecordOptions {
    fn default() -> Self {
        Self {
            fps: 60,
            bitrate_kbps: 12_000,
            keyframe_s: 1,
            prefer_hardware: true,
            with_audio: true,
            with_mic: false,
            mic_wav: None,
            crop: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecordSummary {
    pub fmp4_path: PathBuf,
    pub frames_submitted: u64,
    pub packets_written: u64,
    pub fragments: u32,
    pub backend: String,
    pub bytes_written: u64,
    pub duration_secs: f64,
    pub audio_frames: u64,
    pub audio_error: Option<String>,
    /// Separate microphone track, if one was requested and written.
    pub mic_wav: Option<PathBuf>,
    pub mic_frames: u64,
    /// Mean wall time per frame spent in BGRA→NV12 and in the encoder.
    pub convert_ms_avg: f64,
    pub encode_ms_avg: f64,
}

pub struct VideoRecorder {
    encoder: H264Encoder,
    mux: Option<RecordingFile>,
    fmp4_path: PathBuf,
    journal_path: PathBuf,
    nv12: Vec<u8>,
    pending: Vec<Sample>,
    /// Output (encoded) dimensions.
    width: u32,
    height: u32,
    /// Captured monitor dimensions (source of the crop).
    src_width: u32,
    src_height: u32,
    /// Even-aligned crop `[x, y, w, h]` in source pixels, if recording a region.
    crop: Option<[u32; 4]>,
    fps: u32,
    nominal_dur_ticks: u32,
    frames_submitted: u64,
    packets_written: u64,
    fragments: u32,
    origin: Option<Instant>,
    /// Time spent paused: subtracted from captured timestamps so the recording
    /// timeline has no gap across a pause.
    timeline_offset: Duration,
    last_pts_ticks: u64,
    next_dts_ticks: u64,
    /// Presentation times (90 kHz ticks) of frames given to the encoder whose
    /// packets have not been emitted yet (decoder reorder buffer).
    submitted_pts: std::collections::VecDeque<u64>,
    bitrate_kbps: u32,
    keyframe_s: u32,
    fell_back_to_software: bool,
    backend_label: String,
    audio: Option<AudioRecorder>,
    mic_wav_path: Option<PathBuf>,
    mic_frames: u64,
    /// AAC frames harvested when audio capture is ended at stop time.
    final_audio: Vec<Vec<u8>>,
    audio_error_stored: Option<String>,
    pending_audio: Vec<Sample>,
    next_audio_dts: u64,
    audio_frames_written: u64,
    prof_convert_ns: u64,
    prof_encode_ns: u64,
    prof_frames: u64,
}

impl VideoRecorder {
    pub fn new(
        width: u32,
        height: u32,
        options: RecordOptions,
        fmp4_path: &Path,
        journal_path: &Path,
    ) -> Result<Self, String> {
        let fps = options.fps.max(1);
        // Crop is aligned to even coordinates so NV12 chroma pairs stay on the
        // same source pixels and the output has even dimensions.
        let crop = options.crop.map(|c| {
            let x = c[0] & !1;
            let y = c[1] & !1;
            let max_w = width.saturating_sub(x) & !1;
            let max_h = height.saturating_sub(y) & !1;
            [
                x,
                y,
                (c[2] & !1).min(max_w).max(2),
                (c[3] & !1).min(max_h).max(2),
            ]
        });
        let (out_w, out_h) = crop
            .map(|c| (c[2], c[3]))
            .unwrap_or((width & !1, height & !1));
        let encoder = H264Encoder::new(
            out_w,
            out_h,
            fps,
            options.bitrate_kbps,
            options.keyframe_s,
            options.prefer_hardware,
        )?;
        let backend_label = encoder.backend.clone();
        let audio = if options.with_audio || options.with_mic {
            match AudioRecorder::start(
                options.with_audio,
                options.with_mic,
                options.mic_wav.clone(),
                options.mic_wav.is_none(),
            ) {
                Ok(a) => Some(a),
                Err(e) => {
                    tracing::warn!("audio capture unavailable: {e}; recording video only");
                    None
                }
            }
        } else {
            None
        };
        Ok(Self {
            audio,
            mic_wav_path: options.mic_wav,
            mic_frames: 0,
            final_audio: Vec::new(),
            audio_error_stored: None,
            pending_audio: Vec::new(),
            next_audio_dts: 0,
            audio_frames_written: 0,
            prof_convert_ns: 0,
            prof_encode_ns: 0,
            prof_frames: 0,
            encoder,
            bitrate_kbps: options.bitrate_kbps,
            keyframe_s: options.keyframe_s,
            fell_back_to_software: false,
            backend_label,
            mux: None,
            fmp4_path: fmp4_path.to_path_buf(),
            journal_path: journal_path.to_path_buf(),
            nv12: Vec::new(),
            pending: Vec::new(),
            width: out_w,
            height: out_h,
            src_width: width,
            src_height: height,
            crop,
            fps,
            nominal_dur_ticks: (VIDEO_TIMESCALE / fps).max(1),
            frames_submitted: 0,
            packets_written: 0,
            fragments: 0,
            origin: None,
            timeline_offset: Duration::ZERO,
            last_pts_ticks: 0,
            next_dts_ticks: 0,
            submitted_pts: std::collections::VecDeque::new(),
        })
    }

    pub fn backend(&self) -> &str {
        &self.backend_label
    }

    /// Pause support: remove `paused` from the timeline of every frame captured
    /// after this call, so a paused recording continues without a time gap.
    pub fn add_timeline_offset(&mut self, paused: Duration) {
        self.timeline_offset += paused;
    }

    /// Pause support: drop audio frames accumulated while paused instead of
    /// writing them into the next fragment.
    pub fn discard_pending_audio(&mut self) {
        if let Some(audio) = &self.audio {
            let _ = audio.drain();
        }
    }

    /// Pause/resume capture in the audio thread so the separate mic WAV and the
    /// AAC track skip the paused interval exactly like the video timeline.
    pub fn set_audio_paused(&mut self, paused: bool) {
        if let Some(audio) = &self.audio {
            audio.set_paused(paused);
        }
    }

    /// Mute/unmute the microphone while recording (recording-bar button).
    pub fn set_mic_enabled(&mut self, enabled: bool) {
        if let Some(audio) = &self.audio {
            audio.set_mic_enabled(enabled);
        }
    }

    pub fn fmp4_path(&self) -> &Path {
        &self.fmp4_path
    }

    /// Output dimensions (what the encoder writes; equals the region size for
    /// region recordings).
    pub fn output_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Push one captured frame. Frames must match the captured monitor size.
    pub fn push_frame(&mut self, frame: &FrameData) -> Result<(), String> {
        if frame.width != self.src_width || frame.height != self.src_height {
            return Err(format!(
                "frame {}x{} does not match capture source {}x{}",
                frame.width, frame.height, self.src_width, self.src_height
            ));
        }
        let t0 = match self.origin {
            Some(t) => t,
            None => {
                let t = frame.captured_at;
                self.origin = Some(t);
                // Start audio capture on the same timeline instant as the
                // first video frame so A/V begin together and stay aligned.
                if let Some(audio) = &self.audio {
                    audio.begin();
                }
                t
            }
        };
        let elapsed = frame
            .captured_at
            .saturating_duration_since(t0)
            .saturating_sub(self.timeline_offset);
        let pts_100ns = elapsed.as_nanos() as i64 / 100;
        let dur_100ns = 10_000_000 / self.fps as i64;
        let pts_ticks =
            (elapsed.as_nanos() as u128 * VIDEO_TIMESCALE as u128 / 1_000_000_000) as u64;

        let t_convert = Instant::now();
        match self.crop {
            Some(c) => bgra_region_to_nv12(
                &frame.bgra,
                self.src_width,
                self.src_height,
                c[0],
                c[1],
                c[2],
                c[3],
                &mut self.nv12,
            )?,
            None => bgra_to_nv12(&frame.bgra, self.src_width, self.src_height, &mut self.nv12)?,
        }
        self.prof_convert_ns += t_convert.elapsed().as_nanos() as u64;
        let t_encode = Instant::now();
        let mut packets: Vec<EncodedPacket> = Vec::new();
        self.submitted_pts.push_back(pts_ticks);
        if let Err(e) = self
            .encoder
            .encode(&self.nv12, pts_100ns, dur_100ns, &mut packets)
        {
            // Hardware MFTs can configure successfully and still fail on the first
            // real frame (e.g. QSV refusing system-memory input without GPU
            // surfaces). Fall back to software before any packet is written.
            if self.packets_written == 0 && !self.fell_back_to_software {
                crate::encoder::note_hardware_encoder_failure();
                let soft = H264Encoder::new(
                    self.width,
                    self.height,
                    self.fps,
                    self.bitrate_kbps,
                    self.keyframe_s,
                    false,
                )?;
                self.backend_label = format!(
                    "{} (hardware failed: {e}; fell back to software)",
                    soft.backend
                );
                self.encoder = soft;
                self.fell_back_to_software = true;
                packets.clear();
                self.encoder
                    .encode(&self.nv12, pts_100ns, dur_100ns, &mut packets)?;
            } else {
                self.submitted_pts.pop_back();
                return Err(e);
            }
        }
        self.prof_encode_ns += t_encode.elapsed().as_nanos() as u64;
        self.prof_frames += 1;
        self.frames_submitted += 1;
        // Packets leave the encoder in decode order; each corresponds to the
        // oldest submitted frame not yet emitted.
        for pkt in packets {
            let frame_pts = self.submitted_pts.pop_front().unwrap_or(pts_ticks);
            self.append_packet(pkt, frame_pts)?;
        }
        Ok(())
    }

    fn append_packet(&mut self, pkt: EncodedPacket, pts_ticks: u64) -> Result<(), String> {
        if self.mux.is_none() {
            let Some(avcc) = self.encoder.avc_config() else {
                // Parameter sets not seen yet; nothing can be decoded before them.
                return Ok(());
            };
            let cfg = VideoConfig::new(self.width as u16, self.height as u16, avcc);
            let audio_cfg = self.audio.as_ref().map(|_| {
                AudioConfig::aac_lc(AUDIO_RATE, AUDIO_CHANNELS, AAC_LC_48K_STEREO_ASC.to_vec())
            });
            let mux = RecordingFile::create(
                &self.fmp4_path,
                &cfg,
                audio_cfg.as_ref(),
                Some(&self.journal_path),
            )
            .map_err(|e| format!("create {}: {e}", self.fmp4_path.display()))?;
            self.mux = Some(mux);
        }
        // Start a new fragment at every keyframe, and also whenever the current
        // fragment has accumulated one second of presentation time. Keyframes
        // are spaced in encoder frames, so on a slow machine (software encoder
        // below nominal fps) they arrive further apart in wall time; the
        // time-based boundary keeps the power-cut loss bound at ~1 s anyway.
        let pending_ticks: u64 = self.pending.iter().map(|s| s.duration as u64).sum();
        if !self.pending.is_empty() && (pkt.is_sync || pending_ticks >= VIDEO_TIMESCALE as u64) {
            self.flush_pending()?;
        }
        if self.pending.is_empty() && !pkt.is_sync && self.packets_written == 0 {
            return Ok(()); // the first fragment must begin with a keyframe
        }
        let duration: u32 = if self.packets_written == 0 {
            self.nominal_dur_ticks
        } else {
            pts_ticks
                .saturating_sub(self.last_pts_ticks)
                .clamp(1, VIDEO_TIMESCALE as u64 * 5) as u32
        };
        let dts = self.next_dts_ticks;
        let cts_offset =
            (pts_ticks as i64 - dts as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        self.pending.push(Sample {
            data: pkt.data,
            duration,
            dts,
            cts_offset,
            is_sync: pkt.is_sync,
        });
        self.last_pts_ticks = pts_ticks;
        self.next_dts_ticks += duration as u64;
        self.packets_written += 1;
        Ok(())
    }

    fn flush_pending(&mut self) -> Result<(), String> {
        if self.pending.is_empty() {
            return Ok(());
        }
        // Pull every AAC frame encoded since the previous fragment. Audio rides
        // in the same moof/mdat as the video GOP, so a power cut loses both
        // together and A/V can never drift apart.
        if let Some(audio) = &self.audio {
            for frame in audio.drain() {
                self.pending_audio.push(Sample {
                    data: frame,
                    duration: AAC_FRAME_SAMPLES,
                    dts: self.next_audio_dts,
                    cts_offset: 0,
                    is_sync: true,
                });
                self.next_audio_dts += AAC_FRAME_SAMPLES as u64;
                self.audio_frames_written += 1;
            }
        }
        let Some(mux) = self.mux.as_mut() else {
            return Ok(());
        };
        mux.write_fragment(&self.pending, &self.pending_audio)
            .map_err(|e| format!("write fragment: {e}"))?;
        self.pending.clear();
        self.pending_audio.clear();
        self.fragments += 1;
        Ok(())
    }

    /// Stop audio capture now (called as soon as Stop is requested, before the
    /// capture session teardown) so the mic WAV ends with the last video frame
    /// rather than after teardown / encoder flush latency.
    pub fn end_audio(&mut self) {
        if let Some(audio) = self.audio.take() {
            self.audio_error_stored = audio.failure();
            let (stats, frames) = audio.stop_and_drain();
            self.mic_frames = stats.mic_frames;
            self.final_audio = frames;
        }
    }

    /// Flush the encoder, write the last fragment, fsync and close.
    pub fn finish(mut self) -> Result<RecordSummary, String> {
        self.end_audio();
        let audio_error = self.audio_error_stored.clone();
        let final_audio = std::mem::take(&mut self.final_audio);
        let mut tail = Vec::new();
        let _ = self.encoder.flush(&mut tail);
        for pkt in tail {
            let pts = self
                .submitted_pts
                .pop_front()
                .unwrap_or(self.last_pts_ticks);
            self.append_packet(pkt, pts)?;
        }
        // Include the last encoded audio frames in the final fragment.
        for frame in final_audio {
            self.pending_audio.push(Sample {
                data: frame,
                duration: AAC_FRAME_SAMPLES,
                dts: self.next_audio_dts,
                cts_offset: 0,
                is_sync: true,
            });
            self.next_audio_dts += AAC_FRAME_SAMPLES as u64;
            self.audio_frames_written += 1;
        }
        self.flush_pending()?;
        let mut bytes_written = 0;
        if let Some(mux) = self.mux.take() {
            bytes_written = mux.bytes_written();
            mux.finish().map_err(|e| format!("finish mux: {e}"))?;
        }
        let duration_secs = scan_file(&self.fmp4_path)
            .map(|r| r.duration_secs())
            .unwrap_or(self.next_dts_ticks as f64 / VIDEO_TIMESCALE as f64);
        Ok(RecordSummary {
            fmp4_path: self.fmp4_path.clone(),
            frames_submitted: self.frames_submitted,
            packets_written: self.packets_written,
            fragments: self.fragments,
            backend: self.backend_label.clone(),
            bytes_written,
            duration_secs,
            audio_frames: self.audio_frames_written,
            audio_error,
            mic_wav: self.mic_wav_path.clone(),
            mic_frames: self.mic_frames,
            convert_ms_avg: self.prof_convert_ns as f64
                / 1_000_000.0
                / self.prof_frames.max(1) as f64,
            encode_ms_avg: self.prof_encode_ns as f64
                / 1_000_000.0
                / self.prof_frames.max(1) as f64,
        })
    }
}
