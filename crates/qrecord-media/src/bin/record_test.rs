//! End-to-end recording test binary.
//!
//! ```text
//! record-test record  [secs] [out.mp4] [fps]   capture → encode → fMP4 → remux → verify
//! record-test kill    [secs] [out.fmp4] [fps]  start recording, then die without finishing
//! record-test recover [in.fmp4] [out.mp4]      recover a killed recording and remux it
//! ```
//!
//! `record` is the M2 gate in executable form: real capture, real QSV/software
//! H.264 encode, real fMP4 fragments, remux and scan verification.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use qrecord_capture::session::{CaptureOptions, CaptureSession};
use qrecord_media::encoder::init_media;
use qrecord_media::recorder::{RecordOptions, VideoRecorder};
use qrecord_mux::remux_to_mp4;
use qrecord_mux::scan::{recover_in_place, scan_file};

fn work_dir() -> PathBuf {
    let dir = std::env::temp_dir().join("qrecord-test");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(|s| s.as_str()).unwrap_or("record");
    let res = match mode {
        "record" => cmd_record(&args),
        "kill" => cmd_kill(&args),
        "recover" => cmd_recover(&args),
        other => Err(format!("unknown mode '{other}' (record | kill | recover)")),
    };
    if let Err(e) = res {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

fn secs_arg(args: &[String], idx: usize) -> u64 {
    args.get(idx).and_then(|s| s.parse().ok()).unwrap_or(5)
}

fn run_recording(args: &[String], finish: bool) -> Result<(), String> {
    let secs = secs_arg(args, 2).clamp(1, 3600);
    let fps: u32 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(60);
    let default_name = if finish {
        "record-test.mp4"
    } else {
        "record-test.fmp4"
    };
    let out = args
        .get(3)
        .map(PathBuf::from)
        .unwrap_or_else(|| work_dir().join(default_name));
    let fmp4 = if finish {
        out.with_extension("fmp4")
    } else {
        out.clone()
    };
    let journal = fmp4.with_extension("qjournal");
    for p in [&fmp4, &journal] {
        let _ = std::fs::remove_file(p);
    }

    init_media()?;
    let session =
        CaptureSession::start(CaptureOptions::default()).map_err(|e| format!("capture: {e}"))?;
    let (w, h) = (session.width & !1, session.height & !1);
    println!(
        "capture : {} {}x{} @ {} Hz",
        session.monitor_name, w, h, session.refresh_hz
    );

    // Wait for the first frame to arm the encoder against real pixel dimensions.
    let t_arm = Instant::now();
    let mut first = None;
    while t_arm.elapsed() < Duration::from_secs(3) {
        if let Some(f) = session.take_latest() {
            first = Some(f);
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let Some(first) = first else {
        let _ = session.stop();
        return Err("no capture frame within 3 s".into());
    };

    let force_software = std::env::var("QRECORD_FORCE_SOFTWARE")
        .map(|v| v == "1")
        .unwrap_or(false);
    let audio_off = std::env::var("QRECORD_NO_AUDIO")
        .map(|v| v == "1")
        .unwrap_or(false);
    let with_system = !audio_off
        && std::env::var("QRECORD_NO_SYSTEM")
            .map(|v| v != "1")
            .unwrap_or(true);
    let with_mic = !audio_off
        && std::env::var("QRECORD_MIC")
            .map(|v| v == "1")
            .unwrap_or(false);
    // Optional region recording test: QRECORD_CROP="x,y,w,h" in monitor pixels.
    let crop = std::env::var("QRECORD_CROP").ok().and_then(|s| {
        let v: Vec<u32> = s.split(',').filter_map(|p| p.trim().parse().ok()).collect();
        if v.len() == 4 {
            Some([v[0], v[1], v[2], v[3]])
        } else {
            None
        }
    });
    let mic_separate = std::env::var("QRECORD_MIC_SEPARATE")
        .map(|v| v == "1")
        .unwrap_or(false);
    let mic_wav = (with_mic && mic_separate).then(|| out.with_extension("mic.wav"));
    let opts = RecordOptions {
        fps,
        bitrate_kbps: 12_000,
        keyframe_s: 1,
        prefer_hardware: !force_software,
        with_audio: with_system,
        with_mic,
        mic_wav,
        crop,
    };
    let mut recorder = VideoRecorder::new(w, h, opts, &fmp4, &journal)?;
    println!("encoder : {}", recorder.backend());
    let audio_desc = match (with_system, with_mic) {
        (true, true) => "system loopback + microphone (AAC-LC 48k stereo)",
        (true, false) => "system loopback (AAC-LC 48k stereo)",
        (false, true) => "microphone only (AAC-LC 48k stereo)",
        (false, false) => "disabled",
    };
    println!("audio   : {audio_desc}");
    if let Some(c) = crop {
        println!(
            "crop    : {}x{} at ({},{}) -> output {}x{}",
            c[2],
            c[3],
            c[0],
            c[1],
            recorder.output_size().0,
            recorder.output_size().1
        );
    }
    println!("target  : {} for {} s @ {} fps", fmp4.display(), secs, fps);

    let t0 = Instant::now();
    let mut pushed = 0u64;
    let mut push_time = Duration::ZERO;
    let mut push_max = Duration::ZERO;
    let mut last_report = Instant::now();
    let mut next_overwrite = Some(first);
    let kill_at = Duration::from_secs(secs);
    let mut last_frame_at = Instant::now();
    while t0.elapsed() < kill_at {
        let frame = match next_overwrite.take() {
            Some(f) => Some(f),
            None => session.take_latest(),
        };
        if let Some(frame) = frame {
            last_frame_at = Instant::now();
            let t_push = Instant::now();
            if let Err(e) = recorder.push_frame(&frame) {
                let _ = session.stop();
                return Err(format!("push_frame: {e}"));
            }
            let d = t_push.elapsed();
            push_time += d;
            push_max = push_max.max(d);
            pushed += 1;
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            last_report = Instant::now();
            println!(
                "  t={:.1}s pushed={} produced={} replaced={}",
                t0.elapsed().as_secs_f64(),
                pushed,
                session.counters().frames(),
                session.counters().replaced()
            );
        }
        // If the capture stalls for > 1.5 s, stop early instead of hanging.
        if last_frame_at.elapsed() > Duration::from_millis(1500) && pushed > 0 {
            break;
        }
    }

    if !finish {
        // Simulate a process kill / power cut: no finish(), no container trailer.
        println!(
            "KILL: exiting without finishing ({} frames pushed, {} ms since last frame)",
            pushed,
            last_frame_at.elapsed().as_millis()
        );
        std::process::exit(3);
    }

    recorder.end_audio();
    let stop_latency = session.stop();
    let el = t0.elapsed();
    println!(
        "captured: {} frames in {:.2} s ({:.1} fps), capture stop {:.0} ms",
        pushed,
        el.as_secs_f64(),
        pushed as f64 / el.as_secs_f64(),
        stop_latency.as_secs_f64() * 1000.0
    );
    if pushed > 0 {
        println!(
            "frame   : convert+encode avg {:.2} ms, max {:.2} ms",
            push_time.as_secs_f64() * 1000.0 / pushed as f64,
            push_max.as_secs_f64() * 1000.0
        );
    }
    let summary = recorder.finish()?;
    println!(
        "encoded : packets={} fragments={} bytes={} duration={:.2} s backend={}",
        summary.packets_written,
        summary.fragments,
        summary.bytes_written,
        summary.duration_secs,
        summary.backend
    );
    println!(
        "audio   : aac_frames={} error={:?}",
        summary.audio_frames, summary.audio_error
    );
    println!(
        "stages  : convert {:.2} ms avg, encode {:.2} ms avg",
        summary.convert_ms_avg, summary.encode_ms_avg
    );
    if let Some(path) = &summary.mic_wav {
        println!(
            "mic wav : {} ({:.2} s, {} sample frames)",
            path.display(),
            summary.mic_frames as f64 / 48_000.0,
            summary.mic_frames
        );
    }

    let report = scan_file(&summary.fmp4_path).map_err(|e| format!("scan: {e}"))?;
    println!(
        "scan    : fragments={} duration={:.2} s stop={:?} truncated={}",
        report.fragments.len(),
        report.duration_secs(),
        report.stop,
        report.truncated_bytes
    );
    let remux = remux_to_mp4(&summary.fmp4_path, &out).map_err(|e| format!("remux: {e}"))?;
    println!(
        "remux   : {} samples, video {:.2} s, audio={} bytes={} -> {}",
        remux.samples,
        remux.video_duration_secs,
        remux.has_audio,
        remux.bytes_written,
        out.display()
    );
    let final_scan = scan_file(&out).map_err(|e| format!("scan(out): {e}"))?;
    let _ = final_scan;
    println!("OK: {}", out.display());
    Ok(())
}

fn cmd_record(args: &[String]) -> Result<(), String> {
    run_recording(args, true)
}

fn cmd_kill(args: &[String]) -> Result<(), String> {
    run_recording(args, false)
}

fn cmd_recover(args: &[String]) -> Result<(), String> {
    let input = args
        .get(2)
        .map(PathBuf::from)
        .ok_or("recover needs an input .fmp4 path")?;
    let out = args
        .get(3)
        .map(PathBuf::from)
        .unwrap_or_else(|| input.with_extension("mp4"));
    recover_command(&input, &out)
}

fn recover_command(input: &Path, out: &Path) -> Result<(), String> {
    let rec = recover_in_place(input).map_err(|e| format!("recover: {e}"))?;
    println!(
        "recovered: {} fragments, {:.2} s, truncated {} bytes, stop was {:?}",
        rec.report.fragments.len(),
        rec.report.duration_secs(),
        rec.truncated,
        rec.report.stop
    );
    if rec.report.fragments.is_empty() {
        return Err("nothing recoverable".into());
    }
    let remux = remux_to_mp4(input, out).map_err(|e| format!("remux: {e}"))?;
    println!(
        "remux    : {} samples, video {:.2} s, bytes={} -> {}",
        remux.samples,
        remux.video_duration_secs,
        remux.bytes_written,
        out.display()
    );
    Ok(())
}
