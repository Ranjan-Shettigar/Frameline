#![forbid(unsafe_code)]

//! Deterministic timeline synchronization and validated domain units for `Video Player`.

pub mod sync;
pub mod units;

pub use sync::{
    FreePlayCommand, PlaybackMode, SyncAction, SyncConfig, SyncController, TransportSnapshot,
};
pub use units::{LoopRange, SamplePos, SampleRate, Seconds, TimelineEpoch};

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    fn rate_48k() -> SampleRate {
        SampleRate::new(48_000).expect("48000 is non-zero")
    }

    fn snap(playing: bool, pos_samples: Option<i64>) -> TransportSnapshot {
        TransportSnapshot {
            playing,
            pos_samples: pos_samples.map(SamplePos::new),
            pos_seconds_fallback: None,
            sample_rate: rate_48k(),
            loop_range: None,
        }
    }

    #[test]
    fn units_enforce_invariants() {
        assert_eq!(Seconds::new(f64::NAN), None);
        assert_eq!(Seconds::new(f64::INFINITY), None);
        assert_eq!(Seconds::new(-0.001), None);
        assert_eq!(Seconds::new(-0.0).map(Seconds::as_f64), Some(0.0));
        assert!(!Seconds::new(-0.0).unwrap().as_f64().is_sign_negative());
        assert_eq!(Seconds::clamped(-5.0), Seconds::ZERO);
        assert_eq!(Seconds::clamped(f64::NAN), Seconds::ZERO);
        assert_eq!(Seconds::clamped(f64::INFINITY), Seconds::ZERO);

        assert_eq!(SampleRate::new(0), None);
        assert_eq!(SampleRate::from_f32(0.0), None);
        assert_eq!(SampleRate::from_f32(-48_000.0), None);
        assert_eq!(SampleRate::from_f32(f32::NAN), None);
        assert_eq!(SampleRate::from_f32(f32::INFINITY), None);
        assert_eq!(SampleRate::from_f32(44_100.0).unwrap().as_u32(), 44_100);

        let r = rate_48k();
        assert!(SamplePos::new(-1).is_preroll());
        assert_eq!(SamplePos::new(-1).to_seconds(r), None);
        assert_eq!(SamplePos::new(48_000).to_seconds(r), Seconds::new(1.0));

        let s1 = Seconds::new(1.0).unwrap();
        let s2 = Seconds::new(2.0).unwrap();
        assert_eq!(LoopRange::new(s1, s1), None);
        assert_eq!(LoopRange::new(s2, s1), None);
        let lr = LoopRange::new(s1, s2).unwrap();
        assert!(lr.contains(s1));
        assert!(!lr.contains(s2));

        assert_eq!(TimelineEpoch::from_raw(0), None);
        let max = TimelineEpoch::new(NonZeroU64::new(u64::MAX).unwrap());
        assert_eq!(max.next(), TimelineEpoch::INITIAL);
    }

    #[test]
    fn variable_fl_studio_block_sizes_stay_contiguous_without_spurious_seeks() {
        let mut ctrl = SyncController::default();
        let blocks = [1_u32, 13, 17, 64, 127, 256, 512, 1024];
        let mut sample_cursor = 0_i64;

        let first = ctrl.update_block(snap(true, Some(sample_cursor)), blocks[0]);
        let initial_epoch = match first {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert_eq!(target, Seconds::ZERO);
                assert!(play_after);
                epoch
            }
            other => panic!("expected initial Seek, got {other:?}"),
        };
        sample_cursor += i64::from(blocks[0]);

        for &block in &blocks[1..] {
            let action = ctrl.update_block(snap(true, Some(sample_cursor)), block);
            match action {
                SyncAction::ContinuePlaying {
                    target,
                    drift_sec,
                    epoch,
                } => {
                    let expected = sample_cursor as f64 / 48_000.0;
                    assert!((target.as_f64() - expected).abs() < 1e-12);
                    assert!(drift_sec.abs() < 1e-9, "unexpected drift: {drift_sec}");
                    assert_eq!(epoch, initial_epoch);
                }
                other => panic!("unexpected action on contiguous block {block}: {other:?}"),
            }
            sample_cursor += i64::from(block);
        }
    }

    #[test]
    fn preroll_holds_and_transitions_cleanly_to_zero() {
        let mut ctrl = SyncController::default();

        let a1 = ctrl.update_block(snap(true, Some(-48_000)), 512);
        let e1 = match a1 {
            SyncAction::HoldPreRoll { epoch } => epoch,
            other => panic!("expected HoldPreRoll, got {other:?}"),
        };

        let a2 = ctrl.update_block(snap(true, Some(-24_000)), 512);
        assert_eq!(a2, SyncAction::HoldPreRoll { epoch: e1 });

        let a3 = ctrl.update_block(snap(true, Some(0)), 512);
        match a3 {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert_eq!(target, Seconds::ZERO);
                assert!(epoch > e1);
                assert!(play_after);
            }
            other => panic!("expected Seek at 0.0 after pre-roll, got {other:?}"),
        }
    }

    #[test]
    fn falls_back_to_pos_seconds_when_pos_samples_missing() {
        let mut ctrl = SyncController::default();
        let mut s = snap(true, None);
        s.pos_seconds_fallback = Some(2.5);

        match ctrl.update_block(s, 512) {
            SyncAction::Seek {
                target, play_after, ..
            } => {
                assert!((target.as_f64() - 2.5).abs() < 1e-12);
                assert!(play_after);
            }
            other => panic!("expected Seek using pos_seconds_fallback, got {other:?}"),
        }
    }

    #[test]
    fn stopped_playlist_scrubbing_uses_threshold_hysteresis() {
        let mut ctrl = SyncController::default();

        let e0 = match ctrl.update_block(snap(false, Some(48_000)), 512) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert!((target.as_f64() - 1.0).abs() < 1e-12);
                assert!(!play_after);
                epoch
            }
            other => panic!("expected initial paused Seek, got {other:?}"),
        };

        // 5 ms movement (< 15 ms threshold) stays Paused on same epoch.
        match ctrl.update_block(snap(false, Some(48_000 + 240)), 512) {
            SyncAction::Paused { epoch, .. } => assert_eq!(epoch, e0),
            other => panic!("expected Paused for small jitter, got {other:?}"),
        }

        // 20 ms scrub jump (>= 15 ms threshold) emits Seek with new epoch.
        match ctrl.update_block(snap(false, Some(48_000 + 960)), 512) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert!((target.as_f64() - 1.02).abs() < 1e-9);
                assert!(!play_after);
                assert!(epoch > e0);
            }
            other => panic!("expected Seek on stopped scrub, got {other:?}"),
        }
    }

    #[test]
    fn loop_wrap_backward_and_large_forward_jump_emit_seek_while_small_drift_continues() {
        let mut ctrl = SyncController::default();
        let lr = LoopRange::new(Seconds::new(1.0).unwrap(), Seconds::new(4.0).unwrap());

        let mut start = snap(true, Some(48_000 * 4 - 512));
        start.loop_range = lr;
        let e1 = match ctrl.update_block(start, 512) {
            SyncAction::Seek { epoch, .. } => epoch,
            other => panic!("expected initial Seek, got {other:?}"),
        };

        // Loop wraps back to 1.0 s.
        let mut wrapped = snap(true, Some(48_000));
        wrapped.loop_range = lr;
        let e2 = match ctrl.update_block(wrapped, 512) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert!((target.as_f64() - 1.0).abs() < 1e-12);
                assert!(epoch > e1);
                assert!(play_after);
                epoch
            }
            other => panic!("expected Seek on loop wrap, got {other:?}"),
        };

        // Small +25 ms drift stays ContinuePlaying.
        let small_drift_samples = 48_000 + 512 + 1_200;
        match ctrl.update_block(snap(true, Some(small_drift_samples)), 512) {
            SyncAction::ContinuePlaying {
                drift_sec, epoch, ..
            } => {
                assert!((drift_sec - 0.025).abs() < 1e-9);
                assert_eq!(epoch, e2);
            }
            other => panic!("expected ContinuePlaying on small drift, got {other:?}"),
        }

        // Minor -5 ms backward DAW PPQ/buffer jitter (<15 ms) stays ContinuePlaying.
        let minor_back_jitter = small_drift_samples + 512 - 240;
        match ctrl.update_block(snap(true, Some(minor_back_jitter)), 512) {
            SyncAction::ContinuePlaying {
                drift_sec, epoch, ..
            } => {
                assert!((drift_sec + 0.005).abs() < 1e-9);
                assert_eq!(epoch, e2);
            }
            other => panic!("expected ContinuePlaying on minor backward jitter, got {other:?}"),
        }

        // Real -30 ms backward jump (>15 ms) emits hard Seek.
        let real_back_jump = minor_back_jitter + 512 - 1_440;
        let e3 = match ctrl.update_block(snap(true, Some(real_back_jump)), 512) {
            SyncAction::Seek {
                epoch, play_after, ..
            } => {
                assert!(epoch > e2);
                assert!(play_after);
                epoch
            }
            other => panic!("expected Seek on real backward jump, got {other:?}"),
        };

        // Large +250 ms forward jump emits hard Seek.
        let jump_samples = real_back_jump + 512 + 12_000;
        match ctrl.update_block(snap(true, Some(jump_samples)), 512) {
            SyncAction::Seek {
                epoch, play_after, ..
            } => {
                assert!(epoch > e3);
                assert!(play_after);
            }
            other => panic!("expected Seek on large forward jump, got {other:?}"),
        }
    }

    #[test]
    fn mode_switching_preserves_and_realigns_timeline() {
        let mut ctrl = SyncController::default();
        ctrl.notify_media_loaded(Seconds::new(10.0));

        let daw = snap(true, Some(48_000 * 3));
        let e_daw = match ctrl.update_block(daw, 512) {
            SyncAction::Seek { epoch, .. } => epoch,
            other => panic!("expected Seek, got {other:?}"),
        };

        let free_action = ctrl.set_mode(PlaybackMode::FreePlay, Some(daw)).unwrap();
        let e_free = match free_action {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert!((target.as_f64() - 3.0).abs() < 1e-12);
                assert!(epoch > e_daw);
                assert!(!play_after);
                epoch
            }
            other => panic!("expected FreePlay entry Seek, got {other:?}"),
        };

        let back_daw = snap(true, Some(48_000 * 6));
        let back_action = ctrl
            .set_mode(PlaybackMode::DawSync, Some(back_daw))
            .unwrap();
        match back_action {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert!((target.as_f64() - 6.0).abs() < 1e-12);
                assert!(epoch > e_free);
                assert!(play_after);
            }
            other => panic!("expected DawSync return Seek, got {other:?}"),
        }
    }

    #[test]
    fn free_play_seek_play_pause_and_eof_stop() {
        let mut ctrl = SyncController::default();
        let dur = Seconds::new(1.0).unwrap();
        ctrl.notify_media_loaded(Some(dur));
        ctrl.set_mode(PlaybackMode::FreePlay, None);

        // Seeking past duration clamps to duration.
        match ctrl.apply_free_play_command(FreePlayCommand::Seek(Seconds::new(5.0).unwrap())) {
            SyncAction::Seek {
                target, play_after, ..
            } => {
                assert_eq!(target, dur);
                assert!(!play_after);
            }
            other => panic!("expected clamped Seek, got {other:?}"),
        }

        // Seek to 0.99 s, start playing, advance 480 frames (10 ms) -> pauses at 1.0 s EOF.
        ctrl.apply_free_play_command(FreePlayCommand::Seek(Seconds::new(0.99).unwrap()));
        let e_play = match ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true)) {
            SyncAction::ContinuePlaying {
                target,
                epoch,
                drift_sec,
            } => {
                assert!((target.as_f64() - 0.99).abs() < 1e-12);
                assert_eq!(drift_sec, 0.0);
                epoch
            }
            other => panic!("expected warm-resume ContinuePlaying, got {other:?}"),
        };

        // 240 frames (5 ms) stays ContinuePlaying.
        match ctrl.update_block(snap(false, Some(0)), 240) {
            SyncAction::ContinuePlaying { target, epoch, .. } => {
                assert!((target.as_f64() - 0.99).abs() < 1e-12);
                assert_eq!(epoch, e_play);
            }
            other => panic!("expected ContinuePlaying before EOF, got {other:?}"),
        }

        // Another 240 frames hits 1.0 s EOF -> pauses automatically with incremented epoch.
        let e_eof = match ctrl.update_block(snap(false, Some(0)), 240) {
            SyncAction::Paused { position, epoch } => {
                assert_eq!(position, dur);
                assert!(epoch > e_play);
                assert!(!ctrl.is_free_play_playing());
                epoch
            }
            other => panic!("expected Paused at EOF, got {other:?}"),
        };

        // Pressing Play at EOF rewinds cleanly to 0.0 and resumes playback.
        match ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true)) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert_eq!(target, Seconds::ZERO);
                assert!(epoch > e_eof);
                assert!(play_after);
                assert!(ctrl.is_free_play_playing());
            }
            other => panic!("expected rewind Seek when pressing Play at EOF, got {other:?}"),
        }

        match ctrl.update_block(snap(false, Some(0)), 240) {
            SyncAction::ContinuePlaying { target, .. } => {
                assert_eq!(target, Seconds::ZERO);
            }
            other => panic!("expected ContinuePlaying from 0.0 after EOF rewind, got {other:?}"),
        }
    }

    #[test]
    fn notify_media_loaded_forces_fresh_seek() {
        let mut ctrl = SyncController::default();
        let e1 = match ctrl.update_block(snap(false, Some(48_000)), 512) {
            SyncAction::Seek { epoch, .. } => epoch,
            other => panic!("expected initial Seek, got {other:?}"),
        };
        assert!(matches!(
            ctrl.update_block(snap(false, Some(48_000)), 512),
            SyncAction::Paused { .. }
        ));

        ctrl.notify_media_loaded(Seconds::new(30.0));
        match ctrl.update_block(snap(false, Some(48_000)), 512) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert!((target.as_f64() - 1.0).abs() < 1e-12);
                assert!(epoch > e1);
                assert!(!play_after);
            }
            other => panic!("expected fresh Seek after media load, got {other:?}"),
        }
    }

    #[test]
    fn free_play_stop_rewinds_and_pauses() {
        let mut ctrl = SyncController::default();
        let dur = Seconds::new(5.0).unwrap();
        ctrl.notify_media_loaded(Some(dur));
        ctrl.set_mode(PlaybackMode::FreePlay, None);

        ctrl.apply_free_play_command(FreePlayCommand::Seek(Seconds::new(2.25).unwrap()));
        let e_play = match ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true)) {
            SyncAction::ContinuePlaying { epoch, .. } => epoch,
            other => panic!("expected warm-resume ContinuePlaying, got {other:?}"),
        };

        assert!(ctrl.is_free_play_playing());
        match ctrl.apply_free_play_command(FreePlayCommand::Stop) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert_eq!(target, Seconds::ZERO);
                assert!(epoch > e_play);
                assert!(!play_after);
                assert!(!ctrl.is_free_play_playing());
                assert_eq!(ctrl.free_play_position(), Seconds::ZERO);
            }
            other => panic!("expected rewind Seek on Stop, got {other:?}"),
        }

        match ctrl.update_block(snap(false, Some(0)), 240) {
            SyncAction::Paused { position, .. } => {
                assert_eq!(position, Seconds::ZERO);
            }
            other => panic!("expected Paused at 0.0 after Stop, got {other:?}"),
        }
    }

    #[test]
    fn free_play_loop_wraps_seamlessly_at_eof() {
        let mut ctrl = SyncController::default();
        let dur = Seconds::new(1.0).unwrap();
        ctrl.notify_media_loaded(Some(dur));
        ctrl.set_mode(PlaybackMode::FreePlay, None);
        ctrl.set_free_play_loop(true);
        assert!(ctrl.is_free_play_looping());

        ctrl.apply_free_play_command(FreePlayCommand::Seek(Seconds::new(0.99).unwrap()));
        let e_play = match ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true)) {
            SyncAction::ContinuePlaying { epoch, .. } => epoch,
            other => panic!("expected warm-resume ContinuePlaying, got {other:?}"),
        };

        // First 240 frames (5 ms) continues at 0.99 -> 0.995 s.
        assert!(matches!(
            ctrl.update_block(snap(false, Some(0)), 240),
            SyncAction::ContinuePlaying { .. }
        ));

        // Next 240 frames hits 1.0 s EOF -> wraps seamlessly back to 0.0 and keeps playing.
        let e_wrap = match ctrl.update_block(snap(false, Some(0)), 240) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert_eq!(target, Seconds::ZERO);
                assert!(epoch > e_play);
                assert!(play_after);
                assert!(ctrl.is_free_play_playing());
                assert_eq!(ctrl.free_play_position(), Seconds::ZERO);
                epoch
            }
            other => panic!("expected loop wrap Seek at EOF, got {other:?}"),
        };

        // Following block advances from 0.0 on the new epoch.
        match ctrl.update_block(snap(false, Some(0)), 240) {
            SyncAction::ContinuePlaying { target, epoch, .. } => {
                assert_eq!(target, Seconds::ZERO);
                assert_eq!(epoch, e_wrap);
            }
            other => panic!("expected ContinuePlaying from 0.0 after wrap, got {other:?}"),
        }

        // Disabling loop restores pause-at-EOF behavior.
        ctrl.set_free_play_loop(false);
        assert!(!ctrl.is_free_play_looping());
        ctrl.apply_free_play_command(FreePlayCommand::Seek(Seconds::new(0.995).unwrap()));
        match ctrl.update_block(snap(false, Some(0)), 240) {
            SyncAction::Paused { position, .. } => {
                assert_eq!(position, dur);
                assert!(!ctrl.is_free_play_playing());
            }
            other => panic!("expected Paused at EOF with loop disabled, got {other:?}"),
        }
    }

    #[test]
    fn pause_and_resume_at_same_position_skips_redundant_seek() {
        // DAW Sync: normal stop at the expected position keeps the epoch, and resume is warm.
        let mut ctrl = SyncController::default();
        let e1 = match ctrl.update_block(snap(true, Some(48_000)), 512) {
            SyncAction::Seek { epoch, .. } => epoch,
            other => panic!("expected initial Seek, got {other:?}"),
        };
        assert!(matches!(
            ctrl.update_block(snap(true, Some(48_512)), 512),
            SyncAction::ContinuePlaying { .. }
        ));

        match ctrl.update_block(snap(false, Some(49_024)), 512) {
            SyncAction::Paused { epoch, .. } => assert_eq!(epoch, e1),
            other => panic!("expected warm Paused without Seek, got {other:?}"),
        }
        match ctrl.update_block(snap(true, Some(49_024)), 512) {
            SyncAction::ContinuePlaying { epoch, .. } => assert_eq!(epoch, e1),
            other => panic!("expected warm-resume ContinuePlaying, got {other:?}"),
        }

        // Host jumps back to the start on stop: must still seek so frame 0 is primed.
        match ctrl.update_block(snap(false, Some(0)), 512) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert_eq!(target, Seconds::ZERO);
                assert!(epoch > e1);
                assert!(!play_after);
            }
            other => panic!("expected Seek when stop jumps to 0.0, got {other:?}"),
        }

        // Free-Play: pause/resume keep the same epoch and never emit Seek.
        let mut fp = SyncController::default();
        fp.notify_media_loaded(Seconds::new(5.0));
        fp.set_mode(PlaybackMode::FreePlay, None);
        let e0 = match fp.apply_free_play_command(FreePlayCommand::SetPlaying(true)) {
            SyncAction::ContinuePlaying { epoch, .. } => epoch,
            other => panic!("expected ContinuePlaying, got {other:?}"),
        };
        match fp.apply_free_play_command(FreePlayCommand::SetPlaying(false)) {
            SyncAction::Paused { epoch, .. } => assert_eq!(epoch, e0),
            other => panic!("expected Paused, got {other:?}"),
        }
        assert!(!fp.is_free_play_playing());
        match fp.apply_free_play_command(FreePlayCommand::SetPlaying(true)) {
            SyncAction::ContinuePlaying { epoch, .. } => assert_eq!(epoch, e0),
            other => panic!("expected warm ContinuePlaying, got {other:?}"),
        }
    }

    #[test]
    fn free_play_trim_start_end_stop_pause_and_loop() {
        let mut ctrl = SyncController::default();
        let dur = Seconds::new(10.0).unwrap();
        ctrl.notify_media_loaded(Some(dur));
        ctrl.set_mode(PlaybackMode::FreePlay, None);

        // Default bounds track 0.0 .. duration.
        assert_eq!(ctrl.free_play_start(), Seconds::ZERO);
        assert_eq!(ctrl.free_play_end(), Some(dur));

        // Setting Start = 2.0 and End = 5.0 preserves playing epoch without spurious seek.
        let s2 = Seconds::new(2.0).unwrap();
        let s5 = Seconds::new(5.0).unwrap();
        ctrl.apply_free_play_command(FreePlayCommand::SetStart(s2));
        ctrl.apply_free_play_command(FreePlayCommand::SetEnd(s5));
        assert_eq!(ctrl.free_play_start(), s2);
        assert_eq!(ctrl.free_play_end(), Some(s5));

        // Stop rewinds to Start (2.0 s) and pauses.
        match ctrl.apply_free_play_command(FreePlayCommand::Stop) {
            SyncAction::Seek {
                target, play_after, ..
            } => {
                assert_eq!(target, s2);
                assert!(!play_after);
                assert_eq!(ctrl.free_play_position(), s2);
            }
            other => panic!("expected Seek to Start (2.0), got {other:?}"),
        }

        // Clamps inverted SetStart (>= End) cleanly below End.
        ctrl.apply_free_play_command(FreePlayCommand::SetStart(Seconds::new(9.0).unwrap()));
        assert!((ctrl.free_play_start().as_f64() - 4.99).abs() < 1e-9);
        ctrl.apply_free_play_command(FreePlayCommand::SetStart(s2));

        // Seek near End (4.99 s) with loop disabled pauses at End (5.0 s).
        ctrl.apply_free_play_command(FreePlayCommand::Seek(Seconds::new(4.99).unwrap()));
        let e_play = match ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true)) {
            SyncAction::ContinuePlaying { epoch, .. } => epoch,
            other => panic!("expected ContinuePlaying, got {other:?}"),
        };
        assert!(matches!(
            ctrl.update_block(snap(false, Some(0)), 240),
            SyncAction::ContinuePlaying { .. }
        ));
        let e_end = match ctrl.update_block(snap(false, Some(0)), 240) {
            SyncAction::Paused { position, epoch } => {
                assert_eq!(position, s5);
                assert!(epoch > e_play);
                assert!(!ctrl.is_free_play_playing());
                epoch
            }
            other => panic!("expected Paused at trim End (5.0), got {other:?}"),
        };

        // Pressing Play at trim End rewinds to trim Start (2.0 s) and starts playing.
        match ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true)) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert_eq!(target, s2);
                assert!(epoch > e_end);
                assert!(play_after);
            }
            other => panic!("expected Seek to trim Start on Play at End, got {other:?}"),
        }

        // Enabling Loop wraps seamlessly from End (5.0 s) back to Start (2.0 s).
        ctrl.set_free_play_loop(true);
        ctrl.apply_free_play_command(FreePlayCommand::Seek(Seconds::new(4.99).unwrap()));
        ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true));
        let _ = ctrl.update_block(snap(false, Some(0)), 240);
        match ctrl.update_block(snap(false, Some(0)), 240) {
            SyncAction::Seek {
                target, play_after, ..
            } => {
                assert_eq!(target, s2);
                assert!(play_after);
            }
            other => panic!("expected trim loop wrap Seek back to 2.0, got {other:?}"),
        }

        // ResetStart and ResetEnd restore full media bounds.
        ctrl.apply_free_play_command(FreePlayCommand::ResetStart);
        ctrl.apply_free_play_command(FreePlayCommand::ResetEnd);
        assert_eq!(ctrl.free_play_start(), Seconds::ZERO);
        assert_eq!(ctrl.free_play_end(), Some(dur));
    }

    #[test]
    fn invalidate_seek_state_forces_seek_while_preserving_trim_markers() {
        let mut ctrl = SyncController::default();
        let dur = Seconds::new(10.0).unwrap();
        let s2 = Seconds::new(2.0).unwrap();
        let s6 = Seconds::new(6.0).unwrap();
        ctrl.notify_media_loaded(Some(dur));
        ctrl.apply_free_play_command(FreePlayCommand::SetStart(s2));
        ctrl.apply_free_play_command(FreePlayCommand::SetEnd(s6));

        // Pause at sample 0 (establishes last_paused_seek_pos = 0.0 -> would warm-resume otherwise).
        let paused_epoch = match ctrl.update_block(snap(false, Some(0)), 512) {
            SyncAction::Seek {
                epoch, play_after, ..
            } => {
                assert!(!play_after);
                epoch
            }
            other => panic!("expected initial paused Seek, got {other:?}"),
        };

        ctrl.invalidate_seek_state();
        assert!(ctrl.epoch() > paused_epoch);
        assert_eq!(ctrl.media_duration(), Some(dur));
        assert_eq!(ctrl.free_play_start(), s2);
        assert_eq!(ctrl.free_play_end(), Some(s6));

        // Next rolling block at sample 0 must emit Seek (not warm ContinuePlaying).
        match ctrl.update_block(snap(true, Some(0)), 512) {
            SyncAction::Seek {
                target,
                epoch,
                play_after,
            } => {
                assert_eq!(target, Seconds::ZERO);
                assert_eq!(epoch, ctrl.epoch());
                assert!(play_after);
            }
            other => panic!("expected fresh Seek after invalidate_seek_state, got {other:?}"),
        }
    }
}
