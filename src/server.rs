//! The HTTP server: rouille's request loop, on a listening socket with Nagle's algorithm off.
//!
//! rouille's own server (tiny_http underneath) sends a response in pieces of at most 1 KiB.
//! With Nagle's algorithm on, a piece waits until the client acknowledges the one before,
//! and on a connection kept open between requests the client delays that acknowledgement
//! by up to 40 ms, hoping to send it with something else: a response over 1 KiB then
//! arrives 40 ms late. rouille can only make its own socket, so this module makes one with
//! the option set (connections accepted from it inherit it), hands it to tiny_http, and
//! does what rouille's loop does: one thread per request, the request turned into rouille's
//! type, the handler called, its response sent back.

use std::io::{self, Read};
use std::net::{SocketAddr, TcpListener};
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::thread;

use rouille::{Request, Response};
use socket2::{Domain, Protocol, Socket, Type};

use crate::web;

/// Most of a request body read before the handler runs: an upload at its limit, plus a
/// byte so the handler can tell a larger one.
const MAX_BODY_BYTES: u64 = web::MAX_UPLOAD_BYTES + 1;

/// Connections the kernel holds until the server accepts them.
const BACKLOG: i32 = 1024;

/// A listening socket whose connections send each write at once.
fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    // As std's `TcpListener::bind` does: after a restart the port can be taken again at
    // once, without waiting for the old connections to time out.
    socket.set_reuse_address(true)?;
    socket.set_tcp_nodelay(true)?;
    socket.bind(&address.into())?;
    socket.listen(BACKLOG)?;
    // `into` turns socket2's socket into std's listener, which tiny_http takes.
    Ok(socket.into())
}

/// Turns tiny_http's request into rouille's, calls `handler` and sends its response.
fn respond<F>(mut request: tiny_http::Request, handler: &F)
where
    F: Fn(&Request) -> Response,
{
    // rouille's type can only be built with the whole body. A body cut short reads as what
    // came, and the handler judges it. A request to upgrade (a WebSocket) has none: tiny_http
    // gives the rest of the connection as its body, which only ends when the client leaves.
    let upgrading = request.headers().iter().any(|header| {
        header.field.equiv("Connection")
            && header
                .value
                .as_str()
                .to_ascii_lowercase()
                .contains("upgrade")
    });
    let mut body = Vec::new();
    if !upgrading {
        let _ = request
            .as_reader()
            .take(MAX_BODY_BYTES)
            .read_to_end(&mut body);
    }
    let headers = request
        .headers()
        .iter()
        .map(|header| (header.field.to_string(), header.value.to_string()))
        .collect();
    // A TCP connection always has an address; only Unix sockets lack one.
    let Some(from) = request.remote_addr().copied() else {
        return;
    };
    let incoming = Request::fake_http_from(
        from,
        request.method().as_str(),
        request.url(),
        headers,
        body,
    );
    // A panic answers this request with a 500 instead of ending the thread silently, as in
    // rouille. `AssertUnwindSafe` promises nothing half-changed is used after a panic: the
    // request is dropped with it.
    let response = panic::catch_unwind(AssertUnwindSafe(|| handler(&incoming)))
        .unwrap_or_else(|_| Response::text("Internal server error").with_status_code(500));
    let (data, length) = response.data.into_reader_and_size();
    let mut reply = tiny_http::Response::empty(response.status_code).with_data(data, length);
    let mut upgrade_to = String::new();
    for (name, value) in response.headers {
        // tiny_http sets the length itself, and the protocol of an upgrade is an argument.
        if name.eq_ignore_ascii_case("Upgrade") {
            upgrade_to = value.into_owned();
        } else if !name.eq_ignore_ascii_case("Content-Length")
            && let Ok(header) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes())
        {
            reply.add_header(header);
        }
    }
    match response.upgrade {
        // A WebSocket: the handler takes over the connection.
        Some(mut upgrade) => upgrade.build(request.upgrade(&upgrade_to, reply)),
        // A client that left cannot be told anything.
        None => {
            let _ = request.respond(reply);
        }
    }
}

/// The listening HTTP server.
pub struct Server {
    http: tiny_http::Server,
}

impl Server {
    /// Listens on `address`; requests wait until [`Server::run`].
    ///
    /// # Errors
    ///
    /// Fails if the address cannot be listened on, for example when the port is taken.
    pub fn bind(address: SocketAddr) -> anyhow::Result<Self> {
        let listener = listen(address)?;
        let http = tiny_http::Server::from_listener(listener, None)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(Self { http })
    }

    /// Answers requests with `handler`, each on its own thread, until the socket closes.
    pub fn run<F>(self, handler: F)
    where
        F: Fn(&Request) -> Response + Send + Sync + 'static,
    {
        // `Arc` shares the one handler between the request threads.
        let handler = Arc::new(handler);
        for request in self.http.incoming_requests() {
            let handler = Arc::clone(&handler);
            thread::spawn(move || respond(request, &*handler));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;

    /// Starts a server on a free port, answering with `handler`.
    fn start<F>(handler: F) -> SocketAddr
    where
        F: Fn(&Request) -> Response + Send + Sync + 'static,
    {
        let server = Server::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bound");
        let address = server.http.server_addr().to_ip().expect("a TCP address");
        thread::spawn(move || server.run(handler));
        address
    }

    /// Reads one response off a kept connection: its status line, headers and body.
    fn read_response(reader: &mut BufReader<TcpStream>) -> (String, Vec<String>, String) {
        let mut status = String::new();
        reader.read_line(&mut status).expect("status line");
        let mut headers = Vec::new();
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("header");
            let line = line.trim_end().to_owned();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.parse().expect("a length");
            }
            headers.push(line);
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("body");
        (
            status.trim_end().to_owned(),
            headers,
            String::from_utf8(body).expect("text"),
        )
    }

    #[test]
    fn connections_send_at_once() {
        let listener = listen(SocketAddr::from(([127, 0, 0, 1], 0))).expect("listening");
        let client =
            TcpStream::connect(listener.local_addr().expect("address")).expect("connected");
        let (accepted, _) = listener.accept().expect("accepted");

        assert!(
            socket2::SockRef::from(&listener)
                .tcp_nodelay()
                .expect("read")
        );
        // What tiny_http relies on: the accepted connection has the listener's option.
        assert!(accepted.nodelay().expect("read"));
        drop(client);
    }

    #[test]
    fn requests_reach_the_handler_and_its_responses_come_back_on_one_connection() {
        let address = start(|request| {
            let mut body = String::new();
            if let Some(mut data) = request.data() {
                data.read_to_string(&mut body).expect("body");
            }
            if request.url() == "/panic" {
                panic!("handler failed");
            }
            let echo = format!(
                "{} {} {} {}",
                request.method(),
                request.raw_url(),
                request.header("X-Test").unwrap_or_default(),
                body
            );
            Response::text(echo.repeat(200)).with_additional_header("X-Reply", "yes")
        });
        let stream = TcpStream::connect(address).expect("connected");
        let mut writer = stream.try_clone().expect("cloned");
        let mut reader = BufReader::new(stream);

        writer
            .write_all(
                b"POST /echo?q=1 HTTP/1.1\r\nHost: x\r\nX-Test: hi\r\nContent-Length: 4\r\n\r\nbody",
            )
            .expect("sent");
        let (status, headers, body) = read_response(&mut reader);
        writer
            .write_all(b"GET /panic HTTP/1.1\r\nHost: x\r\n\r\n")
            .expect("sent");
        let (failed, _, _) = read_response(&mut reader);

        assert_eq!(status, "HTTP/1.1 200 OK");
        assert!(headers.contains(&"X-Reply: yes".to_owned()), "{headers:?}");
        assert_eq!(body, "POST /echo?q=1 hi body".repeat(200));
        assert_eq!(failed, "HTTP/1.1 500 Internal Server Error");
    }

    #[test]
    fn a_websocket_upgrade_is_answered_without_waiting_for_a_body() {
        let address = start(|request| {
            let (response, _websocket) =
                rouille::websocket::start::<&str>(request, None).expect("an upgrade request");
            response
        });
        let stream = TcpStream::connect(address).expect("connected");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("timeout set");
        let mut writer = stream.try_clone().expect("cloned");
        let mut reader = BufReader::new(stream);

        writer
            .write_all(
                b"GET /live HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                  Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            )
            .expect("sent");
        let mut status = String::new();
        reader.read_line(&mut status).expect("an answer within 5 s");

        assert_eq!(status.trim_end(), "HTTP/1.1 101 Switching Protocols");
    }
}
