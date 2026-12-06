//! Deterministic timeline sync state machine for DAW Sync and Free-Play modes.

use crate::units::{LoopRange, SamplePos, SampleRate, Seconds, TimelineEpoch};

const DEFAULT_HARD_SEEK_THRESHOLD_SEC: f64 = 0.120;
const DEFAULT_SCRUB_SEEK_THRESHOLD_SEC: f64 = 0.015;
// Ignore minor DAW PPQ/buffer rounding jitter (<15 ms); real backward jumps & loop wraps still seek.
const BACKWARD_DISCONTINUITY_EPSILON_SEC: f64 = 0.015;
const MIN_FREE_PLAY_TRIM_SPAN_SEC: f64 = 0.010;

/// Active playback synchronization mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaybackMode {
    /// Video and audio lock to the DAW host transport position, scrubbing, and loops.
    #[default]
    DawSync,
    /// Video and audio run under manual play/pause/scrub controls independent of DAW transport.
    FreePlay,
}

/// Immutable host transport state captured for a single audio process block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportSnapshot {
    /// Whether the DAW transport is currently rolling.
    pub playing: bool,
    /// Host position in samples (preferred clock when available; may be negative in pre-roll).
    pub pos_samples: Option<SamplePos>,
    /// Fallback host position in seconds when `pos_samples` is not supplied.
    pub pos_seconds_fallback: Option<f64>,
    /// Active DAW host sample rate.
    pub sample_rate: SampleRate,
    /// Active DAW loop region, if looping is enabled and known.
    pub loop_range: Option<LoopRange>,
}

impl TransportSnapshot {
    /// Resolves the signed timeline position in seconds, preferring `pos_samples`.
    pub fn resolved_pos_signed_seconds(&self) -> Option<f64> {
        if let Some(samples) = self.pos_samples {
            return Some(samples.to_signed_seconds(self.sample_rate));
        }
        self.pos_seconds_fallback
            .filter(|sec| sec.is_finite())
            .map(|sec| if sec == 0.0 { 0.0 } else { sec })
    }
}

/// User commands issued in [`PlaybackMode::FreePlay`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FreePlayCommand {
    /// Start or pause Free-Play playback.
    SetPlaying(bool),
    /// Pause Free-Play playback and rewind the playhead to the active Start marker (`0.0` by default).
    Stop,
    /// Seek Free-Play playback to a specific media timestamp.
    Seek(Seconds),
    /// Sets the Free-Play Start trim marker, clamped cleanly before the active End marker.
    SetStart(Seconds),
    /// Sets the Free-Play End trim marker, clamped cleanly after Start and within media duration.
    SetEnd(Seconds),
    /// Resets the Free-Play Start trim marker to `0.0` seconds.
    ResetStart,
    /// Resets the Free-Play End trim marker to the full media duration.
    ResetEnd,
    /// Replaces both Start and End trim markers atomically (used when restoring DAW state).
    SetTrimRange {
        /// Trim region start timestamp.
        start: Seconds,
        /// Optional explicit trim end timestamp (`None` uses full media duration).
        end: Option<Seconds>,
    },
}

/// Threshold configuration controlling when timeline discontinuities trigger a seek.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncConfig {
    /// Maximum forward drift before issuing a hard seek while rolling (default: `0.120` s).
    pub hard_seek_threshold_sec: f64,
    /// Minimum playhead movement while stopped required to trigger a scrub seek (default: `0.015` s).
    pub scrub_seek_threshold_sec: f64,
}

impl SyncConfig {
    /// Creates a validated `SyncConfig` if both thresholds are finite and positive.
    pub fn new(hard_seek_threshold_sec: f64, scrub_seek_threshold_sec: f64) -> Option<Self> {
        let valid_hard = hard_seek_threshold_sec.is_finite() && hard_seek_threshold_sec > 0.0;
        let valid_scrub = scrub_seek_threshold_sec.is_finite() && scrub_seek_threshold_sec > 0.0;
        if valid_hard && valid_scrub {
            Some(Self {
                hard_seek_threshold_sec,
                scrub_seek_threshold_sec,
            })
        } else {
            None
        }
    }

    fn effective_thresholds(&self) -> (f64, f64) {
        let hard = if self.hard_seek_threshold_sec.is_finite() && self.hard_seek_threshold_sec > 0.0
        {
            self.hard_seek_threshold_sec
        } else {
            DEFAULT_HARD_SEEK_THRESHOLD_SEC
        };
        let scrub =
            if self.scrub_seek_threshold_sec.is_finite() && self.scrub_seek_threshold_sec > 0.0 {
                self.scrub_seek_threshold_sec
            } else {
                DEFAULT_SCRUB_SEEK_THRESHOLD_SEC
            };
        (hard, scrub)
    }
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            hard_seek_threshold_sec: DEFAULT_HARD_SEEK_THRESHOLD_SEC,
            scrub_seek_threshold_sec: DEFAULT_SCRUB_SEEK_THRESHOLD_SEC,
        }
    }
}

/// Action emitted for the media worker and audio consumer after evaluating a block or command.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SyncAction {
    /// DAW position is in negative pre-roll (or unavailable); hold frame 0 and output silence.
    HoldPreRoll {
        /// Epoch active for this pre-roll state.
        epoch: TimelineEpoch,
    },
    /// Playback is paused at `position`.
    Paused {
        /// Current paused media timestamp.
        position: Seconds,
        /// Epoch active for this paused state.
        epoch: TimelineEpoch,
    },
    /// Discontinuity, start/stop transition, scrub, or mode/media reset requiring a seek.
    Seek {
        /// Target media timestamp.
        target: Seconds,
        /// Incremented epoch tag invalidating prior buffered audio/frames.
        epoch: TimelineEpoch,
        /// Whether decoding should continue playing immediately after seeking.
        play_after: bool,
    },
    /// Sequential rolling playback tracking `target`.
    ContinuePlaying {
        /// Current expected timeline target in seconds.
        target: Seconds,
        /// Signed difference `target - expected` in seconds (`> 0` means host ahead).
        drift_sec: f64,
        /// Active timeline epoch.
        epoch: TimelineEpoch,
    },
}

/// Deterministic, clock-independent timeline synchronization state machine.
#[derive(Debug, Clone)]
pub struct SyncController {
    config: SyncConfig,
    mode: PlaybackMode,
    epoch: TimelineEpoch,
    media_duration: Option<Seconds>,
    needs_initial_seek: bool,

    // DAW Sync tracking
    was_playing: bool,
    in_preroll: bool,
    expected_daw_pos: Option<Seconds>,
    last_paused_seek_pos: Option<Seconds>,
    last_known_daw_pos: Option<Seconds>,

    // Free-Play tracking
    free_play_playing: bool,
    free_play_loop: bool,
    free_play_pos: Seconds,
    free_play_start: Seconds,
    free_play_end: Option<Seconds>,
    free_play_needs_seek: bool,
}

impl SyncController {
    /// Creates a new controller in [`PlaybackMode::DawSync`] with default thresholds.
    pub fn new(config: SyncConfig) -> Self {
        Self {
            config,
            mode: PlaybackMode::DawSync,
            epoch: TimelineEpoch::INITIAL,
            media_duration: None,
            needs_initial_seek: true,
            was_playing: false,
            in_preroll: false,
            expected_daw_pos: None,
            last_paused_seek_pos: None,
            last_known_daw_pos: None,
            free_play_playing: false,
            free_play_loop: false,
            free_play_pos: Seconds::ZERO,
            free_play_start: Seconds::ZERO,
            free_play_end: None,
            free_play_needs_seek: false,
        }
    }

    /// Returns the active synchronization mode.
    #[inline]
    pub const fn mode(&self) -> PlaybackMode {
        self.mode
    }

    /// Returns the current [`TimelineEpoch`].
    #[inline]
    pub const fn epoch(&self) -> TimelineEpoch {
        self.epoch
    }

    /// Returns the currently loaded media duration, if known.
    #[inline]
    pub const fn media_duration(&self) -> Option<Seconds> {
        self.media_duration
    }

    /// Returns `true` if Free-Play is currently playing.
    #[inline]
    pub const fn is_free_play_playing(&self) -> bool {
        self.free_play_playing
    }

    /// Returns `true` if Free-Play automatically loops back to `0.0` at media EOF.
    #[inline]
    pub const fn is_free_play_looping(&self) -> bool {
        self.free_play_loop
    }

    /// Enables or disables automatic Free-Play looping at media EOF (RT-safe).
    #[inline]
    pub fn set_free_play_loop(&mut self, enabled: bool) {
        self.free_play_loop = enabled;
    }

    /// Returns the current Free-Play playhead position.
    #[inline]
    pub const fn free_play_position(&self) -> Seconds {
        self.free_play_pos
    }

    /// Returns the active clamped Free-Play trim Start marker.
    #[inline]
    pub fn free_play_start(&self) -> Seconds {
        self.effective_free_play_bounds().0
    }

    /// Returns the active clamped Free-Play trim End marker (`None` when media duration is unknown
    /// and no explicit end timestamp was set).
    #[inline]
    pub fn free_play_end(&self) -> Option<Seconds> {
        self.effective_free_play_bounds().1
    }

    /// Notifies the controller that new media was loaded (or unloaded with `None`).
    ///
    /// Increments [`TimelineEpoch`], resets Free-Play Start/End trim markers to full duration,
    /// and forces a seek on the next update so frame 0 or the current timeline position decodes cleanly.
    pub fn notify_media_loaded(&mut self, duration: Option<Seconds>) {
        self.media_duration = duration;
        self.epoch = self.epoch.next();
        self.needs_initial_seek = true;
        self.expected_daw_pos = None;
        self.last_paused_seek_pos = None;
        self.free_play_start = Seconds::ZERO;
        self.free_play_end = None;
        if let Some(dur) = duration {
            self.free_play_pos = self.free_play_pos.clamp_to_duration(dur);
        }
        self.free_play_needs_seek = true;
    }

    /// Forces a fresh seek and increments [`TimelineEpoch`] on the next block without clearing
    /// loaded media duration or Free-Play trim markers.
    pub fn invalidate_seek_state(&mut self) {
        self.epoch = self.epoch.next();
        self.needs_initial_seek = true;
        self.was_playing = false;
        self.in_preroll = false;
        self.expected_daw_pos = None;
        self.last_paused_seek_pos = None;
        self.free_play_needs_seek = true;
    }

    /// Switches between [`PlaybackMode::DawSync`] and [`PlaybackMode::FreePlay`].
    ///
    /// Returns `Some(SyncAction)` when switching mode triggers an immediate seek or
    /// state update, or `None` if `mode` is already active.
    pub fn set_mode(
        &mut self,
        mode: PlaybackMode,
        current_daw: Option<TransportSnapshot>,
    ) -> Option<SyncAction> {
        if mode == self.mode {
            return None;
        }

        self.mode = mode;
        self.epoch = self.epoch.next();

        match mode {
            PlaybackMode::FreePlay => {
                let starting_pos = current_daw
                    .and_then(|snap| snap.resolved_pos_signed_seconds())
                    .filter(|sec| *sec >= 0.0)
                    .map(Seconds::clamped)
                    .or(self.last_known_daw_pos)
                    .unwrap_or(Seconds::ZERO);

                self.free_play_pos = self.clamp_to_media_duration(starting_pos);
                self.free_play_playing = false;
                self.free_play_needs_seek = false;
                Some(SyncAction::Seek {
                    target: self.free_play_pos,
                    epoch: self.epoch,
                    play_after: false,
                })
            }
            PlaybackMode::DawSync => {
                self.free_play_playing = false;
                self.needs_initial_seek = true;
                self.was_playing = false;
                self.in_preroll = false;
                self.expected_daw_pos = None;
                self.last_paused_seek_pos = None;
                current_daw.map(|snap| self.update_daw_sync(snap, 0))
            }
        }
    }

    /// Applies a manual Free-Play play/pause or seek command.
    pub fn apply_free_play_command(&mut self, cmd: FreePlayCommand) -> SyncAction {
        match cmd {
            FreePlayCommand::Seek(pos) => {
                let target = self.clamp_to_media_duration(pos);
                self.free_play_pos = target;
                if self.mode == PlaybackMode::FreePlay {
                    self.epoch = self.epoch.next();
                    self.free_play_needs_seek = false;
                } else {
                    self.free_play_needs_seek = true;
                }
                SyncAction::Seek {
                    target,
                    epoch: self.epoch,
                    play_after: self.free_play_playing,
                }
            }
            FreePlayCommand::SetPlaying(false) => {
                // Warm pause: keep the decoder position and epoch so resuming needs no seek.
                self.free_play_playing = false;
                if self.mode != PlaybackMode::FreePlay {
                    self.free_play_needs_seek = true;
                }
                SyncAction::Paused {
                    position: self.free_play_pos,
                    epoch: self.epoch,
                }
            }
            FreePlayCommand::SetPlaying(true) => {
                let (eff_start, eff_end) = self.effective_free_play_bounds();
                let at_end = eff_end.is_some_and(|end| self.free_play_pos >= end);
                if at_end {
                    self.free_play_pos = eff_start;
                }
                self.free_play_playing = true;
                if self.mode != PlaybackMode::FreePlay {
                    self.free_play_needs_seek = true;
                    return SyncAction::Paused {
                        position: self.free_play_pos,
                        epoch: self.epoch,
                    };
                }
                if at_end || self.free_play_needs_seek {
                    self.epoch = self.epoch.next();
                    self.free_play_needs_seek = false;
                    SyncAction::Seek {
                        target: self.free_play_pos,
                        epoch: self.epoch,
                        play_after: true,
                    }
                } else {
                    // Warm resume on the same epoch: buffers are already primed at this position.
                    SyncAction::ContinuePlaying {
                        target: self.free_play_pos,
                        drift_sec: 0.0,
                        epoch: self.epoch,
                    }
                }
            }
            FreePlayCommand::Stop => {
                let (eff_start, _) = self.effective_free_play_bounds();
                self.free_play_playing = false;
                self.free_play_pos = eff_start;
                if self.mode == PlaybackMode::FreePlay {
                    self.epoch = self.epoch.next();
                    self.free_play_needs_seek = false;
                } else {
                    self.free_play_needs_seek = true;
                }
                SyncAction::Seek {
                    target: eff_start,
                    epoch: self.epoch,
                    play_after: false,
                }
            }
            FreePlayCommand::SetStart(pos) => {
                let (_, eff_end) = self.effective_free_play_bounds();
                self.free_play_start = match eff_end {
                    Some(end) => clamp_start_against_end(pos, end),
                    None => pos,
                };
                self.current_free_play_noop_action()
            }
            FreePlayCommand::SetEnd(pos) => {
                let max_end = self.media_duration.map_or(f64::INFINITY, Seconds::as_f64);
                let min_end =
                    (self.free_play_start.as_f64() + MIN_FREE_PLAY_TRIM_SPAN_SEC).min(max_end);
                let clamped = self.clamp_to_media_duration(pos);
                let end_sec = clamped.as_f64().clamp(min_end, max_end);
                self.free_play_end = Some(Seconds::clamped(end_sec));
                self.current_free_play_noop_action()
            }
            FreePlayCommand::ResetStart => {
                self.free_play_start = Seconds::ZERO;
                self.current_free_play_noop_action()
            }
            FreePlayCommand::ResetEnd => {
                self.free_play_end = None;
                self.current_free_play_noop_action()
            }
            FreePlayCommand::SetTrimRange { start, end } => {
                let clamped_end = end.map(|e| self.clamp_to_media_duration(e));
                let eff_end = clamped_end.or(self.media_duration);
                self.free_play_end = clamped_end;
                self.free_play_start = match eff_end {
                    Some(bound) => clamp_start_against_end(start, bound),
                    None => start,
                };
                if !self.free_play_playing {
                    let (eff_start, _) = self.effective_free_play_bounds();
                    if self.free_play_pos < eff_start
                        || eff_end.is_some_and(|bound| self.free_play_pos > bound)
                    {
                        self.free_play_pos = eff_start;
                        self.free_play_needs_seek = true;
                    }
                }
                self.current_free_play_noop_action()
            }
        }
    }

    /// Evaluates one deterministic audio block of `block_frames` samples.
    pub fn update_block(&mut self, transport: TransportSnapshot, block_frames: u32) -> SyncAction {
        match self.mode {
            PlaybackMode::DawSync => self.update_daw_sync(transport, block_frames),
            PlaybackMode::FreePlay => self.update_free_play(transport.sample_rate, block_frames),
        }
    }

    fn update_daw_sync(&mut self, transport: TransportSnapshot, block_frames: u32) -> SyncAction {
        let block_dt = transport.sample_rate.frames_to_seconds(block_frames);
        let Some(signed_sec) = transport.resolved_pos_signed_seconds() else {
            return self.enter_preroll();
        };
        if signed_sec < 0.0 {
            return self.enter_preroll();
        }

        let target = Seconds::clamped(signed_sec);
        self.last_known_daw_pos = Some(target);
        let (hard_thresh, scrub_thresh) = self.config.effective_thresholds();

        if !transport.playing {
            // Warm pause: a normal host stop at the expected position keeps decoder state.
            let stop_tol = scrub_thresh.max(block_dt * 2.0);
            let warm_pause = self.was_playing
                && !self.in_preroll
                && !self.needs_initial_seek
                && self
                    .expected_daw_pos
                    .is_some_and(|exp| (target.as_f64() - exp.as_f64()).abs() < stop_tol);
            if warm_pause {
                self.was_playing = false;
                self.expected_daw_pos = None;
                self.last_paused_seek_pos = Some(target);
                return SyncAction::Paused {
                    position: target,
                    epoch: self.epoch,
                };
            }

            let needs_stop_seek = self.was_playing
                || self.in_preroll
                || self.needs_initial_seek
                || self.last_paused_seek_pos.is_none();

            if needs_stop_seek {
                self.epoch = self.epoch.next();
                self.was_playing = false;
                self.in_preroll = false;
                self.needs_initial_seek = false;
                self.expected_daw_pos = None;
                self.last_paused_seek_pos = Some(target);
                return SyncAction::Seek {
                    target,
                    epoch: self.epoch,
                    play_after: false,
                };
            }

            let anchor = self.last_paused_seek_pos.unwrap_or(target);
            if (target.as_f64() - anchor.as_f64()).abs() >= scrub_thresh {
                self.epoch = self.epoch.next();
                self.last_paused_seek_pos = Some(target);
                return SyncAction::Seek {
                    target,
                    epoch: self.epoch,
                    play_after: false,
                };
            }

            return SyncAction::Paused {
                position: target,
                epoch: self.epoch,
            };
        }

        // Warm resume: playback restarts where the last pause landed, so no seek is needed.
        let warm_resume = !self.was_playing
            && !self.in_preroll
            && !self.needs_initial_seek
            && self
                .last_paused_seek_pos
                .is_some_and(|p| (target.as_f64() - p.as_f64()).abs() < scrub_thresh);
        if warm_resume {
            self.was_playing = true;
            self.last_paused_seek_pos = None;
            self.expected_daw_pos = Some(target.saturating_add(block_dt));
            return SyncAction::ContinuePlaying {
                target,
                drift_sec: 0.0,
                epoch: self.epoch,
            };
        }

        let is_starting = !self.was_playing || self.in_preroll || self.needs_initial_seek;
        let drift_sec = self
            .expected_daw_pos
            .map_or(0.0, |expected| target.delta_from(expected));

        let discontinuity = self.expected_daw_pos.is_none_or(|_| {
            drift_sec < -BACKWARD_DISCONTINUITY_EPSILON_SEC || drift_sec.abs() > hard_thresh
        });

        let loop_wrapped = transport.loop_range.is_some_and(|loop_range| {
            self.expected_daw_pos
                .is_some_and(|prev| prev >= loop_range.end() && target < prev)
        });

        if is_starting || discontinuity || loop_wrapped {
            self.epoch = self.epoch.next();
            self.was_playing = true;
            self.in_preroll = false;
            self.needs_initial_seek = false;
            self.last_paused_seek_pos = None;
            self.expected_daw_pos = Some(target.saturating_add(block_dt));
            return SyncAction::Seek {
                target,
                epoch: self.epoch,
                play_after: true,
            };
        }

        self.expected_daw_pos = Some(target.saturating_add(block_dt));
        SyncAction::ContinuePlaying {
            target,
            drift_sec,
            epoch: self.epoch,
        }
    }

    fn update_free_play(&mut self, sample_rate: SampleRate, block_frames: u32) -> SyncAction {
        if !self.free_play_playing {
            if self.free_play_needs_seek {
                self.free_play_needs_seek = false;
                return SyncAction::Seek {
                    target: self.free_play_pos,
                    epoch: self.epoch,
                    play_after: false,
                };
            }
            return SyncAction::Paused {
                position: self.free_play_pos,
                epoch: self.epoch,
            };
        }

        let block_dt = sample_rate.frames_to_seconds(block_frames);
        let cur = self.free_play_pos;
        let (eff_start, eff_end) = self.effective_free_play_bounds();
        if let Some(end_bound) = eff_end {
            let next = cur.saturating_add(block_dt);
            if cur >= end_bound || next >= end_bound {
                if self.free_play_loop && end_bound > eff_start {
                    self.free_play_pos = eff_start;
                    self.free_play_needs_seek = false;
                    self.epoch = self.epoch.next();
                    return SyncAction::Seek {
                        target: eff_start,
                        epoch: self.epoch,
                        play_after: true,
                    };
                }
                self.free_play_playing = false;
                self.free_play_pos = end_bound;
                self.free_play_needs_seek = false;
                self.epoch = self.epoch.next();
                return SyncAction::Paused {
                    position: end_bound,
                    epoch: self.epoch,
                };
            }
            self.free_play_pos = next;
        } else {
            self.free_play_pos = cur.saturating_add(block_dt);
        }

        if self.free_play_needs_seek {
            self.free_play_needs_seek = false;
            return SyncAction::Seek {
                target: cur,
                epoch: self.epoch,
                play_after: true,
            };
        }

        SyncAction::ContinuePlaying {
            target: cur,
            drift_sec: 0.0,
            epoch: self.epoch,
        }
    }

    fn enter_preroll(&mut self) -> SyncAction {
        if !self.in_preroll && (self.was_playing || !self.needs_initial_seek) {
            self.epoch = self.epoch.next();
        }
        self.in_preroll = true;
        self.was_playing = false;
        self.expected_daw_pos = None;
        self.last_paused_seek_pos = None;
        SyncAction::HoldPreRoll { epoch: self.epoch }
    }

    fn effective_free_play_bounds(&self) -> (Seconds, Option<Seconds>) {
        let eff_end = match (self.free_play_end, self.media_duration) {
            (Some(e), Some(dur)) => Some(e.clamp_to_duration(dur)),
            (Some(e), None) => Some(e),
            (None, dur) => dur,
        };
        let eff_start = match eff_end {
            Some(end) => clamp_start_against_end(self.free_play_start, end),
            None => self.free_play_start,
        };
        (eff_start, eff_end)
    }

    fn current_free_play_noop_action(&self) -> SyncAction {
        if self.mode == PlaybackMode::FreePlay && self.free_play_playing {
            SyncAction::ContinuePlaying {
                target: self.free_play_pos,
                drift_sec: 0.0,
                epoch: self.epoch,
            }
        } else {
            SyncAction::Paused {
                position: self.free_play_pos,
                epoch: self.epoch,
            }
        }
    }

    fn clamp_to_media_duration(&self, pos: Seconds) -> Seconds {
        match self.media_duration {
            Some(dur) => pos.clamp_to_duration(dur),
            None => pos,
        }
    }
}

fn clamp_start_against_end(start: Seconds, end: Seconds) -> Seconds {
    if end.as_f64() > MIN_FREE_PLAY_TRIM_SPAN_SEC {
        let max_start = Seconds::clamped(end.as_f64() - MIN_FREE_PLAY_TRIM_SPAN_SEC);
        if start > max_start { max_start } else { start }
    } else {
        Seconds::ZERO
    }
}

impl Default for SyncController {
    fn default() -> Self {
        Self::new(SyncConfig::default())
    }
}
