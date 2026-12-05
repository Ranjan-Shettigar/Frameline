//! End-to-end integration tests wiring `MediaEngine`, `SyncController`, `VideoPlayerParams`, and
//! `AudioOutputEngine::render_stereo` together across realistic DAW Sync and Free-Play workloads.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use video_player_media::{AtomicPlaybackTarget, MediaCommand, MediaEngine, MediaStatus};
use video_player_sync::{
    FreePlayCommand, PlaybackMode, SamplePos, SampleRate, Seconds, SyncAction, SyncController,
    TimelineEpoch, TransportSnapshot,
};
use video_player_vst3::audio::AudioOutputEngine;
use video_player_vst3::params::VideoPlayerParams;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "video-player-plugin-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn find_ffmpeg_exe() -> PathBuf {
    std::env::var_os("FFMPEG_EXE")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            let p = PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe");
            p.exists().then_some(p)
        })
        .unwrap_or_else(|| PathBuf::from("ffmpeg"))
}

fn synthesize_chunked_mp4(path: &Path, duration_secs: f64, width: u32, height: u32) {
    let dur = format!("{duration_secs:.3}");
    let out = Command::new(find_ffmpeg_exe())
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size={width}x{height}:rate=30:duration={dur}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate=44100:duration={dur}"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-preset",
            "ultrafast",
            "-g",
            "30",
            "-c:a",
            "aac",
            "-b:a",
            "160k",
            "-ac",
            "2",
            "-ar",
            "44100",
            "-movflags",
            "+frag_keyframe+empty_moov",
            "-frag_duration",
            "1000000",
        ])
        .arg(path)
        .output()
        .expect("spawn ffmpeg for chunked test fixture");
    assert!(
        out.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn action_details(action: SyncAction) -> (TimelineEpoch, bool, f64) {
    match action {
        SyncAction::ContinuePlaying { target, epoch, .. } => (epoch, true, target.as_f64()),
        SyncAction::Seek {
            target,
            epoch,
            play_after,
        } => (epoch, play_after, target.as_f64()),
        SyncAction::Paused {
            position, epoch, ..
        } => (epoch, false, position.as_f64()),
        SyncAction::HoldPreRoll { epoch } => (epoch, false, 0.0),
    }
}

#[test]
fn audio_output_engine_snaps_startup_lag_to_zero_without_boundary_drops() {
    let rate = SampleRate::new(44_100).unwrap();
    let params = VideoPlayerParams::default();
    let (mut tx, mut rx) = rtrb::RingBuffer::new(16_384);
    let epoch = TimelineEpoch::INITIAL.next();

    // Queue frames starting 2000 samples behind playhead (90_000..96_000) with >512 samples
    // lookahead past playhead 92_000 so `align_ring_to_playhead` snaps cleanly to 0 ms error.
    for pts in 90_000..96_000_i64 {
        tx.push(video_player_media::AudioFrame {
            l: (pts as f32) * 1e-6,
            r: -(pts as f32) * 1e-6,
            epoch: epoch.as_u64(),
            pts_samples: pts,
        })
        .expect("ring push");
    }

    let mut engine = AudioOutputEngine::new();
    engine.configure(rate);

    let mut l = vec![0.0_f32; 512];
    let mut r = vec![0.0_f32; 512];
    engine.render_stereo(
        &mut l,
        &mut r,
        Some(&mut rx),
        epoch,
        true,
        92_000,
        &params.video_gain_db,
        false,
    );

    // Next expected sample in ring must now be `92_512` (exact 0 ms lag, not 92_512 - tol).
    let next_pts = rx.peek().expect("next frame present").pts_samples;
    assert_eq!(next_pts, 92_512);
    assert!(l[511] > 0.05, "de-click ramp should reach full signal");

    // Subsequent block with +1 sample rounding jitter must stay cleanly inside ±25 ms without dropping.
    engine.render_stereo(
        &mut l,
        &mut r,
        Some(&mut rx),
        epoch,
        true,
        92_513,
        &params.video_gain_db,
        false,
    );
    assert_eq!(rx.peek().expect("next frame present").pts_samples, 93_024);
}

#[test]
fn daw_sync_chunked_variable_blocks_play_continuously_without_stalls() {
    let dir = TempDirGuard::new("daw_chunked");
    let mp4 = dir.path().join("chunked_44k_daw.mp4");
    synthesize_chunked_mp4(&mp4, 4.5, 640, 360);

    let host_hz = 48_000_u32;
    let rate = SampleRate::new(host_hz).unwrap();
    let params = VideoPlayerParams::default();
    let target = Arc::new(AtomicPlaybackTarget::new());
    let (engine, mut audio_rx, mut frame_rx) = MediaEngine::spawn(rate, Arc::clone(&target), None);
    engine
        .send_command(MediaCommand::SetViewportHint {
            width: 640,
            height: 360,
        })
        .expect("viewport hint");
    engine
        .send_command(MediaCommand::LoadFile(mp4))
        .expect("load mp4");

    let ready_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < ready_deadline {
        if matches!(engine.status(), MediaStatus::Ready { .. }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(engine.status(), MediaStatus::Ready { .. }));

    let mut ctrl = SyncController::default();
    ctrl.notify_media_loaded(Seconds::new(4.5));

    // Pre-buffer while paused at 0.0 s first (matching DAW idle-before-play).
    let init = ctrl.update_block(
        TransportSnapshot {
            playing: false,
            pos_samples: Some(SamplePos::new(0)),
            pos_seconds_fallback: None,
            sample_rate: rate,
            loop_range: None,
        },
        480,
    );
    target.publish_action(init);
    std::thread::sleep(Duration::from_millis(250));

    let mut audio_out = AudioOutputEngine::new();
    audio_out.configure(rate);
    let fl_blocks = [64_usize, 127, 480, 512, 1024, 256];
    let mut pos = 0_i64;

    let mut l = vec![0.0_f32; 1024];
    let mut r = vec![0.0_f32; 1024];

    let pace_origin = Instant::now();
    let mut total_samples_played = 0_i64;
    let mut window_sq = 0.0_f64;
    let mut window_samples = 0_usize;
    let mut windows_evaluated = 0_usize;
    let mut silent_windows_after_startup = 0_usize;
    let mut latest_video_pts = 0.0_f64;

    let mut block_idx = 0_usize;
    while total_samples_played < i64::from(host_hz) * 3 + i64::from(host_hz) / 2 {
        let len = fl_blocks[block_idx % fl_blocks.len()];
        block_idx += 1;

        let action = ctrl.update_block(
            TransportSnapshot {
                playing: true,
                pos_samples: Some(SamplePos::new(pos)),
                pos_seconds_fallback: None,
                sample_rate: rate,
                loop_range: None,
            },
            len as u32,
        );
        target.publish_action(action);

        let (epoch, should_play, playhead_sec) = action_details(action);
        let playhead_samples = (playhead_sec * f64::from(host_hz)).round() as i64;

        l[..len].fill(0.0);
        r[..len].fill(0.0);
        audio_out.render_stereo(
            &mut l[..len],
            &mut r[..len],
            Some(&mut audio_rx),
            epoch,
            should_play,
            playhead_samples,
            &params.video_gain_db,
            false,
        );

        for (&sl, &sr) in l[..len].iter().zip(r[..len].iter()) {
            assert!(sl.is_finite() && sr.is_finite());
            window_sq += f64::from(sl) * f64::from(sl) + f64::from(sr) * f64::from(sr);
            window_samples += 2;
        }

        if window_samples >= 9_600 {
            // Check 100 ms stereo energy windows (after the first 200 ms startup allowance).
            let rms = (window_sq / window_samples as f64).sqrt();
            if windows_evaluated >= 2 && rms < 0.05 {
                silent_windows_after_startup += 1;
            }
            windows_evaluated += 1;
            window_sq = 0.0;
            window_samples = 0;
        }

        if let Some(vf) = frame_rx.poll_latest()
            && vf.width > 0
        {
            latest_video_pts = latest_video_pts.max(vf.pts_sec);
        }

        pos += len as i64;
        total_samples_played += len as i64;
        let next_tick =
            pace_origin + Duration::from_secs_f64(total_samples_played as f64 / f64::from(host_hz));
        while Instant::now() < next_tick {
            std::thread::yield_now();
        }
    }

    assert!(
        windows_evaluated >= 30,
        "expected >= 30 100ms windows across 3.5s, got {windows_evaluated}"
    );
    assert_eq!(
        silent_windows_after_startup, 0,
        "detected {silent_windows_after_startup} silent 100ms audio windows during continuous DAW playback"
    );
    assert!(
        latest_video_pts >= 2.5,
        "video stopped advancing cleanly: latest_video_pts={latest_video_pts}"
    );
    drop(engine);
}

#[test]
fn free_play_pause_resume_and_loop_stay_continuous() {
    let dir = TempDirGuard::new("fp_loop");
    let mp4 = dir.path().join("chunked_loop.mp4");
    synthesize_chunked_mp4(&mp4, 2.2, 320, 240);

    let host_hz = 48_000_u32;
    let rate = SampleRate::new(host_hz).unwrap();
    let params = VideoPlayerParams::default();
    let target = Arc::new(AtomicPlaybackTarget::new());
    let (engine, mut audio_rx, mut frame_rx) = MediaEngine::spawn(rate, Arc::clone(&target), None);
    engine
        .send_command(MediaCommand::LoadFile(mp4))
        .expect("load loop mp4");

    let ready_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < ready_deadline {
        if matches!(engine.status(), MediaStatus::Ready { .. }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(engine.status(), MediaStatus::Ready { .. }));

    let mut ctrl = SyncController::default();
    ctrl.notify_media_loaded(Seconds::new(2.2));
    ctrl.set_mode(PlaybackMode::FreePlay, None);
    ctrl.set_free_play_loop(true);

    let a_play = ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true));
    target.publish_action(a_play);

    let mut audio_out = AudioOutputEngine::new();
    audio_out.configure(rate);
    let block_samples = 480_usize;
    let mut l = vec![0.0_f32; block_samples];
    let mut r = vec![0.0_f32; block_samples];
    let block_dur = Duration::from_secs_f64(block_samples as f64 / f64::from(host_hz));

    let mut pace_origin = Instant::now();
    let mut pace_blocks = 0_u32;
    let mut saw_loop_wrap = false;
    let mut max_pos_before_wrap = 0.0_f64;
    let mut post_wrap_nonzero_blocks = 0_usize;

    for block in 0..320 {
        if block == 80 {
            let p = ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(false));
            target.publish_action(p);
            for _ in 0..10 {
                let a = ctrl.update_block(
                    TransportSnapshot {
                        playing: false,
                        pos_samples: None,
                        pos_seconds_fallback: None,
                        sample_rate: rate,
                        loop_range: None,
                    },
                    block_samples as u32,
                );
                target.publish_action(a);
                let (epoch, should_play, pos_sec) = action_details(a);
                audio_out.render_stereo(
                    &mut l,
                    &mut r,
                    Some(&mut audio_rx),
                    epoch,
                    should_play,
                    (pos_sec * f64::from(host_hz)).round() as i64,
                    &params.video_gain_db,
                    false,
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            // Paused block after 5 ms fade-out must be strictly silent.
            assert!(
                l.iter().all(|&s| s == 0.0) && r.iter().all(|&s| s == 0.0),
                "expected strict silence once paused fade-out completed"
            );

            let res = ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true));
            target.publish_action(res);
            pace_origin = Instant::now();
            pace_blocks = 0;
        }

        let action = ctrl.update_block(
            TransportSnapshot {
                playing: false,
                pos_samples: None,
                pos_seconds_fallback: None,
                sample_rate: rate,
                loop_range: None,
            },
            block_samples as u32,
        );
        target.publish_action(action);

        let (epoch, should_play, pos_sec) = action_details(action);
        if pos_sec + 0.5 < max_pos_before_wrap {
            saw_loop_wrap = true;
        }
        max_pos_before_wrap = max_pos_before_wrap.max(pos_sec);

        audio_out.render_stereo(
            &mut l,
            &mut r,
            Some(&mut audio_rx),
            epoch,
            should_play,
            (pos_sec * f64::from(host_hz)).round() as i64,
            &params.video_gain_db,
            false,
        );

        let block_energy: f64 = l.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        if saw_loop_wrap && block_energy > 1e-2 {
            post_wrap_nonzero_blocks += 1;
        }

        let _ = frame_rx.poll_latest();
        pace_blocks += 1;
        let next_tick = pace_origin + block_dur.mul_f64(f64::from(pace_blocks));
        while Instant::now() < next_tick {
            std::thread::yield_now();
        }
    }

    assert!(saw_loop_wrap, "expected Free-Play to wrap around 2.2s EOF");
    assert!(
        post_wrap_nonzero_blocks >= 30,
        "expected continuous non-silent audio after Free-Play loop wrap, got {post_wrap_nonzero_blocks} blocks"
    );
    drop(engine);
}

#[test]
fn plugin_branding_matches_frameline_and_drop_in() {
    use nice_plug::prelude::*;
    use video_player_vst3::VideoPlayerPlugin;

    assert_eq!(VideoPlayerPlugin::NAME, "Frameline");
    assert_eq!(VideoPlayerPlugin::VENDOR, "Drop In");
    assert_eq!(VideoPlayerPlugin::CLAP_ID, "com.drop-in.frameline");
    assert_eq!(VideoPlayerPlugin::VST3_CLASS_ID, *b"DropInFrameline1");
}
