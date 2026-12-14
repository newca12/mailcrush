//! Base64 encoding helpers with metadata for byte-identical reconstruction.
//!
//! [`decode_base64_with_meta`] records the exact line structure of the
//! original encoded body — line lengths, line endings (CRLF/LF), trailing
//! whitespace, and whitespace embedded between Base64 characters — so that
//! [`encode_base64_with_meta`] can reproduce the original bytes exactly.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};

use crate::error::MailCrushError;

/// Metadata describing how a Base64 body was laid out in the original email.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Base64Meta {
    /// Length of each line (excluding line ending) - counts only base64 chars
    pub line_lengths: Vec<usize>,
    /// Line ending used for each line (true = CRLF, false = LF)
    pub line_endings: Vec<bool>,
    /// Whether there's a trailing line ending after the last line
    pub has_trailing_newline: bool,
    /// Trailing whitespace on each line (after base64 chars, before line ending)
    pub trailing_whitespace: Vec<Vec<u8>>,
    /// Embedded whitespace within each line: Vec of (position, whitespace_bytes).
    /// Position is in terms of base64 characters (before the whitespace).
    pub embedded_whitespace: Vec<Vec<(usize, Vec<u8>)>>,
}

/// Decode Base64 content and extract metadata for byte-identical reconstruction.
pub fn decode_base64_with_meta(data: &[u8]) -> Result<(Vec<u8>, Base64Meta), MailCrushError> {
    let mut meta = Base64Meta::default();
    let mut cleaned = Vec::with_capacity(data.len());
    let mut current_line_len = 0; // Count of base64 characters only
    let mut current_trailing_ws = Vec::new();
    let mut current_embedded_ws: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut in_trailing_ws = false;
    let mut i = 0;

    while i < data.len() {
        let b = data[i];

        if b == b'\r' && i + 1 < data.len() && data[i + 1] == b'\n' {
            // CRLF line ending
            meta.line_lengths.push(current_line_len);
            meta.line_endings.push(true);
            meta.trailing_whitespace.push(current_trailing_ws.clone());
            meta.embedded_whitespace.push(current_embedded_ws.clone());
            current_line_len = 0;
            current_trailing_ws.clear();
            current_embedded_ws.clear();
            in_trailing_ws = false;
            i += 2;
        } else if b == b'\n' {
            // LF line ending
            meta.line_lengths.push(current_line_len);
            meta.line_endings.push(false);
            meta.trailing_whitespace.push(current_trailing_ws.clone());
            meta.embedded_whitespace.push(current_embedded_ws.clone());
            current_line_len = 0;
            current_trailing_ws.clear();
            current_embedded_ws.clear();
            in_trailing_ws = false;
            i += 1;
        } else if b == b' ' || b == b'\t' {
            // Whitespace - could be trailing or embedded
            in_trailing_ws = true;
            current_trailing_ws.push(b);
            i += 1;
        } else {
            // Base64 character (or invalid byte: the decode below will fail
            // and the caller falls back to storing the raw content)
            if in_trailing_ws {
                // Whitespace was embedded, not trailing - record its position
                current_embedded_ws.push((current_line_len, current_trailing_ws.clone()));
                current_trailing_ws.clear();
                in_trailing_ws = false;
            }
            cleaned.push(b);
            current_line_len += 1;
            i += 1;
        }
    }

    // Handle last line (if no trailing newline)
    if current_line_len > 0 || !current_trailing_ws.is_empty() {
        meta.line_lengths.push(current_line_len);
        meta.line_endings.push(false); // No line ending for last line without newline
        meta.trailing_whitespace.push(current_trailing_ws);
        meta.embedded_whitespace.push(current_embedded_ws);
        meta.has_trailing_newline = false;
    } else if !meta.line_lengths.is_empty() {
        meta.has_trailing_newline = true;
    }

    let decoded = BASE64_STANDARD
        .decode(&cleaned)
        .map_err(|e| MailCrushError::ParseError(format!("Base64 decode failed: {}", e)))?;

    Ok((decoded, meta))
}

/// Encode data to Base64 using original metadata for byte-identical output.
pub fn encode_base64_with_meta(data: &[u8], meta: &Base64Meta) -> Vec<u8> {
    let encoded = BASE64_STANDARD.encode(data);
    let encoded_bytes = encoded.as_bytes();
    let mut result = Vec::with_capacity(encoded.len() + meta.line_lengths.len() * 2);
    let mut pos = 0;

    for (i, &line_len) in meta.line_lengths.iter().enumerate() {
        let embedded_ws: &[(usize, Vec<u8>)] = meta
            .embedded_whitespace
            .get(i)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        // Build this line with embedded whitespace inserted at correct positions
        let line_end = (pos + line_len).min(encoded_bytes.len());
        let mut line_pos = 0; // Position within this line's base64 chars
        let mut ws_idx = 0; // Index into embedded_ws

        while pos + line_pos < line_end {
            while ws_idx < embedded_ws.len() && embedded_ws[ws_idx].0 == line_pos {
                result.extend_from_slice(&embedded_ws[ws_idx].1);
                ws_idx += 1;
            }
            if pos + line_pos < encoded_bytes.len() {
                result.push(encoded_bytes[pos + line_pos]);
            }
            line_pos += 1;
        }

        // Any remaining embedded whitespace at the end of the line's chars
        while ws_idx < embedded_ws.len() && embedded_ws[ws_idx].0 == line_pos {
            result.extend_from_slice(&embedded_ws[ws_idx].1);
            ws_idx += 1;
        }

        pos = line_end;

        if let Some(ws) = meta.trailing_whitespace.get(i) {
            result.extend_from_slice(ws);
        }

        let is_last_line = i == meta.line_lengths.len() - 1;
        if !is_last_line || meta.has_trailing_newline {
            if meta.line_endings.get(i).is_some_and(|&crlf| crlf) {
                result.extend_from_slice(b"\r\n");
            } else {
                result.extend_from_slice(b"\n");
            }
        }
    }

    // Handle any remaining encoded data (shouldn't happen with correct metadata)
    if pos < encoded_bytes.len() {
        result.extend_from_slice(&encoded_bytes[pos..]);
    }

    result
}

/// Encode data to Base64 with standard 76-char CRLF line wrapping (MIME).
pub fn encode_base64(data: &[u8]) -> Vec<u8> {
    let encoded = BASE64_STANDARD.encode(data);
    let mut result = Vec::with_capacity(encoded.len() + encoded.len() / 76);

    for (i, chunk) in encoded.as_bytes().chunks(76).enumerate() {
        if i > 0 {
            result.extend_from_slice(b"\r\n");
        }
        result.extend_from_slice(chunk);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_roundtrip() {
        let original = b"Hello, World! This is a test message.";
        let encoded = encode_base64(original);
        let (decoded, _) = decode_base64_with_meta(&encoded).unwrap();
        assert_eq!(original.to_vec(), decoded);
    }

    #[test]
    fn byte_identical_roundtrip() {
        let test_cases: Vec<&[u8]> = vec![
            b"SGVsbG8sIFdvcmxkIQ==\r\n",
            b"SGVsbG8sIFdvcmxkIQ==\n",
            b"SGVsbG8sIFdvcmxkIQ==",
            b"SGVsbG8s\r\nIFdvcmxkIQ==\r\n",
            b"SGVsbG8s\nIFdvcmxkIQ==\n",
            b"SGVsbG8sIFdvcmxkIQ== \r\n",
            // Embedded whitespace inside a line
            b"SGVs bG8s\tIFdv cmxkIQ==\n",
            b"VGhpcyBpcyBhIGxvbmdlciB0ZXN0IG1lc3NhZ2UgdGhhdCBzcGFucyBtdWx0aXBs\r\nZSBsaW5lcyBvZiBiYXNlNjQgZW5jb2RlZCBjb250ZW50Lg==\r\n",
        ];

        for (i, original_encoded) in test_cases.iter().enumerate() {
            let (decoded, meta) = decode_base64_with_meta(original_encoded).unwrap();
            let re_encoded = encode_base64_with_meta(&decoded, &meta);
            assert_eq!(
                *original_encoded,
                re_encoded.as_slice(),
                "Test case {} failed:\nOriginal: {:?}\nRe-encoded: {:?}",
                i,
                String::from_utf8_lossy(original_encoded),
                String::from_utf8_lossy(&re_encoded)
            );
        }
    }
}
