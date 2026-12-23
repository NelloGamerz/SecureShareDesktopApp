#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("transfer not found: {0}")]
    NotFound(String),
    #[error("invalid transfer: {0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("receiver error: {0}")]
    Receiver(String),
    #[error("crypto error: {0}")]
    Crypto(String),
    /// A chunk could not be compressed on the way out, or decompressed on the
    /// way in.
    ///
    /// Distinct from [`TransferError::Crypto`] because it happens outside the
    /// AEAD: the bytes authenticated and then failed to expand. On the sender it
    /// is recoverable (send the chunk uncompressed); on the receiver it means the
    /// peer's body is not the encoding it declared.
    #[error("compression error: {0}")]
    Compression(String),
    /// The receiver refused a chunk and named the chunks it no longer holds.
    ///
    /// Distinct from a receiver error because it is actionable: the sender can
    /// send exactly these again instead of failing the transfer or resending
    /// everything.
    #[error("receiver is missing chunks: {missing:?}")]
    ChunksMissing { missing: Vec<u64> },
    /// A peer sent something that is not the protocol.
    ///
    /// Its own variant because only the v2 framed session can produce it, and
    /// what the receiver does about it differs from every other failure: a
    /// malformed frame is not a chunk to retry and not a receiver to blame, it
    /// is a session to end. Folding it into `Receiver(..)` would lose that.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The engine's own state is unsound, so it declined to act.
    ///
    /// Distinct from `Invalid`, which means the request was wrong: nothing
    /// about this request is wrong, and the honest advice is to restart.
    #[error("transfer engine error: {0}")]
    Internal(String),
    /// An assembled file is not the file the sender described.
    ///
    /// Its own error rather than a `Receiver(..)` string because the receiver
    /// acts on it: the chunks behind the mismatch are dropped and asked for
    /// again, and the file is never published.
    #[error("integrity check failed for {path}: expected {expected}, got {actual}")]
    IntegrityMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    /// The sender could not prove, offline, that it is the device the backend
    /// named for this transfer.
    ///
    /// Its own variant so the receiver can refuse the session before any file
    /// byte is read, and so the UI can say "could not verify sender device"
    /// instead of a generic transfer failure.
    #[error("sender authentication failed: {0}")]
    SenderAuthenticationFailed(#[from] crate::transfer::auth::AuthError),
    /// The request did not carry an acceptable transfer credential.
    #[error("{0}")]
    Unauthorized(String),
    /// The request conflicts with the transfer's current state.
    #[error("{0}")]
    Conflict(String),
    /// The receiver refused what the sender sent, without the transfer itself
    /// being at fault.
    #[error("{0}")]
    Unprocessable(String),
    /// The receiver has no room to store the transfer.
    #[error("{0}")]
    InsufficientStorage(String),
}

pub type Result<T> = std::result::Result<T, TransferError>;

/// The one place a transfer error becomes an HTTP response for the receiver's
/// routes: handlers return `TransferError` and never choose a status themselves.
impl axum::response::IntoResponse for TransferError {
    fn into_response(self) -> axum::response::Response {
        use axum::http::StatusCode;

        let status = match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Invalid(_) | Self::Crypto(_) | Self::Compression(_) | Self::Protocol(_) => {
                StatusCode::BAD_REQUEST
            }
            Self::Unauthorized(_) | Self::SenderAuthenticationFailed(_) => StatusCode::UNAUTHORIZED,
            Self::Conflict(_) | Self::ChunksMissing { .. } => StatusCode::CONFLICT,
            Self::IntegrityMismatch { .. } | Self::Unprocessable(_) => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            Self::InsufficientStorage(_) => StatusCode::INSUFFICIENT_STORAGE,
            Self::Http(_) | Self::Receiver(_) => StatusCode::BAD_GATEWAY,
            Self::Io(_) | Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };

        (status, self.to_string()).into_response()
    }
}
