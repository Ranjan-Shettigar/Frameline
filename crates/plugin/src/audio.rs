//! Real-time-safe stereo output engine for decoded embedded video audio.

use nice_plug::prelude::*;
use video_player_media::AudioFrame;
use video_player_sync::{SampleRate, TimelineEpoch};

const DECLICK_TIME_SEC: f64 = 0.005;
const SYNC_TOLERANCE_SEC: f64 = 0.025;
/// Small lookahead jitter tolerance (samples) so minor DAW PPQ rounding never triggers a glitch,
/// while future audio (`> 4` samples ahead) waits cleanly until the timeline reaches it.
const FUTURE_JITTER_TOLERANCE_SAMPLES: i64 = 4;
const FLOOR_SILENCE_DB: f32 = -59.99;
const MAX_PER_SAMPLE_EPOCH_SKIP: usize = 32;
const MAX_BLOCK_FAST_FORWARD: usize = 32_768;
/// Frames that must be queued again after an underrun before audio fades back in.
const REBUFFER_MIN_FRAMES: usize = 128;
/// Peak level at sample 0 considered a clean zero-crossing start not needing a fade-in ramp.
const CLEAN_START_ZERO_CROSSING_THRESHOLD: f32 = 0.02;

/// Outcome of looking for the next audio frame due at a given timeline sample.
enum NextFrame {
    /// A frame whose timestamp matches the timeline.
    Frame(AudioFrame),
    /// The next frame is still in the future; hold it and output silence.
    NotYet,
    /// The ring has no more frames (underrun).
    Empty,
}

/// Lock-free, allocation-free stereo output stage consuming [`AudioFrame`]s from `rtrb`.
#[derive(Debug, Clone)]
pub struct AudioOutputEngine {
    ramp_step: f32,
    ramp_gain: f32,
    last_l: f32,
    last_r: f32,
    sync_tolerance_samples: i64,
    rebuffer_pending: bool,
    offline_mode: bool,
    was_muted: bool,
    last_epoch: u64,
}

impl AudioOutputEngine {
    /// Creates an output engine configured for `48_000` Hz until [`Self::configure`] is called.
    pub fn new() -> Self {
        let mut engine = Self {
            ramp_step: 1.0,
            ramp_gain: 0.0,
            last_l: 0.0,
            last_r: 0.0,
            sync_tolerance_samples: 1_200,
            rebuffer_pending: false,
            offline_mode: false,
            was_muted: false,
            last_epoch: 0,
        };
        if let Some(rate) = SampleRate::new(48_000) {
            engine.configure(rate);
        }
        engine
    }

    /// Configures whether the engine is rendering in offline DAW bounce mode.
    pub fn set_offline_mode(&mut self, offline: bool) {
        self.offline_mode = offline;
    }

    /// Returns the timeline sample-alignment tolerance window for the configured sample rate.
    #[inline]
    pub fn sync_tolerance_samples(&self) -> i64 {
        self.sync_tolerance_samples
    }

    /// Updates the ~5 ms de-click ramp and ~25 ms sync tolerance for `sample_rate`.
    pub fn configure(&mut self, sample_rate: SampleRate) {
        let step = 1.0 / (DECLICK_TIME_SEC * sample_rate.as_f64());
        self.ramp_step = (step as f32).clamp(1e-6, 1.0);
        self.sync_tolerance_samples =
            ((SYNC_TOLERANCE_SEC * sample_rate.as_f64()).round() as i64).max(1);
    }

    /// Resets de-click envelope and held tail samples in an RT-safe manner.
    pub fn reset(&mut self) {
        self.ramp_gain = 0.0;
        self.last_l = 0.0;
        self.last_r = 0.0;
        self.rebuffer_pending = false;
        self.was_muted = false;
        self.last_epoch = 0;
    }

    /// Overwrites `buffer` channels with decoded video audio (or `0.0` silence).
    ///
    /// `playhead_samples` is the timeline sample index of the first sample in `buffer`; frames
    /// are matched against it so audio can never drift or lag behind the timeline.
    ///
    /// Strictly zero-allocation and lock-free.
    #[allow(clippy::too_many_arguments)]
    pub fn render_buffer(
        &mut self,
        buffer: &mut Buffer,
        audio_rx: Option<&mut rtrb::Consumer<AudioFrame>>,
        active_epoch: TimelineEpoch,
        should_play_audio: bool,
        playhead_samples: i64,
        gain_param: &FloatParam,
        muted: bool,
    ) {
        let channels = buffer.as_slice();
        match channels {
            [out_l, out_r, extra @ ..] => {
                self.render_stereo(
                    out_l,
                    out_r,
                    audio_rx,
                    active_epoch,
                    should_play_audio,
                    playhead_samples,
                    gain_param,
                    muted,
                );
                for ch in extra {
                    ch.fill(0.0);
                }
            }
            [out_mono] => {
                // Mono fallback if a host ever negotiates 1 output channel.
                self.render_into(
                    out_mono.len(),
                    audio_rx,
                    active_epoch,
                    should_play_audio,
                    playhead_samples,
                    gain_param,
                    muted,
                    |i, l, r| out_mono[i] = 0.5 * (l + r),
                );
            }
            [] => {}
        }
    }

    /// Overwrites `out_l` and `out_r` with resampled video audio or `0.0` silence.
    ///
    /// Drains stale-epoch samples, drops frames that fell behind the timeline, holds frames that
    /// are ahead of it, keeps consuming active-epoch samples while muted so timeline alignment
    /// stays intact, applies smoothed `gain_param`, and applies a ~5 ms linear de-click fade on
    /// start, mute, pause, seek, and underrun.
    #[allow(clippy::too_many_arguments)]
    pub fn render_stereo(
        &mut self,
        out_l: &mut [f32],
        out_r: &mut [f32],
        audio_rx: Option<&mut rtrb::Consumer<AudioFrame>>,
        active_epoch: TimelineEpoch,
        should_play_audio: bool,
        playhead_samples: i64,
        gain_param: &FloatParam,
        muted: bool,
    ) {
        let len = out_l.len().min(out_r.len());
        self.render_into(
            len,
            audio_rx,
            active_epoch,
            should_play_audio,
            playhead_samples,
            gain_param,
            muted,
            |i, l, r| {
                out_l[i] = l;
                out_r[i] = r;
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_into(
        &mut self,
        len: usize,
        mut audio_rx: Option<&mut rtrb::Consumer<AudioFrame>>,
        active_epoch: TimelineEpoch,
        should_play_audio: bool,
        playhead_samples: i64,
        gain_param: &FloatParam,
        muted: bool,
        mut write: impl FnMut(usize, f32, f32),
    ) {
        let epoch_raw = active_epoch.as_u64();
        if epoch_raw != self.last_epoch {
            self.last_epoch = epoch_raw;
            self.rebuffer_pending = false;
        }
        if !should_play_audio {
            self.rebuffer_pending = false;
        }

        if let Some(rx) = audio_rx.as_deref_mut() {
            drain_stale_prefix(rx, epoch_raw);
            if should_play_audio {
                let re_sync = self.rebuffer_pending || self.ramp_gain == 0.0;
                align_ring_to_playhead(
                    rx,
                    epoch_raw,
                    playhead_samples,
                    self.sync_tolerance_samples,
                    re_sync,
                );
                if self.rebuffer_pending && (muted || rx.slots() >= REBUFFER_MIN_FRAMES) {
                    self.rebuffer_pending = false;
                }
            }
        }

        for i in 0..len {
            let lin_gain = next_linear_gain(gain_param);
            let target_sample = playhead_samples.saturating_add(i as i64);
            let mut next_frame = None;
            if should_play_audio
                && !self.rebuffer_pending
                && let Some(rx) = audio_rx.as_deref_mut()
            {
                match pop_due_frame(
                    rx,
                    epoch_raw,
                    target_sample.saturating_sub(self.sync_tolerance_samples),
                    target_sample.saturating_add(FUTURE_JITTER_TOLERANCE_SAMPLES),
                ) {
                    NextFrame::Frame(frame) => next_frame = Some(frame),
                    NextFrame::NotYet => {}
                    NextFrame::Empty => {
                        if !muted && self.ramp_gain > 0.0 {
                            // Underrun: fade out and wait for the ring to refill.
                            self.rebuffer_pending = true;
                        }
                    }
                }
            }

            let bypass_fade_in = self.ramp_gain == 0.0
                && !self.rebuffer_pending
                && !muted
                && next_frame.is_some_and(|frame| {
                    (self.offline_mode && !self.was_muted)
                        || (target_sample == 0
                            && frame.l.abs().max(frame.r.abs())
                                < CLEAN_START_ZERO_CROSSING_THRESHOLD)
                });
            if bypass_fade_in {
                self.ramp_gain = 1.0;
            }

            let (l, r) = self.step_frame(next_frame, muted, lin_gain);
            self.was_muted = muted;
            write(i, l, r);
        }
    }

    #[inline]
    fn step_frame(
        &mut self,
        next_frame: Option<AudioFrame>,
        muted: bool,
        lin_gain: f32,
    ) -> (f32, f32) {
        match (!muted, next_frame) {
            (true, Some(frame)) => {
                self.ramp_gain = (self.ramp_gain + self.ramp_step).min(1.0);
                self.last_l = frame.l;
                self.last_r = frame.r;
                let scale = self.ramp_gain * lin_gain;
                (frame.l * scale, frame.r * scale)
            }
            _ => {
                if let Some(frame) = next_frame {
                    self.last_l = frame.l;
                    self.last_r = frame.r;
                }
                self.ramp_gain = (self.ramp_gain - self.ramp_step).max(0.0);
                if self.ramp_gain == 0.0 || lin_gain == 0.0 {
                    if self.ramp_gain == 0.0 {
                        self.last_l = 0.0;
                        self.last_r = 0.0;
                    }
                    (0.0, 0.0)
                } else {
                    let scale = self.ramp_gain * lin_gain;
                    (self.last_l * scale, self.last_r * scale)
                }
            }
        }
    }
}

#[inline]
fn next_linear_gain(gain_param: &FloatParam) -> f32 {
    let gain_db = gain_param.smoothed.next();
    if gain_db <= FLOOR_SILENCE_DB {
        0.0
    } else {
        util::db_to_gain_fast(gain_db)
    }
}

impl Default for AudioOutputEngine {
    fn default() -> Self {
        Self::new()
    }
}

fn drain_stale_prefix(rx: &mut rtrb::Consumer<AudioFrame>, active_epoch: u64) {
    let available = rx.slots();
    for _ in 0..available {
        match rx.peek() {
            Ok(frame) if frame.epoch != active_epoch => {
                let _ = rx.pop();
            }
            _ => break,
        }
    }
}

/// Drops active-epoch frames behind the tolerance window and, when starting or recovering
/// from silence with sufficient lookahead queued, aligns to exact `playhead_samples` (`0 ms` lag).
fn align_ring_to_playhead(
    rx: &mut rtrb::Consumer<AudioFrame>,
    active_epoch: u64,
    playhead_samples: i64,
    sync_tolerance_samples: i64,
    re_sync: bool,
) {
    let min_pts = playhead_samples.saturating_sub(sync_tolerance_samples);
    fast_forward_late(rx, active_epoch, min_pts);

    if re_sync
        && let Ok(head) = rx.peek()
        && head.epoch == active_epoch
        && head.pts_samples < playhead_samples
    {
        let behind = (playhead_samples - head.pts_samples) as usize;
        if rx.slots() >= behind.saturating_add(REBUFFER_MIN_FRAMES) {
            fast_forward_late(rx, active_epoch, playhead_samples);
        }
    }
}

/// Drops active-epoch frames older than `min_pts_samples` so playback jumps onto the timeline.
fn fast_forward_late(rx: &mut rtrb::Consumer<AudioFrame>, active_epoch: u64, min_pts_samples: i64) {
    for _ in 0..MAX_BLOCK_FAST_FORWARD {
        match rx.peek() {
            Ok(frame) if frame.epoch == active_epoch && frame.pts_samples < min_pts_samples => {
                let _ = rx.pop();
            }
            _ => break,
        }
    }
}

/// Pops the next frame due at the current timeline sample.
///
/// Frames older than `min_pts_samples` are skipped, frames newer than `max_pts_samples` are held.
fn pop_due_frame(
    rx: &mut rtrb::Consumer<AudioFrame>,
    active_epoch: u64,
    min_pts_samples: i64,
    max_pts_samples: i64,
) -> NextFrame {
    for _ in 0..MAX_PER_SAMPLE_EPOCH_SKIP {
        match rx.peek() {
            Ok(frame) if frame.epoch != active_epoch || frame.pts_samples < min_pts_samples => {
                let _ = rx.pop();
            }
            Ok(frame) if frame.pts_samples > max_pts_samples => return NextFrame::NotYet,
            Ok(_) => {
                return match rx.pop() {
                    Ok(frame) => NextFrame::Frame(frame),
                    Err(_) => NextFrame::Empty,
                };
            }
            Err(_) => return NextFrame::Empty,
        }
    }
    NextFrame::NotYet
}
