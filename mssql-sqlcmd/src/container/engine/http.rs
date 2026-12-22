// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The little HTTP/1.1 the Docker Engine API needs: a request with an optional
//! body, and a response whose body is read as it arrives, whether it is
//! delimited by a length, in chunks or by the connection closing.
//!
//! Every request opens its own connection and asks for it to be closed
//! (`Connection: close`), which is how `docker` itself talks to a local
//! engine for the calls sqlcmd makes. That keeps the client free of connection
//! state, and a request that is abandoned abandons its connection with it.

use std::io;

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

use super::transport::{BoxStream, Transport};

/// The most a response's status line and headers may come to.
const MAX_HEAD: usize = 64 * 1024;

/// The longest status, header or chunk-size line.
const MAX_LINE: usize = 8 * 1024;

/// How much of a body is handed over at a time.
const PIECE: usize = 8 * 1024;

/// A request, which is written once and not kept.
pub struct Request {
    method: &'static str,
    target: String,
    body: Option<Vec<u8>>,
}

impl Request {
    pub fn get(target: impl Into<String>) -> Self {
        Self::new("GET", target, None)
    }

    pub fn post(target: impl Into<String>) -> Self {
        Self::new("POST", target, None)
    }

    /// A `POST` with a JSON body. The body can carry secrets, so it is kept out
    /// of `Debug`.
    pub fn post_json(target: impl Into<String>, body: Vec<u8>) -> Self {
        Self::new("POST", target, Some(body))
    }

    pub fn delete(target: impl Into<String>) -> Self {
        Self::new("DELETE", target, None)
    }

    fn new(method: &'static str, target: impl Into<String>, body: Option<Vec<u8>>) -> Self {
        Self {
            method,
            target: target.into(),
            body,
        }
    }

    pub fn method(&self) -> &'static str {
        self.method
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    fn encode(&self) -> Vec<u8> {
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: localhost\r\nUser-Agent: sqlcmd\r\nConnection: close\r\n",
            self.method, self.target
        );
        match &self.body {
            Some(body) => head.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            )),
            // A POST with no body still says so, as some engines insist.
            None if self.method == "POST" => head.push_str("Content-Length: 0\r\n"),
            None => {}
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        if let Some(body) = &self.body {
            bytes.extend_from_slice(body);
        }
        bytes
    }
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

/// Why a request got no usable response.
#[derive(Debug)]
pub enum HttpError {
    /// The engine could not be reached.
    Connect(io::Error),
    /// The connection failed after it was made.
    Io(io::Error),
    /// The engine did not answer in HTTP.
    Protocol(String),
}

impl From<io::Error> for HttpError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::InvalidData => Self::Protocol(error.to_string()),
            _ => Self::Io(error),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Headers(Vec<(String, String)>);

impl Headers {
    /// The value of the first header called `name`, which is case-insensitive.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub struct Response {
    pub status: u16,
    pub headers: Headers,
    pub body: Body,
}

impl Response {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Sends `request` over a new connection and reads the response's head. The
/// body is left to be read.
pub async fn send(transport: &dyn Transport, request: &Request) -> Result<Response, HttpError> {
    let mut stream = transport.connect().await.map_err(HttpError::Connect)?;
    stream.write_all(&request.encode()).await?;
    stream.flush().await?;
    let mut reader = BufReader::new(stream);

    let status_line = read_line(&mut reader).await?;
    let status = parse_status(&status_line)?;
    let mut headers = Vec::new();
    let mut head_size = status_line.len();
    loop {
        let line = read_line(&mut reader).await?;
        if line.is_empty() {
            break;
        }
        head_size += line.len();
        if head_size > MAX_HEAD {
            return Err(HttpError::Protocol("the response head is too long".into()));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| HttpError::Protocol(format!("`{line}` is not a header")))?;
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }
    let headers = Headers(headers);
    let kind = body_kind(status, &headers)?;
    Ok(Response {
        status,
        headers,
        body: Body { reader, kind },
    })
}

fn parse_status(line: &str) -> Result<u16, HttpError> {
    let mut parts = line.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(version), Some(code)) if version.starts_with("HTTP/1.") => code
            .parse()
            .map_err(|_| HttpError::Protocol(format!("`{line}` has no status code"))),
        _ => Err(HttpError::Protocol(format!(
            "`{line}` is not an HTTP status line"
        ))),
    }
}

fn body_kind(status: u16, headers: &Headers) -> Result<Kind, HttpError> {
    if status < 200 || status == 204 || status == 304 {
        return Ok(Kind::Empty);
    }
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        return Ok(Kind::Chunked { remaining: 0 });
    }
    match headers.get("content-length") {
        Some(length) => length
            .parse()
            .map(|remaining| Kind::Length { remaining })
            .map_err(|_| HttpError::Protocol(format!("`{length}` is not a content length"))),
        None => Ok(Kind::UntilClose),
    }
}

/// One line without its line ending, read a byte at a time from a buffered
/// reader so that nothing past it is consumed.
async fn read_line(reader: &mut BufReader<BoxStream>) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        let byte = reader.read_u8().await?;
        if byte == b'\n' {
            break;
        }
        if line.len() >= MAX_LINE {
            return Err(invalid("a line of the response is too long"));
        }
        line.push(byte);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).map_err(|_| invalid("a line of the response is not text"))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

enum Kind {
    Empty,
    Length {
        remaining: u64,
    },
    /// `remaining` is what is left of the current chunk.
    Chunked {
        remaining: u64,
    },
    UntilClose,
}

/// A response body, read piece by piece.
pub struct Body {
    reader: BufReader<BoxStream>,
    kind: Kind,
}

/// A body read in full that was longer than allowed.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    TooLong(usize),
}

impl Body {
    /// The next piece of the body, or `None` at its end.
    pub async fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        match &mut self.kind {
            Kind::Empty => Ok(None),
            Kind::Length { remaining } => {
                if *remaining == 0 {
                    return Ok(None);
                }
                let piece = read_piece(&mut self.reader, *remaining).await?;
                *remaining -= piece.len() as u64;
                Ok(Some(piece))
            }
            Kind::Chunked { remaining } => {
                if *remaining == 0 {
                    let line = read_line(&mut self.reader).await?;
                    let size = line.split(';').next().unwrap_or_default().trim();
                    let size = u64::from_str_radix(size, 16)
                        .map_err(|_| invalid("a chunk size is not a number"))?;
                    if size == 0 {
                        // Trailers, if any, end with an empty line.
                        while !read_line(&mut self.reader).await?.is_empty() {}
                        self.kind = Kind::Empty;
                        return Ok(None);
                    }
                    *remaining = size;
                }
                let piece = read_piece(&mut self.reader, *remaining).await?;
                *remaining -= piece.len() as u64;
                if *remaining == 0 {
                    let mut line_end = [0u8; 2];
                    self.reader.read_exact(&mut line_end).await?;
                    if &line_end != b"\r\n" {
                        return Err(invalid("a chunk is not followed by a line ending"));
                    }
                }
                Ok(Some(piece))
            }
            Kind::UntilClose => {
                let mut piece = vec![0u8; PIECE];
                // A pipe the engine closed reads as a broken pipe on Windows.
                let read = match self.reader.read(&mut piece).await {
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => 0,
                    Err(error) => return Err(error),
                };
                if read == 0 {
                    self.kind = Kind::Empty;
                    return Ok(None);
                }
                piece.truncate(read);
                Ok(Some(piece))
            }
        }
    }

    /// The whole body, which may not be longer than `limit` bytes.
    pub async fn bytes(&mut self, limit: usize) -> Result<Vec<u8>, ReadError> {
        let mut all = Vec::new();
        while let Some(piece) = self.next().await.map_err(ReadError::Io)? {
            if all.len() + piece.len() > limit {
                return Err(ReadError::TooLong(limit));
            }
            all.extend_from_slice(&piece);
        }
        Ok(all)
    }
}

/// Up to `remaining` bytes, at least one.
async fn read_piece(reader: &mut BufReader<BoxStream>, remaining: u64) -> io::Result<Vec<u8>> {
    let size = usize::try_from(remaining).unwrap_or(PIECE).min(PIECE);
    let mut piece = vec![0u8; size];
    let read = reader.read(&mut piece).await?;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the connection closed before the body ended",
        ));
    }
    piece.truncate(read);
    Ok(piece)
}

#[cfg(test)]
mod tests {
    use super::super::testing::{Script, ScriptedTransport, block_on};
    use super::*;

    async fn body_of(raw: &[u8], step: usize) -> Result<(u16, Vec<u8>), String> {
        let transport = ScriptedTransport::new([Script::bytes(raw).in_steps_of(step)]);
        let mut response = send(&transport, &Request::get("/x"))
            .await
            .map_err(|error| format!("{error:?}"))?;
        let body = response
            .body
            .bytes(1 << 20)
            .await
            .map_err(|error| format!("{error:?}"))?;
        Ok((response.status, body))
    }

    #[test]
    fn a_body_with_a_length_is_read_to_that_length() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        for step in [1, 2, 7, 1000] {
            let (status, body) = block_on(body_of(raw, step)).unwrap();
            assert_eq!(
                (status, body.as_slice()),
                (200, b"hello".as_slice()),
                "{step}"
            );
        }
    }

    #[test]
    fn a_chunked_body_is_joined_across_chunk_and_read_boundaries() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                    5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nTrailer: x\r\n\r\n";
        for step in [1, 3, 5, 1000] {
            let (_, body) = block_on(body_of(raw, step)).unwrap();
            assert_eq!(body, b"hello world", "{step}");
        }
    }

    #[test]
    fn a_body_with_no_length_runs_to_the_end_of_the_connection() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\nabc";
        let (_, body) = block_on(body_of(raw, 2)).unwrap();
        assert_eq!(body, b"abc");
    }

    #[test]
    fn a_no_content_response_has_no_body() {
        let raw = b"HTTP/1.1 204 No Content\r\nContent-Length: 7\r\n\r\n";
        assert_eq!(block_on(body_of(raw, 4)).unwrap(), (204, Vec::new()));
        let raw = b"HTTP/1.1 304 Not Modified\r\n\r\n";
        assert_eq!(block_on(body_of(raw, 4)).unwrap(), (304, Vec::new()));
    }

    #[test]
    fn header_names_ignore_case() {
        let transport = ScriptedTransport::new([Script::bytes(
            b"HTTP/1.1 200 OK\r\nSERVER: Docker/29.1 (linux)\r\nContent-Length: 0\r\n\r\n",
        )]);
        let response = block_on(send(&transport, &Request::get("/_ping"))).unwrap();
        assert_eq!(response.headers.get("server"), Some("Docker/29.1 (linux)"));
        assert_eq!(response.headers.get("missing"), None);
        assert!(response.is_success());
    }

    #[test]
    fn a_connection_that_closes_inside_a_body_is_an_error() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort";
        assert!(block_on(body_of(raw, 3)).unwrap_err().contains("Eof"));
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel";
        assert!(block_on(body_of(raw, 3)).is_err());
    }

    #[test]
    fn answers_that_are_not_http_are_protocol_errors() {
        // A fault in the head is a protocol error; one in the body surfaces
        // while the body is read, as invalid data.
        for raw in [
            &b"garbage\r\n\r\n"[..],
            b"HTTP/1.1 abc\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nno colon here\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n",
        ] {
            let error = block_on(body_of(raw, 100)).unwrap_err();
            assert!(error.contains("Protocol"), "{raw:?}: {error}");
        }
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n";
        let error = block_on(body_of(raw, 100)).unwrap_err();
        assert!(error.contains("InvalidData"), "{error}");
    }

    #[test]
    fn a_body_longer_than_the_limit_is_refused() {
        let transport = ScriptedTransport::new([Script::bytes(
            b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n01234567890123456789",
        )]);
        let error = block_on(async {
            let mut response = send(&transport, &Request::get("/x")).await.unwrap();
            response.body.bytes(8).await.unwrap_err()
        });
        assert!(matches!(error, ReadError::TooLong(8)));
    }

    #[test]
    fn requests_are_written_with_their_body_and_length() {
        let transport = ScriptedTransport::new([
            Script::bytes(b"HTTP/1.1 204 No Content\r\n\r\n"),
            Script::bytes(b"HTTP/1.1 204 No Content\r\n\r\n"),
            Script::bytes(b"HTTP/1.1 204 No Content\r\n\r\n"),
        ]);
        block_on(async {
            send(&transport, &Request::get("/v1.44/containers/x/json"))
                .await
                .unwrap();
            send(&transport, &Request::post("/v1.44/containers/x/start"))
                .await
                .unwrap();
            send(
                &transport,
                &Request::post_json("/v1.44/containers/create", br#"{"a":1}"#.to_vec()),
            )
            .await
            .unwrap();
        });
        let written = transport.requests();
        assert!(written[0].starts_with("GET /v1.44/containers/x/json HTTP/1.1\r\n"));
        assert!(!written[0].contains("Content-Length"));
        assert!(written[0].contains("Connection: close\r\n"));
        assert!(written[1].contains("Content-Length: 0\r\n"));
        assert!(written[2].contains("Content-Type: application/json\r\n"));
        assert!(written[2].contains("Content-Length: 7\r\n"));
        assert!(written[2].ends_with("\r\n\r\n{\"a\":1}"));
    }

    #[test]
    fn a_failed_connection_is_a_connect_error() {
        let transport = ScriptedTransport::refusing();
        let error = block_on(send(&transport, &Request::get("/x")))
            .err()
            .unwrap();
        assert!(matches!(error, HttpError::Connect(_)));
    }

    #[test]
    fn the_request_debug_leaves_the_body_out() {
        let request = Request::post_json("/x", b"hunter2".to_vec());
        let shown = format!("{request:?}");
        assert!(shown.contains("/x") && !shown.contains("hunter2"));
    }
}
