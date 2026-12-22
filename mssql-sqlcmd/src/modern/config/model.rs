// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The sqlconfig file's contents. The layout and key names are go-sqlcmd's, so
//! each tool reads what the other wrote; a key this version does not know is
//! dropped the next time the file is saved, as go-sqlcmd drops the keys of a
//! version it does not know.

use serde::{Deserialize, Serialize};

/// The authentication type of a user with a name and a password.
pub const BASIC_AUTHENTICATION: &str = "basic";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlConfig {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub endpoints: Vec<Endpoint>,
    #[serde(default)]
    pub contexts: Vec<Context>,
    #[serde(default, rename = "currentcontext")]
    pub current_context: String,
    #[serde(default)]
    pub users: Vec<User>,
}

/// Where a server is and, for a server sqlcmd made, what runs it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<AssetDetails>,
    pub endpoint: EndpointDetails,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerDetails>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerDetails {
    pub id: String,
    pub image: String,
    /// The runtime the container was made in, which `start`, `stop` and
    /// `delete` go back to. A container go-sqlcmd made has none, and neither
    /// does one made before sqlcmd kept it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeDetails>,
}

/// Where a container's runtime is, as the adapter that drives it needs it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDetails {
    /// The adapter, which is `engine` for a runtime with the Docker Engine API.
    pub provider: String,
    /// What the adapter reaches the runtime by: for `engine`, its address.
    pub address: String,
    /// What the runtime said it is (`docker`, `podman`), for messages.
    #[serde(default)]
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointDetails {
    pub address: String,
    pub port: u16,
}

/// An endpoint, and the user that logs in to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Context {
    pub context: ContextDetails,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextDetails {
    pub endpoint: String,
    /// `None` for a context that logs in with Windows authentication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub name: String,
    #[serde(rename = "authentication-type")]
    pub authentication_type: String,
    #[serde(
        default,
        rename = "basic-auth",
        skip_serializing_if = "Option::is_none"
    )]
    pub basic_auth: Option<BasicAuth>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BasicAuth {
    pub username: String,
    #[serde(default, rename = "password-encryption")]
    pub password_encryption: String,
    pub password: String,
}

impl std::fmt::Debug for BasicAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicAuth")
            .field("username", &self.username)
            .field("password_encryption", &self.password_encryption)
            .finish_non_exhaustive()
    }
}

impl Endpoint {
    pub fn container(&self) -> Option<&ContainerDetails> {
        self.asset.as_ref()?.container.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file go-sqlcmd v1.11.0 wrote for `sqlcmd create mssql`.
    const GO_SQLCMD_FILE: &str = "\
version: v1
endpoints:
- asset:
    container:
      id: 5a0b3e8e9d1f4c7d8a2b6c4e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c5d4e3f2a
      image: mcr.microsoft.com/mssql/server:2022-latest
  endpoint:
    address: 127.0.0.1
    port: 1433
  name: mssql
contexts:
- context:
    endpoint: mssql
    user: sa@mssql
  name: mssql
currentcontext: mssql
users:
- name: sa@mssql
  authentication-type: basic
  basic-auth:
    username: sa
    password-encryption: none
    password: c2VjcmV0
";

    #[test]
    fn reads_a_file_go_sqlcmd_wrote() {
        let config: SqlConfig = serde_norway::from_str(GO_SQLCMD_FILE).unwrap();
        assert_eq!(config.version, "v1");
        assert_eq!(config.current_context, "mssql");
        let endpoint = &config.endpoints[0];
        assert_eq!(endpoint.endpoint.port, 1433);
        assert_eq!(
            endpoint.container().unwrap().image,
            "mcr.microsoft.com/mssql/server:2022-latest"
        );
        assert_eq!(config.contexts[0].context.user.as_deref(), Some("sa@mssql"));
        assert_eq!(config.users[0].basic_auth.as_ref().unwrap().username, "sa");
    }

    #[test]
    fn writes_what_it_read_unchanged() {
        let config: SqlConfig = serde_norway::from_str(GO_SQLCMD_FILE).unwrap();
        assert_eq!(serde_norway::to_string(&config).unwrap(), GO_SQLCMD_FILE);
    }

    #[test]
    fn a_container_made_by_go_sqlcmd_has_no_runtime() {
        let config: SqlConfig = serde_norway::from_str(GO_SQLCMD_FILE).unwrap();
        assert_eq!(config.endpoints[0].container().unwrap().runtime, None);
    }

    #[test]
    fn the_runtime_of_a_container_is_kept_and_read_back() {
        let mut config: SqlConfig = serde_norway::from_str(GO_SQLCMD_FILE).unwrap();
        config.endpoints[0]
            .asset
            .as_mut()
            .unwrap()
            .container
            .as_mut()
            .unwrap()
            .runtime = Some(RuntimeDetails {
            provider: "engine".into(),
            address: "npipe:////./pipe/docker_engine".into(),
            name: "podman".into(),
        });
        let yaml = serde_norway::to_string(&config).unwrap();
        assert!(
            yaml.contains(
                "      runtime:\n        provider: engine\n        address: npipe:////./pipe/docker_engine\n        name: podman\n"
            ),
            "{yaml}"
        );
        let read: SqlConfig = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(read, config);
    }

    #[test]
    fn a_runtime_without_a_name_is_read() {
        let yaml = GO_SQLCMD_FILE.replace(
            "      image: mcr.microsoft.com/mssql/server:2022-latest\n",
            "      image: mcr.microsoft.com/mssql/server:2022-latest\n      runtime:\n        provider: engine\n        address: unix:///x.sock\n",
        );
        let config: SqlConfig = serde_norway::from_str(&yaml).unwrap();
        let runtime = config.endpoints[0]
            .container()
            .unwrap()
            .runtime
            .clone()
            .unwrap();
        assert_eq!(
            (runtime.address.as_str(), runtime.name.as_str()),
            ("unix:///x.sock", "")
        );
    }

    #[test]
    fn a_context_without_a_user_leaves_the_key_out() {
        let context = Context {
            context: ContextDetails {
                endpoint: "e".into(),
                user: None,
            },
            name: "c".into(),
        };
        let yaml = serde_norway::to_string(&context).unwrap();
        assert!(!yaml.contains("user"), "{yaml}");
    }

    #[test]
    fn debug_leaves_the_password_out() {
        let auth = BasicAuth {
            username: "sa".into(),
            password_encryption: "none".into(),
            password: "c2VjcmV0".into(),
        };
        assert!(!format!("{auth:?}").contains("c2VjcmV0"));
    }
}
