//! Common failure categories for capture, transport and output adapters.

use std::io::{self, ErrorKind};

use thiserror::Error;

use crate::media::PixelFormat;

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("channel index {0} is outside 0..4")]
    InvalidChannel(u8),
    #[error("invalid dimensions {width}x{height} for {pixel_format:?}")]
    InvalidDimensions {
        width: u32,
        height: u32,
        pixel_format: PixelFormat,
    },
    #[error("row alignment must be a nonzero power of two, got {0}")]
    InvalidAlignment(usize),
    #[error("source frame rate must be finite and positive")]
    InvalidSourceFps,
    #[error("expected a nonempty 48 kHz stereo audio block")]
    InvalidAudioFormat,
    #[error("media size exceeds the addressable buffer range")]
    SizeOverflow,
    #[error("buffer needs {required} bytes, only {available} available")]
    BufferTooSmall { required: usize, available: usize },
    #[error("unsupported media format")]
    UnsupportedFormat,
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("no free buffers")]
    PoolExhausted,
    #[error("queue full")]
    QueueFull,
    #[error("disconnected")]
    Disconnected,
    #[error("operation timed out")]
    Timeout,
    #[error("input signal lost")]
    SignalLost,
    #[error("device unavailable")]
    DeviceUnavailable,
    #[error("network failure: {0}")]
    Network(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("fatal media error: {0}")]
    Fatal(String),
}

impl MediaError {
    /// True if operation can resume without changing the configuration.
    /// Drop the affected frame on pool/queue pressure. Use reconnect backoff
    /// for transient transport or device failures.
    #[must_use]
    pub fn is_recoverable(&self) -> bool {
        match self {
            Self::PoolExhausted
            | Self::QueueFull
            | Self::Disconnected
            | Self::Timeout
            | Self::SignalLost
            | Self::DeviceUnavailable
            | Self::Network(_) => true,
            Self::Io(error) => matches!(
                error.kind(),
                ErrorKind::TimedOut
                    | ErrorKind::Interrupted
                    | ErrorKind::WouldBlock
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::ConnectionRefused
                    | ErrorKind::ConnectionReset
                    | ErrorKind::NotConnected
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
            ),
            Self::InvalidChannel(_)
            | Self::InvalidDimensions { .. }
            | Self::InvalidAlignment(_)
            | Self::InvalidSourceFps
            | Self::InvalidAudioFormat
            | Self::SizeOverflow
            | Self::BufferTooSmall { .. }
            | Self::UnsupportedFormat
            | Self::InvalidConfig(_)
            | Self::Fatal(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_retryable_failures_from_permanent_errors() {
        for error in [
            MediaError::SignalLost,
            MediaError::Timeout,
            MediaError::DeviceUnavailable,
            MediaError::Disconnected,
            MediaError::Network("peer closed".into()),
            MediaError::QueueFull,
            MediaError::PoolExhausted,
            io::Error::from(ErrorKind::ConnectionReset).into(),
        ] {
            assert!(error.is_recoverable(), "{error}");
        }
        for error in [
            MediaError::UnsupportedFormat,
            MediaError::InvalidConfig("endpoint".into()),
            MediaError::InvalidChannel(4),
            MediaError::SizeOverflow,
            MediaError::Fatal("failed startup".into()),
            io::Error::from(ErrorKind::PermissionDenied).into(),
        ] {
            assert!(!error.is_recoverable(), "{error}");
        }
    }
}
