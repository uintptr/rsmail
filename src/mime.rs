//! Decoding message content: header fields, text and HTML bodies, file names and folder
//! names, and making HTML safe to display.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::{Engine, alphabet};
use mail_parser::{AddressList, MessageParser};

use crate::remote::Part;
use crate::unsubscribe::{self, ListHeader};

/// Longest snippet shown in the message list, in characters.
const SNIPPET_CHARS: usize = 200;

/// Base64 as used inside IMAP folder names: `,` instead of `/` and no padding (RFC 3501
/// section 5.1.3).
const FOLDER_NAME_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::IMAP_MUTF7,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::RequireNone)
        .with_decode_allow_trailing_bits(true),
);

/// The HTML cleaner. Built once on first use: `LazyLock` is a thread-safe lazily
/// initialized global, like a module-level constant computed on first access.
static CLEANER: LazyLock<ammonia::Builder<'static>> = LazyLock::new(|| {
    let mut builder = ammonia::Builder::default();
    // Mail layouts depend on <style> blocks and presentational attributes. CSS cannot run
    // code, and the page that shows mail blocks scripts and remote loads with its CSP.
    builder
        .rm_clean_content_tags(&["style"])
        .add_tags(&["style", "center", "font"])
        .add_generic_attributes(&[
            "style",
            "class",
            "align",
            "valign",
            "bgcolor",
            "background",
            "width",
            "height",
            "border",
            "cellpadding",
            "cellspacing",
            "color",
            "face",
            "size",
            "dir",
        ])
        .set_tag_attribute_value("a", "target", "_blank")
        // `cid:` points at an image sent with the message; the reader swaps it for the
        // image itself. Nothing loads from a `cid:` URL as it stands.
        .url_schemes(HashSet::from(["http", "https", "mailto", "cid"]));
    builder
});

/// The header fields shown in the message list and reader.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Envelope {
    /// The Message-ID, used to store a message once however many folders hold it.
    pub message_id: Option<String>,
    /// The Date field as Unix time, if present and valid.
    pub date: Option<i64>,
    /// Decoded subject.
    pub subject: String,
    /// Display name of the first sender.
    pub from_name: String,
    /// Address of the first sender.
    pub from_addr: String,
    /// Recipients, as "Name <address>, ..." text.
    pub to: String,
    /// Copy recipients, in the same form.
    pub cc: String,
    /// Where replies should go (Reply-To), in the same form; empty when absent.
    pub reply_to: String,
    /// The thread's earlier Message-IDs (References), as `<id> <id>`; empty when absent.
    pub references: String,
    /// What the List-Unsubscribe fields say.
    pub list: ListHeader,
}

fn format_addresses(list: Option<AddressList<'_>>) -> String {
    let Some(list) = list else {
        return String::new();
    };
    let formatted: Vec<String> = list
        .mailboxes()
        .map(|mailbox| match (mailbox.name(), mailbox.address()) {
            (Some(name), Some(address)) => format!("{name} <{address}>"),
            (Some(name), None) => name.to_owned(),
            (None, Some(address)) => address.to_owned(),
            (None, None) => String::new(),
        })
        .filter(|text| !text.is_empty())
        .collect();
    formatted.join(", ")
}

/// Reads the envelope fields of a raw header block. Missing or broken fields come back
/// empty, never as an error.
pub fn parse_envelope(header: &[u8]) -> Envelope {
    let list = unsubscribe::list_header(header);
    let Some(message) = MessageParser::new().parse_headers(header) else {
        return Envelope {
            list,
            ..Envelope::default()
        };
    };
    let sender = message.from().and_then(|from| from.first());
    Envelope {
        message_id: message
            .message_id()
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        date: message
            .date()
            .filter(mail_parser::DateTime::is_valid)
            .map(|date| date.to_timestamp()),
        subject: message.subject().unwrap_or_default().trim().to_owned(),
        from_name: sender
            .and_then(|mailbox| mailbox.name())
            .unwrap_or_default()
            .to_owned(),
        from_addr: sender
            .and_then(|mailbox| mailbox.address())
            .unwrap_or_default()
            .to_owned(),
        to: format_addresses(message.to()),
        cc: format_addresses(message.cc()),
        reply_to: format_addresses(message.reply_to()),
        references: message.references().map_or_default(|ids| {
            ids.iter()
                .map(|id| format!("<{id}>"))
                .collect::<Vec<_>>()
                .join(" ")
        }),
        list,
    }
}

/// Keeps a value fit to sit inside a header line we build: no quotes, separators or
/// control characters.
fn header_safe(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_graphic() && !matches!(character, '"' | ';' | '\\'))
        .collect()
}

/// Decodes the content of a text part: undoes its transfer encoding (base64,
/// quoted-printable) and converts its charset to UTF-8.
///
/// # Arguments
///
/// * `part` - The part, as described by BODYSTRUCTURE
/// * `content` - Its content as fetched, still encoded
///
/// # Returns
///
/// The text, or HTML for a `text/html` part; `None` if it cannot be read.
pub fn decode_part(part: &Part, content: &[u8]) -> Option<String> {
    // The content arrives without the part's own header, so give mail-parser one built from
    // the BODYSTRUCTURE values. It then handles every encoding and charset.
    let charset = part
        .charset
        .as_ref()
        .map_or_default(|charset| format!("; charset=\"{}\"", header_safe(charset)));
    let header = format!(
        "Content-Type: {}{charset}\r\nContent-Transfer-Encoding: {}\r\n\r\n",
        header_safe(&part.mime_type),
        header_safe(&part.encoding)
    );
    let mut raw = header.into_bytes();
    raw.extend_from_slice(content);
    let message = MessageParser::new().parse(&raw)?;
    let body = if part.mime_type == "text/html" {
        message.body_html(0)
    } else {
        message.body_text(0)
    };
    body.map(Cow::into_owned)
}

/// Undoes a part's transfer encoding (base64, quoted-printable), for content that is not
/// text: attachments and images.
///
/// # Arguments
///
/// * `encoding` - The part's Content-Transfer-Encoding, lower case
/// * `content` - Its content as fetched
///
/// # Returns
///
/// The decoded bytes; content in an unknown encoding is returned as it came.
pub fn decode_binary(encoding: &str, content: &[u8]) -> Vec<u8> {
    // As in `decode_part`: mail-parser decodes once given a header to go with the content.
    let header = format!(
        "Content-Type: application/octet-stream\r\nContent-Transfer-Encoding: {}\r\n\r\n",
        header_safe(encoding)
    );
    let mut raw = header.into_bytes();
    raw.extend_from_slice(content);
    MessageParser::new().parse(&raw).map_or_else(
        || content.to_vec(),
        |message| message.root_part().decoded().into_owned(),
    )
}

/// The form a Content-ID is stored and compared in: no angle brackets or surrounding
/// space, lower case (mailers differ in case between the header and the HTML).
///
/// # Returns
///
/// `None` for an empty ID.
pub fn content_id(raw: &str) -> Option<String> {
    let id = raw
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim();
    (!id.is_empty()).then(|| id.to_lowercase())
}

/// Removes everything from mail HTML that could run code or break out of the reader.
pub fn clean_html(html: &str) -> String {
    CLEANER.clean(html).to_string()
}

/// Converts HTML to plain text, for the search index and snippets.
pub fn html_to_text(html: &str) -> String {
    mail_parser::html_to_text(html)
}

/// The start of a message's text for the message list, quoted lines skipped and white
/// space collapsed.
pub fn snippet(text: &str) -> String {
    let mut snippet = String::new();
    let words = text
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .flat_map(str::split_whitespace);
    for word in words {
        if !snippet.is_empty() {
            snippet.push(' ');
        }
        snippet.push_str(word);
        if snippet.chars().count() >= SNIPPET_CHARS {
            break;
        }
    }
    match snippet.char_indices().nth(SNIPPET_CHARS) {
        Some((cut, _)) => snippet[..cut].to_owned(),
        None => snippet,
    }
}

/// Decodes RFC 2047 encoded words (`=?utf-8?Q?...?=`) in a header-like value. Plain text
/// comes back unchanged.
pub fn decode_words(value: &str) -> String {
    if !value.contains("=?") {
        return value.to_owned();
    }
    let header = format!("Subject: {}\r\n\r\n", value.replace(['\r', '\n'], " "));
    MessageParser::new()
        .parse_headers(header.as_bytes())
        .and_then(|message| message.subject().map(str::to_owned))
        .unwrap_or_else(|| value.to_owned())
}

/// Decodes an RFC 2231 extended parameter value: `charset'language'percent-encoded`.
pub fn decode_extended_param(value: &str) -> String {
    let mut pieces = value.splitn(3, '\'');
    let (Some(charset), Some(_language), Some(encoded)) =
        (pieces.next(), pieces.next(), pieces.next())
    else {
        return value.to_owned();
    };
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut input = encoded.bytes();
    while let Some(byte) = input.next() {
        let decoded = if byte == b'%' {
            let digits = [input.next(), input.next()];
            match digits {
                [Some(high), Some(low)] => std::str::from_utf8(&[high, low])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok()),
                _ => None,
            }
        } else {
            Some(byte)
        };
        bytes.push(decoded.unwrap_or(b'?'));
    }
    if charset.eq_ignore_ascii_case("iso-8859-1") || charset.eq_ignore_ascii_case("latin1") {
        // Latin-1 bytes are the first 256 Unicode code points.
        bytes.into_iter().map(char::from).collect()
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn decode_utf7_run(encoded: &str) -> Option<String> {
    let bytes = FOLDER_NAME_BASE64.decode(encoded).ok()?;
    // `as_chunks` splits a slice into fixed-size arrays plus a remainder; a remainder means
    // the run was not whole UTF-16 code units.
    let (units, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    char::decode_utf16(units.iter().map(|unit| u16::from_be_bytes(*unit)))
        .collect::<Result<String, _>>()
        .ok()
}

/// Decodes an IMAP folder name from modified UTF-7: `Entw&APw-rfe` becomes `Entwürfe`.
/// Anything malformed is kept as written.
pub fn decode_folder_name(name: &str) -> String {
    let mut decoded = String::with_capacity(name.len());
    let mut rest = name;
    while let Some((plain, encoded)) = rest.split_once('&') {
        decoded.push_str(plain);
        let Some((run, after)) = encoded.split_once('-') else {
            decoded.push('&');
            decoded.push_str(encoded);
            return decoded;
        };
        if run.is_empty() {
            decoded.push('&');
        } else if let Some(text) = decode_utf7_run(run) {
            decoded.push_str(&text);
        } else {
            decoded.extend(["&", run, "-"]);
        }
        rest = after;
    }
    decoded.push_str(rest);
    decoded
}

/// Encodes a folder name in modified UTF-7, as IMAP commands want it: `Entwürfe` becomes
/// `Entw&APw-rfe`. The reverse of [`decode_folder_name`].
pub fn encode_folder_name(name: &str) -> String {
    let plain = |character: &char| matches!(character, ' '..='~');
    let characters: Vec<char> = name.chars().collect();
    let mut encoded = String::with_capacity(name.len());
    // One slice per run of characters that are all printable ASCII, or all not.
    for run in characters.chunk_by(|a, b| plain(a) == plain(b)) {
        let text: String = run.iter().collect();
        if run.first().is_some_and(plain) {
            encoded.push_str(&text.replace('&', "&-"));
        } else {
            let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
            encoded.push('&');
            encoded.push_str(&FOLDER_NAME_BASE64.encode(bytes));
            encoded.push('-');
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::Section;

    fn part(mime_type: &str, charset: &str, encoding: &str) -> Part {
        Part {
            section: Section::Part(vec![1]),
            mime_type: mime_type.to_owned(),
            charset: Some(charset.to_owned()),
            encoding: encoding.to_owned(),
            filename: None,
            content_id: None,
            attachment: false,
            size: 0,
        }
    }

    #[test]
    fn envelope_decodes_encoded_words_and_addresses() {
        let header = b"Message-ID: <abc@example.com>\r\n\
            From: =?UTF-8?Q?Ren=C3=A9e?= <renee@example.com>\r\n\
            To: Joe <joe@example.com>, anna@example.com\r\n\
            Subject: =?UTF-8?B?Q2Fmw6k=?= menu\r\n\
            Date: Tue, 15 Dec 2026 10:00:00 +0000\r\n\r\n";

        let envelope = parse_envelope(header);

        assert_eq!(envelope.message_id.as_deref(), Some("abc@example.com"));
        assert_eq!(envelope.subject, "Café menu");
        assert_eq!(envelope.from_name, "Renée");
        assert_eq!(envelope.from_addr, "renee@example.com");
        assert_eq!(envelope.to, "Joe <joe@example.com>, anna@example.com");
        assert_eq!(envelope.cc, "");
        assert_eq!(envelope.date, Some(1_797_328_800));
    }

    #[test]
    fn envelope_keeps_the_list_unsubscribe_fields() {
        let header = b"From: news@example.com\r\n\
            List-Unsubscribe: <https://example.com/u>\r\n\
            List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";

        let envelope = parse_envelope(header);

        assert_eq!(
            envelope.list,
            ListHeader {
                value: "<https://example.com/u>".to_owned(),
                one_click: true,
            }
        );
    }

    #[test]
    fn broken_header_gives_empty_envelope() {
        let envelope = parse_envelope(b"garbage without colon");

        assert_eq!(envelope.message_id, None);
        assert_eq!(envelope.date, None);
    }

    #[test]
    fn parts_decode_transfer_encoding_and_charset() {
        let quoted = decode_part(
            &part("text/plain", "iso-8859-1", "quoted-printable"),
            b"caf=E9",
        );
        let base64 = decode_part(&part("text/html", "utf-8", "base64"), b"PHA+aGk8L3A+");

        assert_eq!(quoted.as_deref().map(str::trim_end), Some("café"));
        assert_eq!(base64.as_deref(), Some("<p>hi</p>"));
    }

    #[test]
    fn clean_html_removes_scripts_and_keeps_layout() {
        let cleaned = clean_html(
            r#"<style>p{color:red}</style><p style="color:red" onclick="x()">hi</p>
               <script>alert(1)</script><a href="javascript:x()">bad</a>
               <a href="https://example.com">good</a>"#,
        );

        assert!(cleaned.contains("<style>p{color:red}</style>"), "{cleaned}");
        assert!(
            cleaned.contains(r#"<p style="color:red">hi</p>"#),
            "{cleaned}"
        );
        assert!(!cleaned.contains("script"), "{cleaned}");
        assert!(!cleaned.contains("javascript"), "{cleaned}");
        assert!(cleaned.contains(r#"target="_blank""#), "{cleaned}");
    }

    #[test]
    fn snippet_skips_quotes_and_collapses_space() {
        let text = "Hi Joe,\n\n> old quoted text\n  see   below.\n";

        assert_eq!(snippet(text), "Hi Joe, see below.");
        assert_eq!(snippet(&"word ".repeat(100)).chars().count(), SNIPPET_CHARS);
    }

    #[test]
    fn parameters_decode_both_encodings() {
        assert_eq!(
            decode_words("=?UTF-8?Q?r=C3=A9sum=C3=A9.pdf?="),
            "résumé.pdf"
        );
        assert_eq!(decode_words("plain.txt"), "plain.txt");
        assert_eq!(
            decode_extended_param("utf-8''r%C3%A9sum%C3%A9.pdf"),
            "résumé.pdf"
        );
        assert_eq!(decode_extended_param("iso-8859-1'en'caf%E9"), "café");
    }

    #[test]
    fn folder_names_decode_modified_utf7() {
        assert_eq!(decode_folder_name("Entw&APw-rfe"), "Entwürfe");
        assert_eq!(decode_folder_name("Tom &- Jerry"), "Tom & Jerry");
        assert_eq!(decode_folder_name("&ZeVnLIqe-"), "日本語");
        assert_eq!(decode_folder_name("broken &abc"), "broken &abc");
        assert_eq!(decode_folder_name("INBOX"), "INBOX");
    }

    #[test]
    fn folder_names_encode_to_modified_utf7_and_back() {
        assert_eq!(encode_folder_name("Entwürfe"), "Entw&APw-rfe");
        assert_eq!(encode_folder_name("Tom & Jerry"), "Tom &- Jerry");
        assert_eq!(encode_folder_name("日本語"), "&ZeVnLIqe-");
        assert_eq!(encode_folder_name("Receipts 2026"), "Receipts 2026");
        // An emoji is two UTF-16 code units.
        for name in ["🎉 party & más", "é&é", ""] {
            assert_eq!(decode_folder_name(&encode_folder_name(name)), name);
        }
    }

    #[test]
    fn binary_parts_decode_their_transfer_encoding() {
        // "PNG\r\n\x00\xff" in base64, folded the way mailers fold it.
        assert_eq!(
            decode_binary("base64", b"UE5HDQoA\r\n/w==\r\n"),
            b"PNG\r\n\x00\xff"
        );
        assert_eq!(decode_binary("quoted-printable", b"a=3Db=\r\nc"), b"a=bc");
        assert_eq!(
            decode_binary("7bit", b"Subject: hi\r\n\r\nbody"),
            b"Subject: hi\r\n\r\nbody"
        );
    }

    #[test]
    fn content_ids_lose_brackets_and_case() {
        assert_eq!(
            content_id(" <Logo.1@Example.com> ").as_deref(),
            Some("logo.1@example.com")
        );
        assert_eq!(content_id("<>"), None);
    }

    #[test]
    fn cleaning_keeps_cid_images_and_drops_other_schemes() {
        let html = clean_html(
            r#"<img src="cid:logo@x"><img src="javascript:alert(1)"><img src="data:image/png;base64,AA">"#,
        );

        assert!(html.contains(r#"src="cid:logo@x""#), "{html}");
        assert!(!html.contains("javascript"), "{html}");
        assert!(!html.contains("data:"), "{html}");
    }
}
