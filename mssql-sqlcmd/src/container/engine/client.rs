// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Calls to a Docker Engine API: finding out what an engine is, agreeing a
//! version with it, and making requests that fail as the engine says they do.

use std::time::Duration;

use serde::de::DeserializeOwned;

use super::super::error::ContainerError;
use super::api::{ErrorBody, Version};
use super::http::{self, HttpError, ReadError, Request, Response};
use super::info::EngineInfo;
use super::transport::Transport;
use super::version::{ApiVersion, Incompatible, NEWEST, OLDEST, negotiate};

/// How long an engine has to answer a request with its status and headers.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

/// How long reading a body that ends, a JSON answer or an error, may take once
/// the status and headers are in. A body that goes on as long as its work
/// does, such as a download's progress or a log, is not read within it.
pub const BODY_TIMEOUT: Duration = Duration::from_secs(60);

/// How long asking an engine what it is may take, all of it.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// The most an answer that is read whole may come to.
const ANSWER_LIMIT: usize = 16 * 1024 * 1024;

/// The most of an error answer that is read.
const ERROR_LIMIT: usize = 64 * 1024;

/// The longest message of an engine that is shown.
const MESSAGE_LIMIT: usize = 500;

pub struct EngineClient {
    transport: Box<dyn Transport>,
    api: ApiVersion,
}

impl EngineClient {
    pub fn new(transport: Box<dyn Transport>, api: ApiVersion) -> Self {
        Self { transport, api }
    }

    /// Where the engine is, as messages name it.
    pub fn endpoint(&self) -> String {
        self.transport.describe()
    }

    /// `rest`, a path of the API, with the version in front.
    pub fn path(&self, rest: &str) -> String {
        format!("/v{}{rest}", self.api)
    }

    /// Sends `request` and returns the answer if its status is one of
    /// `accepted`. Any other status is the engine refusing, and its message
    /// is the error. The body of an accepted answer is left to be read.
    pub async fn call(
        &self,
        operation: &'static str,
        request: Request,
        accepted: &[u16],
        answer_within: Duration,
    ) -> Result<Response, ContainerError> {
        tracing::trace!("{} {}", request.method(), request.target());
        let sent = tokio::time::timeout(answer_within, http::send(&*self.transport, &request))
            .await
            .map_err(|_| ContainerError::TimedOut {
                operation,
                after: answer_within,
            })?
            .map_err(|error| http_error(&self.endpoint(), operation, error))?;
        if accepted.contains(&sent.status) {
            return Ok(sent);
        }
        Err(refusal(operation, sent).await)
    }

    /// The body of `response` as JSON, read within [`BODY_TIMEOUT`].
    pub async fn json<T: DeserializeOwned>(
        &self,
        operation: &'static str,
        response: &mut Response,
    ) -> Result<T, ContainerError> {
        let bytes = tokio::time::timeout(BODY_TIMEOUT, response.body.bytes(ANSWER_LIMIT))
            .await
            .map_err(|_| ContainerError::TimedOut {
                operation,
                after: BODY_TIMEOUT,
            })?
            .map_err(|error| read_error(&self.endpoint(), operation, error))?;
        serde_json::from_slice(&bytes).map_err(|error| ContainerError::Unexpected {
            endpoint: self.endpoint(),
            operation,
            detail: error.to_string(),
        })
    }

    pub fn unexpected(&self, operation: &'static str, detail: impl Into<String>) -> ContainerError {
        ContainerError::Unexpected {
            endpoint: self.endpoint(),
            operation,
            detail: detail.into(),
        }
    }

    pub fn read_error(&self, operation: &'static str, error: std::io::Error) -> ContainerError {
        self.unexpected(operation, error.to_string())
    }
}

fn http_error(endpoint: &str, operation: &'static str, error: HttpError) -> ContainerError {
    match error {
        HttpError::Connect(source) => ContainerError::Unreachable {
            endpoint: endpoint.to_string(),
            source,
        },
        HttpError::Io(source) => ContainerError::Unexpected {
            endpoint: endpoint.to_string(),
            operation,
            detail: source.to_string(),
        },
        HttpError::Protocol(detail) => ContainerError::Unexpected {
            endpoint: endpoint.to_string(),
            operation,
            detail,
        },
    }
}

fn read_error(endpoint: &str, operation: &'static str, error: ReadError) -> ContainerError {
    let detail = match error {
        ReadError::Io(error) => error.to_string(),
        ReadError::TooLong(limit) => format!("the answer is longer than {limit} bytes"),
    };
    ContainerError::Unexpected {
        endpoint: endpoint.to_string(),
        operation,
        detail,
    }
}

/// The engine's refusal, with what it said.
async fn refusal(operation: &'static str, mut response: Response) -> ContainerError {
    let status = response.status;
    // A body that does not end in time is not read further; the status is
    // what the engine said.
    let body = tokio::time::timeout(BODY_TIMEOUT, response.body.bytes(ERROR_LIMIT))
        .await
        .map_or_else(|_| Vec::new(), Result::unwrap_or_default);
    let message = match serde_json::from_slice::<ErrorBody>(&body) {
        Ok(error) if !error.message.is_empty() => error.message,
        _ => String::from_utf8_lossy(&body).trim().to_string(),
    };
    let mut message: String = message.chars().take(MESSAGE_LIMIT).collect();
    if message.is_empty() {
        message = "no message".to_string();
    }
    ContainerError::Refused {
        operation,
        status,
        message,
    }
}

/// Asks the engine at `transport` what it is. The question is a request for
/// its version, which carries no API version of its own.
pub async fn probe(transport: &dyn Transport) -> Result<EngineInfo, ContainerError> {
    probe_within(transport, PROBE_TIMEOUT).await
}

/// [`probe`], with `limit` for all of it.
pub async fn probe_within(
    transport: &dyn Transport,
    limit: Duration,
) -> Result<EngineInfo, ContainerError> {
    const OPERATION: &str = "version";
    let endpoint = transport.describe();
    let within_time = async {
        let mut response = http::send(transport, &Request::get("/version"))
            .await
            .map_err(|error| http_error(&endpoint, OPERATION, error))?;
        if response.status != 200 {
            return Err(refusal(OPERATION, response).await);
        }
        let server = response
            .headers
            .get("server")
            .unwrap_or_default()
            .to_string();
        let bytes = response
            .body
            .bytes(ANSWER_LIMIT)
            .await
            .map_err(|error| read_error(&endpoint, OPERATION, error))?;
        let version: Version =
            serde_json::from_slice(&bytes).map_err(|error| ContainerError::Unexpected {
                endpoint: endpoint.clone(),
                operation: OPERATION,
                detail: error.to_string(),
            })?;
        EngineInfo::read(&server, &version).ok_or_else(|| ContainerError::Unexpected {
            endpoint: endpoint.clone(),
            operation: OPERATION,
            detail: "the answer has no API version".to_string(),
        })
    };
    tokio::time::timeout(limit, within_time)
        .await
        .map_err(|_| ContainerError::TimedOut {
            operation: OPERATION,
            after: limit,
        })?
}

/// Asks the engine at `transport` for its daemon id, which `GET /info` gives
/// and which is the same on every address the same daemon is reached at.
/// `None` when the engine does not say, or does not answer within `limit`: the
/// id is only used to tell that two addresses are one engine, and an engine
/// that cannot be asked is not taken for another's.
pub async fn daemon_id(transport: &dyn Transport, limit: Duration) -> Option<String> {
    let within_time = async {
        let mut response = http::send(transport, &Request::get("/info")).await.ok()?;
        if response.status != 200 {
            return None;
        }
        let bytes = response.body.bytes(ANSWER_LIMIT).await.ok()?;
        let info: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        info.get("ID")?
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    };
    tokio::time::timeout(limit, within_time)
        .await
        .ok()
        .flatten()
}

/// Asks the engine what it is and agrees an API version with it.
pub async fn connect(
    transport: Box<dyn Transport>,
) -> Result<(EngineClient, EngineInfo), ContainerError> {
    let info = probe(&*transport).await?;
    let api = negotiate(info.newest, info.oldest).map_err(|incompatible| {
        let (engine, needed) = match incompatible {
            Incompatible::EngineTooOld(newest) => {
                (format!("{newest}"), format!("{OLDEST} or newer"))
            }
            Incompatible::EngineTooNew(oldest) => {
                (format!("{oldest} or newer"), format!("{NEWEST} or older"))
            }
        };
        ContainerError::IncompatibleApi {
            endpoint: transport.describe(),
            engine,
            needed,
        }
    })?;
    Ok((EngineClient::new(transport, api), info))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{Script, ScriptedTransport, block_on};
    use super::*;

    const DOCKER_VERSION: &str = r#"{"Platform":{"Name":"Docker Desktop 4.102.0"},"Version":"29.10.1","ApiVersion":"1.57","MinAPIVersion":"1.40"}"#;

    fn version_script(server: &str, body: &str) -> Script {
        Script::bytes(
            format!(
                "HTTP/1.1 200 OK\r\nServer: {server}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
    }

    #[test]
    fn probing_reads_who_answered_and_asks_without_a_version_prefix() {
        let transport =
            ScriptedTransport::new([version_script("Docker/29.10.1 (linux)", DOCKER_VERSION)]);
        let info = block_on(probe(&transport)).unwrap();
        assert_eq!(info.identity.name, "docker");
        assert!(transport.requests()[0].starts_with("GET /version HTTP/1.1\r\n"));
    }

    #[test]
    fn something_that_is_not_an_engine_is_not_probed_as_one() {
        for script in [
            Script::json(404, "page not found"),
            Script::bytes(b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n<html>hi</html>"),
            Script::json(200, r#"{"hello":"world"}"#),
        ] {
            let transport = ScriptedTransport::new([script]);
            assert!(block_on(probe(&transport)).is_err());
        }
    }

    #[test]
    fn nothing_listening_is_unreachable() {
        let error = block_on(probe(&ScriptedTransport::refusing())).unwrap_err();
        assert!(
            matches!(error, ContainerError::Unreachable { .. }),
            "{error}"
        );
    }

    #[test]
    fn a_silent_engine_times_out_instead_of_hanging() {
        // Pausing the clock makes the five seconds instant.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let transport = ScriptedTransport::new([Script::bytes(b"").then_hang()]);
        let error = runtime.block_on(probe(&transport)).unwrap_err();
        assert!(matches!(error, ContainerError::TimedOut { .. }), "{error}");
    }

    #[test]
    fn connecting_agrees_the_newest_version_both_know() {
        let transport =
            ScriptedTransport::new([version_script("Docker/29.10.1 (linux)", DOCKER_VERSION)]);
        let (client, _) = block_on(connect(Box::new(transport))).unwrap();
        assert_eq!(
            client.path("/containers/x/json"),
            "/v1.45/containers/x/json"
        );

        let podman = r#"{"Version":"5.8.11","ApiVersion":"1.44","MinAPIVersion":"1.24"}"#;
        let transport = ScriptedTransport::new([version_script("Libpod/5.8.11 (linux)", podman)]);
        let (client, info) = block_on(connect(Box::new(transport))).unwrap();
        assert_eq!(client.path("/x"), "/v1.44/x");
        assert_eq!(info.identity.name, "podman");
    }

    #[test]
    fn an_engine_with_no_version_in_common_is_refused() {
        let old = r#"{"ApiVersion":"1.30","MinAPIVersion":"1.12"}"#;
        let transport = ScriptedTransport::new([version_script("Docker/1", old)]);
        let error = block_on(connect(Box::new(transport))).err().unwrap();
        assert!(matches!(error, ContainerError::IncompatibleApi { .. }));
        assert!(error.to_string().contains("1.30"), "{error}");
        assert!(error.to_string().contains("1.40"), "{error}");
    }

    fn client(scripts: impl IntoIterator<Item = Script>) -> EngineClient {
        EngineClient::new(
            Box::new(ScriptedTransport::new(scripts)),
            ApiVersion::new(1, 44),
        )
    }

    #[test]
    fn a_refusal_carries_what_the_engine_said() {
        let client = client([Script::json(
            409,
            r#"{"message":"Conflict. The container name is in use."}"#,
        )]);
        let error = block_on(client.call("create", Request::post("/x"), &[201], ANSWER_TIMEOUT))
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "the container runtime refused `create` (HTTP 409): Conflict. The container name is in use."
        );
    }

    #[test]
    fn a_refusal_that_is_not_json_is_shown_as_text_and_cut_short() {
        let long = "x".repeat(2000);
        let client = client([Script::json(500, &long)]);
        let error = block_on(client.call("start", Request::post("/x"), &[204], ANSWER_TIMEOUT))
            .err()
            .unwrap();
        let ContainerError::Refused {
            message, status, ..
        } = error
        else {
            panic!("not a refusal");
        };
        assert_eq!((status, message.len()), (500, MESSAGE_LIMIT));

        let client = client_with_empty_refusal();
        let error = block_on(client.call("start", Request::post("/x"), &[204], ANSWER_TIMEOUT))
            .err()
            .unwrap();
        assert!(error.to_string().ends_with("no message"), "{error}");
    }

    fn client_with_empty_refusal() -> EngineClient {
        client([Script::empty(500)])
    }

    #[test]
    fn an_answer_whose_body_stalls_times_out_instead_of_hanging() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let stalled =
            || Script::bytes(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"Id\":").then_hang();

        // The headers came; the JSON never finishes.
        let stalled_json = client([stalled()]);
        let error = runtime.block_on(async {
            let mut response = stalled_json
                .call("create", Request::post("/x"), &[200], ANSWER_TIMEOUT)
                .await
                .unwrap();
            stalled_json
                .json::<super::super::api::Created>("create", &mut response)
                .await
                .unwrap_err()
        });
        assert!(
            matches!(
                error,
                ContainerError::TimedOut {
                    operation: "create",
                    after: BODY_TIMEOUT
                }
            ),
            "{error}"
        );

        // A refusal whose message never finishes is still a refusal.
        let stalled_refusal = client([Script::bytes(
            b"HTTP/1.1 409 Conflict\r\nContent-Length: 40\r\n\r\n{\"message\"",
        )
        .then_hang()]);
        let error = runtime
            .block_on(stalled_refusal.call("create", Request::post("/x"), &[201], ANSWER_TIMEOUT))
            .err()
            .unwrap();
        assert!(
            matches!(error, ContainerError::Refused { status: 409, .. }),
            "{error}"
        );
    }

    #[test]
    fn an_accepted_status_hands_over_the_answer() {
        let client = client([Script::json(200, r#"{"Id":"abc"}"#)]);
        let created: super::super::api::Created = block_on(async {
            let mut response = client
                .call("create", Request::post("/x"), &[200, 201], ANSWER_TIMEOUT)
                .await
                .unwrap();
            client.json("create", &mut response).await.unwrap()
        });
        assert_eq!(created.id, "abc");
    }

    #[test]
    fn an_answer_that_is_not_the_json_expected_is_unexpected() {
        let client = client([Script::json(200, "[1,2]")]);
        let error = block_on(async {
            let mut response = client
                .call("create", Request::post("/x"), &[200], ANSWER_TIMEOUT)
                .await
                .unwrap();
            client
                .json::<super::super::api::Created>("create", &mut response)
                .await
                .unwrap_err()
        });
        assert!(
            matches!(error, ContainerError::Unexpected { .. }),
            "{error}"
        );
    }
}
