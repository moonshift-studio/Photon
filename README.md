# Media Playback Engine (Rust + Vulkan)

[![CI](https://github.com/moonshift-studio/Photon/actions/workflows/ci.yml/badge.svg)](https://github.com/moonshift-studio/Photon/actions/workflows/ci.yml)

Modular playback engine scaffold focused on explicit ownership, bounded channels, and feature-gated backends.

## Using as a dependency

The crate is a library first: the windowed player, terminal CLI, and `--doctor` binary are conveniences on top.

```toml
[dependencies]
media_playback_engine = { version = "0.1", features = ["ffmpeg", "audio", "vulkan"] }
```

Minimal headless playback with events, position, and volume:

```rust
use media_playback_engine::prelude::*;

let mut runtime = EngineBuilder::new()
    .with_ffmpeg_cpal_audio_output(CpalAudioOutputConfig::default())
    .build()?;

let events = runtime.subscribe();
runtime.load(MediaSource::new("video.mp4"))?;
println!("{:?} {}ms", runtime.playback_state(), runtime.position().as_micros() / 1000);
runtime.set_volume(0.8)?;
runtime.play()?;

// React to lifecycle events from any thread.
while let Ok(event) = events.recv() {
    match event {
        PlaybackEvent::SourceInfo(info) => println!("{info:?}"),
        PlaybackEvent::Ended => break,
        PlaybackEvent::LoadFailed { source, message } => eprintln!("load failed: {source}: {message}"),
        PlaybackEvent::WorkerError { worker, message } => eprintln!("worker '{worker}': {message}"),
        _ => {}
    }
}

runtime.shutdown()?;
```

Building a custom player window:

- Implement `VideoRenderer` (or use `LatestFrameRenderer` + `LatestFrameSlot`) to receive frames.
- Present them with `VulkanPresentRenderer` against your own winit/Win32 window; pick `ScalingMode::Bilinear` (default) or `Nearest` via `VulkanPresentConfig`.
- Or go offscreen: `RgbaConverter::new(RgbaConfig { width, height, .. })` + `converter.convert(&frame)` returns an RGBA slice ready for any texture uploader.
- Choose an audio output device: `media_playback_engine::audio::list_output_devices()` + `EngineBuilder::with_ffmpeg_cpal_audio_output_on_device(name, config)`.
- Consume text subtitles: `PlaybackEvent::SubtitleCue { start_micros, end_micros, text }`.
- React to slow/network sources: `PlaybackEvent::Buffering { buffering }` fires on frame-production stalls (`RuntimeConfig::buffering_stall_threshold`, default 300 ms) and recovers when frames flow again.
- See `examples/minimal_player.rs` and the `player` module for the reference wiring, and `examples/events_cli.rs` for the event/metadata surface.

Native requirements: FFmpeg libraries (headers/libs + `.pc` files) and `libclang.dll` — see the setup sections below. The runtime is thread-safe; `EngineRuntime` methods may be called from any thread.

## Roadmap

Remaining planned work, in rough priority order:

- **HDR rendering**: frames already carry `color_transfer` (`Hdr10`/`Hlg`) metadata; the built-in converter still renders through the SDR path, so HDR sources need tone mapping before they look right.
- **Hardware-accelerated decode** (NVDEC/D3D11VA): currently blocked — `ffmpeg-next` 9.x does not expose hwaccel contexts (`hw_device_ctx`, `get_format`); implementing it requires raw FFI against `AVCodecContext`.
- **Buffering progress**: `pipeline_stats()` exposes queue depths for custom UIs; a richer progress model (prebuffer targets, byte-rate estimation) remains future work.

## Docs note

docs.rs builds this crate with default features (no FFmpeg), so the FFmpeg-gated API (decoders, demuxer, `codec_parameters`) does not appear there. Generate full docs locally:

```powershell
. .\scripts\dev-env.ps1
cargo doc --features full-stack --open
```

## Current capabilities

- Engine runtime with explicit state transitions (`Idle`, `Loading`, `Playing`, `Paused`, `Seeking`) and an event channel (`StateChanged`, `Ended`, `Seeked`, `SourceInfo`, `LoadFailed`, `WorkerError`, `SubtitleCue`, `Buffering`)
- FFmpeg demux/decode with probed media metadata (duration, resolution, fps, codec, streams) and fast backward keyframe seeking
- **Single-open architecture**: the demuxer publishes per-stream codec parameters + time bases to a shared slot; decoders build contexts from it instead of reopening the source — one open per load, network-friendly
- Worker panic isolation: panicking workers surface as live `WorkerError` events and are recorded at shutdown
- 10-bit sources (yuv420p10le, P010) decode via automatic 8-bit YUV420P down-conversion; HDR transfer characteristics (`Hdr10`/`Hlg`) are surfaced on frames as `color_transfer` metadata
- Audio: CPAL output resampled to the device rate/channels, device enumeration + selection by name, volume/mute control, pause/seek flushing
- Subtitles: text/ASS cues decoded and delivered as `SubtitleCue` events (bitmap cues are skipped)
- Video colors: BT.601/BT.709/BT.2020 matrices with limited/full luma range, pixel-aspect-ratio-aware letterboxing
- **Offscreen output**: feature-independent `RgbaConverter` renders frames into RGBA buffers (bilinear/nearest, letterboxed) for embedding into wgpu/egui/SDL — no Vulkan required
- Windowed winit playback loop with a real Vulkan swapchain present path (shares the converter, ~60 fps at 1080p60)
- Vulkan upload planning/scaffold retained for a future GPU-side YUV path

## Feature flags

- `ffmpeg`: FFmpeg demux/decode backends
- `audio`: CPAL + ringbuf audio output path
- `vulkan`: Vulkan windowed present path + renderer scaffolding
- `full-stack`: `ffmpeg + audio + vulkan`

## Quick checks

```powershell
cargo check
cargo test --lib
cargo test --lib --features audio
cargo test --lib --features vulkan
cargo test --lib --features "audio vulkan"
```

The CI windows job runs `scripts/ci-windows.sh` — the same steps can be run locally (requires `VCPKG_ROOT`):

```powershell
& 'C:\Program Files\Git\bin\bash.exe' -lc "VCPKG_ROOT='C:\Users\Alpha\vcpkg' ./scripts/ci-windows.sh"
```

## Environment setup script

For a new PowerShell session, dot-source the helper script to detect vcpkg/LLVM and set the required variables for that shell only:

```powershell
. .\scripts\dev-env.ps1
cargo run --release --features "ffmpeg audio vulkan" -- "C:\media\sample.mp4"
```

## FFmpeg environment doctor

Run the binary doctor mode to inspect FFmpeg prerequisites:

```powershell
cargo run -- --doctor
```

It checks:
- `VCPKG_ROOT`
- `pkg-config` availability
- `libavutil.pc` discoverability from `PKG_CONFIG_PATH` or common vcpkg install paths
- `libclang.dll` availability (required by `ffmpeg-sys-next` bindgen)

## Windowed playback

With the `vulkan` feature the binary opens a window and presents decoded frames through a Vulkan swapchain:

```powershell
cargo run --release --features "ffmpeg audio vulkan" -- <media-path-or-uri>
```

Controls:
- `Space`: play/pause
- `Left` / `Right`: seek -/+ 5 seconds
- `Q` or `Esc`: quit

Performance notes:
- The present path converts YUV420p/NV12 to RGBA on the CPU using row-parallel threads (scales across cores), cached scaling tables, and direct plane indexing; 1080p60 sustains the ~60 fps vsync cap in `--release`, and debug builds are also real-time.
- Audio clock pacing uses the CPAL sink; set `MEDIA_PLAYBACK_NULL_AUDIO=1` to force silent playback on the wall clock (useful for diagnosing audio device issues).
- Longer term, the GPU-side YUV path (shaders + sampler conversion) will remove the CPU conversion entirely.

## Terminal CLI

Force the terminal-only command loop with `--cli`:

```powershell
cargo run --release --features "ffmpeg audio vulkan" -- --cli <media-path-or-uri>
```

Or build without the `vulkan` feature:

```powershell
cargo run --features "ffmpeg audio" -- <media-path-or-uri>
```

Interactive commands:
- `play`
- `pause`
- `seek <millis>`
- `stop`
- `load <path-or-uri>`
- `quit`

## End-to-end FFmpeg test

The integration test uses a real media file supplied through an environment variable:

```powershell
$env:MEDIA_PLAYBACK_TEST_MEDIA="C:\media\sample.mp4"
cargo test --features ffmpeg --test playback_integration
```

The test is skipped when `MEDIA_PLAYBACK_TEST_MEDIA` is not set. A second diagnostic test in the same file prints the source duration and per-stream frame rates, which is handy when validating playback pacing against a known-good file.

## Windows FFmpeg setup (recommended)

1. Install vcpkg
2. `vcpkg install ffmpeg:x64-windows`
3. Set `VCPKG_ROOT` to the vcpkg folder
4. `vcpkg integrate install`
5. Install LLVM (prebuilt):

```powershell
winget install -e --id LLVM.LLVM
```

6. Set `LIBCLANG_PATH` to your LLVM bin folder (for example `C:\Program Files\LLVM\bin`)
7. Reopen terminal and run:

```powershell
$env:VCPKG_ROOT="C:\Users\Alpha\vcpkg"
$env:PKG_CONFIG_PATH="C:\Users\Alpha\vcpkg\installed\x64-windows\lib\pkgconfig;C:\Users\Alpha\vcpkg\installed\x64-windows\debug\lib\pkgconfig"
$env:LIBCLANG_PATH="C:\Program Files\LLVM\bin"
cargo check --features "ffmpeg audio"
```

Manual FFmpeg installation is also valid as long as headers/libs are installed, `libavutil.pc` is discoverable via `PKG_CONFIG_PATH`, and `libclang.dll` is available through `LIBCLANG_PATH`/`PATH`.
