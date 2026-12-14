//! Legacy-format reader tests (MCR3/MCR4 constructed byte-for-byte per the
//! historical layouts) and a deterministic mutation no-panic sweep.

use mailcrush::{EmailCompressor, MailAnalyzer, archive};

fn sample() -> Vec<u8> {
    std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/samples/sample.eml")).unwrap()
}

fn algo_byte(algo: mailcrush::CompressionAlgorithm) -> u8 {
    match algo {
        mailcrush::CompressionAlgorithm::None => 0,
        mailcrush::CompressionAlgorithm::Lz4 => 1,
        mailcrush::CompressionAlgorithm::Zstd => 2,
        mailcrush::CompressionAlgorithm::Gzip => 3,
    }
}

/// Build an MCR3 or MCR4 archive for `raw` using the current compressor's
/// parts, serialized in the historical layouts.
fn build_legacy(raw: &[u8], version: u8) -> Vec<u8> {
    let compressor = EmailCompressor::new(6);
    let (_report, parts) = compressor.compress_email_full(raw).unwrap();
    let mut content: Vec<_> = parts.iter().filter(|p| !p.is_container).collect();
    content.sort_by_key(|p| p.offset_body);

    // Skeleton: raw email with content bodies removed.
    let mut structure = Vec::new();
    let mut placeholders = Vec::new();
    let mut last = 0usize;
    for part in &content {
        structure.extend_from_slice(&raw[last..part.offset_body]);
        placeholders.push(structure.len());
        last = part.offset_end;
    }
    structure.extend_from_slice(&raw[last..]);

    let mut out = Vec::new();
    out.extend_from_slice(match version {
        3 => b"MCR3",
        _ => b"MCR4",
    });
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&(content.len() as u32).to_le_bytes());
    out.extend_from_slice(&(structure.len() as u32).to_le_bytes());
    out.extend_from_slice(&structure);

    for (i, part) in content.iter().enumerate() {
        out.extend_from_slice(&(placeholders[i] as u32).to_le_bytes());
        out.push(algo_byte(part.algorithm));
        out.push(u8::from(part.original_encoding));
        out.push(u8::from(part.was_base64_decoded));
        out.extend_from_slice(&((part.offset_end - part.offset_body) as u32).to_le_bytes());
        out.extend_from_slice(&(part.data.len() as u32).to_le_bytes());
        out.extend_from_slice(&part.data);
        let mut hash_padded = [0u8; 64];
        hash_padded[..part.original_hash.len().min(64)]
            .copy_from_slice(&part.original_hash.as_bytes()[..part.original_hash.len().min(64)]);
        out.extend_from_slice(&hash_padded);

        if version >= 4 {
            match &part.base64_meta {
                Some(meta) => {
                    let mut meta_bytes = Vec::new();
                    meta_bytes.extend_from_slice(&(meta.line_lengths.len() as u32).to_le_bytes());
                    for (j, &line_len) in meta.line_lengths.iter().enumerate() {
                        meta_bytes.extend_from_slice(&(line_len as u16).to_le_bytes());
                        meta_bytes.push(u8::from(meta.line_endings.get(j).is_some_and(|&c| c)));
                        let ws = meta
                            .trailing_whitespace
                            .get(j)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        meta_bytes.push(ws.len() as u8);
                        meta_bytes.extend_from_slice(ws);
                    }
                    meta_bytes.push(u8::from(meta.has_trailing_newline));
                    out.extend_from_slice(&(meta_bytes.len() as u32).to_le_bytes());
                    out.extend_from_slice(&meta_bytes);
                }
                None => out.extend_from_slice(&0u32.to_le_bytes()),
            }
        }
    }
    out
}

#[test]
fn legacy_mcr3_archive_reads() {
    // MCR3 stored no Base64 layout metadata, so byte-identical recovery is
    // only possible for canonically wrapped (76-char CRLF) Base64 bodies.
    let payload: Vec<u8> = (0..200u32).map(|i| (i % 251) as u8).collect();
    let encoded = String::from_utf8(mailcrush::encoding::encode_base64(&payload)).unwrap();
    let raw = format!(
        "From: a@b.c\r\nSubject: legacy3\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
--b\r\nContent-Type: text/plain\r\n\r\nhello\r\n\
--b\r\nContent-Type: application/octet-stream; name=\"x.bin\"\r\n\
Content-Transfer-Encoding: base64\r\n\
Content-Disposition: attachment; filename=\"x.bin\"\r\n\r\n\
{}\r\n--b--\r\n",
        encoded
    )
    .into_bytes();
    let bytes = build_legacy(&raw, 3);
    assert_eq!(&bytes[..4], b"MCR3");
    assert_eq!(archive::read_archive(&bytes).unwrap(), raw);
}

#[test]
fn legacy_mcr4_archive_reads() {
    let raw = sample();
    let bytes = build_legacy(&raw, 4);
    assert_eq!(&bytes[..4], b"MCR4");
    assert_eq!(archive::read_archive(&bytes).unwrap(), raw);
}

#[test]
fn mutated_inputs_do_not_panic() {
    let raw = sample();
    let compressor = EmailCompressor::new(6);
    let (_report, parts) = compressor.compress_email_full(&raw).unwrap();
    let (archive_bytes, _) = archive::write_archive(&raw, &parts, 6).unwrap();

    // Deterministic LCG for reproducible pseudo-random mutations.
    let mut state: u64 = 0x1234_5678_9abc_def0;
    let mut next = move || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) as usize
    };

    for _ in 0..300 {
        // Mutated archive: must return Ok/Err, never panic or hang.
        let mut mutated = archive_bytes.clone();
        for _ in 0..=next() % 4 {
            let pos = next() % mutated.len();
            mutated[pos] ^= (next() % 256) as u8;
        }
        let _ = archive::read_archive(&mutated);
        // Truncated archive.
        let cut = next() % mutated.len();
        let _ = archive::read_archive(&mutated[..cut]);

        // Mutated email: analyzer, validator and compressor must not panic.
        let mut mutated_mail = raw.clone();
        for _ in 0..=next() % 4 {
            let pos = next() % mutated_mail.len();
            mutated_mail[pos] ^= (next() % 256) as u8;
        }
        let _ = MailAnalyzer::analyze_mail(&mutated_mail);
        let _ = MailAnalyzer::validate_mail(&mutated_mail);
        let _ = compressor.compress_email_full(&mutated_mail);
    }
}

#[test]
fn validate_rejects_garbage_and_accepts_sample() {
    assert!(MailAnalyzer::validate_mail(&sample()).is_ok());
    assert!(MailAnalyzer::validate_mail(b"not an email at all {{{").is_err());
    assert!(MailAnalyzer::validate_mail(b"").is_err());
    assert!(MailAnalyzer::validate_mail(b"\x00\x01\x02\x03 binary").is_err());
}

#[test]
fn nested_message_parts_are_analyzed() {
    let raw = b"From: a@b.c\r\nSubject: nested\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=outer\r\n\r\n\
--outer\r\nContent-Type: message/rfc822\r\n\r\n\
From: inner@x.y\r\nSubject: inner\r\nContent-Type: multipart/mixed; boundary=inner\r\n\r\n\
--inner\r\nContent-Type: text/plain\r\n\r\n\
inner body\r\n\
--inner\r\nContent-Type: text/plain; name=\"inner.txt\"\r\n\
Content-Disposition: attachment; filename=\"inner.txt\"\r\n\r\n\
attached text\r\n\
--inner--\r\n\
--outer\r\nContent-Type: text/plain\r\n\r\nouter text\r\n--outer--\r\n";

    let summary = MailAnalyzer::analyze_mail(raw).unwrap();
    // Outer multipart, rfc822 container, inner multipart, inner text,
    // inner attachment, outer text.
    assert!(summary.parts.len() >= 6, "parts: {}", summary.parts.len());
    assert_eq!(summary.attachment_count, 1);
    assert!(summary.structure_depth >= 3);
    assert!(summary.parts.iter().any(|p| p.depth >= 3));

    // Full round-trip through the compressor (inner parts are compressed
    // individually; the container is skeleton).
    let compressor = EmailCompressor::new(6);
    let (report, parts) = compressor.compress_email_full(raw).unwrap();
    assert!(
        report.full_reconstruction_verified,
        "errors: {:?}",
        report.errors
    );
    let (bytes, _) = archive::write_archive(raw, &parts, 6).unwrap();
    assert_eq!(archive::read_archive(&bytes).unwrap(), raw.to_vec());
}
