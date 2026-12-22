//! The text inside attachments, for search.
//!
//! A background job (`Job::ReadAttachments` in jobs.rs) downloads the attachments that hold
//! text, newest mail first, within a daily allowance per account, and keeps only their text
//! (`attachments.text`), which the search index reads. Which kinds are read is a setting
//! (`--attachment-text`).
//!
//! Text-like parts (plain text, CSV, HTML, calendar invitations, attached messages) are
//! decoded here, the way message bodies are. PDF, Office and `OpenDocument` files need real
//! parsers, which a malformed or hostile file could crash, hang, or make allocate without
//! end. Those are read by a child process (rsmail run as `rsmail extract-text <format>`)
//! with a time limit, a memory limit and an empty environment, so a bad file can neither
//! stall nor bring down the server.

use std::env;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use clap::ValueEnum;
use mail_parser::MessageParser;
use quick_xml::events::Event;
use rusqlite::{Connection, params};

use crate::db::{AccountId, MessageId};
use crate::mime;
use crate::remote::Part;

/// Largest attachment read, by its size on the server. Larger ones are rarely worth the
/// download, and a PDF that size is mostly images.
pub const MAX_READ_BYTES: u64 = 10 * 1024 * 1024;
/// Bytes of attachments an account downloads for their text in any 24 hours: a small
/// share of what providers allow (Gmail: 2.5 GB a day over IMAP).
pub const DAILY_BYTES: u64 = 500 * 1024 * 1024;
/// Attachments one job reads at most before queueing the next batch behind the
/// account's other jobs.
pub const BATCH: usize = 10;
/// How long one job reads before it queues the rest: the user's own actions (sending,
/// moving) wait behind it.
pub const BATCH_TIME: Duration = Duration::from_secs(5);
/// The allowance's window.
pub const DAY: i64 = 86_400;
/// Most text kept from one attachment, in bytes.
const MAX_TEXT_BYTES: usize = 1 << 20;
/// How long the child process may take over one file.
#[cfg(not(test))]
const CHILD_TIMEOUT: Duration = Duration::from_secs(10);
/// The child process's address space: plenty for one 10 MiB file, and a cap on a
/// decompression bomb.
const CHILD_MEMORY: u64 = 1 << 30;
/// Most bytes read from one file inside an Office or `OpenDocument` archive.
const MAX_ENTRY_BYTES: u64 = 64 << 20;
/// The argument rsmail is run with to read one file in a child process.
pub const CHILD_COMMAND: &str = "extract-text";

/// Kinds of attachments whose text can be searched, as `--attachment-text` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TextKind {
    /// PDF documents.
    Pdf,
    /// Plain text, CSV, HTML, calendar invitations and attached messages.
    Text,
    /// Word, Excel and `PowerPoint` documents (.docx, .xlsx, .pptx).
    Office,
    /// `LibreOffice` documents (.odt, .ods, .odp).
    Opendocument,
    /// Read no attachment.
    None,
}

/// A file format, read in its own way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// A PDF document.
    Pdf,
    /// Plain text or CSV.
    Plain,
    /// An HTML page.
    Html,
    /// An iCalendar invitation.
    Calendar,
    /// An attached email.
    Message,
    /// A Word document.
    Docx,
    /// An Excel workbook.
    Xlsx,
    /// A `PowerPoint` presentation.
    Pptx,
    /// An `OpenDocument` text, spreadsheet or presentation.
    OpenDocument,
}

/// Every format: its kind, its MIME types, and its file name extensions.
const FORMATS: [(Format, TextKind, &[&str], &[&str]); 9] = [
    (
        Format::Pdf,
        TextKind::Pdf,
        &["application/pdf", "application/x-pdf"],
        &["pdf"],
    ),
    (
        Format::Plain,
        TextKind::Text,
        &[
            "text/plain",
            "text/csv",
            "text/tab-separated-values",
            "text/markdown",
        ],
        &["txt", "csv", "tsv", "md", "log"],
    ),
    (
        Format::Html,
        TextKind::Text,
        &["text/html"],
        &["html", "htm"],
    ),
    (
        Format::Calendar,
        TextKind::Text,
        &["text/calendar", "application/ics"],
        &["ics"],
    ),
    (
        Format::Message,
        TextKind::Text,
        &["message/rfc822"],
        &["eml"],
    ),
    (
        Format::Docx,
        TextKind::Office,
        &["application/vnd.openxmlformats-officedocument.wordprocessingml.document"],
        &["docx"],
    ),
    (
        Format::Xlsx,
        TextKind::Office,
        &["application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"],
        &["xlsx"],
    ),
    (
        Format::Pptx,
        TextKind::Office,
        &["application/vnd.openxmlformats-officedocument.presentationml.presentation"],
        &["pptx"],
    ),
    (
        Format::OpenDocument,
        TextKind::Opendocument,
        &[
            "application/vnd.oasis.opendocument.text",
            "application/vnd.oasis.opendocument.spreadsheet",
            "application/vnd.oasis.opendocument.presentation",
        ],
        &["odt", "ods", "odp"],
    ),
];

/// Types that say only "a file": for those, the file name's extension tells the format.
const GENERIC_TYPES: [&str; 4] = [
    "application/octet-stream",
    "application/x-download",
    "application/force-download",
    "binary/octet-stream",
];

/// The formats that need the child process, by the name it is given on its command line.
const CHILD_FORMATS: [(Format, &str); 5] = [
    (Format::Pdf, "pdf"),
    (Format::Docx, "docx"),
    (Format::Xlsx, "xlsx"),
    (Format::Pptx, "pptx"),
    (Format::OpenDocument, "odf"),
];

/// The attachment formats the server is set to read.
#[derive(Debug, Clone, Default)]
pub struct Readable {
    formats: Vec<Format>,
}

impl Readable {
    /// The formats of `kinds`.
    pub fn new(kinds: &[TextKind]) -> Self {
        Self {
            formats: FORMATS
                .iter()
                .filter(|(_, kind, _, _)| kinds.contains(kind))
                .map(|(format, _, _, _)| *format)
                .collect(),
        }
    }

    /// Whether no attachment is read.
    pub fn is_empty(&self) -> bool {
        self.formats.is_empty()
    }

    /// The table rows of the formats read.
    fn rows(&self) -> impl Iterator<Item = &(Format, TextKind, &[&str], &[&str])> {
        FORMATS
            .iter()
            .filter(|(format, _, _, _)| self.formats.contains(format))
    }

    /// An attachment's format, if it is one to read: by its MIME type or, when the type
    /// says only "a file", by its file name's extension.
    fn format(&self, mime_type: &str, filename: Option<&str>) -> Option<Format> {
        if let Some((format, _, _, _)) = self.rows().find(|row| row.2.contains(&mime_type)) {
            return Some(*format);
        }
        let extension = filename?.rsplit_once('.')?.1.to_ascii_lowercase();
        self.rows()
            .find(|row| GENERIC_TYPES.contains(&mime_type) && row.3.contains(&extension.as_str()))
            .map(|(format, _, _, _)| *format)
    }
}

/// An attachment whose text is to be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToRead {
    /// Its message.
    pub message: MessageId,
    /// Its IMAP section.
    pub section: String,
    /// How to read it.
    pub format: Format,
    /// Its size on the server.
    pub size: u64,
}

/// The attachments of an account still to read, as the `FROM` and `WHERE` of a query. Its
/// parameters are those [`unread_params`] gives, in order: the account, the size cap, and
/// the MIME types, generic types and extensions read.
///
/// Attachments of mail that is only in Trash or Junk wait until it leaves them.
const UNREAD: &str = "FROM attachments a JOIN messages m ON m.id = a.message_id \
     WHERE m.account_id = ?1 AND a.text_read_at IS NULL AND a.size <= ?2 \
     AND (a.mime_type IN (SELECT value FROM json_each(?3)) \
          OR (a.mime_type IN (SELECT value FROM json_each(?4)) \
              AND EXISTS (SELECT 1 FROM json_each(?5) WHERE a.filename LIKE '%.' || value))) \
     AND EXISTS (SELECT 1 FROM folder_messages fm JOIN folders f ON f.id = fm.folder_id \
                 WHERE fm.message_id = a.message_id \
                 AND (f.role IS NULL OR f.role NOT IN ('trash', 'junk')))";

/// The parameters of [`UNREAD`] for `account` and the formats of `readable`.
fn unread_params(
    account: AccountId,
    readable: &Readable,
) -> (AccountId, i64, String, String, String) {
    let types: Vec<&str> = readable
        .rows()
        .flat_map(|row| row.2.iter().copied())
        .collect();
    let extensions: Vec<&str> = readable
        .rows()
        .flat_map(|row| row.3.iter().copied())
        .collect();
    // The lists go in as JSON arrays; serializing strings cannot fail.
    let json = |list: &[&str]| serde_json::to_string(list).unwrap_or_default();
    // SQLite integers are i64; the cap is far below its range.
    let max = i64::try_from(MAX_READ_BYTES).unwrap_or(i64::MAX);
    (
        account,
        max,
        json(&types),
        json(&GENERIC_TYPES),
        json(&extensions),
    )
}

/// How many attachments of `account` are still to read: those [`to_read`] would return
/// without a limit.
///
/// # Errors
///
/// Returns the database error.
pub fn unread_count(
    conn: &Connection,
    account: AccountId,
    readable: &Readable,
) -> rusqlite::Result<usize> {
    if readable.is_empty() {
        return Ok(0);
    }
    let (account, max, types, generic, extensions) = unread_params(account, readable);
    let count: i64 = conn
        .prepare_cached(&format!("SELECT count(*) {UNREAD}"))?
        .query_row(params![account, max, types, generic, extensions], |row| {
            row.get(0)
        })?;
    Ok(usize::try_from(count).unwrap_or_default())
}

/// Attachments of `account` still to read, newest mail first. Attachments of mail that
/// is only in Trash or Junk wait until it leaves them.
///
/// # Arguments
///
/// * `readable` - The formats read
/// * `limit` - How many to return at most
///
/// # Errors
///
/// Returns the database error.
pub fn to_read(
    conn: &Connection,
    account: AccountId,
    readable: &Readable,
    limit: usize,
) -> rusqlite::Result<Vec<ToRead>> {
    if readable.is_empty() {
        return Ok(Vec::new());
    }
    let (account, max, types, generic, extensions) = unread_params(account, readable);
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows: Vec<(MessageId, String, String, Option<String>, i64)> = conn
        .prepare_cached(&format!(
            "SELECT a.message_id, a.section, a.mime_type, a.filename, a.size {UNREAD} \
             ORDER BY m.date DESC, a.message_id DESC, a.section LIMIT ?6"
        ))?
        .query_map(
            params![account, max, types, generic, extensions, limit],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?
        .collect::<Result<_, _>>()?;
    // The query matches extensions without regard to case, so the check here agrees.
    Ok(rows
        .into_iter()
        .filter_map(|(message, section, mime_type, filename, size)| {
            let format = readable.format(&mime_type, filename.as_deref())?;
            Some(ToRead {
                message,
                section,
                format,
                size: u64::try_from(size).unwrap_or_default(),
            })
        })
        .collect())
}

/// What `account` has downloaded for text in the day before `now`.
///
/// # Returns
///
/// The bytes, and when the first of those downloads happened (`None` without any): the
/// allowance grows again a day after it.
///
/// # Errors
///
/// Returns the database error.
pub fn spent(
    conn: &Connection,
    account: AccountId,
    now: i64,
) -> rusqlite::Result<(u64, Option<i64>)> {
    conn.prepare_cached(
        "SELECT coalesce(sum(a.size), 0), min(a.text_read_at) \
         FROM attachments a JOIN messages m ON m.id = a.message_id \
         WHERE m.account_id = ?1 AND a.text_read_at > ?2",
    )?
    .query_row(params![account, now.saturating_sub(DAY)], |row| {
        let bytes: i64 = row.get(0)?;
        Ok((u64::try_from(bytes).unwrap_or_default(), row.get(1)?))
    })
}

/// Records an attachment's text (`None` when it had none or could not be read), so it is
/// not downloaded again. A text queues the message for the search index.
///
/// # Errors
///
/// Returns the database error.
pub fn save(
    conn: &Connection,
    message: MessageId,
    section: &str,
    text: Option<&str>,
    now: i64,
) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "UPDATE attachments SET text = ?3, text_read_at = ?4 \
         WHERE message_id = ?1 AND section = ?2",
    )?
    .execute(params![message, section, text, now])?;
    Ok(())
}

/// The text read from a message's attachments, with their file names, in the message's
/// order.
///
/// # Errors
///
/// Returns the database error.
pub fn texts(
    conn: &Connection,
    message: MessageId,
) -> rusqlite::Result<Vec<(Option<String>, String)>> {
    conn.prepare_cached(
        "SELECT filename, text FROM attachments WHERE message_id = ?1 AND text IS NOT NULL \
         ORDER BY section",
    )?
    .query_map([message], |row| Ok((row.get(0)?, row.get(1)?)))?
    .collect()
}

/// Cuts `text` to at most `MAX_TEXT_BYTES`, on a character boundary.
fn capped(mut text: String) -> String {
    text.truncate(text.floor_char_boundary(MAX_TEXT_BYTES));
    text
}

/// The parts of a calendar invitation people search for: its title, place, description,
/// organizer and guests, without the format's property names and escapes.
fn calendar_text(ics: &str) -> String {
    const SEARCHED: [&str; 6] = [
        "SUMMARY",
        "LOCATION",
        "DESCRIPTION",
        "ORGANIZER",
        "ATTENDEE",
        "COMMENT",
    ];
    // A long line is folded: a line starting with a space or a tab continues the last.
    let unfolded = ics
        .replace("\r\n", "\n")
        .replace("\n ", "")
        .replace("\n\t", "");
    unfolded
        .lines()
        .filter_map(|line| {
            // The name ends at the first `;` (parameters, such as an attendee's name) or
            // `:` (the value).
            let (name, value) = line.split_once([';', ':'])?;
            let name = name.to_ascii_uppercase();
            SEARCHED.contains(&name.as_str()).then(|| {
                value
                    .replace("\\n", " ")
                    .replace("\\N", " ")
                    .replace("\\,", ",")
                    .replace("\\;", ";")
                    .replace("\\\\", "\\")
            })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The sender, subject and text of an attached email.
fn message_text(raw: &[u8]) -> Option<String> {
    let message = MessageParser::default().parse(raw)?;
    let from = message.from().and_then(|from| from.first());
    let body = message.body_text(0);
    let parts = [
        from.and_then(|from| from.name()),
        from.and_then(|from| from.address()),
        message.subject(),
        body.as_deref(),
    ];
    Some(parts.into_iter().flatten().collect::<Vec<_>>().join("\n"))
}

/// Elements after which an Office or `OpenDocument` file's text breaks: paragraphs,
/// headings, table cells, shared strings, line breaks, tabs and spaces. Without a break,
/// the words of neighbouring ones would run together.
const BREAKS: [&str; 10] = [
    "p",
    "h",
    "tc",
    "si",
    "table-cell",
    "br",
    "tab",
    "cr",
    "s",
    "line-break",
];

/// Appends the text of an XML document to `text`, up to `MAX_TEXT_BYTES`.
fn xml_text<R>(source: R, text: &mut String) -> anyhow::Result<()>
where
    R: BufRead,
{
    let mut reader = quick_xml::Reader::from_reader(source);
    let mut buffer = Vec::new();
    while text.len() < MAX_TEXT_BYTES {
        match reader.read_event_into(&mut buffer)? {
            Event::Text(part) => text.push_str(&part.xml10_content()),
            Event::CData(part) => text.push_str(&part.xml10_content()),
            // `&amp;`, `&#233;` and the like.
            Event::GeneralRef(reference) => {
                if let Some(character) = reference.resolve_char_ref()? {
                    text.push(character);
                } else if let Some(entity) =
                    quick_xml::escape::resolve_predefined_entity(&reference.xml10_content())
                {
                    text.push_str(entity);
                }
            }
            Event::End(end) if BREAKS.contains(&end.local_name().into_inner()) => text.push('\n'),
            Event::Empty(empty) if BREAKS.contains(&empty.local_name().into_inner()) => {
                text.push(' ');
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    Ok(())
}

/// The text of the XML files in a zip archive (an Office or `OpenDocument` file) for which
/// `wanted` holds, in the archive's order.
fn zip_text<F>(content: &[u8], wanted: F) -> anyhow::Result<String>
where
    F: Fn(&str) -> bool,
{
    let mut archive = zip::ZipArchive::new(io::Cursor::new(content))?;
    let mut text = String::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        if !wanted(&entry.name()?) {
            continue;
        }
        // `take` stops a small entry that inflates to gigabytes.
        xml_text(BufReader::new(entry.take(MAX_ENTRY_BYTES)), &mut text)?;
        if text.len() >= MAX_TEXT_BYTES {
            break;
        }
    }
    Ok(text)
}

/// Whether a file inside an archive is XML, by its name.
fn is_xml(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("xml"))
}

/// Reads a PDF, Office or `OpenDocument` file. Runs in the child process.
fn binary_text(format: Format, content: &[u8]) -> anyhow::Result<String> {
    match format {
        Format::Pdf => Ok(pdf_extract::extract_text_from_mem(content)?),
        // The body, its headers and footers, and its notes.
        Format::Docx => zip_text(content, |name| {
            name == "word/document.xml"
                || name == "word/footnotes.xml"
                || name == "word/endnotes.xml"
                || (name.starts_with("word/header") || name.starts_with("word/footer"))
                    && is_xml(name)
        }),
        // Cells' text is kept once for the whole workbook; numbers are not searched.
        Format::Xlsx => zip_text(content, |name| name == "xl/sharedStrings.xml"),
        Format::Pptx => zip_text(content, |name| {
            name.starts_with("ppt/slides/slide") && is_xml(name)
        }),
        Format::OpenDocument => zip_text(content, |name| name == "content.xml"),
        Format::Plain | Format::Html | Format::Calendar | Format::Message => {
            anyhow::bail!("{format:?} is read in the server")
        }
    }
}

/// Runs as the child process (`rsmail extract-text <format>`): reads a file on standard
/// input and writes its text to standard output.
///
/// # Errors
///
/// Fails on an unknown format, a file that cannot be read, or output that cannot be
/// written; the parent then keeps no text.
pub fn run_child() -> anyhow::Result<()> {
    let name = env::args().nth(2).unwrap_or_default();
    let format = CHILD_FORMATS
        .iter()
        .find(|(_, known)| *known == name)
        .map(|(format, _)| *format)
        .with_context(|| format!("unknown format {name:?}"))?;
    // Past this, an allocation fails and the process ends: a file that would need more
    // is not worth it.
    rlimit::setrlimit(rlimit::Resource::AS, CHILD_MEMORY, CHILD_MEMORY)?;
    let mut content = Vec::new();
    io::stdin()
        .take(MAX_READ_BYTES * 2)
        .read_to_end(&mut content)?;
    let text = capped(binary_text(format, &content)?);
    io::stdout().write_all(text.as_bytes())?;
    Ok(())
}

/// Reads a PDF, Office or `OpenDocument` file in a child process, and stops it after
/// `CHILD_TIMEOUT`.
#[cfg(not(test))]
fn read_in_child(format: Format, content: Vec<u8>) -> anyhow::Result<String> {
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::Instant;

    let name = CHILD_FORMATS
        .iter()
        .find(|(known, _)| *known == format)
        .map(|(_, name)| *name)
        .context("not read in a child process")?;
    let mut child = Command::new(env::current_exe()?)
        .args([CHILD_COMMAND, name])
        // Nothing of the server's environment, its secret key included.
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting the reader")?;
    // `take` moves the pipes out of `child`, so other threads can own them. Writing and
    // reading happen on their own threads: a child whose output pipe is full stops
    // reading its input, and both sides would wait for ever.
    let mut input = child.stdin.take().context("no input pipe")?;
    let mut output = child.stdout.take().context("no output pipe")?;
    thread::spawn(move || input.write_all(&content));
    let reader = thread::spawn(move || {
        let mut text = Vec::new();
        output.read_to_end(&mut text).map(|_| text)
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > CHILD_TIMEOUT {
            // Its pipes close with it, so the two threads end too.
            child.kill()?;
            child.wait()?;
            anyhow::bail!("reading took over {} s", CHILD_TIMEOUT.as_secs());
        }
        thread::sleep(Duration::from_millis(20));
    };
    anyhow::ensure!(status.success(), "the reader failed ({status})");
    let text = reader
        .join()
        .map_err(|_| anyhow::anyhow!("reading the output failed"))??;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// Reads a PDF, Office or `OpenDocument` file. Tests read it here: their executable is the
/// test runner, which cannot act as the child process.
#[cfg(not(test))]
fn read_binary(format: Format, content: Vec<u8>) -> anyhow::Result<String> {
    read_in_child(format, content)
}

#[cfg(test)]
fn read_binary(format: Format, content: Vec<u8>) -> anyhow::Result<String> {
    let text = binary_text(format, &content);
    // Takes the content like the one above, which hands it to a thread.
    drop(content);
    text
}

/// The text of an attachment as fetched from the server.
///
/// # Arguments
///
/// * `format` - How to read it, from [`to_read`]
/// * `part` - The part, as described by BODYSTRUCTURE
/// * `content` - Its content, still in its transfer encoding
///
/// # Returns
///
/// The text, at most 1 MiB; `None` if it has none or cannot be read (the reason is logged,
/// never the file's name).
pub fn text_of(format: Format, part: &Part, content: &[u8]) -> Option<String> {
    // Text-like parts are decoded as the text type they are, whatever type the sender
    // gave them (an .ics file sent as application/octet-stream), charset included.
    let as_text = |mime_type: &str| {
        let part = Part {
            mime_type: mime_type.to_owned(),
            ..part.clone()
        };
        mime::decode_part(&part, content)
    };
    let text = match format {
        Format::Plain => as_text("text/plain"),
        Format::Html => as_text("text/html").map(|html| mime::html_to_text(&html)),
        Format::Calendar => as_text("text/plain").map(|ics| calendar_text(&ics)),
        Format::Message => message_text(&mime::decode_binary(&part.encoding, content)),
        _ => read_binary(format, mime::decode_binary(&part.encoding, content))
            .inspect_err(|error| tracing::debug!(?format, "no text from an attachment: {error:#}"))
            .ok(),
    }?;
    let text = text.trim();
    (!text.is_empty()).then(|| capped(text.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    const PDF: &[u8] = include_bytes!("../tests/fixtures/survey.pdf");

    /// A zip archive holding `files` (name, content), as Office and `OpenDocument` files are.
    fn archive(files: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let stored =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, content) in files {
            zip.start_file(*name, stored).expect("entry");
            zip.write_all(content.as_bytes()).expect("written");
        }
        zip.finish().expect("archive").into_inner()
    }

    fn part(mime_type: &str, encoding: &str) -> Part {
        Part {
            section: "2".parse().expect("section"),
            mime_type: mime_type.to_owned(),
            charset: None,
            encoding: encoding.to_owned(),
            filename: None,
            content_id: None,
            attachment: true,
            size: 0,
        }
    }

    #[test]
    fn formats_come_from_the_type_or_a_plain_files_name() {
        let readable = Readable::new(&[TextKind::Pdf, TextKind::Text]);
        let everything = Readable::new(&[TextKind::Pdf, TextKind::Text, TextKind::Office]);

        assert_eq!(readable.format("application/pdf", None), Some(Format::Pdf));
        assert_eq!(
            readable.format("application/octet-stream", Some("Invite.ICS")),
            Some(Format::Calendar)
        );
        assert_eq!(readable.format("image/png", Some("notes.txt")), None);
        assert_eq!(
            readable.format("application/octet-stream", Some("plan.docx")),
            None,
            "Office is not read unless chosen"
        );
        assert_eq!(
            everything.format("application/octet-stream", Some("plan.docx")),
            Some(Format::Docx)
        );
        assert!(Readable::new(&[TextKind::None]).is_empty());
    }

    #[test]
    fn documents_give_their_words() {
        let docx = archive(&[
            (
                "word/document.xml",
                "<w:document><w:body><w:p><w:r><w:t>Site el</w:t></w:r><w:r><w:t>evation</w:t>\
                 </w:r></w:p><w:p><w:r><w:t>Fish &amp; chips</w:t></w:r></w:p></w:body></w:document>",
            ),
            ("word/styles.xml", "<w:styles>Heading</w:styles>"),
        ]);
        let xlsx = archive(&[(
            "xl/sharedStrings.xml",
            "<sst><si><t>Budget</t></si><si><r><t>Q</t></r><r><t>3</t></r></si></sst>",
        )]);
        let odt = archive(&[(
            "content.xml",
            "<office:text><text:h>Trail</text:h><text:p>Caf&#233;<text:s/>stop</text:p></office:text>",
        )]);

        let pdf = binary_text(Format::Pdf, PDF).expect("read");

        assert!(pdf.contains("Invoice for the elevation survey"), "{pdf:?}");
        assert_eq!(
            binary_text(Format::Docx, &docx).expect("read"),
            "Site elevation\nFish & chips\n"
        );
        assert_eq!(
            binary_text(Format::Xlsx, &xlsx).expect("read"),
            "Budget\nQ3\n"
        );
        assert_eq!(
            binary_text(Format::OpenDocument, &odt).expect("read"),
            "Trail\nCafé stop\n"
        );
        assert!(binary_text(Format::Pdf, b"not a pdf").is_err());
    }

    #[test]
    fn text_parts_are_decoded_and_trimmed_to_what_is_searched() {
        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nDTSTART:20261218T090000Z\r\n\
                   SUMMARY:Team offsite\\, day one\r\nLOCATION:Harbour\r\n  room\r\n\
                   ATTENDEE;CN=Robin Lee:mailto:robin@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let email =
            "From: Maya Chen <maya@example.net>\r\nSubject: Ferry times\r\n\r\nThe 9:10 ferry.\r\n";

        let calendar = text_of(
            Format::Calendar,
            &part("text/calendar", "7bit"),
            ics.as_bytes(),
        );
        let message = text_of(
            Format::Message,
            &part("message/rfc822", "7bit"),
            email.as_bytes(),
        );
        let html = text_of(
            Format::Html,
            &part("application/octet-stream", "base64"),
            b"PHA+SGVsbG8gPGI+dGhlcmU8L2I+PC9wPg==",
        );

        assert_eq!(
            calendar.as_deref(),
            Some("Team offsite, day one\nHarbour room\nCN=Robin Lee:mailto:robin@example.com")
        );
        assert_eq!(
            message.as_deref(),
            Some("Maya Chen\nmaya@example.net\nFerry times\nThe 9:10 ferry.")
        );
        assert_eq!(html.as_deref(), Some("Hello there"));
        assert_eq!(
            text_of(Format::Plain, &part("text/plain", "7bit"), b"  \r\n"),
            None
        );
        assert_eq!(
            text_of(
                Format::Pdf,
                &part("application/pdf", "7bit"),
                b"%PDF-broken"
            ),
            None
        );
    }
}
