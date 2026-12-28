// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Listing the tags of an image in a container registry.

use std::time::Duration;

use reqwest::Url;
use reqwest::blocking::Client;
use reqwest::header::LINK;
use serde::Deserialize;

/// More pages than any registry of SQL Server tags returns; stops a registry
/// that keeps answering with a next page.
const MAX_PAGES: usize = 100;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("{0:?} is not a registry address")]
    InvalidAddress(String),

    #[error("unable to reach {url}: {source}")]
    Request {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("{url} answered with HTTP status {status}")]
    Status { url: String, status: u16 },

    #[error("{url} did not answer with a tag list: {source}")]
    Malformed {
        url: String,
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Deserialize)]
struct TagList {
    #[serde(default)]
    tags: Vec<String>,
}

/// The tags of `repository` (such as `mssql/server`) in the registry at
/// `registry` (such as `https://mcr.microsoft.com`), in the order the
/// registry lists them.
pub fn list_tags(registry: &str, repository: &str) -> Result<Vec<String>, RegistryError> {
    let first = Url::parse(registry)
        .and_then(|base| base.join(&format!("/v2/{repository}/tags/list")))
        .map_err(|_| RegistryError::InvalidAddress(registry.to_string()))?;
    let client = Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|source| RegistryError::Request {
            url: first.to_string(),
            source,
        })?;

    let mut tags = Vec::new();
    let mut next = Some(first);
    for _ in 0..MAX_PAGES {
        let Some(url) = next.take() else { break };
        let (page, link) = fetch_page(&client, &url)?;
        tags.extend(page);
        next = link.and_then(|link| url.join(&link).ok());
    }
    Ok(tags)
}

fn fetch_page(client: &Client, url: &Url) -> Result<(Vec<String>, Option<String>), RegistryError> {
    let request_error = |source| RegistryError::Request {
        url: url.to_string(),
        source,
    };
    let response = client.get(url.clone()).send().map_err(request_error)?;
    let status = response.status();
    if !status.is_success() {
        return Err(RegistryError::Status {
            url: url.to_string(),
            status: status.as_u16(),
        });
    }
    let link = response
        .headers()
        .get(LINK)
        .and_then(|value| value.to_str().ok())
        .and_then(next_link)
        .map(str::to_string);
    let body = response.text().map_err(request_error)?;
    let list: TagList = serde_json::from_str(&body).map_err(|source| RegistryError::Malformed {
        url: url.to_string(),
        source,
    })?;
    Ok((list.tags, link))
}

/// The target of the `rel="next"` entry of a `Link` header, such as
/// `</v2/mssql/server/tags/list?last=2019-latest&n=100>; rel="next"`.
fn next_link(header: &str) -> Option<&str> {
    header.split(',').find_map(|entry| {
        let (target, parameters) = entry.split_once(';')?;
        let is_next = parameters
            .split(';')
            .filter_map(|parameter| parameter.split_once('='))
            .any(|(name, value)| {
                name.trim().eq_ignore_ascii_case("rel") && value.trim().trim_matches('"') == "next"
            });
        let target = target.trim().strip_prefix('<')?.strip_suffix('>')?;
        is_next.then_some(target)
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    #[test]
    fn next_link_finds_the_next_page() {
        let header = r#"</v2/mssql/server/tags/list?last=2019-latest&n=100>; rel="next""#;
        assert_eq!(
            next_link(header),
            Some("/v2/mssql/server/tags/list?last=2019-latest&n=100")
        );
    }

    #[test]
    fn next_link_ignores_other_relations() {
        assert_eq!(
            next_link(r#"</a>; rel="prev", </b>; rel="next""#),
            Some("/b")
        );
        assert_eq!(next_link(r#"</a>; rel="prev""#), None);
        assert_eq!(next_link(""), None);
    }

    /// Serves each response in turn to one connection each, and returns the
    /// address and the requests' first lines.
    fn serve(responses: Vec<String>) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let read = stream.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                requests.push(request.lines().next().unwrap_or_default().to_string());
                stream.write_all(response.as_bytes()).unwrap();
            }
            requests
        });
        (address, server)
    }

    fn http(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn list_tags_follows_the_next_page() {
        let (address, server) = serve(vec![
            http(
                "200 OK",
                "Link: </v2/mssql/server/tags/list?last=b>; rel=\"next\"\r\n",
                r#"{"name":"mssql/server","tags":["a","b"]}"#,
            ),
            http("200 OK", "", r#"{"name":"mssql/server","tags":["c"]}"#),
        ]);
        let tags = list_tags(&address, "mssql/server").unwrap();
        assert_eq!(tags, ["a", "b", "c"]);
        let requests = server.join().unwrap();
        assert_eq!(requests[0], "GET /v2/mssql/server/tags/list HTTP/1.1");
        assert_eq!(
            requests[1],
            "GET /v2/mssql/server/tags/list?last=b HTTP/1.1"
        );
    }

    #[test]
    fn list_tags_reports_an_http_error() {
        let (address, server) = serve(vec![http("404 Not Found", "", "")]);
        let error = list_tags(&address, "mssql/none").unwrap_err();
        assert!(
            matches!(error, RegistryError::Status { status: 404, .. }),
            "{error}"
        );
        server.join().unwrap();
    }

    #[test]
    fn list_tags_reports_a_body_that_is_not_a_tag_list() {
        let (address, server) = serve(vec![http("200 OK", "", "<html></html>")]);
        let error = list_tags(&address, "mssql/server").unwrap_err();
        assert!(matches!(error, RegistryError::Malformed { .. }), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn list_tags_rejects_an_address_that_is_not_a_url() {
        let error = list_tags("not a url", "mssql/server").unwrap_err();
        assert!(matches!(error, RegistryError::InvalidAddress(_)));
    }
}
