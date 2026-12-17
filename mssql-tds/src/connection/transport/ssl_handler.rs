// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::connection::transport::network_transport::Stream;
use crate::connection::transport::tls::{TlsConnectParams, TlsValidationConfig, default_engine};
use crate::io::packet_writer::PacketWriter;
use crate::message::messages::PacketType;
use byteorder::{BigEndian, ByteOrder};
use std::io::{Error, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tracing::{debug, error, info, warn};

use super::network_transport::PRE_NEGOTIATED_PACKET_SIZE;
use crate::core::{EncryptionOptions, EncryptionSetting, NegotiatedEncryptionSetting, TdsResult};
#[cfg(target_os = "macos")]
use std::io::{ErrorKind, Write};

#[derive(Debug)]
pub(crate) struct SslHandler {
    pub(crate) server_host_name: String,
    pub(crate) encryption_options: EncryptionOptions,
}

impl SslHandler {
    /// Determine TLS certificate validation behavior based on encryption options
    /// and the negotiated encryption mode.
    pub(crate) fn resolve_tls_validation(
        encryption_options: &EncryptionOptions,
        negotiated_encryption: NegotiatedEncryptionSetting,
    ) -> TlsValidationConfig {
        let use_alpn = negotiated_encryption == NegotiatedEncryptionSetting::Strict;

        if encryption_options.server_certificate.is_some() {
            // Certificate pinning mode: bypass CA validation, custom check later
            TlsValidationConfig {
                accept_invalid_certs: true,
                accept_invalid_hostnames: true,
                use_alpn,
            }
        } else if negotiated_encryption == NegotiatedEncryptionSetting::LoginOnly {
            // ODBC parity: LoginOnly skips cert validation unconditionally
            TlsValidationConfig {
                accept_invalid_certs: true,
                accept_invalid_hostnames: false,
                use_alpn,
            }
        } else if encryption_options.trust_server_certificate
            && encryption_options.mode != EncryptionSetting::Strict
        {
            TlsValidationConfig {
                accept_invalid_certs: true,
                accept_invalid_hostnames: false,
                use_alpn,
            }
        } else {
            TlsValidationConfig {
                accept_invalid_certs: false,
                accept_invalid_hostnames: false,
                use_alpn,
            }
        }
    }

    /// Resolves how the server's certificate is to be validated and the name it
    /// must carry, rejecting option combinations that contradict each other.
    pub(crate) fn tls_validation(
        &self,
        negotiated_encryption: NegotiatedEncryptionSetting,
    ) -> TdsResult<(TlsValidationConfig, &str)> {
        // Check if ServerCertificate and TrustServerCertificate are both specified
        if self.encryption_options.server_certificate.is_some()
            && self.encryption_options.trust_server_certificate
        {
            warn!(
                "Both ServerCertificate and TrustServerCertificate are specified. ServerCertificate takes precedence."
            );
        }

        // Check if ServerCertificate and HostnameInCertificate are both specified
        if self.encryption_options.server_certificate.is_some()
            && self.encryption_options.host_name_in_cert.is_some()
        {
            return Err(crate::error::Error::UsageError(
                "ServerCertificate and HostnameInCertificate are mutually exclusive. Use only one."
                    .to_string(),
            ));
        }

        // Log TrustServerCertificate being ignored in Strict mode
        if self.encryption_options.trust_server_certificate
            && self.encryption_options.mode == EncryptionSetting::Strict
        {
            warn!(
                "TrustServerCertificate is ignored for Strict encryption mode. Certificate validation will be enforced."
            );
        }

        let validation =
            Self::resolve_tls_validation(&self.encryption_options, negotiated_encryption);

        let host_name = self
            .encryption_options
            .host_name_in_cert
            .as_ref()
            .map_or_else(
                || self.server_host_name.as_str(),
                |host_name| {
                    if host_name.is_empty() {
                        self.server_host_name.as_str()
                    } else {
                        host_name.as_str()
                    }
                },
            );

        info!(
            "TLS config: encryption_mode={:?}, trust_server_certificate={}, server_certificate={:?}, host_name_in_cert={:?}, resolved_host_name={}, server_host_name={}",
            self.encryption_options.mode,
            self.encryption_options.trust_server_certificate,
            self.encryption_options.server_certificate,
            self.encryption_options.host_name_in_cert,
            host_name,
            self.server_host_name,
        );

        Ok((validation, host_name))
    }

    pub(crate) fn connect_params<'a>(
        &'a self,
        validation: &'a TlsValidationConfig,
        host_name: &'a str,
    ) -> TlsConnectParams<'a> {
        TlsConnectParams {
            validation,
            host_name,
            server_host_name: &self.server_host_name,
            server_certificate_path: self.encryption_options.server_certificate.as_ref(),
        }
    }

    pub(crate) async fn enable_ssl_async(
        &self,
        base_stream: Box<dyn Stream>,
        negotiated_encryption: NegotiatedEncryptionSetting,
    ) -> TdsResult<Box<dyn Stream>> {
        let (validation, host_name) = self.tls_validation(negotiated_encryption)?;
        default_engine()
            .connect(base_stream, self.connect_params(&validation, host_name))
            .await
    }
}

struct ActiveWriteState {
    header_bytes_remaining: usize,
    payload_bytes_remaining: usize,
    current_packet_bytes_remaining: usize,
    packet_id: u8,
    last_payload_written: usize,
}

impl ActiveWriteState {
    const PRELOGIN_MAX_PACKET_SIZE: usize =
        PRE_NEGOTIATED_PACKET_SIZE as usize - PacketWriter::PACKET_HEADER_SIZE;
    const MAX_PACKET_SIZE_WITHOUT_HEADER: usize =
        Self::PRELOGIN_MAX_PACKET_SIZE - PacketWriter::PACKET_HEADER_SIZE;

    fn new() -> Self {
        ActiveWriteState {
            header_bytes_remaining: PacketWriter::PACKET_HEADER_SIZE,
            payload_bytes_remaining: 0,
            current_packet_bytes_remaining: 0,
            packet_id: 0,
            last_payload_written: 0,
        }
    }

    fn start_next_packet(&mut self, new_payload_len: usize) {
        // This should either be the first packet or the continuation of the last payload.
        assert!(
            new_payload_len == self.payload_bytes_remaining || self.payload_bytes_remaining == 0
        );
        self.header_bytes_remaining = PacketWriter::PACKET_HEADER_SIZE;
        self.payload_bytes_remaining = new_payload_len;
        self.last_payload_written = 0;
        self.current_packet_bytes_remaining =
            std::cmp::min(Self::MAX_PACKET_SIZE_WITHOUT_HEADER, new_payload_len);
        self.packet_id = self.packet_id.wrapping_add(1);
    }

    // Returns the number of bytes in the external payload that got written.
    fn on_successful_write(&mut self, bytes_written: usize) -> usize {
        let mut payload_written = bytes_written;
        if self.header_bytes_remaining > 0 {
            if bytes_written <= self.header_bytes_remaining {
                self.header_bytes_remaining -= bytes_written;
                self.last_payload_written = 0;
                0
            } else {
                // At least one byte from the payload was written.
                payload_written -= self.header_bytes_remaining;
                self.header_bytes_remaining = 0;

                // Ensure we don't write more payload than the current packet can hold
                let actual_payload_written =
                    std::cmp::min(payload_written, self.current_packet_bytes_remaining);
                self.current_packet_bytes_remaining -= actual_payload_written;
                self.payload_bytes_remaining -= actual_payload_written;
                self.last_payload_written = actual_payload_written;
                actual_payload_written
            }
        } else {
            payload_written
        }
    }

    fn setup_prelogin_packet_header(&self, buf: &mut Vec<u8>) {
        buf.clear();
        let _ = PacketWriter::build_header(
            buf,
            self.current_packet_bytes_remaining + PacketWriter::PACKET_HEADER_SIZE,
            PacketType::PreLogin,
            self.packet_id,
            self.current_packet_bytes_remaining == self.payload_bytes_remaining,
            false,
            crate::message::messages::ResetConnectionMode::None,
        );
    }
}

pub(crate) struct TlsOverTdsStream<S: Stream> {
    wrapped_stream: S,
    has_completed_tls_handshake: bool,
    remaining_read_packet_payload_length: usize,
    packet_header_receive_bytes: Option<[u8; PacketWriter::PACKET_HEADER_SIZE]>,
    bytes_of_packet_header_read: usize,
    packet_write_buffer: Option<Vec<u8>>,
    write_state: Option<ActiveWriteState>,
}

impl<S: Stream> TlsOverTdsStream<S> {
    pub(crate) fn new(wrapped_stream: S) -> Self {
        Self::new_with_handshake_state(wrapped_stream, true)
    }

    fn new_with_handshake_state(wrapped_stream: S, has_completed_tls_handshake: bool) -> Self {
        TlsOverTdsStream {
            wrapped_stream,
            has_completed_tls_handshake,
            remaining_read_packet_payload_length: 0,
            packet_header_receive_bytes: Some([0; PacketWriter::PACKET_HEADER_SIZE]),
            bytes_of_packet_header_read: 0,
            packet_write_buffer: Some(vec![0; PacketWriter::PACKET_HEADER_SIZE]),
            write_state: None,
        }
    }

    fn read_requested(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let wanted_count =
            std::cmp::min(buf.remaining(), self.remaining_read_packet_payload_length);
        // `buf.advance` below panics past `buf`'s initialized bytes, so read into initialized ones.
        let mut read_buffer = ReadBuf::new(buf.initialize_unfilled_to(wanted_count));
        let result = AsyncRead::poll_read(Pin::new(&mut self.wrapped_stream), cx, &mut read_buffer);
        match result {
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {
                if read_buffer.filled().is_empty() {
                    let message = format!(
                        "EOF while reading TDS TLS handshake payload ({} bytes remaining)",
                        self.remaining_read_packet_payload_length
                    );
                    error!("TLS handshake: {message}");
                    Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        message,
                    )))
                } else {
                    let length_read = read_buffer.filled().len();
                    debug!("Payload bytes read: {:?}", length_read);
                    self.remaining_read_packet_payload_length -= length_read;
                    buf.advance(length_read);
                    Poll::Ready(Ok(()))
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S: Stream> AsyncRead for TlsOverTdsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.has_completed_tls_handshake {
            AsyncRead::poll_read(Pin::new(&mut self.wrapped_stream), cx, buf)
        } else if buf.remaining() == 0 {
            Poll::Ready(Ok(()))
        } else if self.remaining_read_packet_payload_length > 0 {
            self.read_requested(cx, buf)
        } else {
            // Read a new packet, starting with the header.
            let mut packet_header_receive_bytes = match self.packet_header_receive_bytes.take() {
                Some(packet_header_receive_bytes) => packet_header_receive_bytes,
                None => {
                    return Poll::Ready(Err(std::io::Error::other(
                        "TLS packet header buffer missing",
                    )));
                }
            };
            let external_res = loop {
                // This might be a continuation of reading the header. An earlier loop iteration may have only
                // partially retrieved the header. This function also may have returned pending.
                // Use the bytes_of_packet_header_read field to pick up where we left off.
                assert!(self.bytes_of_packet_header_read < PacketWriter::PACKET_HEADER_SIZE);

                // Try to read the length of the header, potentially in chunks. If the read call returns Ok,
                // but read_buffer.remaining() > 0, there's more of the header to read.
                let mut read_buffer = ReadBuf::new(
                    &mut packet_header_receive_bytes[self.bytes_of_packet_header_read..],
                );
                let header_read_result =
                    AsyncRead::poll_read(Pin::new(&mut self.wrapped_stream), cx, &mut read_buffer);

                match header_read_result {
                    Poll::Ready(Err(e)) => {
                        error!(
                            "Read error on wrapped_stream (named pipe): {:?}, full error: {:?}",
                            e.kind(),
                            e
                        );
                        break Poll::Ready(Err(e));
                    }
                    Poll::Pending => {
                        break Poll::Pending;
                    }
                    Poll::Ready(Ok(())) => {
                        debug!("Read bytes read {:?}", read_buffer.filled().len());
                        if read_buffer.filled().is_empty() {
                            if self.bytes_of_packet_header_read > 0 {
                                let message = format!(
                                    "EOF while reading TDS TLS handshake header ({} of {} bytes read)",
                                    self.bytes_of_packet_header_read,
                                    PacketWriter::PACKET_HEADER_SIZE
                                );
                                error!("TLS handshake: {message}");
                                break Poll::Ready(Err(std::io::Error::new(
                                    std::io::ErrorKind::UnexpectedEof,
                                    message,
                                )));
                            }
                            // Clean EOF at a packet boundary.
                            error!("Got EOF reading header");
                            break Poll::Ready(Ok(()));
                        } else if read_buffer.remaining() > 0 {
                            // Keep the bytes read so far; the rest of the header follows in this
                            // call or, after Pending, in a later one.
                            self.bytes_of_packet_header_read += read_buffer.filled().len();
                            debug!("Header bytes read {:?}", self.bytes_of_packet_header_read);
                            continue;
                        } else {
                            // The whole header should have been read exactly.
                            debug!("Header fully read");
                            assert_eq!(
                                read_buffer.filled().len() + self.bytes_of_packet_header_read,
                                PacketWriter::PACKET_HEADER_SIZE
                            );

                            // Got the whole packet header. Reset the packet header byte read counter.
                            self.bytes_of_packet_header_read = 0;

                            // MS-TDS 2.2.3.1.3: Length counts the 8-byte header itself.
                            let packet_length = usize::from(BigEndian::read_u16(
                                &packet_header_receive_bytes[2..4],
                            ));
                            let Some(payload_length) =
                                packet_length.checked_sub(PacketWriter::PACKET_HEADER_SIZE)
                            else {
                                let message = format!(
                                    "Invalid TDS packet length {}: must be at least {} bytes (header size)",
                                    packet_length,
                                    PacketWriter::PACKET_HEADER_SIZE
                                );
                                error!("TLS handshake: {message}");
                                break Poll::Ready(Err(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    crate::error::Error::ProtocolError(message),
                                )));
                            };
                            if payload_length == 0 {
                                // No TLS bytes, but not the end of the stream either.
                                continue;
                            }

                            // Store the payload size for possibly subsequent calls.
                            self.remaining_read_packet_payload_length = payload_length;

                            // Also return ownership of the packet header buffer so that it can be used for the next packet.
                            self.packet_header_receive_bytes = Some(packet_header_receive_bytes);
                            break self.as_mut().read_requested(cx, buf);
                        }
                    }
                }
            };

            self.packet_header_receive_bytes = Some(packet_header_receive_bytes);
            external_res
        }
    }
}

impl<S: Stream> AsyncWrite for TlsOverTdsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, Error>> {
        debug!("poll_write() called.");
        if self.has_completed_tls_handshake {
            AsyncWrite::poll_write(Pin::new(&mut self.wrapped_stream), cx, buf)
        } else {
            debug!("poll_write() calling poll_write_vectored() internally");
            AsyncWrite::poll_write_vectored(Pin::new(&mut self), cx, &[IoSlice::new(buf)])
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        debug!("poll_flush() called.");
        AsyncWrite::poll_flush(Pin::new(&mut self.wrapped_stream), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        debug!("poll_shutdown() called");
        AsyncWrite::poll_shutdown(Pin::new(&mut self.wrapped_stream), cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<Result<usize, Error>> {
        debug!("poll_write_vectored() called");
        if self.has_completed_tls_handshake {
            AsyncWrite::poll_write_vectored(Pin::new(&mut self.wrapped_stream), cx, bufs)
        } else {
            // This is a loop because we have to keep writing to the internal stream until
            // at least one payload byte is written or the payload stream returns pending.
            if self.write_state.is_none() {
                self.write_state = Some(ActiveWriteState::new());
            }

            let payload_len = bufs.iter().map(|b| b.len()).sum::<usize>();
            let mut write_state = match self.write_state.take() {
                Some(write_state) => write_state,
                None => {
                    return Poll::Ready(Err(std::io::Error::other("TLS write state missing")));
                }
            };
            let mut packet_write_buffer = match self.packet_write_buffer.take() {
                Some(packet_write_buffer) => packet_write_buffer,
                None => {
                    self.write_state = Some(write_state);
                    return Poll::Ready(Err(std::io::Error::other(
                        "TLS packet write buffer missing",
                    )));
                }
            };
            let external_res = loop {
                // The supplied buffer needs to be wrapped in TDS packets and may need to be split
                // across multiple packets (so multiple writes).
                let needs_new_packet = write_state.current_packet_bytes_remaining == 0;
                if needs_new_packet {
                    write_state.start_next_packet(payload_len);
                    write_state.setup_prelogin_packet_header(&mut packet_write_buffer);
                }

                let needs_to_send_header = write_state.header_bytes_remaining > 0;

                // Use poll_write_vectored to avoid having to manually concatenate buffers. If the stream
                // is optimized for this (eg stream.is_write_vectored returns true), this will zero-copy
                // each buffer. If not, it will internally concatenate buffers for us.
                // Note that poll_write_vectored writes atomically. It is not allowed to partially write and then return Pending/Error.
                let mut slices = Vec::new();
                if needs_to_send_header {
                    let header_start_pos =
                        PacketWriter::PACKET_HEADER_SIZE - write_state.header_bytes_remaining;
                    slices.push(IoSlice::new(&packet_write_buffer[header_start_pos..]));
                    slices.append(&mut Vec::from(bufs));
                } else {
                    // Find the correct position within the series of buffers to resume from.
                    let mut payload_starting_offset = write_state.last_payload_written;
                    for buf in bufs {
                        if payload_starting_offset > buf.len() {
                            // Skip over buf. It was fully consumed.
                            payload_starting_offset -= buf.len();
                        } else {
                            // This buf is partially written. Start from the remaining offset.
                            slices.push(IoSlice::new(&buf[payload_starting_offset..]));
                            // By setting this to zero, all subsequent buffers are fully added to the
                            // write request.
                            payload_starting_offset = 0;
                        }
                    }
                }

                // For named pipes in Message mode, vectored I/O may write header and body separately,
                // causing the 8-byte TDS header to be treated as a complete message, which makes
                // SQL Server close the pipe. Solution: Always flatten multiple slices into a single
                // buffer during TLS handshake to ensure atomic writes.
                let internal_result = if slices.len() > 1 {
                    // Flatten all slices into a single buffer for atomic write
                    let total_len: usize = slices.iter().map(|s| s.len()).sum();
                    let mut flattened = Vec::with_capacity(total_len);
                    for slice in &slices {
                        flattened.extend_from_slice(slice);
                    }
                    debug!(
                        "Flattening {} slices into single buffer of {} bytes for atomic write",
                        slices.len(),
                        total_len
                    );
                    // Write the flattened buffer as a single atomic write
                    AsyncWrite::poll_write(Pin::new(&mut self.wrapped_stream), cx, &flattened)
                } else {
                    AsyncWrite::poll_write_vectored(Pin::new(&mut self.wrapped_stream), cx, &slices)
                };

                match internal_result {
                    Poll::Pending => {
                        debug!("Write pending.");
                        break Poll::Pending;
                    }
                    Poll::Ready(Err(e)) => {
                        error!("Write error {:?}", e.kind());
                        break Poll::Ready(Err(e));
                    }
                    Poll::Ready(Ok(bytes_written)) => {
                        debug!("Bytes written {:?}", bytes_written);
                        // Log first few bytes for debugging TLS handshake
                        if !slices.is_empty() && !slices[0].is_empty() {
                            let preview = &slices[0][..std::cmp::min(16, slices[0].len())];
                            debug!("Write data preview (first 16 bytes): {:02X?}", preview);
                        }
                        if bytes_written == 0 {
                            // Notify EOF to caller.
                            error!("EOF on write.");
                            break Poll::Ready(Ok(bytes_written));
                        }

                        let payload_bytes_written = write_state.on_successful_write(bytes_written);
                        if payload_bytes_written == 0 {
                            // Only header bytes got written. Don't tell the caller 0 got written for
                            // the payload because they'll think they got an EOF.
                            // Continue the loop to retry writing.
                            continue;
                        } else {
                            break Poll::Ready(Ok(payload_bytes_written));
                        }
                    }
                };
            };

            self.write_state = Some(write_state);
            self.packet_write_buffer = Some(packet_write_buffer);
            external_res
        }
    }

    fn is_write_vectored(&self) -> bool {
        // Check if the underlying stream supports vectored writes
        // For named pipes on Windows, vectored writes may not work correctly
        // with TLS handshake, so delegate to the wrapped stream's capability
        debug!("is_write_vectored called");
        self.wrapped_stream.is_write_vectored()
    }
}

impl<S: Stream> Stream for TlsOverTdsStream<S> {
    fn tls_handshake_starting(&mut self) {
        self.has_completed_tls_handshake = false;
        self.wrapped_stream.tls_handshake_starting();
    }

    fn tls_handshake_completed(&mut self) {
        self.has_completed_tls_handshake = true;
        self.wrapped_stream.tls_handshake_completed();
    }

    fn is_connection_dead(&self) -> bool {
        self.wrapped_stream.is_connection_dead()
    }

    fn delimits_writes(&self) -> bool {
        self.wrapped_stream.delimits_writes()
    }

    fn enter_blocking_io(&mut self) -> std::io::Result<bool> {
        self.wrapped_stream.enter_blocking_io()
    }
}

#[cfg(target_os = "macos")]
impl Stream for BufferedTdsStream {
    fn tls_handshake_starting(&mut self) {
        self.is_executing_tls_handshake = true;
        self.tls_over_tds_stream.tls_handshake_starting();
    }

    fn tls_handshake_completed(&mut self) {
        self.is_executing_tls_handshake = false;
        self.tls_over_tds_stream.tls_handshake_completed();
    }

    fn is_connection_dead(&self) -> bool {
        self.tls_over_tds_stream.is_connection_dead()
    }

    fn delimits_writes(&self) -> bool {
        self.tls_over_tds_stream.delimits_writes()
    }

    fn enter_blocking_io(&mut self) -> std::io::Result<bool> {
        self.tls_over_tds_stream.enter_blocking_io()
    }
}

#[cfg(target_os = "macos")]
pub(crate) struct BufferedTdsStream {
    buffer: Option<Vec<u8>>,
    tls_over_tds_stream: TlsOverTdsStream<Box<dyn Stream>>,
    is_executing_tls_handshake: bool,
    buffer_pos: usize,
}

#[cfg(target_os = "macos")]
impl BufferedTdsStream {
    pub(crate) fn new(tls_over_tds_stream: TlsOverTdsStream<Box<dyn Stream>>) -> Self {
        BufferedTdsStream {
            buffer: Some(Vec::with_capacity(
                ActiveWriteState::MAX_PACKET_SIZE_WITHOUT_HEADER,
            )),
            tls_over_tds_stream,
            is_executing_tls_handshake: false,
            buffer_pos: 0,
        }
    }

    fn flush_buffered(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if !self.buffer.as_ref().unwrap().is_empty() {
            let mut payload = self.buffer.take();

            let res = loop {
                match AsyncWrite::poll_write(
                    Pin::new(&mut self.tls_over_tds_stream),
                    cx,
                    &payload.as_ref().unwrap()[0..],
                ) {
                    Poll::Pending => break Poll::Pending,
                    Poll::Ready(Err(e)) => break Poll::Ready(Err(e)),
                    Poll::Ready(Ok(0)) => {
                        break Poll::Ready(Err(std::io::Error::new(
                            ErrorKind::UnexpectedEof,
                            "eof",
                        )));
                    }
                    Poll::Ready(Ok(bytes_written)) => {
                        self.buffer_pos += bytes_written;
                        if self.buffer_pos == payload.as_ref().unwrap().len() {
                            payload.as_mut().unwrap().clear();
                            self.buffer_pos = 0;
                            break Poll::Ready(Ok(()));
                        } else {
                            continue;
                        }
                    }
                }
            };
            self.buffer = payload.take();
            res
        } else {
            Poll::Ready(Ok(()))
        }
    }
}

#[cfg(target_os = "macos")]
impl AsyncRead for BufferedTdsStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if !self.is_executing_tls_handshake {
            AsyncRead::poll_read(Pin::new(&mut self.tls_over_tds_stream), cx, buf)
        } else {
            match Self::flush_buffered(Pin::new(&mut self), cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {
                    AsyncRead::poll_read(Pin::new(&mut self.tls_over_tds_stream), cx, buf)
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl AsyncWrite for BufferedTdsStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, Error>> {
        if !self.is_executing_tls_handshake {
            AsyncWrite::poll_write(Pin::new(&mut self.tls_over_tds_stream), cx, buf)
        } else {
            let _ = Write::write(&mut self.buffer.as_mut().unwrap(), buf);
            Poll::Ready(Ok(buf.len()))
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        if !self.is_executing_tls_handshake {
            AsyncWrite::poll_flush(Pin::new(&mut self.tls_over_tds_stream), cx)
        } else {
            // During TLS handshake, suppress flushes. Security.framework calls
            // write+flush for each TLS record (ClientKeyExchange, ChangeCipherSpec,
            // Finished), but SQL Server expects the entire client flight as a single
            // TDS message. Deferring the flush to poll_read (via flush_buffered)
            // batches all records into one TDS packet.
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.tls_over_tds_stream), cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<Result<usize, Error>> {
        if !self.is_executing_tls_handshake {
            AsyncWrite::poll_write_vectored(Pin::new(&mut self.tls_over_tds_stream), cx, bufs)
        } else {
            let write_res = Write::write_vectored(&mut self.buffer.as_mut().unwrap(), bufs);
            Poll::Ready(write_res)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    fn default_options() -> EncryptionOptions {
        EncryptionOptions {
            mode: EncryptionSetting::Required,
            trust_server_certificate: false,
            host_name_in_cert: None,
            server_certificate: None,
        }
    }

    #[test]
    fn login_only_skips_cert_validation() {
        let opts = default_options();
        let config =
            SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::LoginOnly);
        assert!(config.accept_invalid_certs);
        assert!(!config.accept_invalid_hostnames);
        assert!(!config.use_alpn);
    }

    #[test]
    fn login_only_skips_cert_validation_even_with_trust_false() {
        let mut opts = default_options();
        opts.trust_server_certificate = false;
        opts.mode = EncryptionSetting::PreferOff;
        let config =
            SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::LoginOnly);
        assert!(config.accept_invalid_certs);
        assert!(!config.use_alpn);
    }

    #[test]
    fn mandatory_without_trust_enforces_validation() {
        let opts = default_options();
        let config =
            SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::Mandatory);
        assert!(!config.accept_invalid_certs);
        assert!(!config.accept_invalid_hostnames);
        assert!(!config.use_alpn);
    }

    #[test]
    fn mandatory_with_trust_skips_cert_validation() {
        let mut opts = default_options();
        opts.trust_server_certificate = true;
        let config =
            SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::Mandatory);
        assert!(config.accept_invalid_certs);
        assert!(!config.accept_invalid_hostnames);
        assert!(!config.use_alpn);
    }

    #[test]
    fn strict_ignores_trust_server_certificate() {
        let mut opts = default_options();
        opts.mode = EncryptionSetting::Strict;
        opts.trust_server_certificate = true;
        let config = SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::Strict);
        assert!(!config.accept_invalid_certs);
        assert!(!config.accept_invalid_hostnames);
        assert!(config.use_alpn);
    }

    #[test]
    fn server_certificate_enables_pinning_mode() {
        let mut opts = default_options();
        opts.server_certificate = Some("cert.pem".into());
        let config =
            SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::Mandatory);
        assert!(config.accept_invalid_certs);
        assert!(config.accept_invalid_hostnames);
        assert!(!config.use_alpn);
    }

    #[test]
    fn server_certificate_takes_precedence_over_login_only() {
        let mut opts = default_options();
        opts.server_certificate = Some("cert.pem".into());
        let config =
            SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::LoginOnly);
        assert!(config.accept_invalid_certs);
        assert!(config.accept_invalid_hostnames);
        assert!(!config.use_alpn);
    }

    #[test]
    fn no_encryption_enforces_validation() {
        let opts = default_options();
        let config =
            SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::NoEncryption);
        assert!(!config.accept_invalid_certs);
        assert!(!config.accept_invalid_hostnames);
        assert!(!config.use_alpn);
    }

    #[test]
    fn strict_enables_alpn() {
        let opts = default_options();
        let config = SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::Strict);
        assert!(config.use_alpn);
    }

    #[test]
    fn non_strict_modes_disable_alpn() {
        let opts = default_options();
        for mode in [
            NegotiatedEncryptionSetting::Mandatory,
            NegotiatedEncryptionSetting::LoginOnly,
            NegotiatedEncryptionSetting::NoEncryption,
        ] {
            let config = SslHandler::resolve_tls_validation(&opts, mode);
            assert!(!config.use_alpn, "use_alpn should be false for {:?}", mode);
        }
    }

    #[test]
    fn strict_with_server_certificate_enables_alpn() {
        let mut opts = default_options();
        opts.server_certificate = Some("cert.pem".into());
        let config = SslHandler::resolve_tls_validation(&opts, NegotiatedEncryptionSetting::Strict);
        assert!(config.use_alpn);
        assert!(config.accept_invalid_certs);
        assert!(config.accept_invalid_hostnames);
    }

    /// A TDS 7.x handshake stream whose peer sent `wire` and then closed.
    async fn handshake_stream_after(wire: &[u8]) -> TlsOverTdsStream<DuplexStream> {
        let (client, mut peer) = duplex(64);
        peer.write_all(wire).await.unwrap();
        let mut stream = TlsOverTdsStream::new(client);
        stream.tls_handshake_starting();
        stream
    }

    /// MS-TDS 2.2.3.1.3: Length counts the 8-byte header, so a shorter Length is malformed.
    #[tokio::test]
    async fn handshake_read_rejects_length_shorter_than_header() {
        for (header, length) in [
            ([0x12, 0x01, 0x00, 0x04, 0x00, 0x00, 0x01, 0x00], 4),
            ([0x12, 0x01, 0x00, 0x07, 0x00, 0x00, 0x01, 0x00], 7),
        ] {
            let mut stream = handshake_stream_after(&header).await;

            let error = stream
                .read(&mut [0; 32])
                .await
                .expect_err("a Length below the header size must fail the read");

            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            let expected = format!(
                "Invalid TDS packet length {length}: must be at least 8 bytes (header size)"
            );
            assert!(
                matches!(
                    error.get_ref().and_then(|e| e.downcast_ref::<crate::error::Error>()),
                    Some(crate::error::Error::ProtocolError(message)) if *message == expected
                ),
                "Length {length}: {error:?}"
            );
        }
    }

    /// MS-TDS 2.2.3.1.3: Length 8 is a header with an empty payload, not the end of the stream.
    #[tokio::test]
    async fn handshake_read_skips_packet_with_empty_payload() {
        let mut stream = handshake_stream_after(&[
            0x12, 0x01, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00, // Length 8
            0x12, 0x01, 0x00, 0x0B, 0x00, 0x00, 0x02, 0x00, 0x16, 0x03, 0x03,
        ])
        .await;

        let mut tls_bytes = [0; 32];
        let read = stream.read(&mut tls_bytes).await.unwrap();

        assert_eq!(tls_bytes[..read], [0x16, 0x03, 0x03]);
    }

    const HANDSHAKE_PACKET: [u8; 11] = [
        0x12, 0x01, 0x00, 0x0B, 0x00, 0x00, 0x01, 0x00, 0x16, 0x03, 0x03,
    ];

    /// Reads the TLS bytes of `wire`, which the peer writes in two parts split at `split`. The
    /// second part follows only once the stream is waiting for it, as with TCP segments.
    async fn read_split_handshake(wire: &[u8], split: usize) -> Vec<u8> {
        let (client, mut peer) = duplex(64);
        let mut stream = TlsOverTdsStream::new(client);
        stream.tls_handshake_starting();
        let mut tls_bytes = Vec::new();
        let mut buf = [0; 32];

        peer.write_all(&wire[..split]).await.unwrap();
        loop {
            let mut read_buf = ReadBuf::new(&mut buf);
            let polled = std::future::poll_fn(|cx| {
                Poll::Ready(Pin::new(&mut stream).poll_read(cx, &mut read_buf))
            })
            .await;
            match polled {
                Poll::Pending => break,
                Poll::Ready(result) => {
                    result.unwrap();
                    assert!(!read_buf.filled().is_empty(), "EOF before the second part");
                    tls_bytes.extend_from_slice(read_buf.filled());
                }
            }
        }

        peer.write_all(&wire[split..]).await.unwrap();
        drop(peer);
        loop {
            let read = stream.read(&mut buf).await.unwrap();
            if read == 0 {
                return tls_bytes;
            }
            tls_bytes.extend_from_slice(&buf[..read]);
        }
    }

    /// MS-TDS 2.2.3.1: the 8-byte header can arrive over several reads; reading resumes after
    /// the header bytes already received.
    #[tokio::test]
    async fn handshake_read_resumes_a_header_split_across_reads() {
        for split in 1..PacketWriter::PACKET_HEADER_SIZE {
            assert_eq!(
                read_split_handshake(&HANDSHAKE_PACKET, split).await,
                [0x16, 0x03, 0x03],
                "header split after {split} bytes"
            );
        }
    }

    /// The payload after a whole header can arrive over several reads too.
    #[tokio::test]
    async fn handshake_read_resumes_a_payload_split_across_reads() {
        for split in PacketWriter::PACKET_HEADER_SIZE..HANDSHAKE_PACKET.len() {
            assert_eq!(
                read_split_handshake(&HANDSHAKE_PACKET, split).await,
                [0x16, 0x03, 0x03],
                "packet split after {split} bytes"
            );
        }
    }

    /// `read_to_end` passes a `ReadBuf` whose unfilled part is uninitialized.
    #[tokio::test]
    async fn handshake_read_fills_an_uninitialized_buffer() {
        let mut stream = handshake_stream_after(&HANDSHAKE_PACKET).await;

        let mut tls_bytes = Vec::new();
        stream.read_to_end(&mut tls_bytes).await.unwrap();

        assert_eq!(tls_bytes, [0x16, 0x03, 0x03]);
    }

    const EMPTY_HANDSHAKE_PACKET: [u8; 8] = [0x12, 0x01, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00];

    /// MS-TDS 2.2.3.1: closing the stream after partial header bytes must fail with UnexpectedEof
    /// rather than reporting clean EOF.
    #[tokio::test]
    async fn handshake_read_rejects_eof_mid_header() {
        for partial_len in 1..PacketWriter::PACKET_HEADER_SIZE {
            // Immediate EOF after partial header.
            let mut stream = handshake_stream_after(&HANDSHAKE_PACKET[..partial_len]).await;
            let error = stream
                .read(&mut [0; 32])
                .await
                .expect_err("EOF mid-header must fail");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof,
                "immediate EOF after {partial_len} header bytes: {error:?}"
            );

            // EOF after Pending between partial header and peer close.
            let (client, mut peer) = duplex(64);
            let mut stream = TlsOverTdsStream::new(client);
            stream.tls_handshake_starting();
            peer.write_all(&HANDSHAKE_PACKET[..partial_len])
                .await
                .unwrap();
            let mut buf = [0; 32];
            let mut read_buf = ReadBuf::new(&mut buf);
            let polled = std::future::poll_fn(|cx| {
                Poll::Ready(Pin::new(&mut stream).poll_read(cx, &mut read_buf))
            })
            .await;
            assert!(
                matches!(polled, Poll::Pending),
                "expected Pending after {partial_len} header bytes"
            );
            drop(peer);
            let error = stream
                .read(&mut buf)
                .await
                .expect_err("EOF after Pending mid-header must fail");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof,
                "EOF after Pending at {partial_len} header bytes: {error:?}"
            );

            // Header-only Length == 8 packet followed by a truncated second header.
            let mut after_empty = EMPTY_HANDSHAKE_PACKET.to_vec();
            after_empty.extend_from_slice(&HANDSHAKE_PACKET[..partial_len]);
            let mut stream = handshake_stream_after(&after_empty).await;
            let error = stream
                .read(&mut [0; 32])
                .await
                .expect_err("EOF mid-header after empty packet must fail");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof,
                "EOF after empty packet + {partial_len} header bytes: {error:?}"
            );
        }
    }

    /// MS-TDS 2.2.3.1.3: closing the stream before all declared payload bytes arrive must fail
    /// with UnexpectedEof instead of silently truncating the packet.
    #[tokio::test]
    async fn handshake_read_rejects_eof_mid_payload() {
        // Header with 0 of 3 payload bytes before EOF.
        let mut stream = handshake_stream_after(&HANDSHAKE_PACKET[..8]).await;
        let error = stream
            .read(&mut [0; 32])
            .await
            .expect_err("EOF with 0 of 3 payload bytes must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);

        // Partial payload (1 and 2 of 3 bytes) via read_to_end must fail rather than truncate.
        for truncated_len in (PacketWriter::PACKET_HEADER_SIZE + 1)..HANDSHAKE_PACKET.len() {
            let mut stream = handshake_stream_after(&HANDSHAKE_PACKET[..truncated_len]).await;
            let mut tls_bytes = Vec::new();
            let error = stream
                .read_to_end(&mut tls_bytes)
                .await
                .expect_err("read_to_end on truncated payload must fail");
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof,
                "truncated packet of {truncated_len} bytes: {error:?}"
            );
        }

        // Header-only Length == 8 packet followed by a truncated payload.
        let mut after_empty = EMPTY_HANDSHAKE_PACKET.to_vec();
        after_empty.extend_from_slice(&HANDSHAKE_PACKET[..9]);
        let mut stream = handshake_stream_after(&after_empty).await;
        let mut tls_bytes = Vec::new();
        let error = stream
            .read_to_end(&mut tls_bytes)
            .await
            .expect_err("EOF mid-payload after empty packet must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);

        // A zero-capacity read mid-payload must return Ok(0), not a false UnexpectedEof.
        let mut stream = handshake_stream_after(&HANDSHAKE_PACKET).await;
        let mut one = [0; 1];
        assert_eq!(stream.read(&mut one).await.unwrap(), 1);
        assert_eq!(stream.read(&mut []).await.unwrap(), 0);
        let mut rest = [0; 2];
        stream.read_exact(&mut rest).await.unwrap();
        assert_eq!([one[0], rest[0], rest[1]], [0x16, 0x03, 0x03]);
    }

    /// Clean EOF (Ok(0)) is preserved strictly at a packet boundary, including after a complete
    /// header-only (Length == 8) packet.
    #[tokio::test]
    async fn handshake_read_returns_clean_eof_at_packet_boundary() {
        // Immediate EOF before any header.
        let mut stream = handshake_stream_after(&[]).await;
        assert_eq!(stream.read(&mut [0; 32]).await.unwrap(), 0);

        // EOF after a complete packet.
        let mut stream = handshake_stream_after(&HANDSHAKE_PACKET).await;
        let mut buf = [0; 32];
        let n = stream.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &[0x16, 0x03, 0x03]);
        assert_eq!(stream.read(&mut buf).await.unwrap(), 0);

        // EOF immediately after a complete header-only (Length == 8) packet.
        let mut stream = handshake_stream_after(&EMPTY_HANDSHAKE_PACKET).await;
        assert_eq!(stream.read(&mut [0; 32]).await.unwrap(), 0);
    }

    /// Stream yielding one byte per `poll_read`, optionally returning `Pending` (after waking)
    /// before each byte to exercise multi-chunk resumption across `Pending` boundaries too.
    struct OneBytePerRead {
        bytes: std::collections::VecDeque<u8>,
        pending_before_byte: bool,
        yield_pending: bool,
    }

    impl OneBytePerRead {
        fn ready(bytes: Vec<u8>) -> Self {
            Self {
                bytes: bytes.into(),
                pending_before_byte: false,
                yield_pending: false,
            }
        }

        fn with_pending(bytes: Vec<u8>) -> Self {
            Self {
                bytes: bytes.into(),
                pending_before_byte: true,
                yield_pending: true,
            }
        }
    }

    impl AsyncRead for OneBytePerRead {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.pending_before_byte && self.yield_pending {
                self.yield_pending = false;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.yield_pending = self.pending_before_byte;
            if let Some(byte) = self.bytes.pop_front() {
                buf.put_slice(&[byte]);
            }
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for OneBytePerRead {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            b: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(b.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Stream for OneBytePerRead {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    /// MS-TDS 2.2.3.1: headers and payloads arriving one byte per read across consecutive packets
    /// (including a header-only Length == 8 packet) must accumulate offsets, reset between packets,
    /// and not return `Pending` while the inner stream is ready.
    #[tokio::test]
    async fn handshake_read_reassembles_a_header_from_one_byte_reads() {
        let second_packet: [u8; 12] = [
            0x12, 0x01, 0x00, 0x0C, 0x00, 0x00, 0x02, 0x00, 0x14, 0x03, 0x03, 0x01,
        ];
        let wire = [
            &HANDSHAKE_PACKET[..],
            &EMPTY_HANDSHAKE_PACKET[..],
            &second_packet[..],
        ]
        .concat();
        let expected = [0x16, 0x03, 0x03, 0x14, 0x03, 0x03, 0x01];

        for (label, inner) in [
            ("ready", OneBytePerRead::ready(wire.clone())),
            ("pending", OneBytePerRead::with_pending(wire)),
        ] {
            let mut stream = TlsOverTdsStream::new(inner);
            stream.tls_handshake_starting();

            let mut tls_bytes = Vec::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                stream.read_to_end(&mut tls_bytes),
            )
            .await
            .unwrap_or_else(|_| panic!("{label}: 1-byte handshake read stalled"))
            .unwrap();

            assert_eq!(tls_bytes, expected, "{label} 1-byte stream");
        }
    }
}
