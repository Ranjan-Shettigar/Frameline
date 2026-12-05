//! Real-time-safe stereo output engine for decoded embedded video audio.

use nice_plug::prelude::*;
use video_player_media::AudioFrame;
use video_player_sync::{SampleRate, TimelineEpoch};

const DECLICK_TIME_SEC: f64 = 0.005;
const FLOOR_SILENCE_DB: f32 = -59.99;
const MAX_PER_SAMPLE_EPOCH_SKIP: usize = 32;

/// Lock-free, allocation-free stereo output stage consuming [`AudioFrame`]s from `rtrb`.
#[derive(Debug, Clone)]
pub struct AudioOutputEngine {
    ramp_step: f32,
    ramp_gain: f32,
    last_l: f32,
    last_r: f32,
}

impl AudioOutputEngine {
    /// Creates an output engine configured for `48_000` Hz until [`Self::configure`] is called.
    pub fn new() -> Self {
        let mut engine = Self {
            ramp_step: 1.0,
            ramp_gain: 0.0,
            last_l: 0.0,
            last_r: 0.0,
        };
        if let Some(rate) = SampleRate::new(48_000) {
            engine.configure(rate);
        }
        engine
    }

    /// Updates internal ~5 ms de-click ramp coefficient for `sample_rate`.
    pub fn configure(&mut self, sample_rate: SampleRate) {
        let step = 1.0 / (DECLICK_TIME_SEC * sample_rate.as_f64());
        self.ramp_step = (step as f32).clamp(1e-6, 1.0);
    }

    /// Resets de-click envelope and held tail samples in an RT-safe manner.
    pub fn reset(&mut self) {
        self.ramp_gain = 0.0;
        self.last_l = 0.0;
        self.last_r = 0.0;
    }

    /// Overwrites `buffer` channels with decoded video audio (or `0.0` silence).
    ///
    /// Strictly zero-allocation and lock-free.
    pub fn render_buffer(
        &mut self,
        buffer: &mut Buffer,
        audio_rx: Option<&mut rtrb::Consumer<AudioFrame>>,
        active_epoch: TimelineEpoch,
        should_play_audio: bool,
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
                    gain_param,
                    muted,
                );
                for ch in extra {
                    ch.fill(0.0);
                }
            }
            [out_mono] => {
                // Mono fallback if a host ever negotiates 1 output channel.
                self.render_mono(
                    out_mono,
                    audio_rx,
                    active_epoch,
                    should_play_audio,
                    gain_param,
                    muted,
                );
            }
            [] => {}
        }
    }

    /// Overwrites `out_l` and `out_r` with resampled video audio or `0.0` silence.
    ///
    /// Drains stale-epoch samples, keeps consuming active-epoch samples while
    /// muted so timeline alignment stays intact, applies smoothed `gain_param`,
    /// and applies a ~5 ms linear de-click fade on start, mute, pause, seek,
    /// and underrun.
    #[allow(clippy::too_many_arguments)]
    pub fn render_stereo(
        &mut self,
        out_l: &mut [f32],
        out_r: &mut [f32],
        mut audio_rx: Option<&mut rtrb::Consumer<AudioFrame>>,
        active_epoch: TimelineEpoch,
        should_play_audio: bool,
        gain_param: &FloatParam,
        muted: bool,
    ) {
        let len = out_l.len().min(out_r.len());
        let epoch_raw = active_epoch.as_u64();

        if let Some(rx) = audio_rx.as_deref_mut() {
            drain_stale_prefix(rx, epoch_raw);
        }

        for i in 0..len {
            let lin_gain = next_linear_gain(gain_param);
            let next_frame = if should_play_audio {
                audio_rx
                    .as_deref_mut()
                    .and_then(|rx| pop_matching_epoch(rx, epoch_raw))
            } else {
                None
            };

            let (l, r) = self.step_frame(next_frame, muted, lin_gain);
            out_l[i] = l;
            out_r[i] = r;
        }
    }

    fn render_mono(
        &mut self,
        out_mono: &mut [f32],
        mut audio_rx: Option<&mut rtrb::Consumer<AudioFrame>>,
        active_epoch: TimelineEpoch,
        should_play_audio: bool,
        gain_param: &FloatParam,
        muted: bool,
    ) {
        let epoch_raw = active_epoch.as_u64();
        if let Some(rx) = audio_rx.as_deref_mut() {
            drain_stale_prefix(rx, epoch_raw);
        }

        for sample in out_mono.iter_mut() {
            let lin_gain = next_linear_gain(gain_param);
            let next_frame = if should_play_audio {
                audio_rx
                    .as_deref_mut()
                    .and_then(|rx| pop_matching_epoch(rx, epoch_raw))
            } else {
                None
            };

            let (l, r) = self.step_frame(next_frame, muted, lin_gain);
            *sample = 0.5 * (l + r);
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

fn pop_matching_epoch(
    rx: &mut rtrb::Consumer<AudioFrame>,
    active_epoch: u64,
) -> Option<AudioFrame> {
    for _ in 0..MAX_PER_SAMPLE_EPOCH_SKIP {
        match rx.peek() {
            Ok(frame) if frame.epoch == active_epoch => return rx.pop().ok(),
            Ok(_) => {
                let _ = rx.pop();
            }
            Err(_) => return None,
        }
    }
    None
}
