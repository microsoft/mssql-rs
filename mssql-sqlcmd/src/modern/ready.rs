// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Waiting for SQL Server in a container to accept a login, for `create`,
//! `start` and `delete`: one deadline for the whole wait, whatever it is made
//! of.

use std::time::Duration;

use super::environment::{Clock, Environment};
use super::error::CommandError;
use super::output::Output;
use super::shell::CommandLine;
use super::sql::{CONNECT_TIMEOUT, SqlError, SqlLogin, SqlSession};
use crate::container::{ContainerError, ContainerId, ContainerRuntime, LogWait};
use crate::i18n::tr;

/// How long `create` and `start` wait for SQL Server, from the first thing
/// they wait for to the login that works.
pub const READY_TIMEOUT: Duration = Duration::from_secs(300);

/// How long to wait between two attempts to log in.
pub const RETRY_PAUSE: Duration = Duration::from_secs(2);

/// A moment, fixed when it is made, that time runs out at.
pub struct Deadline<'a> {
    clock: &'a dyn Clock,
    total: Duration,
    ends: Duration,
}

impl<'a> Deadline<'a> {
    pub fn after(clock: &'a dyn Clock, total: Duration) -> Self {
        Self {
            clock,
            total,
            ends: clock.elapsed() + total,
        }
    }

    /// What is left, or `None` when there is nothing.
    pub fn remaining(&self) -> Option<Duration> {
        self.ends
            .checked_sub(self.clock.elapsed())
            .filter(|left| !left.is_zero())
    }

    /// How long the deadline was, from the start.
    pub fn total(&self) -> Duration {
        self.total
    }
}

/// Why SQL Server was not waited for to the end.
#[derive(Debug)]
pub enum ReadyError {
    /// The deadline came, with the last thing that went wrong before it.
    TimedOut {
        after: Duration,
        last: Option<SqlError>,
    },
    /// The container stopped, so SQL Server never will accept anything.
    Exited,
    /// A login failed in a way that waiting does not help.
    Sql(SqlError),
    Container(ContainerError),
}

impl ReadyError {
    /// What happened, as a sentence.
    pub fn describe(&self) -> String {
        match self {
            Self::TimedOut { after, last } => {
                let message = tr("modern.ready.timed_out", &[("seconds", &after.as_secs())]);
                match last {
                    Some(last) => format!("{message}: {last}"),
                    None => message,
                }
            }
            Self::Exited => tr("modern.ready.exited", &[]),
            Self::Sql(error) => error.to_string(),
            Self::Container(error) => error.to_string(),
        }
    }

    /// The error of a command, with what the user can do about it.
    pub fn into_command(self, suggestions: Vec<String>) -> CommandError {
        let error = CommandError::new(self.describe());
        match self {
            Self::TimedOut { .. } | Self::Exited => error.with_suggestions(suggestions),
            Self::Sql(_) | Self::Container(_) => error,
        }
    }
}

/// How to look at a container that SQL Server does not come up in.
pub fn check_suggestions(runtime: &dyn ContainerRuntime, container: &ContainerId) -> Vec<String> {
    vec![
        match runtime.manual_command(&["logs", container.as_str()]) {
            Ok(words) => tr(
                "modern.ready.hint_check",
                &[("command", &CommandLine::from_words(&words).text())],
            ),
            Err(address) => tr(
                "modern.ready.hint_check_runtime",
                &[("id", &container), ("address", &address)],
            ),
        },
    ]
}

/// A wait for SQL Server, on a deadline that is shared by everything it waits
/// for.
pub struct Wait<'a> {
    env: &'a Environment<'a>,
    /// The container SQL Server is in, when there is one to watch: a wait
    /// ends when it stops.
    container: Option<(&'a dyn ContainerRuntime, &'a ContainerId)>,
    deadline: Deadline<'a>,
    announced: bool,
}

impl<'a> Wait<'a> {
    pub fn new(
        env: &'a Environment<'a>,
        container: Option<(&'a dyn ContainerRuntime, &'a ContainerId)>,
        within: Duration,
    ) -> Self {
        Self {
            env,
            container,
            deadline: Deadline::after(env.clock, within),
            announced: false,
        }
    }

    /// Says once that this is going on.
    pub fn announce(&mut self, out: &mut Output) {
        if !self.announced {
            self.announced = true;
            out.info(&tr("modern.delete.waiting_for_sql", &[]));
        }
    }

    /// Waits for the container's log to have a line with `text`. A log that
    /// ends without it is not an end to the wait: the login says whether the
    /// container still runs.
    pub fn for_log(&self, text: &str) -> Result<(), ReadyError> {
        let Some((runtime, container)) = self.container else {
            return Ok(());
        };
        let timed_out = || ReadyError::TimedOut {
            after: self.deadline.total(),
            last: None,
        };
        let remaining = self.deadline.remaining().ok_or_else(timed_out)?;
        match runtime.wait_for_log(container, text, Some(remaining)) {
            Ok(LogWait::Found) => Ok(()),
            Ok(LogWait::StreamEnded) => {
                tracing::trace!("the container's log ended without {text:?}");
                Ok(())
            }
            Err(ContainerError::TimedOut { .. }) => Err(timed_out()),
            Err(error) => Err(ReadyError::Container(error)),
        }
    }

    /// Logs in, again and again until it works, the container stops or the
    /// deadline comes.
    pub fn for_login(
        &mut self,
        login: &SqlLogin,
        out: &mut Output,
    ) -> Result<Box<dyn SqlSession>, ReadyError> {
        let mut last = None;
        loop {
            let timed_out = |last| ReadyError::TimedOut {
                after: self.deadline.total(),
                last,
            };
            if self.deadline.remaining().is_none() {
                return Err(timed_out(last));
            }
            if let Some((runtime, container)) = self.container {
                match runtime.inspect(container) {
                    Ok(Some(state)) if state.running => {}
                    Ok(_) => return Err(ReadyError::Exited),
                    Err(error) => return Err(ReadyError::Container(error)),
                }
            }
            // Asking the runtime took time of its own, so what is left is
            // worked out after it.
            let Some(remaining) = self.deadline.remaining() else {
                return Err(timed_out(last));
            };
            match self.env.sql.connect(login, remaining.min(CONNECT_TIMEOUT)) {
                Ok(session) => return Ok(session),
                // A server that is still starting refuses, or does not answer.
                Err(error @ (SqlError::Connect { .. } | SqlError::ConnectTimedOut { .. })) => {
                    last = Some(error);
                }
                Err(error) => return Err(ReadyError::Sql(error)),
            }
            self.announce(out);
            if let Some(remaining) = self.deadline.remaining() {
                self.env.clock.sleep(RETRY_PAUSE.min(remaining));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{CONTAINER_ID, Harness, not_up_yet};
    use super::*;
    use crate::container::ContainerState;

    fn login() -> SqlLogin {
        SqlLogin {
            address: "127.0.0.1".into(),
            port: 1433,
            username: "alice".into(),
            password: "p@ss".into(),
            database: "master".into(),
        }
    }

    fn container() -> ContainerId {
        ContainerId::new(CONTAINER_ID).unwrap()
    }

    fn wait_for(
        harness: &mut Harness,
        within: Duration,
    ) -> Result<Box<dyn SqlSession>, ReadyError> {
        let id = container();
        let runtime = std::rc::Rc::clone(&harness.runtime);
        harness.run(|env, _, out| {
            let mut wait = Wait::new(env, Some((&*runtime, &id)), within);
            wait.for_login(&login(), out)
        })
    }

    #[test]
    fn a_server_that_is_still_starting_is_tried_again_every_two_seconds() {
        let mut harness = Harness::new();
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(3);
        wait_for(&mut harness, READY_TIMEOUT).ok().unwrap();
        assert_eq!(harness.sql.logins.borrow().len(), 4);
        assert_eq!(harness.clock.pauses(), [RETRY_PAUSE; 3]);
        assert_eq!(
            harness.printed().matches("Waiting for SQL Server").count(),
            1,
            "{}",
            harness.printed()
        );
    }

    #[test]
    fn a_server_that_is_up_at_once_is_not_waited_for() {
        let mut harness = Harness::new();
        wait_for(&mut harness, READY_TIMEOUT).ok().unwrap();
        assert!(harness.clock.pauses().is_empty());
        assert!(!harness.printed().contains("Waiting"));
    }

    #[test]
    fn a_server_that_never_comes_up_ends_the_wait_at_the_deadline() {
        let mut harness = Harness::new();
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        let Err(error) = wait_for(&mut harness, READY_TIMEOUT) else {
            panic!("logged in");
        };
        assert!(
            matches!(&error, ReadyError::TimedOut { after, last: Some(_) } if *after == READY_TIMEOUT),
            "{error:?}"
        );
        // 300 seconds, at one attempt every two, and no time past the end.
        assert_eq!(harness.sql.logins.borrow().len(), 150);
        assert_eq!(harness.clock.elapsed(), READY_TIMEOUT);
        let message = error.describe();
        assert!(
            message.starts_with("SQL Server did not accept connections within 300 seconds: "),
            "{message}"
        );
    }

    #[test]
    fn each_attempt_gets_no_more_time_than_is_left() {
        let mut harness = Harness::new();
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        let _ = wait_for(&mut harness, Duration::from_secs(70));
        let within = harness.sql.within.borrow().clone();
        // Thirty seconds at most, and the last ones what is left.
        assert_eq!(within[0], CONNECT_TIMEOUT);
        assert_eq!(*within.last().unwrap(), Duration::from_secs(2));
        assert!(within.iter().all(|within| *within <= CONNECT_TIMEOUT));
    }

    #[test]
    fn the_wait_ends_when_the_container_stops() {
        let mut harness = Harness::new();
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        *harness.runtime.state.borrow_mut() = Some(ContainerState { running: false });
        let Err(error) = wait_for(&mut harness, READY_TIMEOUT) else {
            panic!("logged in");
        };
        assert!(matches!(error, ReadyError::Exited), "{error:?}");
        assert!(harness.sql.logins.borrow().is_empty());

        // A container that is gone is stopped too.
        *harness.runtime.state.borrow_mut() = None;
        assert!(matches!(
            wait_for(&mut harness, READY_TIMEOUT),
            Err(ReadyError::Exited)
        ));
    }

    #[test]
    fn a_slow_inspection_comes_out_of_the_time_the_login_is_given() {
        let mut harness = Harness::new();
        harness.runtime.inspect_takes.set(Duration::from_secs(285));
        wait_for(&mut harness, READY_TIMEOUT).ok().unwrap();
        assert_eq!(*harness.sql.within.borrow(), [Duration::from_secs(15)]);

        // Inspection that uses the whole time leaves none to log in with.
        let mut harness = Harness::new();
        harness.runtime.inspect_takes.set(Duration::from_secs(301));
        let Err(error) = wait_for(&mut harness, READY_TIMEOUT) else {
            panic!("logged in after the deadline");
        };
        assert!(matches!(error, ReadyError::TimedOut { .. }), "{error:?}");
        assert!(harness.sql.logins.borrow().is_empty());
    }

    #[test]
    fn a_login_that_fails_for_another_reason_is_not_tried_again() {
        let mut harness = Harness::new();
        *harness.sql.connect_errors.borrow_mut() =
            vec![SqlError::Runtime(std::io::Error::other("no runtime"))];
        let Err(error) = wait_for(&mut harness, READY_TIMEOUT) else {
            panic!("logged in");
        };
        assert!(matches!(error, ReadyError::Sql(_)), "{error:?}");
        assert_eq!(harness.sql.logins.borrow().len(), 1);
    }

    #[test]
    fn the_log_wait_and_the_logins_share_one_deadline() {
        let mut harness = Harness::new();
        // The log takes 200 seconds to show the line.
        harness.runtime.log_wait_takes.set(Duration::from_secs(200));
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        let id = container();
        let runtime = std::rc::Rc::clone(&harness.runtime);
        let result = harness.run(|env, _, out| {
            let mut wait = Wait::new(env, Some((&*runtime, &id)), READY_TIMEOUT);
            wait.for_log("The default language").unwrap();
            wait.for_login(&login(), out)
        });
        assert!(matches!(result, Err(ReadyError::TimedOut { .. })));
        // The log was given the whole time; the logins what was left of it.
        assert_eq!(
            *harness.runtime.log_timeouts.borrow(),
            [Some(READY_TIMEOUT)]
        );
        assert_eq!(harness.clock.elapsed(), READY_TIMEOUT);
        assert_eq!(harness.sql.logins.borrow().len(), 50);
    }

    #[test]
    fn a_log_that_does_not_show_the_line_in_time_is_a_timeout() {
        let mut harness = Harness::new();
        *harness.runtime.fail_log_with_timeout.borrow_mut() = true;
        let id = container();
        let runtime = std::rc::Rc::clone(&harness.runtime);
        let result = harness
            .run(|env, _, _| Wait::new(env, Some((&*runtime, &id)), READY_TIMEOUT).for_log("x"));
        assert!(
            matches!(result, Err(ReadyError::TimedOut { after, last: None }) if after == READY_TIMEOUT)
        );
    }

    #[test]
    fn a_runtime_no_command_reaches_is_named_for_looking_at_the_container() {
        let harness = Harness::new();
        *harness.runtime.unreachable_by_command.borrow_mut() =
            Some("npipe:////./pipe/podman-machine-default".to_string());
        let suggestions = check_suggestions(&*harness.runtime, &container());
        assert_eq!(suggestions.len(), 1);
        assert!(
            suggestions[0].contains("npipe:////./pipe/podman-machine-default"),
            "{suggestions:?}"
        );
        assert!(!suggestions[0].contains("docker logs"), "{suggestions:?}");
    }

    #[test]
    fn a_timeout_says_how_to_look_at_the_container() {
        let harness = Harness::new();
        let suggestions = check_suggestions(&*harness.runtime, &container());
        assert_eq!(
            suggestions,
            [format!(
                "Check what the container is doing with docker logs {CONTAINER_ID}"
            )]
        );
        let error = ReadyError::Exited.into_command(suggestions);
        assert_eq!(
            error.message(),
            "The container stopped before SQL Server accepted connections"
        );
    }
}
