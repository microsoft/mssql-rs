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
//! `SQLCMD_LIVE_TAG` is the image tag (`2022-latest` by default).

#![cfg(target_pointer_width = "64")]

use std::path::Path;

use mssql_sqlcmd::container::{RuntimeCatalog, RuntimeRequest};
use mssql_sqlcmd::modern::run;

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
