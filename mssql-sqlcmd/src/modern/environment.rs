// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Everything a command reaches outside the process for, so the commands can
//! be run against fakes.

use std::io::{self, BufRead};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use super::sql::SqlConnector;
use crate::container::{Destination, RuntimeCatalog, RuntimeRequest, SelectError, Selected};

/// Whether a file is served at a URL.
pub trait UrlProbe {
    fn exists(&self, url: &str) -> bool;
}

/// Answers a command's question to the user.
pub trait Prompt {
    /// The first word of the next line the user types.
    fn answer(&self) -> io::Result<String>;
}

/// Time, which a command waits on: tests run it on a clock that only moves
/// when told to, so that waiting takes no time in them.
pub trait Clock {
    /// How long since the clock was made. Never goes back.
    fn elapsed(&self) -> Duration;

    fn sleep(&self, pause: Duration);
}

/// The system's clock.
#[derive(Clone, Copy, Debug)]
pub struct SystemClock {
    start: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    fn sleep(&self, pause: Duration) {
        std::thread::sleep(pause);
    }
}

/// Chooses the container runtime a command works with.
pub trait RuntimeResolver {
    /// The runtime names a user may give `--runtime`.
    fn names(&self) -> Vec<String>;

    /// The runtime for a new container, from what the user asked for.
    fn select(&self, request: &RuntimeRequest) -> Result<Selected, SelectError>;

    /// The runtime a container was made in, and no other.
    fn reopen(&self, destination: &Destination) -> Result<Selected, SelectError>;
}

impl RuntimeResolver for RuntimeCatalog {
    fn names(&self) -> Vec<String> {
        RuntimeCatalog::names(self)
    }

    fn select(&self, request: &RuntimeRequest) -> Result<Selected, SelectError> {
        RuntimeCatalog::select(self, request)
    }

    fn reopen(&self, destination: &Destination) -> Result<Selected, SelectError> {
        RuntimeCatalog::reopen(self, destination)
    }
}

pub struct Environment<'a> {
    pub runtimes: &'a dyn RuntimeResolver,
    pub sql: &'a dyn SqlConnector,
    pub web: &'a dyn UrlProbe,
    pub prompt: &'a dyn Prompt,
    /// What waits are measured and paused with.
    pub clock: &'a dyn Clock,
    /// Whether nothing answers on a local TCP port.
    pub is_port_free: &'a dyn Fn(u16) -> bool,
    /// Whether the environment accepts the SQL Server license.
    pub eula_accepted: bool,
    /// The user running sqlcmd, whose name the new SQL Server login gets.
    pub os_user: &'a str,
}

/// Checks with a `HEAD` request.
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpProbe;

impl UrlProbe for HttpProbe {
    fn exists(&self, url: &str) -> bool {
        let client = match reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                tracing::trace!("could not make an HTTP client: {error}");
                return false;
            }
        };
        match client.head(url).send() {
            Ok(response) => {
                tracing::trace!("the backup URL answered with status {}", response.status());
                response.status() == reqwest::StatusCode::OK
            }
            Err(error) => {
                // The URL may carry a signature, which the error repeats.
                tracing::trace!(
                    "the backup URL could not be reached: {}",
                    error.without_url()
                );
                false
            }
        }
    }
}

/// Reads from standard input.
#[derive(Clone, Copy, Debug, Default)]
pub struct StdinPrompt;

impl Prompt for StdinPrompt {
    fn answer(&self) -> io::Result<String> {
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected end of input",
            ));
        }
        first_word(&line)
    }
}

fn first_word(line: &str) -> io::Result<String> {
    line.split_whitespace()
        .next()
        .map(str::to_string)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unexpected newline"))
}

/// Whether nothing answers on `port` of this computer: a connection that
/// fails, within a second, means the port is free to publish a container on.
pub fn is_local_port_free(port: u16) -> bool {
    let Ok(addresses) = ("localhost", port).to_socket_addrs() else {
        return true;
    };
    for address in addresses {
        if TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok() {
            tracing::trace!("Local port {port} is not available");
            return false;
        }
    }
    tracing::trace!("Nothing answers on local port {port}, therefore it is available");
    true
}

/// The name of the user running sqlcmd, from the environment.
pub fn os_user() -> String {
    let variable = if cfg!(windows) { "USERNAME" } else { "USER" };
    std::env::var(variable).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    /// Answers one request with `response` and returns the request's first line.
    fn serve_once(response: &'static str) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/backup.bak", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 2048];
            let read = stream.read(&mut buffer).unwrap();
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&buffer[..read])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        });
        (url, server)
    }

    #[test]
    fn a_file_served_with_200_exists() {
        let (url, server) =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        assert!(HttpProbe.exists(&url));
        assert_eq!(server.join().unwrap(), "HEAD /backup.bak HTTP/1.1");
    }

    #[test]
    fn any_other_answer_means_the_file_is_not_there() {
        let (url, server) =
            serve_once("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        assert!(!HttpProbe.exists(&url));
        server.join().unwrap();
    }

    #[test]
    fn a_server_that_cannot_be_reached_has_no_file() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert!(!HttpProbe.exists(&format!("http://127.0.0.1:{port}/backup.bak")));
    }

    #[test]
    fn the_answer_is_the_first_word_typed() {
        assert_eq!(first_word("  Yes please\n").unwrap(), "Yes");
        assert_eq!(
            first_word("\n").unwrap_err().to_string(),
            "unexpected newline"
        );
    }

    #[test]
    fn a_port_something_listens_on_is_not_free() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!is_local_port_free(port));
        drop(listener);
        assert!(is_local_port_free(port));
    }
}
