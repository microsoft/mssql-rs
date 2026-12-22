// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What an engine says about itself, and who that makes it.

use super::super::provider::Identity;
use super::api::Version;
use super::version::ApiVersion;

/// What `GET /version` tells the client about an engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineInfo {
    pub identity: Identity,
    /// The newest and the oldest API version the engine speaks.
    pub newest: ApiVersion,
    pub oldest: ApiVersion,
    /// What tells two engines apart when they are reached at two addresses: a
    /// Podman machine answers on the default Docker pipe and on its own.
    pub fingerprint: String,
}

impl EngineInfo {
    /// Reads the answer to `GET /version`. `server` is the `Server` header of
    /// the answer, which names the product (`Docker/29.10.1 (linux)`,
    /// `Libpod/5.8.11 (linux)`), or empty when the engine sent none.
    pub fn read(server: &str, version: &Version) -> Option<Self> {
        let newest = ApiVersion::parse(&version.api_version)?;
        // An engine that gives no oldest version takes the one it speaks.
        let oldest = ApiVersion::parse(&version.min_api_version).unwrap_or(newest);
        Some(Self {
            identity: identify(server, version),
            newest,
            oldest,
            fingerprint: format!(
                "{server}|{}|{}|{}",
                version.version, version.git_commit, version.kernel_version
            ),
        })
    }
}

/// Names the engine by the product in its `Server` header. The name is that
/// product's, lower case, so that an engine nobody has heard of is still
/// something a user can ask for.
fn identify(server: &str, version: &Version) -> Identity {
    let product = server
        .split('/')
        .next()
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();
    match product.as_str() {
        "docker" => Identity {
            name: "docker".to_string(),
            display: if version.platform.name.is_empty() {
                "Docker Engine".to_string()
            } else {
                version.platform.name.clone()
            },
        },
        // Podman's API server is libpod.
        "libpod" => Identity {
            name: "podman".to_string(),
            display: if version.version.is_empty() {
                "Podman".to_string()
            } else {
                format!("Podman {}", version.version)
            },
        },
        _ => {
            let component = version
                .components
                .first()
                .map(|component| component.name.as_str())
                .filter(|name| !name.is_empty());
            let name: String = product
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            Identity {
                name: if name.is_empty() {
                    "unknown".to_string()
                } else {
                    name
                },
                display: component
                    .map(str::to_string)
                    .or_else(|| (!server.is_empty()).then(|| server.to_string()))
                    .unwrap_or_else(|| "a container runtime".to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(json: &str) -> Version {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn docker_desktop_is_docker_and_shows_its_platform_name() {
        let info = EngineInfo::read(
            "Docker/29.10.1 (linux)",
            &version(
                r#"{"Platform":{"Name":"Docker Desktop 4.102.0 (247973)"},"ApiVersion":"1.57","MinAPIVersion":"1.40"}"#,
            ),
        )
        .unwrap();
        assert_eq!(info.identity.name, "docker");
        assert_eq!(info.identity.display, "Docker Desktop 4.102.0 (247973)");
        assert_eq!(info.newest, ApiVersion::new(1, 57));
        assert_eq!(info.oldest, ApiVersion::new(1, 40));
    }

    #[test]
    fn podman_answers_as_libpod() {
        let info = EngineInfo::read(
            "Libpod/5.8.11 (linux)",
            &version(
                r#"{"Version":"5.8.11","ApiVersion":"1.44","MinAPIVersion":"1.24","Components":[{"Name":"Podman Engine"}]}"#,
            ),
        )
        .unwrap();
        assert_eq!(info.identity.name, "podman");
        assert_eq!(info.identity.display, "Podman 5.8.11");
    }

    #[test]
    fn an_engine_nobody_has_heard_of_is_named_by_its_product() {
        let info = EngineInfo::read(
            "Moby-Lite/2.0 (linux)",
            &version(r#"{"ApiVersion":"1.44","Components":[{"Name":"Moby Lite Engine"}]}"#),
        )
        .unwrap();
        assert_eq!(info.identity.name, "moby-lite");
        assert_eq!(info.identity.display, "Moby Lite Engine");
        // No `Server` header and no components.
        let info = EngineInfo::read("", &version(r#"{"ApiVersion":"1.44"}"#)).unwrap();
        assert_eq!(info.identity.name, "unknown");
        assert_eq!(info.identity.display, "a container runtime");
    }

    #[test]
    fn an_engine_without_an_oldest_version_takes_its_newest() {
        let info = EngineInfo::read("Docker/1", &version(r#"{"ApiVersion":"1.44"}"#)).unwrap();
        assert_eq!(info.oldest, ApiVersion::new(1, 44));
    }

    #[test]
    fn an_answer_with_no_api_version_is_not_an_engine() {
        assert_eq!(EngineInfo::read("Docker/1", &version("{}")), None);
        assert_eq!(
            EngineInfo::read("Docker/1", &version(r#"{"ApiVersion":"x"}"#)),
            None
        );
    }

    #[test]
    fn the_same_engine_at_two_addresses_has_one_fingerprint() {
        let json =
            r#"{"Version":"5.8.11","ApiVersion":"1.44","GitCommit":"2fe8","KernelVersion":"6.18"}"#;
        let a = EngineInfo::read("Libpod/5.8.11 (linux)", &version(json)).unwrap();
        let b = EngineInfo::read("Libpod/5.8.11 (linux)", &version(json)).unwrap();
        let other = EngineInfo::read(
            "Docker/29.10.1 (linux)",
            &version(r#"{"Version":"29.10.1","ApiVersion":"1.57"}"#),
        )
        .unwrap();
        assert_eq!(a.fingerprint, b.fingerprint);
        assert_ne!(a.fingerprint, other.fingerprint);
    }
}
