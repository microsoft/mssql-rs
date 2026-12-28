// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `sqlcmd start`, `stop` and `delete`: the current context's container.

use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use clap::Args;

use super::config::model::{Endpoint, User};
use super::config::{ConfigFile, RuntimeDetails, SqlConfig};
use super::create::{connect_command, with_sqlconfig};
use super::environment::Environment;
use super::error::{CommandError, HintExample, describe_container_error};
use super::output::Output;
use super::profile::{MASTER_DATABASE_FILE, Profile};
use super::ready::{self, READY_TIMEOUT, Wait};
use super::secret::PasswordEncryption;
use super::selection;
use super::shell::CommandLine;
use super::sql::SqlLogin;
use crate::container::{ContainerId, ContainerRuntime, Selected};
use crate::i18n::tr;

#[derive(Args, Clone, Debug, Default)]
pub struct Delete {
    /// Quiet mode (do not stop for user input to confirm the operation)
    #[arg(long)]
    pub yes: bool,

    /// Complete the operation even if non-system (user) database files are present
    #[arg(long)]
    pub force: bool,
}

/// The container of the current context.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CurrentContainer {
    context: String,
    image: String,
    id: ContainerId,
    /// The runtime it was made in, when that was kept.
    runtime: Option<RuntimeDetails>,
    /// What the context is made of besides the container: where SQL Server is
    /// reached and the login that gets in. Two reads of the file that find
    /// the same thing found the same context.
    endpoint: Endpoint,
    user: Option<User>,
}

/// Starts the current context's container, and waits for SQL Server in it to
/// accept the context's login.
pub fn start(
    env: &Environment<'_>,
    config: &ConfigFile,
    out: &mut Output,
) -> Result<(), CommandError> {
    let current = current_container(config, "modern.start.hint_create")?;
    let selected = selection::of_container(env, current.runtime.as_ref(), out)?;
    let runtime = selected.runtime.as_ref();
    out.info(&tr(
        "modern.start.starting",
        &[("image", &current.image), ("context", &current.context)],
    ));
    runtime.start(&current.id)?;

    let login = match saved_login(config.config(), &current.context) {
        Ok(login) => login,
        Err(reason) => {
            out.warn(&tr("modern.start.not_waiting", &[("reason", &reason)]));
            return Ok(());
        }
    };
    let mut wait = Wait::new(env, Some((runtime, &current.id)), READY_TIMEOUT);
    wait.for_login(&login, out)
        .map(drop)
        .map_err(|error| error.into_command(ready::check_suggestions(runtime, &current.id)))
}

/// Stops the current context's container.
pub fn stop(
    env: &Environment<'_>,
    config: &ConfigFile,
    out: &mut Output,
) -> Result<(), CommandError> {
    let current = current_container(config, "modern.stop.hint_create")?;
    let selected = selection::of_container(env, current.runtime.as_ref(), out)?;
    out.info(&tr(
        "modern.stop.stopping",
        &[("image", &current.image), ("context", &current.context)],
    ));
    selected.runtime.stop(&current.id)?;
    Ok(())
}

fn current_container(
    config: &ConfigFile,
    create_hint_id: &str,
) -> Result<CurrentContainer, CommandError> {
    let config = config.config();
    if config.current_context.is_empty() {
        return Err(
            CommandError::new(tr("modern.common.no_current_context", &[])).with_examples(vec![
                HintExample::new(
                    tr("modern.common.hint_view_contexts", &[]),
                    "sqlcmd config get-contexts",
                ),
            ]),
        );
    }
    let current = config.current()?;
    let Some(container) = current.endpoint.container() else {
        return Err(
            CommandError::new(tr("modern.common.no_container", &[])).with_examples(vec![
                HintExample::new(tr(create_hint_id, &[]), "sqlcmd create mssql"),
            ]),
        );
    };
    Ok(CurrentContainer {
        context: current.name.to_string(),
        image: container.image.clone(),
        id: config.current_container_id()?,
        runtime: container.runtime.clone(),
        endpoint: current.endpoint.clone(),
        user: current.user.cloned(),
    })
}

/// The container the context called `name` runs in, if it has one.
fn container_of(config: &SqlConfig, name: &str) -> Result<Option<CurrentContainer>, CommandError> {
    let Some(endpoint) = config.endpoint_of(name) else {
        return Ok(None);
    };
    let Some(container) = endpoint.container() else {
        return Ok(None);
    };
    Ok(Some(CurrentContainer {
        context: name.to_string(),
        image: container.image.clone(),
        id: ContainerId::new(&container.id)?,
        runtime: container.runtime.clone(),
        endpoint: endpoint.clone(),
        user: config.user_of(name).cloned(),
    }))
}

/// What `delete` does with the container, settled before the file is locked.
enum Plan {
    /// The context has no container, or another context uses it.
    ContextOnly,
    /// The runtime has no such container any more.
    Gone,
    /// The container is not running and stays where it is.
    Leave(Selected),
    /// The container is stopped and removed with the context.
    Remove(Selected),
}

impl Delete {
    /// Removes the current context, and its container with it.
    ///
    /// Everything that reaches outside the process for long, the runtime and
    /// the check for databases, is done before the file is locked, so that a
    /// stalled runtime or server does not hold up the other sqlcmd commands.
    /// Only the removal itself is under the lock, which must see the context
    /// it was planned for; each call there has a deadline of its own.
    pub fn run(
        &self,
        env: &Environment<'_>,
        config: &mut ConfigFile,
        out: &mut Output,
    ) -> Result<(), CommandError> {
        if config.config().current_context.is_empty() {
            return Err(no_current_context());
        }
        if !config.config().has_endpoints() {
            return Err(CommandError::new(tr("modern.delete.no_endpoints", &[])));
        }
        let name = config.config().current_context.clone();
        config.config().current()?;
        let planned = container_of(config.config(), &name)?;
        // What the context is made of is kept whether or not it has a
        // container, so that a context another command replaced while this
        // one waited is not deleted in its place.
        let endpoint_then = config.config().endpoint_of(&name).cloned();
        let user_then = config.config().user_of(&name).cloned();
        let shared = config
            .config()
            .context_sharing_container(&name)
            .map(str::to_string);

        let plan = match (&planned, &shared) {
            (Some(container), None) => self.plan_for(env, container, config, out)?,
            (Some(container), Some(other)) => {
                // Sharing keeps the container, not the context from being
                // asked about.
                self.confirm(env, container, out)?;
                out.info(&tr("modern.delete.container_shared", &[("context", other)]));
                Plan::ContextOnly
            }
            _ => Plan::ContextOnly,
        };

        // What was settled is checked again under the lock, which stays taken
        // until the context is gone: another command could have replaced the
        // context while the question or the checks waited.
        config.update(|config| {
            let changed = || CommandError::new(tr("modern.delete.changed", &[("context", &name)]));
            if config.endpoint_of(&name) != endpoint_then.as_ref()
                || config.user_of(&name) != user_then.as_ref()
            {
                return Err(changed());
            }
            let now = container_of(config, &name)?;
            let still_shared = config.context_sharing_container(&name).map(str::to_string);
            if now != planned || still_shared != shared {
                return Err(changed());
            }
            match (&plan, &now) {
                (Plan::Remove(selected), Some(container)) => {
                    out.info(&tr(
                        "modern.delete.removing",
                        &[("context", &container.context)],
                    ));
                    out.info(&tr(
                        "modern.delete.stopping",
                        &[("image", &container.image)],
                    ));
                    selected.runtime.stop(&container.id)?;
                    selected.runtime.remove(&container.id)?;
                }
                (Plan::Leave(_) | Plan::Gone, Some(container)) => out.info(&tr(
                    "modern.delete.removing",
                    &[("context", &container.context)],
                )),
                _ => {}
            }
            config.remove_context(&name);
            Ok(())
        })?;

        match (&plan, &planned) {
            (Plan::Gone, Some(container)) => {
                out.warn(&tr("modern.delete.already_gone", &[("id", &container.id)]));
            }
            (Plan::Leave(selected), Some(container)) => {
                out.warn(&left_in_place(selected, container));
            }
            _ => {}
        }
        let new_context = &config.config().current_context;
        if new_context.is_empty() {
            out.info(&tr("modern.delete.completed", &[]));
        } else {
            out.info(&tr(
                "modern.delete.current_is_now",
                &[("context", new_context)],
            ));
        }
        Ok(())
    }

    /// What to do with the container that only this context uses: asks its
    /// runtime whether it runs, refuses what is not safe, and checks it for
    /// user databases.
    fn plan_for(
        &self,
        env: &Environment<'_>,
        container: &CurrentContainer,
        config: &ConfigFile,
        out: &mut Output,
    ) -> Result<Plan, CommandError> {
        let selected = selection::of_container(env, container.runtime.as_ref(), out)?;
        let state = selected.runtime.inspect(&container.id)?;
        // go-sqlcmd treats a container that is not running as gone, and
        // removes the context with nothing said. That loses the login and the
        // runtime the container is reached by, so it takes `--force`.
        if state.is_some_and(|state| !state.running) && !self.force {
            return Err(not_running(container, config.path()));
        }
        self.confirm(env, container, out)?;
        let Some(state) = state else {
            return Ok(Plan::Gone);
        };
        if !state.running {
            return Ok(Plan::Leave(selected));
        }
        if !self.force {
            out.info(&tr("modern.delete.verifying", &[]));
            let login = saved_login(config.config(), &container.context)
                .map_err(|reason| no_check(&reason))?;
            user_database_safety_check(
                env,
                selected.runtime.as_ref(),
                &container.id,
                Profile::of_image(&container.image),
                &login,
                out,
            )?;
        }
        Ok(Plan::Remove(selected))
    }

    fn confirm(
        &self,
        env: &Environment<'_>,
        container: &CurrentContainer,
        out: &mut Output,
    ) -> Result<(), CommandError> {
        if self.yes {
            return Ok(());
        }
        // The command waits for the answer, so the question is always shown.
        out.line(&tr(
            "modern.delete.confirm",
            &[("context", &container.context)],
        ));
        let answer = env.prompt.answer()?;
        if !matches!(answer.to_lowercase().as_str(), "y" | "yes") {
            return Err(CommandError::new(tr("modern.delete.cancelled", &[])));
        }
        Ok(())
    }
}

/// The refusal to delete a context whose container is not running: nothing
/// could be checked, and removing the context alone would lose the way to
/// reach the container.
fn not_running(container: &CurrentContainer, sqlconfig: &Path) -> CommandError {
    let start = with_sqlconfig(CommandLine::new("sqlcmd").word("start"), sqlconfig);
    let delete = with_sqlconfig(CommandLine::new("sqlcmd").word("delete"), sqlconfig);
    let (start_text, delete_text) = (start.text().to_string(), delete.text().to_string());
    let start_then_delete = tr(
        "modern.delete.hint_start_first",
        &[("start", &start_text), ("delete", &delete_text)],
    );
    let powershell = start.powershell_only() || delete.powershell_only();
    CommandError::new(tr(
        "modern.delete.not_running",
        &[("id", &container.id), ("context", &container.context)],
    ))
    .with_suggestions(vec![
        if powershell {
            tr(
                "modern.hint.powershell_only",
                &[("hint", &start_then_delete)],
            )
        } else {
            start_then_delete
        },
        tr(
            "modern.delete.hint_force_context_only",
            &[("flag", &"--force")],
        ),
    ])
}

/// What is said after a context was removed and its container, which was not
/// running, was left: where it is, and how to remove it.
fn left_in_place(selected: &Selected, container: &CurrentContainer) -> String {
    match selected
        .runtime
        .manual_command(&["rm", container.id.as_str()])
    {
        Ok(words) => tr(
            "modern.delete.left_container",
            &[
                ("id", &container.id),
                ("address", &selected.destination.address),
                ("command", &CommandLine::from_words(&words).text()),
            ],
        ),
        Err(address) => tr(
            "modern.delete.left_container_by_tool",
            &[("id", &container.id), ("address", &address)],
        ),
    }
}

fn no_current_context() -> CommandError {
    CommandError::new(tr("modern.common.no_current_context", &[])).with_examples(vec![
        HintExample::new(
            tr("modern.common.hint_view_contexts_long", &[]),
            "sqlcmd config get-contexts",
        ),
        HintExample::new(
            tr("modern.delete.hint_create_context", &[]),
            "sqlcmd create --help",
        ),
        HintExample::new(
            tr("modern.delete.hint_create_mssql", &[]),
            "sqlcmd create mssql",
        ),
        HintExample::new(
            tr("modern.delete.hint_add_context", &[]),
            "sqlcmd config add-context",
        ),
    ])
}

/// The login the context called `name` connects to its container with, or why
/// there is none.
fn saved_login(config: &SqlConfig, name: &str) -> Result<SqlLogin, String> {
    let endpoint = config
        .endpoint_of(name)
        .ok_or_else(|| tr("modern.delete.no_login", &[]))?;
    let auth = config
        .user_of(name)
        .and_then(|user| user.basic_auth.as_ref())
        .ok_or_else(|| tr("modern.delete.no_login", &[]))?;
    let password = PasswordEncryption::from_str(&auth.password_encryption)
        .and_then(|method| method.decode(&auth.password))
        .map_err(|error| error.to_string())?;
    Ok(SqlLogin {
        address: endpoint.endpoint.address.clone(),
        port: endpoint.endpoint.port,
        username: auth.username.clone(),
        password,
        database: "master".to_string(),
    })
}

/// The error of a check for user databases that could not be made: the
/// container is not cleared, and `--force` is the way past it.
fn no_check(reason: &str) -> CommandError {
    CommandError::caused_by(tr("modern.delete.scan_failed", &[]), reason).with_suggestions(vec![
        tr("modern.delete.hint_force", &[("flag", &"--force")]),
    ])
}

/// Whether the login sees every database in the catalog, which is what makes
/// the list of them the whole list: a login that sees some gets a catalog with
/// the rest left out.
const SEES_EVERY_DATABASE: &str = "SELECT CASE WHEN IS_SRVROLEMEMBER(N'sysadmin') = 1 OR HAS_PERMS_BY_NAME(NULL, NULL, N'ALTER ANY DATABASE') = 1 THEN N'yes' ELSE N'no' END";

/// The databases that are not SQL Server's own, whatever their files are
/// called.
const USER_DATABASES: &str = "SELECT name FROM sys.databases WHERE database_id > 4 ORDER BY name";

/// How long `delete` waits for SQL Server in a container that runs, which
/// only has to finish starting.
const DELETE_READY_TIMEOUT: Duration = Duration::from_secs(60);

/// `DROP DATABASE` for `database`, as a command line for the native sqlcmd.
fn drop_database_command(connect: &CommandLine, database: &str) -> CommandLine {
    let statement = format!("DROP DATABASE [{}]", database.replace(']', "]]"));
    connect
        .clone()
        .word("-d")
        .word("master")
        .word("-Q")
        .value(&statement)
}

/// Refuses to go on when the container holds a database that is not one of
/// SQL Server's own, which deleting the container would destroy. SQL Server
/// is asked first, which finds a database whatever its files are called, if
/// the login sees them all; the files are then searched for any that no
/// database uses. A check that cannot finish does not clear the container.
fn user_database_safety_check(
    env: &Environment<'_>,
    runtime: &dyn ContainerRuntime,
    container: &ContainerId,
    profile: Profile,
    login: &SqlLogin,
    out: &mut Output,
) -> Result<(), CommandError> {
    let connect = connect_command(&login.address, login.port, &login.username);
    let login_failed = |error: &dyn std::fmt::Display| {
        no_check(&tr(
            "modern.delete.login_failed",
            &[("user", &login.username), ("error", &error)],
        ))
    };
    let mut wait = Wait::new(env, Some((runtime, container)), DELETE_READY_TIMEOUT);
    let mut session = wait
        .for_login(login, out)
        .map_err(|error| login_failed(&error.describe()))?;
    let sees_all = session
        .first_column(SEES_EVERY_DATABASE)
        .map_err(|error| login_failed(&error))?;
    if sees_all != ["yes"] {
        return Err(no_check(&tr(
            "modern.delete.cannot_see_all",
            &[("user", &login.username)],
        )));
    }
    let databases = session
        .first_column(USER_DATABASES)
        .map_err(|error| login_failed(&error))?;
    if let Some(first) = databases.first() {
        return Err(user_database_error(
            &databases.join(", "),
            &drop_database_command(&connect, first),
        ));
    }

    // Output that is cut short, or too long to keep, is an error and not a
    // shorter list: a search that did not finish clears nothing.
    let found = runtime
        .exec(container, &["find", "/", "-iname", "*.mdf"])
        .map_err(|error| no_check(&describe_container_error(&error)))?;
    let files: Vec<&str> = found.stdout.lines().map(str::trim).collect();

    // `find` exits with 1 when it could not read some folder, but a scan that
    // did not even see SQL Server's own master database proves nothing.
    let failure = if !matches!(found.exit_code, Some(0 | 1)) {
        Some(match found.exit_code {
            Some(code) => tr("modern.delete.scan_exit", &[("code", &code)]),
            None => tr("modern.delete.scan_killed", &[]),
        })
    } else if !files.contains(&MASTER_DATABASE_FILE) {
        Some(tr("modern.delete.scan_incomplete", &[]))
    } else {
        None
    };
    if let Some(reason) = failure {
        return Err(no_check(&reason));
    }

    let user_database = files.iter().find(|file| {
        file.to_ascii_lowercase().ends_with(".mdf") && !profile.is_system_database_file(file)
    });
    match user_database {
        None => Ok(()),
        Some(file) => Err(user_database_error(
            file,
            &drop_database_command(&connect, "<database_name>"),
        )),
    }
}

fn user_database_error(what: &str, drop_command: &CommandLine) -> CommandError {
    let drop = tr(
        "modern.delete.hint_drop_database",
        &[("command", &format!("`{}`", drop_command.text()))],
    );
    CommandError::new(tr(
        "modern.delete.user_database_present",
        &[("file", &what)],
    ))
    .with_suggestions(vec![
        drop_command.introduced_by(drop),
        tr("modern.delete.hint_force", &[("flag", &"--force")]),
    ])
}

#[cfg(test)]
mod tests {
    use super::super::config::{ConfigError, NewContainerContext};
    use super::super::environment::Clock;
    use super::super::error::Hints;
    use super::super::secret::PasswordEncryption;
    use super::super::shell::Dialect;
    use super::super::testing::{CONTAINER_ID, Harness, not_up_yet};
    use super::*;
    use crate::container::{
        ContainerError, ContainerState, Destination, ExecOutput, RuntimeRequest, SelectError,
    };

    /// A harness whose config holds a context for a container.
    fn with_context(name: &str, port: u16) -> Harness {
        let mut harness = Harness::new();
        harness
            .config
            .config_mut()
            .add_container_context(NewContainerContext {
                context_name: name,
                image: "mcr.microsoft.com/mssql/server:latest",
                sql_address: "127.0.0.1",
                port,
                container_id: CONTAINER_ID,
                runtime: None,
                username: "alice",
                password: "p@ss",
                password_encryption: PasswordEncryption::None,
            })
            .unwrap();
        harness.config.save().unwrap();
        harness
    }

    fn mdf_files(files: &[&str]) -> ExecOutput {
        ExecOutput {
            exit_code: Some(0),
            stdout: files.join("\n") + "\n",
            stderr: String::new(),
        }
    }

    fn delete(harness: &mut Harness, delete: &Delete) -> Result<(), CommandError> {
        harness.run(|env, config, out| delete.run(env, config, out))
    }

    fn examples(error: &CommandError) -> Vec<(String, String)> {
        let Hints::Examples(examples) = error.hints() else {
            panic!("no examples: {error:?}");
        };
        examples
            .iter()
            .map(|example| (example.description.clone(), example.command.clone()))
            .collect()
    }

    #[test]
    fn start_and_stop_act_on_the_current_contexts_container() {
        let mut harness = with_context("mssql", 1433);
        harness
            .run(|env, config, out| start(env, config, out))
            .unwrap();
        harness
            .run(|env, config, out| stop(env, config, out))
            .unwrap();
        assert_eq!(
            harness.runtime.events(),
            [
                format!("start {CONTAINER_ID}"),
                format!("stop {CONTAINER_ID}")
            ]
        );
        let printed = harness.printed();
        assert!(printed.contains(
            "Starting \"mcr.microsoft.com/mssql/server:latest\" for context \"mssql\"\n"
        ));
        assert!(printed.contains(
            "Stopping \"mcr.microsoft.com/mssql/server:latest\" for context \"mssql\"\n"
        ));
    }

    #[test]
    fn start_waits_for_the_saved_login_to_work() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(3);
        harness
            .run(|env, config, out| start(env, config, out))
            .unwrap();
        // It logs in as the context does, every two seconds until it works.
        let logins = harness.sql.logins.borrow();
        assert_eq!(logins.len(), 4);
        assert_eq!(
            (
                logins[0].address.as_str(),
                logins[0].port,
                logins[0].username.as_str(),
                logins[0].password.as_str()
            ),
            ("127.0.0.1", 1433, "alice", "p@ss")
        );
        assert_eq!(harness.clock.pauses(), [ready::RETRY_PAUSE; 3]);
        assert_eq!(
            harness
                .printed()
                .matches("Waiting for SQL Server to accept connections\n")
                .count(),
            1,
            "{}",
            harness.printed()
        );
    }

    #[test]
    fn start_gives_up_after_five_minutes_and_says_how_to_look_at_the_container() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        let error = harness
            .run(|env, config, out| start(env, config, out))
            .unwrap_err();
        assert!(
            error
                .message()
                .starts_with("SQL Server did not accept connections within 300 seconds: "),
            "{error}"
        );
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions: {error:?}");
        };
        assert_eq!(
            hints,
            &[format!(
                "Check what the container is doing with docker logs {CONTAINER_ID}"
            )]
        );
        assert_eq!(harness.clock.elapsed(), Duration::from_secs(300));
    }

    #[test]
    fn start_does_not_wait_for_a_container_that_stops_again() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        *harness.runtime.state.borrow_mut() = Some(ContainerState { running: false });
        let error = harness
            .run(|env, config, out| start(env, config, out))
            .unwrap_err();
        assert_eq!(
            error.message(),
            "The container stopped before SQL Server accepted connections"
        );
        assert!(harness.clock.pauses().is_empty());
    }

    #[test]
    fn start_without_a_saved_login_starts_and_says_it_does_not_wait() {
        let mut harness = with_context("mssql", 1433);
        harness.config.config_mut().users[0].basic_auth = None;
        harness.config.save().unwrap();
        harness
            .run(|env, config, out| start(env, config, out))
            .unwrap();
        assert!(harness.sql.logins.borrow().is_empty());
        assert!(
            harness.printed().contains(
                "Not waiting for SQL Server to accept connections: the context has no saved SQL login to ask SQL Server with\n"
            ),
            "{}",
            harness.printed()
        );
        assert_eq!(harness.runtime.events(), [format!("start {CONTAINER_ID}")]);
    }

    /// A harness whose context's container was made in a runtime that was kept.
    fn with_saved_runtime() -> Harness {
        let mut harness = Harness::new();
        harness
            .config
            .config_mut()
            .add_container_context(NewContainerContext {
                context_name: "mssql",
                image: "mcr.microsoft.com/mssql/server:latest",
                sql_address: "127.0.0.1",
                port: 1433,
                container_id: CONTAINER_ID,
                runtime: Some(saved_runtime()),
                username: "alice",
                password: "p@ss",
                password_encryption: PasswordEncryption::None,
            })
            .unwrap();
        harness.config.save().unwrap();
        harness
    }

    fn saved_runtime() -> RuntimeDetails {
        RuntimeDetails {
            provider: "engine".into(),
            address: "unix:///run/user/1000/podman/podman.sock".into(),
            name: "podman".into(),
        }
    }

    fn saved_destination() -> Destination {
        Destination {
            provider: "engine".into(),
            address: "unix:///run/user/1000/podman/podman.sock".into(),
        }
    }

    fn unreachable() -> SelectError {
        SelectError::SavedUnreachable {
            destination: saved_destination(),
            error: Box::new(ContainerError::Unreachable {
                endpoint: "unix:///run/user/1000/podman/podman.sock".into(),
                source: std::io::Error::other("no such file"),
            }),
        }
    }

    #[test]
    fn start_stop_and_delete_go_back_to_the_runtime_the_container_was_made_in() {
        let mut harness = with_saved_runtime();
        harness
            .run(|env, config, out| start(env, config, out))
            .unwrap();
        harness
            .run(|env, config, out| stop(env, config, out))
            .unwrap();
        let delete_yes = Delete {
            yes: true,
            force: true,
        };
        delete(&mut harness, &delete_yes).unwrap();

        // The saved destination is reopened, and nothing is looked for.
        assert_eq!(
            *harness.runtimes.reopened.borrow(),
            [
                saved_destination(),
                saved_destination(),
                saved_destination()
            ]
        );
        assert!(harness.runtimes.selected.borrow().is_empty());
        assert!(
            !harness.printed().contains("Using "),
            "{}",
            harness.printed()
        );
    }

    #[test]
    fn a_container_that_kept_no_runtime_is_looked_for_as_a_new_one_is() {
        // go-sqlcmd's containers, and ones made before the runtime was kept.
        let mut harness = with_context("mssql", 1433);
        harness
            .run(|env, config, out| start(env, config, out))
            .unwrap();
        assert_eq!(*harness.runtimes.selected.borrow(), [RuntimeRequest::Auto]);
        assert!(harness.runtimes.reopened.borrow().is_empty());
        assert!(
            harness
                .printed()
                .contains("Using Docker Desktop at npipe:////./pipe/fake_engine\n")
        );
        assert_eq!(harness.runtime.events(), [format!("start {CONTAINER_ID}")]);
    }

    #[test]
    fn a_runtime_that_is_not_reachable_is_reported_and_no_other_is_used() {
        let mut harness = with_saved_runtime();
        for command in ["start", "stop"] {
            *harness.runtimes.reopen_error.borrow_mut() = Some(unreachable());
            let error = harness
                .run(|env, config, out| match command {
                    "start" => start(env, config, out),
                    _ => stop(env, config, out),
                })
                .unwrap_err();
            assert!(
                error.message().starts_with(
                    "The container runtime this context was created in (podman at unix:///run/user/1000/podman/podman.sock) is not reachable: "
                ),
                "{error}"
            );
            let Hints::Suggestions(hints) = error.hints() else {
                panic!("no suggestions: {error:?}");
            };
            assert!(hints[0].contains("Start it and try again"), "{hints:?}");
        }
        // Another runtime was not chosen in its place.
        assert!(harness.runtimes.selected.borrow().is_empty());
        assert!(harness.runtime.events().is_empty());
    }

    #[test]
    fn delete_keeps_the_context_when_its_runtime_cannot_be_reached() {
        let mut harness = with_saved_runtime();
        *harness.runtimes.reopen_error.borrow_mut() = Some(unreachable());
        let error = delete(&mut harness, &Delete::default()).unwrap_err();
        assert!(error.message().contains("is not reachable"), "{error}");
        assert!(harness.runtime.events().is_empty());
        assert_eq!(harness.config.config().current_context, "mssql");
        assert_eq!(
            ConfigFile::open(harness.config.path())
                .unwrap()
                .config()
                .contexts
                .len(),
            1
        );
    }

    #[test]
    fn a_container_another_context_still_uses_needs_no_runtime_to_delete_the_context() {
        let mut harness = with_saved_runtime();
        let config = harness.config.config_mut();
        let endpoint = config.endpoints[0].name.clone();
        let user = config.users[0].name.clone();
        config.contexts.push(super::super::config::model::Context {
            context: super::super::config::model::ContextDetails {
                endpoint,
                user: Some(user),
            },
            name: "second".into(),
        });
        harness.config.save().unwrap();
        delete(&mut harness, &Delete::default()).unwrap();
        assert!(harness.runtimes.reopened.borrow().is_empty());
        assert!(harness.runtime.events().is_empty());
    }

    #[test]
    fn start_and_stop_need_a_current_context() {
        let mut harness = Harness::new();
        let error = harness
            .run(|env, config, out| start(env, config, out))
            .unwrap_err();
        assert_eq!(error.message(), "No current context");
        assert_eq!(
            examples(&error),
            [(
                "To view available contexts".to_string(),
                "sqlcmd config get-contexts".to_string()
            )]
        );
        assert!(
            harness
                .run(|env, config, out| stop(env, config, out))
                .is_err()
        );
        assert!(harness.runtime.events().is_empty());
    }

    #[test]
    fn start_and_stop_need_a_context_with_a_container() {
        let mut harness = with_context("mssql", 1433);
        harness.config.config_mut().endpoints[0].asset = None;
        let error = harness
            .run(|env, config, out| start(env, config, out))
            .unwrap_err();
        assert_eq!(error.message(), "Current context does not have a container");
        assert_eq!(examples(&error)[0].1, "sqlcmd create mssql");
        let error = harness
            .run(|env, config, out| stop(env, config, out))
            .unwrap_err();
        assert_eq!(
            examples(&error)[0].0,
            "Create a new context with a SQL Server container"
        );
    }

    #[test]
    fn a_runtime_that_fails_to_start_the_container_is_the_error() {
        let mut harness = with_context("mssql", 1433);
        *harness.runtime.fail.borrow_mut() = Some("start");
        let error = harness
            .run(|env, config, out| start(env, config, out))
            .unwrap_err();
        assert!(error.message().contains("start refused"), "{error}");
    }

    #[test]
    fn delete_stops_and_removes_the_container_and_the_context() {
        let mut harness = with_context("mssql", 1433);
        harness
            .runtime
            .exec_results
            .borrow_mut()
            .push_back(mdf_files(&[
                "/var/opt/mssql/data/master.mdf",
                "/var/opt/mssql/data/tempdb.mdf",
            ]));
        delete(&mut harness, &Delete::default()).unwrap();

        assert_eq!(
            harness.runtime.events(),
            [
                format!("exec {CONTAINER_ID} find / -iname *.mdf"),
                format!("stop {CONTAINER_ID}"),
                format!("rm {CONTAINER_ID}"),
            ]
        );
        let config = harness.config.config();
        assert!(
            config.contexts.is_empty() && config.endpoints.is_empty() && config.users.is_empty()
        );
        assert_eq!(config.current_context, "");
        let printed = harness.printed();
        for expected in [
            "Current context is \"mssql\". Do you want to continue? (Y/N)\n",
            "Verifying no user (non-system) database (.mdf) files\n",
            "Removing context mssql\n",
            "Stopping mcr.microsoft.com/mssql/server:latest\n",
            "Operation completed successfully\n",
        ] {
            assert!(
                printed.contains(expected),
                "{expected:?} is not in:\n{printed}"
            );
        }
    }

    #[test]
    fn delete_goes_on_to_the_next_context() {
        let mut harness = with_context("one", 1433);
        harness
            .config
            .config_mut()
            .add_container_context(NewContainerContext {
                context_name: "two",
                image: "img",
                sql_address: "127.0.0.1",
                port: 1434,
                container_id: "beef",
                runtime: None,
                username: "alice",
                password: "p@ss",
                password_encryption: PasswordEncryption::None,
            })
            .unwrap();
        harness.config.save().unwrap();
        let delete_yes = Delete {
            yes: true,
            force: true,
        };
        delete(&mut harness, &delete_yes).unwrap();
        assert_eq!(harness.config.config().current_context, "one");
        assert!(harness.printed().contains("Current context is now one\n"));
        assert_eq!(
            ConfigFile::open(harness.config.path())
                .unwrap()
                .config()
                .contexts
                .len(),
            1
        );
    }

    #[test]
    fn an_answer_other_than_yes_cancels() {
        let mut harness = with_context("mssql", 1433);
        harness.prompt = super::super::testing::FakePrompt("n");
        let error = delete(&mut harness, &Delete::default()).unwrap_err();
        assert_eq!(error.message(), "Operation cancelled.");
        assert!(harness.runtime.events().is_empty());
        assert_eq!(harness.config.config().current_context, "mssql");
    }

    #[test]
    fn yes_does_not_ask() {
        let mut harness = with_context("mssql", 1433);
        harness.prompt = super::super::testing::FakePrompt("");
        let yes = Delete {
            yes: true,
            force: false,
        };
        delete(&mut harness, &yes).unwrap();
        assert!(!harness.printed().contains("Do you want to continue"));
    }

    #[test]
    fn yes_and_the_word_yes_in_any_case_confirm() {
        for answer in ["y", "Y", "yes", "YES"] {
            let mut harness = with_context("mssql", 1433);
            harness.prompt = super::super::testing::FakePrompt(answer);
            delete(&mut harness, &Delete::default()).unwrap();
        }
    }

    #[test]
    fn an_unreadable_answer_stops_delete() {
        let mut harness = with_context("mssql", 1433);
        harness.prompt = super::super::testing::FakePrompt("");
        let error = delete(&mut harness, &Delete::default()).unwrap_err();
        assert_eq!(error.message(), "unexpected newline");
    }

    #[test]
    fn a_user_database_stops_delete_unless_forced() {
        let mut harness = with_context("mssql", 1433);
        harness
            .runtime
            .exec_results
            .borrow_mut()
            .push_back(mdf_files(&[
                "/var/opt/mssql/data/master.mdf",
                "/var/opt/mssql/AdventureWorks.mdf",
            ]));
        let error = delete(
            &mut harness,
            &Delete {
                yes: true,
                force: false,
            },
        )
        .unwrap_err();
        assert_eq!(
            error.message(),
            "Unable to continue, a user (non-system) database (/var/opt/mssql/AdventureWorks.mdf) is present"
        );
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions");
        };
        assert!(hints[0].contains("DROP DATABASE [<database_name>]"));
        assert!(hints[1].contains("--force"));
        assert!(
            !harness
                .runtime
                .events()
                .iter()
                .any(|event| event.starts_with("stop"))
        );
        assert_eq!(harness.config.config().current_context, "mssql");

        harness.runtime.events.borrow_mut().clear();
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: true,
            },
        )
        .unwrap();
        assert_eq!(
            harness.runtime.events(),
            [format!("stop {CONTAINER_ID}"), format!("rm {CONTAINER_ID}")]
        );
    }

    fn confirm_delete(harness: &mut Harness) -> Result<(), CommandError> {
        delete(
            harness,
            &Delete {
                yes: true,
                force: false,
            },
        )
    }

    #[test]
    fn a_scan_that_failed_or_saw_too_little_does_not_clear_the_container() {
        let cases = [
            ExecOutput {
                exit_code: Some(2),
                stdout: format!("{MASTER_DATABASE_FILE}\n"),
                stderr: "find: broken".into(),
            },
            ExecOutput {
                exit_code: None,
                stdout: format!("{MASTER_DATABASE_FILE}\n"),
                stderr: String::new(),
            },
            // A scan cut short: SQL Server's own database is not in it.
            mdf_files(&[]),
        ];
        for case in cases {
            let mut harness = with_context("mssql", 1433);
            harness.runtime.exec_results.borrow_mut().push_back(case);
            let error = confirm_delete(&mut harness).unwrap_err();
            assert!(
                error
                    .message()
                    .starts_with("Unable to check that no user (non-system) database is present: "),
                "{error}"
            );
            let Hints::Suggestions(hints) = error.hints() else {
                panic!("no suggestions");
            };
            assert!(hints[0].contains("--force"));
            assert!(
                !harness
                    .runtime
                    .events()
                    .iter()
                    .any(|e| e.starts_with("stop"))
            );
            assert_eq!(harness.config.config().current_context, "mssql");
        }
    }

    #[test]
    fn a_scan_that_could_not_read_some_folders_still_counts() {
        let mut harness = with_context("mssql", 1433);
        let mut output = mdf_files(&[MASTER_DATABASE_FILE]);
        output.exit_code = Some(1);
        harness.runtime.exec_results.borrow_mut().push_back(output);
        confirm_delete(&mut harness).unwrap();
    }

    #[test]
    fn a_user_database_is_found_whatever_the_case_of_its_extension() {
        let mut harness = with_context("mssql", 1433);
        harness
            .runtime
            .exec_results
            .borrow_mut()
            .push_back(mdf_files(&[MASTER_DATABASE_FILE, "/data/Sales.MDF"]));
        let error = confirm_delete(&mut harness).unwrap_err();
        assert!(error.message().contains("/data/Sales.MDF"), "{error}");
    }

    #[test]
    fn a_container_another_context_uses_is_left_alone() {
        let mut harness = with_context("mssql", 1433);
        harness.prompt = super::super::testing::FakePrompt("y");
        let shared = harness.config.config().contexts[0].context.clone();
        harness
            .config
            .config_mut()
            .contexts
            .push(super::super::config::model::Context {
                context: shared,
                name: "other".into(),
            });
        harness.config.save().unwrap();
        delete(&mut harness, &Delete::default()).unwrap();

        assert!(harness.runtime.events().is_empty());
        assert!(
            harness
                .printed()
                .contains("Context \"other\" still uses the container, leaving it in place\n")
        );
        let config = harness.config.config();
        assert_eq!(config.contexts.len(), 1);
        assert_eq!(config.endpoints.len(), 1);
        assert_eq!(config.users.len(), 1);
        assert_eq!(config.current_context, "other");
    }

    #[test]
    fn a_shared_container_does_not_spare_the_question() {
        let mut harness = with_context("mssql", 1433);
        harness.prompt = super::super::testing::FakePrompt("n");
        let shared = harness.config.config().contexts[0].context.clone();
        harness
            .config
            .config_mut()
            .contexts
            .push(super::super::config::model::Context {
                context: shared,
                name: "other".into(),
            });
        harness.config.save().unwrap();
        let error = delete(&mut harness, &Delete::default()).unwrap_err();
        assert_eq!(error.message(), "Operation cancelled.");
        assert_eq!(harness.config.config().contexts.len(), 2);
        assert_eq!(harness.config.config().current_context, "mssql");
    }

    #[test]
    fn the_question_is_shown_even_when_little_is_printed() {
        let mut harness = with_context("mssql", 1433);
        let (out, printed) =
            super::super::output::tests::output(super::super::output::Verbosity(0));
        harness.out = out;
        harness.printed = printed;
        harness
            .runtime
            .exec_results
            .borrow_mut()
            .push_back(mdf_files(&[MASTER_DATABASE_FILE]));
        delete(&mut harness, &Delete::default()).unwrap();
        assert_eq!(
            harness.printed(),
            "Current context is \"mssql\". Do you want to continue? (Y/N)\n"
        );
    }

    #[test]
    fn a_context_replaced_while_the_question_waits_is_not_deleted() {
        let mut harness = with_context("mssql", 1433);
        let path = harness.config.path().to_path_buf();
        // Another command answers the same name with another container
        // before this one's confirmation comes back.
        harness.prompt = super::super::testing::FakePrompt("y");
        let mut other = ConfigFile::open(&path).unwrap();
        other
            .update(|config| {
                config.remove_context("mssql");
                config.add_container_context(NewContainerContext {
                    context_name: "mssql",
                    image: "img",
                    sql_address: "127.0.0.1",
                    port: 1500,
                    container_id: "beef",
                    runtime: None,
                    username: "bob",
                    password: "x",
                    password_encryption: PasswordEncryption::None,
                })
            })
            .unwrap();
        // This command still holds what the file held before.
        let error = delete(&mut harness, &Delete::default()).unwrap_err();
        assert_eq!(
            error.message(),
            "Context \"mssql\" changed while waiting, nothing was deleted"
        );
        // The checks ran on what the file held when it was read, and may have
        // looked at the container; the removal is what the change stops.
        assert!(
            !harness
                .runtime
                .events()
                .iter()
                .any(|event| event.starts_with("stop") || event.starts_with("rm"))
        );
        let saved = ConfigFile::open(&path).unwrap();
        assert_eq!(saved.config().contexts.len(), 1);
        assert_eq!(saved.config().users[0].name, "bob@mssql");
    }

    #[test]
    fn the_hint_for_a_user_database_connects_to_the_server_that_was_checked() {
        let mut harness = with_context("mssql", 1433);
        harness
            .runtime
            .exec_results
            .borrow_mut()
            .push_back(mdf_files(&[MASTER_DATABASE_FILE, "/data/Sales.mdf"]));
        let error = confirm_delete(&mut harness).unwrap_err();
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions");
        };
        assert!(
            hints[0].contains("sqlcmd -S 127.0.0.1,1433 -U alice -C -d master -Q"),
            "{hints:?}"
        );
        assert!(!hints[0].contains(" -P "), "{hints:?}");
        assert!(!hints[0].contains("sqlcmd query"), "{hints:?}");
    }

    #[test]
    fn a_database_in_the_catalog_stops_delete_whatever_its_files_are_called() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.rows.borrow_mut() = vec!["Sales".into(), "a]b".into()];
        let error = confirm_delete(&mut harness).unwrap_err();
        assert_eq!(
            error.message(),
            "Unable to continue, a user (non-system) database (Sales, a]b) is present"
        );
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions");
        };
        assert!(hints[0].contains("DROP DATABASE [Sales]"), "{hints:?}");
        assert!(hints[1].contains("--force"), "{hints:?}");

        let login = &harness.sql.logins.borrow()[0];
        assert_eq!(
            (login.username.as_str(), login.password.as_str(), login.port),
            ("alice", "p@ss", 1433)
        );
        assert!(harness.sql.queries.borrow()[1].contains("sys.databases"));
        assert!(harness.runtime.events().is_empty());
        assert_eq!(harness.config.config().current_context, "mssql");
    }

    #[test]
    fn a_name_with_a_bracket_is_escaped_in_the_drop_hint() {
        let connect = |dialect| {
            CommandLine::for_dialect("sqlcmd", dialect)
                .word("-S")
                .word("s")
        };
        assert_eq!(
            drop_database_command(&connect(Dialect::Posix), "a]b").text(),
            "sqlcmd -S s -d master -Q 'DROP DATABASE [a]]b]'"
        );
        assert_eq!(
            drop_database_command(&connect(Dialect::Windows), "a]b").text(),
            "sqlcmd -S s -d master -Q \"DROP DATABASE [a]]b]\""
        );
    }

    #[test]
    fn a_name_either_windows_shell_would_expand_makes_a_hint_for_powershell() {
        let connect = CommandLine::for_dialect("sqlcmd", Dialect::Windows)
            .word("-S")
            .word("s");
        let drop = drop_database_command(&connect, "50%$off");
        assert_eq!(
            drop.text(),
            "sqlcmd -S s -d master -Q 'DROP DATABASE [50%$off]'"
        );
        let error = user_database_error("50%$off", &drop);
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions: {error:?}");
        };
        assert_eq!(
            hints[0],
            "If the database is mounted, run `sqlcmd -S s -d master -Q 'DROP DATABASE [50%$off]'` (PowerShell)"
        );
    }

    #[test]
    fn a_container_that_is_gone_is_not_an_error_and_its_context_goes() {
        let mut harness = with_context("mssql", 1433);
        *harness.runtime.state.borrow_mut() = None;
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: false,
            },
        )
        .unwrap();
        assert!(harness.config.config().contexts.is_empty());
        assert!(harness.runtime.events().is_empty());
        assert!(harness.printed().contains(&format!(
            "Container \"{CONTAINER_ID}\" no longer exists, continuing to remove context...\n"
        )));
    }

    #[test]
    fn nothing_outside_the_process_is_waited_for_with_the_file_locked() {
        let mut harness = with_context("mssql", 1433);
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: false,
            },
        )
        .unwrap();
        // The runtime was asked and the check was made with the file free;
        // only the removal of the container, which has to be of the context
        // that was checked, is under the lock.
        assert_eq!(
            harness.locks.asked_with_the_lock_held(),
            [format!("stop {CONTAINER_ID}"), format!("rm {CONTAINER_ID}")]
        );
        let asked = harness.locks.asked();
        for before in ["inspect", "sql connect", "sql query", "exec"] {
            assert!(
                asked.iter().any(|what| what.starts_with(before)),
                "{before} is not in {asked:?}"
            );
        }
    }

    #[test]
    fn a_context_replaced_while_the_checks_ran_is_not_deleted() {
        // The checks are made on the file as it was read, and another command
        // replaces the context before the removal, under the lock.
        let mut harness = with_context("mssql", 1433);
        let path = harness.config.path().to_path_buf();
        let mut other = ConfigFile::open(&path).unwrap();
        other
            .update(|config| {
                config.users[0].basic_auth.as_mut().unwrap().password = "changed".into();
                Ok::<_, ConfigError>(())
            })
            .unwrap();
        let error = confirm_delete(&mut harness).unwrap_err();
        assert_eq!(
            error.message(),
            "Context \"mssql\" changed while waiting, nothing was deleted"
        );
        assert!(
            !harness
                .runtime
                .events()
                .iter()
                .any(|event| event.starts_with("stop") || event.starts_with("rm"))
        );
        assert_eq!(ConfigFile::open(&path).unwrap().config().contexts.len(), 1);
    }

    #[test]
    fn a_login_that_cannot_see_every_database_does_not_clear_the_container() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.sees_some_databases.borrow_mut() = true;
        // The catalog it gets is empty, which would pass.
        *harness.sql.rows.borrow_mut() = Vec::new();
        let error = confirm_delete(&mut harness).unwrap_err();
        assert_eq!(
            error.message(),
            "Unable to check that no user (non-system) database is present: alice cannot see every database, so the list SQL Server gives it may be incomplete"
        );
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions: {error:?}");
        };
        assert!(hints[0].contains("--force"), "{hints:?}");
        // Only the permission was asked: the catalog and the files were not
        // trusted, and the container was not touched.
        let queries = harness.sql.queries.borrow().clone();
        assert_eq!(queries.len(), 1, "{queries:?}");
        assert!(
            queries[0].contains("IS_SRVROLEMEMBER") && queries[0].contains("ALTER ANY DATABASE"),
            "{queries:?}"
        );
        assert!(harness.runtime.events().is_empty());
        assert_eq!(harness.config.config().current_context, "mssql");
    }

    #[test]
    fn force_does_not_ask_what_the_login_can_see() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.sees_some_databases.borrow_mut() = true;
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: true,
            },
        )
        .unwrap();
        assert!(harness.sql.queries.borrow().is_empty());
    }

    #[test]
    fn output_of_the_search_that_is_not_all_there_does_not_clear_the_container() {
        use crate::container::OutputFault;

        for fault in [
            OutputFault::EndedInFrame,
            OutputFault::TooLong { limit: 16_777_216 },
        ] {
            let mut harness = with_context("mssql", 1433);
            *harness.runtime.exec_failure.borrow_mut() = Some(ContainerError::IncompleteOutput {
                operation: "exec",
                fault,
            });
            let error = confirm_delete(&mut harness).unwrap_err();
            assert!(
                error
                    .message()
                    .starts_with("Unable to check that no user (non-system) database is present: The container runtime's output of `exec` "),
                "{error}"
            );
            assert!(
                error.message().ends_with("so it is not complete"),
                "{error}"
            );
            let Hints::Suggestions(hints) = error.hints() else {
                panic!("no suggestions: {error:?}");
            };
            assert!(hints[0].contains("--force"), "{hints:?}");
            assert!(
                !harness
                    .runtime
                    .events()
                    .iter()
                    .any(|event| event.starts_with("stop") || event.starts_with("rm"))
            );
            assert_eq!(harness.config.config().current_context, "mssql");
        }
    }

    #[test]
    fn a_stalled_server_is_given_a_minute_to_start_and_then_the_container_is_not_cleared() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        let error = confirm_delete(&mut harness).unwrap_err();
        assert!(
            error
                .message()
                .contains("did not accept connections within 60 seconds"),
            "{error}"
        );
        assert_eq!(harness.sql.logins.borrow().len(), 30);
        assert!(harness.runtime.events().is_empty());
    }

    #[test]
    fn a_server_that_cannot_be_asked_does_not_clear_the_container() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.fail_on.borrow_mut() = Some("sys.databases");
        let error = confirm_delete(&mut harness).unwrap_err();
        assert!(
            error
                .message()
                .starts_with("Unable to check that no user (non-system) database is present: "),
            "{error}"
        );
        assert!(error.message().contains("as alice"), "{error}");
        assert!(!error.message().contains("p@ss"), "{error}");
        assert!(harness.runtime.events().is_empty());

        let mut harness = with_context("mssql", 1433);
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        let error = confirm_delete(&mut harness).unwrap_err();
        assert!(error.message().contains("closed"), "{error}");
        assert!(harness.runtime.events().is_empty());
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions");
        };
        assert!(hints[0].contains("--force"));
    }

    #[test]
    fn a_server_that_is_still_starting_is_waited_for() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(3);
        harness
            .runtime
            .exec_results
            .borrow_mut()
            .push_back(mdf_files(&[MASTER_DATABASE_FILE]));
        confirm_delete(&mut harness).unwrap();
        assert_eq!(harness.sql.logins.borrow().len(), 4);
        let printed = harness.printed();
        assert_eq!(
            printed.matches("Waiting for SQL Server").count(),
            1,
            "{printed}"
        );
    }

    #[test]
    fn a_context_without_a_saved_login_does_not_clear_the_container() {
        let mut harness = with_context("mssql", 1433);
        harness.config.config_mut().users[0].basic_auth = None;
        harness.config.save().unwrap();
        let error = confirm_delete(&mut harness).unwrap_err();
        assert!(error.message().contains("no saved SQL login"), "{error}");
        assert!(harness.sql.logins.borrow().is_empty());
        assert!(harness.runtime.events().is_empty());
    }

    #[test]
    fn force_does_not_ask_the_server() {
        let mut harness = with_context("mssql", 1433);
        *harness.sql.rows.borrow_mut() = vec!["Sales".into()];
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: true,
            },
        )
        .unwrap();
        assert!(harness.sql.logins.borrow().is_empty());
    }

    #[test]
    fn a_container_two_endpoints_record_is_left_alone() {
        let mut harness = with_context("mssql", 1433);
        harness
            .config
            .config_mut()
            .add_container_context(NewContainerContext {
                context_name: "other",
                image: "mcr.microsoft.com/mssql/server:latest",
                sql_address: "127.0.0.1",
                port: 1434,
                container_id: CONTAINER_ID,
                runtime: None,
                username: "bob",
                password: "x",
                password_encryption: PasswordEncryption::None,
            })
            .unwrap();
        harness.config.config_mut().current_context = "mssql".into();
        harness.config.save().unwrap();
        delete(&mut harness, &Delete::default()).unwrap();

        assert!(harness.runtime.events().is_empty());
        assert!(
            harness
                .printed()
                .contains("Context \"other\" still uses the container, leaving it in place\n")
        );
        let config = harness.config.config();
        assert_eq!(config.contexts.len(), 1);
        assert_eq!(config.endpoints[0].endpoint.port, 1434);
    }

    #[test]
    fn the_system_databases_are_not_user_databases() {
        let mut harness = with_context("mssql", 1433);
        harness
            .runtime
            .exec_results
            .borrow_mut()
            .push_back(mdf_files(&[
                "/var/opt/mssql/data/msdbdata.mdf",
                "/var/opt/mssql/data/tempdb.mdf",
                "/var/opt/mssql/data/model.mdf",
                "/var/opt/mssql/data/model_msdbdata.mdf",
                "/var/opt/mssql/data/model_replicatedmaster.mdf",
                MASTER_DATABASE_FILE,
            ]));
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: false,
            },
        )
        .unwrap();
    }

    const AZURE_SQL_IMAGE: &str = "mcr.microsoft.com/mssql/azure-sql-db-server:latest";
    const LOGICAL_MASTER: &str = "/var/opt/mssql/data/sqldbdev_logical_master.mdf";

    /// A harness whose context is an Azure SQL container, which has `sa`.
    fn with_azure_sql_context() -> Harness {
        let mut harness = Harness::new();
        harness
            .config
            .config_mut()
            .add_container_context(NewContainerContext {
                context_name: "mssql",
                image: AZURE_SQL_IMAGE,
                sql_address: "127.0.0.1",
                port: 1433,
                container_id: CONTAINER_ID,
                runtime: None,
                username: "sa",
                password: "p@ss",
                password_encryption: PasswordEncryption::None,
            })
            .unwrap();
        harness.config.save().unwrap();
        harness
    }

    #[test]
    fn an_azure_sql_container_is_checked_as_sa_and_its_logical_master_is_not_a_user_database() {
        let mut harness = with_azure_sql_context();
        harness
            .runtime
            .exec_results
            .borrow_mut()
            .push_back(mdf_files(&[MASTER_DATABASE_FILE, LOGICAL_MASTER]));
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: false,
            },
        )
        .unwrap();
        let login = harness.sql.logins.borrow()[0].clone();
        assert_eq!(
            (login.username.as_str(), login.password.as_str()),
            ("sa", "p@ss")
        );
        assert!(
            harness
                .runtime
                .events()
                .contains(&format!("rm {CONTAINER_ID}"))
        );
    }

    #[test]
    fn the_logical_master_is_a_user_database_in_an_image_that_has_none() {
        let mut harness = with_context("mssql", 1433);
        harness
            .runtime
            .exec_results
            .borrow_mut()
            .push_back(mdf_files(&[MASTER_DATABASE_FILE, LOGICAL_MASTER]));
        let error = confirm_delete(&mut harness).unwrap_err();
        assert!(error.message().contains(LOGICAL_MASTER), "{error}");
    }

    #[test]
    fn an_azure_sql_container_with_a_user_database_is_not_deleted() {
        let mut harness = with_azure_sql_context();
        *harness.sql.rows.borrow_mut() = vec!["sales".to_string()];
        let error = confirm_delete(&mut harness).unwrap_err();
        assert!(error.message().contains("sales"), "{error}");
        assert!(harness.runtime.events().is_empty());
    }

    #[test]
    fn a_container_that_is_not_running_stops_delete_before_anything_is_touched() {
        let mut harness = with_context("mssql", 1433);
        *harness.runtime.state.borrow_mut() = Some(ContainerState { running: false });
        harness.prompt = super::super::testing::FakePrompt("n");
        let error = delete(&mut harness, &Delete::default()).unwrap_err();

        assert_eq!(
            error.message(),
            format!(
                "Container \"{CONTAINER_ID}\" of context \"mssql\" is not running, so it cannot be checked for user (non-system) databases"
            )
        );
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions: {error:?}");
        };
        assert!(
            hints[0].starts_with("Start the container with sqlcmd start")
                && hints[0].contains(", then run sqlcmd delete")
                && hints[0].ends_with(" again"),
            "{hints:?}"
        );
        assert!(
            hints[1].contains("--force")
                && hints[1].contains("only the context")
                && hints[1].contains("saved in the context are lost"),
            "{hints:?}"
        );
        // No question was asked, nothing was run or removed, and the context
        // is where it was.
        assert!(!harness.printed().contains("Do you want to continue"));
        assert!(harness.runtime.events().is_empty());
        assert!(harness.sql.logins.borrow().is_empty());
        assert_eq!(harness.config.config().current_context, "mssql");
        assert_eq!(
            ConfigFile::open(harness.config.path())
                .unwrap()
                .config()
                .contexts
                .len(),
            1
        );
        // `--yes` does not make it safe either.
        assert!(
            delete(
                &mut harness,
                &Delete {
                    yes: true,
                    force: false
                }
            )
            .is_err()
        );
    }

    #[test]
    fn force_removes_only_the_context_of_a_container_that_is_not_running_and_says_how_to_remove_it()
    {
        let mut harness = with_saved_runtime();
        *harness.runtime.state.borrow_mut() = Some(ContainerState { running: false });
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: true,
            },
        )
        .unwrap();

        // The container is left alone, and the context is gone.
        assert!(harness.runtime.events().is_empty());
        assert!(harness.config.config().contexts.is_empty());
        let printed = harness.printed();
        let warning = printed
            .lines()
            .find(|line| line.contains("was left in place"))
            .unwrap_or_else(|| panic!("no warning in:\n{printed}"));
        assert!(
            warning.contains(&format!("Container \"{CONTAINER_ID}\" is not running")),
            "{warning}"
        );
        assert!(
            warning.contains("unix:///run/user/1000/podman/podman.sock"),
            "{warning}"
        );
        assert!(warning.contains("login and the runtime"), "{warning}");
        assert!(
            warning.ends_with(&format!(
                "To remove the container, run: docker rm {CONTAINER_ID}"
            )),
            "{warning}"
        );
        // The success is reported after it.
        assert!(
            printed.ends_with("Operation completed successfully\n"),
            "{printed}"
        );
    }

    #[test]
    fn the_command_to_remove_a_left_container_uses_the_tool_of_its_runtime() {
        let mut harness = with_saved_runtime();
        harness.runtime.tool.set("podman");
        *harness.runtime.state.borrow_mut() = Some(ContainerState { running: false });
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: true,
            },
        )
        .unwrap();
        assert!(
            harness
                .printed()
                .contains(&format!("run: podman rm {CONTAINER_ID}\n")),
            "{}",
            harness.printed()
        );
    }

    #[test]
    fn a_runtime_no_command_reaches_is_named_and_no_command_is_given() {
        let mut harness = with_saved_runtime();
        *harness.runtime.state.borrow_mut() = Some(ContainerState { running: false });
        *harness.runtime.unreachable_by_command.borrow_mut() =
            Some("npipe:////./pipe/podman-machine-default".to_string());
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: true,
            },
        )
        .unwrap();
        let printed = harness.printed();
        assert!(
            printed.contains("use your container tool, connected to that runtime"),
            "{printed}"
        );
        assert!(
            printed.contains("npipe:////./pipe/podman-machine-default"),
            "{printed}"
        );
        assert!(!printed.contains("podman rm") && !printed.contains("docker rm"));
    }

    #[test]
    fn delete_without_a_container_removes_just_the_context() {
        let mut harness = with_context("mssql", 1433);
        harness.config.config_mut().endpoints[0].asset = None;
        harness.config.save().unwrap();
        delete(&mut harness, &Delete::default()).unwrap();
        assert!(harness.runtime.events().is_empty());
        assert!(harness.config.config().contexts.is_empty());
    }

    #[test]
    fn a_context_without_a_container_replaced_while_waiting_is_not_deleted() {
        let mut harness = with_context("mssql", 1433);
        harness.config.config_mut().endpoints[0].asset = None;
        harness.config.save().unwrap();
        let path = harness.config.path().to_path_buf();
        // Another command points the same context at another server before
        // this one takes the lock.
        let mut other = ConfigFile::open(&path).unwrap();
        other
            .update(|config| {
                config.endpoints[0].endpoint.port = 1500;
                Ok::<(), ConfigError>(())
            })
            .unwrap();
        let error = delete(&mut harness, &Delete::default()).unwrap_err();
        assert_eq!(
            error.message(),
            "Context \"mssql\" changed while waiting, nothing was deleted"
        );
        let saved = ConfigFile::open(&path).unwrap();
        assert_eq!(saved.config().contexts.len(), 1);
        assert_eq!(saved.config().endpoints[0].endpoint.port, 1500);
    }

    #[test]
    fn delete_needs_a_current_context_and_says_how_to_make_one() {
        let mut harness = Harness::new();
        let error = delete(&mut harness, &Delete::default()).unwrap_err();
        assert_eq!(error.message(), "No current context");
        let commands: Vec<String> = examples(&error)
            .into_iter()
            .map(|(_, command)| command)
            .collect();
        assert_eq!(
            commands,
            [
                "sqlcmd config get-contexts",
                "sqlcmd create --help",
                "sqlcmd create mssql",
                "sqlcmd config add-context",
            ]
        );
    }

    #[test]
    fn delete_with_a_current_context_but_no_endpoints_says_so() {
        let mut harness = with_context("mssql", 1433);
        harness.config.config_mut().endpoints.clear();
        let error = delete(&mut harness, &Delete::default()).unwrap_err();
        assert_eq!(error.message(), "No endpoints to uninstall");
    }
}
