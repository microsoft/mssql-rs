// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What a method is given to work with: the command line's values and the
//! environment.

use std::fmt;

/// Where the `AZURE_*` and related environment variables are read from.
pub trait Env {
    /// The variable's value, or `None` when it is not set or is empty (go's
    /// `os.Getenv` does not tell the two apart).
    fn var(&self, name: &str) -> Option<String>;
}

/// The process's environment.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|value| !value.is_empty())
    }
}

/// What sqlcmd's command line gives a method to work with.
#[derive(Clone, Default)]
pub struct Inputs {
    /// `-U`: for the methods that take one, `client id` or `client id@tenant id`.
    pub user: String,
    /// `-P`: a client secret, or for `ActiveDirectoryClientAssertion` the
    /// assertion itself.
    pub password: String,
    /// `-S`: the server, which decides the audience of the token.
    pub server: String,
}

impl fmt::Debug for Inputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Inputs")
            .field("user", &self.user)
            .field("password", &"<hidden>")
            .field("server", &self.server)
            .finish()
    }
}

/// `user` as the client id and the tenant id it names: `client@tenant`. A user
/// with no `@`, or one at either end, is all client id.
pub fn split_client_and_tenant(user: &str) -> (&str, &str) {
    match user.find('@') {
        Some(at) if at >= 1 && at + 1 < user.len() => (&user[..at], &user[at + 1..]),
        _ => (user, ""),
    }
}

/// The audience a token for `server` is asked for: Azure SQL's, as the cloud
/// the server's name belongs to has it. A server whose name says nothing is
/// taken to be in the public cloud.
///
/// go-sqlcmd takes the audience from the server's login response; a token is
/// acquired here before sqlcmd connects, so the name is what there is to go by.
pub fn scope_for_server(server: &str) -> &'static str {
    // `tcp:host,1433`, `host\instance` and `host,1433` are all host `host`.
    let name = server.trim();
    let name = name.split_once(':').map_or(name, |(_, rest)| rest);
    let host = name
        .split([',', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if host.ends_with(".database.usgovcloudapi.net") {
        "https://database.usgovcloudapi.net/.default"
    } else if host.ends_with(".database.chinacloudapi.cn") {
        "https://database.chinacloudapi.cn/.default"
    } else {
        "https://database.windows.net/.default"
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use super::*;

    /// An environment made of the variables it is given.
    #[derive(Default)]
    pub(crate) struct FakeEnv(pub HashMap<String, String>);

    impl FakeEnv {
        pub(crate) fn with(variables: &[(&str, &str)]) -> Self {
            Self(
                variables
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
            )
        }
    }

    impl Env for FakeEnv {
        fn var(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned().filter(|value| !value.is_empty())
        }
    }

    #[test]
    fn a_user_is_split_at_the_at_sign() {
        assert_eq!(split_client_and_tenant("app@tenant"), ("app", "tenant"));
        assert_eq!(split_client_and_tenant("app"), ("app", ""));
        assert_eq!(split_client_and_tenant("@tenant"), ("@tenant", ""));
        assert_eq!(split_client_and_tenant("app@"), ("app@", ""));
        assert_eq!(split_client_and_tenant(""), ("", ""));
        assert_eq!(split_client_and_tenant("a@b@c"), ("a", "b@c"));
    }

    #[test]
    fn the_audience_follows_the_cloud_of_the_server() {
        let public = "https://database.windows.net/.default";
        for server in [
            "",
            "myserver.database.windows.net",
            "tcp:myserver.database.windows.net,1433",
            "MYSERVER.DATABASE.WINDOWS.NET\\instance",
            "localhost",
            "10.0.0.4,1433",
        ] {
            assert_eq!(scope_for_server(server), public, "{server}");
        }
        assert_eq!(
            scope_for_server("tcp:s.database.usgovcloudapi.net,1433"),
            "https://database.usgovcloudapi.net/.default"
        );
        assert_eq!(
            scope_for_server("s.database.chinacloudapi.cn"),
            "https://database.chinacloudapi.cn/.default"
        );
    }

    #[test]
    fn an_empty_variable_is_not_set() {
        let env = FakeEnv::with(&[("A", ""), ("B", "x")]);
        assert_eq!(env.var("A"), None);
        assert_eq!(env.var("B").as_deref(), Some("x"));
        assert_eq!(env.var("C"), None);
    }

    #[test]
    fn the_password_is_not_in_debug_output() {
        let inputs = Inputs {
            user: "app".into(),
            password: "hunter2".into(),
            server: "s".into(),
        };
        assert!(!format!("{inputs:?}").contains("hunter2"));
    }
}
