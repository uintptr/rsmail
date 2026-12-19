//! Unsubscribing from mailing lists. A list's messages say how in their List-Unsubscribe
//! header (RFC 2369): a web address, a mail address, or both. rsmail unsubscribes for the
//! user when it can, with a one-click request to the sender's web server (RFC 8058) or a
//! mail sent from the account. Otherwise the user opens the sender's page.
//!
//! The one-click request goes to an address taken from a message, which anyone can write.
//! So it is sent only over HTTPS, only to public internet addresses, and without following
//! redirects: a message cannot make rsmail reach a server on the network it runs in.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use lettre::Address;
use thiserror::Error;
use ureq::config::Config;
use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use crate::display;

/// How long a one-click request may take in all, from the name lookup to the answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// The form a one-click request posts (RFC 8058).
const ONE_CLICK_BODY: &str = "List-Unsubscribe=One-Click";
/// The subject of an unsubscribe mail whose address gives none.
const DEFAULT_SUBJECT: &str = "Unsubscribe";
/// The most characters of a subject or text taken from a `mailto:` address.
const MAX_FIELD_CHARS: usize = 1000;

/// Reads one field of a raw header block, unfolded: its continuation lines joined to the
/// first, without the line breaks.
///
/// # Returns
///
/// The first such field's value, trimmed; `None` if the block has none.
fn header_field(header: &[u8], name: &str) -> Option<String> {
    let text = String::from_utf8_lossy(header);
    let mut value: Option<String> = None;
    // `lines` splits at `\n` and drops a `\r` before it.
    for line in text.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some(value) = &mut value {
                value.push_str(line);
            }
            continue;
        }
        // The field ended, or the header did.
        if value.is_some() || line.is_empty() {
            break;
        }
        if let Some((field, rest)) = line.split_once(':')
            && field.trim_end().eq_ignore_ascii_case(name)
        {
            value = Some(rest.to_owned());
        }
    }
    value.map(|value| value.trim().to_owned())
}

/// What a message's header says about unsubscribing, as stored with the message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListHeader {
    /// The List-Unsubscribe value, unfolded; empty when the message has none.
    pub value: String,
    /// Whether List-Unsubscribe-Post offers one-click requests (RFC 8058).
    pub one_click: bool,
}

/// Reads a message's List-Unsubscribe and List-Unsubscribe-Post fields.
///
/// # Arguments
///
/// * `header` - The message's whole header block, as the server sent it
///
/// # Returns
///
/// What they say; an empty value when the message has no List-Unsubscribe field.
pub fn list_header(header: &[u8]) -> ListHeader {
    let value = header_field(header, "List-Unsubscribe").unwrap_or_default();
    let one_click = header_field(header, "List-Unsubscribe-Post")
        .is_some_and(|post| post.eq_ignore_ascii_case(ONE_CLICK_BODY));
    ListHeader { value, one_click }
}

/// A mail to send to unsubscribe, as a `mailto:` address describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubscribeMail {
    /// Where it goes.
    pub to: String,
    /// Its subject.
    pub subject: String,
    /// Its text; often empty.
    pub body: String,
}

/// The best way a message offers to unsubscribe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Method {
    /// rsmail posts a one-click request to this HTTPS address (RFC 8058).
    OneClick(String),
    /// rsmail sends this mail from the account.
    Mail(UnsubscribeMail),
    /// The user opens this web page and unsubscribes there.
    Link(String),
}

/// Whether `address` starts with `scheme` (which ends with `:`), in any case.
fn has_scheme(address: &str, scheme: &str) -> bool {
    address
        .get(..scheme.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
}

/// The addresses in a List-Unsubscribe value. Each is in angle brackets; whitespace inside
/// the brackets is not part of it (RFC 2369).
fn addresses(value: &str) -> impl Iterator<Item = String> + '_ {
    value.split('<').skip(1).filter_map(|rest| {
        let (address, _) = rest.split_once('>')?;
        Some(address.chars().filter(|c| !c.is_whitespace()).collect())
    })
}

/// `address` if it is a web address with a host: `https`, or with `secure` false also
/// `http`. Anything else (`javascript:`, `ftp:`, a broken address) gives `None`.
fn web_address(address: &str, secure: bool) -> Option<String> {
    let fits = has_scheme(address, "https:") || (!secure && has_scheme(address, "http:"));
    let uri: Uri = address.parse().ok().filter(|_| fits)?;
    uri.host()
        .is_some_and(|host| !host.is_empty())
        .then(|| address.to_owned())
}

/// A subject or text from a `mailto:` address: `%xx` escapes decoded, control characters
/// dropped (but line breaks kept in a text), and no longer than [`MAX_FIELD_CHARS`].
fn mail_field(encoded: &str, text: bool) -> String {
    display::percent_decode(encoded)
        .chars()
        .filter(|c| !c.is_control() || (text && *c == '\n'))
        .take(MAX_FIELD_CHARS)
        .collect()
}

/// The mail a `mailto:` address asks for (RFC 6068): to its first recipient, with its
/// subject and text if it gives them.
fn mail_request(address: &str) -> Option<UnsubscribeMail> {
    const SCHEME: &str = "mailto:";
    if !has_scheme(address, SCHEME) {
        return None;
    }
    let rest = &address[SCHEME.len()..];
    let (recipients, query) = rest.split_once('?').unwrap_or((rest, ""));
    let to = display::percent_decode(recipients.split(',').next().unwrap_or_default())
        .trim()
        .to_owned();
    to.parse::<Address>().ok()?;
    let mut subject = String::new();
    let mut body = String::new();
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key.eq_ignore_ascii_case("subject") {
            subject = mail_field(value, false);
        } else if key.eq_ignore_ascii_case("body") {
            body = mail_field(value, true);
        }
    }
    if subject.trim().is_empty() {
        DEFAULT_SUBJECT.clone_into(&mut subject);
    }
    Some(UnsubscribeMail { to, subject, body })
}

/// The best way a message offers to unsubscribe: a one-click request when it offers one,
/// then a mail, then a web page.
///
/// # Arguments
///
/// * `list_unsubscribe` - Its List-Unsubscribe value
/// * `one_click` - Whether its List-Unsubscribe-Post offers one-click requests
///
/// # Returns
///
/// `None` when it offers no way, or only addresses that cannot be used.
pub fn method(list_unsubscribe: &str, one_click: bool) -> Option<Method> {
    let addresses: Vec<String> = addresses(list_unsubscribe).collect();
    if one_click
        && let Some(url) = addresses
            .iter()
            .find_map(|address| web_address(address, true))
    {
        return Some(Method::OneClick(url));
    }
    if let Some(mail) = addresses.iter().find_map(|address| mail_request(address)) {
        return Some(Method::Mail(mail));
    }
    addresses
        .iter()
        .find_map(|address| web_address(address, false))
        .map(Method::Link)
}

/// Whether an IPv4 address is on the public internet: not private, local, shared (carrier
/// NAT), set aside for documentation or benchmarks, multicast, or reserved.
fn public_v4(ip: Ipv4Addr) -> bool {
    let [first, second, third, _] = ip.octets();
    let special = ip.is_unspecified()
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || first == 0
        // Shared address space (RFC 6598).
        || (first == 100 && (64..128).contains(&second))
        // IETF protocol assignments (RFC 6890).
        || (first == 192 && second == 0 && third == 0)
        // Benchmarking (RFC 2544).
        || (first == 198 && (second == 18 || second == 19))
        // Reserved (240.0.0.0/4).
        || first >= 240;
    !special
}

/// The IPv4 address inside an IPv6 address that carries one: mapped (`::ffff:a.b.c.d`),
/// 6to4 (`2002::/16`) or NAT64 (`64:ff9b::/96`).
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return Some(v4);
    }
    let segments = ip.segments();
    let v4 = |high: u16, low: u16| Ipv4Addr::from((u32::from(high) << 16) | u32::from(low));
    if segments[0] == 0x2002 {
        return Some(v4(segments[1], segments[2]));
    }
    if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return Some(v4(segments[6], segments[7]));
    }
    None
}

/// Whether an IPv6 address is on the public internet. One that carries an IPv4 address
/// is judged by that address.
fn public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = embedded_v4(ip) {
        return public_v4(v4);
    }
    let segments = ip.segments();
    let special = ip.is_multicast()
        // `::`, `::1` and the old IPv4-compatible form `::a.b.c.d`.
        || segments[..6] == [0; 6]
        // Unique local (fc00::/7).
        || segments[0] & 0xfe00 == 0xfc00
        // Link-local (fe80::/10) and the old site-local (fec0::/10).
        || segments[0] & 0xffc0 == 0xfe80
        || segments[0] & 0xffc0 == 0xfec0
        // Documentation (2001:db8::/32) and Teredo (2001::/32).
        || (segments[0] == 0x2001 && (segments[1] == 0x0db8 || segments[1] == 0));
    !special
}

/// Whether `ip` is on the public internet.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

/// The name lookup found no public internet address for the host.
#[derive(Debug)]
struct NotPublic;

impl fmt::Display for NotPublic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the host has no public internet address")
    }
}

impl std::error::Error for NotPublic {}

/// Looks up host names as usual, then keeps only the public internet addresses, so no
/// connection is made to any other.
#[derive(Debug, Default)]
struct PublicOnly(DefaultResolver);

impl Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let found = self.0.resolve(uri, config, timeout)?;
        let mut public = self.empty();
        for address in found.iter().filter(|address| is_public(address.ip())) {
            public.push(*address);
        }
        if public.is_empty() {
            return Err(ureq::Error::Other(Box::new(NotPublic)));
        }
        Ok(public)
    }
}

/// The HTTP client for one-click requests: HTTPS only, to public internet addresses only,
/// through no proxy, and without following redirects. Error statuses are answers, not
/// errors, so [`post_one_click`] can report them.
pub fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build();
    ureq::Agent::with_parts(config, DefaultConnector::default(), PublicOnly::default())
}

/// Why a one-click request failed.
#[derive(Debug, Error)]
pub enum UnsubscribeError {
    /// The sender's host has no public internet address, so it was not asked.
    #[error("{0} is not on the public internet")]
    NotPublic(String),
    /// The sender's server answered with an error status.
    #[error("{host} answered with HTTP status {status}")]
    Refused {
        /// The server's host name.
        host: String,
        /// The status it answered with.
        status: u16,
    },
    /// The request could not be made, or got no answer.
    #[error("{host} could not be reached ({reason})")]
    Unreachable {
        /// The server's host name.
        host: String,
        /// What went wrong.
        reason: ureq::Error,
    },
}

/// Posts a one-click unsubscribe request (RFC 8058): the form `List-Unsubscribe=One-Click`,
/// without cookies or credentials. A redirect is not followed, but counts as an answer:
/// senders often point to a page that confirms it.
///
/// # Arguments
///
/// * `agent` - The client, from [`agent`]
/// * `url` - The HTTPS address of a [`Method::OneClick`]
///
/// # Errors
///
/// Returns [`UnsubscribeError::NotPublic`] when the host has no public internet address,
/// [`UnsubscribeError::Refused`] when the server answers with an error status, and
/// [`UnsubscribeError::Unreachable`] when there is no answer.
pub fn post_one_click(agent: &ureq::Agent, url: &str) -> Result<(), UnsubscribeError> {
    let host = url
        .parse::<Uri>()
        .ok()
        .and_then(|uri| uri.host().map(str::to_owned))
        .unwrap_or_else(|| url.to_owned());
    let response = agent
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(ONE_CLICK_BODY)
        .map_err(|error| match error {
            ureq::Error::Other(inner) if inner.is::<NotPublic>() => {
                UnsubscribeError::NotPublic(host.clone())
            }
            reason => UnsubscribeError::Unreachable {
                host: host.clone(),
                reason,
            },
        })?;
    let status = response.status().as_u16();
    if status >= 400 {
        return Err(UnsubscribeError::Refused { host, status });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    const NEWSLETTER: &[u8] = b"From: Trail Notes <news@trailnotes.example>\r\n\
        list-unsubscribe: <https://trailnotes.example/u/abc123>,\r\n\
        \t<mailto:unsubscribe@trailnotes.example?subject=abc123>\r\n\
        List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
        Subject: Five winter hikes\r\n\r\n";

    fn mail(to: &str, subject: &str, body: &str) -> Method {
        Method::Mail(UnsubscribeMail {
            to: to.to_owned(),
            subject: subject.to_owned(),
            body: body.to_owned(),
        })
    }

    #[test]
    fn a_folded_field_is_read_whole_in_any_case() {
        let found = list_header(NEWSLETTER);

        assert_eq!(
            found.value,
            "<https://trailnotes.example/u/abc123>,\t\
             <mailto:unsubscribe@trailnotes.example?subject=abc123>"
        );
        assert!(found.one_click);
    }

    #[test]
    fn a_message_without_the_fields_has_none() {
        let found =
            list_header(b"From: ann@example.com\r\nSubject: Hi\r\n\r\nList-Unsubscribe: <x>");

        assert_eq!(found, ListHeader::default());
    }

    #[test]
    fn only_the_exact_post_value_offers_one_click() {
        let header = b"List-Unsubscribe: <https://a.example/u>\nList-Unsubscribe-Post: yes\n\n";

        assert!(!list_header(header).one_click);
    }

    #[test]
    fn one_click_comes_first_then_mail_then_a_page() {
        let both = "<https://a.example/u?id=1>, <mailto:leave@a.example>";

        assert_eq!(
            method(both, true),
            Some(Method::OneClick("https://a.example/u?id=1".to_owned()))
        );
        assert_eq!(
            method(both, false),
            Some(mail("leave@a.example", "Unsubscribe", ""))
        );
        assert_eq!(
            method("<https://a.example/u>", false),
            Some(Method::Link("https://a.example/u".to_owned()))
        );
    }

    #[test]
    fn one_click_needs_https() {
        assert_eq!(
            method("<http://a.example/u>", true),
            Some(Method::Link("http://a.example/u".to_owned()))
        );
    }

    #[test]
    fn whitespace_inside_the_brackets_is_dropped() {
        assert_eq!(
            method("<https://a.example/\r\n u>", true),
            Some(Method::OneClick("https://a.example/u".to_owned()))
        );
    }

    #[test]
    fn a_mailto_address_gives_its_subject_and_text() {
        let address = "<mailto:list%2Bleave@a.example,other@a.example?Subject=Stop%20it\
                       &body=Bye%0Anow%07&cc=x@a.example>";

        assert_eq!(
            method(address, false),
            Some(mail("list+leave@a.example", "Stop it", "Bye\nnow"))
        );
    }

    #[test]
    fn addresses_that_cannot_be_used_give_no_way() {
        assert_eq!(method("", true), None);
        assert_eq!(
            method("<javascript:alert(1)>, <ftp://a.example/u>", true),
            None
        );
        assert_eq!(method("<mailto:not-an-address>", false), None);
        assert_eq!(method("https://a.example/u", true), None);
        assert_eq!(method("<https://>", true), None);
    }

    #[test]
    fn only_public_addresses_are_public() {
        let public = [
            "93.184.215.14",
            "8.8.8.8",
            "2606:4700::1111",
            "2002:5db8:d70e::1",
        ];
        let special = [
            "127.0.0.1",
            "10.0.0.2",
            "172.16.5.4",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "192.0.0.8",
            "192.0.2.1",
            "198.18.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:10.0.0.2",
            "64:ff9b::a00:2",
            "2002:7f00:1::1",
            "fd00::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "2001:db8::1",
            "2001::1",
        ];

        for ip in public {
            assert!(is_public(ip.parse().expect("an IP address")), "{ip}");
        }
        for ip in special {
            assert!(!is_public(ip.parse().expect("an IP address")), "{ip}");
        }
    }

    #[test]
    fn the_agent_does_not_reach_local_hosts() {
        let agent = agent();

        for url in [
            "https://127.0.0.1/u",
            "https://[::1]/u",
            "https://localhost/u",
        ] {
            let error = post_one_click(&agent, url).expect_err("refused");

            assert!(
                matches!(error, UnsubscribeError::NotPublic(_)),
                "{url}: {error}"
            );
        }
    }

    #[test]
    fn the_agent_does_not_send_plain_http() {
        let error = post_one_click(&agent(), "http://example.com/u").expect_err("refused");

        assert!(
            matches!(error, UnsubscribeError::Unreachable { .. }),
            "{error}"
        );
    }

    /// Answers one request with `status`.
    ///
    /// # Returns
    ///
    /// The server's URL, and a thread that ends with the request's head and body.
    fn one_shot_server(status: u16) -> (String, thread::JoinHandle<(String, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener binds");
        let url = format!(
            "http://{}/u/abc",
            listener.local_addr().expect("bound address")
        );
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("request arrives");
            let mut reader = BufReader::new(stream);
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("header line");
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().expect("length");
                }
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("body");
            let answer = format!("HTTP/1.1 {status} Scripted\r\nContent-Length: 0\r\n\r\n");
            reader
                .get_mut()
                .write_all(answer.as_bytes())
                .expect("response sent");
            (head, String::from_utf8(body).expect("UTF-8 body"))
        });
        (url, server)
    }

    /// A client like [`agent`]'s, but one that may reach the test's local server.
    fn local_agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .into()
    }

    #[test]
    fn a_one_click_request_posts_the_form() {
        let (url, server) = one_shot_server(200);

        post_one_click(&local_agent(), &url).expect("unsubscribed");

        let (head, body) = server.join().expect("server thread finishes");
        let head = head.to_ascii_lowercase();
        assert!(head.starts_with("post /u/abc http/1.1"), "{head}");
        assert!(
            head.contains("content-type: application/x-www-form-urlencoded"),
            "{head}"
        );
        assert!(!head.contains("cookie"), "{head}");
        assert_eq!(body, "List-Unsubscribe=One-Click");
    }

    #[test]
    fn a_redirect_counts_as_done_and_an_error_status_does_not() {
        let (redirected, server) = one_shot_server(303);
        post_one_click(&local_agent(), &redirected).expect("a redirect is an answer");
        server.join().expect("server thread finishes");

        let (refused, server) = one_shot_server(404);
        let error = post_one_click(&local_agent(), &refused).expect_err("refused");
        server.join().expect("server thread finishes");

        assert!(
            matches!(error, UnsubscribeError::Refused { status: 404, .. }),
            "{error}"
        );
    }
}
