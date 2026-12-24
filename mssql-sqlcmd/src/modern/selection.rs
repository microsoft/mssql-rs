// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Which container runtime a command works with, said to the user, and what
//! is said when there is none.

use super::config::RuntimeDetails;
use super::environment::Environment;
use super::error::CommandError;
use super::output::Output;
use super::shell::CommandLine;
use crate::container::{Found, RuntimeRequest, SelectError, Selected};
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
    let known = env.runtimes.names();
    let selected = env
        .runtimes
        .select(request)
        .map_err(|error| runtime_error(error, &known))?;
    out.info(&tr(
        "modern.runtime.using",
        &[
            ("runtime", &selected.identity.display),
            ("address", &selected.destination.address),
        ],
    ));
    if let Some(first) = selected.others.first() {
        let chosen = Found {
            identity: selected.identity.clone(),
            destination: selected.destination.clone(),
        };
        let everyone: Vec<&Found> = std::iter::once(&chosen).chain(&selected.others).collect();
        let option = choose_option(first, &everyone, &known);
        out.info(&option.introduced_by(tr(
            "modern.runtime.also_found",
            &[
                ("others", &describe_all(&selected.others)),
                ("option", &option.text()),
            ],
        )));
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
) -> Result<Selected, CommandError> {
    let Some(saved) = saved else {
        return choose(env, &RuntimeRequest::Auto, out);
    };
    let destination = crate::container::Destination {
        provider: saved.provider.clone(),
        address: saved.address.clone(),
    };
    match env.runtimes.reopen(&destination) {
        Ok(selected) => Ok(selected),
        Err(SelectError::SavedUnreachable { error, .. }) => Err(CommandError::new(tr(
            "modern.runtime.saved_unreachable",
            &[
                ("runtime", &runtime_name(saved)),
                ("address", &saved.address),
                ("error", &*error),
            ],
        ))
        .with_suggestions(vec![tr("modern.runtime.hint_start", &[])])),
        Err(other) => Err(runtime_error(other, &env.runtimes.names())),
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

/// How the user asks for `found` next time. Its name does it when `--runtime`
/// takes that name and no other runtime of those that were found has it;
/// otherwise the name would not pick `found`, or would not be accepted, and the
/// address does.
fn choose_option(found: &Found, everyone: &[&Found], known: &[String]) -> CommandLine {
    let name = &found.identity.name;
    let only_one = everyone
        .iter()
        .filter(|other| other.identity.name == *name)
        .count()
        == 1;
    let option = CommandLine::new("--runtime");
    if only_one && known.contains(name) {
        option.word(name)
    } else {
        option.value(&found.destination.address)
    }
}

fn found_hint(found: &[Found], known: &[String]) -> Option<String> {
    found.first().map(|first| {
        let everyone: Vec<&Found> = found.iter().collect();
        let option = choose_option(first, &everyone, known);
        option.introduced_by(tr(
            "modern.runtime.hint_found",
            &[("found", &describe_all(found)), ("option", &option.text())],
        ))
    })
}

/// What stopped a runtime from being chosen, and what to do about it. `known`
/// are the names `--runtime` takes.
pub fn runtime_error(error: SelectError, known: &[String]) -> CommandError {
    // Every way `--runtime` takes a runtime, for the errors that say what to
    // give instead.
    let choose_hint = || {
        let names = known
            .iter()
            .map(|name| format!("--runtime {name}"))
            .collect::<Vec<_>>()
            .join(", ");
        tr(
            "modern.runtime.hint_choose",
            &[("names", &names), ("example", &EXAMPLE_ADDRESS)],
        )
    };
    let start_hint = || tr("modern.runtime.hint_start", &[]);
    match error {
        SelectError::UnknownName { name, known } => CommandError::new(tr(
            "modern.runtime.unknown_name",
            &[("name", &name), ("known", &known.join(", "))],
        ))
        .with_suggestions(vec![choose_hint()]),
        SelectError::BadAddress { address, reason } => CommandError::new(tr(
            "modern.runtime.bad_address",
            &[("address", &address), ("reason", &reason)],
        ))
        .with_suggestions(vec![choose_hint()]),
        SelectError::AddressUnreachable { address, reason } => CommandError::new(tr(
            "modern.runtime.address_unreachable",
            &[("address", &address), ("reason", &reason)],
        ))
        .with_suggestions(vec![start_hint(), choose_hint()]),
        SelectError::NotFound {
            wanted: None,
            found: _,
        } => CommandError::new(tr("modern.runtime.not_found", &[])).with_suggestions(vec![
            tr("modern.create.hint_runtime_installed", &[]),
            tr(
                "modern.create.hint_runtime_running",
                &[("podman", &"podman ps"), ("docker", &"docker ps")],
            ),
            choose_hint(),
        ]),
        SelectError::NotFound {
            wanted: Some(name),
            found,
        } => {
            let mut suggestions = vec![start_hint()];
            suggestions.extend(found_hint(&found, known));
            // With nothing else running there is nothing specific to offer.
            if found.is_empty() {
                suggestions.push(choose_hint());
            }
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
            suggestions.extend(found_hint(&alternatives, known));
            if alternatives.is_empty() {
                suggestions.push(choose_hint());
            }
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

    fn known() -> Vec<String> {
        vec!["docker".into(), "podman".into()]
    }

    fn error_of(error: SelectError) -> CommandError {
        runtime_error(error, &known())
    }

    fn suggestions(error: &CommandError) -> Vec<String> {
        match error.hints() {
            Hints::Suggestions(suggestions) => suggestions.clone(),
            other => panic!("no suggestions: {other:?}"),
        }
    }

    fn choose_hint() -> String {
        format!(
            "Use --runtime docker, --runtime podman, --runtime auto (the default), or the address of a Docker-compatible runtime, for example {EXAMPLE_ADDRESS}"
        )
    }

    #[test]
    fn a_runtime_is_chosen_by_its_name_only_when_the_name_picks_it() {
        let other_podman = Found {
            destination: Destination {
                provider: "engine".into(),
                address: "unix:///run/user/1000/podman/podman.sock".into(),
            },
            ..podman()
        };
        let moby = Found {
            identity: Identity {
                name: "moby-lite".into(),
                display: "Moby Lite".into(),
            },
            destination: Destination {
                provider: "engine".into(),
                address: "unix:///run/moby.sock".into(),
            },
        };
        let option = |found: &Found, everyone: &[&Found]| {
            choose_option(found, everyone, &known()).text().to_string()
        };

        // A name that is alone and that `--runtime` takes.
        assert_eq!(option(&podman(), &[&podman()]), "--runtime podman");
        // Two runtimes that say they are Podman: the name would pick either.
        assert_eq!(
            option(&other_podman, &[&podman(), &other_podman]),
            "--runtime unix:///run/user/1000/podman/podman.sock"
        );
        // A runtime that says it is another one is no better off, even when
        // the one with the same name is the chosen one.
        assert_eq!(
            option(&podman(), &[&other_podman, &podman()]),
            "--runtime npipe:////./pipe/podman-machine-default"
        );
        // A name `--runtime` does not take.
        assert_eq!(option(&moby, &[&moby]), "--runtime unix:///run/moby.sock");
    }

    #[test]
    fn the_hints_of_a_choice_name_an_address_where_a_name_would_not_work() {
        let other_podman = Found {
            destination: Destination {
                provider: "engine".into(),
                address: "unix:///run/podman/podman.sock".into(),
            },
            ..podman()
        };
        let error = error_of(SelectError::NotFound {
            wanted: Some("docker".into()),
            found: vec![podman(), other_podman],
        });
        assert_eq!(
            suggestions(&error)[1],
            "Running now: Podman 5.8.11 (npipe:////./pipe/podman-machine-default); Podman 5.8.11 (unix:///run/podman/podman.sock). Choose one with --runtime npipe:////./pipe/podman-machine-default"
        );

        // Also found, when the chosen runtime has the name of the other.
        let mut harness = Harness::new();
        *harness.runtimes.others.borrow_mut() = vec![Found {
            identity: Identity {
                name: "docker".into(),
                display: "Docker Engine".into(),
            },
            destination: Destination {
                provider: "engine".into(),
                address: "unix:///var/run/docker.sock".into(),
            },
        }];
        harness
            .run(|env, _, out| choose(env, &RuntimeRequest::Auto, out).map(|_| ()))
            .unwrap();
        assert!(
            harness.printed().contains(
                "Also found: Docker Engine (unix:///var/run/docker.sock). Use --runtime unix:///var/run/docker.sock to choose another one\n"
            ),
            "{}",
            harness.printed()
        );
    }

    #[test]
    fn a_runtime_with_a_name_of_its_own_is_chosen_by_name() {
        let mut harness = Harness::new();
        *harness.runtimes.others.borrow_mut() = vec![podman()];
        harness
            .run(|env, _, out| choose(env, &RuntimeRequest::Auto, out).map(|_| ()))
            .unwrap();
        assert!(
            harness
                .printed()
                .contains("Use --runtime podman to choose another one\n"),
            "{}",
            harness.printed()
        );
    }

    #[test]
    fn an_address_the_shell_would_expand_says_it_is_for_powershell() {
        let odd = Found {
            destination: Destination {
                provider: "engine".into(),
                address: "unix:///run/my$socket".into(),
            },
            ..podman()
        };
        let line = CommandLine::for_dialect("--runtime", super::super::shell::Dialect::Windows)
            .value(&odd.destination.address);
        assert!(line.powershell_only());
        assert_eq!(line.text(), "--runtime 'unix:///run/my$socket'");
    }

    #[test]
    fn a_name_nobody_answers_to_lists_the_names_and_offers_an_address() {
        let error = error_of(SelectError::UnknownName {
            name: "wslc".into(),
            known: vec!["docker".into(), "podman".into()],
        });
        assert_eq!(
            error.message(),
            "wslc is not a container runtime sqlcmd knows (docker, podman, auto, or an address)"
        );
        assert_eq!(suggestions(&error), [choose_hint()]);
    }

    #[test]
    fn an_address_that_cannot_be_used_says_why() {
        let error = error_of(SelectError::BadAddress {
            address: "tcp://10.0.0.1:2375".into(),
            reason: "`10.0.0.1` is not on this computer".into(),
        });
        assert_eq!(
            error.message(),
            "tcp://10.0.0.1:2375 cannot be used: `10.0.0.1` is not on this computer"
        );
        assert_eq!(suggestions(&error), [choose_hint()]);
        let error = error_of(SelectError::AddressUnreachable {
            address: "unix:///gone.sock".into(),
            reason: "no such file".into(),
        });
        assert_eq!(
            error.message(),
            "No container runtime answers at unix:///gone.sock: no such file"
        );
        let hints = suggestions(&error);
        assert!(hints[0].contains("Start it and try again"));
        assert_eq!(hints[1], choose_hint());
    }

    #[test]
    fn no_runtime_at_all_says_how_to_get_one_and_how_to_point_at_one() {
        let error = error_of(SelectError::NotFound {
            wanted: None,
            found: Vec::new(),
        });
        assert_eq!(error.message(), "No container runtime was found");
        let hints = suggestions(&error);
        assert!(hints[0].contains("installed on this machine"), "{hints:?}");
        assert!(hints[1].contains("`podman ps`") && hints[1].contains("`docker ps`"));
        assert_eq!(hints[2], choose_hint());
    }

    #[test]
    fn a_name_nothing_running_answers_to_offers_what_is_running() {
        let error = error_of(SelectError::NotFound {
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
        // Nothing else is running: nothing specific to offer, so every way
        // of choosing a runtime is.
        let error = error_of(SelectError::NotFound {
            wanted: Some("docker".into()),
            found: Vec::new(),
        });
        assert_eq!(suggestions(&error).len(), 2);
        assert_eq!(suggestions(&error)[1], choose_hint());
    }

    #[test]
    fn a_configured_runtime_that_is_down_is_named_with_where_it_was_configured() {
        let error = error_of(SelectError::ConfiguredUnreachable {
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
        let error = error_of(SelectError::UnknownProvider("wslc".into()));
        assert_eq!(
            error.message(),
            "This context was created in a container runtime this sqlcmd does not support (wslc)"
        );
        let error = error_of(SelectError::Open(ContainerError::EmptyId));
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
