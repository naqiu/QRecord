# QRecord

A lightweight Windows screen recorder with a Snipping-Tool-style workflow, built in Rust with GPUI,
Windows Graphics Capture and Media Foundation.

Pick a region, window or monitor, press Record, and get a ready-to-play MP4. Recording is crash-safe:
footage is written in one-second fragments and interrupted recordings are recovered automatically on the
next launch.

## Features

- **Capture modes:** region (drag a selection over a frozen desktop frame), a specific window, full
  screen, or a chosen monitor.
- **Global hotkey:** `Win+Shift+Q` opens region selection when idle and stops the current recording.
  (`Win+Shift+R` is reserved by Windows Snipping Tool on current Windows 11 builds.)
- **Compact recording bar:** while recording, the main window becomes a slim, movable, borderless bar
  with a live timer, frame counter, pause/resume, microphone mute, and Stop.
- **Audio:** system playback (WASAPI loopback) and microphone, mixed to stereo AAC-LC at 48 kHz and
  written into the MP4. An optional **separate mic file** mode writes the microphone to
  `<recording>.mic.wav` on the same timeline instead of mixing it into the main track.
- **Crash-safe output:** fragmented MP4 with a per-fragment fsync and journal. A kill or power cut loses
  at most about one second; the next launch repairs and remuxes the recording to a standard MP4.
- **Native Windows integration:** system title bar, tray icon with menu (Open / New recording / Settings /
  Open folder / Quit), single-instance guard, and self-exclusion from capture (`WDA_EXCLUDEFROMCAPTURE`).
- **Appearance:** System / Light / Dark theme in Settings. System follows Windows live; Light and Dark
  force the Fluent palette and the native title bar colours.
- **Telemetry sidecar:** every recording gets a small `.json` file with duration, frame rate, audio
  length, encoder backend, dropped-frame counters, per-frame convert/encode timings and stop reason.
- **Settings:** output folder, frame rate (30/60), bitrate, encoder backend (Auto / Hardware / Software),
  system audio, microphone, separate mic file, capture cursor, countdown and appearance. Changes are
  saved immediately.

## Requirements

- Windows 10 (1809+) or Windows 11, x64.
- Rust 1.90 or newer with the MSVC toolchain (`x86_64-pc-windows-msvc`).
- Visual Studio Build Tools (C++ workload) and a Windows 10/11 SDK (`rc.exe`, `fxc.exe`).
- A Direct3D 11 capable GPU. Software rendering and software H.264 encoding are used as fallbacks.

Linux and macOS are not supported.

## Build

```powershell
# debug build
cargo build -p qrecord-app

# release build (thin LTO; slow on first build, ~2-5 min incremental)
cargo build --release -p qrecord-app

# tests
cargo test --workspace
```

The executable is written to `target\release\qrecord.exe` (or `target\debug\qrecord.exe`).

The application icon is embedded with the Windows SDK resource compiler. If `rc.exe` is not on `PATH`,
run the build from a Developer Command Prompt or add the SDK `x64` bin directory to `PATH`.

GPUI's Direct3D 11 renderer compiles HLSL with `fxc.exe` at build time. If the SDK is installed in a
non-standard location, point `GPUI_FXC_PATH` at `fxc.exe` before building. `scripts\cargo.bat` is a small
helper that does this automatically when possible.

## Usage

1. Start `qrecord.exe`. It stays in the tray and can be reopened from the tray icon.
2. Choose a capture mode in the action bar, or press `Win+Shift+Q` for region selection.
3. Press **Record**. With a countdown configured, recording starts after the chosen delay.
4. Use the floating bar to pause/resume, mute or unmute the microphone, or stop.
5. When stopped, the recording is remuxed to
   `%USERPROFILE%\Videos\QRecord\Recording YYYY-MM-DD HH-MM-SS.mp4` and listed under **Recent**.
   Click a recent recording or **Play** to open it in the default player.

### Files and locations

| What | Where |
| --- | --- |
| Finished recordings | `%USERPROFILE%\Videos\QRecord\Recording <date> <time>.mp4` |
| Separate microphone track (optional) | `<recording>.mic.wav` beside the MP4 (48 kHz, stereo, 16-bit PCM) |
| Telemetry sidecar | `<recording>.json` beside the MP4 |
| In-progress fragments and journal | `<output folder>\.inprogress\` (cleaned up automatically) |
| Configuration | `%APPDATA%\QRecord\config.toml` |
| Logs | `%LOCALAPPDATA%\QRecord\logs\` |
| Crash reports and minidumps | `%LOCALAPPDATA%\QRecord\crashes\` |

If QRecord was closed unexpectedly, the next launch scans `.inprogress`, repairs the last complete
fragment, writes the MP4 and shows what was recovered in a banner.

### Configuration

`config.toml` is created on first save from Settings. Defaults:

```toml
[output]
dir = "C:\\Users\\<you>\\Videos\\QRecord"

[encoder]
backend = "auto"      # auto | hardware | software
codec = "h264"
bitrate_kbps = 12000
fps = 60
keyframe_s = 1        # fragment size, also the maximum footage lost on a crash

[audio]
system = true
mic = false
mic_separate = false  # true: mic -> <recording>.mic.wav, not mixed into MP4 audio
bitrate_kbps = 192

[capture]
cursor = true
countdown_s = 3        # 0-10 seconds

[ui]
theme = "system"       # system | light | dark

[advanced]
inflight_budget_mb = 256
log_level = "info"
```

Environment overrides: `QRECORD_DATA_DIR` redirects the local data directory (logs, crash dumps, icons);
when set it is also used as the configuration directory.

## Project layout

```text
crates/
  qrecord-app      GPUI desktop UI: main window, region overlay, compact bar, settings, tray, hotkey
  qrecord-core     Config, paths, logging, crash handler (minidump + exception report)
  qrecord-capture  Windows Graphics Capture session (monitor/window targets, newest-frame slot)
  qrecord-media    BGRA→NV12 conversion, H.264 MFT encoder, WASAPI audio capture, recording pipeline
  qrecord-mux      Fragmented MP4 writer, fsync journal, recovery scanner, MP4 remuxer
  qrecord-probe    Capability report: adapters, Media Foundation, encoder MFTs
  qrecord-app/assets/fluent-icons/   Embedded Microsoft Fluent System Icons (MIT)
```

### How it fits together

- **Capture:** Windows Graphics Capture delivers BGRA frames into a single newest-frame slot; slow
  consumers simply skip stale frames instead of building a queue.
- **Video:** frames are cropped if needed, converted BGRA→NV12 with SSE4.1/AVX2 (scalar fallback), and
  encoded by an H.264 Media Foundation transform. Hardware encoders are tried first; the software
  encoder is the guaranteed fallback. The timeline follows capture timestamps, not frame counts.
- **Audio:** WASAPI loopback and the microphone are mixed to a 48 kHz stereo timeline driven by the same
  first-frame clock as the video. AAC-LC is encoded with the Media Foundation AAC encoder. The audio
  thread runs at MMCSS audio priority; pauses and microphone mutes are cut from the timeline.
- **Storage:** the encoder feeds a fragmented MP4 writer. Each fragment (`moof`/`mdat`) is flushed and
  fsynced and recorded in an append-only CRC journal. On stop, a clean remux writes the final standard
  MP4. On a crash, the scanner keeps only complete fragments and remuxes them.

## Status and limitations

Tested on Windows 11 (build 22631) on an Intel Core i7-6600U / HD Graphics 520 laptop. The workspace has
36 passing tests, including byte-by-byte truncation recovery tests for the muxer and SIMD cross-checks for
pixel conversion.

Known limitations:

- Hardware encoding on the tested Intel GPU (QSV MFT) currently fails at first output and falls back to
  software H.264 encoding. On the 2-core test laptop this reaches roughly 30-45 fps at 1080p depending on
  background load; selecting 30 fps in Settings is recommended on slower machines.
- Window capture follows the selected window; if the window resizes, recording stops cleanly and keeps
  the footage so far.
- Protected/DRM content is captured as black frames.
- Minimum output is whatever the selected mode produces; there is no trimming or editing.
- No installer or code signing yet: run the built executable directly.
- Not affiliated with or endorsed by Microsoft. Windows and Microsoft are trademarks of Microsoft
  Corporation.

## Third-party

- [Microsoft Fluent System Icons](https://github.com/microsoft/fluentui-system-icons) — MIT License. The
  SVG icons used by the UI are embedded from `crates/qrecord-app/assets/fluent-icons/`, with the upstream
  license included in that directory.
- [GPUI](https://github.com/zed-industries/zed) — Apache-2.0.
- Other Rust crates as listed in `Cargo.lock`.

## License

Licensed under either of MIT or Apache-2.0, at your option. See `LICENSE-MIT` and `LICENSE-APACHE`.
