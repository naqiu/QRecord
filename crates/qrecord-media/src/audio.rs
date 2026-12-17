//! System-audio recording: WASAPI loopback on the default render endpoint,
//! converted to 48 kHz stereo, encoded to raw AAC-LC frames by the Media
//! Foundation AAC encoder MFT. Runs on its own thread; the video recorder
//! drains encoded frames whenever it flushes a fragment.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    eCapture, eCommunications, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};

use crate::encoder::{init_media, mf_err};

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
/// One AAC-LC frame covers 1024 samples per channel.
pub const AAC_FRAME_SAMPLES: u32 = 1024;
/// AudioSpecificConfig for AAC-LC, 48 kHz, stereo: 00010 0011 0010 000 = 0x11 0x90.
pub const AAC_LC_48K_STEREO_ASC: [u8; 2] = [0x11, 0x90];

fn mft_enum_audio_aac() -> Result<Vec<IMFActivate>, String> {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Audio,
        guidSubtype: MFAudioFormat_AAC,
    };
    // Synchronous encoders only (Microsoft AAC Audio Encoder MFT); async MFTs
    // need an event pump we do not run for audio.
    let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
    let mut acts: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            flags,
            None,
            Some(&output),
            &mut acts,
            &mut count,
        )
    }
    .map_err(|e| mf_err("MFTEnumEx(audio)", e))?;
    let mut out = Vec::new();
    if !acts.is_null() {
        for i in 0..count as usize {
            if let Some(act) = unsafe { &*acts.add(i) } {
                out.push(act.clone());
            }
        }
        unsafe { CoTaskMemFree(Some(acts as *const core::ffi::c_void)) };
    }
    Ok(out)
}

struct AacEncoder {
    transform: IMFTransform,
    provides_samples: bool,
    cb_size: u32,
    next_pts_100ns: i64,
}

impl AacEncoder {
    fn new() -> Result<Self, String> {
        init_media()?;
        let mut last_err = String::new();
        for act in mft_enum_audio_aac()? {
            unsafe {
                let _ = act.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            }
            let Ok(transform) = (unsafe { act.ActivateObject::<IMFTransform>() }) else {
                continue;
            };
            match Self::configure(transform) {
                Ok(enc) => return Ok(enc),
                Err(e) => last_err = e,
            }
        }
        Err(format!("no usable AAC encoder MFT: {last_err}"))
    }

    fn configure(transform: IMFTransform) -> Result<Self, String> {
        unsafe {
            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            }
            // Output: raw AAC-LC, 48 kHz stereo, 192 kbps.
            let out_type =
                MFCreateMediaType().map_err(|e| mf_err("MFCreateMediaType(aac out)", e))?;
            let set_out = || -> Result<(), windows::core::Error> {
                out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
                out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)?;
                out_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
                out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // raw AAC frames
                out_type.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?; // AAC-LC
                Ok(())
            };
            set_out().map_err(|e| mf_err("build aac output type", e))?;
            transform
                .SetOutputType(0, &out_type, 0)
                .map_err(|e| mf_err("SetOutputType(aac)", e))?;

            // Input: 16-bit PCM, 48 kHz stereo.
            let in_type =
                MFCreateMediaType().map_err(|e| mf_err("MFCreateMediaType(aac in)", e))?;
            let set_in = || -> Result<(), windows::core::Error> {
                in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
                in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS as u32)?;
                in_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
                in_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * 4)?;
                Ok(())
            };
            set_in().map_err(|e| mf_err("build aac input type", e))?;
            transform
                .SetInputType(0, &in_type, 0)
                .map_err(|e| mf_err("SetInputType(aac)", e))?;

            let info = transform
                .GetOutputStreamInfo(0)
                .map_err(|e| mf_err("GetOutputStreamInfo(aac)", e))?;
            let provides = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| mf_err("aac BEGIN_STREAMING", e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| mf_err("aac START_OF_STREAM", e))?;
            Ok(Self {
                transform,
                provides_samples: provides,
                cb_size: info.cbSize.max(16 * 1024),
                next_pts_100ns: 0,
            })
        }
    }

    /// Encode exactly 1024 stereo samples (interleaved i16, 4096 bytes).
    fn encode(&mut self, pcm: &[i16], out: &mut Vec<Vec<u8>>) -> Result<(), String> {
        debug_assert_eq!(pcm.len(), AAC_FRAME_SAMPLES as usize * 2);
        unsafe {
            let buffer = MFCreateMemoryBuffer((pcm.len() * 2) as u32)
                .map_err(|e| mf_err("MFCreateMemoryBuffer(aac)", e))?;
            let mut ptr: *mut u8 = ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .map_err(|e| mf_err("lock aac input", e))?;
            ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, ptr, pcm.len() * 2);
            buffer.Unlock().map_err(|e| mf_err("unlock aac input", e))?;
            buffer
                .SetCurrentLength((pcm.len() * 2) as u32)
                .map_err(|e| mf_err("aac set len", e))?;
            let sample = MFCreateSample().map_err(|e| mf_err("MFCreateSample(aac)", e))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| mf_err("AddBuffer(aac)", e))?;
            // The AAC encoder rejects samples without a timestamp (0xC00D36C8).
            let dur_100ns: i64 = (AAC_FRAME_SAMPLES as i64 * 10_000_000) / AUDIO_RATE as i64;
            sample
                .SetSampleTime(self.next_pts_100ns)
                .map_err(|e| mf_err("aac SetSampleTime", e))?;
            sample
                .SetSampleDuration(dur_100ns)
                .map_err(|e| mf_err("aac SetSampleDuration", e))?;
            self.next_pts_100ns += dur_100ns;

            let mut res = self.transform.ProcessInput(0, &sample, 0);
            if let Err(e) = &res {
                if e.code() == MF_E_NOTACCEPTING {
                    self.drain(out)?;
                    res = self.transform.ProcessInput(0, &sample, 0);
                }
            }
            res.map_err(|e| mf_err("aac ProcessInput", e))?;
            self.drain(out)
        }
    }

    fn drain(&mut self, out: &mut Vec<Vec<u8>>) -> Result<(), String> {
        loop {
            let mut bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut ours: Option<IMFSample> = None;
            if !self.provides_samples {
                let buffer = unsafe { MFCreateMemoryBuffer(self.cb_size.max(16 * 1024)) }
                    .map_err(|e| mf_err("aac out buffer", e))?;
                let sample =
                    unsafe { MFCreateSample() }.map_err(|e| mf_err("aac out sample", e))?;
                unsafe { sample.AddBuffer(&buffer) }.map_err(|e| mf_err("aac AddBuffer out", e))?;
                bufs[0].pSample = ManuallyDrop::new(Some(sample.clone()));
                ours = Some(sample);
            }
            let mut status = 0u32;
            let res = unsafe { self.transform.ProcessOutput(0, &mut bufs, &mut status) };
            let produced = unsafe { ManuallyDrop::take(&mut bufs[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut bufs[0].pEvents) };
            match res {
                Ok(()) => {
                    if let Some(sample) = produced.or(ours) {
                        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
                            .map_err(|e| mf_err("aac ConvertToContiguousBuffer", e))?;
                        let mut ptr: *mut u8 = ptr::null_mut();
                        let mut len = 0u32;
                        unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }
                            .map_err(|e| mf_err("aac Lock(out)", e))?;
                        if !ptr.is_null() && len > 0 {
                            out.push(
                                unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec(),
                            );
                        }
                        let _ = unsafe { buffer.Unlock() };
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if std::env::var_os("QRECORD_AUDIO_DEBUG").is_some() {
                        eprintln!("aac: stream change");
                    }
                    continue;
                }
                Err(e) => return Err(mf_err("aac ProcessOutput", e)),
            }
        }
        Ok(())
    }
}

struct Shared {
    frames: Mutex<VecDeque<Vec<u8>>>,
    encoded: AtomicU64,
    bytes: AtomicU64,
    /// Set by the recorder when the first video frame fixes the timeline start;
    /// the audio thread starts its capture clients at that moment.
    begin: AtomicBool,
    /// Paused recording: drain and discard input, write neither AAC nor WAV, so
    /// the audio timeline has the same gap-free pause as the video.
    paused: AtomicBool,
    /// Stereo sample frames written to the separate microphone WAV.
    mic_frames: AtomicU64,
    /// Runtime mute toggle from the recording bar.
    mic_enabled: AtomicBool,
}

/// Progressive 16-bit PCM WAV writer for the separate microphone track. The
/// header sizes are refreshed every second, so a kill/power cut loses at most
/// the last second and leaves a playable WAV.
struct WavWriter {
    file: File,
    path: PathBuf,
    data_bytes: u64,
    synced_bytes: u64,
}

impl WavWriter {
    fn create(path: &Path) -> Result<Self, String> {
        let file = File::create(path).map_err(|e| format!("create {}: {e}", path.display()))?;
        let mut w = Self {
            file,
            path: path.to_path_buf(),
            data_bytes: 0,
            synced_bytes: 0,
        };
        w.write_header()
            .map_err(|e| format!("wav header {}: {e}", path.display()))?;
        Ok(w)
    }

    fn write_header(&mut self) -> std::io::Result<()> {
        let data = self.data_bytes.min(u32::MAX as u64 - 36) as u32;
        let mut h = [0u8; 44];
        h[0..4].copy_from_slice(b"RIFF");
        h[4..8].copy_from_slice(&(36 + data).to_le_bytes());
        h[8..12].copy_from_slice(b"WAVE");
        h[12..16].copy_from_slice(b"fmt ");
        h[16..20].copy_from_slice(&16u32.to_le_bytes());
        h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
        h[22..24].copy_from_slice(&AUDIO_CHANNELS.to_le_bytes());
        h[24..28].copy_from_slice(&AUDIO_RATE.to_le_bytes());
        h[28..32].copy_from_slice(&(AUDIO_RATE * 4).to_le_bytes());
        h[32..34].copy_from_slice(&(AUDIO_CHANNELS * 2).to_le_bytes());
        h[34..36].copy_from_slice(&16u16.to_le_bytes());
        h[36..40].copy_from_slice(b"data");
        h[40..44].copy_from_slice(&data.to_le_bytes());
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&h)?;
        self.file.seek(SeekFrom::End(0))?;
        Ok(())
    }

    fn write_block(&mut self, samples: &[i16]) -> std::io::Result<()> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.file.write_all(&bytes)?;
        self.data_bytes += bytes.len() as u64;
        // ~1 s of 48 kHz stereo 16-bit audio: refresh sizes and flush to disk.
        if self.data_bytes - self.synced_bytes >= (AUDIO_RATE as u64) * 4 {
            self.write_header()?;
            self.file.flush()?;
            let _ = self.file.sync_data();
            self.synced_bytes = self.data_bytes;
        }
        Ok(())
    }

    fn finish(mut self) {
        if let Err(e) = self.write_header().and_then(|_| self.file.flush()) {
            tracing::warn!("could not finalize mic WAV {}: {e}", self.path.display());
        }
        let _ = self.file.sync_all();
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AudioStats {
    pub frames: u64,
    pub bytes: u64,
    /// Stereo sample frames written to the separate microphone WAV.
    pub mic_frames: u64,
}

/// Loopback capture + AAC encode thread.
pub struct AudioRecorder {
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
    pub endpoint: String,
    pub failure: Arc<Mutex<Option<String>>>,
}

impl AudioRecorder {
    /// Start the audio capture thread. `with_system` captures the default render
    /// endpoint through WASAPI loopback, `with_mic` captures the default
    /// microphone; either or both may be enabled. Both are mixed into the same
    /// 48 kHz stereo AAC-LC stream.
    pub fn start(
        with_system: bool,
        with_mic: bool,
        mic_wav: Option<PathBuf>,
        mix_mic: bool,
    ) -> Result<Self, String> {
        init_media()?;
        let shared = Arc::new(Shared {
            frames: Mutex::new(VecDeque::new()),
            encoded: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            begin: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            mic_frames: AtomicU64::new(0),
            mic_enabled: AtomicBool::new(with_mic),
        });
        let running = Arc::new(AtomicBool::new(true));
        let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let endpoint = match (with_system, with_mic) {
            (true, true) => "system loopback + microphone",
            (true, false) => "default render endpoint (loopback)",
            (false, true) => "default microphone",
            (false, false) => "none",
        }
        .to_string();

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
        let (s, r, f) = (shared.clone(), running.clone(), failure.clone());
        let join = std::thread::Builder::new()
            .name("qrecord.audio".into())
            .spawn(move || {
                if let Err(e) = audio_thread(
                    s,
                    r,
                    f.clone(),
                    with_system,
                    with_mic,
                    mic_wav,
                    mix_mic,
                    ready_tx,
                ) {
                    if let Ok(mut slot) = f.lock() {
                        *slot = Some(e);
                    }
                }
            })
            .map_err(|e| format!("spawn audio thread: {e}"))?;
        // Wait until encoder + endpoints are open (typically tens of ms) so a
        // slow init never swallows the first part of the recording's audio.
        match ready_rx.recv_timeout(Duration::from_millis(3000)) {
            Ok(()) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let reason = failure
                    .lock()
                    .ok()
                    .and_then(|f| f.clone())
                    .unwrap_or_else(|| "audio initialization failed".into());
                running.store(false, Ordering::Release);
                // The thread ended before signalling ready; reap it.
                let _ = join.join();
                return Err(reason);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                running.store(false, Ordering::Release);
                return Err("audio initialization timed out".into());
            }
        }
        Ok(Self {
            shared,
            running,
            join: Some(join),
            endpoint,
            failure,
        })
    }

    /// Pin the audio timeline to the first video frame: starts the WASAPI
    /// capture clients and silence clock. Cheap to call repeatedly.
    pub fn begin(&self) {
        self.shared.begin.store(true, Ordering::Release);
    }

    /// Pause/resume audio capture with the video recording: input is discarded
    /// and no AAC/WAV samples are written while paused.
    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Release);
    }

    /// Mute/unmute the microphone for the rest of this recording. The main mix
    /// gets silence and a separate mic WAV keeps its timeline with silence.
    pub fn set_mic_enabled(&self, enabled: bool) {
        self.shared.mic_enabled.store(enabled, Ordering::Release);
    }

    /// Take all AAC frames encoded since the last call.
    pub fn drain(&self) -> Vec<Vec<u8>> {
        match self.shared.frames.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn stats(&self) -> AudioStats {
        AudioStats {
            frames: self.shared.encoded.load(Ordering::Relaxed),
            bytes: self.shared.bytes.load(Ordering::Relaxed),
            mic_frames: self.shared.mic_frames.load(Ordering::Relaxed),
        }
    }

    pub fn failure(&self) -> Option<String> {
        self.failure.lock().ok().and_then(|f| f.clone())
    }

    pub fn stop(mut self) -> AudioStats {
        self.running.store(false, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        self.stats()
    }

    /// Stop capture immediately and return every AAC frame encoded so far.
    /// Used when a recording stops: the mic WAV then ends at the same moment as
    /// the last video frame instead of during encoder flush / fsync.
    pub fn stop_and_drain(mut self) -> (AudioStats, Vec<Vec<u8>>) {
        self.running.store(false, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        let frames = self.drain();
        (self.stats(), frames)
    }
}

impl Drop for AudioRecorder {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn audio_thread(
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
    failure: Arc<Mutex<Option<String>>>,
    with_system: bool,
    with_mic: bool,
    mic_wav_path: Option<PathBuf>,
    mix_mic: bool,
    ready: std::sync::mpsc::Sender<()>,
) -> Result<(), String> {
    // Put this thread in the Windows multimedia "Audio" class: under heavy
    // video-encoding CPU load a normal-priority thread gets descheduled for
    // tens to hundreds of ms, which makes WASAPI drop packets (audible gaps).
    let _mmcss = MmcssGuard::acquire("Audio");
    let mut encoder = AacEncoder::new()?;
    // System loopback and microphone are independent sources. A missing
    // endpoint on one side degrades to the other instead of failing the
    // recording; only when neither can be opened does the track go silent.
    let mut loopback = if with_system {
        match unsafe { open_loopback() } {
            Ok(l) => Some(l),
            Err(e) => {
                tracing::warn!("system audio unavailable: {e}");
                if with_mic {
                    None
                } else {
                    return Err(e);
                }
            }
        }
    } else {
        None
    };
    let mut mic = if with_mic {
        match unsafe { open_mic_capture() } {
            Ok(m) => Some(m),
            Err(e) => {
                tracing::warn!("microphone unavailable: {e}; continuing with system audio only");
                if let Ok(mut slot) = failure.lock() {
                    *slot = Some(e);
                }
                None
            }
        }
    } else {
        None
    };
    if loopback.is_none() && mic.is_none() {
        return Err("no usable audio capture endpoint".into());
    }

    // Setup is complete: let `AudioRecorder::start` return. The capture
    // clients are not started until the first video frame pins the timeline
    // start, so audio and video begin at the same instant.
    let _ = ready.send(());
    while !shared.begin.load(Ordering::Acquire) && running.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(1));
    }
    if !running.load(Ordering::Acquire) {
        return Ok(());
    }
    let loopback_err = loopback.as_ref().and_then(|lb| lb.start().err());
    if let Some(e) = loopback_err {
        tracing::warn!("could not start loopback capture: {e}");
        if let Ok(mut slot) = failure.lock() {
            *slot = Some(e);
        }
        loopback = None;
    }
    let mic_err = mic.as_ref().and_then(|m| m.start().err());
    if let Some(e) = mic_err {
        tracing::warn!("could not start microphone capture: {e}");
        if let Ok(mut slot) = failure.lock() {
            *slot = Some(e);
        }
        mic = None;
    }
    if loopback.is_none() && mic.is_none() {
        return Err("audio capture endpoints failed to start".into());
    }

    // Optional separate microphone track. It is written as 16-bit PCM WAV on
    // the same block clock as the AAC system track, so the first sample is the
    // first video frame and pauses are cut out of both.
    let mut mic_wav = if mic.is_some() {
        match mic_wav_path {
            Some(path) => match WavWriter::create(&path) {
                Ok(w) => {
                    tracing::info!("separate microphone track: {}", path.display());
                    Some(w)
                }
                Err(e) => {
                    tracing::warn!("cannot create separate mic track: {e}");
                    if let Ok(mut slot) = failure.lock() {
                        *slot = Some(e);
                    }
                    None
                }
            },
            None => None,
        }
    } else {
        None
    };
    let mut mix_mic = mix_mic && mic_wav.is_none();

    // `acc` is the 48 kHz stereo system-audio timeline; `mic_acc` holds the
    // microphone mixed into it. Either side may be silence.
    let mut acc: Vec<f32> = Vec::with_capacity(48_000 * 2);
    let mut mic_acc: Vec<f32> = Vec::with_capacity(48_000 * 2);
    // WASAPI loopback delivers nothing while the render endpoint is idle, and
    // a microphone-only recording has no loopback timeline at all. We fill
    // that with silence based on wall time — but ONLY once the endpoint has
    // been quiet for ACTIVE_HOLD. While packets are flowing we never
    // synthesise: loopback packets already advance the timeline in real time,
    // and adding wall-clock silence between packets duplicated time under load.
    const ACTIVE_HOLD: Duration = Duration::from_millis(120);
    let started = std::time::Instant::now();
    let mut timeline_end = started;
    let mut idle_since = started;

    while running.load(Ordering::Acquire) {
        if shared.paused.load(Ordering::Acquire) {
            // Keep the WASAPI buffers moving but throw the audio away, and
            // reset the silence clock so resuming does not inject the paused
            // wall time into the AAC or mic track.
            if let Some(lb) = &mut loopback {
                let _ = lb.poll(&mut acc, &failure);
            }
            if let Some(m) = &mut mic {
                m.poll(&mut mic_acc, &failure);
            }
            acc.clear();
            mic_acc.clear();
            timeline_end = std::time::Instant::now();
            idle_since = timeline_end;
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let mut got_packets = false;
        if let Some(lb) = &mut loopback {
            got_packets = lb.poll(&mut acc, &failure);
        }
        if let Some(m) = &mut mic {
            m.poll(&mut mic_acc, &failure);
        }
        if !shared.mic_enabled.load(Ordering::Acquire) {
            // Muted: drop captured samples instead of playing them later.
            mic_acc.clear();
        }
        let now = std::time::Instant::now();
        if got_packets {
            // Real captured audio covers the elapsed wall time; anchor the
            // timeline here so a late wake-up never invents silence on top.
            timeline_end = now;
            idle_since = now;
        } else if now.saturating_duration_since(idle_since) >= ACTIVE_HOLD {
            // Truly idle endpoint: synthesise the missing time (including the
            // hold period) exactly once, then top it up as the clock advances.
            let gap = now.saturating_duration_since(timeline_end);
            if gap >= Duration::from_millis(2) {
                let frames = (gap.as_secs_f64() * AUDIO_RATE as f64) as usize;
                acc.extend(std::iter::repeat_n(0.0f32, frames * 2));
                timeline_end = now;
            }
        }
        if !got_packets {
            std::thread::sleep(Duration::from_millis(2));
        }
        // Microphone mixed faster than it is consumed: keep a bounded buffer.
        let mic_limit = AUDIO_RATE as usize * 2 * 5;
        if mic_acc.len() > mic_limit {
            let excess = mic_acc.len() - mic_limit;
            mic_acc.drain(..excess);
        }

        // Encode every complete 1024-sample stereo block.
        let mut drop_writer = false;
        let mut aac_out: Vec<Vec<u8>> = Vec::new();
        while acc.len() >= AAC_FRAME_SAMPLES as usize * 2 {
            let mut pcm = Vec::with_capacity(AAC_FRAME_SAMPLES as usize * 2);
            for v in acc.drain(..AAC_FRAME_SAMPLES as usize * 2) {
                pcm.push((v.clamp(-1.0, 1.0) * 32767.0) as i16);
            }
            if let Some(writer) = &mut mic_wav {
                // Consume exactly one AAC block worth of microphone samples so
                // the WAV and the video share one clock; pad late mic data with
                // silence rather than shifting it.
                let n = AAC_FRAME_SAMPLES as usize * 2;
                let mut block = vec![0i16; n];
                let enabled = shared.mic_enabled.load(Ordering::Acquire);
                let take = if enabled { n.min(mic_acc.len()) } else { 0 };
                for i in 0..take {
                    block[i] = (mic_acc[i].clamp(-1.0, 1.0) * 32767.0) as i16;
                }
                mic_acc.drain(..take);
                let result = writer.write_block(&block);
                if result.is_ok() {
                    shared
                        .mic_frames
                        .fetch_add((n / 2) as u64, Ordering::Relaxed);
                }
                if let Err(e) = result {
                    tracing::warn!("separate mic track write failed: {e}");
                    if let Ok(mut slot) = failure.lock() {
                        *slot = Some(e.to_string());
                    }
                    drop_writer = true;
                }
            } else if mix_mic && !mic_acc.is_empty() {
                let n = AAC_FRAME_SAMPLES as usize * 2;
                let take = n.min(mic_acc.len());
                for i in 0..take {
                    let mv = mic_acc[i];
                    pcm[i] = ((pcm[i] as f32 / 32767.0 + mv).clamp(-1.0, 1.0) * 32767.0) as i16;
                }
                mic_acc.drain(..take);
            }
            if let Err(e) = encoder.encode(&pcm, &mut aac_out) {
                if let Ok(mut slot) = failure.lock() {
                    *slot = Some(e.clone());
                }
                return Err(e);
            }
        }
        if drop_writer {
            mic_wav = None;
            mix_mic = true;
        }
        if !aac_out.is_empty() {
            if let Ok(mut q) = shared.frames.lock() {
                for f in &aac_out {
                    shared.bytes.fetch_add(f.len() as u64, Ordering::Relaxed);
                    q.push_back(f.clone());
                }
                shared
                    .encoded
                    .fetch_add(aac_out.len() as u64, Ordering::Relaxed);
            }
        }
    }
    if let Some(w) = mic_wav.take() {
        w.finish();
    }
    if let Some(lb) = &loopback {
        lb.stop();
    }
    if let Some(m) = &mic {
        m.stop();
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MMCSS (multimedia thread priority, avrt.dll)
// ---------------------------------------------------------------------------

#[link(name = "avrt")]
unsafe extern "system" {
    fn AvSetMmThreadCharacteristicsW(
        task_name: *const u16,
        task_index: *mut u32,
    ) -> *mut core::ffi::c_void;
    fn AvSetMmThreadPriority(handle: *mut core::ffi::c_void, priority: i32) -> i32;
    fn AvRevertMmThreadCharacteristics(handle: *mut core::ffi::c_void) -> i32;
}

struct MmcssGuard(*mut core::ffi::c_void);

impl MmcssGuard {
    /// Register the calling thread with MMCSS for `task` ("Audio" or
    /// "Pro Audio") at HIGH priority. Returns a no-op guard if unavailable.
    fn acquire(task: &str) -> Self {
        let wide: Vec<u16> = task.encode_utf16().chain(std::iter::once(0)).collect();
        let mut index = 0u32;
        let handle = unsafe { AvSetMmThreadCharacteristicsW(wide.as_ptr(), &mut index) };
        if !handle.is_null() {
            // AVRT_PRIORITY_HIGH = 1 (above normal, below the audio engine's critical).
            unsafe { AvSetMmThreadPriority(handle, 1) };
        }
        Self(handle)
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { AvRevertMmThreadCharacteristics(self.0) };
        }
    }
}

// WASAPI capture helpers (loopback and microphone)
// ---------------------------------------------------------------------------

/// Read the real WAVE format tag of a mix format (WAVE_FORMAT_EXTENSIBLE carries
/// it in the first word of the SubFormat GUID at byte 24).
unsafe fn format_tag(fmt_ptr: *const WAVEFORMATEX, fmt: &WAVEFORMATEX) -> u16 {
    let mut tag = fmt.wFormatTag;
    if tag == 0xFFFE {
        let sub = fmt_ptr as *const u8;
        tag = unsafe { u16::from_le_bytes([*sub.add(24), *sub.add(25)]) };
    }
    tag
}

/// One interleaved stereo sample from a packet buffer, normalized to -1..1.
#[inline]
unsafe fn sample_at(data: *const u8, is_float: bool, channels: usize, frame: usize) -> (f32, f32) {
    unsafe {
        if is_float {
            let p = data as *const f32;
            let l = *p.add(frame * channels);
            let r = if channels > 1 {
                *p.add(frame * channels + 1)
            } else {
                l
            };
            (l, r)
        } else {
            let p = data as *const i16;
            let l = *p.add(frame * channels) as f32 / 32768.0;
            let r = if channels > 1 {
                *p.add(frame * channels + 1) as f32 / 32768.0
            } else {
                l
            };
            (l, r)
        }
    }
}

/// Linear-rate resampling state shared by both capture sources: converts the
/// endpoint rate to 48 kHz with a zero-order hold and carried phase.
#[derive(Debug, Clone, Copy)]
struct Resampler {
    step: f64,
    phase: f64,
    carry: [f32; 2],
}

impl Resampler {
    fn new(src_rate: u32) -> Self {
        Self {
            step: src_rate.max(1) as f64 / AUDIO_RATE as f64,
            phase: 0.0,
            carry: [0.0, 0.0],
        }
    }

    #[inline]
    fn push(&mut self, l: f32, r: f32, dst: &mut Vec<f32>) {
        if self.step == 1.0 {
            dst.push(l.clamp(-1.0, 1.0));
            dst.push(r.clamp(-1.0, 1.0));
            return;
        }
        let (pl, pr) = (self.carry[0], self.carry[1]);
        self.phase += 1.0;
        while self.phase >= self.step {
            self.phase -= self.step;
            dst.push(pl.clamp(-1.0, 1.0));
            dst.push(pr.clamp(-1.0, 1.0));
        }
        self.carry = [l, r];
    }
}

struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    is_float: bool,
    channels: usize,
    resample: Resampler,
}

/// Open the default render endpoint in loopback mode and start capturing.
unsafe fn open_loopback() -> Result<Loopback, String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| mf_err("MMDeviceEnumerator", e))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| mf_err("GetDefaultAudioEndpoint", e))?;
        let client: IAudioClient = device
            .Activate::<IAudioClient>(CLSCTX_ALL, None)
            .map_err(|e| mf_err("IAudioClient activate", e))?;
        let fmt_ptr = client
            .GetMixFormat()
            .map_err(|e| mf_err("GetMixFormat", e))?;
        let fmt: WAVEFORMATEX = ptr::read_unaligned(fmt_ptr);
        let tag = format_tag(fmt_ptr, &fmt);
        let src_rate = fmt.nSamplesPerSec.max(1);
        let channels = fmt.nChannels.max(1) as usize;
        let bits = fmt.wBitsPerSample;
        let is_float = tag == 3;
        let is_pcm16 = tag == 1 && bits == 16;
        if !is_float && !is_pcm16 {
            CoTaskMemFree(Some(fmt_ptr as *const core::ffi::c_void));
            return Err(format!("unsupported loopback format tag={tag} bits={bits}"));
        }
        let init = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            2_000_000,
            0,
            fmt_ptr,
            None,
        );
        CoTaskMemFree(Some(fmt_ptr as *const core::ffi::c_void));
        init.map_err(|e| mf_err("IAudioClient::Initialize(loopback)", e))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| mf_err("GetService(IAudioCaptureClient)", e))?;
        Ok(Loopback {
            client,
            capture,
            is_float,
            channels,
            resample: Resampler::new(src_rate),
        })
    }
}

impl Loopback {
    fn start(&self) -> Result<(), String> {
        unsafe { self.client.Start() }.map_err(|e| mf_err("IAudioClient::Start(loopback)", e))
    }

    /// Drain all available loopback packets into the 48 kHz stereo buffer.
    /// Returns true when the endpoint delivered at least one packet.
    fn poll(&mut self, acc: &mut Vec<f32>, failure: &Mutex<Option<String>>) -> bool {
        let mut saw_audio = false;
        unsafe {
            let mut packet = match self.capture.GetNextPacketSize() {
                Ok(p) => p,
                Err(_) => return false,
            };
            while packet > 0 {
                saw_audio = true;
                let mut data: *mut u8 = ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if let Err(e) =
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                {
                    if let Ok(mut slot) = failure.lock() {
                        *slot = Some(mf_err("GetBuffer(loopback)", e));
                    }
                    break;
                }
                if frames > 0 {
                    let silent =
                        (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null();
                    for i in 0..frames as usize {
                        let (l, r) = if silent {
                            (0.0f32, 0.0f32)
                        } else {
                            sample_at(data, self.is_float, self.channels, i)
                        };
                        self.resample.push(l, r, acc);
                    }
                }
                let _ = self.capture.ReleaseBuffer(frames);
                packet = self.capture.GetNextPacketSize().unwrap_or(0);
            }
        }
        saw_audio
    }

    fn stop(&self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_preserves_rate() {
        // 44.1 kHz input must produce ~48 kHz output: 44_100 input frames → 48_000 frames.
        let mut r = Resampler::new(44_100);
        let mut out = Vec::new();
        for i in 0..44_100 {
            r.push(i as f32 / 44_100.0, -(i as f32) / 44_100.0, &mut out);
        }
        let frames = out.len() / 2;
        assert!((frames as i64 - 48_000).abs() <= 2, "got {frames} frames");
        assert_eq!(out.len() % 2, 0, "interleaved stereo pairs stay aligned");
    }

    #[test]
    fn resampler_48k_is_identity_and_clamps() {
        let mut r = Resampler::new(48_000);
        let mut out = Vec::new();
        for _ in 0..100 {
            r.push(0.25, -0.5, &mut out);
        }
        assert_eq!(out.len(), 200);
        assert_eq!(&out[..4], &[0.25, -0.5, 0.25, -0.5]);
        // Values outside -1..1 clamp so the i16 conversion can never wrap.
        r.push(5.0, -5.0, &mut out);
        assert!(
            out.iter().all(|v| (-1.0..=1.0).contains(v)),
            "clamped: {:?}",
            &out[..4]
        );
    }
}

struct Mic {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    is_float: bool,
    channels: usize,
    resample: Resampler,
}

/// Open the default communications microphone endpoint and start capturing.
unsafe fn open_mic_capture() -> Result<Mic, String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| mf_err("mic enumerate", e))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eCapture, eCommunications)
            .map_err(|e| mf_err("default capture endpoint", e))?;
        let client: IAudioClient = device
            .Activate::<IAudioClient>(CLSCTX_ALL, None)
            .map_err(|e| mf_err("mic IAudioClient activate", e))?;
        let fmt_ptr = client
            .GetMixFormat()
            .map_err(|e| mf_err("mic GetMixFormat", e))?;
        let fmt: WAVEFORMATEX = ptr::read_unaligned(fmt_ptr);
        let tag = format_tag(fmt_ptr, &fmt);
        let rate = fmt.nSamplesPerSec.max(1);
        let channels = fmt.nChannels.max(1) as usize;
        let bits = fmt.wBitsPerSample;
        let is_float = tag == 3;
        if !is_float && !(tag == 1 && bits == 16) {
            CoTaskMemFree(Some(fmt_ptr as *const core::ffi::c_void));
            return Err(format!("unsupported mic format tag={tag} bits={bits}"));
        }
        let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2_000_000, 0, fmt_ptr, None);
        CoTaskMemFree(Some(fmt_ptr as *const core::ffi::c_void));
        init.map_err(|e| mf_err("mic Initialize", e))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| mf_err("mic GetService", e))?;
        Ok(Mic {
            client,
            capture,
            is_float,
            channels,
            resample: Resampler::new(rate),
        })
    }
}

impl Mic {
    fn start(&self) -> Result<(), String> {
        unsafe { self.client.Start() }.map_err(|e| mf_err("mic Start", e))
    }

    /// Drain available microphone packets into the 48 kHz stereo buffer.
    fn poll(&mut self, acc: &mut Vec<f32>, failure: &Mutex<Option<String>>) {
        unsafe {
            let mut packet = self.capture.GetNextPacketSize().unwrap_or(0);
            while packet > 0 {
                let mut data: *mut u8 = ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if let Err(e) =
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                {
                    if let Ok(mut slot) = failure.lock() {
                        *slot = Some(mf_err("GetBuffer(mic)", e));
                    }
                    break;
                }
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                for i in 0..frames as usize {
                    let (l, r) = if silent {
                        (0.0f32, 0.0f32)
                    } else {
                        sample_at(data, self.is_float, self.channels, i)
                    };
                    self.resample.push(l, r, acc);
                }
                let _ = self.capture.ReleaseBuffer(frames);
                packet = self.capture.GetNextPacketSize().unwrap_or(0);
            }
        }
    }

    fn stop(&self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
