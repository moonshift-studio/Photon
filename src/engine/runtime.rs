use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, bounded, select};

use crate::{
    audio::{AudioFrameSink, AudioSinkControl, NullAudioSink, run_audio_sink_loop},
    clock::MasterClock,
    core::MediaTime,
    decoder::{
        AudioDecoderWorker, DecoderControl, NoopAudioDecoder, NoopSubtitleDecoder,
        NoopVideoDecoder, SubtitleDecoderWorker, VideoDecoderWorker,
    },
    decoder::{DecodedAudioFrame, DecodedVideoFrame},
    demuxer::{DemuxControl, DemuxedPacket, DemuxerWorker, MediaSource, NoopDemuxer},
    error::{EngineError, Result},
    events::{
        EventChannels, EventSink, MediaInfo, PlaybackEvent, create_event_channels, run_event_pump,
    },
    renderer::{NullRenderer, RenderFrame, RendererControl, VideoRenderer, run_renderer_loop},
};

#[cfg(all(feature = "ffmpeg", feature = "audio"))]
use crate::audio::{CpalAudioOutputConfig, CpalAudioOutputSink};

use super::{EngineCommand, EngineTick, PlaybackEngine, PlaybackState, build_pipeline_channels};

#[cfg(feature = "ffmpeg")]
use crate::{
    decoder::{FfmpegAudioDecoder, FfmpegSubtitleDecoder, FfmpegVideoDecoder},
    demuxer::FfmpegDemuxer,
};

#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub command_capacity: usize,
    pub decoded_video_capacity: usize,
    pub decoded_audio_capacity: usize,
    pub renderer_frame_capacity: usize,
    pub demux_packet_capacity: usize,
    pub control_capacity: usize,
    pub engine_tick_wait: Duration,
    pub renderer_idle_wait: Duration,
    pub audio_sink_idle_wait: Duration,
    /// Gap without frame production (while playing, before end-of-stream)
    /// that raises [`PlaybackEvent::Buffering`].
    pub buffering_stall_threshold: Duration,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            command_capacity: 32,
            decoded_video_capacity: 32,
            decoded_audio_capacity: 64,
            renderer_frame_capacity: 8,
            demux_packet_capacity: 64,
            control_capacity: 16,
            engine_tick_wait: Duration::from_millis(4),
            renderer_idle_wait: Duration::from_millis(8),
            audio_sink_idle_wait: Duration::from_millis(4),
            buffering_stall_threshold: Duration::from_millis(300),
        }
    }
}

pub struct PipelineBackends {
    pub demuxer: Box<dyn DemuxerWorker>,
    pub video_decoder: Box<dyn VideoDecoderWorker>,
    pub audio_decoder: Box<dyn AudioDecoderWorker>,
    pub subtitle_decoder: Box<dyn SubtitleDecoderWorker>,
    pub audio_sink: Box<dyn AudioFrameSink>,
    pub renderer: Box<dyn VideoRenderer>,
}

impl PipelineBackends {
    /// All-null backends: consumes packets/frames and renders nothing.
    pub fn noop() -> Self {
        Self {
            demuxer: Box::new(NoopDemuxer),
            video_decoder: Box::new(NoopVideoDecoder),
            audio_decoder: Box::new(NoopAudioDecoder),
            subtitle_decoder: Box::new(NoopSubtitleDecoder),
            audio_sink: Box::new(NullAudioSink),
            renderer: Box::new(NullRenderer),
        }
    }

    #[cfg(feature = "ffmpeg")]
    /// FFmpeg demux/decode with a null audio sink and null renderer (silent,
    /// no frames). Useful for probing or when driving rendering externally.
    pub fn ffmpeg_with_null_renderer() -> Self {
        let parameters_slot = crate::codec_parameters::ParametersSlot::new();
        Self {
            demuxer: Box::new(FfmpegDemuxer::new(crate::demuxer::FfmpegDemuxerConfig {
                parameters_slot: Some(parameters_slot.clone()),
                ..crate::demuxer::FfmpegDemuxerConfig::default()
            })),
            video_decoder: Box::new(FfmpegVideoDecoder::new(
                crate::decoder::FfmpegVideoDecoderConfig {
                    parameters_slot: Some(parameters_slot.clone()),
                    ..crate::decoder::FfmpegVideoDecoderConfig::default()
                },
            )),
            audio_decoder: Box::new(FfmpegAudioDecoder::new(
                crate::decoder::FfmpegAudioDecoderConfig {
                    parameters_slot: Some(parameters_slot.clone()),
                    ..crate::decoder::FfmpegAudioDecoderConfig::default()
                },
            )),
            subtitle_decoder: Box::new(FfmpegSubtitleDecoder::with_parameters_slot(
                parameters_slot,
            )),
            audio_sink: Box::new(NullAudioSink),
            renderer: Box::new(NullRenderer),
        }
    }

    #[cfg(all(feature = "ffmpeg", feature = "audio"))]
    /// FFmpeg demux/decode, CPAL output on the default device, and a null
    /// renderer. Decoded audio is resampled to the device rate/channels.
    pub fn ffmpeg_with_cpal_audio_output(
        clock: Arc<MasterClock>,
        output_config: CpalAudioOutputConfig,
    ) -> Result<Self> {
        Self::ffmpeg_with_cpal_audio_output_on_device(None, clock, output_config)
    }

    /// FFmpeg demux/decode, CPAL output on the named device (case-insensitive,
    /// or the system default when `None`), and a null renderer. Decoded audio
    /// is resampled to that device's rate/channels.
    #[cfg(all(feature = "ffmpeg", feature = "audio"))]
    pub fn ffmpeg_with_cpal_audio_output_on_device(
        device_name: Option<&str>,
        clock: Arc<MasterClock>,
        output_config: CpalAudioOutputConfig,
    ) -> Result<Self> {
        let audio_sink = CpalAudioOutputSink::new_on_device(device_name, clock, output_config)?;
        // Decode/resample audio to the device configuration so the sink never
        // rejects chunks on rate or channel mismatch.
        let (device_rate, device_channels) =
            crate::audio::output_stream_config_for_device(device_name)?;
        let parameters_slot = crate::codec_parameters::ParametersSlot::new();
        Ok(Self {
            demuxer: Box::new(FfmpegDemuxer::new(crate::demuxer::FfmpegDemuxerConfig {
                parameters_slot: Some(parameters_slot.clone()),
                ..crate::demuxer::FfmpegDemuxerConfig::default()
            })),
            video_decoder: Box::new(FfmpegVideoDecoder::new(
                crate::decoder::FfmpegVideoDecoderConfig {
                    parameters_slot: Some(parameters_slot.clone()),
                    ..crate::decoder::FfmpegVideoDecoderConfig::default()
                },
            )),
            audio_decoder: Box::new(FfmpegAudioDecoder::new(
                crate::decoder::FfmpegAudioDecoderConfig {
                    target_sample_rate: Some(device_rate),
                    target_channels: Some(device_channels),
                    parameters_slot: Some(parameters_slot.clone()),
                    ..crate::decoder::FfmpegAudioDecoderConfig::default()
                },
            )),
            audio_sink: Box::new(audio_sink),
            subtitle_decoder: Box::new(FfmpegSubtitleDecoder::with_parameters_slot(
                parameters_slot,
            )),
            renderer: Box::new(NullRenderer),
        })
    }
}

struct WorkerHandles {
    engine: JoinHandle<Result<()>>,
    demux: JoinHandle<Result<()>>,
    demux_dispatch: JoinHandle<Result<()>>,
    video_decoder: JoinHandle<Result<()>>,
    audio_decoder: JoinHandle<Result<()>>,
    subtitle_decoder: JoinHandle<Result<()>>,
    audio_sink: JoinHandle<Result<()>>,
    renderer: JoinHandle<Result<()>>,
}

enum DemuxDispatchControl {
    SetSource {
        source_uri: Arc<str>,
        reply_tx: Sender<Result<()>>,
    },
    Flush {
        reply_tx: Sender<Result<()>>,
    },
    Shutdown {
        reply_tx: Sender<Result<()>>,
    },
}

/// Queue depths across the pipeline, snapshot at call time.
///
/// Useful for building buffering UIs or diagnosing throughput stalls; a
/// sustained zero depth on the demuxer queue while playing usually means the
/// source is the bottleneck, while full decoder queues mean decode is.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PipelineStats {
    /// Packets demuxed but not yet dispatched.
    pub demux_packets_queued: usize,
    /// Video packets waiting for the video decoder.
    pub video_packets_queued: usize,
    /// Audio packets waiting for the audio decoder.
    pub audio_packets_queued: usize,
    /// Subtitle packets waiting for the subtitle decoder.
    pub subtitle_packets_queued: usize,
    /// Decoded video frames waiting for the pacing engine.
    pub decoded_video_queued: usize,
    /// Decoded audio chunks waiting for the output sink.
    pub decoded_audio_queued: usize,
    /// Render-ready frames waiting for the presenter.
    pub render_frames_queued: usize,
    /// Demuxed payload bytes observed since the runtime spawned.
    pub source_bytes_read: u64,
    /// Rolling demuxed-bytes rate in bytes/second, when enough traffic has
    /// been observed to estimate one.
    pub source_bytes_per_second: Option<f64>,
}

struct QueueReceivers {
    demux_packets: Receiver<DemuxedPacket>,
    video_packets: Receiver<DemuxedPacket>,
    audio_packets: Receiver<DemuxedPacket>,
    subtitle_packets: Receiver<DemuxedPacket>,
    decoded_video: Receiver<DecodedVideoFrame>,
    decoded_audio: Receiver<DecodedAudioFrame>,
    render_frames: Receiver<RenderFrame>,
}

/// Rolling byte-rate estimate over demuxed packets.
///
/// Observations arrive from the demux dispatch loop; samples closer together
/// than [`ThroughputEstimator::MIN_INTERVAL`] are ignored, and newer estimates
/// are blended with an exponential moving average so short bursts do not
/// dominate.
#[derive(Debug, Default)]
struct ThroughputEstimator {
    last_sample: Option<(f64, u64)>,
    rate_bytes_per_second: Option<f64>,
}

impl ThroughputEstimator {
    /// Shortest interval between samples, in seconds.
    const MIN_INTERVAL: f64 = 0.05;
    /// Weight of a new sample in the moving average.
    const EMA_ALPHA: f64 = 0.3;

    fn observe(&mut self, now_secs: f64, total_bytes: u64) {
        let Some((last_time, last_bytes)) = self.last_sample else {
            self.last_sample = Some((now_secs, total_bytes));
            return;
        };

        let dt = now_secs - last_time;
        if dt < Self::MIN_INTERVAL {
            return;
        }

        let sample = (total_bytes.saturating_sub(last_bytes)) as f64 / dt;
        self.rate_bytes_per_second = Some(match self.rate_bytes_per_second {
            Some(previous) if previous.is_finite() => {
                previous * (1.0 - Self::EMA_ALPHA) + sample * Self::EMA_ALPHA
            }
            _ => sample,
        });
        self.last_sample = Some((now_secs, total_bytes));
    }

    fn rate(&self) -> Option<f64> {
        self.rate_bytes_per_second
            .filter(|rate| rate.is_finite() && *rate > 0.0)
    }
}

/// Shared source-progress state between the demux dispatch loop and the
/// runtime's public accessors.
#[derive(Debug, Default)]
struct SourceThroughput {
    bytes_total: AtomicU64,
    estimator: Mutex<ThroughputEstimator>,
}

impl SourceThroughput {
    fn record(&self, now_secs: f64, payload_len: usize) {
        let total = self
            .bytes_total
            .fetch_add(payload_len as u64, Ordering::Relaxed)
            + payload_len as u64;

        if let Ok(mut estimator) = self.estimator.lock() {
            estimator.observe(now_secs, total);
        }
    }

    fn bytes_total(&self) -> u64 {
        self.bytes_total.load(Ordering::Relaxed)
    }

    fn rate_bytes_per_second(&self) -> Option<f64> {
        match self.estimator.lock() {
            Ok(estimator) => estimator.rate(),
            Err(poisoned) => poisoned.into_inner().rate(),
        }
    }
}

/// Handle to a running playback pipeline.
///
/// Clone-free ownership: commands are sent over channels to dedicated worker
/// threads (demux, decode, render, audio output). Subscribe to
/// [`PlaybackEvent`]s with [`EngineRuntime::subscribe`]; query position and
/// metadata with [`EngineRuntime::position`] / [`EngineRuntime::media_info`].
/// Dropping the runtime shuts the pipeline down.
pub struct EngineRuntime {
    clock: Arc<MasterClock>,
    playback_state: Mutex<PlaybackState>,
    engine_command_tx: Sender<EngineCommand>,
    demux_control_tx: Sender<DemuxControl>,
    demux_dispatch_control_tx: Sender<DemuxDispatchControl>,
    video_decoder_control_tx: Sender<DecoderControl>,
    audio_decoder_control_tx: Sender<DecoderControl>,
    subtitle_decoder_control_tx: Sender<DecoderControl>,
    audio_sink_control_tx: Sender<AudioSinkControl>,
    renderer_control_tx: Sender<RendererControl>,
    event_tx: Sender<PlaybackEvent>,
    event_rx: Receiver<PlaybackEvent>,
    media_info: Arc<Mutex<Option<MediaInfo>>>,
    /// The most recent `load` argument, kept so quality-variant switches can
    /// reuse it (explicit audio/subtitle selections survive a switch; only the
    /// video stream index is rewritten).
    loaded_source: Mutex<Option<MediaSource>>,
    ended: Arc<AtomicBool>,
    /// Monotonic seek generation, stamped onto packets by the demuxer so
    /// decoders can drop stale in-flight packets from before a seek.
    seek_epoch: AtomicU64,
    /// Demuxed source bytes and rolling byte-rate, updated by the dispatch
    /// loop and read by `pipeline_stats`/`source_bytes_read`.
    source_throughput: Arc<SourceThroughput>,
    queue_receivers: Option<QueueReceivers>,
    worker_handles: Option<WorkerHandles>,
}

impl EngineRuntime {
    pub fn spawn(
        clock: Arc<MasterClock>,
        backends: PipelineBackends,
        config: RuntimeConfig,
    ) -> Result<Self> {
        let (engine_ingress, engine_channels, renderer_ingress) = build_pipeline_channels(
            config.command_capacity,
            config.decoded_video_capacity,
            config.renderer_frame_capacity,
        );

        let EventChannels {
            sink_tx,
            pump_rx,
            events_tx,
            events_rx,
            media_info,
            ended,
        } = create_event_channels();
        let event_sink = EventSink::new(sink_tx, media_info.clone());

        // Bridge worker events into the subscriber channel, recording
        // end-of-stream so the stall watchdog can suppress buffering.
        let pump_events_tx = events_tx.clone();
        let pump_ended = ended.clone();
        let _pump = spawn_worker("event-pump", move || {
            run_event_pump(pump_rx, pump_events_tx, pump_ended)
        })?;

        let (demux_control_tx, demux_control_rx) = bounded(config.control_capacity);
        let (demux_dispatch_control_tx, demux_dispatch_control_rx) =
            bounded(config.control_capacity);
        let (video_decoder_control_tx, video_decoder_control_rx) = bounded(config.control_capacity);
        let (audio_decoder_control_tx, audio_decoder_control_rx) = bounded(config.control_capacity);
        let (subtitle_decoder_control_tx, subtitle_decoder_control_rx) =
            bounded(config.control_capacity);
        let (audio_sink_control_tx, audio_sink_control_rx) = bounded(config.control_capacity);
        let (renderer_control_tx, renderer_control_rx) = bounded(config.control_capacity);

        let (demux_packet_tx, demux_packet_rx) =
            bounded::<DemuxedPacket>(config.demux_packet_capacity);
        let (video_packet_tx, video_packet_rx) =
            bounded::<DemuxedPacket>(config.demux_packet_capacity);
        let (audio_packet_tx, audio_packet_rx) =
            bounded::<DemuxedPacket>(config.demux_packet_capacity);
        let (subtitle_packet_tx, subtitle_packet_rx) =
            bounded::<DemuxedPacket>(config.demux_packet_capacity);
        let (decoded_audio_tx, decoded_audio_rx) = bounded(config.decoded_audio_capacity);
        let source_throughput = Arc::new(SourceThroughput::default());

        // Receiver clones for pipeline_stats(); the originals are consumed by
        // their workers.
        let queue_receivers = QueueReceivers {
            demux_packets: demux_packet_rx.clone(),
            video_packets: video_packet_rx.clone(),
            audio_packets: audio_packet_rx.clone(),
            subtitle_packets: subtitle_packet_rx.clone(),
            decoded_video: engine_channels.decoded_video_rx.clone(),
            decoded_audio: decoded_audio_rx.clone(),
            render_frames: renderer_ingress.video_rx.clone(),
        };

        let demuxer = backends.demuxer;
        let demux_sink = event_sink.clone();
        let demux_thread = spawn_worker_with_events("demux-worker", &events_tx, move || {
            demuxer.run(demux_control_rx, demux_packet_tx, demux_sink)
        })?;

        let dispatch_throughput = source_throughput.clone();
        let demux_dispatch_thread =
            spawn_worker_with_events("demux-dispatch-worker", &events_tx, move || {
                let start = Instant::now();
                run_demux_dispatch_loop(
                    demux_packet_rx,
                    video_packet_tx,
                    audio_packet_tx,
                    subtitle_packet_tx,
                    demux_dispatch_control_rx,
                    dispatch_throughput,
                    start,
                )
            })?;

        let video_decoder = backends.video_decoder;
        let decoder_frame_tx = engine_ingress.decoder_video_tx.clone();
        let video_decoder_thread =
            spawn_worker_with_events("video-decoder-worker", &events_tx, move || {
                video_decoder.run(video_packet_rx, video_decoder_control_rx, decoder_frame_tx)
            })?;

        let audio_decoder = backends.audio_decoder;
        let audio_decoder_thread =
            spawn_worker_with_events("audio-decoder-worker", &events_tx, move || {
                audio_decoder.run(audio_packet_rx, audio_decoder_control_rx, decoded_audio_tx)
            })?;

        let subtitle_decoder = backends.subtitle_decoder;
        let subtitle_decoder_thread =
            spawn_worker_with_events("subtitle-decoder-worker", &events_tx, move || {
                subtitle_decoder.run(subtitle_packet_rx, subtitle_decoder_control_rx, event_sink)
            })?;

        let audio_sink = backends.audio_sink;
        let audio_sink_thread =
            spawn_worker_with_events("audio-sink-worker", &events_tx, move || {
                run_audio_sink_loop(
                    audio_sink,
                    decoded_audio_rx,
                    audio_sink_control_rx,
                    config.audio_sink_idle_wait,
                )
            })?;

        let renderer = backends.renderer;
        let renderer_thread = spawn_worker_with_events("renderer-worker", &events_tx, move || {
            run_renderer_loop(
                renderer,
                renderer_ingress.video_rx,
                renderer_control_rx,
                config.renderer_idle_wait,
            )
        })?;

        let engine_clock = clock.clone();
        let engine_tick_wait = config.engine_tick_wait;
        let buffering_threshold = config.buffering_stall_threshold;
        let engine_ended = ended.clone();
        let buffer_events = events_tx.clone();
        let engine_thread = spawn_worker_with_events("engine-worker", &events_tx, move || {
            let mut engine = PlaybackEngine::new(engine_clock, engine_channels);
            let mut last_activity: Option<Instant> = None;
            let mut buffering = false;

            loop {
                match engine.tick(engine_tick_wait)? {
                    EngineTick::ShutdownRequested => return Ok(()),
                    EngineTick::Pacing { delay } => {
                        // A frame is in hand and the clock is just waiting for
                        // its presentation time, so this is not a stall even
                        // when the source has long VFR gaps.
                        last_activity = Some(Instant::now());
                        if buffering {
                            buffering = false;
                            let _ =
                                buffer_events.send(PlaybackEvent::Buffering { buffering: false });
                        }
                        thread::sleep(delay.min(engine_tick_wait));
                    }
                    EngineTick::Wait(delay) => thread::sleep(delay.min(engine_tick_wait)),
                    EngineTick::Idle => {}
                    EngineTick::StateChanged { to, .. } => {
                        // Any transition into Playing resets the stall timer.
                        if to == PlaybackState::Playing {
                            last_activity = Some(Instant::now());
                        }
                    }
                    EngineTick::FrameQueued { .. } => {
                        last_activity = Some(Instant::now());
                        if buffering {
                            buffering = false;
                            let _ =
                                buffer_events.send(PlaybackEvent::Buffering { buffering: false });
                        }
                    }
                    EngineTick::FrameDropped { .. } => {
                        // Late frames still prove the pipeline is producing.
                        last_activity = Some(Instant::now());
                        if buffering {
                            buffering = false;
                            let _ =
                                buffer_events.send(PlaybackEvent::Buffering { buffering: false });
                        }
                    }
                }

                // Stall watchdog: while playing on a live source, flag long
                // gaps without frame production as buffering.
                if !engine_ended.load(Ordering::Acquire)
                    && engine.state() == PlaybackState::Playing
                    && !buffering
                {
                    if let Some(last) = last_activity {
                        if last.elapsed() >= buffering_threshold {
                            buffering = true;
                            let _ =
                                buffer_events.send(PlaybackEvent::Buffering { buffering: true });
                        }
                    }
                }
            }
        })?;

        Ok(Self {
            clock,
            playback_state: Mutex::new(PlaybackState::Idle),
            engine_command_tx: engine_ingress.command_tx,
            demux_control_tx,
            demux_dispatch_control_tx,
            video_decoder_control_tx,
            audio_decoder_control_tx,
            subtitle_decoder_control_tx,
            audio_sink_control_tx,
            renderer_control_tx,
            event_tx: events_tx,
            event_rx: events_rx,
            media_info,
            loaded_source: Mutex::new(None),
            ended,
            seek_epoch: AtomicU64::new(0),
            source_throughput,
            queue_receivers: Some(queue_receivers),
            worker_handles: Some(WorkerHandles {
                engine: engine_thread,
                demux: demux_thread,
                demux_dispatch: demux_dispatch_thread,
                video_decoder: video_decoder_thread,
                audio_decoder: audio_decoder_thread,
                subtitle_decoder: subtitle_decoder_thread,
                audio_sink: audio_sink_thread,
                renderer: renderer_thread,
            }),
        })
    }

    /// The master clock shared with the audio output; drives A/V pacing.
    pub fn clock(&self) -> &Arc<MasterClock> {
        &self.clock
    }

    /// Removes decoded frames of a previous source after a load's decoder
    /// flushes. Uses the stats receiver clone: crossbeam receivers share one
    /// channel, so this drains exactly what the engine would consume.
    fn drain_decoded_video(&self) {
        if let Some(q) = self.queue_receivers.as_ref() {
            while q.decoded_video.try_recv().is_ok() {}
        }
    }

    /// Subscribes to asynchronous playback events.
    ///
    /// Returns a clone of the shared receiver; every event is consumed by
    /// exactly one subscriber.
    pub fn subscribe(&self) -> Receiver<PlaybackEvent> {
        self.event_rx.clone()
    }

    /// Latest probed metadata for the loaded source, if any.
    pub fn media_info(&self) -> Option<MediaInfo> {
        match self.media_info.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Current playback position on the media timeline.
    pub fn position(&self) -> MediaTime {
        self.clock.current_pts()
    }

    /// Mirrored playback state, updated on every successful command.
    pub fn playback_state(&self) -> PlaybackState {
        match self.playback_state.lock() {
            Ok(state) => *state,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    /// Snapshot of pipeline queue depths.
    pub fn pipeline_stats(&self) -> PipelineStats {
        let Some(q) = self.queue_receivers.as_ref() else {
            return PipelineStats::default();
        };
        PipelineStats {
            demux_packets_queued: q.demux_packets.len(),
            video_packets_queued: q.video_packets.len(),
            audio_packets_queued: q.audio_packets.len(),
            subtitle_packets_queued: q.subtitle_packets.len(),
            decoded_video_queued: q.decoded_video.len(),
            decoded_audio_queued: q.decoded_audio.len(),
            render_frames_queued: q.render_frames.len(),
            source_bytes_read: self.source_throughput.bytes_total(),
            source_bytes_per_second: self.source_throughput.rate_bytes_per_second(),
        }
    }

    /// Total demuxed source payload bytes observed since the runtime spawned,
    /// across all loaded sources.
    pub fn source_bytes_read(&self) -> u64 {
        self.source_throughput.bytes_total()
    }

    /// Rolling estimate of demuxed bytes per second, when enough traffic has
    /// been observed to fill the first estimation window. `None` before any
    /// packets (or while the source is stalled).
    pub fn source_throughput_bytes_per_sec(&self) -> Option<f64> {
        self.source_throughput.rate_bytes_per_second()
    }

    /// Sets output gain in `[0.0, 1.0]`.
    pub fn set_volume(&self, volume: f32) -> Result<()> {
        self.send_audio_sink(AudioSinkControl::SetVolume {
            volume: volume.clamp(0.0, 1.0),
        })
    }

    /// Mutes or unmutes output without changing the stored gain.
    pub fn set_muted(&self, muted: bool) -> Result<()> {
        self.send_audio_sink(AudioSinkControl::SetMuted { muted })
    }

    /// Sets the wall-clock playback rate. Note: when the CPAL audio sink is
    /// active, the audio clock drives pacing, so this only affects silent
    /// playback.
    pub fn set_playback_rate(&self, rate: f32) -> Result<()> {
        self.clock.set_playback_rate(rate)
    }

    /// Loads a source. Returns immediately; open failures arrive as
    /// [PlaybackEvent::LoadFailed] and metadata as [PlaybackEvent::SourceInfo].
    pub fn load(&self, source: MediaSource) -> Result<()> {
        let source_uri: Arc<str> = Arc::from(source.uri.as_str());
        self.ended.store(false, Ordering::Release);
        if let Ok(mut slot) = self.loaded_source.lock() {
            *slot = Some(source.clone());
        }

        self.dispatch_engine_command(EngineCommand::Load {
            source: source.clone(),
        })?;
        self.set_demux_dispatch_source(source_uri.clone())?;
        self.send_video_decoder(DecoderControl::SetSource {
            source_uri: source_uri.clone(),
        })?;
        self.send_audio_decoder(DecoderControl::SetSource {
            source_uri: source_uri.clone(),
        })?;
        self.send_subtitle_decoder(DecoderControl::SetSource { source_uri })?;
        self.flush_video_decoder()?;
        self.flush_audio_decoder()?;
        self.flush_subtitle_decoder()?;
        self.flush_audio_sink()?;
        // Drain frames of the previous source AFTER the decoder flushes and
        // BEFORE the demuxer is told to load: every stage is idle here, so
        // nothing new can arrive and the drain cannot race the pipeline. A
        // drain from the engine's async `Load` handling would do exactly
        // that — it can run after a fast-following `play` has already fed
        // new-source frames into the channel.
        self.drain_decoded_video();
        self.send_demux(DemuxControl::Load { source })?;
        Ok(())
    }

    /// Starts or resumes playback.
    pub fn play(&self) -> Result<()> {
        self.ended.store(false, Ordering::Release);
        self.dispatch_engine_command(EngineCommand::Play)?;
        self.send_demux(DemuxControl::Play)?;
        Ok(())
    }

    /// Pauses playback and stops pending audio output.
    pub fn pause(&self) -> Result<()> {
        self.dispatch_engine_command(EngineCommand::Pause)?;
        self.send_demux(DemuxControl::Pause)?;
        // Stop audible tail: the CPAL stream keeps draining otherwise.
        self.flush_audio_sink()?;
        Ok(())
    }

    /// Seeks to `target` (microseconds), clamped into the content timeline,
    /// and restores the playing/paused state afterwards.
    ///
    /// `resume_playing` is only a hint: a play/pause command issued while
    /// this seek was in flight wins over it.
    pub fn seek(&self, target: MediaTime, resume_playing: bool) -> Result<()> {
        // Clamp into the content timeline. Sources with a nonzero start
        // time (MPEG-TS, edit lists) or an audio-only lead-in never produce
        // video frames before their video stream's first packet, so an
        // unclamped target used to leave the engine dropping every frame as
        // "not near the seek target" for the full settle window.
        let mut target = target;
        if let Some(info) = self.media_info() {
            if let Some(start) = info.start_time() {
                target = target.max(start);
            }
            if let Some(video_start) = info.video_start() {
                target = target.max(video_start);
            }
            if let Some(duration) = info.duration().filter(|d| d.as_micros() > 0) {
                target = target.min(duration);
            }
        }

        self.ended.store(false, Ordering::Release);
        // Validate the state transition before arming anything: a rejected
        // seek (e.g. from Idle) must not leave the decoders armed with a
        // seek epoch that later packets can never satisfy.
        self.dispatch_engine_command(EngineCommand::Seek { target })?;
        // Arm the decoders first so stale packets already in flight are
        // dropped as soon as they arrive, then hand the epoch to the
        // demuxer, which stamps everything it reads from now on with it.
        let epoch = self.seek_epoch.fetch_add(1, Ordering::Relaxed) + 1;
        self.send_video_decoder(DecoderControl::SetSeekEpoch { epoch })?;
        self.send_audio_decoder(DecoderControl::SetSeekEpoch { epoch })?;
        self.send_subtitle_decoder(DecoderControl::SetSeekEpoch { epoch })?;
        self.send_demux(DemuxControl::Seek { target, epoch })?;
        // The demuxer holds packets until `ResumeAfterSeek`, so this flush
        // chain always operates on a quiet pipeline: no post-seek packet can
        // race the flushes and lose the keyframe the decoders need.
        let seek_result = self.run_seek_flushes(target, resume_playing);
        if seek_result.is_err() {
            // A failed flush must never leave the demuxer holding packets:
            // from here on that would freeze playback permanently with no
            // path to recovery. Release the hold so the pipeline keeps
            // flowing from wherever the demuxer actually is; the epoch
            // filters drop whatever is stale. Park the engine on a defined
            // state as well, because the mirror would otherwise be stuck in
            // `Seeking` and reject every later command.
            let _ = self.send_demux(DemuxControl::ResumeAfterSeek);
            let _ = self.dispatch_engine_command(EngineCommand::Pause);
            let _ = self.send_demux(DemuxControl::Pause);
            return seek_result;
        }
        self.send_demux(DemuxControl::ResumeAfterSeek)?;
        self.send_event(PlaybackEvent::Seeked { target });
        Ok(())
    }

    /// Switches the quality variant of a loaded adaptive source (HLS master
    /// playlist). The variant list comes from the last probed
    /// [`MediaInfo::variants`]; switching reloads the same master with the
    /// variant's video stream selected and seeks back to the current position,
    /// reusing the standard load/seek flush chain, so decoders rebuild their
    /// contexts and no stale frames survive.
    ///
    /// Switching to the already-active variant is a no-op. Emits
    /// [`PlaybackEvent::VariantSwitched`]; the follow-up
    /// [`PlaybackEvent::SourceInfo`] carries the refreshed
    /// [`MediaInfo::active_variant`].
    pub fn switch_variant(&self, index: usize) -> Result<()> {
        let Some(info) = self.media_info() else {
            return Err(EngineError::Backend {
                component: "engine",
                message: "cannot switch variants: no source is loaded".to_string(),
            });
        };
        let Some(variant) = info.variants.get(index) else {
            return Err(EngineError::Backend {
                component: "engine",
                message: format!(
                    "cannot switch variants: index {index} is out of range ({} variants)",
                    info.variants.len()
                ),
            });
        };
        if info.active_variant == Some(index) {
            return Ok(());
        }

        let mut source = self
            .loaded_source
            .lock()
            .map(|slot| {
                slot.clone().unwrap_or_else(|| MediaSource::new(info.source_uri.clone()))
            })
            .unwrap_or_else(|_| MediaSource::new(info.source_uri.clone()));
        source.uri = info.source_uri.clone();
        source.stream_selection.video = Some(variant.stream_index);

        let was_playing = self.playback_state() == PlaybackState::Playing;
        let position = self.position();

        // `load` parks the state machine in `Loading`, from which `Seek` is
        // rejected; `play` first moves it to `Playing` so the seek below is
        // valid regardless of whether playback was active. The seek's epoch
        // filtering drops the brief burst of start-of-stream packets.
        self.load(source)?;
        self.play()?;
        self.send_event(PlaybackEvent::VariantSwitched {
            from: info.active_variant,
            to: index,
        });
        self.seek(position, was_playing)?;
        Ok(())
    }

    /// Flushes the downstream pipeline for an armed seek and restores the
    /// play/pause state. The demuxer is holding packets for the duration.
    fn run_seek_flushes(&self, target: MediaTime, resume_playing: bool) -> Result<()> {
        self.flush_demux_dispatch()?;
        self.flush_video_decoder()?;
        // Drain the decoded-video channel now that the decoder contexts are
        // flushed: frames decoded from pre-seek packets that were already
        // queued ahead of the flush would otherwise reach the engine after
        // the seek, pass the settle filter (they sit at or past the target),
        // and park pacing for the whole clock gap they span — freezing the
        // picture on every backward scrub (and starving audio through demux
        // backpressure) until a forward seek recovers. Nothing new can arrive
        // while this drain runs: the demuxer is holding packets and the
        // engine is parked in `Seeking`, which is why `load`'s drain cannot
        // be reused verbatim — it relies on the same idle-pipeline argument.
        self.drain_decoded_video();
        self.flush_audio_decoder()?;
        self.flush_subtitle_decoder()?;
        self.flush_audio_sink()?;
        // Re-assert the anchor now that every stale audio sample is gone:
        // until the ring flush reached the callback, it kept re-anchoring
        // the clock from pre-seek audio, which would leave the clock at the
        // old position (backward seeks then classify every new frame as
        // late and the picture freezes).
        self.clock.seek(target);
        // Restore the play/pause state before releasing the demuxer hold, so
        // post-seek packets are only emitted once the engine state is final.
        // A play/pause command issued while this seek was in flight wins
        // over the caller's hint.
        let resume = match self.playback_state() {
            PlaybackState::Playing => true,
            PlaybackState::Paused => false,
            _ => resume_playing,
        };
        if resume {
            self.dispatch_engine_command(EngineCommand::Play)?;
            self.send_demux(DemuxControl::Play)?;
        } else {
            self.dispatch_engine_command(EngineCommand::Pause)?;
            self.send_demux(DemuxControl::Pause)?;
        }
        Ok(())
    }

    /// Stops playback, rewinds to the start, and flushes the pipeline.
    pub fn stop(&self) -> Result<()> {
        self.dispatch_engine_command(EngineCommand::Stop)?;
        self.send_demux(DemuxControl::Stop)?;
        self.flush_demux_dispatch()?;
        self.flush_video_decoder()?;
        self.flush_audio_decoder()?;
        self.flush_subtitle_decoder()?;
        self.flush_audio_sink()?;
        // Same stale-audio re-anchor hazard as in `seek`.
        self.clock.seek(MediaTime::ZERO);
        Ok(())
    }

    /// Shuts down every worker and joins the threads. Idempotent.
    pub fn shutdown(&mut self) -> Result<()> {
        if self.worker_handles.is_none() {
            return Ok(());
        }

        // Drop the receiver clones used for `pipeline_stats()`. They keep the
        // bounded channels "connected", so a worker blocked on a full channel
        // would otherwise never observe the disconnect and never unwind.
        self.queue_receivers.take();

        let _ = self.send_engine(EngineCommand::Shutdown);

        let Some(worker_handles) = self.worker_handles.take() else {
            return Ok(());
        };

        let mut first_error = None;

        // Signal every worker before joining any of them. This lets a worker
        // parked on a full channel unwind (its consumer exits and drops the
        // receiver) instead of deadlocking shutdown.
        let _ = self.send_renderer(RendererControl::Shutdown);
        let _ = self.send_audio_sink(AudioSinkControl::Shutdown);
        let _ = self.send_video_decoder(DecoderControl::Shutdown);
        let _ = self.send_audio_decoder(DecoderControl::Shutdown);
        let _ = self.send_subtitle_decoder(DecoderControl::Shutdown);
        let _ = self.shutdown_demux_dispatch();
        let _ = self.send_demux(DemuxControl::Shutdown);

        collect_join(
            "engine-worker",
            worker_handles.engine.join(),
            &mut first_error,
        );

        collect_join(
            "renderer-worker",
            worker_handles.renderer.join(),
            &mut first_error,
        );
        collect_join(
            "audio-sink-worker",
            worker_handles.audio_sink.join(),
            &mut first_error,
        );
        collect_join(
            "video-decoder-worker",
            worker_handles.video_decoder.join(),
            &mut first_error,
        );
        collect_join(
            "audio-decoder-worker",
            worker_handles.audio_decoder.join(),
            &mut first_error,
        );
        collect_join(
            "subtitle-decoder-worker",
            worker_handles.subtitle_decoder.join(),
            &mut first_error,
        );
        collect_join(
            "demux-dispatch-worker",
            worker_handles.demux_dispatch.join(),
            &mut first_error,
        );
        collect_join(
            "demux-worker",
            worker_handles.demux.join(),
            &mut first_error,
        );

        if let Some(err) = first_error {
            return Err(err);
        }

        Ok(())
    }

    fn send_engine(&self, command: EngineCommand) -> Result<()> {
        self.engine_command_tx
            .send(command)
            .map_err(|_| EngineError::ChannelDisconnected {
                channel: "engine command channel",
            })
    }

    fn dispatch_engine_command(&self, command: EngineCommand) -> Result<()> {
        let mut playback_state = match self.playback_state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        let from = *playback_state;
        let next_state = playback_state.transition(&command)?;
        self.send_engine(command)?;
        if from != next_state {
            self.send_event(PlaybackEvent::StateChanged {
                from,
                to: next_state,
            });
        }
        *playback_state = next_state;
        Ok(())
    }

    fn send_event(&self, event: PlaybackEvent) {
        let _ = self.event_tx.send(event);
    }

    fn send_demux(&self, command: DemuxControl) -> Result<()> {
        self.demux_control_tx
            .send(command)
            .map_err(|_| EngineError::ChannelDisconnected {
                channel: "demux control channel",
            })
    }

    fn set_demux_dispatch_source(&self, source_uri: Arc<str>) -> Result<()> {
        let (reply_tx, reply_rx) = bounded(1);
        self.demux_dispatch_control_tx
            .send(DemuxDispatchControl::SetSource {
                source_uri,
                reply_tx,
            })
            .map_err(|_| EngineError::ChannelDisconnected {
                channel: "demux dispatch control channel",
            })?;

        wait_for_flush_reply(reply_rx, "demux dispatch control")
    }

    fn flush_demux_dispatch(&self) -> Result<()> {
        let (reply_tx, reply_rx) = bounded(1);
        self.demux_dispatch_control_tx
            .send(DemuxDispatchControl::Flush { reply_tx })
            .map_err(|_| EngineError::ChannelDisconnected {
                channel: "demux dispatch control channel",
            })?;

        wait_for_flush_reply(reply_rx, "demux dispatch control")
    }

    fn shutdown_demux_dispatch(&self) -> Result<()> {
        let (reply_tx, reply_rx) = bounded(1);
        self.demux_dispatch_control_tx
            .send(DemuxDispatchControl::Shutdown { reply_tx })
            .map_err(|_| EngineError::ChannelDisconnected {
                channel: "demux dispatch control channel",
            })?;

        wait_for_flush_reply(reply_rx, "demux dispatch control")
    }

    fn send_video_decoder(&self, command: DecoderControl) -> Result<()> {
        self.video_decoder_control_tx
            .send(command)
            .map_err(|_| EngineError::ChannelDisconnected {
                channel: "video decoder control channel",
            })
    }

    fn send_audio_decoder(&self, command: DecoderControl) -> Result<()> {
        self.audio_decoder_control_tx
            .send(command)
            .map_err(|_| EngineError::ChannelDisconnected {
                channel: "audio decoder control channel",
            })
    }

    fn send_subtitle_decoder(&self, command: DecoderControl) -> Result<()> {
        self.subtitle_decoder_control_tx.send(command).map_err(|_| {
            EngineError::ChannelDisconnected {
                channel: "subtitle decoder control channel",
            }
        })
    }

    fn send_audio_sink(&self, command: AudioSinkControl) -> Result<()> {
        self.audio_sink_control_tx
            .send(command)
            .map_err(|_| EngineError::ChannelDisconnected {
                channel: "audio sink control channel",
            })
    }

    fn flush_video_decoder(&self) -> Result<()> {
        let (reply_tx, reply_rx) = bounded(1);
        self.send_video_decoder(DecoderControl::FlushAndSync { reply_tx })?;
        wait_for_flush_reply(reply_rx, "video decoder control")
    }

    fn flush_audio_decoder(&self) -> Result<()> {
        let (reply_tx, reply_rx) = bounded(1);
        self.send_audio_decoder(DecoderControl::FlushAndSync { reply_tx })?;
        wait_for_flush_reply(reply_rx, "audio decoder control")
    }

    fn flush_subtitle_decoder(&self) -> Result<()> {
        let (reply_tx, reply_rx) = bounded(1);
        self.send_subtitle_decoder(DecoderControl::FlushAndSync { reply_tx })?;
        wait_for_flush_reply(reply_rx, "subtitle decoder control")
    }

    fn flush_audio_sink(&self) -> Result<()> {
        let (reply_tx, reply_rx) = bounded(1);
        self.send_audio_sink(AudioSinkControl::FlushAndSync { reply_tx })?;
        wait_for_flush_reply(reply_rx, "audio sink control")
    }

    fn send_renderer(&self, command: RendererControl) -> Result<()> {
        self.renderer_control_tx
            .send(command)
            .map_err(|_| EngineError::ChannelDisconnected {
                channel: "renderer control channel",
            })
    }
}

/// Upper bound for a blocking flush round-trip issued from the caller's
/// thread (the winit event loop in the windowed player). Workers answer
/// promptly now that they supervise their control channels while backpressure
/// would otherwise park them; the timeout only converts a genuinely wedged
/// pipeline into a failed command instead of a frozen event loop.
const FLUSH_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

fn wait_for_flush_reply(reply_rx: Receiver<Result<()>>, channel: &'static str) -> Result<()> {
    match reply_rx.recv_timeout(FLUSH_REPLY_TIMEOUT) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(EngineError::Backend {
            component: "engine-runtime",
            message: format!("timed out waiting for {channel} flush reply"),
        }),
        Err(RecvTimeoutError::Disconnected) => Err(EngineError::ChannelDisconnected { channel }),
    }
}

impl Drop for EngineRuntime {
    fn drop(&mut self) {
        if self.worker_handles.is_some() {
            if let Err(err) = self.shutdown() {
                eprintln!("engine runtime shutdown in Drop failed: {err}");
            }
        }
    }
}

fn spawn_worker(
    worker: &'static str,
    f: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<JoinHandle<Result<()>>> {
    thread::Builder::new()
        .name(worker.to_string())
        .spawn(move || {
            // A panicking worker would otherwise die silently mid-playback;
            // convert the panic into an error so it is visible at join time
            // (and, for event-wired workers, as a live WorkerError event).
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
                Ok(result) => result,
                Err(payload) => Err(worker_panic_error(worker, payload)),
            }
        })
        .map_err(|err| EngineError::ThreadSpawn {
            worker,
            reason: err.to_string(),
        })
}

fn worker_panic_error(worker: &'static str, payload: Box<dyn std::any::Any + Send>) -> EngineError {
    let message = if let Some(text) = payload.downcast_ref::<&'static str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic payload".to_string()
    };

    EngineError::WorkerFailed {
        worker,
        reason: format!("panicked: {message}"),
    }
}

/// Spawns a worker that reports mid-playback failures - including panics - as
/// [`PlaybackEvent::WorkerError`] before propagating the error for join-time
/// collection.
fn spawn_worker_with_events(
    worker: &'static str,
    events: &Sender<PlaybackEvent>,
    f: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<JoinHandle<Result<()>>> {
    let event_tx = events.clone();
    spawn_worker(worker, move || {
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(result) => result,
            Err(payload) => Err(worker_panic_error(worker, payload)),
        };

        if let Err(err) = &result {
            let _ = event_tx.send(PlaybackEvent::WorkerError {
                worker,
                message: err.to_string(),
            });
        }

        result
    })
}

fn collect_join(
    worker: &'static str,
    join_result: thread::Result<Result<()>>,
    first_error: &mut Option<EngineError>,
) {
    let join_error = match join_result {
        Ok(Ok(())) => None,
        Ok(Err(EngineError::ChannelDisconnected { .. })) => None,
        Ok(Err(err)) => Some(EngineError::WorkerFailed {
            worker,
            reason: err.to_string(),
        }),
        Err(_) => Some(EngineError::ThreadPanicked { worker }),
    };

    if first_error.is_none() {
        *first_error = join_error;
    }
}

#[allow(clippy::too_many_arguments)]
fn run_demux_dispatch_loop(
    packet_rx: Receiver<DemuxedPacket>,
    video_packet_tx: Sender<DemuxedPacket>,
    audio_packet_tx: Sender<DemuxedPacket>,
    subtitle_packet_tx: Sender<DemuxedPacket>,
    control_rx: Receiver<DemuxDispatchControl>,
    source_throughput: Arc<SourceThroughput>,
    start: Instant,
) -> Result<()> {
    let mut current_source: Option<Arc<str>> = None;
    // A crashed or stopped demuxer disconnects the packet channel, but the
    // runtime still needs control round-trips (source switches, shutdown
    // replies) answered until it explicitly shuts this worker down.
    let mut packets_open = true;

    loop {
        if packets_open {
            select! {
                recv(control_rx) -> control => {
                    match control {
                        Ok(control) => {
                            if matches!(
                                apply_dispatch_control(control, &mut current_source, &packet_rx),
                                DispatchControlOutcome::Shutdown
                            ) {
                                return Ok(());
                            }
                        }
                        Err(_) => return Ok(()),
                    }
                }
                recv(packet_rx) -> packet => {
                    let packet = match packet {
                        Ok(packet) => packet,
                        Err(_) => {
                            packets_open = false;
                            continue;
                        }
                    };

                    source_throughput
                        .record(start.elapsed().as_secs_f64(), packet.payload.len());

                    let packet_tx = match packet.stream_kind {
                        crate::core::StreamKind::Video => &video_packet_tx,
                        crate::core::StreamKind::Audio => &audio_packet_tx,
                        crate::core::StreamKind::Subtitle => &subtitle_packet_tx,
                    };

                    if forward_dispatch_packet(
                        packet_tx,
                        packet,
                        &mut current_source,
                        &packet_rx,
                        &control_rx,
                    )? {
                        return Ok(());
                    }
                }
            }
        } else {
            match control_rx.recv() {
                Ok(control) => {
                    if matches!(
                        apply_dispatch_control(control, &mut current_source, &packet_rx),
                        DispatchControlOutcome::Shutdown
                    ) {
                        return Ok(());
                    }
                }
                Err(_) => return Ok(()),
            }
        }
    }
}

enum DispatchControlOutcome {
    DropInFlight,
    Shutdown,
}

fn forward_dispatch_packet(
    packet_tx: &Sender<DemuxedPacket>,
    mut packet: DemuxedPacket,
    current_source: &mut Option<Arc<str>>,
    packet_rx: &Receiver<DemuxedPacket>,
    control_rx: &Receiver<DemuxDispatchControl>,
) -> Result<bool> {
    loop {
        match control_rx.try_recv() {
            Ok(control) => match apply_dispatch_control(control, current_source, packet_rx) {
                DispatchControlOutcome::DropInFlight => return Ok(false),
                DispatchControlOutcome::Shutdown => return Ok(true),
            },
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return Ok(true),
        }

        if let Some(source_uri) = current_source.as_ref() {
            if packet.source_uri.as_ref() != source_uri.as_ref() {
                return Ok(false);
            }
        }

        match packet_tx.send_timeout(packet, Duration::from_millis(2)) {
            Ok(()) => return Ok(false),
            Err(crossbeam_channel::SendTimeoutError::Timeout(returned)) => packet = returned,
            Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return Ok(false),
        }
    }
}

fn apply_dispatch_control(
    control: DemuxDispatchControl,
    current_source: &mut Option<Arc<str>>,
    packet_rx: &Receiver<DemuxedPacket>,
) -> DispatchControlOutcome {
    match control {
        DemuxDispatchControl::SetSource {
            source_uri,
            reply_tx,
        } => {
            *current_source = Some(source_uri);
            drain_demux_packets(packet_rx);
            let _ = reply_tx.send(Ok(()));
            DispatchControlOutcome::DropInFlight
        }
        DemuxDispatchControl::Flush { reply_tx } => {
            drain_demux_packets(packet_rx);
            let _ = reply_tx.send(Ok(()));
            DispatchControlOutcome::DropInFlight
        }
        DemuxDispatchControl::Shutdown { reply_tx } => {
            drain_demux_packets(packet_rx);
            let _ = reply_tx.send(Ok(()));
            DispatchControlOutcome::Shutdown
        }
    }
}

fn drain_demux_packets(packet_rx: &Receiver<DemuxedPacket>) {
    while packet_rx.try_recv().is_ok() {}
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, thread, time::Duration};

    use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};

    use crate::{
        audio::{AudioFrameSink, NullAudioSink},
        clock::{ClockConfig, MasterClock},
        core::{ColorRange, ColorSpace, ColorTransfer, MediaTime, StreamKind, VideoPixelFormat},
        decoder::{
            AudioDecoderWorker, DecodedAudioFrame, DecodedVideoFrame, DecoderControl,
            NoopAudioDecoder, NoopSubtitleDecoder, NoopVideoDecoder, VideoDecoderWorker,
            VideoPlane, VideoPlanes,
        },
        demuxer::{DemuxControl, DemuxedPacket, DemuxerWorker, MediaSource, NoopDemuxer},
        error::{EngineError, Result},
        events::{EventSink, PlaybackEvent},
        renderer::{NullRenderer, RenderFrame, VideoRenderer},
    };

    use super::{
        EngineRuntime, PipelineBackends, PipelineStats, RuntimeConfig, ThroughputEstimator,
    };

    #[derive(Debug, Default)]
    struct ProbeDemuxer;

    impl DemuxerWorker for ProbeDemuxer {
        fn run(
            self: Box<Self>,
            control_rx: Receiver<DemuxControl>,
            packet_tx: Sender<DemuxedPacket>,
            _event_sink: EventSink,
        ) -> Result<()> {
            let _ = self;
            let mut current_source: Option<Arc<str>> = None;
            let mut previous_source: Option<Arc<str>> = None;

            loop {
                match control_rx.recv() {
                    Ok(DemuxControl::Load { source }) => {
                        previous_source = current_source.take();
                        current_source = Some(Arc::from(source.uri));
                    }
                    Ok(DemuxControl::Play) => {
                        let Some(source_uri) = current_source.clone() else {
                            continue;
                        };

                        if let Some(stale_source) = previous_source.take() {
                            let stale_video_packet = DemuxedPacket {
                                base: crate::core::Base::new(),
                                source_uri: stale_source,
                                stream_kind: StreamKind::Video,
                                stream_index: 0,
                                pts: Some(MediaTime::from_millis(111)),
                                dts: Some(MediaTime::from_millis(111)),
                                duration: Some(Duration::from_millis(33)),
                                payload: vec![0_u8; 64],
                                seek_epoch: 0,
                            };
                            packet_tx.send(stale_video_packet).map_err(|_| {
                                EngineError::ChannelDisconnected {
                                    channel: "demux -> decoder stale video packet channel",
                                }
                            })?;
                        }

                        let base_pts = if source_uri.as_ref() == "memory://sample-b" {
                            MediaTime::from_millis(500)
                        } else {
                            MediaTime::ZERO
                        };

                        let video_packet = DemuxedPacket {
                            base: crate::core::Base::new(),
                            source_uri: source_uri.clone(),
                            stream_kind: StreamKind::Video,
                            stream_index: 0,
                            pts: Some(base_pts),
                            dts: Some(base_pts),
                            duration: Some(Duration::from_millis(33)),
                            payload: vec![0_u8; 64],
                            seek_epoch: 0,
                        };
                        packet_tx.send(video_packet).map_err(|_| {
                            EngineError::ChannelDisconnected {
                                channel: "demux -> decoder video packet channel",
                            }
                        })?;

                        let audio_packet = DemuxedPacket {
                            base: crate::core::Base::new(),
                            source_uri,
                            stream_kind: StreamKind::Audio,
                            stream_index: 1,
                            pts: Some(base_pts),
                            dts: Some(base_pts),
                            duration: Some(Duration::from_millis(10)),
                            payload: vec![0_u8; 64],
                            seek_epoch: 0,
                        };
                        packet_tx.send(audio_packet).map_err(|_| {
                            EngineError::ChannelDisconnected {
                                channel: "demux -> decoder audio packet channel",
                            }
                        })?;
                    }
                    Ok(DemuxControl::Shutdown) => return Ok(()),
                    Ok(_) => {}
                    Err(_) => return Ok(()),
                }
            }
        }
    }

    #[derive(Debug, Default)]
    struct ProbeVideoDecoder;

    impl VideoDecoderWorker for ProbeVideoDecoder {
        fn run(
            self: Box<Self>,
            packet_rx: Receiver<DemuxedPacket>,
            control_rx: Receiver<DecoderControl>,
            frame_tx: Sender<DecodedVideoFrame>,
        ) -> Result<()> {
            let _ = self;

            loop {
                match control_rx.try_recv() {
                    Ok(DecoderControl::SetSource { .. })
                    | Ok(DecoderControl::Flush)
                    | Ok(DecoderControl::SetSeekEpoch { .. }) => continue,
                    Ok(DecoderControl::FlushAndSync { reply_tx }) => {
                        let _ = reply_tx.send(Ok(()));
                        continue;
                    }
                    Ok(DecoderControl::Shutdown) => return Ok(()),
                    Err(crossbeam_channel::TryRecvError::Empty) => {}
                    Err(crossbeam_channel::TryRecvError::Disconnected) => return Ok(()),
                }

                match packet_rx.recv_timeout(Duration::from_millis(5)) {
                    Ok(packet) => {
                        let frame = DecodedVideoFrame::new(
                            packet.stream_index,
                            packet.pts.unwrap_or(MediaTime::ZERO),
                            packet.duration,
                            8,
                            8,
                            VideoPixelFormat::Yuv420p,
                            ColorSpace::Bt709,
                            ColorRange::Limited,
                            ColorTransfer::Sdr,
                            (1, 1),
                            VideoPlanes::Yuv420p {
                                y: VideoPlane::from_bytes(vec![16; 64], 8),
                                u: VideoPlane::from_bytes(vec![128; 16], 4),
                                v: VideoPlane::from_bytes(vec![128; 16], 4),
                            },
                        );
                        frame_tx
                            .send(frame)
                            .map_err(|_| EngineError::ChannelDisconnected {
                                channel: "video decoder -> engine video channel",
                            })?;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
            }
        }
    }

    #[derive(Debug, Default)]
    struct ProbeAudioDecoder;

    impl AudioDecoderWorker for ProbeAudioDecoder {
        fn run(
            self: Box<Self>,
            packet_rx: Receiver<DemuxedPacket>,
            control_rx: Receiver<DecoderControl>,
            frame_tx: Sender<DecodedAudioFrame>,
        ) -> Result<()> {
            let _ = self;

            loop {
                match control_rx.try_recv() {
                    Ok(DecoderControl::SetSource { .. })
                    | Ok(DecoderControl::Flush)
                    | Ok(DecoderControl::SetSeekEpoch { .. }) => continue,
                    Ok(DecoderControl::FlushAndSync { reply_tx }) => {
                        let _ = reply_tx.send(Ok(()));
                        continue;
                    }
                    Ok(DecoderControl::Shutdown) => return Ok(()),
                    Err(crossbeam_channel::TryRecvError::Empty) => {}
                    Err(crossbeam_channel::TryRecvError::Disconnected) => return Ok(()),
                }

                match packet_rx.recv_timeout(Duration::from_millis(5)) {
                    Ok(packet) => {
                        let frame = DecodedAudioFrame::new(
                            packet.stream_index,
                            packet.pts.unwrap_or(MediaTime::ZERO),
                            packet.duration,
                            48_000,
                            2,
                            Arc::from([0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32].as_slice()),
                        )?;
                        frame_tx
                            .send(frame)
                            .map_err(|_| EngineError::ChannelDisconnected {
                                channel: "audio decoder -> audio sink channel",
                            })?;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
            }
        }
    }

    #[derive(Debug)]
    struct ProbeRenderer {
        rendered_tx: Sender<MediaTime>,
    }

    impl VideoRenderer for ProbeRenderer {
        fn upload_frame(&mut self, frame: RenderFrame) -> Result<()> {
            self.rendered_tx
                .send(frame.pts)
                .map_err(|_| EngineError::ChannelDisconnected {
                    channel: "probe renderer signal channel",
                })?;
            Ok(())
        }

        fn draw(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Debug)]
    struct ProbeAudioSink {
        played_tx: Sender<MediaTime>,
    }

    impl AudioFrameSink for ProbeAudioSink {
        fn push_audio_frame(&mut self, frame: DecodedAudioFrame) -> Result<()> {
            self.played_tx
                .send(frame.pts)
                .map_err(|_| EngineError::ChannelDisconnected {
                    channel: "probe audio sink signal channel",
                })?;
            Ok(())
        }
    }

    #[derive(Debug)]
    struct ProbeFlushAudioSink {
        flush_tx: Sender<()>,
    }

    impl AudioFrameSink for ProbeFlushAudioSink {
        fn push_audio_frame(&mut self, _frame: DecodedAudioFrame) -> Result<()> {
            Ok(())
        }

        fn flush(&mut self) -> Result<()> {
            self.flush_tx
                .send(())
                .map_err(|_| EngineError::ChannelDisconnected {
                    channel: "probe audio flush signal channel",
                })?;
            Ok(())
        }
    }

    fn drain_media_times(rx: &Receiver<MediaTime>) {
        while rx.try_recv().is_ok() {}
    }

    #[test]
    fn runtime_routes_video_and_audio_frames() {
        // The clock is paused right after `play` below: the single probe
        // frame sits at pts 0, and on a running clock it can drift past the
        // drop-late threshold under test-runner load, turning this routing
        // test into a timing flake.
        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let (rendered_tx, rendered_rx) = crossbeam_channel::bounded(1);
        let (played_tx, played_rx) = crossbeam_channel::bounded(1);

        let backends = PipelineBackends {
            demuxer: Box::new(ProbeDemuxer),
            video_decoder: Box::new(ProbeVideoDecoder),
            audio_decoder: Box::new(ProbeAudioDecoder),
            subtitle_decoder: Box::new(NoopSubtitleDecoder),
            audio_sink: Box::new(ProbeAudioSink { played_tx }),
            renderer: Box::new(ProbeRenderer { rendered_tx }),
        };

        let mut runtime = EngineRuntime::spawn(
            clock.clone(),
            backends,
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        runtime
            .load(MediaSource::new("memory://sample"))
            .expect("load command should succeed");
        runtime.play().expect("play command should succeed");

        let rendered_pts = rendered_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap_or_else(|_| {
                panic!(
                    "renderer should receive frame (state={:?} pos={}us stats={:?})",
                    runtime.playback_state(),
                    runtime.position().as_micros(),
                    runtime.pipeline_stats()
                )
            });
        assert_eq!(rendered_pts, MediaTime::ZERO);

        let played_pts = played_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("audio sink should receive frame");
        assert_eq!(played_pts, MediaTime::ZERO);

        // Both demuxed packets carry 64-byte payloads.
        assert!(
            runtime.source_bytes_read() >= 128,
            "source byte counter should track demuxed packets"
        );
        let stats = runtime.pipeline_stats();
        assert_eq!(stats.source_bytes_read, runtime.source_bytes_read());

        runtime.shutdown().expect("shutdown should succeed");
    }

    #[test]
    fn runtime_drops_stale_packets_after_source_switch() {
        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let (rendered_tx, rendered_rx) = crossbeam_channel::bounded(1);
        let (played_tx, played_rx) = crossbeam_channel::bounded(1);

        let backends = PipelineBackends {
            demuxer: Box::new(ProbeDemuxer),
            video_decoder: Box::new(ProbeVideoDecoder),
            audio_decoder: Box::new(ProbeAudioDecoder),
            subtitle_decoder: Box::new(NoopSubtitleDecoder),
            audio_sink: Box::new(ProbeAudioSink { played_tx }),
            renderer: Box::new(ProbeRenderer { rendered_tx }),
        };

        let mut runtime = EngineRuntime::spawn(
            clock,
            backends,
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        runtime
            .load(MediaSource::new("memory://sample-a"))
            .expect("first load command should succeed");
        runtime
            .load(MediaSource::new("memory://sample-b"))
            .expect("second load command should succeed");
        runtime.play().expect("play command should succeed");

        let rendered_pts = rendered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("renderer should receive latest source frame");
        assert_eq!(rendered_pts, MediaTime::from_millis(500));

        let played_pts = played_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("audio sink should receive latest source frame");
        assert_eq!(played_pts, MediaTime::from_millis(500));

        runtime.shutdown().expect("shutdown should succeed");
    }

    #[test]
    fn stop_requests_audio_sink_flush() {
        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let (flush_tx, flush_rx) = crossbeam_channel::bounded(1);
        let mut runtime = EngineRuntime::spawn(
            clock,
            PipelineBackends {
                demuxer: Box::new(NoopDemuxer),
                video_decoder: Box::new(NoopVideoDecoder),
                audio_decoder: Box::new(NoopAudioDecoder),
                subtitle_decoder: Box::new(NoopSubtitleDecoder),
                audio_sink: Box::new(ProbeFlushAudioSink { flush_tx }),
                renderer: Box::new(NullRenderer),
            },
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        runtime.stop().expect("stop command should succeed");
        flush_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("audio sink should receive flush signal");

        runtime.shutdown().expect("shutdown should succeed");
    }

    #[test]
    fn seek_requests_audio_sink_flush() {
        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let (flush_tx, flush_rx) = crossbeam_channel::bounded(2);
        let mut runtime = EngineRuntime::spawn(
            clock,
            PipelineBackends {
                demuxer: Box::new(NoopDemuxer),
                video_decoder: Box::new(NoopVideoDecoder),
                audio_decoder: Box::new(NoopAudioDecoder),
                subtitle_decoder: Box::new(NoopSubtitleDecoder),
                audio_sink: Box::new(ProbeFlushAudioSink { flush_tx }),
                renderer: Box::new(NullRenderer),
            },
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        runtime
            .load(MediaSource::new("memory://sample"))
            .expect("load command should succeed");
        runtime.play().expect("play command should succeed");
        flush_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("audio sink should receive load flush signal");

        runtime
            .seek(MediaTime::from_millis(25), true)
            .expect("seek command should succeed");
        flush_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("audio sink should receive flush signal");

        runtime.shutdown().expect("shutdown should succeed");
    }

    #[test]
    fn load_requests_audio_sink_flush() {
        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let (flush_tx, flush_rx) = crossbeam_channel::bounded(1);
        let mut runtime = EngineRuntime::spawn(
            clock,
            PipelineBackends {
                demuxer: Box::new(NoopDemuxer),
                video_decoder: Box::new(NoopVideoDecoder),
                audio_decoder: Box::new(NoopAudioDecoder),
                subtitle_decoder: Box::new(NoopSubtitleDecoder),
                audio_sink: Box::new(ProbeFlushAudioSink { flush_tx }),
                renderer: Box::new(NullRenderer),
            },
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        runtime
            .load(MediaSource::new("memory://sample"))
            .expect("load command should succeed");
        flush_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("audio sink should receive flush signal");

        runtime.shutdown().expect("shutdown should succeed");
    }

    #[test]
    fn runtime_handles_rapid_command_churn_before_source_switch() {
        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let (rendered_tx, rendered_rx) = crossbeam_channel::bounded(32);
        let (played_tx, played_rx) = crossbeam_channel::bounded(32);

        let backends = PipelineBackends {
            demuxer: Box::new(ProbeDemuxer),
            video_decoder: Box::new(ProbeVideoDecoder),
            audio_decoder: Box::new(ProbeAudioDecoder),
            subtitle_decoder: Box::new(NoopSubtitleDecoder),
            audio_sink: Box::new(ProbeAudioSink { played_tx }),
            renderer: Box::new(ProbeRenderer { rendered_tx }),
        };

        let mut runtime = EngineRuntime::spawn(
            clock,
            backends,
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        runtime
            .load(MediaSource::new("memory://sample-a"))
            .expect("initial load should succeed");

        for step in 0_i64..8_i64 {
            runtime.play().expect("play should succeed");
            runtime.pause().expect("pause should succeed");
            runtime
                .seek(MediaTime::from_millis(step * 17), true)
                .expect("seek should succeed");
        }

        runtime.stop().expect("stop should succeed");
        drain_media_times(&rendered_rx);
        drain_media_times(&played_rx);

        runtime
            .load(MediaSource::new("memory://sample-b"))
            .expect("source switch load should succeed");
        runtime
            .play()
            .expect("play after source switch should succeed");

        let rendered_pts = rendered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("renderer should receive latest source frame");
        assert_eq!(rendered_pts, MediaTime::from_millis(500));

        let played_pts = played_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("audio sink should receive latest source frame");
        assert_eq!(played_pts, MediaTime::from_millis(500));

        runtime.shutdown().expect("shutdown should succeed");
    }

    #[test]
    fn invalid_seek_from_idle_returns_error_without_killing_runtime() {
        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let (flush_tx, flush_rx) = crossbeam_channel::bounded(1);
        let mut runtime = EngineRuntime::spawn(
            clock,
            PipelineBackends {
                demuxer: Box::new(NoopDemuxer),
                video_decoder: Box::new(NoopVideoDecoder),
                audio_decoder: Box::new(NoopAudioDecoder),
                subtitle_decoder: Box::new(NoopSubtitleDecoder),
                audio_sink: Box::new(ProbeFlushAudioSink { flush_tx }),
                renderer: Box::new(NullRenderer),
            },
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        let seek_result = runtime.seek(MediaTime::from_millis(10), true);
        assert!(matches!(
            seek_result,
            Err(EngineError::InvalidStateTransition {
                from: "Idle",
                command: "Seek"
            })
        ));
        assert!(matches!(
            flush_rx.recv_timeout(Duration::from_millis(100)),
            Err(RecvTimeoutError::Timeout)
        ));

        runtime.shutdown().expect("shutdown should succeed");
    }
    #[test]
    fn runtime_flags_buffering_on_frame_stalls() {
        use crate::core::Base;

        /// Emits an initial stall, then frames every 45ms, then goes quiet.
        struct StreamingDemuxer;

        impl DemuxerWorker for StreamingDemuxer {
            fn run(
                self: Box<Self>,
                control_rx: Receiver<DemuxControl>,
                packet_tx: Sender<DemuxedPacket>,
                _event_sink: EventSink,
            ) -> Result<()> {
                loop {
                    match control_rx.recv() {
                        Ok(DemuxControl::Load { .. }) => {}
                        Ok(DemuxControl::Play) => {
                            thread::sleep(Duration::from_millis(250));
                            for index in 0..10_i64 {
                                packet_tx
                                    .send(DemuxedPacket {
                                        base: Base::new(),
                                        source_uri: Arc::from("memory://streaming"),
                                        stream_kind: StreamKind::Video,
                                        stream_index: 0,
                                        pts: Some(MediaTime::from_millis(index * 33)),
                                        dts: Some(MediaTime::from_millis(index * 33)),
                                        duration: Some(Duration::from_millis(33)),
                                        payload: vec![0_u8; 8],
                                        seek_epoch: 0,
                                    })
                                    .map_err(|_| EngineError::ChannelDisconnected {
                                        channel: "streaming demux packet channel",
                                    })?;
                                thread::sleep(Duration::from_millis(45));
                            }
                        }
                        Ok(DemuxControl::Shutdown) => return Ok(()),
                        Ok(_) => {}
                        Err(_) => return Ok(()),
                    }
                }
            }
        }

        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let mut runtime = EngineRuntime::spawn(
            clock,
            PipelineBackends {
                demuxer: Box::new(StreamingDemuxer),
                video_decoder: Box::new(ProbeVideoDecoder),
                audio_decoder: Box::new(ProbeAudioDecoder),
                subtitle_decoder: Box::new(NoopSubtitleDecoder),
                audio_sink: Box::new(NullAudioSink),
                renderer: Box::new(NullRenderer),
            },
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                buffering_stall_threshold: Duration::from_millis(150),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        let events = runtime.subscribe();
        runtime
            .load(MediaSource::new("memory://streaming"))
            .expect("load should succeed");
        runtime.play().expect("play should succeed");

        let mut sequence = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        while std::time::Instant::now() < deadline {
            match events.recv_timeout(Duration::from_millis(50)) {
                Ok(PlaybackEvent::Buffering { buffering }) => sequence.push(buffering),
                Ok(_) => {}
                Err(_) => {}
            }
        }

        // Initial stall -> buffering on; frames resume -> off; probe goes quiet -> on.
        let starts = sequence.iter().filter(|flag| **flag).count();
        let stops = sequence.iter().filter(|flag| !**flag).count();
        assert!(
            starts >= 2,
            "expected at least 2 buffering starts, got {sequence:?}"
        );
        assert!(stops >= 1, "expected buffering recovery, got {sequence:?}");
        assert_eq!(
            sequence.first(),
            Some(&true),
            "first event should be a stall"
        );

        runtime.shutdown().expect("shutdown should be clean");
    }
    #[test]
    fn runtime_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<EngineRuntime>();
    }

    #[test]
    fn worker_panics_emit_worker_error_events() {
        /// Panics immediately when the pipeline starts.
        struct PanicDemuxer;

        impl DemuxerWorker for PanicDemuxer {
            fn run(
                self: Box<Self>,
                _control_rx: Receiver<DemuxControl>,
                _packet_tx: Sender<DemuxedPacket>,
                _event_sink: EventSink,
            ) -> Result<()> {
                panic!("boom in demuxer");
            }
        }

        // The default panic hook writes the panic message to stderr from the
        // spawned worker thread. Under the test harness's output capture that
        // write can deadlock (rust-lang/rust#86901-style: non-test-thread
        // stderr writes while capture is active). The panic here is expected
        // and its payload reaches `catch_unwind` in `spawn_worker` regardless,
        // so run the pipeline with a quiet hook and restore it afterwards.
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));

        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let mut runtime = EngineRuntime::spawn(
            clock,
            PipelineBackends {
                demuxer: Box::new(PanicDemuxer),
                video_decoder: Box::new(NoopVideoDecoder),
                audio_decoder: Box::new(NoopAudioDecoder),
                subtitle_decoder: Box::new(NoopSubtitleDecoder),
                audio_sink: Box::new(NullAudioSink),
                renderer: Box::new(NullRenderer),
            },
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        let events = runtime.subscribe();
        let mut got_worker_error = None;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while got_worker_error.is_none() && std::time::Instant::now() < deadline {
            match events.recv_timeout(Duration::from_millis(50)) {
                Ok(PlaybackEvent::WorkerError { worker, message }) => {
                    got_worker_error = Some((worker, message));
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }

        let (worker, message) =
            got_worker_error.expect("worker panic should surface as a WorkerError event");
        assert_eq!(worker, "demux-worker");
        assert!(message.contains("panicked"), "{message}");
        assert!(message.contains("boom in demuxer"), "{message}");

        // Shutdown must not hang and must report the failed worker.
        let shutdown_result = runtime.shutdown();
        std::panic::set_hook(previous_hook);
        assert!(
            shutdown_result
                .err()
                .map(|err| err.to_string().contains("demux-worker"))
                .unwrap_or(false),
            "shutdown should report the panicked worker"
        );
    }

    #[test]
    fn pipeline_stats_start_empty() {
        let clock = Arc::new(MasterClock::new(
            MediaTime::ZERO,
            // Wide pacing tolerances: most of these tests verify routing and
            // control plumbing, not pacing; a narrow drop-late threshold
            // makes them timing flakes under test-runner load.
            ClockConfig {
                early_present_threshold: Duration::from_secs(60),
                drop_late_threshold: Duration::from_secs(60),
            }
        ));
        let mut runtime = EngineRuntime::spawn(
            clock,
            PipelineBackends::noop(),
            RuntimeConfig {
                engine_tick_wait: Duration::from_millis(2),
                renderer_idle_wait: Duration::from_millis(2),
                audio_sink_idle_wait: Duration::from_millis(2),
                ..RuntimeConfig::default()
            },
        )
        .expect("runtime should spawn");

        let stats = runtime.pipeline_stats();
        assert_eq!(stats, PipelineStats::default());

        runtime.shutdown().expect("shutdown should be clean");
    }

    #[test]
    fn throughput_estimator_warms_up_then_blends_samples() {
        let mut estimator = ThroughputEstimator::default();

        estimator.observe(0.0, 0);
        assert!(
            estimator.rate().is_none(),
            "no rate before the first window"
        );

        // Samples closer than MIN_INTERVAL are ignored.
        estimator.observe(0.01, 100);
        assert!(estimator.rate().is_none());

        // 800 bytes over the first full second.
        estimator.observe(1.0, 800);
        assert!((estimator.rate().expect("rate after window") - 800.0).abs() < 1e-9);

        // 1600 B/s over the next second, blended with the previous estimate.
        estimator.observe(2.0, 2400);
        let blended = 800.0 * 0.7 + 1600.0 * 0.3;
        assert!((estimator.rate().expect("blended rate") - blended).abs() < 1e-9);
    }

    #[test]
    fn throughput_estimator_reports_none_for_stalled_traffic() {
        let mut estimator = ThroughputEstimator::default();
        estimator.observe(0.0, 1000);
        // Byte total went backwards (impossible in production, defensive
        // saturating_sub) or simply did not grow: no meaningful rate.
        estimator.observe(1.0, 500);
        assert_eq!(estimator.rate(), None);

        estimator.observe(2.0, 1500);
        // The recovered sample (1000 B/s) blends with the previous zero
        // estimate rather than replacing it outright.
        let blended = 0.0 * 0.7 + 1000.0 * 0.3;
        assert!((estimator.rate().expect("recovered rate") - blended).abs() < 1e-9);
    }
}


