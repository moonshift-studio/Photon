# Audio Output

Audio decoding produces interleaved f32 frames; an `AudioFrameSink` consumes
them. The default sink is CPAL (feature `audio`). Source:
`src/audio/`, `src/clock/audio.rs`.

## `AudioFrameSink`

```rust
pub trait AudioFrameSink: Send {
    fn push_audio_frame(&mut self, frame: DecodedAudioFrame) -> Result<()>;
    fn set_volume(&mut self, _volume: f32) {}
    fn set_muted(&mut self, _muted: bool) {}
    fn flush(&mut self) -> Result<()> { Ok(()) }
}
```

The runtime runs `run_audio_sink_loop`, which drains frames on one thread and
applies control messages (`Flush`, `FlushAndSync`, `SetVolume`, `SetMuted`,
`Shutdown`).

Built-in sinks:

- `NullAudioSink` — discards frames (silent playback).
- `CpalAudioOutputSink` — real device output.
- `ClockAudioSink` — pushes to an `AudioClockIngress` (used by the bridge).

## CPAL configuration

```rust
pub struct CpalAudioOutputConfig {
    pub queue_capacity: usize,   // 256 chunks
    pub command_capacity: usize, // 64 commands
}
```

`Default` values are shown; both must be nonzero.

## `CpalAudioOutputSink`

```rust
impl CpalAudioOutputSink {
    pub fn new_default_output(
        clock: Arc<MasterClock>,
        config: CpalAudioOutputConfig,
    ) -> Result<Self>;

    pub fn new_on_device(
        device_name: Option<&str>,
        clock: Arc<MasterClock>,
        config: CpalAudioOutputConfig,
    ) -> Result<Self>;

    pub fn set_volume(&mut self, volume: f32); // clamped to [0, 1]
    pub fn set_muted(&mut self, muted: bool);
}
```

- `device_name` is matched case-insensitively; `None` selects the system
  default.
- Only **F32** output sample formats are supported. Other devices return
  `EngineError::Backend` with a clear message.
- The sink spawns a `cpal-audio-output-worker` thread that owns the stream and
  the audio clock bridge.
- `Drop` sends a shutdown command and joins the worker.

### Volume and mute

Gain and mute are applied in the CPAL callback after the clock has been updated,
so changing volume never disturbs A/V sync. `set_volume` clamps to `[0, 1]`;
`set_muted` zeroes the buffer without changing the stored gain.

## Device enumeration

```rust
pub struct AudioDeviceInfo {
    pub name: String,
    pub is_default: bool,
}

pub fn list_output_devices() -> Result<Vec<AudioDeviceInfo>>;
pub fn output_stream_config_for_device(device_name: Option<&str>) -> Result<(u32, u16)>;
pub fn default_output_stream_config() -> Result<(u32, u16)>;
```

Use these for a device picker or to pre-configure audio resampling before
building the runtime:

```rust
for device in media_playback_engine::audio::list_output_devices()? {
    println!("{}{}", device.name, if device.is_default { " (default)" } else { "" });
}
```

`output_stream_config_for_device` returns `(sample_rate, channels)`. The CPAL
pipeline automatically resamples decoded audio to this configuration.

## Choosing a device with `EngineBuilder`

```rust
let runtime = EngineBuilder::new()
    .with_ffmpeg_cpal_audio_output_on_device(
        "Speakers (Realtek(R) Audio)",
        CpalAudioOutputConfig::default(),
    )
    .build()?;
```

## Silent playback

- Build with `PipelineBackends::ffmpeg_with_null_renderer()` (null audio sink),
  or
- Set `MEDIA_PLAYBACK_NULL_AUDIO=1` in the windowed player, or
- Use `NullAudioSink` in a custom `PipelineBackends`.

In silent mode, the master clock falls back to wall-clock pacing.

## Custom sink

Implement `AudioFrameSink` and supply it via `PipelineBackends`. For example, to
route PCM into another library:

```rust
struct MySink { /* ... */ }

impl AudioFrameSink for MySink {
    fn push_audio_frame(&mut self, frame: DecodedAudioFrame) -> Result<()> {
        // frame.samples is interleaved f32, frame.sample_rate/channels describe it
        Ok(())
    }

    fn flush(&mut self) -> Result<()> { /* drop buffered audio */ Ok(()) }
}
```

The audio decoder can be configured with `target_sample_rate` and
`target_channels` so your sink receives a fixed format. Use
`FfmpegAudioDecoderConfig` directly when constructing custom backends.

## Errors

| Error | Cause |
| --- | --- |
| `EngineError::Backend { component: "cpal-audio-output", .. }` | Device enumeration/resolve/config/stream failure |
| `EngineError::InvalidAudioConfig { .. }` | Zero queue/command capacity, zero channels/rate |
| `EngineError::InvalidAudioChunk { .. }` | Mismatched rate/channels or malformed sample buffer |
| `EngineError::QueueFull { queue: "audio chunk queue" }` | Sink backpressure |

See [errors.md](errors.md) and [clock.md](clock.md).
