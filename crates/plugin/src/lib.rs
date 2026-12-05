//! `Frameline` VST3 / CLAP / Standalone audio-video synchronization instrument plugin.

pub mod audio;
pub mod drop_target;
pub mod editor;
pub mod params;

use audio::AudioOutputEngine;
use editor::VideoPlayerApp;
use nice_plug::prelude::*;
use nice_plug_egui::baseview::dpi::LogicalSize;
use nice_plug_egui::{
    EguiEditor, EguiEditorState, EguiNiceSettings, RepaintNotifier, create_egui_editor,
};
use params::{MIN_EDITOR_HEIGHT, MIN_EDITOR_WIDTH, PlaybackModeParam, VideoPlayerParams};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;
use video_player_media::{
    AtomicPlaybackTarget, AudioFrame, FrameReceiver, MediaCommand, MediaEngine, MediaStatus,
};
use video_player_sync::{
    FreePlayCommand, LoopRange, PlaybackMode, SamplePos, SampleRate, Seconds, SyncAction,
    SyncConfig, SyncController, TransportSnapshot,
};

const FREE_PLAY_CMD_CAPACITY: usize = 16;

/// Background tasks dispatched safely off the real-time audio thread.
pub enum PluginBackgroundTask {
    /// Synchronizes `media-engine` when DAW state deserialization updates `video_path`.
    SyncPersistedVideo,
}

/// Shared non-RT & atomic coordination state passed between the plugin processor and GUI.
pub struct SharedPluginState {
    /// Plugin parameters and persisted DAW state.
    pub params: Arc<VideoPlayerParams>,
    /// Lock-free atomic playback state shared with the media worker.
    pub playback_target: Arc<AtomicPlaybackTarget>,
    /// Repaint handle triggering UI updates when frames or status change.
    pub repaint_notifier: RepaintNotifier,

    free_play_playing_display: AtomicBool,
    free_play_pos_bits: AtomicU64,
    free_play_start_bits: AtomicU64,
    free_play_end_bits: AtomicU64,
    free_play_cmd_tx: Mutex<rtrb::Producer<FreePlayCommand>>,

    media_engine: Mutex<Option<MediaEngine>>,
    pending_audio_rx: Mutex<Option<rtrb::Consumer<AudioFrame>>>,
    pending_frame_rx: Mutex<Option<FrameReceiver>>,
    host_sample_rate: AtomicU32,
    last_synced_path_gen: AtomicU64,
}

impl SharedPluginState {
    fn new() -> (Arc<Self>, rtrb::Consumer<FreePlayCommand>) {
        let (cmd_tx, cmd_rx) = rtrb::RingBuffer::new(FREE_PLAY_CMD_CAPACITY);
        let shared = Arc::new(Self {
            params: Arc::new(VideoPlayerParams::default()),
            playback_target: Arc::new(AtomicPlaybackTarget::new()),
            repaint_notifier: RepaintNotifier::new(),
            free_play_playing_display: AtomicBool::new(false),
            free_play_pos_bits: AtomicU64::new(0.0_f64.to_bits()),
            free_play_start_bits: AtomicU64::new(0.0_f64.to_bits()),
            free_play_end_bits: AtomicU64::new(f64::NAN.to_bits()),
            free_play_cmd_tx: Mutex::new(cmd_tx),
            media_engine: Mutex::new(None),
            pending_audio_rx: Mutex::new(None),
            pending_frame_rx: Mutex::new(None),
            host_sample_rate: AtomicU32::new(48_000),
            last_synced_path_gen: AtomicU64::new(0),
        });
        (shared, cmd_rx)
    }

    /// Lazily spawns the background media worker on non-RT threads (never in `Default`).
    pub fn ensure_media_engine_started(&self) {
        let mut engine_guard = self.media_engine.lock();
        if engine_guard.is_some() {
            return;
        }
        let rate = SampleRate::new(self.host_sample_rate.load(Ordering::Acquire))
            .unwrap_or_else(|| SampleRate::new(48_000).expect("48000 is non-zero"));
        let notifier = self.repaint_notifier.clone();
        let (engine, audio_rx, frame_rx) = MediaEngine::spawn(
            rate,
            Arc::clone(&self.playback_target),
            Some(Arc::new(move || notifier.request_repaint())),
        );
        *self.pending_audio_rx.lock() = Some(audio_rx);
        *self.pending_frame_rx.lock() = Some(frame_rx);
        *engine_guard = Some(engine);
    }

    /// Persists `path` and dispatches asynchronous loading to the media worker.
    pub fn load_video_file(&self, path: PathBuf) {
        self.params
            .video_path
            .set_local(Some(path.to_string_lossy().into_owned()));
        self.params.free_play_trim.set_local(None);
        self.free_play_start_bits
            .store(0.0_f64.to_bits(), Ordering::Relaxed);
        self.free_play_end_bits
            .store(f64::NAN.to_bits(), Ordering::Relaxed);
        self.ensure_media_engine_started();
        if let Some(engine) = self.media_engine.lock().as_ref() {
            let _ = engine.send_command(MediaCommand::LoadFile(path));
        }
        self.repaint_notifier.request_repaint();
    }

    /// Clears persisted video path and unloads the active media file.
    pub fn unload_video(&self) {
        self.params.video_path.set_local(None);
        self.params.free_play_trim.set_local(None);
        self.free_play_start_bits
            .store(0.0_f64.to_bits(), Ordering::Relaxed);
        self.free_play_end_bits
            .store(f64::NAN.to_bits(), Ordering::Relaxed);
        if let Some(engine) = self.media_engine.lock().as_ref() {
            let _ = engine.send_command(MediaCommand::Unload);
        }
        self.repaint_notifier.request_repaint();
    }

    /// Reloads or unloads media when DAW project state deserialization updated `video_path`.
    pub fn sync_persisted_video_if_needed(&self) {
        let restore_gen = self.params.video_path.restore_gen();
        if restore_gen == 0 {
            return;
        }
        let prev = self
            .last_synced_path_gen
            .fetch_max(restore_gen, Ordering::AcqRel);
        if prev >= restore_gen {
            return;
        }

        match self.params.video_path.get() {
            Some(path) if !path.is_empty() => {
                self.ensure_media_engine_started();
                if let Some(engine) = self.media_engine.lock().as_ref() {
                    let _ = engine.send_command(MediaCommand::LoadFile(PathBuf::from(path)));
                }
            }
            _ => {
                if let Some(engine) = self.media_engine.lock().as_ref() {
                    let _ = engine.send_command(MediaCommand::Unload);
                }
            }
        }
        self.repaint_notifier.request_repaint();
    }

    /// Dispatches a non-RT command to the media worker if already running.
    pub fn send_media_command(&self, cmd: MediaCommand) {
        if let Some(engine) = self.media_engine.lock().as_ref() {
            let _ = engine.send_command(cmd);
        }
    }

    /// Queues a manual Free-Play command into the RT SPSC channel for the audio thread.
    pub fn send_free_play_command(&self, cmd: FreePlayCommand) {
        let _ = self.free_play_cmd_tx.lock().push(cmd);
    }

    /// Returns the latest non-RT [`MediaStatus`].
    pub fn media_status(&self) -> MediaStatus {
        self.media_engine
            .lock()
            .as_ref()
            .map_or(MediaStatus::Empty, MediaEngine::status)
    }

    /// Takes the initial [`FrameReceiver`] once for the editor UI.
    pub fn take_pending_frame_rx(&self) -> Option<FrameReceiver> {
        self.pending_frame_rx.lock().take()
    }

    fn take_pending_audio_rx(&self) -> Option<rtrb::Consumer<AudioFrame>> {
        self.pending_audio_rx.lock().take()
    }

    /// Returns whether Free-Play is currently active (display atomic).
    pub fn free_play_playing(&self) -> bool {
        self.free_play_playing_display.load(Ordering::Relaxed)
    }

    /// Returns the latest Free-Play position in seconds (display atomic).
    pub fn free_play_position_sec(&self) -> f64 {
        let sec = f64::from_bits(self.free_play_pos_bits.load(Ordering::Relaxed));
        if sec.is_finite() && sec >= 0.0 {
            sec
        } else {
            0.0
        }
    }

    /// Returns the active Free-Play trim Start marker in seconds (display atomic).
    pub fn free_play_start_sec(&self) -> f64 {
        let sec = f64::from_bits(self.free_play_start_bits.load(Ordering::Relaxed));
        if sec.is_finite() && sec >= 0.0 {
            sec
        } else {
            0.0
        }
    }

    /// Returns the active Free-Play trim End marker clamped to `duration_sec` (display atomic).
    pub fn free_play_end_sec(&self, duration_sec: f64) -> f64 {
        let raw = f64::from_bits(self.free_play_end_bits.load(Ordering::Relaxed));
        let max_dur = if duration_sec.is_finite() && duration_sec >= 0.0 {
            duration_sec
        } else {
            0.0
        };
        if raw.is_finite() && raw >= 0.0 {
            raw.min(max_dur)
        } else {
            max_dur
        }
    }

    /// Updates the persisted local trim range and dispatches `cmd` to the audio thread.
    pub fn update_free_play_trim(
        &self,
        cmd: FreePlayCommand,
        start_sec: f64,
        explicit_end_sec: Option<f64>,
    ) {
        let persisted = if start_sec <= 0.0 && explicit_end_sec.is_none() {
            None
        } else {
            Some((start_sec.max(0.0), explicit_end_sec))
        };
        self.params.free_play_trim.set_local(persisted);
        self.send_free_play_command(cmd);
    }
}

/// Main `Frameline` VST3/CLAP instrument plugin struct.
pub struct VideoPlayerPlugin {
    shared: Arc<SharedPluginState>,
    sync: SyncController,
    audio_output: AudioOutputEngine,
    audio_rx: Option<rtrb::Consumer<AudioFrame>>,
    free_play_cmd_rx: rtrb::Consumer<FreePlayCommand>,
    sample_rate: SampleRate,
    last_media_loaded_gen: u64,
    last_dispatched_path_gen: u64,
    last_trim_restore_gen: u64,
}

impl Default for VideoPlayerPlugin {
    /// Instant, side-effect-free constructor suitable for fast DAW plugin scanning.
    ///
    /// Does not load FFmpeg DLLs, probe files, or spawn background worker threads.
    fn default() -> Self {
        let (shared, free_play_cmd_rx) = SharedPluginState::new();
        Self {
            shared,
            sync: SyncController::new(SyncConfig::default()),
            audio_output: AudioOutputEngine::new(),
            audio_rx: None,
            free_play_cmd_rx,
            sample_rate: SampleRate::new(48_000).expect("48000 is non-zero"),
            last_media_loaded_gen: 0,
            last_dispatched_path_gen: 0,
            last_trim_restore_gen: 0,
        }
    }
}

impl Plugin for VideoPlayerPlugin {
    const NAME: &'static str = "Frameline";
    const VENDOR: &'static str = "Drop In";
    const URL: &'static str = "";
    const EMAIL: &'static str = "";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: None,
        main_output_channels: NonZeroU32::new(2),
        ..AudioIOLayout::const_default()
    }];

    type Editor = EguiEditor<VideoPlayerApp>;
    type SysExMessage = ();
    type BackgroundTask = PluginBackgroundTask;

    fn task_executor(&mut self) -> TaskExecutor<Self> {
        let shared = Arc::clone(&self.shared);
        Box::new(move |task| match task {
            PluginBackgroundTask::SyncPersistedVideo => {
                shared.sync_persisted_video_if_needed();
            }
        })
    }

    fn params(&self) -> Arc<dyn Params> {
        self.shared.params.clone()
    }

    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Self::Editor> {
        let (width, height) = self.shared.params.editor_size.get();
        let egui_state = EguiEditorState::from_size(LogicalSize { width, height }, 1.0);
        let settings = EguiNiceSettings {
            title: "Frameline".to_string(),
            graphics: build_graphics_config(),
            resize_hint: ResizeHint {
                can_resize: true,
                can_resize_horizontally: true,
                can_resize_vertically: true,
                preserve_aspect_ratio: false,
                aspect_ratio_width: 16,
                aspect_ratio_height: 9,
                size_constraints: nice_plug::editor::SizeConstraints::Logical {
                    min_size: Some(LogicalSize {
                        width: MIN_EDITOR_WIDTH,
                        height: MIN_EDITOR_HEIGHT,
                    }),
                    max_size: None,
                },
            },
            repaint_poll_interval: Duration::from_secs_f64(1.0 / 64.0),
        };
        create_egui_editor(
            egui_state,
            self.shared.repaint_notifier.clone(),
            settings,
            VideoPlayerApp::new(Arc::clone(&self.shared)),
        )
    }

    fn activate(
        &mut self,
        _audio_io_layout: &AudioIOLayout,
        buffer_config: &BufferConfig,
        _context: &mut impl ActivateContext<Self>,
    ) -> bool {
        let Some(rate) = SampleRate::from_f32(buffer_config.sample_rate) else {
            return false;
        };
        self.sample_rate = rate;
        self.shared
            .host_sample_rate
            .store(rate.as_u32(), Ordering::Release);
        self.audio_output.configure(rate);

        self.shared.ensure_media_engine_started();
        if let Some(rx) = self.shared.take_pending_audio_rx() {
            self.audio_rx = Some(rx);
        }
        self.shared
            .send_media_command(MediaCommand::SetHostSampleRate(rate));

        let path_gen = self.shared.params.video_path.restore_gen();
        if path_gen != self.last_dispatched_path_gen {
            self.last_dispatched_path_gen = path_gen;
            self.shared.sync_persisted_video_if_needed();
        }

        true
    }

    fn reset(&mut self) {
        self.audio_output.reset();
    }

    fn deactivate(&mut self) {
        self.audio_output.reset();
        self.shared
            .playback_target
            .publish_action(SyncAction::Paused {
                position: Seconds::ZERO,
                epoch: self.sync.epoch(),
            });
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        _auxiliary_buffers: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        let path_gen = self.shared.params.video_path.restore_gen();
        if path_gen != self.last_dispatched_path_gen {
            self.last_dispatched_path_gen = path_gen;
            context.execute_background(PluginBackgroundTask::SyncPersistedVideo);
        }

        let (loaded_gen, duration) = self.shared.playback_target.media_loaded_state();
        let media_changed = loaded_gen != self.last_media_loaded_gen;
        if media_changed {
            self.last_media_loaded_gen = loaded_gen;
            self.sync.notify_media_loaded(duration);
        }

        let trim_gen = self.shared.params.free_play_trim.restore_gen();
        if trim_gen > 0 && (trim_gen != self.last_trim_restore_gen || media_changed) {
            self.last_trim_restore_gen = trim_gen;
            if let Some((start_sec, end_sec)) = self.shared.params.free_play_trim.get() {
                let action = self
                    .sync
                    .apply_free_play_command(FreePlayCommand::SetTrimRange {
                        start: Seconds::clamped(start_sec),
                        end: end_sec.map(Seconds::clamped),
                    });
                self.shared.playback_target.publish_action(action);
            }
        }

        let cmd_count = self.free_play_cmd_rx.slots();
        for _ in 0..cmd_count {
            if let Ok(cmd) = self.free_play_cmd_rx.pop() {
                let action = self.sync.apply_free_play_command(cmd);
                self.shared.playback_target.publish_action(action);
            }
        }

        let transport = context.transport();
        let snapshot = build_transport_snapshot(transport, self.sample_rate);

        let desired_mode: PlaybackMode = self.shared.params.mode.value().into();
        if desired_mode != self.sync.mode()
            && let Some(mode_action) = self.sync.set_mode(desired_mode, Some(snapshot))
        {
            self.shared.playback_target.publish_action(mode_action);
        }

        self.sync
            .set_free_play_loop(self.shared.params.free_play_loop.value());

        let action = self.sync.update_block(snapshot, buffer.samples() as u32);
        self.shared.playback_target.publish_action(action);

        self.shared
            .free_play_playing_display
            .store(self.sync.is_free_play_playing(), Ordering::Relaxed);
        self.shared.free_play_pos_bits.store(
            self.sync.free_play_position().as_f64().to_bits(),
            Ordering::Relaxed,
        );
        self.shared.free_play_start_bits.store(
            self.sync.free_play_start().as_f64().to_bits(),
            Ordering::Relaxed,
        );
        self.shared.free_play_end_bits.store(
            self.sync
                .free_play_end()
                .map_or(f64::NAN, Seconds::as_f64)
                .to_bits(),
            Ordering::Relaxed,
        );

        let should_play_audio = matches!(
            action,
            SyncAction::ContinuePlaying { .. }
                | SyncAction::Seek {
                    play_after: true,
                    ..
                }
        );
        let active_epoch = match action {
            SyncAction::HoldPreRoll { epoch }
            | SyncAction::Paused { epoch, .. }
            | SyncAction::Seek { epoch, .. }
            | SyncAction::ContinuePlaying { epoch, .. } => epoch,
        };
        let muted = self.shared.params.video_mute.value();

        // Timeline sample index of the first sample in this block, used to lock audio to the
        // DAW/Free-Play position by timestamp instead of by arrival order.
        let playhead_sec = match action {
            SyncAction::ContinuePlaying { target, .. } | SyncAction::Seek { target, .. } => {
                target.as_f64()
            }
            SyncAction::Paused { position, .. } => position.as_f64(),
            SyncAction::HoldPreRoll { .. } => 0.0,
        };
        let playhead_samples = (playhead_sec * self.sample_rate.as_f64()).round() as i64;

        self.audio_output.render_buffer(
            buffer,
            self.audio_rx.as_mut(),
            active_epoch,
            should_play_audio,
            playhead_samples,
            &self.shared.params.video_gain_db,
            muted,
        );

        ProcessStatus::KeepAlive
    }
}

impl ClapPlugin for VideoPlayerPlugin {
    const CLAP_ID: &'static str = "com.drop-in.frameline";
    const CLAP_DESCRIPTION: Option<&'static str> = Some("DAW-synced video player instrument");
    const CLAP_MANUAL_URL: Option<&'static str> = None;
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[
        ClapFeature::Instrument,
        ClapFeature::Utility,
        ClapFeature::Stereo,
    ];
}

impl Vst3Plugin for VideoPlayerPlugin {
    const VST3_CLASS_ID: [u8; 16] = *b"DropInFrameline1";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] =
        &[Vst3SubCategory::Instrument, Vst3SubCategory::Tools];
}

fn build_transport_snapshot(transport: &Transport, sample_rate: SampleRate) -> TransportSnapshot {
    let loop_range = transport.loop_range_seconds().and_then(|(start, end)| {
        let s = Seconds::new(start)?;
        let e = Seconds::new(end)?;
        LoopRange::new(s, e)
    });

    TransportSnapshot {
        playing: transport.playing,
        pos_samples: transport.pos_samples().map(SamplePos::new),
        pos_seconds_fallback: transport.pos_seconds(),
        sample_rate,
        loop_range,
    }
}

/// Exposes [`PlaybackModeParam`] conversion cleanly for parameter testing.
pub fn mode_param_roundtrip(mode: PlaybackMode) -> PlaybackMode {
    PlaybackModeParam::from(mode).into()
}

fn build_graphics_config() -> nice_plug_egui::GraphicsConfig {
    let mut setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    setup.power_preference = egui_wgpu::wgpu::PowerPreference::from_env()
        .unwrap_or(egui_wgpu::wgpu::PowerPreference::LowPower);

    #[cfg(target_os = "windows")]
    if std::env::var_os("WGPU_BACKEND").is_none() && std::env::var_os("WGPU_POWER_PREF").is_none() {
        setup.native_adapter_selector = Some(Arc::new(|adapters, surface| {
            adapters
                .iter()
                .filter(|adapter| surface.is_none_or(|s| adapter.is_surface_supported(s)))
                .min_by_key(|adapter| {
                    let info = adapter.get_info();
                    let is_software = match info.device_type {
                        egui_wgpu::wgpu::DeviceType::IntegratedGpu
                        | egui_wgpu::wgpu::DeviceType::DiscreteGpu => 0_u8,
                        _ => 1_u8,
                    };
                    let backend_rank = match info.backend {
                        egui_wgpu::wgpu::Backend::Dx12 => 0_u8,
                        egui_wgpu::wgpu::Backend::Vulkan => 1_u8,
                        egui_wgpu::wgpu::Backend::Gl => 2_u8,
                        _ => 3_u8,
                    };
                    let device_rank = match info.device_type {
                        egui_wgpu::wgpu::DeviceType::IntegratedGpu => 0_u8,
                        egui_wgpu::wgpu::DeviceType::DiscreteGpu => 1_u8,
                        egui_wgpu::wgpu::DeviceType::VirtualGpu => 2_u8,
                        egui_wgpu::wgpu::DeviceType::Cpu => 3_u8,
                        egui_wgpu::wgpu::DeviceType::Other => 4_u8,
                    };
                    (is_software, backend_rank, device_rank)
                })
                .cloned()
                .ok_or_else(|| "No compatible wgpu adapter found for surface".to_string())
        }));
    }

    setup.device_descriptor = Arc::new(|adapter| {
        let base_limits = if adapter.get_info().backend == egui_wgpu::wgpu::Backend::Gl {
            egui_wgpu::wgpu::Limits::downlevel_webgl2_defaults()
        } else {
            egui_wgpu::wgpu::Limits::default()
        };
        egui_wgpu::wgpu::DeviceDescriptor {
            label: Some("frameline wgpu device"),
            required_limits: egui_wgpu::wgpu::Limits {
                max_texture_dimension_2d: 4096,
                ..base_limits
            },
            memory_hints: egui_wgpu::wgpu::MemoryHints::Manual {
                suballocated_device_memory_block_size: (4 * 1024 * 1024)..(16 * 1024 * 1024),
            },
            ..Default::default()
        }
    });

    let wgpu_options = egui_wgpu::WgpuConfiguration {
        surface: egui_wgpu::SurfaceConfig {
            present_mode: egui_wgpu::wgpu::PresentMode::AutoNoVsync,
            desired_maximum_frame_latency: Some(2),
        },
        wgpu_setup: egui_wgpu::WgpuSetup::CreateNew(setup),
        ..Default::default()
    };

    // Non-zero MSAA ensures `egui-baseview 0.9.0` creates `msaa_texture_view` once
    // instead of reconfiguring the surface swapchain on every single frame.
    let renderer_options = egui_wgpu::RendererOptions {
        msaa_samples: 4,
        ..Default::default()
    };

    nice_plug_egui::GraphicsConfig {
        wgpu_options,
        renderer_options,
        ..Default::default()
    }
}

nice_export_clap!(VideoPlayerPlugin);
nice_export_vst3!(VideoPlayerPlugin);
