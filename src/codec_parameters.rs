//! Shared stream codec parameters published by the demuxer.
//!
//! The demuxer is the single opener of a media source: on every successful
//! [`crate::demuxer::DemuxControl::Load`] it copies each stream's
//! `AVCodecParameters` (including extradata) plus the stream time base into a
//! [`ParametersSlot`]. Decoders build their contexts from that slot instead of
//! reopening the source themselves — one open per load instead of one per
//! worker, which matters for network URIs.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use ffmpeg_next as ffmpeg;

/// Identifies a stream within a source.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StreamKey {
    pub source_uri: Arc<str>,
    pub stream_index: usize,
}

/// Codec parameters plus the stream time base (`AVCodecParameters` itself
/// carries no time base).
#[derive(Clone)]
pub struct StreamParameters {
    /// Deep copy of the stream's codec parameters (codec id, extradata,
    /// dimensions, sample format, channel layout, ...).
    pub codec: ffmpeg::codec::Parameters,
    /// Stream time base as `(numerator, denominator)`.
    pub time_base: (i32, i32),
}

impl std::fmt::Debug for StreamParameters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamParameters")
            .field("medium", &self.codec.medium())
            .field("codec_id", &self.codec.id())
            .field("time_base", &self.time_base)
            .finish()
    }
}

impl StreamParameters {
    /// Time base as an [`ffmpeg::Rational`].
    pub fn time_base(&self) -> ffmpeg::Rational {
        ffmpeg::Rational::new(self.time_base.0, self.time_base.1)
    }

    /// Captures parameters from a demuxed stream, cloning the codec
    /// parameters so they outlive the input context.
    pub fn from_stream(stream: &ffmpeg::format::stream::Stream) -> Self {
        let time_base = stream.time_base();
        Self {
            codec: stream.parameters().clone(),
            time_base: (time_base.numerator(), time_base.denominator()),
        }
    }
}

/// Demuxer-published stream parameters keyed by `(source, stream index)`.
///
/// Publishing prunes entries from other sources, so the slot holds at most the
/// current source's streams. Decoders that already built contexts keep them;
/// late packets from a replaced source are drained by the dispatcher before
/// the prune happens.
#[derive(Debug, Clone, Default)]
pub struct ParametersSlot(Arc<Mutex<HashMap<StreamKey, StreamParameters>>>);

impl ParametersSlot {
    /// Creates an empty slot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores parameters for `key`, pruning entries belonging to other
    /// sources.
    pub fn publish(&self, key: StreamKey, parameters: StreamParameters) {
        let Ok(mut streams) = self.lock() else {
            return;
        };

        streams.retain(|existing, _| existing.source_uri == key.source_uri);
        streams.insert(key, parameters);
    }

    /// Returns the parameters for `key`, if the demuxer published them.
    pub fn lookup(&self, key: &StreamKey) -> Option<StreamParameters> {
        self.lock().ok()?.get(key).cloned()
    }

    fn lock(&self) -> std::result::Result<std::sync::MutexGuard<'_, HashMap<StreamKey, StreamParameters>>, std::sync::PoisonError<std::sync::MutexGuard<'_, HashMap<StreamKey, StreamParameters>>>> {
        self.0.lock()
    }
}

#[cfg(test)]
mod tests {
    use super::{ParametersSlot, StreamKey, StreamParameters};

    #[test]
    fn publish_prunes_other_sources_and_lookup_roundtrips() {
        let slot = ParametersSlot::new();
        let mut codec = ffmpeg_next::codec::Parameters::new();
        codec.set_medium(ffmpeg_next::media::Type::Video);

        slot.publish(
            StreamKey {
                source_uri: std::sync::Arc::from("source-a"),
                stream_index: 0,
            },
            StreamParameters {
                codec: codec.clone(),
                time_base: (1, 1000),
            },
        );
        // Loading source B prunes A's entries.
        slot.publish(
            StreamKey {
                source_uri: std::sync::Arc::from("source-b"),
                stream_index: 0,
            },
            StreamParameters {
                codec: codec.clone(),
                time_base: (1, 90_000),
            },
        );

        assert!(
            slot.lookup(&StreamKey {
                source_uri: std::sync::Arc::from("source-a"),
                stream_index: 0,
            })
            .is_none()
        );

        let got = slot
            .lookup(&StreamKey {
                source_uri: std::sync::Arc::from("source-b"),
                stream_index: 0,
            })
            .expect("published parameters should be retrievable");
        assert_eq!(got.time_base, (1, 90_000));
        assert_eq!(got.codec.medium(), ffmpeg_next::media::Type::Video);
        assert_eq!(got.time_base().numerator(), 1);
    }
}
