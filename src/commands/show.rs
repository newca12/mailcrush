//! Show command - display email content like Thunderbird/Outlook

use std::path::Path;
use tracing::info;

use mailcrush::MailCrushError;
use mailcrush::utils::map_file;
use mailcrush_extractor::TextOptions;

/// Run the show command to display an email like a mail client would
///
/// - `file`: Path to the email file
/// - `text`: If true, show the plain text version instead of HTML
/// - `html2text`: If true, convert the HTML body to formatted plain text
/// - `attachments`: If true, show attachment names and sizes at the bottom
/// - `all_headers`: If true, show all headers (From, To, Cc, Date, Subject); otherwise only Subject
/// - `separator`: If true, print a separator line between headers and body
pub fn run(
    file: &Path,
    text: bool,
    html2text: bool,
    attachments: bool,
    all_headers: bool,
    separator: bool,
) -> Result<(), MailCrushError> {
    info!("Showing email: {:?}", file);

    let mapped = map_file(file)?;
    let empty: Vec<u8> = Vec::new();
    let content: &[u8] = mapped.as_deref().unwrap_or(&empty);
    let options = TextOptions {
        text,
        html2text,
        attachments,
        all_headers,
        separator,
    };
    let output = mailcrush_extractor::get_text_content(content, options)?;

    print!("{output}");

    Ok(())
}
