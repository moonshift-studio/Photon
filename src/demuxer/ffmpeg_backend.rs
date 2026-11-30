use std::{i64, sync::Arc, time::Duration};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use ffmpeg_next as ffmpeg;

use crate::{
    codec_parameters::{ParametersSlot, StreamKey, StreamParameters},
    core::{Base, MediaTime, StreamKind},
    error::{EngineError, Result},
    events::{AudioStreamInfo, EventSink, MediaInfo, PlaybackEvent, VideoStreamInfo},
};

use super::{DemuxControl, DemuxedPacket, DemuxerWorker, MediaSource};

#[derive(Debug, Clone)]
pub struct FfmpegDemuxerConfig {
    pub idle_wait: Duration,
    pub max_packet_size_bytes: usize,
    /// When set, each successful load publishes per-stream codec parameters
    /// (and time bases) so decoders can build contexts without reopening the
    /// source.
    pub parameters_slot: Option<ParametersSlot>,
}

impl Default for FfmpegDemuxerConfig {
    fn default() -> Self {
        Self {
            idle_wait: Duration::from_millis(3),
            max_packet_size_bytes: 8 * 1024 * 1024,
            parameters_slot: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FfmpegDemuxer {
    config: FfmpegDemuxerConfig,
}

impl FfmpegDemuxer {
    pub fn new(config: FfmpegDemuxerConfig) -> Self {
        Self { config }
    }
}

impl Default for FfmpegDemuxer {
    fn default() -> Self {
        Self::new(FfmpegDemuxerConfig::default())
    }
}

impl DemuxerWorker for FfmpegDemuxer {
    fn run(
        self: Box<Self>,
        control_rx: Receiver<DemuxControl>,
        packet_tx: Sender<DemuxedPacket>,
        event_sink: EventSink,
    ) -> Result<()> {
        ffmpeg::init()
            .map_err(|err| backend_error(format!("failed to initialize ffmpeg: {err}")))?;

        let mut active_input: Option<ActiveInput> = None;
        let mut playing = false;
        let mut seek_target: Option<MediaTime> = None;

        loop {
            match control_rx.try_recv() {
                Ok(control) => {
                    if apply_control(
                        control,
                        &mut active_input,
                        &mut playing,
                        &mut seek_target,
                        &event_sink,
                        &self.config.parameters_slot,
                    )? {
                        return Ok(());
                    }
                    continue;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    return Err(EngineError::ChannelDisconnected {
                        channel: "demux control channel",
                    });
                }
            }

            if !playing {
                match control_rx.recv_timeout(self.config.idle_wait) {
                    Ok(control) => {
                        if apply_control(
                            control,
                            &mut active_input,
                            &mut playing,
                            &mut seek_target,
                            &event_sink,
                            &self.config.parameters_slot,
                        )? {
                            return Ok(());
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(EngineError::ChannelDisconnected {
                            channel: "demux control channel",
                        });
                    }
                }
                continue;
            }

            let Some(active) = active_input.as_mut() else {
                playing = false;
                continue;
            };

            match active.next_packet(self.config.max_packet_size_bytes)? {
                Some(packet) => {
                    if let Some(target) = seek_target {
                        let packet_pts = packet.pts.unwrap_or(MediaTime::ZERO);
                        if packet_pts.as_micros() < target.as_micros() {
                            continue;
                        }
                        seek_target = None;
                    }

                    packet_tx
                        .send(packet)
                        .map_err(|_| EngineError::ChannelDisconnected {
                            channel: "demux -> decoder packet channel",
                        })?;
                }
                None => {
                    playing = false;
                    event_sink.send(PlaybackEvent::Ended);
                }
            }
        }
    }
}

struct ActiveInput {
    source_uri: Arc<str>,
    input: ffmpeg::format::context::Input,
}

impl ActiveInput {
    fn open(source: MediaSource) -> Result<Self> {
        let source_uri: Arc<str> = Arc::from(source.uri);
        let input = ffmpeg::format::input(&*source_uri).map_err(|err| {
            backend_error(format!("failed to open media source '{source_uri}': {err}"))
        })?;
        Ok(Self { source_uri, input })
    }

    fn reopen(&mut self) -> Result<()> {
        self.input = ffmpeg::format::input(&*self.source_uri).map_err(|err| {
            backend_error(format!(
                "failed to reopen media source '{}': {err}",
                self.source_uri
            ))
        })?;
        Ok(())
    }

    /// Seeks backward to the keyframe at or before `target` (microseconds).
    fn seek_backward(&mut self, target: MediaTime) -> Result<()> {
        self.reopen()?;
        self.input
            .seek(target.as_micros(), i64::MIN..target.as_micros())
            .map_err(|err| {
                backend_error(format!(
                    "failed to seek media source '{}': {err}",
                    self.source_uri
                ))
            })
    }

    fn next_packet(&mut self, max_packet_size_bytes: usize) -> Result<Option<DemuxedPacket>> {
        loop {
            let mut packets = self.input.packets();
            let Some((stream, packet)) = packets.next() else {
                return Ok(None);
            };

            let Some(stream_kind) = map_stream_kind(stream.parameters().medium()) else {
                continue;
            };

            let payload = packet
                .data()
                .map(|bytes| {
                    if bytes.len() > max_packet_size_bytes {
                        bytes[..max_packet_size_bytes].to_vec()
                    } else {
                        bytes.to_vec()
                    }
                })
                .unwrap_or_default();

            let time_base = stream.time_base();
            let pts = packet
                .pts()
                .and_then(|value| timestamp_to_media_time(value, time_base));
            let dts = packet
                .dts()
                .and_then(|value| timestamp_to_media_time(value, time_base));
            let duration = duration_ticks_to_std(packet.duration(), time_base);

            return Ok(Some(DemuxedPacket {
                base: Base::new(),
                source_uri: self.source_uri.clone(),
                stream_kind,
                stream_index: stream.index(),
                pts,
                dts,
                duration,
                payload,
            }));
        }
    }
}

fn apply_control(
    control: DemuxControl,
    active_input: &mut Option<ActiveInput>,
    playing: &mut bool,
    seek_target: &mut Option<MediaTime>,
    event_sink: &EventSink,
    parameters_slot: &Option<ParametersSlot>,
) -> Result<bool> {
    match control {
        DemuxControl::Load { source } => {
            *playing = false;
            *seek_target = None;
            let source_uri = source.uri.clone();

            match ActiveInput::open(source) {
                Ok(active) => {
                    let info = probe_media_info(&active.input, &active.source_uri);
                    if let Some(slot) = parameters_slot {
                        publish_stream_parameters(slot, &active.input, &active.source_uri);
                    }
                    *active_input = Some(active);
                    event_sink.send(PlaybackEvent::SourceInfo(info));
                }
                Err(err) => {
                    *active_input = None;
                    event_sink.send(PlaybackEvent::LoadFailed {
                        source: source_uri,
                        message: err.to_string(),
                    });
                }
            }
            Ok(false)
        }
        DemuxControl::Play => {
            *playing = true;
            Ok(false)
        }
        DemuxControl::Pause => {
            *playing = false;
            Ok(false)
        }
        DemuxControl::Seek { target } => {
            *seek_target = Some(target);
            if let Some(active) = active_input.as_mut() {
                if let Err(err) = active.seek_backward(target) {
                    let source_uri = active.source_uri.to_string();
                    *active_input = None;
                    *playing = false;
                    event_sink.send(PlaybackEvent::LoadFailed {
                        source: source_uri,
                        message: err.to_string(),
                    });
                }
            }
            Ok(false)
        }
        DemuxControl::Stop => {
            *playing = false;
            *seek_target = None;
            *active_input = None;
            Ok(false)
        }
        DemuxControl::Shutdown => Ok(true),
    }
}

/// Publishes per-stream codec parameters and time bases so decoders can build
/// contexts from the demuxer's single open instead of reopening the source.
fn publish_stream_parameters(
    slot: &ParametersSlot,
    input: &ffmpeg::format::context::Input,
    source_uri: &str,
) {
    let source_key: Arc<str> = Arc::from(source_uri);
    for stream in input.streams() {
        slot.publish(
            StreamKey {
                source_uri: source_key.clone(),
                stream_index: stream.index(),
            },
            StreamParameters::from_stream(&stream),
        );
    }
}

/// Extracts stream metadata directly from the open input, avoiding a decode
/// round-trip. Field access goes through `AVCodecParameters` because
/// `ffmpeg-next` does not expose dimensions/sample rates on `Parameters`.
fn probe_media_info(input: &ffmpeg::format::context::Input, source_uri: &str) -> MediaInfo {
    let raw_duration = input.duration();
    let duration_micros = if raw_duration > 0 { Some(raw_duration) } else { None };

    let mut video: Option<VideoStreamInfo> = None;
    let mut audio: Option<AudioStreamInfo> = None;

    for stream in input.streams() {
        let parameters = stream.parameters();
        let codec_name = parameters.id().name();
        let stream_index = stream.index();

        match parameters.medium() {
            ffmpeg::media::Type::Video if video.is_none() => {
                let (width, height) = unsafe {
                    let raw = parameters.as_ptr();
                    (i32::from((*raw).width.max(0)) as u32, i32::from((*raw).height.max(0)) as u32)
                };
                let frame_rate = rational_to_fps(stream.avg_frame_rate())
                    .or_else(|| rational_to_fps(stream.rate()));

                video = Some(VideoStreamInfo {
                    stream_index,
                    codec: Some(codec_name.to_string()),
                    width,
                    height,
                    frame_rate,
                });
            }
            ffmpeg::media::Type::Audio if audio.is_none() => {
                let (sample_rate, channels) = unsafe {
                    let raw = parameters.as_ptr();
                    (
                        i32::from((*raw).sample_rate.max(0)) as u32,
                        // FFmpeg 7+ replaced `channels` with `ch_layout.nb_channels`.
                        i32::from((*raw).ch_layout.nb_channels.max(0)) as u16,
                    )
                };

                audio = Some(AudioStreamInfo {
                    stream_index,
                    codec: Some(codec_name.to_string()),
                    sample_rate,
                    channels,
                });
            }
            _ => {}
        }
    }

    MediaInfo {
        source_uri: source_uri.to_string(),
        duration_micros,
        video,
        audio,
    }
}

fn rational_to_fps(rate: ffmpeg::Rational) -> Option<f64> {
    let (num, den) = (rate.numerator(), rate.denominator());
    if num <= 0 || den <= 0 {
        return None;
    }

    let fps = num as f64 / den as f64;
    if fps.is_finite() && fps > 0.0 {
        Some(fps)
    } else {
        None
    }
}

fn map_stream_kind(media_type: ffmpeg::media::Type) -> Option<StreamKind> {
    match media_type {
        ffmpeg::media::Type::Video => Some(StreamKind::Video),
        ffmpeg::media::Type::Audio => Some(StreamKind::Audio),
        ffmpeg::media::Type::Subtitle => Some(StreamKind::Subtitle),
        _ => None,
    }
}

fn timestamp_to_media_time(timestamp_ticks: i64, time_base: ffmpeg::Rational) -> Option<MediaTime> {
    let seconds = (timestamp_ticks as f64) * f64::from(time_base);
    if !seconds.is_finite() {
        return None;
    }

    let micros = (seconds * 1_000_000.0).round();
    if !micros.is_finite() {
        return None;
    }

    Some(MediaTime::from_micros(
        micros.clamp(i64::MIN as f64, i64::MAX as f64) as i64,
    ))
}

fn duration_ticks_to_std(duration_ticks: i64, time_base: ffmpeg::Rational) -> Option<Duration> {
    if duration_ticks <= 0 {
        return None;
    }

    let seconds = (duration_ticks as f64) * f64::from(time_base);
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }

    Some(Duration::from_secs_f64(seconds))
}

fn backend_error(message: String) -> EngineError {
    EngineError::Backend {
        component: "ffmpeg-demuxer",
        message,
    }
}
