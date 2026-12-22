// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Which container runtime a command works with, said to the user, and what
//! is said when there is none.

use std::rc::Rc;

use super::config::RuntimeDetails;
use super::environment::Environment;
use super::error::CommandError;
use super::output::Output;
use crate::container::{ContainerRuntime, Found, RuntimeRequest, SelectError, Selected};
use crate::i18n::tr;

/// An address of a runtime to show where `--runtime` takes one.
const EXAMPLE_ADDRESS: &str = if cfg!(windows) {
    "npipe:////./pipe/podman-machine-default"
} else {
    "unix:///run/user/1000/podman/podman.sock"
};

/// Chooses the runtime a new container is made in, and says which it is, and
/// which others could have been.
pub fn choose(
    env: &Environment<'_>,
    request: &RuntimeRequest,
    out: &mut Output,
) -> Result<Selected, CommandError> {
    let selected = env.runtimes.select(request).map_err(runtime_error)?;
    out.info(&tr(
        "modern.runtime.using",
        &[
            ("runtime", &selected.identity.display),
            ("address", &selected.destination.address),
        ],
    ));
    if let Some(first) = selected.others.first() {
        out.info(&tr(
            "modern.runtime.also_found",
            &[
                ("others", &describe_all(&selected.others)),
                ("option", &choose_option(first)),
            ],
        ));
    }
    Ok(selected)
}

/// The runtime a container that exists was made in. One made before sqlcmd
/// kept the runtime, or by go-sqlcmd, has none kept, and is looked for as a
/// new container's runtime is.
pub fn of_container(
    env: &Environment<'_>,
    saved: Option<&RuntimeDetails>,
    out: &mut Output,
) -> Result<Rc<dyn ContainerRuntime>, CommandError> {
    let Some(saved) = saved else {
        return Ok(choose(env, &RuntimeRequest::Auto, out)?.runtime);
    };
    let destination = crate::container::Destination {
        provider: saved.provider.clone(),
        address: saved.address.clone(),
    };
    match env.runtimes.reopen(&destination) {
        Ok(selected) => Ok(selected.runtime),
        Err(SelectError::SavedUnreachable { error, .. }) => Err(CommandError::new(tr(
            "modern.runtime.saved_unreachable",
            &[
                ("runtime", &runtime_name(saved)),
                ("address", &saved.address),
                ("error", &*error),
            ],
        ))
        .with_suggestions(vec![tr("modern.runtime.hint_start", &[])])),
        Err(other) => Err(runtime_error(other)),
    }
}

/// What a container's context keeps of the runtime it was made in.
pub fn details_of(selected: &Selected) -> RuntimeDetails {
    RuntimeDetails {
        provider: selected.destination.provider.clone(),
        address: selected.destination.address.clone(),
        name: selected.identity.name.clone(),
    }
}

fn runtime_name(saved: &RuntimeDetails) -> String {
    if saved.name.is_empty() {
        saved.provider.clone()
    } else {
        saved.name.clone()
    }
}

fn describe(found: &Found) -> String {
    format!("{} ({})", found.identity.display, found.destination.address)
}

fn describe_all(found: &[Found]) -> String {
    found.iter().map(describe).collect::<Vec<_>>().join("; ")
}

/// How the user asks for `found` next time.
fn choose_option(found: &Found) -> String {
    format!("--runtime {}", found.identity.name)
}

fn found_hint(found: &[Found]) -> Option<String> {
    found.first().map(|first| {
        tr(
            "modern.runtime.hint_found",
            &[
                ("found", &describe_all(found)),
                ("option", &choose_option(first)),
            ],
        )
    })
}

/// What stopped a runtime from being chosen, and what to do about it.
pub fn runtime_error(error: SelectError) -> CommandError {
    let address_hint = || {
        tr(
            "modern.runtime.hint_address",
            &[("example", &EXAMPLE_ADDRESS)],
        )
    };
    let start_hint = || tr("modern.runtime.hint_start", &[]);
    match error {
        SelectError::UnknownName { name, known } => CommandError::new(tr(
            "modern.runtime.unknown_name",
            &[("name", &name), ("known", &known.join(", "))],
        ))
        .with_suggestions(vec![address_hint()]),
        SelectError::BadAddress { address, reason } => CommandError::new(tr(
            "modern.runtime.bad_address",
            &[("address", &address), ("reason", &reason)],
        ))
        .with_suggestions(vec![address_hint()]),
        SelectError::AddressUnreachable { address, reason } => CommandError::new(tr(
            "modern.runtime.address_unreachable",
            &[("address", &address), ("reason", &reason)],
        ))
        .with_suggestions(vec![start_hint()]),
        SelectError::NotFound {
            wanted: None,
            found: _,
        } => CommandError::new(tr("modern.runtime.not_found", &[])).with_suggestions(vec![
            tr("modern.create.hint_runtime_installed", &[]),
            tr(
                "modern.create.hint_runtime_running",
                &[("podman", &"podman ps"), ("docker", &"docker ps")],
            ),
            address_hint(),
        ]),
        SelectError::NotFound {
            wanted: Some(name),
            found,
        } => {
            let mut suggestions = vec![start_hint()];
            suggestions.extend(found_hint(&found));
            CommandError::new(tr("modern.runtime.name_not_found", &[("name", &name)]))
                .with_suggestions(suggestions)
        }
        SelectError::ConfiguredUnreachable {
            source,
            address,
            reason,
            alternatives,
        } => {
            let mut suggestions = vec![start_hint()];
            suggestions.extend(found_hint(&alternatives));
            CommandError::new(tr(
                "modern.runtime.configured_unreachable",
                &[
                    ("source", &source),
                    ("address", &address),
                    ("reason", &reason),
                ],
            ))
            .with_suggestions(suggestions)
        }
        SelectError::SavedUnreachable { destination, error } => CommandError::new(tr(
            "modern.runtime.saved_unreachable",
            &[
                ("runtime", &destination.provider),
                ("address", &destination.address),
                ("error", &*error),
            ],
        ))
        .with_suggestions(vec![start_hint()]),
        SelectError::UnknownProvider(provider) => CommandError::new(tr(
            "modern.runtime.unknown_provider",
            &[("provider", &provider)],
        )),
        SelectError::Open(error) => {
            CommandError::new(error.to_string()).with_suggestions(vec![start_hint()])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::environment::RuntimeResolver;
    use super::super::error::Hints;
    use super::super::testing::{Harness, RUNTIME_ADDRESS};
    use super::*;
    use crate::container::{ContainerError, Destination, Identity};

    fn podman() -> Found {
        Found {
            identity: Identity {
                name: "podman".into(),
                display: "Podman 5.8.11".into(),
            },
            destination: Destination {
                provider: "engine".into(),
                address: "npipe:////./pipe/podman-machine-default".into(),
            },
        }
    }

    fn suggestions(error: &CommandError) -> Vec<String> {
        match error.hints() {
            Hints::Suggestions(suggestions) => suggestions.clone(),
            other => panic!("no suggestions: {other:?}"),
        }
    }

    fn address_hint() -> String {
        format!(
            "Give the address of a Docker-compatible runtime instead, for example {EXAMPLE_ADDRESS}"
        )
    }

    #[test]
    fn a_name_nobody_answers_to_lists_the_names_and_offers_an_address() {
        let error = runtime_error(SelectError::UnknownName {
            name: "wslc".into(),
            known: vec!["docker".into(), "podman".into()],
        });
        assert_eq!(
            error.message(),
            "wslc is not a container runtime sqlcmd knows (docker, podman)"
        );
        assert_eq!(suggestions(&error), [address_hint()]);
    }

    #[test]
    fn an_address_that_cannot_be_used_says_why() {
        let error = runtime_error(SelectError::BadAddress {
            address: "tcp://10.0.0.1:2375".into(),
            reason: "`10.0.0.1` is not on this computer".into(),
        });
        assert_eq!(
            error.message(),
            "tcp://10.0.0.1:2375 cannot be used: `10.0.0.1` is not on this computer"
        );
        let error = runtime_error(SelectError::AddressUnreachable {
            address: "unix:///gone.sock".into(),
            reason: "no such file".into(),
        });
        assert_eq!(
            error.message(),
            "No container runtime answers at unix:///gone.sock: no such file"
        );
        assert!(suggestions(&error)[0].contains("Start it and try again"));
    }

    #[test]
    fn no_runtime_at_all_says_how_to_get_one_and_how_to_point_at_one() {
        let error = runtime_error(SelectError::NotFound {
            wanted: None,
            found: Vec::new(),
        });
        assert_eq!(error.message(), "No container runtime was found");
        let hints = suggestions(&error);
        assert!(hints[0].contains("installed on this machine"), "{hints:?}");
        assert!(hints[1].contains("`podman ps`") && hints[1].contains("`docker ps`"));
        assert_eq!(hints[2], address_hint());
    }

    #[test]
    fn a_name_nothing_running_answers_to_offers_what_is_running() {
        let error = runtime_error(SelectError::NotFound {
            wanted: Some("docker".into()),
            found: vec![podman()],
        });
        assert_eq!(error.message(), "No running docker runtime was found");
        let hints = suggestions(&error);
        assert!(hints[0].contains("Start it and try again"));
        assert_eq!(
            hints[1],
            "Running now: Podman 5.8.11 (npipe:////./pipe/podman-machine-default). Choose one with --runtime podman"
        );
        // Nothing else is running: nothing to offer.
        let error = runtime_error(SelectError::NotFound {
            wanted: Some("docker".into()),
            found: Vec::new(),
        });
        assert_eq!(suggestions(&error).len(), 1);
    }

    #[test]
    fn a_configured_runtime_that_is_down_is_named_with_where_it_was_configured() {
        let error = runtime_error(SelectError::ConfiguredUnreachable {
            source: "the Docker context desktop-linux".into(),
            address: "npipe:////./pipe/dockerDesktopLinuxEngine".into(),
            reason: "the pipe is not there".into(),
            alternatives: vec![podman()],
        });
        assert_eq!(
            error.message(),
            "The container runtime that the Docker context desktop-linux points to is not reachable (npipe:////./pipe/dockerDesktopLinuxEngine): the pipe is not there"
        );
        let hints = suggestions(&error);
        assert!(hints[0].contains("Start it and try again"));
        assert!(
            hints[1].starts_with("Running now: Podman 5.8.11"),
            "{hints:?}"
        );
    }

    #[test]
    fn a_runtime_this_sqlcmd_does_not_have_and_one_that_will_not_open_are_reported() {
        let error = runtime_error(SelectError::UnknownProvider("wslc".into()));
        assert_eq!(
            error.message(),
            "This context was created in a container runtime this sqlcmd does not support (wslc)"
        );
        let error = runtime_error(SelectError::Open(ContainerError::EmptyId));
        assert_eq!(error.message(), "a container id must not be empty");
        assert!(suggestions(&error)[0].contains("Start it and try again"));
    }

    #[test]
    fn what_a_context_keeps_of_its_runtime_is_where_it_is_and_what_it_said_it_was() {
        let harness = Harness::new();
        let selected = harness.runtimes.select(&RuntimeRequest::Auto).ok().unwrap();
        assert_eq!(
            details_of(&selected),
            RuntimeDetails {
                provider: "engine".into(),
                address: RUNTIME_ADDRESS.into(),
                name: "docker".into(),
            }
        );
    }
}
