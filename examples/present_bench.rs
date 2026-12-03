//! Offscreen benchmark: measures CPU RGBA conversion cost per frame (the
//! windowed Vulkan presenter converts on the GPU and does not use this path).

#[cfg(all(feature = "ffmpeg", feature = "audio"))]
fn main() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    use media_playback_engine::{
        audio::CpalAudioOutputConfig,
        demuxer::MediaSource,
        engine::{EngineBuilder, PipelineBackends},
        events::PlaybackEvent,
        renderer::{
            ChannelOrder, RenderFrame, RgbaConfig, RgbaConverter, ScalingMode, ToneMappingMode,
            VideoRenderer,
        },
    };

    struct BenchRenderer {
        converter: RgbaConverter,
        frames: u64,
        total: Duration,
        worst: Duration,
        report: Instant,
        report_frames: u64,
        report_total: Duration,
    }

    impl VideoRenderer for BenchRenderer {
        fn upload_frame(&mut self, frame: RenderFrame) -> media_playback_engine::error::Result<()> {
            let start = Instant::now();
            let _ = self.converter.convert(&frame)?;
            let elapsed = start.elapsed();
            self.frames += 1;
            self.report_frames += 1;
            self.total += elapsed;
            self.report_total += elapsed;
            if elapsed > self.worst {
                self.worst = elapsed;
            }
            if self.report.elapsed() >= Duration::from_secs(2) {
                println!(
                    "[bench] {:.1} fps, convert avg {:.2} ms, max {:.2} ms (overall avg {:.2} ms)",
                    self.report_frames as f64 / self.report.elapsed().as_secs_f64(),
                    self.report_total.as_secs_f64() * 1000.0 / self.report_frames as f64,
                    self.worst.as_secs_f64() * 1000.0,
                    self.total.as_secs_f64() * 1000.0 / self.frames as f64,
                );
                self.report = Instant::now();
                self.report_frames = 0;
                self.report_total = Duration::ZERO;
                self.worst = Duration::ZERO;
            }
            Ok(())
        }

        fn draw(&mut self) -> media_playback_engine::error::Result<()> {
            Ok(())
        }
    }

    let mut args = std::env::args();
    let _ = args.next();
    let source = args
        .next()
        .expect("usage: present_bench <file> [w] [h] [nearest] [tone-mapping]");
    let width: u32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(1280);
    let height: u32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(720);
    let nearest = args.next().as_deref() == Some("nearest");
    let tone_mapping = match args.next().as_deref() {
        Some("clip") => ToneMappingMode::Clip,
        _ => ToneMappingMode::Bt2390,
    };

    let converter = RgbaConverter::new(RgbaConfig {
        width,
        height,
        clear_color: [0, 0, 0, 255],
        scaling: if nearest {
            ScalingMode::Nearest
        } else {
            ScalingMode::Bilinear
        },
        channel_order: ChannelOrder::Bgra,
        tone_mapping,
    })?;

    let renderer = BenchRenderer {
        converter,
        frames: 0,
        total: Duration::ZERO,
        worst: Duration::ZERO,
        report: Instant::now(),
        report_frames: 0,
        report_total: Duration::ZERO,
    };

    let mut runtime = match EngineBuilder::new()
        .with_renderer(Box::new(renderer))
        .with_ffmpeg_cpal_audio_output(CpalAudioOutputConfig::default())
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("audio unavailable ({err}); using null audio");
            EngineBuilder::new()
                .with_backends(PipelineBackends::ffmpeg_with_null_renderer())
                .with_renderer(Box::new(BenchRenderer {
                    converter: RgbaConverter::new(RgbaConfig {
                        width,
                        height,
                        clear_color: [0, 0, 0, 255],
                        scaling: if nearest {
                            ScalingMode::Nearest
                        } else {
                            ScalingMode::Bilinear
                        },
                        channel_order: ChannelOrder::Bgra,
                        tone_mapping,
                    })?,
                    frames: 0,
                    total: Duration::ZERO,
                    worst: Duration::ZERO,
                    report: Instant::now(),
                    report_frames: 0,
                    report_total: Duration::ZERO,
                }))
                .build()?
        }
    };

    let events = runtime.subscribe();
    runtime.load(MediaSource::new(source))?;
    runtime.play()?;

    let deadline = Instant::now() + Duration::from_secs(16);
    while Instant::now() < deadline {
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(PlaybackEvent::WorkerError { worker, message }) => {
                println!("[worker-error] {worker}: {message}");
            }
            Ok(PlaybackEvent::Buffering { buffering }) => {
                println!("[buffering] {buffering}");
            }
            Ok(PlaybackEvent::Ended) => {
                println!("[ended]");
                break;
            }
            _ => {}
        }
    }

    println!("[position] {}ms", runtime.position().as_micros() / 1000);
    println!("[stats] {:?}", runtime.pipeline_stats());
    runtime.shutdown()?;
    Ok(())
}

#[cfg(not(all(feature = "ffmpeg", feature = "audio")))]
fn main() {
    eprintln!("build with --features \"ffmpeg audio\"");
}
