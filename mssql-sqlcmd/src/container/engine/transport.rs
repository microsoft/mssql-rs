// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! How the engine API client reaches the engine: one connection per request.
//!
//! [`Transport`] is the seam: the client is written against it, so the tests
//! run it against a scripted engine and a new kind of address needs only
//! another implementation.

use std::io;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};

use super::endpoint::Endpoint;

/// A connection, in either direction.
pub trait Stream: AsyncRead + AsyncWrite + Unpin {}

impl<T: AsyncRead + AsyncWrite + Unpin> Stream for T {}

pub type BoxStream = Box<dyn Stream>;

#[async_trait(?Send)]
pub trait Transport {
    /// Opens a connection to the engine.
    async fn connect(&self) -> io::Result<BoxStream>;

    /// Where the connection goes, as messages name it.
    fn describe(&self) -> String;
}

/// Connects to an [`Endpoint`] through the operating system.
#[derive(Clone, Debug)]
pub struct SystemTransport {
    endpoint: Endpoint,
}

impl SystemTransport {
    pub fn new(endpoint: Endpoint) -> Self {
        Self { endpoint }
    }
}

#[async_trait(?Send)]
impl Transport for SystemTransport {
    async fn connect(&self) -> io::Result<BoxStream> {
        match &self.endpoint {
            #[cfg(unix)]
            Endpoint::Unix(path) => Ok(Box::new(tokio::net::UnixStream::connect(path).await?)),
            #[cfg(windows)]
            Endpoint::NamedPipe(name) => connect_pipe(name).await,
            Endpoint::Tcp { host, port } => Ok(Box::new(
                tokio::net::TcpStream::connect((host.as_str(), *port)).await?,
            )),
            other => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{other} cannot be used on this operating system"),
            )),
        }
    }

    fn describe(&self) -> String {
        self.endpoint.to_string()
    }
}

/// Opens a named pipe, waiting a moment when every instance of it is busy,
/// which is how a pipe server answers while it is between clients.
#[cfg(windows)]
async fn connect_pipe(name: &str) -> io::Result<BoxStream> {
    use std::time::Duration;

    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;
    const ATTEMPTS: u32 = 40;
    const WAIT: Duration = Duration::from_millis(50);

    let path = format!(r"\\.\pipe\{name}");
    let mut attempt = 0;
    loop {
        match ClientOptions::new().open(&path) {
            Ok(client) => return Ok(Box::new(client)),
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempt < ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(WAIT).await;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_that_belongs_to_another_operating_system_is_unsupported() {
        #[cfg(windows)]
        let endpoint = Endpoint::Unix("/var/run/docker.sock".into());
        #[cfg(not(windows))]
        let endpoint = Endpoint::NamedPipe("docker_engine".into());
        let transport = SystemTransport::new(endpoint);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let error = match runtime.block_on(transport.connect()) {
            Ok(_) => panic!("connected"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }

    #[test]
    fn an_endpoint_that_does_not_exist_cannot_be_connected_to() {
        #[cfg(windows)]
        let endpoint = Endpoint::NamedPipe("sqlcmd-test-no-such-pipe".into());
        #[cfg(not(windows))]
        let endpoint = Endpoint::Unix("/nonexistent/sqlcmd-test.sock".into());
        let transport = SystemTransport::new(endpoint);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(runtime.block_on(transport.connect()).is_err());
    }

    #[test]
    fn a_port_that_is_listened_on_is_connected_to() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let transport = SystemTransport::new(Endpoint::Tcp {
            host: "127.0.0.1".into(),
            port,
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(runtime.block_on(transport.connect()).is_ok());
        assert_eq!(transport.describe(), format!("tcp://127.0.0.1:{port}"));
    }
}
