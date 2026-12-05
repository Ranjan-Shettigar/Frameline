# AGENTS.md — AI Coding Agent Instructions (`Video Player` VST3/CLAP Plugin)

> **Read [SPEC.md](file:///f:/DEV/video%20player%20vst3/SPEC.md) before writing code.** This file (`AGENTS.md`) defines mandatory rules, verified crate APIs, invariants, skill routing, and workflow gates. `SPEC.md` defines the full architecture, v1 vs. v2+ scope, and phased execution plan.

---

## 1. Project Identity & Scope

- **Plugin Display Name:** `Video Player`
- **Workspace / Crate Names:**
  - `crates/sync-core` (`video-player-sync`)
  - `crates/media-engine` (`video-player-media`)
  - `crates/plugin` (`video-player-vst3`, bundled name `"Video Player"` via `bundler.toml`)
  - `xtask` (`xtask`)
- **Source License:** `MIT OR Apache-2.0` (while dynamically linking LGPL-only FFmpeg shared libraries; see Section 6).
- **Target Formats & Platforms:** VST3 + CLAP + Standalone; **Windows x86_64-first** (primary DAW test host: **FL Studio**), structured so macOS/Linux backends can be added cleanly later.
- **Core v1 Workflow:**
  - **Timeline Sync + Free-Play Toggle:** Locks to DAW host transport (play/pause, timeline position, loop wraps, stopped scrubbing) with a toggleable manual Free-Play preview mode.
  - **Embedded Audio Output (Instrument / Generator):** Decodes embedded video audio, resamples to DAW host sample rate, and outputs stereo audio (`0-in / 2-out`, no audio input bus) to the DAW channel/mixer route, controlled by smoothed Gain (`-60 dB..+12 dB`, default `0 dB`) and Mute parameters.
  - **UI:** Resizable embedded GPU (`wgpu`) viewport preserving aspect ratio, native file picker (`rfd`), OS drag-and-drop, and minimal transport/status controls.
- **Scope Rule:** Build **only v1** features defined in `SPEC.md`. Do **not** implement v2+ backlog items (pop-out/fullscreen window, SMPTE HUD/timeline offset, frame-stepping buttons, hardware video decode D3D11VA/DXVA2, markers, MIDI triggering) unless explicitly instructed.

---

## 2. Locked Technology Stack (Verified Against Crates.io & Local Toolchain)

- **Rust Toolchain:** Edition `2024`, MSRV `1.88+` (verified workspace toolchain: `rustc 1.100.1` `stable-x86_64-pc-windows-msvc`).
- **Audio Plugin Framework:**
  - `nice-plug = "0.4.2"` (`https://codeberg.org/RustAudio/nice-plug`, ISC)
  - `nice-plug-xtask = "0.1.1"`
  - **Forbidden:** Do **not** use `nih-plug` (unmaintained predecessor). Always use `nice-plug` macros and traits (`nice_export_vst3!`, `nice_export_clap!`, `nice_export_standalone`, `nice_log!`).
- **GUI & File Dialog:**
  - `nice-plug-egui = { version = "0.6.0", default-features = false, features = ["wgpu"] }` (you may expose an optional `opengl` crate feature forwarding `nice-plug-egui/opengl` only if needed for fallback troubleshooting; default build must use `wgpu`).
  - `egui = { version = "0.37.0", features = ["default_fonts"] }` (must match `nice-plug-egui`'s `0.37` major/minor version).
  - `rfd = "0.18.0"` (always invoked off the DAW UI thread).
- **Media Decoding, Scaling & Resampling:**
  - `ffmpeg-next = { version = "9.1.0", default-features = false, features = ["format", "codec", "software-scaling", "software-resampling"] }` (binds FFmpeg `4.0`–`9.1` via `ffmpeg-sys-next = "9.1.1"`).
  - **Forbidden:** Do **not** enable `ffmpeg-next`'s `static` or `build` features, and do **not** link GPL codecs/builds (e.g., `x264`, `x265`, `--enable-gpl`).
  - **Forbidden:** Do **not** introduce GStreamer, `libmpv`, `tokio`, `async-std`, or `smol`.
- **Concurrency & RT Primitives:**
  - `rtrb = "0.4.1"` (lock-free SPSC ring buffer for RT audio consumption)
  - `triple_buffer = "9.0.1"` or a preallocated 3-slot atomic/lock-free frame pool for video frames
  - `crossbeam-channel = "0.5"` (non-RT worker commands/events only)
  - `parking_lot = "0.12"` (non-RT synchronization and `PersistentField` wrappers only)
- **Errors, Logging & Windows Interop:**
  - `thiserror = "2"` in library crates; `anyhow = "1"` only in `xtask` and standalone binary entrypoints.
  - `tracing = "0.1"` + `nice_plug::prelude::nice_log!` (`NICE_LOG` env var). **Forbidden:** `println!` / `eprintln!` in plugin library code.
  - `windows = "0.61"` (under `[target.'cfg(target_os = "windows")'.dependencies]`; stay within `>=0.59, <=0.62` to share versions cleanly with `nice-plug`).

---

## 3. Verified `nice-plug` & `nice-plug-egui` API Guardrails

Agents frequently hallucinate legacy `nih-plug` APIs. Follow these verified `nice-plug 0.4.2` / `nice-plug-egui 0.6.0` / `egui-baseview 0.9.0` facts strictly:

1. **Plugin Lifecycle:**
   - Implement `Plugin::activate(&mut self, audio_io_layout: &AudioIOLayout, buffer_config: &BufferConfig, context: &mut impl ActivateContext<Self>) -> bool` — **not** `initialize()`.
   - Also implement `Plugin::reset(&mut self)` (RT-safe) and `Plugin::deactivate(&mut self)`.
2. **Editor Associated Type & Creation:**
   - Set `type Editor = EguiEditor<VideoPlayerApp>;` — **not** `Box<dyn Editor>` or `Option<Box<dyn Editor>>`.
   - Implement `NiceEguiApp` (`build`, `ui(&mut self, ui: &mut egui::Ui, frame: &mut Frame)`, `resized`, `editor_closed`) and return `create_egui_editor(egui_state, repaint_notifier, settings, app)` from `Plugin::editor()`. Do **not** pass closures to `create_egui_editor`.
3. **Settings Typo & Fonts:**
   - `EguiNiceSettings` in `nice-plug-egui 0.6.0` has a method named `with_tile` (typo upstream). Prefer struct literal construction `EguiNiceSettings { title: ..., graphics: ..., resize_hint: ..., repaint_poll_interval: ... }` to avoid confusion.
   - `nice-plug-egui` sets `egui` `default-features = false`; `crates/plugin/Cargo.toml` **must** enable `egui`'s `"default_fonts"` feature so text renders.
4. **Resizing & Constraints:**
   - Set `ResizeHint { can_resize: true, size_constraints: SizeConstraints::Logical { min_size: Some(...), max_size: None }, .. }` in `EguiNiceSettings`.
   - Wrap the UI root inside `nice_plug_egui::resizable_window::ResizableWindow`.
5. **State Persistence:**
   - `EguiEditorState` does **not** implement `PersistentField` or `Serialize`.
   - Persist editor dimensions via a separate `#[persist = "editor_size"]` field of type `Arc<parking_lot::Mutex<(f32, f32)>>` (updated in `NiceEguiApp::resized` and synced into `EguiEditorState` before spawning).
   - Persist loaded file path via `#[persist = "video_path"]` `Arc<parking_lot::RwLock<Option<String>>>` and optional loop/free-play/UI state cleanly via `PersistentField`.
6. **GPU Texture Upload (No Raw `wgpu::Device` on `Frame`):**
   - `egui_baseview::Frame` does **not** expose raw `wgpu::Device` or `wgpu::Queue` handles.
   - Convert decoded frames on the media worker thread (via `swscale`) to **aspect-preserving, viewport-bounded RGBA8** (capped at `1920x1080` in v1), exchange via a preallocated 3-slot reusable buffer pool, and upload on the UI thread into a single reused `egui::TextureHandle` via `handle.set(ColorImage, TextureOptions::LINEAR)`.
7. **Drag-and-Drop (Not Provided by `egui-baseview 0.9.0`):**
   - `egui-baseview 0.9.0` does **not** translate OS file drops into `egui::RawInput::dropped_files`.
   - On Windows, extract the child `HWND` via `frame.baseview_window().window_handle()` (`raw_window_handle::HasWindowHandle`) inside `NiceEguiApp::build` and register an OLE COM `IDropTarget` (`RegisterDragDrop`). Always call `RevokeDragDrop` in `NiceEguiApp::editor_closed`.
8. **Categories & Audio Layout:**
   - `Vst3Plugin::VST3_SUBCATEGORIES = &[Vst3SubCategory::Instrument, Vst3SubCategory::Tools]`
   - `ClapPlugin::CLAP_FEATURES = &[ClapFeature::Instrument, ClapFeature::Utility, ClapFeature::Stereo]`
   - `AUDIO_IO_LAYOUTS`: `main_input_channels: None, main_output_channels: NonZeroU32::new(2)` (`0-in / 2-out` stereo Instrument/Generator). Set `MIDI_INPUT = MidiConfig::None` by default in v1 (may switch to `MidiConfig::Basic` and drain/ignore incoming events if a validator or host requires an event bus on Instruments).

---

## 4. Non-Negotiable Engineering & DAW Invariants

### 4.1 Real-Time Audio Thread (`Plugin::process` & `Plugin::reset`)
- **Zero heap allocations** (`Vec::push`, `String`, `Box`, `format!`, `Arc::new`). Verify with `nice-plug`'s `assert_process_allocs` feature in test builds.
- **Zero blocking locks** (`std::sync::Mutex`, `parking_lot::Mutex`, `RwLock`, `Condvar`), **zero disk/network I/O**, **zero FFmpeg calls**, and **zero panics/unwraps**.
- Communicate with the media worker exclusively via atomics (`Ordering::Acquire/Release/Relaxed`) and lock-free `rtrb` ring buffers (`try_pop`, `slots`).
- On audio ring underruns (or when paused, stopped, muted, video-only, or unloaded), write silence (`0.0`) to the stereo output buffer for the missing video audio samples and apply a short (~5 ms) de-click fade when starting, stopping, seeking, or recovering from underrun.

### 4.2 Fast DAW Scanning & Lifecycle Cleanliness
- `Plugin::default()` **must be instant and side-effect-free**: do **not** load FFmpeg DLLs, probe files, allocate large frame buffers, or spawn worker threads in `Default::default()`.
- Defer FFmpeg initialization, worker thread spawning, and deferred video loading (`video_path` restored from DAW project state) to `activate()` or the background media worker.
- Cleanly stop/join worker threads on plugin drop (`Drop`) and cleanly release `egui::Context`, `TextureHandle`, and `IDropTarget` in `NiceEguiApp::editor_closed()` so DAWs can open/close the editor window repeatedly without crashing.

### 4.3 FL Studio & Host Compatibility
- **Prevent Auto-Suspend:** Return `ProcessStatus::KeepAlive` from `Plugin::process()` so FL Studio Smart Disable and host power-saving never freeze video or audio during silent video sections or when no MIDI notes are playing.
- **Variable Buffer Sizes:** FL Studio sends arbitrary, non-power-of-two block sizes (e.g., 1 to `max_buffer_size` samples). Never assume fixed or power-of-two `buffer.samples()`.
- **Transport Edge Cases:** Handle `pos_samples < 0` (pre-roll), `pos_samples() == None`, stopped scrubbing (`playing == false` while `pos_seconds` changes), and loop jumps (`loop_range_samples` / backward position jumps).
- **Keyboard Focus Pass-Through:** Call `frame.set_key_capture(KeyCapture::IgnoreAll)` whenever no `egui` text field has focus (`!egui_ctx.wants_keyboard_input()`), and `KeyCapture::CaptureAll` only when editing text, so Spacebar and DAW shortcuts pass through to FL Studio.
- **No UI Thread Blocking:** Run `rfd::FileDialog` on a dedicated short-lived thread and all FFmpeg demux/decode/seek calls on the media worker thread.

### 4.4 `unsafe` & FFI Policy
- Enforce `#![forbid(unsafe_code)]` in `crates/sync-core`.
- Keep `unsafe` confined to small, audited FFI/Win32 modules (`runtime_loader.rs`, `drop_target.rs`, and raw FFmpeg edge cases if any). Every `unsafe` block must carry a `// SAFETY:` comment explaining the exact upheld invariants.

---

## 5. Windows LGPL FFmpeg Setup, Loading & Bundling Rules

### 5.1 Local Development Environment Prerequisites
- `C:\ffmpeg\bin\ffmpeg.exe` on this machine is a **GPL static CLI build** without headers or DLLs. **Do NOT set `FFMPEG_DIR=C:\ffmpeg` and do NOT link or bundle anything from `C:\ffmpeg`.**
  - `C:\ffmpeg\bin\ffmpeg.exe` may only be invoked by out-of-process integration tests to generate deterministic temporary `.mp4` fixtures in `std::env::temp_dir()`.
- Required local setup before compiling `media-engine` / `plugin`:
  1. **LGPL FFmpeg Shared Dev SDK:** Download and extract a prebuilt Windows x64 LGPL shared SDK (e.g., BtbN `ffmpeg-n9.1-latest-win64-lgpl-shared-9.1.zip` containing `include/`, `lib/*.def`, `bin/*.dll`, and `LICENSE.txt`) to e.g. `C:\dev\ffmpeg-lgpl-shared`.
  2. **MSVC Short-Import Libraries (`lib\x64\`):** BtbN's top-level `lib\*.lib` files are GNU `dlltool` COFF archives that MSVC `link.exe` cannot `/DELAYLOAD`. Generate MSVC short-import `.lib`s into `%FFMPEG_DIR%\lib\x64\` using VS `lib.exe /NOLOGO /MACHINE:X64 /DEF:<name>-<ver>.def /OUT:lib\x64\<base>.lib` for `avutil`, `swresample`, `swscale`, `avcodec`, and `avformat` (`ffmpeg-sys-next` checks `lib/x64` before `lib`).
  3. **LLVM / libclang:** Install LLVM (for `bindgen` used by `ffmpeg-sys-next`) and ensure `libclang.dll` is present.
  4. **Environment Variables:**
     - `FFMPEG_DIR=C:\dev\ffmpeg-lgpl-shared`
     - `LIBCLANG_PATH=C:\Program Files\LLVM\bin`

### 5.2 Host-Safe Dynamic DLL Loading (No Process-Wide Search Path Mutation)
- **Forbidden:** Never call `SetDllDirectoryW` or `SetDefaultDllDirectories` inside a VST3/CLAP plugin DLL—doing so mutates the entire DAW host process and breaks other plugins.
- **Required Mechanism (Windows):**
  1. `crates/plugin/build.rs` inspects `%FFMPEG_DIR%\bin`, verifies no GPL codec DLLs exist (e.g., `x264`, `x265`, `xvid`), records the exact versioned FFmpeg DLL filenames (`avutil-*.dll`, `swresample-*.dll`, `swscale-*.dll`, `avcodec-*.dll`, `avformat-*.dll`, plus any non-system runtime dependencies in `%FFMPEG_DIR%\bin`), emits `cargo:rustc-link-arg=/DELAYLOAD:<dll>` for each DLL (plus `delayimp.lib`), and generates `ffmpeg_dlls.rs` in `OUT_DIR`.
  2. `runtime_loader.rs` resolves the plugin module's own directory via `GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, ...)` + `GetModuleFileNameW`.
  3. Inside a `OnceLock<Result<(), MediaError>>`, before the first FFmpeg API call, it loads each DLL from that module directory in topological order (`avutil` -> `swresample` -> `swscale` -> `avcodec` -> `avformat`) using `LoadLibraryExW(full_path, None, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)`.
  4. For standalone builds (`target/debug/` or `target/release/`), `xtask` (or `build.rs` test/bin helper) copies the same LGPL DLLs beside the executable so `cargo test` and standalone binaries locate them cleanly.

### 5.3 LGPL Distribution Compliance
- Every bundled `.vst3` (`Video Player.vst3/Contents/x86_64-win/`), `.clap` folder/side-by-side output, and standalone zip **must** include the FFmpeg LGPL license text (`FFMPEG-LGPL-LICENSE.txt` / `NOTICE.md`) and never ship GPL-licensed DLLs.
- `xtask` must automatically fail the bundle step if any banned GPL DLL pattern (`*x264*`, `*x265*`, `*xvid*`, `*gpl*`) appears in `%FFMPEG_DIR%\bin` or the output bundle.

---

## 6. Local Rust Skills Routing (`.agents/skills/`)

Load and follow the relevant skill(s) from `f:\DEV\video player vst3\.agents\skills\` **before** writing or reviewing code in each domain:

| Task / Domain | Skill Path |
| :--- | :--- |
| General Rust style, derives, iterators, `From`/`Into` | [.agents/skills/idiomatic-rust/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/idiomatic-rust/SKILL.md) |
| Domain units (`Seconds`, `SamplePos`), typestate, enums | [.agents/skills/type-driven-design/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/type-driven-design/SKILL.md) |
| Frame buffers, zero-copy borrows, avoiding `.clone()` | [.agents/skills/ownership-not-clone/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/ownership-not-clone/SKILL.md) |
| `thiserror` / `anyhow`, panic-free RT & error propagation | [.agents/skills/rust-errors/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-errors/SKILL.md) |
| Lock-free rings, atomics, channel handoff, memory ordering | [.agents/skills/rust-concurrency/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-concurrency/SKILL.md) |
| FFmpeg bindings, Windows COM/delay-load FFI boundaries | [.agents/skills/rust-ffi/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-ffi/SKILL.md) |
| Auditing `unsafe` blocks and `// SAFETY:` invariants | [.agents/skills/unsafe-rust/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/unsafe-rust/SKILL.md) |
| Audio/video hot paths, allocation elimination, LTO | [.agents/skills/rust-performance/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-performance/SKILL.md) |
| Clean crate boundaries (`sync-core` / `media-engine` / `plugin`) | [.agents/skills/rust-api-design/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-api-design/SKILL.md) |
| `#[persist]` state schemas & versioned serde state | [.agents/skills/rust-serde/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-serde/SKILL.md) |
| `tracing` structured events & `nice_log!` integration | [.agents/skills/rust-observability/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-observability/SKILL.md) |
| Unit, property, integration & RT-safety testing | [.agents/skills/rust-testing/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-testing/SKILL.md) |
| Pre-merge / milestone self-review | [.agents/skills/rust-code-review/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-code-review/SKILL.md) |
| Public crate rustdoc, Safety/Errors sections | [.agents/skills/rust-docs/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-docs/SKILL.md) |
| Crate dependency, license & duplicate-version audits | [.agents/skills/rust-supply-chain/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-supply-chain/SKILL.md) |
| Only if writing or reviewing macros | [.agents/skills/rust-macros/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/rust-macros/SKILL.md) |
| *Excluded from plugin runtime* (no async runtime) | [.agents/skills/async-rust/SKILL.md](file:///f:/DEV/video%20player%20vst3/.agents/skills/async-rust/SKILL.md) |

---

## 7. Standard Commands (Windows PowerShell)

```powershell
# Check formatting and strict lints across workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

# Run unit + integration tests (Phase 1..3)
cargo test --workspace

# Run standalone player directly for rapid UI/playback testing
cargo run -p video-player-vst3 --bin video-player-standalone

# Bundle VST3 + CLAP + copy LGPL FFmpeg DLLs and license notice
cargo xtask bundle video-player-vst3 --release
```

---

## 8. Agent Execution Workflow

1. **Follow `SPEC.md` Phase by Phase (Phases 0 -> 6):** Never skip ahead to UI or bundling before `sync-core` and `media-engine` pass their phase verification gates.
2. **Verify Before Using:** Check actual crate APIs in `Cargo.lock` / crate sources (`cargo doc` or cached `.crate` source) instead of assuming `nih-plug` or older `egui` signatures.
3. **Never Claim Unverified Results:** Report exact commands run and observed output. If `FFMPEG_DIR` or `LIBCLANG_PATH` is missing on the machine, stop at Phase 0 and report the exact missing prerequisite cleanly.
4. **Stay Strictly Within Scope:** Do not modify `.agents/skills/` or implement v2+ features unless the user requests them.
