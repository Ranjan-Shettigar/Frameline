//! Single-threaded background media worker driving [`MediaDecoder`], audio `rtrb`, and video frames.

use crate::decoder::{
    DecodedAudioChunk, DecodedVideoBuffer, MediaDecoder, MediaMetadata, recycle_buffer,
};
use crate::error::MediaError;
use crate::frame_pool::{
    DEFAULT_MAX_GPU_TEXTURE_DIM, FramePublisher, FrameReceiver, create_frame_channel,
};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use parking_lot::{Condvar, Mutex, RwLock};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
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
    /// Whether the host is rendering offline (`ProcessMode::Offline`).
    pub offline_mode: bool,
}

/// Lock-free atomic bridge from the RT audio thread / UI to the media worker thread,
/// plus dedicated offline synchronization used only when `ProcessMode::Offline` is active.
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
    offline_mode: AtomicBool,
    offline_required_end_sample: AtomicI64,
    worker_seek_gen_done: AtomicU64,
    worker_audio_eof_epoch: AtomicU64,
    pending_loads: AtomicU64,
    has_loaded_audio: AtomicBool,
    worker_stopped: AtomicBool,
    offline_lock: Mutex<()>,
    offline_cv: Condvar,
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
            offline_mode: AtomicBool::new(false),
            offline_required_end_sample: AtomicI64::new(0),
            worker_seek_gen_done: AtomicU64::new(0),
            worker_audio_eof_epoch: AtomicU64::new(0),
            pending_loads: AtomicU64::new(0),
            has_loaded_audio: AtomicBool::new(false),
            worker_stopped: AtomicBool::new(false),
            offline_lock: Mutex::new(()),
            offline_cv: Condvar::new(),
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
        let offline_mode = self.offline_mode.load(Ordering::Acquire);

        PlaybackTargetSnapshot {
            epoch,
            seek_generation,
            seek_target_sec: sanitize_nonneg_sec(seek_target_sec),
            playhead_sec: sanitize_nonneg_sec(playhead_sec),
            playing,
            preroll,
            play_after_seek,
            offline_mode,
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
                if !playing || preroll || self.offline_mode.load(Ordering::Acquire) {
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

    /// Sets whether the plugin is currently running in offline bounce mode (`ProcessMode::Offline`).
    #[inline]
    pub fn set_offline_mode(&self, offline: bool) {
        self.offline_mode.store(offline, Ordering::Release);
    }

    /// Returns `true` when offline bounce mode is active.
    #[inline]
    pub fn is_offline_mode(&self) -> bool {
        self.offline_mode.load(Ordering::Acquire)
    }

    /// Records a queued file load operation before dispatching it to the media worker.
    #[inline]
    pub fn begin_load(&self) {
        self.pending_loads.fetch_add(1, Ordering::AcqRel);
    }

    /// Completes a queued file load operation and publishes whether the media contains audio.
    #[inline]
    pub fn finish_load(&self, has_audio: bool) {
        self.has_loaded_audio.store(has_audio, Ordering::Release);
        let mut cur = self.pending_loads.load(Ordering::Acquire);
        while cur > 0 {
            match self.pending_loads.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Updates whether currently loaded media contains an audio stream.
    #[inline]
    pub fn set_has_loaded_audio(&self, has_audio: bool) {
        self.has_loaded_audio.store(has_audio, Ordering::Release);
    }

    /// Returns `true` if loaded media has an audio stream.
    #[inline]
    pub fn has_loaded_audio(&self) -> bool {
        self.has_loaded_audio.load(Ordering::Acquire)
    }

    /// Returns the number of queued or in-flight media file loads.
    #[inline]
    pub fn pending_loads(&self) -> u64 {
        self.pending_loads.load(Ordering::Acquire)
    }

    /// Records the latest `seek_generation` completed by the media worker.
    #[inline]
    pub fn mark_worker_seek_done(&self, seek_gen: u64) {
        self.worker_seek_gen_done.store(seek_gen, Ordering::Release);
    }

    /// Returns the latest `seek_generation` completed by the media worker.
    #[inline]
    pub fn worker_seek_gen_done(&self) -> u64 {
        self.worker_seek_gen_done.load(Ordering::Acquire)
    }

    /// Records that the worker drained all audio through EOF for `epoch`.
    #[inline]
    pub fn mark_worker_audio_eof(&self, epoch: TimelineEpoch) {
        self.worker_audio_eof_epoch
            .store(epoch.as_u64(), Ordering::Release);
    }

    /// Clears the worker's audio-EOF marker (for example, on a new seek).
    #[inline]
    pub fn clear_worker_audio_eof(&self) {
        self.worker_audio_eof_epoch.store(0, Ordering::Release);
    }

    /// Returns the raw epoch value for which audio EOF was reached, or `0` if none.
    #[inline]
    pub fn worker_audio_eof_epoch(&self) -> u64 {
        self.worker_audio_eof_epoch.load(Ordering::Acquire)
    }

    /// Marks the worker thread as exited so offline waiters never hang during shutdown.
    #[inline]
    pub fn mark_worker_stopped(&self) {
        self.worker_stopped.store(true, Ordering::Release);
    }

    /// Returns `true` after the worker thread has exited.
    #[inline]
    pub fn is_worker_stopped(&self) -> bool {
        self.worker_stopped.load(Ordering::Acquire)
    }

    #[inline]
    fn offline_required_end_sample(&self) -> i64 {
        self.offline_required_end_sample.load(Ordering::Acquire)
    }

    /// Wakes any thread waiting in [`Self::wait_for_offline_load`] or [`Self::wait_for_offline_audio`].
    ///
    /// No-op during real-time / buffered playback when no loads are pending.
    pub fn notify_offline_progress(&self) {
        if self.is_offline_mode() || self.pending_loads() > 0 || self.is_worker_stopped() {
            let _guard = self.offline_lock.lock();
            self.offline_cv.notify_all();
        }
    }

    /// Blocks only in offline mode until any queued `LoadFile` command finishes or `timeout` elapses.
    pub fn wait_for_offline_load(&self, wake: impl Fn(), timeout: Duration) {
        if self.pending_loads() == 0 || self.is_worker_stopped() {
            return;
        }
        let deadline = Instant::now() + timeout;
        let mut guard = self.offline_lock.lock();
        while self.pending_loads() > 0 && !self.is_worker_stopped() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            wake();
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(2));
            let _ = self.offline_cv.wait_for(&mut guard, wait);
        }
    }

    /// Blocks only in offline mode until `audio_rx` holds all frames for `[playhead_samples, playhead_samples + block_frames)`
    /// on `active_epoch`, audio reaches EOF, or `timeout` elapses.
    #[allow(clippy::too_many_arguments)]
    pub fn wait_for_offline_audio(
        &self,
        audio_rx: &mut rtrb::Consumer<AudioFrame>,
        active_epoch: TimelineEpoch,
        playhead_samples: i64,
        block_frames: usize,
        sync_tolerance_samples: i64,
        wake: impl Fn(),
        timeout: Duration,
    ) {
        let deadline = Instant::now() + timeout;
        if self.pending_loads() > 0 && !self.is_worker_stopped() {
            self.wait_for_offline_load(&wake, deadline.saturating_duration_since(Instant::now()));
        }
        if !self.has_loaded_audio() || self.is_worker_stopped() || block_frames == 0 {
            return;
        }

        let expected_seek_gen = self.seek_generation();
        let epoch_raw = active_epoch.as_u64();
        let max_ring_block = AUDIO_RING_CAPACITY_FRAMES.saturating_sub(1_024);
        let effective_block = block_frames.min(max_ring_block) as i64;
        let required_end = playhead_samples.saturating_add(effective_block);
        let min_keep_pts = playhead_samples.saturating_sub(sync_tolerance_samples);
        self.offline_required_end_sample
            .store(required_end, Ordering::Release);

        loop {
            // Drain stale-epoch and behind-playhead frames so the ring cannot stall full.
            for _ in 0..AUDIO_RING_CAPACITY_FRAMES {
                match audio_rx.peek() {
                    Ok(frame) if frame.epoch != epoch_raw || frame.pts_samples < min_keep_pts => {
                        let _ = audio_rx.pop();
                    }
                    _ => break,
                }
            }

            if !self.has_loaded_audio() || self.is_worker_stopped() {
                return;
            }

            if self.worker_seek_gen_done() >= expected_seek_gen {
                if self.worker_audio_eof_epoch() == epoch_raw {
                    return;
                }
                if let Ok(head) = audio_rx.peek()
                    && head.epoch == epoch_raw
                {
                    let ring_end = head.pts_samples.saturating_add(audio_rx.slots() as i64);
                    if head.pts_samples >= required_end || ring_end >= required_end {
                        return;
                    }
                }
            }

            let now = Instant::now();
            if now >= deadline {
                return;
            }

            wake();
            let mut guard = self.offline_lock.lock();
            // Re-check inside lock to avoid lost wakeups between check and wait.
            let seek_ready = self.worker_seek_gen_done() >= expected_seek_gen;
            let ready = !self.has_loaded_audio()
                || self.is_worker_stopped()
                || (seek_ready && self.worker_audio_eof_epoch() == epoch_raw)
                || (seek_ready
                    && audio_rx.peek().is_ok_and(|head| {
                        head.epoch == epoch_raw
                            && (head.pts_samples >= required_end
                                || head.pts_samples.saturating_add(audio_rx.slots() as i64)
                                    >= required_end)
                    }));
            if ready {
                return;
            }
            let wait = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(2));
            let _ = self.offline_cv.wait_for(&mut guard, wait);
        }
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
    /// Wake the worker loop immediately (used by offline rendering).
    Wake,
    /// Gracefully shut down the worker thread.
    Shutdown,
}

/// Non-blocking cloneable wake handle for waking the media worker from offline processing.
#[derive(Debug, Clone)]
pub struct MediaWakeHandle {
    cmd_tx: Sender<MediaCommand>,
}

impl MediaWakeHandle {
    /// Signals the worker thread to wake up immediately if its command queue is not already full.
    pub fn wake(&self) {
        let _ = self.cmd_tx.try_send(MediaCommand::Wake);
    }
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
    /// # Errors
    ///
    /// Returns [`MediaError::WorkerSpawnFailed`] if the operating system fails to spawn the
    /// worker thread.
    pub fn spawn(
        host_sample_rate: SampleRate,
        playback_target: Arc<AtomicPlaybackTarget>,
        repaint_cb: Option<RepaintCallback>,
    ) -> Result<(Self, rtrb::Consumer<AudioFrame>, FrameReceiver), MediaError> {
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
            .map_err(|source| MediaError::WorkerSpawnFailed { source })?;

        let engine = Self {
            cmd_tx,
            status,
            status_gen,
            playback_target,
            stop_flag,
            worker_thread: Some(handle),
        };

        Ok((engine, audio_rx, frame_rx))
    }

    /// Sends a command to the media worker without blocking on coalesced viewport hints.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::WorkerDisconnected`] if the worker thread has stopped.
    pub fn send_command(&self, cmd: MediaCommand) -> Result<(), MediaError> {
        let is_load = matches!(cmd, MediaCommand::LoadFile(_));
        if is_load {
            self.playback_target.begin_load();
        }
        let res = match self.cmd_tx.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(MediaCommand::SetViewportHint { .. } | MediaCommand::Wake)) => {
                Ok(())
            }
            Err(TrySendError::Full(cmd)) => self
                .cmd_tx
                .send(cmd)
                .map_err(|_| MediaError::WorkerDisconnected),
            Err(TrySendError::Disconnected(_)) => Err(MediaError::WorkerDisconnected),
        };
        if is_load && res.is_err() {
            self.playback_target.finish_load(false);
        }
        res
    }

    /// Returns a cloneable non-blocking wake handle for waking the worker thread cleanly.
    pub fn wake_handle(&self) -> MediaWakeHandle {
        MediaWakeHandle {
            cmd_tx: self.cmd_tx.clone(),
        }
    }

    /// Signals the worker thread to wake immediately.
    pub fn wake(&self) {
        let _ = self.cmd_tx.try_send(MediaCommand::Wake);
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
                if !snap.offline_mode
                    && let Some(dec) = &mut state.decoder
                {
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
                self.playback_target.clear_worker_audio_eof();
                if snap.offline_mode {
                    if let Some(dec) = &mut state.decoder {
                        let target = Seconds::clamped(snap.seek_target_sec);
                        if let Err(err) = dec.seek(target) {
                            tracing::warn!(error = %err, "offline media seek failed");
                        } else if (snap.play_after_seek || snap.playing)
                            && !snap.preroll
                            && dec.metadata().has_audio
                        {
                            self.fill_offline_audio(&snap, state.last_seek_gen, &mut state);
                        }
                    }
                    self.playback_target
                        .mark_worker_seek_done(snap.seek_generation);
                    if state
                        .decoder
                        .as_ref()
                        .is_none_or(MediaDecoder::is_audio_eof)
                        && state.audio_staging.is_empty()
                    {
                        self.playback_target.mark_worker_audio_eof(snap.epoch);
                    }
                    self.playback_target.notify_offline_progress();
                } else {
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
                    if state.last_seek_gen == snap.seek_generation {
                        self.playback_target
                            .mark_worker_seek_done(snap.seek_generation);
                        if state
                            .decoder
                            .as_ref()
                            .is_none_or(MediaDecoder::is_audio_eof)
                            && state.audio_staging.is_empty()
                        {
                            self.playback_target.mark_worker_audio_eof(snap.epoch);
                        }
                        self.playback_target.notify_offline_progress();
                    }
                }
            }

            let live_playhead = self.playback_target.live_playhead_seconds();
            let sample_rate_hz = self.host_sample_rate.as_f64();
            let late_drop_samples = (sample_rate_hz * 0.025).round() as i64;
            let late_cutoff_samples =
                (snap.playhead_sec * sample_rate_hz).round() as i64 - late_drop_samples;
            let pushed_any =
                self.push_staged_audio(&snap, late_cutoff_samples, &mut state.audio_staging);
            if pushed_any && snap.offline_mode {
                self.playback_target.notify_offline_progress();
            }

            if snap.offline_mode {
                let target_audio_depth = self.offline_target_buffer_frames(&snap);
                let audio_buffered = self.audio_ring_filled() + state.audio_staging.len();
                let should_decode_offline = state.decoder.as_ref().is_some_and(|dec| {
                    !dec.is_audio_eof()
                        && !snap.preroll
                        && snap.playing
                        && audio_buffered < target_audio_depth
                });

                if should_decode_offline {
                    if let Some(dec) = &mut state.decoder {
                        state.batch_audio.clear();
                        match dec.decode_next_audio_only_batch(&mut state.batch_audio) {
                            Ok(_) => {
                                enqueue_audio(
                                    &mut state.audio_staging,
                                    &mut state.batch_audio,
                                    snap.epoch,
                                );
                                self.push_staged_audio(
                                    &snap,
                                    late_cutoff_samples,
                                    &mut state.audio_staging,
                                );
                                if dec.is_audio_eof() && state.audio_staging.is_empty() {
                                    self.playback_target.mark_worker_audio_eof(snap.epoch);
                                }
                                self.playback_target.notify_offline_progress();
                            }
                            Err(err) => {
                                let path = Some(dec.metadata().path.clone());
                                state.decoder = None;
                                state.release_memory();
                                self.frame_pub
                                    .clear_and_release(self.playback_target.active_epoch());
                                self.playback_target.set_has_loaded_audio(false);
                                self.playback_target.mark_worker_audio_eof(snap.epoch);
                                self.playback_target.notify_offline_progress();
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

                self.playback_target
                    .mark_worker_seek_done(snap.seek_generation);
                if state
                    .decoder
                    .as_ref()
                    .is_none_or(MediaDecoder::is_audio_eof)
                    && state.audio_staging.is_empty()
                {
                    self.playback_target.mark_worker_audio_eof(snap.epoch);
                }
                self.playback_target.notify_offline_progress();

                match self.cmd_rx.recv_timeout(Duration::from_millis(8)) {
                    Ok(cmd) => {
                        if !self.handle_command(cmd, &mut state) {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                continue;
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
        self.playback_target.mark_worker_stopped();
        self.playback_target.notify_offline_progress();
    }

    fn handle_command(&mut self, cmd: MediaCommand, state: &mut WorkerState) -> bool {
        match cmd {
            MediaCommand::Shutdown => return false,
            MediaCommand::Wake => {}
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
                if self.host_sample_rate != rate {
                    self.host_sample_rate = rate;
                    if let Some(dec) = &mut state.decoder {
                        dec.set_host_sample_rate(rate);
                    }
                    state.audio_staging.clear();
                }
            }
            MediaCommand::Unload => {
                state.decoder = None;
                state.release_memory();
                self.playback_target.publish_media_loaded(None);
                self.playback_target.set_has_loaded_audio(false);
                self.playback_target
                    .mark_worker_audio_eof(self.playback_target.active_epoch());
                self.playback_target.notify_offline_progress();
                self.frame_pub
                    .clear_and_release(self.playback_target.active_epoch());
                self.set_status(MediaStatus::Empty);
                self.notify_repaint();
            }
            MediaCommand::LoadFile(path) => {
                state.clear_queues();
                if !path.is_file() {
                    state.decoder = None;
                    state.release_memory();
                    self.playback_target.finish_load(false);
                    self.playback_target
                        .mark_worker_audio_eof(self.playback_target.active_epoch());
                    self.playback_target.notify_offline_progress();
                    self.frame_pub
                        .clear_and_release(self.playback_target.active_epoch());
                    self.set_status(MediaStatus::Error {
                        path: Some(path),
                        message: "Path is not a readable media file".to_string(),
                    });
                    self.notify_repaint();
                    return true;
                }
                self.set_status(MediaStatus::Loading { path: path.clone() });
                self.notify_repaint();

                match MediaDecoder::open(&path, self.host_sample_rate, self.viewport_hint) {
                    Ok(mut dec) => {
                        dec.set_max_gpu_texture_dim(self.max_gpu_texture_dim);
                        let meta = dec.metadata().clone();
                        let has_audio = meta.has_audio;
                        self.playback_target.publish_media_loaded(meta.duration);
                        self.set_status(MediaStatus::Ready { metadata: meta });
                        let snap = self.playback_target.snapshot();
                        state.last_seek_gen = snap.seek_generation;
                        let target = if snap.preroll {
                            Seconds::ZERO
                        } else {
                            Seconds::clamped(snap.playhead_sec)
                        };
                        if snap.offline_mode {
                            self.playback_target.clear_worker_audio_eof();
                            let _ = dec.seek(target);
                            state.decoder = Some(dec);
                            self.playback_target.finish_load(has_audio);
                            if (snap.play_after_seek || snap.playing) && !snap.preroll && has_audio
                            {
                                self.fill_offline_audio(&snap, snap.seek_generation, state);
                            }
                            self.playback_target
                                .mark_worker_seek_done(snap.seek_generation);
                            if state
                                .decoder
                                .as_ref()
                                .is_none_or(MediaDecoder::is_audio_eof)
                                && state.audio_staging.is_empty()
                            {
                                self.playback_target.mark_worker_audio_eof(snap.epoch);
                            }
                            self.playback_target.notify_offline_progress();
                        } else {
                            let _ = dec.seek_and_land(
                                target,
                                snap.epoch,
                                !snap.preroll,
                                &mut self.frame_pub,
                                &mut state.batch_audio,
                                &mut state.video_recycle,
                            );
                            enqueue_audio(
                                &mut state.audio_staging,
                                &mut state.batch_audio,
                                snap.epoch,
                            );
                            let at_eof = dec.is_audio_eof() && state.audio_staging.is_empty();
                            state.decoder = Some(dec);
                            self.playback_target.finish_load(has_audio);
                            self.playback_target
                                .mark_worker_seek_done(snap.seek_generation);
                            if at_eof {
                                self.playback_target.mark_worker_audio_eof(snap.epoch);
                            }
                            self.playback_target.notify_offline_progress();
                            self.notify_repaint();
                        }
                    }
                    Err(err) => {
                        state.decoder = None;
                        state.release_memory();
                        self.playback_target.finish_load(false);
                        self.playback_target
                            .mark_worker_audio_eof(self.playback_target.active_epoch());
                        self.playback_target.notify_offline_progress();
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

    fn offline_target_buffer_frames(&self, snap: &PlaybackTargetSnapshot) -> usize {
        let req_end = self.playback_target.offline_required_end_sample();
        let cur_sample = (snap.playhead_sec * self.host_sample_rate.as_f64()).round() as i64;
        let max_cap = AUDIO_RING_CAPACITY_FRAMES.saturating_sub(1_024);
        let desired_ahead = req_end.saturating_sub(cur_sample).clamp(0, max_cap as i64) as usize;
        TARGET_AUDIO_BUFFER_FRAMES.max(desired_ahead).min(max_cap)
    }

    fn push_staged_audio(
        &mut self,
        snap: &PlaybackTargetSnapshot,
        late_cutoff_samples: i64,
        audio_staging: &mut VecDeque<AudioFrame>,
    ) -> bool {
        let mut pushed_any = false;
        while let Some(front) = audio_staging.front().copied() {
            if front.epoch != snap.epoch.as_u64() {
                audio_staging.pop_front();
                continue;
            }
            if !snap.offline_mode
                && snap.playing
                && !snap.preroll
                && front.pts_samples < late_cutoff_samples
            {
                // Already behind the live playhead: never queue stale audio.
                audio_staging.pop_front();
                continue;
            }
            if self.audio_tx.push(front).is_ok() {
                audio_staging.pop_front();
                pushed_any = true;
            } else {
                break;
            }
        }
        pushed_any
    }

    fn fill_offline_audio(
        &mut self,
        snap: &PlaybackTargetSnapshot,
        expected_seek_gen: u64,
        state: &mut WorkerState,
    ) {
        let Some(dec) = &mut state.decoder else {
            return;
        };
        let target_buffer = self.offline_target_buffer_frames(snap);
        let err_opt: Option<MediaError> = loop {
            if self.stop_flag.load(Ordering::Acquire)
                || self.playback_target.seek_generation() != expected_seek_gen
                || dec.is_audio_eof()
            {
                break None;
            }
            let audio_buffered = self.audio_ring_filled() + state.audio_staging.len();
            if audio_buffered >= target_buffer {
                break None;
            }
            state.batch_audio.clear();
            match dec.decode_next_audio_only_batch(&mut state.batch_audio) {
                Ok(_) => {
                    enqueue_audio(&mut state.audio_staging, &mut state.batch_audio, snap.epoch);
                    self.push_staged_audio(snap, i64::MIN, &mut state.audio_staging);
                }
                Err(err) => break Some(err),
            }
        };

        if let Some(err) = err_opt {
            let path = Some(dec.metadata().path.clone());
            state.decoder = None;
            state.release_memory();
            self.frame_pub
                .clear_and_release(self.playback_target.active_epoch());
            self.playback_target.set_has_loaded_audio(false);
            self.playback_target.mark_worker_audio_eof(snap.epoch);
            self.set_status(MediaStatus::Error {
                path,
                message: err.to_string(),
            });
            self.notify_repaint();
        }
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
