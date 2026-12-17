//! Embeds `resources/qrecord.ico` into the QRecord executable so the taskbar,
//! Alt-Tab, Explorer and the tray icon show the app icon instead of Windows'
//! generic executable glyph. Uses the Windows SDK `rc.exe` (on PATH).

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico = manifest.join("resources").join("qrecord.ico");
    println!("cargo:rerun-if-changed=resources/qrecord.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if !ico.exists() {
        println!("cargo:warning=resources/qrecord.ico missing; exe will have the default icon");
        return;
    }
    let rc_file = out.join("qrecord_icon.rc");
    let ico_path = ico.display().to_string().replace('\\', "/");
    // Resource ID 1: the tray code loads it with LoadIconW(instance, MAKEINTRESOURCE(1)).
    std::fs::write(&rc_file, format!("1 ICON \"{ico_path}\"\n")).expect("write icon .rc");
    let res_file = out.join("qrecord_icon.res");

    let status = Command::new("rc.exe")
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(&rc_file)
        .status();
    match status {
        Ok(s) if s.success() && res_file.exists() => {
            // Pass the compiled resource to the linker after our own objects.
            println!("cargo:rustc-link-arg-bins={}", res_file.display());
        }
        Ok(s) => println!("cargo:warning=rc.exe failed ({s}); exe will have the default icon"),
        Err(e) => {
            println!("cargo:warning=could not run rc.exe ({e}); exe will have the default icon")
        }
    }
}
