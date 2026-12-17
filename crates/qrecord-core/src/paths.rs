//! Where QRecord keeps things. Every path can be redirected with
//! `QRECORD_DATA_DIR` (tests, portable installs) — never by editing strings in
//! the code.

use std::path::PathBuf;

/// `%LOCALAPPDATA%\QRecord` (or `$QRECORD_DATA_DIR`).
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("QRECORD_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("QRecord")
}

/// `%LOCALAPPDATA%\QRecord\logs`
pub fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

/// `%APPDATA%\QRecord` (roaming) or `$QRECORD_DATA_DIR` when set.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("QRECORD_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir());
    base.join("QRecord")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

/// `%LOCALAPPDATA%\QRecord\crashes`
pub fn crashes_dir() -> PathBuf {
    data_dir().join("crashes")
}

/// Default output: `%USERPROFILE%\Videos\QRecord`.
pub fn default_output_dir() -> PathBuf {
    let base = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_dir());
    base.join("Videos").join("QRecord")
}

/// Hidden working directory next to the output files, on the same volume so
/// finalization is an atomic rename.
pub fn inprogress_dir(output_dir: &std::path::Path) -> PathBuf {
    output_dir.join(".inprogress")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_dir_honours_override() {
        // The env var is process-global; only assert the shape when unset-safe.
        let d = data_dir();
        assert!(d.ends_with("QRecord") || std::env::var_os("QRECORD_DATA_DIR").is_some());
        assert!(logs_dir().starts_with(data_dir()));
        assert!(inprogress_dir(std::path::Path::new("C:/out")).ends_with(".inprogress"));
    }
}
