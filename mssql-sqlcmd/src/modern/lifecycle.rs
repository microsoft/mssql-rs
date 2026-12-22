// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `sqlcmd start`, `stop` and `delete`: the current context's container.

use std::str::FromStr;

use clap::Args;

use super::config::{ConfigFile, RuntimeDetails, SqlConfig};
use super::create::{connect_command, shell_quote};
use super::environment::Environment;
use super::error::{CommandError, HintExample};
use super::output::Output;
use super::profile::{MASTER_DATABASE_FILE, Profile};
use super::secret::PasswordEncryption;
use super::selection;
use super::sql::{self, SqlError, SqlLogin, SqlSession};
use crate::container::{ContainerId, ContainerRuntime};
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
struct CurrentContainer {
    context: String,
    image: String,
    id: ContainerId,
    /// The runtime it was made in, when that was kept.
    runtime: Option<RuntimeDetails>,
}

/// Starts the current context's container.
pub fn start(
    env: &Environment<'_>,
    config: &ConfigFile,
    out: &mut Output,
) -> Result<(), CommandError> {
    let current = current_container(config, "modern.start.hint_create")?;
    let runtime = selection::of_container(env, current.runtime.as_ref(), out)?;
    out.info(&tr(
        "modern.start.starting",
        &[("image", &current.image), ("context", &current.context)],
    ));
    runtime.start(&current.id)?;
    Ok(())
}

/// Stops the current context's container.
pub fn stop(
    env: &Environment<'_>,
    config: &ConfigFile,
    out: &mut Output,
) -> Result<(), CommandError> {
    let current = current_container(config, "modern.stop.hint_create")?;
    let runtime = selection::of_container(env, current.runtime.as_ref(), out)?;
    out.info(&tr(
        "modern.stop.stopping",
        &[("image", &current.image), ("context", &current.context)],
    ));
    runtime.stop(&current.id)?;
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
    }))
}

impl Delete {
    /// Removes the current context, and its container with it.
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
        let shared = config
            .config()
            .context_sharing_container(&name)
            .map(str::to_string);
        match (&planned, &shared) {
            (Some(container), None) => self.confirm(env, container, out)?,
            (Some(_), Some(other)) => {
                out.info(&tr("modern.delete.container_shared", &[("context", other)]))
            }
            _ => {}
        }
        // The runtime is reached before the lock is taken, so that one that is
        // not running is reported without the file held.
        let runtime = match (&planned, &shared) {
            (Some(container), None) => Some(selection::of_container(
                env,
                container.runtime.as_ref(),
                out,
            )?),
            _ => None,
        };

        // What was confirmed is checked again under the lock, which stays
        // taken until the context is gone: another command could have replaced
        // the context while the question waited.
        config.update(|config| {
            let changed = || CommandError::new(tr("modern.delete.changed", &[("context", &name)]));
            if config.endpoint_of(&name).is_none() {
                return Err(changed());
            }
            let now = container_of(config, &name)?;
            let still_shared = config.context_sharing_container(&name).map(str::to_string);
            if now.as_ref().map(|c| c.id.as_str()) != planned.as_ref().map(|c| c.id.as_str())
                || still_shared != shared
            {
                return Err(changed());
            }
            if let (Some(container), None) = (&now, &still_shared) {
                let runtime = runtime.as_deref().ok_or_else(changed)?;
                self.remove_container(env, runtime, container, config, out)?;
            }
            config.remove_context(&name);
            Ok(())
        })?;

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

    fn remove_container(
        &self,
        env: &Environment<'_>,
        runtime: &dyn ContainerRuntime,
        current: &CurrentContainer,
        config: &SqlConfig,
        out: &mut Output,
    ) -> Result<(), CommandError> {
        // go-sqlcmd looks for the container among the running ones only, so a
        // stopped container is treated as gone and is left behind.
        let running = runtime
            .inspect(&current.id)?
            .is_some_and(|state| state.running);
        if running && !self.force {
            out.info(&tr("modern.delete.verifying", &[]));
            let login = login_of(config, &current.context)?;
            user_database_safety_check(
                env,
                runtime,
                &current.id,
                Profile::of_image(&current.image),
                &login,
                out,
            )?;
        }

        out.info(&tr(
            "modern.delete.removing",
            &[("context", &current.context)],
        ));
        if running {
            out.info(&tr("modern.delete.stopping", &[("image", &current.image)]));
            runtime.stop(&current.id)?;
            runtime.remove(&current.id)?;
        } else {
            out.warn(&tr("modern.delete.already_gone", &[("id", &current.id)]));
        }
        Ok(())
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

/// The login the context called `name` connects to its container with.
fn login_of(config: &SqlConfig, name: &str) -> Result<SqlLogin, CommandError> {
    let no_check = |reason: String| {
        CommandError::caused_by(tr("modern.delete.scan_failed", &[]), reason).with_suggestions(
            vec![tr("modern.delete.hint_force", &[("flag", &"--force")])],
        )
    };
    let endpoint = config
        .endpoint_of(name)
        .ok_or_else(|| no_check(tr("modern.delete.no_login", &[])))?;
    let auth = config
        .user_of(name)
        .and_then(|user| user.basic_auth.as_ref())
        .ok_or_else(|| no_check(tr("modern.delete.no_login", &[])))?;
    let password = PasswordEncryption::from_str(&auth.password_encryption)
        .and_then(|method| method.decode(&auth.password))
        .map_err(|error| no_check(error.to_string()))?;
    Ok(SqlLogin {
        address: endpoint.endpoint.address.clone(),
        port: endpoint.endpoint.port,
        username: auth.username.clone(),
        password,
        database: "master".to_string(),
    })
}

/// The databases that are not SQL Server's own, whatever their files are
/// called.
const USER_DATABASES: &str = "SELECT name FROM sys.databases WHERE database_id > 4 ORDER BY name";

/// `DROP DATABASE` for `database`, as a command line for the native sqlcmd.
fn drop_database_command(connect: &str, database: &str) -> String {
    let statement = format!("DROP DATABASE [{}]", database.replace(']', "]]"));
    format!("`{connect} -d master -Q {}`", shell_quote(&statement))
}

/// How many times a server that was just started is tried before the check
/// gives up.
const CONNECT_ATTEMPTS: u32 = 15;

/// A session on the server, tried again for a while when it does not answer.
fn connect_when_ready(
    env: &Environment<'_>,
    login: &SqlLogin,
    out: &mut Output,
) -> Result<Box<dyn SqlSession>, SqlError> {
    sql::connect_when_ready(env.sql, login, CONNECT_ATTEMPTS, |attempt| {
        if attempt == 1 {
            out.info(&tr("modern.delete.waiting_for_sql", &[]));
        }
        Ok(())
    })
}

/// Refuses to go on when the container holds a database that is not one of
/// SQL Server's own, which deleting the container would destroy. SQL Server
/// is asked first, which finds a database whatever its files are called; the
/// files are then searched for any that no database uses. A check that cannot
/// finish does not clear the container.
fn user_database_safety_check(
    env: &Environment<'_>,
    runtime: &dyn ContainerRuntime,
    container: &ContainerId,
    profile: Profile,
    login: &SqlLogin,
    out: &mut Output,
) -> Result<(), CommandError> {
    let connect = connect_command(&login.address, login.port, &login.username);
    let no_check = |reason: String| {
        CommandError::caused_by(tr("modern.delete.scan_failed", &[]), reason).with_suggestions(
            vec![tr("modern.delete.hint_force", &[("flag", &"--force")])],
        )
    };
    let login_failed = |error: SqlError| {
        no_check(tr(
            "modern.delete.login_failed",
            &[("user", &login.username), ("error", &error)],
        ))
    };
    let mut session = connect_when_ready(env, login, out).map_err(login_failed)?;
    let databases = session.first_column(USER_DATABASES).map_err(login_failed)?;
    if let Some(first) = databases.first() {
        return Err(user_database_error(
            &databases.join(", "),
            &drop_database_command(&connect, first),
        ));
    }

    let found = runtime.exec(container, &["find", "/", "-iname", "*.mdf"])?;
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
        return Err(no_check(reason));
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

fn user_database_error(what: &str, drop_command: &str) -> CommandError {
    CommandError::new(tr(
        "modern.delete.user_database_present",
        &[("file", &what)],
    ))
    .with_suggestions(vec![
        tr(
            "modern.delete.hint_drop_database",
            &[("command", &drop_command)],
        ),
        tr("modern.delete.hint_force", &[("flag", &"--force")]),
    ])
}

#[cfg(test)]
mod tests {
    use super::super::config::NewContainerContext;
    use super::super::error::Hints;
    use super::super::secret::PasswordEncryption;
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
        assert!(harness.runtime.events().is_empty());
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
            hints[0].contains("sqlcmd -S 127.0.0.1,1433 -U alice -d master -Q"),
            "{hints:?}"
        );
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
        assert!(harness.sql.queries.borrow()[0].contains("sys.databases"));
        assert!(harness.runtime.events().is_empty());
        assert_eq!(harness.config.config().current_context, "mssql");
    }

    #[test]
    fn a_name_with_a_bracket_is_escaped_in_the_drop_hint() {
        assert_eq!(
            drop_database_command("sqlcmd -S s", "a]b"),
            if cfg!(windows) {
                "`sqlcmd -S s -d master -Q \"DROP DATABASE [a]]b]\"`"
            } else {
                "`sqlcmd -S s -d master -Q 'DROP DATABASE [a]]b]'`"
            }
        );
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
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(CONNECT_ATTEMPTS);
        let error = confirm_delete(&mut harness).unwrap_err();
        assert!(error.message().contains("closed"), "{error}");
        assert_eq!(harness.sql.logins.borrow().len(), CONNECT_ATTEMPTS as usize);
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
    fn a_container_that_is_not_running_is_left_and_only_the_context_goes() {
        let mut harness = with_context("mssql", 1433);
        *harness.runtime.state.borrow_mut() = Some(ContainerState { running: false });
        delete(
            &mut harness,
            &Delete {
                yes: true,
                force: false,
            },
        )
        .unwrap();
        assert!(harness.runtime.events().is_empty());
        assert!(harness.config.config().contexts.is_empty());
        assert!(harness.printed().contains(&format!(
            "Container \"{CONTAINER_ID}\" no longer exists, continuing to remove context...\n"
        )));
    }

    #[test]
    fn a_container_that_is_gone_is_not_an_error() {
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
