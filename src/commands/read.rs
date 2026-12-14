//! Read command - read and decompress a compressed mail file (.mcr)

use std::fs;
use std::io::Write as _;
use std::path::Path;
use tracing::info;

use mailcrush::{
    MailCrushError, archive,
    utils::{OutputMode, ensure_parent_dir, map_file, resolve_output_path},
};

/// Run the read command to decompress and display a .mcr file
///
/// - `file`: Path to the .mcr file to decompress
/// - `output`: Optional output path (file or directory)
/// - `base_path`: Base path for computing relative paths when output is a directory
/// - `raw`: If true, output raw email content
/// - `headers_only`: If true, show headers only
pub fn run(
    file: &Path,
    output: Option<&Path>,
    base_path: Option<&Path>,
    raw: bool,
    headers_only: bool,
) -> Result<(), MailCrushError> {
    info!("Reading compressed email: {:?}", file);

    if let Some(output) = output {
        // Stream archive → temporary file (verified as it is written),
        // then rename into place so failures leave no partial output.
        let output_path = resolve_output_path(file, output, base_path, OutputMode::Read);
        ensure_parent_dir(&output_path)?;
        let temp_path = output_path.with_file_name(format!(
            "{}.partial-{}-{}",
            output_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "output".to_string()),
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let result = (|| -> Result<u64, MailCrushError> {
            let input = fs::File::open(file)?;
            let mut temp_file = fs::File::create(&temp_path)?;
            let size = archive::read_archive_to_writer(input, &mut temp_file)?;
            temp_file.flush()?;
            drop(temp_file);
            fs::rename(&temp_path, &output_path)?;
            Ok(size)
        })();
        let size = match result {
            Ok(size) => size,
            Err(e) => {
                let _ = fs::remove_file(&temp_path);
                return Err(e);
            }
        };
        println!("✅ Decompressed email saved to: {:?}", output_path);
        println!("   Original size: {} bytes", size);
        return Ok(());
    }

    let mapped = map_file(file)?;
    let empty: Vec<u8> = Vec::new();
    let data: &[u8] = mapped.as_deref().unwrap_or(&empty);
    let reconstructed = archive::read_archive(data)?;

    if headers_only {
        let content = String::from_utf8_lossy(&reconstructed);
        println!("📧 Email Headers");
        println!("{}", "─".repeat(60));
        for line in content.lines() {
            if line.is_empty() {
                break;
            }
            println!("{}", line);
        }
    } else if raw {
        print!("{}", String::from_utf8_lossy(&reconstructed));
    } else {
        print_email_summary(&reconstructed)?;
    }

    Ok(())
}

/// Print a summary of the email content
fn print_email_summary(raw_content: &[u8]) -> Result<(), MailCrushError> {
    let message = mail_parser::MessageParser::default()
        .parse(raw_content)
        .ok_or_else(|| {
            MailCrushError::ParseError("Failed to parse decompressed email".to_string())
        })?;
    let root = message.root();

    println!("📧 Decompressed Email");
    println!("{}", "═".repeat(60));

    println!("\n📋 Headers:");
    println!("{}", "─".repeat(60));

    if let Some(subject) = root.subject() {
        println!("Subject: {}", subject);
    }
    if let Some(from) = root.from().and_then(|a| a.first()) {
        let from_str = match from.name() {
            Some(name) => format!("{} <{}>", name, from.address().unwrap_or("")),
            None => from.address().unwrap_or("").to_string(),
        };
        println!("From:    {}", from_str);
    }
    if let Some(to) = root.to().and_then(|a| a.first()) {
        let to_str = match to.name() {
            Some(name) => format!("{} <{}>", name, to.address().unwrap_or("")),
            None => to.address().unwrap_or("").to_string(),
        };
        println!("To:      {}", to_str);
    }
    if let Some(date) = root.date() {
        println!("Date:    {}", date);
    }

    println!("\n📝 Body Preview:");
    println!("{}", "─".repeat(60));

    if let Some(text_body) = root.body_text(0) {
        let preview: String = text_body.chars().take(500).collect();
        println!("{}", preview);
        if text_body.chars().count() > 500 {
            println!("... [truncated, {} chars total]", text_body.chars().count());
        }
    } else if let Some(html_body) = root.body_html(0) {
        let text = mailcrush_extractor::strip_html_tags(&html_body);
        let preview: String = text.chars().take(500).collect();
        println!("{}", preview);
        if text.chars().count() > 500 {
            println!("... [truncated, {} chars total]", text.chars().count());
        }
    } else {
        println!("(No text body found)");
    }

    let attachments: Vec<(String, usize)> = message
        .attachments()
        .filter_map(|a| {
            a.attachment_name()
                .map(|n| (n.to_string(), a.decoded().len()))
        })
        .collect();

    if !attachments.is_empty() {
        println!("\n📎 Attachments:");
        println!("{}", "─".repeat(60));
        for (name, size) in attachments {
            println!("   • {} ({} bytes)", name, size);
        }
    }

    println!("\n{}", "═".repeat(60));

    Ok(())
}
