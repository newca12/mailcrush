//! Compressor module - handles email part compression and reconstruction
//!
//! This module provides functionality to:
//! 1. Deconstruct emails into parts
//! 2. Decode base64 where necessary (quoted-printable bodies are stored
//!    as-is; decoding them would make byte-identical reconstruction hard
//!    for negligible gain)
//! 3. Compress each part with an algorithm suited to its content type
//! 4. Reconstruct the email by decompressing and re-encoding
//! 5. Verify reconstruction integrity by comparing the rebuilt email
//!    byte-for-byte with the original

use std::fmt;
use std::io::{Read as _, Write as _};

use flate2::Compression as GzCompression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use mail_parser::{Encoding, Message, MessageParser, MessagePart};
use sha2::{Digest, Sha256};

use crate::analyzer::{absolute_base, collect_parts, format_content_type, source_base_within};
use crate::encoding::{
    Base64Meta, decode_base64_with_meta, encode_base64, encode_base64_with_meta,
};
use crate::error::MailCrushError;
use crate::utils::truncate_chars;

/// Compression algorithm to use for a part
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionAlgorithm {
    /// No compression (already compressed or small data)
    None,
    /// LZ4 - fast compression, good for text
    Lz4,
    /// Zstd - balanced compression ratio and speed
    Zstd,
    /// Gzip - good general purpose compression
    Gzip,
}

impl fmt::Display for CompressionAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "None"),
            Self::Lz4 => write!(f, "LZ4"),
            Self::Zstd => write!(f, "Zstd"),
            Self::Gzip => write!(f, "Gzip"),
        }
    }
}

/// Report for a single part's compression
#[derive(Debug, Clone)]
pub struct PartCompressionReport {
    /// Part index
    pub part_index: usize,
    /// Content type of the part
    pub content_type: String,
    /// Filename if attachment
    pub filename: Option<String>,
    /// Original encoding (base64, quoted-printable, etc.)
    pub original_encoding: String,
    /// Whether base64 decoding was applied
    pub was_base64_decoded: bool,
    /// Compression algorithm used
    pub algorithm: CompressionAlgorithm,
    /// Original size (encoded, as in raw email)
    pub original_encoded_size: usize,
    /// Size after decoding (before compression)
    pub decoded_size: usize,
    /// Size after compression
    pub compressed_size: usize,
    /// Hash of original decoded content
    pub original_hash: String,
    /// Hash of reconstructed content
    pub reconstructed_hash: String,
    /// Whether reconstruction matched original
    pub reconstruction_verified: bool,
    /// Error message if verification failed
    pub error_message: Option<String>,
}

impl PartCompressionReport {
    /// Calculate compression ratio (compressed / original)
    pub fn compression_ratio(&self) -> f64 {
        if self.original_encoded_size == 0 {
            1.0
        } else {
            self.compressed_size as f64 / self.original_encoded_size as f64
        }
    }

    /// Calculate space savings percentage
    pub fn savings_percent(&self) -> f64 {
        (1.0 - self.compression_ratio()) * 100.0
    }
}

/// Complete compression report for an email
#[derive(Debug)]
pub struct CompressionReport {
    /// Subject of the email
    pub subject: String,
    /// Original total size
    pub original_size: usize,
    /// Total compressed size (sum of compressed part payloads)
    pub compressed_size: usize,
    /// Per-part reports
    pub part_reports: Vec<PartCompressionReport>,
    /// Whether the full email was successfully reconstructed byte-for-byte
    pub full_reconstruction_verified: bool,
    /// Hash of original raw email
    pub original_email_hash: String,
    /// Hash of reconstructed email
    pub reconstructed_email_hash: String,
    /// Error messages for failed parts
    pub errors: Vec<String>,
}

impl CompressionReport {
    /// Calculate overall compression ratio
    pub fn overall_compression_ratio(&self) -> f64 {
        if self.original_size == 0 {
            1.0
        } else {
            self.compressed_size as f64 / self.original_size as f64
        }
    }

    /// Calculate overall savings percentage
    pub fn overall_savings_percent(&self) -> f64 {
        (1.0 - self.overall_compression_ratio()) * 100.0
    }

    /// Count verified parts
    pub fn verified_count(&self) -> usize {
        self.part_reports
            .iter()
            .filter(|r| r.reconstruction_verified)
            .count()
    }

    /// Count failed parts
    pub fn failed_count(&self) -> usize {
        self.part_reports
            .iter()
            .filter(|r| !r.reconstruction_verified)
            .count()
    }

    /// Print a detailed report
    pub fn print_detailed_report(&self) {
        let mut out = std::io::stdout().lock();
        self.write_detailed_report(&mut out);
    }

    /// Write the detailed report to a writer (used by the CLI under a stdout lock).
    pub fn write_detailed_report<W: std::io::Write>(&self, out: &mut W) {
        let _ = writeln!(out, "{}", "=".repeat(80));
        let _ = writeln!(out, "📦 COMPRESSION REPORT");
        let _ = writeln!(out, "{}", "=".repeat(80));

        let _ = writeln!(out, "\n📋 EMAIL INFO:");
        let _ = writeln!(out, "  Subject: {}", self.subject);
        let _ = writeln!(
            out,
            "  Original size: {} bytes ({:.2} KB)",
            self.original_size,
            self.original_size as f64 / 1024.0
        );
        let _ = writeln!(
            out,
            "  Compressed size: {} bytes ({:.2} KB)",
            self.compressed_size,
            self.compressed_size as f64 / 1024.0
        );
        let _ = writeln!(
            out,
            "  Compression ratio: {:.1}%",
            self.overall_savings_percent()
        );

        let _ = writeln!(out, "\n✅ VERIFICATION:");
        let _ = writeln!(
            out,
            "  Full email reconstruction: {}",
            if self.full_reconstruction_verified {
                "✓ VERIFIED"
            } else {
                "✗ FAILED"
            }
        );
        let _ = writeln!(
            out,
            "  Parts verified: {}/{}",
            self.verified_count(),
            self.part_reports.len()
        );
        if self.failed_count() > 0 {
            let _ = writeln!(out, "  Parts failed: {} ⚠️", self.failed_count());
        }

        let _ = writeln!(out, "\n🔍 PART DETAILS:");
        let _ = writeln!(out, "{}", "-".repeat(80));
        let _ = writeln!(
            out,
            "{:>4} | {:30} | {:10} | {:>10} | {:>10} | {:>8} | Status",
            "#", "Content-Type", "Algorithm", "Original", "Compressed", "Savings"
        );
        let _ = writeln!(out, "{}", "-".repeat(80));

        for report in &self.part_reports {
            let name = if let Some(ref filename) = report.filename {
                format!(
                    "{} ({})",
                    truncate_chars(&report.content_type, 15),
                    filename
                )
            } else {
                report.content_type.clone()
            };
            let name = if name.chars().count() > 30 {
                format!("{}...", truncate_chars(&name, 27))
            } else {
                name
            };

            let status = if report.reconstruction_verified {
                "✓"
            } else {
                "✗"
            };

            let _ = writeln!(
                out,
                "{:>4} | {:30} | {:10} | {:>10} | {:>10} | {:>7.1}% | {}",
                report.part_index + 1,
                name,
                report.algorithm.to_string(),
                format!("{} B", report.original_encoded_size),
                format!("{} B", report.compressed_size),
                report.savings_percent(),
                status
            );
        }
        let _ = writeln!(out, "{}", "-".repeat(80));

        if !self.errors.is_empty() {
            let _ = writeln!(out, "\n⚠️ ERRORS:");
            for error in &self.errors {
                let _ = writeln!(out, "  - {}", error);
            }
        }

        let failed_parts: Vec<_> = self
            .part_reports
            .iter()
            .filter(|r| !r.reconstruction_verified)
            .collect();

        if !failed_parts.is_empty() {
            let _ = writeln!(out, "\n❌ FAILED PARTS DETAILS:");
            for report in failed_parts {
                let _ = writeln!(
                    out,
                    "  Part {}: {}",
                    report.part_index + 1,
                    report.content_type
                );
                if let Some(ref err) = report.error_message {
                    let _ = writeln!(out, "    Error: {}", err);
                }
                let _ = writeln!(out, "    Original hash:      {}", report.original_hash);
                let _ = writeln!(out, "    Reconstructed hash: {}", report.reconstructed_hash);
            }
        }

        let _ = writeln!(out, "\n📊 SUMMARY:");
        let _ = writeln!(
            out,
            "  Total savings: {} bytes ({:.1}%)",
            self.original_size.saturating_sub(self.compressed_size),
            self.overall_savings_percent()
        );
        let _ = writeln!(
            out,
            "  Verification: {}",
            if self.full_reconstruction_verified && self.failed_count() == 0 {
                "✓ All parts verified successfully"
            } else {
                "⚠️ Some parts failed verification"
            }
        );
    }
}

/// Compressed part data
#[derive(Debug, Clone)]
pub struct CompressedPart {
    /// Part index (in top-level message document order)
    pub part_index: usize,
    /// Original content type
    pub content_type: String,
    /// Original encoding
    pub original_encoding: Encoding,
    /// Was base64 decoded
    pub was_base64_decoded: bool,
    /// Compression algorithm used
    pub algorithm: CompressionAlgorithm,
    /// Compressed data
    pub data: Vec<u8>,
    /// Hash (hex SHA-256) of the decoded data, for integrity verification
    pub original_hash: String,
    /// Original raw (still transfer-encoded) body bytes
    pub original_raw: Vec<u8>,
    /// Base64 metadata for byte-identical reconstruction
    pub base64_meta: Option<Base64Meta>,
    /// Offset of this part's body in the raw email
    pub offset_body: usize,
    /// End offset of this part's body in the raw email
    pub offset_end: usize,
    /// Whether this is a container part (multipart or a descended
    /// `message/rfc822`): its body is the child parts plus skeleton bytes,
    /// so it is not stored as archive content.
    pub is_container: bool,
}

/// All parts in document order, descending into nested `message/rfc822`
/// messages whose source is a slice of the raw email (see
/// [`crate::analyzer::collect_parts`]). Transfer-decoded nested sources are
/// treated as opaque leaves.
pub(crate) fn all_parts<'a>(message: &'a Message<'a>, raw: &[u8]) -> Vec<MessagePart<'a>> {
    collect_parts(message.root().root_part(), raw)
}

/// Email compressor that handles the full compression pipeline
pub struct EmailCompressor {
    /// Compression level (1-9)
    compression_level: u8,
}

impl EmailCompressor {
    /// Maximum part size for trial-based algorithm selection
    pub const MAX_TRIAL_LEN: usize = 4 * 1024 * 1024;
}

impl EmailCompressor {
    /// Create a new compressor with the specified compression level
    pub fn new(compression_level: u8) -> Self {
        Self {
            compression_level: compression_level.clamp(1, 9),
        }
    }

    /// The (clamped) compression level in effect
    pub fn level(&self) -> u8 {
        self.compression_level
    }

    /// Pick a compression algorithm for a part.
    ///
    /// Already-compressed formats and tiny parts get `None`. For other
    /// parts up to [`Self::MAX_TRIAL_LEN`], every candidate algorithm
    /// (Zstd, LZ4, Gzip — order is the tie-break preference) is actually
    /// tried and the smallest result wins; `None` wins if nothing shrinks
    /// the data. Larger parts fall back to a content-type/level heuristic
    /// (their compressed output is still downgraded to `None` by the
    /// caller if it does not shrink the data).
    pub fn select_algorithm(&self, content_type: &str, data: &[u8]) -> CompressionAlgorithm {
        // Small data: don't compress (frame overhead would dominate)
        if data.len() < 100 {
            return CompressionAlgorithm::None;
        }

        let ct_lower = content_type.to_lowercase();

        if ct_lower.starts_with("multipart/") {
            return CompressionAlgorithm::None;
        }

        // Already compressed formats - skip compression
        if ct_lower.contains("zip")
            || ct_lower.contains("gzip")
            || ct_lower.contains("compressed")
            || ct_lower.contains("rar")
            || ct_lower.contains("7z")
            || ct_lower.contains("bz2")
            || ct_lower.contains("xz")
        {
            return CompressionAlgorithm::None;
        }

        // Already-compressed media
        if ct_lower.starts_with("video/") || ct_lower.starts_with("audio/") {
            return CompressionAlgorithm::None;
        }
        if ct_lower.starts_with("image/")
            && (ct_lower.contains("png")
                || ct_lower.contains("jpeg")
                || ct_lower.contains("jpg")
                || ct_lower.contains("gif")
                || ct_lower.contains("webp"))
        {
            return CompressionAlgorithm::None;
        }

        let is_text =
            ct_lower.starts_with("text/") || ct_lower.contains("json") || ct_lower.contains("xml");

        // Trial-compress with every candidate and keep the smallest.
        if data.len() <= Self::MAX_TRIAL_LEN {
            let candidates = [
                CompressionAlgorithm::Zstd,
                CompressionAlgorithm::Lz4,
                CompressionAlgorithm::Gzip,
            ];
            let mut best = CompressionAlgorithm::None;
            let mut best_len = data.len();
            for candidate in candidates {
                if let Ok(compressed) = self.compress(data, candidate)
                    && compressed.len() < best_len
                {
                    best = candidate;
                    best_len = compressed.len();
                }
            }
            return best;
        }

        // Large parts: heuristic by type/level (trialing would be costly).
        if is_text && self.compression_level <= 3 {
            return CompressionAlgorithm::Lz4;
        }
        CompressionAlgorithm::Zstd
    }

    /// Compress data with the specified algorithm
    pub fn compress(
        &self,
        data: &[u8],
        algorithm: CompressionAlgorithm,
    ) -> Result<Vec<u8>, MailCrushError> {
        match algorithm {
            CompressionAlgorithm::None => Ok(data.to_vec()),
            CompressionAlgorithm::Lz4 => Ok(lz4_flex::compress_prepend_size(data)),
            CompressionAlgorithm::Zstd => {
                let level = self.compression_level as i32;
                zstd::encode_all(std::io::Cursor::new(data), level).map_err(|e| {
                    MailCrushError::compression("Zstd compression failed", Some(Box::new(e)))
                })
            }
            CompressionAlgorithm::Gzip => {
                let mut encoder = GzEncoder::new(
                    Vec::new(),
                    GzCompression::new(self.compression_level as u32),
                );
                encoder.write_all(data)?;
                encoder.finish().map_err(MailCrushError::IoError)
            }
        }
    }

    /// Decompress data with the specified algorithm, capped at the
    /// archive absolute part limit ([`crate::archive::MAX_PART_DECOMPRESSED_LEN`]).
    pub fn decompress(
        &self,
        data: &[u8],
        algorithm: CompressionAlgorithm,
    ) -> Result<Vec<u8>, MailCrushError> {
        Self::decompress_limited(
            data,
            algorithm,
            crate::archive::MAX_PART_DECOMPRESSED_LEN.min(usize::MAX as u64) as usize,
        )
    }

    /// Decompress data, failing if the output would exceed `max_output`
    /// bytes. Used when reading `.mcr` archives so a crafted file cannot
    /// expand without bound.
    pub fn decompress_limited(
        data: &[u8],
        algorithm: CompressionAlgorithm,
        max_output: usize,
    ) -> Result<Vec<u8>, MailCrushError> {
        let too_big = |found: usize| {
            MailCrushError::compression(
                format!("decompressed size {} exceeds limit {}", found, max_output),
                None,
            )
        };
        match algorithm {
            CompressionAlgorithm::None => {
                if data.len() > max_output {
                    Err(too_big(data.len()))
                } else {
                    Ok(data.to_vec())
                }
            }
            CompressionAlgorithm::Lz4 => {
                // lz4_flex prepends the uncompressed size as u32 LE.
                if data.len() >= 4 {
                    let claimed = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
                    if claimed > max_output {
                        return Err(too_big(claimed));
                    }
                }
                lz4_flex::decompress_size_prepended(data).map_err(|e| {
                    MailCrushError::compression("LZ4 decompression failed", Some(Box::new(e)))
                })
            }
            CompressionAlgorithm::Zstd => {
                let decoder = zstd::Decoder::new(std::io::Cursor::new(data)).map_err(|e| {
                    MailCrushError::compression("Zstd decompression failed", Some(Box::new(e)))
                })?;
                let limit = (max_output as u64).saturating_add(1);
                let mut decompressed = Vec::new();
                decoder
                    .take(limit)
                    .read_to_end(&mut decompressed)
                    .map_err(|e| {
                        MailCrushError::compression("Zstd decompression failed", Some(Box::new(e)))
                    })?;
                if decompressed.len() > max_output {
                    Err(too_big(decompressed.len()))
                } else {
                    Ok(decompressed)
                }
            }
            CompressionAlgorithm::Gzip => {
                let decoder = GzDecoder::new(data);
                let limit = (max_output as u64).saturating_add(1);
                let mut decompressed = Vec::new();
                decoder
                    .take(limit)
                    .read_to_end(&mut decompressed)
                    .map_err(MailCrushError::IoError)?;
                if decompressed.len() > max_output {
                    Err(too_big(decompressed.len()))
                } else {
                    Ok(decompressed)
                }
            }
        }
    }

    /// Calculate SHA256 hash of data (hex)
    pub(crate) fn hash_data(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect()
    }

    /// Process a single email part: decode, compress, and prepare for reconstruction
    fn process_part(
        &self,
        part: &MessagePart<'_>,
        raw_content: &[u8],
        part_index: usize,
    ) -> Result<(CompressedPart, PartCompressionReport), MailCrushError> {
        let content_type = format_content_type(part);
        let filename = part.attachment_name().map(|s| s.to_string());
        let encoding = part.encoding();
        let is_base64 = matches!(encoding, Encoding::Base64);
        // Multipart containers and descended message/rfc822 containers hold
        // their child parts; their own bodies are skeleton, not content.
        let is_container = part.is_multipart()
            || (part.is_message()
                && part
                    .nested()
                    .is_some_and(|n| source_base_within(n.source_bytes(), raw_content).is_some()));
        let is_multipart = is_container;

        let base = absolute_base(part, raw_content);
        let offset_start = base + part.offset_body() as usize;
        let offset_end = base + part.offset_end() as usize;

        if offset_end > raw_content.len() || offset_start > offset_end {
            return Err(MailCrushError::InvalidStructure(format!(
                "Part offset out of bounds: {}-{} (content len: {})",
                offset_start,
                offset_end,
                raw_content.len()
            )));
        }

        // For multipart containers, we don't compress the body (it contains
        // sub-parts); the structure is stored separately in the archive.
        let raw_part_data: &[u8] = if is_multipart {
            &[]
        } else {
            &raw_content[offset_start..offset_end]
        };

        let original_encoded_size = raw_part_data.len();

        // Decode if necessary (skip for multipart).
        // For QP and other non-Base64 content: store raw bytes for
        // byte-identical reconstruction.
        // For base64: try to decode, but if it fails (malformed base64),
        // fall back to raw storage without decoding.
        let (decoded_data, was_decoded, base64_meta) = if is_multipart {
            (Vec::new(), false, None)
        } else if is_base64 {
            match decode_base64_with_meta(raw_part_data) {
                Ok((decoded, meta)) => (decoded, true, Some(meta)),
                Err(_) => {
                    tracing::debug!(
                        "Base64 decode failed for part {}, storing raw content",
                        part_index
                    );
                    (raw_part_data.to_vec(), false, None)
                }
            }
        } else {
            (raw_part_data.to_vec(), false, None)
        };

        let decoded_size = decoded_data.len();
        let original_hash = Self::hash_data(&decoded_data);

        let mut algorithm = if is_multipart {
            CompressionAlgorithm::None
        } else {
            self.select_algorithm(&content_type, &decoded_data)
        };

        let mut compressed_data = self.compress(&decoded_data, algorithm)?;
        // Never store a payload larger than the data it came from.
        if algorithm != CompressionAlgorithm::None
            && compressed_data.len() >= decoded_data.len()
            && !decoded_data.is_empty()
        {
            algorithm = CompressionAlgorithm::None;
            compressed_data = decoded_data.clone();
        }
        let compressed_size = compressed_data.len();

        let compressed_part = CompressedPart {
            part_index,
            content_type: content_type.clone(),
            original_encoding: encoding,
            was_base64_decoded: was_decoded && is_base64,
            algorithm,
            data: compressed_data,
            original_hash: original_hash.clone(),
            original_raw: raw_part_data.to_vec(),
            base64_meta,
            offset_body: offset_start,
            offset_end,
            is_container,
        };

        let report = PartCompressionReport {
            part_index,
            content_type,
            filename,
            original_encoding: format!("{:?}", encoding),
            was_base64_decoded: was_decoded && is_base64,
            algorithm,
            original_encoded_size,
            decoded_size,
            compressed_size,
            original_hash,
            reconstructed_hash: String::new(), // filled during verification
            reconstruction_verified: false,    // set during verification
            error_message: None,
        };

        Ok((compressed_part, report))
    }

    /// Reconstruct a part's original (transfer-encoded) body bytes:
    /// decompress, then re-encode Base64 if it was decoded earlier.
    /// Non-Base64 bodies were stored raw, so they are returned as-is.
    fn reconstruct_part(&self, compressed: &CompressedPart) -> Result<Vec<u8>, MailCrushError> {
        let decompressed = self.decompress(&compressed.data, compressed.algorithm)?;

        let reconstructed = match compressed.original_encoding {
            Encoding::Base64 if compressed.was_base64_decoded => {
                if let Some(ref meta) = compressed.base64_meta {
                    encode_base64_with_meta(&decompressed, meta)
                } else {
                    encode_base64(&decompressed)
                }
            }
            _ => decompressed,
        };

        Ok(reconstructed)
    }

    /// Compress an entire email, returning the report and the compressed
    /// parts (single pass). The caller owns archive serialization via
    /// [`crate::archive::write_archive`].
    pub fn compress_email_full(
        &self,
        raw_content: &[u8],
    ) -> Result<(CompressionReport, Vec<CompressedPart>), MailCrushError> {
        if raw_content.is_empty() {
            return Err(MailCrushError::EmptyMail);
        }

        let message = MessageParser::default()
            .parse(raw_content)
            .ok_or_else(|| MailCrushError::ParseError("Failed to parse email".to_string()))?;

        let subject = message
            .subject()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "No Subject".to_string());

        let original_email_hash = Self::hash_data(raw_content);
        let original_size = raw_content.len();
        let parts = all_parts(&message, raw_content);

        let mut part_reports: Vec<PartCompressionReport> = Vec::with_capacity(parts.len());
        let mut compressed_parts: Vec<CompressedPart> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut total_compressed_size = 0usize;

        for (part_idx, part) in parts.iter().enumerate() {
            match self.process_part(part, raw_content, part_idx) {
                Ok((compressed, report)) => {
                    total_compressed_size += compressed.data.len();
                    compressed_parts.push(compressed);
                    part_reports.push(report);
                }
                Err(e) => {
                    errors.push(format!("Part {}: {}", part_idx + 1, e));
                    part_reports.push(PartCompressionReport {
                        part_index: part_idx,
                        content_type: format_content_type(part),
                        filename: part.attachment_name().map(|s| s.to_string()),
                        original_encoding: format!("{:?}", part.encoding()),
                        was_base64_decoded: false,
                        algorithm: CompressionAlgorithm::None,
                        original_encoded_size: (part.offset_end() - part.offset_body()) as usize,
                        decoded_size: 0,
                        compressed_size: 0,
                        original_hash: String::new(),
                        reconstructed_hash: String::new(),
                        reconstruction_verified: false,
                        error_message: Some(e.to_string()),
                    });
                }
            }
        }

        // Verify each part by actually reconstructing its encoded body and
        // comparing with the original raw body bytes. Reports are located
        // via part_index (compressed_parts skips failed parts).
        let mut all_parts_verified = true;
        for compressed in &compressed_parts {
            let report = &mut part_reports[compressed.part_index];
            match self.reconstruct_part(compressed) {
                Ok(reconstructed) => {
                    let verified = reconstructed == compressed.original_raw;
                    report.reconstructed_hash = Self::hash_data(&reconstructed);
                    report.reconstruction_verified = verified;
                    if !verified {
                        all_parts_verified = false;
                        report.error_message =
                            Some("Reconstructed content differs from original".to_string());
                        errors.push(format!(
                            "Part {} reconstruction mismatch",
                            compressed.part_index + 1
                        ));
                    }
                }
                Err(e) => {
                    all_parts_verified = false;
                    report.reconstruction_verified = false;
                    report.error_message = Some(format!("Reconstruction failed: {}", e));
                    errors.push(format!(
                        "Part {} reconstruction failed: {}",
                        compressed.part_index + 1,
                        e
                    ));
                }
            }
        }
        if part_reports.iter().any(|r| !r.reconstruction_verified) {
            all_parts_verified = false;
        }

        // Rebuild the full email in a single forward pass (linear): copy
        // skeleton gaps and reconstructed container-free bodies in offset
        // order, then compare byte-for-byte with the original.
        let mut reconstructed_email = Vec::with_capacity(raw_content.len());
        let mut reconstruction_success = true;
        let mut spliceable: Vec<&CompressedPart> = compressed_parts
            .iter()
            .filter(|c| !c.is_container)
            .collect();
        spliceable.sort_by_key(|c| c.offset_body);

        let mut cursor = 0usize;
        for compressed in spliceable {
            if compressed.offset_body < cursor || compressed.offset_end > raw_content.len() {
                reconstruction_success = false;
                break;
            }
            match self.reconstruct_part(compressed) {
                Ok(reconstructed_part) => {
                    reconstructed_email
                        .extend_from_slice(&raw_content[cursor..compressed.offset_body]);
                    reconstructed_email.extend_from_slice(&reconstructed_part);
                    cursor = compressed.offset_end;
                }
                Err(_) => {
                    reconstruction_success = false;
                    break;
                }
            }
        }
        if reconstruction_success {
            reconstructed_email.extend_from_slice(&raw_content[cursor..]);
        }

        let reconstructed_email_hash = Self::hash_data(&reconstructed_email);
        let full_reconstruction_verified = all_parts_verified
            && reconstruction_success
            && reconstructed_email_hash == original_email_hash
            && reconstructed_email == raw_content;

        Ok((
            CompressionReport {
                subject,
                original_size,
                compressed_size: total_compressed_size,
                part_reports,
                full_reconstruction_verified,
                original_email_hash,
                reconstructed_email_hash,
                errors,
            },
            compressed_parts,
        ))
    }

    /// Compress an entire email and generate a report (parts discarded;
    /// prefer [`Self::compress_email_full`] when storing an archive).
    pub fn compress_email(&self, raw_content: &[u8]) -> Result<CompressionReport, MailCrushError> {
        Ok(self.compress_email_full(raw_content)?.0)
    }

    /// Get compressed parts for storage.
    pub fn get_compressed_parts(
        &self,
        raw_content: &[u8],
    ) -> Result<Vec<CompressedPart>, MailCrushError> {
        if raw_content.is_empty() {
            return Err(MailCrushError::EmptyMail);
        }
        let message = MessageParser::default()
            .parse(raw_content)
            .ok_or_else(|| MailCrushError::ParseError("Failed to parse email".to_string()))?;
        let mut compressed_parts = Vec::new();
        for (part_idx, part) in all_parts(&message, raw_content).iter().enumerate() {
            let (compressed, _) = self.process_part(part, raw_content, part_idx)?;
            compressed_parts.push(compressed);
        }
        Ok(compressed_parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compression_algorithms() {
        let compressor = EmailCompressor::new(5);
        let data =
            b"This is some test data that should compress well. Repeated text repeated text.";

        for algo in [
            CompressionAlgorithm::None,
            CompressionAlgorithm::Lz4,
            CompressionAlgorithm::Zstd,
            CompressionAlgorithm::Gzip,
        ] {
            let compressed = compressor.compress(data, algo).unwrap();
            let decompressed = compressor.decompress(&compressed, algo).unwrap();
            assert_eq!(data.to_vec(), decompressed, "Failed for {:?}", algo);
        }
    }

    #[test]
    fn test_algorithm_selection() {
        // Trial selection picks the smallest of Zstd/LZ4/Gzip for text.
        let compressor_high = EmailCompressor::new(6);
        assert_ne!(
            compressor_high.select_algorithm("text/plain", &[0u8; 200]),
            CompressionAlgorithm::None
        );

        // JPEG should not be compressed
        assert_eq!(
            compressor_high.select_algorithm("image/jpeg", &[0u8; 200]),
            CompressionAlgorithm::None
        );

        // Small data should not be compressed
        assert_eq!(
            compressor_high.select_algorithm("text/plain", &[0u8; 50]),
            CompressionAlgorithm::None
        );

        // Multipart should not be compressed
        assert_eq!(
            compressor_high.select_algorithm("multipart/mixed", &[0u8; 500]),
            CompressionAlgorithm::None
        );

        // Incompressible data: nothing wins, so None
        let randomish: Vec<u8> = (0..500u32)
            .map(|i| ((i.wrapping_mul(2654435761)) >> 24) as u8)
            .collect();
        assert_eq!(
            compressor_high.select_algorithm("application/octet-stream", &randomish),
            CompressionAlgorithm::None
        );
    }

    #[test]
    fn test_trial_selection_picks_smallest() {
        // Selection must match an actual trial of every candidate.
        let compressor = EmailCompressor::new(6);
        let data: Vec<u8> = b"The quick brown fox jumps over the lazy dog. ".repeat(200);
        let selected = compressor.select_algorithm("text/plain", &data);
        let mut best = CompressionAlgorithm::None;
        let mut best_len = data.len();
        for cand in [
            CompressionAlgorithm::Zstd,
            CompressionAlgorithm::Lz4,
            CompressionAlgorithm::Gzip,
        ] {
            let size = compressor.compress(&data, cand).unwrap().len();
            if size < best_len {
                best = cand;
                best_len = size;
            }
        }
        assert_eq!(selected, best);
        assert_ne!(selected, CompressionAlgorithm::None);
    }

    #[test]
    fn test_nested_message_roundtrip() {
        let raw = b"From: a@b.c\r\nSubject: nested\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=outer\r\n\r\n\
--outer\r\nContent-Type: message/rfc822\r\n\r\n\
From: inner@x.y\r\nSubject: inner\r\nContent-Type: text/plain\r\n\r\n\
inner body here\r\n\
--outer\r\nContent-Type: text/plain\r\n\r\nouter text\r\n--outer--\r\n";
        let compressor = EmailCompressor::new(6);
        let (report, _parts) = compressor.compress_email_full(raw).unwrap();
        assert!(
            report.full_reconstruction_verified,
            "errors: {:?}",
            report.errors
        );
        // Inner parts are visited individually (container + inner + outer).
        assert!(report.part_reports.len() >= 4);
    }

    #[test]
    fn test_decompress_limited() {
        let compressor = EmailCompressor::new(6);
        let data = vec![b'a'; 10_000];
        let compressed = compressor
            .compress(&data, CompressionAlgorithm::Zstd)
            .unwrap();
        assert!(
            EmailCompressor::decompress_limited(&compressed, CompressionAlgorithm::Zstd, 100)
                .is_err()
        );
        assert_eq!(
            EmailCompressor::decompress_limited(&compressed, CompressionAlgorithm::Zstd, 20_000)
                .unwrap(),
            data
        );
    }

    #[test]
    fn test_full_email_reconstruction_qp_and_embedded_base64() {
        // Quoted-printable body with =XX escapes, plus a Base64 body with
        // embedded whitespace: both must verify byte-for-byte.
        let raw = b"From: a@b.c\r\nSubject: t\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=b\r\n\r\n\
--b\r\nContent-Type: text/plain; charset=UTF-8\r\n\
Content-Transfer-Encoding: quoted-printable\r\n\r\n\
Caf=C3=A9 =3D test =20trailing\r\n\
--b\r\nContent-Type: application/octet-stream; name=\"x.bin\"\r\n\
Content-Transfer-Encoding: base64\r\n\
Content-Disposition: attachment; filename=\"x.bin\"\r\n\r\n\
SGVs bG8s IFdv cmxkIQ==\r\n\
--b--\r\n";
        let compressor = EmailCompressor::new(6);
        let (report, parts) = compressor.compress_email_full(raw).unwrap();
        assert!(
            report.full_reconstruction_verified,
            "errors: {:?}",
            report.errors
        );
        assert_eq!(parts.len(), report.part_reports.len());
    }
}
