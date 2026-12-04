//! Headless demo of the library control surface: events, metadata, position,
//! volume, and seek — no window required.
//!
//! ```powershell
//! cargo run --release --features "ffmpeg audio" --example events_cli -- <media-file>
//! ```

#[cfg(all(feature = "ffmpeg", feature = "audio"))]
use media_playback_engine::{
    audio::CpalAudioOutputConfig, demuxer::MediaSource, engine::EngineBuilder,
    events::PlaybackEvent,
};

#[cfg(all(feature = "ffmpeg", feature = "audio"))]
fn main() -> anyhow::Result<()> {
    let mut args = std::env::args();
    let _binary = args.next();
    let Some(source) = args.next() else {
        eprintln!("usage: events_cli <media-path-or-uri>");
        std::process::exit(2);
    };

    let mut runtime = EngineBuilder::new()
        .with_ffmpeg_cpal_audio_output(CpalAudioOutputConfig::default())
        .build()?;

    let events = runtime.subscribe();

    runtime.load(MediaSource::new(source))?;
    if let Some(info) = runtime.media_info() {
        print_source_info(&info);
    }

    runtime.set_volume(0.8)?;
    runtime.play()?;

    // Observe events for at most 30 seconds, reporting position once per
    // second. After end-of-stream, keep watching for up to two seconds of
    // silence: subtitle cues are scheduled against the playback clock, so a
    // source with remaining cue windows can still surface displayable cues
    // (the demuxer reaches EOF long before the last cue ends on text-only
    // files).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut last_report = std::time::Instant::now();
    let mut ended_at: Option<std::time::Instant> = None;

    while std::time::Instant::now() < deadline {
        let grace_elapsed = ended_at
            .is_some_and(|ended| ended.elapsed() >= std::time::Duration::from_secs(2));
        if grace_elapsed {
            break;
        }

        let wait = std::time::Duration::from_millis(200);
        match events.recv_timeout(wait) {
            Ok(PlaybackEvent::SourceInfo(info)) => print_source_info(&info),
            Ok(PlaybackEvent::Ended) => {
                println!("[event] Ended");
                ended_at.get_or_insert_with(std::time::Instant::now);
            }
            Ok(PlaybackEvent::StateChanged { from, to }) => {
                println!("[event] StateChanged {:?} -> {:?}", from, to);
            }
            Ok(PlaybackEvent::Seeked { target }) => {
                println!("[event] Seeked to {}ms", target.as_micros() / 1000);
            }
            Ok(PlaybackEvent::VariantSwitched { from, to }) => {
                println!("[event] VariantSwitched {from:?} -> {to}");
            }
            Ok(PlaybackEvent::TracksSwitched { from, to }) => {
                println!("[event] TracksSwitched {from:?} -> {to:?}");
            }
            Ok(PlaybackEvent::LoadFailed { source, message }) => {
                println!("[event] LoadFailed '{source}': {message}");
            }
            Ok(PlaybackEvent::WorkerError { worker, message }) => {
                println!("[event] WorkerError '{worker}': {message}");
            }
            Ok(PlaybackEvent::SubtitleCue(cue)) => {
                println!("[subtitle] {}-{}ms: {}", cue.start_micros / 1000, cue.end_micros / 1000, describe_cue(&cue));
            }
            Ok(PlaybackEvent::SubtitleCleared) => {
                println!("[subtitle] cleared");
            }
            Ok(PlaybackEvent::Buffering { buffering }) => {
                println!(
                    "[event] Buffering {}",
                    if buffering { "started" } else { "recovered" }
                );
            }
            Err(_timeout) => {
                if last_report.elapsed() >= std::time::Duration::from_secs(1) {
                    last_report = std::time::Instant::now();
                    println!(
                        "[position] {}ms / {}ms",
                        runtime.position().as_micros() / 1000,
                        runtime
                            .media_info()
                            .and_then(|info| info.duration_micros)
                            .unwrap_or(0)
                            / 1000
                    );
                }
            }
        }
    }

    // Cue and end-of-stream events arrive on independent channels; drain any
    // stragglers before exiting.
    while let Ok(event) = events.try_recv() {
        if let PlaybackEvent::SubtitleCue(cue) = event {
            println!("[subtitle] {}-{}ms: {}", cue.start_micros / 1000, cue.end_micros / 1000, describe_cue(&cue));
        }
    }

    runtime.shutdown()?;
    Ok(())
}

/// One-line human-readable rendering of a cue for the event stream.
#[cfg(all(feature = "ffmpeg", feature = "audio"))]
fn describe_cue(cue: &media_playback_engine::events::SubtitleCue) -> String {
    if let Some(bitmap) = &cue.bitmap {
        format!(
            "[bitmap {}x{} @{}x{}]",
            bitmap.width, bitmap.height, bitmap.x, bitmap.y
        )
    } else {
        cue.text.replace('\n', " | ")
    }
}

#[cfg(all(feature = "ffmpeg", feature = "audio"))]
fn print_source_info(info: &media_playback_engine::events::MediaInfo) {
    println!(
        "[event] SourceInfo '{}' duration={:?}ms",
        info.source_uri,
        info.duration_micros.unwrap_or(0) / 1000
    );
    if let Some(video) = &info.video {
        println!(
            "  video: {}x{} @ {:.2}fps codec={} stream={}",
            video.width,
            video.height,
            video.frame_rate.unwrap_or(0.0),
            video.codec.as_deref().unwrap_or("?"),
            video.stream_index
        );
    }
    if let Some(audio) = &info.audio {
        println!(
            "  audio: {}Hz {}ch codec={} stream={}",
            audio.sample_rate,
            audio.channels,
            audio.codec.as_deref().unwrap_or("?"),
            audio.stream_index
        );
    }
}

#[cfg(not(all(feature = "ffmpeg", feature = "audio")))]
fn main() {
    eprintln!("build with --features \"ffmpeg audio\" to enable the events demo");
}
