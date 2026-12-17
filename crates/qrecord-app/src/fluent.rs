//! Microsoft Fluent System Icons (https://github.com/microsoft/fluentui-system-icons),
//! MIT licensed — see `assets/fluent-icons/LICENSE`. The SVGs are embedded as
//! alpha masks; GPUI tints them with the theme's text colour.

use gpui::{Rgba, Svg, prelude::*, px, svg};

pub const RECORD: &[u8] = include_bytes!("../assets/fluent-icons/record_16_filled.svg");
pub const SELECT_OBJECT: &[u8] =
    include_bytes!("../assets/fluent-icons/select_object_20_regular.svg");
pub const WINDOW: &[u8] = include_bytes!("../assets/fluent-icons/window_20_regular.svg");
pub const FULLSCREEN: &[u8] =
    include_bytes!("../assets/fluent-icons/full_screen_maximize_20_regular.svg");
pub const DESKTOP: &[u8] = include_bytes!("../assets/fluent-icons/desktop_20_regular.svg");
pub const SETTINGS: &[u8] = include_bytes!("../assets/fluent-icons/settings_20_regular.svg");
pub const MIC: &[u8] = include_bytes!("../assets/fluent-icons/mic_20_regular.svg");
pub const MIC_OFF: &[u8] = include_bytes!("../assets/fluent-icons/mic_off_20_regular.svg");
pub const PAUSE: &[u8] = include_bytes!("../assets/fluent-icons/pause_20_filled.svg");
pub const PLAY: &[u8] = include_bytes!("../assets/fluent-icons/play_20_filled.svg");
pub const STOP: &[u8] = include_bytes!("../assets/fluent-icons/stop_16_filled.svg");
pub const CHECKMARK: &[u8] = include_bytes!("../assets/fluent-icons/checkmark_20_regular.svg");
pub const CHEVRON_DOWN: &[u8] = include_bytes!("../assets/fluent-icons/chevron_down_16_filled.svg");
pub const FOLDER_OPEN: &[u8] = include_bytes!("../assets/fluent-icons/folder_open_20_regular.svg");
pub const DISMISS_CIRCLE: &[u8] =
    include_bytes!("../assets/fluent-icons/dismiss_circle_20_filled.svg");
pub const WARNING: &[u8] = include_bytes!("../assets/fluent-icons/warning_20_regular.svg");

/// A Fluent icon at `size` logical pixels, tinted with `color`.
pub fn icon(data: &'static [u8], color: Rgba, size: f32) -> Svg {
    svg().data(data).size(px(size)).text_color(color)
}
