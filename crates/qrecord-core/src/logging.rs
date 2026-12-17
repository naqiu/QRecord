//! Logging setup: daily rolling file (5 kept) + stderr, plus a session header.

use std::io;
use std::path::Path;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;

pub struct Logging {
    _guard: WorkerGuard,
    pub log_dir: std::path::PathBuf,
}

/// Initialise tracing. `level` is a plain level (`info`, `debug`) or a full
/// `RUST_LOG`-style directive; `QRECORD_LOG` overrides it.
pub fn init(log_dir: &Path, level: &str) -> io::Result<Logging> {
    std::fs::create_dir_all(log_dir)?;
    let appender: RollingFileAppender = tracing_appender::rolling::Builder::new()
        .rotation(Rotation::DAILY)
        .filename_prefix("qrecord.log")
        .max_log_files(5)
        .build(log_dir)
        .map_err(io::Error::other)?;
    let (file_writer, guard) = tracing_appender::non_blocking(appender);

    let filter_str = std::env::var("QRECORD_LOG").unwrap_or_else(|_| level.to_string());
    let filter = EnvFilter::try_new(&filter_str).unwrap_or_else(|_| EnvFilter::new("info"));

    use tracing_subscriber::prelude::*;
    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(true)
        .with_writer(file_writer);
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(false)
        .with_writer(io::stderr);
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(file_layer)
        .with(stderr_layer)
        .try_init();

    Ok(Logging {
        _guard: guard,
        log_dir: log_dir.to_path_buf(),
    })
}

/// Write the session header (version, OS, hardware, probe results) to the log.
/// Every field a support engineer needs to correlate a bug report with a machine.
pub fn log_session_header(fields: &[(&str, String)]) {
    tracing::info!("===================== QRecord session =====================");
    for (k, v) in fields {
        tracing::info!("  {k}: {v}");
    }
    tracing::info!("===========================================================");
}
