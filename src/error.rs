//! Error types for MailCrush operations

use std::fmt;

/// Errors that can occur during mail analysis and processing
#[derive(Debug)]
pub enum MailCrushError {
    /// I/O error when reading/writing files
    IoError(std::io::Error),
    /// Error parsing the email (or a `.mcr` archive)
    ParseError(String),
    /// The mail file is empty
    EmptyMail,
    /// The mail structure is invalid
    InvalidStructure(String),
    /// Configuration error (invalid option combinations)
    ConfigError(String),
    /// Compression or decompression failed, with the underlying cause
    CompressionError {
        /// Description of the failing operation
        message: String,
        /// Underlying error from the compression backend, if any
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
    /// One or more files failed during batch processing
    BatchFailed {
        /// Number of files that failed
        failed: usize,
        /// Total number of files processed
        total: usize,
    },
}

impl fmt::Display for MailCrushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IoError(e) => write!(f, "I/O error: {}", e),
            Self::ParseError(e) => write!(f, "Mail parsing error: {}", e),
            Self::EmptyMail => write!(f, "Empty mail file"),
            Self::InvalidStructure(e) => write!(f, "Invalid mail structure: {}", e),
            Self::ConfigError(e) => write!(f, "Configuration error: {}", e),
            Self::CompressionError { message, source } => match source {
                Some(source) => write!(f, "Compression error: {}: {}", message, source),
                None => write!(f, "Compression error: {}", message),
            },
            Self::BatchFailed { failed, total } => {
                write!(f, "{} of {} file(s) failed to process", failed, total)
            }
        }
    }
}

impl std::error::Error for MailCrushError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::IoError(e) => Some(e),
            Self::CompressionError { source, .. } => source
                .as_deref()
                .map(|e| e as &(dyn std::error::Error + 'static)),
            _ => None,
        }
    }
}

impl MailCrushError {
    /// Build a compression error from a message and an optional boxed cause.
    pub fn compression(
        message: impl Into<String>,
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        Self::CompressionError {
            message: message.into(),
            source,
        }
    }
}

impl From<std::io::Error> for MailCrushError {
    fn from(err: std::io::Error) -> Self {
        Self::IoError(err)
    }
}

impl From<mailcrush_extractor::Error> for MailCrushError {
    fn from(err: mailcrush_extractor::Error) -> Self {
        match err {
            mailcrush_extractor::Error::EmptyMail => Self::EmptyMail,
            mailcrush_extractor::Error::ParseError(msg) => Self::ParseError(msg),
            mailcrush_extractor::Error::NoContent => {
                Self::ParseError("no text content available".to_string())
            }
            mailcrush_extractor::Error::Io(e) => Self::IoError(e),
        }
    }
}
