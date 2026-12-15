use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use video_player_media::{
    AtomicPlaybackTarget, MediaCommand, MediaDecoder, MediaEngine, MediaError, MediaStatus,
    VideoPixelFormat, create_frame_channel,
};
use video_player_sync::{SampleRate, Seconds, SyncAction, TimelineEpoch};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "video-player-vst3-test-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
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

fn find_ffmpeg_cli() -> PathBuf {
    if let Ok(ffmpeg_dir) = std::env::var("FFMPEG_DIR") {
        let p = Path::new(&ffmpeg_dir).join("bin").join("ffmpeg.exe");
        if p.is_file() {
            return p;
        }
    }
    let dev_default = PathBuf::from(r"C:\dev\ffmpeg-lgpl-shared\bin\ffmpeg.exe");
    if dev_default.is_file() {
        return dev_default;
    }
    let fallback = PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe");
    if fallback.is_file() {
        return fallback;
    }
    panic!("ffmpeg.exe CLI not found for integration fixture generation");
}

fn synthesize_color_bars_sine_mp4(out_path: &Path) {
    let ffmpeg = find_ffmpeg_cli();
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2.0:size=320x240:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=2.0",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-b:a",
            "128k",
        ])
        .arg(out_path)
        .status()
        .expect("run ffmpeg CLI to synthesize color-bars + 440 Hz mp4");
    assert!(status.success(), "ffmpeg fixture generation failed");
}

fn synthesize_video_only_mp4(out_path: &Path) {
    let ffmpeg = find_ffmpeg_cli();
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1.0:size=320x240:rate=24",
            "-an",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(out_path)
        .status()
        .expect("run ffmpeg CLI to synthesize video-only mp4");
    assert!(
        status.success(),
        "ffmpeg video-only fixture generation failed"
    );
}

#[test]
fn decodes_resamples_and_seeks_color_bars_sine_mp4() {
    let dir = TempDirGuard::new("av");
    let mp4 = dir.path().join("bars_440hz.mp4");
    synthesize_color_bars_sine_mp4(&mp4);

    let rate_48k = SampleRate::new(48_000).unwrap();
    let mut decoder = MediaDecoder::open(&mp4, rate_48k, (160, 120)).expect("open mp4");

    let meta = decoder.metadata().clone();
    assert_eq!(meta.width, 320);
    assert_eq!(meta.height, 240);
    assert!(meta.has_audio);
    assert_eq!(meta.audio_sample_rate, Some(44_100));
    let dur = meta.duration.expect("duration present").as_f64();
    assert!((1.8..=2.2).contains(&dur), "unexpected duration {dur}");

    let mut video_frames = Vec::new();
    let mut recycle = Vec::new();
    let mut audio_chunks = Vec::new();

    while decoder
        .decode_next_batch(&mut video_frames, &mut recycle, &mut audio_chunks)
        .expect("decode batch")
    {}

    assert!(
        video_frames.len() >= 40,
        "expected ~48 frames, got {}",
        video_frames.len()
    );

    let mut prev_pts = -1.0_f64;
    for vf in &video_frames {
        assert_eq!(vf.width, 320);
        assert_eq!(vf.height, 240);
        assert_eq!(vf.layout.format, VideoPixelFormat::Yuv420p);
        assert_eq!(vf.data.len(), 320 * 240 * 3 / 2);
        assert!(vf.data.iter().any(|&b| b != 0), "frame pixels all zero");
        assert!(
            vf.pts_sec >= prev_pts - 1e-6,
            "non-monotonic PTS: {} < {}",
            vf.pts_sec,
            prev_pts
        );
        prev_pts = vf.pts_sec;
    }

    let total_stereo_frames: usize = audio_chunks
        .iter()
        .map(|c| c.stereo_samples.len() / 2)
        .sum();
    assert!(
        (88_000..=104_000).contains(&total_stereo_frames),
        "expected ~96,000 resampled stereo frames at 48 kHz, got {total_stereo_frames}"
    );
    let mut sum_sq = 0.0_f64;
    let mut count = 0_usize;
    for chunk in &audio_chunks {
        for &s in &chunk.stereo_samples {
            sum_sq += f64::from(s) * f64::from(s);
            count += 1;
        }
    }
    let rms = (sum_sq / count.max(1) as f64).sqrt();
    assert!(rms > 0.05, "resampled audio unexpectedly quiet: rms={rms}");

    let (mut frame_pub, mut frame_rx) = create_frame_channel();
    let mut seek_audio = Vec::new();
    let landed = decoder
        .seek_and_land(
            Seconds::new(1.0).unwrap(),
            TimelineEpoch::INITIAL.next(),
            true,
            &mut frame_pub,
            &mut seek_audio,
            &mut recycle,
        )
        .expect("seek to 1.0 s");

    let pts = landed.expect("landed video frame");
    assert!(
        (0.85..=1.15).contains(&pts),
        "seek landed too far from 1.0 s: {pts}"
    );
    let published = frame_rx.poll_latest().expect("published frame after seek");
    assert_eq!(published.width, 320);
    assert_eq!(published.height, 240);
    assert_eq!(published.layout.format, VideoPixelFormat::Yuv420p);
    assert!(published.has_valid_data());
}

#[test]
fn decodes_video_only_mp4_silently() {
    let dir = TempDirGuard::new("video_only");
    let mp4 = dir.path().join("video_only.mp4");
    synthesize_video_only_mp4(&mp4);

    let rate_48k = SampleRate::new(48_000).unwrap();
    let mut decoder = MediaDecoder::open(&mp4, rate_48k, (320, 240)).expect("open video-only mp4");
    assert!(!decoder.metadata().has_audio);

    let mut video_frames = Vec::new();
    let mut recycle = Vec::new();
    let mut audio_chunks = Vec::new();
    while decoder
        .decode_next_batch(&mut video_frames, &mut recycle, &mut audio_chunks)
        .expect("decode video-only")
    {}

    assert!(video_frames.len() >= 20);
    assert!(audio_chunks.is_empty());
}

#[test]
fn rejects_corrupt_file_without_panicking() {
    let dir = TempDirGuard::new("corrupt");
    let corrupt = dir.path().join("corrupt.mp4");
    fs::write(&corrupt, b"not a valid mp4 container at all").expect("write corrupt bytes");

    let rate_48k = SampleRate::new(48_000).unwrap();
    let res = MediaDecoder::open(&corrupt, rate_48k, (320, 240));
    assert!(
        matches!(
            res,
            Err(MediaError::FileOpenFailed { .. } | MediaError::UnsupportedOrCorruptStream { .. })
        ),
        "expected MediaError on corrupt file, got {}",
        res.err().map(|e| e.to_string()).unwrap_or_default()
    );
}

#[test]
fn worker_delivers_frames_and_audio_end_to_end() {
    let dir = TempDirGuard::new("worker");
    let mp4 = dir.path().join("worker_test.mp4");
    synthesize_color_bars_sine_mp4(&mp4);

    let rate_48k = SampleRate::new(48_000).unwrap();
    let target = Arc::new(AtomicPlaybackTarget::new());
    let repaints = Arc::new(AtomicUsize::new(0));
    let repaints_cb = Arc::clone(&repaints);

    let (engine, mut audio_rx, mut frame_rx) = MediaEngine::spawn(
        rate_48k,
        Arc::clone(&target),
        Some(Arc::new(move || {
            repaints_cb.fetch_add(1, Ordering::Relaxed);
        })),
    )
    .expect("spawn media worker");

    let play_epoch = TimelineEpoch::INITIAL.next();
    target.publish_action(SyncAction::Seek {
        target: Seconds::ZERO,
        epoch: play_epoch,
        play_after: true,
    });
    engine
        .send_command(MediaCommand::LoadFile(mp4))
        .expect("send LoadFile");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    let mut got_frame = false;
    let mut got_audio_samples = 0_usize;
    let mut non_zero_audio = false;

    while Instant::now() < deadline {
        if matches!(engine.status(), MediaStatus::Ready { .. }) {
            ready = true;
        }
        if let Some(frame) = frame_rx.poll_latest()
            && frame.width > 0
            && frame.height > 0
        {
            assert_eq!(frame.width, 320);
            assert_eq!(frame.height, 240);
            assert_eq!(frame.layout.format, VideoPixelFormat::Yuv420p);
            assert!(frame.has_valid_data());
            got_frame = true;
        }
        while let Ok(sample) = audio_rx.pop() {
            assert_eq!(sample.epoch, play_epoch.as_u64());
            got_audio_samples += 1;
            if sample.l.abs() > 0.01 || sample.r.abs() > 0.01 {
                non_zero_audio = true;
            }
        }
        if ready && got_frame && got_audio_samples >= 512 && non_zero_audio {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(ready, "worker did not reach Ready: {:?}", engine.status());
    assert!(got_frame, "worker never published a valid video frame");
    assert!(
        got_audio_samples >= 512 && non_zero_audio,
        "worker did not push non-silent audio frames (got {got_audio_samples})"
    );
    assert!(repaints.load(Ordering::Relaxed) >= 1);

    drop(engine);
}

fn synthesize_chunked_mp4(path: &std::path::Path, duration_secs: f64, width: u32, height: u32) {
    let ffmpeg = std::env::var_os("FFMPEG_EXE")
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| {
            let p = std::path::PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe");
            p.exists().then_some(p)
        })
        .unwrap_or_else(|| std::path::PathBuf::from("ffmpeg"));

    let dur = format!("{duration_secs:.3}");
    let out = std::process::Command::new(&ffmpeg)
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
        .expect("spawn ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn budgeted_decode_preserves_video_frames_while_advancing_audio() {
    let dir = TempDirGuard::new("budgeted_av");
    let mp4 = dir.path().join("chunked_3s.mp4");
    synthesize_chunked_mp4(&mp4, 3.0, 320, 240);

    let rate_48k = SampleRate::new(48_000).unwrap();
    let mut dec = MediaDecoder::open(&mp4, rate_48k, (320, 240)).expect("open chunked mp4");

    let mut vframes = Vec::new();
    let mut recycle = Vec::new();
    let mut achunks = Vec::new();

    // Decode with zero video-frame budget until audio is extracted across the first video chunk.
    for _ in 0..64 {
        let more = dec
            .decode_next_batch_with_budget(None, Some(0), &mut vframes, &mut recycle, &mut achunks)
            .expect("audio-ahead decode");
        assert!(
            vframes.is_empty(),
            "zero video budget must not allocate/scale video frames"
        );
        if !achunks.is_empty() || !more {
            break;
        }
    }
    assert!(
        !achunks.is_empty(),
        "expected audio chunks even when video queue is full (budget = 0)"
    );

    // Drain remaining frames with a 1-frame budget and verify all queued video packets survive.
    let mut total_video_frames = 0_usize;
    let mut prev_v_pts = -1.0_f64;
    loop {
        vframes.clear();
        let more = dec
            .decode_next_batch_with_budget(None, Some(1), &mut vframes, &mut recycle, &mut achunks)
            .expect("budgeted drain");
        for vf in vframes.drain(..) {
            assert!(
                vf.pts_sec + 1e-6 >= prev_v_pts,
                "video PTS moved backwards: {} < {}",
                vf.pts_sec,
                prev_v_pts
            );
            prev_v_pts = vf.pts_sec;
            total_video_frames += 1;
            recycle.push(vf.data);
        }
        if !more {
            break;
        }
    }

    assert!(
        total_video_frames >= 80,
        "expected >= 80 video frames from 3s @ 30fps, got {total_video_frames}"
    );
    let total_audio_frames: usize = achunks.iter().map(|c| c.stereo_samples.len() / 2).sum();
    assert!(
        total_audio_frames >= 130_000,
        "expected ~144,000 audio frames at 48 kHz, got {total_audio_frames}"
    );
}

#[test]
fn chunk_interleaved_mp4_streams_audio_continuously_without_stalls() {
    use video_player_sync::{
        FreePlayCommand, PlaybackMode, SamplePos, SyncController, TransportSnapshot,
    };

    let dir = TempDirGuard::new("chunked_stream");
    let mp4 = dir.path().join("chunked_1s_stream.mp4");
    synthesize_chunked_mp4(&mp4, 4.5, 640, 360);

    let host_hz = 48_000_u32;
    let rate = SampleRate::new(host_hz).unwrap();
    let target = Arc::new(AtomicPlaybackTarget::new());
    let (engine, mut audio_rx, mut frame_rx) =
        MediaEngine::spawn(rate, Arc::clone(&target), None).expect("spawn media worker");
    engine
        .send_command(MediaCommand::SetViewportHint {
            width: 640,
            height: 360,
        })
        .expect("viewport hint");
    engine
        .send_command(MediaCommand::LoadFile(mp4))
        .expect("load chunked mp4");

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
    ctrl.set_mode(PlaybackMode::FreePlay, None);

    // Pre-roll paused for 250 ms just like a user opening the plugin before hitting Play.
    let block_samples = 480_usize;
    let paused_action = ctrl.update_block(
        TransportSnapshot {
            playing: false,
            pos_samples: Some(SamplePos::new(0)),
            pos_seconds_fallback: None,
            sample_rate: rate,
            loop_range: None,
        },
        block_samples as u32,
    );
    target.publish_action(paused_action);
    std::thread::sleep(Duration::from_millis(250));

    let play_action = ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true));
    target.publish_action(play_action);

    let tol_samples = (f64::from(host_hz) * 0.025).round() as i64;
    let block_dur = Duration::from_secs_f64(block_samples as f64 / f64::from(host_hz));
    let mut pace_origin = Instant::now();
    let mut pace_blocks = 0_u32;

    let mut max_consecutive_empty_blocks = 0_usize;
    let mut cur_consecutive_empty = 0_usize;
    let mut active_audio_blocks = 0_usize;
    let mut latest_video_pts = 0.0_f64;

    for block in 0..320 {
        if block == 120 {
            let pause_action = ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(false));
            target.publish_action(pause_action);
            std::thread::sleep(Duration::from_millis(120));
            let resume_action = ctrl.apply_free_play_command(FreePlayCommand::SetPlaying(true));
            target.publish_action(resume_action);
            pace_origin = Instant::now();
            pace_blocks = 0;
        }

        let action = ctrl.update_block(
            TransportSnapshot {
                playing: false,
                pos_samples: Some(SamplePos::new(0)),
                pos_seconds_fallback: None,
                sample_rate: rate,
                loop_range: None,
            },
            block_samples as u32,
        );
        target.publish_action(action);

        let (epoch_raw, playhead_sec) = match action {
            SyncAction::ContinuePlaying { target, epoch, .. }
            | SyncAction::Seek { target, epoch, .. } => (epoch.as_u64(), target.as_f64()),
            SyncAction::Paused {
                position, epoch, ..
            } => (epoch.as_u64(), position.as_f64()),
            SyncAction::HoldPreRoll { epoch } => (epoch.as_u64(), 0.0),
        };
        let playhead_samples = (playhead_sec * f64::from(host_hz)).round() as i64;

        let mut popped = 0_usize;
        for i in 0..block_samples {
            let s_target = playhead_samples + i as i64;
            while let Ok(chunk) = audio_rx.read_chunk(1) {
                let f = chunk.as_slices().0[0];
                if f.epoch != epoch_raw || f.pts_samples < s_target - tol_samples {
                    chunk.commit(1);
                    continue;
                }
                if f.pts_samples <= s_target + tol_samples {
                    chunk.commit(1);
                    popped += 1;
                }
                break;
            }
        }

        if popped == block_samples {
            active_audio_blocks += 1;
            cur_consecutive_empty = 0;
        } else {
            cur_consecutive_empty += 1;
            max_consecutive_empty_blocks = max_consecutive_empty_blocks.max(cur_consecutive_empty);
        }

        if let Some(vf) = frame_rx.poll_latest()
            && vf.width > 0
        {
            latest_video_pts = latest_video_pts.max(vf.pts_sec);
        }

        pace_blocks += 1;
        let next_tick = pace_origin + block_dur.mul_f64(f64::from(pace_blocks));
        while Instant::now() < next_tick {
            std::thread::yield_now();
        }
    }

    assert!(
        active_audio_blocks >= 310,
        "expected >= 310/320 contiguous audio blocks across 1s chunked MP4, got {active_audio_blocks}"
    );
    assert!(
        max_consecutive_empty_blocks <= 3,
        "unexpected mid-stream audio dropout: max_consecutive_empty_blocks={max_consecutive_empty_blocks}"
    );
    assert!(
        latest_video_pts >= 2.5,
        "expected video to advance past 2.5s alongside audio, stopped at {latest_video_pts:.3}s"
    );
    drop(engine);
}

#[test]
fn interruptible_seek_aborts_on_stale_generation_and_preserves_post_target_frames() {
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;

    let dir = TempDirGuard::new("interrupt_seek");
    let mp4 = dir.path().join("bars_440hz.mp4");
    synthesize_color_bars_sine_mp4(&mp4);

    let rate_48k = SampleRate::new(48_000).unwrap();
    let mut decoder = MediaDecoder::open(&mp4, rate_48k, (160, 120)).expect("open mp4");
    let (mut frame_pub, mut frame_rx) = create_frame_channel();
    let mut video_queue = VecDeque::new();
    let mut audio_out = Vec::new();
    let mut recycle = Vec::new();

    // Pre-cancelled seek aborts immediately without publishing any frame.
    let abort_now = AtomicBool::new(true);
    let aborted = decoder
        .seek_and_land_interruptible(
            Seconds::new(1.0).unwrap(),
            TimelineEpoch::INITIAL,
            true,
            None,
            &|| abort_now.load(Ordering::Relaxed),
            &mut frame_pub,
            &mut video_queue,
            &mut audio_out,
            &mut recycle,
        )
        .expect("aborted seek");
    assert_eq!(aborted, None);
    assert!(frame_rx.poll_latest().is_none());
    assert!(video_queue.is_empty());

    // Normal interruptible seek lands on ~1.0s and records last_decoded_video_pts.
    abort_now.store(false, Ordering::Relaxed);
    let landed = decoder
        .seek_and_land_interruptible(
            Seconds::new(1.0).unwrap(),
            TimelineEpoch::INITIAL.next(),
            false,
            None,
            &|| abort_now.load(Ordering::Relaxed),
            &mut frame_pub,
            &mut video_queue,
            &mut audio_out,
            &mut recycle,
        )
        .expect("completed seek")
        .expect("landed frame");
    assert!((0.85..=1.15).contains(&landed));
    assert!(frame_rx.poll_latest().is_some());
    assert!(decoder.last_decoded_video_pts().is_some());
}

#[test]
fn live_playhead_interpolates_while_playing_and_freezes_when_paused() {
    let target = AtomicPlaybackTarget::new();
    let epoch = TimelineEpoch::INITIAL.next();

    target.publish_action(SyncAction::ContinuePlaying {
        target: Seconds::new(2.0).unwrap(),
        drift_sec: 0.0,
        epoch,
    });
    std::thread::sleep(Duration::from_millis(25));
    let rolling = target.live_playhead_seconds();
    assert!(
        rolling > 2.01 && rolling <= 2.085,
        "expected interpolated playhead slightly ahead of 2.0, got {rolling}"
    );

    target.publish_action(SyncAction::Paused {
        position: Seconds::new(2.025).unwrap(),
        epoch,
    });
    std::thread::sleep(Duration::from_millis(25));
    let paused = target.live_playhead_seconds();
    assert!(
        (paused - 2.025).abs() < 1e-12,
        "expected paused playhead frozen at 2.025, got {paused}"
    );
}

#[test]
fn falls_back_to_swscale_rgba8_for_yuv422p_and_oversized_gpu_limits() {
    let dir = TempDirGuard::new("swscale_fallback");
    let yuv420_mp4 = dir.path().join("bars_420.mp4");
    synthesize_video_only_mp4(&yuv420_mp4);

    // Lower `max_gpu_texture_dim` below native 320x240 -> triggers bounded `swscale` RGBA8.
    let rate_48k = SampleRate::new(48_000).unwrap();
    let mut dec = MediaDecoder::open(&yuv420_mp4, rate_48k, (256, 256)).expect("open mp4");
    dec.set_max_gpu_texture_dim(256);

    let mut vframes = Vec::new();
    let mut recycle = Vec::new();
    let mut achunks = Vec::new();
    while vframes.is_empty()
        && dec
            .decode_next_batch(&mut vframes, &mut recycle, &mut achunks)
            .expect("decode with lowered gpu limit")
    {}
    let scaled = vframes.first().expect("decoded scaled fallback frame");
    assert_eq!(scaled.layout.format, VideoPixelFormat::Rgba8);
    assert!(scaled.width <= 256 && scaled.height <= 256);
    assert_eq!(
        scaled.data.len(),
        (scaled.width as usize) * (scaled.height as usize) * 4
    );

    // Synthesize a 4:2:2 rawvideo/ffv1 AVI or libx264 4:2:2 stream -> rare pixel format fallback.
    let yuv422_mkv = dir.path().join("bars_422.mkv");
    let ffmpeg = find_ffmpeg_cli();
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=0.4:size=160x120:rate=15",
            "-an",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "yuv422p",
        ])
        .arg(&yuv422_mkv)
        .status()
        .expect("run ffmpeg for yuv422p mkv");
    assert!(status.success(), "ffmpeg 4:2:2 generation failed");

    let mut dec422 = MediaDecoder::open(&yuv422_mkv, rate_48k, (160, 120)).expect("open 422 mkv");
    vframes.clear();
    while vframes.is_empty()
        && dec422
            .decode_next_batch(&mut vframes, &mut recycle, &mut achunks)
            .expect("decode 422 mkv")
    {}
    let f422 = vframes.first().expect("decoded 4:2:2 fallback frame");
    assert_eq!(f422.layout.format, VideoPixelFormat::Rgba8);
    assert_eq!(f422.width, 160);
    assert_eq!(f422.height, 120);
    assert_eq!(f422.data.len(), 160 * 120 * 4);
}

#[test]
fn hw_decode_h264_stages_cpu_frames_survives_rapid_scrubs_and_sw_fallback_works() {
    let dir = TempDirGuard::new("hw_decode_h264");
    let mp4 = dir.path().join("h264_scrub.mp4");
    synthesize_chunked_mp4(&mp4, 2.0, 320, 240);

    let rate_48k = SampleRate::new(48_000).unwrap();

    // 1. HW-preferred open (D3D11VA on Windows when available, otherwise clean SW fallback).
    let mut hw_dec = MediaDecoder::open(&mp4, rate_48k, (320, 240)).expect("open h264 mp4");
    let mut vframes = Vec::new();
    let mut recycle = Vec::new();
    let mut achunks = Vec::new();
    while vframes.is_empty()
        && hw_dec
            .decode_next_batch(&mut vframes, &mut recycle, &mut achunks)
            .expect("decode hw batch")
    {}
    let first = vframes.first().expect("decoded first h264 frame");
    assert_eq!(first.width, 320);
    assert_eq!(first.height, 240);
    assert!(
        matches!(
            first.layout.format,
            VideoPixelFormat::Nv12 | VideoPixelFormat::Yuv420p | VideoPixelFormat::P010
        ),
        "unexpected staged format {:?}",
        first.layout.format
    );
    assert!(first.data.iter().any(|&b| b != 0), "staged pixels all zero");

    // 2. Perform 24 rapid seeks across timestamps > D3D11 extra_hw_frames pool size (8)
    // to prove `av_hwframe_transfer_data` + `av_frame_unref` never exhaust HW surfaces.
    let (mut frame_pub, mut frame_rx) = create_frame_channel();
    for i in 0..24_u32 {
        let target_sec = (f64::from(i % 8) * 0.22).min(1.8);
        let mut audio_out = Vec::new();
        let landed = hw_dec
            .seek_and_land(
                Seconds::clamped(target_sec),
                TimelineEpoch::INITIAL.next(),
                false,
                &mut frame_pub,
                &mut audio_out,
                &mut recycle,
            )
            .expect("rapid hw seek");
        assert!(landed.is_some(), "seek {i} at {target_sec}s returned None");
        let published = frame_rx.poll_latest().expect("published scrubbed frame");
        assert_eq!(published.width, 320);
        assert_eq!(published.height, 240);
        assert!(published.has_valid_data());
    }

    // 3. Forced software decode yields identical dimensions via YUV420P without HW context.
    let mut sw_dec =
        MediaDecoder::open_with_hw(&mp4, rate_48k, (320, 240), false).expect("open sw h264");
    assert_eq!(sw_dec.hw_backend(), None);
    vframes.clear();
    while vframes.is_empty()
        && sw_dec
            .decode_next_batch(&mut vframes, &mut recycle, &mut achunks)
            .expect("decode sw batch")
    {}
    let sw_first = vframes.first().expect("decoded sw h264 frame");
    assert_eq!(sw_first.layout.format, VideoPixelFormat::Yuv420p);
    assert_eq!(sw_first.width, 320);
    assert_eq!(sw_first.height, 240);
}

fn flatten_audio_chunks_from_zero(
    chunks: &[video_player_media::DecodedAudioChunk],
) -> Vec<(f32, f32)> {
    let mut out = Vec::new();
    for chunk in chunks {
        if out.is_empty() {
            assert_eq!(
                chunk.start_sample, 0,
                "expected first audio chunk to start at sample 0, got {}",
                chunk.start_sample
            );
        } else {
            assert_eq!(
                chunk.start_sample,
                out.len() as i64,
                "audio chunk gap/overlap at sample {}: expected {}, got {}",
                out.len(),
                out.len(),
                chunk.start_sample
            );
        }
        let (pairs, _) = chunk.stereo_samples.as_chunks::<2>();
        for &[l, r] in pairs {
            out.push((l, r));
        }
    }
    out
}

#[test]
fn seek_to_zero_preserves_aac_priming_samples_from_sample_zero() {
    let dir = TempDirGuard::new("aac_priming_seek_zero");
    let mp4 = dir.path().join("aac_priming.mp4");
    synthesize_color_bars_sine_mp4(&mp4);

    let rate_44k = SampleRate::new(44_100).unwrap();

    // 1. Fresh sequential decode (no seek) provides exact ground truth with priming intact.
    let mut fresh_dec = MediaDecoder::open(&mp4, rate_44k, (320, 240)).expect("open fresh mp4");
    let mut fresh_chunks = Vec::new();
    while fresh_dec
        .decode_next_audio_only_batch(&mut fresh_chunks)
        .expect("decode fresh audio batch")
    {}
    let fresh_samples = flatten_audio_chunks_from_zero(&fresh_chunks);
    assert!(
        fresh_samples.len() >= 80_000,
        "expected ~88,200 samples, got {}",
        fresh_samples.len()
    );

    // 2. Decode partway into the file so decoder MDCT memory is non-zero, then seek(0.0).
    let mut seek_dec = MediaDecoder::open(&mp4, rate_44k, (320, 240)).expect("open seek mp4");
    let mut warmup_v = Vec::new();
    let mut recycle = Vec::new();
    let mut warmup_a = Vec::new();
    for _ in 0..8 {
        if !seek_dec
            .decode_next_batch(&mut warmup_v, &mut recycle, &mut warmup_a)
            .expect("warmup decode")
        {
            break;
        }
        for vf in warmup_v.drain(..) {
            seek_dec_recycle_unused(&mut recycle, vf.data);
        }
    }
    assert!(
        !warmup_a.is_empty(),
        "expected warmup decode to produce audio before seek(0.0)"
    );

    let (mut frame_pub, _frame_rx) = create_frame_channel();
    let mut seek_a = Vec::new();
    let landed = seek_dec
        .seek_and_land(
            Seconds::ZERO,
            TimelineEpoch::INITIAL.next(),
            true,
            &mut frame_pub,
            &mut seek_a,
            &mut recycle,
        )
        .expect("seek_and_land(0.0)");
    assert!(landed.is_some(), "expected landed frame at t=0.0");

    let mut rewound_v = Vec::new();
    while seek_dec
        .decode_next_batch(&mut rewound_v, &mut recycle, &mut seek_a)
        .expect("decode after seek(0.0)")
    {
        for vf in rewound_v.drain(..) {
            seek_dec_recycle_unused(&mut recycle, vf.data);
        }
    }
    let rewound_samples = flatten_audio_chunks_from_zero(&seek_a);
    assert_eq!(
        rewound_samples.len(),
        fresh_samples.len(),
        "seek(0.0) changed total sample count"
    );

    // Verify priming region (0..576) and full clip match fresh decode bit-tightly.
    let mut max_diff_start = 0.0_f32;
    let mut max_diff_full = 0.0_f32;
    for (idx, (&(fl, fr), &(rl, rr))) in
        fresh_samples.iter().zip(rewound_samples.iter()).enumerate()
    {
        let diff = (fl - rl).abs().max((fr - rr).abs());
        if idx < 2_048 {
            max_diff_start = max_diff_start.max(diff);
        }
        max_diff_full = max_diff_full.max(diff);
    }
    assert!(
        max_diff_start < 1e-4,
        "priming window 0..2048 mismatched fresh decode after seek(0.0): max_diff={max_diff_start}"
    );
    assert!(
        max_diff_full < 1e-4,
        "full clip mismatched fresh decode after seek(0.0): max_diff={max_diff_full}"
    );

    // 3. Rewind again via seek(0.0) and drain with offline audio-only path.
    seek_dec
        .seek(Seconds::ZERO)
        .expect("seek(0.0) for audio-only");
    let mut audio_only_chunks = Vec::new();
    while seek_dec
        .decode_next_audio_only_batch(&mut audio_only_chunks)
        .expect("audio-only decode batch")
    {}
    let audio_only_samples = flatten_audio_chunks_from_zero(&audio_only_chunks);
    assert_eq!(audio_only_samples.len(), fresh_samples.len());
    let max_diff_audio_only = fresh_samples
        .iter()
        .zip(audio_only_samples.iter())
        .map(|(&(fl, fr), &(al, ar))| (fl - al).abs().max((fr - ar).abs()))
        .fold(0.0_f32, f32::max);
    assert!(
        max_diff_audio_only < 1e-4,
        "audio-only offline batch decode mismatched fresh decode: max_diff={max_diff_audio_only}"
    );
}

#[test]
fn linked_ffmpeg_reports_lgpl_license() {
    let license = video_player_media::ffmpeg_avutil_license().expect("query libavutil license");
    assert!(
        license.starts_with("LGPL"),
        "expected LGPL FFmpeg build, got '{license}'"
    );
}

#[test]
fn seek_zero_preserves_opening_video_when_audio_stream_is_delayed() {
    let dir = TempDirGuard::new("delayed_audio_seek_zero");
    let mp4 = dir.path().join("delayed_audio.mp4");
    let ffmpeg = find_ffmpeg_cli();
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2.0:size=320x240:rate=24",
            "-f",
            "lavfi",
            "-itsoffset",
            "1.0",
            "-i",
            "sine=frequency=440:sample_rate=44100:duration=1.0",
            "-c:v",
            "mpeg4",
            "-q:v",
            "5",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-b:a",
            "128k",
        ])
        .arg(&mp4)
        .status()
        .expect("run ffmpeg CLI to synthesize delayed-audio mp4");
    assert!(status.success(), "delayed-audio fixture generation failed");

    let rate_48k = SampleRate::new(48_000).unwrap();
    let mut dec = MediaDecoder::open(&mp4, rate_48k, (320, 240)).expect("open delayed-audio mp4");
    let mut recycle = Vec::new();
    let mut v_warmup = Vec::new();
    let mut a_warmup = Vec::new();
    for _ in 0..8 {
        if !dec
            .decode_next_batch(&mut v_warmup, &mut recycle, &mut a_warmup)
            .expect("warmup decode")
        {
            break;
        }
        for vf in v_warmup.drain(..) {
            seek_dec_recycle_unused(&mut recycle, vf.data);
        }
    }

    let (mut frame_pub, mut frame_rx) = create_frame_channel();
    let mut seek_audio = Vec::new();
    let landed = dec
        .seek_and_land(
            Seconds::ZERO,
            TimelineEpoch::INITIAL.next(),
            false,
            &mut frame_pub,
            &mut seek_audio,
            &mut recycle,
        )
        .expect("seek(0.0) on delayed-audio mp4")
        .expect("landed opening video frame");
    assert!(
        landed < 0.20,
        "seek(0.0) jumped past opening video because audio started late: landed={landed:.3}s"
    );
    let published = frame_rx.poll_latest().expect("published opening frame");
    assert!(published.has_valid_data());
}

#[test]
fn worker_rejects_directory_path_without_panicking() {
    let dir = TempDirGuard::new("reject_dir_load");
    let rate_48k = SampleRate::new(48_000).unwrap();
    let target = Arc::new(AtomicPlaybackTarget::new());
    let (engine, _audio_rx, _frame_rx) =
        MediaEngine::spawn(rate_48k, Arc::clone(&target), None).expect("spawn media worker");

    engine
        .send_command(MediaCommand::LoadFile(dir.path().to_path_buf()))
        .expect("send LoadFile(dir)");

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_error = false;
    while Instant::now() < deadline {
        if matches!(engine.status(), MediaStatus::Error { .. }) {
            saw_error = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_error,
        "expected MediaStatus::Error when loading directory"
    );
    assert_eq!(target.pending_loads(), 0);
}

#[test]
fn decodes_av1_10bit_with_hw_to_sw_libdav1d_fallback() {
    let dir = TempDirGuard::new("av1_10bit");
    let mp4 = dir.path().join("av1_10bit.mp4");
    let ffmpeg = find_ffmpeg_cli();
    let status = Command::new(&ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=0.25:size=64x64:rate=24",
            "-an",
            "-c:v",
            "libaom-av1",
            "-cpu-used",
            "8",
            "-usage",
            "realtime",
            "-pix_fmt",
            "yuv420p10le",
        ])
        .arg(&mp4)
        .status()
        .expect("run ffmpeg CLI to synthesize 10-bit AV1 mp4");
    assert!(status.success(), "AV1 fixture generation failed");

    let rate_48k = SampleRate::new(48_000).unwrap();
    let mut dec = MediaDecoder::open(&mp4, rate_48k, (320, 240)).expect("open AV1 mp4");
    assert_eq!(dec.metadata().video_codec, "av1");

    let mut video_out = Vec::new();
    let mut audio_out = Vec::new();
    let mut recycle = Vec::new();
    for _ in 0..8 {
        let more = dec
            .decode_next_batch(&mut video_out, &mut recycle, &mut audio_out)
            .expect("AV1 decode_next_batch must fall back cleanly to libdav1d instead of ENOSYS");
        if !video_out.is_empty() || !more {
            break;
        }
    }
    assert!(
        !video_out.is_empty(),
        "expected at least one decoded AV1 video frame"
    );
    for vf in video_out.drain(..) {
        assert!(!vf.data.is_empty());
        seek_dec_recycle_unused(&mut recycle, vf.data);
    }

    let (mut frame_pub, mut frame_rx) = create_frame_channel();
    let landed = dec
        .seek_and_land(
            Seconds::ZERO,
            TimelineEpoch::INITIAL.next(),
            false,
            &mut frame_pub,
            &mut audio_out,
            &mut recycle,
        )
        .expect("seek(0.0) on AV1 10-bit clip")
        .expect("landed opening AV1 frame");
    assert!(landed < 0.10, "expected opening frame, got {landed:.3}s");
    assert!(frame_rx.poll_latest().is_some());
}

fn seek_dec_recycle_unused(pool: &mut Vec<Vec<u8>>, buf: Vec<u8>) {
    video_player_media::decoder::recycle_buffer(pool, buf);
}
