//! Works around how the `imap` crate starts IDLE.
//!
//! The crate takes the first line after its IDLE command for the server's go-ahead
//! (`+ idling`). A server may report changes first, and Hushmail does when mail changed a
//! moment ago:
//!
//! ```text
//! a5 IDLE
//! * 1 FETCH (FLAGS (\Seen))
//! + idling
//! ```
//!
//! The crate then waits for the end of the command, which only comes once it is told to
//! stop: nothing is noticed until the read times out, and the connection is given up.
//! [`IdleOrder`] hands the crate the go-ahead first and the changes right after it, where
//! it expects them.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::Duration;

use imap::extensions::idle::SetReadTimeout;

/// The tag of an IDLE command as the `imap` crate writes it (`a5 IDLE`), or `None` for any
/// other command.
fn idle_tag(written: &[u8]) -> Option<&[u8]> {
    let tag = written.strip_suffix(b" IDLE\r\n")?;
    let number = tag.strip_prefix(b"a")?;
    (!number.is_empty() && number.iter().all(u8::is_ascii_digit)).then_some(tag)
}

/// Whether `line` answers the IDLE command tagged `tag`: the go-ahead, or a refusal.
fn answers(line: &[u8], tag: &[u8]) -> bool {
    line.starts_with(b"+")
        || line
            .strip_prefix(tag)
            .is_some_and(|rest| rest.starts_with(b" "))
}

/// Copies the first line of `data` (or its start, if it ends later) as far as it fits.
fn copy_line(data: &[u8], buffer: &mut [u8]) -> io::Result<usize> {
    let mut line = data
        .split_inclusive(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    // Reading from a slice copies as much as fits.
    line.read(buffer)
}

/// A connection to an IMAP server that moves the answer to an IDLE command ahead of the
/// changes the server reported before it. Everything else keeps its order.
///
/// It hands on one line per read. The crate has a buffer of its own, and a change that got
/// in there before the IDLE command was sent could no longer be moved.
pub struct IdleOrder<S>
where
    S: Read,
{
    stream: BufReader<S>,
    /// The tag of an IDLE command the server has not answered yet.
    waiting: Option<Vec<u8>>,
    /// The line being read while waiting for that answer; a timeout may leave it unfinished.
    line: Vec<u8>,
    /// Lines to hand on before anything else is read.
    held: Vec<u8>,
}

impl<S> IdleOrder<S>
where
    S: Read,
{
    /// Wraps a connection.
    pub fn new(stream: S) -> Self {
        Self {
            stream: BufReader::new(stream),
            waiting: None,
            line: Vec::new(),
            held: Vec::new(),
        }
    }

    /// Reads until the server has answered the IDLE command, then puts that answer first.
    /// What was read before an error is kept for the next call.
    fn hold_until_answered(&mut self) -> io::Result<()> {
        while let Some(tag) = &self.waiting {
            let count = self.stream.read_until(b'\n', &mut self.line)?;
            if answers(&self.line, tag) {
                // `append` empties `held` onto the answer; the swap makes that the new `held`.
                self.line.append(&mut self.held);
                std::mem::swap(&mut self.line, &mut self.held);
                self.waiting = None;
            } else {
                self.held.append(&mut self.line);
                if count == 0 {
                    // The connection closed: hand on what came, as it came.
                    self.waiting = None;
                }
            }
        }
        Ok(())
    }
}

impl<S> Read for IdleOrder<S>
where
    S: Read,
{
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.hold_until_answered()?;
        if self.held.is_empty() {
            let count = copy_line(self.stream.fill_buf()?, buffer)?;
            self.stream.consume(count);
            Ok(count)
        } else {
            let count = copy_line(&self.held, buffer)?;
            self.held.drain(..count);
            Ok(count)
        }
    }
}

impl<S> Write for IdleOrder<S>
where
    S: Read + Write,
{
    /// Watches for IDLE. The crate buffers a command and writes it whole, so a command is
    /// never split over two calls.
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let count = self.stream.get_mut().write(data)?;
        if let Some(tag) = data.get(..count).and_then(idle_tag) {
            self.waiting = Some(tag.to_vec());
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.get_mut().flush()
    }
}

impl<S> SetReadTimeout for IdleOrder<S>
where
    S: Read + SetReadTimeout,
{
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> imap::Result<()> {
        self.stream.get_mut().set_read_timeout(timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// A server whose answers arrive in the given pieces; `None` is a read that times out.
    struct Pieces(VecDeque<Option<&'static str>>);

    impl Read for Pieces {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            match self.0.pop_front() {
                Some(Some(piece)) => piece.as_bytes().read(buffer),
                Some(None) => Err(io::ErrorKind::WouldBlock.into()),
                None => Ok(0),
            }
        }
    }

    impl Write for Pieces {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn after<const N: usize>(
        command: &str,
        pieces: [Option<&'static str>; N],
    ) -> IdleOrder<Pieces> {
        let mut stream = IdleOrder::new(Pieces(pieces.into()));
        stream.write_all(command.as_bytes()).expect("written");
        stream
    }

    fn read_all(stream: &mut IdleOrder<Pieces>) -> String {
        let mut text = String::new();
        stream.read_to_string(&mut text).expect("read");
        text
    }

    #[test]
    fn the_go_ahead_comes_before_earlier_changes() {
        let mut stream = after(
            "a5 IDLE\r\n",
            [
                Some("* 1 FETCH (FLAGS (\\Seen))\r\n* 3 EXI"),
                Some("STS\r\n+ idl"),
                Some("ing\r\n* 4 EXISTS\r\n"),
                Some("* 5 EXISTS\r\n"),
            ],
        );

        assert_eq!(
            read_all(&mut stream),
            concat!(
                "+ idling\r\n",
                "* 1 FETCH (FLAGS (\\Seen))\r\n",
                "* 3 EXISTS\r\n",
                "* 4 EXISTS\r\n",
                "* 5 EXISTS\r\n",
            )
        );
    }

    #[test]
    fn a_change_that_came_before_the_command_is_moved_too() {
        let mut stream = after(
            "a4 NOOP\r\n",
            [Some("a4 OK done\r\n* 3 EXISTS\r\n"), Some("+ idling\r\n")],
        );
        let mut buffer = [0; 64];
        let count = stream.read(&mut buffer).expect("read");
        assert_eq!(buffer.get(..count), Some(&b"a4 OK done\r\n"[..]));

        stream.write_all(b"a5 IDLE\r\n").expect("written");

        assert_eq!(read_all(&mut stream), "+ idling\r\n* 3 EXISTS\r\n");
    }

    #[test]
    fn a_refused_idle_is_handed_on() {
        let mut stream = after("a5 IDLE\r\n", [Some("* 3 EXISTS\r\na5 NO not now\r\n")]);

        assert_eq!(read_all(&mut stream), "a5 NO not now\r\n* 3 EXISTS\r\n");
    }

    #[test]
    fn a_timeout_or_a_closed_connection_loses_nothing() {
        let mut stream = after("a5 IDLE\r\n", [Some("* 3 EXI"), None, Some("STS\r\n")]);

        let error = stream.read(&mut [0; 64]).expect_err("times out");

        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(read_all(&mut stream), "* 3 EXISTS\r\n");
    }

    #[test]
    fn other_commands_pass_through_in_order() {
        for command in [
            "a5 NOOP\r\n",
            "DONE\r\n",
            "Subject: a5 IDLE\r\n",
            "a IDLE\r\n",
        ] {
            let mut stream = after(command, [Some("* 3 EXISTS\r\n+ ready\r\n")]);

            assert_eq!(
                read_all(&mut stream),
                "* 3 EXISTS\r\n+ ready\r\n",
                "{command}"
            );
        }
    }
}
