// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Test doubles for the engine client: a transport that answers from a script,
//! one scripted answer per connection, and records what was written to it.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::transport::{BoxStream, Transport};

pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

/// What the scripted engine sends on one connection.
#[derive(Clone)]
pub(crate) struct Script {
    bytes: Vec<u8>,
    step: usize,
    hang: bool,
}

impl Script {
    pub(crate) fn bytes(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
            step: usize::MAX,
            hang: false,
        }
    }

    /// A response with a JSON body and a content length.
    pub(crate) fn json(status: u16, body: &str) -> Self {
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        Self::bytes(&[head.as_bytes(), body.as_bytes()].concat())
    }

    pub(crate) fn empty(status: u16) -> Self {
        Self::bytes(format!("HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n").as_bytes())
    }

    /// A response whose body arrives in `pieces`, as chunks.
    pub(crate) fn chunked(status: u16, pieces: &[&[u8]]) -> Self {
        let mut bytes =
            format!("HTTP/1.1 {status} X\r\nTransfer-Encoding: chunked\r\n\r\n").into_bytes();
        for piece in pieces {
            bytes.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
            bytes.extend_from_slice(piece);
            bytes.extend_from_slice(b"\r\n");
        }
        bytes.extend_from_slice(b"0\r\n\r\n");
        Self::bytes(&bytes)
    }

    /// A response with no length, whose body ends when the connection does.
    pub(crate) fn stream(status: u16, body: &[u8]) -> Self {
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/vnd.docker.raw-stream\r\n\r\n"
        );
        Self::bytes(&[head.as_bytes(), body].concat())
    }

    /// Hands out at most `step` bytes per read.
    #[must_use]
    pub(crate) fn in_steps_of(mut self, step: usize) -> Self {
        self.step = step;
        self
    }

    /// Leaves the connection open and silent once the script is sent.
    #[must_use]
    pub(crate) fn then_hang(mut self) -> Self {
        self.hang = true;
        self
    }
}

/// What was written on one connection.
type Written = Rc<RefCell<Vec<u8>>>;

/// Opens a scripted connection each time, in the order the scripts were given.
/// Clones share the scripts and the record of what was written, so a test can
/// hand one to a client and look at what it sent.
#[derive(Clone)]
pub(crate) struct ScriptedTransport {
    scripts: Rc<RefCell<VecDeque<Script>>>,
    written: Rc<RefCell<Vec<Written>>>,
    refuse: bool,
    description: String,
}

impl ScriptedTransport {
    pub(crate) fn new(scripts: impl IntoIterator<Item = Script>) -> Self {
        Self {
            scripts: Rc::new(RefCell::new(scripts.into_iter().collect())),
            written: Rc::default(),
            refuse: false,
            description: "scripted://engine".to_string(),
        }
    }

    /// Names the address this transport stands for, as messages show it.
    #[must_use]
    pub(crate) fn described(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// An engine nothing listens for.
    pub(crate) fn refusing() -> Self {
        Self {
            refuse: true,
            ..Self::new([])
        }
    }

    /// What was written on each connection, as text, in order.
    pub(crate) fn requests(&self) -> Vec<String> {
        self.written
            .borrow()
            .iter()
            .map(|bytes| String::from_utf8_lossy(&bytes.borrow()).into_owned())
            .collect()
    }
}

#[async_trait(?Send)]
impl Transport for ScriptedTransport {
    async fn connect(&self) -> io::Result<BoxStream> {
        if self.refuse {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "nothing is listening",
            ));
        }
        let script = self
            .scripts
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| io::Error::other("the script has no more connections"))?;
        let written = Rc::new(RefCell::new(Vec::new()));
        self.written.borrow_mut().push(Rc::clone(&written));
        Ok(Box::new(ScriptedStream {
            script,
            position: 0,
            written,
            reader: None,
        }))
    }

    fn describe(&self) -> String {
        self.description.clone()
    }
}

struct ScriptedStream {
    script: Script,
    position: usize,
    written: Rc<RefCell<Vec<u8>>>,
    /// Who waits for the answer, which an engine gives only after a request.
    reader: Option<std::task::Waker>,
}

impl AsyncRead for ScriptedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.written.borrow().is_empty() {
            self.reader = Some(context.waker().clone());
            return Poll::Pending;
        }
        let left = self.script.bytes.len() - self.position;
        if left == 0 {
            return if self.script.hang {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            };
        }
        let count = left.min(self.script.step).min(buffer.remaining());
        let start = self.position;
        buffer.put_slice(&self.script.bytes[start..start + count]);
        self.position += count;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ScriptedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.written.borrow_mut().extend_from_slice(bytes);
        if let Some(waker) = self.reader.take() {
            waker.wake();
        }
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
