//! Integration tests for the compress → archive → decompress round-trip.

use mailcrush::{EmailCompressor, MailAnalyzer, archive};

fn roundtrip(raw: &[u8]) -> Vec<u8> {
    let compressor = EmailCompressor::new(6);
    let (report, parts) = compressor.compress_email_full(raw).unwrap();
    assert!(
        report.full_reconstruction_verified,
        "verification failed: {:?}",
        report.errors
    );
    let (bytes, _stats) = archive::write_archive(raw, &parts, 6).unwrap();
    assert_eq!(&bytes[..4], b"MCR7");
    archive::read_archive(&bytes).unwrap()
}

#[test]
fn sample_email_roundtrips_byte_identical() {
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/samples/sample.eml")).unwrap();
    assert_eq!(roundtrip(&raw), raw);
}

#[test]
fn qp_and_embedded_whitespace_base64_roundtrip() {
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
    assert_eq!(roundtrip(raw), raw.to_vec());
}

#[test]
fn legacy_mcr5_archive_still_reads() {
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/samples/sample.eml")).unwrap();
    let legacy = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/sample.eml.mcr5"
    ))
    .unwrap();
    assert_eq!(&legacy[..4], b"MCR5");
    assert_eq!(archive::read_archive(&legacy).unwrap(), raw);
}

#[test]
fn tampered_archive_is_rejected() {
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/samples/sample.eml")).unwrap();
    let compressor = EmailCompressor::new(6);
    let (_report, parts) = compressor.compress_email_full(&raw).unwrap();
    let (mut bytes, _) = archive::write_archive(&raw, &parts, 6).unwrap();

    // Flip a byte in the middle of the archive.
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    // Rejected outright, or at least not silently restored to the original.
    if let Ok(restored) = archive::read_archive(&bytes) {
        assert_ne!(restored, raw, "tampered archive restored identical bytes");
    }
}

#[test]
fn truncated_archive_is_rejected() {
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/samples/sample.eml")).unwrap();
    let compressor = EmailCompressor::new(6);
    let (_report, parts) = compressor.compress_email_full(&raw).unwrap();
    let (bytes, _) = archive::write_archive(&raw, &parts, 6).unwrap();

    assert!(archive::read_archive(&bytes[..bytes.len() / 2]).is_err());
    assert!(archive::read_archive(&bytes[..10]).is_err());
    assert!(archive::read_archive(b"NOPE....").is_err());
}

#[test]
fn out_of_range_placeholder_is_rejected_not_panic() {
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/samples/sample.eml")).unwrap();
    let compressor = EmailCompressor::new(6);
    let (_report, parts) = compressor.compress_email_full(&raw).unwrap();
    let (mut bytes, _) = archive::write_archive(&raw, &parts, 6).unwrap();

    // MCR7 header is 36 bytes (magic + 4 u64 fields); place a bogus
    // placeholder offset at the first part record.
    let structure_compressed_len = u64::from_le_bytes([
        bytes[28], bytes[29], bytes[30], bytes[31], bytes[32], bytes[33], bytes[34], bytes[35],
    ]) as usize;
    let parts_offset = 36 + structure_compressed_len;
    bytes[parts_offset..parts_offset + 8].copy_from_slice(&999_999u64.to_le_bytes());

    assert!(archive::read_archive(&bytes).is_err());
}

#[test]
fn analyzer_content_types_and_encoding_flags() {
    let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/samples/sample.eml")).unwrap();
    let summary = MailAnalyzer::analyze_mail(&raw).unwrap();

    assert_eq!(summary.parts[0].content_type, "multipart/related");
    assert_eq!(summary.parts[1].content_type, "text/plain");
    // Only the PNG is Base64; the text parts are quoted-printable.
    assert_eq!(summary.base64_count, 1);
    assert!(summary.parts[3].is_base64);
    assert!(summary.parts[1].is_quoted_printable);
    assert!(!summary.parts[1].is_base64);
    // Multipart container has no decoded size of its own.
    assert_eq!(summary.parts[0].size, 0);
    assert!(summary.structure_depth >= 2);
}

#[test]
fn analyzer_unicode_filename_does_not_panic() {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"From: a@b.c\r\nSubject: uni\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=\"");
    raw.extend_from_slice("é".repeat(30).as_bytes());
    raw.extend_from_slice(b".txt\"\r\n\r\nhello\r\n--b--\r\n");

    let summary = MailAnalyzer::analyze_mail(&raw).unwrap();
    assert_eq!(summary.attachment_count, 1);
    assert_eq!(roundtrip(&raw), raw);
}
