//! Recording controller for the UI: owns the capture/encode/mux pipeline on a
//! background thread, reports events to the view, and recovers unfinished
//! recordings at startup.
//!
//! Data path: `CaptureSession` (WGC, newest frame only) → `VideoRecorder`
//! (BGRA→NV12, H.264 MFT, fMP4 fragment + fsync per keyframe) → remux to MP4
//! in the output folder. Crash safety lives in `qrecord-mux`; this file only
//! orchestrates and never blocks the UI thread.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use qrecord_capture::session::{CaptureOptions, CaptureSession, CaptureTarget};
use qrecord_core::Config;
use qrecord_media::recorder::{RecordOptions, VideoRecorder};
use qrecord_mux::remux_to_mp4;
use qrecord_mux::scan::recover_in_place;

#[derive(Debug, Clone)]
pub struct FinishedInfo {
    pub mp4: PathBuf,
    pub name: String,
    pub duration_s: f64,
    pub frames: u64,
    pub backend: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone)]
pub enum RecordingEvent {
    Countdown {
        remaining_s: u32,
    },
    MicEnabled(bool),
    Started {
        backend: String,
        system_audio: bool,
        mic: bool,
        width: u32,
        height: u32,
    },
    Progress {
        frames: u64,
    },
    Paused(bool),
    Finished(FinishedInfo),
    Cancelled,
    Failed(String),
}

enum Command {
    Stop,
    SetPaused(bool),
    SetMic(bool),
}

/// Warn before starting when the output volume has less free space than this.
const MIN_FREE_BYTES: u64 = 100 * 1024 * 1024;
/// Stop and finalize cleanly when free space falls below this during recording.
const LOW_DISK_STOP_BYTES: u64 = 50 * 1024 * 1024;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        dir: *const u16,
        free: *mut u64,
        total: *mut u64,
        total_free: *mut u64,
    ) -> i32;
}

/// Free bytes available to the current user on the volume containing `dir`.
fn free_bytes(dir: &Path) -> Option<u64> {
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) };
    (ok != 0).then_some(free)
}

pub struct RecorderHandle {
    cmd: Sender<Command>,
    events: Receiver<RecordingEvent>,
}

impl RecorderHandle {
    pub fn stop(&self) {
        let _ = self.cmd.send(Command::Stop);
    }

    /// Pause or resume the running recording (no input is written while paused
    /// and the pause is cut out of the video and audio timelines).
    pub fn set_paused(&self, paused: bool) {
        let _ = self.cmd.send(Command::SetPaused(paused));
    }

    /// Mute/unmute the microphone for the rest of the recording.
    pub fn set_mic_enabled(&self, enabled: bool) {
        let _ = self.cmd.send(Command::SetMic(enabled));
    }

    /// Non-blocking: next event from the pipeline, if any.
    pub fn try_event(&self) -> Option<RecordingEvent> {
        self.events.try_recv().ok()
    }
}

/// Start a recording session on a background thread. Never blocks.
/// `region` is an optional `[x, y, w, h]` rectangle in the captured monitor's
/// physical pixels. `target` selects the primary monitor, a specific monitor
/// or a window; a monitor or window capture normally has `region = None`.
pub fn start_recording(
    output_dir: PathBuf,
    cfg: Config,
    region: Option<[u32; 4]>,
    target: CaptureTarget,
) -> RecorderHandle {
    let (cmd_tx, cmd_rx) = channel::<Command>();
    let (ev_tx, ev_rx) = channel::<RecordingEvent>();
    let spawn = std::thread::Builder::new()
        .name("qrecord.session".into())
        .spawn(move || {
            if let Err(e) = run(cmd_rx, &ev_tx, output_dir, cfg, region, target) {
                let _ = ev_tx.send(RecordingEvent::Failed(e));
            }
        });
    if let Err(e) = spawn {
        let (ev_tx, ev_rx) = channel::<RecordingEvent>();
        let _ = ev_tx.send(RecordingEvent::Failed(format!(
            "cannot start recording thread: {e}"
        )));
        // Receiver is kept alive in the handle below.
        let (cmd_tx, _cmd_rx) = channel::<Command>();
        return RecorderHandle {
            cmd: cmd_tx,
            events: ev_rx,
        };
    }
    RecorderHandle {
        cmd: cmd_tx,
        events: ev_rx,
    }
}

fn run(
    cmd_rx: Receiver<Command>,
    ev_tx: &Sender<RecordingEvent>,
    output_dir: PathBuf,
    cfg: Config,
    region: Option<[u32; 4]>,
    target: CaptureTarget,
) -> Result<(), String> {
    let inprogress = qrecord_core::paths::inprogress_dir(&output_dir);
    std::fs::create_dir_all(&inprogress)
        .map_err(|e| format!("create {}: {e}", inprogress.display()))?;
    // Pre-flight disk check: refuse before capturing rather than fail mid-file.
    if let Some(free) = free_bytes(&output_dir) {
        if free < MIN_FREE_BYTES {
            return Err(format!(
                "not enough disk space in {}: {:.0} MB free, at least {} MB needed",
                output_dir.display(),
                free as f64 / 1_048_576.0,
                MIN_FREE_BYTES / 1_048_576
            ));
        }
    }
    let stem = format!("Recording {}", qrecord_core::time::file_stamp());
    let fmp4 = inprogress.join(format!("{stem}.fmp4"));
    let journal = inprogress.join(format!("{stem}.qjournal"));
    let mp4 = output_dir.join(format!("{stem}.mp4"));
    // Separate microphone track (optional): written next to the fMP4 while
    // recording, then moved beside the finished MP4.
    let mic_wav = if cfg.audio.mic && cfg.audio.mic_separate {
        Some(inprogress.join(format!("{stem}.mic.wav")))
    } else {
        None
    };

    // Arm the capture session first: the first frame takes 200-400 ms, and the
    // countdown runs on top of that so the user's clip starts exactly on time.
    let session = CaptureSession::start(CaptureOptions {
        target,
        cursor: cfg.capture.cursor,
        ..Default::default()
    })
    .map_err(|e| format!("capture: {e}"))?;
    let t_arm = Instant::now();
    let mut armed = false;
    // A window capture's real frame size is only known from a delivered frame
    // (it differs from the window rect by the invisible DWM border), so keep
    // the first frame's dimensions to configure the encoder.
    let mut first_dims: Option<(u32, u32)> = None;
    while t_arm.elapsed() < Duration::from_secs(3) {
        if let Some(frame) = session.take_latest() {
            first_dims = Some((frame.width, frame.height));
            armed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if !armed {
        let _ = session.stop();
        return Err("no capture frame within 3 s".into());
    }

    let countdown = cfg.capture.countdown_s.min(10);
    for remaining in (1..=countdown).rev() {
        let _ = ev_tx.send(RecordingEvent::Countdown {
            remaining_s: remaining,
        });
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(1) {
            match cmd_rx.try_recv() {
                Ok(Command::Stop) | Err(TryRecvError::Disconnected) => {
                    let _ = session.stop();
                    let _ = ev_tx.send(RecordingEvent::Cancelled);
                    return Ok(());
                }
                Ok(Command::SetPaused(_)) | Ok(Command::SetMic(_)) => {}
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    // Window capture: use the delivered frame's dimensions, and crop any odd
    // edge pixel (H.264 needs even dimensions). Monitor capture uses the
    // monitor size; `region` is the user's selection, if any.
    let (w, h, region) = match target {
        CaptureTarget::Window(_) => {
            let (fw, fh) = first_dims.unwrap_or((session.width, session.height));
            let crop = region.or(Some([0, 0, fw & !1, fh & !1]));
            (fw, fh, crop)
        }
        _ => (session.width, session.height, region),
    };
    let opts = RecordOptions {
        fps: cfg.encoder.fps,
        bitrate_kbps: cfg.encoder.bitrate_kbps,
        keyframe_s: cfg.encoder.keyframe_s,
        prefer_hardware: cfg.encoder.backend != "software",
        with_audio: cfg.audio.system,
        with_mic: cfg.audio.mic,
        mic_wav,
        crop: region,
    };
    let mut recorder = VideoRecorder::new(w, h, opts, &fmp4, &journal)?;
    let (out_w, out_h) = recorder.output_size();
    let with_audio = cfg.audio.system || cfg.audio.mic;
    tracing::info!(
        "recording armed: target {:?}, source {}x{}, region {:?} -> {}x{}, audio system={} mic={}",
        target,
        w,
        h,
        region,
        out_w,
        out_h,
        cfg.audio.system,
        cfg.audio.mic
    );
    let _ = ev_tx.send(RecordingEvent::Started {
        backend: recorder.backend().to_string(),
        system_audio: cfg.audio.system,
        mic: cfg.audio.mic,
        width: out_w,
        height: out_h,
    });

    let t0 = Instant::now();
    let mut last_progress = Instant::now();
    let mut last_disk_check = Instant::now();
    let mut pushed = 0u64;
    let mut last_frame_at = Instant::now();
    let mut stop_requested = false;
    let mut stop_reason = "user";
    let mut paused = false;
    let mut paused_at: Option<Instant> = None;
    let mut paused_total = Duration::ZERO;
    while !stop_requested {
        loop {
            match cmd_rx.try_recv() {
                Ok(Command::Stop) | Err(TryRecvError::Disconnected) => {
                    stop_requested = true;
                    break;
                }
                Ok(Command::SetMic(enabled)) => {
                    recorder.set_mic_enabled(enabled);
                    let _ = ev_tx.send(RecordingEvent::MicEnabled(enabled));
                    tracing::info!("microphone {}", if enabled { "unmuted" } else { "muted" });
                }
                Ok(Command::SetPaused(p)) => {
                    if p && !paused {
                        paused = true;
                        paused_at = Some(Instant::now());
                        // The audio thread pauses itself, so AAC frames encoded
                        // before the pause stay queued and are written with the
                        // next fragment (no gap and no lost pre-pause audio).
                        recorder.set_audio_paused(true);
                        let _ = ev_tx.send(RecordingEvent::Paused(true));
                        tracing::info!("recording paused");
                    } else if !p && paused {
                        if let Some(t) = paused_at.take() {
                            let d = t.elapsed();
                            paused_total += d;
                            recorder.add_timeline_offset(d);
                        }
                        paused = false;
                        last_frame_at = Instant::now();
                        recorder.set_audio_paused(false);
                        let _ = ev_tx.send(RecordingEvent::Paused(false));
                        tracing::info!(
                            "recording resumed (paused {:.2} s)",
                            paused_total.as_secs_f64()
                        );
                    }
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if stop_requested {
            break;
        }
        if paused {
            // Swallow captured frames and encoded audio while paused so the
            // resumed file continues seamlessly from the last written sample.
            let _ = session.take_latest();
            if last_progress.elapsed() >= Duration::from_millis(250) {
                last_progress = Instant::now();
                let _ = ev_tx.send(RecordingEvent::Progress { frames: pushed });
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        // The frame captured during arming was discarded: start the timeline on
        // the first frame that arrives after the countdown.
        if let Some(frame) = session.take_latest() {
            last_frame_at = Instant::now();
            match recorder.push_frame(&frame) {
                Ok(()) => pushed += 1,
                Err(e) if pushed > 0 => {
                    // A captured window that resized, or an encoder that stopped
                    // accepting input: keep the footage recorded so far.
                    tracing::warn!(
                        "frame rejected after {pushed} frames ({e}); stopping and saving"
                    );
                    stop_reason = "source_changed_or_encoder_error";
                    break;
                }
                Err(e) => return Err(e),
            }
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
        if last_progress.elapsed() >= Duration::from_millis(250) {
            last_progress = Instant::now();
            let _ = ev_tx.send(RecordingEvent::Progress { frames: pushed });
        }
        // Never hang on a dead capture: stop and save what we have.
        if last_frame_at.elapsed() > Duration::from_secs(2) && pushed > 0 {
            tracing::warn!("capture stalled for 2 s; stopping recording");
            stop_reason = "capture_stalled";
            break;
        }
        // Low disk: finalize cleanly while there is still room for the
        // fragment metadata and the remuxed MP4 instead of failing a write.
        if last_disk_check.elapsed() >= Duration::from_secs(1) {
            last_disk_check = Instant::now();
            if let Some(free) = free_bytes(&output_dir) {
                if free < LOW_DISK_STOP_BYTES && pushed > 0 {
                    tracing::warn!(
                        "disk space low ({:.0} MB free); stopping recording and saving",
                        free as f64 / 1_048_576.0
                    );
                    stop_reason = "low_disk";
                    break;
                }
            }
        }
        if t0.elapsed() > Duration::from_secs(8 * 3600) {
            stop_reason = "max_duration";
            break;
        }
    }

    // End audio exactly at the stop request (before capture teardown latency)
    // so the separate mic WAV ends with the last video frame.
    recorder.end_audio();
    // Capture counters before stop() consumes the session; they go into the
    // telemetry sidecar next to the recording.
    let produced_frames = session.counters().frames();
    let replaced_frames = session.counters().replaced();
    let _ = session.stop();
    let wall_s = t0.elapsed().as_secs_f64();
    let summary = recorder.finish()?;
    let remux = remux_to_mp4(&summary.fmp4_path, &mp4).map_err(|e| {
        // Keep the fMP4 and journal on failure: the next launch recovers them.
        format!(
            "remux failed ({e}); footage kept at {}",
            summary.fmp4_path.display()
        )
    })?;
    let size_bytes = std::fs::metadata(&mp4)
        .map(|m| m.len())
        .unwrap_or(remux.bytes_written);
    let _ = std::fs::remove_file(&summary.fmp4_path);
    let _ = std::fs::remove_file(&journal);
    // Move the separate microphone WAV beside the video once the recording
    // finished successfully; on failure it stays in .inprogress.
    let mic_out = summary.mic_wav.as_ref().and_then(|src| {
        let dest = output_dir.join(src.file_name()?);
        match std::fs::rename(src, &dest) {
            Ok(()) => {
                tracing::info!("separate microphone track saved: {}", dest.display());
                Some(dest)
            }
            Err(e) => {
                tracing::warn!(
                    "could not move mic track {} to {}: {e}",
                    src.display(),
                    dest.display()
                );
                None
            }
        }
    });
    let name = mp4
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Recording.mp4")
        .to_string();
    // Telemetry sidecar (`<name>.json` beside the MP4): backend, drop counters,
    // fragment count and timing so a "it looked choppy" report is answerable.
    let backend_json = summary.backend.replace('\\', "\\\\").replace('"', "\\\"");
    let sidecar = format!(
        "{{\n  \"file\": \"{}\",\n  \"duration_s\": {:.3},\n  \"wall_s\": {:.3},\n  \"paused_s\": {:.3},\n  \"packets\": {},\n  \"fps\": {:.1},\n  \"fragments\": {},\n  \"audio_frames\": {},\n  \"audio_duration_s\": {:.3},\n  \"system_audio\": {},\n  \"mic\": {},\n  \"mic_separate\": {},\n  \"mic_file\": \"{}\",\n  \"mic_duration_s\": {:.3},\n  \"capture_frames_produced\": {},\n  \"capture_frames_replaced\": {},\n  \"convert_ms_avg\": {:.2},\n  \"encode_ms_avg\": {:.2},\n  \"size_bytes\": {},\n  \"stop_reason\": \"{}\",\n  \"backend\": \"{}\"\n}}\n",
        name.replace('"', "\\\""),
        remux.video_duration_secs,
        wall_s,
        paused_total.as_secs_f64(),
        summary.packets_written,
        summary.packets_written as f64 / remux.video_duration_secs.max(0.001),
        summary.fragments,
        summary.audio_frames,
        summary.audio_frames as f64 * qrecord_media::audio::AAC_FRAME_SAMPLES as f64
            / qrecord_media::audio::AUDIO_RATE as f64,
        with_audio && cfg.audio.system,
        cfg.audio.mic,
        cfg.audio.mic && cfg.audio.mic_separate,
        mic_out
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .replace('"', "\\\""),
        summary.mic_frames as f64 / qrecord_media::audio::AUDIO_RATE as f64,
        produced_frames,
        replaced_frames,
        summary.convert_ms_avg,
        summary.encode_ms_avg,
        size_bytes,
        stop_reason,
        backend_json
    );
    let sidecar_path = mp4.with_extension("json");
    if let Err(e) = std::fs::write(&sidecar_path, sidecar) {
        tracing::warn!("could not write sidecar {}: {e}", sidecar_path.display());
    }
    let video_fps = summary.packets_written as f64 / remux.video_duration_secs.max(0.001);
    let audio_secs = summary.audio_frames as f64 * qrecord_media::audio::AAC_FRAME_SAMPLES as f64
        / qrecord_media::audio::AUDIO_RATE as f64;
    tracing::info!(
        "recording saved: {name} ({:.2} s, {} frames = {:.1} fps, {} fragments, {} aac frames = {:.2} s, convert {:.2} ms + encode {:.2} ms per frame, backend {})",
        remux.video_duration_secs,
        summary.packets_written,
        video_fps,
        summary.fragments,
        summary.audio_frames,
        audio_secs,
        summary.convert_ms_avg,
        summary.encode_ms_avg,
        summary.backend
    );
    let _ = ev_tx.send(RecordingEvent::Finished(FinishedInfo {
        mp4,
        name,
        duration_s: remux.video_duration_secs,
        frames: summary.packets_written,
        backend: summary.backend,
        size_bytes,
    }));
    Ok(())
}

// ---------------------------------------------------------------------------
// Startup recovery
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RecoveredItem {
    pub name: String,
    pub mp4: PathBuf,
    pub duration_s: f64,
    pub fragments: usize,
    pub lost_bytes: u64,
    pub ok: bool,
    pub error: Option<String>,
}

/// Scan `output_dir/.inprogress` for unfinished recordings, truncate each to
/// the last complete fragment, and remux it next to the finished ones.
/// Runs at startup, off the UI thread.
pub fn recover_pending(output_dir: &Path) -> Vec<RecoveredItem> {
    let dir = qrecord_core::paths::inprogress_dir(output_dir);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.filter_map(|e| e.ok()) {
        let p = entry.path();
        if p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("fmp4"))
            != Some(true)
        {
            continue;
        }
        let stem = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Recovered")
            .to_string();
        let journal = p.with_extension("qjournal");
        let mp4 = output_dir.join(format!("{stem}.mp4"));
        match recover_in_place(&p) {
            Ok(rec) if !rec.report.fragments.is_empty() => match remux_to_mp4(&p, &mp4) {
                Ok(r) => {
                    let _ = std::fs::remove_file(&p);
                    let _ = std::fs::remove_file(&journal);
                    // Recovered video may have a separate microphone track.
                    let mic_src = p.with_extension("mic.wav");
                    if mic_src.exists() {
                        let dest = output_dir.join(
                            mic_src
                                .file_name()
                                .unwrap_or_else(|| std::ffi::OsStr::new("mic.wav")),
                        );
                        match std::fs::rename(&mic_src, &dest) {
                            Ok(()) => tracing::info!("recovered mic track: {}", dest.display()),
                            Err(e) => tracing::warn!(
                                "could not move recovered mic track {}: {e}",
                                mic_src.display()
                            ),
                        }
                    }
                    tracing::info!(
                        "recovered {} ({} fragments, {:.2} s, dropped {} tail bytes)",
                        stem,
                        rec.report.fragments.len(),
                        r.video_duration_secs,
                        rec.truncated
                    );
                    out.push(RecoveredItem {
                        name: stem,
                        mp4,
                        duration_s: r.video_duration_secs,
                        fragments: rec.report.fragments.len(),
                        lost_bytes: rec.truncated,
                        ok: true,
                        error: None,
                    });
                }
                Err(e) => {
                    tracing::error!("recovered {stem} but remux failed: {e}");
                    out.push(RecoveredItem {
                        name: stem,
                        mp4,
                        duration_s: rec.report.duration_secs(),
                        fragments: rec.report.fragments.len(),
                        lost_bytes: rec.truncated,
                        ok: false,
                        error: Some(format!("remux: {e}")),
                    });
                }
            },
            Ok(rec) => {
                // Nothing complete survived: clean up the empty leftovers.
                let _ = std::fs::remove_file(&p);
                let _ = std::fs::remove_file(&journal);
                let _ = std::fs::remove_file(p.with_extension("mic.wav"));
                tracing::warn!(
                    "unfinished recording {} had no complete fragment; discarded",
                    stem
                );
                out.push(RecoveredItem {
                    name: stem,
                    mp4,
                    duration_s: 0.0,
                    fragments: 0,
                    lost_bytes: rec.truncated,
                    ok: false,
                    error: Some("no complete fragment was saved".into()),
                });
            }
            Err(e) => {
                tracing::error!("recovery scan failed for {}: {e}", p.display());
                out.push(RecoveredItem {
                    name: stem,
                    mp4,
                    duration_s: 0.0,
                    fragments: 0,
                    lost_bytes: 0,
                    ok: false,
                    error: Some(e.to_string()),
                });
            }
        }
    }
    out
}
