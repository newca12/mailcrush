//! Utility functions for file discovery and common operations

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::MailCrushError;

/// Collect email files from a path (file or directory).
///
/// If the path is a file, returns a vector containing just that file
/// (any extension). If it is a directory, returns `.eml` files found
/// (recursively when `recursive` is set), ignoring other files.
pub fn collect_email_files(path: &Path, recursive: bool) -> Result<Vec<PathBuf>, MailCrushError> {
    collect_files(path, recursive, |p| has_extension(p, "eml"))
}

/// Collect compressed `.mcr` files from a path (file or directory).
///
/// If the path is a file, returns a vector containing just that file.
/// If it is a directory, returns `.mcr` files found (recursively if specified).
pub fn collect_mcr_files(path: &Path, recursive: bool) -> Result<Vec<PathBuf>, MailCrushError> {
    collect_files(path, recursive, |p| has_extension(p, "mcr"))
}

fn has_extension(path: &Path, ext: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case(ext))
}

fn collect_files(
    path: &Path,
    recursive: bool,
    keep: impl Fn(&Path) -> bool,
) -> Result<Vec<PathBuf>, MailCrushError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }

    if !path.is_dir() {
        return Err(MailCrushError::IoError(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Path does not exist: {:?}", path),
        )));
    }

    let mut files = Vec::new();
    let mut visited = HashSet::new();
    collect_recursive(path, recursive, &keep, &mut visited, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_recursive(
    dir: &Path,
    recursive: bool,
    keep: &impl Fn(&Path) -> bool,
    visited: &mut HashSet<PathBuf>,
    files: &mut Vec<PathBuf>,
) -> Result<(), MailCrushError> {
    // Guard against symlinked directory cycles.
    if let Ok(canonical) = fs::canonicalize(dir)
        && !visited.insert(canonical)
    {
        return Ok(());
    }

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            if recursive {
                collect_recursive(&path, recursive, keep, visited, files)?;
            }
        } else if path.is_file() && keep(&path) {
            files.push(path);
        }
    }

    Ok(())
}

/// Format a file path for display (relative if possible)
pub fn display_path(path: &Path) -> String {
    path.display().to_string()
}

/// Truncate a string to at most `max_chars` characters without splitting a
/// multi-byte UTF-8 character.
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Format a MIME content type as `type/subtype` (or just `type` when the
/// subtype is absent).
pub fn content_type_string(ctype: &str, subtype: Option<&str>) -> String {
    match subtype {
        Some(subtype) => format!("{}/{}", ctype, subtype),
        None => ctype.to_string(),
    }
}

/// Whether an output path should be interpreted as a directory, given the
/// target extension for output files (`mcr` when compressing, `eml` when
/// decompressing). Shared by the compress and read commands.
pub fn is_directory_output(output: &Path, base_path: Option<&Path>, target_ext: &str) -> bool {
    let lossy = output.to_string_lossy();
    output.is_dir()
        || lossy.ends_with('/')
        || lossy.ends_with(std::path::MAIN_SEPARATOR)
        || (base_path.is_some()
            && !output
                .extension()
                .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case(target_ext)))
}

/// Resolve the output path for one input file.
///
/// If `output` denotes a directory (see [`is_directory_output`]), the input
/// path relative to `base_path` (or just its file name) is placed under it,
/// with the file name transformed for the mode: `.mcr` appended when
/// compressing (`mail.eml` → `mail.eml.mcr`), a trailing `.mcr` stripped
/// when decompressing (`mail.eml.mcr` → `mail.eml`). Otherwise `output` is
/// used as the file path. Parent directories are not created here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// Writing `.mcr` archives.
    Compress,
    /// Writing restored `.eml` files.
    Read,
}

pub fn resolve_output_path(
    input: &Path,
    output: &Path,
    base_path: Option<&Path>,
    mode: OutputMode,
) -> PathBuf {
    let target_ext = match mode {
        OutputMode::Compress => "mcr",
        OutputMode::Read => "eml",
    };

    if !is_directory_output(output, base_path, target_ext) {
        return output.to_path_buf();
    }

    let relative = if let Some(base) = base_path {
        input
            .strip_prefix(base)
            .unwrap_or_else(|_| input.file_name().map(Path::new).unwrap_or(input))
    } else {
        input.file_name().map(Path::new).unwrap_or(input)
    };

    let out_file = output.join(relative);
    let file_name = out_file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());

    let new_name = match mode {
        OutputMode::Compress => format!("{}.mcr", file_name),
        OutputMode::Read => file_name
            .strip_suffix(".mcr")
            .unwrap_or(&file_name)
            .to_string(),
    };

    out_file.with_file_name(new_name)
}

/// Returns the default output path for compressing `input`
/// (`input` with `.mcr` appended to its full file name).
pub fn default_compress_output(input: &Path) -> PathBuf {
    let file_name = input
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".to_string());
    input.with_file_name(format!("{}.mcr", file_name))
}

/// Memory-map a file for reading (empty files map to `None`).
///
/// The mapping borrows nothing from the caller; the file must not be
/// mutated while the mapping is alive.
pub fn map_file<P: AsRef<Path>>(path: P) -> Result<Option<memmap2::Mmap>, MailCrushError> {
    let file = fs::File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Ok(None);
    }
    // SAFETY: callers only read through the mapping and do not mutate the
    // file while it is alive.
    let mmap = unsafe { memmap2::Mmap::map(&file)? };
    Ok(Some(mmap))
}

/// Create the parent directory of `path` if it has one.
pub fn ensure_parent_dir(path: &Path) -> Result<(), MailCrushError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Statistics for batch operations
#[derive(Default)]
pub struct BatchStats {
    pub total: usize,
    pub success: usize,
    pub failed: usize,
    pub total_time: std::time::Duration,
    /// Total original size in bytes (for compression operations)
    pub total_original_size: u64,
    /// Total archive size in bytes (for compression operations)
    pub total_archive_size: u64,
}

impl BatchStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_success(&mut self) {
        self.success += 1;
    }

    pub fn record_failure(&mut self) {
        self.failed += 1;
    }

    pub fn add_time(&mut self, duration: std::time::Duration) {
        self.total_time += duration;
    }

    pub fn add_compression_stats(&mut self, original_size: u64, archive_size: u64) {
        self.total_original_size += original_size;
        self.total_archive_size += archive_size;
    }

    pub fn print_summary(&self) {
        if self.total > 1 {
            println!();
            println!(
                "📊 Batch Summary: {} processed, {} succeeded, {} failed",
                self.total, self.success, self.failed
            );
            if self.total_original_size > 0 {
                let savings = self.total_original_size as i64 - self.total_archive_size as i64;
                let savings_pct = savings as f64 / self.total_original_size as f64 * 100.0;
                println!();
                println!(
                    "   Total original size:   {} bytes ({:.2} MB)",
                    self.total_original_size,
                    self.total_original_size as f64 / 1_048_576.0
                );
                println!(
                    "   Total archive size:    {} bytes ({:.2} MB)",
                    self.total_archive_size,
                    self.total_archive_size as f64 / 1_048_576.0
                );
                println!(
                    "   Total space savings:   {} bytes ({:.1}%)",
                    savings, savings_pct
                );
            }
        }
    }
}
