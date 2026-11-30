#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The SIP or fax stack failed; the typed cause is kept for callers.
    #[error(transparent)]
    Native(faxe_native::Error),
    /// The caller supplied something unusable.
    #[error("{0}")]
    Invalid(String),
    /// The request is well-formed but not possible in the current state.
    #[error("{0}")]
    Conflict(String),
    /// Too much work is already queued; trying again shortly may succeed.
    #[error("{0}")]
    Busy(&'static str),
    /// Stored or received data cannot be read.
    #[error("{0}")]
    Damaged(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("Database: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("Stored data: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Image: {0}")]
    Image(#[from] image::ImageError),
    #[error("TIFF: {0}")]
    Tiff(#[from] tiff::TiffError),
    #[error("PDF: {0}")]
    Pdf(String),
    #[error("Operation cancelled")]
    Cancelled,
    #[error("{0} was not found")]
    NotFound(String),
    #[error("Engine worker stopped")]
    WorkerStopped,
    #[error("Credentials: {0}")]
    Credentials(String),
    /// Another engine owns this data directory; use [`crate::Client`] instead.
    #[error("This Faxe data directory is already in use by another engine")]
    InUse,
    /// A background task panicked. Only that task failed; the engine keeps running.
    #[error("Internal error: {0}")]
    Panicked(String),
}

impl From<faxe_native::Error> for Error {
    fn from(error: faxe_native::Error) -> Self {
        match error {
            faxe_native::Error::Cancelled => Self::Cancelled,
            error => Self::Native(error),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
