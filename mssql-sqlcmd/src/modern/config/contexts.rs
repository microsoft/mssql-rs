// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What the modern commands do to the sqlconfig contents.

use super::error::ConfigError;
use super::model::{
    AssetDetails, BASIC_AUTHENTICATION, BasicAuth, ContainerDetails, Context, ContextDetails,
    Endpoint, EndpointDetails, RuntimeDetails, SqlConfig, User,
};
use crate::modern::secret::PasswordEncryption;

/// The first port a new container is given, and the one the search stops at.
const FIRST_TDS_PORT: u16 = 1433;
const LAST_TDS_PORT: u16 = 5000;

/// A context for a SQL Server container that was just created.
#[derive(Clone)]
pub struct NewContainerContext<'a> {
    pub context_name: &'a str,
    pub image: &'a str,
    /// Where SQL Server is reached from this computer, which is the loopback
    /// address for a runtime that publishes the container's port there.
    pub sql_address: &'a str,
    pub port: u16,
    pub container_id: &'a str,
    /// The runtime the container was made in.
    pub runtime: Option<RuntimeDetails>,
    pub username: &'a str,
    pub password: &'a str,
    pub password_encryption: PasswordEncryption,
}

impl std::fmt::Debug for NewContainerContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewContainerContext")
            .field("context_name", &self.context_name)
            .field("image", &self.image)
            .field("sql_address", &self.sql_address)
            .field("port", &self.port)
            .field("container_id", &self.container_id)
            .field("runtime", &self.runtime)
            .field("username", &self.username)
            .field("password", &"********")
            .field("password_encryption", &self.password_encryption)
            .finish()
    }
}

/// The current context, with what it refers to.
#[derive(Clone, Copy, Debug)]
pub struct CurrentContext<'a> {
    pub name: &'a str,
    pub endpoint: &'a Endpoint,
    pub user: Option<&'a User>,
}

impl SqlConfig {
    pub fn context_exists(&self, name: &str) -> bool {
        self.contexts.iter().any(|context| context.name == name)
    }

    fn user_exists(&self, name: &str) -> bool {
        self.users.iter().any(|user| user.name == name)
    }

    fn endpoint_exists(&self, name: &str) -> bool {
        self.endpoints.iter().any(|endpoint| endpoint.name == name)
    }

    pub fn has_endpoints(&self) -> bool {
        !self.endpoints.is_empty()
    }

    /// `name`, or `name` with the first number from 2 that makes it a context
    /// name no other context has and a name no other context's user
    /// (`username@name`) has.
    pub fn unique_context_name(&self, name: &str, username: &str) -> String {
        let free = |candidate: &str| {
            !self.context_exists(candidate) && !self.user_exists(&format!("{username}@{candidate}"))
        };
        if free(name) {
            return name.to_string();
        }
        (2..)
            .map(|number| format!("{name}{number}"))
            .find(|candidate| free(candidate))
            .expect("some number makes the name free")
    }

    fn unique_endpoint_name(&self, name: &str) -> String {
        if !self.endpoint_exists(name) {
            return name.to_string();
        }
        (2..)
            .map(|number| format!("{name}{number}"))
            .find(|candidate| !self.endpoint_exists(candidate))
            .expect("some number makes the name free")
    }

    /// Adds the endpoint, user and context of a new container and makes the
    /// context current. Returns the context's name, which differs from the one
    /// asked for when that was taken.
    pub fn add_container_context(
        &mut self,
        new: NewContainerContext<'_>,
    ) -> Result<String, ConfigError> {
        let required = [
            ("the container id", new.container_id.is_empty()),
            ("the image name", new.image.is_empty()),
            ("the address", new.sql_address.is_empty()),
            ("the port number", new.port == 0),
            ("the user name", new.username.is_empty()),
            ("the password", new.password.is_empty()),
            ("the context name", new.context_name.is_empty()),
        ];
        if let Some((what, _)) = required.into_iter().find(|(_, missing)| *missing) {
            return Err(ConfigError::MissingValue(what));
        }
        let encoded = new.password_encryption.encode(new.password)?;

        let context_name = self.unique_context_name(new.context_name, new.username);
        let endpoint_name = self.unique_endpoint_name(&context_name);
        let user_name = format!("{}@{context_name}", new.username);

        self.endpoints.push(Endpoint {
            asset: Some(AssetDetails {
                container: Some(ContainerDetails {
                    id: new.container_id.to_string(),
                    image: new.image.to_string(),
                    runtime: new.runtime,
                }),
            }),
            endpoint: EndpointDetails {
                address: new.sql_address.to_string(),
                port: new.port,
            },
            name: endpoint_name.clone(),
        });
        self.contexts.push(Context {
            context: ContextDetails {
                endpoint: endpoint_name,
                user: Some(user_name.clone()),
            },
            name: context_name.clone(),
        });
        self.users.push(User {
            name: user_name,
            authentication_type: BASIC_AUTHENTICATION.to_string(),
            basic_auth: Some(BasicAuth {
                username: new.username.to_string(),
                password_encryption: new.password_encryption.to_string(),
                password: encoded,
            }),
        });
        self.current_context.clone_from(&context_name);
        Ok(context_name)
    }

    /// The current context, its endpoint and its user.
    pub fn current(&self) -> Result<CurrentContext<'_>, ConfigError> {
        if self.current_context.is_empty() {
            return Err(ConfigError::NoCurrentContext);
        }
        let context = self
            .contexts
            .iter()
            .find(|context| context.name == self.current_context)
            .ok_or_else(|| ConfigError::ContextNotFound(self.current_context.clone()))?;
        let endpoint = self
            .endpoints
            .iter()
            .find(|endpoint| endpoint.name == context.context.endpoint)
            .ok_or_else(|| ConfigError::ContextWithoutEndpoint(self.current_context.clone()))?;
        let user = context
            .context
            .user
            .as_deref()
            .filter(|name| !name.is_empty())
            .and_then(|name| self.users.iter().find(|user| user.name == name));
        Ok(CurrentContext {
            name: &context.name,
            endpoint,
            user,
        })
    }

    /// The id of the container the current context's endpoint runs in.
    pub fn current_container_id(&self) -> Result<String, ConfigError> {
        let container = self
            .current()?
            .endpoint
            .container()
            .ok_or(ConfigError::NoContainer)?;
        if container.id.trim().is_empty() {
            return Err(ConfigError::MissingValue("the container id"));
        }
        Ok(container.id.clone())
    }

    /// Removes the context called `name`, and the endpoint and user it
    /// refers to unless another context does too. When it was the current
    /// context, the first one left becomes current.
    pub fn remove_context(&mut self, name: &str) {
        if let Some(index) = self
            .contexts
            .iter()
            .position(|context| context.name == name)
        {
            let removed = self.contexts.remove(index);
            if !self
                .contexts
                .iter()
                .any(|context| context.context.endpoint == removed.context.endpoint)
            {
                self.endpoints
                    .retain(|endpoint| endpoint.name != removed.context.endpoint);
            }
            if let Some(user) = &removed.context.user
                && !self
                    .contexts
                    .iter()
                    .any(|context| context.context.user.as_ref() == Some(user))
            {
                self.users.retain(|candidate| &candidate.name != user);
            }
        }
        if self.current_context == name {
            self.current_context = self
                .contexts
                .first()
                .map(|context| context.name.clone())
                .unwrap_or_default();
        }
    }

    /// The endpoint of the context called `name`.
    pub fn endpoint_of(&self, name: &str) -> Option<&Endpoint> {
        let context = self.contexts.iter().find(|context| context.name == name)?;
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.name == context.context.endpoint)
    }

    /// The user of the context called `name`, if it has one.
    pub fn user_of(&self, name: &str) -> Option<&User> {
        let user = self
            .contexts
            .iter()
            .find(|context| context.name == name)?
            .context
            .user
            .as_deref()?;
        self.users.iter().find(|candidate| candidate.name == user)
    }

    /// Another context that uses the endpoint the context called `name` does,
    /// or another endpoint that runs in the same container.
    pub fn context_sharing_container(&self, name: &str) -> Option<&str> {
        let endpoint = self.endpoint_of(name)?;
        // An empty id is no container: two of them are not the same one.
        let container = endpoint
            .container()
            .map(|container| container.id.as_str())
            .filter(|id| !id.trim().is_empty());
        self.contexts
            .iter()
            .filter(|context| context.name != name)
            .find(|context| {
                context.context.endpoint == endpoint.name
                    || container.is_some_and(|id| {
                        self.endpoints
                            .iter()
                            .find(|other| other.name == context.context.endpoint)
                            .and_then(Endpoint::container)
                            .is_some_and(|other| other.id == id)
                    })
            })
            .map(|context| context.name.as_str())
    }

    /// The first port from 1433 no endpoint uses and `is_available` says
    /// nothing answers on.
    pub fn free_tds_port(&self, is_available: impl Fn(u16) -> bool) -> Result<u16, ConfigError> {
        (FIRST_TDS_PORT..LAST_TDS_PORT)
            .find(|port| {
                !self
                    .endpoints
                    .iter()
                    .any(|endpoint| endpoint.endpoint.port == *port)
                    && is_available(*port)
            })
            .ok_or(ConfigError::NoFreePort)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container_context<'a>(name: &'a str, port: u16) -> NewContainerContext<'a> {
        NewContainerContext {
            context_name: name,
            image: "mcr.microsoft.com/mssql/server:latest",
            sql_address: "127.0.0.1",
            port,
            container_id: "abc123",
            runtime: None,
            username: "alice",
            password: "p@ss",
            password_encryption: PasswordEncryption::None,
        }
    }

    #[test]
    fn debug_output_of_a_new_container_context_hides_the_password() {
        let mut context = container_context("mssql", 1433);
        context.password = "Sup3r-S3cret!";
        let shown = format!("{context:?}");
        assert!(!shown.contains("Sup3r-S3cret!"));
        assert!(shown.contains("alice"));
    }

    #[test]
    fn a_new_container_context_gets_an_endpoint_a_user_and_becomes_current() {
        let mut config = SqlConfig::default();
        let name = config
            .add_container_context(container_context("mssql", 1433))
            .unwrap();
        assert_eq!(name, "mssql");
        assert_eq!(config.current_context, "mssql");

        let current = config.current().unwrap();
        assert_eq!(current.endpoint.endpoint.address, "127.0.0.1");
        assert_eq!(current.endpoint.endpoint.port, 1433);
        assert_eq!(current.endpoint.container().unwrap().id, "abc123");
        let user = current.user.unwrap();
        assert_eq!(user.name, "alice@mssql");
        let auth = user.basic_auth.as_ref().unwrap();
        assert_eq!(auth.username, "alice");
        assert_eq!(auth.password_encryption, "none");
        assert_eq!(auth.password, "cEBzcw==");
    }

    #[test]
    fn a_taken_name_gets_the_next_number() {
        let mut config = SqlConfig::default();
        config
            .add_container_context(container_context("mssql", 1433))
            .unwrap();
        let second = config
            .add_container_context(container_context("mssql", 1434))
            .unwrap();
        let third = config
            .add_container_context(container_context("mssql", 1435))
            .unwrap();
        assert_eq!((second.as_str(), third.as_str()), ("mssql2", "mssql3"));
        assert_eq!(config.endpoints[2].name, "mssql3");
        assert_eq!(config.users[1].name, "alice@mssql2");
    }

    #[test]
    fn a_name_whose_user_is_taken_is_not_free() {
        let mut config = SqlConfig::default();
        config.users.push(User {
            name: "alice@mssql".into(),
            authentication_type: BASIC_AUTHENTICATION.into(),
            basic_auth: None,
        });
        assert_eq!(config.unique_context_name("mssql", "alice"), "mssql2");
        assert_eq!(config.unique_context_name("mssql", "bob"), "mssql");
    }

    #[test]
    fn every_value_is_required() {
        let mut config = SqlConfig::default();
        let mut new = container_context("mssql", 1433);
        new.port = 0;
        assert!(matches!(
            config.add_container_context(new),
            Err(ConfigError::MissingValue("the port number"))
        ));
        let mut new = container_context("mssql", 1433);
        new.container_id = "";
        assert!(matches!(
            config.add_container_context(new),
            Err(ConfigError::MissingValue("the container id"))
        ));
        assert_eq!(config, SqlConfig::default());
    }

    #[test]
    fn current_needs_a_current_context_with_an_endpoint() {
        let mut config = SqlConfig::default();
        assert!(matches!(
            config.current(),
            Err(ConfigError::NoCurrentContext)
        ));
        config.current_context = "gone".into();
        // A name that is no context is not a context without an endpoint.
        assert!(matches!(
            config.current(),
            Err(ConfigError::ContextNotFound(name)) if name == "gone"
        ));
        config.contexts.push(super::super::model::Context {
            name: "gone".into(),
            context: super::super::model::ContextDetails {
                endpoint: "missing".into(),
                user: None,
            },
        });
        assert!(matches!(
            config.current(),
            Err(ConfigError::ContextWithoutEndpoint(name)) if name == "gone"
        ));
    }

    #[test]
    fn contexts_with_empty_container_ids_do_not_share_a_container() {
        let mut config = SqlConfig::default();
        for (name, port) in [("one", 1433), ("two", 1434)] {
            config
                .add_container_context(container_context(name, port))
                .unwrap();
        }
        for endpoint in &mut config.endpoints {
            endpoint
                .asset
                .as_mut()
                .unwrap()
                .container
                .as_mut()
                .unwrap()
                .id = String::new();
        }
        assert_eq!(config.context_sharing_container("one"), None);
        assert_eq!(config.context_sharing_container("two"), None);
    }

    #[test]
    fn the_container_id_of_an_endpoint_without_a_container_is_an_error() {
        let mut config = SqlConfig::default();
        config
            .add_container_context(container_context("mssql", 1433))
            .unwrap();
        assert_eq!(config.current_container_id().unwrap(), "abc123");
        config.endpoints[0].asset = None;
        assert!(matches!(
            config.current_container_id(),
            Err(ConfigError::NoContainer)
        ));
    }

    #[test]
    fn a_container_with_an_empty_id_has_no_id() {
        let mut config = SqlConfig::default();
        config
            .add_container_context(container_context("mssql", 1433))
            .unwrap();
        config.endpoints[0]
            .asset
            .as_mut()
            .unwrap()
            .container
            .as_mut()
            .unwrap()
            .id = " ".into();
        assert!(matches!(
            config.current_container_id(),
            Err(ConfigError::MissingValue(_))
        ));
    }

    #[test]
    fn removing_the_current_context_removes_its_endpoint_and_user_and_picks_the_first_left() {
        let mut config = SqlConfig::default();
        config
            .add_container_context(container_context("one", 1433))
            .unwrap();
        config
            .add_container_context(container_context("two", 1434))
            .unwrap();
        assert_eq!(config.current_context, "two");

        config.remove_context("two");
        assert_eq!(config.current_context, "one");
        assert_eq!(config.contexts.len(), 1);
        assert_eq!(config.endpoints.len(), 1);
        assert_eq!(config.users.len(), 1);

        config.remove_context("one");
        assert_eq!(config.current_context, "");
        assert!(!config.has_endpoints());
        assert!(config.users.is_empty());
    }

    #[test]
    fn two_endpoints_of_one_container_share_it() {
        let mut config = SqlConfig::default();
        config
            .add_container_context(container_context("one", 1433))
            .unwrap();
        config
            .add_container_context(NewContainerContext {
                container_id: "def456",
                ..container_context("two", 1434)
            })
            .unwrap();
        assert_eq!(config.context_sharing_container("one"), None);

        let container = config.endpoints[0].container().unwrap().id.clone();
        config.endpoints[1]
            .asset
            .as_mut()
            .unwrap()
            .container
            .as_mut()
            .unwrap()
            .id = container;
        assert_eq!(config.context_sharing_container("one"), Some("two"));
        assert_eq!(config.context_sharing_container("two"), Some("one"));
    }

    #[test]
    fn removing_a_context_keeps_what_another_context_uses() {
        let mut config = SqlConfig::default();
        config
            .add_container_context(container_context("one", 1433))
            .unwrap();
        config.contexts.push(Context {
            context: config.contexts[0].context.clone(),
            name: "alias".into(),
        });
        assert_eq!(config.context_sharing_container("one"), Some("alias"));
        assert_eq!(config.context_sharing_container("missing"), None);

        config.remove_context("one");
        assert_eq!(config.endpoints.len(), 1);
        assert_eq!(config.users.len(), 1);
        assert_eq!(config.context_sharing_container("alias"), None);
        // Another context was current, so the current one does not change.
        config.current_context = "alias".into();
        config
            .add_container_context(container_context("three", 1434))
            .unwrap();
        config.current_context = "alias".into();
        config.remove_context("three");
        assert_eq!(config.current_context, "alias");

        config.remove_context("alias");
        assert!(config.endpoints.is_empty() && config.users.is_empty());
    }

    #[test]
    fn the_free_port_skips_ports_endpoints_use_and_ports_that_answer() {
        let mut config = SqlConfig::default();
        assert_eq!(config.free_tds_port(|_| true).unwrap(), 1433);

        config
            .add_container_context(container_context("one", 1433))
            .unwrap();
        assert_eq!(config.free_tds_port(|_| true).unwrap(), 1434);
        assert_eq!(config.free_tds_port(|port| port != 1434).unwrap(), 1435);
    }

    #[test]
    fn a_search_that_finds_no_port_is_an_error() {
        let config = SqlConfig::default();
        assert!(matches!(
            config.free_tds_port(|_| false),
            Err(ConfigError::NoFreePort)
        ));
    }
}
