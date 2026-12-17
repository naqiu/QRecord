//! Main window — Snipping-Tool-style shell, wired to the recording engine.
//! Spec: docs/03-ui-spec.md §3.2. State machine: Idle → Countdown → Recording →
//! Stopping → Saved / Failed, driven by events from `RecordingController`.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    AnyElement, Context, FontWeight, ImageSource, MouseButton, SharedString, Subscription, Task,
    Window, div, img, prelude::*, px,
};
use qrecord_capture::{CaptureTarget, MonitorInfo, WindowInfo, list_monitors, list_windows};
use qrecord_core::Config;

use crate::hotkey::{HotkeyEvent, spawn_hotkey_listener};
use crate::icon;
use crate::recording::{
    FinishedInfo, RecorderHandle, RecordingEvent, RecoveredItem, start_recording,
};
use crate::theme::Theme;
use crate::tray::TrayEvent;
use crate::views::RegionOverlay;

pub struct RecentEntry {
    pub name: String,
    pub path: PathBuf,
    pub size_mb: f64,
}

enum UiState {
    Idle,
    Countdown(u32),
    Recording {
        backend: String,
        system_audio: bool,
        mic: bool,
        width: u32,
        height: u32,
        started: Instant,
        frames: u64,
        paused: bool,
        paused_at: Option<Instant>,
        paused_total: Duration,
        /// Runtime microphone mute state; applies only when `mic` was enabled.
        mic_on: bool,
    },
    Stopping,
    Saved(FinishedInfo),
    Failed(String),
}

pub struct MainView {
    theme: Theme,
    dark: bool,
    /// Current Windows app-mode value, used when `ui.theme = "system"`.
    system_dark: bool,
    _appearance_sub: Option<Subscription>,
    config: Config,
    recents: Vec<RecentEntry>,
    mode: usize,
    delay_s: u32,
    status: SharedString,
    controller: Option<RecorderHandle>,
    state: UiState,
    recover_rx: Option<Receiver<Vec<RecoveredItem>>>,
    _poll_task: Option<Task<()>>,
    auto_start_at: Option<Instant>,
    auto_stop_at: Option<Instant>,
    /// Test hook: when set, stop this many seconds after recording actually starts.
    auto_record_secs: Option<f64>,
    /// Test hook: region for the automatic recording, in monitor pixels.
    auto_region: Option<[u32; 4]>,
    /// Test hook: capture target for the automatic recording (`window:<hwnd>`,
    /// `monitor:<one-based index>`; anything else is the primary monitor).
    auto_target: CaptureTarget,
    /// Test hook: pause this many seconds after recording starts.
    auto_pause_secs: Option<f64>,
    auto_pause_at: Option<Instant>,
    auto_resume_secs: Option<f64>,
    auto_resume_at: Option<Instant>,
    /// True while the window is showing the compact recording bar.
    compact: bool,
    /// Global hotkey presses (Win+Shift+Q).
    hotkey_rx: Option<Receiver<HotkeyEvent>>,
    /// Tray menu actions (New recording, Settings).
    tray_rx: Option<Receiver<TrayEvent>>,
    /// True while the region selection overlay is open.
    overlay_open: bool,
    /// True while the settings page replaces the preview / recent list.
    settings_open: bool,
    /// Recordings repaired from `.inprogress` at startup, shown until dismissed.
    recovered: Vec<RecoveredItem>,
    /// Window mode: open windows to choose from (replaces the preview/recents).
    window_picker: Option<Vec<WindowInfo>>,
    /// Monitor mode: active displays to choose from.
    monitor_picker: Option<Vec<MonitorInfo>>,
}

const FULL_WINDOW: (f32, f32) = (440.0, 580.0);
const BAR_WINDOW: (f32, f32) = (330.0, 60.0);

fn parse_region_env(name: &str) -> Option<[u32; 4]> {
    let raw = std::env::var(name).ok()?;
    let v: Vec<u32> = raw
        .split(',')
        .filter_map(|p| p.trim().parse().ok())
        .collect();
    if v.len() == 4 && v[2] >= 2 && v[3] >= 2 {
        Some([v[0], v[1], v[2], v[3]])
    } else {
        None
    }
}

impl MainView {
    pub fn new(
        config: Config,
        recover_rx: Option<Receiver<Vec<RecoveredItem>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let appearance = window.appearance();
        let system_dark = Theme::is_dark(appearance);
        let dark = match config.ui.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => system_dark,
        };
        let delay_s = config.capture.countdown_s.clamp(0, 10);
        let recents = load_recents(&config.output.dir);

        // Optional hands-free test hook: QRECORD_AUTORECORD_SECS=5 records for
        // five seconds once the window is up, then stops. QRECORD_AUTOREGION
        // "x,y,w,h" records that region instead of the full monitor. Used for
        // UI smoke tests; does nothing when the variable is unset.
        let (auto_start_at, auto_record_secs) = match std::env::var("QRECORD_AUTORECORD_SECS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
        {
            Some(secs) if secs > 0.0 => (
                Some(Instant::now() + std::time::Duration::from_millis(900)),
                Some(secs),
            ),
            _ => (None, None),
        };
        let auto_region = parse_region_env("QRECORD_AUTOREGION");
        let auto_target = match std::env::var("QRECORD_AUTOTARGET").ok().as_deref() {
            Some(v) if v.starts_with("window:") => v[7..]
                .parse::<isize>()
                .map(CaptureTarget::Window)
                .unwrap_or_default(),
            Some(v) if v.starts_with("monitor:") => v[8..]
                .parse::<usize>()
                .map(CaptureTarget::Monitor)
                .unwrap_or_default(),
            _ => CaptureTarget::PrimaryMonitor,
        };
        let auto_pause_secs = std::env::var("QRECORD_AUTOPAUSE_SECS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok());
        let auto_resume_secs = std::env::var("QRECORD_AUTORESUME_SECS")
            .ok()
            .and_then(|v| v.parse::<f64>().ok());

        let mut view = Self {
            theme: if dark { Theme::dark() } else { Theme::light() },
            dark,
            system_dark,
            _appearance_sub: None,
            config,
            recents,
            mode: 0,
            delay_s,
            status: "Ready".into(),
            controller: None,
            state: UiState::Idle,
            recover_rx,
            _poll_task: None,
            auto_start_at,
            auto_stop_at: None,
            auto_record_secs,
            auto_region,
            auto_target,
            auto_pause_secs,
            auto_pause_at: None,
            auto_resume_secs,
            auto_resume_at: None,
            compact: false,
            hotkey_rx: Some(spawn_hotkey_listener()),
            tray_rx: crate::tray::take_events(),
            overlay_open: false,
            // Test hook: open the settings page at startup for visual checks.
            settings_open: std::env::var("QRECORD_OPEN_SETTINGS")
                .map(|v| v == "1")
                .unwrap_or(false),
            recovered: Vec::new(),
            // Test hook: open a picker at startup for visual checks.
            window_picker: (std::env::var("QRECORD_OPEN_PICKER").ok().as_deref()
                == Some("windows"))
            .then(list_windows),
            monitor_picker: (std::env::var("QRECORD_OPEN_PICKER").ok().as_deref()
                == Some("monitors"))
            .then(list_monitors),
        };

        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(100))
                    .await;
                if this.update(cx, |view, cx| view.tick(cx)).is_err() {
                    break;
                }
            }
        });
        view._poll_task = Some(poll);
        // Follow Windows light/dark mode live (the native caption is handled by
        // GPUI itself via DWM on the same WM_SETTINGCHANGE notification).
        view._appearance_sub = Some(cx.observe_window_appearance(window, |this, window, cx| {
            this.system_dark = Theme::is_dark(window.appearance());
            // `system` follows the new value; `light`/`dark` keep the choice but
            // must re-apply it because GPUI just switched the native caption.
            this.apply_theme(cx);
        }));
        view.apply_theme(cx);
        view
    }

    fn effective_dark(&self) -> bool {
        match self.config.ui.theme.as_str() {
            "light" => false,
            "dark" => true,
            _ => self.system_dark,
        }
    }

    fn apply_theme(&mut self, cx: &mut Context<Self>) {
        let dark = self.effective_dark();
        if dark != self.dark {
            self.dark = dark;
            self.theme = if dark { Theme::dark() } else { Theme::light() };
            tracing::info!(
                "appearance: {} (choice '{}')",
                if dark { "dark" } else { "light" },
                self.config.ui.theme
            );
            cx.notify();
        }
        // Keep the native title bar in the chosen mode even when the user
        // overrode the Windows app mode setting. Caption/text/border colours are
        // set explicitly (so dark is app grey, not pure black, and forced light
        // has dark caption buttons), then the frame is redrawn. Re-apply the
        // app icon so the small title-bar mark keeps its colour.
        let dark = self.dark;
        let bg = crate::theme::rgb_value(self.theme.bg_layer);
        let text = crate::theme::rgb_value(self.theme.text_primary);
        let border = crate::theme::rgb_value(self.theme.stroke);
        let icon_dir = qrecord_core::paths::data_dir();
        std::thread::Builder::new()
            .name("qrecord.caption".into())
            .spawn(move || {
                let ok = crate::exclude::set_titlebar_theme_by_title(
                    "QRecord", dark, bg, text, border, 1500,
                );
                let hwnd = crate::exclude::find_window_by_title("QRecord");
                let icon_ok = !hwnd.is_null() && crate::icon::apply_window_icon(hwnd, &icon_dir);
                tracing::info!(
                    "native title bar {}: {ok}, icon reapplied: {icon_ok}",
                    if dark { "dark" } else { "light" }
                );
            })
            .ok();
    }

    // ---------------------------------------------------------------- actions

    /// Arm a recording. `region` is `[x, y, w, h]` in the captured monitor's
    /// physical pixels; `target` selects the monitor or window to capture.
    fn begin_recording(
        &mut self,
        region: Option<[u32; 4]>,
        target: CaptureTarget,
        cx: &mut Context<Self>,
    ) {
        if self.controller.is_some() {
            return;
        }
        self.settings_open = false;
        self.window_picker = None;
        self.monitor_picker = None;
        let handle = start_recording(
            self.config.output.dir.clone(),
            self.config.clone(),
            region,
            target,
        );
        self.controller = Some(handle);
        let countdown = self.config.capture.countdown_s.min(10);
        self.state = if countdown > 0 {
            UiState::Countdown(countdown)
        } else {
            UiState::Idle
        };
        self.status = if countdown > 0 {
            format!("Recording starts in {countdown} s").into()
        } else {
            "Starting recording…".into()
        };
        tracing::info!(
            "recording requested (target {:?}, region {:?}, output {})",
            target,
            region,
            self.config.output.dir.display()
        );
        cx.notify();
    }

    /// Called by the region overlay when the user confirms a selection.
    pub fn start_region_recording(&mut self, region: Option<[u32; 4]>, cx: &mut Context<Self>) {
        self.overlay_open = false;
        let Some(region) = region else { return };
        self.begin_recording(Some(region), CaptureTarget::PrimaryMonitor, cx);
    }

    /// Called by the overlay when it closes without starting a recording.
    pub fn overlay_closed(&mut self) {
        self.overlay_open = false;
    }

    fn open_region_overlay(&mut self, cx: &mut Context<Self>) {
        if self.controller.is_some() || self.overlay_open {
            return;
        }
        self.overlay_open = true;
        let weak = cx.entity().downgrade();
        RegionOverlay::open(weak, self.theme, cx);
        cx.notify();
    }

    fn toggle_mic(&mut self, cx: &mut Context<Self>) {
        if let (
            Some(controller),
            UiState::Recording {
                mic: true, mic_on, ..
            },
        ) = (&self.controller, &self.state)
        {
            controller.set_mic_enabled(!*mic_on);
        }
        cx.notify();
    }

    fn toggle_pause(&mut self, cx: &mut Context<Self>) {
        if let (Some(controller), UiState::Recording { paused, .. }) =
            (&self.controller, &self.state)
        {
            controller.set_paused(!*paused);
        }
        cx.notify();
    }

    fn request_stop(&mut self, cx: &mut Context<Self>) {
        if let Some(controller) = &self.controller {
            controller.stop();
            self.state = UiState::Stopping;
            self.status = "Saving…".into();
            tracing::info!("stop requested");
            cx.notify();
        }
    }

    fn record_clicked(&mut self, cx: &mut Context<Self>) {
        match self.state {
            UiState::Recording { .. } | UiState::Countdown(_) => self.request_stop(cx),
            UiState::Stopping => {}
            UiState::Idle | UiState::Saved(_) | UiState::Failed(_) => {
                self.trigger_mode(self.mode, cx)
            }
        }
    }

    /// Start the flow for one of the four capture modes (also used by the
    /// Record split-button dropdown).
    fn trigger_mode(&mut self, mode: usize, cx: &mut Context<Self>) {
        self.mode = mode;
        match mode {
            0 => self.open_region_overlay(cx),
            1 => {
                self.settings_open = false;
                self.window_picker = Some(list_windows());
                self.status = "Choose a window to record".into();
                tracing::info!("window picker opened");
                cx.notify();
            }
            2 => self.begin_recording(None, CaptureTarget::PrimaryMonitor, cx),
            _ => {
                self.settings_open = false;
                self.monitor_picker = Some(list_monitors());
                self.status = "Choose a monitor to record".into();
                tracing::info!("monitor picker opened");
                cx.notify();
            }
        }
    }

    fn pick_window(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(w) = self
            .window_picker
            .as_ref()
            .and_then(|list| list.get(index))
            .cloned()
        else {
            return;
        };
        tracing::info!(
            "window selected: '{}' ({}x{} at {},{} hwnd {})",
            w.title,
            w.width,
            w.height,
            w.x,
            w.y,
            w.hwnd
        );
        self.begin_recording(None, CaptureTarget::Window(w.hwnd), cx);
    }

    fn pick_monitor(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(m) = self
            .monitor_picker
            .as_ref()
            .and_then(|list| list.get(index))
            .cloned()
        else {
            return;
        };
        tracing::info!(
            "monitor selected: #{} '{}' {}x{}",
            m.index,
            m.name,
            m.width,
            m.height
        );
        self.begin_recording(None, CaptureTarget::Monitor(m.index), cx);
    }

    fn close_pickers(&mut self, cx: &mut Context<Self>) {
        if self.window_picker.take().is_some() || self.monitor_picker.take().is_some() {
            self.status = "Ready".into();
            cx.notify();
        }
    }

    /// Global hotkey: idle → region selection overlay; recording → stop.
    fn hotkey_pressed(&mut self, cx: &mut Context<Self>) {
        if self.overlay_open {
            return;
        }
        match self.state {
            UiState::Recording { .. } | UiState::Countdown(_) => self.request_stop(cx),
            UiState::Stopping => {}
            UiState::Idle | UiState::Saved(_) | UiState::Failed(_) => {
                if self.controller.is_none() {
                    self.open_region_overlay(cx);
                }
            }
        }
    }

    /// Resize the main window between the full app window and the compact
    /// recording bar that replaces it while a recording is running.
    fn set_compact(&mut self, compact: bool, cx: &mut Context<Self>) {
        if self.compact == compact {
            return;
        }
        self.compact = compact;
        let _ = cx;
        let (w, h) = if compact { BAR_WINDOW } else { FULL_WINDOW };
        // Resize + pin on the real HWND: while recording the window becomes a
        // compact topmost bar; when finished it returns to the normal size and
        // comes to the front so the Saved state is visible.
        std::thread::Builder::new()
            .name("qrecord.bar-top".into())
            .spawn(move || {
                // Compact hides the native caption; the normal window restores it.
                let ok = crate::exclude::configure_window_by_title(
                    "QRecord", w, h, compact, compact, 2000,
                );
                tracing::info!("main window compact={compact} topmost={compact} applied: {ok}");
            })
            .ok();
    }

    fn open_folder(&mut self, cx: &mut Context<Self>) {
        self.open_output_folder(cx);
    }

    fn refresh_recents(&mut self, cx: &mut Context<Self>) {
        self.recents = load_recents(&self.config.output.dir);
        self.status = "Refreshed".into();
        cx.notify();
    }

    /// Persist the current config and report the outcome in the status bar.
    fn persist_config(&mut self, cx: &mut Context<Self>) {
        match qrecord_core::config::save(&qrecord_core::paths::config_file(), &self.config) {
            Ok(()) => self.status = "Settings saved".into(),
            Err(e) => {
                tracing::warn!("could not save config: {e}");
                self.status = format!("Settings not saved: {e}").into();
            }
        }
        cx.notify();
    }

    fn open_output_folder(&mut self, cx: &mut Context<Self>) {
        let dir = self.config.output.dir.clone();
        tracing::info!("opening output folder: {}", dir.display());
        self.status = "Opening output folder…".into();
        // Launching Explorer / the default player goes through the Windows
        // shell, which pumps messages and steals focus. Doing that inside a
        // GPUI click handler re-enters GPUI's input dispatch, which panics
        // with "RefCell already borrowed". Hand it to a detached thread that
        // runs after the click handler has returned.
        let spawn = std::thread::Builder::new()
            .name("qrecord.open-folder".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                let _ = std::fs::create_dir_all(&dir);
                if let Err(e) = std::process::Command::new("explorer.exe").arg(&dir).spawn() {
                    tracing::warn!("could not open output folder {}: {e}", dir.display());
                }
            });
        if let Err(e) = spawn {
            self.status = format!("Could not open folder: {e}").into();
        }
        cx.notify();
    }

    fn open_recording(&mut self, path: &Path, cx: &mut Context<Self>) {
        let path_buf = path.to_path_buf();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("recording")
            .to_string();
        tracing::info!("opening recording: {name}");
        self.status = format!("Opening {name}…").into();
        let spawn = std::thread::Builder::new()
            .name("qrecord.open-file".into())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                if !crate::exclude::open_with_default_app(&path_buf) {
                    tracing::warn!(
                        "could not open {} with the default application",
                        path_buf.display()
                    );
                }
            });
        if let Err(e) = spawn {
            self.status = format!("Could not open recording: {e}").into();
        }
        cx.notify();
    }

    // ------------------------------------------------------------------ ticks

    fn tick(&mut self, cx: &mut Context<Self>) {
        let mut dirty = false;

        // Hands-free test hooks.
        if let Some(t) = self.auto_start_at {
            if Instant::now() >= t {
                self.auto_start_at = None;
                let (region, target) = (self.auto_region, self.auto_target);
                self.begin_recording(region, target, cx);
            }
        }
        if let Some(t) = self.auto_stop_at {
            if Instant::now() >= t {
                self.auto_stop_at = None;
                self.request_stop(cx);
            }
        }
        if let Some(t) = self.auto_pause_at {
            if Instant::now() >= t {
                self.auto_pause_at = None;
                self.toggle_pause(cx);
                if let Some(secs) = self.auto_resume_secs.take() {
                    self.auto_resume_at =
                        Some(Instant::now() + std::time::Duration::from_secs_f64(secs));
                }
            }
        }
        if let Some(t) = self.auto_resume_at {
            if Instant::now() >= t {
                self.auto_resume_at = None;
                self.toggle_pause(cx);
            }
        }

        // Global hotkey (Win+Shift+Q).
        let hotkeys: Vec<HotkeyEvent> = match &self.hotkey_rx {
            Some(rx) => std::iter::from_fn(|| rx.try_recv().ok()).collect(),
            None => Vec::new(),
        };
        for ev in hotkeys {
            match ev {
                HotkeyEvent::Registered(ok) => {
                    tracing::info!("global hotkey Win+Shift+Q registered: {ok}");
                    if !ok {
                        tracing::warn!(
                            "Win+Shift+Q is already owned by another application; use the Record button"
                        );
                    }
                }
                HotkeyEvent::Pressed => {
                    tracing::info!("global hotkey pressed");
                    self.hotkey_pressed(cx);
                    dirty = true;
                }
            }
        }

        // Tray menu actions.
        let tray_events: Vec<TrayEvent> = match &self.tray_rx {
            Some(rx) => std::iter::from_fn(|| rx.try_recv().ok()).collect(),
            None => Vec::new(),
        };
        for ev in tray_events {
            match ev {
                TrayEvent::NewRecording => {
                    tracing::info!("tray: new recording");
                    self.hotkey_pressed(cx);
                    dirty = true;
                }
                TrayEvent::Settings => {
                    if self.controller.is_none() {
                        tracing::info!("tray: settings");
                        self.settings_open = true;
                        self.status = "Settings".into();
                        dirty = true;
                    }
                }
            }
        }

        // Startup recovery results (arrive once).
        if let Some(rx) = &self.recover_rx {
            match rx.try_recv() {
                Ok(items) => {
                    self.recover_rx = None;
                    self.handle_recovered(items);
                    dirty = true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.recover_rx = None,
            }
        }

        // Drain pipeline events without holding a borrow across mutations.
        let events: Vec<RecordingEvent> = match &self.controller {
            Some(c) => std::iter::from_fn(|| c.try_event()).collect(),
            None => Vec::new(),
        };
        for ev in events {
            self.handle_event(ev, cx);
            dirty = true;
        }

        // The timer and frame counter need a repaint while a recording is live.
        if matches!(
            self.state,
            UiState::Countdown(_) | UiState::Recording { .. } | UiState::Stopping
        ) {
            dirty = true;
        }
        if dirty {
            cx.notify();
        }
    }

    fn handle_event(&mut self, ev: RecordingEvent, cx: &mut Context<Self>) {
        match ev {
            RecordingEvent::Countdown { remaining_s } => {
                self.state = UiState::Countdown(remaining_s);
                self.status = format!("Recording starts in {remaining_s} s").into();
            }
            RecordingEvent::Started {
                backend,
                system_audio,
                mic,
                width,
                height,
            } => {
                tracing::info!(
                    "recording started (backend: {backend}, system audio: {system_audio}, mic: {mic}, {width}x{height})"
                );
                self.state = UiState::Recording {
                    backend,
                    system_audio,
                    mic,
                    width,
                    height,
                    started: Instant::now(),
                    frames: 0,
                    paused: false,
                    paused_at: None,
                    paused_total: Duration::ZERO,
                    mic_on: mic,
                };
                self.status = "Recording".into();
                self.settings_open = false;
                self.recovered.clear();
                crate::tray::set_recording(true);
                // The main window becomes the compact recording bar.
                self.set_compact(true, cx);
                if let Some(secs) = self.auto_record_secs.take() {
                    self.auto_stop_at =
                        Some(Instant::now() + std::time::Duration::from_secs_f64(secs));
                }
                if let Some(secs) = self.auto_pause_secs.take() {
                    self.auto_pause_at =
                        Some(Instant::now() + std::time::Duration::from_secs_f64(secs));
                }
            }
            RecordingEvent::Progress { frames, .. } => {
                if let UiState::Recording { frames: f, .. } = &mut self.state {
                    *f = frames;
                }
            }
            RecordingEvent::MicEnabled(on) => {
                if let UiState::Recording { mic_on, .. } = &mut self.state {
                    *mic_on = on;
                    self.status = if on {
                        "Microphone on"
                    } else {
                        "Microphone muted"
                    }
                    .into();
                }
            }
            RecordingEvent::Paused(p) => {
                if let UiState::Recording {
                    paused,
                    paused_at,
                    paused_total,
                    ..
                } = &mut self.state
                {
                    if p {
                        *paused = true;
                        *paused_at = Some(Instant::now());
                        self.status = "Paused".into();
                    } else {
                        if let Some(t) = paused_at.take() {
                            *paused_total += t.elapsed();
                        }
                        *paused = false;
                        self.status = "Recording".into();
                    }
                }
            }
            RecordingEvent::Finished(info) => {
                tracing::info!(
                    "recording finished: {} ({:.2} s)",
                    info.name,
                    info.duration_s
                );
                self.recents = load_recents(&self.config.output.dir);
                self.status = format!("Saved {}", info.name).into();
                self.state = UiState::Saved(info);
                self.controller = None;
                crate::tray::set_recording(false);
                self.set_compact(false, cx);
            }
            RecordingEvent::Cancelled => {
                tracing::info!("recording cancelled during countdown");
                self.status = "Cancelled".into();
                self.state = UiState::Idle;
                self.controller = None;
                crate::tray::set_recording(false);
                self.set_compact(false, cx);
            }
            RecordingEvent::Failed(e) => {
                tracing::error!("recording failed: {e}");
                self.status = "Recording failed - see log".into();
                self.state = UiState::Failed(e);
                self.controller = None;
                crate::tray::set_recording(false);
                self.set_compact(false, cx);
            }
        }
    }

    fn handle_recovered(&mut self, items: Vec<RecoveredItem>) {
        if items.is_empty() {
            return;
        }
        let ok = items.iter().filter(|i| i.ok).count();
        self.recents = load_recents(&self.config.output.dir);
        self.status = if ok > 0 {
            format!(
                "Recovered {ok} unfinished recording{}",
                if ok == 1 { "" } else { "s" }
            )
            .into()
        } else if let Some(err) = items.iter().find_map(|i| i.error.clone()) {
            format!("Unfinished recording could not be saved: {err}").into()
        } else {
            "Unfinished recording was empty".into()
        };
        self.recovered = items;
    }

    fn elapsed_secs(&self) -> u64 {
        match &self.state {
            UiState::Recording {
                started,
                paused,
                paused_at,
                paused_total,
                ..
            } => {
                let paused_now = paused_at.map(|t| t.elapsed()).unwrap_or_default();
                if *paused {
                    started
                        .elapsed()
                        .saturating_sub(*paused_total + paused_now)
                        .as_secs()
                } else {
                    started.elapsed().saturating_sub(*paused_total).as_secs()
                }
            }
            _ => 0,
        }
    }

    // ----------------------------------------------------------------- render

    fn action_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.theme;
        let mode_tint = t.accent_tint;
        let accent = t.accent;
        let text_primary = t.text_primary;
        let text_secondary = t.text_secondary;
        let stroke = t.stroke;
        let card = t.bg_card;
        let subtle = t.bg_subtle;

        let mode_button = |index: usize, kind: usize| {
            let selected = self.mode == index;
            let icon_color = if selected { accent } else { text_secondary };
            let data = match kind {
                0 => crate::fluent::SELECT_OBJECT,
                1 => crate::fluent::WINDOW,
                2 => crate::fluent::FULLSCREEN,
                _ => crate::fluent::DESKTOP,
            };
            let icon = div()
                .flex()
                .items_center()
                .justify_center()
                .child(crate::fluent::icon(data, icon_color, 18.));
            div()
                .id(("mode", index))
                .size(px(32.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(selected, |s| s.bg(mode_tint))
                .when(!selected, |s| s.hover(move |st| st.bg(subtle)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.mode = index;
                    cx.notify();
                }))
                .child(icon)
        };

        // Primary button reflects the recording state.
        let (label, recording_style, disabled): (&'static str, bool, bool) = match &self.state {
            UiState::Recording { .. } => ("Stop", true, false),
            UiState::Countdown(_) => ("Cancel", true, false),
            UiState::Stopping => ("Saving…", true, true),
            _ => ("Record", false, false),
        };
        let record_red = gpui::rgb(0xC42B1C);
        let record_red_hover = gpui::rgb(0xD6453A);
        let on_red = gpui::rgb(0xFFFFFF);
        let btn_bg = if recording_style { record_red } else { accent };
        let btn_hover = if recording_style {
            record_red_hover
        } else {
            t.accent_hover
        };
        let glyph_data = if recording_style {
            crate::fluent::STOP
        } else {
            crate::fluent::RECORD
        };
        let glyph = crate::fluent::icon(
            glyph_data,
            if recording_style { on_red } else { t.accent_on },
            11.,
        );

        let record_button = div()
            .id("record-btn")
            .h(px(36.))
            .flex()
            .rounded(px(8.))
            .bg(btn_bg)
            .text_color(if recording_style { on_red } else { t.accent_on })
            .when(!disabled, |s| {
                s.cursor_pointer()
                    .hover(move |st| st.bg(btn_hover))
                    .on_click(cx.listener(|this, _, _, cx| this.record_clicked(cx)))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .h_full()
                    .child(glyph)
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(label),
                    ),
            );

        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .pt_3()
            .pb_1()
            .child(record_button)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(mode_button(0, 0))
                    .child(mode_button(1, 1))
                    .child(mode_button(2, 2))
                    .child(mode_button(3, 3)),
            )
            .child(div().flex_1())
            .child(
                div()
                    .id("delay-chip")
                    .h(px(32.))
                    .px_3()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(stroke)
                    .bg(card)
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(13.))
                    .text_color(text_primary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(subtle))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.delay_s = match this.delay_s {
                            0 => 3,
                            3 => 5,
                            5 => 10,
                            _ => 0,
                        };
                        this.config.capture.countdown_s = this.delay_s;
                        // Persist the chosen delay immediately so it survives a restart.
                        let saved = qrecord_core::config::save(
                            &qrecord_core::paths::config_file(),
                            &this.config,
                        );
                        if let Err(e) = &saved {
                            tracing::warn!("could not save config: {e}");
                        }
                        this.status = match (this.delay_s, saved.is_ok()) {
                            (0, true) => "Countdown off (saved)".into(),
                            (0, false) => "Countdown off (not saved)".into(),
                            (n, true) => format!("Delay {n} s (saved)").into(),
                            (n, false) => format!("Delay {n} s (not saved)").into(),
                        };
                        cx.notify();
                    }))
                    .child(if self.delay_s == 0 {
                        "Off".to_string()
                    } else {
                        format!("{} s", self.delay_s)
                    })
                    .child(crate::fluent::icon(
                        crate::fluent::CHEVRON_DOWN,
                        text_secondary,
                        11.,
                    )),
            )
            .child(
                div()
                    .id("settings-button")
                    .size(px(32.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(stroke)
                    .bg(if self.settings_open { mode_tint } else { card })
                    .text_color(if self.settings_open {
                        accent
                    } else {
                        text_secondary
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(15.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(subtle))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.settings_open = !this.settings_open;
                        cx.notify();
                    }))
                    .child(crate::fluent::icon(
                        crate::fluent::SETTINGS,
                        if self.settings_open {
                            accent
                        } else {
                            text_secondary
                        },
                        18.,
                    )),
            )
    }

    fn preview_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.theme;
        let (icon, title, subtitle, title_color) = match &self.state {
            UiState::Countdown(n) => (
                div()
                    .size(px(44.))
                    .rounded(px(10.))
                    .bg(t.accent_tint)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.accent)
                            .child(format!("{n}")),
                    ),
                format!("Recording starts in {n}…"),
                "Move to the window you want to capture.".to_string(),
                t.text_primary,
            ),
            UiState::Recording { .. } => {
                let (backend, system_audio, mic, width, height, frames, paused) = match &self.state
                {
                    UiState::Recording {
                        backend,
                        system_audio,
                        mic,
                        width,
                        height,
                        frames,
                        paused,
                        ..
                    } => (
                        backend,
                        *system_audio,
                        *mic,
                        *width,
                        *height,
                        *frames,
                        *paused,
                    ),
                    _ => unreachable!(),
                };
                (
                    div()
                        .size(px(44.))
                        .rounded(px(10.))
                        .bg(t.accent_tint)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(if paused {
                            div()
                                .size(px(13.))
                                .rounded_full()
                                .border_2()
                                .border_color(t.recording)
                                .into_any_element()
                        } else {
                            crate::fluent::icon(crate::fluent::RECORD, t.recording, 22.)
                                .into_any_element()
                        }),
                    if paused {
                        "Paused".to_string()
                    } else {
                        qrecord_core::time::format_elapsed(self.elapsed_secs())
                    },
                    if paused {
                        "Recording is paused. Resume or stop from the recording bar.".to_string()
                    } else {
                        format!(
                            "REC · {width}×{height} · {frames} frames · {} · {}",
                            audio_label(system_audio, mic),
                            short_backend(backend)
                        )
                    },
                    t.text_primary,
                )
            }
            UiState::Stopping => (
                div()
                    .size(px(44.))
                    .rounded(px(10.))
                    .bg(t.accent_tint)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px(12.))
                            .rounded_full()
                            .border_2()
                            .border_color(t.accent),
                    ),
                "Saving recording…".to_string(),
                "Writing MP4 and flushing the last fragment.".to_string(),
                t.text_primary,
            ),
            UiState::Saved(info) => (
                div()
                    .size(px(44.))
                    .rounded(px(10.))
                    .bg(t.accent_tint)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(crate::fluent::icon(
                        crate::fluent::CHECKMARK,
                        t.success,
                        24.,
                    )),
                "Recording saved".to_string(),
                info.name.clone(),
                t.text_primary,
            ),
            UiState::Failed(e) => (
                div()
                    .size(px(44.))
                    .rounded(px(10.))
                    .bg(t.accent_tint)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(crate::fluent::icon(
                        crate::fluent::DISMISS_CIRCLE,
                        t.danger,
                        24.,
                    )),
                "Recording failed".to_string(),
                e.clone(),
                t.danger,
            ),
            UiState::Idle => {
                if let Some(last) = self.recents.first() {
                    (
                        div()
                            .size(px(44.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                img(ImageSource::Render(icon::ui_icon()))
                                    .w(px(44.))
                                    .h(px(44.)),
                            ),
                        "Ready to record".to_string(),
                        format!("Last saved: {}", last.name),
                        t.text_primary,
                    )
                } else {
                    (
                        div()
                            .size(px(44.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                img(ImageSource::Render(icon::ui_icon()))
                                    .w(px(44.))
                                    .h(px(44.)),
                            ),
                        "No recordings yet".to_string(),
                        "Click Record to select a region, or press Win+Shift+Q.".to_string(),
                        t.text_primary,
                    )
                }
            }
        };

        let mut card = div()
            .w_full()
            .min_h(px(200.))
            .rounded(px(8.))
            .border_1()
            .border_color(t.stroke)
            .bg(t.bg_card)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .px_6()
            .py_4()
            .child(icon)
            .child(
                div()
                    .text_size(px(24.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(title_color)
                    .child(title),
            )
            .child(
                div()
                    .max_w(px(360.))
                    .truncate()
                    .text_size(px(12.))
                    .text_color(t.text_secondary)
                    .text_center()
                    .child(subtitle),
            );
        if let UiState::Saved(info) = &self.state {
            let mp4 = info.mp4.clone();
            let accent_hover = t.accent_hover;
            let subtle = t.bg_subtle;
            let duration = qrecord_core::time::format_elapsed(info.duration_s.round() as u64);
            let size = format!("{:.1} MB", info.size_bytes as f64 / 1_048_576.0);
            let fps = info.frames as f64 / info.duration_s.max(0.001);
            card = card
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(t.text_disabled)
                        .child(format!(
                            "{} · {} frames · {:.0} fps · {}",
                            duration, info.frames, fps, size
                        )),
                )
                .child(
                    div()
                        .pt(px(2.))
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("saved-open")
                                .h(px(28.))
                                .px_3()
                                .rounded(px(6.))
                                .bg(t.accent)
                                .text_color(t.accent_on)
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .flex()
                                .items_center()
                                .gap_1()
                                .cursor_pointer()
                                .hover(move |s| s.bg(accent_hover))
                                .on_click(
                                    cx.listener(move |this, _, _, cx| {
                                        this.open_recording(&mp4, cx)
                                    }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(crate::fluent::icon(
                                            crate::fluent::PLAY,
                                            t.accent_on,
                                            12.,
                                        ))
                                        .child("Play"),
                                ),
                        )
                        .child(
                            div()
                                .id("saved-folder")
                                .h(px(28.))
                                .px_3()
                                .rounded(px(6.))
                                .border_1()
                                .border_color(t.stroke)
                                .text_size(px(12.))
                                .text_color(t.text_primary)
                                .flex()
                                .items_center()
                                .gap_1()
                                .cursor_pointer()
                                .hover(move |s| s.bg(subtle))
                                .on_click(cx.listener(|this, _, _, cx| this.open_output_folder(cx)))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(crate::fluent::icon(
                                            crate::fluent::FOLDER_OPEN,
                                            t.text_primary,
                                            13.,
                                        ))
                                        .child("Open folder"),
                                ),
                        ),
                );
        }

        div().flex_none().px_4().pt_3().child(card)
    }

    fn recents_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.theme;
        let count = self.recents.len();
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Recent"),
            )
            .child(
                div()
                    .id("refresh-recents")
                    .text_size(px(12.))
                    .text_color(t.text_secondary)
                    .cursor_pointer()
                    .hover(|s| s.text_color(t.accent))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_recents(cx)))
                    .child("Refresh"),
            );

        let list = if count == 0 {
            div()
                .w_full()
                .py_3()
                .flex()
                .justify_center()
                .text_size(px(12.))
                .text_color(t.text_disabled)
                .child("Recordings you save to this folder will appear here.")
                .into_any_element()
        } else {
            div()
                .w_full()
                .flex()
                .flex_col()
                .children(self.recents.iter().enumerate().map(|(i, r)| {
                    let path = r.path.clone();
                    div()
                        .id(("recent-row", i))
                        .h(px(48.))
                        .px_3()
                        .flex()
                        .items_center()
                        .justify_between()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|s| s.bg(t.bg_subtle))
                        .on_click(cx.listener(move |this, _, _, cx| this.open_recording(&path, cx)))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(div().text_size(px(13.)).child(r.name.clone()))
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(t.text_secondary)
                                        .child(format!("{:.1} MB · click to play", r.size_mb)),
                                ),
                        )
                        .child(div().text_size(px(12.)).text_color(t.accent).child("MP4"))
                }))
                .into_any_element()
        };

        div()
            .flex_1()
            .min_h(px(0.))
            .px_4()
            .pt_4()
            .flex()
            .flex_col()
            .gap_2()
            .child(header)
            .child(
                div()
                    .w_full()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(t.stroke)
                    .bg(t.bg_card)
                    .overflow_hidden()
                    .child(list),
            )
    }

    fn status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.theme;
        let right: SharedString = match &self.state {
            UiState::Recording { frames, .. } => format!(
                "● REC {} · {} frames · {} fps",
                qrecord_core::time::format_elapsed(self.elapsed_secs()),
                frames,
                self.config.encoder.fps
            )
            .into(),
            UiState::Countdown(n) => format!("Starting in {n} s").into(),
            UiState::Stopping => "Saving…".into(),
            UiState::Saved(info) => format!(
                "{} · {} · {:.1} MB",
                qrecord_core::time::format_elapsed(info.duration_s.round() as u64),
                short_backend(&info.backend),
                info.size_bytes as f64 / 1_048_576.0
            )
            .into(),
            UiState::Failed(_) => "See log for details".into(),
            UiState::Idle => format!(
                "Ready · {} fps · {} kbps",
                self.config.encoder.fps, self.config.encoder.bitrate_kbps
            )
            .into(),
        };
        div()
            .flex_none()
            .h(px(40.))
            .px_4()
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(12.))
            .text_color(t.text_secondary)
            .child(
                div()
                    .id("open-folder")
                    .cursor_pointer()
                    .hover(|s| s.text_color(t.accent))
                    .on_click(cx.listener(|this, _, _, cx| this.open_folder(cx)))
                    .child("Open folder"),
            )
            .child(div().flex().items_center().gap_2().child(right))
    }
}

impl MainView {
    /// Compact recording bar: the main window resized to 330×60 while recording.
    /// Drag anywhere on the left side to move it; Stop ends the recording.
    fn compact_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.theme;
        let (elapsed, frames, stopping, paused, mic, mic_on) = match &self.state {
            UiState::Recording {
                frames,
                paused,
                mic,
                mic_on,
                ..
            } => (
                qrecord_core::time::format_elapsed(self.elapsed_secs()),
                *frames,
                false,
                *paused,
                *mic,
                *mic_on,
            ),
            UiState::Stopping => (
                qrecord_core::time::format_elapsed(self.elapsed_secs()),
                0,
                true,
                false,
                false,
                false,
            ),
            _ => (String::from("00:00"), 0, false, false, false, false),
        };
        let text_secondary = t.text_secondary;
        let stroke = t.stroke;
        let subtle = t.bg_subtle;
        div()
            .size_full()
            .flex()
            .items_center()
            .rounded(px(12.))
            .border_1()
            .border_color(t.stroke_strong)
            .bg(t.bg_layer)
            .text_color(t.text_primary)
            .font_family("Segoe UI Variable Text")
            .overflow_hidden()
            .child(
                div()
                    .id("bar-drag")
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_1()
                    .h_full()
                    .pl_4()
                    .on_mouse_down(MouseButton::Left, |_, _, _| {
                        crate::exclude::begin_window_drag_by_title("QRecord");
                    })
                    .child(if paused {
                        div()
                            .size(px(10.))
                            .rounded_full()
                            .border_1()
                            .border_color(t.recording)
                            .into_any_element()
                    } else {
                        crate::fluent::icon(crate::fluent::RECORD, t.recording, 12.)
                            .into_any_element()
                    })
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(elapsed),
                    )
                    .child(div().text_size(px(11.)).text_color(text_secondary).child(
                        if stopping {
                            "Saving…".to_string()
                        } else if paused {
                            "Paused".to_string()
                        } else {
                            format!("{frames} f")
                        },
                    )),
            )
            .when(mic && !stopping, |s| {
                s.child(
                    div()
                        .id("bar-mic")
                        .size(px(34.))
                        .mr_1()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(if mic_on { stroke } else { t.recording })
                        .when(!mic_on, |s| s.bg(t.accent_tint))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |st| st.bg(subtle))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_mic(cx)))
                        .child(crate::fluent::icon(
                            if mic_on {
                                crate::fluent::MIC
                            } else {
                                crate::fluent::MIC_OFF
                            },
                            if mic_on { t.text_primary } else { t.recording },
                            18.,
                        )),
                )
            })
            .when(!stopping, |s| {
                s.child(
                    div()
                        .id("bar-pause")
                        .size(px(34.))
                        .mr_1()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(stroke)
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |st| st.bg(subtle))
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_pause(cx)))
                        .child(crate::fluent::icon(
                            if paused {
                                crate::fluent::PLAY
                            } else {
                                crate::fluent::PAUSE
                            },
                            t.text_primary,
                            18.,
                        )),
                )
            })
            .child(
                div()
                    .id("bar-stop")
                    .h(px(36.))
                    .px_3()
                    .mr_2()
                    .rounded(px(8.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .bg(if stopping {
                        t.text_disabled
                    } else {
                        gpui::rgb(0xC42B1C)
                    })
                    .text_color(gpui::rgb(0xFFFFFF))
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(!stopping, |s| {
                        s.cursor_pointer()
                            .hover(|st| st.bg(gpui::rgb(0xD6453A)))
                            .on_click(cx.listener(|this, _, _, cx| this.request_stop(cx)))
                    })
                    .child(crate::fluent::icon(
                        crate::fluent::STOP,
                        gpui::rgb(0xFFFFFF),
                        12.,
                    ))
                    .child("Stop"),
            )
    }
}

impl MainView {
    /// Small pill button / segmented choice used by the settings page and the
    /// recovery banner.
    fn choice_chip(
        &self,
        id: (&'static str, usize),
        label: &'static str,
        selected: bool,
        cx: &mut Context<Self>,
        on_select: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        let t = &self.theme;
        let accent = t.accent;
        let accent_tint = t.accent_tint;
        let stroke = t.stroke;
        let text_secondary = t.text_secondary;
        let subtle = t.bg_subtle;
        div()
            .id(id)
            .h(px(26.))
            .px_3()
            .rounded(px(6.))
            .border_1()
            .border_color(if selected { accent } else { stroke })
            .when(selected, |s| s.bg(accent_tint).text_color(accent))
            .when(!selected, |s| {
                s.text_color(text_secondary).hover(move |st| st.bg(subtle))
            })
            .text_size(px(12.))
            .flex()
            .items_center()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| on_select(this, cx)))
            .child(label)
            .into_any_element()
    }

    fn setting_row(
        &self,
        label: &'static str,
        hint: impl Into<SharedString>,
        control: AnyElement,
    ) -> AnyElement {
        let t = &self.theme;
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .py_2()
            .border_b_1()
            .border_color(t.stroke)
            .child(
                div()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(t.text_primary)
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(t.text_secondary)
                            .truncate()
                            .child(hint.into()),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(control),
            )
            .into_any_element()
    }

    fn settings_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.theme;
        let cfg = &self.config;
        let path_text = cfg.output.dir.display().to_string();

        let folder_control = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                self.choice_chip(("settings-folder", 0), "Open", false, cx, |this, cx| {
                    this.open_output_folder(cx)
                }),
            )
            .child(
                self.choice_chip(("settings-folder", 1), "Reset", false, cx, |this, cx| {
                    this.config.output.dir = qrecord_core::paths::default_output_dir();
                    this.recents = load_recents(&this.config.output.dir);
                    this.persist_config(cx);
                }),
            )
            .into_any_element();

        let fps_control = div()
            .flex()
            .items_center()
            .gap_1()
            .child(self.choice_chip(
                ("fps", 30),
                "30 fps",
                cfg.encoder.fps == 30,
                cx,
                |this, cx| {
                    this.config.encoder.fps = 30;
                    this.persist_config(cx);
                },
            ))
            .child(self.choice_chip(
                ("fps", 60),
                "60 fps",
                cfg.encoder.fps == 60,
                cx,
                |this, cx| {
                    this.config.encoder.fps = 60;
                    this.persist_config(cx);
                },
            ))
            .into_any_element();

        let mut bitrate_control = div().flex().items_center().gap_1();
        for mbps in [6usize, 8, 12, 20] {
            let selected = cfg.encoder.bitrate_kbps == mbps as u32 * 1000;
            let label: &'static str = match mbps {
                6 => "6 Mbps",
                8 => "8 Mbps",
                12 => "12 Mbps",
                _ => "20 Mbps",
            };
            bitrate_control = bitrate_control.child(self.choice_chip(
                ("bitrate", mbps),
                label,
                selected,
                cx,
                move |this, cx| {
                    this.config.encoder.bitrate_kbps = mbps as u32 * 1000;
                    this.persist_config(cx);
                },
            ));
        }

        let mut backend_control = div().flex().items_center().gap_1();
        for (idx, (value, label)) in [
            ("auto", "Auto"),
            ("hardware", "Hardware"),
            ("software", "Software"),
        ]
        .into_iter()
        .enumerate()
        {
            let selected = cfg.encoder.backend == value;
            backend_control = backend_control.child(self.choice_chip(
                ("backend", idx),
                label,
                selected,
                cx,
                move |this, cx| {
                    this.config.encoder.backend = value.to_string();
                    this.persist_config(cx);
                },
            ));
        }

        let system_control = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                self.choice_chip(("sysaudio", 0), "Off", !cfg.audio.system, cx, |this, cx| {
                    this.config.audio.system = false;
                    this.persist_config(cx);
                }),
            )
            .child(
                self.choice_chip(("sysaudio", 1), "On", cfg.audio.system, cx, |this, cx| {
                    this.config.audio.system = true;
                    this.persist_config(cx);
                }),
            )
            .into_any_element();

        let mic_control = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                self.choice_chip(("mic", 0), "Off", !cfg.audio.mic, cx, |this, cx| {
                    this.config.audio.mic = false;
                    this.persist_config(cx);
                }),
            )
            .child(
                self.choice_chip(("mic", 1), "On", cfg.audio.mic, cx, |this, cx| {
                    this.config.audio.mic = true;
                    this.persist_config(cx);
                }),
            )
            .into_any_element();

        let mic_sep_control = div()
            .flex()
            .items_center()
            .gap_1()
            .child(self.choice_chip(
                ("mic-sep", 0),
                "Off",
                !cfg.audio.mic_separate,
                cx,
                |this, cx| {
                    this.config.audio.mic_separate = false;
                    this.persist_config(cx);
                },
            ))
            .child(self.choice_chip(
                ("mic-sep", 1),
                "On",
                cfg.audio.mic_separate,
                cx,
                |this, cx| {
                    this.config.audio.mic_separate = true;
                    this.persist_config(cx);
                },
            ))
            .into_any_element();

        let cursor_control = div()
            .flex()
            .items_center()
            .gap_1()
            .child(self.choice_chip(
                ("cursor", 0),
                "Hidden",
                !cfg.capture.cursor,
                cx,
                |this, cx| {
                    this.config.capture.cursor = false;
                    this.persist_config(cx);
                },
            ))
            .child(self.choice_chip(
                ("cursor", 1),
                "Shown",
                cfg.capture.cursor,
                cx,
                |this, cx| {
                    this.config.capture.cursor = true;
                    this.persist_config(cx);
                },
            ))
            .into_any_element();

        let mut delay_control = div().flex().items_center().gap_1();
        for secs in [0usize, 3, 5, 10] {
            let selected = cfg.capture.countdown_s.min(10) as usize == secs;
            let label: &'static str = match secs {
                0 => "Off",
                3 => "3 s",
                5 => "5 s",
                _ => "10 s",
            };
            delay_control = delay_control.child(self.choice_chip(
                ("countdown", secs),
                label,
                selected,
                cx,
                move |this, cx| {
                    this.delay_s = secs as u32;
                    this.config.capture.countdown_s = secs as u32;
                    this.persist_config(cx);
                },
            ));
        }

        let mut theme_control = div().flex().items_center().gap_1();
        for (idx, (value, label)) in [("system", "System"), ("light", "Light"), ("dark", "Dark")]
            .into_iter()
            .enumerate()
        {
            let selected = cfg.ui.theme == value;
            theme_control = theme_control.child(self.choice_chip(
                ("theme", idx),
                label,
                selected,
                cx,
                move |this, cx| {
                    this.config.ui.theme = value.to_string();
                    this.persist_config(cx);
                    this.apply_theme(cx);
                },
            ));
        }

        let header =
            div()
                .flex()
                .items_center()
                .justify_between()
                .pb_1()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .text_size(px(16.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text_primary)
                                .child("Settings"),
                        )
                        .child(div().text_size(px(11.)).text_color(t.text_secondary).child(
                            "Changes apply to the next recording and are saved immediately.",
                        )),
                )
                .child(
                    self.choice_chip(("settings-done", 0), "Done", true, cx, |this, cx| {
                        this.settings_open = false;
                        cx.notify();
                    }),
                );

        div()
            .id("settings-page")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .px_4()
            .pt_2()
            .flex()
            .flex_col()
            .child(header)
            .child(self.setting_row(
                "Appearance",
                "Follow Windows, or force Light/Dark.",
                theme_control.into_any_element(),
            ))
            .child(self.setting_row("Output folder", path_text, folder_control))
            .child(self.setting_row(
                "Frame rate",
                "Capture and encode rate; 30 fps halves CPU use on slower machines.",
                fps_control,
            ))
            .child(self.setting_row(
                "Bitrate",
                "Higher is sharper and larger.",
                bitrate_control.into_any_element(),
            ))
            .child(self.setting_row(
                "Encoder",
                "Hardware is tried first when available; software always works.",
                backend_control.into_any_element(),
            ))
            .child(self.setting_row(
                "System audio",
                "Default playback device (WASAPI loopback), mixed as AAC-LC.",
                system_control,
            ))
            .child(self.setting_row(
                "Microphone",
                "Default microphone, mixed with system audio.",
                mic_control,
            ))
            .child(self.setting_row(
                "Separate mic file",
                "Writes <recording>.mic.wav next to the video on the same timeline; not mixed into the main audio.",
                mic_sep_control,
            ))
            .child(self.setting_row(
                "Capture cursor",
                "Draw the mouse pointer in recordings.",
                cursor_control,
            ))
            .child(self.setting_row(
                "Countdown",
                "Delay before recording starts.",
                delay_control.into_any_element(),
            ))
            .into_any_element()
    }

    fn recovery_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.recovered.is_empty() {
            return div().into_any_element();
        }
        let t = &self.theme;
        let ok = self.recovered.iter().filter(|i| i.ok).count();
        let title = if ok > 0 {
            format!(
                "Recovered {ok} unfinished recording{}",
                if ok == 1 { "" } else { "s" }
            )
        } else {
            "Unfinished recording could not be repaired".to_string()
        };
        let mut card = div()
            .flex_none()
            .mx_4()
            .mt_3()
            .px_3()
            .py_2()
            .rounded(px(8.))
            .border_1()
            .border_color(t.accent)
            .bg(t.accent_tint)
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_primary)
                            .child(title),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(self.choice_chip(
                                ("recovery", 0),
                                "Open folder",
                                false,
                                cx,
                                |this, cx| this.open_output_folder(cx),
                            ))
                            .child(self.choice_chip(
                                ("recovery", 1),
                                "Dismiss",
                                false,
                                cx,
                                |this, cx| {
                                    this.recovered.clear();
                                    cx.notify();
                                },
                            )),
                    ),
            );
        for (i, item) in self.recovered.iter().take(3).enumerate() {
            let line = if item.ok {
                let mut s = format!(
                    "{} \u{2014} {:.2} s, {} fragments salvaged",
                    item.name, item.duration_s, item.fragments
                );
                if item.lost_bytes > 0 {
                    s.push_str(&format!(", {} tail bytes discarded", item.lost_bytes));
                }
                s
            } else {
                format!(
                    "{} \u{2014} {}",
                    item.name,
                    item.error
                        .clone()
                        .unwrap_or_else(|| "could not be recovered".into())
                )
            };
            let icon = crate::fluent::icon(
                if item.ok {
                    crate::fluent::CHECKMARK
                } else {
                    crate::fluent::WARNING
                },
                if item.ok { t.success } else { t.danger },
                13.,
            );
            let mut row = div()
                .id(("recovery-item", i))
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(11.))
                .text_color(t.text_primary)
                .child(icon)
                .child(div().child(line));
            if item.ok {
                let path = item.mp4.clone();
                row = row
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.open_recording(&path, cx)));
            }
            card = card.child(row);
        }
        if self.recovered.len() > 3 {
            card = card.child(
                div()
                    .text_size(px(11.))
                    .text_color(t.text_secondary)
                    .child(format!("… and {} more", self.recovered.len() - 3)),
            );
        }
        card.into_any_element()
    }

    fn picker_page(
        &self,
        title: &'static str,
        hint: &'static str,
        rows: Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = &self.theme;
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .pb_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text_primary)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(t.text_secondary)
                            .child(hint),
                    ),
            )
            .child(
                self.choice_chip(("picker-cancel", 0), "Cancel", false, cx, |this, cx| {
                    this.close_pickers(cx)
                }),
            );
        div()
            .id("picker-page")
            .flex_1()
            .min_h(px(0.))
            .px_4()
            .pt_2()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("picker-list")
                    .mt_2()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(t.stroke)
                    .bg(t.bg_card)
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .into_any_element()
    }

    fn window_picker_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.theme;
        let Some(windows) = &self.window_picker else {
            return div().into_any_element();
        };
        if windows.is_empty() {
            return self.picker_page(
                "Choose a window to record",
                "No capturable windows were found.",
                vec![
                    div()
                        .p_4()
                        .text_size(px(12.))
                        .text_color(t.text_secondary)
                        .child("Open the application you want to record, then press Record again.")
                        .into_any_element(),
                ],
                cx,
            );
        }
        let rows = windows
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let title = w.title.clone();
                let subtitle = format!(
                    "{} · {}×{}",
                    if w.process.is_empty() {
                        "window"
                    } else {
                        &w.process
                    },
                    w.width,
                    w.height
                );
                div()
                    .id(("window-row", i))
                    .flex_none()
                    .min_h(px(46.))
                    .px_3()
                    .py_2()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(2.))
                    .border_b_1()
                    .border_color(t.stroke)
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg_subtle))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_window(i, cx)))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(t.text_primary)
                            .truncate()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(t.text_secondary)
                            .child(subtitle),
                    )
                    .into_any_element()
            })
            .collect();
        self.picker_page(
            "Choose a window to record",
            "Resizing the window stops and saves the recording.",
            rows,
            cx,
        )
    }

    fn monitor_picker_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = &self.theme;
        let Some(monitors) = &self.monitor_picker else {
            return div().into_any_element();
        };
        if monitors.is_empty() {
            return self.picker_page(
                "Choose a monitor to record",
                "No displays were reported.",
                vec![
                    div()
                        .p_4()
                        .text_size(px(12.))
                        .text_color(t.text_secondary)
                        .child("Monitor capture is unavailable right now.")
                        .into_any_element(),
                ],
                cx,
            );
        }
        let rows = monitors
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let title = format!("{}{}", m.name, if m.primary { "  ·  primary" } else { "" });
                let subtitle = format!(
                    "{}×{} · {} Hz · {}",
                    m.width,
                    m.height,
                    m.refresh_hz,
                    if m.device.is_empty() {
                        "display"
                    } else {
                        &m.device
                    }
                );
                div()
                    .id(("monitor-row", i))
                    .flex_none()
                    .min_h(px(46.))
                    .px_3()
                    .py_2()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(2.))
                    .border_b_1()
                    .border_color(t.stroke)
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg_subtle))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_monitor(i, cx)))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(t.text_primary)
                            .truncate()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(t.text_secondary)
                            .child(subtitle),
                    )
                    .into_any_element()
            })
            .collect();
        self.picker_page(
            "Choose a monitor to record",
            "Records the full selected display.",
            rows,
            cx,
        )
    }
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.compact {
            return self.compact_bar(cx).into_any_element();
        }
        let bg = self.theme.bg_layer;
        let text = self.theme.text_primary;
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .text_color(text)
            .font_family("Segoe UI Variable Text")
            .text_size(px(14.))
            // The OS draws the title bar (native minimise/maximise/close), so
            // the app content starts directly with the action bar.
            .child(self.action_bar(cx));
        if self.settings_open {
            root = root.child(self.settings_section(cx));
        } else if self.window_picker.is_some() {
            root = root.child(self.window_picker_page(cx));
        } else if self.monitor_picker.is_some() {
            root = root.child(self.monitor_picker_page(cx));
        } else {
            root = root
                .child(self.recovery_banner(cx))
                .child(self.preview_card(cx))
                .child(self.recents_section(cx));
        }
        root.child(self.status_bar(cx)).into_any_element()
    }
}

/// "H264 Encoder MFT (hardware failed: …; fell back to software)" → "H264 Encoder MFT".
fn short_backend(backend: &str) -> String {
    backend.split(" (").next().unwrap_or(backend).to_string()
}

fn audio_label(system_audio: bool, mic: bool) -> &'static str {
    match (system_audio, mic) {
        (true, true) => "system audio + mic",
        (true, false) => "system audio",
        (false, true) => "microphone",
        (false, false) => "no audio",
    }
}

fn load_recents(dir: &Path) -> Vec<RecentEntry> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<(SystemTime, RecentEntry)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let path: PathBuf = e.path();
            if path
                .extension()
                .and_then(|x| x.to_str())
                .map(|x| x.eq_ignore_ascii_case("mp4"))
                != Some(true)
            {
                return None;
            }
            let meta = e.metadata().ok()?;
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Some((
                modified,
                RecentEntry {
                    name: path.file_name()?.to_string_lossy().into_owned(),
                    path,
                    size_mb: meta.len() as f64 / (1024.0 * 1024.0),
                },
            ))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.into_iter().take(5).map(|(_, e)| e).collect()
}
