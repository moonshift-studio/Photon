use thiserror::Error;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("invalid state transition: {from} -> {command}")]
    InvalidStateTransition {
        from: &'static str,
        command: &'static str,
    },
    #[error("channel disconnected: {channel}")]
    ChannelDisconnected { channel: &'static str },
    #[error("queue full: {queue}")]
    QueueFull { queue: &'static str },
    #[error("invalid playback rate: {rate}")]
    InvalidPlaybackRate { rate: f32 },
    #[error("invalid audio configuration: {reason}")]
    InvalidAudioConfig { reason: &'static str },
    #[error("invalid audio chunk: {reason}")]
    InvalidAudioChunk { reason: String },
    #[error("backend error in {component}: {message}")]
    Backend {
        component: &'static str,
        message: String,
    },
    #[error("failed to spawn worker thread '{worker}': {reason}")]
    ThreadSpawn {
        worker: &'static str,
        reason: String,
    },
    #[error("worker thread '{worker}' panicked")]
    ThreadPanicked { worker: &'static str },
    #[error("worker thread '{worker}' failed: {reason}")]
    WorkerFailed {
        worker: &'static str,
        reason: String,
    },
}

pub type Result<T> = std::result::Result<T, EngineError>;
