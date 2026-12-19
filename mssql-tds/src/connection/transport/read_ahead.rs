// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Read-ahead beneath TLS.
//!
//! OpenSSL (via native-tls) reads the 5-byte TLS record header and body
//! separately. Read-ahead can serve both from one `recv`.
//!
//! Strict TDS 8.0 installs the wrapper directly under TLS. The negotiated
//! TDS 7.4 upgrade installs it inside
//! [`ExtractableStream`](super::extractable_stream::ExtractableStream), so
//! unread bytes stay with the stream when login-only TLS is removed.
//! After the handshake, Schannel-direct requests at least a full record's
//! worth of space, bypassing read-ahead once its buffer is empty.

use crate::connection::transport::network_transport::Stream;
use std::io::Error;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Matches the TLS 1.2 ciphertext fragment limit, excluding the 5-byte record header (RFC 5246 §6.2.3).
const READ_AHEAD_CAPACITY: usize = 18 * 1024;

pub(crate) struct ReadAheadStream {
    inner: Box<dyn Stream>,
    buffer: Box<[u8]>,
    start: usize,
    end: usize,
}

impl ReadAheadStream {
    pub(crate) fn new(inner: Box<dyn Stream>) -> Self {
        Self::with_capacity(inner, READ_AHEAD_CAPACITY)
    }

    fn with_capacity(inner: Box<dyn Stream>, capacity: usize) -> Self {
        Self {
            inner,
            buffer: vec![0; capacity].into_boxed_slice(),
            start: 0,
            end: 0,
        }
    }
}

impl AsyncRead for ReadAheadStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.get_mut();
        if this.start == this.end {
            if buf.remaining() >= this.buffer.len() {
                return Pin::new(&mut this.inner).poll_read(cx, buf);
            }
            let mut fill = ReadBuf::new(&mut this.buffer);
            ready!(Pin::new(&mut this.inner).poll_read(cx, &mut fill))?;
            this.start = 0;
            this.end = fill.filled().len();
        }
        let count = buf.remaining().min(this.end - this.start);
        buf.put_slice(&this.buffer[this.start..this.start + count]);
        this.start += count;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ReadAheadStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, Error>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<Result<usize, Error>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

impl Stream for ReadAheadStream {
    fn tls_handshake_starting(&mut self) {
        self.inner.tls_handshake_starting();
    }

    fn tls_handshake_completed(&mut self) {
        self.inner.tls_handshake_completed();
    }

    fn abort(&mut self) {
        self.inner.abort();
    }

    /// Buffered bytes are pending data, which the socket probe also reports as
    /// alive; probing the socket instead would see past them to a FIN.
    fn is_connection_dead(&self) -> bool {
        self.start == self.end && self.inner.is_connection_dead()
    }

    fn channel_binding_token(&self) -> Option<Vec<u8>> {
        self.inner.channel_binding_token()
    }

    fn delimits_writes(&self) -> bool {
        self.inner.delimits_writes()
    }

    fn enter_blocking_io(&mut self) -> std::io::Result<bool> {
        self.inner.enter_blocking_io()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves a fixed byte sequence, counts reads that reach it and logs every
    /// other call.
    struct Source {
        data: Vec<u8>,
        offset: usize,
        reads: Arc<AtomicUsize>,
        dead: bool,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl Source {
        fn log(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }
    }

    impl AsyncRead for Source {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            let count = buf.remaining().min(self.data.len() - self.offset);
            let offset = self.offset;
            buf.put_slice(&self.data[offset..offset + count]);
            self.offset += count;
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for Source {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<Result<usize, Error>> {
            self.log(format!("write {buf:?}"));
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_write_vectored(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[std::io::IoSlice<'_>],
        ) -> Poll<Result<usize, Error>> {
            let bytes: Vec<u8> = bufs.iter().flat_map(|b| b.iter().copied()).collect();
            self.log(format!("vectored {bytes:?}"));
            Poll::Ready(Ok(bytes.len()))
        }
        fn is_write_vectored(&self) -> bool {
            true
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
            self.log("flush");
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
            self.log("shutdown");
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for Source {
        fn tls_handshake_starting(&mut self) {
            self.log("handshake starting");
        }
        fn tls_handshake_completed(&mut self) {
            self.log("handshake completed");
        }
        fn abort(&mut self) {
            self.log("abort");
        }
        fn is_connection_dead(&self) -> bool {
            self.dead
        }
        fn channel_binding_token(&self) -> Option<Vec<u8>> {
            Some(vec![0xCB])
        }
        fn delimits_writes(&self) -> bool {
            true
        }
    }

    fn stream(data: Vec<u8>, capacity: usize, dead: bool) -> (ReadAheadStream, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let source = Source {
            data,
            offset: 0,
            reads: Arc::clone(&reads),
            dead,
            calls: Arc::default(),
        };
        (
            ReadAheadStream::with_capacity(Box::new(source), capacity),
            reads,
        )
    }

    #[tokio::test]
    async fn forwards_writes_hooks_and_capabilities_unchanged() {
        let calls = Arc::<Mutex<Vec<String>>>::default();
        let source = Source {
            data: vec![1, 2, 3],
            offset: 0,
            reads: Arc::default(),
            dead: false,
            calls: Arc::clone(&calls),
        };
        let mut stream = ReadAheadStream::with_capacity(Box::new(source), 64);
        // Buffered bytes must not change what writes and hooks reach.
        assert_eq!(stream.read_u8().await.unwrap(), 1);

        stream.tls_handshake_starting();
        stream.write_all(&[4, 5]).await.unwrap();
        let slices = [std::io::IoSlice::new(&[6]), std::io::IoSlice::new(&[7, 8])];
        assert_eq!(stream.write_vectored(&slices).await.unwrap(), 3);
        stream.flush().await.unwrap();
        stream.tls_handshake_completed();
        stream.abort();
        stream.shutdown().await.unwrap();

        assert!(stream.is_write_vectored());
        assert!(stream.delimits_writes());
        assert_eq!(stream.channel_binding_token(), Some(vec![0xCB]));
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "handshake starting",
                "write [4, 5]",
                "vectored [6, 7, 8]",
                "flush",
                "handshake completed",
                "abort",
                "shutdown",
            ]
        );
        let mut rest = [0; 2];
        stream.read_exact(&mut rest).await.unwrap();
        assert_eq!(rest, [2, 3]);
    }

    #[tokio::test]
    async fn header_and_body_reads_share_one_source_read() {
        let record: Vec<u8> = (0..86).collect();
        let (mut stream, reads) = stream(record.clone(), 1024, false);
        let mut header = [0; 5];
        let mut body = [0; 81];
        stream.read_exact(&mut header).await.unwrap();
        stream.read_exact(&mut body).await.unwrap();
        assert_eq!([&header[..], &body[..]].concat(), record);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn preserves_order_across_refills_and_reports_eof() {
        let data: Vec<u8> = (0..=255).cycle().take(1000).collect();
        let (mut stream, reads) = stream(data.clone(), 64, false);
        let mut out = Vec::new();
        let mut chunk = [0; 7];
        loop {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(out, data);
        // ceil(1000 / 64) fills plus the EOF read.
        assert_eq!(reads.load(Ordering::Relaxed), 17);
    }

    #[tokio::test]
    async fn large_reads_bypass_an_empty_buffer() {
        let data = vec![7u8; 300];
        let (mut stream, reads) = stream(data.clone(), 64, false);
        let mut out = vec![0; 300];
        stream.read_exact(&mut out).await.unwrap();
        assert_eq!(out, data);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn empty_read_does_not_wait_for_idle_peer() {
        let (inner, _peer) = tokio::io::duplex(64);
        let mut stream = ReadAheadStream::new(Box::new(inner));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut empty = ReadBuf::new(&mut []);

        assert!(matches!(
            Pin::new(&mut stream).poll_read(&mut cx, &mut empty),
            Poll::Ready(Ok(()))
        ));
        let mut byte = [0];
        let mut nonempty = ReadBuf::new(&mut byte);
        assert!(
            Pin::new(&mut stream)
                .poll_read(&mut cx, &mut nonempty)
                .is_pending()
        );
    }

    #[tokio::test]
    async fn buffered_bytes_mean_alive_without_probing() {
        let (mut stream, _) = stream(vec![1, 2, 3], 64, true);
        assert!(stream.is_connection_dead());
        let mut one = [0; 1];
        stream.read_exact(&mut one).await.unwrap();
        assert!(!stream.is_connection_dead());
        let mut rest = [0; 2];
        stream.read_exact(&mut rest).await.unwrap();
        assert!(stream.is_connection_dead());
    }

    #[tokio::test]
    async fn trailing_bytes_before_tcp_fin_keep_the_same_first_probe_verdict() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::{TcpListener, TcpStream};
        use tokio::time::{Duration, timeout};

        // The socket probe cannot distinguish TLS control bytes from data.
        const TRAILER: [u8; 7] = [21, 3, 3, 0, 2, 1, 0];
        const WIRE: [u8; 8] = [42, 21, 3, 3, 0, 2, 1, 0];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

        for read_ahead in [false, true] {
            let mut socket = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (mut peer, _) = listener.accept().await.unwrap();
            peer.write_all(&WIRE).await.unwrap();
            peer.shutdown().await.unwrap();
            timeout(Duration::from_secs(5), async {
                let mut pending = [0; WIRE.len()];
                while socket.peek(&mut pending).await.unwrap() < WIRE.len() {
                    tokio::task::yield_now().await;
                }
                assert_eq!(pending, WIRE);
            })
            .await
            .unwrap();

            if read_ahead {
                let mut stream = ReadAheadStream::new(Box::new(socket));
                assert_eq!(stream.read_u8().await.unwrap(), 42);
                assert_eq!(&stream.buffer[stream.start..stream.end], &TRAILER);
                timeout(Duration::from_secs(5), async {
                    while !stream.inner.is_connection_dead() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert!(!stream.is_connection_dead());
                let mut trailing = [0; TRAILER.len()];
                stream.read_exact(&mut trailing).await.unwrap();
                assert_eq!(trailing, TRAILER);
                assert!(stream.is_connection_dead());
            } else {
                assert_eq!(socket.read_u8().await.unwrap(), 42);
                assert!(!socket.is_connection_dead());
                let mut trailing = [0; TRAILER.len()];
                socket.read_exact(&mut trailing).await.unwrap();
                assert_eq!(trailing, TRAILER);
                assert!(socket.is_connection_dead());
            }
        }
    }
}
