//! Configuration: TOML at `%APPDATA%\QRecord\config.toml`.
//!
//! Rules:
//! * a missing file yields defaults;
//! * an unreadable or invalid file yields defaults plus a warning, never a crash;
//! * a save is atomic (temp file + rename) and never truncates the live file;
//! * keys we do not know are preserved in the file on save (forward compatibility).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub output: OutputConfig,
    pub encoder: EncoderConfig,
    pub audio: AudioConfig,
    pub capture: CaptureConfig,
    pub ui: UiConfig,
    pub advanced: AdvancedConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EncoderConfig {
    /// `auto` | `hardware` | `software`
    pub backend: String,
    /// `h264` for v1
    pub codec: String,
    pub bitrate_kbps: u32,
    pub fps: u32,
    /// Keyframe interval in seconds. Also the fragment size, i.e. the maximum
    /// footage a power cut can lose.
    pub keyframe_s: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioConfig {
    pub system: bool,
    pub mic: bool,
    /// Write the microphone to `<recording>.mic.wav` instead of mixing it into
    /// the main audio track.
    pub mic_separate: bool,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    pub cursor: bool,
    pub countdown_s: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    /// `system` | `light` | `dark`
    pub theme: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AdvancedConfig {
    pub inflight_budget_mb: u32,
    pub log_level: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            output: OutputConfig::default(),
            encoder: EncoderConfig::default(),
            audio: AudioConfig::default(),
            capture: CaptureConfig::default(),
            ui: UiConfig::default(),
            advanced: AdvancedConfig::default(),
        }
    }
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            dir: crate::paths::default_output_dir(),
        }
    }
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            backend: "auto".into(),
            codec: "h264".into(),
            bitrate_kbps: 12_000,
            fps: 60,
            keyframe_s: 1,
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            system: true,
            mic: false,
            mic_separate: false,
            bitrate_kbps: 192,
        }
    }
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            cursor: true,
            countdown_s: 3,
        }
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: "system".into(),
        }
    }
}

impl Default for AdvancedConfig {
    fn default() -> Self {
        Self {
            inflight_budget_mb: 256,
            log_level: "info".into(),
        }
    }
}

impl Config {
    /// Clamp out-of-range values instead of failing to start.
    pub fn sanitized(mut self) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        if self.encoder.fps == 0 || self.encoder.fps > 240 {
            warnings.push(format!(
                "encoder.fps={} out of range, using 60",
                self.encoder.fps
            ));
            self.encoder.fps = 60;
        }
        if !(1..=10).contains(&self.encoder.keyframe_s) {
            warnings.push(format!(
                "encoder.keyframe_s={} out of range, using 1",
                self.encoder.keyframe_s
            ));
            self.encoder.keyframe_s = 1;
        }
        if self.encoder.bitrate_kbps < 500 {
            warnings.push(format!(
                "encoder.bitrate_kbps={} too low, using 500",
                self.encoder.bitrate_kbps
            ));
            self.encoder.bitrate_kbps = 500;
        }
        if self.advanced.inflight_budget_mb < 64 {
            warnings.push(format!(
                "advanced.inflight_budget_mb={} too low, using 64",
                self.advanced.inflight_budget_mb
            ));
            self.advanced.inflight_budget_mb = 64;
        }
        if !matches!(
            self.encoder.backend.as_str(),
            "auto" | "hardware" | "software"
        ) {
            warnings.push(format!(
                "encoder.backend='{}' unknown, using auto",
                self.encoder.backend
            ));
            self.encoder.backend = "auto".into();
        }
        if self.encoder.codec != "h264" {
            warnings.push(format!(
                "encoder.codec='{}' is not supported in v1, using h264",
                self.encoder.codec
            ));
            self.encoder.codec = "h264".into();
        }
        if self.output.dir.as_os_str().is_empty() {
            warnings.push("output.dir empty, using default".into());
            self.output.dir = crate::paths::default_output_dir();
        }
        if !matches!(self.ui.theme.as_str(), "system" | "light" | "dark") {
            warnings.push(format!(
                "ui.theme='{}' unknown, using system",
                self.ui.theme
            ));
            self.ui.theme = "system".into();
        }
        (self, warnings)
    }

    /// Bytes allowed in flight between the compositor and the encoder.
    pub fn inflight_budget_bytes(&self) -> u64 {
        self.advanced.inflight_budget_mb as u64 * 1024 * 1024
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Loaded {
    pub config: Config,
    pub warnings: Vec<String>,
    /// True when the file on disk existed but could not be used.
    pub fell_back_to_defaults: bool,
}

pub fn parse(text: &str) -> Loaded {
    match toml::from_str::<Config>(text) {
        Ok(cfg) => {
            let (cfg, warnings) = cfg.sanitized();
            // Unknown keys are preserved on save (forward compatibility).
            preserve_unknown(text);
            Loaded {
                config: cfg,
                warnings,
                fell_back_to_defaults: false,
            }
        }
        Err(e) => Loaded {
            config: Config::default(),
            warnings: vec![format!("config invalid ({e}); using defaults")],
            fell_back_to_defaults: true,
        },
    }
}

thread_local! {
    static UNKNOWN_KEYS: std::cell::RefCell<Option<toml::Table>> = const { std::cell::RefCell::new(None) };
}

/// Remember top-level keys the current config version does not model so a save
/// does not silently delete settings written by a newer version.
fn preserve_unknown(text: &str) {
    let parsed = text.parse::<toml::Table>().ok();
    let Some(table) = parsed else { return };
    let known_sections = ["output", "encoder", "audio", "capture", "ui", "advanced"];
    let mut unknown = toml::Table::new();
    for (k, v) in table {
        if !known_sections.contains(&k.as_str()) {
            unknown.insert(k, v);
        }
    }
    UNKNOWN_KEYS.with(|cell| {
        *cell.borrow_mut() = if unknown.is_empty() {
            None
        } else {
            Some(unknown)
        }
    });
}

pub fn load(path: &Path) -> Loaded {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Loaded {
            config: Config::default(),
            warnings: Vec::new(),
            fell_back_to_defaults: false,
        },
        Err(e) => Loaded {
            config: Config::default(),
            warnings: vec![format!("cannot read config ({e}); using defaults")],
            fell_back_to_defaults: true,
        },
    }
}

/// Atomically write the config: temp file next to the target, fsync, replace.
pub fn save(path: &Path, cfg: &Config) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut doc = toml::Table::new();
    doc.insert(
        "output".into(),
        toml::Value::try_from(&cfg.output).map_err(std::io::Error::other)?,
    );
    doc.insert(
        "encoder".into(),
        toml::Value::try_from(&cfg.encoder).map_err(std::io::Error::other)?,
    );
    doc.insert(
        "audio".into(),
        toml::Value::try_from(&cfg.audio).map_err(std::io::Error::other)?,
    );
    doc.insert(
        "capture".into(),
        toml::Value::try_from(&cfg.capture).map_err(std::io::Error::other)?,
    );
    doc.insert(
        "ui".into(),
        toml::Value::try_from(&cfg.ui).map_err(std::io::Error::other)?,
    );
    doc.insert(
        "advanced".into(),
        toml::Value::try_from(&cfg.advanced).map_err(std::io::Error::other)?,
    );
    // Re-attach unknown top-level tables preserved from the previous load.
    UNKNOWN_KEYS.with(|cell| {
        if let Some(unknown) = cell.borrow().as_ref() {
            for (k, v) in unknown {
                doc.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
    });
    let text = toml::to_string_pretty(&doc).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("toml.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("qrecord-core-cfg-{}-{}", name, std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn defaults_are_sane() {
        let c = Config::default();
        assert_eq!(c.encoder.codec, "h264");
        assert_eq!(c.encoder.keyframe_s, 1);
        assert_eq!(c.encoder.fps, 60);
        assert_eq!(c.advanced.inflight_budget_mb, 256);
        assert_eq!(c.inflight_budget_bytes(), 256 * 1024 * 1024);
        assert_eq!(c.ui.theme, "system");
    }

    #[test]
    fn roundtrip_save_load() {
        let p = tmp("roundtrip");
        let mut c = Config::default();
        c.encoder.fps = 30;
        c.encoder.bitrate_kbps = 8_000;
        c.audio.mic = true;
        c.audio.mic_separate = true;
        c.capture.cursor = false;
        c.ui.theme = "dark".into();
        c.output.dir = p.parent().unwrap().join("out");
        save(&p, &c).unwrap();
        let loaded = load(&p);
        assert!(!loaded.fell_back_to_defaults);
        assert_eq!(loaded.config, c);
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn corrupt_file_falls_back_with_warning() {
        let p = tmp("corrupt");
        std::fs::write(&p, "this is [not toml").unwrap();
        let loaded = load(&p);
        assert!(loaded.fell_back_to_defaults);
        assert_eq!(loaded.config, Config::default());
        assert!(!loaded.warnings.is_empty());
    }

    #[test]
    fn invalid_values_are_clamped() {
        let p = tmp("clamp");
        std::fs::write(
            &p,
            r#"
[encoder]
fps = 0
keyframe_s = 99
bitrate_kbps = 10
backend = "magic"
codec = "vp9"

[ui]
theme = "neon"
"#,
        )
        .unwrap();
        let loaded = load(&p);
        assert!(!loaded.fell_back_to_defaults);
        assert_eq!(loaded.config.encoder.fps, 60);
        assert_eq!(loaded.config.encoder.keyframe_s, 1);
        assert_eq!(loaded.config.encoder.bitrate_kbps, 500);
        assert_eq!(loaded.config.encoder.backend, "auto");
        assert_eq!(loaded.config.encoder.codec, "h264");
        assert_eq!(loaded.config.ui.theme, "system");
        assert!(loaded.warnings.len() >= 6);
    }

    #[test]
    fn unknown_keys_survive_a_save() {
        let p = tmp("unknown");
        std::fs::write(
            &p,
            r#"
future_feature = "keep me"
[encoder]
fps = 30
"#,
        )
        .unwrap();
        let loaded = load(&p);
        assert_eq!(loaded.config.encoder.fps, 30);
        save(&p, &loaded.config).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("future_feature"), "unknown key lost:\n{text}");
        assert!(text.contains("fps = 30"));
    }
}
