//! Writing mail: Markdown to HTML, recipient lists, and the MIME message that is sent.
//!
//! A message is written in Markdown. It goes out as `multipart/alternative`: the Markdown
//! itself as the plain-text part (it reads well as it is), and the HTML it turns into.

use std::fmt::Write as _;
use std::str::FromStr;
use std::time::SystemTime;

use lettre::Address;
use lettre::Message;
use lettre::address::Envelope;
use lettre::message::header::{ContentType, ContentTypeErr};
use lettre::message::{Attachment, Mailbox, MessageBuilder, MultiPart};
use pulldown_cmark::{Event, Options, Parser};
use thiserror::Error;

/// A quote in sent HTML. Mail programs keep inline styles more often than style sheets, so
/// each quote carries its own (the look Gmail gives them).
const QUOTE_TAG: &str =
    "<blockquote style=\"margin:0 0 0 0.8ex;border-left:1px solid #ccc;padding-left:1ex\">";
/// The type of an attachment whose own type is not a valid MIME type.
const UNKNOWN_TYPE: &str = "application/octet-stream";

/// Why a message cannot be built.
#[derive(Debug, Error)]
pub enum ComposeError {
    /// A recipient is not a valid address; the message is shown to the user.
    #[error("{0:?} is not a valid email address.")]
    BadAddress(String),
    /// Nobody to send to.
    #[error("Add at least one recipient.")]
    NoRecipients,
    /// The account's own address is not valid.
    #[error("the account's address {0:?} is not valid")]
    BadSender(String),
    /// An attachment's type could not be written.
    #[error("attachment type: {0}")]
    Type(#[from] ContentTypeErr),
    /// lettre refused the message.
    #[error("the message cannot be built: {0}")]
    Build(#[from] lettre::error::Error),
    /// No random bytes for the Message-ID.
    #[error("the system random number generator failed")]
    Random,
}

/// Markdown as cleaned HTML.
fn markdown_html(text: &str) -> String {
    let options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    // A line break typed in the editor stays a line break, as in chat apps and GitHub
    // comments. Plain Markdown would join the lines into one paragraph, which mangles
    // signatures and quoted mail.
    let events = Parser::new_ext(text, options).map(|event| match event {
        Event::SoftBreak => Event::HardBreak,
        other => other,
    });
    let mut html = String::new();
    pulldown_cmark::html::push_html(&mut html, events);
    // HTML typed into the Markdown passes through the parser; ammonia keeps what is safe.
    ammonia::Builder::default()
        .link_rel(Some("noopener noreferrer"))
        .clean(&html)
        .to_string()
}

/// The preview of a draft: its Markdown as cleaned HTML, to show inside the page.
pub fn preview(text: &str) -> String {
    markdown_html(text)
}

/// The HTML part of a message.
fn mail_html(text: &str) -> String {
    let body = markdown_html(text).replace("<blockquote>", QUOTE_TAG);
    format!("<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body>{body}</body></html>")
}

/// Splits a recipient list into its entries at commas and semicolons, except inside
/// quotes (`"Doe, Ann" <ann@x.org>`) and angle brackets.
fn split_entries(text: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let (mut start, mut quoted, mut angle) = (0, false, false);
    for (index, character) in text.char_indices() {
        match character {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' | ';' if !quoted && !angle => {
                entries.push(&text[start..index]);
                // Both separators are one byte long.
                start = index + 1;
            }
            _ => {}
        }
    }
    entries.push(&text[start..]);
    entries
        .into_iter()
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// One recipient: a display name (possibly empty) and an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipient {
    /// The name, without quotes.
    pub name: String,
    /// The address, as written.
    pub address: String,
}

impl Recipient {
    /// Reads `Name <address>`, `"Name" <address>` or a bare address.
    fn parse(entry: &str) -> Self {
        let entry = entry.trim();
        let (name, address) = match entry.rfind('<') {
            Some(open) if entry.ends_with('>') => {
                (&entry[..open], &entry[open + 1..entry.len() - 1])
            }
            _ => ("", entry),
        };
        let name = name.trim();
        let name = name
            .strip_prefix('"')
            .and_then(|name| name.strip_suffix('"'))
            .map_or_else(|| name.to_owned(), |name| name.replace("\\\"", "\""));
        Self {
            name,
            address: address.trim().to_owned(),
        }
    }

    /// The recipient as typed in a recipient field. A name with characters that would
    /// split or confuse the list is quoted.
    pub fn to_field(&self) -> String {
        if self.name.is_empty() {
            return self.address.clone();
        }
        let plain = self
            .name
            .chars()
            .all(|character| character.is_alphanumeric() || " .-_'".contains(character));
        if plain {
            format!("{} <{}>", self.name, self.address)
        } else {
            format!(
                "\"{}\" <{}>",
                self.name.replace('\\', "").replace('"', "\\\""),
                self.address
            )
        }
    }
}

/// The recipients in a list, typed or stored. Stored lists write names unquoted, so a name
/// with a comma (`Doe, Ann <ann@x.org>`) comes apart at the comma; a piece without an
/// address is joined to the named entry that follows it.
pub fn recipients(text: &str) -> Vec<Recipient> {
    let mut found = Vec::new();
    let mut pending: Option<String> = None;
    for entry in split_entries(text) {
        let named = entry.ends_with('>') && entry.contains('<');
        let entry = match pending.take() {
            Some(start) if named => format!("{start}, {entry}"),
            Some(start) => {
                found.push(Recipient::parse(&start));
                entry.to_owned()
            }
            None => entry.to_owned(),
        };
        if entry.contains('@') {
            found.push(Recipient::parse(&entry));
        } else {
            pending = Some(entry);
        }
    }
    if let Some(start) = pending {
        found.push(Recipient::parse(&start));
    }
    found
}

/// The mailboxes of a recipient field. `lenient` skips entries that are not addresses (a
/// draft may hold half-typed ones); otherwise the first such entry is the error.
fn mailboxes(text: &str, lenient: bool) -> Result<Vec<Mailbox>, ComposeError> {
    let mut found = Vec::new();
    for recipient in recipients(text) {
        match Address::from_str(&recipient.address) {
            Ok(address) => found.push(Mailbox::new(
                Some(recipient.name).filter(|name| !name.is_empty()),
                address,
            )),
            Err(_) if lenient => {}
            Err(_) => return Err(ComposeError::BadAddress(recipient.to_field())),
        }
    }
    Ok(found)
}

/// Checks the recipient fields of a message about to be sent.
///
/// # Errors
///
/// Returns `ComposeError::BadAddress` for an entry that is not an address, and
/// `ComposeError::NoRecipients` if there are none.
pub fn check_recipients(to: &str, cc: &str, bcc: &str) -> Result<(), ComposeError> {
    let mut count = 0;
    for field in [to, cc, bcc] {
        count += mailboxes(field, false)?.len();
    }
    if count == 0 {
        return Err(ComposeError::NoRecipients);
    }
    Ok(())
}

/// A new Message-ID, without angle brackets: random, at the sender's domain.
fn new_message_id(from: &Mailbox) -> Result<String, ComposeError> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|_| ComposeError::Random)?;
    let mut id = String::with_capacity(64);
    for byte in random {
        // Writing to a `String` cannot fail.
        let _ = write!(id, "{byte:02x}");
    }
    Ok(format!("{id}@{}", from.email.domain()))
}

/// A file to attach.
#[derive(Debug, Clone)]
pub struct OutgoingFile {
    /// Name shown to the recipient.
    pub filename: String,
    /// Its MIME type.
    pub mime_type: String,
    /// The bytes.
    pub content: Vec<u8>,
}

/// A message to build.
#[derive(Debug)]
pub struct Outgoing<'a> {
    /// The account's name and address.
    pub from: Mailbox,
    /// Recipient fields, as typed.
    pub to: &'a str,
    /// Copy recipients.
    pub cc: &'a str,
    /// Blind copy recipients: in the envelope, not in the sent header.
    pub bcc: &'a str,
    /// Subject.
    pub subject: &'a str,
    /// The text, in Markdown.
    pub body: &'a str,
    /// In-Reply-To of a reply: the answered message's id, in angle brackets.
    pub in_reply_to: Option<&'a str>,
    /// References of a reply: the thread's ids, in angle brackets.
    pub references: Option<&'a str>,
    /// Attachments.
    pub files: &'a [OutgoingFile],
}

impl Outgoing<'_> {
    /// Header fields shared by the sent message and its copy.
    fn builder(
        &self,
        message_id: &str,
        date: SystemTime,
        lenient: bool,
    ) -> Result<MessageBuilder, ComposeError> {
        let mut builder = Message::builder()
            .from(self.from.clone())
            .subject(self.subject.trim())
            .date(date)
            .message_id(Some(format!("<{message_id}>")))
            .user_agent("rsmail".to_owned());
        for mailbox in mailboxes(self.to, lenient)? {
            builder = builder.to(mailbox);
        }
        for mailbox in mailboxes(self.cc, lenient)? {
            builder = builder.cc(mailbox);
        }
        for mailbox in mailboxes(self.bcc, lenient)? {
            builder = builder.bcc(mailbox);
        }
        if let Some(id) = self.in_reply_to {
            builder = builder.in_reply_to(id.to_owned());
        }
        if let Some(ids) = self.references {
            builder = builder.references(ids.to_owned());
        }
        Ok(builder)
    }

    /// The text and HTML versions, with the attachments after them.
    fn body(&self) -> Result<MultiPart, ComposeError> {
        let text = self.body.replace("\r\n", "\n");
        let html = mail_html(&text);
        let alternative = MultiPart::alternative_plain_html(text, html);
        if self.files.is_empty() {
            return Ok(alternative);
        }
        let mut mixed = MultiPart::mixed().multipart(alternative);
        for file in self.files {
            let content_type = ContentType::parse(&file.mime_type)
                .or_else(|_| ContentType::parse(UNKNOWN_TYPE))?;
            mixed = mixed.singlepart(
                Attachment::new(file.filename.clone()).body(file.content.clone(), content_type),
            );
        }
        Ok(mixed)
    }

    /// Builds the message to send.
    ///
    /// # Arguments
    ///
    /// * `date` - Its Date header
    ///
    /// # Returns
    ///
    /// The message as sent (without Bcc), the copy for the Sent folder (with Bcc), the
    /// envelope and the Message-ID.
    ///
    /// # Errors
    ///
    /// Returns `ComposeError::BadAddress` for a recipient that is not an address,
    /// `ComposeError::NoRecipients` without any, and failures to build the message.
    pub fn build(&self, date: SystemTime) -> Result<Built, ComposeError> {
        check_recipients(self.to, self.cc, self.bcc)?;
        let message_id = new_message_id(&self.from)?;
        let builder = self.builder(&message_id, date, false)?;
        let body = self.body()?;
        let sent = builder.clone().multipart(body.clone())?;
        let copy = builder.keep_bcc().multipart(body)?;
        Ok(Built {
            envelope: sent.envelope().clone(),
            sent: sent.formatted(),
            copy: copy.formatted(),
            message_id,
        })
    }

    /// Builds the copy of a draft for the Drafts folder: recipients that are not addresses
    /// yet are left out, and there may be none.
    ///
    /// # Returns
    ///
    /// The message and its new Message-ID (each saved version gets its own).
    ///
    /// # Errors
    ///
    /// Returns the failure to build the message.
    pub fn build_draft(&self, date: SystemTime) -> Result<(Vec<u8>, String), ComposeError> {
        let message_id = new_message_id(&self.from)?;
        // The envelope is never used; giving one spares lettre from requiring recipients.
        let envelope = Envelope::new(Some(self.from.email.clone()), vec![self.from.email.clone()])?;
        let message = self
            .builder(&message_id, date, true)?
            .keep_bcc()
            .envelope(envelope)
            .multipart(self.body()?)?;
        Ok((message.formatted(), message_id))
    }
}

/// A built message.
#[derive(Debug)]
pub struct Built {
    /// Its Message-ID, without angle brackets.
    pub message_id: String,
    /// Who the server delivers it to: every recipient, Bcc included.
    pub envelope: Envelope,
    /// The message as sent, without its Bcc header.
    pub sent: Vec<u8>,
    /// The copy kept in the Sent folder, with Bcc so the sender sees who got one.
    pub copy: Vec<u8>,
}

/// The account's own mailbox for the From header.
///
/// # Errors
///
/// Returns `ComposeError::BadSender` if the account's address is not valid.
pub fn sender(name: Option<&str>, email: &str) -> Result<Mailbox, ComposeError> {
    let address =
        Address::from_str(email.trim()).map_err(|_| ComposeError::BadSender(email.to_owned()))?;
    Ok(Mailbox::new(
        name.map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        address,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outgoing<'a>(to: &'a str, bcc: &'a str, files: &'a [OutgoingFile]) -> Outgoing<'a> {
        Outgoing {
            from: sender(Some("Joe"), "joe@example.com").expect("valid sender"),
            to,
            cc: "",
            bcc,
            subject: "Lunch",
            body: "Hi Ann,\nnoon?\n\n> earlier text",
            in_reply_to: Some("<m1@example.org>"),
            references: Some("<m0@example.org> <m1@example.org>"),
            files,
        }
    }

    #[test]
    fn markdown_keeps_line_breaks_and_drops_scripts() {
        let html = preview("first line\nsecond line\n\n**bold** <script>alert(1)</script>");
        assert!(html.contains("first line<br>\nsecond line"), "{html}");
        assert!(html.contains("<strong>bold</strong>"), "{html}");
        assert!(!html.contains("script"), "{html}");
    }

    #[test]
    fn quotes_in_sent_html_carry_their_own_style() {
        let html = mail_html("> quoted");
        assert!(html.contains(QUOTE_TAG), "{html}");
        assert!(!preview("> quoted").contains("style"));
    }

    #[test]
    fn recipient_lists_split_at_commas_outside_names() {
        let list = recipients("\"Doe, Ann\" <ann@x.org>; bob@y.org, Doe, Carl <carl@z.org>");
        let fields: Vec<String> = list.iter().map(Recipient::to_field).collect();
        assert_eq!(
            fields,
            [
                "\"Doe, Ann\" <ann@x.org>",
                "bob@y.org",
                "\"Doe, Carl\" <carl@z.org>"
            ]
        );
    }

    #[test]
    fn a_recipient_that_is_not_an_address_is_named() {
        let error = outgoing("ann@x.org, bob", "", &[])
            .build(SystemTime::now())
            .expect_err("bob is no address");
        assert_eq!(error.to_string(), "\"bob\" is not a valid email address.");
        assert!(matches!(
            outgoing(" , ", "", &[]).build(SystemTime::now()),
            Err(ComposeError::NoRecipients)
        ));
    }

    #[test]
    fn blind_copies_are_delivered_but_only_the_copy_names_them() {
        let built = outgoing("Ann Lée <ann@x.org>", "boss@y.org", &[])
            .build(SystemTime::now())
            .expect("built");
        let sent = String::from_utf8(built.sent).expect("ascii");
        let copy = String::from_utf8(built.copy).expect("ascii");
        let recipients: Vec<String> = built
            .envelope
            .to()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(recipients, ["ann@x.org", "boss@y.org"]);
        assert!(!sent.contains("boss@y.org"), "{sent}");
        assert!(copy.contains("Bcc: boss@y.org"), "{copy}");
        assert!(sent.contains(&format!("Message-ID: <{}>", built.message_id)));
        assert!(built.message_id.ends_with("@example.com"));
        assert!(sent.contains("In-Reply-To: <m1@example.org>"), "{sent}");
        assert!(sent.contains("multipart/alternative"), "{sent}");
        assert!(sent.contains("text/html"), "{sent}");
    }

    #[test]
    fn files_follow_the_text_and_drafts_need_no_recipients() {
        let files = [OutgoingFile {
            filename: "notes.txt".to_owned(),
            mime_type: "not a type".to_owned(),
            content: b"remember".to_vec(),
        }];
        let built = outgoing("ann@x.org", "", &files)
            .build(SystemTime::now())
            .expect("built");
        let sent = String::from_utf8(built.sent).expect("ascii");
        assert!(sent.contains("multipart/mixed"), "{sent}");
        assert!(sent.contains("filename=\"notes.txt\""), "{sent}");
        assert!(sent.contains("application/octet-stream"), "{sent}");

        let (draft, id) = outgoing("half typed", "", &[])
            .build_draft(SystemTime::now())
            .expect("a draft needs no recipient");
        let draft = String::from_utf8(draft).expect("ascii");
        assert!(draft.contains(&format!("<{id}>")));
        assert!(!draft.contains("half typed"), "{draft}");
    }
}
