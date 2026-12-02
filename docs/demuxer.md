# Demuxer

The demuxer opens a source, probes metadata, and emits `DemuxedPacket`s. The
FFmpeg implementation lives in `src/demuxer/ffmpeg_backend.rs` and is gated by
the `ffmpeg` feature.

## Types

### `MediaSource`

```rust
pub struct MediaSource {
    pub base: Base,
    pub uri: String,
    pub stream_selection: StreamSelection,
}

impl MediaSource {
    pub fn new(uri: impl Into<String>) -> Self;
    pub fn with_stream_selection(self, selection: StreamSelection) -> Self;
    pub fn stream_selection(&self) -> StreamSelection;
}
```

`uri` is whatever FFmpeg's `avformat_open_input` accepts: a local path (quoted
paths with spaces are fine) or a protocol URI supported by the linked FFmpeg
build. See [formats.md](formats.md) for network limitations.

### `StreamSelection`

```rust
pub struct StreamSelection {
    pub video: Option<usize>,
    pub audio: Option<usize>,
    pub subtitle: Option<usize>,
}
```

`None` (the default) picks the first stream of that kind. `Some(index)` names
a container stream index and is honored when a stream of the matching kind
carries that index; otherwise the demuxer falls back to the first stream of
that kind. The selection travels with the `MediaSource`, so it also survives
the reopen that seeks perform.

### `DemuxedPacket`

```rust
pub struct DemuxedPacket {
    pub base: Base,
    pub source_uri: Arc<str>,
    pub stream_kind: StreamKind,
    pub stream_index: usize,
    pub pts: Option<MediaTime>,
    pub dts: Option<MediaTime>,
    pub duration: Option<Duration>,
    pub payload: Vec<u8>,
}
```

Payloads are copied out of FFmpeg and truncated to
`FfmpegDemuxerConfig::max_packet_size_bytes` if larger.

### Control

```rust
pub enum DemuxControl {
    Load { source: MediaSource },
    Play,
    Pause,
    Seek { target: MediaTime, epoch: u64 },
    ResumeAfterSeek,
    Stop,
    Shutdown,
}
```

`Seek` also puts the demuxer into a packet hold: nothing is emitted until
`ResumeAfterSeek` arrives. The runtime flushes the downstream pipeline between
the two controls, so post-seek packets can never race the flushes and lose the
keyframe the decoders need. While paused, releasing the hold lets the demuxer
emit just enough packets to satisfy the pending seek target (paused
scrubbing), then it parks again.

### Worker trait

```rust
pub trait DemuxerWorker: Send + 'static {
    fn run(
        self: Box<Self>,
        control_rx: Receiver<DemuxControl>,
        packet_tx: Sender<DemuxedPacket>,
        event_sink: EventSink,
    ) -> Result<()>;
}
```

`NoopDemuxer` consumes controls and emits nothing.

## `FfmpegDemuxer`

```rust
pub struct FfmpegDemuxerConfig {
    pub idle_wait: Duration,              // 3 ms
    pub max_packet_size_bytes: usize,     // 8 MiB
    pub parameters_slot: Option<ParametersSlot>,
}
```

Construct with `FfmpegDemuxer::new(config)` or `FfmpegDemuxer::default()`.

### Behavior

- **Load**: opens the source with `ffmpeg::format::input`, probes metadata,
  publishes stream parameters (if a slot is wired), and emits
  `PlaybackEvent::SourceInfo`. Failures emit `LoadFailed` and clear the input.
- **Play**: reads packets in a loop. Only the selected video, audio, and
  subtitle streams are forwarded (one per kind; see `StreamSelection`);
  other streams and extra tracks are skipped. A second audio track would
  otherwise be mixed into the single audio sink and halve the playback clock.
- **EOF**: emits `PlaybackEvent::Ended` and stops reading.
- **Pause**: stops reading until `Play` again.
- **Seek**: reopens the source and seeks to the keyframe at or before the
  target (`input.seek(target, i64::MIN..target)`). Packets with PTS before the
  target are dropped until the target is reached. Seek failures emit
  `LoadFailed`.
- **Stop**: drops the open input and clears seek state.
- **Shutdown**: exits the worker.

Seeking is keyframe-based and backward-oriented: reaching an exact frame
requires decoding forward from the preceding keyframe.

### Metadata probing

`probe_media_info` reads directly from the open input:

- Duration in microseconds when the container reports a positive duration.
- Selected video stream: `width`, `height`, codec name, frame rate
  (`avg_frame_rate`, falling back to `rate`).
- Selected audio stream: `sample_rate`, channel count
  (`ch_layout.nb_channels`), codec name.
- `streams`: every video/audio/subtitle stream with codec name and container
  `language`/`title` metadata tags (when present).

Access to width/height/sample rate goes through the raw
`AVCodecParameters` because `ffmpeg-next` does not expose them on `Parameters`.

### Time bases

Packet PTS/DTS are converted to `MediaTime` (microseconds) using the stream time
base. Invalid/non-finite conversions become `None`. The time base is also
published to the `ParametersSlot` so decoders can construct contexts without
reopening.

## Writing a custom demuxer

Implement `DemuxerWorker` and pass it via
`EngineBuilder::with_backends(...)`. Contract:

1. Respond to `Load` by opening the source and emitting `SourceInfo` or
   `LoadFailed` through the `EventSink`.
2. Forward packets split by `StreamKind`, with `source_uri` set to the current
   source (the dispatcher drops packets whose `source_uri` is stale).
3. Emit `Ended` at EOF.
4. Honor `Pause`, `Seek`, `Stop`, and `Shutdown`.

See the `ProbeDemuxer` test in `src/engine/runtime.rs` for a minimal example.
