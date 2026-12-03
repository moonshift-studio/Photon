# Feature Flags

The crate is split into feature-gated backends so it can be used with or
without native dependencies. All features are **off by default**.

## Flags

| Feature | Enables | Pulls in |
| --- | --- | --- |
| `ffmpeg` | FFmpeg demux/decode backends, stream parameters, subtitle decoding | `ffmpeg-next` |
| `audio` | CPAL audio output and audio clock bridge | `cpal`, `ringbuf` |
| `vulkan` | Vulkan windowed GPU presenter (WGSL shader) and renderer scaffolding | `ash`, `gpu-allocator`, `winit`, `raw-window-handle` |
| `full-stack` | Shorthand for `ffmpeg + audio + vulkan` | all of the above |

Defined in `Cargo.toml`:

```toml
[features]
default = []
ffmpeg = ["dep:ffmpeg-next"]
vulkan = ["dep:ash", "dep:gpu-allocator", "dep:winit", "dep:raw-window-handle"]
audio = ["dep:cpal", "dep:ringbuf"]
full-stack = ["ffmpeg", "vulkan", "audio"]
```

## What each feature gates

### `ffmpeg`

- `src/demuxer/ffmpeg_backend.rs` → `FfmpegDemuxer`
- `src/decoder/ffmpeg_backend.rs` → `FfmpegVideoDecoder`, `FfmpegAudioDecoder`, `FfmpegSubtitleDecoder`
- `src/codec_parameters.rs` (module only exists with this feature)
- `PipelineBackends::ffmpeg_with_null_renderer()`

Without `ffmpeg`, only the noop backends are available.

### `audio`

- `src/audio/cpal_output.rs` → `CpalAudioOutputSink`, device listing
- `src/clock/audio.rs` → audio clock bridge
- `ClockAudioSink`
- `EngineBuilder::with_ffmpeg_cpal_audio_output*` (also requires `ffmpeg`)

Without `audio`, the engine can still decode video; use a custom
`AudioFrameSink` or the `NullAudioSink`.

### `vulkan`

- `src/renderer/vulkan_present.rs` → `VulkanPresentRenderer` (GPU YUV sampling)
- `src/renderer/shaders/present.wgsl` → conversion/tone-mapping shader, built to
  SPIR-V by `build.rs`
- `src/renderer/vulkan_backend.rs` → separate renderer scaffolding types
- `src/player.rs` windowed loop (also requires `ffmpeg` and `audio`)

The offscreen `RgbaConverter` and `LatestFrameRenderer` are **feature
independent** — they work with no `vulkan` feature.

## Feature matrix examples

```powershell
# Probe metadata / decode only, no audio, no window
cargo test --lib --features ffmpeg

# Headless playback with audio
cargo run --release --features "ffmpeg audio" -- --cli "video.mp4"

# Offscreen frames to RGBA (no Vulkan, no audio)
cargo run --release --features ffmpeg --example offscreen_dump -- "video.mp4"

# Full windowed player
cargo run --release --features "ffmpeg audio vulkan" -- "video.mp4"

# Everything
cargo run --release --features full-stack -- "video.mp4"
```

## `prelude`

`media_playback_engine::prelude` re-exports the common types. Some items are
conditional:

- `CpalAudioOutputConfig`, `AudioFrameSink` → `audio`
- `VulkanPresentConfig`, `VulkanPresentRenderer` → `vulkan`

The rest (`EngineBuilder`, `EngineRuntime`, `MediaTime`, `MediaSource`,
`PlaybackEvent`, `LatestFrameRenderer`, `RgbaConverter`, …) are always present.

> **Build-time native requirements**: `ffmpeg` needs FFmpeg headers/libs, pkg-config
> metadata, and `libclang.dll` for bindgen. See
> [getting-started.md](getting-started.md).
