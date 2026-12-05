# SPEC.md — `Video Player` VST3 / CLAP / Standalone Technical Specification

> This specification is the authoritative architecture, scope, and phased build blueprint for `Video Player`. Follow [AGENTS.md](file:///f:/DEV/video%20player%20vst3/AGENTS.md) for non-negotiable engineering rules, verified crate API guardrails, and skill routing.

---

## 1. Product Overview & Scope Boundaries

### 1.1 Purpose
`Video Player` is a Rust-native **VST3 + CLAP + Standalone** media reference plugin designed primarily for film/audio scoring and sound design inside **FL Studio** (Windows x86_64 first, structured cleanly for macOS/Linux later). It locks video and embedded audio playback to the DAW timeline while offering a manual Free-Play toggle for independent previewing.

### 1.2 v1 Feature Scope (In Scope)
1. **Playback Modes (`PlaybackMode`):**
   - **DAW Sync (default):** Locks video frame presentation and embedded audio playback to host transport (`playing`, `pos_samples`/`pos_seconds`, `loop_range_samples`, and stopped scrubbing). Handles pre-roll (`pos_samples < 0`) cleanly by holding frame 0 / black pre-roll without playing negative offsets.
   - **Free-Play Toggle:** Detaches from DAW transport so the user can manually Play/Pause and scrub inside the plugin UI even while the host is stopped.
2. **Embedded Audio Output & Resampling (Instrument / Generator):**
   - Acts as a **0-in / 2-out stereo VST3 / CLAP Instrument (Generator)** (`Instrument | Tools` / `Instrument | Utility | Stereo`).
   - Loads in FL Studio's **Channel Rack** and routes its stereo output to a dedicated Mixer insert.
   - Outputs decoded, resampled embedded video audio (`0.0` silence when paused, stopped, muted, video-only, or no video loaded).
   - Resamples any source audio sample rate/channel layout to the DAW host sample rate (stereo `f32`) on the background media worker thread via `ffmpeg-next::software::resampling` (`swresample`).
   - Provides automatable, smoothed **Video Audio Gain** (`-60.0 dB` to `+12.0 dB`, default `0.0 dB`, `-inf` at floor or explicit mute) and **Video Audio Mute** (`BoolParam`).
   - Applies ~5 ms de-click ramps on play/pause, seek/loop jumps, mute transitions, and ring-buffer underruns.
3. **Resizable Embedded Video Viewport (`egui` on `wgpu`):**
   - Renders decoded RGBA8 frames via a single reused `egui::TextureHandle`, scaled on the worker thread with `swscale` to the target viewport physical size (capped at `1920x1080` in v1) while preserving aspect ratio (letterbox/pillarbox).
   - Resizable plugin window (default `720x460` logical px, minimum `360x240` logical px) via `nice_plug_egui::resizable_window::ResizableWindow` and `ResizeHint`.
4. **Media Loading & Controls:**
   - Native file picker (`rfd::FileDialog` on a background thread) + OS drag-and-drop (Windows COM `IDropTarget` behind a cross-platform `drop_target` abstraction) + explicit empty-state drop zone.
   - Minimal transport bar: Sync / Free-Play toggle, Play/Pause + scrub slider (enabled in Free-Play; read-only indicator in DAW Sync), current/duration time readout, Gain slider + Mute button, filename/resolution/FPS/codec summary, and user-facing non-crashing error banner.
5. **Project State Persistence:**
   - Persists `video_path` (`#[persist = "video_path"]`), `editor_size` (`#[persist = "editor_size"]`), and plugin parameters (`mode`, `video_gain_db`, `video_mute`) across DAW project save/reload (`.flp`).
6. **Packaging & LGPL Compliance:**
   - Bundles `.vst3`, `.clap`, and standalone executable with matched **LGPL-only** FFmpeg shared DLLs and FFmpeg license/notice files.

### 1.3 v2+ Backlog (Explicitly Out of Scope for v1 — Do NOT Implement)
- Detachable pop-out / fullscreen secondary OS window.
- SMPTE timecode HUD overlay, FPS selector override, and timeline start-offset parameter.
- Frame-by-frame stepping (`-1f` / `+1f`) and playback rate controls.
- Hardware-accelerated video decoding (`D3D11VA` / `DXVA2` / `VideoToolbox` / `VAAPI` / direct GPU shared-texture YUV shaders).
- Scoring markers, streamers, punches, or MIDI note clip triggering.
- macOS / Linux native drag-and-drop implementations and cross-platform CI release packaging.

---

## 2. Workspace & Crate Architecture

### 2.1 Repository Layout

```text
video player vst3/
├── AGENTS.md
├── SPEC.md
├── Cargo.toml                  # Workspace manifest + shared dependency versions + release LTO profile
├── bundler.toml                # nice-plug-xtask bundle display name ("Video Player")
├── .cargo/
│   └── config.toml             # [alias] xtask = "run --package xtask --release --"
├── crates/
│   ├── sync-core/              # #![forbid(unsafe_code)] deterministic timeline & sync state machine
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── units.rs        # Seconds, SamplePos, SampleRate, TimelineEpoch newtypes
│   │       └── sync.rs         # SyncState, TransportSnapshot, SyncAction, scrub/loop logic
│   ├── media-engine/           # FFmpeg dynamic loader, decoder, swscale/swresample, frame pool, worker
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── error.rs        # MediaError (thiserror)
│   │       ├── runtime_loader.rs # Windows module-relative LoadLibraryExW + OnceLock init
│   │       ├── frame_pool.rs   # Preallocated 3-slot reusable RGBA8 frame exchange
│   │       ├── decoder.rs      # ffmpeg-next demux/decode, VFR PTS, swscale, swresample
│   │       └── worker.rs       # Coordinated media worker thread, command queue, EOF/seek/audio push
│   └── plugin/                 # nice-plug VST3/CLAP/Standalone wrapper, RT process, egui/wgpu UI
│       ├── Cargo.toml
│       ├── build.rs            # Windows %FFMPEG_DIR%\bin discovery -> /DELAYLOAD + ffmpeg_dlls.rs
│       └── src/
│           ├── lib.rs          # VideoPlayerPlugin, Vst3Plugin, ClapPlugin, nice_export_*!
│           ├── params.rs       # VideoPlayerParams (#[derive(Params)], #[id], #[persist])
│           ├── editor.rs       # VideoPlayerApp (NiceEguiApp), ResizableWindow, TextureHandle, rfd
│           ├── drop_target.rs  # Cross-platform DropTargetGuard + Windows OLE COM IDropTarget
│           └── bin/
│               └── standalone.rs # nice_export_standalone::<VideoPlayerPlugin>()
└── xtask/
    ├── Cargo.toml
    └── src/
        └── main.rs             # nice_plug_xtask::main() + LGPL DLL & license post-bundle copy + GPL guard
```

### 2.2 Workspace Configuration Details

- **Root `Cargo.toml`:**
  - `resolver = "3"` (or `"2"`), workspace members: `["crates/sync-core", "crates/media-engine", "crates/plugin", "xtask"]`.
  - `[workspace.package]`: `edition = "2024"`, `rust-version = "1.88"`, `license = "MIT OR Apache-2.0"`.
  - `[profile.release]`: `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"` (verify `nice-plug` compatibility; keep `debug = false`).
- **`bundler.toml`:**
  ```toml
  [video-player-vst3]
  name = "Video Player"
  ```
- **`.cargo/config.toml`:**
  ```toml
  [alias]
  xtask = "run --package xtask --release --"
  ```

### 2.3 Crate Specifications

#### A. `crates/sync-core` (`video-player-sync`)
- **Attributes:** `#![forbid(unsafe_code)]`, pure Rust, zero FFmpeg or GUI dependencies.
- **Domain Types (`units.rs`):**
  - `Seconds(pub f64)` — clamped finite wrapper (`>= 0.0` for media timestamps; signed timeline deltas supported separately).
  - `SamplePos(pub i64)` — signed DAW timeline sample position (supports pre-roll `< 0`).
  - `SampleRate(pub u32)` — non-zero host sample rate (`NonZeroU32` or validated constructor).
  - `TimelineEpoch(pub u64)` — monotonically incremented on every seek, loop wrap, mode switch, or file change so stale audio chunks or video frames from a prior epoch are instantly discarded.
- **State Machine (`sync.rs`):**
  - `PlaybackMode { DawSync, FreePlay }` (`#[derive(Enum, Serialize, Deserialize, PartialEq, Eq, Clone, Copy)]`).
  - `TransportSnapshot`: lock-free/Copy snapshot constructed from `nice_plug::prelude::Transport` (and Free-Play UI overrides):
    - `playing: bool`
    - `pos_seconds: f64`
    - `sample_rate: u32`
    - `loop_range_seconds: Option<(f64, f64)>`
  - `SyncAction`:
    - `HoldPreRoll` (DAW timeline `< 0.0` s — display frame 0 or blank pre-roll, output silence)
    - `PausedAt(Seconds)` (paused; if delta from last decoded target exceeds 1 frame period, issue `SeekTo(Seconds)`)
    - `SeekTo { target: Seconds, epoch: TimelineEpoch, play_after: bool }` (triggered on discontinuities: loop wrap, user scrub > threshold `~120 ms` or backward jump, mode toggle, or file open)
    - `ContinuePlaying { target: Seconds, drift_ms: f64 }` (normal sequential decode advancing cleanly; small drift `< 40 ms` corrected gracefully without hard seek).

#### B. `crates/media-engine` (`video-player-media`)
- **Error Type (`error.rs`):**
  - `MediaError` using `thiserror::Error` with distinct variants: `DllLoadFailed`, `FileOpenFailed`, `UnsupportedOrCorruptStream`, `NoVideoStream`, `DecodeFailed`, `SeekFailed`, `ScalerInitFailed`, `ResamplerInitFailed`, `WorkerDisconnected`.
- **Runtime Loader (`runtime_loader.rs`):**
  - Exposes `pub fn ensure_ffmpeg_loaded() -> Result<(), MediaError>` backed by `std::sync::OnceLock<Result<(), MediaError>>`.
  - On `cfg(target_os = "windows")`:
    - Uses `FFMPEG_RUNTIME_DLLS` (generated by `build.rs` or passed from `plugin`/`media-engine` build metadata) ordered topologically (`avutil*`, `swresample*`, `swscale*`, `avcodec*`, `avformat*`, plus any extra non-system DLLs from `%FFMPEG_DIR%\bin`).
    - Locates the directory containing the currently executing DLL/EXE via `GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, ...)` + `GetModuleFileNameW`.
    - Loads each DLL with `LoadLibraryExW(path, None, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)` — **never** calling `SetDllDirectoryW`.
    - Calls `ffmpeg_next::init()` exactly once after DLLs load cleanly.
- **Reusable Frame Pool (`frame_pool.rs`):**
  - Preallocates 3 frame slots (`DecodedFrame { width: u32, height: u32, pts_sec: f64, epoch: TimelineEpoch, rgba: Vec<u8> }`) sized up to `1920 * 1080 * 4` (or dynamically resized only when viewport target grows, never per-frame in steady state).
  - Uses triple-buffer / atomic swap semantics (`triple_buffer` or `Arc<Mutex>`-free atomic slot index exchange; worker owns write slot, UI owns read slot, shared middle slot swaps atomically). UI receives a flag/generation counter indicating a fresh frame is ready.
- **Decoder & Resampler (`decoder.rs`):**
  - Opens container via `ffmpeg_next::format::input(&path)`. Selects best video stream (`MediaType::Video`) and optional best audio stream (`MediaType::Audio`). Video-only files are first-class and valid (`audio_decoder: None`).
  - Converts packet/frame PTS using each stream's exact `time_base` (`pts as f64 * time_base_num / time_base_den`) to handle VFR video accurately; falls back to `best_effort_timestamp` / `packet.dts()` when `pts` is missing.
  - **Video Scaling:** `swscale::Context` converts any pixel format (YUV420P, YUV422P, NV12, 10-bit, etc.) directly into `Pixel::RGBA` scaled to fit the current viewport target dimensions (`target_w x target_h`, clamped to `[64..1920] x [64..1080]`, preserving source aspect ratio and display aspect ratio). Rebuilds scaler only when target dimensions change (`> 4 px` hysteresis or settled resize) or source format changes.
  - **Audio Resampling:** `ffmpeg_next::software::resampling::Context` converts any decoded audio format/channel layout/sample rate (`mono`, `5.1`, `44.1 kHz`, `48 kHz`, `96 kHz`, planar/packed) into `ChannelLayout::STEREO`, `Sample::F32(Type::Packed)`, at the active DAW `host_sample_rate`.
  - **Packet Flushing & Seeking:** `avformat::context::Input::seek` to target timestamp (keyframe backward seek) followed by `codec::decoder::flush()` on both video and audio decoders, then fast-forward packet decode discarding pre-target frames/samples up to `target_sec` for frame-accurate & sample-accurate landing.
- **Coordinated Media Worker (`worker.rs`):**
  - **Single thread owns all FFmpeg contexts** (`ffmpeg-next` contexts are not moved across threads after open).
  - Services:
    1. `MediaCommand` channel (`LoadFile(PathBuf)`, `SetHostConfig { sample_rate: u32 }`, `SetViewportHint { width: u32, height: u32 }`, `FreePlaySetPlaying(bool)`, `FreePlaySeek(f64)`, `Shutdown`).
    2. Shared atomic `AtomicTransportState` written by the audio/UI threads (`daw_playing`, `daw_pos_seconds`, `daw_loop_start`, `daw_loop_end`, `playback_mode`, `epoch`, `audio_ring_free_slots`).
    3. `rtrb::Producer<f32>` pushing interleaved stereo `f32` samples tagged/synchronized to the active `TimelineEpoch` (or using an epoch-reset handshake via `AtomicU64` so RT thread clears stale samples cleanly).
    4. Video frame pool slot updates + `egui_baseview::RepaintNotifier::request_repaint()` whenever a new frame is published or status changes.
  - **Pacing & Idle CPU:**
    - When paused at target frame or at EOF: blocks/parks with timeout (`recv_timeout` ~16 ms) rather than busy-spinning 100% CPU.
    - When playing: paces decoding slightly ahead of playback clock (~30–80 ms video buffer / ~100–150 ms audio ring fill target) so host audio never starves while minimizing memory and seek latency.

#### C. `crates/plugin` (`video-player-vst3`)
- **Cargo Targets (`crates/plugin/Cargo.toml`):**
  - `[lib] crate-type = ["cdylib", "lib"]` (VST3/CLAP shared library + unit/integration testable library).
  - `[[bin]] name = "video-player-standalone", path = "src/bin/standalone.rs"` (`nice-plug` `standalone` feature).
- **Parameters & Persistence (`params.rs`):**
  - `VideoPlayerParams` deriving `Params`:
    - `#[id = "mode"] pub mode: EnumParam<PlaybackMode>`
    - `#[id = "video_gain"] pub video_gain_db: FloatParam` (`-60.0..=12.0`, default `0.0`, skewed/linear dB with `util::db_to_gain_fast`, smoother `SmoothingStyle::Linear(10.0)`)
    - `#[id = "video_mute"] pub video_mute: BoolParam` (default `false`)
    - `#[persist = "video_path"] pub video_path: Arc<parking_lot::RwLock<Option<String>>>`
    - `#[persist = "editor_size"] pub editor_size: Arc<parking_lot::Mutex<(f32, f32)>>` (default `(720.0, 460.0)`)
- **Plugin Core (`lib.rs`):**
  - `VideoPlayerPlugin`: implements `Default` (zero I/O, zero FFmpeg loading), `Plugin`, `Vst3Plugin`, `ClapPlugin`.
  - `AUDIO_IO_LAYOUTS`: `0-in / 2-out` stereo Instrument layout (`main_input_channels: None, main_output_channels: NonZeroU32::new(2)` via `AudioIOLayout::const_default()`). Set `MIDI_INPUT = MidiConfig::None` by default in v1 (may switch to `MidiConfig::Basic` and drain/ignore incoming events if a validator or host requires an event bus on Instruments).
  - `type Editor = EguiEditor<VideoPlayerApp>;`, `type BackgroundTask = ();`, `type SysExMessage = ();`.
  - `activate()`: stores `buffer_config.sample_rate`, ensures `MediaEngineHandle` worker is started lazily (loading FFmpeg DLLs on the worker thread, not blocking `Default`), sends `SetHostConfig`, and if `video_path` already contains a persisted path from DAW project state, dispatches `LoadFile` asynchronously.
  - `reset()`: resets audio de-click ramp & signals worker epoch alignment without allocating.
  - `process()`:
    - **RT-only operations:** updates `AtomicTransportState` from `context.transport()`, reads smoothed `video_gain_db` and `video_mute`, checks `TimelineEpoch` match, pops stereo `f32` samples from `rtrb::Consumer<f32>` (applying ~5 ms ramp on state change or underrun), and overwrites the stereo output buffer with `video_sample * gain` (or `0.0` silence when paused, stopped, muted, underrun, or no video is loaded).
    - Handles arbitrary variable `buffer.samples()` (`1..N`).
    - Returns `ProcessStatus::KeepAlive` unconditionally.
- **Editor (`editor.rs`):**
  - `VideoPlayerApp` implements `NiceEguiApp`.
  - `build()`: captures `egui::Context`, registers `DropTargetGuard` using `frame.baseview_window().window_handle()`, allocates/resets reusable `Option<egui::TextureHandle>`.
  - `ui()`:
    - Checks if no text input wants keyboard (`!ui.ctx().wants_keyboard_input()`), setting `frame.set_key_capture(KeyCapture::IgnoreAll)` (or `CaptureAll` only when editing text) so FL Studio Spacebar transport works naturally.
    - Polls latest frame metadata/generation from `frame_pool`; if new, writes `ColorImage::from_rgba_unmultiplied([w, h], &rgba)` into the single reused `TextureHandle` via `tex.set(..., TextureOptions::LINEAR)`.
    - Renders `ResizableWindow::new("video_player_root").min_size(Vec2::new(360.0, 240.0))` containing:
      1. Top toolbar: Filename + metadata badge (`1920x1080 • 24.00 fps • H.264`), `Open Video...` button (spawns OS thread running `rfd::FileDialog`), Sync / Free-Play mode pill (`GuiContext` parameter setter).
      2. Central viewport: Dark letterboxed canvas rendering the scaled `TextureHandle` preserving aspect ratio, or centered drop-zone prompt (`"Drop a video file here or click Open Video"`). Displays dismissible non-fatal error banner if `MediaStatus::Error` is reported.
      3. Bottom transport & audio bar: Free-Play Play/Pause + timeline scrub slider + `MM:SS.mmm / MM:SS.mmm` readout (shows read-only DAW position in Sync mode), Video Audio Gain slider (`dB`) + Mute toggle (`GuiContext`).
    - Notifies worker when viewport target size changes (`SetViewportHint`).
  - `resized()`: updates persisted `editor_size` (`Arc<Mutex<(f32, f32)>>`).
  - `editor_closed()`: drops `DropTargetGuard` (calling `RevokeDragDrop` on Windows), drops `TextureHandle`, and clears `egui::Context`.
- **Drag-and-Drop (`drop_target.rs`):**
  - Defines a clean cross-platform `DropTargetGuard` RAII struct.
  - On `cfg(target_os = "windows")`: implements COM `IDropTarget` (`DragEnter`, `DragOver`, `DragLeave`, `Drop`) extracting `CF_HDROP` via `DragQueryFileW`, validating regular file extensions/paths, and posting `LoadFile(PathBuf)` + `RepaintNotifier::request_repaint()`. Calls `OleInitialize(None)` / `RegisterDragDrop` in `attach()` and `RevokeDragDrop` + `OleUninitialize` cleanly in `Drop`.
- **Build Script (`crates/plugin/build.rs`):**
  - On Windows targets, scans `%FFMPEG_DIR%\bin\*.dll`:
    - Fails build immediately if any GPL codec DLL (`x264`, `x265`, `xvid`, etc.) is detected.
    - Emits `cargo:rustc-link-arg=/DELAYLOAD:<dll>` for each FFmpeg/dependency DLL and `cargo:rustc-link-lib=delayimp`.
    - Writes `FFMPEG_RUNTIME_DLLS` sorted in topological load order (`avutil` -> `swresample` -> `swscale` -> `avcodec` -> `avformat` -> others) to `$OUT_DIR/ffmpeg_dlls.rs`.

#### D. `xtask` (`xtask/src/main.rs`)
- Wraps `nice_plug_xtask::main_with_args(...)` (or runs `nice_plug_xtask::main()` then post-processes `target/bundled/`).
- After `bundle` produces `Video Player.vst3` and `Video Player.clap`:
  - Verifies `%FFMPEG_DIR%\bin` contains only LGPL-compatible DLLs (aborts on GPL artifacts).
  - Copies all required runtime DLLs and `%FFMPEG_DIR%\LICENSE.txt` (renamed `FFMPEG-LGPL-LICENSE.txt`) into:
    - `target/bundled/Video Player.vst3/Contents/x86_64-win/`
    - `target/bundled/` (alongside `Video Player.clap`, since on Windows `.clap` is a DLL file at `target/bundled/Video Player.clap`, plus into a distributable folder `target/bundled/Video Player-CLAP/` if packaging cleanly).

---

## 3. Concurrency, Threading & Real-Time Dataflow

```mermaid
flowchart LR
    AT["Audio Thread (RT: Plugin::process)"]
    UI["UI Thread (nice-plug-egui / baseview)"]
    MW["Media Worker Thread (Owns FFmpeg)"]
    FD["Ephemeral Thread (rfd::FileDialog)"]

    AT -- "AtomicTransportState (Relaxed/Release)" --> MW
    MW -- "rtrb Stereo f32 Ring + Epoch Atomic" --> AT
    UI -- "crossbeam MediaCommand (Load, Seek, Viewport)" --> MW
    UI -- "GuiContext ParamSetter (Mode, Gain, Mute)" --> AT
    MW -- "3-Slot Preallocated RGBA8 Pool + RepaintNotifier" --> UI
    UI -- "Spawn on Click" --> FD
    FD -- "MediaCommand::LoadFile(PathBuf)" --> MW
```

### Inter-Thread Communication Contract

| Link | Mechanism | Allocates? | Blocks? | Drop / Backpressure Policy |
| :--- | :--- | :--- | :--- | :--- |
| Audio -> Worker | `AtomicTransportState` (atomics only) | Never | Never | Latest-wins overwrite |
| Worker -> Audio | `rtrb` SPSC `f32` ring buffer + `AtomicU64` epoch | Never on RT side | Never | Worker sleeps if ring > high-water (~150 ms); RT outputs silence + 5 ms de-click on underrun |
| UI -> Worker | Bounded `crossbeam_channel` (`cap = 32`) | Only on rare UI actions | Non-blocking `try_send` on UI | Coalesce rapid scrub/resize hints; drop stale hints rather than blocking UI |
| Worker -> UI | 3-slot reusable RGBA8 `FramePool` + `RepaintNotifier` | Never in steady state | Never on UI | Latest-frame-wins (UI skips stale intermediate frames cleanly) |
| UI -> File Picker | `std::thread::spawn` + `MediaCommand::LoadFile` | Once per click | Never on DAW UI thread | Re-entrant click guarded by `AtomicBool` dialog-open flag |

---

## 4. Windows LGPL FFmpeg Setup & Bundling Specification

### 4.1 Developer Machine Prerequisites (Windows x64)
1. Download a **prebuilt Windows LGPL shared SDK** (must contain `include/`, `lib/*.def`, `bin/*.dll`, and `LICENSE.txt` — e.g., BtbN `ffmpeg-n9.1-latest-win64-lgpl-shared-9.1.zip`, **not** `-gpl-`).
2. Extract to `C:\dev\ffmpeg-lgpl-shared` (or another stable path without spaces if preferred).
3. Generate MSVC short-import `.lib` files into `C:\dev\ffmpeg-lgpl-shared\lib\x64\` using VS `lib.exe` (because BtbN's top-level `lib\*.lib` files are GNU `dlltool` COFF archives that MSVC `link.exe` ignores with `LNK4199` on `/DELAYLOAD`, while `ffmpeg-sys-next` automatically searches `lib/x64` before `lib`):
   ```powershell
   New-Item -ItemType Directory -Path "$env:FFMPEG_DIR\lib\x64" -Force | Out-Null
   # Run from VS x64 Native Tools or invoke VS lib.exe directly:
   lib.exe /NOLOGO /MACHINE:X64 /DEF:"$env:FFMPEG_DIR\lib\avutil-61.def"     /OUT:"$env:FFMPEG_DIR\lib\x64\avutil.lib"
   lib.exe /NOLOGO /MACHINE:X64 /DEF:"$env:FFMPEG_DIR\lib\swresample-7.def" /OUT:"$env:FFMPEG_DIR\lib\x64\swresample.lib"
   lib.exe /NOLOGO /MACHINE:X64 /DEF:"$env:FFMPEG_DIR\lib\swscale-10.def"    /OUT:"$env:FFMPEG_DIR\lib\x64\swscale.lib"
   lib.exe /NOLOGO /MACHINE:X64 /DEF:"$env:FFMPEG_DIR\lib\avcodec-63.def"    /OUT:"$env:FFMPEG_DIR\lib\x64\avcodec.lib"
   lib.exe /NOLOGO /MACHINE:X64 /DEF:"$env:FFMPEG_DIR\lib\avformat-63.def"   /OUT:"$env:FFMPEG_DIR\lib\x64\avformat.lib"
   ```
4. Install **LLVM** (e.g., via `winget install LLVM.LLVM` or official installer) so `libclang.dll` is available for `bindgen` (`ffmpeg-sys-next`).
5. Set environment variables (either system-wide or in the build PowerShell session):
   ```powershell
   $env:FFMPEG_DIR = "C:\dev\ffmpeg-lgpl-shared"
   $env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin"
   ```
6. Verify before compiling:
   ```powershell
   Test-Path "$env:FFMPEG_DIR\include\libavcodec\avcodec.h"
   Test-Path "$env:FFMPEG_DIR\lib\x64\avcodec.lib"
   Get-ChildItem "$env:FFMPEG_DIR\bin\*.dll" | Select-Object Name
   Test-Path "$env:LIBCLANG_PATH\libclang.dll"
   ```
   > **Warning:** Do **not** use `C:\ffmpeg` (verified on this system to be a GPL static `.exe`-only distribution). `C:\ffmpeg\bin\ffmpeg.exe` may only be called during Phase 2 integration tests to synthesize deterministic `.mp4` test fixtures in `tempdir`.

### 4.2 Windows Bundle Layout (`target/bundled/`)

```text
target/bundled/
├── Video Player.vst3/
│   └── Contents/
│       ├── moduleinfo.json          # Generated by nice-plug-xtask (if applicable)
│       └── x86_64-win/
│           ├── Video Player.vst3    # Delay-loaded PE DLL
│           ├── avutil-*.dll         # Copied by xtask from %FFMPEG_DIR%\bin
│           ├── swresample-*.dll
│           ├── swscale-*.dll
│           ├── avcodec-*.dll
│           ├── avformat-*.dll
│           └── FFMPEG-LGPL-LICENSE.txt
└── Video Player.clap                # Alongside copied DLLs + license in CLAP target dir
```

---

## 5. Phased Build & Verification Plan

> **Rule:** Complete each phase in order. Do not begin the next phase until all deliverables and exit gates of the current phase pass.

### Phase 0 — Environment Verification & Workspace Scaffold
- **Deliverables:**
  - Confirm `FFMPEG_DIR` (LGPL shared SDK) and `LIBCLANG_PATH` (`libclang.dll`) are present.
  - Create workspace `Cargo.toml`, `.cargo/config.toml`, `bundler.toml`, `xtask`, and skeleton crates `crates/sync-core`, `crates/media-engine`, `crates/plugin`.
  - Verify `cargo metadata` resolves `nice-plug = "0.4.2"`, `nice-plug-egui = "0.6.0"`, `egui = "0.37.0"`, `ffmpeg-next = "9.1.0"`, `rtrb = "0.4"`, `rfd = "0.18"`, `windows = "0.61"`.
- **Verification Gate:**
  - `cargo check --workspace` succeeds with 0 errors and 0 warnings.

### Phase 1 — `sync-core` Deterministic Timeline & Transport Engine
- **Deliverables:**
  - Implement `units.rs` and `sync.rs` with `#![forbid(unsafe_code)]`.
  - Cover DAW Sync vs Free-Play switching, pre-roll (`pos_samples < 0`), loop wrapping, stopped scrubbing, drift tolerances, and `TimelineEpoch` increments.
- **Verification Gate:**
  - `cargo test -p video-player-sync` passes deterministic unit tests covering:
    - Variable FL Studio block sizes (`1`, `13`, `64`, `256`, `512`, `1024`).
    - Negative/pre-roll transport positions.
    - Stopped timeline scrubbing jumps.
    - Loop wrap-around forward/backward transitions.
    - Mode toggling (`DawSync` <-> `FreePlay`) updating `TimelineEpoch`.

### Phase 2 — `media-engine` FFmpeg Loader, Decoder, Resampler & Worker
- **Deliverables:**
  - Implement `error.rs`, `runtime_loader.rs`, `frame_pool.rs`, `decoder.rs`, and `worker.rs`.
  - Ensure `build.rs` / test harness copies LGPL DLLs next to test binaries if needed or resolves `%FFMPEG_DIR%\bin` cleanly in unit tests.
- **Verification Gate:**
  - Integration tests in `crates/media-engine/tests/` synthesize temporary test media via `ffmpeg.exe` into `tempdir` (skipping gracefully only if test generator binary is absent, or failing explicitly if configured):
    1. **Color bars + 440 Hz sine tone MP4 (e.g., 44.1 kHz, 24 fps):** verify decoded RGBA8 dimensions & non-zero pixel content, VFR/PTS ordering, resampling to 48.0 kHz stereo `f32`, and exact seek landing.
    2. **Video-only MP4 (no audio stream):** verify frames decode cleanly and audio output stays silent without error.
    3. **Corrupt / non-media file:** verify `MediaError` is returned cleanly with zero panics or leaks.
  - `cargo test -p video-player-media` and `cargo clippy -p video-player-media -- -D warnings` pass.

### Phase 3 — `plugin` Audio Core, Parameters & Standalone Skeleton
- **Deliverables:**
  - Implement `params.rs`, `lib.rs` (`Plugin`, `Vst3Plugin`, `ClapPlugin`, `ProcessStatus::KeepAlive`), variable-block stereo audio generator output, 5 ms de-click ramp, deferred load in `activate()`, and `src/bin/standalone.rs`.
- **Verification Gate:**
  - Unit tests verifying:
    - `Default::default()` completes instantaneously without loading FFmpeg DLLs or spawning threads.
    - `process()` outputs clean silence (`0.0`) when no video is loaded, paused, or muted; outputs resampled video audio with gain + mute smoothing; and produces zero allocations when compiled with `nice-plug/assert_process_allocs`.
    - Variable block sizes (`1`, `17`, `512`) and `reset()` run cleanly without panics.
  - `cargo test -p video-player-vst3 --features nice-plug/assert_process_allocs` passes.

### Phase 4 — `nice-plug-egui` (`wgpu`) Resizable Video UI & Windows Drag-and-Drop
- **Deliverables:**
  - Implement `editor.rs` (`NiceEguiApp`, `ResizableWindow`, single reused `TextureHandle`, off-thread `rfd` picker, `KeyCapture::IgnoreAll` keyboard pass-through, persisted `editor_size`).
  - Implement `drop_target.rs` (Windows OLE `IDropTarget` with clean `RegisterDragDrop` / `RevokeDragDrop`).
- **Verification Gate:**
  - `cargo run -p video-player-vst3 --bin video-player-standalone` launches cleanly with `wgpu` rendering, opens a video via both file picker and Explorer drag-and-drop, resizes smoothly preserving aspect ratio, plays/pauses/scrubs in Free-Play with audible audio + working Gain/Mute, and closes cleanly with zero panics.
  - `cargo clippy --workspace --all-targets -- -D warnings` passes.

### Phase 5 — `xtask` Bundling, LGPL Audit & Automated Host Validation
- **Deliverables:**
  - Implement `crates/plugin/build.rs` (`/DELAYLOAD` + `ffmpeg_dlls.rs`) and `xtask/src/main.rs` (post-bundle DLL + `FFMPEG-LGPL-LICENSE.txt` copier + GPL DLL guard).
- **Verification Gate:**
  - `cargo xtask bundle video-player-vst3 --release` succeeds.
  - Verify `target/bundled/Video Player.vst3/Contents/x86_64-win/` contains `Video Player.vst3`, matched LGPL FFmpeg DLLs, `FFMPEG-LGPL-LICENSE.txt`, and zero GPL DLLs.
  - Verify PE import table of `Video Player.vst3` via `dumpbin /dependents` / `dumpbin /imports` (from VS Build Tools) shows FFmpeg DLLs are delay-loaded rather than hard static IAT dependencies, ensuring instant DAW load before `runtime_loader` runs.
  - Run `clap-validator` and/or `pluginval` (if installed on host) against the bundled `.clap` / `.vst3` and confirm all scan, state save/load, and parameter stress checks pass.

### Phase 6 — FL Studio Manual End-to-End Verification Checklist
Install/copy `Video Player.vst3` into `C:\Program Files\Common Files\VST3\` and verify every item in FL Studio:
1. **Plugin Manager Scan:** Scan completes cleanly in < 2 s; plugin appears under Generators / Synth (`Instrument | Tools`) as `Video Player` and loads into the **Channel Rack**.
2. **Song Mode Sync:** Load an H.264/AAC MP4; press Play in FL Studio Song mode -> video & audio lock tightly to Playlist position.
3. **Stopped Scrubbing:** With FL Studio stopped, drag the Playlist playhead -> video frame updates responsively without hangs or audio pops.
4. **Loop Region:** Create a Playlist loop selection -> video & audio wrap cleanly at loop end without clicks or growing A/V drift.
5. **Channel Rack Output & Gain/Mute:** Route `Video Player` from the Channel Rack to a dedicated Mixer insert -> video audio outputs cleanly to that insert; Video Gain (`-60..+12 dB`) and Mute control the output cleanly with `0.0` silence when muted.
6. **Free-Play Toggle:** Switch to Free-Play -> play/pause/scrub independently while FL Studio stays stopped; switch back to DAW Sync -> snaps back to Playlist position.
7. **Spacebar Pass-Through:** Click inside the plugin UI (not a text input) and press Spacebar -> FL Studio transport starts/stops normally.
8. **Drag-and-Drop:** Drag a video file from Windows Explorer directly onto the Fruity Wrapper plugin viewport -> loads and plays.
9. **Resize & DPI:** Drag the bottom-right corner handle -> window and video viewport resize smoothly while preserving aspect ratio.
10. **Editor Reopen & State Persistence:** Close and reopen the plugin window multiple times, save `.flp`, close FL Studio, reopen `.flp` -> video path, parameters, and window size restore intact.
11. **Smart Disable Check:** During silent video segments or with no MIDI input, `ProcessStatus::KeepAlive` keeps video playback active.

---

## 6. Known Pitfalls & Mitigations

| Pitfall | Mitigation |
| :--- | :--- |
| Using `nih-plug` closure/method names (`initialize`, `Box<dyn Editor>`) | Verified against `nice-plug 0.4.2` & `nice-plug-egui 0.6.0`: use `activate`, `type Editor = EguiEditor<VideoPlayerApp>`, and `NiceEguiApp` trait. |
| Calling `EguiNiceSettings::with_title(...)` | Upstream `0.6.0` has `with_tile` typo — construct `EguiNiceSettings { title: ..., ..Default::default() }` struct literal instead. |
| Missing text in `egui` UI | `nice-plug-egui` disables default features on `egui`; enable `egui = { version = "0.37.0", features = ["default_fonts"] }` in `crates/plugin/Cargo.toml`. |
| Trying to serialize `EguiEditorState` with `#[persist]` | `EguiEditorState` is not `PersistentField`; persist `(f32, f32)` in `Arc<parking_lot::Mutex<(f32, f32)>>`. |
| Relying on `egui::RawInput::dropped_files` | `egui-baseview 0.9.0` does not implement file drop events; implement Windows OLE COM `IDropTarget` in `drop_target.rs`. |
| Pointing `FFMPEG_DIR` to `C:\ffmpeg` | `C:\ffmpeg` is a GPL static CLI build without headers/DLLs; use a prebuilt LGPL shared dev SDK (`include/`, `lib/`, `bin/*.dll`). |
| Process-wide `SetDllDirectoryW` inside VST3 DLL | Mutates DAW host process; use `/DELAYLOAD` + module-relative `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR \| LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)`. |
| Calling `rfd::FileDialog` on DAW UI thread | Spawns modal COM loop that can freeze DAW audio/UI pumps; run `rfd` on a dedicated background thread and pass `PathBuf` to worker. |
| Blocking `Plugin::process` on FFmpeg or Mutex | Strict lock-free `rtrb` + atomics only; validate zero RT allocations with `nice-plug/assert_process_allocs`. |
