#![cfg(feature = "ffmpeg")]

//! Seek-stress coverage for the arrow-key scrubbing regressions: repeated
//! backward seeks past the start of the source, rapid alternating seeks, and
//! seeking while paused must all keep frames flowing instead of freezing the
//! picture.
//!
//! Run with a real media file:
//! `MEDIA_PLAYBACK_TEST_MEDIA=path\to\clip.mp4 cargo test --features ffmpeg --test seek_stress`

use std::time::{Duration, Instant};

use crossbeam_channel::{Sender, unbounded};
use media_playback_engine::{
    Result,
    core::MediaTime,
    demuxer::MediaSource,
    engine::{EngineBuilder, PipelineBackends, RuntimeConfig},
    renderer::{RenderFrame, VideoRenderer},
};

#[derive(Debug)]
struct ProbeRenderer {
    frame_tx: Sender<RenderFrame>,
}

impl VideoRenderer for ProbeRenderer {
    fn upload_frame(&mut self, frame: RenderFrame) -> Result<()> {
        let _ = self.frame_tx.send(frame);
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        Ok(())
    }
}

fn drain_frames(frame_rx: &crossbeam_channel::Receiver<RenderFrame>) -> usize {
    let mut drained = 0;
    while frame_rx.try_recv().is_ok() {
        drained += 1;
    }
    drained
}

/// Asserts playback keeps producing (non-stalled) frames after a seek burst.
fn assert_frames_flow(
    runtime: &media_playback_engine::engine::EngineRuntime,
    frame_rx: &crossbeam_channel::Receiver<RenderFrame>,
) -> Vec<MediaTime> {
    let mut pts_seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && pts_seen.len() < 10 {
        if let Ok(frame) = frame_rx.recv_timeout(Duration::from_millis(500)) {
            pts_seen.push(frame.pts);
        } else {
            eprintln!(
                "assert_frames_flow waiting: state={:?} pos={}us stats={:?}",
                runtime.playback_state(),
                runtime.position().as_micros(),
                runtime.pipeline_stats()
            );
        }
    }

    assert!(
        pts_seen.len() >= 10,
        "playback should keep producing frames after the seek burst (got {}; state={:?} pos={}us stats={:?})",
        pts_seen.len(),
        runtime.playback_state(),
        runtime.position().as_micros(),
        runtime.pipeline_stats()
    );
    pts_seen
}

#[test]
fn ffmpeg_repeated_backward_seeks_past_start_keep_playing() {
    let Ok(media_path) = std::env::var("MEDIA_PLAYBACK_TEST_MEDIA") else {
        eprintln!(
            "skipping ffmpeg_repeated_backward_seeks_past_start_keep_playing: \
             set MEDIA_PLAYBACK_TEST_MEDIA to a real media file to run it"
        );
        return;
    };

    let (frame_tx, frame_rx) = unbounded();
    let mut runtime = EngineBuilder::new()
        .with_backends(PipelineBackends::ffmpeg_with_null_renderer())
        .with_renderer(Box::new(ProbeRenderer { frame_tx }))
        .with_runtime_config(RuntimeConfig {
            engine_tick_wait: Duration::from_millis(2),
            renderer_idle_wait: Duration::from_millis(2),
            audio_sink_idle_wait: Duration::from_millis(2),
            ..RuntimeConfig::default()
        })
        .build()
        .expect("engine runtime should spawn");

    runtime
        .load(MediaSource::new(&media_path))
        .expect("media should load");
    runtime.play().expect("playback should start");

    let first = frame_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("a decoded video frame should reach the renderer");
    let _ = first;

    // Hammer the left arrow past the start of the video: every target clamps
    // to (or before) the first decodable timestamp. Before the start-time
    // clamp and demuxer hold, this froze the picture for the full settle
    // window on every press.
    for _ in 0..12 {
        runtime
            .seek(MediaTime::ZERO, true)
            .expect("backward seek should succeed");
    }
    drain_frames(&frame_rx);

    // The picture must be live again immediately after the burst, showing a
    // frame at/near the start rather than pre-seek residue.
    let pts_seen = assert_frames_flow(&runtime, &frame_rx);
    let first_pts = pts_seen[0].as_micros();
    assert!(
        first_pts < Duration::from_secs(3).as_micros() as i64,
        "first frame after seeking to the start should be near the start, got {}ms",
        first_pts / 1_000
    );

    runtime.shutdown().expect("shutdown should be clean");
}

#[test]
fn ffmpeg_rapid_alternating_seeks_keep_playing() {
    let Ok(media_path) = std::env::var("MEDIA_PLAYBACK_TEST_MEDIA") else {
        eprintln!(
            "skipping ffmpeg_rapid_alternating_seeks_keep_playing: \
             set MEDIA_PLAYBACK_TEST_MEDIA to a real media file to run it"
        );
        return;
    };

    let (frame_tx, frame_rx) = unbounded();
    let mut runtime = EngineBuilder::new()
        .with_backends(PipelineBackends::ffmpeg_with_null_renderer())
        .with_renderer(Box::new(ProbeRenderer { frame_tx }))
        .with_runtime_config(RuntimeConfig {
            engine_tick_wait: Duration::from_millis(2),
            renderer_idle_wait: Duration::from_millis(2),
            audio_sink_idle_wait: Duration::from_millis(2),
            ..RuntimeConfig::default()
        })
        .build()
        .expect("engine runtime should spawn");

    runtime
        .load(MediaSource::new(&media_path))
        .expect("media should load");
    runtime.play().expect("playback should start");

    let _ = frame_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("a decoded video frame should reach the renderer");

    // Simulate fast arrow scrubbing: left/right pairs issued back to back.
    let step = MediaTime::from_millis(3_000);
    for round in 0..10 {
        let current = runtime.position();
        let forward = current.saturating_add_micros(step.as_micros());
        let backward = forward.saturating_add_micros(-2 * step.as_micros());
        let _ = round;
        runtime
            .seek(if round % 2 == 0 { forward } else { backward }, true)
            .expect("alternating seek should succeed");
    }
    drain_frames(&frame_rx);

    assert_frames_flow(&runtime, &frame_rx);

    runtime.shutdown().expect("shutdown should be clean");
}

#[cfg(all(feature = "ffmpeg", feature = "audio"))]
#[test]
fn cpal_audio_seeking_keeps_frames_flowing() {
    // The windowed player paces video off the CPAL audio clock, which no
    // null-audio test exercises. This reproduces the real configuration:
    // backward seeks past the start while the audio clock re-anchors from
    // the CPAL callback must keep the picture alive.
    let Ok(media_path) = std::env::var("MEDIA_PLAYBACK_TEST_MEDIA") else {
        eprintln!(
            "skipping cpal_audio_seeking_keeps_frames_flowing: \
             set MEDIA_PLAYBACK_TEST_MEDIA to a real media file to run it"
        );
        return;
    };

    let (frame_tx, frame_rx) = unbounded();
    let mut runtime = EngineBuilder::new()
        .with_ffmpeg_cpal_audio_output(
            media_playback_engine::audio::CpalAudioOutputConfig::default(),
        )
        .with_renderer(Box::new(ProbeRenderer { frame_tx }))
        .with_runtime_config(RuntimeConfig {
            engine_tick_wait: Duration::from_millis(2),
            renderer_idle_wait: Duration::from_millis(2),
            audio_sink_idle_wait: Duration::from_millis(2),
            ..RuntimeConfig::default()
        })
        .build()
        .expect("engine runtime should spawn");

    runtime
        .load(MediaSource::new(&media_path))
        .expect("media should load");
    runtime.play().expect("playback should start");

    let _ = frame_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("a decoded video frame should reach the renderer");

    // Hammer the left arrow past the start of the video with live audio.
    for _ in 0..8 {
        runtime
            .seek(MediaTime::ZERO, true)
            .expect("backward seek should succeed");
    }
    drain_frames(&frame_rx);

    let pts_seen = assert_frames_flow(&runtime, &frame_rx);
    let first_pts = pts_seen[0].as_micros();
    assert!(
        first_pts < Duration::from_secs(3).as_micros() as i64,
        "first frame after seeking to the start should be near the start, got {}ms",
        first_pts / 1_000
    );

    // Paused scrubbing with live audio must still prime the target frame.
    runtime.pause().expect("pause should succeed");
    drain_frames(&frame_rx);
    runtime
        .seek(MediaTime::ZERO, false)
        .expect("paused seek should succeed");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut primed = false;
    while Instant::now() < deadline {
        match frame_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(frame) => {
                eprintln!("primed frame pts={}us", frame.pts.as_micros());
                primed = true;
                break;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                eprintln!(
                    "waiting: state={:?} pos={}us stats={:?}",
                    runtime.playback_state(),
                    runtime.position().as_micros(),
                    runtime.pipeline_stats()
                );
            }
            Err(err) => panic!("renderer channel failed: {err}"),
        }
    }
    assert!(
        primed,
        "paused seek with live audio should render the target frame \
         (state={:?} position={}us stats={stats:?})",
        runtime.playback_state(),
        runtime.position().as_micros(),
        stats = runtime.pipeline_stats()
    );

    runtime.shutdown().expect("shutdown should be clean");
}

#[test]
fn ffmpeg_paused_seek_renders_the_target_frame() {
    let Ok(media_path) = std::env::var("MEDIA_PLAYBACK_TEST_MEDIA") else {
        eprintln!(
            "skipping ffmpeg_paused_seek_renders_the_target_frame: \
             set MEDIA_PLAYBACK_TEST_MEDIA to a real media file to run it"
        );
        return;
    };

    let (frame_tx, frame_rx) = unbounded();
    let mut runtime = EngineBuilder::new()
        .with_backends(PipelineBackends::ffmpeg_with_null_renderer())
        .with_renderer(Box::new(ProbeRenderer { frame_tx }))
        .with_runtime_config(RuntimeConfig {
            engine_tick_wait: Duration::from_millis(2),
            renderer_idle_wait: Duration::from_millis(2),
            audio_sink_idle_wait: Duration::from_millis(2),
            ..RuntimeConfig::default()
        })
        .build()
        .expect("engine runtime should spawn");

    runtime
        .load(MediaSource::new(&media_path))
        .expect("media should load");
    runtime.play().expect("playback should start");

    let _ = frame_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("a decoded video frame should reach the renderer");
    runtime.pause().expect("pause should succeed");
    let paused = drain_frames(&frame_rx);
    let _ = paused;

    // Scrub while paused: the engine must render a frame near the seek
    // target even though playback stays paused. Before paused-priming this
    // produced no frame at all (the demuxer stayed parked and the engine
    // never rendered outside the Playing state).
    runtime
        .seek(MediaTime::ZERO, false)
        .expect("paused seek should succeed");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut primed = None;
    while Instant::now() < deadline {
        match frame_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(frame) => {
                primed = Some(frame.pts);
                break;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                eprintln!(
                    "waiting: state={:?} pos={}us stats={:?}",
                    runtime.playback_state(),
                    runtime.position().as_micros(),
                    runtime.pipeline_stats()
                );
            }
            Err(err) => panic!("renderer channel failed: {err}"),
        }
    }

    let primed_pts = primed.unwrap_or_else(|| {
        panic!(
            "paused seek should render a frame near the target (state={:?} pos={}us stats={:?})",
            runtime.playback_state(),
            runtime.position().as_micros(),
            runtime.pipeline_stats()
        )
    });
    assert!(
        primed_pts.as_micros() < Duration::from_secs(2).as_micros() as i64,
        "primed frame should be near the start of the media, got {}ms",
        primed_pts.as_micros() / 1_000
    );

    runtime.shutdown().expect("shutdown should be clean");
}
