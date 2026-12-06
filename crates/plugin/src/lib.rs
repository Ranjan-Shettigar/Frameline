//! `Frameline` VST3 / CLAP / Standalone audio-video synchronization instrument plugin.

pub mod audio;
pub mod drop_target;
pub mod editor;
pub mod gpu_video;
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
use std::time::{Duration, Instant};
use video_player_media::{
    AtomicPlaybackTarget, AudioFrame, FrameReceiver, MediaCommand, MediaEngine, MediaStatus,
    MediaWakeHandle,
};
use video_player_sync::{
    FreePlayCommand, LoopRange, PlaybackMode, SamplePos, SampleRate, Seconds, SyncAction,
    SyncConfig, SyncController, TransportSnapshot,
};

const FREE_PLAY_CMD_CAPACITY: usize = 16;
const FREEWHEEL_WINDOW_SEC: f64 = 0.450;
const FREEWHEEL_MIN_BLOCKS: u32 = 8;
const FREEWHEEL_ENTER_IDLE_RATIO: f64 = 0.15;
const FREEWHEEL_EXIT_IDLE_RATIO: f64 = 0.60;
const FREEWHEEL_INFERRED_WAIT_TIMEOUT: Duration = Duration::from_millis(250);
const FREEWHEEL_EXPLICIT_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Detects faster-than-real-time ("freewheeling") host export calls when a DAW does not
/// switch `ProcessMode` to `Offline`, using only timestamps and contiguous sample tracking.
#[derive(Debug, Default)]
pub struct FreewheelDetector {
    last_process_exit: Option<Instant>,
    expected_next_sample: Option<i64>,
    window_samples: u64,
    window_blocks: u32,
    window_host_idle_sec: f64,
    inferred_offline: bool,
}

impl FreewheelDetector {
    /// Creates a cleared detector in real-time mode (`inferred_offline == false`).
    pub const fn new() -> Self {
        Self {
            last_process_exit: None,
            expected_next_sample: None,
            window_samples: 0,
            window_blocks: 0,
            window_host_idle_sec: 0.0,
            inferred_offline: false,
        }
    }

    /// Resets pacing history and clears `inferred_offline`.
    pub fn reset(&mut self) {
        self.last_process_exit = None;
        self.expected_next_sample = None;
        self.window_samples = 0;
        self.window_blocks = 0;
        self.window_host_idle_sec = 0.0;
        self.inferred_offline = false;
    }

    /// Returns whether faster-than-real-time freewheeling is currently inferred.
    #[inline]
    pub const fn is_inferred_offline(&self) -> bool {
        self.inferred_offline
    }

    /// Records the entry of a `process()` block and returns the updated `inferred_offline` state.
    pub fn on_block_start(
        &mut self,
        now: Instant,
        should_play_audio: bool,
        playhead_samples: i64,
        block_frames: usize,
        sample_rate: SampleRate,
    ) -> bool {
        if !should_play_audio || block_frames == 0 {
            self.reset();
            return false;
        }

        let contiguous = self
            .expected_next_sample
            .is_some_and(|exp| (playhead_samples - exp).abs() <= 4);
        if contiguous {
            if let Some(prev_exit) = self.last_process_exit {
                self.window_host_idle_sec += now.saturating_duration_since(prev_exit).as_secs_f64();
            }
        } else {
            self.window_samples = 0;
            self.window_blocks = 0;
            self.window_host_idle_sec = 0.0;
        }

        self.window_samples = self.window_samples.saturating_add(block_frames as u64);
        self.window_blocks = self.window_blocks.saturating_add(1);
        self.expected_next_sample = Some(playhead_samples.saturating_add(block_frames as i64));

        let window_audio_sec = self.window_samples as f64 / sample_rate.as_f64();
        if self.window_blocks >= FREEWHEEL_MIN_BLOCKS && window_audio_sec >= FREEWHEEL_WINDOW_SEC {
            if !self.inferred_offline
                && self.window_host_idle_sec < window_audio_sec * FREEWHEEL_ENTER_IDLE_RATIO
            {
                self.inferred_offline = true;
            } else if self.inferred_offline
                && self.window_host_idle_sec >= window_audio_sec * FREEWHEEL_EXIT_IDLE_RATIO
            {
                self.inferred_offline = false;
            }
            self.window_samples = 0;
            self.window_blocks = 0;
            self.window_host_idle_sec = 0.0;
        }

        self.inferred_offline
    }

    /// Records the exit timestamp of a `process()` block so only host idle time is measured.
    #[inline]
    pub fn on_block_end(&mut self, now: Instant) {
        self.last_process_exit = Some(now);
    }
}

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
        match MediaEngine::spawn(
            rate,
            Arc::clone(&self.playback_target),
            Some(Arc::new(move || notifier.request_repaint())),
        ) {
            Ok((engine, audio_rx, frame_rx)) => {
                *self.pending_audio_rx.lock() = Some(audio_rx);
                *self.pending_frame_rx.lock() = Some(frame_rx);
                *engine_guard = Some(engine);
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to start media worker thread");
            }
        }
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

    /// Returns the monotonic status generation without cloning `MediaStatus`.
    pub fn media_status_gen(&self) -> u64 {
        self.media_engine
            .lock()
            .as_ref()
            .map_or(0, MediaEngine::status_gen)
    }

    /// Takes the initial [`FrameReceiver`] once for the editor UI.
    pub fn take_pending_frame_rx(&self) -> Option<FrameReceiver> {
        self.pending_frame_rx.lock().take()
    }

    /// Returns the `FrameReceiver` when the editor closes so reopening restores frames immediately.
    pub fn return_frame_rx(&self, rx: FrameReceiver) {
        *self.pending_frame_rx.lock() = Some(rx);
    }

    fn take_pending_audio_rx(&self) -> Option<rtrb::Consumer<AudioFrame>> {
        self.pending_audio_rx.lock().take()
    }

    /// Returns a non-blocking wake handle for the media worker thread if started.
    pub fn media_wake_handle(&self) -> Option<MediaWakeHandle> {
        self.media_engine
            .lock()
            .as_ref()
            .map(MediaEngine::wake_handle)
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
    explicit_offline_mode: bool,
    effective_offline_mode: bool,
    freewheel: FreewheelDetector,
    media_wake: Option<MediaWakeHandle>,
    last_media_loaded_gen: u64,
    last_dispatched_path_gen: u64,
    last_trim_restore_gen: u64,
}

impl VideoPlayerPlugin {
    fn apply_effective_offline_mode(&mut self, next_offline: bool) {
        if next_offline == self.effective_offline_mode {
            return;
        }
        let was_offline = self.effective_offline_mode;
        self.effective_offline_mode = next_offline;
        self.audio_output.set_offline_mode(next_offline);
        self.shared.playback_target.set_offline_mode(next_offline);
        if next_offline {
            if let Some(wake) = &self.media_wake {
                wake.wake();
            }
        } else if was_offline {
            self.sync.invalidate_seek_state();
        }
    }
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
            explicit_offline_mode: false,
            effective_offline_mode: false,
            freewheel: FreewheelDetector::new(),
            media_wake: None,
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
            repaint_poll_interval: Duration::from_millis(8),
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
        let was_explicit_offline = self.explicit_offline_mode;
        let is_explicit_offline = matches!(buffer_config.process_mode, ProcessMode::Offline);
        let rate_changed = self.sample_rate != rate;

        self.freewheel.reset();
        self.explicit_offline_mode = is_explicit_offline;
        self.effective_offline_mode = is_explicit_offline;
        self.audio_output.set_offline_mode(is_explicit_offline);
        self.shared
            .playback_target
            .set_offline_mode(is_explicit_offline);

        self.sample_rate = rate;
        self.shared
            .host_sample_rate
            .store(rate.as_u32(), Ordering::Release);
        self.audio_output.configure(rate);

        self.shared.ensure_media_engine_started();
        self.media_wake = self.shared.media_wake_handle();
        if !is_explicit_offline {
            prewarm_shared_wgpu_async();
        }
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

        if was_explicit_offline != is_explicit_offline || rate_changed {
            self.sync.invalidate_seek_state();
        }
        if is_explicit_offline && let Some(wake) = &self.media_wake {
            wake.wake();
        }

        true
    }

    fn reset(&mut self) {
        self.audio_output.reset();
        self.freewheel.reset();
        self.apply_effective_offline_mode(self.explicit_offline_mode);
    }

    fn deactivate(&mut self) {
        self.audio_output.reset();
        self.freewheel.reset();
        self.apply_effective_offline_mode(self.explicit_offline_mode);
        let preserved_pos = Seconds::clamped(self.shared.playback_target.playhead_seconds());
        self.shared
            .playback_target
            .publish_action(SyncAction::Paused {
                position: preserved_pos,
                epoch: self.sync.epoch(),
            });
    }

    fn process(
        &mut self,
        buffer: &mut Buffer,
        _auxiliary_buffers: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        let block_start_now = Instant::now();

        let path_gen = self.shared.params.video_path.restore_gen();
        if path_gen != self.last_dispatched_path_gen {
            self.last_dispatched_path_gen = path_gen;
            if self.explicit_offline_mode {
                self.shared.sync_persisted_video_if_needed();
            } else {
                context.execute_background(PluginBackgroundTask::SyncPersistedVideo);
            }
        }

        if self.explicit_offline_mode {
            let wake_ref = self.media_wake.as_ref();
            self.shared.playback_target.wait_for_offline_load(
                || {
                    if let Some(w) = wake_ref {
                        w.wake();
                    }
                },
                Duration::from_secs(10),
            );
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
            let (start, end) = match self.shared.params.free_play_trim.get() {
                Some((start_sec, end_sec)) => {
                    (Seconds::clamped(start_sec), end_sec.map(Seconds::clamped))
                }
                None => (Seconds::ZERO, None),
            };
            let action = self
                .sync
                .apply_free_play_command(FreePlayCommand::SetTrimRange { start, end });
            if self.sync.mode() == PlaybackMode::FreePlay {
                self.shared.playback_target.publish_action(action);
            }
        }

        let cmd_count = self.free_play_cmd_rx.slots();
        for _ in 0..cmd_count {
            if let Ok(cmd) = self.free_play_cmd_rx.pop() {
                let action = self.sync.apply_free_play_command(cmd);
                if self.sync.mode() == PlaybackMode::FreePlay {
                    self.shared.playback_target.publish_action(action);
                }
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

        if !self.explicit_offline_mode {
            let inferred = self.freewheel.on_block_start(
                block_start_now,
                should_play_audio,
                playhead_samples,
                buffer.samples(),
                self.sample_rate,
            );
            self.apply_effective_offline_mode(inferred);
        }

        if self.effective_offline_mode
            && should_play_audio
            && let Some(rx) = self.audio_rx.as_mut()
        {
            let wake_ref = self.media_wake.as_ref();
            let wait_timeout = if self.explicit_offline_mode {
                FREEWHEEL_EXPLICIT_WAIT_TIMEOUT
            } else {
                FREEWHEEL_INFERRED_WAIT_TIMEOUT
            };
            self.shared.playback_target.wait_for_offline_audio(
                rx,
                active_epoch,
                playhead_samples,
                buffer.samples(),
                self.audio_output.sync_tolerance_samples(),
                || {
                    if let Some(w) = wake_ref {
                        w.wake();
                    }
                },
                wait_timeout,
            );
        }

        self.audio_output.render_buffer(
            buffer,
            self.audio_rx.as_mut(),
            active_epoch,
            should_play_audio,
            playhead_samples,
            &self.shared.params.video_gain_db,
            muted,
        );

        if !self.explicit_offline_mode {
            self.freewheel.on_block_end(Instant::now());
        }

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

struct CachedWgpuContext {
    instance: egui_wgpu::wgpu::Instance,
    adapter: egui_wgpu::wgpu::Adapter,
    device: egui_wgpu::wgpu::Device,
    queue: egui_wgpu::wgpu::Queue,
}

static SHARED_WGPU: Mutex<Option<CachedWgpuContext>> = Mutex::new(None);
static WGPU_INIT_LOCK: Mutex<()> = Mutex::new(());
static WGPU_PREWARM_STARTED: AtomicBool = AtomicBool::new(false);
static WGPU_DEVICE_LOST: AtomicBool = AtomicBool::new(false);

fn should_use_cached_wgpu() -> bool {
    // OpenGL/WGL contexts are thread-local; fall back to CreateNew only if GL is explicitly forced.
    !std::env::var("WGPU_BACKEND")
        .ok()
        .is_some_and(|b| b.eq_ignore_ascii_case("gl"))
}

fn prewarm_shared_wgpu_async() {
    if !should_use_cached_wgpu() {
        return;
    }
    if WGPU_PREWARM_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("frameline-wgpu-prewarm".to_string())
        .spawn(|| {
            let _ = get_or_init_shared_wgpu();
        });
}

fn block_on_future<F: std::future::Future>(fut: F) -> F::Output {
    use std::pin::pin;
    use std::task::{Context, Poll, Wake, Waker};

    struct ThreadWaker(std::thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut fut = pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => std::thread::park(),
        }
    }
}

fn get_or_init_shared_wgpu() -> Option<egui_wgpu::WgpuSetupExisting> {
    if !should_use_cached_wgpu() {
        return None;
    }

    if !WGPU_DEVICE_LOST.load(Ordering::Acquire) {
        let guard = SHARED_WGPU.lock();
        if let Some(ctx) = guard.as_ref() {
            return Some(egui_wgpu::WgpuSetupExisting {
                instance: ctx.instance.clone(),
                adapter: ctx.adapter.clone(),
                device: ctx.device.clone(),
                queue: ctx.queue.clone(),
            });
        }
    }

    let _init_guard = WGPU_INIT_LOCK.lock();
    // Take and drop any invalidated context outside `SHARED_WGPU` so its `DeviceLostReason::Destroyed`
    // callback can never contend on `SHARED_WGPU`.
    let stale_ctx = if WGPU_DEVICE_LOST.swap(false, Ordering::AcqRel) {
        SHARED_WGPU.lock().take()
    } else {
        None
    };
    drop(stale_ctx);

    {
        let guard = SHARED_WGPU.lock();
        if let Some(ctx) = guard.as_ref() {
            return Some(egui_wgpu::WgpuSetupExisting {
                instance: ctx.instance.clone(),
                adapter: ctx.adapter.clone(),
                device: ctx.device.clone(),
                queue: ctx.queue.clone(),
            });
        }
    }

    let wgpu_backends = shared_wgpu_backends();

    let mut desc = egui_wgpu::wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu_backends;
    let instance = egui_wgpu::wgpu::Instance::new(desc);

    let power_preference = egui_wgpu::wgpu::PowerPreference::from_env()
        .unwrap_or(egui_wgpu::wgpu::PowerPreference::LowPower);

    let adapter = block_on_future(instance.request_adapter(
        &egui_wgpu::wgpu::RequestAdapterOptions {
            power_preference,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        },
    ))
    .ok()?;

    let base_limits = if adapter.get_info().backend == egui_wgpu::wgpu::Backend::Gl {
        egui_wgpu::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        egui_wgpu::wgpu::Limits::default()
    };
    let required_features = if adapter
        .features()
        .contains(egui_wgpu::wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
    {
        egui_wgpu::wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
    } else {
        egui_wgpu::wgpu::Features::empty()
    };
    let max_texture_dimension_2d = adapter
        .limits()
        .max_texture_dimension_2d
        .clamp(base_limits.max_texture_dimension_2d, 16_384);

    let (device, queue) =
        block_on_future(adapter.request_device(&egui_wgpu::wgpu::DeviceDescriptor {
            label: Some("frameline shared wgpu device"),
            required_features,
            required_limits: egui_wgpu::wgpu::Limits {
                max_texture_dimension_2d,
                ..base_limits
            },
            memory_hints: egui_wgpu::wgpu::MemoryHints::Manual {
                suballocated_device_memory_block_size: (4 * 1024 * 1024)..(16 * 1024 * 1024),
            },
            ..Default::default()
        }))
        .ok()?;

    device.on_uncaptured_error(Arc::new(|err| {
        tracing::error!(error = %err, "wgpu uncaptured error on shared device");
    }));
    device.set_device_lost_callback(|reason, message| {
        if !matches!(reason, egui_wgpu::wgpu::DeviceLostReason::Destroyed) {
            tracing::error!(?reason, %message, "shared wgpu device lost; scheduling rebuild");
            WGPU_DEVICE_LOST.store(true, Ordering::Release);
            WGPU_PREWARM_STARTED.store(false, Ordering::Release);
        }
    });

    let mut guard = SHARED_WGPU.lock();
    let ctx = guard.get_or_insert(CachedWgpuContext {
        instance,
        adapter,
        device,
        queue,
    });
    Some(egui_wgpu::WgpuSetupExisting {
        instance: ctx.instance.clone(),
        adapter: ctx.adapter.clone(),
        device: ctx.device.clone(),
        queue: ctx.queue.clone(),
    })
}

fn shared_wgpu_backends() -> egui_wgpu::wgpu::Backends {
    egui_wgpu::wgpu::Backends::from_env().unwrap_or({
        #[cfg(target_os = "windows")]
        {
            // Use DX12 exclusively for the cached Windows device. In wgpu-core, combining
            // `DX12 | VULKAN` probes Vulkan first, which can trigger an unhandled 0xc0000005
            // access violation inside switchable-graphics Vulkan ICDs (e.g., `igvk64.dll`)
            // during `request_device`, and avoids slow WGL dummy-window probing on OpenGL.
            egui_wgpu::wgpu::Backends::DX12
        }
        #[cfg(not(target_os = "windows"))]
        {
            egui_wgpu::wgpu::Backends::PRIMARY
        }
    })
}

fn fallback_create_new_backends() -> egui_wgpu::wgpu::Backends {
    egui_wgpu::wgpu::Backends::from_env().unwrap_or({
        #[cfg(target_os = "windows")]
        {
            // Keep Vulkan disabled in automatic Windows fallback as well; fall back to
            // DX12 | GL only when the cached DX12 setup is unavailable or GL is forced.
            egui_wgpu::wgpu::Backends::DX12 | egui_wgpu::wgpu::Backends::GL
        }
        #[cfg(not(target_os = "windows"))]
        {
            egui_wgpu::wgpu::Backends::PRIMARY
        }
    })
}

fn build_graphics_config() -> nice_plug_egui::GraphicsConfig {
    let wgpu_setup = if let Some(existing) = get_or_init_shared_wgpu() {
        egui_wgpu::WgpuSetup::Existing(existing)
    } else {
        let mut setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
        setup.instance_descriptor.backends = fallback_create_new_backends();
        setup.power_preference = egui_wgpu::wgpu::PowerPreference::from_env()
            .unwrap_or(egui_wgpu::wgpu::PowerPreference::LowPower);
        egui_wgpu::WgpuSetup::CreateNew(setup)
    };

    let wgpu_options = egui_wgpu::WgpuConfiguration {
        surface: egui_wgpu::SurfaceConfig {
            present_mode: egui_wgpu::wgpu::PresentMode::Mailbox,
            desired_maximum_frame_latency: Some(1),
        },
        wgpu_setup,
        ..Default::default()
    };

    // egui already applies anti-aliasing via feathered tessellation; msaa_samples: 1 avoids
    // reallocating a 4x MSAA render target on every live resize step.
    let renderer_options = egui_wgpu::RendererOptions {
        msaa_samples: 1,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_state_preserves_frame_rx_across_reopen_and_tracks_status_gen() {
        let (shared, _cmd_rx) = SharedPluginState::new();
        assert_eq!(shared.media_status_gen(), 0);
        shared.ensure_media_engine_started();
        let rx = shared
            .take_pending_frame_rx()
            .expect("initial FrameReceiver available");
        assert!(shared.take_pending_frame_rx().is_none());
        shared.return_frame_rx(rx);
        assert!(
            shared.take_pending_frame_rx().is_some(),
            "returned FrameReceiver must be restored for reopened editor"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_default_wgpu_backends_exclude_vulkan() {
        if std::env::var_os("WGPU_BACKEND").is_none() {
            let shared = shared_wgpu_backends();
            assert_eq!(shared, egui_wgpu::wgpu::Backends::DX12);
            let fallback = fallback_create_new_backends();
            assert!(!fallback.contains(egui_wgpu::wgpu::Backends::VULKAN));
            assert!(fallback.contains(egui_wgpu::wgpu::Backends::DX12));
            assert!(fallback.contains(egui_wgpu::wgpu::Backends::GL));
        }
    }

    #[test]
    fn freewheel_detector_distinguishes_realtime_pacing_from_back_to_back_exports() {
        let rate = SampleRate::new(44_100).unwrap();
        let mut detector = FreewheelDetector::new();
        let t0 = Instant::now();
        let block = 512_usize;
        let block_dt = Duration::from_secs_f64(block as f64 / rate.as_f64());

        // 1. Real-time 1x pacing (~11.6 ms host idle per 512-sample block) never triggers offline mode.
        let mut pos = 0_i64;
        let mut now = t0;
        for _ in 0..32 {
            assert!(!detector.on_block_start(now, true, pos, block, rate));
            now += Duration::from_micros(200);
            detector.on_block_end(now);
            now += block_dt;
            pos += block as i64;
        }

        // 2. Short ~210 ms anticipative lookahead burst followed by 1x pacing must NOT trigger.
        detector.reset();
        pos = 0;
        now = t0;
        for _ in 0..18 {
            assert!(
                !detector.on_block_start(now, true, pos, block, rate),
                "short anticipative burst should not trip inferred offline mode"
            );
            now += Duration::from_micros(200);
            detector.on_block_end(now);
            now += Duration::from_micros(50);
            pos += block as i64;
        }
        for _ in 0..24 {
            assert!(!detector.on_block_start(now, true, pos, block, rate));
            now += Duration::from_micros(200);
            detector.on_block_end(now);
            now += block_dt;
            pos += block as i64;
        }
        assert!(!detector.is_inferred_offline());

        // 3. Sustained back-to-back freewheeling (<0.2 ms host idle per block) engages once
        //    the >=450 ms window elapses and stays engaged even when `process()` blocks for 10 ms.
        detector.reset();
        pos = 0;
        now = t0;
        let mut engaged_at_sample = None;
        for _ in 0..64 {
            let inf = detector.on_block_start(now, true, pos, block, rate);
            if inf && engaged_at_sample.is_none() {
                engaged_at_sample = Some(pos);
            }
            now += Duration::from_millis(10);
            detector.on_block_end(now);
            now += Duration::from_micros(50);
            pos += block as i64;
        }
        let engaged =
            engaged_at_sample.expect("freewheel detector should trigger during fast export");
        assert!(
            engaged <= 25_000,
            "expected freewheel detection within ~500 ms (<25000 samples), got {engaged}"
        );
        assert!(detector.is_inferred_offline());

        // 4. Returning to 1x real-time pacing cleanly exits inferred offline mode.
        for _ in 0..80 {
            now += Duration::from_micros(200);
            detector.on_block_end(now);
            now += block_dt;
            let _ = detector.on_block_start(now, true, pos, block, rate);
            pos += block as i64;
        }
        assert!(
            !detector.is_inferred_offline(),
            "expected detector to exit inferred offline mode on return to 1x pacing"
        );

        // 5. Stopping transport resets inferred offline immediately.
        detector.inferred_offline = true;
        assert!(!detector.on_block_start(now, false, pos, block, rate));
        assert!(!detector.is_inferred_offline());
    }
}
