//! End-to-end CLI tests using the built `mailcrush` binary.

use std::path::{Path, PathBuf};
use std::process::Command;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mailcrush-cli-test-{}-{}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_mailcrush"))
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn sample_path() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/samples/sample.eml"))
}

#[test]
fn compress_read_roundtrip_via_cli() {
    let dir = temp_dir("roundtrip");
    std::fs::copy(sample_path(), dir.join("sample.eml")).unwrap();

    let out = run(&dir, &["compress", "sample.eml", "-o", "sample.mcr"]);
    assert!(out.status.success(), "compress failed: {:?}", out);

    let out = run(&dir, &["read", "sample.mcr", "-o", "restored.eml"]);
    assert!(out.status.success(), "read failed: {:?}", out);

    assert_eq!(
        std::fs::read(dir.join("restored.eml")).unwrap(),
        std::fs::read(dir.join("sample.eml")).unwrap()
    );
}

#[test]
fn extract_sanitizes_traversal_and_decodes() {
    let dir = temp_dir("extract");
    std::fs::write(
        dir.join("evil.eml"),
        b"From: a@b.c\r\nSubject: evil\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=\"../../evil.txt\"\r\n\r\npwned\r\n--b--\r\n",
    )
    .unwrap();

    let out = run(&dir, &["extract", "evil.eml", "-o", "out"]);
    assert!(out.status.success(), "extract failed: {:?}", out);
    assert!(dir.join("out/evil.txt").exists(), "sanitized file missing");
    assert!(
        !dir.parent().unwrap().join("evil.txt").exists()
            || dir.join("../../evil.txt").canonicalize().is_err()
    );

    // The bundled PNG attachment must be extracted decoded (PNG magic).
    std::fs::copy(sample_path(), dir.join("sample.eml")).unwrap();
    let out = run(&dir, &["extract", "sample.eml", "-o", "pngs"]);
    assert!(out.status.success(), "extract failed: {:?}", out);
    let png = std::fs::read(dir.join("pngs/example.png")).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
}

#[test]
fn failures_exit_nonzero() {
    let dir = temp_dir("exitcodes");
    std::fs::write(dir.join("empty.eml"), b"").unwrap();

    let out = run(&dir, &["info", "empty.eml"]);
    assert!(!out.status.success(), "empty file should fail: {:?}", out);

    let out = run(&dir, &["compress", "empty.eml", "-l", "99"]);
    assert!(!out.status.success(), "invalid level should fail");

    let out = run(&dir, &["analyze", "-f", "bogus", "empty.eml"]);
    assert!(!out.status.success(), "invalid format should fail");
}

#[test]
fn multi_file_output_file_is_rejected_upfront() {
    let dir = temp_dir("multiout");
    let multi = dir.join("multi");
    std::fs::create_dir_all(&multi).unwrap();
    std::fs::copy(sample_path(), multi.join("a.eml")).unwrap();
    std::fs::copy(sample_path(), multi.join("b.eml")).unwrap();

    let out = run(&dir, &["compress", "multi", "-r", "-o", "out.mcr"]);
    assert!(!out.status.success(), "multi-file .mcr output should fail");
    assert!(!dir.join("out.mcr").exists());
}

#[test]
fn list_unicode_filename_does_not_panic() {
    let dir = temp_dir("unicode");
    let mut raw = Vec::new();
    raw.extend_from_slice(b"From: a@b.c\r\nSubject: uni\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=\"");
    raw.extend_from_slice("é".repeat(30).as_bytes());
    raw.extend_from_slice(b".txt\"\r\n\r\nhello\r\n--b--\r\n");
    std::fs::write(dir.join("uni.eml"), &raw).unwrap();

    let out = run(&dir, &["list", "-a", "uni.eml"]);
    assert!(out.status.success(), "list panicked/failed: {:?}", out);
}

#[test]
fn validate_command_strict() {
    let dir = temp_dir("validate");
    std::fs::copy(sample_path(), dir.join("sample.eml")).unwrap();
    std::fs::write(dir.join("garbage.eml"), b"not an email at all {{{").unwrap();
    std::fs::write(
        dir.join("no-origination.eml"),
        b"X-Custom: value\r\n\r\nbody without From/To/Subject/Date\r\n",
    )
    .unwrap();

    let out = run(&dir, &["validate", "sample.eml"]);
    assert!(out.status.success(), "sample should validate: {:?}", out);

    let out = run(&dir, &["validate", "garbage.eml"]);
    assert!(!out.status.success(), "garbage should not validate");

    let out = run(&dir, &["validate", "no-origination.eml"]);
    assert!(
        !out.status.success(),
        "message without origination headers should not validate: {:?}",
        out
    );
}

#[test]
fn extract_nested_attachment() {
    let dir = temp_dir("nested-extract");
    std::fs::write(
        dir.join("nested.eml"),
        b"From: a@b.c\r\nSubject: nested\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=outer\r\n\r\n--outer\r\nContent-Type: message/rfc822\r\n\r\nFrom: inner@x.y\r\nSubject: inner\r\nContent-Type: multipart/mixed; boundary=inner\r\n\r\n--inner\r\nContent-Type: text/plain\r\n\r\ninner body\r\n--inner\r\nContent-Type: text/plain; name=\"inner.txt\"\r\nContent-Disposition: attachment; filename=\"inner.txt\"\r\n\r\nattached text\r\n--inner--\r\n--outer--\r\n",
    )
    .unwrap();

    let out = run(&dir, &["extract", "nested.eml", "-o", "out"]);
    assert!(out.status.success(), "extract failed: {:?}", out);
    let content = std::fs::read(dir.join("out/inner.txt")).unwrap();
    assert_eq!(content, b"attached text");
}

#[test]
fn analyze_json_output_is_well_formed() {
    let dir = temp_dir("json");
    std::fs::copy(sample_path(), dir.join("sample.eml")).unwrap();

    let out = run(&dir, &["analyze", "-f", "json", "sample.eml"]);
    assert!(out.status.success(), "analyze failed: {:?}", out);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let value: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(value["subject"], "Sample MIME email");
    assert_eq!(value["parts"][1]["content_type"], "text/plain");
    assert_eq!(value["base64_count"], 1);
}
