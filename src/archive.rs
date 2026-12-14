//! `.mcr` archive serialization (write) and parsing (read).
//!
//! The writer emits **MCR7** (all lengths are `u64`, so emails above 4 GiB
//! are supported up to the absolute limits below):
//!
//! ```text
//! header:  "MCR7" | original_size u64 LE | num_parts u64 LE
//!          | structure_uncompressed_len u64 LE
//!          | structure_compressed_len u64 LE
//! structure: zstd-compressed email skeleton (headers/boundaries with
//!          part bodies removed)
//! per part: placeholder_offset u64 LE | algorithm u8 | encoding u8
//!          | was_base64_decoded u8 | original_body_len u64 LE
//!          | compressed_len u64 LE | compressed data
//!          | sha256(decoded body) as 64 ascii hex bytes (zero padded)
//!          | base64_meta_len u64 LE | base64 metadata
//! footer:  sha256(original email) as 64 ascii hex bytes
//! ```
//!
//! Base64 metadata (MCR6/MCR7): `num_lines`, then per line `line_len`,
//! `is_crlf u8`, `trailing_ws_len`, trailing bytes, `num_embedded`, then per
//! embedded run `position`, `len`, bytes; finally `has_trailing_newline u8`.
//! Lengths/counts are `u32` in MCR6 and `u64` in MCR7.
//!
//! The reader also accepts MCR3 (no Base64 metadata, uncompressed
//! structure), MCR4 (metadata without embedded whitespace, uncompressed
//! structure), MCR5 (previous metadata format, compressed structure) and
//! MCR6. Legacy files cannot reproduce whitespace embedded inside Base64
//! lines, since it was never stored, and have no whole-email footer hash.
//!
//! Reading is streaming: parts are decompressed and written out one at a
//! time (the skeleton is the only large in-memory buffer, capped by
//! [`MAX_STRUCTURE_LEN`]). Absolute caps ([`MAX_PART_DECOMPRESSED_LEN`],
//! [`MAX_RECONSTRUCTED_LEN`]) bound decompression regardless of header
//! claims.

use std::io::{self, Read, Seek, SeekFrom, Write};

use sha2::{Digest, Sha256};

use crate::compressor::{CompressedPart, CompressionAlgorithm, EmailCompressor};
use crate::encoding::{Base64Meta, encode_base64, encode_base64_with_meta};
use crate::error::MailCrushError;

/// Maximum decompressed skeleton (structure) size accepted from an archive.
pub const MAX_STRUCTURE_LEN: u64 = 1 << 30; // 1 GiB
/// Maximum decompressed size of a single part.
pub const MAX_PART_DECOMPRESSED_LEN: u64 = 1 << 34; // 16 GiB
/// Maximum reconstructed email size.
pub const MAX_RECONSTRUCTED_LEN: u64 = (1 << 34) + (1 << 30); // 16 GiB + 1 GiB
/// Maximum Base64 metadata payload per part.
pub const MAX_META_LEN: u64 = 1 << 30; // 1 GiB

const MAGIC_V7: &[u8; 4] = b"MCR7";
const HEADER_V7_LEN: usize = 36;

/// Statistics about a written archive.
#[derive(Debug, Clone, Copy)]
pub struct ArchiveStats {
    /// Size of the email skeleton before compression
    pub structure_original_len: usize,
    /// Size of the compressed skeleton
    pub structure_compressed_len: usize,
    /// Sum of original (encoded) part body sizes
    pub parts_original_len: usize,
    /// Sum of compressed part payload sizes
    pub parts_compressed_len: usize,
    /// Total archive size in bytes
    pub archive_len: usize,
}

fn algo_byte(algo: CompressionAlgorithm) -> u8 {
    match algo {
        CompressionAlgorithm::None => 0,
        CompressionAlgorithm::Lz4 => 1,
        CompressionAlgorithm::Zstd => 2,
        CompressionAlgorithm::Gzip => 3,
    }
}

fn algo_from_byte(byte: u8) -> Result<CompressionAlgorithm, MailCrushError> {
    match byte {
        0 => Ok(CompressionAlgorithm::None),
        1 => Ok(CompressionAlgorithm::Lz4),
        2 => Ok(CompressionAlgorithm::Zstd),
        3 => Ok(CompressionAlgorithm::Gzip),
        _ => Err(MailCrushError::ParseError(format!(
            "Unknown compression algorithm: {}",
            byte
        ))),
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Serialize an archive from raw email bytes plus compressed parts.
///
/// The writer must be seekable and positioned at the start of an empty
/// output (the header is written as a placeholder, the structure is
/// streamed first, then the header is filled in by seeking back).
pub fn write_archive_to_writer<W: Write + Seek>(
    writer: W,
    raw_content: &[u8],
    parts: &[CompressedPart],
    level: u8,
) -> Result<ArchiveStats, MailCrushError> {
    // Content parts (containers live only in the skeleton), sorted by body
    // offset so the skeleton can be built left-to-right in one pass.
    let mut content_parts: Vec<&CompressedPart> =
        parts.iter().filter(|p| !p.is_container).collect();
    content_parts.sort_by_key(|p| p.offset_body);

    let mut last_end = 0usize;
    let mut parts_original_len = 0usize;
    let mut parts_compressed_len = 0usize;
    for part in &content_parts {
        if part.offset_body < last_end || part.offset_end > raw_content.len() {
            return Err(MailCrushError::InvalidStructure(format!(
                "Part {} has overlapping or out-of-bounds offsets {}..{}",
                part.part_index + 1,
                part.offset_body,
                part.offset_end
            )));
        }
        last_end = part.offset_end;
        parts_original_len += part.offset_end - part.offset_body;
        parts_compressed_len += part.data.len();
    }

    let mut writer = writer;
    // Placeholder header, filled in after the compressed structure size
    // is known (streaming the structure first avoids buffering it).
    writer.write_all(&[0u8; HEADER_V7_LEN])?;

    let mut structure_original_len: u64 = 0;
    let mut placeholder_offsets: Vec<u64> = Vec::with_capacity(content_parts.len());
    let compressed_structure_len: u64;
    {
        let counting = CountingWriter {
            inner: &mut writer,
            count: 0,
        };
        let mut encoder = zstd::Encoder::new(counting, level.clamp(1, 9) as i32).map_err(|e| {
            MailCrushError::compression("Failed to compress structure", Some(Box::new(e)))
        })?;
        let mut last = 0usize;
        for part in &content_parts {
            let slice = &raw_content[last..part.offset_body];
            encoder.write_all(slice)?;
            placeholder_offsets.push(structure_original_len + slice.len() as u64);
            structure_original_len += slice.len() as u64;
            last = part.offset_end;
        }
        let tail = &raw_content[last..];
        encoder.write_all(tail)?;
        structure_original_len += tail.len() as u64;
        let counting = encoder.finish().map_err(MailCrushError::IoError)?;
        compressed_structure_len = counting.count;
    }

    // Fill in the real header, then append the part records.
    writer.seek(SeekFrom::Start(0))?;
    writer.write_all(MAGIC_V7)?;
    writer.write_all(&(raw_content.len() as u64).to_le_bytes())?;
    writer.write_all(&(content_parts.len() as u64).to_le_bytes())?;
    writer.write_all(&structure_original_len.to_le_bytes())?;
    writer.write_all(&compressed_structure_len.to_le_bytes())?;
    writer.seek(SeekFrom::End(0))?;

    let mut counting = CountingWriter {
        inner: writer,
        count: HEADER_V7_LEN as u64 + compressed_structure_len,
    };

    for (i, part) in content_parts.iter().enumerate() {
        counting.write_all(&placeholder_offsets[i].to_le_bytes())?;
        counting.write_u8(algo_byte(part.algorithm))?;
        counting.write_u8(u8::from(part.original_encoding))?;
        counting.write_u8(u8::from(part.was_base64_decoded))?;

        let original_body_len = (part.offset_end - part.offset_body) as u64;
        counting.write_all(&original_body_len.to_le_bytes())?;
        counting.write_all(&(part.data.len() as u64).to_le_bytes())?;
        counting.write_all(&part.data)?;

        // SHA-256 of decoded body, as 64 ascii hex bytes (zero padded)
        let mut hash_padded = [0u8; 64];
        let hash_bytes = part.original_hash.as_bytes();
        let copy_len = hash_bytes.len().min(64);
        hash_padded[..copy_len].copy_from_slice(&hash_bytes[..copy_len]);
        counting.write_all(&hash_padded)?;

        match &part.base64_meta {
            Some(meta) => {
                let meta_len = meta_v7_len(meta);
                counting.write_all(&meta_len.to_le_bytes())?;
                write_meta_v7(&mut counting, meta)?;
            }
            None => counting.write_all(&0u64.to_le_bytes())?,
        }
    }

    // Footer: SHA-256 of the complete original email.
    counting.write_all(EmailCompressor::hash_data(raw_content).as_bytes())?;

    Ok(ArchiveStats {
        structure_original_len: structure_original_len as usize,
        structure_compressed_len: compressed_structure_len as usize,
        parts_original_len,
        parts_compressed_len,
        archive_len: counting.count as usize,
    })
}

/// Serialize an archive into memory (see [`write_archive_to_writer`]).
pub fn write_archive(
    raw_content: &[u8],
    parts: &[CompressedPart],
    level: u8,
) -> Result<(Vec<u8>, ArchiveStats), MailCrushError> {
    let mut cursor = io::Cursor::new(Vec::new());
    let stats = write_archive_to_writer(&mut cursor, raw_content, parts, level)?;
    Ok((cursor.into_inner(), stats))
}

struct CountingWriter<W: Write> {
    inner: W,
    count: u64,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

trait WriteU8 {
    fn write_u8(&mut self, byte: u8) -> io::Result<()>;
}

impl<W: Write> WriteU8 for W {
    fn write_u8(&mut self, byte: u8) -> io::Result<()> {
        self.write_all(&[byte])
    }
}

fn meta_v7_len(meta: &Base64Meta) -> u64 {
    let mut len: u64 = 8 + 1; // num_lines + has_trailing_newline
    for (i, line_len) in meta.line_lengths.iter().enumerate() {
        len += 8 + 1 + 8; // line_len, is_crlf, trailing len
        len += meta
            .trailing_whitespace
            .get(i)
            .map(|v| v.len() as u64)
            .unwrap_or(0);
        len += 8; // embedded count
        if let Some(embedded) = meta.embedded_whitespace.get(i) {
            for (_pos, bytes) in embedded {
                len += 16 + bytes.len() as u64;
            }
        }
        let _ = line_len;
    }
    len
}

fn write_meta_v7<W: Write>(w: &mut W, meta: &Base64Meta) -> Result<(), MailCrushError> {
    w.write_all(&(meta.line_lengths.len() as u64).to_le_bytes())?;
    for (i, &line_len) in meta.line_lengths.iter().enumerate() {
        w.write_all(&(line_len as u64).to_le_bytes())?;
        let is_crlf = meta.line_endings.get(i).is_some_and(|&c| c);
        w.write_u8(u8::from(is_crlf))?;

        let trailing: &[u8] = meta
            .trailing_whitespace
            .get(i)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        w.write_all(&(trailing.len() as u64).to_le_bytes())?;
        w.write_all(trailing)?;

        let embedded: &[(usize, Vec<u8>)] = meta
            .embedded_whitespace
            .get(i)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        w.write_all(&(embedded.len() as u64).to_le_bytes())?;
        for (pos, bytes) in embedded {
            w.write_all(&(*pos as u64).to_le_bytes())?;
            w.write_all(&(bytes.len() as u64).to_le_bytes())?;
            w.write_all(bytes)?;
        }
    }
    w.write_u8(u8::from(meta.has_trailing_newline))?;
    Ok(())
}

/// Byte-counting writer that also maintains the whole-email hash and
/// enforces the absolute reconstructed-size cap.
struct OverallWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    count: u64,
}

impl<W: Write> Write for OverallWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.count + buf.len() as u64 > MAX_RECONSTRUCTED_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "reconstructed email exceeds the absolute size limit",
            ));
        }
        self.hasher.update(buf);
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Writer for one decompressed part: hashes the bytes, forwards them to the
/// overall writer, and enforces the part's declared length limit.
struct PartWriter<'a, W: Write> {
    overall: &'a mut OverallWriter<W>,
    hasher: Sha256,
    count: u64,
    limit: u64,
}

impl<W: Write> Write for PartWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.count + buf.len() as u64 > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "decompressed part exceeds its declared length",
            ));
        }
        self.hasher.update(buf);
        self.overall.write_all(buf)?;
        self.count += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.overall.flush()
    }
}

fn map_part_write_error(index: usize, e: io::Error) -> MailCrushError {
    if e.kind() == io::ErrorKind::InvalidInput {
        MailCrushError::ParseError(format!("Part {} decompression failed: {}", index + 1, e))
    } else {
        MailCrushError::IoError(e)
    }
}

/// Cursor over archive bytes (header/meta parsing) with checked reads.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], MailCrushError> {
        if self.remaining() < n {
            return Err(MailCrushError::ParseError(
                "File truncated: unexpected end of .mcr archive".to_string(),
            ));
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, MailCrushError> {
        Ok(self.take(1)?[0])
    }

    fn u16_le(&mut self) -> Result<u16, MailCrushError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32_le(&mut self) -> Result<u32, MailCrushError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64_le(&mut self) -> Result<u64, MailCrushError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
}

fn parse_meta_legacy(bytes: &[u8]) -> Result<Base64Meta, MailCrushError> {
    let mut cur = Cursor::new(bytes);
    let num_lines = cur.u32_le()? as usize;
    if num_lines > bytes.len() / 4 + 1 {
        return Err(MailCrushError::ParseError(
            "Invalid base64 metadata: line count out of range".to_string(),
        ));
    }

    let mut meta = Base64Meta::default();
    for _ in 0..num_lines {
        let line_len = cur.u16_le()? as usize;
        let is_crlf = cur.u8()? != 0;
        let ws_len = cur.u8()? as usize;
        let ws = cur.take(ws_len)?.to_vec();
        meta.line_lengths.push(line_len);
        meta.line_endings.push(is_crlf);
        meta.trailing_whitespace.push(ws);
        meta.embedded_whitespace.push(Vec::new());
    }
    if cur.remaining() >= 1 {
        meta.has_trailing_newline = cur.u8()? != 0;
    }
    Ok(meta)
}

fn parse_meta_v6(bytes: &[u8]) -> Result<Base64Meta, MailCrushError> {
    let mut cur = Cursor::new(bytes);
    let num_lines = cur.u32_le()? as usize;
    if num_lines > bytes.len() / 13 + 1 {
        return Err(MailCrushError::ParseError(
            "Invalid base64 metadata: line count out of range".to_string(),
        ));
    }

    let mut meta = Base64Meta::default();
    for _ in 0..num_lines {
        let line_len = cur.u32_le()? as usize;
        let is_crlf = cur.u8()? != 0;
        let trailing_len = cur.u32_le()? as usize;
        let trailing = cur.take(trailing_len)?.to_vec();
        let num_embedded = cur.u32_le()? as usize;
        if num_embedded > cur.remaining() / 8 + 1 {
            return Err(MailCrushError::ParseError(
                "Invalid base64 metadata: embedded whitespace count out of range".to_string(),
            ));
        }
        let mut embedded = Vec::new();
        for _ in 0..num_embedded {
            let pos = cur.u32_le()? as usize;
            let len = cur.u32_le()? as usize;
            embedded.push((pos, cur.take(len)?.to_vec()));
        }
        meta.line_lengths.push(line_len);
        meta.line_endings.push(is_crlf);
        meta.trailing_whitespace.push(trailing);
        meta.embedded_whitespace.push(embedded);
    }
    meta.has_trailing_newline = cur.u8()? != 0;
    Ok(meta)
}

fn parse_meta_v7(bytes: &[u8]) -> Result<Base64Meta, MailCrushError> {
    let mut cur = Cursor::new(bytes);
    let to_usize = |v: u64| -> Result<usize, MailCrushError> {
        usize::try_from(v).map_err(|_| {
            MailCrushError::ParseError("Invalid base64 metadata: value out of range".to_string())
        })
    };
    let num_lines = to_usize(cur.u64_le()?)?;
    // Each line needs at least 8+1+8+8 = 25 bytes in the v7 format.
    if num_lines > bytes.len() / 25 + 1 {
        return Err(MailCrushError::ParseError(
            "Invalid base64 metadata: line count out of range".to_string(),
        ));
    }

    let mut meta = Base64Meta::default();
    for _ in 0..num_lines {
        let line_len = to_usize(cur.u64_le()?)?;
        let is_crlf = cur.u8()? != 0;
        let trailing_len = to_usize(cur.u64_le()?)?;
        let trailing = cur.take(trailing_len)?.to_vec();
        let num_embedded = to_usize(cur.u64_le()?)?;
        if num_embedded > cur.remaining() / 16 + 1 {
            return Err(MailCrushError::ParseError(
                "Invalid base64 metadata: embedded whitespace count out of range".to_string(),
            ));
        }
        let mut embedded = Vec::new();
        for _ in 0..num_embedded {
            let pos = to_usize(cur.u64_le()?)?;
            let len = to_usize(cur.u64_le()?)?;
            embedded.push((pos, cur.take(len)?.to_vec()));
        }
        meta.line_lengths.push(line_len);
        meta.line_endings.push(is_crlf);
        meta.trailing_whitespace.push(trailing);
        meta.embedded_whitespace.push(embedded);
    }
    meta.has_trailing_newline = cur.u8()? != 0;
    Ok(meta)
}

/// Sequential reader over an archive with checked field reads.
struct Src<R: Read> {
    inner: io::BufReader<R>,
}

impl<R: Read> Src<R> {
    fn new(reader: R) -> Self {
        Self {
            inner: io::BufReader::with_capacity(64 * 1024, reader),
        }
    }

    fn read_field(&mut self, buf: &mut [u8]) -> Result<(), MailCrushError> {
        self.inner.read_exact(buf).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                MailCrushError::ParseError(
                    "File truncated: unexpected end of .mcr archive".to_string(),
                )
            } else {
                MailCrushError::IoError(e)
            }
        })
    }

    fn u8(&mut self) -> Result<u8, MailCrushError> {
        let mut b = [0u8; 1];
        self.read_field(&mut b)?;
        Ok(b[0])
    }

    fn u32_le(&mut self) -> Result<u32, MailCrushError> {
        let mut b = [0u8; 4];
        self.read_field(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn u64_le(&mut self) -> Result<u64, MailCrushError> {
        let mut b = [0u8; 8];
        self.read_field(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Read exactly `n` bytes, growing the buffer as data arrives (never
    /// pre-allocating from an untrusted length). `n` must be pre-validated
    /// against an absolute cap by the caller.
    fn take_vec(&mut self, n: u64) -> Result<Vec<u8>, MailCrushError> {
        let mut out = Vec::new();
        let mut remaining = n;
        let mut buf = [0u8; 64 * 1024];
        while remaining > 0 {
            let want = buf.len().min(remaining as usize);
            match self.inner.read(&mut buf[..want]) {
                Ok(0) => {
                    return Err(MailCrushError::ParseError(
                        "File truncated: unexpected end of .mcr archive".to_string(),
                    ));
                }
                Ok(read) => {
                    out.extend_from_slice(&buf[..read]);
                    remaining -= read as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(MailCrushError::IoError(e)),
            }
        }
        Ok(out)
    }

    fn ensure_eof(&mut self) -> Result<(), MailCrushError> {
        let mut b = [0u8; 1];
        match self.inner.read(&mut b) {
            Ok(0) => Ok(()),
            Ok(_) => Err(MailCrushError::ParseError(
                "Invalid .mcr archive: trailing bytes after final part".to_string(),
            )),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => self.ensure_eof(),
            Err(e) => Err(MailCrushError::IoError(e)),
        }
    }
}

/// Read the stored part hash and Base64 metadata that follow a part payload.
fn read_hash_and_meta<R: Read>(
    src: &mut Src<R>,
    version: u8,
    part_idx: u64,
) -> Result<(String, Option<Base64Meta>), MailCrushError> {
    let mut hash_buf = [0u8; 64];
    src.read_field(&mut hash_buf)?;
    let stored_hash = String::from_utf8_lossy(&hash_buf)
        .trim_end_matches('\0')
        .to_string();

    let base64_meta = if version >= 4 {
        let meta_len: u64 = if version >= 7 {
            src.u64_le()?
        } else {
            src.u32_le()? as u64
        };
        if meta_len == 0 {
            None
        } else {
            if meta_len > MAX_META_LEN {
                return Err(MailCrushError::ParseError(format!(
                    "Part {} metadata length {} exceeds limit {}",
                    part_idx + 1,
                    meta_len,
                    MAX_META_LEN
                )));
            }
            let meta_bytes = src.take_vec(meta_len)?;
            let meta = if version >= 7 {
                parse_meta_v7(&meta_bytes)?
            } else if version >= 6 {
                parse_meta_v6(&meta_bytes)?
            } else {
                parse_meta_legacy(&meta_bytes)?
            };
            Some(meta)
        }
    } else {
        None
    };

    Ok((stored_hash, base64_meta))
}

/// Parse an `.mcr` archive from a slice and return the reconstructed email.
pub fn read_archive(data: &[u8]) -> Result<Vec<u8>, MailCrushError> {
    let mut out = Vec::new();
    read_archive_to_writer(io::Cursor::new(data), &mut out)?;
    Ok(out)
}

/// Parse an `.mcr` archive (MCR3–MCR7) from `reader`, streaming the
/// reconstructed email to `writer`. Returns the reconstructed size.
///
/// Integrity is enforced: every part's decompressed body must match its
/// stored SHA-256, the reconstructed size must match the header, and
/// MCR6/MCR7 archives must match the whole-email footer hash. Absolute
/// caps bound structure/part/total sizes regardless of header claims.
/// Parts must be stored in increasing placeholder order (as written).
pub fn read_archive_to_writer<R: Read, W: Write>(
    reader: R,
    writer: W,
) -> Result<u64, MailCrushError> {
    let mut src = Src::new(reader);
    let mut overall = OverallWriter {
        inner: writer,
        hasher: Sha256::new(),
        count: 0,
    };

    let mut magic = [0u8; 4];
    src.read_field(&mut magic)?;
    let version: u8 = match &magic {
        b"MCR3" => 3,
        b"MCR4" => 4,
        b"MCR5" => 5,
        b"MCR6" => 6,
        b"MCR7" => 7,
        other => {
            return Err(MailCrushError::ParseError(format!(
                "Invalid magic number: expected 'MCR3'..'MCR7', got '{}'",
                String::from_utf8_lossy(other)
            )));
        }
    };

    let (original_size, num_parts, structure_len): (u64, u64, u64) = if version >= 7 {
        (src.u64_le()?, src.u64_le()?, src.u64_le()?)
    } else {
        (
            src.u32_le()? as u64,
            src.u32_le()? as u64,
            src.u32_le()? as u64,
        )
    };
    // For MCR7 the compressed structure length field follows; for older
    // versions it is only present from MCR5 on. Read it in the structure
    // step below where the branch is taken.

    if structure_len > MAX_STRUCTURE_LEN {
        return Err(MailCrushError::ParseError(format!(
            "Invalid .mcr archive: structure size {} exceeds limit {}",
            structure_len, MAX_STRUCTURE_LEN
        )));
    }
    if original_size > MAX_RECONSTRUCTED_LEN {
        return Err(MailCrushError::ParseError(format!(
            "Invalid .mcr archive: reconstructed size {} exceeds limit {}",
            original_size, MAX_RECONSTRUCTED_LEN
        )));
    }

    let structure_data: Vec<u8> = if version >= 5 {
        let compressed_len = if version >= 7 {
            src.u64_le()?
        } else {
            src.u32_le()? as u64
        };
        if compressed_len > MAX_STRUCTURE_LEN + (64 << 20) {
            return Err(MailCrushError::ParseError(
                "Invalid .mcr archive: compressed structure exceeds limit".to_string(),
            ));
        }
        let compressed = src.take_vec(compressed_len)?;
        let decompressed = EmailCompressor::decompress_limited(
            &compressed,
            CompressionAlgorithm::Zstd,
            structure_len as usize,
        )
        .map_err(|e| MailCrushError::ParseError(format!("Invalid structure data: {}", e)))?;
        if decompressed.len() as u64 != structure_len {
            return Err(MailCrushError::ParseError(format!(
                "Structure size mismatch: header says {}, decompressed {}",
                structure_len,
                decompressed.len()
            )));
        }
        decompressed
    } else {
        src.take_vec(structure_len)?
    };

    let mut structure_pos: usize = 0;

    for part_idx in 0..num_parts {
        let placeholder_u64: u64 = if version >= 7 {
            src.u64_le()?
        } else {
            src.u32_le()? as u64
        };
        let placeholder_offset = usize::try_from(placeholder_u64).map_err(|_| {
            MailCrushError::ParseError("Invalid .mcr archive: placeholder out of range".into())
        })?;
        let algorithm = algo_from_byte(src.u8()?)?;
        let encoding_byte = src.u8()?;
        match encoding_byte {
            0..=2 => {}
            _ => {
                return Err(MailCrushError::ParseError(format!(
                    "Unknown encoding: {}",
                    encoding_byte
                )));
            }
        }
        let was_base64_decoded = src.u8()? != 0;
        let original_body_len: u64 = if version >= 7 {
            src.u64_le()?
        } else {
            src.u32_le()? as u64
        };
        let compressed_len: u64 = if version >= 7 {
            src.u64_le()?
        } else {
            src.u32_le()? as u64
        };

        if original_body_len > MAX_PART_DECOMPRESSED_LEN {
            return Err(MailCrushError::ParseError(format!(
                "Part {} decompressed length {} exceeds limit {}",
                part_idx + 1,
                original_body_len,
                MAX_PART_DECOMPRESSED_LEN
            )));
        }
        if placeholder_offset > structure_data.len() || placeholder_offset < structure_pos {
            return Err(MailCrushError::ParseError(format!(
                "Invalid .mcr archive: part {} placeholder {} out of range or order (structure {} bytes)",
                part_idx + 1,
                placeholder_offset,
                structure_data.len()
            )));
        }

        // Skeleton bytes before this part's placeholder.
        overall
            .write_all(&structure_data[structure_pos..placeholder_offset])
            .map_err(|e| {
                if e.kind() == io::ErrorKind::InvalidInput {
                    MailCrushError::ParseError(e.to_string())
                } else {
                    MailCrushError::IoError(e)
                }
            })?;
        structure_pos = placeholder_offset;

        // Decompress this part with streaming hash/limit enforcement. For
        // Base64 parts the decompressed bytes are re-encoded afterwards,
        // so they are buffered (bounded by the part cap); all other parts
        // stream straight to the output.
        // Archive layout per part: payload, then hash, then metadata.
        // The payload must be consumed before hash/metadata can be read.
        let (stored_hash, decompressed_hash, decompressed_count) = if was_base64_decoded {
            if compressed_len > MAX_PART_DECOMPRESSED_LEN + (64 << 20) {
                return Err(MailCrushError::ParseError(format!(
                    "Part {} compressed length exceeds limit",
                    part_idx + 1
                )));
            }
            let payload = src.take_vec(compressed_len)?;
            let (stored_hash, base64_meta) = read_hash_and_meta(&mut src, version, part_idx)?;
            let decompressed = EmailCompressor::decompress_limited(
                &payload,
                algorithm,
                original_body_len as usize,
            )
            .map_err(|e| {
                MailCrushError::ParseError(format!(
                    "Part {} decompression failed: {}",
                    part_idx + 1,
                    e
                ))
            })?;
            let encoded = match &base64_meta {
                Some(meta) => encode_base64_with_meta(&decompressed, meta),
                None => encode_base64(&decompressed),
            };
            let hash = hex_bytes(&{
                let mut h = Sha256::new();
                h.update(&decompressed);
                h.finalize()
            });
            overall.write_all(&encoded).map_err(|e| {
                if e.kind() == io::ErrorKind::InvalidInput {
                    MailCrushError::ParseError(e.to_string())
                } else {
                    MailCrushError::IoError(e)
                }
            })?;
            (stored_hash, hash, decompressed.len() as u64)
        } else {
            let mut part_writer = PartWriter {
                overall: &mut overall,
                hasher: Sha256::new(),
                count: 0,
                limit: original_body_len,
            };
            let result: Result<(), MailCrushError> = match algorithm {
                CompressionAlgorithm::None => {
                    let copied = io::copy(
                        &mut src.inner.by_ref().take(compressed_len),
                        &mut part_writer,
                    )
                    .map_err(|e| map_part_write_error(part_idx as usize, e))?;
                    if copied != compressed_len {
                        Err(MailCrushError::ParseError(format!(
                            "File truncated: part {} payload shorter than declared",
                            part_idx + 1
                        )))
                    } else {
                        Ok(())
                    }
                }
                CompressionAlgorithm::Zstd | CompressionAlgorithm::Gzip => {
                    if compressed_len > MAX_PART_DECOMPRESSED_LEN + (64 << 20) {
                        Err(MailCrushError::ParseError(format!(
                            "Part {} compressed length exceeds limit",
                            part_idx + 1
                        )))
                    } else {
                        let payload = src.take_vec(compressed_len)?;
                        let copy_result = if algorithm == CompressionAlgorithm::Zstd {
                            match zstd::Decoder::new(io::Cursor::new(payload)) {
                                Ok(mut decoder) => io::copy(&mut decoder, &mut part_writer),
                                Err(e) => Err(e),
                            }
                        } else {
                            let mut decoder =
                                flate2::read::GzDecoder::new(io::Cursor::new(payload));
                            io::copy(&mut decoder, &mut part_writer)
                        };
                        copy_result
                            .map(|_| ())
                            .map_err(|e| map_part_write_error(part_idx as usize, e))
                    }
                }
                CompressionAlgorithm::Lz4 => {
                    if compressed_len > MAX_PART_DECOMPRESSED_LEN + (64 << 20) {
                        Err(MailCrushError::ParseError(format!(
                            "Part {} compressed length exceeds limit",
                            part_idx + 1
                        )))
                    } else {
                        let payload = src.take_vec(compressed_len)?;
                        match EmailCompressor::decompress_limited(
                            &payload,
                            CompressionAlgorithm::Lz4,
                            original_body_len as usize,
                        ) {
                            Ok(decompressed) => part_writer
                                .write_all(&decompressed)
                                .map_err(|e| map_part_write_error(part_idx as usize, e)),
                            Err(e) => Err(MailCrushError::ParseError(format!(
                                "Part {} decompression failed: {}",
                                part_idx + 1,
                                e
                            ))),
                        }
                    }
                }
            };
            result?;
            let (stored_hash, _meta) = read_hash_and_meta(&mut src, version, part_idx)?;
            (
                stored_hash,
                hex_bytes(&part_writer.hasher.clone().finalize()),
                part_writer.count,
            )
        };
        let _ = decompressed_count;

        if decompressed_hash != stored_hash {
            return Err(MailCrushError::ParseError(format!(
                "Integrity check failed for part {}: stored hash does not match decompressed body",
                part_idx + 1
            )));
        }
    }

    overall
        .write_all(&structure_data[structure_pos..])
        .map_err(|e| {
            if e.kind() == io::ErrorKind::InvalidInput {
                MailCrushError::ParseError(e.to_string())
            } else {
                MailCrushError::IoError(e)
            }
        })?;

    if version >= 6 {
        let mut footer = [0u8; 64];
        src.read_field(&mut footer)?;
        let expected = String::from_utf8_lossy(&footer)
            .trim_end_matches('\0')
            .to_string();
        let actual = hex_bytes(&overall.hasher.clone().finalize());
        if actual != expected {
            return Err(MailCrushError::ParseError(
                "Integrity check failed: whole-email hash mismatch".to_string(),
            ));
        }
    }

    src.ensure_eof()?;

    if overall.count != original_size {
        return Err(MailCrushError::ParseError(format!(
            "Reconstructed size mismatch: header says {}, got {}",
            original_size, overall.count
        )));
    }

    overall.flush()?;
    Ok(overall.count)
}
