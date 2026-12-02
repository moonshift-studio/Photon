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

/// Rate-limited stderr logger for recoverable per-packet errors.
///
/// Workers deliberately survive transient failures (a corrupt packet, a
/// missing reference frame after a seek) instead of tearing down the
/// pipeline; this keeps the resulting diagnostics readable when such errors
/// repeat at packet rate.
#[derive(Debug, Default)]
pub struct ErrorLogger {
    last_report: std::sync::Mutex<Option<std::time::Instant>>,
}

impl ErrorLogger {
    /// Logs to stderr, suppressing messages that arrive less than 500ms
    /// after the previous one.
    pub fn report(&self, message: &str) {
        let Ok(mut last_report) = self.last_report.lock() else {
            return;
        };
        let now = std::time::Instant::now();
        if last_report.is_some_and(|last| now.duration_since(last) < std::time::Duration::from_millis(500)) {
            return;
        }
        *last_report = Some(now);
        eprintln!("{message}");
    }
}
