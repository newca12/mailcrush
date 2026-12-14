//! mailcrush-extractor – extract text content from raw email bytes.
//!
//! This crate exposes the text-extraction logic used by the `mailcrush show`
//! command so that other projects can obtain the readable text of an email
//! without pulling in the full CLI.
//!
//! The output matches the `mailcrush show` command exactly: a
//! Thunderbird/Outlook-style header block, the body (in the requested format),
//! and an optional attachment footer.
//!
//! # Example
//!
//! ```no_run
//! let raw_mail = std::fs::read("message.eml")?;
//! // Same as `mailcrush show --text --attachments`
//! let options = mailcrush_extractor::TextOptions {
//!     text: true,
//!     attachments: true,
//!     all_headers: true,
//!     ..Default::default()
//! };
//! let text = mailcrush_extractor::get_text_content(&raw_mail, options)?;
//! println!("{text}");
//! # Ok::<(), mailcrush_extractor::Error>(())
//! ```

use std::fmt;
use std::fmt::Write as _;

use mail_parser::{AddressList, Mailbox, MessageParser, PartKind};

/// Errors returned by [`get_text_content`].
#[derive(Debug)]
pub enum Error {
    /// The supplied byte slice was empty.
    EmptyMail,

    /// `mail-parser` could not parse the message.
    ParseError(String),

    /// The email contains no text or HTML body.
    NoContent,

    /// An I/O error occurred.
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyMail => write!(f, "empty mail content"),
            Self::ParseError(msg) => write!(f, "failed to parse email: {msg}"),
            Self::NoContent => write!(f, "no text content available in the email"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Options controlling [`get_text_content`].
///
/// Body mode:
///
/// | `text` | `html2text` | Behaviour |
/// |--------|-------------|-----------|
/// | `true` | _ignored_   | Plain-text body; falls back to stripped HTML. |
/// | `false`| `true`      | HTML body converted to plain text via `html2text`; falls back to plain text. |
/// | `false`| `false`     | Raw HTML body; falls back to plain text. |
#[derive(Debug, Clone, Copy)]
pub struct TextOptions {
    /// Show the plain-text body instead of HTML.
    pub text: bool,
    /// Convert the HTML body to formatted plain text.
    pub html2text: bool,
    /// List attachment names and sizes in a footer.
    pub attachments: bool,
    /// Show From/To/Cc/Date headers in addition to Subject.
    pub all_headers: bool,
    /// Print a separator line between the headers and the body.
    pub separator: bool,
}

impl Default for TextOptions {
    fn default() -> Self {
        Self {
            text: false,
            html2text: false,
            attachments: false,
            all_headers: false,
            separator: true,
        }
    }
}

/// Extract the formatted text content from raw email bytes.
///
/// The output replicates the `mailcrush show` command:
///
/// - **Header block** – From / To / Cc / Date / Subject followed by a separator
///   (only Subject unless `options.all_headers` is set).
/// - **Body** – selected by `options.text` and `options.html2text` (see
///   [`TextOptions`]).
/// - **Attachment footer** – listed when `options.attachments` is `true`.
pub fn get_text_content(file_content: &[u8], options: TextOptions) -> Result<String, Error> {
    if file_content.is_empty() {
        return Err(Error::EmptyMail);
    }

    let message = MessageParser::default()
        .parse(file_content)
        .ok_or_else(|| Error::ParseError("mail-parser returned None".to_string()))?;
    let root = message.root();

    let mut out = String::new();

    // --- Header block (Thunderbird / Outlook style) ---
    let subject = root.subject().unwrap_or("(No Subject)");
    let from = root
        .from()
        .and_then(|a| a.first())
        .map(format_mailbox)
        .unwrap_or_else(|| "Unknown".to_string());
    let to = format_address_list(root.to()).unwrap_or_else(|| "Unknown".to_string());
    let cc = format_address_list(root.cc());
    let date = root
        .date()
        .map(|d| d.to_rfc3339())
        .unwrap_or_else(|| "Unknown Date".to_string());

    if options.all_headers {
        let _ = writeln!(out, "From:    {from}");
        let _ = writeln!(out, "To:      {to}");
        if let Some(ref cc_val) = cc {
            let _ = writeln!(out, "Cc:      {cc_val}");
        }
        let _ = writeln!(out, "Date:    {date}");
    }
    let _ = writeln!(out, "Subject: {subject}");
    if options.separator {
        let _ = writeln!(out, "{}", "─".repeat(78));
    } else {
        let _ = writeln!(out);
    }

    // --- Body ---
    // All text body parts and all HTML body parts (not just the first),
    // joined in document order.
    let text_bodies: Vec<String> = root
        .text_body()
        .filter(|part| matches!(part.kind(), PartKind::Text))
        .filter_map(|part| part.text().map(|t| t.into_owned()))
        .collect();
    let html_bodies: Vec<String> = root
        .html_body()
        .filter(|part| matches!(part.kind(), PartKind::Html))
        .filter_map(|part| part.text().map(|t| t.into_owned()))
        .collect();

    if text_bodies.is_empty() && html_bodies.is_empty() {
        return Err(Error::NoContent);
    }

    if options.text {
        if !text_bodies.is_empty() {
            let _ = writeln!(out, "{}", text_bodies.join("\n"));
        } else {
            let _ = writeln!(
                out,
                "[No plain text version available, showing stripped HTML]\n"
            );
            let _ = writeln!(out, "{}", strip_html_tags(&html_bodies.join("\n")));
        }
    } else if options.html2text {
        if !html_bodies.is_empty() {
            for html in &html_bodies {
                let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    html2text::from_read(html.as_bytes(), 78).unwrap_or_else(|_| html.to_string())
                }))
                .unwrap_or_else(|_| strip_html_tags(html));
                let _ = writeln!(out, "{rendered}");
            }
        } else {
            let _ = writeln!(out, "[No HTML version available, showing plain text]\n");
            let _ = writeln!(out, "{}", text_bodies.join("\n"));
        }
    } else {
        // Default: raw HTML
        if !html_bodies.is_empty() {
            let _ = writeln!(out, "{}", html_bodies.join("\n"));
        } else {
            let _ = writeln!(out, "[No HTML version available, showing plain text]\n");
            let _ = writeln!(out, "{}", text_bodies.join("\n"));
        }
    }

    // --- Attachments footer ---
    if options.attachments {
        let attachment_parts: Vec<_> = message
            .attachments()
            .filter(|part| part.attachment_name().is_some())
            .collect();

        if !attachment_parts.is_empty() {
            let _ = writeln!(out);
            let _ = writeln!(out, "{}", "─".repeat(78));
            let _ = writeln!(out, "📎 Attachments ({}):", attachment_parts.len());
            let _ = writeln!(out);

            for part in &attachment_parts {
                let name = part.attachment_name().unwrap_or("(unnamed)");
                let size = part.decoded().len();
                let _ = writeln!(out, "   {} ({})", name, format_size(size));
            }
        }
    }

    Ok(out)
}

fn format_mailbox(mailbox: Mailbox<'_>) -> String {
    match mailbox.name() {
        Some(name) => format!("{} <{}>", name, mailbox.address().unwrap_or("")),
        None => mailbox.address().unwrap_or("").to_string(),
    }
}

fn format_address_list(list: Option<AddressList<'_>>) -> Option<String> {
    list.map(|list| {
        list.mailboxes()
            .map(format_mailbox)
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// Format a byte size in a human-readable way.
fn format_size(bytes: usize) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} bytes", bytes)
    }
}

/// Very basic HTML tag stripper used as a last-resort fallback (also used by
/// the main crate's `read` preview).
pub fn strip_html_tags(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut inside_tag = false;
    let mut last_was_newline = false;

    for ch in html.chars() {
        match ch {
            '<' => inside_tag = true,
            '>' => inside_tag = false,
            _ if !inside_tag => {
                if ch == '\n' || ch == '\r' {
                    if !last_was_newline {
                        result.push('\n');
                        last_was_newline = true;
                    }
                } else {
                    last_was_newline = false;
                    result.push(ch);
                }
            }
            _ => {}
        }
    }

    result
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_mail_returns_error() {
        let empty: Vec<u8> = vec![];
        assert!(matches!(
            get_text_content(&empty, TextOptions::default()),
            Err(Error::EmptyMail)
        ));
    }

    #[test]
    fn attachment_only_mail_returns_no_content() {
        let raw = b"From: a@b.c\r\nSubject: files\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/octet-stream; name=\"x.bin\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"x.bin\"\r\n\r\naGVsbG8=\r\n--b--\r\n";
        assert!(matches!(
            get_text_content(raw, TextOptions::default()),
            Err(Error::NoContent)
        ));
    }

    #[test]
    fn extracts_subject_and_text_body() {
        let raw = b"From: Sender <sender@example.com>\r\nTo: Recipient <recipient@example.com>\r\nSubject: Hello there\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=UTF-8\r\n\r\nBody text here.\r\n";
        let out = get_text_content(
            raw,
            TextOptions {
                text: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(out.contains("Subject: Hello there"), "got:\n{out}");
        assert!(out.contains("Body text here."), "got:\n{out}");
    }
}
