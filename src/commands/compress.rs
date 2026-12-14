//! Compress command - compress email for efficient storage

use std::fs;
use std::path::{Path, PathBuf};
use tracing::info;

use mailcrush::{
    EmailCompressor, MailCrushError, archive,
    utils::{
        OutputMode, default_compress_output, ensure_parent_dir, map_file, resolve_output_path,
    },
};

/// Result of a compression operation containing size statistics
#[derive(Debug, Default)]
pub struct CompressionResult {
    /// Original file size in bytes
    pub original_size: u64,
    /// Compressed archive size in bytes
    pub archive_size: u64,
}

fn temp_path_for(output_path: &Path, dry_run: bool) -> PathBuf {
    let unique = format!(
        ".mailcrush-partial-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    if dry_run {
        std::env::temp_dir().join(unique)
    } else {
        let file_name = output_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "output".to_string());
        output_path.with_file_name(format!("{}-{}", file_name, unique))
    }
}

/// Run the compress command
///
/// - `file`: Path to the email file to compress
/// - `output`: Optional output path (file or directory)
/// - `base_path`: Base path for computing relative paths when output is a directory
/// - `level`: Compression level (1-9), validated by clap
/// - `dry_run`: If true, only show analysis without writing the archive
///
/// Returns the compression result with original and archive sizes on success.
pub fn run(
    file: &Path,
    output: Option<&Path>,
    base_path: Option<&Path>,
    level: u8,
    dry_run: bool,
) -> Result<CompressionResult, MailCrushError> {
    info!("Compressing email: {:?}", file);

    let mapped = map_file(file)?;
    let empty: Vec<u8> = Vec::new();
    let raw_content: &[u8] = mapped.as_deref().unwrap_or(&empty);

    let compressor = EmailCompressor::new(level);

    // Single pass: compress parts and verify byte-identical reconstruction.
    let (report, compressed_parts) = compressor.compress_email_full(raw_content)?;
    report.print_detailed_report();

    let output_path = match output {
        Some(p) => resolve_output_path(file, p, base_path, OutputMode::Compress),
        None => default_compress_output(file),
    };

    if !report.full_reconstruction_verified {
        println!();
        println!("⚠️ Compression verification failed!");
        println!("   Some parts could not be verified for lossless reconstruction.");
        println!("   The compressed file was NOT saved to preserve data integrity.");
        return Err(MailCrushError::compression(
            "Reconstruction verification failed - compression aborted",
            None,
        ));
    }

    // Stream the archive to a temporary file, then rename into place (or
    // discard it for a dry run), so a failure never leaves a partial .mcr.
    if !dry_run {
        ensure_parent_dir(&output_path)?;
    }
    let temp_path = temp_path_for(&output_path, dry_run);
    let write_result = (|| -> Result<mailcrush::ArchiveStats, MailCrushError> {
        let temp_file = fs::File::create(&temp_path)?;
        let stats =
            archive::write_archive_to_writer(temp_file, raw_content, &compressed_parts, level)?;
        if dry_run {
            fs::remove_file(&temp_path)?;
        } else {
            fs::rename(&temp_path, &output_path)?;
        }
        Ok(stats)
    })();
    let stats = match write_result {
        Ok(stats) => stats,
        Err(e) => {
            let _ = fs::remove_file(&temp_path);
            return Err(e);
        }
    };

    if dry_run {
        println!();
        println!(
            "🔍 [DRY RUN] Would save compressed email to: {:?}",
            output_path
        );
    } else {
        println!();
        println!("✅ Compressed email saved to: {:?}", output_path);
    }

    let archive_len = stats.archive_len;
    let savings = raw_content.len() as i64 - archive_len as i64;
    let savings_pct = if !raw_content.is_empty() {
        savings as f64 / raw_content.len() as f64 * 100.0
    } else {
        0.0
    };
    let structure_savings_pct = if stats.structure_original_len > 0 {
        (1.0 - stats.structure_compressed_len as f64 / stats.structure_original_len as f64) * 100.0
    } else {
        0.0
    };

    println!("   Original size:         {} bytes", raw_content.len());
    println!("   Archive size:          {} bytes", archive_len);
    println!(
        "   Space savings:         {} bytes ({:.1}%)",
        savings, savings_pct
    );
    println!();
    println!(
        "   Structure original:    {} bytes",
        stats.structure_original_len
    );
    println!(
        "   Structure compressed:  {} bytes ({:.1}% saved)",
        stats.structure_compressed_len, structure_savings_pct
    );
    println!(
        "   Parts original:        {} bytes",
        stats.parts_original_len
    );
    println!(
        "   Parts compressed:      {} bytes",
        stats.parts_compressed_len
    );
    if stats.parts_original_len > 0 {
        println!(
            "   Parts compression:     {:.1}%",
            (1.0 - stats.parts_compressed_len as f64 / stats.parts_original_len as f64) * 100.0
        );
    }

    Ok(CompressionResult {
        original_size: raw_content.len() as u64,
        archive_size: archive_len as u64,
    })
}
