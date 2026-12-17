// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! EXPERIMENT (A0, never merges): a TCP stream that can leave Tokio's reactor
//! after login and do blocking socket I/O on the calling thread.
//!
//! Once switched, `poll_read`/`poll_write` never return `Pending` (except while
//! [`probing`]), so the parser future completes in one poll and no read
//! registers with mio. Cancellation and request timeouts cannot interrupt a
//! blocked `recv`; they take effect when the poll returns.

use crate::connection::transport::network_transport::Stream;
use socket2::Socket;
use std::cell::Cell;
use std::io;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

thread_local! {
    static PROBING: Cell<bool> = const { Cell::new(false) };
}

/// While alive, blocking-mode streams on this thread neither block nor wait:
/// they move only bytes already queued and otherwise return `Pending`. Callers
/// polling with a no-op waker (the synchronous `try_*` read paths) treat
/// `Pending` as "nothing buffered yet", so they must hold one of these.
pub(crate) struct ProbeGuard(bool);

pub(crate) fn probing() -> ProbeGuard {
    ProbeGuard(PROBING.replace(true))
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        PROBING.set(self.0);
    }
}

fn is_probing() -> bool {
    PROBING.get()
}

enum Mode {
    Async(TcpStream),
    Blocking(Socket),
    /// The switch failed after the socket left the reactor; the socket is closed.
    Broken,
}

/// The TCP stream every TCP transport is built on.
pub(crate) struct TcpTransportStream(Mode);

impl TcpTransportStream {
    pub(crate) fn new(stream: TcpStream) -> Self {
        Self(Mode::Async(stream))
    }
}

fn broken() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotConnected,
        "the socket was lost while switching to blocking I/O",
    )
}

/// Receives into `buf`'s unfilled part without zero-filling it first.
fn recv_into(
    buf: &mut ReadBuf<'_>,
    recv: impl FnOnce(&mut [MaybeUninit<u8>]) -> io::Result<usize>,
) -> io::Result<()> {
    // SAFETY: `recv` only writes initialized bytes into the slice and reports
    // how many; exactly those are marked initialized and filled below.
    let unfilled = unsafe { buf.unfilled_mut() };
    let received = recv(unfilled)?;
    // SAFETY: the first `received` bytes of the unfilled region were written by `recv`.
    unsafe { buf.assume_init(received) };
    buf.advance(received);
    Ok(())
}

fn retry_interrupted<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match op() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

#[cfg(unix)]
mod platform {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const NO_SIGNAL: libc::c_int = libc::MSG_NOSIGNAL;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const NO_SIGNAL: libc::c_int = 0;

    pub(super) fn recv(socket: &Socket, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        socket.recv(buf)
    }

    pub(super) fn try_recv(socket: &Socket, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        socket.recv_with_flags(buf, libc::MSG_DONTWAIT)
    }

    pub(super) fn send(socket: &Socket, buf: &[u8]) -> io::Result<usize> {
        socket.send_with_flags(buf, NO_SIGNAL)
    }

    pub(super) fn try_send(socket: &Socket, buf: &[u8]) -> io::Result<usize> {
        socket.send_with_flags(buf, NO_SIGNAL | libc::MSG_DONTWAIT)
    }

    /// Peeks one byte without blocking or consuming it.
    pub(super) fn try_peek(socket: &Socket) -> io::Result<usize> {
        socket.recv_with_flags(
            &mut [MaybeUninit::uninit()],
            libc::MSG_DONTWAIT | libc::MSG_PEEK,
        )
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{FD_SET, SOCKET, SOCKET_ERROR, TIMEVAL, select};

    /// Zero-timeout readiness check. A timed-out `select` leaves the socket in
    /// a defined state, unlike a timed-out `SO_RCVTIMEO` receive.
    fn ready(socket: &Socket, write: bool) -> io::Result<bool> {
        let mut set = FD_SET {
            fd_count: 1,
            fd_array: [0; 64],
        };
        set.fd_array[0] = socket.as_raw_socket() as SOCKET;
        let zero = TIMEVAL {
            tv_sec: 0,
            tv_usec: 0,
        };
        let (read_set, write_set): (*mut FD_SET, *mut FD_SET) = if write {
            (std::ptr::null_mut(), &mut set)
        } else {
            (&mut set, std::ptr::null_mut())
        };
        // SAFETY: `set` lives for the call and holds one valid socket; `zero`
        // is a valid TIMEVAL. The first argument is ignored by Winsock.
        let count = unsafe { select(0, read_set, write_set, std::ptr::null_mut(), &zero) };
        if count == SOCKET_ERROR {
            return Err(io::Error::last_os_error());
        }
        Ok(count > 0)
    }

    pub(super) fn recv(socket: &Socket, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        socket.recv(buf)
    }

    pub(super) fn try_recv(socket: &Socket, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        if ready(socket, false)? {
            socket.recv(buf)
        } else {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }

    pub(super) fn send(socket: &Socket, buf: &[u8]) -> io::Result<usize> {
        socket.send(buf)
    }

    pub(super) fn try_send(socket: &Socket, buf: &[u8]) -> io::Result<usize> {
        if ready(socket, true)? {
            socket.send(buf)
        } else {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }

    pub(super) fn try_peek(socket: &Socket) -> io::Result<usize> {
        if ready(socket, false)? {
            socket.peek(&mut [MaybeUninit::uninit()])
        } else {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }
}

fn would_block_to_pending<T>(result: io::Result<T>) -> Poll<io::Result<T>> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
        result => Poll::Ready(result),
    }
}

impl AsyncRead for TcpTransportStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.get_mut().0 {
            Mode::Async(stream) => Pin::new(stream).poll_read(cx, buf),
            Mode::Blocking(socket) => {
                if buf.remaining() == 0 {
                    return Poll::Ready(Ok(()));
                }
                if is_probing() {
                    would_block_to_pending(recv_into(buf, |dst| {
                        retry_interrupted(|| platform::try_recv(socket, dst))
                    }))
                } else {
                    Poll::Ready(recv_into(buf, |dst| {
                        retry_interrupted(|| platform::recv(socket, dst))
                    }))
                }
            }
            Mode::Broken => Poll::Ready(Err(broken())),
        }
    }
}

impl AsyncWrite for TcpTransportStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().0 {
            Mode::Async(stream) => Pin::new(stream).poll_write(cx, buf),
            Mode::Blocking(socket) if is_probing() => {
                would_block_to_pending(retry_interrupted(|| platform::try_send(socket, buf)))
            }
            Mode::Blocking(socket) => {
                Poll::Ready(retry_interrupted(|| platform::send(socket, buf)))
            }
            Mode::Broken => Poll::Ready(Err(broken())),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().0 {
            Mode::Async(stream) => Pin::new(stream).poll_flush(cx),
            Mode::Blocking(_) | Mode::Broken => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().0 {
            Mode::Async(stream) => Pin::new(stream).poll_shutdown(cx),
            Mode::Blocking(socket) => Poll::Ready(socket.shutdown(std::net::Shutdown::Write)),
            Mode::Broken => Poll::Ready(Ok(())),
        }
    }
}

impl Stream for TcpTransportStream {
    fn tls_handshake_starting(&mut self) {}

    fn tls_handshake_completed(&mut self) {}

    fn is_connection_dead(&self) -> bool {
        match &self.0 {
            Mode::Async(stream) => stream.is_connection_dead(),
            // Peeks, so a queued byte (e.g. a TLS control record) is not lost.
            Mode::Blocking(socket) => match platform::try_peek(socket) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => false,
                Ok(0) | Err(_) => true,
                Ok(_) => false,
            },
            Mode::Broken => true,
        }
    }

    fn delimits_writes(&self) -> bool {
        false
    }

    fn enter_blocking_io(&mut self) -> io::Result<bool> {
        match std::mem::replace(&mut self.0, Mode::Broken) {
            Mode::Async(stream) => {
                // Deregisters the socket from the reactor; nothing Tokio
                // buffered is lost because Tokio buffers no socket bytes.
                let stream = stream.into_std()?;
                stream.set_nonblocking(false)?;
                self.0 = Mode::Blocking(Socket::from(stream));
                Ok(true)
            }
            Mode::Blocking(socket) => {
                self.0 = Mode::Blocking(socket);
                Ok(true)
            }
            Mode::Broken => Err(broken()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A connected pair: the stream under test (switched to blocking) and its
    /// peer as a std socket.
    async fn blocking_pair() -> (TcpTransportStream, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(address).await.unwrap();
        let (peer, _) = listener.accept().unwrap();
        let mut stream = TcpTransportStream::new(client);
        assert!(stream.enter_blocking_io().unwrap());
        (stream, peer)
    }

    #[tokio::test]
    async fn a_blocking_read_waits_for_the_peer_without_returning_pending() {
        let (mut stream, mut peer) = blocking_pair().await;
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            peer.write_all(b"tds").unwrap();
            peer
        });
        let mut received = [0u8; 3];
        stream.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"tds");
        drop(writer.join().unwrap());
    }

    #[tokio::test]
    async fn a_probe_returns_pending_when_nothing_is_queued_and_reads_what_is() {
        let (mut stream, mut peer) = blocking_pair().await;
        let mut buffer = [0u8; 8];
        let mut context = Context::from_waker(std::task::Waker::noop());
        {
            let _probe = probing();
            let mut read = ReadBuf::new(&mut buffer);
            assert!(
                Pin::new(&mut stream)
                    .poll_read(&mut context, &mut read)
                    .is_pending()
            );
        }
        peer.write_all(b"ab").unwrap();
        let _probe = probing();
        let filled = loop {
            let mut read = ReadBuf::new(&mut buffer);
            match Pin::new(&mut stream).poll_read(&mut context, &mut read) {
                Poll::Ready(result) => {
                    result.unwrap();
                    break read.filled().len();
                }
                Poll::Pending => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        assert_eq!(&buffer[..filled], b"ab");
    }

    #[tokio::test]
    async fn the_liveness_check_neither_consumes_bytes_nor_misses_a_close() {
        let (mut stream, mut peer) = blocking_pair().await;
        assert!(!stream.is_connection_dead());
        peer.write_all(b"x").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(!stream.is_connection_dead());
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await.unwrap();
        assert_eq!(&byte, b"x", "the liveness check consumed the queued byte");
        drop(peer);
        std::thread::sleep(Duration::from_millis(50));
        assert!(stream.is_connection_dead());
    }

    #[tokio::test]
    async fn writes_reach_the_peer() {
        let (mut stream, mut peer) = blocking_pair().await;
        stream.write_all(b"packet").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert_eq!(received, b"packet");
    }
}
