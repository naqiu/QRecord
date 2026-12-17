//! H.264 encoder through a Media Foundation MFT (`IMFTransform`).
//!
//! Hardware encoders (Intel QSV / NVENC / AMF MFTs) are tried first, then the
//! software `H264 Encoder MFT`. Output is parsed from Annex B into AVCC access
//! units (4-byte length prefixes) and an `avcC` record is derived from SPS/PPS
//! — exactly what `qrecord-mux` needs to write a fragmented MP4.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::{GUID, Interface};

fn attach_d3d_manager(
    transform: &IMFTransform,
    keep: &mut Option<ID3D11Device>,
) -> Result<(), String> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .map_err(|e| mf_err("D3D11CreateDevice", e))?;
        let device = device.ok_or("D3D11CreateDevice returned no device")?;
        let mut token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)
            .map_err(|e| mf_err("MFCreateDXGIDeviceManager", e))?;
        let manager = manager.ok_or("MFCreateDXGIDeviceManager returned none")?;
        manager
            .ResetDevice(&device, token)
            .map_err(|e| mf_err("ResetDevice", e))?;
        let raw = manager.as_raw();
        transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, raw as usize)
            .map_err(|e| mf_err("SET_D3D_MANAGER", e))?;
        *keep = Some(device);
        Ok(())
    }
}

/// Video track timescale used by the muxer (90 kHz).
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// Set once a hardware MFT has failed at runtime in this process, so later
/// recordings skip the (slow) hardware probe and start on software directly.
static HARDWARE_ENCODER_FAILED: AtomicBool = AtomicBool::new(false);

/// Called by the recorder when a hardware encoder failed and it fell back.
pub fn note_hardware_encoder_failure() {
    HARDWARE_ENCODER_FAILED.store(true, Ordering::Release);
}

pub fn hardware_encoder_known_bad() -> bool {
    HARDWARE_ENCODER_FAILED.load(Ordering::Acquire)
}

/// One encoded access unit.
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    /// AVCC sample: sequence of `[u32 big-endian length][NAL]`.
    pub data: Vec<u8>,
    /// Presentation time in 100 ns units, as reported by the encoder.
    pub pts_100ns: i64,
    pub dur_100ns: i64,
    pub is_sync: bool,
}

/// Initialise COM (multithreaded) and Media Foundation for the calling thread.
pub fn init_media() -> Result<(), String> {
    unsafe {
        // RPC_E_CHANGED_MODE is fine: COM is already initialised on this thread.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }
        .map_err(|e| format!("MFStartup failed: {}", e.message()))
}

pub fn mf_err(context: &str, e: windows::core::Error) -> String {
    format!("{context}: 0x{:08X} {}", e.code().0 as u32, e.message())
}

fn get_blob(attrs: &IMFAttributes, key: &GUID) -> Option<Vec<u8>> {
    unsafe {
        let size = attrs.GetBlobSize(key).ok()?;
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        attrs.GetBlob(key, &mut buf, None).ok()?;
        Some(buf)
    }
}

fn activate_encoders(hardware_only: bool) -> Result<Vec<(String, IMFActivate)>, String> {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let flags = if hardware_only {
        MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0)
    } else {
        // Software, synchronous encoders only (the async hardware MFTs are
        // already covered by the hardware pass).
        MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0)
    };
    let mut acts: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&output),
            &mut acts,
            &mut count,
        )
    }
    .map_err(|e| mf_err("MFTEnumEx", e))?;
    let mut out = Vec::new();
    if !acts.is_null() {
        let name_attr = GUID::from_u128(0x314FFBAE_5B41_4C95_9C19_4E7D586FACE3);
        for i in 0..count as usize {
            let slot = unsafe { &*acts.add(i) };
            if let Some(act) = slot {
                let mut name_buf = [0u16; 256];
                let name = match unsafe { act.GetString(&name_attr, &mut name_buf, None) } {
                    Ok(()) => {
                        let end = name_buf
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(name_buf.len());
                        String::from_utf16_lossy(&name_buf[..end])
                    }
                    Err(_) => "<unnamed MFT>".into(),
                };
                out.push((name, act.clone()));
            }
        }
        unsafe { CoTaskMemFree(Some(acts as *const c_void)) };
    }
    Ok(out)
}

fn build_output_type(
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    keyframe_s: u32,
    with_profile: bool,
) -> Result<IMFMediaType, String> {
    unsafe {
        let t = MFCreateMediaType().map_err(|e| mf_err("MFCreateMediaType", e))?;
        let set = || -> Result<(), windows::core::Error> {
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            t.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps.saturating_mul(1000))?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
            t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            t.SetUINT32(
                &MF_MT_MAX_KEYFRAME_SPACING,
                fps.saturating_mul(keyframe_s.max(1)),
            )?;
            if with_profile {
                t.SetUINT32(&MF_MT_MPEG2_PROFILE, 77)?; // Main profile
            }
            Ok(())
        };
        match set() {
            Ok(()) => Ok(t),
            Err(_) if with_profile => {
                build_output_type(width, height, fps, bitrate_kbps, keyframe_s, false)
            }
            Err(e) => Err(mf_err("build output type", e)),
        }
    }
}

fn build_input_type(width: u32, height: u32, fps: u32) -> Result<IMFMediaType, String> {
    unsafe {
        let t = MFCreateMediaType().map_err(|e| mf_err("MFCreateMediaType", e))?;
        let set = || -> Result<(), windows::core::Error> {
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
            t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            Ok(())
        };
        set().map_err(|e| mf_err("build input type", e))?;
        let _ = t.SetUINT32(&MF_MT_DEFAULT_STRIDE, width); // best effort
        Ok(t)
    }
}

pub struct H264Encoder {
    transform: IMFTransform,
    width: u32,
    height: u32,
    fps: u32,
    output_provides_samples: bool,
    output_cb_size: u32,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    pub backend: String,
    /// Kept alive for hardware MFTs that encode from GPU surfaces.
    _d3d_device: Option<ID3D11Device>,
}

impl H264Encoder {
    /// Open the first encoder MFT that accepts the requested configuration.
    /// Hardware candidates are tried before software ones.
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        keyframe_s: u32,
        prefer_hardware: bool,
    ) -> Result<Self, String> {
        init_media()?;
        if width % 2 != 0 || height % 2 != 0 {
            return Err(format!(
                "encoder needs even dimensions, got {width}x{height}"
            ));
        }
        let mut attempts: Vec<String> = Vec::new();
        // (name, activate, is_hardware)
        let mut candidates: Vec<(String, IMFActivate, bool)> = Vec::new();
        if prefer_hardware && !hardware_encoder_known_bad() {
            match activate_encoders(true) {
                Ok(v) => candidates.extend(v.into_iter().map(|(n, a)| (n, a, true))),
                Err(e) => attempts.push(e),
            }
        }
        match activate_encoders(false) {
            Ok(v) => candidates.extend(v.into_iter().map(|(n, a)| (n, a, false))),
            Err(e) => attempts.push(e),
        }

        for (name, act, is_hardware) in candidates {
            // Asynchronous MFTs (all hardware encoders) must be unlocked on the
            // activate object *before* activation; setting it afterwards is too late.
            unsafe {
                let _ = act.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            }
            let transform: IMFTransform = match unsafe { act.ActivateObject() } {
                Ok(t) => t,
                Err(e) => {
                    attempts.push(format!("{name}: activate: {}", e.message()));
                    continue;
                }
            };
            match Self::configure(
                transform,
                width,
                height,
                fps,
                bitrate_kbps,
                keyframe_s,
                name.clone(),
                is_hardware,
            ) {
                Ok(enc) => return Ok(enc),
                Err(e) => attempts.push(format!("{name}: {e}")),
            }
        }
        Err(format!(
            "no usable H.264 encoder MFT: {}",
            attempts.join(" | ")
        ))
    }

    fn configure(
        transform: IMFTransform,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        keyframe_s: u32,
        backend: String,
        is_hardware: bool,
    ) -> Result<Self, String> {
        unsafe {
            // Unlock asynchronous MFTs so IMFTransform can be driven directly.
            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            }
            // Hardware encoders (QSV/NVENC/AMF MFTs) need a DXGI device manager
            // before they accept types and allocate GPU-side surfaces.
            let mut d3d_device: Option<ID3D11Device> = None;
            if is_hardware {
                attach_d3d_manager(&transform, &mut d3d_device)?;
            }
            let out_type = build_output_type(width, height, fps, bitrate_kbps, keyframe_s, true)?;
            transform
                .SetOutputType(0, &out_type, 0)
                .map_err(|e| mf_err("SetOutputType", e))?;

            let in_type = build_input_type(width, height, fps)?;
            transform
                .SetInputType(0, &in_type, 0)
                .map_err(|e| mf_err("SetInputType", e))?;

            let info = transform
                .GetOutputStreamInfo(0)
                .map_err(|e| mf_err("GetOutputStreamInfo", e))?;
            let provides = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| mf_err("BEGIN_STREAMING", e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| mf_err("START_OF_STREAM", e))?;

            let mut enc = Self {
                transform,
                width,
                height,
                fps,
                output_provides_samples: provides,
                output_cb_size: info.cbSize.max(width * height * 2),
                sps: None,
                pps: None,
                backend,
                _d3d_device: d3d_device,
            };
            // Some MFTs publish SPS/PPS on the output type before the first frame.
            if let Ok(cur) = enc.transform.GetOutputCurrentType(0) {
                if let Some(blob) = get_blob(&cur, &MF_MT_MPEG_SEQUENCE_HEADER) {
                    for nal in split_annexb(&blob) {
                        enc.absorb_parameter_set(nal);
                    }
                }
            }
            Ok(enc)
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }
    pub fn height(&self) -> u32 {
        self.height
    }
    pub fn fps(&self) -> u32 {
        self.fps
    }

    fn absorb_parameter_set(&mut self, nal: &[u8]) {
        let Some(&first) = nal.first() else { return };
        match first & 0x1F {
            7 => {
                if self.sps.is_none() {
                    self.sps = Some(nal.to_vec());
                }
            }
            8 => {
                if self.pps.is_none() {
                    self.pps = Some(nal.to_vec());
                }
            }
            _ => {}
        }
    }

    /// `AVCDecoderConfigurationRecord` once SPS and PPS are known.
    pub fn avc_config(&self) -> Option<Vec<u8>> {
        let (sps, pps) = (self.sps.as_ref()?, self.pps.as_ref()?);
        if sps.len() < 4 || sps.len() > 0xFFFF || pps.len() > 0xFFFF {
            return None;
        }
        let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
        out.push(1); // configurationVersion
        out.push(sps[1]); // AVCProfileIndication
        out.push(sps[2]); // profile_compatibility
        out.push(sps[3]); // AVCLevelIndication
        out.push(0xFF); // 111111 + lengthSizeMinusOne = 3
        out.push(0xE1); // 111 + numOfSequenceParameterSets = 1
        out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        out.extend_from_slice(sps);
        out.push(1); // numOfPictureParameterSets
        out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        out.extend_from_slice(pps);
        Some(out)
    }

    fn handle_stream_change(&mut self) -> Result<(), String> {
        unsafe {
            let new_type = self
                .transform
                .GetOutputAvailableType(0, 0)
                .map_err(|e| mf_err("GetOutputAvailableType", e))?;
            self.transform
                .SetOutputType(0, &new_type, 0)
                .map_err(|e| mf_err("SetOutputType(stream change)", e))?;
            if let Some(blob) = get_blob(&new_type, &MF_MT_MPEG_SEQUENCE_HEADER) {
                for nal in split_annexb(&blob) {
                    self.absorb_parameter_set(nal);
                }
            }
            Ok(())
        }
    }

    /// Feed one NV12 frame. Packets produced so far are appended to `out`.
    pub fn encode(
        &mut self,
        nv12: &[u8],
        pts_100ns: i64,
        dur_100ns: i64,
        out: &mut Vec<EncodedPacket>,
    ) -> Result<(), String> {
        let expected = (self.width * self.height * 3 / 2) as usize;
        if nv12.len() != expected {
            return Err(format!(
                "NV12 frame size {} != expected {expected}",
                nv12.len()
            ));
        }
        unsafe {
            let buffer = MFCreateMemoryBuffer(nv12.len() as u32)
                .map_err(|e| mf_err("MFCreateMemoryBuffer", e))?;
            let mut ptr: *mut u8 = ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .map_err(|e| mf_err("IMFMediaBuffer::Lock", e))?;
            ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
            buffer
                .Unlock()
                .map_err(|e| mf_err("IMFMediaBuffer::Unlock", e))?;
            buffer
                .SetCurrentLength(nv12.len() as u32)
                .map_err(|e| mf_err("SetCurrentLength", e))?;

            let sample = MFCreateSample().map_err(|e| mf_err("MFCreateSample", e))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| mf_err("AddBuffer", e))?;
            sample
                .SetSampleTime(pts_100ns)
                .map_err(|e| mf_err("SetSampleTime", e))?;
            sample
                .SetSampleDuration(dur_100ns)
                .map_err(|e| mf_err("SetSampleDuration", e))?;

            let mut res = self.transform.ProcessInput(0, &sample, 0);
            if let Err(e) = &res {
                if e.code() == MF_E_NOTACCEPTING {
                    // The MFT wants its outputs drained first; do that and retry once.
                    self.drain(out)?;
                    res = self.transform.ProcessInput(0, &sample, 0);
                }
            }
            res.map_err(|e| mf_err("ProcessInput", e))?;
            self.drain(out)
        }
    }

    /// Drain all currently available output packets.
    pub fn drain(&mut self, out: &mut Vec<EncodedPacket>) -> Result<(), String> {
        loop {
            let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            // If the MFT does not provide samples, we must pass a sample and buffer.
            let mut our_sample: Option<IMFSample> = None;
            if !self.output_provides_samples {
                let buffer = unsafe {
                    MFCreateMemoryBuffer(
                        self.output_cb_size
                            .max(self.width * self.height * 2)
                            .max(4 * 1024 * 1024),
                    )
                }
                .map_err(|e| mf_err("MFCreateMemoryBuffer(out)", e))?;
                let sample =
                    unsafe { MFCreateSample() }.map_err(|e| mf_err("MFCreateSample(out)", e))?;
                unsafe { sample.AddBuffer(&buffer) }.map_err(|e| mf_err("AddBuffer(out)", e))?;
                out_bufs[0].pSample = ManuallyDrop::new(Some(sample.clone()));
                our_sample = Some(sample);
            }
            let mut status = 0u32;
            let res = unsafe { self.transform.ProcessOutput(0, &mut out_bufs, &mut status) };
            // Reclaim the sample pointer we passed in (the MFT only borrows it).
            let produced = unsafe { ManuallyDrop::take(&mut out_bufs[0].pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut out_bufs[0].pEvents) };
            match res {
                Ok(()) => {
                    let sample = produced.or(our_sample);
                    if let Some(sample) = sample {
                        if let Some(pkt) = self.packet_from_sample(&sample)? {
                            out.push(pkt);
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.handle_stream_change()?;
                    continue;
                }
                Err(e) => return Err(mf_err("ProcessOutput", e)),
            }
        }
        Ok(())
    }

    /// Signal end of stream and collect remaining packets (B-frames etc.).
    pub fn flush(&mut self, out: &mut Vec<EncodedPacket>) -> Result<(), String> {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        self.drain(out)
    }

    fn packet_from_sample(&mut self, sample: &IMFSample) -> Result<Option<EncodedPacket>, String> {
        let pts = unsafe { sample.GetSampleTime() }.unwrap_or(0);
        let dur = unsafe { sample.GetSampleDuration() }.unwrap_or(0);
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| mf_err("ConvertToContiguousBuffer", e))?;
        let mut ptr: *mut u8 = ptr::null_mut();
        let mut len = 0u32;
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }
            .map_err(|e| mf_err("Lock(out)", e))?;
        let bytes = if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec()
        };
        let _ = unsafe { buffer.Unlock() };

        let nals = split_bitstream(&bytes);
        let mut au: Vec<u8> = Vec::with_capacity(bytes.len() + 16);
        let mut has_vcl = false;
        let mut is_sync = false;
        for nal in nals {
            let Some(&first) = nal.first() else { continue };
            let nal_type = first & 0x1F;
            match nal_type {
                7 | 8 => self.absorb_parameter_set(nal),
                9 => {} // access unit delimiter: not stored in AVCC samples
                _ => {
                    if nal_type == 5 {
                        is_sync = true;
                    }
                    if (1..=5).contains(&nal_type) {
                        has_vcl = true;
                    }
                    au.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    au.extend_from_slice(nal);
                }
            }
        }
        if !has_vcl {
            return Ok(None); // parameter-set-only output sample
        }
        Ok(Some(EncodedPacket {
            data: au,
            pts_100ns: pts,
            dur_100ns: dur,
            is_sync,
        }))
    }
}

/// Split an Annex B byte stream into NAL payloads (start codes and trailing
/// zero bytes removed).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0usize;
    let mut start: Option<usize> = None;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                let mut e = i;
                while e > s && data[e - 1] == 0 {
                    e -= 1;
                }
                if e > s {
                    nals.push(&data[s..e]);
                }
            }
            i += 3;
            start = Some(i);
            continue;
        }
        i += 1;
    }
    if let Some(s) = start {
        let mut e = data.len();
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            nals.push(&data[s..e]);
        }
    }
    nals
}

/// Accept either Annex B (start codes) or AVCC (4-byte lengths) input.
pub fn split_bitstream(data: &[u8]) -> Vec<&[u8]> {
    let annexb = split_annexb(data);
    if !annexb.is_empty() {
        return annexb;
    }
    // AVCC fallback.
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos + len > data.len() {
            out.clear();
            break;
        }
        out.push(&data[pos..pos + len]);
        pos += len;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_split_trims_zero_bytes() {
        let data = [
            0, 0, 0, 1, 0x67, 0x42, 0, 0x1F, 0, 0, 0, 1, 0x68, 0xCE, 0, 0, 0, 1, 0x65, 0x88, 0x84,
            0,
        ];
        let nals = split_annexb(&data);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x42, 0, 0x1F]);
        assert_eq!(nals[1], &[0x68, 0xCE]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x84]);
    }

    #[test]
    fn avcc_split_fallback() {
        // No Annex B start code anywhere: two length-prefixed NAL units.
        let data = [0, 0, 0, 2, 0x65, 0xAA, 0, 0, 0, 3, 0x41, 0x9A, 0x11];
        let nals = split_bitstream(&data);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0], &[0x65, 0xAA]);
        assert_eq!(nals[1], &[0x41, 0x9A, 0x11]);
    }
}
