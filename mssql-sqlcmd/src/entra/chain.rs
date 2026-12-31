// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::sync::Arc;

use azure_core::Error;
use azure_core::credentials::{AccessToken, TokenCredential};
use azure_core::error::ErrorKind;

/// A credential of a [`Chain`], or why it could not be made.
type LinkCredential = Result<Arc<dyn TokenCredential>, String>;

/// One credential of a [`Chain`]: the credential, or why it could not be made.
pub struct Link {
    pub name: &'static str,
    pub credential: LinkCredential,
}

/// Credentials tried in order until one gives a token.
#[derive(Debug)]
pub struct Chain {
    name: &'static str,
    links: Vec<(&'static str, LinkCredential)>,
}

impl Chain {
    pub fn new(name: &'static str, links: Vec<Link>) -> Self {
        Self {
            name,
            links: links
                .into_iter()
                .map(|link| (link.name, link.credential))
                .collect(),
        }
    }

    /// The names of the links, each with whether its credential could be made.
    #[cfg(test)]
    pub(crate) fn links(&self) -> Vec<(&'static str, bool)> {
        self.links
            .iter()
            .map(|(name, credential)| (*name, credential.is_ok()))
            .collect()
    }
}

#[async_trait::async_trait]
impl TokenCredential for Chain {
    async fn get_token(
        &self,
        scopes: &[&str],
        options: Option<azure_core::credentials::TokenRequestOptions<'_>>,
    ) -> azure_core::Result<AccessToken> {
        let mut failures = Vec::new();
        for (name, credential) in &self.links {
            match credential {
                Ok(credential) => match credential.get_token(scopes, options.clone()).await {
                    Ok(token) => {
                        tracing::debug!("{} got a token from {name}", self.name);
                        return Ok(token);
                    }
                    Err(error) => failures.push(format!("{name}: {error}")),
                },
                Err(unavailable) => failures.push(format!("{name}: {unavailable}")),
            }
        }
        Err(Error::with_message(
            ErrorKind::Credential,
            format!(
                "{}: failed to acquire a token.\nAttempted credentials:\n\t{}",
                self.name,
                failures.join("\n\t")
            ),
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use azure_core::credentials::Secret;
    use azure_core::time::OffsetDateTime;

    use super::*;

    /// A credential that answers as it was told, and counts its requests.
    #[derive(Debug)]
    pub(crate) struct Scripted {
        pub answer: Result<&'static str, &'static str>,
        pub scopes: Mutex<Vec<String>>,
    }

    impl Scripted {
        pub(crate) fn token(token: &'static str) -> Arc<Self> {
            Arc::new(Self {
                answer: Ok(token),
                scopes: Mutex::default(),
            })
        }

        pub(crate) fn failing(message: &'static str) -> Arc<Self> {
            Arc::new(Self {
                answer: Err(message),
                scopes: Mutex::default(),
            })
        }
    }

    #[async_trait::async_trait]
    impl TokenCredential for Scripted {
        async fn get_token(
            &self,
            scopes: &[&str],
            _options: Option<azure_core::credentials::TokenRequestOptions<'_>>,
        ) -> azure_core::Result<AccessToken> {
            self.scopes
                .lock()
                .unwrap()
                .extend(scopes.iter().map(|scope| scope.to_string()));
            match self.answer {
                Ok(token) => Ok(AccessToken::new(
                    Secret::from(token),
                    OffsetDateTime::now_utc() + std::time::Duration::from_secs(3600),
                )),
                Err(message) => Err(Error::with_message(ErrorKind::Credential, message)),
            }
        }
    }

    fn run(chain: &Chain) -> azure_core::Result<AccessToken> {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(chain.get_token(&["scope"], None))
    }

    #[test]
    fn the_first_credential_that_gives_a_token_wins_and_later_ones_are_not_asked() {
        let first = Scripted::token("one");
        let second = Scripted::token("two");
        let chain = Chain::new(
            "Chain",
            vec![
                Link {
                    name: "first",
                    credential: Ok(first.clone()),
                },
                Link {
                    name: "second",
                    credential: Ok(second.clone()),
                },
            ],
        );
        assert_eq!(run(&chain).unwrap().token.secret(), "one");
        assert_eq!(*first.scopes.lock().unwrap(), ["scope"]);
        assert!(second.scopes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_credential_that_is_unavailable_or_fails_is_skipped() {
        let chain = Chain::new(
            "Chain",
            vec![
                Link {
                    name: "missing",
                    credential: Err("not configured".into()),
                },
                Link {
                    name: "broken",
                    credential: Ok(Scripted::failing("refused")),
                },
                Link {
                    name: "working",
                    credential: Ok(Scripted::token("three")),
                },
            ],
        );
        assert_eq!(run(&chain).unwrap().token.secret(), "three");
    }

    #[test]
    fn when_none_gives_a_token_the_error_says_what_each_did() {
        let chain = Chain::new(
            "Chain",
            vec![
                Link {
                    name: "missing",
                    credential: Err("not configured".into()),
                },
                Link {
                    name: "broken",
                    credential: Ok(Scripted::failing("refused")),
                },
            ],
        );
        let message = run(&chain).unwrap_err().to_string();
        for expected in [
            "Chain: failed to acquire a token",
            "missing: not configured",
            "broken: ",
            "refused",
        ] {
            assert!(message.contains(expected), "{expected} is not in {message}");
        }
    }
}
