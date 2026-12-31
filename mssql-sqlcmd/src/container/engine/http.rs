// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The HTTP/1.1 the Docker Engine API needs, on `hyper`: a request with an
//! optional body, and a response whose body is read as it arrives, whether it
//! is delimited by a length, in chunks or by the connection closing.
//!
//! Every request opens its own connection over a [`Transport`] and asks for it
//! to be closed (`Connection: close`), which is how `docker` itself talks to a
//! local engine for the calls sqlcmd makes. That keeps the client free of
//! connection state, and a request that is abandoned abandons its connection
//! with it: the connection is driven by the code that reads the response, not
//! by a task of its own, so nothing outlives it.

use std::error::Error as _;
use std::future::{Future, pending};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, USER_AGENT};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::transport::{BoxStream, Transport};

/// The most a response's status line and headers may come to.
const MAX_HEAD: usize = 64 * 1024;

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

    fn build(&self) -> Result<hyper::Request<Full<Bytes>>, HttpError> {
        let mut request = hyper::Request::builder()
            .method(self.method)
            .uri(self.target.as_str())
            .header(HOST, "localhost")
            .header(USER_AGENT, "sqlcmd")
            .header(CONNECTION, "close");
        request = match &self.body {
            Some(body) => request
                .header(CONTENT_TYPE, "application/json")
                .header(CONTENT_LENGTH, body.len()),
            // A POST with no body still says so, as some engines insist.
            None if self.method == "POST" => request.header(CONTENT_LENGTH, 0),
            None => request,
        };
        let body = Full::new(Bytes::from(self.body.clone().unwrap_or_default()));
        request
            .body(body)
            .map_err(|error| HttpError::Protocol(format!("the request is not valid: {error}")))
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

impl From<hyper::Error> for HttpError {
    fn from(error: hyper::Error) -> Self {
        // The client side of `hyper` has no predicate for a head over the limit.
        if error.is_parse() && error.to_string().contains("too large") {
            Self::Protocol("the response head is too long".to_string())
        } else if error.is_parse() || error.is_parse_status() {
            Self::Protocol(format!("the answer is not HTTP: {error}"))
        } else if error.is_incomplete_message() {
            Self::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the connection closed before the response ended",
            ))
        } else if let Some(cause) = io_cause(&error) {
            Self::from(cause)
        } else {
            Self::Protocol(error.to_string())
        }
    }
}

/// The I/O error under a `hyper` error, with the kind it had.
fn io_cause(error: &hyper::Error) -> Option<io::Error> {
    let mut cause = error.source();
    while let Some(source) = cause {
        if let Some(io_error) = source.downcast_ref::<io::Error>() {
            return Some(io::Error::new(io_error.kind(), io_error.to_string()));
        }
        cause = source.source();
    }
    None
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

/// What drives a connection until it ends.
type Connection = Pin<Box<dyn Future<Output = hyper::Result<()>>>>;

/// A stream whose closing by the other end reads as the end of the data. A pipe
/// the engine closed reads as a broken pipe on Windows, and a body that runs to
/// the end of the connection ends there.
struct EndsOnBrokenPipe(BoxStream);

impl AsyncRead for EndsOnBrokenPipe {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.0).poll_read(context, buffer) {
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe => {
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl AsyncWrite for EndsOnBrokenPipe {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(context)
    }
}

/// Sends `request` over a new connection and reads the response's head. The
/// body is left to be read.
pub async fn send(transport: &dyn Transport, request: &Request) -> Result<Response, HttpError> {
    let stream = transport.connect().await.map_err(HttpError::Connect)?;
    let (mut sender, connection) = http1::Builder::new()
        .max_buf_size(MAX_HEAD)
        .handshake(TokioIo::new(EndsOnBrokenPipe(stream)))
        .await?;
    let mut connection: Option<Connection> = Some(Box::pin(connection));
    let sent = sender.send_request(request.build()?);
    tokio::pin!(sent);
    let response = loop {
        tokio::select! {
            response = &mut sent => break response?,
            ended = driven(&mut connection) => {
                // The connection ended; the answer, or why there is none, is
                // what the request says next.
                connection = None;
                ended?;
            }
        }
    };
    let (head, incoming) = response.into_parts();
    let headers = Headers(
        head.headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
    );
    Ok(Response {
        status: head.status.as_u16(),
        headers,
        body: Body {
            incoming: Some(incoming),
            connection,
        },
    })
}

/// Drives `connection` until it ends, or never when there is none.
async fn driven(connection: &mut Option<Connection>) -> hyper::Result<()> {
    match connection {
        Some(connection) => connection.await,
        None => pending().await,
    }
}

/// A response body, read piece by piece.
pub struct Body {
    /// What is left to read, or `None` at the end.
    incoming: Option<Incoming>,
    /// The connection, which has to be driven for the body to arrive.
    connection: Option<Connection>,
}

/// A body read in full that was longer than allowed.
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    TooLong(usize),
}

/// What went wrong while a body was read, as an I/O error of the kind it had.
fn body_error(error: &hyper::Error) -> io::Error {
    if error.is_incomplete_message() {
        return io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the connection closed before the body ended",
        );
    }
    io_cause(error).unwrap_or_else(|| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
}

impl Body {
    /// The next piece of the body, or `None` at its end.
    pub async fn next(&mut self) -> io::Result<Option<Vec<u8>>> {
        loop {
            let Some(incoming) = self.incoming.as_mut() else {
                return Ok(None);
            };
            tokio::select! {
                frame = incoming.frame() => match frame {
                    None => {
                        self.incoming = None;
                        return Ok(None);
                    }
                    Some(Err(error)) => return Err(body_error(&error)),
                    // Trailers are not asked for and not used.
                    Some(Ok(frame)) => {
                        if let Ok(data) = frame.into_data() {
                            return Ok(Some(data.to_vec()));
                        }
                    }
                },
                ended = driven(&mut self.connection) => {
                    self.connection = None;
                    if let Err(error) = ended {
                        return Err(body_error(&error));
                    }
                }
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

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
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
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
        for step in [1, 2, 1000] {
            let (_, body) = block_on(body_of(raw, step)).unwrap();
            assert_eq!(body, b"abc", "{step}");
        }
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
        assert!(block_on(body_of(raw, 3)).unwrap_err().contains("Eof"));
    }

    #[test]
    fn a_connection_that_closes_before_the_head_ends_is_an_error() {
        for raw in [&b""[..], b"HTTP/1.1 200 OK\r\nContent-Le"] {
            let error = block_on(body_of(raw, 100)).unwrap_err();
            assert!(error.contains("Io") && error.contains("Eof"), "{error}");
        }
    }

    #[test]
    fn answers_that_are_not_http_are_protocol_errors() {
        // A fault in the head is a protocol error; one in the body surfaces
        // while the body is read, as an error that is not a closed connection.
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
        assert!(error.starts_with("Io("), "{error}");
        assert!(!error.contains("Eof"), "{error}");
    }

    #[test]
    fn a_head_longer_than_the_limit_is_refused() {
        let mut raw = b"HTTP/1.1 200 OK\r\nX-Long: ".to_vec();
        raw.extend(std::iter::repeat_n(b'x', 2 * MAX_HEAD));
        raw.extend_from_slice(b"\r\nContent-Length: 0\r\n\r\n");
        let error = block_on(body_of(&raw, 4096)).unwrap_err();
        assert!(
            error.contains("Protocol") && error.contains("too long"),
            "{error}"
        );
    }

    #[test]
    fn an_error_answer_with_a_json_body_is_read_as_any_other() {
        let raw = b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\n\
                    Content-Length: 34\r\n\r\n{\"message\":\"No such container: x\"}";
        let (status, body) = block_on(body_of(raw, 7)).unwrap();
        assert_eq!(status, 404);
        assert_eq!(body, br#"{"message":"No such container: x"}"#);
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
    fn a_stream_is_read_piece_by_piece_while_the_engine_goes_on() {
        // The body has no end yet: the pieces that have arrived are handed
        // over, and the wait for the rest is the caller's to bound.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let transport = ScriptedTransport::new([Script::bytes(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nfirst\n\r\n",
        )
        .then_hang()]);
        runtime.block_on(async {
            let mut response = send(&transport, &Request::get("/x")).await.unwrap();
            assert_eq!(response.body.next().await.unwrap().unwrap(), b"first\n");
            let silent = tokio::time::timeout(Duration::from_secs(30), response.body.next()).await;
            assert!(silent.is_err(), "the next piece cannot be there");
        });
    }

    #[test]
    fn an_engine_that_never_answers_can_be_given_up_on() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let transport = ScriptedTransport::new([Script::bytes(b"").then_hang()]);
        runtime.block_on(async {
            let sent = tokio::time::timeout(
                Duration::from_secs(60),
                send(&transport, &Request::get("/x")),
            )
            .await;
            assert!(sent.is_err());
        });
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
        // Header names are written in lower case, which HTTP does not tell
        // from any other.
        let written = transport.requests();
        let heads: Vec<String> = written
            .iter()
            .map(|request| request.to_ascii_lowercase())
            .collect();
        assert!(written[0].starts_with("GET /v1.44/containers/x/json HTTP/1.1\r\n"));
        assert!(!heads[0].contains("content-length"));
        assert!(heads[0].contains("connection: close\r\n"));
        assert!(heads[0].contains("host: localhost\r\n"));
        assert!(heads[0].contains("user-agent: sqlcmd\r\n"));
        assert!(heads[1].contains("content-length: 0\r\n"));
        assert!(heads[2].contains("content-type: application/json\r\n"));
        assert!(heads[2].contains("content-length: 7\r\n"));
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
