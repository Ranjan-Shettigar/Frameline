use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use video_player_media::{
    AtomicPlaybackTarget, MediaCommand, MediaDecoder, MediaEngine, MediaError, MediaStatus,
    create_frame_channel,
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
        assert_eq!(vf.width, 160);
        assert_eq!(vf.height, 120);
        assert_eq!(vf.rgba.len(), 160 * 120 * 4);
        assert!(vf.rgba.iter().any(|&b| b != 0), "frame pixels all zero");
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
    assert_eq!(published.width, 160);
    assert_eq!(published.height, 120);
    assert_eq!(published.rgba.len(), 160 * 120 * 4);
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
    );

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
            assert_eq!(frame.rgba.len(), 320 * 240 * 4);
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
