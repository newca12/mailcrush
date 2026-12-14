//! Analyze command - detailed email structure analysis

use std::path::Path;
use tracing::info;

use mailcrush::{MailAnalyzer, MailCrushError};

/// Run the analyze command
pub fn run(file: &Path, brief: bool, format: &str) -> Result<(), MailCrushError> {
    info!("Analyzing email: {:?}", file);

    let summary = MailAnalyzer::load_and_analyze(file)?;

    match format {
        "json" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&summary).map_err(|e| MailCrushError::ConfigError(
                    format!("JSON output failed: {}", e)
                ))?
            );
        }
        _ => {
            if brief {
                summary.print_brief_summary();
            } else {
                summary.print_detailed_summary();
            }
        }
    }

    Ok(())
}
