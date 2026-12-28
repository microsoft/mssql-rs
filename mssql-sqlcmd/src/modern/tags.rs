// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `sqlcmd create mssql get-tags`: the versions of an image there are, the
//! SQL Server one unless `--repo` names another.

use super::create::CreateMssql;
use super::error::CommandError;
use super::output::Output;
use crate::container::registry;

/// Prints the tags of the image `options` name, one per line, as a YAML list.
/// go-sqlcmd always lists those of `mssql/server`; here `--registry` and
/// `--repo` are honored, so the tags of another image, such as the Azure SQL
/// one, can be listed.
pub fn get_tags(options: &CreateMssql, out: &mut Output) -> Result<(), CommandError> {
    let tags = registry::list_tags(&registry_url(&options.registry), &options.repo)?;
    let text =
        serde_norway::to_string(&tags).map_err(|error| CommandError::new(error.to_string()))?;
    out.line(&text);
    Ok(())
}

/// The address of the registry `registry` names, which is a host name, with a
/// port when it has one, unless it already says how to be reached.
fn registry_url(registry: &str) -> String {
    if registry.contains("://") {
        registry.to_string()
    } else {
        format!("https://{registry}")
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::super::output::{Verbosity, tests::output};
    use super::super::testing::create_options;
    use super::*;

    #[test]
    fn a_registry_is_reached_over_https_unless_it_says_otherwise() {
        assert_eq!(
            registry_url("mcr.microsoft.com"),
            "https://mcr.microsoft.com"
        );
        assert_eq!(registry_url("localhost:5000"), "https://localhost:5000");
        assert_eq!(
            registry_url("http://localhost:5000"),
            "http://localhost:5000"
        );
    }

    /// A registry that answers one request, and the line of the request.
    fn registry_answering(body: &'static str) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let read = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            request.lines().next().unwrap_or_default().to_string()
        });
        (address, server)
    }

    #[test]
    fn the_tags_listed_are_those_of_the_registry_and_repository_given() {
        let (address, server) =
            registry_answering(r#"{"name":"mssql/azure-sql-db-server","tags":["latest"]}"#);
        let options = create_options(&[
            "--registry",
            &address,
            "--repo",
            "mssql/azure-sql-db-server",
        ]);
        let (mut out, printed) = output(Verbosity::INFO);
        get_tags(&options, &mut out).unwrap();
        assert_eq!(printed.text(), "- latest\n");
        assert_eq!(
            server.join().unwrap(),
            "GET /v2/mssql/azure-sql-db-server/tags/list HTTP/1.1"
        );
    }
}
