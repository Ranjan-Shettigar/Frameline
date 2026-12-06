//! Single-threaded background media worker driving [`MediaDecoder`], audio `rtrb`, and video frames.

use crate::decoder::{
    DecodedAudioChunk, DecodedVideoBuffer, MediaDecoder, MediaMetadata, recycle_buffer,
};
use crate::error::MediaError;
use crate::frame_pool::{
    DEFAULT_MAX_GPU_TEXTURE_DIM, FramePublisher, FrameReceiver, create_frame_channel,
};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use parking_lot::RwLock;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use video_player_sync::{SampleRate, Seconds, SyncAction, TimelineEpoch};

const AUDIO_RING_CAPACITY_FRAMES: usize = 32_768;
const TARGET_AUDIO_BUFFER_FRAMES: usize = 12_000; // ~250 ms at 48 kHz; PTS-matched so zero lag
const MAX_QUEUED_VIDEO_FRAMES: usize = 8;
const VIDEO_PRESENT_AHEAD_SEC: f64 = 0.012;
const PLAYHEAD_MAX_EXTRAPOLATION_SEC: f64 = 0.080;
const VIDEO_RECOVERY_LAG_SEC: f64 = 0.750;
const VIDEO_RECOVERY_COOLDOWN: Duration = Duration::from_millis(500);
const COMMAND_CHANNEL_CAPACITY: usize = 32;

/// Interleaved stereo sample pair tagged with its [`TimelineEpoch`].
#[derive(Debug, Clone, Copy, Default)]
pub struct AudioFrame {
    /// Left channel sample.
    pub l: f32,
    /// Right channel sample.
    pub r: f32,
    /// Epoch active when this audio frame was produced.
    pub epoch: u64,
    /// Exact timeline sample index (at the host sample rate) of this stereo frame.
    pub pts_samples: i64,
}

/// Snapshot of [`AtomicPlaybackTarget`] read atomically by the media worker.
#[derive(Debug, Clone, Copy)]
pub struct PlaybackTargetSnapshot {
    /// Active timeline epoch.
    pub epoch: TimelineEpoch,
    /// Monotonic counter incremented on every [`SyncAction::Seek`].
    pub seek_generation: u64,
    /// Target timestamp for the latest seek in seconds.
    pub seek_target_sec: f64,
    /// Current playhead position in seconds.
    pub playhead_sec: f64,
    /// Whether playback is currently active.
    pub playing: bool,
    /// Whether the DAW is currently in negative pre-roll.
    pub preroll: bool,
    /// Whether playback should resume immediately after landing a seek.
    pub play_after_seek: bool,
}

/// Lock-free atomic bridge from the RT audio thread / UI to the media worker thread.
#[derive(Debug)]
pub struct AtomicPlaybackTarget {
    clock_origin: Instant,
    epoch: AtomicU64,
    seek_generation: AtomicU64,
    seek_target_bits: AtomicU64,
    playhead_seq: AtomicU64,
    playhead_bits: AtomicU64,
    playhead_anchor_us: AtomicU64,
    media_duration_bits: AtomicU64,
    media_loaded_gen: AtomicU64,
    playing: AtomicBool,
    preroll: AtomicBool,
    play_after_seek: AtomicBool,
}

impl AtomicPlaybackTarget {
    /// Creates an initialized target paused at `0.0` s on [`TimelineEpoch::INITIAL`].
    pub fn new() -> Self {
        Self {
            clock_origin: Instant::now(),
            epoch: AtomicU64::new(TimelineEpoch::INITIAL.as_u64()),
            seek_generation: AtomicU64::new(0),
            seek_target_bits: AtomicU64::new(0.0_f64.to_bits()),
            playhead_seq: AtomicU64::new(0),
            playhead_bits: AtomicU64::new(0.0_f64.to_bits()),
            playhead_anchor_us: AtomicU64::new(0),
            media_duration_bits: AtomicU64::new(f64::NAN.to_bits()),
            media_loaded_gen: AtomicU64::new(0),
            playing: AtomicBool::new(false),
            preroll: AtomicBool::new(false),
            play_after_seek: AtomicBool::new(false),
        }
    }

    #[inline]
    fn write_playhead_atomic(&self, sec: f64) {
        let now_us = Instant::now()
            .saturating_duration_since(self.clock_origin)
            .as_micros() as u64;
        // Wait-free single-writer seqlock (zero allocs, zero locks).
        self.playhead_seq.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.playhead_bits.store(sec.to_bits(), Ordering::Relaxed);
        self.playhead_anchor_us.store(now_us, Ordering::Relaxed);
        self.playhead_seq.fetch_add(1, Ordering::Release);
    }

    /// Publishes a [`SyncAction`] from the RT audio thread without blocking or allocating.
    pub fn publish_action(&self, action: SyncAction) {
        match action {
            SyncAction::HoldPreRoll { epoch } => {
                self.epoch.store(epoch.as_u64(), Ordering::Release);
                self.playing.store(false, Ordering::Release);
                self.preroll.store(true, Ordering::Release);
            }
            SyncAction::Paused { position, epoch } => {
                self.playing.store(false, Ordering::Release);
                self.preroll.store(false, Ordering::Release);
                self.epoch.store(epoch.as_u64(), Ordering::Release);
                self.write_playhead_atomic(position.as_f64());
            }
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                self.seek_target_bits
                    .store(target.as_f64().to_bits(), Ordering::Relaxed);
                self.play_after_seek.store(play_after, Ordering::Relaxed);
                self.write_playhead_atomic(target.as_f64());
                self.epoch.store(epoch.as_u64(), Ordering::Release);
                self.preroll.store(false, Ordering::Release);
                self.playing.store(play_after, Ordering::Release);
                self.seek_generation.fetch_add(1, Ordering::AcqRel);
            }
            SyncAction::ContinuePlaying { target, epoch, .. } => {
                self.epoch.store(epoch.as_u64(), Ordering::Release);
                self.write_playhead_atomic(target.as_f64());
                self.preroll.store(false, Ordering::Release);
                self.playing.store(true, Ordering::Release);
            }
        }
    }

    /// Reads a consistent atomic snapshot on the media worker thread.
    pub fn snapshot(&self) -> PlaybackTargetSnapshot {
        let seek_generation = self.seek_generation.load(Ordering::Acquire);
        let epoch_raw = self.epoch.load(Ordering::Acquire);
        let epoch = TimelineEpoch::from_raw(epoch_raw).unwrap_or(TimelineEpoch::INITIAL);
        let seek_target_sec = f64::from_bits(self.seek_target_bits.load(Ordering::Relaxed));
        let playhead_sec = f64::from_bits(self.playhead_bits.load(Ordering::Relaxed));
        let playing = self.playing.load(Ordering::Acquire);
        let preroll = self.preroll.load(Ordering::Acquire);
        let play_after_seek = self.play_after_seek.load(Ordering::Relaxed);

        PlaybackTargetSnapshot {
            epoch,
            seek_generation,
            seek_target_sec: sanitize_nonneg_sec(seek_target_sec),
            playhead_sec: sanitize_nonneg_sec(playhead_sec),
            playing,
            preroll,
            play_after_seek,
        }
    }

    /// Returns the active [`TimelineEpoch`] without touching other fields (RT-safe).
    #[inline]
    pub fn active_epoch(&self) -> TimelineEpoch {
        TimelineEpoch::from_raw(self.epoch.load(Ordering::Acquire))
            .unwrap_or(TimelineEpoch::INITIAL)
    }

    /// Returns the monotonic seek generation counter (RT-safe).
    #[inline]
    pub fn seek_generation(&self) -> u64 {
        self.seek_generation.load(Ordering::Acquire)
    }

    /// Returns the current playhead in seconds for UI display.
    #[inline]
    pub fn playhead_seconds(&self) -> f64 {
        sanitize_nonneg_sec(f64::from_bits(self.playhead_bits.load(Ordering::Relaxed)))
    }

    /// Returns a smoothly interpolated playhead timestamp in seconds for 60-120 Hz video & UI pacing.
    #[inline]
    pub fn live_playhead_seconds(&self) -> f64 {
        let playing = self.playing.load(Ordering::Acquire);
        let preroll = self.preroll.load(Ordering::Acquire);
        for _ in 0..4 {
            let s1 = self.playhead_seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let base =
                sanitize_nonneg_sec(f64::from_bits(self.playhead_bits.load(Ordering::Relaxed)));
            let anchor_us = self.playhead_anchor_us.load(Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Acquire);
            let s2 = self.playhead_seq.load(Ordering::Relaxed);
            if s1 == s2 {
                if !playing || preroll {
                    return base;
                }
                let now_us = Instant::now()
                    .saturating_duration_since(self.clock_origin)
                    .as_micros() as u64;
                let elapsed = (now_us.saturating_sub(anchor_us) as f64 * 1e-6)
                    .clamp(0.0, PLAYHEAD_MAX_EXTRAPOLATION_SEC);
                return base + elapsed;
            }
        }
        self.playhead_seconds()
    }

    /// Returns `true` if the playback target is currently rolling.
    #[inline]
    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    /// Publishes newly loaded (or unloaded) media duration and increments `media_loaded_gen`.
    pub fn publish_media_loaded(&self, duration: Option<Seconds>) {
        let bits = duration.map_or(f64::NAN, Seconds::as_f64).to_bits();
        self.media_duration_bits.store(bits, Ordering::Release);
        self.media_loaded_gen.fetch_add(1, Ordering::AcqRel);
    }

    /// Reads the latest `(generation, duration)` published by the media worker (RT-safe).
    #[inline]
    pub fn media_loaded_state(&self) -> (u64, Option<Seconds>) {
        let loaded_gen = self.media_loaded_gen.load(Ordering::Acquire);
        let dur_sec = f64::from_bits(self.media_duration_bits.load(Ordering::Acquire));
        (loaded_gen, Seconds::new(dur_sec))
    }
}

impl Default for AtomicPlaybackTarget {
    fn default() -> Self {
        Self::new()
    }
}

/// Non-RT status published by the media worker for the UI.
#[derive(Debug, Clone)]
pub enum MediaStatus {
    /// No media file loaded.
    Empty,
    /// Media file is currently being opened/probed on the worker thread.
    Loading {
        /// File path being loaded.
        path: PathBuf,
    },
    /// Media file is loaded and ready for playback/scrubbing.
    Ready {
        /// Extracted stream metadata.
        metadata: MediaMetadata,
    },
    /// Opening or decoding the file failed with a recoverable error.
    Error {
        /// Optional failing file path.
        path: Option<PathBuf>,
        /// Human-readable error message.
        message: String,
    },
}

/// Non-RT commands dispatched to the media worker.
#[derive(Debug, Clone)]
pub enum MediaCommand {
    /// Open and decode the media file at `PathBuf`.
    LoadFile(PathBuf),
    /// Unload any active media file and clear the frame buffer.
    Unload,
    /// Reconfigure target resampler sample rate.
    SetHostSampleRate(SampleRate),
    /// Update viewport scaling bounds for fallback `swscale` RGBA frames.
    SetViewportHint {
        /// Target viewport width in physical pixels.
        width: u32,
        /// Target viewport height in physical pixels.
        height: u32,
    },
    /// Update GPU `max_texture_dimension_2d` limit before `swscale` fallback triggers.
    SetMaxGpuTextureDim(u32),
    /// Gracefully shut down the worker thread.
    Shutdown,
}

/// Callback invoked whenever a new video frame or status update should repaint the UI.
pub type RepaintCallback = Arc<dyn Fn() + Send + Sync>;

/// Handle to the background media worker thread and shared status.
pub struct MediaEngine {
    cmd_tx: Sender<MediaCommand>,
    status: Arc<RwLock<MediaStatus>>,
    status_gen: Arc<AtomicU64>,
    playback_target: Arc<AtomicPlaybackTarget>,
    stop_flag: Arc<AtomicBool>,
    worker_thread: Option<JoinHandle<()>>,
}

impl MediaEngine {
    /// Spawns the media worker thread and returns `(MediaEngine, audio_rx, frame_rx)`.
    ///
    /// # Panics
    ///
    /// Panics only if the operating system fails to spawn the worker thread.
    pub fn spawn(
        host_sample_rate: SampleRate,
        playback_target: Arc<AtomicPlaybackTarget>,
        repaint_cb: Option<RepaintCallback>,
    ) -> (Self, rtrb::Consumer<AudioFrame>, FrameReceiver) {
        let (audio_tx, audio_rx) = rtrb::RingBuffer::<AudioFrame>::new(AUDIO_RING_CAPACITY_FRAMES);
        let (frame_pub, frame_rx) = create_frame_channel();
        let (cmd_tx, cmd_rx) = bounded(COMMAND_CHANNEL_CAPACITY);
        let status = Arc::new(RwLock::new(MediaStatus::Empty));
        let status_gen = Arc::new(AtomicU64::new(0));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let worker_ctx = WorkerContext {
            cmd_rx,
            audio_tx,
            frame_pub,
            status: Arc::clone(&status),
            status_gen: Arc::clone(&status_gen),
            playback_target: Arc::clone(&playback_target),
            stop_flag: Arc::clone(&stop_flag),
            repaint_cb,
            host_sample_rate,
            viewport_hint: (800, 500),
            max_gpu_texture_dim: DEFAULT_MAX_GPU_TEXTURE_DIM,
        };

        let handle = thread::Builder::new()
            .name("video-player-media-worker".to_string())
            .spawn(move || worker_ctx.run())
            .expect("failed to spawn media worker thread");

        let engine = Self {
            cmd_tx,
            status,
            status_gen,
            playback_target,
            stop_flag,
            worker_thread: Some(handle),
        };

        (engine, audio_rx, frame_rx)
    }

    /// Sends a command to the media worker without blocking on coalesced viewport hints.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::WorkerDisconnected`] if the worker thread has stopped.
    pub fn send_command(&self, cmd: MediaCommand) -> Result<(), MediaError> {
        match self.cmd_tx.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(MediaCommand::SetViewportHint { .. })) => Ok(()),
            Err(TrySendError::Full(cmd)) => self
                .cmd_tx
                .send(cmd)
                .map_err(|_| MediaError::WorkerDisconnected),
            Err(TrySendError::Disconnected(_)) => Err(MediaError::WorkerDisconnected),
        }
    }

    /// Returns a cloned snapshot of the current [`MediaStatus`] (non-RT only).
    pub fn status(&self) -> MediaStatus {
        self.status.read().clone()
    }

    /// Returns the monotonic status generation counter so UI can avoid cloning `MediaStatus` every frame.
    #[inline]
    pub fn status_gen(&self) -> u64 {
        self.status_gen.load(Ordering::Acquire)
    }

    /// Returns a reference to the shared [`AtomicPlaybackTarget`].
    pub fn playback_target(&self) -> &Arc<AtomicPlaybackTarget> {
        &self.playback_target
    }
}

impl Drop for MediaEngine {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(MediaCommand::Shutdown);
        if let Some(handle) = self.worker_thread.take() {
            let _ = handle.join();
        }
    }
}

struct WorkerState {
    decoder: Option<MediaDecoder>,
    video_queue: VecDeque<DecodedVideoBuffer>,
    video_recycle: Vec<Vec<u8>>,
    audio_staging: VecDeque<AudioFrame>,
    batch_video: Vec<DecodedVideoBuffer>,
    batch_audio: Vec<DecodedAudioChunk>,
    last_seek_gen: u64,
    last_preroll: bool,
    last_recovery_seek_at: Option<Instant>,
}

impl WorkerState {
    fn new(initial_seek_gen: u64) -> Self {
        Self {
            decoder: None,
            video_queue: VecDeque::with_capacity(MAX_QUEUED_VIDEO_FRAMES),
            video_recycle: Vec::with_capacity(MAX_QUEUED_VIDEO_FRAMES),
            audio_staging: VecDeque::with_capacity(4_096),
            batch_video: Vec::new(),
            batch_audio: Vec::new(),
            last_seek_gen: initial_seek_gen,
            last_preroll: false,
            last_recovery_seek_at: None,
        }
    }

    fn clear_queues(&mut self) {
        while let Some(frame) = self.video_queue.pop_front() {
            recycle_buffer(&mut self.video_recycle, frame.data);
        }
        self.audio_staging.clear();
    }

    fn release_memory(&mut self) {
        self.video_queue.clear();
        self.video_queue.shrink_to_fit();
        self.video_recycle.clear();
        self.video_recycle.shrink_to_fit();
        self.batch_video.clear();
        self.batch_video.shrink_to_fit();
        self.batch_audio.clear();
        self.batch_audio.shrink_to_fit();
        self.audio_staging.clear();
        self.audio_staging.shrink_to_fit();
    }
}

struct WorkerContext {
    cmd_rx: Receiver<MediaCommand>,
    audio_tx: rtrb::Producer<AudioFrame>,
    frame_pub: FramePublisher,
    status: Arc<RwLock<MediaStatus>>,
    status_gen: Arc<AtomicU64>,
    playback_target: Arc<AtomicPlaybackTarget>,
    stop_flag: Arc<AtomicBool>,
    repaint_cb: Option<RepaintCallback>,
    host_sample_rate: SampleRate,
    viewport_hint: (u32, u32),
    max_gpu_texture_dim: u32,
}

impl WorkerContext {
    fn set_status(&self, next: MediaStatus) {
        *self.status.write() = next;
        self.status_gen.fetch_add(1, Ordering::AcqRel);
    }
    fn run(mut self) {
        let mut state = WorkerState::new(self.playback_target.snapshot().seek_generation);

        while !self.stop_flag.load(Ordering::Acquire) {
            let mut latest_viewport_hint: Option<(u32, u32)> = None;
            let mut keep_running = true;

            while let Ok(cmd) = self.cmd_rx.try_recv() {
                match cmd {
                    MediaCommand::SetViewportHint { width, height } => {
                        latest_viewport_hint = Some((width, height));
                    }
                    other => {
                        if !self.handle_command(other, &mut state) {
                            keep_running = false;
                            break;
                        }
                    }
                }
            }
            if !keep_running {
                break;
            }
            if let Some((w, h)) = latest_viewport_hint {
                self.apply_viewport_hint(w, h, &mut state);
            }

            let snap = self.playback_target.snapshot();

            if snap.preroll && !state.last_preroll {
                state.last_preroll = true;
                state.clear_queues();
                if let Some(dec) = &mut state.decoder {
                    let _ = dec.seek_and_land(
                        Seconds::ZERO,
                        snap.epoch,
                        false,
                        &mut self.frame_pub,
                        &mut state.batch_audio,
                        &mut state.video_recycle,
                    );
                    self.notify_repaint();
                }
            } else if !snap.preroll {
                state.last_preroll = false;
            }

            if snap.seek_generation != state.last_seek_gen {
                state.last_seek_gen = snap.seek_generation;
                state.clear_queues();
                if let Some(dec) = &mut state.decoder {
                    let target = Seconds::clamped(snap.seek_target_sec);
                    let rolling = snap.play_after_seek || snap.playing;
                    let my_seek_gen = snap.seek_generation;
                    let live_target = Arc::clone(&self.playback_target);
                    let live = move || live_target.live_playhead_seconds();
                    let abort_target = Arc::clone(&self.playback_target);
                    let abort_stop = Arc::clone(&self.stop_flag);
                    let should_abort = move || {
                        abort_target.seek_generation() != my_seek_gen
                            || abort_stop.load(Ordering::Relaxed)
                    };
                    // Skip audio decode/resample during paused scrubs; idle pre-buffer fills audio once settled.
                    let collect_audio = rolling && !snap.preroll;
                    let landed = dec.seek_and_land_interruptible(
                        target,
                        snap.epoch,
                        collect_audio,
                        rolling.then_some(&live as &dyn Fn() -> f64),
                        &should_abort,
                        &mut self.frame_pub,
                        &mut state.video_queue,
                        &mut state.batch_audio,
                        &mut state.video_recycle,
                    );
                    match landed {
                        Ok(Some(_)) => {
                            if collect_audio {
                                enqueue_audio(
                                    &mut state.audio_staging,
                                    &mut state.batch_audio,
                                    snap.epoch,
                                );
                            }
                            self.notify_repaint();
                        }
                        Ok(None) => {
                            if !dec.is_eof() {
                                state.last_seek_gen = my_seek_gen.wrapping_sub(1);
                            }
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "media seek failed");
                        }
                    }
                }
            }

            let live_playhead = self.playback_target.live_playhead_seconds();
            let sample_rate_hz = self.host_sample_rate.as_f64();
            let late_drop_samples = (sample_rate_hz * 0.025).round() as i64;
            let late_cutoff_samples =
                (snap.playhead_sec * sample_rate_hz).round() as i64 - late_drop_samples;
            while let Some(front) = state.audio_staging.front().copied() {
                if front.epoch != snap.epoch.as_u64() {
                    state.audio_staging.pop_front();
                    continue;
                }
                if snap.playing && !snap.preroll && front.pts_samples < late_cutoff_samples {
                    // Already behind the playhead: never queue stale audio.
                    state.audio_staging.pop_front();
                    continue;
                }
                if self.audio_tx.push(front).is_ok() {
                    state.audio_staging.pop_front();
                } else {
                    break;
                }
            }

            self.present_due_video(&snap, live_playhead, &mut state);

            // Recover automatically if software decode fell far behind rolling playhead.
            if snap.playing
                && !snap.preroll
                && state.video_queue.is_empty()
                && let Some(dec) = &mut state.decoder
                && !dec.is_eof()
                && dec
                    .metadata()
                    .duration
                    .is_none_or(|d| live_playhead < d.as_f64() - 0.100)
                && let Some(last_v_pts) = dec.last_decoded_video_pts()
                && live_playhead - last_v_pts > VIDEO_RECOVERY_LAG_SEC
                && state
                    .last_recovery_seek_at
                    .is_none_or(|t| t.elapsed() >= VIDEO_RECOVERY_COOLDOWN)
            {
                state.last_recovery_seek_at = Some(Instant::now());
                let my_seek_gen = snap.seek_generation;
                let abort_target = Arc::clone(&self.playback_target);
                let abort_stop = Arc::clone(&self.stop_flag);
                let should_abort = move || {
                    abort_target.seek_generation() != my_seek_gen
                        || abort_stop.load(Ordering::Relaxed)
                };
                if let Ok(Some(_)) = dec.seek_and_land_interruptible(
                    Seconds::clamped(live_playhead),
                    snap.epoch,
                    true,
                    None,
                    &should_abort,
                    &mut self.frame_pub,
                    &mut state.video_queue,
                    &mut state.batch_audio,
                    &mut state.video_recycle,
                ) {
                    state.audio_staging.clear();
                    enqueue_audio(&mut state.audio_staging, &mut state.batch_audio, snap.epoch);
                    self.notify_repaint();
                }
            }

            let ring_filled = self.audio_ring_filled();
            let staged_audio = state.audio_staging.len();
            let audio_buffered = ring_filled + staged_audio;
            let decode_video_budget = state.decoder.as_ref().and_then(|dec| {
                if dec.is_eof() || snap.preroll {
                    return None;
                }
                let v_headroom = MAX_QUEUED_VIDEO_FRAMES.saturating_sub(state.video_queue.len());
                let audio_needs =
                    dec.can_demux_audio_ahead() && audio_buffered < TARGET_AUDIO_BUFFER_FRAMES;
                if snap.playing {
                    if v_headroom > 0 || audio_needs {
                        Some(v_headroom)
                    } else {
                        None
                    }
                } else if state.video_queue.is_empty() {
                    // Paused: decode 1 ahead video frame plus any audio along the way.
                    Some(1)
                } else if audio_needs {
                    // Paused with video ready: keep demuxing audio cleanly up to target buffer
                    // without inflating RGBA video memory.
                    Some(0)
                } else {
                    None
                }
            });

            if let Some(video_budget) = decode_video_budget {
                if let Some(dec) = &mut state.decoder {
                    state.batch_video.clear();
                    state.batch_audio.clear();
                    // While rolling, skip RGBA scaling of frames that are already late.
                    let min_scale_pts = if snap.playing {
                        Some((live_playhead - 0.040).max(0.0))
                    } else {
                        None
                    };
                    match dec.decode_next_batch_with_budget(
                        min_scale_pts,
                        Some(video_budget),
                        &mut state.batch_video,
                        &mut state.video_recycle,
                        &mut state.batch_audio,
                    ) {
                        Ok(_) => {
                            for v in state.batch_video.drain(..) {
                                state.video_queue.push_back(v);
                            }
                            enqueue_audio(
                                &mut state.audio_staging,
                                &mut state.batch_audio,
                                snap.epoch,
                            );
                        }
                        Err(err) => {
                            let path = Some(dec.metadata().path.clone());
                            state.decoder = None;
                            state.release_memory();
                            self.frame_pub
                                .clear_and_release(self.playback_target.active_epoch());
                            self.set_status(MediaStatus::Error {
                                path,
                                message: err.to_string(),
                            });
                            self.notify_repaint();
                        }
                    }
                }
                continue;
            }

            let has_more_work = state
                .decoder
                .as_ref()
                .is_some_and(|d| !d.is_eof() || !state.video_queue.is_empty());
            let wait_dur = if has_more_work {
                if snap.playing {
                    state
                        .video_queue
                        .front()
                        .map(|f| {
                            let until = (f.pts_sec - VIDEO_PRESENT_AHEAD_SEC - live_playhead)
                                .clamp(0.001, 0.004);
                            Duration::from_secs_f64(until)
                        })
                        .unwrap_or_else(|| Duration::from_millis(2))
                } else {
                    Duration::from_millis(4)
                }
            } else if state.decoder.is_some() {
                Duration::from_millis(8)
            } else {
                Duration::from_millis(25)
            };

            match self.cmd_rx.recv_timeout(wait_dur) {
                Ok(cmd) => {
                    if !self.handle_command(cmd, &mut state) {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn handle_command(&mut self, cmd: MediaCommand, state: &mut WorkerState) -> bool {
        match cmd {
            MediaCommand::Shutdown => return false,
            MediaCommand::SetViewportHint { width, height } => {
                self.apply_viewport_hint(width, height, state);
            }
            MediaCommand::SetMaxGpuTextureDim(max_dim) => {
                let clamped = max_dim.max(256);
                self.max_gpu_texture_dim = clamped;
                if let Some(dec) = &mut state.decoder {
                    dec.set_max_gpu_texture_dim(clamped);
                }
            }
            MediaCommand::SetHostSampleRate(rate) => {
                self.host_sample_rate = rate;
                if let Some(dec) = &mut state.decoder {
                    dec.set_host_sample_rate(rate);
                }
                state.audio_staging.clear();
            }
            MediaCommand::Unload => {
                state.decoder = None;
                state.release_memory();
                self.playback_target.publish_media_loaded(None);
                self.frame_pub
                    .clear_and_release(self.playback_target.active_epoch());
                self.set_status(MediaStatus::Empty);
                self.notify_repaint();
            }
            MediaCommand::LoadFile(path) => {
                state.clear_queues();
                self.set_status(MediaStatus::Loading { path: path.clone() });
                self.notify_repaint();

                match MediaDecoder::open(&path, self.host_sample_rate, self.viewport_hint) {
                    Ok(mut dec) => {
                        dec.set_max_gpu_texture_dim(self.max_gpu_texture_dim);
                        let meta = dec.metadata().clone();
                        self.playback_target.publish_media_loaded(meta.duration);
                        self.set_status(MediaStatus::Ready { metadata: meta });
                        let snap = self.playback_target.snapshot();
                        state.last_seek_gen = snap.seek_generation;
                        let target = if snap.preroll {
                            Seconds::ZERO
                        } else {
                            Seconds::clamped(snap.playhead_sec)
                        };
                        let _ = dec.seek_and_land(
                            target,
                            snap.epoch,
                            !snap.preroll,
                            &mut self.frame_pub,
                            &mut state.batch_audio,
                            &mut state.video_recycle,
                        );
                        enqueue_audio(&mut state.audio_staging, &mut state.batch_audio, snap.epoch);
                        state.decoder = Some(dec);
                        self.notify_repaint();
                    }
                    Err(err) => {
                        state.decoder = None;
                        state.release_memory();
                        self.frame_pub
                            .clear_and_release(self.playback_target.active_epoch());
                        self.set_status(MediaStatus::Error {
                            path: Some(path),
                            message: err.to_string(),
                        });
                        self.notify_repaint();
                    }
                }
            }
        }
        true
    }

    fn apply_viewport_hint(&mut self, width: u32, height: u32, state: &mut WorkerState) {
        self.viewport_hint = (width, height);
        if let Some(dec) = &mut state.decoder {
            dec.set_viewport_hint(width, height);
        }
    }

    fn present_due_video(
        &mut self,
        snap: &PlaybackTargetSnapshot,
        live_playhead: f64,
        state: &mut WorkerState,
    ) {
        if !snap.playing {
            // Paused: hold pre-decoded upcoming frames until playback resumes.
            return;
        }
        let mut presented = false;
        while let Some(front) = state.video_queue.front() {
            if front.pts_sec > live_playhead + VIDEO_PRESENT_AHEAD_SEC {
                break;
            }
            let Some(frame) = state.video_queue.pop_front() else {
                break;
            };
            let next_also_due = state
                .video_queue
                .front()
                .is_some_and(|next| next.pts_sec <= live_playhead + VIDEO_PRESENT_AHEAD_SEC);
            if !next_also_due {
                let mut frame = frame;
                self.frame_pub.swap_video_frame(
                    frame.width,
                    frame.height,
                    frame.pts_sec,
                    snap.epoch,
                    frame.layout,
                    &mut frame.data,
                );
                presented = true;
                recycle_buffer(&mut state.video_recycle, frame.data);
            } else {
                recycle_buffer(&mut state.video_recycle, frame.data);
            }
        }
        if presented {
            self.notify_repaint();
        }
    }

    fn audio_ring_filled(&self) -> usize {
        self.audio_tx
            .buffer()
            .capacity()
            .saturating_sub(self.audio_tx.slots())
    }

    fn notify_repaint(&self) {
        if let Some(cb) = &self.repaint_cb {
            cb();
        }
    }
}

fn enqueue_audio(
    audio_staging: &mut VecDeque<AudioFrame>,
    batch_audio: &mut Vec<DecodedAudioChunk>,
    epoch: TimelineEpoch,
) {
    let epoch_raw = epoch.as_u64();
    for chunk in batch_audio.drain(..) {
        let (pairs, _) = chunk.stereo_samples.as_chunks::<2>();
        for (idx, &[l, r]) in pairs.iter().enumerate() {
            audio_staging.push_back(AudioFrame {
                l,
                r,
                epoch: epoch_raw,
                pts_samples: chunk.start_sample + idx as i64,
            });
        }
    }
}

fn sanitize_nonneg_sec(sec: f64) -> f64 {
    if sec.is_finite() && sec >= 0.0 {
        sec
    } else {
        0.0
    }
}
