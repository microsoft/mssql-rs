// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Where a Docker Engine API listens, and how that is written.
//!
//! The spelling is Docker's, the one `DOCKER_HOST` and `docker context` use:
//! `unix:///var/run/docker.sock`, `npipe:////./pipe/docker_engine` and
//! `tcp://127.0.0.1:2375`.

use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;

/// The folder Windows keeps named pipes in, as the text after `npipe://`
/// writes it once its leading slashes are gone.
const PIPE_FOLDER: &str = "./pipe/";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Endpoint {
    /// A Unix domain socket.
    Unix(PathBuf),
    /// A Windows named pipe, by its name after `\\.\pipe\`.
    NamedPipe(String),
    /// A TCP port of this computer.
    Tcp { host: String, port: u16 },
}

/// Why an address cannot be used.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EndpointError {
    #[error("the address is empty")]
    Empty,

    #[error("`{0}` is not written as unix:///path, npipe:////./pipe/name or tcp://host:port")]
    Malformed(String),

    #[error("`{0}://` addresses are not supported")]
    UnsupportedScheme(String),

    /// sqlcmd connects to the port the container publishes on this computer,
    /// which is not where a remote engine publishes it.
    #[error(
        "`{0}` is not on this computer; sqlcmd only drives a container runtime it runs next to"
    )]
    NotLocal(String),
}

impl Endpoint {
    /// Reads an address written as Docker writes it. A bare socket path or pipe
    /// path is taken as well, which is what a person types.
    pub fn parse(address: &str) -> Result<Self, EndpointError> {
        let address = address.trim();
        if address.is_empty() {
            return Err(EndpointError::Empty);
        }
        if let Some((scheme, rest)) = address.split_once("://") {
            return match scheme.to_ascii_lowercase().as_str() {
                "unix" => Self::unix(rest, address),
                "npipe" => Self::pipe(rest, address),
                "tcp" | "http" => Self::tcp(rest, address),
                other => Err(EndpointError::UnsupportedScheme(other.to_string())),
            };
        }
        if address.starts_with('/') && !address.starts_with("//./") {
            return Self::unix(address, address);
        }
        Self::pipe(address, address)
    }

    /// What makes two spellings of an address one runtime: the same text for
    /// every way of writing it. Windows does not tell the pipes `Docker` and
    /// `docker` apart, nor does DNS the hosts `Localhost` and `localhost`.
    pub fn identity(&self) -> String {
        match self {
            Self::Unix(path) => format!("unix:{}", path.display()),
            Self::NamedPipe(name) => format!("npipe:{}", name.to_ascii_lowercase()),
            Self::Tcp { host, port } => format!("tcp:{}:{port}", host.to_ascii_lowercase()),
        }
    }

    fn unix(path: &str, whole: &str) -> Result<Self, EndpointError> {
        if !path.starts_with('/') || path.len() < 2 {
            return Err(EndpointError::Malformed(whole.to_string()));
        }
        Ok(Self::Unix(PathBuf::from(path)))
    }

    /// `rest` is `//./pipe/name` (after `npipe:`) or `./pipe/name` (after
    /// `npipe://`), written with either kind of slash.
    fn pipe(rest: &str, whole: &str) -> Result<Self, EndpointError> {
        let slashed = rest.replace('\\', "/");
        let folder_and_name = slashed.trim_start_matches('/');
        let name = folder_and_name
            .get(..PIPE_FOLDER.len())
            .filter(|folder| folder.eq_ignore_ascii_case(PIPE_FOLDER))
            .map(|_| &folder_and_name[PIPE_FOLDER.len()..])
            .filter(|name| !name.is_empty() && !name.contains('/'))
            .ok_or_else(|| EndpointError::Malformed(whole.to_string()))?;
        Ok(Self::NamedPipe(name.to_string()))
    }

    fn tcp(rest: &str, whole: &str) -> Result<Self, EndpointError> {
        let rest = rest.trim_end_matches('/');
        let (host, port) = rest
            .rsplit_once(':')
            .ok_or_else(|| EndpointError::Malformed(whole.to_string()))?;
        let port: u16 = port
            .parse()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| EndpointError::Malformed(whole.to_string()))?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if !is_loopback(host) {
            return Err(EndpointError::NotLocal(host.to_string()));
        }
        Ok(Self::Tcp {
            host: host.to_string(),
            port,
        })
    }
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// The canonical spelling, which parses back to the same endpoint.
impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "unix://{}", path.display()),
            Self::NamedPipe(name) => write!(f, "npipe:////./pipe/{name}"),
            Self::Tcp { host, port } if host.contains(':') => write!(f, "tcp://[{host}]:{port}"),
            Self::Tcp { host, port } => write!(f, "tcp://{host}:{port}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_addresses_docker_writes() {
        assert_eq!(
            Endpoint::parse("unix:///var/run/docker.sock").unwrap(),
            Endpoint::Unix("/var/run/docker.sock".into())
        );
        assert_eq!(
            Endpoint::parse("npipe:////./pipe/docker_engine").unwrap(),
            Endpoint::NamedPipe("docker_engine".into())
        );
        assert_eq!(
            Endpoint::parse("npipe://./pipe/podman-machine-default").unwrap(),
            Endpoint::NamedPipe("podman-machine-default".into())
        );
        assert_eq!(
            Endpoint::parse("tcp://127.0.0.1:2375").unwrap(),
            Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port: 2375
            }
        );
    }

    #[test]
    fn takes_the_bare_paths_a_person_types() {
        assert_eq!(
            Endpoint::parse("/run/user/1000/podman/podman.sock").unwrap(),
            Endpoint::Unix("/run/user/1000/podman/podman.sock".into())
        );
        assert_eq!(
            Endpoint::parse(r"\\.\pipe\docker_engine").unwrap(),
            Endpoint::NamedPipe("docker_engine".into())
        );
        assert_eq!(
            Endpoint::parse("//./pipe/docker_engine").unwrap(),
            Endpoint::NamedPipe("docker_engine".into())
        );
    }

    #[test]
    fn the_scheme_and_the_pipe_folder_ignore_case() {
        assert_eq!(
            Endpoint::parse("NPIPE:////./PIPE/Docker").unwrap(),
            Endpoint::NamedPipe("Docker".into())
        );
    }

    #[test]
    fn spellings_of_one_address_have_one_identity() {
        let identity = |address: &str| Endpoint::parse(address).unwrap().identity();
        assert_eq!(
            identity("npipe:////./pipe/Docker_Engine"),
            identity(r"\\.\pipe\docker_engine")
        );
        assert_eq!(
            identity("unix:///run/docker.sock"),
            identity("/run/docker.sock")
        );
        assert_eq!(
            identity("tcp://LOCALHOST:2375"),
            identity("http://localhost:2375/")
        );
        // Different places are different runtimes, whatever they are called.
        assert_ne!(
            identity("unix:///run/docker.sock"),
            identity("unix:///run/user/1000/docker.sock")
        );
        assert_ne!(
            identity("tcp://127.0.0.1:2375"),
            identity("tcp://127.0.0.1:2376")
        );
        assert_ne!(identity("unix:///x/pipe"), identity("npipe:////./pipe/x"));
    }

    #[test]
    fn display_parses_back_to_the_same_endpoint() {
        for address in [
            "unix:///var/run/docker.sock",
            "npipe:////./pipe/docker_engine",
            "tcp://localhost:2375",
            "tcp://[::1]:2375",
        ] {
            let endpoint = Endpoint::parse(address).unwrap();
            assert_eq!(endpoint.to_string(), address);
            assert_eq!(Endpoint::parse(&endpoint.to_string()).unwrap(), endpoint);
        }
    }

    #[test]
    fn a_port_on_another_computer_is_refused() {
        assert_eq!(
            Endpoint::parse("tcp://192.168.1.5:2375"),
            Err(EndpointError::NotLocal("192.168.1.5".into()))
        );
        assert_eq!(
            Endpoint::parse("tcp://build.example.com:2375"),
            Err(EndpointError::NotLocal("build.example.com".into()))
        );
    }

    #[test]
    fn other_schemes_are_unsupported() {
        for (address, scheme) in [
            ("ssh://me@host", "ssh"),
            ("https://127.0.0.1:2376", "https"),
        ] {
            assert_eq!(
                Endpoint::parse(address),
                Err(EndpointError::UnsupportedScheme(scheme.into()))
            );
        }
    }

    #[test]
    fn malformed_addresses_are_refused() {
        for address in [
            "docker",
            "unix://relative.sock",
            "unix:///",
            "npipe:////./pipe/",
            "npipe:////./other/x",
            "tcp://127.0.0.1",
            "tcp://127.0.0.1:0",
            "tcp://127.0.0.1:nope",
        ] {
            assert!(
                matches!(Endpoint::parse(address), Err(EndpointError::Malformed(_))),
                "{address}"
            );
        }
        assert_eq!(Endpoint::parse("  "), Err(EndpointError::Empty));
    }
}
