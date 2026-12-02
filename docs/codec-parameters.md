# Codec Parameters and the Single-Open Path

Module: `src/codec_parameters.rs` (only compiled with the `ffmpeg` feature).

## Why it exists

Opening a media source is expensive, especially for remote/network sources.
Instead of every decoder reopening the file, the demuxer opens it once and
publishes the stream codec parameters into a shared slot. Decoders then build
their FFmpeg contexts from those parameters.

This is the "single-open architecture" (see [architecture.md](architecture.md)).

## Types

### `StreamKey`

```rust
pub struct StreamKey {
    pub source_uri: Arc<str>,
    pub stream_index: usize,
}
```

Identifies a stream within a source.

### `StreamParameters`

```rust
pub struct StreamParameters {
    pub codec: ffmpeg::codec::Parameters, // deep copy, includes extradata
    pub time_base: (i32, i32),
}

impl StreamParameters {
    pub fn time_base(&self) -> ffmpeg::Rational;
    pub fn from_stream(stream: &ffmpeg::format::stream::Stream) -> Self;
}
```

`AVCodecParameters` does not carry a time base, so it is stored separately and
used when decoding packets.

### `ParametersSlot`

```rust
pub struct ParametersSlot(/* Arc<Mutex<HashMap<StreamKey, StreamParameters>>> */);

impl ParametersSlot {
    pub fn new() -> Self;
    pub fn publish(&self, key: StreamKey, parameters: StreamParameters);
    pub fn lookup(&self, key: &StreamKey) -> Option<StreamParameters>;
}
```

- `Clone` shares the same storage.
- `publish` **prunes entries from other sources**, so the slot holds at most the
  current source's streams. Late packets from a replaced source are drained by
  the dispatcher before the prune happens.
- `lookup` clones the parameters out, so the lock is not held during decoding.
- A poisoned lock degrades to `None` rather than panicking.

## Wiring

`PipelineBackends::ffmpeg_with_null_renderer()` and
`ffmpeg_with_cpal_audio_output*` create one slot and give clones to the demuxer
and all three decoders. You only need to manage it manually if you compose
custom backends:

```rust
let slot = ParametersSlot::new();

let demuxer = FfmpegDemuxer::new(FfmpegDemuxerConfig {
    parameters_slot: Some(slot.clone()),
    ..Default::default()
});
let video = FfmpegVideoDecoder::new(FfmpegVideoDecoderConfig {
    parameters_slot: Some(slot.clone()),
    ..Default::default()
});
let audio = FfmpegAudioDecoder::new(FfmpegAudioDecoderConfig {
    parameters_slot: Some(slot.clone()),
    ..Default::default()
});
let subs = FfmpegSubtitleDecoder::with_parameters_slot(slot);
```

## Behavior without a slot

If `parameters_slot` is `None`, each decoder falls back to reopening the source
by URI for its stream. This works but costs one extra open per decoder and can
fail if the source disappeared or is not seekable/reopenable.

## Lifecycle

1. `DemuxControl::Load` → demuxer opens the source.
2. Demuxer probes metadata and calls `publish` for every stream.
3. Decoders lazily build a stream decoder on the first packet for that stream by
   looking up `(source_uri, stream_index)`.
4. Loading a different source prunes the previous entries.
5. Flushing/seek clears decoder states locally; published parameters remain
   valid for the source and are reused.

## Thread safety

The slot is `Send + Sync` via `Arc<Mutex<...>>`. Access is brief (publish at
load, lookup at first packet of a stream). Decoders keep their built contexts,
so steady-state playback never touches the slot.
