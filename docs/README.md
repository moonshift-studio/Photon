# Media Playback Engine — Documentation

`media_playback_engine` is a library-first media playback engine for Rust. It
demuxes and decodes media with FFmpeg, outputs audio through CPAL, and can
present frames through a Vulkan swapchain, an offscreen RGBA converter, or your
own `VideoRenderer`.

This folder documents every feature of the crate.

## Start here

| Document | What it covers |
| --- | --- |
| [getting-started.md](getting-started.md) | Prerequisites, environment setup, building, running, `--doctor` |
| [features.md](features.md) | Cargo feature flags and the feature matrix |
| [architecture.md](architecture.md) | Pipeline, worker threads, channels, single-open design |

## Using the engine

| Document | What it covers |
| --- | --- |
| [cli.md](cli.md) | Windowed player and terminal CLI usage |
| [engine.md](engine.md) | `EngineBuilder`, `EngineRuntime`, `PlaybackState`, `RuntimeConfig` |
| [events.md](events.md) | `PlaybackEvent`, metadata, subtitles, buffering |
| [examples.md](examples.md) | Walkthrough of the bundled examples |

## Pipeline stages

| Document | What it covers |
| --- | --- |
| [demuxer.md](demuxer.md) | `DemuxerWorker`, `FfmpegDemuxer`, seeking, metadata probing |
| [decoder.md](decoder.md) | Video, audio, and subtitle decoders |
| [audio.md](audio.md) | CPAL output, device selection, volume/mute, null audio |
| [clock.md](clock.md) | `MasterClock`, A/V sync, frame pacing, playback rate |
| [renderer.md](renderer.md) | `VideoRenderer`, latest-frame proxy, RGBA conversion, Vulkan present |

## Reference

| Document | What it covers |
| --- | --- |
| [core-types.md](core-types.md) | `MediaTime`, `Base`, colors, stream kinds |
| [codec-parameters.md](codec-parameters.md) | Shared stream parameters and the single-open path |
| [errors.md](errors.md) | `EngineError` variants and handling patterns |
| [formats.md](formats.md) | Supported containers/codecs and format limitations |

## Operations

| Document | What it covers |
| --- | --- |
| [testing.md](testing.md) | Unit tests, integration tests, CI script |
| [troubleshooting.md](troubleshooting.md) | DLLs, Vulkan, audio device, libclang, build issues |
| [limitations.md](limitations.md) | Current gaps, roadmap, production-readiness notes |

## Quick example

```rust
use media_playback_engine::prelude::*;

let mut runtime = EngineBuilder::new()
    .with_ffmpeg_cpal_audio_output(CpalAudioOutputConfig::default())
    .build()?;

let events = runtime.subscribe();
runtime.load(MediaSource::new("video.mp4"))?;
runtime.play()?;

while let Ok(event) = events.recv() {
    if let PlaybackEvent::Ended = event {
        break;
    }
}

runtime.shutdown()?;
```

Build with the features you need:

```powershell
cargo run --release --features "ffmpeg audio vulkan" -- "video.mp4"
```
