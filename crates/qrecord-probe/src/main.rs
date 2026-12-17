//! `qrecord-probe` — M0 capability report.
//!
//! Prints and logs what the machine offers: DXGI adapters, Windows Graphics
//! Capture support (OS build gate), monitors, and H.264 encoder MFTs (hardware
//! and software). This is the data every later "it doesn't work on my PC"
//! report will be compared against.

use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MF_VERSION, MFMediaType_Video, MFSTARTUP_FULL, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
    MFVideoFormat_H264,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::GUID;

fn wide_to_string(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

fn adapters() -> Vec<String> {
    let mut out = Vec::new();
    let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(f) => f,
        Err(e) => {
            out.push(format!("DXGI factory creation failed: {}", e.message()));
            return out;
        }
    };
    let mut i = 0u32;
    loop {
        match unsafe { factory.EnumAdapters1(i) } {
            Ok(adapter) => {
                if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                    let name = wide_to_string(&desc.Description);
                    let software = desc.Flags & 2 != 0; // DXGI_ADAPTER_FLAG_SOFTWARE
                    let vram_mb = desc.DedicatedVideoMemory as u64 / (1024 * 1024);
                    out.push(format!(
                        "{}{} (vendor 0x{:04X}, device 0x{:04X}, VRAM {} MB, LUID {})",
                        name,
                        if software { " [software/WARP]" } else { "" },
                        desc.VendorId,
                        desc.DeviceId,
                        vram_mb,
                        desc.AdapterLuid.LowPart as u64
                            | ((desc.AdapterLuid.HighPart as u64) << 32),
                    ));
                }
                i += 1;
            }
            Err(_) => break,
        }
    }
    out
}

/// Enumerate H.264 encoder MFTs. `hardware_only` selects the hardware flag.
fn h264_encoders(hardware_only: bool) -> Vec<String> {
    let mut out = Vec::new();
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: GUID::zeroed(),
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let flags = if hardware_only {
        MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0)
    } else {
        MFT_ENUM_FLAG(
            MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
        )
    };
    let mut activate: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // input type: wildcard by passing None; output fixed to H.264 video
    let res = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&output),
            &mut activate,
            &mut count,
        )
    };
    let _ = input;
    if let Err(e) = res {
        out.push(format!("MFTEnumEx failed: {}", e.message()));
        return out;
    }
    if !activate.is_null() {
        for i in 0..count as usize {
            let slot = unsafe { &*activate.add(i) };
            if let Some(act) = slot {
                // Friendly name is attribute {314FFBAE-5B41-4C95-9C19-4E7D586FACE3}
                let name_attr = GUID::from_u128(0x314FFBAE_5B41_4C95_9C19_4E7D586FACE3);
                let mut name_buf = [0u16; 256];
                let name = match unsafe { act.GetString(&name_attr, &mut name_buf, None) } {
                    Ok(()) => wide_to_string(&name_buf),
                    Err(_) => "<unnamed MFT>".to_string(),
                };
                // CLSID attribute {3BC6FE4E-CD77-483C-9511-AA8F2EB2D9B6} (MFT_TRANSFORM_CLSID_Attribute)
                let clsid_attr = GUID::from_u128(0x3BC6FE4E_CD77_483C_9511_AA8F2EB2D9B6);
                let clsid = unsafe { act.GetGUID(&clsid_attr) }
                    .map(|g| format!("{g:?}"))
                    .unwrap_or_else(|_| "?".into());
                out.push(format!("{name} [{}]", clsid));
            }
            unsafe {
                if let Some(act) = slot {
                    let _ = act.ShutdownObject();
                }
            }
        }
        unsafe { CoTaskMemFree(Some(activate as *const core::ffi::c_void)) };
    }
    let _ = input;
    out
}

fn mf_init() -> Result<(), String> {
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| e.message().to_string())
}

fn main() {
    // Keep logging consistent with the app.
    let loaded = qrecord_core::config::load(&qrecord_core::paths::config_file());
    let _logging = qrecord_core::logging::init(
        &qrecord_core::paths::logs_dir(),
        &loaded.config.advanced.log_level,
    );

    println!("QRecord capability probe");
    println!("  version        : {}", env!("CARGO_PKG_VERSION"));
    println!(
        "  os             : {} {}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!(
        "  cpu            : {}",
        std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_else(|_| "unknown".into())
    );

    let ads = adapters();
    println!("  adapters ({}):", ads.len());
    for a in &ads {
        println!("    - {a}");
    }

    match mf_init() {
        Ok(()) => {
            println!("  media foundation: started");
            let hw = h264_encoders(true);
            println!("  h264 hardware encoders ({}):", hw.len());
            for e in &hw {
                println!("    - {e}");
            }
            let sw = h264_encoders(false);
            println!("  h264 encoders, sync+async ({}):", sw.len());
            for e in &sw {
                println!("    - {e}");
            }
            unsafe {
                let _ = windows::Win32::Media::MediaFoundation::MFShutdown();
            }
        }
        Err(e) => println!("  media foundation: FAILED to start: {e}"),
    }

    // Mirror the report into the log so it travels with bug reports.
    for a in &ads {
        tracing::info!("probe.adapter: {a}");
    }
}
