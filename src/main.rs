//! MailCrush CLI - A high-efficiency mail lossless compression tool
//!
//! This CLI tool provides commands to analyze, compress, and decompress emails.

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tracing::Level;
use tracing_subscriber::FmtSubscriber;

use mailcrush::{BatchStats, MailCrushError, collect_email_files, collect_mcr_files};

mod commands;

use commands::{analyze, compress, extract, info as info_cmd, list, read, show, stats, validate};

/// MailCrush - High-efficiency mail lossless compression tool
#[derive(Parser)]
#[command(name = "mailcrush")]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
struct Cli {
    /// Enable verbose output
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Enable debug output
    #[arg(short, long, global = true)]
    debug: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Analyze email structure and show detailed information
    Analyze {
        /// Path to email file or directory
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Process directories recursively
        #[arg(short, long)]
        recursive: bool,

        /// Show brief summary only
        #[arg(short, long)]
        brief: bool,

        /// Output format (text, json)
        #[arg(short, long, default_value = "text", value_parser = ["text", "json"])]
        format: String,
    },

    /// Show basic information about an email
    Info {
        /// Path to email file or directory
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Process directories recursively
        #[arg(short, long)]
        recursive: bool,
    },

    /// List all parts/attachments in an email
    List {
        /// Path to email file or directory
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Process directories recursively
        #[arg(short, long)]
        recursive: bool,

        /// Show only attachments
        #[arg(short, long)]
        attachments: bool,

        /// Show only Base64 encoded parts
        #[arg(short = 'b', long)]
        base64: bool,
    },

    /// Compress an email for efficient storage
    Compress {
        /// Path to email file or directory
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Process directories recursively
        #[arg(short, long)]
        recursive: bool,

        /// Output file or directory path
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Compression level (1-9, default: 6)
        #[arg(short, long, default_value = "6", value_parser = parse_compression_level)]
        level: u8,

        /// Dry run - show what would be compressed without actually compressing
        #[arg(long)]
        dry_run: bool,

        /// Show timing information
        #[arg(short, long)]
        timer: bool,
    },

    /// Extract attachments from an email
    Extract {
        /// Path to email file or directory
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Process directories recursively
        #[arg(short, long)]
        recursive: bool,

        /// Output directory for extracted files
        #[arg(short, long, default_value = ".")]
        output_dir: PathBuf,

        /// Extract specific part by index (1-based, only for single file)
        #[arg(short, long)]
        part: Option<usize>,

        /// Extract all parts, not just attachments
        #[arg(short, long)]
        all: bool,
    },

    /// Validate email structure
    Validate {
        /// Path to email file or directory
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Process directories recursively
        #[arg(short, long)]
        recursive: bool,
    },

    /// Show compression statistics for an email
    Stats {
        /// Path to email file or directory
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Process directories recursively
        #[arg(short, long)]
        recursive: bool,

        /// Show aggregate statistics only (for multiple files)
        #[arg(long)]
        aggregate: bool,
    },

    /// Display email content like Thunderbird or Outlook
    Show {
        /// Path to email file or directory
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Process directories recursively
        #[arg(short, long)]
        recursive: bool,

        /// Display the plain text version instead of HTML
        #[arg(short, long)]
        text: bool,

        /// Convert HTML to formatted plain text for display
        #[arg(long)]
        html2text: bool,

        /// Show attachment names and sizes at the bottom
        #[arg(short, long)]
        attachments: bool,

        /// Show all headers (From, To, Cc, Date, Subject); default shows only Subject
        #[arg(long)]
        all_headers: bool,

        /// Hide the separator line between headers and body
        #[arg(long)]
        no_separator: bool,
    },

    /// Read and decompress a compressed mail file (.mcr)
    Read {
        /// Path to compressed mail file (.mcr) or directory
        #[arg(value_name = "PATH")]
        path: PathBuf,

        /// Process directories recursively
        #[arg(short, long)]
        recursive: bool,

        /// Output file or directory path for decompressed email(s)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Output raw email content
        #[arg(long)]
        raw: bool,

        /// Show headers only
        #[arg(long)]
        headers_only: bool,

        /// Show timing information
        #[arg(short, long)]
        timer: bool,
    },
}

fn parse_compression_level(s: &str) -> Result<u8, String> {
    match s.parse::<u8>() {
        Ok(level @ 1..=9) => Ok(level),
        _ => Err("compression level must be between 1 and 9".to_string()),
    }
}

/// With multiple input files, `--output` must denote a directory, never a
/// single file. A path ending in the target file extension (`.mcr` when
/// compressing, `.eml` when decompressing) counts as a file.
fn validate_multi_file_output(
    file_count: usize,
    output: &Option<PathBuf>,
    target_ext: &str,
) -> Result<(), MailCrushError> {
    if file_count > 1
        && let Some(out) = output
        && !out.is_dir()
        && !out.to_string_lossy().ends_with('/')
        && out
            .extension()
            .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case(target_ext))
    {
        return Err(MailCrushError::ConfigError(format!(
            "Cannot specify --output as a .{} file with multiple input files. Use a directory as output instead.",
            target_ext
        )));
    }
    Ok(())
}

fn setup_logging(verbose: bool, debug: bool) {
    let level = if debug {
        Level::DEBUG
    } else if verbose {
        Level::INFO
    } else {
        Level::WARN
    };

    let subscriber = FmtSubscriber::builder()
        .with_max_level(level)
        .with_target(false)
        .with_thread_ids(false)
        .with_file(false)
        .with_line_number(false)
        .finish();

    tracing::subscriber::set_global_default(subscriber).expect("Failed to set tracing subscriber");
}

fn main() {
    if let Err(e) = run_cli() {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}

fn run_cli() -> Result<(), MailCrushError> {
    let cli = Cli::parse();

    setup_logging(cli.verbose, cli.debug);

    match cli.command {
        Commands::Analyze {
            path,
            recursive,
            brief,
            format,
        } => {
            let files = collect_email_files(&path, recursive)?;
            run_batch(&files, false, |file| analyze::run(file, brief, &format))?;
        }
        Commands::Info { path, recursive } => {
            let files = collect_email_files(&path, recursive)?;
            run_batch(&files, false, info_cmd::run)?;
        }
        Commands::List {
            path,
            recursive,
            attachments,
            base64,
        } => {
            let files = collect_email_files(&path, recursive)?;
            run_batch(&files, false, |file| list::run(file, attachments, base64))?;
        }
        Commands::Compress {
            path,
            recursive,
            output,
            level,
            dry_run,
            timer,
        } => {
            let files = collect_email_files(&path, recursive)?;
            // Filter out .mcr files - we don't want to compress already-compressed files
            let files: Vec<_> = files
                .into_iter()
                .filter(|f| f.extension().is_none_or(|ext| ext != "mcr"))
                .collect();
            validate_multi_file_output(files.len(), &output, "mcr")?;
            // Determine the base path for relative path computation
            let base_path = if path.is_dir() {
                Some(path.as_path())
            } else {
                None
            };
            run_compress_batch(&files, timer, dry_run, |file| {
                compress::run(file, output.as_deref(), base_path, level, dry_run)
            })?;
        }
        Commands::Extract {
            path,
            recursive,
            output_dir,
            part,
            all,
        } => {
            let files = collect_email_files(&path, recursive)?;
            if files.len() > 1 && part.is_some() {
                return Err(MailCrushError::ConfigError(
                    "Cannot specify --part with multiple files.".to_string(),
                ));
            }
            run_batch(&files, false, |file| {
                extract::run(file, &output_dir, part, all)
            })?;
        }
        Commands::Validate { path, recursive } => {
            let files = collect_email_files(&path, recursive)?;
            run_batch(&files, false, validate::run)?;
        }
        Commands::Stats {
            path,
            recursive,
            aggregate,
        } => {
            let files = collect_email_files(&path, recursive)?;
            if aggregate && files.len() > 1 {
                stats::run_aggregate(&files)?;
            } else {
                run_batch(&files, false, stats::run)?;
            }
        }
        Commands::Show {
            path,
            recursive,
            text,
            html2text,
            attachments,
            all_headers,
            no_separator,
        } => {
            let files = collect_email_files(&path, recursive)?;
            run_batch(&files, false, |file| {
                show::run(
                    file,
                    text,
                    html2text,
                    attachments,
                    all_headers,
                    !no_separator,
                )
            })?;
        }
        Commands::Read {
            path,
            recursive,
            output,
            raw,
            headers_only,
            timer,
        } => {
            let files = collect_mcr_files(&path, recursive)?;
            validate_multi_file_output(files.len(), &output, "eml")?;
            // Determine the base path for relative path computation
            let base_path = if path.is_dir() {
                Some(path.as_path())
            } else {
                None
            };
            run_batch(&files, timer, |file| {
                read::run(file, output.as_deref(), base_path, raw, headers_only)
            })?;
        }
    }

    Ok(())
}

fn batch_worker_count(file_count: usize) -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(file_count.max(1))
        .max(1)
}

struct BatchOutcome<T> {
    file: PathBuf,
    result: Result<T, MailCrushError>,
    elapsed: Duration,
}

/// Run `op` over all files in parallel (scoped worker threads). Results
/// are returned in completion order. With multiple files the per-file
/// separators are printed by the workers, so multi-line per-file reports
/// may interleave in batch mode.
fn run_parallel<T, F>(files: &[PathBuf], op: &F) -> Vec<BatchOutcome<T>>
where
    F: Fn(&std::path::Path) -> Result<T, MailCrushError> + Sync,
    T: Send,
{
    let workers = batch_worker_count(files.len());
    let show_separator = files.len() > 1;
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel::<BatchOutcome<T>>();

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let next = &next;
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if index >= files.len() {
                        break;
                    }
                    let file = &files[index];
                    if show_separator {
                        println!("━━━ {} ━━━", file.display());
                    }
                    let start = Instant::now();
                    let result = op(file);
                    let outcome = BatchOutcome {
                        file: file.to_path_buf(),
                        result,
                        elapsed: start.elapsed(),
                    };
                    if tx.send(outcome).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        rx.iter().collect::<Vec<_>>()
    })
}

fn finish_batch(
    files: &[PathBuf],
    batch_start: Option<Instant>,
    stats: &BatchStats,
) -> Result<(), MailCrushError> {
    stats.print_summary();
    if let Some(start) = batch_start
        && files.len() > 1
    {
        let total_elapsed = start.elapsed();
        println!(
            "⏱️  Total time: {} ({}/file avg)",
            format_duration(total_elapsed),
            format_duration(total_elapsed / files.len() as u32)
        );
    }

    if stats.failed > 0 {
        return Err(MailCrushError::BatchFailed {
            failed: stats.failed,
            total: stats.total,
        });
    }

    Ok(())
}

/// Run a command on multiple files in parallel with batch statistics
fn run_batch<F>(files: &[PathBuf], timer: bool, op: F) -> Result<(), MailCrushError>
where
    F: Fn(&std::path::Path) -> Result<(), MailCrushError> + Sync,
{
    if files.is_empty() {
        return Err(MailCrushError::ConfigError(
            "No email files found.".to_string(),
        ));
    }

    let mut stats = BatchStats::new();
    stats.total = files.len();
    let batch_start = if timer { Some(Instant::now()) } else { None };

    for outcome in run_parallel(files, &op) {
        match outcome.result {
            Ok(()) => {
                stats.record_success();
                if timer {
                    stats.add_time(outcome.elapsed);
                    if files.len() == 1 {
                        println!("⏱️  Time: {}", format_duration(outcome.elapsed));
                    }
                }
            }
            Err(e) => {
                eprintln!("❌ Error processing {:?}: {}", outcome.file, e);
                stats.record_failure();
            }
        }
    }

    finish_batch(files, batch_start, &stats)
}

/// Run compress command on multiple files in parallel with
/// compression-specific batch statistics
fn run_compress_batch<F>(
    files: &[PathBuf],
    timer: bool,
    dry_run: bool,
    op: F,
) -> Result<(), MailCrushError>
where
    F: Fn(&std::path::Path) -> Result<compress::CompressionResult, MailCrushError> + Sync,
{
    if files.is_empty() {
        return Err(MailCrushError::ConfigError(
            "No email files found.".to_string(),
        ));
    }

    let mut stats = BatchStats::new();
    stats.total = files.len();
    let batch_start = if timer { Some(Instant::now()) } else { None };

    for outcome in run_parallel(files, &op) {
        match outcome.result {
            Ok(result) => {
                stats.record_success();
                if !dry_run {
                    stats.add_compression_stats(result.original_size, result.archive_size);
                }
                if timer {
                    stats.add_time(outcome.elapsed);
                    if files.len() == 1 {
                        println!("⏱️  Time: {}", format_duration(outcome.elapsed));
                    }
                }
            }
            Err(e) => {
                eprintln!("❌ Error processing {:?}: {}", outcome.file, e);
                stats.record_failure();
            }
        }
    }

    finish_batch(files, batch_start, &stats)
}

/// Format a duration for display
fn format_duration(d: Duration) -> String {
    if d.as_secs() >= 60 {
        let mins = d.as_secs() / 60;
        let secs = d.as_secs() % 60;
        format!("{}m {}.{:03}s", mins, secs, d.subsec_millis())
    } else if d.as_secs() >= 1 {
        format!("{}.{:03}s", d.as_secs(), d.subsec_millis())
    } else {
        format!("{:.3}ms", d.as_secs_f64() * 1000.0)
    }
}
