# Clock and A/V Synchronization

`MasterClock` anchors media PTS to wall time and decides whether a video frame
should be rendered now, waited for, or dropped. Source: `src/clock/mod.rs` and
`src/clock/audio.rs` (feature `audio`).

## Configuration

```rust
pub struct ClockConfig {
    pub early_present_threshold: Duration, // 2 ms
    pub drop_late_threshold: Duration,     // 35 ms
}
```

- A frame more than `early_present_threshold` ahead of the clock → `Wait`.
- A frame more than `drop_late_threshold` behind the clock → `DropLate`.
- Otherwise → `RenderNow`.

## `FrameSyncAction`

```rust
pub enum FrameSyncAction {
    RenderNow,
    Wait(Duration),
    DropLate { late_by: Duration },
}
```

The engine worker uses this per frame; late frames are dropped and early frames
are parked until the wait elapses.

## `MasterClock`

```rust
impl MasterClock {
    pub fn new(start_pts: MediaTime, config: ClockConfig) -> Self;
    pub fn set_playback_rate(&self, rate: f32) -> Result<()>;
    pub fn update_from_audio_callback(&self, played_pts: MediaTime);
    pub fn seek(&self, target_pts: MediaTime);
    pub fn pause(&self);
    pub fn resume(&self);
    pub fn current_pts(&self) -> MediaTime;
    pub fn classify_video_pts(&self, frame_pts: MediaTime) -> FrameSyncAction;
}
```

### Semantics

- **`current_pts`**: when paused, returns the frozen position; otherwise
  `anchor_pts + elapsed_wall * playback_rate`.
- **`seek`**: moves both the running anchor and the paused position.
- **`pause` / `resume`**: freeze at the current PTS and re-anchor on resume.
- **`set_playback_rate`**: must be finite and `> 0`, otherwise
  `EngineError::InvalidPlaybackRate`. With the CPAL audio sink active, the audio
  callback continuously re-anchors the clock, so the rate mainly affects silent
  playback.
- **`update_from_audio_callback`**: called from the audio callback to align the
  clock to what is actually being played; ignored anchor updates while paused
  only update the paused position.

All fields are atomics; the clock is `Sync` and can be shared across threads.
The runtime exposes it via `EngineRuntime::clock()`.

## Audio clock bridge

When `audio` is enabled, CPAL output drives the clock.

```rust
pub struct AudioClockConfig {
    pub sample_rate: u32,   // 48000
    pub channels: u16,      // 2
    pub queue_capacity: usize, // 128
}

let bridge = AudioClockBridge::new(clock, config)?;
let (mut ingress, mut callback) = bridge.split();
```

- `AudioClockIngress` (producer side):
  - `push_chunk(QueuedAudioChunk)`
  - `push_interleaved_f32(pts, samples)`
  - `flush()`
  - `queued_chunks()`, `vacant_chunks()`
- `AudioClockCallback` (audio thread side):
  - `render_interleaved(&mut output) -> Result<AudioRenderStats>`
  - `into_cpal_callback()` for direct CPAL use
  - `queued_chunks()`, `last_reported_pts()`

### `QueuedAudioChunk`

```rust
pub struct QueuedAudioChunk {
    pub pts: MediaTime,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Arc<[f32]>, // interleaved
}
```

`from_interleaved_f32` validates rate/channels and divisibility.

### `AudioRenderStats`

```rust
pub struct AudioRenderStats {
    pub requested_frames: usize,
    pub rendered_frames: usize,
    pub silence_frames: usize,
    pub clock_updated_to: Option<MediaTime>,
}
```

The callback fills the output buffer, consumes queued chunks, writes silence
when starved, and updates the master clock to the PTS after the last rendered
frame.

### Flushing

`flush()` bumps a generation counter. The next callback clears its active chunk
and queue, so pause/seek do not leak stale audio. This is why
`EngineRuntime::pause` and `seek` flush the audio sink.

## Pacing modes

| Mode | Clock source |
| --- | --- |
| CPAL audio active | Audio callback (`update_from_audio_callback`) |
| Null/missing audio | Wall clock |

Video is always paced by `classify_video_pts` against `MasterClock`, so both
modes share the same policy.

## Mismatch handling

The audio decoder resamples to the device's sample rate/channels before the
sink. If a chunk still mismatches the bridge configuration, the ingress rejects
it with `EngineError::InvalidAudioChunk`, and the callback refuses to mix
inconsistent rates/channels.

## Example: custom pacing loop

```rust
let clock = runtime.clock().clone();
loop {
    let frame = next_decoded_frame()?;
    match clock.classify_video_pts(frame.pts) {
        FrameSyncAction::RenderNow => present(frame),
        FrameSyncAction::Wait(delay) => {
            std::thread::sleep(delay);
            present(frame);
        }
        FrameSyncAction::DropLate { .. } => { /* skip */ }
    }
}
```

The built-in engine worker already does this; use the pattern only if you are
driving frames yourself.
