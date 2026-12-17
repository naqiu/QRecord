//! Region selection overlay on an opaque frozen desktop frame.
//!
//! A borderless, topmost window covering the primary monitor. At open it grabs
//! one still frame of the desktop with GDI and displays it full-bleed; the
//! selection area shows the bright original, everything else is dimmed by
//! translucent scrims. Opaque window background is deliberate: GPUI's Windows
//! transparent-window path did not present its first frame until the first
//! physical click, which left the overlay invisible on hotkey. With an opaque
//! window plus a posted zero-size click at the cursor (see
//! `exclude::post_present_probe_by_title`) the scrim and hint bar appear at once.
//!
//! Drag to select, Enter / Record confirms (physical pixel rectangle),
//! Esc / Cancel closes. The overlay window is removed before capture starts.

use std::sync::Arc;

use gpui::{
    Context, FocusHandle, ImageSource, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Render, RenderImage, Task, TitlebarOptions, WeakEntity, Window,
    WindowBounds, WindowKind, WindowOptions, div, img, prelude::*, px, rgb, rgba,
};

use crate::theme::Theme;
use crate::views::MainView;

const MIN_SELECTION_LOGICAL: f32 = 16.0;
/// ~55% black over the frozen desktop frame outside the selection.
const SCRIM: u32 = 0x0000008C;

pub struct RegionOverlay {
    main: WeakEntity<MainView>,
    focus: FocusHandle,
    start: Option<Point<Pixels>>,
    current: Option<Point<Pixels>>,
    dragging: bool,
    theme: Theme,
    scale: f32,
    win_w: f32,
    win_h: f32,
    frame: Option<Arc<RenderImage>>,
    _repaint_task: Option<Task<()>>,
}

impl RegionOverlay {
    pub fn new(
        main: WeakEntity<MainView>,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let scale = window.scale_factor();
        let bounds = window.bounds();
        let (mut win_w, mut win_h) = (bounds.size.width.as_f32(), bounds.size.height.as_f32());
        if win_w < 16.0 || win_h < 16.0 {
            if let Some(display) = cx.primary_display() {
                let b = display.bounds();
                win_w = b.size.width.as_f32();
                win_h = b.size.height.as_f32();
            }
        }
        // Frozen desktop frame (BGRA top-down, the byte order GPUI's
        // RenderImage expects). A failure here still leaves a usable dark
        // selector with the hint bar and mouse handling.
        let frame = match crate::screen_grab::grab_primary_screen() {
            Ok((w, h, bgra)) => match image::RgbaImage::from_raw(w, h, bgra) {
                Some(buffer) => {
                    let render = RenderImage::new(vec![image::Frame::new(buffer)]);
                    tracing::info!("region overlay: frozen desktop frame {w}x{h}");
                    Some(Arc::new(render))
                }
                None => {
                    tracing::warn!(
                        "region overlay: screen grab produced an invalid buffer {w}x{h}"
                    );
                    None
                }
            },
            Err(e) => {
                tracing::warn!(
                    "region overlay: screen grab failed ({e}); using plain dark backdrop"
                );
                None
            }
        };
        tracing::info!(
            "region overlay created: window {}x{} logical, scale {scale}",
            win_w,
            win_h
        );

        // Extra repaints so the first frame is presented even if the posted
        // present probe arrives before the view is ready.
        let repaint = cx.spawn(async move |this, cx| {
            for _ in 0..3 {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(60))
                    .await;
                if this.update(cx, |_this, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            main,
            focus,
            start: None,
            current: None,
            dragging: false,
            theme,
            scale: if scale > 0.0 { scale } else { 1.0 },
            win_w,
            win_h,
            frame,
            _repaint_task: Some(repaint),
        }
    }

    /// Open the overlay window on the primary display, covering it completely.
    pub fn open(main: WeakEntity<MainView>, theme: Theme, cx: &mut gpui::App) {
        let Some(display) = cx.primary_display() else {
            tracing::error!("region overlay: no primary display");
            return;
        };
        let bounds = display.bounds();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("QRecord Region".into()),
                appears_transparent: true,
                traffic_light_position: None,
            }),
            kind: WindowKind::Normal,
            window_background: gpui::WindowBackgroundAppearance::Opaque,
            focus: true,
            is_movable: false,
            is_resizable: false,
            ..Default::default()
        };
        cx.open_window(options, move |window, cx| {
            cx.new(|cx| Self::new(main, theme, window, cx))
        })
        .detach_and_log_err(cx);
        // GPUI windows are not topmost on Windows; pin the overlay above every
        // normal window and make it the active window (which also makes GPUI
        // present the first frame).
        std::thread::Builder::new()
            .name("qrecord.overlay-top".into())
            .spawn(|| {
                let ok = crate::exclude::set_topmost_by_title("QRecord Region", true, 3000);
                crate::exclude::nudge_cursor();
                let probe = crate::exclude::post_present_probe_by_title("QRecord Region");
                tracing::info!("region overlay topmost: {ok}, present probe posted: {probe}");
            })
            .ok();
    }

    /// Selection in window-local logical pixels as `(x0, y0, x1, y1)`.
    fn selection(&self) -> Option<(f32, f32, f32, f32)> {
        let (a, b) = (self.start?, self.current?);
        let x0 = a.x.as_f32().min(b.x.as_f32());
        let y0 = a.y.as_f32().min(b.y.as_f32());
        let x1 = a.x.as_f32().max(b.x.as_f32());
        let y1 = a.y.as_f32().max(b.y.as_f32());
        if x1 - x0 < 1.0 || y1 - y0 < 1.0 {
            return None;
        }
        Some((x0, y0, x1, y1))
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((x0, y0, x1, y1)) = self.selection() else {
            return; // nothing selected yet: ignore Enter
        };
        if (x1 - x0) < MIN_SELECTION_LOGICAL || (y1 - y0) < MIN_SELECTION_LOGICAL {
            return;
        }
        let s = self.scale;
        let px0 = (x0 * s).round().max(0.0) as u32;
        let py0 = (y0 * s).round().max(0.0) as u32;
        let pw = ((x1 - x0) * s).round().max(2.0) as u32;
        let ph = ((y1 - y0) * s).round().max(2.0) as u32;
        let region = Some([px0, py0, pw, ph]);
        tracing::info!("region selected: {:?} physical pixels (scale {s})", region);
        let _ = self
            .main
            .update(cx, |main, cx| main.start_region_recording(region, cx));
        window.remove_window();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.main.update(cx, |main, _| main.overlay_closed());
        window.remove_window();
    }

    fn handle_mouse_down(
        &mut self,
        ev: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // With a finished selection, a click inside it confirms the recording
        // (mouse-only flow); anywhere else starts a new selection.
        if !self.dragging {
            if let Some((x0, y0, x1, y1)) = self.selection() {
                let (px, py) = (ev.position.x.as_f32(), ev.position.y.as_f32());
                if px >= x0
                    && px <= x1
                    && py >= y0
                    && py <= y1
                    && (x1 - x0) >= MIN_SELECTION_LOGICAL
                    && (y1 - y0) >= MIN_SELECTION_LOGICAL
                {
                    self.confirm(window, cx);
                    return;
                }
            }
        }
        self.start = Some(ev.position);
        self.current = Some(ev.position);
        self.dragging = true;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn handle_mouse_move(
        &mut self,
        ev: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dragging {
            self.current = Some(ev.position);
            cx.notify();
        }
    }

    fn handle_mouse_up(
        &mut self,
        _ev: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dragging = false;
        // A click without a drag clears the selection instead of leaving a tiny box.
        match self.selection() {
            Some((x0, y0, x1, y1))
                if (x1 - x0) >= MIN_SELECTION_LOGICAL && (y1 - y0) >= MIN_SELECTION_LOGICAL => {}
            _ => {
                self.start = None;
                self.current = None;
            }
        }
        cx.notify();
    }

    fn handle_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev.keystroke.key.as_str() {
            "escape" => self.cancel(window, cx),
            "enter" => self.confirm(window, cx),
            _ => {}
        }
    }
}

impl Render for RegionOverlay {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = &self.theme;
        let accent = t.accent;
        let card = t.bg_card;
        let text_primary = t.text_primary;
        let selection = self.selection();
        let dragging = self.dragging;
        let scale = self.scale;
        let (win_w, win_h) = (self.win_w, self.win_h);

        let mut root = div()
            .id("overlay-root")
            .size_full()
            .bg(rgb(0x101010))
            .track_focus(&self.focus)
            .on_key_down(
                cx.listener(|this, ev: &KeyDownEvent, window, cx| this.handle_key(ev, window, cx)),
            );

        // Frozen desktop frame, stretched to the window.
        if let Some(frame) = &self.frame {
            root = root.child(
                img(ImageSource::Render(frame.clone()))
                    .absolute()
                    .left(px(0.))
                    .top(px(0.))
                    .w(px(win_w))
                    .h(px(win_h)),
            );
        }

        // Without a selection the whole frozen desktop is dimmed; with one, only
        // the four rectangles around the selection are dimmed and the selection
        // itself shows the bright original frame through a clipped viewport.
        if selection.is_none() {
            root = root.child(
                div()
                    .absolute()
                    .left(px(0.))
                    .top(px(0.))
                    .w(px(win_w))
                    .h(px(win_h))
                    .bg(rgba(SCRIM)),
            );
        }

        // Interaction layer: owns the mouse drag. Visual children above it never
        // block these events unless they have their own click handlers.
        let backdrop = div()
            .id("overlay-backdrop")
            .absolute()
            .left(px(0.))
            .top(px(0.))
            .w(px(win_w))
            .h(px(win_h))
            .cursor_crosshair()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    this.handle_mouse_down(ev, window, cx)
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                this.handle_mouse_move(ev, window, cx)
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    this.handle_mouse_up(ev, window, cx)
                }),
            );
        root = root.child(backdrop);

        if let Some((x0, y0, x1, y1)) = selection {
            let w = x1 - x0;
            let h = y1 - y0;
            let scrim = rgba(SCRIM);
            // Four scrim rectangles around the selection.
            root = root
                .child(
                    div()
                        .absolute()
                        .left(px(0.))
                        .top(px(0.))
                        .w(px(win_w))
                        .h(px(y0))
                        .bg(scrim),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(0.))
                        .top(px(y1))
                        .w(px(win_w))
                        .h(px(win_h - y1))
                        .bg(scrim),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(0.))
                        .top(px(y0))
                        .w(px(x0))
                        .h(px(h))
                        .bg(scrim),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(x1))
                        .top(px(y0))
                        .w(px(win_w - x1))
                        .h(px(h))
                        .bg(scrim),
                );
            // Bright hole: the original frame offset so the selected region sits at (0,0) inside the clip.
            if let Some(frame) = &self.frame {
                root = root.child(
                    div()
                        .absolute()
                        .left(px(x0))
                        .top(px(y0))
                        .w(px(w))
                        .h(px(h))
                        .overflow_hidden()
                        .child(
                            img(ImageSource::Render(frame.clone()))
                                .absolute()
                                .left(px(-x0))
                                .top(px(-y0))
                                .w(px(win_w))
                                .h(px(win_h)),
                        ),
                );
            }
            // Selection frame.
            root = root.child(
                div()
                    .absolute()
                    .left(px(x0))
                    .top(px(y0))
                    .w(px(w))
                    .h(px(h))
                    .border_1()
                    .border_color(accent)
                    .rounded(px(1.)),
            );
            // Size badge (physical pixels, what will be recorded).
            let pw = (w * scale).round() as u32;
            let ph = (h * scale).round() as u32;
            let badge = div()
                .absolute()
                .left(px(x0))
                .top(if y0 > 36.0 {
                    px(y0 - 30.0)
                } else {
                    px(y0 + 8.0)
                })
                .h(px(24.))
                .px_2()
                .rounded(px(4.))
                .bg(card)
                .border_1()
                .border_color(t.stroke)
                .flex()
                .items_center()
                .text_size(px(12.))
                .text_color(text_primary)
                .child(format!("{pw} × {ph}"));
            root = root.child(badge);
        }

        // Bottom hint pill: same construction as the size badge (one absolute
        // div with a single text child), the shape that renders reliably here.
        let hint_text: String = if selection.is_none() {
            "Drag to select a region  ·  Esc cancels".to_string()
        } else if dragging {
            "Release to finish the selection".to_string()
        } else {
            "Click inside the selection or press Enter to record  ·  Esc cancels".to_string()
        };
        let hint_w = 440.0f32;
        let hint_left = ((win_w - hint_w) / 2.0).max(0.0);
        let hint_top = (win_h - 56.0).max(0.0);
        root = root.child(
            div()
                .absolute()
                .left(px(hint_left))
                .top(px(hint_top))
                .w(px(hint_w))
                .h(px(36.))
                .rounded(px(8.))
                .bg(card)
                .border_1()
                .border_color(t.stroke)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(text_primary)
                .child(hint_text),
        );
        root
    }
}
