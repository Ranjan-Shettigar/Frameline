//! Validated time, sample-rate, sample-position, loop, and epoch primitives.

use std::cmp::Ordering;
use std::num::{NonZeroU32, NonZeroU64};

/// Non-negative, finite media timestamp or duration in seconds.
///
/// Constructing via [`Seconds::new`] or [`Seconds::clamped`] guarantees that
/// the inner value is finite, non-negative, and normalized (no `-0.0`).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Seconds(f64);

impl Seconds {
    /// Zero seconds (`0.0`).
    pub const ZERO: Self = Self(0.0);

    /// Creates a `Seconds` value if `secs` is finite and non-negative.
    pub fn new(secs: f64) -> Option<Self> {
        if secs.is_finite() && secs >= 0.0 {
            Some(Self(if secs == 0.0 { 0.0 } else { secs }))
        } else {
            None
        }
    }

    /// Creates a `Seconds` value, clamping negative or non-finite inputs to [`Self::ZERO`].
    pub fn clamped(secs: f64) -> Self {
        Self::new(secs).unwrap_or(Self::ZERO)
    }

    /// Returns the underlying value in seconds.
    #[inline]
    pub const fn as_f64(self) -> f64 {
        self.0
    }

    /// Returns the signed elapsed seconds from `earlier` to `self` (`self - earlier`).
    #[inline]
    pub fn delta_from(self, earlier: Self) -> f64 {
        self.0 - earlier.0
    }

    /// Adds a signed delta in seconds, clamping below zero and ignoring non-finite deltas.
    #[inline]
    pub fn saturating_add(self, delta_sec: f64) -> Self {
        if !delta_sec.is_finite() {
            return self;
        }
        Self::clamped(self.0 + delta_sec)
    }

    /// Clamps this position so it does not exceed `duration`.
    #[inline]
    pub fn clamp_to_duration(self, duration: Self) -> Self {
        if self.0 > duration.0 { duration } else { self }
    }
}

impl Eq for Seconds {}

impl Ord for Seconds {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl PartialOrd for Seconds {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Signed DAW timeline position in audio samples (negative values represent pre-roll).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SamplePos(i64);

impl SamplePos {
    /// Wraps a raw signed sample offset.
    #[inline]
    pub const fn new(samples: i64) -> Self {
        Self(samples)
    }

    /// Returns the raw signed sample offset.
    #[inline]
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    /// Returns `true` when the timeline position is in negative pre-roll.
    #[inline]
    pub const fn is_preroll(self) -> bool {
        self.0 < 0
    }

    /// Converts non-negative sample positions to [`Seconds`], returning `None` in pre-roll.
    #[inline]
    pub fn to_seconds(self, rate: SampleRate) -> Option<Seconds> {
        if self.0 < 0 {
            None
        } else {
            Seconds::new(self.to_signed_seconds(rate))
        }
    }

    /// Converts any sample offset (including negative pre-roll) to signed seconds.
    #[inline]
    pub fn to_signed_seconds(self, rate: SampleRate) -> f64 {
        self.0 as f64 / rate.as_f64()
    }

    /// Advances the sample position by `frames`, saturating at `i64::MAX`.
    #[inline]
    pub const fn advance(self, frames: u32) -> Self {
        Self(self.0.saturating_add(frames as i64))
    }
}

/// Validated non-zero audio sample rate in Hertz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SampleRate(NonZeroU32);

impl SampleRate {
    /// Creates a `SampleRate` from an integer Hz value, returning `None` for `0`.
    #[inline]
    pub const fn new(hz: u32) -> Option<Self> {
        match NonZeroU32::new(hz) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Converts a floating-point host sample rate to `SampleRate`, rejecting non-positive or non-finite values.
    pub fn from_f32(hz: f32) -> Option<Self> {
        if !hz.is_finite() || hz <= 0.0 {
            return None;
        }
        let rounded = f64::from(hz).round();
        if !rounded.is_finite() || rounded < 1.0 || rounded > f64::from(u32::MAX) {
            return None;
        }
        Self::new(rounded as u32)
    }

    /// Returns the integer sample rate in Hertz.
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self.0.get()
    }

    /// Returns the sample rate in Hertz as `f64`.
    #[inline]
    pub const fn as_f64(self) -> f64 {
        self.0.get() as f64
    }

    /// Converts `frames` samples into seconds at this sample rate.
    #[inline]
    pub fn frames_to_seconds(self, frames: u32) -> f64 {
        f64::from(frames) / self.as_f64()
    }
}

/// Non-zero generation tag incremented on every seek, loop wrap, mode switch, or file load.
///
/// Reserving `0` for uninitialized atomic sentinels lets lock-free queues distinguish
/// initialized epochs from unset atomic defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimelineEpoch(NonZeroU64);

impl TimelineEpoch {
    /// Initial valid epoch (`1`).
    pub const INITIAL: Self = Self(NonZeroU64::MIN);

    /// Wraps a non-zero epoch value.
    #[inline]
    pub const fn new(epoch: NonZeroU64) -> Self {
        Self(epoch)
    }

    /// Wraps a raw `u64`, returning `None` when `raw == 0`.
    #[inline]
    pub const fn from_raw(raw: u64) -> Option<Self> {
        match NonZeroU64::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Returns the next valid epoch, wrapping past `0` back to `1` on overflow.
    #[inline]
    pub const fn next(self) -> Self {
        match self.0.checked_add(1) {
            Some(next) => Self(next),
            None => Self::INITIAL,
        }
    }

    /// Returns the underlying non-zero `u64` identifier.
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0.get()
    }
}

impl Default for TimelineEpoch {
    fn default() -> Self {
        Self::INITIAL
    }
}

/// Validated half-open `[start, end)` DAW loop range in seconds where `end > start`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoopRange {
    start: Seconds,
    end: Seconds,
}

impl LoopRange {
    /// Creates a `LoopRange` if `end > start`.
    #[inline]
    pub fn new(start: Seconds, end: Seconds) -> Option<Self> {
        (end > start).then_some(Self { start, end })
    }

    /// Loop start timestamp (inclusive).
    #[inline]
    pub const fn start(self) -> Seconds {
        self.start
    }

    /// Loop end timestamp (exclusive).
    #[inline]
    pub const fn end(self) -> Seconds {
        self.end
    }

    /// Duration of the loop region in seconds.
    #[inline]
    pub fn duration_secs(self) -> f64 {
        self.end.delta_from(self.start)
    }

    /// Returns `true` if `pos` lies inside `[start, end)`.
    #[inline]
    pub fn contains(self, pos: Seconds) -> bool {
        pos >= self.start && pos < self.end
    }
}
