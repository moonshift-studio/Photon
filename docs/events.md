# Events and Metadata

The runtime publishes asynchronous `PlaybackEvent`s. Subscribe with
`EngineRuntime::subscribe()`, which returns a `crossbeam_channel::Receiver`.

Source: `src/events.rs`.

## Subscribing

```rust
let events = runtime.subscribe();

while let Ok(event) = events.recv() {
    match event {
        PlaybackEvent::Ended => break,
        PlaybackEvent::LoadFailed { source, message } => {
            eprintln!("load failed: {source}: {message}");
        }
        other => println!("{other:?}"),
    }
}
```

> **Important**: `subscribe()` returns a clone of one shared receiver. The
> channel is multi-consumer, but **each event is delivered to exactly one
> subscriber**. Cloning the receiver splits events between threads; it does not
> broadcast to all of them.
>
> If multiple threads must observe every event, add your own fan-out (for
> example, one dispatcher thread that forwards to multiple channels).

Events are delivered on an **unbounded** channel so a slow consumer never
blocks a worker.

## `PlaybackEvent` variants

| Variant | Fields | When |
| --- | --- | --- |
| `StateChanged` | `from`, `to` | Every successful state transition |
| `SourceInfo` | `MediaInfo` | After a successful load/probe |
| `Ended` | — | Demuxer reaches EOF |
| `Seeked` | `target: MediaTime` | Seek pipeline flushed and applied |
| `VariantSwitched` | `from: Option<usize>`, `to: usize` | An adaptive (HLS) quality switch was requested; indices into `MediaInfo::variants` |
| `TracksSwitched` | `from: StreamSelection`, `to: StreamSelection` | A runtime track switch (`EngineRuntime::switch_streams`) was applied; carries the full per-kind selection before and after |
| `LoadFailed` | `source`, `message` | Source could not be opened or seek failed |
| `WorkerError` | `worker`, `message` | A pipeline worker failed mid-playback |
| `SubtitleCue` | `SubtitleCue` | A subtitle cue became displayable (scheduled against the playback clock) |
| `SubtitleCleared` | — | The displayable cue set became empty (cue window ended, or a seek left every cue) |
| `Buffering` | `buffering: bool` | Frame production stalled/recovered |

## Metadata types

```rust
pub struct MediaInfo {
    pub source_uri: String,
    pub duration_micros: Option<i64>,
    pub start_time_micros: Option<i64>,
    pub video: Option<VideoStreamInfo>,
    pub audio: Option<AudioStreamInfo>,
    pub streams: Vec<StreamInfo>,
}

pub struct VideoStreamInfo {
    pub stream_index: usize,
    pub codec: Option<String>,
    pub width: u32,
    pub height: u32,
    pub frame_rate: Option<f64>,
}

pub struct AudioStreamInfo {
    pub stream_index: usize,
    pub codec: Option<String>,
    pub sample_rate: u32,
    pub channels: u16,
}

pub struct StreamInfo {
    pub stream_index: usize,
    pub kind: StreamKind, // Video | Audio | Subtitle
    pub codec: Option<String>,
    pub language: Option<String>, // container language tag
    pub title: Option<String>,    // container stream title
}
```

`MediaInfo::duration()` returns `Option<MediaTime>`, as does
`MediaInfo::start_time()`.

Notes:

- `video`/`audio` describe the **selected** primary streams; `streams` lists
  every selectable video/audio/subtitle stream (use it to build track menus).
- `duration_micros` is `None` when the demuxer reports an unknown/zero duration.
- `start_time_micros` is `Some` only when the container starts at a positive
  timestamp (MPEG-TS, edit lists); seeks are clamped to it so the engine never
  waits for frames before the actual start of content.
- `codec` is the FFmpeg codec name (for example `h264`, `aac`).
- `frame_rate` prefers average frame rate, falling back to stream rate.
- `media_info()` returns the same value cached by the runtime.

### Track selection

Pass chosen stream indices back to the demuxer at load time:

```rust
use media_playback_engine::demuxer::{MediaSource, StreamSelection};

let source = MediaSource::new("movie.mkv")
    .with_stream_selection(StreamSelection {
        video: None,             // default: first video stream
        audio: Some(2),          // container stream index
        subtitle: Some(3),
    });
runtime.load(source)?;
```

A requested index that does not name a stream of the matching kind falls back
to the demuxer default (first stream of that kind). Selection applies when
the source loads; mid-playback switching is available through
`EngineRuntime::switch_streams`.

## Subtitles

```rust
pub struct SubtitleCue {
    pub start_micros: i64,
    pub end_micros: i64,
    pub text: String,
    pub bitmap: Option<SubtitleBitmap>,
}

pub struct SubtitleBitmap {
    pub rgba: Arc<[u8]>, // packed RGBA8, row-major
    pub width: u32,
    pub height: u32,
    pub x: u32, // placement inside the video frame
    pub y: u32,
}
```

- `start()` / `end()` return `MediaTime`.
- Text subtitles (SRT, WebVTT, etc.) yield plain text.
- ASS/SSA cues yield dialogue text with inline formatting tags stripped:
  `{\...}` override blocks, prefix fields (`Layer, Start, End, Style, ...`),
  and escapes are removed; `\N`/`\n` become line breaks and `\h` a space.
  Styling is not applied — see [limitations](limitations.md#subtitles).
- Bitmap subtitles (PGS, DVB, DVD) decode into `cue.bitmap` (RGBA image plus
  frame placement); `text` is empty for those cues. Compositing the image is
  the consumer's job — the engine does not draw into video frames.
- Malformed cues are tolerated and logged to stderr; decoding continues.

The runtime **schedules** cues: a subtitle-scheduler worker buffers decoded
cues and emits them when their display window covers the playback position —
`SubtitleCue` while displayable, `SubtitleCleared` when the last displayable
cue ends (or a seek lands outside every cue). Seeks re-derive the displayable
set, so a cue straddling the seek target is re-shown. The latest displayable
cue is also readable without events:

```rust
if let Some(cue) = runtime.active_subtitle() {
    // Render cue.text or composite cue.bitmap now.
}
```

Retention: decoded cues are kept for the loaded source so backward seeks can
re-display them, evicted oldest-first past
`RuntimeConfig::subtitle_retention_bytes` (default 8 MiB).

## Buffering

The engine runs a stall watchdog while `Playing` before EOF:

- If no frame is produced for `RuntimeConfig::buffering_stall_threshold`
  (default 300 ms), it emits `Buffering { buffering: true }`.
- The first subsequent queued or dropped frame emits
  `Buffering { buffering: false }`.

Waiting for a frame's presentation time is not a stall: when the engine
already holds the next decoded frame (`EngineTick::Pacing`), it keeps the
watchdog fed even if the source has long variable-frame-rate gaps. Only a
genuinely empty decoded-video queue (`EngineTick::Wait`) counts toward the
threshold.

This is useful for spinners on slow/remote sources. It is suppressed after
`Ended`.

## Robust patterns

```rust
match event {
    PlaybackEvent::SourceInfo(info) => update_ui_metadata(&info),
    PlaybackEvent::StateChanged { to, .. } => update_ui_state(to),
    PlaybackEvent::SubtitleCue(cue) => show_subtitle(cue),
    PlaybackEvent::SubtitleCleared => clear_subtitle(),
    PlaybackEvent::Buffering { buffering } => set_spinner(buffering),
    PlaybackEvent::WorkerError { worker, message } => {
        log::error!("worker {worker} failed: {message}");
    }
    PlaybackEvent::LoadFailed { source, message } => {
        show_error(&format!("{source}: {message}"));
    }
    PlaybackEvent::Ended => on_end_of_stream(),
    PlaybackEvent::Seeked { target } => on_seeked(target),
}
```

The runtime survives `LoadFailed` and `WorkerError` in most cases; check
`playback_state()` and `media_info()` and decide whether to reload.

## Draining after `Ended`

The demuxer can reach end-of-stream before the last cue's display window
ends (especially on text-only sources, where all packets are read quickly).
Keep observing events for a short grace period after `Ended` so the scheduled
cues still surface, then drain with `try_recv()` before exiting (see
`examples/events_cli.rs`).
