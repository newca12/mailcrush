//! Mail analysis functionality

use mail_parser::{Encoding, MessageParser, MessagePart, PartFlags};
use serde::Serialize;
use std::path::Path;

use crate::error::MailCrushError;
use crate::utils::content_type_string;

/// Format a part's content type as `type/subtype` (e.g. `text/plain`).
pub(crate) fn format_content_type(part: &MessagePart<'_>) -> String {
    match part.content_type() {
        Some(ct) => content_type_string(ct.ctype(), ct.subtype()),
        None => "application/octet-stream".to_string(),
    }
}

/// Summary of a single mail part (MIME part), in document order of the
/// top-level message.
#[derive(Debug, Clone, Serialize)]
pub struct MailPartSummary {
    /// Content type (e.g., "text/plain", "image/png")
    pub content_type: String,
    /// Filename if this is an attachment
    pub filename: Option<String>,
    /// Decoded content size in bytes
    pub size: usize,
    /// Encoded body size in bytes (body range in the raw email)
    pub encoded_size: usize,
    /// Encoding type (e.g., "Base64", "QuotedPrintable")
    pub encoding: String,
    /// Whether this part is an attachment
    pub is_attachment: bool,
    /// Whether this part uses Base64 encoding
    pub is_base64: bool,
    /// Whether this part uses quoted-printable encoding
    pub is_quoted_printable: bool,
    /// Start offset in raw email bytes
    pub offset_start: usize,
    /// End offset in raw email bytes
    pub offset_end: usize,
    /// Nesting depth within the MIME structure (root part = 1)
    pub depth: usize,
}

/// Complete summary of an analyzed email
#[derive(Debug, Serialize)]
pub struct MailSummary {
    /// Email subject
    pub subject: String,
    /// Sender address
    pub from: String,
    /// Email date
    pub date: String,
    /// Total size in bytes
    pub total_size: usize,
    /// All mail parts of the top-level message, in document order
    pub parts: Vec<MailPartSummary>,
    /// Number of attachments
    pub attachment_count: usize,
    /// Number of Base64 encoded parts
    pub base64_count: usize,
    /// Maximum nesting depth of parts
    pub structure_depth: usize,
    /// Raw byte offsets for reconstruction
    pub raw_offsets: Vec<(usize, usize)>,
}

/// Information needed to reconstruct an email part
#[derive(Debug, Clone)]
pub struct ReconstructionPart {
    /// Content type
    pub content_type: String,
    /// Filename if attachment
    pub filename: Option<String>,
    /// Start offset in raw bytes
    pub offset_start: usize,
    /// End offset in raw bytes
    pub offset_end: usize,
    /// Whether Base64 encoded
    pub is_base64: bool,
    /// Whether an attachment
    pub is_attachment: bool,
}

/// If `source` is a subslice of `raw`, return its start offset within `raw`.
pub(crate) fn source_base_within(source: &[u8], raw: &[u8]) -> Option<usize> {
    let start = source.as_ptr() as usize;
    let end = start.checked_add(source.len())?;
    let raw_start = raw.as_ptr() as usize;
    let raw_end = raw_start.checked_add(raw.len())?;
    if start >= raw_start && end <= raw_end {
        Some(start - raw_start)
    } else {
        None
    }
}

/// Absolute offset of a part's message source within the raw email bytes
/// (0 for top-level parts and for sources not derived from `raw`).
pub(crate) fn absolute_base(part: &MessagePart<'_>, raw: &[u8]) -> usize {
    source_base_within(part.message().source_bytes(), raw).unwrap_or(0)
}

fn walk_parts<'m>(
    part: MessagePart<'m>,
    depth: usize,
    raw: &[u8],
    out: &mut Vec<(MessagePart<'m>, usize)>,
) {
    out.push((part, depth));
    if part.is_multipart() {
        for child in part.children() {
            walk_parts(child, depth + 1, raw, out);
        }
    } else if part.is_message() {
        // Descend into nested messages whose source is a slice of the raw
        // email, so their offsets can be mapped to absolute positions.
        // (Transfer-decoded nested sources live in parser-owned buffers;
        // those containers are treated as opaque leaves.)
        if let Some(nested) = part.nested()
            && source_base_within(nested.source_bytes(), raw).is_some()
        {
            walk_parts(nested.root_part(), depth + 1, raw, out);
        }
    }
}

/// Collect every part in document order (descending into nested
/// `message/rfc822` messages whose source lies within `raw`), with depths.
pub(crate) fn collect_parts_with_depth<'m>(
    root_part: MessagePart<'m>,
    raw: &[u8],
) -> Vec<(MessagePart<'m>, usize)> {
    let mut out = Vec::new();
    walk_parts(root_part, 1, raw, &mut out);
    out
}

/// Collect every part in document order (see [`collect_parts_with_depth`]).
pub fn collect_parts<'m>(root_part: MessagePart<'m>, raw: &[u8]) -> Vec<MessagePart<'m>> {
    collect_parts_with_depth(root_part, raw)
        .into_iter()
        .map(|(part, _depth)| part)
        .collect()
}

/// Mail analyzer for parsing and analyzing email structure
pub struct MailAnalyzer;

impl MailAnalyzer {
    /// Memory-map a file (empty files map to `None`).
    fn map_file<P: AsRef<Path>>(path: P) -> Result<Option<memmap2::Mmap>, MailCrushError> {
        crate::utils::map_file(path)
    }

    /// Load and analyze an email file from the filesystem
    pub fn load_and_analyze<P: AsRef<Path>>(path: P) -> Result<MailSummary, MailCrushError> {
        match Self::map_file(path)? {
            Some(mmap) => Self::analyze_mail(&mmap),
            None => Self::analyze_mail(&[]),
        }
    }

    /// Load and strictly validate an email file (see [`Self::validate_mail`]).
    pub fn load_and_validate<P: AsRef<Path>>(path: P) -> Result<MailSummary, MailCrushError> {
        match Self::map_file(path)? {
            Some(mmap) => Self::validate_mail(&mmap),
            None => Self::validate_mail(&[]),
        }
    }

    /// Strictly validate email content.
    ///
    /// Beyond successful parsing this requires: at least one header field,
    /// at least one origination header (From/To/Subject/Date), a non-empty
    /// part list, sub-parts for a multipart root, and no parser-flagged
    /// or limit-truncated MIME structure.
    pub fn validate_mail(content: &[u8]) -> Result<MailSummary, MailCrushError> {
        if content.is_empty() {
            return Err(MailCrushError::EmptyMail);
        }

        let message = MessageParser::default()
            .parse(content)
            .ok_or_else(|| MailCrushError::ParseError("Failed to parse email".to_string()))?;
        let root = message.root();
        let root_part = root.root_part();

        if root_part.headers().is_empty() {
            return Err(MailCrushError::InvalidStructure(
                "no header fields found".to_string(),
            ));
        }
        let has_origination = root.from().is_some()
            || root.to().is_some()
            || root.subject().is_some()
            || root.date().is_some();
        if !has_origination {
            return Err(MailCrushError::InvalidStructure(
                "no From, To, Subject or Date header found".to_string(),
            ));
        }

        let parts = collect_parts(root_part, content);
        if parts.is_empty() {
            return Err(MailCrushError::InvalidStructure(
                "no MIME parts found".to_string(),
            ));
        }
        if root_part.is_multipart() && parts.len() < 2 {
            return Err(MailCrushError::InvalidStructure(
                "multipart message has no sub-parts".to_string(),
            ));
        }
        for part in &parts {
            let flags = part.flags();
            // Note: UNTERMINATED is not rejected — many real-world messages
            // (including this project's sample) omit the final boundary
            // close delimiter yet parse unambiguously.
            if flags.contains(PartFlags::LIMIT_REACHED) {
                return Err(MailCrushError::InvalidStructure(
                    "MIME structure exceeded parser limits".to_string(),
                ));
            }
        }

        Self::analyze_mail(content)
    }

    /// Analyze email content from raw bytes
    pub fn analyze_mail(content: &[u8]) -> Result<MailSummary, MailCrushError> {
        if content.is_empty() {
            return Err(MailCrushError::EmptyMail);
        }

        let message = MessageParser::default()
            .parse(content)
            .ok_or_else(|| MailCrushError::ParseError("Failed to parse email".to_string()))?;
        let root = message.root();

        let subject = root
            .subject()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "No Subject".to_string());

        let from = root
            .from()
            .and_then(|a| a.first())
            .map(|a| {
                if let Some(name) = a.name() {
                    format!("{} <{}>", name, a.address().unwrap_or(""))
                } else {
                    a.address().unwrap_or("").to_string()
                }
            })
            .unwrap_or_else(|| "Unknown Sender".to_string());

        let date = root
            .date()
            .map(|d| d.to_rfc3339())
            .unwrap_or_else(|| "Unknown Date".to_string());

        let mut attachment_count = 0;
        let mut base64_count = 0;
        let mut raw_offsets = Vec::new();
        let mut structure_depth = 0;
        let mut parts = Vec::new();

        for (part, depth) in collect_parts_with_depth(root.root_part(), content) {
            let summary = Self::analyze_single_part(&part, depth, content);
            if summary.is_base64 {
                base64_count += 1;
            }
            if summary.is_attachment {
                attachment_count += 1;
            }
            structure_depth = structure_depth.max(summary.depth);
            raw_offsets.push((summary.offset_start, summary.offset_end));
            parts.push(summary);
        }

        Ok(MailSummary {
            subject,
            from,
            date,
            total_size: content.len(),
            parts,
            attachment_count,
            base64_count,
            structure_depth,
            raw_offsets,
        })
    }

    fn analyze_single_part(
        part: &MessagePart<'_>,
        depth: usize,
        raw_content: &[u8],
    ) -> MailPartSummary {
        let encoding = part.encoding();
        let base = absolute_base(part, raw_content);
        let offset_start = base + part.offset_body() as usize;
        let offset_end = base + part.offset_end() as usize;

        MailPartSummary {
            content_type: format_content_type(part),
            filename: part.attachment_name().map(|s| s.to_string()),
            // Multipart/message containers have no decoded body of their
            // own (their content is the child parts).
            size: if part.is_multipart() || part.is_message() {
                0
            } else {
                part.decoded().len()
            },
            encoded_size: offset_end.saturating_sub(offset_start),
            encoding: format!("{:?}", encoding),
            is_attachment: part.attachment_name().is_some(),
            is_base64: matches!(encoding, Encoding::Base64),
            is_quoted_printable: matches!(encoding, Encoding::QuotedPrintable),
            offset_start,
            offset_end,
            depth,
        }
    }

    /// Extract raw part data for compression
    pub fn extract_part_data<'a>(
        &self,
        part: &MailPartSummary,
        raw_content: &'a [u8],
    ) -> Result<&'a [u8], MailCrushError> {
        if part.offset_end > raw_content.len() || part.offset_start > part.offset_end {
            return Err(MailCrushError::InvalidStructure(format!(
                "Part offset out of bounds: {}-{}",
                part.offset_start, part.offset_end
            )));
        }

        Ok(&raw_content[part.offset_start..part.offset_end])
    }

    /// Flatten a part summary into reconstruction parts (parts are stored
    /// flat, in document order, so this is just the part itself).
    pub fn flatten_parts(part: &MailPartSummary) -> Vec<ReconstructionPart> {
        vec![ReconstructionPart {
            content_type: part.content_type.clone(),
            filename: part.filename.clone(),
            offset_start: part.offset_start,
            offset_end: part.offset_end,
            is_base64: part.is_base64,
            is_attachment: part.is_attachment,
        }]
    }
}

impl MailSummary {
    /// Get a list of reconstruction parts for rebuilding the email
    pub fn get_reconstruction_map(&self) -> Vec<ReconstructionPart> {
        self.parts
            .iter()
            .flat_map(MailAnalyzer::flatten_parts)
            .collect()
    }

    /// Print a detailed summary of the email structure
    pub fn print_detailed_summary(&self) {
        let mut out = std::io::stdout().lock();
        self.write_detailed_summary(&mut out);
    }

    /// Write the detailed summary to a writer.
    pub fn write_detailed_summary<W: std::io::Write>(&self, out: &mut W) {
        let _ = writeln!(out, "{}", "=".repeat(80));
        let _ = writeln!(out, "📧 MAIL STRUCTURE ANALYSIS (with byte offsets)");
        let _ = writeln!(out, "{}", "=".repeat(80));

        let _ = writeln!(out, "\n📋 HEADERS:");
        let _ = writeln!(out, "  Subject: {}", self.subject);
        let _ = writeln!(out, "  From: {}", self.from);
        let _ = writeln!(out, "  Date: {}", self.date);

        let _ = writeln!(out, "\n📊 STATISTICS:");
        let _ = writeln!(
            out,
            "  Total size: {:.2} KB",
            self.total_size as f64 / 1024.0
        );
        let _ = writeln!(out, "  Parts: {}", self.parts.len());
        let _ = writeln!(out, "  Attachments: {}", self.attachment_count);
        let _ = writeln!(out, "  Base64 encoded parts: {}", self.base64_count);
        let _ = writeln!(out, "  Structure depth: {}", self.structure_depth);
        let _ = writeln!(out, "  Raw offsets tracked: {}", self.raw_offsets.len());

        let _ = writeln!(out, "\n🔍 DETAILED STRUCTURE WITH OFFSETS:");
        for (i, part) in self.parts.iter().enumerate() {
            Self::print_part_with_offsets(out, part, i, part.depth.saturating_sub(1));
        }

        self.write_compression_analysis(out);
        self.write_reconstruction_info(out);
    }

    /// Print a brief summary of the email
    pub fn print_brief_summary(&self) {
        let mut out = std::io::stdout().lock();
        self.write_brief_summary(&mut out);
    }

    /// Write the brief summary to a writer.
    pub fn write_brief_summary<W: std::io::Write>(&self, out: &mut W) {
        let _ = writeln!(out, "Subject: {}", self.subject);
        let _ = writeln!(out, "From: {}", self.from);
        let _ = writeln!(out, "Date: {}", self.date);
        let _ = writeln!(
            out,
            "Size: {:.2} KB | Parts: {} | Attachments: {}",
            self.total_size as f64 / 1024.0,
            self.parts.len(),
            self.attachment_count
        );
    }

    fn print_part_with_offsets<W: std::io::Write>(
        out: &mut W,
        part: &MailPartSummary,
        index: usize,
        depth: usize,
    ) {
        let indent = "  ".repeat(depth);
        let prefix = if depth == 0 {
            format!("Part {}:", index + 1)
        } else {
            format!("└─ Subpart {}:", index + 1)
        };

        let _ = writeln!(out, "{}{} {}", indent, prefix, part.content_type);

        if let Some(filename) = &part.filename {
            let _ = writeln!(out, "{}   📎 Attachment: {}", indent, filename);
        }

        let _ = writeln!(
            out,
            "{}   📏 Size: {} bytes (encoded: {} bytes)",
            indent, part.size, part.encoded_size
        );
        let _ = writeln!(out, "{}   🔧 Encoding: {}", indent, part.encoding);
        let _ = writeln!(
            out,
            "{}   📍 Offsets: {}..{} (length: {})",
            indent,
            part.offset_start,
            part.offset_end,
            part.offset_end.saturating_sub(part.offset_start)
        );

        if part.is_base64 || part.is_quoted_printable {
            let overhead = part.encoded_size.saturating_sub(part.size);
            let _ = writeln!(out, "{}   💾 Encoding overhead: {} bytes", indent, overhead);
        }
    }

    fn write_compression_analysis<W: std::io::Write>(&self, out: &mut W) {
        let encoded_parts: Vec<&MailPartSummary> = self
            .parts
            .iter()
            .filter(|p| p.is_base64 || p.is_quoted_printable)
            .collect();

        let total_encoded: usize = encoded_parts.iter().map(|p| p.encoded_size).sum();
        let total_decoded: usize = encoded_parts.iter().map(|p| p.size).sum();
        let overhead = total_encoded.saturating_sub(total_decoded);

        let _ = writeln!(out, "\n💡 COMPRESSION POTENTIAL:");
        let _ = writeln!(
            out,
            "  Encoded parts (Base64/QP): {} (total encoded: {} bytes)",
            encoded_parts.len(),
            total_encoded
        );
        let _ = writeln!(out, "  Decoded size: {} bytes", total_decoded);
        let _ = writeln!(out, "  Encoding overhead: {} bytes", overhead);
        let _ = writeln!(
            out,
            "  Potential size after decoding: {} bytes",
            self.total_size.saturating_sub(overhead)
        );

        if self.total_size > 0 {
            let _ = writeln!(
                out,
                "  Potential compression ratio: {:.1}% of original",
                ((self.total_size.saturating_sub(overhead)) as f64 / self.total_size as f64)
                    * 100.0
            );
        }

        if !encoded_parts.is_empty() {
            let _ = writeln!(out, "\n  Encoded parts details:");
            for part in encoded_parts {
                let overhead = part.encoded_size.saturating_sub(part.size);
                let label = part.filename.as_deref().unwrap_or(&part.content_type);
                let _ = writeln!(
                    out,
                    "    - {} ({} bytes → {} bytes, overhead: {})",
                    label, part.encoded_size, part.size, overhead
                );
            }
        }
    }

    fn write_reconstruction_info<W: std::io::Write>(&self, out: &mut W) {
        let _ = writeln!(out, "\n🔧 RECONSTRUCTION INFO:");
        let _ = writeln!(
            out,
            "  Total parts with offsets: {}",
            self.raw_offsets.len()
        );
        let _ = writeln!(out, "  Offset ranges:");

        for (i, (start, end)) in self.raw_offsets.iter().enumerate() {
            let _ = writeln!(
                out,
                "    Part {}: {}..{} ({} bytes)",
                i + 1,
                start,
                end,
                end.saturating_sub(*start)
            );
        }
    }
}
