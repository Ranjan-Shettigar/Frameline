use video_player_media::is_ffmpeg_loaded;
use video_player_vst3::VideoPlayerPlugin;

#[test]
fn default_does_not_load_ffmpeg() {
    let plugin = VideoPlayerPlugin::default();
    assert!(
        !is_ffmpeg_loaded(),
        "VideoPlayerPlugin::default() must not load FFmpeg DLLs during DAW scanning"
    );
    drop(plugin);
}

#[cfg(not(feature = "assert_process_allocs"))]
mod zero_alloc_tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::sync::Arc;
    use video_player_media::{AtomicPlaybackTarget, AudioFrame};
    use video_player_sync::{
        SamplePos, SampleRate, Seconds, SyncController, TimelineEpoch, TransportSnapshot,
    };
    use video_player_vst3::audio::AudioOutputEngine;
    use video_player_vst3::params::VideoPlayerParams;

    struct CountingAlloc;

    thread_local! {
        static COUNT_ON_THREAD: Cell<bool> = const { Cell::new(false) };
        static THREAD_ALLOCS: Cell<usize> = const { Cell::new(0) };
    }

    // SAFETY: Delegates every allocation/deallocation directly to `System` while
    // incrementing a thread-local counter only when `COUNT_ON_THREAD` is enabled.
    unsafe impl GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            COUNT_ON_THREAD.with(|active| {
                if active.get() {
                    THREAD_ALLOCS.with(|c| c.set(c.get().saturating_add(1)));
                }
            });
            // SAFETY: Forwards exact `layout` to `System::alloc`.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: Forwards exact `ptr` and `layout` from `System::alloc` to `System::dealloc`.
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            COUNT_ON_THREAD.with(|active| {
                if active.get() {
                    THREAD_ALLOCS.with(|c| c.set(c.get().saturating_add(1)));
                }
            });
            // SAFETY: Forwards exact `ptr`, `layout`, and `new_size` to `System::realloc`.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static GLOBAL: CountingAlloc = CountingAlloc;

    fn count_allocs<R>(f: impl FnOnce() -> R) -> (R, usize) {
        THREAD_ALLOCS.with(|c| c.set(0));
        COUNT_ON_THREAD.with(|active| active.set(true));
        let out = f();
        COUNT_ON_THREAD.with(|active| active.set(false));
        let allocs = THREAD_ALLOCS.with(|c| c.get());
        (out, allocs)
    }

    #[test]
    fn rt_audio_process_path_performs_zero_allocations_and_handles_declick_and_silence() {
        let rate = SampleRate::new(48_000).unwrap();
        let params = VideoPlayerParams::default();
        let mut sync = SyncController::default();
        let target = Arc::new(AtomicPlaybackTarget::new());
        let mut audio_out = AudioOutputEngine::new();
        audio_out.configure(rate);

        let (mut tx, mut rx) = rtrb::RingBuffer::<AudioFrame>::new(2048);
        let mut out_l = vec![1.0_f32; 512];
        let mut out_r = vec![1.0_f32; 512];

        // Seed stale-epoch frames followed by matching-epoch frames.
        let stale_epoch = TimelineEpoch::INITIAL;
        for _ in 0..16 {
            tx.push(AudioFrame {
                l: 0.9,
                r: -0.9,
                epoch: stale_epoch.as_u64(),
            })
            .unwrap();
        }

        // First block starts rolling -> advances epoch.
        let snap0 = TransportSnapshot {
            playing: true,
            pos_samples: Some(SamplePos::new(0)),
            pos_seconds_fallback: None,
            sample_rate: rate,
            loop_range: None,
        };
        let first_action = sync.update_block(snap0, 64);
        let active_epoch = match first_action {
            video_player_sync::SyncAction::Seek { epoch, .. } => epoch,
            other => panic!("expected initial Seek, got {other:?}"),
        };
        assert_ne!(active_epoch, stale_epoch);

        for _ in 0..100 {
            tx.push(AudioFrame {
                l: 0.5,
                r: -0.5,
                epoch: active_epoch.as_u64(),
            })
            .unwrap();
        }

        let (_, allocs) = count_allocs(|| {
            target.publish_action(first_action);
            audio_out.render_stereo(
                &mut out_l[..64],
                &mut out_r[..64],
                Some(&mut rx),
                active_epoch,
                true,
                &params.video_gain_db,
                false,
            );
        });
        assert_eq!(allocs, 0, "RT path allocated {allocs} times on first block");
        assert!(out_l[0].abs() < 0.5, "de-click ramp must start smoothly");
        assert!(
            out_l[63] > 0.05 && out_r[63] < -0.05,
            "matching-epoch audio expected"
        );
        assert_eq!(rx.slots(), 100 - 64, "stale-epoch frames must be drained");

        // Variable FL Studio block sizes [1, 17, 64, 512]: remaining 36 valid samples then underrun.
        let block_sizes = [1_usize, 17, 64, 512];
        let mut cursor = 64_i64;
        for &n in &block_sizes {
            let snap = TransportSnapshot {
                playing: true,
                pos_samples: Some(SamplePos::new(cursor)),
                pos_seconds_fallback: None,
                sample_rate: rate,
                loop_range: None,
            };
            let (_, block_allocs) = count_allocs(|| {
                let action = sync.update_block(snap, n as u32);
                target.publish_action(action);
                audio_out.render_stereo(
                    &mut out_l[..n],
                    &mut out_r[..n],
                    Some(&mut rx),
                    active_epoch,
                    true,
                    &params.video_gain_db,
                    false,
                );
            });
            assert_eq!(
                block_allocs, 0,
                "RT path allocated {block_allocs} times on block size {n}"
            );
            cursor += n as i64;
        }
        // After the 512-sample underrun block (> 240 samples at 48 kHz = 5 ms), tail must decay to exact 0.0.
        assert_eq!(out_l[511], 0.0);
        assert_eq!(out_r[511], 0.0);

        // Push fresh frames and verify muted produces exact 0.0 silence with 0 allocations.
        for _ in 0..64 {
            tx.push(AudioFrame {
                l: 0.75,
                r: 0.75,
                epoch: active_epoch.as_u64(),
            })
            .unwrap();
        }
        out_l[..64].fill(1.0);
        out_r[..64].fill(1.0);
        let (_, mute_allocs) = count_allocs(|| {
            audio_out.render_stereo(
                &mut out_l[..64],
                &mut out_r[..64],
                Some(&mut rx),
                active_epoch,
                true,
                &params.video_gain_db,
                true,
            );
        });
        assert_eq!(mute_allocs, 0);
        assert_eq!(
            rx.slots(),
            0,
            "muted playback must still consume ring frames to stay time-aligned"
        );
        assert!(out_l[..64].iter().all(|&s| s == 0.0));
        assert!(out_r[..64].iter().all(|&s| s == 0.0));

        // Mid-playback mute fades out smoothly over ~5 ms to exact 0.0, then unmutes cleanly.
        for _ in 0..300 {
            tx.push(AudioFrame {
                l: 0.5,
                r: -0.5,
                epoch: active_epoch.as_u64(),
            })
            .unwrap();
        }
        let (_, pre_mute_allocs) = count_allocs(|| {
            audio_out.render_stereo(
                &mut out_l[..300],
                &mut out_r[..300],
                Some(&mut rx),
                active_epoch,
                true,
                &params.video_gain_db,
                false,
            );
        });
        assert_eq!(pre_mute_allocs, 0);
        assert_eq!(rx.slots(), 0);

        for _ in 0..300 {
            tx.push(AudioFrame {
                l: 0.5,
                r: -0.5,
                epoch: active_epoch.as_u64(),
            })
            .unwrap();
        }
        let (_, mute_fade_allocs) = count_allocs(|| {
            audio_out.render_stereo(
                &mut out_l[..300],
                &mut out_r[..300],
                Some(&mut rx),
                active_epoch,
                true,
                &params.video_gain_db,
                true,
            );
        });
        assert_eq!(mute_fade_allocs, 0);
        assert_eq!(rx.slots(), 0);
        assert!(out_l[0].abs() > 0.0 && out_l[0] < 0.5);
        assert_eq!(out_l[299], 0.0);
        assert_eq!(out_r[299], 0.0);

        for _ in 0..64 {
            tx.push(AudioFrame {
                l: 0.5,
                r: -0.5,
                epoch: active_epoch.as_u64(),
            })
            .unwrap();
        }
        let (_, unmute_allocs) = count_allocs(|| {
            audio_out.render_stereo(
                &mut out_l[..64],
                &mut out_r[..64],
                Some(&mut rx),
                active_epoch,
                true,
                &params.video_gain_db,
                false,
            );
        });
        assert_eq!(unmute_allocs, 0);
        assert_eq!(rx.slots(), 0);
        assert!(out_l[0].abs() < 0.5);
        assert!(out_l[63] > 0.05 && out_r[63] < -0.05);

        // Unloaded / paused without audio_rx writes exact 0.0 silence with 0 allocations.
        out_l[..64].fill(1.0);
        out_r[..64].fill(1.0);
        let (_, unload_allocs) = count_allocs(|| {
            audio_out.reset();
            audio_out.render_stereo(
                &mut out_l[..64],
                &mut out_r[..64],
                None,
                TimelineEpoch::INITIAL,
                false,
                &params.video_gain_db,
                false,
            );
            let _ = Seconds::ZERO;
        });
        assert_eq!(unload_allocs, 0);
        assert!(out_l[..64].iter().all(|&s| s == 0.0));
        assert!(out_r[..64].iter().all(|&s| s == 0.0));
    }
}
