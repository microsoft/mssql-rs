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
use std::str::FromStr;
use std::thread;
use std::time::Duration;

use mssql_sqlcmd::container::{RuntimeCatalog, RuntimeRequest};
use mssql_sqlcmd::modern::config::ConfigFile;
use mssql_sqlcmd::modern::run;
use mssql_sqlcmd::modern::secret::PasswordEncryption;
use mssql_sqlcmd::modern::sql::{SqlConnector, SqlLogin, SqlSession, TdsConnector};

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

/// Removes the container however the test ends.
struct Cleanup<'a>(&'a Path);

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        let _ = sqlcmd(self.0, &["delete", "--yes", "--force"]);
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
        match TdsConnector.connect(login) {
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
        let port = (14350 + index).to_string();
        let _cleanup = Cleanup(&config);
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
        let _cleanup = Cleanup(&config);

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
        let saved_address = text
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("address: ")
                    .filter(|a| a.contains("://"))
            })
            .expect("the runtime's address is kept")
            .to_string();

        assert_eq!(sqlcmd(&config, &["stop"]), 0, "stop on {runtime}");
        assert_eq!(sqlcmd(&config, &["start"]), 0, "start on {runtime}");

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
        let catalog = RuntimeCatalog::standard();
        let selected = catalog
            .select(&RuntimeRequest::Address(saved_address))
            .unwrap_or_else(|error| panic!("{error:?}"));
        println!("runtime after delete: {}", selected.identity.display);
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
        let _cleanup = Cleanup(&config);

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
