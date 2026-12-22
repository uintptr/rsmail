//! Prepares a stored HTML body for one reader: puts in the images sent with the message,
//! raises text the sender made too small, and collapses deeply nested quotes. This runs
//! each time a body is served, so a changed setting applies to mail that is already stored.
//!
//! The input is the cleaner's output, serialized by html5ever. In it, text has `<` and `&`
//! escaped, and every attribute value is in double quotes with `"` escaped. So a `<` outside
//! a quoted value always starts a tag, and a small scanner is enough to find tags, `style`
//! attributes and `<style>` blocks.

use std::borrow::Cow;
use std::fmt::Write;
use std::ops::Range;

use crate::mime;

/// Opens a collapsed quote. `<details>` needs no script, so it works in the sandboxed frame.
const QUOTE_OPEN: &str = "<details class=\"rs-quote\"><summary>Quoted text</summary>";
const QUOTE_CLOSE: &str = "</details>";
/// Pixel sizes of the CSS size keywords small enough to matter.
const SMALL_KEYWORDS: [(&str, f64); 3] = [("xx-small", 9.0), ("x-small", 10.0), ("small", 13.0)];
/// Pixels per point.
const PX_PER_PT: f64 = 4.0 / 3.0;
/// Text smaller than this is not meant to be read: templates use 0 or 1 pixel text to hide
/// a preview snippet. It is left alone.
const HIDDEN_BELOW_PX: f64 = 4.0;
/// The page's own base text size (see the mail page style in `web`).
const BASE_PX: u32 = 15;
/// Attributes that load an image: `<img src>`, and `background` on tables and cells.
const IMAGE_ATTRIBUTES: [&str; 2] = ["src", "background"];

/// Fixed widths above this many pixels are made flexible for a phone ([`fit_width`]).
/// Narrower ones (icons, buttons, spacers) fit any screen and keep their size.
const FIT_ABOVE_PX: f64 = 280.0;
/// Page style that goes with [`fit_width`]: nothing keeps a line wider than the screen, and
/// the page is as tall as its content, not its frame (the frame is sized to the page).
pub const FIT_STYLE: &str = "body{margin:12px}\
html,body{height:auto!important;min-height:0!important}*{box-sizing:border-box}\
img{max-width:100%!important}pre{white-space:pre-wrap}\
td[nowrap],th[nowrap]{white-space:normal}";

/// How to prepare a body.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Smallest text size, in pixels; `None` keeps the sender's sizes.
    pub min_font_px: Option<u32>,
    /// Quote levels left open; deeper ones are collapsed. `None` leaves all open.
    pub quote_levels: Option<u32>,
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

/// The length of the tag at the start of `rest` (which starts with `<`), up to and
/// including its `>`. A `>` inside a quoted attribute value does not end it.
fn tag_len(rest: &str) -> usize {
    let mut quoted = false;
    for (index, byte) in rest.bytes().enumerate().skip(1) {
        match byte {
            b'"' => quoted = !quoted,
            b'>' if !quoted => return index.saturating_add(1),
            _ => {}
        }
    }
    rest.len()
}

/// A tag's element name, and whether it is an end tag.
fn tag_name(tag: &str) -> (&str, bool) {
    let inner = &tag[1..];
    let (inner, closing) = match inner.strip_prefix('/') {
        Some(rest) => (rest, true),
        None => (inner, false),
    };
    let end = inner
        .find(|c: char| !is_name_char(c))
        .unwrap_or(inner.len());
    (&inner[..end], closing)
}

/// Where the first case-insensitive match of the ASCII `needle` starts in `haystack`.
fn find_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
}

/// A font size in pixels, and how many bytes of `word` spell it (a unit-less `0`, `em`,
/// `%` and other relative sizes give `None`).
fn size_px(word: &str) -> Option<(f64, usize)> {
    // `9px!important` is still 9px.
    let core = word.split('!').next().unwrap_or(word);
    if let Some((keyword, px)) = SMALL_KEYWORDS.iter().find(|(keyword, _)| core == *keyword) {
        return Some((*px, keyword.len()));
    }
    let digits = core
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(core.len());
    let number: f64 = core.get(..digits)?.parse().ok()?;
    let px = match &core[digits..] {
        "px" => number,
        "pt" => number * PX_PER_PT,
        _ => return None,
    };
    // Number and unit: all of it.
    Some((px, core.len()))
}

/// The span of the size in a `font-size` value, or in a `font` shorthand value, when it is
/// below `min` pixels (and not so small that it hides text).
fn small_size(lower: &str, value: Range<usize>, shorthand: bool, min: u32) -> Option<Range<usize>> {
    let text = &lower[value.clone()];
    for word in text
        .split(char::is_whitespace)
        .filter(|word| !word.is_empty())
    {
        // Where `word` starts within `lower`: both are slices of one string, so the
        // difference of their addresses is the offset.
        let within = (word.as_ptr() as usize).saturating_sub(text.as_ptr() as usize);
        let start = value.start.saturating_add(within);
        // In the shorthand, `12px/1.5` is the size, then the line height.
        let size = word.split('/').next().unwrap_or(word);
        if let Some((px, len)) = size_px(size) {
            let small = (HIDDEN_BELOW_PX..f64::from(min)).contains(&px);
            return small.then_some(start..start.saturating_add(len));
        }
        if !shorthand {
            return None;
        }
    }
    None
}

/// Raises the `font-size` and `font` declarations of a style sheet or `style` attribute
/// that are below `min` pixels.
fn raise_in_css(css: &str, min: u32) -> Cow<'_, str> {
    // ASCII lowercasing keeps every byte offset, so spans found in `lower` apply to `css`.
    let lower = css.to_ascii_lowercase();
    let mut edits = Vec::new();
    let mut from = 0;
    while let Some(found) = lower[from..].find("font") {
        let at = from.saturating_add(found);
        from = at.saturating_add("font".len());
        // Part of a longer name, such as `x-font`?
        if lower[..at].chars().next_back().is_some_and(is_name_char) {
            continue;
        }
        let (shorthand, name_end) = if lower[at..].starts_with("font-size") {
            (false, at.saturating_add("font-size".len()))
        } else {
            (true, from)
        };
        // `font-family`, `font-weight` and the like.
        if shorthand && lower[name_end..].chars().next().is_some_and(is_name_char) {
            continue;
        }
        let Some(value) = lower[name_end..].trim_start().strip_prefix(':') else {
            continue;
        };
        let value_start = lower.len().saturating_sub(value.len());
        let value_end = value
            .find([';', '}'])
            .map_or(lower.len(), |end| value_start.saturating_add(end));
        if let Some(span) = small_size(&lower, value_start..value_end, shorthand, min) {
            edits.push(span);
        }
        from = value_end;
    }
    if edits.is_empty() {
        return Cow::Borrowed(css);
    }
    let added = edits.len().saturating_mul(4);
    let mut raised = String::with_capacity(css.len().saturating_add(added));
    let mut copied = 0;
    for span in edits {
        raised.push_str(&css[copied..span.start]);
        // Writing to a `String` cannot fail.
        let _ = write!(raised, "{min}px");
        copied = span.end;
    }
    raised.push_str(&css[copied..]);
    Cow::Owned(raised)
}

/// Raises small sizes in a tag's `style` attribute.
fn raise_in_tag(tag: &str, min: u32) -> Cow<'_, str> {
    const STYLE: &str = "style=\"";
    let mut quoted = false;
    for (index, byte) in tag.bytes().enumerate() {
        // Where an attribute after this byte has its name, and its value.
        let name = index.saturating_add(1);
        let start = name.saturating_add(STYLE.len());
        if byte == b'"' {
            quoted = !quoted;
        } else if !quoted
            && byte.is_ascii_whitespace()
            && tag
                .get(name..start)
                .is_some_and(|name| name.eq_ignore_ascii_case(STYLE))
        {
            let end = tag[start..]
                .find('"')
                .map_or(tag.len(), |end| start.saturating_add(end));
            return match raise_in_css(&tag[start..end], min) {
                Cow::Owned(css) => Cow::Owned(format!("{}{css}{}", &tag[..start], &tag[end..])),
                Cow::Borrowed(_) => Cow::Borrowed(tag),
            };
        }
    }
    Cow::Borrowed(tag)
}

/// Where the bytes of `text` that are `wanted` end, looking from `from` on.
fn skip_while<P>(text: &str, from: usize, wanted: P) -> usize
where
    P: Fn(u8) -> bool,
{
    text.bytes()
        .enumerate()
        .skip(from)
        .find(|(_, byte)| !wanted(*byte))
        .map_or(text.len(), |(index, _)| index)
}

/// The spans of the values of a tag's attributes named in `names`. In the cleaner's output
/// every value is double-quoted, so a value runs from `="` to the next `"`.
fn attribute_values(tag: &str, names: &[&str]) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    // Past `<` and the element name.
    let mut index = skip_while(tag, 1, |byte| !byte.is_ascii_whitespace() && byte != b'>');
    loop {
        let name_start = skip_while(tag, index, |byte| byte.is_ascii_whitespace());
        index = skip_while(tag, name_start, |byte| {
            !byte.is_ascii_whitespace() && !matches!(byte, b'=' | b'>' | b'/')
        });
        if index == name_start {
            return spans;
        }
        // An attribute without a value.
        if !tag[index..].starts_with("=\"") {
            continue;
        }
        let value_start = index.saturating_add("=\"".len());
        let value_end = tag[value_start..]
            .find('"')
            .map_or(tag.len(), |end| value_start.saturating_add(end));
        if names
            .iter()
            .any(|name| tag[name_start..index].eq_ignore_ascii_case(name))
        {
            spans.push(value_start..value_end);
        }
        index = value_end.saturating_add(1);
    }
}

/// Decodes `%xx` escapes, as in the ID part of a `cid:` URL or a file name the browser
/// encoded with `encodeURIComponent`. Bytes that are not UTF-8 become U+FFFD.
pub fn percent_decode(text: &str) -> String {
    let mut decoded = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        // The byte the escape stands for, and what follows its two digits.
        let escaped = (byte == b'%')
            .then(|| after.split_first_chunk::<2>())
            .flatten()
            .filter(|(hex, _)| hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|(hex, after)| {
                let byte = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
                Some((byte, after))
            });
        let (byte, after) = escaped.unwrap_or((byte, after));
        decoded.push(byte);
        rest = after;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// The Content-ID a `cid:` attribute value points at, in the form [`mime::content_id`]
/// gives; `None` for any other URL.
fn cid_target(value: &str) -> Option<String> {
    let id = value
        .get(..4)
        .filter(|scheme| scheme.eq_ignore_ascii_case("cid:"))
        .map(|_| &value[4..])?;
    // The serializer wrote `&` as `&amp;`; the URL itself escapes with `%`.
    mime::content_id(&percent_decode(&id.replace("&amp;", "&")))
}

/// Calls `visit` with each tag of `html` and the offset it starts at.
fn for_each_tag<F>(html: &str, mut visit: F)
where
    F: FnMut(usize, &str),
{
    let mut offset = 0;
    while let Some(found) = html[offset..].find('<') {
        let start = offset.saturating_add(found);
        let end = start.saturating_add(tag_len(&html[start..]));
        visit(start, &html[start..end]);
        offset = end;
    }
}

/// The images sent with a message that its HTML shows: the Content-IDs of its `cid:`
/// image URLs, in the form [`mime::content_id`] gives.
pub fn cid_references(html: &str) -> Vec<String> {
    let mut found = Vec::new();
    for_each_tag(html, |_, tag| {
        for span in attribute_values(tag, &IMAGE_ATTRIBUTES) {
            if let Some(id) = cid_target(&tag[span]) {
                found.push(id);
            }
        }
    });
    found
}

/// Whether a URL loads from the web: `http`, `https`, or scheme-relative (`//host/...`).
fn is_remote(url: &str) -> bool {
    let url = url.trim_start();
    ["http:", "https:", "//"].iter().any(|start| {
        url.get(..start.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(start))
    })
}

/// The URLs of the CSS `url()` calls in `html`, in `style` attributes and blocks alike, as
/// they start (the rest of the text follows each).
fn css_urls(html: &str) -> impl Iterator<Item = &str> {
    // In an attribute value the serializer wrote `"` as `&quot;`.
    const QUOTES: [&str; 4] = ["&quot;", "&#39;", "\"", "'"];
    let mut rest = html;
    std::iter::from_fn(move || {
        let start = find_ignore_case(rest, "url(")?.saturating_add("url(".len());
        rest = &rest[start..];
        let mut url = rest.trim_start();
        if let Some(quote) = QUOTES.iter().find(|quote| url.starts_with(**quote)) {
            url = &url[quote.len()..];
        }
        Some(url)
    })
}

/// Whether a body shows images from the web (which the reader blocks until the user lets
/// them load): an image attribute, or a CSS `url()`, with a web URL.
///
/// # Arguments
///
/// * `html` - The body as stored (already cleaned)
pub fn has_remote_images(html: &str) -> bool {
    let mut found = false;
    for_each_tag(html, |_, tag| {
        found = found
            || attribute_values(tag, &IMAGE_ATTRIBUTES)
                .into_iter()
                .any(|span| is_remote(&tag[span]));
    });
    found || css_urls(html).any(is_remote)
}

/// Replaces `cid:` image URLs with what `image` gives for their Content-ID (a `data:` URL).
/// URLs it has nothing for are left alone; they show as missing images.
///
/// # Arguments
///
/// * `html` - The body as stored (already cleaned)
/// * `image` - Looks up an image by Content-ID; what it returns goes inside a
///   double-quoted attribute, so it must not contain `"` or `&`
pub fn embed_images<F>(html: &str, mut image: F) -> Cow<'_, str>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    for_each_tag(html, |start, tag| {
        for span in attribute_values(tag, &IMAGE_ATTRIBUTES) {
            if let Some(url) = cid_target(&tag[span.clone()]).and_then(|id| image(&id)) {
                let from = start.saturating_add(span.start);
                let to = start.saturating_add(span.end);
                edits.push((from..to, url));
            }
        }
    });
    if edits.is_empty() {
        return Cow::Borrowed(html);
    }
    let added: usize = edits.iter().map(|(_, url)| url.len()).sum();
    let mut embedded = String::with_capacity(html.len().saturating_add(added));
    let mut copied = 0;
    for (span, url) in edits {
        embedded.push_str(&html[copied..span.start]);
        embedded.push_str(&url);
        copied = span.end;
    }
    embedded.push_str(&html[copied..]);
    Cow::Owned(embedded)
}

fn push_raised<'a>(
    out: &mut String,
    text: &'a str,
    min: Option<u32>,
    raise: fn(&'a str, u32) -> Cow<'a, str>,
) {
    match min {
        Some(min) => out.push_str(&raise(text, min)),
        None => out.push_str(text),
    }
}

/// Prepares a stored HTML body for display.
///
/// # Arguments
///
/// * `html` - The body as stored (already cleaned)
/// * `options` - The reader's text size and quote settings
///
/// # Returns
///
/// The body to put in the page.
pub fn prepare(html: &str, options: Options) -> String {
    let mut out = String::with_capacity(html.len().saturating_add(256));
    let mut rest = html;
    let mut depth: u32 = 0;
    // Whether a quote was collapsed: its end closes the `<details>` too.
    let mut collapsed_at = None;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let (tag, after) = rest[start..].split_at(tag_len(&rest[start..]));
        rest = after;
        let (name, closing) = tag_name(tag);
        let quote = name.eq_ignore_ascii_case("blockquote");
        if quote && !closing {
            depth = depth.saturating_add(1);
            if collapsed_at.is_none() && options.quote_levels.is_some_and(|levels| depth > levels) {
                out.push_str(QUOTE_OPEN);
                collapsed_at = Some(depth);
            }
        }
        push_raised(&mut out, tag, options.min_font_px, raise_in_tag);
        if quote && closing {
            if collapsed_at == Some(depth) {
                out.push_str(QUOTE_CLOSE);
                collapsed_at = None;
            }
            depth = depth.saturating_sub(1);
        }
        if !closing && name.eq_ignore_ascii_case("style") {
            let end = find_ignore_case(rest, "</style").unwrap_or(rest.len());
            let (css, after) = rest.split_at(end);
            push_raised(&mut out, css, options.min_font_px, raise_in_css);
            rest = after;
        }
    }
    out.push_str(rest);
    if collapsed_at.is_some() {
        out.push_str(QUOTE_CLOSE);
    }
    out
}

/// Whether a whole CSS value (`600px`, `600px !important`) is a size too wide for a phone.
fn too_wide(value: &str) -> bool {
    let size = value.split('!').next().unwrap_or(value).trim();
    size_px(size).is_some_and(|(px, len)| len == size.len() && px > FIT_ABOVE_PX)
}

/// Makes the wide `width` and `min-width` declarations of a style sheet or `style`
/// attribute flexible. `max-width` already is, and media queries are left alone.
fn fit_css(css: &str) -> Cow<'_, str> {
    // ASCII lowercasing keeps every byte offset, so spans found in `lower` apply to `css`.
    let lower = css.to_ascii_lowercase();
    let mut fitted = String::new();
    let mut copied = 0;
    let mut from = 0;
    while let Some(found) = lower[from..].find("width") {
        let at = from.saturating_add(found);
        from = at.saturating_add("width".len());
        let before = &lower[..at];
        let (name_start, flexible) = match before.strip_suffix("min-") {
            Some(before) => (before, "0"),
            None => (before, "100%"),
        };
        // Part of a longer name, such as `max-width`?
        if name_start.chars().next_back().is_some_and(is_name_char) {
            continue;
        }
        let Some(value) = lower[from..].trim_start().strip_prefix(':') else {
            continue;
        };
        let start = lower.len().saturating_sub(value.len());
        let end = value
            .find([';', '}'])
            .map_or(lower.len(), |end| start.saturating_add(end));
        if !too_wide(&lower[start..end]) {
            continue;
        }
        fitted.push_str(&css[copied..start]);
        fitted.push_str(flexible);
        if lower[start..end].contains("!important") {
            fitted.push_str("!important");
        }
        copied = end;
        from = end;
    }
    if copied == 0 {
        return Cow::Borrowed(css);
    }
    fitted.push_str(&css[copied..]);
    Cow::Owned(fitted)
}

/// Makes the wide `width` attribute and `style` widths of one tag flexible. Images are
/// left to [`FIT_STYLE`], which scales them.
fn fit_tag(tag: &str) -> Cow<'_, str> {
    let (name, closing) = tag_name(tag);
    if closing || name.eq_ignore_ascii_case("img") {
        return Cow::Borrowed(tag);
    }
    let mut edits: Vec<(Range<usize>, String)> = Vec::new();
    for span in attribute_values(tag, &["width"]) {
        let value = tag[span.clone()].trim();
        let pixels = value.strip_suffix("px").unwrap_or(value);
        if pixels.parse::<f64>().is_ok_and(|px| px > FIT_ABOVE_PX) {
            // A cell without a width shares its table's.
            let flexible = if name.eq_ignore_ascii_case("table") {
                "100%"
            } else {
                ""
            };
            edits.push((span, flexible.to_owned()));
        }
    }
    for span in attribute_values(tag, &["style"]) {
        if let Cow::Owned(css) = fit_css(&tag[span.clone()]) {
            edits.push((span, css));
        }
    }
    if edits.is_empty() {
        return Cow::Borrowed(tag);
    }
    edits.sort_by_key(|(span, _)| span.start);
    let mut fitted = String::with_capacity(tag.len());
    let mut copied = 0;
    for (span, value) in edits {
        fitted.push_str(&tag[copied..span.start]);
        fitted.push_str(&value);
        copied = span.end;
    }
    fitted.push_str(&tag[copied..]);
    Cow::Owned(fitted)
}

/// Makes a body laid out for a wide window fit a phone. Newsletters set their tables to
/// some 600 pixels, which would run off the screen: such widths become flexible. Goes with
/// [`FIT_STYLE`].
///
/// # Arguments
///
/// * `html` - The body, as [`prepare`] returns it
///
/// # Returns
///
/// The body with its wide fixed widths made flexible.
pub fn fit_width(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let (tag, after) = rest[start..].split_at(tag_len(&rest[start..]));
        rest = after;
        out.push_str(&fit_tag(tag));
        let (name, closing) = tag_name(tag);
        if !closing && name.eq_ignore_ascii_case("style") {
            let end = find_ignore_case(rest, "</style").unwrap_or(rest.len());
            let (css, after) = rest.split_at(end);
            out.push_str(&fit_css(css));
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Extra page style for these options: the look of collapsed quotes, and a floor under the
/// page's own base size and under `<font size>`, which styles cannot reach.
pub fn page_style(options: Options) -> String {
    let mut style = String::from(
        ".rs-quote>summary{margin:8px 0;color:#5f6368;font-size:.85em;cursor:pointer}",
    );
    if let Some(min) = options.min_font_px {
        // Writing to a `String` cannot fail.
        if min > BASE_PX {
            let _ = write!(style, "html{{font-size:{min}px}}");
        }
        // `<font size=1>` is x-small (10px), `size=2` small (13px); the minus sizes are
        // relative steps down.
        if f64::from(min) > SMALL_KEYWORDS[1].1 {
            let _ = write!(
                style,
                "font[size=\"1\"],font[size=\"-2\"]{{font-size:{min}px}}"
            );
        }
        if f64::from(min) > SMALL_KEYWORDS[2].1 {
            let _ = write!(
                style,
                "font[size=\"2\"],font[size=\"-1\"]{{font-size:{min}px}}"
            );
        }
    }
    style
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raise(html: &str, min: u32) -> String {
        prepare(
            html,
            Options {
                min_font_px: Some(min),
                quote_levels: None,
            },
        )
    }

    fn collapse(html: &str, levels: u32) -> String {
        prepare(
            html,
            Options {
                min_font_px: None,
                quote_levels: Some(levels),
            },
        )
    }

    #[test]
    fn small_sizes_in_styles_are_raised() {
        let html = concat!(
            r#"<style>.a{font-size:9px}.b{FONT: italic 8pt/1.2 Arial}.c{font-size:20px}</style>"#,
            r#"<p style="color:red; font-size: x-small !important">tiny</p>"#,
            r#"<p style="font-family:Arial;font-size:10px;font-weight:bold">t</p>"#
        );

        assert_eq!(
            raise(html, 14),
            concat!(
                r#"<style>.a{font-size:14px}.b{FONT: italic 14px/1.2 Arial}.c{font-size:20px}</style>"#,
                r#"<p style="color:red; font-size: 14px !important">tiny</p>"#,
                r#"<p style="font-family:Arial;font-size:14px;font-weight:bold">t</p>"#
            )
        );
    }

    #[test]
    fn hidden_relative_and_large_sizes_are_kept() {
        let html = concat!(
            r#"<div style="font-size:0px;max-height:0">preview</div>"#,
            r#"<p style="font-size:1px">x</p><p style="font-size:0.7em">y</p>"#,
            r#"<p style="font-size:16px">z</p><p style="font-family:Courier">w</p>"#
        );

        assert_eq!(raise(html, 14), html);
    }

    #[test]
    fn only_styles_are_touched_not_text_or_other_attributes() {
        let html = concat!(
            r#"<p title="font-size:9px" style="color:red">CSS tip: font-size:9px</p>"#,
            r#"<img alt="a > b style=&quot;font-size:9px&quot;" style="font-size:9px">"#
        );

        assert_eq!(
            raise(html, 12),
            concat!(
                r#"<p title="font-size:9px" style="color:red">CSS tip: font-size:9px</p>"#,
                r#"<img alt="a > b style=&quot;font-size:9px&quot;" style="font-size:12px">"#
            )
        );
    }

    #[test]
    fn quotes_deeper_than_the_setting_are_collapsed() {
        let html = "<p>reply</p><blockquote>one<blockquote>two<blockquote>three</blockquote>\
                    </blockquote></blockquote><blockquote>again</blockquote>";

        assert_eq!(
            collapse(html, 1),
            format!(
                "<p>reply</p><blockquote>one{QUOTE_OPEN}<blockquote>two<blockquote>three\
                 </blockquote></blockquote>{QUOTE_CLOSE}</blockquote><blockquote>again</blockquote>"
            )
        );
        assert_eq!(
            collapse("<blockquote>a</blockquote>x<blockquote>b", 0),
            format!(
                "{QUOTE_OPEN}<blockquote>a</blockquote>{QUOTE_CLOSE}x{QUOTE_OPEN}<blockquote>b{QUOTE_CLOSE}"
            )
        );
        assert_eq!(prepare(html, Options::default()), html);
    }

    #[test]
    fn wide_fixed_widths_become_flexible() {
        let html = concat!(
            r#"<style>.a{WIDTH: 640px;color:red}.b{min-width:600px !important}</style>"#,
            r#"<table width="600" style="width:600px; margin:0"><tr><td width="580px">width:900px"#,
            r#"</td></tr></table>"#
        );
        assert_eq!(
            fit_width(html),
            concat!(
                r#"<style>.a{WIDTH:100%;color:red}.b{min-width:0!important}</style>"#,
                r#"<table width="100%" style="width:100%; margin:0"><tr><td width="">width:900px"#,
                r#"</td></tr></table>"#
            )
        );
    }

    #[test]
    fn widths_that_fit_and_media_queries_are_kept() {
        let html = concat!(
            r#"<style>@media (min-width: 600px) {.a{color:red}}.b{max-width:600px;width:50%}"#,
            r#".c{border-width:300px}</style><table width="100%"><tr><td width="40">"#,
            r#"<img src="data:x" width="600"><p style="width:120px">x</p></td></tr></table>"#
        );
        assert_eq!(fit_width(html), html);
    }

    #[test]
    fn a_width_inside_a_media_query_is_made_flexible() {
        assert_eq!(
            fit_width("<style>@media (min-width:600px){.a{width:600px}}</style>"),
            "<style>@media (min-width:600px){.a{width:100%}}</style>"
        );
    }

    #[test]
    fn page_style_floors_the_base_and_font_tags() {
        let small = page_style(Options {
            min_font_px: Some(12),
            quote_levels: None,
        });
        let large = page_style(Options {
            min_font_px: Some(16),
            quote_levels: None,
        });

        assert!(small.contains(r#"font[size="1"]"#) && !small.contains(r#"font[size="2"]"#));
        assert!(!small.contains("html{"));
        assert!(large.contains("html{font-size:16px}") && large.contains(r#"font[size="2"]"#));
    }

    #[test]
    fn cid_references_come_from_image_attributes_only() {
        let html = concat!(
            r#"<p>See cid:not-a-tag</p><img alt="x" src="cid:Logo%40Example.com">"#,
            r#"<table background="CID:bg&amp;1"><tr><td><img src="https://x/y.png">"#,
            r#"<a href="cid:link">a</a></td></tr></table>"#,
        );

        assert_eq!(cid_references(html), ["logo@example.com", "bg&1"]);
    }

    #[test]
    fn remote_images_are_found_in_attributes_and_css() {
        let remote = [
            r#"<p>Hi</p><img alt="x" src="https://news.example/logo.png">"#,
            r#"<table background="HTTP://news.example/bg.gif"><tr><td>x</td></tr></table>"#,
            r#"<img src="//news.example/pixel.gif">"#,
            r#"<td style="background-image: url( &quot;https://news.example/a.png&quot;)">"#,
            "<style>.hero { background: URL('http://news.example/b.png') }</style><p>x</p>",
        ];
        let local = [
            r#"<p>See https://news.example/logo.png</p><a href="https://news.example">a</a>"#,
            r#"<img src="cid:logo@x"><img src="data:image/png;base64,AAAA">"#,
            r#"<div style="background: url(cid:bg@x)">x</div>"#,
            "<p>No images at all</p>",
        ];

        for html in remote {
            assert!(has_remote_images(html), "{html}");
        }
        for html in local {
            assert!(!has_remote_images(html), "{html}");
        }
    }

    #[test]
    fn known_cid_images_are_embedded_and_unknown_ones_left() {
        let html =
            r#"<img src="cid:a@x" width="10"><img src="cid:b@x"><img src="https://x/c.png">"#;

        let embedded = embed_images(html, |id| {
            (id == "a@x").then(|| "data:image/png;base64,AA==".to_owned())
        });

        assert_eq!(
            embedded,
            r#"<img src="data:image/png;base64,AA==" width="10"><img src="cid:b@x"><img src="https://x/c.png">"#
        );
        assert!(matches!(
            embed_images("<p>no images</p>", |_| None),
            Cow::Borrowed(_)
        ));
    }
}
