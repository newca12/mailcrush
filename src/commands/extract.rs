//! Extract command - extract (decoded) attachments from email

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tracing::info;

use mail_parser::MessageParser;

use mailcrush::{MailAnalyzer, MailCrushError, analyzer::collect_parts, utils::map_file};

/// Run the extract command
pub fn run(
    file: &Path,
    output_dir: &Path,
    part_index: Option<usize>,
    all: bool,
) -> Result<(), MailCrushError> {
    info!("Extracting from email: {:?}", file);

    let mapped = map_file(file)?;
    let empty: Vec<u8> = Vec::new();
    let raw_content: &[u8] = mapped.as_deref().unwrap_or(&empty);
    let summary = MailAnalyzer::analyze_mail(raw_content)?;

    let message = MessageParser::default()
        .parse(raw_content)
        .ok_or_else(|| MailCrushError::ParseError("Failed to parse email".to_string()))?;
    // All parts in document order (including nested messages), matching
    // `summary.parts`.
    let parts = collect_parts(message.root().root_part(), raw_content);

    if !output_dir.exists() {
        fs::create_dir_all(output_dir)?;
    }

    let selected: Vec<usize> = if let Some(idx) = part_index {
        if idx == 0 || idx > summary.parts.len() {
            return Err(MailCrushError::InvalidStructure(format!(
                "Part index {} is out of range (1-{})",
                idx,
                summary.parts.len()
            )));
        }
        vec![idx - 1]
    } else if all {
        (0..summary.parts.len()).collect()
    } else {
        summary
            .parts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.is_attachment)
            .map(|(i, _)| i)
            .collect()
    };

    if selected.is_empty() {
        println!("📭 No parts to extract.");
        return Ok(());
    }

    println!(
        "📤 Extracting {} part(s) to {:?}",
        selected.len(),
        output_dir
    );
    println!("{}", "─".repeat(50));

    let mut extracted_count = 0;
    let mut used_names: HashSet<String> = HashSet::new();

    for &part_idx in &selected {
        let summary_part = &summary.parts[part_idx];
        let Some(part) = parts.get(part_idx) else {
            continue;
        };

        // Containers hold their child parts; extract those instead.
        if part.is_multipart() || part.is_message() {
            println!("  ⏭️  Skipping container part {}", part_idx + 1);
            continue;
        }

        let filename = safe_output_name(summary_part, part_idx + 1, &mut used_names);
        let output_path = output_dir.join(&filename);

        // Write the transfer-decoded content (Base64/QP decoded).
        let decoded = part.decoded();
        match fs::write(&output_path, &decoded) {
            Ok(()) => {
                println!("  ✅ {} ({} bytes)", filename, decoded.len());
                extracted_count += 1;
            }
            Err(e) => {
                println!("  ❌ Failed to extract {}: {}", filename, e);
            }
        }
    }

    println!("{}", "─".repeat(50));
    println!(
        "📊 Extracted {} of {} part(s)",
        extracted_count,
        selected.len()
    );

    Ok(())
}

/// Derive a safe output file name for a part.
///
/// Attachment names from untrusted email are reduced to their final path
/// component (so `../../evil.txt` becomes `evil.txt` inside the output
/// directory, and absolute paths lose their prefix). Collisions get a
/// numeric suffix instead of overwriting an earlier extraction.
fn safe_output_name(
    part: &mailcrush::MailPartSummary,
    display_index: usize,
    used_names: &mut HashSet<String>,
) -> String {
    let base = part.filename.as_deref().and_then(|name| {
        let file_name = Path::new(name).file_name()?.to_str()?;
        if file_name.is_empty() || file_name == "." || file_name == ".." {
            None
        } else {
            Some(file_name.to_string())
        }
    });

    let candidate = base.unwrap_or_else(|| {
        let ext = guess_extension(&part.content_type);
        format!("part_{}.{}", display_index, ext)
    });

    if used_names.insert(candidate.clone()) {
        return candidate;
    }

    // Insert a counter before the extension: name.txt -> name_2.txt
    let (stem, ext) = match candidate.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), Some(ext.to_string())),
        _ => (candidate.clone(), None),
    };
    for counter in 2.. {
        let name = match &ext {
            Some(ext) => format!("{}_{}.{}", stem, counter, ext),
            None => format!("{}_{}", stem, counter),
        };
        if used_names.insert(name.clone()) {
            return name;
        }
    }
    unreachable!("counter loop always finds a free name")
}

fn guess_extension(content_type: &str) -> &'static str {
    let lower = content_type.to_lowercase();

    if lower.contains("text/plain") {
        "txt"
    } else if lower.contains("text/html") {
        "html"
    } else if lower.contains("image/png") {
        "png"
    } else if lower.contains("image/jpeg") || lower.contains("image/jpg") {
        "jpg"
    } else if lower.contains("image/gif") {
        "gif"
    } else if lower.contains("application/pdf") {
        "pdf"
    } else if lower.contains("application/zip") {
        "zip"
    } else if lower.contains("application/json") {
        "json"
    } else if lower.contains("application/xml") || lower.contains("text/xml") {
        "xml"
    } else {
        "bin"
    }
}
