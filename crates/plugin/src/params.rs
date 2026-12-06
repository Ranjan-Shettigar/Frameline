//! Automatable plugin parameters and persisted DAW project state.

use nice_plug::params::persist::PersistentField;
use nice_plug::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use video_player_sync::PlaybackMode;

/// Minimum allowed logical editor width in pixels.
pub const MIN_EDITOR_WIDTH: f32 = 240.0;
/// Maximum allowed logical editor width in pixels.
pub const MAX_EDITOR_WIDTH: f32 = 3840.0;
/// Minimum allowed logical editor height in pixels.
pub const MIN_EDITOR_HEIGHT: f32 = 150.0;
/// Maximum allowed logical editor height in pixels.
pub const MAX_EDITOR_HEIGHT: f32 = 2160.0;

/// Default logical editor width when no persisted editor size exists.
pub const DEFAULT_EDITOR_WIDTH: f32 = 800.0;
/// Default logical editor height when no persisted editor size exists.
pub const DEFAULT_EDITOR_HEIGHT: f32 = 500.0;

/// Sanitizes non-finite or out-of-range persisted editor dimensions into valid bounds.
pub fn sanitize_editor_size(width: f32, height: f32) -> (f32, f32) {
    let w = if width.is_finite() {
        width
    } else {
        DEFAULT_EDITOR_WIDTH
    }
    .clamp(MIN_EDITOR_WIDTH, MAX_EDITOR_WIDTH);
    let h = if height.is_finite() {
        height
    } else {
        DEFAULT_EDITOR_HEIGHT
    }
    .clamp(MIN_EDITOR_HEIGHT, MAX_EDITOR_HEIGHT);
    (w, h)
}

/// Persisted video file path tracking DAW `setState` restore generations separately from UI edits.
pub struct PersistedVideoPath {
    path: parking_lot::RwLock<Option<String>>,
    restore_gen: AtomicU64,
}

impl PersistedVideoPath {
    /// Creates an empty persisted video path at restore generation `0`.
    pub fn new() -> Self {
        Self {
            path: parking_lot::RwLock::new(None),
            restore_gen: AtomicU64::new(0),
        }
    }

    /// Returns a clone of the current persisted path (non-RT).
    pub fn get(&self) -> Option<String> {
        self.path.read().clone()
    }

    /// Updates the stored path from local UI actions without bumping `restore_gen`.
    pub fn set_local(&self, value: Option<String>) {
        *self.path.write() = value;
    }

    /// Returns the monotonic DAW restore generation counter (RT-safe).
    #[inline]
    pub fn restore_gen(&self) -> u64 {
        self.restore_gen.load(Ordering::Acquire)
    }
}

impl Default for PersistedVideoPath {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> PersistentField<'a, Option<String>> for PersistedVideoPath {
    fn set(&self, new_value: Option<String>) {
        *self.path.write() = new_value;
        self.restore_gen.fetch_add(1, Ordering::AcqRel);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&Option<String>) -> R,
    {
        let guard = self.path.read();
        f(&guard)
    }
}

/// Persisted logical editor dimensions tracking DAW `setState` restore generations.
pub struct PersistedEditorSize {
    size: parking_lot::Mutex<(f32, f32)>,
    restore_gen: AtomicU64,
}

impl PersistedEditorSize {
    /// Creates a persisted editor size clamped to valid bounds at restore generation `0`.
    pub fn new(width: f32, height: f32) -> Self {
        Self {
            size: parking_lot::Mutex::new(sanitize_editor_size(width, height)),
            restore_gen: AtomicU64::new(0),
        }
    }

    /// Returns the current sanitized logical `(width, height)`.
    pub fn get(&self) -> (f32, f32) {
        *self.size.lock()
    }

    /// Updates the size from local UI resize events without bumping `restore_gen`.
    pub fn set_local(&self, width: f32, height: f32) {
        *self.size.lock() = sanitize_editor_size(width, height);
    }

    /// Returns the monotonic DAW restore generation counter.
    #[inline]
    pub fn restore_gen(&self) -> u64 {
        self.restore_gen.load(Ordering::Acquire)
    }
}

impl Default for PersistedEditorSize {
    fn default() -> Self {
        Self::new(DEFAULT_EDITOR_WIDTH, DEFAULT_EDITOR_HEIGHT)
    }
}

impl<'a> PersistentField<'a, (f32, f32)> for PersistedEditorSize {
    fn set(&self, new_value: (f32, f32)) {
        *self.size.lock() = sanitize_editor_size(new_value.0, new_value.1);
        self.restore_gen.fetch_add(1, Ordering::AcqRel);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&(f32, f32)) -> R,
    {
        let guard = self.size.lock();
        f(&guard)
    }
}

/// Validated persisted Free-Play trim range `(start_sec, Option<end_sec>)`.
///
/// Uses a wait-free seqlock so the real-time audio thread reads consistent bounds without locking.
pub struct PersistedTrimRange {
    seq: AtomicU64,
    write_lock: parking_lot::Mutex<()>,
    has_range: AtomicBool,
    start_bits: AtomicU64,
    has_end: AtomicBool,
    end_bits: AtomicU64,
    restore_gen: AtomicU64,
}

impl PersistedTrimRange {
    /// Creates an empty persisted trim range at restore generation `0`.
    pub fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            write_lock: parking_lot::Mutex::new(()),
            has_range: AtomicBool::new(false),
            start_bits: AtomicU64::new(0.0_f64.to_bits()),
            has_end: AtomicBool::new(false),
            end_bits: AtomicU64::new(0.0_f64.to_bits()),
            restore_gen: AtomicU64::new(0),
        }
    }

    fn sanitize(range: Option<(f64, Option<f64>)>) -> Option<(f64, Option<f64>)> {
        let (raw_start, raw_end) = range?;
        let start = if raw_start.is_finite() && raw_start >= 0.0 {
            if raw_start == 0.0 { 0.0 } else { raw_start }
        } else {
            0.0
        };
        let end = raw_end
            .filter(|e| e.is_finite() && *e >= 0.0)
            .map(|e| if e == 0.0 { 0.0 } else { e })
            .map(|e| e.max(start));
        Some((start, end))
    }

    fn write_atomic(&self, sanitized: Option<(f64, Option<f64>)>) {
        let _write_guard = self.write_lock.lock();
        // Odd sequence signals a concurrent write; `Release` fence publishes payload before even close.
        self.seq.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        match sanitized {
            Some((start, Some(end))) => {
                self.start_bits.store(start.to_bits(), Ordering::Relaxed);
                self.end_bits.store(end.to_bits(), Ordering::Relaxed);
                self.has_end.store(true, Ordering::Relaxed);
                self.has_range.store(true, Ordering::Relaxed);
            }
            Some((start, None)) => {
                self.start_bits.store(start.to_bits(), Ordering::Relaxed);
                self.end_bits.store(0.0_f64.to_bits(), Ordering::Relaxed);
                self.has_end.store(false, Ordering::Relaxed);
                self.has_range.store(true, Ordering::Relaxed);
            }
            None => {
                self.start_bits.store(0.0_f64.to_bits(), Ordering::Relaxed);
                self.end_bits.store(0.0_f64.to_bits(), Ordering::Relaxed);
                self.has_end.store(false, Ordering::Relaxed);
                self.has_range.store(false, Ordering::Relaxed);
            }
        }
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// Reads the stored `(start_sec, Option<end_sec>)` consistently via lock-free seqlock (RT-safe).
    pub fn get(&self) -> Option<(f64, Option<f64>)> {
        for _ in 0..16 {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let has_range = self.has_range.load(Ordering::Relaxed);
            let start = f64::from_bits(self.start_bits.load(Ordering::Relaxed));
            let has_end = self.has_end.load(Ordering::Relaxed);
            let end = f64::from_bits(self.end_bits.load(Ordering::Relaxed));
            std::sync::atomic::fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Relaxed);
            if s1 == s2 {
                if !has_range {
                    return None;
                }
                return Some((start, has_end.then_some(end)));
            }
        }
        None
    }

    /// Updates the trim range from local UI interaction without bumping `restore_gen`.
    pub fn set_local(&self, range: Option<(f64, Option<f64>)>) {
        self.write_atomic(Self::sanitize(range));
    }

    /// Returns the monotonic DAW restore generation counter (RT-safe).
    #[inline]
    pub fn restore_gen(&self) -> u64 {
        self.restore_gen.load(Ordering::Acquire)
    }
}

impl Default for PersistedTrimRange {
    fn default() -> Self {
        Self::new()
    }
}

impl<'a> PersistentField<'a, Option<(f64, Option<f64>)>> for PersistedTrimRange {
    fn set(&self, new_value: Option<(f64, Option<f64>)>) {
        self.write_atomic(Self::sanitize(new_value));
        self.restore_gen.fetch_add(1, Ordering::AcqRel);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&Option<(f64, Option<f64>)>) -> R,
    {
        let current = self.get();
        f(&current)
    }
}

/// Parameter-friendly enum mirroring [`PlaybackMode`] for host automation and state persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Enum)]
pub enum PlaybackModeParam {
    /// Lock video and audio to the DAW timeline transport.
    #[default]
    #[id = "daw-sync"]
    #[name = "DAW Sync"]
    DawSync,
    /// Detach from DAW transport for manual playback and scrubbing inside the plugin UI.
    #[id = "free-play"]
    #[name = "Free-Play"]
    FreePlay,
}

impl From<PlaybackModeParam> for PlaybackMode {
    fn from(value: PlaybackModeParam) -> Self {
        match value {
            PlaybackModeParam::DawSync => PlaybackMode::DawSync,
            PlaybackModeParam::FreePlay => PlaybackMode::FreePlay,
        }
    }
}

impl From<PlaybackMode> for PlaybackModeParam {
    fn from(value: PlaybackMode) -> Self {
        match value {
            PlaybackMode::DawSync => PlaybackModeParam::DawSync,
            PlaybackMode::FreePlay => PlaybackModeParam::FreePlay,
        }
    }
}

/// Plugin parameters and non-automatable project state persisted by the DAW.
#[derive(Params)]
pub struct VideoPlayerParams {
    /// Selects DAW Timeline Sync vs. manual Free-Play mode.
    #[id = "mode"]
    pub mode: EnumParam<PlaybackModeParam>,

    /// Output level applied to decoded embedded video audio (`-60.0` to `+12.0` dB).
    #[id = "video_gain"]
    pub video_gain_db: FloatParam,

    /// Mutes embedded video audio output cleanly when `true`.
    #[id = "video_mute"]
    pub video_mute: BoolParam,

    /// Loops Free-Play playback cleanly at media EOF when `true`.
    #[id = "free_play_loop"]
    pub free_play_loop: BoolParam,

    /// Last opened video file path persisted across DAW project save/reload.
    #[persist = "video_path"]
    pub video_path: PersistedVideoPath,

    /// Last editor logical size persisted across DAW project save/reload.
    #[persist = "editor_size"]
    pub editor_size: PersistedEditorSize,

    /// Free-Play Start/End trim range persisted across DAW project save/reload.
    #[persist = "free_play_trim"]
    pub free_play_trim: PersistedTrimRange,
}

impl Default for VideoPlayerParams {
    fn default() -> Self {
        Self {
            mode: EnumParam::new("Playback Mode", PlaybackModeParam::DawSync),
            video_gain_db: FloatParam::new(
                "Video Gain",
                0.0,
                FloatRange::Linear {
                    min: -60.0,
                    max: 12.0,
                },
            )
            .with_smoother(SmoothingStyle::Linear(10.0))
            .with_unit(" dB")
            .with_value_to_string(formatters::v2s_f32_rounded(1)),
            video_mute: BoolParam::new("Video Mute", false),
            free_play_loop: BoolParam::new("Free-Play Loop", false),
            video_path: PersistedVideoPath::new(),
            editor_size: PersistedEditorSize::default(),
            free_play_trim: PersistedTrimRange::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_fields_roundtrip_track_restore_gen_and_clamp_bounds() {
        let src = VideoPlayerParams::default();
        src.video_path
            .set_local(Some("C:\\clips\\sample.mp4".to_string()));
        src.editor_size.set_local(1280.0, 800.0);

        // Local UI edits must not bump restore_gen.
        assert_eq!(src.video_path.restore_gen(), 0);
        assert_eq!(src.editor_size.restore_gen(), 0);

        let serialized = src.serialize_fields();
        assert_eq!(
            serialized.get("video_path").map(String::as_str),
            Some("\"C:\\\\clips\\\\sample.mp4\"")
        );
        assert_eq!(
            serialized.get("editor_size").map(String::as_str),
            Some("[1280.0,800.0]")
        );

        let dst = VideoPlayerParams::default();
        dst.deserialize_fields(&serialized);
        assert_eq!(dst.video_path.restore_gen(), 1);
        assert_eq!(dst.editor_size.restore_gen(), 1);
        assert_eq!(
            dst.video_path.get().as_deref(),
            Some("C:\\clips\\sample.mp4")
        );
        assert_eq!(dst.editor_size.get(), (1280.0, 800.0));

        // Non-finite and out-of-bounds values sanitize safely.
        assert_eq!(
            sanitize_editor_size(f32::NAN, f32::INFINITY),
            (DEFAULT_EDITOR_WIDTH, DEFAULT_EDITOR_HEIGHT)
        );
        dst.editor_size.set((100.0, 9999.0));
        assert_eq!(dst.editor_size.restore_gen(), 2);
        assert_eq!(dst.editor_size.get(), (MIN_EDITOR_WIDTH, MAX_EDITOR_HEIGHT));

        // Trim range persists across DAW state restore and rejects non-finite/inverted bounds.
        src.free_play_trim.set_local(Some((1.5, Some(4.25))));
        assert_eq!(src.free_play_trim.restore_gen(), 0);
        let serialized_trim = src.serialize_fields();
        let dst_trim = VideoPlayerParams::default();
        dst_trim.deserialize_fields(&serialized_trim);
        assert_eq!(dst_trim.free_play_trim.restore_gen(), 1);
        assert_eq!(dst_trim.free_play_trim.get(), Some((1.5, Some(4.25))));

        dst_trim.free_play_trim.set(Some((10.0, Some(3.0))));
        assert_eq!(dst_trim.free_play_trim.get(), Some((10.0, Some(10.0))));
    }

    #[test]
    fn persisted_trim_range_seqlock_never_exposes_torn_reads() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool as StdAtomicBool;

        let trim = Arc::new(PersistedTrimRange::new());
        let done = Arc::new(StdAtomicBool::new(false));

        let mut readers = Vec::new();
        for _ in 0..2 {
            let t = Arc::clone(&trim);
            let d = Arc::clone(&done);
            readers.push(std::thread::spawn(move || {
                while !d.load(Ordering::Relaxed) {
                    if let Some((start, end_opt)) = t.get() {
                        assert!(start >= 0.0 && start.is_finite());
                        if let Some(end) = end_opt {
                            assert!(
                                (end - (start + 2.5)).abs() < 1e-9,
                                "observed torn trim read: start={start}, end={end}"
                            );
                        }
                    }
                }
            }));
        }

        for step in 0..20_000_u32 {
            let s = f64::from(step) * 0.01;
            match step % 3 {
                0 => trim.set_local(Some((s, Some(s + 2.5)))),
                1 => trim.set_local(Some((s, None))),
                _ => trim.set_local(None),
            }
        }

        done.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().expect("reader thread joined");
        }
    }
}
