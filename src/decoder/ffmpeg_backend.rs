use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::Arc,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, TrySendError};
use ffmpeg_next as ffmpeg;

use crate::{
    codec_parameters::{ParametersSlot, StreamKey, StreamParameters},
    core::{ColorRange, ColorSpace, ColorTransfer, MediaTime, StreamKind, VideoPixelFormat},
    demuxer::DemuxedPacket,
    error::{EngineError, Result},
    events::{EventSink, PlaybackEvent, SubtitleCue},
};

use super::{
    AudioDecoderWorker, DecodedAudioFrame, DecodedVideoFrame, DecoderControl,
    SubtitleDecoderWorker, VideoDecoderWorker, VideoPlane, VideoPlanes,
};

#[derive(Debug, Clone)]
pub struct FfmpegVideoDecoderConfig {
    pub idle_wait: Duration,
    pub convert_to_yuv420p: bool,
    /// When set, decoder contexts are built from demuxer-published stream
    /// parameters instead of reopening the source.
    pub parameters_slot: Option<ParametersSlot>,
}

impl Default for FfmpegVideoDecoderConfig {
    fn default() -> Self {
        Self {
            idle_wait: Duration::from_millis(4),
            convert_to_yuv420p: true,
            parameters_slot: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FfmpegVideoDecoder {
    config: FfmpegVideoDecoderConfig,
}

impl FfmpegVideoDecoder {
    pub fn new(config: FfmpegVideoDecoderConfig) -> Self {
        Self { config }
    }
}

impl Default for FfmpegVideoDecoder {
    fn default() -> Self {
        Self::new(FfmpegVideoDecoderConfig::default())
    }
}

impl VideoDecoderWorker for FfmpegVideoDecoder {
    fn run(
        self: Box<Self>,
        packet_rx: Receiver<DemuxedPacket>,
        control_rx: Receiver<DecoderControl>,
        frame_tx: Sender<DecodedVideoFrame>,
    ) -> Result<()> {
        ffmpeg::init()
            .map_err(|err| backend_error(format!("failed to initialize ffmpeg: {err}")))?;

        let mut stream_decoders: HashMap<DecoderKey, VideoStreamDecoderState> = HashMap::new();
        let mut min_seek_epoch: u64 = 0;
        // Streams whose decoder context failed to open, with a retry
        // cooldown so a persistently broken stream does not turn into an
        // open attempt per packet.
        let mut open_backoff: HashMap<DecoderKey, Instant> = HashMap::new();
        let decode_errors = crate::error::ErrorLogger::default();

        loop {
            match control_rx.try_recv() {
                Ok(DecoderControl::SetSource { .. }) | Ok(DecoderControl::Flush) => {
                    stream_decoders.clear();
                    continue;
                }
                Ok(DecoderControl::SetSeekEpoch { epoch }) => {
                    min_seek_epoch = epoch;
                    continue;
                }
                Ok(DecoderControl::FlushAndSync { reply_tx }) => {
                    stream_decoders.clear();
                    let _ = reply_tx.send(Ok(()));
                    continue;
                }
                Ok(DecoderControl::Shutdown) => return Ok(()),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    return Err(EngineError::ChannelDisconnected {
                        channel: "decoder control channel",
                    });
                }
            }

            let packet = match packet_rx.recv_timeout(self.config.idle_wait) {
                Ok(packet) => packet,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            };

            if packet.seek_epoch < min_seek_epoch {
                // Stale packet from before the current seek: decoding it
                // would emit pre-seek frames into the freshly flushed
                // pipeline and drag the presentation clock back.
                continue;
            }

            if packet.stream_kind != StreamKind::Video {
                continue;
            }

            let key = DecoderKey {
                source_uri: packet.source_uri.clone(),
                stream_index: packet.stream_index,
            };

            if !stream_decoders.contains_key(&key) {
                // A failed context open must not kill the worker (and with
                // it the whole pipeline): skip the stream for a cooldown and
                // retry on a later packet.
                if open_backoff
                    .get(&key)
                    .is_some_and(|last| last.elapsed() < Duration::from_millis(500))
                {
                    continue;
                }
                let parameters = lookup_stream_parameters(
                    self.config.parameters_slot.as_ref(),
                    &packet.source_uri,
                    packet.stream_index,
                );
                match VideoStreamDecoderState::open(
                    packet.source_uri.clone(),
                    packet.stream_index,
                    parameters,
                ) {
                    Ok(decoder) => {
                        open_backoff.remove(&key);
                        stream_decoders.insert(key.clone(), decoder);
                    }
                    Err(err) => {
                        decode_errors.report(&format!(
                            "video decoder open failed for stream {} in '{}' (retrying): {err}",
                            packet.stream_index, packet.source_uri
                        ));
                        open_backoff.insert(key, Instant::now());
                        continue;
                    }
                }
            }

            let Some(stream_decoder) = stream_decoders.get_mut(&key) else {
                continue;
            };

            match stream_decoder.decode_packet(
                &packet,
                &frame_tx,
                &control_rx,
                &mut min_seek_epoch,
                self.config.convert_to_yuv420p,
            ) {
                Ok(DecodeOutcome::Continue) => {}
                Ok(DecodeOutcome::Flushed) => stream_decoders.clear(),
                Ok(DecodeOutcome::Shutdown) => return Ok(()),
                // A consumer disappearing means the pipeline is shutting
                // down; every other per-packet error is recoverable. Decoders
                // resync at the next keyframe, so keep draining instead of
                // tearing down playback over a corrupt packet or a missing
                // reference frame.
                Err(EngineError::ChannelDisconnected { .. }) => return Ok(()),
                Err(err) => {
                    decode_errors.report(&format!(
                        "video decode for stream {} failed (continuing): {err}",
                        packet.stream_index
                    ));
                }
            }
        }
    }
}

/// Result of decoding one packet under control supervision.
enum DecodeOutcome {
    /// Packet fully decoded and its frames sent.
    Continue,
    /// A flush control arrived mid-decode; contexts must be cleared.
    Flushed,
    /// Shutdown control arrived; the worker must exit.
    Shutdown,
}

/// Result of one non-blocking control poll at a decoder stall point.
enum ControlPoll {
    /// No control pending; keep going.
    Empty,
    /// A control arrived that changes what the caller does next.
    Outcome(DecodeOutcome),
}

/// Non-blocking control check shared by every decoder stall point.
fn poll_control(
    control_rx: &Receiver<DecoderControl>,
    min_seek_epoch: &mut u64,
) -> Result<ControlPoll> {
    match control_rx.try_recv() {
        Ok(DecoderControl::SetSource { .. }) | Ok(DecoderControl::Flush) => {
            Ok(ControlPoll::Outcome(DecodeOutcome::Flushed))
        }
        // Epoch updates only affect future packet filtering; the in-flight
        // decode can continue, but the epoch itself must be recorded —
        // swallowing it here used to disable the seek gating entirely
        // whenever the decoder was parked on a full output channel during
        // fast scrubbing.
        Ok(DecoderControl::SetSeekEpoch { epoch }) => {
            *min_seek_epoch = epoch;
            Ok(ControlPoll::Empty)
        }
        Ok(DecoderControl::FlushAndSync { reply_tx }) => {
            let _ = reply_tx.send(Ok(()));
            Ok(ControlPoll::Outcome(DecodeOutcome::Flushed))
        }
        Ok(DecoderControl::Shutdown) => Ok(ControlPoll::Outcome(DecodeOutcome::Shutdown)),
        Err(TryRecvError::Empty) => Ok(ControlPoll::Empty),
        Err(TryRecvError::Disconnected) => Err(EngineError::ChannelDisconnected {
            channel: "decoder control channel",
        }),
    }
}

/// Sends a decoded frame while staying responsive to decoder controls.
///
/// The decoded-frame channels are bounded and their consumers can stop
/// draining (the playback engine while seeking, the audio sink while its
/// ring is full), so a blocking send can park this worker indefinitely and
/// hide the very `FlushAndSync` that `EngineRuntime::seek` blocks on from
/// the caller's thread. Poll the control channel while waiting for
/// capacity instead.
fn send_frame_with_control<T>(
    control_rx: &Receiver<DecoderControl>,
    min_seek_epoch: &mut u64,
    frame_tx: &Sender<T>,
    mut frame: T,
    output_channel: &'static str,
) -> Result<DecodeOutcome> {
    loop {
        match frame_tx.try_send(frame) {
            Ok(()) => return Ok(DecodeOutcome::Continue),
            Err(TrySendError::Full(returned)) => {
                frame = returned;
                match poll_control(control_rx, min_seek_epoch)? {
                    ControlPoll::Empty => {}
                    ControlPoll::Outcome(outcome) => return Ok(outcome),
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(TrySendError::Disconnected(_)) => {
                return Err(EngineError::ChannelDisconnected {
                    channel: output_channel,
                });
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct FfmpegAudioDecoderConfig {
    pub idle_wait: Duration,
    /// Sample rate to resample decoded audio to. `None` keeps the source rate.
    /// Should match the output device so the sink never rejects chunks.
    pub target_sample_rate: Option<u32>,
    /// Channel count to resample decoded audio to. `None` keeps the source
    /// layout.
    pub target_channels: Option<u16>,
    /// When set, decoder contexts are built from demuxer-published stream
    /// parameters instead of reopening the source.
    pub parameters_slot: Option<ParametersSlot>,
}

impl Default for FfmpegAudioDecoderConfig {
    fn default() -> Self {
        Self {
            idle_wait: Duration::from_millis(4),
            target_sample_rate: None,
            target_channels: None,
            parameters_slot: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FfmpegAudioDecoder {
    config: FfmpegAudioDecoderConfig,
}

impl FfmpegAudioDecoder {
    pub fn new(config: FfmpegAudioDecoderConfig) -> Self {
        Self { config }
    }
}

impl Default for FfmpegAudioDecoder {
    fn default() -> Self {
        Self::new(FfmpegAudioDecoderConfig::default())
    }
}

impl AudioDecoderWorker for FfmpegAudioDecoder {
    fn run(
        self: Box<Self>,
        packet_rx: Receiver<DemuxedPacket>,
        control_rx: Receiver<DecoderControl>,
        frame_tx: Sender<DecodedAudioFrame>,
    ) -> Result<()> {
        ffmpeg::init()
            .map_err(|err| audio_backend_error(format!("failed to initialize ffmpeg: {err}")))?;

        let mut stream_decoders: HashMap<DecoderKey, AudioStreamDecoderState> = HashMap::new();
        let mut min_seek_epoch: u64 = 0;
        let mut open_backoff: HashMap<DecoderKey, Instant> = HashMap::new();
        let decode_errors = crate::error::ErrorLogger::default();

        loop {
            match control_rx.try_recv() {
                Ok(DecoderControl::SetSource { .. }) | Ok(DecoderControl::Flush) => {
                    stream_decoders.clear();
                    continue;
                }
                Ok(DecoderControl::SetSeekEpoch { epoch }) => {
                    min_seek_epoch = epoch;
                    continue;
                }
                Ok(DecoderControl::FlushAndSync { reply_tx }) => {
                    stream_decoders.clear();
                    let _ = reply_tx.send(Ok(()));
                    continue;
                }
                Ok(DecoderControl::Shutdown) => return Ok(()),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    return Err(EngineError::ChannelDisconnected {
                        channel: "audio decoder control channel",
                    });
                }
            }

            let packet = match packet_rx.recv_timeout(self.config.idle_wait) {
                Ok(packet) => packet,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            };

            if packet.seek_epoch < min_seek_epoch {
                continue;
            }

            if packet.stream_kind != StreamKind::Audio {
                continue;
            }

            let key = DecoderKey {
                source_uri: packet.source_uri.clone(),
                stream_index: packet.stream_index,
            };

            if !stream_decoders.contains_key(&key) {
                if open_backoff
                    .get(&key)
                    .is_some_and(|last| last.elapsed() < Duration::from_millis(500))
                {
                    continue;
                }
                let parameters = lookup_stream_parameters(
                    self.config.parameters_slot.as_ref(),
                    &packet.source_uri,
                    packet.stream_index,
                );
                match AudioStreamDecoderState::open(
                    packet.source_uri.clone(),
                    packet.stream_index,
                    parameters,
                    self.config.target_sample_rate,
                    self.config.target_channels,
                ) {
                    Ok(decoder) => {
                        open_backoff.remove(&key);
                        stream_decoders.insert(key.clone(), decoder);
                    }
                    Err(err) => {
                        decode_errors.report(&format!(
                            "audio decoder open failed for stream {} in '{}' (retrying): {err}",
                            packet.stream_index, packet.source_uri
                        ));
                        open_backoff.insert(key, Instant::now());
                        continue;
                    }
                }
            }

            let Some(stream_decoder) = stream_decoders.get_mut(&key) else {
                continue;
            };

            match stream_decoder.decode_packet(&packet, &frame_tx, &control_rx, &mut min_seek_epoch) {
                Ok(DecodeOutcome::Continue) => {}
                Ok(DecodeOutcome::Flushed) => stream_decoders.clear(),
                Ok(DecodeOutcome::Shutdown) => return Ok(()),
                Err(EngineError::ChannelDisconnected { .. }) => return Ok(()),
                Err(err) => {
                    decode_errors.report(&format!(
                        "audio decode for stream {} failed (continuing): {err}",
                        packet.stream_index
                    ));
                }
            }
        }
    }
}

#[derive(Clone, Debug, Eq)]
struct DecoderKey {
    source_uri: Arc<str>,
    stream_index: usize,
}

impl PartialEq for DecoderKey {
    fn eq(&self, other: &Self) -> bool {
        self.stream_index == other.stream_index && self.source_uri == other.source_uri
    }
}

impl Hash for DecoderKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.source_uri.hash(state);
        self.stream_index.hash(state);
    }
}

struct VideoStreamDecoderState {
    time_base: ffmpeg::Rational,
    decoder: ffmpeg::decoder::Video,
    scaler: Option<ffmpeg::software::scaling::context::Context>,
    scaler_input: Option<(ffmpeg::format::Pixel, u32, u32)>,
}

impl VideoStreamDecoderState {
    fn open(
        source_uri: Arc<str>,
        stream_index: usize,
        parameters: Option<StreamParameters>,
    ) -> Result<Self> {
        let (time_base, context) = match parameters {
            Some(parameters) => {
                if parameters.codec.medium() != ffmpeg::media::Type::Video {
                    return Err(backend_error(format!(
                        "published parameters for stream {stream_index} in source '{}' are not video",
                        source_uri
                    )));
                }

                let time_base = parameters.time_base();
                let context = ffmpeg::codec::context::Context::from_parameters(parameters.codec)
                    .map_err(|err| {
                        backend_error(format!(
                            "failed to build decoder context from published parameters for stream {stream_index} in '{}': {err}",
                            source_uri
                        ))
                    })?;
                (time_base, context)
            }
            None => {
                let input = ffmpeg::format::input(&*source_uri).map_err(|err| {
                    backend_error(format!(
                        "failed to open source '{}' for decoder stream {stream_index}: {err}",
                        source_uri
                    ))
                })?;

                let Some(stream) = input.stream(stream_index) else {
                    return Err(backend_error(format!(
                        "source '{}' does not contain stream index {stream_index}",
                        source_uri
                    )));
                };

                if stream.parameters().medium() != ffmpeg::media::Type::Video {
                    return Err(backend_error(format!(
                        "stream index {stream_index} in source '{}' is not a video stream",
                        source_uri
                    )));
                }

                let context =
                    ffmpeg::codec::context::Context::from_parameters(stream.parameters())
                        .map_err(|err| {
                            backend_error(format!(
                                "failed to build decoder context for stream {stream_index} in '{}': {err}",
                                source_uri
                            ))
                        })?;
                (stream.time_base(), context)
            }
        };

        let mut context = context;
        // libavcodec defaults `thread_count` to 1, which makes 1080p HEVC
        // decode far slower than real time. 0 selects auto (one worker per
        // core); leave `thread_type` at its default of slice+frame.
        // SAFETY: `context` owns a valid `AVCodecContext` and we only change
        // an option field before the decoder is opened.
        unsafe {
            (*context.as_mut_ptr()).thread_count = 0;
        }

        let mut decoder = context.decoder().video().map_err(|err| {
            backend_error(format!(
                "failed to open video decoder for stream {stream_index} in '{}': {err}",
                source_uri
            ))
        })?;
        decoder.set_packet_time_base(time_base);

        Ok(Self {
            time_base,
            decoder,
            scaler: None,
            scaler_input: None,
        })
    }

    fn decode_packet(
        &mut self,
        packet: &DemuxedPacket,
        frame_tx: &Sender<DecodedVideoFrame>,
        control_rx: &Receiver<DecoderControl>,
        min_seek_epoch: &mut u64,
        convert_to_yuv420p: bool,
    ) -> Result<DecodeOutcome> {
        if packet.payload.is_empty() {
            return Ok(DecodeOutcome::Continue);
        }

        let ff_packet = ffmpeg_packet_from_demuxed(packet, self.time_base)?;

        loop {
            match self.decoder.send_packet(&ff_packet) {
                Ok(()) => break,
                Err(ffmpeg::Error::Other {
                    errno: ffmpeg::error::EAGAIN,
                }) => match self.drain_frames(
                    packet,
                    frame_tx,
                    control_rx,
                    min_seek_epoch,
                    convert_to_yuv420p,
                )? {
                    DecodeOutcome::Continue => {}
                    outcome => return Ok(outcome),
                },
                Err(err) => {
                    return Err(backend_error(format!(
                        "send_packet failed for stream {}: {err}",
                        packet.stream_index
                    )));
                }
            }
        }

        self.drain_frames(packet, frame_tx, control_rx, min_seek_epoch, convert_to_yuv420p)
    }

    fn drain_frames(
        &mut self,
        packet: &DemuxedPacket,
        frame_tx: &Sender<DecodedVideoFrame>,
        control_rx: &Receiver<DecoderControl>,
        min_seek_epoch: &mut u64,
        convert_to_yuv420p: bool,
    ) -> Result<DecodeOutcome> {
        let mut decoded = ffmpeg::frame::Video::empty();
        loop {
            // Poll controls per frame, not just per packet: a flush must not
            // wait for the rest of a multi-frame packet (large keyframes can
            // take tens of milliseconds to drain).
            match poll_control(control_rx, min_seek_epoch)? {
                ControlPoll::Empty => {}
                ControlPoll::Outcome(outcome) => return Ok(outcome),
            }
            match self.decoder.receive_frame(&mut decoded) {
                Ok(()) => {
                    let output_frame =
                        self.build_decoded_frame(&decoded, packet, convert_to_yuv420p)?;
                    match send_frame_with_control(
                        control_rx,
                        min_seek_epoch,
                        frame_tx,
                        output_frame,
                        "decoder -> engine video channel",
                    )? {
                        DecodeOutcome::Continue => {}
                        outcome => return Ok(outcome),
                    }
                }
                Err(ffmpeg::Error::Other {
                    errno: ffmpeg::error::EAGAIN,
                })
                | Err(ffmpeg::Error::Eof) => return Ok(DecodeOutcome::Continue),
                Err(err) => {
                    return Err(backend_error(format!(
                        "receive_frame failed for stream {}: {err}",
                        packet.stream_index
                    )));
                }
            }
        }
    }

    fn build_decoded_frame(
        &mut self,
        frame: &ffmpeg::frame::Video,
        packet: &DemuxedPacket,
        convert_to_yuv420p: bool,
    ) -> Result<DecodedVideoFrame> {
        let mut converted = None;
        let mut pixel_format = map_pixel_format(frame.format());
        if pixel_format.is_none() && convert_to_yuv420p {
            converted = Some(self.convert_frame_to_yuv420p(frame)?);
            if let Some(converted_frame) = converted.as_ref() {
                pixel_format = map_pixel_format(converted_frame.format());
            }
        }
        let Some(pixel_format) = pixel_format else {
            return Err(backend_error(format!(
                "unsupported decoded pixel format {:?} for stream {}",
                frame.format(),
                packet.stream_index
            )));
        };

        let source_frame = converted.as_ref().unwrap_or(frame);
        let width = source_frame.width();
        let height = source_frame.height();
        let color_space = map_color_space(source_frame.color_space());
        let color_range = map_color_range(source_frame.color_range(), source_frame.format());
        let color_transfer = map_color_transfer(source_frame.color_transfer_characteristic());
        let sample_aspect_ratio = map_aspect_ratio(source_frame.aspect_ratio());
        let pts = source_frame
            .timestamp()
            .or(source_frame.pts())
            .and_then(|ticks| ticks_to_media_time(ticks, self.time_base))
            .or(packet.pts)
            .unwrap_or(MediaTime::ZERO);
        let duration = packet.duration;
        let planes = copy_video_planes(source_frame, pixel_format)?;

        Ok(DecodedVideoFrame::new(
            packet.stream_index,
            pts,
            duration,
            width,
            height,
            pixel_format,
            color_space,
            color_range,
            color_transfer,
            sample_aspect_ratio,
            planes,
        ))
    }

    fn convert_frame_to_yuv420p(
        &mut self,
        frame: &ffmpeg::frame::Video,
    ) -> Result<ffmpeg::frame::Video> {
        let required_input = (frame.format(), frame.width(), frame.height());
        let needs_recreate = self
            .scaler_input
            .map(|cached| cached != required_input)
            .unwrap_or(true);

        if needs_recreate {
            let scaler = ffmpeg::software::scaling::context::Context::get(
                frame.format(),
                frame.width(),
                frame.height(),
                ffmpeg::format::Pixel::YUV420P,
                frame.width(),
                frame.height(),
                ffmpeg::software::scaling::flag::Flags::BILINEAR,
            )
            .map_err(|err| {
                backend_error(format!(
                    "failed to create scaler from {:?} to YUV420P: {err}",
                    frame.format()
                ))
            })?;
            self.scaler = Some(scaler);
            self.scaler_input = Some(required_input);
        }

        let Some(scaler) = self.scaler.as_mut() else {
            return Err(backend_error(
                "scaler was not available after initialization".to_string(),
            ));
        };

        let mut converted = ffmpeg::frame::Video::empty();
        scaler.run(frame, &mut converted).map_err(|err| {
            backend_error(format!("failed to convert decoded frame to YUV420P: {err}"))
        })?;

        // sws_scale_frame does not propagate presentation metadata onto the
        // output frame. Without the PTS, converted frames would fall back to
        // the currently decoded packet's timestamp, which is in decode order
        // (not display order) whenever the codec reorders frames.
        converted.set_pts(frame.pts());

        // Keep color metadata intact so the renderer sees the same
        // colorspace/range/transfer as the decoded frame.
        converted.set_color_space(frame.color_space());
        converted.set_color_range(frame.color_range());
        converted.set_color_primaries(frame.color_primaries());
        converted.set_color_transfer_characteristic(frame.color_transfer_characteristic());

        // Carry the sample aspect ratio over as well; `ffmpeg-next` exposes
        // no setter, so write the raw field directly.
        // SAFETY: both frames own valid `AVFrame`s and share the same
        // dimensions, so copying the ratio field is valid.
        unsafe {
            (*converted.as_mut_ptr()).sample_aspect_ratio = (*frame.as_ptr()).sample_aspect_ratio;
        }

        Ok(converted)
    }
}

struct AudioStreamDecoderState {
    time_base: ffmpeg::Rational,
    decoder: ffmpeg::decoder::Audio,
    target_sample_rate: Option<u32>,
    target_channels: Option<u16>,
    resampler: Option<ffmpeg::software::resampling::context::Context>,
    resampler_input: Option<ResamplerSignature>,
}

/// Resampler cache key: `(source format, raw layout bits, rate, channels)`
/// paired with the `(target format, layout bits, rate, channels)`.
type ResamplerSignature = (
    (ffmpeg::format::Sample, u64, u32, u16),
    (ffmpeg::format::Sample, u64, u32, u16),
);

impl AudioStreamDecoderState {
    fn open(
        source_uri: Arc<str>,
        stream_index: usize,
        parameters: Option<StreamParameters>,
        target_sample_rate: Option<u32>,
        target_channels: Option<u16>,
    ) -> Result<Self> {
        let (time_base, context) = match parameters {
            Some(parameters) => {
                if parameters.codec.medium() != ffmpeg::media::Type::Audio {
                    return Err(audio_backend_error(format!(
                        "published parameters for stream {stream_index} in source '{}' are not audio",
                        source_uri
                    )));
                }

                let time_base = parameters.time_base();
                let context = ffmpeg::codec::context::Context::from_parameters(parameters.codec)
                    .map_err(|err| {
                        audio_backend_error(format!(
                            "failed to build audio decoder context from published parameters for stream {stream_index} in '{}': {err}",
                            source_uri
                        ))
                    })?;
                (time_base, context)
            }
            None => {
                let input = ffmpeg::format::input(&*source_uri).map_err(|err| {
                    audio_backend_error(format!(
                        "failed to open source '{}' for decoder stream {stream_index}: {err}",
                        source_uri
                    ))
                })?;

                let Some(stream) = input.stream(stream_index) else {
                    return Err(audio_backend_error(format!(
                        "source '{}' does not contain stream index {stream_index}",
                        source_uri
                    )));
                };

                if stream.parameters().medium() != ffmpeg::media::Type::Audio {
                    return Err(audio_backend_error(format!(
                        "stream index {stream_index} in source '{}' is not an audio stream",
                        source_uri
                    )));
                }

                let context =
                    ffmpeg::codec::context::Context::from_parameters(stream.parameters())
                        .map_err(|err| {
                            audio_backend_error(format!(
                                "failed to build audio decoder context for stream {stream_index} in '{}': {err}",
                                source_uri
                            ))
                        })?;
                (stream.time_base(), context)
            }
        };

        let mut decoder = context.decoder().audio().map_err(|err| {
            audio_backend_error(format!(
                "failed to open audio decoder for stream {stream_index} in '{}': {err}",
                source_uri
            ))
        })?;
        decoder.set_packet_time_base(time_base);

        Ok(Self {
            time_base,
            decoder,
            target_sample_rate,
            target_channels,
            resampler: None,
            resampler_input: None,
        })
    }

    fn decode_packet(
        &mut self,
        packet: &DemuxedPacket,
        frame_tx: &Sender<DecodedAudioFrame>,
        control_rx: &Receiver<DecoderControl>,
        min_seek_epoch: &mut u64,
    ) -> Result<DecodeOutcome> {
        if packet.payload.is_empty() {
            return Ok(DecodeOutcome::Continue);
        }

        let ff_packet = ffmpeg_packet_from_demuxed(packet, self.time_base)?;

        loop {
            match self.decoder.send_packet(&ff_packet) {
                Ok(()) => break,
                Err(ffmpeg::Error::Other {
                    errno: ffmpeg::error::EAGAIN,
                }) => match self.drain_frames(packet, frame_tx, control_rx, min_seek_epoch)? {
                    DecodeOutcome::Continue => {}
                    outcome => return Ok(outcome),
                },
                Err(err) => {
                    return Err(audio_backend_error(format!(
                        "audio send_packet failed for stream {}: {err}",
                        packet.stream_index
                    )));
                }
            }
        }

        self.drain_frames(packet, frame_tx, control_rx, min_seek_epoch)
    }

    fn drain_frames(
        &mut self,
        packet: &DemuxedPacket,
        frame_tx: &Sender<DecodedAudioFrame>,
        control_rx: &Receiver<DecoderControl>,
        min_seek_epoch: &mut u64,
    ) -> Result<DecodeOutcome> {
        let mut decoded = ffmpeg::frame::Audio::empty();
        loop {
            // Same per-frame control supervision as the video decoder: the
            // sink can backpressure for a long time and a flush must not
            // wait behind a full decoded-audio backlog.
            match poll_control(control_rx, min_seek_epoch)? {
                ControlPoll::Empty => {}
                ControlPoll::Outcome(outcome) => return Ok(outcome),
            }
            match self.decoder.receive_frame(&mut decoded) {
                Ok(()) => {
                    // Some decoders emit frames with an unspecified channel
                    // layout; swr rejects the mismatch with the conversion
                    // context, so normalize the frame before resampling.
                    if decoded.channel_layout().bits() == 0 && decoded.channels() > 0 {
                        decoded.set_channel_layout(ffmpeg::ChannelLayout::default(i32::from(
                            decoded.channels(),
                        )));
                    }

                    let output_frame = self.build_decoded_audio_frame(&decoded, packet)?;
                    match send_frame_with_control(
                        control_rx,
                        min_seek_epoch,
                        frame_tx,
                        output_frame,
                        "audio decoder -> audio sink channel",
                    )? {
                        DecodeOutcome::Continue => {}
                        outcome => return Ok(outcome),
                    }
                }
                Err(ffmpeg::Error::Other {
                    errno: ffmpeg::error::EAGAIN,
                })
                | Err(ffmpeg::Error::Eof) => return Ok(DecodeOutcome::Continue),
                Err(err) => {
                    return Err(audio_backend_error(format!(
                        "audio receive_frame failed for stream {}: {err}",
                        packet.stream_index
                    )));
                }
            }
        }
    }

    fn build_decoded_audio_frame(
        &mut self,
        frame: &ffmpeg::frame::Audio,
        packet: &DemuxedPacket,
    ) -> Result<DecodedAudioFrame> {
        let converted = self.convert_to_f32_planar(frame)?;
        let sample_rate = converted.rate();
        let channels = converted.channels();
        if sample_rate == 0 {
            return Err(audio_backend_error(format!(
                "decoded audio frame has invalid sample_rate 0 for stream {}",
                packet.stream_index
            )));
        }

        if channels == 0 {
            return Err(audio_backend_error(format!(
                "decoded audio frame has invalid channel count 0 for stream {}",
                packet.stream_index
            )));
        }

        let pts = frame
            .timestamp()
            .or(frame.pts())
            .and_then(|ticks| ticks_to_media_time(ticks, self.time_base))
            .or(packet.pts)
            .unwrap_or(MediaTime::ZERO);

        let duration = packet
            .duration
            .or_else(|| frames_to_duration(converted.samples(), sample_rate));
        let interleaved = collect_interleaved_f32_samples(&converted)?;

        DecodedAudioFrame::new(
            packet.stream_index,
            pts,
            duration,
            sample_rate,
            channels,
            Arc::from(interleaved.into_boxed_slice()),
        )
    }

    fn convert_to_f32_planar(
        &mut self,
        frame: &ffmpeg::frame::Audio,
    ) -> Result<ffmpeg::frame::Audio> {
        let source_layout = normalized_channel_layout(frame.channel_layout(), frame.channels());
        let source_format = frame.format();
        let source_rate = frame.rate();
        let source_channels = frame.channels();
        if source_rate == 0 {
            return Err(audio_backend_error(
                "cannot convert frame with sample_rate 0".to_string(),
            ));
        }

        if source_channels == 0 {
            return Err(audio_backend_error(
                "cannot convert frame with zero channels".to_string(),
            ));
        }

        let target_format = ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Planar);
        let target_rate = self.target_sample_rate.unwrap_or(source_rate);
        let target_channels = self.target_channels.unwrap_or(source_channels);
        let target_layout = match self.target_channels {
            Some(channels) if channels > 0 => ffmpeg::ChannelLayout::default(i32::from(channels)),
            _ => source_layout,
        };

        // Cache key must cover the RAW SOURCE configuration too: some
        // decoders emit frames whose layout flips between explicit and
        // unspecified (which normalization hides), and swr rejects reused
        // contexts on input change ("Input changed").
        let raw_layout_bits = frame.channel_layout().bits();
        let source_signature = (source_format, raw_layout_bits, source_rate, source_channels);
        let target_signature = (
            target_format,
            target_layout.bits(),
            target_rate,
            target_channels,
        );
        let requires_recreate = self
            .resampler_input
            .map(|cached| cached != (source_signature, target_signature))
            .unwrap_or(true);

        if requires_recreate {
            let resampler = ffmpeg::software::resampling::context::Context::get(
                source_format,
                source_layout,
                source_rate,
                target_format,
                target_layout,
                target_rate,
            )
            .map_err(|err| {
                audio_backend_error(format!(
                    "failed to create audio resampler from {:?} {}Hz to F32 planar {}Hz: {err}",
                    source_format, source_rate, target_rate
                ))
            })?;
            self.resampler = Some(resampler);
            self.resampler_input = Some((source_signature, target_signature));
        }

        let Some(resampler) = self.resampler.as_mut() else {
            return Err(audio_backend_error(
                "audio resampler was not available after initialization".to_string(),
            ));
        };

        let mut converted = ffmpeg::frame::Audio::empty();
        resampler.run(frame, &mut converted).map_err(|err| {
            audio_backend_error(format!(
                "failed to convert decoded frame to F32 planar: {err}"
            ))
        })?;

        Ok(converted)
    }
}

fn ffmpeg_packet_from_demuxed(
    packet: &DemuxedPacket,
    time_base: ffmpeg::Rational,
) -> Result<ffmpeg::Packet> {
    let mut ff_packet = ffmpeg::Packet::new(packet.payload.len());
    if let Some(data) = ff_packet.data_mut() {
        data.copy_from_slice(&packet.payload);
    } else {
        return Err(backend_error(
            "unable to access packet storage while building ffmpeg packet".to_string(),
        ));
    }

    ff_packet.set_stream(packet.stream_index);
    ff_packet.set_pts(
        packet
            .pts
            .and_then(|pts| media_time_to_ticks(pts, time_base)),
    );
    ff_packet.set_dts(
        packet
            .dts
            .and_then(|dts| media_time_to_ticks(dts, time_base)),
    );
    if let Some(duration) = packet.duration {
        if let Some(ticks) = duration_to_ticks(duration, time_base) {
            ff_packet.set_duration(ticks);
        }
    }

    Ok(ff_packet)
}

fn copy_video_planes(
    frame: &ffmpeg::frame::Video,
    pixel_format: VideoPixelFormat,
) -> Result<VideoPlanes> {
    match pixel_format {
        VideoPixelFormat::Yuv420p => Ok(VideoPlanes::Yuv420p {
            y: VideoPlane::from_bytes(frame.data(0).to_vec(), frame.stride(0)),
            u: VideoPlane::from_bytes(frame.data(1).to_vec(), frame.stride(1)),
            v: VideoPlane::from_bytes(frame.data(2).to_vec(), frame.stride(2)),
        }),
        VideoPixelFormat::Nv12 => Ok(VideoPlanes::Nv12 {
            y: VideoPlane::from_bytes(frame.data(0).to_vec(), frame.stride(0)),
            uv: VideoPlane::from_bytes(frame.data(1).to_vec(), frame.stride(1)),
        }),
    }
}

fn collect_interleaved_f32_samples(frame: &ffmpeg::frame::Audio) -> Result<Vec<f32>> {
    let expected_format = ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Planar);
    if frame.format() != expected_format {
        return Err(audio_backend_error(format!(
            "expected F32 planar frame, got {:?}",
            frame.format()
        )));
    }

    let channels = frame.channels() as usize;
    if channels == 0 {
        return Err(audio_backend_error(
            "decoded audio frame reported zero channels".to_string(),
        ));
    }

    let samples_per_channel = frame.samples();
    let plane_count = frame.planes();
    if plane_count < channels {
        return Err(audio_backend_error(format!(
            "audio frame planes {} smaller than channels {}",
            plane_count, channels
        )));
    }

    let mut interleaved = vec![0.0_f32; samples_per_channel.saturating_mul(channels)];
    for channel in 0..channels {
        let plane = frame.plane::<f32>(channel);
        if plane.len() < samples_per_channel {
            return Err(audio_backend_error(format!(
                "audio frame plane {} length {} smaller than expected {}",
                channel,
                plane.len(),
                samples_per_channel
            )));
        }

        for sample_index in 0..samples_per_channel {
            interleaved[sample_index * channels + channel] = plane[sample_index];
        }
    }

    Ok(interleaved)
}

fn normalized_channel_layout(
    layout: ffmpeg::ChannelLayout,
    channels: u16,
) -> ffmpeg::ChannelLayout {
    if layout.bits() == 0 {
        ffmpeg::ChannelLayout::default(i32::from(channels))
    } else {
        layout
    }
}

fn map_pixel_format(pixel_format: ffmpeg::format::Pixel) -> Option<VideoPixelFormat> {
    match pixel_format {
        ffmpeg::format::Pixel::YUV420P => Some(VideoPixelFormat::Yuv420p),
        ffmpeg::format::Pixel::NV12 => Some(VideoPixelFormat::Nv12),
        _ => None,
    }
}

fn map_color_space(color_space: ffmpeg::color::Space) -> ColorSpace {
    match color_space {
        ffmpeg::color::Space::BT2020NCL | ffmpeg::color::Space::BT2020CL => ColorSpace::Bt2020,
        ffmpeg::color::Space::BT470BG
        | ffmpeg::color::Space::SMPTE170M
        | ffmpeg::color::Space::FCC
        | ffmpeg::color::Space::SMPTE240M => ColorSpace::Bt601,
        _ => ColorSpace::Bt709,
    }
}

/// Detects the luma range, honoring legacy `yuvj*` pixel formats that imply
/// full range even when the range flag is unspecified.
fn map_color_range(range: ffmpeg::color::Range, pixel_format: ffmpeg::format::Pixel) -> ColorRange {
    match range {
        ffmpeg::color::Range::JPEG => ColorRange::Full,
        _ => match pixel_format {
            ffmpeg::format::Pixel::YUVJ420P
            | ffmpeg::format::Pixel::YUVJ422P
            | ffmpeg::format::Pixel::YUVJ444P => ColorRange::Full,
            _ => ColorRange::Limited,
        },
    }
}

fn map_aspect_ratio(ratio: ffmpeg::Rational) -> (u32, u32) {
    let (num, den) = (ratio.numerator(), ratio.denominator());
    if num > 0 && den > 0 {
        (num as u32, den as u32)
    } else {
        (1, 1)
    }
}

fn map_color_transfer(transfer: ffmpeg::color::TransferCharacteristic) -> ColorTransfer {
    match transfer {
        ffmpeg::color::TransferCharacteristic::SMPTE2084 => ColorTransfer::Hdr10,
        ffmpeg::color::TransferCharacteristic::ARIB_STD_B67 => ColorTransfer::Hlg,
        _ => ColorTransfer::Sdr,
    }
}

fn media_time_to_ticks(time: MediaTime, time_base: ffmpeg::Rational) -> Option<i64> {
    let num = f64::from(time_base.numerator());
    let den = f64::from(time_base.denominator());
    if !num.is_finite() || !den.is_finite() || num == 0.0 || den == 0.0 {
        return None;
    }

    let seconds = time.as_micros() as f64 / 1_000_000.0;
    let ticks = seconds * (den / num);
    if !ticks.is_finite() {
        return None;
    }

    Some(ticks.round().clamp(i64::MIN as f64, i64::MAX as f64) as i64)
}

fn ticks_to_media_time(ticks: i64, time_base: ffmpeg::Rational) -> Option<MediaTime> {
    let seconds = (ticks as f64) * f64::from(time_base);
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

fn duration_to_ticks(duration: Duration, time_base: ffmpeg::Rational) -> Option<i64> {
    let num = f64::from(time_base.numerator());
    let den = f64::from(time_base.denominator());
    if !num.is_finite() || !den.is_finite() || num == 0.0 || den == 0.0 {
        return None;
    }

    let seconds = duration.as_secs_f64();
    let ticks = seconds * (den / num);
    if !ticks.is_finite() {
        return None;
    }

    Some(ticks.round().clamp(i64::MIN as f64, i64::MAX as f64) as i64)
}

fn frames_to_duration(frames: usize, sample_rate: u32) -> Option<Duration> {
    if sample_rate == 0 {
        return None;
    }

    let micros = (frames as u128 * 1_000_000u128) / u128::from(sample_rate);
    Some(Duration::from_micros(micros.min(u64::MAX as u128) as u64))
}

fn backend_error(message: String) -> EngineError {
    EngineError::Backend {
        component: "ffmpeg-video-decoder",
        message,
    }
}

fn audio_backend_error(message: String) -> EngineError {
    EngineError::Backend {
        component: "ffmpeg-audio-decoder",
        message,
    }
}

fn subtitle_backend_error(message: String) -> EngineError {
    EngineError::Backend {
        component: "ffmpeg-subtitle-decoder",
        message,
    }
}

/// Looks up demuxer-published parameters for a stream, if a slot is wired.
fn lookup_stream_parameters(
    slot: Option<&ParametersSlot>,
    source_uri: &Arc<str>,
    stream_index: usize,
) -> Option<StreamParameters> {
    slot?.lookup(&StreamKey {
        source_uri: source_uri.clone(),
        stream_index,
    })
}

#[derive(Debug, Clone, Default)]
pub struct FfmpegSubtitleDecoder {
    /// When set, decoder contexts are built from demuxer-published stream
    /// parameters instead of reopening the source.
    pub parameters_slot: Option<ParametersSlot>,
}

impl FfmpegSubtitleDecoder {
    /// Decoder that reads stream parameters published by the demuxer.
    pub fn with_parameters_slot(parameters_slot: ParametersSlot) -> Self {
        Self {
            parameters_slot: Some(parameters_slot),
        }
    }
}

impl SubtitleDecoderWorker for FfmpegSubtitleDecoder {
    fn run(
        self: Box<Self>,
        packet_rx: Receiver<DemuxedPacket>,
        control_rx: Receiver<DecoderControl>,
        event_sink: EventSink,
    ) -> Result<()> {
        ffmpeg::init()
            .map_err(|err| subtitle_backend_error(format!("failed to initialize ffmpeg: {err}")))?;

        let mut stream_decoders: HashMap<DecoderKey, SubtitleStreamDecoderState> = HashMap::new();
        let mut min_seek_epoch: u64 = 0;
        let mut open_backoff: HashMap<DecoderKey, Instant> = HashMap::new();
        let decode_errors = crate::error::ErrorLogger::default();

        loop {
            match control_rx.try_recv() {
                Ok(DecoderControl::SetSource { .. }) | Ok(DecoderControl::Flush) => {
                    stream_decoders.clear();
                    continue;
                }
                Ok(DecoderControl::SetSeekEpoch { epoch }) => {
                    min_seek_epoch = epoch;
                    continue;
                }
                Ok(DecoderControl::FlushAndSync { reply_tx }) => {
                    stream_decoders.clear();
                    let _ = reply_tx.send(Ok(()));
                    continue;
                }
                Ok(DecoderControl::Shutdown) => return Ok(()),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    return Err(EngineError::ChannelDisconnected {
                        channel: "subtitle decoder control channel",
                    });
                }
            }

            let packet = match packet_rx.recv_timeout(Duration::from_millis(4)) {
                Ok(packet) => packet,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            };

            if packet.seek_epoch < min_seek_epoch {
                continue;
            }

            if packet.stream_kind != StreamKind::Subtitle {
                continue;
            }

            let key = DecoderKey {
                source_uri: packet.source_uri.clone(),
                stream_index: packet.stream_index,
            };

            if !stream_decoders.contains_key(&key) {
                if open_backoff
                    .get(&key)
                    .is_some_and(|last| last.elapsed() < Duration::from_millis(500))
                {
                    continue;
                }
                let parameters = lookup_stream_parameters(
                    self.parameters_slot.as_ref(),
                    &packet.source_uri,
                    packet.stream_index,
                );
                match SubtitleStreamDecoderState::open(
                    packet.source_uri.clone(),
                    packet.stream_index,
                    parameters,
                ) {
                    Ok(decoder) => {
                        open_backoff.remove(&key);
                        stream_decoders.insert(key.clone(), decoder);
                    }
                    Err(err) => {
                        decode_errors.report(&format!(
                            "subtitle decoder open failed for stream {} in '{}' (retrying): {err}",
                            packet.stream_index, packet.source_uri
                        ));
                        open_backoff.insert(key, Instant::now());
                        continue;
                    }
                }
            }

            let Some(stream_decoder) = stream_decoders.get_mut(&key) else {
                continue;
            };

            if let Err(err) = stream_decoder.decode_packet(&packet, &event_sink) {
                // Subtitle decode failures are cosmetic; never let one kill
                // the worker (and with it the rest of the pipeline).
                decode_errors.report(&format!(
                    "subtitle decode for stream {} failed (continuing): {err}",
                    packet.stream_index
                ));
            }
        }
    }
}

struct SubtitleStreamDecoderState {
    time_base: ffmpeg::Rational,
    decoder: ffmpeg::codec::decoder::subtitle::Subtitle,
}

impl SubtitleStreamDecoderState {
    fn open(
        source_uri: Arc<str>,
        stream_index: usize,
        parameters: Option<StreamParameters>,
    ) -> Result<Self> {
        let (time_base, context) = match parameters {
            Some(parameters) => {
                if parameters.codec.medium() != ffmpeg::media::Type::Subtitle {
                    return Err(subtitle_backend_error(format!(
                        "published parameters for stream {stream_index} in source '{}' are not subtitles",
                        source_uri
                    )));
                }

                let time_base = parameters.time_base();
                let context = ffmpeg::codec::context::Context::from_parameters(parameters.codec)
                    .map_err(|err| {
                        subtitle_backend_error(format!(
                            "failed to build subtitle decoder context from published parameters for stream {stream_index} in '{}': {err}",
                            source_uri
                        ))
                    })?;
                (time_base, context)
            }
            None => {
                let input = ffmpeg::format::input(&*source_uri).map_err(|err| {
                    subtitle_backend_error(format!(
                        "failed to open source '{}' for subtitle stream {stream_index}: {err}",
                        source_uri
                    ))
                })?;

                let Some(stream) = input.stream(stream_index) else {
                    return Err(subtitle_backend_error(format!(
                        "source '{}' does not contain stream index {stream_index}",
                        source_uri
                    )));
                };

                if stream.parameters().medium() != ffmpeg::media::Type::Subtitle {
                    return Err(subtitle_backend_error(format!(
                        "stream index {stream_index} in source '{}' is not a subtitle stream",
                        source_uri
                    )));
                }

                let context =
                    ffmpeg::codec::context::Context::from_parameters(stream.parameters())
                        .map_err(|err| {
                            subtitle_backend_error(format!(
                                "failed to build subtitle decoder context for stream {stream_index} in '{}': {err}",
                                source_uri
                            ))
                        })?;
                (stream.time_base(), context)
            }
        };

        let mut decoder = context.decoder().subtitle().map_err(|err| {
            subtitle_backend_error(format!(
                "failed to open subtitle decoder for stream {stream_index} in '{}': {err}",
                source_uri
            ))
        })?;
        decoder.set_packet_time_base(time_base);

        Ok(Self { time_base, decoder })
    }

    fn decode_packet(&mut self, packet: &DemuxedPacket, event_sink: &EventSink) -> Result<()> {
        if packet.payload.is_empty() {
            return Ok(());
        }

        let ff_packet = ffmpeg_packet_from_demuxed(packet, self.time_base)?;
        let mut subtitle = ffmpeg::Subtitle::new();

        match self.decoder.decode(&ff_packet, &mut subtitle) {
            Ok(true) => self.emit_cue(&subtitle, packet, event_sink),
            Ok(false) => {}
            Err(err) => {
                // Subtitle streams frequently contain packets the text
                // decoder rejects (bitmap-only cues, malformed lines);
                // tolerate them to keep the cue stream alive.
                eprintln!(
                    "subtitle decode failed for stream {}: {err}",
                    packet.stream_index
                );
            }
        }

        Ok(())
    }

    fn emit_cue(
        &self,
        subtitle: &ffmpeg::Subtitle,
        packet: &DemuxedPacket,
        event_sink: &EventSink,
    ) {
        // FFmpeg's subtitle decode path rescales AVSubtitle.pts into
        // AV_TIME_BASE (microseconds) using the configured packet timebase,
        // so read it directly instead of converting stream ticks again.
        let base_pts = subtitle
            .pts()
            .map(MediaTime::from_micros)
            .or(packet.pts)
            .unwrap_or(MediaTime::ZERO);

        let start = base_pts.saturating_add_micros(i64::from(subtitle.start()) * 1_000);
        let end = base_pts.saturating_add_micros(i64::from(subtitle.end()) * 1_000);
        if end < start {
            return;
        }

        let mut lines: Vec<String> = Vec::new();
        for rect in subtitle.rects() {
            match rect {
                ffmpeg::codec::subtitle::Rect::Text(text) => {
                    lines.push(text.get().to_string());
                }
                ffmpeg::codec::subtitle::Rect::Ass(ass) => {
                    lines.push(ass.get().to_string());
                }
                _ => {}
            }
        }

        let text = lines.join("\n");
        if text.trim().is_empty() {
            return;
        }

        event_sink.send(PlaybackEvent::SubtitleCue(SubtitleCue {
            start_micros: start.as_micros(),
            end_micros: end.as_micros(),
            text,
        }));
    }
}

#[cfg(test)]
mod tests {
    use ffmpeg_next as ffmpeg;

    use super::{map_color_transfer, map_pixel_format};
    use crate::core::{ColorTransfer, VideoPixelFormat};

    #[test]
    fn unsupported_pixel_formats_trigger_auto_convert() {
        // Formats outside {YUV420P, NV12} map to None, which makes the decoder
        // scale them to 8-bit YUV420P — this is how 10-bit sources
        // (yuv420p10le, P010) are handled.
        assert_eq!(
            map_pixel_format(ffmpeg::format::Pixel::YUV420P),
            Some(VideoPixelFormat::Yuv420p)
        );
        assert_eq!(
            map_pixel_format(ffmpeg::format::Pixel::NV12),
            Some(VideoPixelFormat::Nv12)
        );
        assert_eq!(map_pixel_format(ffmpeg::format::Pixel::YUV420P10LE), None);
        assert_eq!(map_pixel_format(ffmpeg::format::Pixel::P010LE), None);
    }

    #[test]
    fn hdr_transfer_characteristics_are_detected() {
        assert_eq!(
            map_color_transfer(ffmpeg::color::TransferCharacteristic::SMPTE2084),
            ColorTransfer::Hdr10
        );
        assert_eq!(
            map_color_transfer(ffmpeg::color::TransferCharacteristic::ARIB_STD_B67),
            ColorTransfer::Hlg
        );
        assert_eq!(
            map_color_transfer(ffmpeg::color::TransferCharacteristic::BT709),
            ColorTransfer::Sdr
        );
        assert_eq!(
            map_color_transfer(ffmpeg::color::TransferCharacteristic::Unspecified),
            ColorTransfer::Sdr
        );
    }
}
