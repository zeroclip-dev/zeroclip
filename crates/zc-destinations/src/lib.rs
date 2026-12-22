//! # zc-destinations — where clips go
//!
//! Sharing uploads to [`litterbox`].

pub mod litterbox;

/// Why an upload failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum UploadError {
    /// Bigger than the host accepts.
    #[error("{size} bytes is over this destination's {limit}-byte limit")]
    TooLarge {
        /// Clip size.
        size: u64,
        /// The limit.
        limit: u64,
    },
    /// The service refused the clip (content, format, quota).
    #[error("rejected: {0}")]
    Rejected(String),
    /// Connection problems; retrying may help.
    #[error("network error: {0}")]
    Network(String),
}
