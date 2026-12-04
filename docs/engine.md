# Engine Runtime

`EngineRuntime` is the control surface for a running pipeline. `EngineBuilder`
assembles it from backends and configuration.

Source: `src/engine/`, re-exported via `media_playback_engine::engine` and the
prelude.

## Building a runtime

```rust
use media_playback_engine::prelude::*;

let mut runtime = EngineBuilder::new()
    .with_ffmpeg_cpal_audio_output(CpalAudioOutputConfig::default())
    .build()?;
```

### `EngineBuilder` methods

| Method | Features | Description |
| --- | --- | --- |
| `new()` | — | Empty builder with default clock/config |
| `with_start_pts(MediaTime)` | — | Initial clock position |
| `with_clock_config(ClockConfig)` | — | Early/late frame thresholds |
| `with_runtime_config(RuntimeConfig)` | — | Channel capacities and idle waits |
| `with_backends(PipelineBackends)` | — | Supply fully custom workers |
| `with_renderer(Box<dyn VideoRenderer>)` | — | Override the backend's renderer |
| `with_ffmpeg_backends()` | `ffmpeg` | FFmpeg demux/decode, null audio + null renderer |
| `with_ffmpeg_cpal_audio_output(config)` | `ffmpeg` + `audio` | FFmpeg backends + default CPAL device |
| `with_ffmpeg_cpal_audio_output_on_device(name, config)` | `ffmpeg` + `audio` | Same, named device (case-insensitive) |
| `build()` | — | Spawns all workers and returns `EngineRuntime` |

Precedence in `build()`:

1. If a CPAL audio config was set, the builder constructs FFmpeg + CPAL
   backends (ignoring `with_backends`).
2. Otherwise it uses the supplied `backends`, or all-noop backends.
3. `with_renderer` always replaces the chosen backend's renderer.

### Custom backends

`PipelineBackends` has six boxed workers:

```rust
pub struct PipelineBackends {
    pub demuxer: Box<dyn DemuxerWorker>,
    pub video_decoder: Box<dyn VideoDecoderWorker>,
    pub audio_decoder: Box<dyn AudioDecoderWorker>,
    pub subtitle_decoder: Box<dyn SubtitleDecoderWorker>,
    pub audio_sink: Box<dyn AudioFrameSink>,
    pub renderer: Box<dyn VideoRenderer>,
}
```

Constructors: `noop()`, `ffmpeg_with_null_renderer()`,
`ffmpeg_with_cpal_audio_output(clock, config)`,
`ffmpeg_with_cpal_audio_output_on_device(...)`.

## Runtime configuration

```rust
pub struct RuntimeConfig {
    pub command_capacity: usize,          // 32
    pub decoded_video_capacity: usize,    // 32
    pub decoded_audio_capacity: usize,    // 64
    pub renderer_frame_capacity: usize,   // 8
    pub demux_packet_capacity: usize,     // 64
    pub control_capacity: usize,          // 16
    pub engine_tick_wait: Duration,       // 4 ms
    pub renderer_idle_wait: Duration,     // 8 ms
    pub audio_sink_idle_wait: Duration,   // 4 ms
    pub buffering_stall_threshold: Duration, // 300 ms
    pub adaptive_bitrate: AdaptiveBitrateConfig, // disabled
    pub subtitle_retention_bytes: usize,  // 8 MiB
}
```

`AdaptiveBitrateConfig` enables an automatic bitrate supervisor for adaptive
(HLS) sources: it samples `source_throughput_bytes_per_sec()` and switches
variants when measured throughput starves the active one or sustains enough
headroom for a higher one. Every switch reuses `switch_variant` (reload +
position-preserving seek) and emits `VariantSwitched`. See
[demuxer.md](demuxer.md) for the full policy.

Use it to tune latency/throughput or speed up tests:

```rust
let runtime = EngineBuilder::new()
    .with_runtime_config(RuntimeConfig {
        engine_tick_wait: Duration::from_millis(2),
        ..RuntimeConfig::default()
    })
    .build()?;
```

## Commands

All methods are thread-safe and return immediately (commands are queued).

| Method | Transition | Notes |
| --- | --- | --- |
| `load(MediaSource)` | → `Loading` | Clears/flushes downstream; open errors arrive as `LoadFailed` |
| `play()` | → `Playing` | Starts demux + resumes clock |
| `pause()` | → `Paused` | Pauses clock and flushes audible tail |
| `seek(MediaTime)` | → `Seeking` | Backward keyframe seek; flushes all stages; emits `Seeked` |
| `switch_variant(usize)` | → `Loading`/`Seeking` | Adaptive quality switch (HLS): reloads the master with the variant's video stream and seeks back to the position; emits `VariantSwitched` |
| `switch_streams(StreamSelection)` | → `Loading`/`Seeking` | Runtime track switch (audio/subtitle/video): reloads with the merged selection and seeks back to the position; emits `TracksSwitched`. Kinds left at `None` keep their selection; requested indices are validated against `MediaInfo::streams` |
| `stop()` | → `Idle` | Rewinds to zero and flushes |
| `shutdown()` | — | Idempotent; joins all workers. Also runs on `Drop` |

Important: `load` on an already-loaded source is allowed (returns to `Loading`).
From `Idle`, only `load`/`stop` (and `shutdown`) are legal — you must `load`
before `play`/`pause`/`seek`.

## Queries

| Method | Returns |
| --- | --- |
| `playback_state()` | Mirrored `PlaybackState` |
| `position()` | Current media position (`MediaTime`) from the clock |
| `active_subtitle()` | Cue displayable at the current position, if any (mirrored by the subtitle scheduler) |
| `media_info()` | Latest probed `MediaInfo`, if any |
| `stream_selection()` | `StreamSelection` of the loaded source, if any |
| `pipeline_stats()` | Queue depths plus source-byte progress (`PipelineStats`) |
| `source_bytes_read()` | Total demuxed payload bytes since spawn |
| `source_throughput_bytes_per_sec()` | Rolling demuxed-bytes rate, when estimated |
| `clock()` | `&Arc<MasterClock>` |
| `subscribe()` | Clone of the shared event receiver |

### `PipelineStats`

```rust
pub struct PipelineStats {
    pub demux_packets_queued: usize,
    pub video_packets_queued: usize,
    pub audio_packets_queued: usize,
    pub subtitle_packets_queued: usize,
    pub decoded_video_queued: usize,
    pub decoded_audio_queued: usize,
    pub render_frames_queued: usize,
    pub source_bytes_read: u64,
    pub source_bytes_per_second: Option<f64>,
}
```

Sustained zero demux depth while playing usually means the source is the
bottleneck; full decoder queues mean decode is the bottleneck.

`source_bytes_read` counts demuxed payload bytes (all sources since spawn) and
`source_bytes_per_second` is an exponential moving average over the demux
dispatcher's observations; it is `None` until the first estimation window
(~50 ms of traffic) has filled. Together with queue depths they drive
buffering/progress UIs: `Buffering` events tell you *whether* playback
stalled, these numbers tell you *how far along* the prebuffer is.

## Audio controls

| Method | Effect |
| --- | --- |
| `set_volume(f32)` | Gain clamped to `[0, 1]`; applied in the sink |
| `set_muted(bool)` | Mutes without changing stored gain |
| `set_playback_rate(f32)` | Wall-clock rate; when CPAL audio drives the clock, only silent playback is affected |

Invalid rate (non-finite or `≤ 0`) returns `EngineError::InvalidPlaybackRate`.

## State machine

`PlaybackState`: `Idle`, `Loading`, `Playing`, `Paused`, `Seeking`.

Valid transitions (`src/engine/state.rs`):

| From | Command | To |
| --- | --- | --- |
| any | `Load` | `Loading` |
| `Idle` | `Stop` | `Idle` |
| `Loading` | `Play` / `Stop` | `Playing` / `Idle` |
| `Playing` | `Play` / `Pause` / `Seek` / `Stop` | `Playing` / `Paused` / `Seeking` / `Idle` |
| `Paused` | `Pause` / `Play` / `Seek` / `Stop` | `Paused` / `Playing` / `Seeking` / `Idle` |
| `Seeking` | `Seek` / `Play` / `Pause` / `Stop` | `Seeking` / `Playing` / `Paused` / `Idle` |

Anything else returns `EngineError::InvalidStateTransition`. `Shutdown` keeps the
current state and stops workers.

## Minimal lifecycle

```rust
use media_playback_engine::prelude::*;

let mut runtime = EngineBuilder::new()
    .with_ffmpeg_cpal_audio_output(CpalAudioOutputConfig::default())
    .build()?;

let events = runtime.subscribe();
runtime.load(MediaSource::new("video.mp4"))?;
runtime.play()?;

for event in events.try_iter() {
    eprintln!("{event:?}");
}

runtime.pause()?;
runtime.seek(MediaTime::from_millis(5_000))?;
runtime.play()?;
runtime.shutdown()?;
```

See [events.md](events.md) for the full event surface.
