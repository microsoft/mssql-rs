// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Runs the modern commands, `create mssql`, `stop`, `start` and `delete`, as
//! sqlcmd runs them, against real container runtimes and the real SQL Server
//! image.
//!
//! These download the SQL Server image and start SQL Server, so they are
//! ignored by default:
//!
//! ```text
//! cargo test -p mssql-sqlcmd --test modern_live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! `SQLCMD_LIVE_RUNTIMES` lists what to run them on, separated by commas:
//! names or addresses, as `--runtime` takes them. It defaults to `auto`.
//! `SQLCMD_LIVE_TAG` is the image tag (`2022-latest` by default) of the SQL
//! Server tests; `SQLCMD_LIVE_AZURE_SQL_TAG` that of the Azure SQL one
//! (`latest`, the only one there is).

#![cfg(target_pointer_width = "64")]

use std::path::Path;
use std::rc::Rc;
use std::str::FromStr;
use std::thread;
use std::time::Duration;

use mssql_sqlcmd::container::{
    ContainerError, ContainerId, ContainerRuntime, ContainerState, RuntimeCatalog, RuntimeRequest,
};
use mssql_sqlcmd::modern::config::ConfigFile;
use mssql_sqlcmd::modern::run;
use mssql_sqlcmd::modern::secret::PasswordEncryption;
use mssql_sqlcmd::modern::sql::{
    CONNECT_TIMEOUT, SqlConnector, SqlLogin, SqlSession, TdsConnector,
};

fn runtimes() -> Vec<String> {
    std::env::var("SQLCMD_LIVE_RUNTIMES")
        .unwrap_or_else(|_| "auto".to_string())
        .split(',')
        .map(str::to_string)
        .collect()
}

fn sqlcmd(config: &Path, arguments: &[&str]) -> i32 {
    let mut command = vec!["sqlcmd".to_string()];
    command.extend(arguments.iter().map(ToString::to_string));
    command.push("--sqlconfig".to_string());
    command.push(config.display().to_string());
    println!("\n$ {}", command.join(" "));
    run(command)
}

/// The runtime's address and the id of the container the config's context
/// keeps, if it has one.
fn saved_container(config: &Path) -> Option<(String, String)> {
    let text = std::fs::read_to_string(config).ok()?;
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .map(str::to_string)
    };
    let address = text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("address: ")
            .filter(|address| address.contains("://"))
            .map(str::to_string)
    })?;
    Some((address, value("id: ")?))
}

/// The runtime at `address`, opened through the crate's own runtime API.
fn runtime_at(address: &str) -> Option<Rc<dyn ContainerRuntime>> {
    RuntimeCatalog::standard()
        .select(&RuntimeRequest::Address(address.to_string()))
        .ok()
        .map(|selected| selected.runtime)
}

/// What the runtime says about the container `reference`, an id or a name:
/// `None` only when the runtime says there is no such container. An engine
/// that cannot be asked is an error, which is not the same as a container
/// that is gone.
fn state_of(
    runtime: &dyn ContainerRuntime,
    reference: &str,
) -> Result<Option<ContainerState>, ContainerError> {
    runtime.inspect(&ContainerId::new(reference)?)
}

/// Stops and removes the container `reference` through the runtime, whatever
/// state it is in. Returns whether it was there, or could not be told not to
/// be: a container that cannot be inspected is still tried.
fn remove_container(runtime: &dyn ContainerRuntime, reference: &str) -> bool {
    let running = match state_of(runtime, reference) {
        Ok(None) => return false,
        Ok(Some(state)) => state.running,
        Err(error) => {
            println!("!! could not inspect container {reference}: {error}");
            true
        }
    };
    let id = ContainerId::new(reference).unwrap();
    if running {
        let _ = runtime.stop(&id);
    }
    if let Err(error) = runtime.remove(&id) {
        println!("!! could not remove container {reference}: {error}");
    }
    true
}

/// Removes the container however the test ends: through `sqlcmd delete`, and
/// then directly through the runtime, which `delete` does not do for a
/// container that is not running, or when it fails.
struct Cleanup<'a> {
    config: &'a Path,
    /// What `--runtime` was given.
    runtime: &'a str,
    /// The name the container was created with.
    name: &'a str,
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        // What the context keeps is read before `delete` forgets it.
        let kept = saved_container(self.config);
        let _ = sqlcmd(self.config, &["delete", "--yes", "--force"]);

        let runtime = match &kept {
            Some((address, _)) => runtime_at(address),
            None => self
                .runtime
                .parse::<RuntimeRequest>()
                .ok()
                .and_then(|request| {
                    RuntimeCatalog::standard()
                        .select(&request)
                        .ok()
                        .map(|selected| selected.runtime)
                }),
        };
        let Some(runtime) = runtime else {
            println!("!! cleanup could not reach the runtime {}", self.runtime);
            return;
        };
        let mut references = vec![self.name.to_string()];
        references.extend(kept.map(|(_, id)| id));
        for reference in references {
            if remove_container(runtime.as_ref(), &reference) {
                println!("cleanup removed container {reference} through the runtime");
            }
        }
    }
}

/// The login the current context of `config` holds.
fn saved_login(config: &Path) -> SqlLogin {
    let file = ConfigFile::open(config).unwrap();
    let current = file.config().current().unwrap();
    let auth = current.user.unwrap().basic_auth.as_ref().unwrap();
    let password = PasswordEncryption::from_str(&auth.password_encryption)
        .unwrap()
        .decode(&auth.password)
        .unwrap();
    SqlLogin {
        address: current.endpoint.endpoint.address.clone(),
        port: current.endpoint.endpoint.port,
        username: auth.username.clone(),
        password,
        database: "master".to_string(),
    }
}

/// A session as `login`, tried again for as long as a server that was just
/// started takes to accept it.
fn connect(login: &SqlLogin) -> Box<dyn SqlSession> {
    let mut last = None;
    for _ in 0..60 {
        match TdsConnector.connect(login, CONNECT_TIMEOUT) {
            Ok(session) => return session,
            Err(error) => {
                last = Some(error);
                thread::sleep(Duration::from_secs(2));
            }
        }
    }
    panic!("no login as {}: {:?}", login.username, last);
}

#[test]
#[ignore = "downloads the Azure SQL image and needs a running container runtime"]
fn an_azure_sql_container_is_made_stopped_started_and_deleted_on_each_runtime() {
    let tag = std::env::var("SQLCMD_LIVE_AZURE_SQL_TAG").unwrap_or_else(|_| "latest".to_string());
    let folder = tempfile::tempdir().unwrap();
    for (index, runtime) in runtimes().iter().enumerate() {
        println!("\n================ {runtime}");
        let config = folder.path().join(format!("sqlconfig-{index}"));
        let name = format!("sqlcmd-live-azure-{}-{index}", std::process::id());
        let port = (14360 + index).to_string();
        let _cleanup = Cleanup {
            config: &config,
            runtime,
            name: &name,
        };
        let repo = ["--repo", "mssql/azure-sql-db-server"];

        let mut get_tags = vec!["create", "mssql"];
        get_tags.extend(repo);
        get_tags.push("get-tags");
        assert_eq!(sqlcmd(&config, &get_tags), 0, "get-tags");

        let mut create = vec![
            "create",
            "mssql",
            "--accept-eula",
            "--runtime",
            runtime,
            "--tag",
            &tag,
            "--name",
            &name,
            "--port",
            &port,
        ];
        create.extend(repo);
        assert_eq!(sqlcmd(&config, &create), 0, "create on {runtime}");

        // The context is sa's, with the password the container was given.
        let text = std::fs::read_to_string(&config).unwrap();
        println!("--- sqlconfig\n{}", redact(&text));
        let login = saved_login(&config);
        assert_eq!(login.username, "sa");
        let edition = |login: &SqlLogin| {
            connect(login)
                .first_column("SELECT CAST(SERVERPROPERTY('EngineEdition') AS varchar(10))")
                .unwrap()
        };
        // 5 is Azure SQL Database.
        assert_eq!(edition(&login), ["5"]);

        assert_eq!(sqlcmd(&config, &["stop"]), 0, "stop on {runtime}");
        assert_eq!(sqlcmd(&config, &["start"]), 0, "start on {runtime}");
        assert_eq!(edition(&login), ["5"], "sa works after a restart");

        // Delete refuses to lose a user database, and does not touch the
        // container or the context.
        let mut session = connect(&login);
        session.first_column("CREATE DATABASE livedb").unwrap();
        assert_eq!(
            sqlcmd(&config, &["delete", "--yes"]),
            1,
            "delete refuses over the user database"
        );
        assert!(
            std::fs::read_to_string(&config)
                .unwrap()
                .contains("currentcontext: mssql")
        );

        // Without it, the check passes, as sa, over the files of an image whose
        // logical master is not a user's database.
        session.first_column("DROP DATABASE livedb").unwrap();
        drop(session);
        assert_eq!(
            sqlcmd(&config, &["delete", "--yes"]),
            0,
            "delete on {runtime}"
        );
        let after = std::fs::read_to_string(&config).unwrap();
        assert!(
            !after.contains("container:"),
            "the container is gone:\n{after}"
        );
        println!("================ {runtime} done");
    }
}

#[test]
#[ignore = "downloads SQL Server and needs a running container runtime"]
fn the_commands_make_stop_start_and_delete_sql_server_on_each_runtime() {
    let tag = std::env::var("SQLCMD_LIVE_TAG").unwrap_or_else(|_| "2022-latest".to_string());
    let folder = tempfile::tempdir().unwrap();
    for (index, runtime) in runtimes().iter().enumerate() {
        println!("\n================ {runtime}");
        let config = folder.path().join(format!("sqlconfig-{index}"));
        let name = format!("sqlcmd-live-{}-{index}", std::process::id());
        let port = (14330 + index).to_string();
        let _cleanup = Cleanup {
            config: &config,
            runtime,
            name: &name,
        };

        // A database is made, so that delete's safety check has a user
        // database to refuse over.
        let created = sqlcmd(
            &config,
            &[
                "create",
                "mssql",
                "--accept-eula",
                "--runtime",
                runtime,
                "--tag",
                &tag,
                "--name",
                &name,
                "--port",
                &port,
                "--user-database",
                "livedb",
            ],
        );
        assert_eq!(created, 0, "create on {runtime}");

        // The context keeps the runtime the container was made in.
        let text = std::fs::read_to_string(&config).unwrap();
        println!("--- sqlconfig\n{}", redact(&text));
        assert!(
            text.contains("runtime:"),
            "the runtime is kept:\n{}",
            redact(&text)
        );
        assert!(text.contains("provider: engine"));
        let (saved_address, container_id) =
            saved_container(&config).expect("the runtime's address and the id are kept");
        let engine = runtime_at(&saved_address).expect("the saved runtime answers");

        assert_eq!(sqlcmd(&config, &["stop"]), 0, "stop on {runtime}");
        assert_eq!(
            state_of(engine.as_ref(), &container_id).unwrap(),
            Some(ContainerState { running: false }),
            "stop on {runtime} stopped the container"
        );
        // Start waits until the saved login works.
        assert_eq!(sqlcmd(&config, &["start"]), 0, "start on {runtime}");
        assert_eq!(
            state_of(engine.as_ref(), &container_id).unwrap(),
            Some(ContainerState { running: true })
        );

        // Delete refuses to lose the user database, and does not touch the
        // container or the context.
        assert_eq!(
            sqlcmd(&config, &["delete", "--yes"]),
            1,
            "delete refuses over the user database"
        );
        assert!(
            std::fs::read_to_string(&config)
                .unwrap()
                .contains("currentcontext: mssql")
        );
        assert!(state_of(engine.as_ref(), &container_id).unwrap().is_some());

        assert_eq!(
            sqlcmd(&config, &["delete", "--yes", "--force"]),
            0,
            "delete --force on {runtime}"
        );
        let after = std::fs::read_to_string(&config).unwrap();
        assert!(
            !after.contains("container:"),
            "the container is gone:\n{after}"
        );

        // The container is gone from the runtime itself.
        assert_eq!(
            state_of(engine.as_ref(), &container_id).unwrap(),
            None,
            "the container is gone from {runtime}"
        );
        println!("================ {runtime} done");
    }
}

#[test]
#[ignore = "downloads SQL Server and needs a running container runtime"]
fn a_container_that_is_stopped_is_not_deleted_silently_on_each_runtime() {
    let tag = std::env::var("SQLCMD_LIVE_TAG").unwrap_or_else(|_| "2022-latest".to_string());
    let folder = tempfile::tempdir().unwrap();
    for (index, runtime) in runtimes().iter().enumerate() {
        println!("\n================ {runtime}");
        let config = folder.path().join(format!("sqlconfig-{index}"));
        let name = format!("sqlcmd-stopped-{}-{index}", std::process::id());
        let port = (14350 + index).to_string();
        let _cleanup = Cleanup {
            config: &config,
            runtime,
            name: &name,
        };

        let created = sqlcmd(
            &config,
            &[
                "create",
                "mssql",
                "--accept-eula",
                "--runtime",
                runtime,
                "--tag",
                &tag,
                "--name",
                &name,
                "--port",
                &port,
            ],
        );
        assert_eq!(created, 0, "create on {runtime}");
        let (address, container_id) = saved_container(&config).expect("the container is kept");
        let engine = runtime_at(&address).expect("the saved runtime answers");

        assert_eq!(sqlcmd(&config, &["stop"]), 0, "stop on {runtime}");

        // Without --force nothing is touched: the context stays, and so does
        // the container.
        assert_eq!(
            sqlcmd(&config, &["delete", "--yes"]),
            1,
            "delete refuses a container that is not running on {runtime}"
        );
        assert!(
            std::fs::read_to_string(&config)
                .unwrap()
                .contains("currentcontext: mssql")
        );
        assert_eq!(
            state_of(engine.as_ref(), &container_id).unwrap(),
            Some(ContainerState { running: false })
        );

        // With --force only the context goes, and the warning says how to
        // remove the container; the container is still there.
        assert_eq!(
            sqlcmd(&config, &["delete", "--yes", "--force"]),
            0,
            "delete --force on {runtime}"
        );
        let after = std::fs::read_to_string(&config).unwrap();
        assert!(
            !after.contains("container:"),
            "the context is gone:\n{after}"
        );
        assert_eq!(
            state_of(engine.as_ref(), &container_id).unwrap(),
            Some(ContainerState { running: false }),
            "the container was left on {runtime}"
        );

        // As the warning says, the container is removed by hand.
        assert!(remove_container(engine.as_ref(), &container_id));
        assert_eq!(state_of(engine.as_ref(), &container_id).unwrap(), None);
        println!("================ {runtime} done");
    }
}

#[test]
#[ignore = "downloads SQL Server and a backup, and needs a running container runtime"]
fn a_backup_is_downloaded_into_the_container_and_restored_on_each_runtime() {
    let tag = std::env::var("SQLCMD_LIVE_TAG").unwrap_or_else(|_| "2022-latest".to_string());
    let folder = tempfile::tempdir().unwrap();
    for (index, runtime) in runtimes().iter().enumerate() {
        println!("\n================ {runtime}");
        let config = folder.path().join(format!("sqlconfig-{index}"));
        let name = format!("sqlcmd-restore-{}-{index}", std::process::id());
        let port = (14340 + index).to_string();
        let _cleanup = Cleanup {
            config: &config,
            runtime,
            name: &name,
        };

        let created = sqlcmd(
            &config,
            &[
                "create",
                "mssql",
                "--accept-eula",
                "--runtime",
                runtime,
                "--tag",
                &tag,
                "--name",
                &name,
                "--port",
                &port,
                "--using",
                "https://aka.ms/AdventureWorksLT.bak",
            ],
        );
        assert_eq!(created, 0, "create --using on {runtime}");
        assert_eq!(
            sqlcmd(&config, &["delete", "--yes", "--force"]),
            0,
            "delete on {runtime}"
        );
    }
}

/// The sqlconfig with its passwords left out.
fn redact(text: &str) -> String {
    text.lines()
        .map(|line| {
            if line.trim_start().starts_with("password:") {
                "    password: <redacted>".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
