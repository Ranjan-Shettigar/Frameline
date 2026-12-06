# SPEC.md — `Frameline` VST3 / CLAP / Standalone Technical Specification

> This specification is the authoritative architecture, scope, and phased build blueprint for `Frameline`. Follow [AGENTS.md](file:///f:/DEV/Frameline/AGENTS.md) for non-negotiable engineering rules, verified crate API guardrails, and skill routing.

---

## 1. Product Overview & Scope Boundaries

### 1.1 Purpose
`Frameline` is a Rust-native **VST3 + CLAP + Standalone** media reference plugin designed primarily for film/audio scoring and sound design inside **FL Studio** (Windows x86_64 first, structured cleanly for macOS/Linux later). It locks video and embedded audio playback to the DAW timeline while offering a manual Free-Play toggle for independent previewing.

### 1.2 Active Feature Scope (In Scope)
1. **Playback Modes (`PlaybackMode`):**
   - **DAW Sync (default):** Locks video frame presentation and embedded audio playback to host transport (`playing`, `pos_samples`/`pos_seconds`, `loop_range_samples`, and stopped scrubbing). Handles pre-roll (`pos_samples < 0`) cleanly by holding frame 0 / blank pre-roll without playing negative offsets.
   - **Free-Play Toggle:** Detaches from DAW transport so the user can manually Play/Pause, toggle Free-Play loop (`free_play_loop`), set Start/End trim markers (`free_play_trim`), and scrub inside the plugin UI even while the host is stopped.
2. **Embedded Audio Output & Resampling (Instrument / Generator):**
   - Acts as a **0-in / 2-out stereo VST3 / CLAP Instrument (Generator)** (`Instrument | Tools` / `Instrument | Utility | Stereo`).
   - Loads in FL Studio's **Channel Rack** and routes its stereo output to a dedicated Mixer insert.
   - Outputs decoded, resampled embedded video audio (`0.0` silence when paused, stopped, muted, video-only, or no video loaded).
   - Resamples any source audio sample rate/channel layout to the DAW host sample rate (stereo `f32`) on the background media worker thread via `ffmpeg-next::software::resampling` (`swresample`).
   - Provides automatable, smoothed **Video Audio Gain** (`-60.0 dB` to `+12.0 dB`, default `0.0 dB`) and **Video Audio Mute** (`BoolParam`).
   - Applies ~5 ms de-click ramps on play/pause, seek/loop jumps, mute transitions, and ring-buffer underruns.
3. **Single Decode-Only LGPL FFmpeg + `wgpu` YUV→RGB + FFmpeg HW Decode Architecture:**
   - **One FFmpeg Stack:** Use FFmpeg (`libavformat`, `libavcodec`, `swresample`, plus trimmed `swscale` fallback) as the single demuxer, audio resampler, and seek/sync engine across Windows, macOS, and Linux — **do not** build separate OS-native demuxers (`AVAssetReader`, Windows Media Foundation Source Reader, GStreamer). Trim unused encoders, muxers, and filters in custom LGPL FFmpeg builds to shrink bundled DLL size.
   - **GPU YUV→RGB in `wgpu` (First):** Upload `NV12`, `YUV420P`, and `P010` planes from the 3-slot pool to reusable `wgpu::Texture`s (falling back to CPU `swscale` `RGBA8` only for rare formats such as `4:2:2`/`4:4:4`/alpha or dimensions exceeding `device.limits().max_texture_dimension_2d`). Run a WGSL shader pass (handling colorspace matrix, limited/full `color_range`, and FFmpeg `linesize` padding) into a persistent `RGBA8` `wgpu::Texture` registered once per editor `egui_wgpu::Renderer` as an `egui::TextureId`. *(Current baseline renders `swscale`-scaled `<= 1920x1080` `RGBA8` via `TextureHandle`; Phase 7B migrates this to `wgpu` YUV→RGB.)*
   - **FFmpeg Hardware Decode + CPU Staging (Second):** Enable FFmpeg's `AVHWDeviceContext` with clean software fallback (`D3D11VA` → SW on Windows, `VideoToolbox` → SW on macOS, `VAAPI` → `CUDA` → SW on Linux). Transfer decoded hardware surfaces via `av_hwframe_transfer_data()` on the decode thread into recycled CPU `NV12`/`P010` buffers so finite GPU surface pools are never exhausted during rapid DAW scrubbing and decoding remains decoupled from editor open/close lifecycles. *(Phase 7C.)*
   - **Skip Cross-API Zero-Copy Initially:** Do **not** implement `D3D11↔D3D12`, `IOSurface↔Metal`, or `DMA-BUF↔Vulkan` interop unless 4K60+ profiling later demonstrates CPU-to-GPU upload is a real bottleneck.
4. **Resizable Embedded Video Viewport (`egui` on `wgpu`):**
   - Renders the video canvas preserving aspect ratio (letterbox/pillarbox) inside a shared DX12-first `wgpu::Device` (`SHARED_WGPU` on Windows to avoid per-open device creation stalls and Intel Vulkan ICD crashes).
   - Resizable plugin window (default `800x500` logical px, minimum `240x150` logical px, maximum `3840x2160` logical px) via `nice_plug_egui::resizable_window::ResizableWindow` and `ResizeHint`.
5. **Media Loading & Controls:**
   - Native file picker (`rfd::FileDialog` on a background thread) + OS drag-and-drop (Windows COM `IDropTarget` behind a cross-platform `drop_target` abstraction) + explicit empty-state drop zone.
   - Minimal transport bar: Sync / Free-Play toggle, Play/Pause + loop/trim + scrub slider (enabled in Free-Play; read-only indicator in DAW Sync), current/duration time readout, Gain slider + Mute button, filename/resolution/FPS/codec summary, and user-facing non-crashing error banner.
6. **Project State Persistence:**
   - Persists `video_path` (`#[persist = "video_path"]`), `editor_size` (`#[persist = "editor_size"]`), `free_play_trim` (`#[persist = "free_play_trim"]`), and plugin parameters (`mode`, `video_gain_db`, `video_mute`, `free_play_loop`) across DAW project save/reload (`.flp`).
7. **Packaging & LGPL Compliance:**
   - Bundles `Frameline.vst3`, `Frameline.clap`, and `Frameline.exe` standalone executable with matched **LGPL-only** FFmpeg shared DLLs and `FFMPEG-LGPL-LICENSE.txt`.

### 1.3 Deferred Backlog (Out of Scope Unless Explicitly Requested)
- Detachable pop-out / fullscreen secondary OS window.
- SMPTE timecode HUD overlay, FPS selector override, and timeline start-offset parameter.
- Frame-by-frame stepping (`-1f` / `+1f`) and playback rate controls.
- True cross-API zero-copy GPU texture sharing (`D3D11↔D3D12`, `IOSurface↔Metal`, `DMA-BUF↔Vulkan`) — deferred unless profiling at 4K60+ demands it.
- Separate OS-native demuxer pipelines (AVFoundation / Media Foundation / GStreamer) — rejected in favor of one trimmed LGPL FFmpeg stack.
- Scoring markers, streamers, punches, or MIDI note clip triggering.
- macOS / Linux native drag-and-drop implementations and cross-platform CI release packaging.

---

## 2. Workspace & Crate Architecture

### 2.1 Repository Layout

```text
Frameline/
├── AGENTS.md
├── SPEC.md
├── Cargo.toml                  # Workspace manifest + shared deps + release LTO + egui-baseview patch
├── bundler.toml                # nice-plug-xtask bundle display name ("Frameline")
├── .cargo/
│   └── config.toml             # [alias] xtask = "run --package xtask --release --"
├── patches/
│   └── egui-baseview/          # Local patch for host resize smoothness, Win32 paint scheduling & wgpu access
├── crates/
│   ├── sync-core/              # #![forbid(unsafe_code)] deterministic timeline & sync state machine
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── units.rs        # Seconds, SamplePos, SampleRate, TimelineEpoch, LoopRange newtypes
│   │       └── sync.rs         # SyncState, TransportSnapshot, SyncAction, scrub/loop/trim logic
│   ├── media-engine/           # FFmpeg dynamic loader, decoder, HW context staging, swresample/swscale, frame pool, worker
│   │   ├── Cargo.toml
│   │   ├── build.rs            # Windows %FFMPEG_DIR%\bin discovery -> ffmpeg_dlls.rs & cargo:rustc-env
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── error.rs        # MediaError (thiserror)
│   │       ├── runtime_loader.rs # Windows module-relative LoadLibraryExW + OnceLock init
│   │       ├── frame_pool.rs   # Preallocated 3-slot reusable frame exchange (planar YUV / RGBA fallback)
│   │       ├── decoder.rs      # ffmpeg-next demux/decode, VFR PTS, AVHWDeviceContext + SW fallback, swresample/swscale
│   │       └── worker.rs       # Coordinated media worker thread, command queue, EOF/seek/audio push
│   └── plugin/                 # nice-plug VST3/CLAP/Standalone wrapper, RT process, egui/wgpu UI + WGSL YUV shader
│       ├── Cargo.toml
│       ├── build.rs            # Windows %FFMPEG_DIR%\bin discovery -> /DELAYLOAD + GPL guard
│       └── src/
│           ├── lib.rs          # VideoPlayerPlugin, SHARED_WGPU (DX12-first), Vst3Plugin, ClapPlugin
│           ├── audio.rs        # RT AudioOutputEngine (ring consumption, timestamp lock, Gain/Mute smoothing, 5 ms de-click)
│           ├── params.rs       # VideoPlayerParams (#[derive(Params)], PersistedVideoPath/EditorSize/TrimRange)
│           ├── editor.rs       # VideoPlayerApp (NiceEguiApp), ResizableWindow, GPU YUV->RGB / TextureId, rfd
│           ├── drop_target.rs  # Cross-platform DropTargetGuard + Windows OLE COM IDropTarget
│           └── bin/
│               └── standalone.rs # nice_export_standalone::<VideoPlayerPlugin>()
└── xtask/
    ├── Cargo.toml
    └── src/
        └── main.rs             # nice_plug_xtask::main_with_args() + LGPL DLL & license post-bundle copy + GPL guard
```

### 2.2 Workspace Configuration Details

- **Root `Cargo.toml`:**
  - `resolver = "3"`, workspace members: `["crates/sync-core", "crates/media-engine", "crates/plugin", "xtask"]`.
  - `[workspace.package]`: `edition = "2024"`, `rust-version = "1.88"`, `license = "MIT OR Apache-2.0"`.
  - `[profile.release]`: `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`.
  - `[patch.crates-io]`: `egui-baseview = { path = "patches/egui-baseview" }`.
- **`bundler.toml`:**
  ```toml
  [video-player-vst3]
  name = "Frameline"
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
  - Preallocates 3 frame slots (`DecodedFrame` via `triple_buffer`) with reusable byte storage (`Vec<u8>`) so steady-state frame emission does zero heap allocations.
  - **Current v1 format:** `RGBA8` scaled up to `1920 * 1080 * 4`.
  - **Target Phase 7B format:** Planar/semi-planar CPU buffers (`Nv12`, `Yuv420p`, `P010`, or `Rgba8` fallback) carrying visible dimensions, per-plane `stride`/`linesize`, colorspace matrix (`BT.601`/`BT.709`/`BT.2020`), and color range (`Limited`/`Full`).
  - Uses latest-frame-wins `triple_buffer` + monotonic generation counter so the UI skips intermediate stale frames cleanly.
- **Decoder & Resampler (`decoder.rs`):**
  - Opens container via `ffmpeg_next::format::input(&path)`. Selects best video stream (`MediaType::Video`) and optional best audio stream (`MediaType::Audio`). Video-only files are first-class and valid (`audio_decoder: None`).
  - Converts packet/frame PTS using each stream's exact `time_base` (`pts as f64 * time_base_num / time_base_den`) to handle VFR video accurately; falls back to `best_effort_timestamp` / `packet.dts()` when `pts` is missing.
  - **Never drop packets on `AVERROR(EAGAIN)`:** Drain available decoded frames and retry sending the packet (`MAX_SEND_EAGAIN_RETRIES`).
  - **Video Pixel Transfer & Scaling:**
    - *Phase 7B target:* Output native decoded `NV12`, `YUV420P`, or `P010` planes directly into `DecodedFrame` with `linesize` + colorspace metadata when supported by GPU limits; invoke `swscale::Context` (`Pixel::RGBA`, `FAST_BILINEAR`) only for unsupported formats (`4:2:2`, `4:4:4`, alpha, paletted/RGB) or dimensions exceeding `max_texture_dimension_2d`.
  - **Hardware Decode (`Phase 7C`):**
    - Initialize FFmpeg `AVHWDeviceContext` via `ffmpeg_next::ffi::*` (`AV_HWDEVICE_TYPE_D3D11VA` on Windows, `AV_HWDEVICE_TYPE_VIDEOTOOLBOX` on macOS, `AV_HWDEVICE_TYPE_VAAPI` then `AV_HWDEVICE_TYPE_CUDA` on Linux) with clean fallback to CPU software decoding if device init, `get_format`, or decoding fails.
    - Transfer decoded HW surfaces immediately on the worker thread using `av_hwframe_transfer_data()` into a recycled CPU `NV12`/`P010` staging `AVFrame` before packing into `DecodedFrame` — keeping bounded HW surface pools independent of UI/baseview lifecycles.
  - **Audio Resampling:** `ffmpeg_next::software::resampling::Context` converts any decoded audio format/channel layout/sample rate (`mono`, `5.1`, `44.1 kHz`, `48 kHz`, `96 kHz`, planar/packed) into `ChannelLayout::STEREO`, `Sample::F32(Type::Packed)`, at the active DAW `host_sample_rate`.
  - **Interruptible Packet Flushing & Seeking:** `seek_and_land_interruptible` seeks to target keyframe, flushes both decoders, aborts immediately if `should_abort()` fires on newer user scrubs, caps live-seek chase runaway, and preserves post-target frames in `video_queue_out`.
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
    - `#[id = "mode"] pub mode: EnumParam<PlaybackModeParam>`
    - `#[id = "video_gain"] pub video_gain_db: FloatParam` (`-60.0..=12.0`, default `0.0`, smoother `SmoothingStyle::Linear(10.0)`)
    - `#[id = "video_mute"] pub video_mute: BoolParam` (default `false`)
    - `#[id = "free_play_loop"] pub free_play_loop: BoolParam` (default `false`)
    - `#[persist = "video_path"] pub video_path: PersistedVideoPath`
    - `#[persist = "editor_size"] pub editor_size: PersistedEditorSize` (default `800.0 x 500.0`, bounds `240.0..=3840.0` × `150.0..=2160.0`)
    - `#[persist = "free_play_trim"] pub free_play_trim: PersistedTrimRange`
- **Plugin Core (`lib.rs`, `audio.rs`):**
  - `VideoPlayerPlugin`: implements `Default` (zero I/O, zero FFmpeg loading), `Plugin`, `Vst3Plugin`, `ClapPlugin`.
  - `SHARED_WGPU`: process-wide shared `wgpu::Device` / `wgpu::Queue` (`wgpu::Backends::DX12` primary on Windows, `msaa_samples: 1`, `PresentMode::Mailbox`) prewarmed asynchronously on `activate()` so opening/closing the editor never stalls the DAW UI thread or hits buggy third-party Vulkan ICDs.
  - `AUDIO_IO_LAYOUTS`: `0-in / 2-out` stereo Instrument layout (`main_input_channels: None, main_output_channels: NonZeroU32::new(2)` via `AudioIOLayout::const_default()`).
  - `type Editor = EguiEditor<VideoPlayerApp>;`, `type BackgroundTask = PluginBackgroundTask;`, `type SysExMessage = ();`.
  - `activate()`: stores `buffer_config.sample_rate`, lazily spawns `MediaEngine`, triggers `prewarm_shared_wgpu_async()`, wires `rtrb` audio consumer, sends `SetHostSampleRate`, and restores persisted `video_path`.
  - `reset()`: resets `AudioOutputEngine` de-click/continuity state without allocating.
  - `process()`: updates `AtomicTransportState`, dispatches `SyncController::update_block`, delegates sample-accurate/epoch-matched ring consumption + smoothed gain/mute + 5 ms de-click ramps to `AudioOutputEngine::render_buffer()`, handles arbitrary `buffer.samples()` (`1..N`), and returns `ProcessStatus::KeepAlive` unconditionally.
- **Editor & GPU Video Presenter (`editor.rs`, `patches/egui-baseview`):**
  - `VideoPlayerApp` implements `NiceEguiApp`.
  - `build()`: captures `egui::Context`, registers `DropTargetGuard` via `frame.baseview_window().window_handle()`, prepares GPU presenter / fallback texture state.
  - `ui()`:
    - Sets `frame.set_key_capture(KeyCapture::IgnoreAll)` whenever `!ui.ctx().wants_keyboard_input()` so FL Studio Spacebar transport works naturally.
    - Polls latest frame from `FrameReceiver`:
      - *Phase 7B GPU YUV→RGB path:* uploads `NV12`/`YUV420P`/`P010` planes via `egui_baseview::Frame` helper into reusable `wgpu::Texture`s, runs WGSL color-conversion pass into a persistent `RGBA8` `wgpu::Texture` (respecting colorspace, range, and stride/visible UV clamp), and registers/updates its `egui::TextureId` via `egui_wgpu::Renderer::register_native_texture` / `update_egui_texture_from_wgpu_texture` (using `swscale` `RGBA8` fallback only for rare formats/oversized dimensions).
    - Renders `ResizableWindow::new("video_player_root").min_size(Vec2::new(MIN_EDITOR_WIDTH, MIN_EDITOR_HEIGHT))` with dark letterboxed canvas + HUD controls, off-thread `rfd::FileDialog`, Free-Play Play/Pause/Loop/Trim/Scrub, Gain/Mute, and error banner.
  - `resized()`: updates persisted `editor_size` (`PersistedEditorSize`).
  - `editor_closed()`: drops `DropTargetGuard` (`RevokeDragDrop`), returns `FrameReceiver` via `return_frame_rx`, frees any registered `egui::TextureId` cleanly via `egui_wgpu::Renderer::free_texture`, and drops `TextureHandle` / `egui::Context`.
- **Drag-and-Drop (`drop_target.rs`):**
  - Defines a clean cross-platform `DropTargetGuard` RAII struct.
  - On `cfg(target_os = "windows")`: implements COM `IDropTarget` (`DragEnter`, `DragOver`, `DragLeave`, `Drop`) extracting `CF_HDROP` via `DragQueryFileW`, validating regular file extensions/paths, and posting `LoadFile(PathBuf)` + `RepaintNotifier::request_repaint()`. Calls `OleInitialize(None)` / `RegisterDragDrop` in `attach()` and `RevokeDragDrop` + `OleUninitialize` cleanly in `Drop`.
- **Build Script (`crates/media-engine/build.rs` & `crates/plugin/build.rs`):**
  - On Windows targets, `crates/media-engine/build.rs` discovers the 5 topological LGPL DLLs in `%FFMPEG_DIR%\bin` and writes `$OUT_DIR/ffmpeg_dlls.rs` (`FFMPEG_RUNTIME_DLLS`); `crates/plugin/build.rs` validates `%FFMPEG_DIR%\lib\x64\*.lib` + `%FFMPEG_DIR%\bin\*.dll`, aborts immediately if any banned GPL substring (`x264`, `x265`, `xvid`, `gpl`) appears, and emits `/DELAYLOAD:<dll>` + `delayimp`.

#### D. `xtask` (`xtask/src/main.rs`)
- Wraps `nice_plug_xtask::main_with_args(...)` then post-processes `target/bundled/`.
- After `bundle` produces `Frameline.vst3` and `Frameline.clap` (and copies `Frameline.exe` from the built standalone binary if present):
  - Verifies `%FFMPEG_DIR%\bin` contains only LGPL-compatible DLLs (aborts on GPL artifacts).
  - Copies all 5 required runtime DLLs and `%FFMPEG_DIR%\LICENSE.txt` (renamed `FFMPEG-LGPL-LICENSE.txt`) into:
    - `target/bundled/Frameline.vst3/Contents/x86_64-win/`
    - `target/bundled/` (alongside `Frameline.clap` and `Frameline.exe`).

---

## 3. Concurrency, Threading & Real-Time Dataflow

```mermaid
flowchart LR
    AT["Audio Thread (RT: Plugin::process)"]
    UI["UI Thread (nice-plug-egui / wgpu YUV pass)"]
    MW["Media Worker Thread (FFmpeg + HW->CPU Staging)"]
    FD["Ephemeral Thread (rfd::FileDialog)"]

    AT -- "AtomicTransportState (Relaxed/Release)" --> MW
    MW -- "rtrb Stereo f32 Ring + Epoch Atomic" --> AT
    UI -- "crossbeam MediaCommand (Load, Seek, Viewport)" --> MW
    UI -- "GuiContext ParamSetter (Mode, Gain, Mute, Loop)" --> AT
    MW -- "3-Slot Pool (NV12/YUV420P/P010 or RGBA8) + RepaintNotifier" --> UI
    UI -- "Spawn on Click" --> FD
    FD -- "MediaCommand::LoadFile(PathBuf)" --> MW
```

### Inter-Thread Communication Contract

| Link | Mechanism | Allocates? | Blocks? | Drop / Backpressure Policy |
| :--- | :--- | :--- | :--- | :--- |
| Audio -> Worker | `AtomicTransportState` (atomics only) | Never | Never | Latest-wins overwrite |
| Worker -> Audio | `rtrb` SPSC `f32` ring buffer + `AtomicU64` epoch | Never on RT side | Never | Worker sleeps if ring > high-water (~150 ms); RT outputs silence + 5 ms de-click on underrun |
| UI -> Worker | Bounded `crossbeam_channel` | Only on rare UI actions | Non-blocking on UI | Coalesce/supersede stale seek & viewport hints cleanly |
| Worker -> UI | 3-slot `triple_buffer` (`DecodedFrame` planar YUV / RGBA8) + `RepaintNotifier` | Never in steady state | Never on UI | Latest-frame-wins (UI skips stale intermediate frames cleanly) |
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

### 4.2 Trimmed Decode-Only LGPL FFmpeg Build (Bundle Size Reduction)
- Stock BtbN `lgpl-shared` builds statically bundle dozens of external encoders, muxers, filters, subtitle libraries, and media tools into the DLLs (`avcodec-63.dll` ~90.49 MB, `avformat-63.dll` ~21.92 MB; **118.35 MB** total across the 5 bundled DLLs in `target/bundled/`).
- Switching YUV→RGB to `wgpu` alone does **not** reduce DLL size while still pointing `FFMPEG_DIR` at the stock BtbN SDK. Reducing the distributed FFmpeg footprint comes from building a **custom decode-only LGPL shared FFmpeg SDK**:
  - Enable only LGPL shared libraries: `--enable-shared --disable-static --disable-gpl --disable-nonfree`
  - Strip unused executables, docs, devices, filters, encoders, muxers, and network protocols: `--disable-programs --disable-doc --disable-avdevice --disable-avfilter --disable-encoders --disable-muxers --disable-filters --disable-network --disable-protocols --enable-protocol=file`
  - Keep only required demuxers, audio/video decoders (plus `libdav1d` if fast SW AV1 fallback is desired), parsers, `hwaccels` (`h264_d3d11va`, `hevc_d3d11va`, `av1_d3d11va`, `vp9_d3d11va` / OS equivalents), `swresample`, and minimal `swscale` (for 4:2:2/4:4:4/alpha/oversize fallback).
  - Omit heavy external encoder libraries (`libvvenc`, `librav1e`, `libsvtav1`, `libaom` encoder, `libvpx` encoder, `libmp3lame`, `libtwolame`, `libopus` encoder, `libjxl`, `libvmaf`, `librsvg`, `libplacebo`, `libass`, etc.).
  - After building, generate MSVC short-import `.lib`s into `%FFMPEG_DIR%\lib\x64\` as shown in Section 4.1 so `crates/plugin/build.rs` (`/DELAYLOAD`) and `xtask` work identically.

### 4.3 Windows Bundle Layout (`target/bundled/`)

```text
target/bundled/
├── Frameline.vst3/
│   └── Contents/
│       └── x86_64-win/
│           ├── Frameline.vst3         # Delay-loaded PE DLL
│           ├── avutil-*.dll           # Copied by xtask from %FFMPEG_DIR%\bin
│           ├── swresample-*.dll
│           ├── swscale-*.dll
│           ├── avcodec-*.dll
│           ├── avformat-*.dll
│           └── FFMPEG-LGPL-LICENSE.txt
├── Frameline.clap                     # Alongside copied DLLs + license in target/bundled/
└── Frameline.exe                      # Standalone binary + shared DLLs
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
  - Implement `crates/plugin/build.rs` (`/DELAYLOAD` + GPL guard), `crates/media-engine/build.rs` (`ffmpeg_dlls.rs`), and `xtask/src/main.rs` (post-bundle DLL + `FFMPEG-LGPL-LICENSE.txt` copier + GPL DLL guard).
- **Verification Gate:**
  - `cargo xtask bundle video-player-vst3 --release` succeeds.
  - Verify `target/bundled/Frameline.vst3/Contents/x86_64-win/` contains `Frameline.vst3`, matched LGPL FFmpeg DLLs, `FFMPEG-LGPL-LICENSE.txt`, and zero GPL DLLs.
  - Verify PE import table of `Frameline.vst3` via `dumpbin /dependents` / `dumpbin /imports` (from VS Build Tools) shows FFmpeg DLLs are delay-loaded rather than hard static IAT dependencies, ensuring instant DAW load before `runtime_loader` runs.
  - Run `clap-validator` and/or `pluginval` (if installed on host) against the bundled `.clap` / `.vst3` and confirm all scan, state save/load, and parameter stress checks pass.

### Phase 6 — FL Studio Manual End-to-End Verification Checklist
Install/copy `Frameline.vst3` into `C:\Program Files\Common Files\VST3\` and verify every item in FL Studio:
1. **Plugin Manager Scan:** Scan completes cleanly in < 2 s; plugin appears under Generators / Synth (`Instrument | Tools`) as `Frameline` and loads into the **Channel Rack**.
2. **Song Mode Sync:** Load an H.264/AAC MP4; press Play in FL Studio Song mode -> video & audio lock tightly to Playlist position.
3. **Stopped Scrubbing:** With FL Studio stopped, drag the Playlist playhead -> video frame updates responsively without hangs or audio pops.
4. **Loop Region:** Create a Playlist loop selection -> video & audio wrap cleanly at loop end without clicks or growing A/V drift.
5. **Channel Rack Output & Gain/Mute:** Route `Frameline` from the Channel Rack to a dedicated Mixer insert -> video audio outputs cleanly to that insert; Video Gain (`-60..+12 dB`) and Mute control the output cleanly with `0.0` silence when muted.
6. **Free-Play Toggle:** Switch to Free-Play -> play/pause/scrub independently while FL Studio stays stopped; switch back to DAW Sync -> snaps back to Playlist position.
7. **Spacebar Pass-Through:** Click inside the plugin UI (not a text input) and press Spacebar -> FL Studio transport starts/stops normally.
8. **Drag-and-Drop:** Drag a video file from Windows Explorer directly onto the Fruity Wrapper plugin viewport -> loads and plays.
9. **Resize & DPI:** Drag the bottom-right corner handle -> window and video viewport resize smoothly while preserving aspect ratio.
10. **Editor Reopen & State Persistence:** Close and reopen the plugin window multiple times, save `.flp`, close FL Studio, reopen `.flp` -> video path, parameters, and window size restore intact.
11. **Smart Disable Check:** During silent video segments or with no MIDI input, `ProcessStatus::KeepAlive` keeps video playback active.

---

### Phase 7 — Single Trimmed FFmpeg + `wgpu` YUV→RGB + FFmpeg HW Decode Upgrade

> **Execution Order:** Implement in strict order **7B → 7C** (and build **7A** whenever cutting distributable binary size). Do **not** implement cross-API zero-copy (`Phase 7D`) unless 4K60+ profiling proves it necessary.

#### Phase 7A — Decode-Only Trimmed LGPL FFmpeg Build (Size Optimization)
- **Deliverables:**
  - Documented/scripted LGPL decode-only FFmpeg build configuration dropping encoders, muxers, filters, `avdevice`, `avfilter`, network protocols, and external encoder libraries while keeping required demuxers, decoders, parsers, `hwaccels`, `file` protocol, `swresample`, and minimal `swscale`.
  - Generate matching MSVC short-import `.lib`s in `%FFMPEG_DIR%\lib\x64\`.
- **Verification Gate:**
  - `cargo test --workspace` and `cargo xtask bundle video-player-vst3 --release` pass against the trimmed SDK with zero GPL codecs and verified reduced DLL bundle size.

#### Phase 7B — GPU YUV → RGB Shader Pipeline in `wgpu`
- **Deliverables:**
  - Expose minimal read/access helper on `patches/egui-baseview`'s `Frame` for `wgpu::Device`, `wgpu::Queue`, and `Arc<RwLock<egui_wgpu::Renderer>>` without breaking clean editor close/reopen.
  - Extend `DecodedFrame` in `crates/media-engine/src/frame_pool.rs` to transport planar/semi-planar CPU buffers (`Nv12`, `Yuv420p`, `P010`, and `Rgba8` fallback) along with plane strides (`linesize`), colorspace (`BT.601`/`BT.709`/`BT.2020`), and color range (`Limited`/`Full`).
  - Update `MediaDecoder` in `crates/media-engine/src/decoder.rs` to emit native `NV12`/`YUV420P`/`P010` planes without CPU `swscale`, reserving `swscale` `RGBA8` strictly for rare pixel formats (`4:2:2`, `4:4:4`, alpha, RGB/paletted) or dimensions exceeding `device.limits().max_texture_dimension_2d`.
  - Add a `wgpu` WGSL color-conversion pass writing into a persistent `RGBA8` `wgpu::Texture` registered once per editor `egui_wgpu::Renderer` via `register_native_texture` (`egui::TextureId`), updated on resize/format change via `update_egui_texture_from_wgpu_texture`, and freed cleanly via `free_texture` on unload/close.
  - Handle `P010` cleanly against `wgpu::Features::TEXTURE_FORMAT_16BIT_NORM` availability (use `R16Unorm`/`Rg16Unorm` when supported, `R16Uint`/`Rg16Uint` bitshift or `swscale` fallback otherwise).
- **Verification Gate:**
  - Unit tests verifying YUV stride packing, BT.601/BT.709/BT.2020 limited/full range shader uniforms/outputs, odd-dimension `4:2:0` UVs (no edge green/magenta bleeding), `swscale` fallback for 4:2:2/alpha/oversize frames, and repeated editor open/close/reopen without leaked native textures.

#### Phase 7C — FFmpeg `AVHWDeviceContext` Hardware Decode + CPU Staging
- **Deliverables:**
  - Enable `AVHWDeviceContext` in `crates/media-engine/src/decoder.rs` via `ffmpeg_next::ffi::*`:
    - Windows: `D3D11VA` → SW fallback
    - macOS: `VideoToolbox` → SW fallback
    - Linux: `VAAPI` → `CUDA` → SW fallback
  - Stage decoded hardware frames immediately on the decode thread using `av_hwframe_transfer_data()` into a recycled CPU `NV12`/`P010` `AVFrame`, then publish into `FramePool` — never holding limited HW surfaces across UI frames or `egui-baseview` lifecycles.
  - Size `extra_hw_frames` / threading safely for `D3D11VA` with `Type::Frame` and recover cleanly to software decode on init, `get_format`, or transfer failure.
- **Verification Gate:**
  - Verify hardware-accelerated H.264/HEVC playback on supported GPUs transfers clean `NV12`/`P010` into the Phase 7B `wgpu` pass, rapid DAW scrubbing does not exhaust D3D11 surfaces, and forced/unsupported codecs fall back seamlessly to software decode.
  - `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test -p video-player-vst3 --features nice-plug/assert_process_allocs`, and `cargo xtask bundle video-player-vst3 --release` all pass.

#### Phase 7D — Cross-API Zero-Copy (Deferred)
- Explicitly skipped unless future 4K60+ profiling shows CPU-to-GPU staging upload is a measurable bottleneck.

---

## 6. Known Pitfalls & Mitigations

| Pitfall | Mitigation |
| :--- | :--- |
| Using `nih-plug` closure/method names (`initialize`, `Box<dyn Editor>`) | Verified against `nice-plug 0.4.2` & `nice-plug-egui 0.6.0`: use `activate`, `type Editor = EguiEditor<VideoPlayerApp>`, and `NiceEguiApp` trait. |
| Calling `EguiNiceSettings::with_title(...)` | Upstream `0.6.0` has `with_tile` typo — construct `EguiNiceSettings { title: ..., ..Default::default() }` struct literal instead. |
| Missing text in `egui` UI | `nice-plug-egui` disables default features on `egui`; enable `egui = { version = "0.37.0", features = ["default_fonts"] }` in `crates/plugin/Cargo.toml`. |
| Trying to serialize `EguiEditorState` with `#[persist]` | `EguiEditorState` is not `PersistentField`; persist `(f32, f32)` in `PersistedEditorSize` (`Arc<parking_lot::Mutex<(f32, f32)>>`). |
| Relying on `egui::RawInput::dropped_files` | `egui-baseview 0.9.0` does not implement file drop events; implement Windows OLE COM `IDropTarget` in `drop_target.rs`. |
| Pointing `FFMPEG_DIR` to `C:\ffmpeg` | `C:\ffmpeg` is a GPL static CLI build without headers/DLLs; use a prebuilt or trimmed LGPL shared dev SDK (`include/`, `lib/`, `bin/*.dll`). |
| Process-wide `SetDllDirectoryW` inside VST3 DLL | Mutates DAW host process; use `/DELAYLOAD` + module-relative `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR \| LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)`. |
| Calling `rfd::FileDialog` on DAW UI thread | Spawns modal COM loop that can freeze DAW audio/UI pumps; run `rfd` on a dedicated background thread and pass `PathBuf` to worker. |
| Blocking `Plugin::process` on FFmpeg or Mutex | Strict lock-free `rtrb` + atomics only; validate zero RT allocations with `nice-plug/assert_process_allocs`. |
| Uploading `P010` as `R16Unorm`/`Rg16Unorm` without checking GPU features | `get_or_init_shared_wgpu` defaults to empty `required_features`; conditionally request `TEXTURE_FORMAT_16BIT_NORM` when supported, use `R16Uint`/`Rg16Uint` in WGSL, or fall back to `swscale`. |
| Exceeding `max_texture_dimension_2d` (e.g., 8K video on 4096-capped device) | Check `device.limits().max_texture_dimension_2d` before raw YUV upload and fall back to `swscale` downscaling when exceeded. |
| FFmpeg `linesize` padding / odd-dimension chroma bleed | Either pack rows cleanly or pass padded `linesize` + visible dimensions and clamp chroma UVs away from padding texels in WGSL. |
| Stale `egui::TextureId` across editor reopen (`SHARED_WGPU` vs `Renderer`) | `SHARED_WGPU` survives close while `egui_wgpu::Renderer` recreates per open; track registration per editor and call `free_texture` on close/unload. |
| `D3D11VA` exhausting surfaces with `Type::Frame` multithreading | Stage immediately via `av_hwframe_transfer_data()` into recycled CPU frames, configure sufficient `extra_hw_frames`, and cleanly fall back to SW decode on errors. |
