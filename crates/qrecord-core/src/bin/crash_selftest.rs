//! Verifies the crash handler end to end.
//!
//! * `cargo run -p qrecord-core --bin crash-selftest -- --dump-test`
//!   writes a minidump from a healthy thread (environment check).
//! * `cargo run -p qrecord-core --bin crash-selftest`
//!   installs the handler, then faults. Expected: exit code 0xC0000005 and a
//!   `.txt` report plus a non-empty `.dmp` under `%LOCALAPPDATA%\QRecord\crashes`.

fn main() {
    let dir = qrecord_core::paths::crashes_dir();
    if std::env::args().any(|a| a == "--dump-test") {
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("healthcheck-{}.dmp", std::process::id()));
        let (ok, err) = qrecord_core::crash::healthcheck_dump(&path);
        let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        println!(
            "healthy dump ok={ok} err=0x{err:08X} bytes={len} path={}",
            path.display()
        );
        return;
    }
    let armed = qrecord_core::crash::install(&dir);
    println!("crash handler armed={armed} dir={}", dir.display());
    qrecord_core::crash::trigger_test_crash();
}
