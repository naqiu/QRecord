// Always a GUI-subsystem binary: no console window for the debug build either.
// Logs go to %LOCALAPPDATA%\QRecord\logs; eprintln! is only a last resort.
#![windows_subsystem = "windows"]
//! QRecord desktop app (GPUI 0.3).

mod exclude;
mod fluent;
mod hotkey;
mod icon;
mod recording;
mod screen_grab;
mod theme;
mod tray;
mod views;

use std::sync::mpsc::channel;

use gpui::{
    App, AppContext, Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size,
};
use qrecord_core::{config, paths};

fn main() {
    // Single instance: a second launch activates the existing window instead of
    // competing for the global hotkey, tray icon and recordings.
    if !exclude::claim_single_instance() {
        let existing = exclude::find_window_by_title("QRecord");
        if !existing.is_null() {
            exclude::force_foreground(existing);
        }
        return;
    }

    let loaded = config::load(&paths::config_file());
    let log_level = loaded.config.advanced.log_level.clone();
    let logging = qrecord_core::logging::init(&paths::logs_dir(), &log_level);
    if let Err(e) = &logging {
        eprintln!("QRecord: file logging unavailable ({e}); continuing with stderr only");
    }
    let crash_armed = qrecord_core::crash::install(&paths::crashes_dir());

    let cfg = loaded.config.clone();
    qrecord_core::logging::log_session_header(&[
        ("version", env!("CARGO_PKG_VERSION").to_string()),
        ("pid", std::process::id().to_string()),
        (
            "os",
            format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        ),
        ("config_file", paths::config_file().display().to_string()),
        ("config_fallback", loaded.fell_back_to_defaults.to_string()),
        ("output_dir", cfg.output.dir.display().to_string()),
        (
            "encoder",
            format!(
                "{} {} kbps {} fps gop {} s backend {}",
                cfg.encoder.codec,
                cfg.encoder.bitrate_kbps,
                cfg.encoder.fps,
                cfg.encoder.keyframe_s,
                cfg.encoder.backend
            ),
        ),
        (
            "audio",
            format!(
                "system={} mic={} {} kbps",
                cfg.audio.system, cfg.audio.mic, cfg.audio.bitrate_kbps
            ),
        ),
        (
            "capture",
            format!(
                "cursor={} countdown={} s",
                cfg.capture.cursor, cfg.capture.countdown_s
            ),
        ),
        ("crash_handler", crash_armed.to_string()),
        ("crash_dir", paths::crashes_dir().display().to_string()),
    ]);
    for w in &loaded.warnings {
        tracing::warn!("config: {w}");
    }

    // Keep our own windows out of every capture. The window does not exist yet;
    // this thread polls briefly for it and sets WDA_EXCLUDEFROMCAPTURE.
    let icon_dir = paths::data_dir();
    // Test hook: UI screenshot tooling reads the screen with GDI, which cannot
    // see WDA_EXCLUDEFROMCAPTURE windows. Never set this for real recordings.
    let skip_exclude = std::env::var("QRECORD_NO_EXCLUDE")
        .map(|v| v == "1")
        .unwrap_or(false);
    std::thread::Builder::new()
        .name("qrecord.exclude".into())
        .spawn({
            let icon_dir = icon_dir.clone();
            move || {
                let ok = if skip_exclude {
                    false
                } else {
                    exclude::wait_and_exclude(5000)
                };
                tracing::info!("self-capture exclusion (WDA_EXCLUDEFROMCAPTURE): {ok}");
                // Apply the QRecord icon to the real window (title bar / taskbar).
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                let mut applied = false;
                while std::time::Instant::now() < deadline {
                    let hwnd = exclude::find_window_by_title("QRecord");
                    if !hwnd.is_null() {
                        applied = icon::apply_window_icon(hwnd, &icon_dir);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                tracing::info!("window icon applied: {applied}");
            }
        })
        .ok();

    // Tray icon: left click opens the window, right click offers Open / Open folder / Quit.
    tray::spawn(cfg.output.dir.clone(), icon_dir);

    // Recover recordings interrupted by a crash / power cut before the UI opens.
    let (recover_tx, recover_rx) = channel();
    let out_dir = cfg.output.dir.clone();
    std::thread::Builder::new()
        .name("qrecord.recover".into())
        .spawn(move || {
            let items = recording::recover_pending(&out_dir);
            if !items.is_empty() {
                tracing::info!(
                    "startup recovery found {} unfinished recording(s)",
                    items.len()
                );
            }
            let _ = recover_tx.send(items);
        })
        .ok();

    gpui_platform::application().run(move |cx: &mut App| {
        // Logical size chosen so the whole window, status bar included, fits on
        // a 1366×768 laptop at 125% scaling.
        let bounds = Bounds::centered(None, size(px(440.), px(580.)), cx);
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("QRecord".into()),
                // Native Windows title bar: system minimise / maximise / close,
                // standard drag, snap layouts and accessibility for free.
                appears_transparent: false,
                traffic_light_position: None,
            }),
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            // No GPUI minimum size: it clamps external resizes (WM_GETMINMAXINFO),
            // which stopped the compact recording bar from shrinking to 330×60.
            window_min_size: None,
            // The compact bar is a rounded card; transparent corners let the
            // desktop show through instead of the renderer's white clear colour.
            // The normal view paints an opaque full-window background on top.
            window_background: gpui::WindowBackgroundAppearance::Transparent,
            is_resizable: true,
            ..Default::default()
        };
        let cfg_for_view = cfg.clone();
        cx.open_window(options, move |window, cx| {
            cx.new(|cx| views::MainView::new(cfg_for_view.clone(), Some(recover_rx), window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
        tracing::info!("main window requested");
    });

    // Keep the logging guard alive until the event loop exits.
    drop(logging);
}
