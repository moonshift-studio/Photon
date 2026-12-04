use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use crossbeam_channel::{Receiver, Sender, unbounded};

use crate::{
    core::{MediaTime, StreamKind},
    demuxer::StreamSelection,
    engine::PlaybackState,
    error::Result,
};

/// A decoded subtitle cue with its display window on the media timeline.
///
/// Cues are emitted when they become displayable: the runtime schedules
/// decoded cues against the playback clock and publishes
/// [`PlaybackEvent::SubtitleCue`] while a cue's window covers the current
/// position, and [`PlaybackEvent::SubtitleCleared`] when no cue is
/// displayable anymore. The latest displayable cue is also readable
/// through [`crate::engine::EngineRuntime::active_subtitle`].
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleCue {
    /// Cue start position in microseconds.
    pub start_micros: i64,
    /// Cue end position in microseconds.
    pub end_micros: i64,
    /// Text content. Text subtitles yield plain text; ASS/SSA cues yield the
    /// dialogue text with inline formatting tags stripped. Bitmap subtitle
    /// cues leave this empty and populate [`Self::bitmap`] instead.
    pub text: String,
    /// Decoded image for bitmap subtitle streams (PGS, DVB, DVD subtitles),
    /// when the cue carries images instead of text.
    pub bitmap: Option<SubtitleBitmap>,
}

impl SubtitleCue {
    /// Builds a text cue.
    pub fn text(start_micros: i64, end_micros: i64, text: impl Into<String>) -> Self {
        Self {
            start_micros,
            end_micros,
            text: text.into(),
            bitmap: None,
        }
    }

    /// Builds a bitmap cue (`rgba` is tightly packed RGBA8, row-major).
    pub fn bitmap(start_micros: i64, end_micros: i64, bitmap: SubtitleBitmap) -> Self {
        Self {
            start_micros,
            end_micros,
            text: String::new(),
            bitmap: Some(bitmap),
        }
    }

    /// Cue start on the media timeline.
    pub fn start(&self) -> MediaTime {
        MediaTime::from_micros(self.start_micros)
    }

    /// Cue end on the media timeline.
    pub fn end(&self) -> MediaTime {
        MediaTime::from_micros(self.end_micros)
    }

    /// Whether the cue carries an image ([`Self::bitmap`]) rather than text.
    pub fn is_bitmap(&self) -> bool {
        self.bitmap.is_some()
    }
}

/// A decoded bitmap subtitle image.
///
/// `rgba` holds tightly packed RGBA8 pixels, row-major, exactly
/// `width * height * 4` bytes; `(x, y)` places the image inside the video
/// frame in video pixel coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleBitmap {
    /// Packed RGBA8 pixels, row-major.
    pub rgba: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    /// Horizontal placement inside the video frame, in pixels.
    pub x: u32,
    /// Vertical placement inside the video frame, in pixels.
    pub y: u32,
}

/// Metadata describing a successfully loaded media source.
///
/// Probed by the demuxer during `load` and delivered through
/// [`PlaybackEvent::SourceInfo`] as well as
/// [`crate::engine::EngineRuntime::media_info`].
#[derive(Debug, Clone, PartialEq)]
pub struct MediaInfo {
    /// URI of the loaded source.
    pub source_uri: String,
    /// Total duration of the source in microseconds, when known.
    pub duration_micros: Option<i64>,
    /// Timestamp of the first decodable sample in microseconds, when the
    /// container starts at a nonzero position (MPEG-TS, edit lists). Seeks
    /// are clamped to this so the engine never waits for frames before the
    /// actual start of content.
    pub start_time_micros: Option<i64>,
    /// PTS of the selected video stream's first packet, when it is later
    /// than timestamp 0. Recordings commonly open with an audio-only lead-in
    /// or a late first keyframe; seeking "to zero" can only ever show the
    /// video stream's first frame, so targets are clamped to this as well.
    pub video_start_micros: Option<i64>,
    /// Primary video stream, when present.
    pub video: Option<VideoStreamInfo>,
    /// Primary audio stream, when present.
    pub audio: Option<AudioStreamInfo>,
    /// Every selectable video/audio/subtitle stream in the source, in
    /// stream-index order.
    pub streams: Vec<StreamInfo>,
    /// Selectable quality variants of an adaptive source (HLS master
    /// playlist), ordered by ascending stream index. Empty for plain
    /// (non-adaptive) sources.
    pub variants: Vec<VariantInfo>,
    /// Index into [`Self::variants`] of the currently playing quality, when
    /// the source is adaptive.
    pub active_variant: Option<usize>,
}

impl MediaInfo {
    /// Duration as a [`MediaTime`] value, when known.
    pub fn duration(&self) -> Option<MediaTime> {
        self.duration_micros.map(MediaTime::from_micros)
    }

    /// Start of content as a [`MediaTime`] value, when nonzero.
    pub fn start_time(&self) -> Option<MediaTime> {
        self.start_time_micros.map(MediaTime::from_micros)
    }

    /// PTS of the selected video stream's first packet, when later than 0.
    pub fn video_start(&self) -> Option<MediaTime> {
        self.video_start_micros.map(MediaTime::from_micros)
    }
}

/// One selectable stream in a loaded source.
///
/// Exposed so consumers can offer track menus; pass the chosen indices back
/// through [`crate::demuxer::MediaSource::with_stream_selection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamInfo {
    pub stream_index: usize,
    pub kind: StreamKind,
    pub codec: Option<String>,
    /// Container language tag (usually ISO 639-2), when present.
    pub language: Option<String>,
    /// Container stream title, when present.
    pub title: Option<String>,
}

/// Metadata for a video stream.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoStreamInfo {
    pub stream_index: usize,
    pub codec: Option<String>,
    pub width: u32,
    pub height: u32,
    /// Average frame rate in frames per second, when known.
    pub frame_rate: Option<f64>,
}

/// Metadata for an audio stream.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioStreamInfo {
    pub stream_index: usize,
    pub codec: Option<String>,
    pub sample_rate: u32,
    pub channels: u16,
}

/// One selectable quality variant of an adaptive source (HLS master).
///
/// Exposed so consumers can offer a quality menu; switch with
/// [`crate::engine::EngineRuntime::switch_variant`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantInfo {
    /// Container stream index of this variant's video stream. Pass it back
    /// through `switch_variant`'s index-into-`variants` form, or select it
    /// directly via [`crate::demuxer::MediaSource::with_stream_selection`].
    pub stream_index: usize,
    /// Peak bandwidth advertised by the playlist, in bits per second, when
    /// present (`BANDWIDTH` for HLS).
    pub bandwidth_bps: Option<u64>,
    pub width: u32,
    pub height: u32,
}

/// Asynchronous notifications emitted by the playback runtime.
///
/// Subscribe with [`crate::engine::EngineRuntime::subscribe`]. The channel is
/// multi-consumer: each event is delivered to exactly one subscriber, so clone
/// the returned receiver when multiple threads need to observe all events.
#[derive(Debug, Clone)]
pub enum PlaybackEvent {
    /// The playback state machine transitioned.
    StateChanged {
        from: PlaybackState,
        to: PlaybackState,
    },
    /// Metadata became available after a successful load.
    SourceInfo(MediaInfo),
    /// An adaptive-source quality variant switch was requested. `from`/`to`
    /// are indices into [`MediaInfo::variants`]; `to` matches the index
    /// passed to [`crate::engine::EngineRuntime::switch_variant`].
    VariantSwitched {
        from: Option<usize>,
        to: usize,
    },
    /// A runtime track (stream) switch was applied to the loaded source.
    /// `from`/`to` carry the full per-kind selection before and after the
    /// switch; kinds left at `None` in the request kept their previous
    /// selection. Emitted by
    /// [`crate::engine::EngineRuntime::switch_streams`].
    TracksSwitched {
        from: StreamSelection,
        to: StreamSelection,
    },
    /// The demuxer reached the end of the current source.
    Ended,
    /// A seek request finished applying (demux, decode, and output flushed).
    Seeked { target: MediaTime },
    /// A source failed to open. The runtime stays usable; the previous state
    /// is preserved.
    LoadFailed { source: String, message: String },
    /// A pipeline worker terminated with an error during playback.
    WorkerError {
        worker: &'static str,
        message: String,
    },
    /// A subtitle cue became displayable for the current source. Emitted at
    /// the cue's display time (scheduled against the playback clock), so it
    /// also fires when a seek lands inside a cue's window. Overlapping cues
    /// each get their own event; the active cue is also readable through
    /// [`crate::engine::EngineRuntime::active_subtitle`].
    SubtitleCue(SubtitleCue),
    /// The displayable cue set became empty: the active cue's window ended
    /// or a seek landed outside every cue. Sent after [`PlaybackEvent::SubtitleCue`]
    /// notifications so consumers can clear whatever they rendered.
    SubtitleCleared,
    /// Frame production stalled while playing (e.g. a slow or network source)
    /// and/or recovered. `buffering: true` marks the start of a stall.
    Buffering { buffering: bool },
}

/// Shared slot holding the latest probed [`MediaInfo`].
pub type MediaInfoSlot = Arc<Mutex<Option<MediaInfo>>>;

/// Sink for events emitted by pipeline workers.
#[derive(Clone)]
pub struct EventSink {
    events: Sender<PlaybackEvent>,
    media_info: MediaInfoSlot,
}

impl EventSink {
    /// Creates a sink that forwards events and records probed media info.
    pub fn new(events: Sender<PlaybackEvent>, media_info: MediaInfoSlot) -> Self {
        Self { events, media_info }
    }

    /// Publishes an event to all subscribers.
    pub fn send(&self, event: PlaybackEvent) {
        if let PlaybackEvent::SourceInfo(info) = &event {
            if let Ok(mut slot) = self.media_info.lock() {
                *slot = Some(info.clone());
            }
        }

        let _ = self.events.send(event);
    }
}

/// Channel set used by the runtime to route worker events.
pub struct EventChannels {
    /// Sender given to worker-facing [`EventSink`]s; feeds the pump.
    pub sink_tx: Sender<PlaybackEvent>,
    /// Pump-side receiver draining `sink_tx`.
    pub pump_rx: Receiver<PlaybackEvent>,
    /// Direct sender for runtime-generated events.
    pub events_tx: Sender<PlaybackEvent>,
    /// Subscriber receiver handed out by `subscribe()`.
    pub events_rx: Receiver<PlaybackEvent>,
    /// Shared slot recording probed media metadata.
    pub media_info: MediaInfoSlot,
    /// Set when [`PlaybackEvent::Ended`] passes through the pump so the
    /// stall watchdog can suppress buffering after end-of-stream.
    pub ended: Arc<AtomicBool>,
}

/// Creates the internal/subscriber event channel pair plus shared state.
pub fn create_event_channels() -> EventChannels {
    let (sink_tx, pump_rx) = unbounded();
    let (events_tx, events_rx) = unbounded();
    EventChannels {
        sink_tx,
        pump_rx,
        events_tx,
        events_rx,
        media_info: Arc::new(Mutex::new(None)),
        ended: Arc::new(AtomicBool::new(false)),
    }
}

/// Forwards worker events to subscribers while recording end-of-stream.
pub fn run_event_pump(
    pump_rx: Receiver<PlaybackEvent>,
    events_tx: Sender<PlaybackEvent>,
    ended: Arc<AtomicBool>,
) -> Result<()> {
    for event in pump_rx {
        if matches!(event, PlaybackEvent::Ended) {
            ended.store(true, Ordering::Release);
        }
        let _ = events_tx.send(event);
    }

    Ok(())
}
