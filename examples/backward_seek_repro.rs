//! Headless reproduction of the windowed player's Left/Right arrow scrubbing:
//! real FFmpeg backends with live CPAL audio pacing (the configuration the
//! windowed player actually runs in), minus the Vulkan presenter.
//!
//! ```powershell
//! . .\scripts\dev-env.ps1
//! cargo run --release --features "ffmpeg audio" --example backward_seek_repro -- "C:\path\to\clip.mp4"
//! ```

#[cfg(all(feature = "ffmpeg", feature = "audio"))]
mod repro {
    use std::time::{Duration, Instant};

    use crossbeam_channel::{Receiver, Sender, unbounded};
    use media_playback_engine::{
        Result,
        core::MediaTime,
        demuxer::MediaSource,
        engine::{EngineBuilder, RuntimeConfig},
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

    /// Watches rendered frames and reports delivery gaps (the freeze window).
    fn watch_frames(
        runtime: &media_playback_engine::engine::EngineRuntime,
        frame_rx: &Receiver<RenderFrame>,
        label: &str,
        watch_for: Duration,
    ) {
        let mut last_frame_at: Option<Instant> = None;
        let mut last_pts: Option<MediaTime> = None;
        let mut worst_gap = Duration::ZERO;
        let mut gap_pos = None;
        let deadline = Instant::now() + watch_for;
        let mut last_report = Instant::now();

        while Instant::now() < deadline {
            if let Ok(frame) = frame_rx.recv_timeout(Duration::from_millis(50)) {
                let now = Instant::now();
                if let (Some(prev_at), Some(prev_pts)) = (last_frame_at, last_pts) {
                    let gap = now.duration_since(prev_at);
                    if gap > worst_gap && gap > Duration::from_millis(150) {
                        worst_gap = gap;
                        gap_pos = Some((prev_pts, frame.pts));
                    }
                }
                last_frame_at = Some(now);
                last_pts = Some(frame.pts);
            }

            if last_report.elapsed() >= Duration::from_millis(500) {
                last_report = Instant::now();
                let pos = runtime.position().as_micros() / 1000;
                let state = runtime.playback_state();
                let frame_age = match (last_pts, last_frame_at) {
                    (Some(pts), Some(at)) => {
                        let drift = pos - pts.as_micros() / 1000;
                        format!(
                            "last frame pts {}ms, clock-frames drift {:+}ms, age {:?}",
                            pts.as_micros() / 1000,
                            drift,
                            last_frame_at
                                .map(|_| Instant::now() - at)
                                .unwrap_or_default()
                        )
                    }
                    _ => "no frames yet".to_string(),
                };
                eprintln!("[{label}] state={state:?} clock={pos}ms {frame_age}");
            }
        }

        match (worst_gap, gap_pos) {
            (gap, Some((from, to))) if gap >= Duration::from_millis(150) => eprintln!(
                "[{label}] WORST FRAME GAP: {gap:?} between pts {}ms and pts {}ms",
                from.as_micros() / 1000,
                to.as_micros() / 1000
            ),
            _ => eprintln!("[{label}] frames flowed continuously"),
        }
        let final_pts = last_pts.map(|pts| pts.as_micros() / 1000);
        eprintln!("[{label}] last delivered frame pts = {:?}ms", final_pts);
    }

    pub fn run(source: String) -> Result<()> {
        let (frame_tx, frame_rx) = unbounded();
        let mut runtime = EngineBuilder::new()
            .with_ffmpeg_cpal_audio_output(
                media_playback_engine::audio::CpalAudioOutputConfig::default(),
            )
            .with_renderer(Box::new(ProbeRenderer {
                frame_tx: frame_tx.clone(),
            }))
            .with_runtime_config(RuntimeConfig::default())
            .build()?;

        runtime.load(MediaSource::new(source.clone()))?;
        runtime.play()?;

        // Let playback establish itself (audio clock active, frames flowing).
        watch_frames(&runtime, &frame_rx, "warmup", Duration::from_secs(3));

        // Left arrow: -5s from the live clock position, exactly like
        // `player.rs` does.
        let before = runtime.position();
        let left_target = before
            .saturating_add_micros(-5_000_000)
            .max(MediaTime::ZERO);
        eprintln!(
            "=== LEFT: seek {:+}ms from {}ms -> {}ms ===",
            -5_000_000 / 1000,
            before.as_micros() / 1000,
            left_target.as_micros() / 1000
        );
        runtime.seek(left_target, true)?;
        eprintln!("=== LEFT seek returned ===");
        watch_frames(&runtime, &frame_rx, "after-left", Duration::from_secs(6));

        // Rapid left-arrow scrubbing: five presses back to back, folded by
        // the windowed player's seek worker into one chain of seeks.
        let duration = runtime
            .media_info()
            .and_then(|info| info.duration())
            .unwrap_or(MediaTime::from_micros(60_000_000));
        for _ in 0..5 {
            let before = runtime.position();
            let target = before
                .saturating_add_micros(-5_000_000)
                .max(MediaTime::ZERO)
                .min(duration);
            if target.as_micros() <= 0 {
                break;
            }
            runtime.seek(target, true)?;
        }
        eprintln!("=== LEFT BURST returned ===");
        watch_frames(
            &runtime,
            &frame_rx,
            "after-left-burst",
            Duration::from_secs(6),
        );

        // Right arrow: +10s.
        let before = runtime.position();
        let right_target = before.saturating_add_micros(10_000_000).min(duration);
        eprintln!(
            "=== RIGHT: seek {:+}ms from {}ms -> {}ms ===",
            10_000_000 / 1000,
            before.as_micros() / 1000,
            right_target.as_micros() / 1000
        );
        runtime.seek(right_target, true)?;
        eprintln!("=== RIGHT seek returned ===");
        watch_frames(&runtime, &frame_rx, "after-right", Duration::from_secs(6));

        let _ = frame_tx;
        runtime.shutdown()
    }
}

#[cfg(all(feature = "ffmpeg", feature = "audio"))]
fn main() -> media_playback_engine::Result<()> {
    let mut args = std::env::args();
    let _bin = args.next();
    let Some(source) = args.next() else {
        eprintln!("usage: backward_seek_repro <media-path>");
        std::process::exit(2);
    };
    repro::run(source)
}

#[cfg(not(all(feature = "ffmpeg", feature = "audio")))]
fn main() {
    eprintln!("build with --features \"ffmpeg audio\" to enable the repro");
}
