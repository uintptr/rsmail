//! The child process that reads attachments for search: rsmail run as
//! `rsmail extract-text <format>`, with the file on standard input.

use std::io::Write;
use std::process::{Command, Output, Stdio};

/// Runs the child as the server does: no environment, the file piped in.
fn read(format: &str, file: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rsmail"))
        .args(["extract-text", format])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("started");
    // Dropping the pipe after writing ends the child's input.
    child
        .stdin
        .take()
        .expect("input pipe")
        .write_all(file)
        .expect("written");
    child.wait_with_output().expect("finished")
}

#[test]
fn a_pdfs_text_comes_out() {
    let output = read("pdf", include_bytes!("fixtures/survey.pdf"));

    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("Invoice for the elevation survey"),
        "{text:?}"
    );
}

#[test]
fn a_broken_file_or_an_unknown_format_fails() {
    let broken = read("pdf", b"%PDF-1.4 cut short");
    let unknown = read("exe", b"");

    assert!(!broken.status.success());
    assert!(broken.stdout.is_empty());
    assert!(!unknown.status.success());
}
