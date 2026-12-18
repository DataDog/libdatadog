// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

//! Minimal HTTP/1.1 request reading for the mock agent endpoints used by integration tests.

use anyhow::{Context, Result};
use std::io::{self, Read};
use std::time::Duration;

/// Read timeout applied by `read_http_request_body_from_unix_stream`, so a client that stops
/// sending fails the test instead of hanging it.
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Upper bound on the request head, so a peer that never sends `\r\n\r\n` fails clearly.
const MAX_HEAD_LEN: usize = 64 * 1024;

const HEAD_TERMINATOR: &[u8] = b"\r\n\r\n";

/// Reads one HTTP/1.1 request from `stream` and returns its body (lossily decoded as UTF-8).
///
/// Reads until the end of the head (`\r\n\r\n`), then reads exactly `Content-Length` body
/// bytes (the header name is matched case-insensitively). We can't read to EOF: the client keeps
/// the connection open until it gets our response.
///
/// A request with `Transfer-Encoding` (e.g. chunked) is rejected: chunk framing is not decoded.
/// If the request has no `Content-Length`, this returns whatever body bytes arrived together
/// with the head.
///
/// Fails if the stream reports an error (including a read timeout, see
/// `read_http_request_body_from_unix_stream`), closes before the head or the announced body is
/// complete, or sends an oversized head or invalid `Content-Length`.
pub fn read_http_request_body(stream: &mut impl Read) -> Result<String> {
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];

    let head_end = loop {
        let search_from = buf.len().saturating_sub(HEAD_TERMINATOR.len() - 1);
        let n = read_some(stream, &mut chunk, "request head")?;
        anyhow::ensure!(
            n > 0,
            "connection closed before the end of the request head ({} bytes read)",
            buf.len()
        );
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find(&buf[search_from..], HEAD_TERMINATOR) {
            break search_from + pos;
        }
        anyhow::ensure!(
            buf.len() <= MAX_HEAD_LEN,
            "request head exceeds {MAX_HEAD_LEN} bytes without a terminating blank line"
        );
    };

    let head = String::from_utf8_lossy(&buf[..head_end]);
    anyhow::ensure!(
        header(&head, "transfer-encoding").is_none(),
        "Transfer-Encoding is not supported by this mock reader; request head: {head:?}"
    );
    let content_length = content_length(&head)?;
    let mut body = buf.split_off(head_end + HEAD_TERMINATOR.len());

    let Some(content_length) = content_length else {
        return Ok(String::from_utf8_lossy(&body).into_owned());
    };

    // A pipelined second request is never expected here; ignore anything past the body.
    body.truncate(content_length);
    while body.len() < content_length {
        let want = (content_length - body.len()).min(chunk.len());
        let n = read_some(stream, &mut chunk[..want], "request body")?;
        anyhow::ensure!(
            n > 0,
            "connection closed after {} of {content_length} body bytes",
            body.len()
        );
        body.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Like [`read_http_request_body`], for a stream accepted from a mock agent socket.
///
/// Makes the stream blocking (on macOS/BSD an accepted stream inherits the listener's
/// non-blocking flag) and sets a [`READ_TIMEOUT`], so a stalled client fails instead of hanging.
#[cfg(unix)]
pub fn read_http_request_body_from_unix_stream(
    stream: &mut std::os::unix::net::UnixStream,
) -> Result<String> {
    stream
        .set_nonblocking(false)
        .context("making accepted stream blocking")?;
    match stream.set_read_timeout(Some(READ_TIMEOUT)) {
        Ok(()) => {}
        // macOS rejects SO_RCVTIMEO with EINVAL once the peer has closed its end. Reads can't
        // block on such a stream (they drain what's buffered, then see EOF), so carry on.
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
        Err(e) => return Err(e).context("setting read timeout on accepted stream"),
    }
    read_http_request_body(stream)
}

fn read_some(stream: &mut impl Read, buf: &mut [u8], what: &str) -> Result<usize> {
    loop {
        match stream.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // A read timeout surfaces as WouldBlock on Unix and TimedOut on Windows.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(e).with_context(|| format!("timed out reading the {what}"));
            }
            Err(e) => return Err(e).with_context(|| format!("reading the {what}")),
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn content_length(head: &str) -> Result<Option<usize>> {
    header(head, "content-length")
        .map(|value| {
            value
                .parse()
                .with_context(|| format!("invalid Content-Length header value {value:?}"))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io;

    /// Returns one queued chunk per `read` call (or the part of it that fits), then fails with
    /// `WouldBlock`, standing in for a blocking socket that has no more data: any read past the
    /// end of the request would hang on a real stream.
    struct ChunkedReader {
        chunks: VecDeque<Vec<u8>>,
        at_end: io::ErrorKind,
    }

    impl ChunkedReader {
        fn new(chunks: Vec<Vec<u8>>) -> Self {
            Self {
                chunks: chunks.into(),
                at_end: io::ErrorKind::WouldBlock,
            }
        }

        /// Like [`ChunkedReader::new`], but reports EOF (`Ok(0)`) once the chunks run out.
        fn closing(chunks: Vec<Vec<u8>>) -> Self {
            Self {
                chunks: chunks.into(),
                at_end: io::ErrorKind::UnexpectedEof,
            }
        }
    }

    impl Read for ChunkedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(mut chunk) = self.chunks.pop_front() else {
                return match self.at_end {
                    io::ErrorKind::UnexpectedEof => Ok(0),
                    kind => Err(io::Error::new(kind, "no more data")),
                };
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            if n < chunk.len() {
                self.chunks.push_front(chunk.split_off(n));
            }
            Ok(n)
        }
    }

    fn head(content_length: usize) -> Vec<u8> {
        format!(
            "POST /telemetry/proxy/api/v2/apmtelemetry HTTP/1.1\r\n\
             host: localhost\r\n\
             content-type: application/json\r\n\
             Content-Length: {content_length}\r\n\r\n"
        )
        .into_bytes()
    }

    fn body_of_len(len: usize) -> Vec<u8> {
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
        (0..len).map(|i| ALPHABET[i % ALPHABET.len()]).collect()
    }

    #[cfg_attr(miri, ignore = "pure parsing; no unsafe")]
    #[test]
    fn read_http_request_body_reads_body_sent_after_head() {
        let body = br#"{"request_type":"logs"}"#.to_vec();
        let mut reader = ChunkedReader::new(vec![head(body.len()), body.clone()]);

        let got = read_http_request_body(&mut reader).unwrap();
        assert_eq!(got.as_bytes(), body.as_slice());
    }

    #[cfg_attr(miri, ignore = "pure parsing; no unsafe")]
    #[test]
    fn read_http_request_body_reads_body_larger_than_64k() {
        let body = body_of_len(100 * 1024);
        let mut request = head(body.len());
        request.extend_from_slice(&body);
        let chunks = request.chunks(8192).map(<[u8]>::to_vec).collect();
        let mut reader = ChunkedReader::new(chunks);

        let got = read_http_request_body(&mut reader).unwrap();
        assert_eq!(got.as_bytes(), body.as_slice());
    }

    #[cfg_attr(miri, ignore = "pure parsing; no unsafe")]
    #[test]
    fn read_http_request_body_handles_head_split_across_reads() {
        let body = br#"{"is_crash":true}"#.to_vec();
        let request_head = head(body.len());
        let (first, rest) = request_head.split_at(20);
        let mut rest = rest.to_vec();
        rest.extend_from_slice(&body);
        let mut reader = ChunkedReader::new(vec![first.to_vec(), rest]);

        let got = read_http_request_body(&mut reader).unwrap();
        assert_eq!(got.as_bytes(), body.as_slice());
    }

    #[cfg_attr(miri, ignore = "pure parsing; no unsafe")]
    #[test]
    fn read_http_request_body_stops_at_content_length_on_block_boundary() {
        // Head + body is exactly 2 * 8192 bytes: the request must be complete without a read
        // past its end, which would block forever on a real socket.
        let head_len = head(10_000).len();
        let body = body_of_len(2 * 8192 - head_len);
        let mut request = head(body.len());
        assert_eq!(request.len(), head_len);
        request.extend_from_slice(&body);
        assert_eq!(request.len(), 2 * 8192);
        let chunks = request.chunks(8192).map(<[u8]>::to_vec).collect();
        let mut reader = ChunkedReader::new(chunks);

        let got = read_http_request_body(&mut reader).unwrap();
        assert_eq!(got.as_bytes(), body.as_slice());
    }

    #[cfg_attr(miri, ignore = "pure parsing; no unsafe")]
    #[test]
    fn read_http_request_body_matches_content_length_case_insensitively() {
        let body = b"hello world".to_vec();
        let request_head = format!(
            "POST /api/v2/errorsintake HTTP/1.1\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        let mut reader = ChunkedReader::new(vec![request_head.into_bytes(), body.clone()]);

        let got = read_http_request_body(&mut reader).unwrap();
        assert_eq!(got.as_bytes(), body.as_slice());
    }

    #[cfg_attr(miri, ignore = "pure parsing; no unsafe")]
    #[test]
    fn read_http_request_body_rejects_transfer_encoding() {
        let request =
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let mut reader = ChunkedReader::new(vec![request.to_vec()]);

        let err = read_http_request_body(&mut reader).unwrap_err();
        assert!(err.to_string().contains("Transfer-Encoding"), "{err:#}");
    }

    #[cfg_attr(miri, ignore = "pure parsing; no unsafe")]
    #[test]
    fn read_http_request_body_without_content_length_returns_available_bytes() {
        let mut request = b"POST / HTTP/1.1\r\nhost: localhost\r\n\r\n".to_vec();
        request.extend_from_slice(b"partial");
        let mut reader = ChunkedReader::new(vec![request]);

        let got = read_http_request_body(&mut reader).unwrap();
        assert_eq!(got, "partial");
    }

    #[cfg_attr(miri, ignore = "pure parsing; no unsafe")]
    #[test]
    fn read_http_request_body_errs_when_connection_closes_mid_body() {
        let mut request = head(100);
        request.extend_from_slice(&body_of_len(40));
        let mut reader = ChunkedReader::closing(vec![request]);

        assert!(read_http_request_body(&mut reader).is_err());
    }

    #[cfg_attr(miri, ignore = "pure parsing; no unsafe")]
    #[test]
    fn read_http_request_body_errs_on_read_timeout() {
        let mut reader = ChunkedReader::new(vec![head(100)]);
        reader.at_end = io::ErrorKind::TimedOut;

        let err = read_http_request_body(&mut reader).unwrap_err();
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
    }
}
