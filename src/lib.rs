//! MailCrush - A high-efficiency mail lossless compression tool
//!
//! This library provides functionality to analyze, deconstruct, and compress emails
//! for maximum compression efficiency.

pub mod analyzer;
pub mod archive;
pub mod compressor;
pub mod encoding;
pub mod error;
pub mod utils;

pub use analyzer::{MailAnalyzer, MailPartSummary, MailSummary, ReconstructionPart};
pub use archive::{
    ArchiveStats, read_archive, read_archive_to_writer, write_archive, write_archive_to_writer,
};
pub use compressor::{
    CompressedPart, CompressionAlgorithm, CompressionReport, EmailCompressor, PartCompressionReport,
};
pub use encoding::Base64Meta;
pub use error::MailCrushError;
pub use utils::{BatchStats, collect_email_files, collect_mcr_files};
