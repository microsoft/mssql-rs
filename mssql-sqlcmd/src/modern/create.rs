// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `sqlcmd create mssql`: SQL Server in a container, with a login for the
//! user, and an optional database restored from a backup on the web.

use std::borrow::Cow;
use std::path::Path;
use std::time::Duration;

use clap::Args;
use percent_encoding::percent_decode_str;
use reqwest::Url;

use super::config::{ConfigError, ConfigFile, NewContainerContext, RuntimeDetails};
use super::environment::Environment;
use super::error::CommandError;
use super::output::Output;
use super::profile::{Account, Profile, Readiness};
use super::ready::{self, ReadyError, Wait};
use super::secret::{PasswordEncryption, PasswordPolicy, SecretError, generate_password};
use super::selection;
use super::shell::CommandLine;
use super::sql::{SqlLogin, SqlSession};
use crate::container::{
    ContainerId, ContainerRuntime, EnvVar, Platform, PortBinding, RunSpec, RuntimeRequest,
    SqlEndpoint,
};
use crate::i18n::tr;

pub(super) const DEFAULT_COLLATION: &str = "SQL_Latin1_General_CP1_CI_AS";
pub(super) const DEFAULT_ERRORLOG_WAIT_LINE: &str = "The default language";
const DEFAULT_CONTEXT_NAME: &str = "mssql";
const TDS_PORT: u16 = 1433;

/// Where the container's SQL Server keeps the backup it restores from.
const BACKUP_FOLDER: &str = "/var/opt/mssql/backup";

/// Where the files of a restored database go: a folder of their own, so that
/// their names cannot be those of a database `--user-database` made in the
/// folder where SQL Server keeps its own.
const RESTORE_FOLDER: &str = "/var/opt/mssql/data/restored";

/// How long a backup has to be downloaded into the container, and how long
/// SQL Server has to restore it. Both are far beyond what the other steps
/// are given: the time they take follows the size of the backup.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const RESTORE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Args, Clone, Debug)]
pub struct CreateMssql {
    /// Container registry
    #[arg(long, default_value = "mcr.microsoft.com")]
    pub registry: String,

    /// Container repository (mssql/azure-sql-db-server makes an Azure SQL
    /// Database container)
    #[arg(long, default_value = "mssql/server")]
    pub repo: String,

    /// Tag to use, use get-tags to see list of tags
    #[arg(long, default_value = "latest")]
    pub tag: String,

    /// Context name (a default context name will be created if not provided)
    #[arg(short = 'c', long)]
    pub context_name: Option<String>,

    /// Create a user database and set it as the default for login
    #[arg(short = 'u', long)]
    pub user_database: Option<String>,

    /// Accept the SQL Server EULA
    #[arg(long)]
    pub accept_eula: bool,

    /// Generated password length
    #[arg(long, default_value_t = 50)]
    pub password_length: usize,

    /// Minimum number of special characters
    #[arg(long, default_value_t = 10)]
    pub password_min_special: usize,

    /// Minimum number of numeric characters
    #[arg(long, default_value_t = 10)]
    pub password_min_number: usize,

    /// Minimum number of upper characters
    #[arg(long, default_value_t = 10)]
    pub password_min_upper: usize,

    /// Special character set to include in password
    #[arg(long, default_value = "!@#$%&*")]
    pub password_special_chars: String,

    /// Password encryption method in sqlconfig file
    #[arg(long, default_value = "none")]
    pub password_encryption: PasswordEncryption,

    /// Don't download image.  Use already downloaded image
    #[arg(long)]
    pub cached: bool,

    /// Line in errorlog to wait for before connecting
    #[arg(long, default_value = DEFAULT_ERRORLOG_WAIT_LINE)]
    pub errorlog_wait_line: String,

    /// Specify a custom name for the container rather than a randomly generated one
    #[arg(long)]
    pub name: Option<String>,

    /// Explicitly set the container hostname, it defaults to the container ID
    #[arg(long)]
    pub hostname: Option<String>,

    /// Specifies the image CPU architecture (amd64 unless the image is for
    /// Azure SQL Database, which uses this computer's)
    #[arg(long)]
    pub architecture: Option<String>,

    /// Specifies the image operating system
    #[arg(long, default_value = "linux")]
    pub os: String,

    /// The SQL Server collation
    #[arg(long, default_value = DEFAULT_COLLATION)]
    pub collation: String,

    /// Port (next available port from 1433 upwards used by default)
    #[arg(long, default_value_t = 0)]
    pub port: u16,

    /// Download (into container) and attach database (.bak) from URL
    #[arg(long)]
    pub using: Option<String>,

    /// Container runtime to create the container in: docker, podman, auto
    /// (the default), or the address of a Docker-compatible runtime, such as
    /// npipe:////./pipe/podman-machine-default (Windows) or
    /// unix:///run/user/1000/podman/podman.sock (Linux)
    #[arg(long, default_value = "auto")]
    pub runtime: RuntimeRequest,
}

/// What a new container's context is made of that is known before the
/// container exists.
struct NewContext<'a> {
    name: &'a str,
    image: &'a str,
    username: &'a str,
    password: &'a str,
    encryption: PasswordEncryption,
    runtime: &'a RuntimeDetails,
}

impl<'a> NewContext<'a> {
    /// The context of the container `container_id`, reached at `sql`.
    fn of(&self, container_id: &'a str, sql: &'a SqlEndpoint) -> NewContainerContext<'a> {
        NewContainerContext {
            context_name: self.name,
            image: self.image,
            sql_address: &sql.address,
            port: sql.port,
            container_id,
            runtime: Some(self.runtime.clone()),
            username: self.username,
            password: self.password,
            password_encryption: self.encryption,
        }
    }
}

impl CreateMssql {
    pub fn run(
        &self,
        env: &Environment<'_>,
        config: &mut ConfigFile,
        out: &mut Output,
    ) -> Result<(), CommandError> {
        if !self.accept_eula && !env.eula_accepted {
            return Err(eula_not_accepted());
        }
        let image = format!("{}/{}:{}", self.registry, self.repo, self.tag);
        let context_name = self
            .context_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(DEFAULT_CONTEXT_NAME);
        let profile = Profile::of_image(&image);
        profile.check_options(self, &image)?;
        self.create_container(profile, &image, context_name, env, config, out)
    }

    fn create_container(
        &self,
        profile: Profile,
        image: &str,
        context_name: &str,
        env: &Environment<'_>,
        config: &mut ConfigFile,
        out: &mut Output,
    ) -> Result<(), CommandError> {
        let sa_password = self.generate_password()?;
        // The user connects as the login `create` makes for them, or as `sa`.
        let (username, password) = match profile.account() {
            Account::OsUser => (env.os_user, self.generate_password()?),
            Account::Sa => ("sa", sa_password.clone()),
        };
        let port = match self.port {
            0 => config
                .config()
                .free_tds_port(|port| (env.is_port_free)(port))?,
            port => port,
        };

        let backup = self
            .using()
            .map(|using| validate_using_url(using, env))
            .transpose()?;
        if let Some(database) = self.user_database()
            && !is_valid_database_name(database)
        {
            return Err(CommandError::new(tr(
                "modern.create.database_name_invalid",
                &[("name", &format!("{database:?}"))],
            )));
        }

        // The runtime is chosen before anything is made, so that a choice that
        // cannot be made is told before a long download.
        let selected = selection::choose(env, &self.runtime, out)?;
        let runtime = selected.runtime.as_ref();
        let runtime_details = selection::details_of(&selected);
        let new_context = NewContext {
            name: context_name,
            image,
            username,
            password: &password,
            encryption: self.password_encryption,
            runtime: &runtime_details,
        };
        // Everything the context needs is checked before a container is
        // started for it.
        let loopback = SqlEndpoint {
            address: "127.0.0.1".to_string(),
            port,
        };
        config
            .config()
            .clone()
            .add_container_context(new_context.of("pending", &loopback))?;

        if !self.cached {
            out.info(&tr("modern.create.downloading", &[("image", &image)]));
            self.pull_image(image, profile, runtime)?;
        }

        out.info(&tr("modern.create.starting", &[("image", &image)]));
        let container_id = runtime.run(&self.run_spec(profile, image, &sa_password, port))?;
        // Where SQL Server is reached from here depends on the runtime.
        let sql_endpoint = match runtime.sql_endpoint(&container_id, port) {
            Ok(endpoint) => endpoint,
            Err(error) => return Err(discard_container(runtime, &container_id, error.into())),
        };

        // Saved before SQL Server is ready, so `delete` can remove the
        // container even if SQL Server never comes up.
        let saved: Result<_, ConfigError> = config.update(|config| {
            let previous_context = config.current_context.clone();
            let name = config
                .add_container_context(new_context.of(container_id.as_str(), &sql_endpoint))?;
            Ok((name, previous_context))
        });
        let (context_name, previous_context) = match saved {
            Ok(saved) => saved,
            Err(error) => return Err(discard_container(runtime, &container_id, error.into())),
        };
        out.info(&tr(
            "modern.create.context_created",
            &[
                ("context", &context_name),
                ("file", &config.path().display()),
            ],
        ));

        // One deadline covers the log, the login and the retries between.
        let mut wait = Wait::new(env, Some((runtime, &container_id)), ready::READY_TIMEOUT);
        let not_ready = |error: ReadyError| {
            let mut suggestions = ready::check_suggestions(runtime, &container_id);
            let remove = with_sqlconfig(
                CommandLine::new("sqlcmd").word("delete").word("--force"),
                config.path(),
            );
            suggestions.push(remove.introduced_by(tr(
                "modern.ready.hint_delete",
                &[("command", &remove.text())],
            )));
            error.into_command(suggestions)
        };
        wait.announce(out);
        let sa_login = SqlLogin {
            address: sql_endpoint.address.clone(),
            port: sql_endpoint.port,
            username: "sa".to_string(),
            password: sa_password,
            database: "master".to_string(),
        };
        // SQL Server in the container is up when its log says so, or, for an
        // image that does not log it, when `sa` can log in.
        let mut sql = match profile.readiness() {
            Readiness::ErrorLog => {
                wait.for_log(&self.errorlog_wait_line).map_err(not_ready)?;
                out.info(&tr("modern.create.creating_user", &[("user", &username)]));
                wait.for_login(&sa_login, out).map_err(not_ready)?
            }
            Readiness::Login => wait.for_login(&sa_login, out).map_err(not_ready)?,
        };

        if profile.account() == Account::OsUser {
            self.create_login(sql.as_mut(), username, &password, out)?;
            if let Some(backup) = &backup {
                restore_database(runtime, sql.as_mut(), &container_id, backup, username, out)?;
            }
        }

        let sqlconfig = |command: CommandLine| with_sqlconfig(command, config.path());
        let connect = connect_command(&sql_endpoint.address, sql_endpoint.port, username);
        // Only go-sqlcmd has `config`, so those hints say so.
        let go_sqlcmd = |hint: &str| tr("modern.hint.go_sqlcmd_only", &[("hint", &hint)]);
        let sqlcmd = |verbs: &[&str]| {
            verbs
                .iter()
                .fold(CommandLine::new("sqlcmd"), |line, verb| line.word(verb))
        };
        let mut examples = vec![
            connect
                .clone()
                .word("-Q")
                .value("SELECT @@version")
                .example(tr("modern.hint.run_query", &[])),
            connect.example(tr("modern.hint.interactive", &[])),
        ];
        if !previous_context.is_empty() {
            examples.push(
                sqlconfig(sqlcmd(&["config", "use-context"]).value(&previous_context))
                    .example(go_sqlcmd(&tr("modern.hint.change_context", &[]))),
            );
        }
        examples.extend([
            sqlconfig(sqlcmd(&["config", "view"]))
                .example(go_sqlcmd(&tr("modern.hint.view_config", &[]))),
            sqlconfig(sqlcmd(&["config", "connection-strings"]))
                .example(go_sqlcmd(&tr("modern.hint.connection_strings", &[]))),
            sqlconfig(sqlcmd(&["delete"])).example(tr("modern.hint.remove", &[])),
        ]);
        out.info_with_examples(&tr("modern.create.ready", &[("port", &port)]), &examples);
        // TODO: this line goes away when the modern `query` command exists:
        // go-sqlcmd's hints are `sqlcmd query ...`, which read the saved
        // login, and nobody needs to know the generated password. Until then
        // the connect hints above ask for it, and it must be said where it is.
        // The password itself is never printed.
        let (key, protected) = match self.password_encryption {
            PasswordEncryption::None => ("modern.hint.password_none", false),
            #[cfg(windows)]
            PasswordEncryption::Dpapi => ("modern.hint.password_dpapi", true),
        };
        let mut note = tr(
            key,
            &[("user", &username), ("file", &config.path().display())],
        );
        if protected {
            // Only go-sqlcmd can read what dpapi protects.
            let show = sqlconfig(sqlcmd(&["config", "connection-strings"]));
            note.push(' ');
            note.push_str(&show.introduced_by(go_sqlcmd(&tr(
                "modern.hint.password_show",
                &[("command", &show.text())],
            ))));
        }
        out.info(&note);
        Ok(())
    }

    /// `--using`, unless it is empty, which go-sqlcmd treats as not given.
    pub(super) fn using(&self) -> Option<&str> {
        self.using.as_deref().filter(|using| !using.is_empty())
    }

    /// `--user-database`, unless it is empty, which go-sqlcmd treats as not given.
    pub(super) fn user_database(&self) -> Option<&str> {
        self.user_database
            .as_deref()
            .filter(|database| !database.is_empty())
    }

    fn generate_password(&self) -> Result<String, SecretError> {
        generate_password(&PasswordPolicy {
            length: self.password_length,
            min_special: self.password_min_special,
            min_digits: self.password_min_number,
            min_upper: self.password_min_upper,
            special_characters: self.password_special_chars.clone(),
        })
    }

    fn platform(&self, profile: Profile) -> Option<Platform> {
        profile.platform(&self.os, self.architecture.as_deref())
    }

    fn pull_image(
        &self,
        image: &str,
        profile: Profile,
        runtime: &dyn ContainerRuntime,
    ) -> Result<(), CommandError> {
        runtime
            .pull(image, self.platform(profile).as_ref(), &mut |line| {
                tracing::trace!("{line}");
            })
            .map_err(|error| {
                CommandError::caused_by(
                    tr("modern.create.download_failed", &[("image", &image)]),
                    error,
                )
                .with_suggestions(vec![
                    tr("modern.create.hint_runtime_installed", &[]),
                    tr(
                        "modern.create.hint_runtime_running",
                        &[("podman", &"podman ps"), ("docker", &"docker ps")],
                    ),
                    tr("modern.create.hint_pull_by_hand", &[("image", &image)]),
                ])
            })
    }

    fn run_spec(&self, profile: Profile, image: &str, sa_password: &str, port: u16) -> RunSpec {
        RunSpec {
            image: image.to_string(),
            name: self.name.clone().filter(|name| !name.is_empty()),
            hostname: self.hostname.clone().filter(|name| !name.is_empty()),
            platform: self.platform(profile),
            env: profile.environment(sa_password, &self.collation),
            ports: vec![PortBinding {
                host_address: profile.host_address(),
                host_port: port,
                container_port: TDS_PORT,
            }],
            tty: true,
            command: Vec::new(),
        }
    }

    /// Makes the login the user connects with, a sysadmin that owns the
    /// default database, and then disables `sa`, whose password has been in
    /// the container's environment.
    fn create_login(
        &self,
        sql: &mut dyn SqlSession,
        username: &str,
        password: &str,
        out: &mut Output,
    ) -> Result<(), CommandError> {
        let default_database = self.user_database().unwrap_or("master");
        if let Some(database) = self.user_database() {
            out.info(&tr(
                "modern.create.creating_database",
                &[("database", &database)],
            ));
            query(
                sql,
                &format!("CREATE DATABASE [{}]", bracket_escape(database)),
                out,
            )?;
        }
        let user_identifier = bracket_escape(username);
        query(
            sql,
            &format!(
                "CREATE LOGIN [{user_identifier}]\n\
                 WITH PASSWORD=N'{}',\n\
                 DEFAULT_DATABASE=[{}],\n\
                 CHECK_EXPIRATION=OFF,\n\
                 CHECK_POLICY=OFF",
                quote_escape(password),
                bracket_escape(default_database),
            ),
            out,
        )?;
        query(
            sql,
            &format!(
                "EXEC master..sp_addsrvrolemember\n\
                 @loginame = N'{}',\n\
                 @rolename = N'sysadmin'",
                quote_escape(username)
            ),
            out,
        )?;
        query(
            sql,
            &format!(
                "ALTER LOGIN [sa] WITH PASSWORD = N'{}';",
                quote_escape(&self.generate_password()?)
            ),
            out,
        )?;
        query(sql, "ALTER LOGIN [sa] DISABLE", out)?;
        out.info(&tr("modern.create.sa_disabled_done", &[]));
        if self.user_database().is_some() {
            query(
                sql,
                &format!(
                    "ALTER AUTHORIZATION ON DATABASE::[{}] TO [{user_identifier}]",
                    bracket_escape(default_database),
                ),
                out,
            )?;
        }
        Ok(())
    }
}

fn eula_not_accepted() -> CommandError {
    let keyword = if cfg!(windows) { "SET" } else { "export" };
    CommandError::new(tr("modern.eula.not_accepted", &[])).with_suggestions(vec![
        tr("modern.eula.hint_flag", &[("flag", &"--accept-eula")]),
        tr(
            "modern.eula.hint_environment",
            &[("keyword", &keyword), ("variable", &"SQLCMD_ACCEPT_EULA")],
        ),
    ])
}

/// What the error says, with nothing added in front of it.
fn query(sql: &mut dyn SqlSession, text: &str, out: &mut Output) -> Result<(), CommandError> {
    Ok(sql.query(text, out)?)
}

/// A database name that works in every tool and connection string: ASCII,
/// without quotes.
fn is_valid_database_name(name: &str) -> bool {
    name.is_ascii() && !name.contains(['\'', '"', '`'])
}

/// `name` for use inside `[...]`.
fn bracket_escape(name: &str) -> String {
    name.replace(']', "]]")
}

/// `text` for use inside `N'...'`.
fn quote_escape(text: &str) -> String {
    text.replace('\'', "''")
}

/// The backup a `--using` value names.
struct Backup {
    /// Where the container downloads it from.
    url: String,
    /// The name it is saved under in the container.
    file: String,
    /// The name of the database restored from it.
    database: String,
}

/// Stops early for a `--using` value that cannot work, before anything is
/// downloaded or started.
fn validate_using_url(using: &str, env: &Environment<'_>) -> Result<Backup, CommandError> {
    let (url_text, alias) = split_using(using);
    let invalid = |hint: String| {
        CommandError::new(tr(
            "modern.create.using_invalid",
            &[("value", &format!("{using:?}"))],
        ))
        .with_suggestions(vec![hint])
    };
    let url = Url::parse(url_text).map_err(|error| CommandError::new(error.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid(tr("modern.create.using_hint_scheme", &[])));
    }
    if matches!(url.path(), "" | "/") {
        return Err(invalid(tr("modern.create.using_hint_path", &[])));
    }
    let encoded_file = url.path().rsplit('/').next().unwrap_or_default();
    if !encoded_file.ends_with(".bak") {
        return Err(
            CommandError::new(tr("modern.create.using_type_invalid", &[]))
                .with_suggestions(vec![tr("modern.create.using_hint_type", &[])]),
        );
    }
    let file = percent_decode_str(encoded_file)
        .decode_utf8()
        .ok()
        .map(Cow::into_owned)
        .filter(|file| !file.contains(['/', '\\']) && !file.chars().any(char::is_control))
        .ok_or_else(|| invalid(tr("modern.create.using_hint_file_name", &[])))?;
    if !env.web.exists(url_text) {
        return Err(
            CommandError::new(tr("modern.create.download_file_failed", &[]))
                .with_suggestions(vec![tr("modern.create.using_hint_missing", &[])]),
        );
    }
    let database = alias.map_or_else(
        || file.strip_suffix(".bak").unwrap_or(&file).to_string(),
        str::to_string,
    );
    Ok(Backup {
        url: url_text.to_string(),
        file,
        database,
    })
}

/// A `--using` value as the URL of the backup and the database name that may
/// follow it after a comma. The URL ends at the first `.bak` that is followed
/// by the comma or by nothing, so the name can end in `.bak` itself.
fn split_using(using: &str) -> (&str, Option<&str>) {
    let end = using
        .match_indices(".bak")
        .map(|(index, text)| index + text.len())
        .find(|end| matches!(using[*end..].chars().next(), None | Some(',')));
    match end {
        Some(end) => (
            &using[..end],
            using[end..]
                .strip_prefix(',')
                .filter(|name| !name.is_empty()),
        ),
        None => (using, None),
    }
}

/// The command that connects this native sqlcmd to the server, which asks for
/// the password. The container's certificate is its own, so it is trusted
/// (`-C`).
pub(super) fn connect_command(address: &str, port: u16, username: &str) -> CommandLine {
    CommandLine::new("sqlcmd")
        .word("-S")
        .value(&format!("{address},{port}"))
        .word("-U")
        .value(username)
        .word("-C")
}

/// `command` with `--sqlconfig` naming `path`, unless that is where sqlcmd
/// looks anyway.
pub(super) fn with_sqlconfig(command: CommandLine, path: &Path) -> CommandLine {
    if path == ConfigFile::default_path() {
        return command;
    }
    command
        .word("--sqlconfig")
        .value(&path.display().to_string())
}

/// Takes down the container of a context that could not be saved, and says
/// where it is when that fails.
fn discard_container(
    runtime: &dyn ContainerRuntime,
    container: &ContainerId,
    error: CommandError,
) -> CommandError {
    let _ = runtime.stop(container);
    match runtime.remove(container) {
        Ok(()) => error,
        Err(_) => error.with_suggestions(vec![match runtime.manual_command(&[
            "rm",
            "--force",
            container.as_str(),
        ]) {
            Ok(words) => tr(
                "modern.create.hint_remove_container",
                &[
                    ("id", &container.as_str()),
                    ("command", &CommandLine::from_words(&words).text()),
                ],
            ),
            Err(address) => tr(
                "modern.create.hint_remove_container_runtime",
                &[("id", &container.as_str()), ("address", &address)],
            ),
        }]),
    }
}

fn restore_database(
    runtime: &dyn ContainerRuntime,
    sql: &mut dyn SqlSession,
    container: &ContainerId,
    backup: &Backup,
    username: &str,
    out: &mut Output,
) -> Result<(), CommandError> {
    let Backup {
        url,
        file,
        database,
    } = backup;

    out.info(&tr("modern.create.downloading_file", &[("file", file)]));
    // The backup's folder may exist, which is no reason to stop.
    runtime.exec(container, &["mkdir", "-p", BACKUP_FOLDER, RESTORE_FOLDER])?;
    let destination = format!("{BACKUP_FOLDER}/{file}");
    // The URL can carry a signature, so it reaches the container in its
    // environment and not on a command line.
    let download = runtime.exec_with_env_within(
        container,
        &[
            EnvVar::new("BACKUP_URL", url),
            EnvVar::new("BACKUP_FILE", &destination),
        ],
        &["sh", "-c", r#"wget -O "$BACKUP_FILE" "$BACKUP_URL""#],
        DOWNLOAD_TIMEOUT,
    )?;
    if download.exit_code != Some(0) {
        let base_url = url.split('?').next().unwrap_or(url);
        let reason = download
            .stderr
            .replace(url.as_str(), "<backup URL>")
            .replace(base_url, "<backup URL>");
        return Err(CommandError::caused_by(
            tr(
                "modern.create.download_into_container_failed",
                &[("file", file)],
            ),
            reason.trim(),
        ));
    }

    out.info(&tr("modern.create.restoring", &[("database", database)]));
    sql.query_within(&restore_script(database, file), out, RESTORE_TIMEOUT)?;
    query(
        sql,
        &format!(
            "ALTER LOGIN [{}] WITH DEFAULT_DATABASE = [{}]",
            bracket_escape(username),
            bracket_escape(database)
        ),
        out,
    )
}

/// The start of the names the restored files get: the database's name with
/// everything that is not a letter, digit, `_` or `-` replaced, so that a name
/// with a path separator in it cannot move the files.
fn file_prefix(database: &str) -> String {
    let prefix: String = database
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if prefix.is_empty() {
        "db".to_string()
    } else {
        prefix
    }
}

/// T-SQL that restores `file` in the backup folder as `database`, moving each
/// of the backup's files to the folder where the container's SQL Server keeps
/// its own, under names made from the database's, whatever the paths in the
/// backup were.
fn restore_script(database: &str, file: &str) -> String {
    let path = quote_escape(&format!("{BACKUP_FOLDER}/{file}"));
    let prefix = file_prefix(database);
    let database = quote_escape(database);
    format!(
        r"SET NOCOUNT ON;

DECLARE @backup NVARCHAR(MAX) = N'{path}'
DECLARE @database NVARCHAR(MAX) = N'{database}'
DECLARE @prefix NVARCHAR(MAX) = N'{prefix}'
DECLARE @quotedBackup NVARCHAR(MAX) = REPLACE(@backup, N'''', N'''''')
DECLARE @sql NVARCHAR(MAX)

-- This table definition works since SQL Server 2017, therefore
-- works for all SQL Server containers (which started in 2017)
DECLARE @fileListTable TABLE (
    [LogicalName]           NVARCHAR(128),
    [PhysicalName]          NVARCHAR(260),
    [Type]                  CHAR(1),
    [FileGroupName]         NVARCHAR(128),
    [Size]                  NUMERIC(20,0),
    [MaxSize]               NUMERIC(20,0),
    [FileID]                BIGINT,
    [CreateLSN]             NUMERIC(25,0),
    [DropLSN]               NUMERIC(25,0),
    [UniqueID]              UNIQUEIDENTIFIER,
    [ReadOnlyLSN]           NUMERIC(25,0),
    [ReadWriteLSN]          NUMERIC(25,0),
    [BackupSizeInBytes]     BIGINT,
    [SourceBlockSize]       INT,
    [FileGroupID]           INT,
    [LogGroupGUID]          UNIQUEIDENTIFIER,
    [DifferentialBaseLSN]   NUMERIC(25,0),
    [DifferentialBaseGUID]  UNIQUEIDENTIFIER,
    [IsReadOnly]            BIT,
    [IsPresent]             BIT,
    [TDEThumbprint]         VARBINARY(32),
    [SnapshotURL]           NVARCHAR(360)
)

SET @sql = N'RESTORE FILELISTONLY FROM DISK = N''' + @quotedBackup + N''''
INSERT INTO @fileListTable
EXEC(@sql)

SET @sql = N'RESTORE DATABASE [' + REPLACE(@database, N']', N']]') + N'] FROM DISK = N''' + @quotedBackup + N''' WITH '
-- One aggregate, not a running concatenation over the rows, which SQL Server
-- does not promise to build from every row.
SELECT @sql = @sql + STRING_AGG(CAST(
    N' MOVE N''' + REPLACE(LogicalName, N'''', N'''''') + N''' TO N'''
    + REPLACE(N'{RESTORE_FOLDER}/' + @prefix + N'_' + CAST(FileID AS NVARCHAR(20))
        + CASE WHEN [Type] = 'L' THEN N'.ldf' WHEN FileID = 1 THEN N'.mdf' ELSE N'.ndf' END, N'''', N'''''')
    + N'''' AS NVARCHAR(MAX)), N',') WITHIN GROUP (ORDER BY FileID)
FROM @fileListTable
WHERE IsPresent = 1
EXEC(@sql)"
    )
}

#[cfg(test)]
mod tests {
    use super::super::error::Hints;
    use super::super::shell::Dialect;
    use super::super::testing::{
        CONTAINER_ID, Harness, RUNTIME_ADDRESS, create_options, not_up_yet,
    };
    use super::*;
    use crate::container::{
        ContainerState, Destination, ExecOutput, Found, Identity, RuntimeRequest, SelectError,
    };
    use std::time::Duration;

    fn run(harness: &mut Harness, arguments: &[&str]) -> Result<(), CommandError> {
        let options = create_options(arguments);
        harness.run(|env, config, out| options.run(env, config, out))
    }

    fn accepted() -> Harness {
        let mut harness = Harness::new();
        harness.eula_accepted = true;
        harness
    }

    /// The password the batch `CREATE LOGIN` made the login with.
    fn login_password(queries: &[String]) -> String {
        let create = queries
            .iter()
            .find(|query| query.starts_with("CREATE LOGIN"))
            .expect("a CREATE LOGIN batch");
        let start = create.find("PASSWORD=N'").unwrap() + "PASSWORD=N'".len();
        create[start..].split("',").next().unwrap().to_string()
    }

    #[test]
    fn create_makes_a_container_a_context_and_a_login() {
        let mut harness = accepted();
        run(&mut harness, &[]).unwrap();

        assert_eq!(
            harness.runtime.events(),
            [
                "pull mcr.microsoft.com/mssql/server:latest linux/amd64",
                "create",
                &format!("start {CONTAINER_ID}"),
                &format!("wait {CONTAINER_ID} The default language"),
            ]
        );
        let spec = harness.runtime.created.borrow()[0].clone();
        assert_eq!(spec.image, "mcr.microsoft.com/mssql/server:latest");
        assert_eq!(spec.ports[0].host_port, 1433);
        assert_eq!(spec.ports[0].container_port, 1433);
        assert!(spec.tty);
        let environment: Vec<&str> = spec.env.iter().map(|var| var.name.as_str()).collect();
        assert_eq!(
            environment,
            ["ACCEPT_EULA", "MSSQL_SA_PASSWORD", "MSSQL_COLLATION"]
        );

        // The connection is the container's sa login, over the saved port.
        let login = harness.sql.logins.borrow()[0].clone();
        assert_eq!(
            (
                login.address.as_str(),
                login.port,
                login.username.as_str(),
                login.database.as_str()
            ),
            ("127.0.0.1", 1433, "sa", "master")
        );
        let sa_password = spec.env[1].value.clone();
        assert_eq!(login.password, sa_password);

        let queries = harness.queries();
        assert!(
            queries[0].starts_with("CREATE LOGIN [alice]\nWITH PASSWORD=N'"),
            "{queries:?}"
        );
        assert!(queries[0].contains("DEFAULT_DATABASE=[master]"));
        assert!(queries[1].contains("@loginame = N'alice'"));
        assert!(queries[1].contains("@rolename = N'sysadmin'"));
        assert!(queries[2].starts_with("ALTER LOGIN [sa] WITH PASSWORD = N'"));
        assert!(
            !queries[2].contains(&sa_password),
            "sa's password was not rotated"
        );
        assert_eq!(queries[3], "ALTER LOGIN [sa] DISABLE");
        assert_eq!(queries.len(), 4);

        // The context holds the login the user was given.
        let saved = ConfigFile::open(harness.config.path()).unwrap();
        let current = saved.config().current().unwrap();
        assert_eq!(current.name, "mssql");
        assert_eq!(current.endpoint.container().unwrap().id, CONTAINER_ID);
        let stored = current
            .user
            .unwrap()
            .basic_auth
            .as_ref()
            .unwrap()
            .password
            .clone();
        let password = super::super::secret::PasswordEncryption::None
            .decode(&stored)
            .unwrap();
        assert_eq!(password, login_password(&queries));
        assert_ne!(password, sa_password);
    }

    #[test]
    fn create_gives_the_log_and_the_login_one_deadline_of_five_minutes() {
        let mut harness = accepted();
        // The log takes two minutes, and the first logins are refused.
        harness.runtime.log_wait_takes.set(Duration::from_secs(120));
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(3);
        run(&mut harness, &[]).unwrap();

        assert_eq!(
            *harness.runtime.log_timeouts.borrow(),
            [Some(Duration::from_secs(300))]
        );
        // Every attempt got what was left of the five minutes, up to half a
        // minute, and the pauses between them are two seconds.
        assert_eq!(harness.sql.logins.borrow().len(), 4);
        assert_eq!(harness.clock.pauses(), [Duration::from_secs(2); 3]);
        assert_eq!(*harness.sql.within.borrow(), [Duration::from_secs(30); 4]);
        assert_eq!(
            harness.printed().matches("Waiting for SQL Server").count(),
            1,
            "{}",
            harness.printed()
        );
    }

    #[test]
    fn a_server_that_never_accepts_the_login_ends_create_with_a_timeout_and_the_context_stays() {
        let mut harness = accepted();
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        let error = run(&mut harness, &[]).unwrap_err();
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
            hints[0],
            format!("Check what the container is doing with docker logs {CONTAINER_ID}")
        );
        assert!(
            hints[1].starts_with("Remove the context and the container with sqlcmd delete --force"),
            "{hints:?}"
        );
        // The container is not taken down; the context that was saved first
        // is how `delete` finds it.
        assert!(
            !harness
                .runtime
                .events()
                .iter()
                .any(|event| event.starts_with("rm") || event.starts_with("stop"))
        );
        let saved = ConfigFile::open(harness.config.path()).unwrap();
        assert_eq!(saved.config().contexts.len(), 1);
    }

    #[test]
    fn a_log_that_never_shows_the_line_ends_create_with_a_timeout() {
        let mut harness = accepted();
        *harness.runtime.fail_log_with_timeout.borrow_mut() = true;
        let error = run(&mut harness, &[]).unwrap_err();
        assert_eq!(
            error.message(),
            "SQL Server did not accept connections within 300 seconds"
        );
        assert!(harness.sql.logins.borrow().is_empty());
    }

    #[test]
    fn a_container_that_exits_while_create_waits_ends_the_wait_at_once() {
        let mut harness = accepted();
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        *harness.runtime.state.borrow_mut() = Some(ContainerState { running: false });
        let error = run(&mut harness, &[]).unwrap_err();
        assert_eq!(
            error.message(),
            "The container stopped before SQL Server accepted connections"
        );
        assert!(harness.clock.pauses().is_empty());
    }

    #[test]
    fn create_tells_the_user_what_it_is_doing_and_what_to_do_next() {
        let mut harness = accepted();
        run(&mut harness, &[]).unwrap();
        let printed = harness.printed();
        let config_file = harness.config.path().display().to_string();
        for expected in [
            "Downloading mcr.microsoft.com/mssql/server:latest\n",
            "Starting mcr.microsoft.com/mssql/server:latest\n",
            &format!(
                "Created context \"mssql\" in \"{config_file}\", configuring user account...\n"
            ),
            "Creating user \"alice\"\n",
            "Disabled \"sa\" account (and rotated \"sa\" password)\n",
            "(server message)\n",
            "Now ready for client connections on port 1433\n",
            "Run a query:",
            "sqlcmd delete",
        ] {
            assert!(
                printed.contains(expected),
                "{expected:?} is not in:\n{printed}"
            );
        }
        assert!(!printed.contains("sqlcmd config use-context"), "{printed}");
    }

    #[test]
    fn create_offers_the_previous_context_back() {
        let mut harness = accepted();
        run(&mut harness, &[]).unwrap();
        run(&mut harness, &[]).unwrap();
        assert_eq!(harness.config.config().current_context, "mssql2");
        assert!(harness.printed().contains(&format!(
            "sqlcmd config use-context mssql --sqlconfig {}\n",
            harness.config.path().display()
        )));
    }

    #[test]
    fn the_runtime_is_asked_for_as_the_user_gave_it_and_auto_by_default() {
        let mut harness = accepted();
        run(&mut harness, &[]).unwrap();
        run(&mut harness, &["--runtime", "Podman"]).unwrap();
        run(&mut harness, &["--runtime", "npipe:////./pipe/x"]).unwrap();
        run(&mut harness, &["--runtime", "AUTO"]).unwrap();
        assert_eq!(
            *harness.runtimes.selected.borrow(),
            [
                RuntimeRequest::Auto,
                RuntimeRequest::Name("podman".into()),
                RuntimeRequest::Address("npipe:////./pipe/x".into()),
                RuntimeRequest::Auto,
            ]
        );
    }

    #[test]
    fn create_says_which_runtime_it_uses_and_which_others_there_were() {
        let mut harness = accepted();
        harness.runtimes.others.borrow_mut().push(Found {
            identity: Identity {
                name: "podman".into(),
                display: "Podman 5.8.11".into(),
            },
            destination: Destination {
                provider: "engine".into(),
                address: "npipe:////./pipe/podman-machine-default".into(),
            },
        });
        run(&mut harness, &[]).unwrap();
        let printed = harness.printed();
        let using = "Using Docker Desktop at npipe:////./pipe/fake_engine\n";
        assert!(printed.contains(using), "{printed}");
        assert!(
            printed.contains(
                "Also found: Podman 5.8.11 (npipe:////./pipe/podman-machine-default). Use --runtime podman to choose another one\n"
            ),
            "{printed}"
        );
        // Said before the download, which is the long part.
        assert!(printed.find(using).unwrap() < printed.find("Downloading").unwrap());
    }

    #[test]
    fn the_context_keeps_the_runtime_the_container_was_made_in() {
        let mut harness = accepted();
        run(&mut harness, &[]).unwrap();
        let saved = ConfigFile::open(harness.config.path()).unwrap();
        let container = saved
            .config()
            .current()
            .unwrap()
            .endpoint
            .container()
            .unwrap()
            .clone();
        assert_eq!(
            container.runtime,
            Some(RuntimeDetails {
                provider: "engine".into(),
                address: RUNTIME_ADDRESS.into(),
                name: "docker".into(),
            })
        );
    }

    #[test]
    fn sql_server_is_reached_where_the_runtime_says_it_is() {
        let mut harness = accepted();
        // A runtime that gives each container an address of its own.
        *harness.runtime.sql_endpoint.borrow_mut() = Some(SqlEndpoint {
            address: "192.168.64.2".into(),
            port: 1433,
        });
        run(&mut harness, &["--port", "1500"]).unwrap();

        let login = harness.sql.logins.borrow()[0].clone();
        assert_eq!((login.address.as_str(), login.port), ("192.168.64.2", 1433));
        let saved = ConfigFile::open(harness.config.path()).unwrap();
        let endpoint = &saved.config().current().unwrap().endpoint.endpoint;
        assert_eq!(
            (endpoint.address.as_str(), endpoint.port),
            ("192.168.64.2", 1433)
        );
        // The published port is still the one that was asked for.
        assert_eq!(harness.runtime.created.borrow()[0].ports[0].host_port, 1500);
    }

    #[test]
    fn a_runtime_that_cannot_be_chosen_stops_create_before_anything_is_made() {
        let mut harness = accepted();
        *harness.runtimes.select_error.borrow_mut() = Some(SelectError::NotFound {
            wanted: None,
            found: Vec::new(),
        });
        let error = run(&mut harness, &[]).unwrap_err();
        assert_eq!(error.message(), "No container runtime was found");
        assert!(harness.runtime.events().is_empty());
        assert!(harness.sql.logins.borrow().is_empty());
        assert!(
            !ConfigFile::open(harness.config.path())
                .unwrap()
                .config()
                .has_endpoints()
        );
    }

    #[test]
    fn create_refuses_without_the_eula_and_touches_nothing() {
        let mut harness = Harness::new();
        let error = run(&mut harness, &[]).unwrap_err();
        assert_eq!(error.message(), "EULA not accepted");
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions: {error:?}");
        };
        assert!(hints[0].contains("--accept-eula"), "{hints:?}");
        assert!(hints[1].contains("SQLCMD_ACCEPT_EULA=YES"), "{hints:?}");
        assert!(harness.runtime.events().is_empty());
    }

    #[test]
    fn the_eula_can_be_accepted_by_flag_or_by_environment() {
        let mut by_flag = Harness::new();
        run(&mut by_flag, &["--accept-eula"]).unwrap();
        run(&mut accepted(), &[]).unwrap();
    }

    #[test]
    fn cached_skips_the_download() {
        let mut harness = accepted();
        run(&mut harness, &["--cached"]).unwrap();
        assert!(
            !harness
                .runtime
                .events()
                .iter()
                .any(|event| event.starts_with("pull"))
        );
        assert!(!harness.printed().contains("Downloading"));
    }

    #[test]
    fn a_failed_download_comes_with_hints_about_the_container_runtime() {
        let mut harness = accepted();
        *harness.runtime.fail.borrow_mut() = Some("pull");
        let error = run(&mut harness, &[]).unwrap_err();
        assert!(
            error
                .message()
                .starts_with("Unable to download image mcr.microsoft.com/mssql/server:latest: "),
            "{error}"
        );
        assert!(error.message().contains("pull refused"), "{error}");
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions");
        };
        assert_eq!(hints.len(), 3);
        assert!(hints[2].contains("docker pull mcr.microsoft.com/mssql/server:latest"));
        assert!(harness.config.config().contexts.is_empty());
    }

    #[test]
    fn a_container_that_will_not_start_is_not_recorded() {
        let mut harness = accepted();
        *harness.runtime.fail.borrow_mut() = Some("start");
        let error = run(&mut harness, &[]).unwrap_err();
        assert!(error.message().contains("start refused"), "{error}");
        assert!(
            harness
                .runtime
                .events()
                .contains(&format!("rm {CONTAINER_ID}"))
        );
        assert!(harness.config.config().contexts.is_empty());
        assert!(harness.sql.logins.borrow().is_empty());
    }

    #[test]
    fn the_context_is_saved_before_sql_server_is_used() {
        let mut harness = accepted();
        *harness.sql.fail_on.borrow_mut() = Some("CREATE LOGIN");
        let error = run(&mut harness, &[]).unwrap_err();
        assert!(error.message().contains("the server said no"), "{error}");
        let saved = ConfigFile::open(harness.config.path()).unwrap();
        assert_eq!(saved.config().current_context, "mssql");
        assert_eq!(
            saved.config().current_container_id().unwrap().as_str(),
            CONTAINER_ID
        );
    }

    #[test]
    fn the_port_is_the_next_one_nothing_uses() {
        let mut harness = accepted();
        harness.busy_ports = vec![1433, 1434];
        run(&mut harness, &[]).unwrap();
        assert_eq!(harness.runtime.created.borrow()[0].ports[0].host_port, 1435);
        assert_eq!(harness.sql.logins.borrow()[0].port, 1435);
        assert!(harness.printed().contains("port 1435"));
    }

    #[test]
    fn a_port_and_a_name_are_taken_as_given() {
        let mut harness = accepted();
        harness.busy_ports = vec![1433];
        run(
            &mut harness,
            &[
                "--port",
                "1500",
                "--name",
                "sql1",
                "--hostname",
                "h",
                "-c",
                "mine",
            ],
        )
        .unwrap();
        let spec = harness.runtime.created.borrow()[0].clone();
        assert_eq!(spec.ports[0].host_port, 1500);
        assert_eq!(spec.name.as_deref(), Some("sql1"));
        assert_eq!(spec.hostname.as_deref(), Some("h"));
        assert_eq!(harness.config.config().current_context, "mine");
    }

    #[test]
    fn architecture_os_collation_and_image_follow_the_options() {
        let mut harness = accepted();
        run(
            &mut harness,
            &[
                "--registry",
                "r.example",
                "--repo",
                "x/y",
                "--tag",
                "t",
                "--architecture",
                "arm64",
                "--collation",
                "Latin1_General_BIN",
            ],
        )
        .unwrap();
        let spec = harness.runtime.created.borrow()[0].clone();
        assert_eq!(spec.image, "r.example/x/y:t");
        assert_eq!(spec.platform.unwrap().to_string(), "linux/arm64");
        assert_eq!(spec.env[2].value, "Latin1_General_BIN");
        assert_eq!(
            harness.runtime.events()[0],
            "pull r.example/x/y:t linux/arm64"
        );
    }

    const AZURE_SQL: [&str; 2] = ["--repo", "mssql/azure-sql-db-server"];

    #[test]
    fn azure_sql_is_made_with_sa_and_the_hosts_architecture_on_this_computers_port() {
        let mut harness = accepted();
        run(&mut harness, &AZURE_SQL).unwrap();

        // No wait for the log, no login made, and sa is not touched.
        assert_eq!(
            harness.runtime.events(),
            [
                "pull mcr.microsoft.com/mssql/azure-sql-db-server:latest native".to_string(),
                "create".to_string(),
                format!("start {CONTAINER_ID}"),
            ]
        );
        assert!(harness.queries().is_empty());
        let spec = harness.runtime.created.borrow()[0].clone();
        assert_eq!(spec.platform, None);
        assert_eq!(
            spec.ports[0].host_address,
            std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST)
        );
        let environment: Vec<&str> = spec.env.iter().map(|var| var.name.as_str()).collect();
        assert_eq!(environment, ["ACCEPT_EULA", "MSSQL_SA_PASSWORD"]);

        // The only login is sa, with the password the container was started with.
        let sa_password = spec.env[1].value.clone();
        let logins = harness.sql.logins.borrow().clone();
        assert_eq!(logins.len(), 1);
        assert_eq!(
            (logins[0].username.as_str(), logins[0].password.as_str()),
            ("sa", sa_password.as_str())
        );

        // The context is sa's, so start, stop and delete can use it.
        let saved = ConfigFile::open(harness.config.path()).unwrap();
        let current = saved.config().current().unwrap();
        let auth = current.user.unwrap().basic_auth.as_ref().unwrap().clone();
        assert_eq!(auth.username, "sa");
        assert_eq!(
            super::super::secret::PasswordEncryption::None
                .decode(&auth.password)
                .unwrap(),
            sa_password
        );
        assert_eq!(
            current.endpoint.container().unwrap().image,
            "mcr.microsoft.com/mssql/azure-sql-db-server:latest"
        );
    }

    #[test]
    fn azure_sql_tells_the_user_to_connect_as_sa() {
        let mut harness = accepted();
        run(&mut harness, &AZURE_SQL).unwrap();
        let printed = harness.printed();
        assert!(printed.contains("Now ready for client connections on port 1433\n"));
        assert!(printed.contains("-U sa"), "{printed}");
        assert!(!printed.contains("Creating user"), "{printed}");
        assert!(!printed.contains("Disabled"), "{printed}");
    }

    #[test]
    fn azure_sql_is_ready_when_a_login_works_and_its_log_is_not_read() {
        let mut harness = accepted();
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(3);
        run(&mut harness, &AZURE_SQL).unwrap();
        assert_eq!(harness.sql.logins.borrow().len(), 4);
        assert_eq!(harness.clock.pauses(), [Duration::from_secs(2); 3]);
        assert!(harness.runtime.log_timeouts.borrow().is_empty());
        let printed = harness.printed();
        assert_eq!(
            printed
                .matches("Waiting for SQL Server to accept connections")
                .count(),
            1,
            "{printed}"
        );
    }

    #[test]
    fn azure_sql_that_never_accepts_a_login_is_given_up_on_at_the_shared_deadline() {
        let mut harness = accepted();
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(1000);
        let error = run(&mut harness, &AZURE_SQL).unwrap_err();
        assert!(
            error
                .message()
                .starts_with("SQL Server did not accept connections within 300 seconds: "),
            "{error}"
        );
        assert!(error.message().contains("closed"), "{error}");
        assert_eq!(harness.sql.logins.borrow().len(), 150);
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions");
        };
        assert!(hints[0].contains(&format!("docker logs {CONTAINER_ID}")));
    }

    #[test]
    fn azure_sql_that_stopped_is_not_waited_for() {
        let mut harness = accepted();
        *harness.sql.connect_errors.borrow_mut() = not_up_yet(5);
        *harness.runtime.state.borrow_mut() = Some(ContainerState { running: false });
        let error = run(&mut harness, &AZURE_SQL).unwrap_err();
        assert_eq!(
            error.message(),
            "The container stopped before SQL Server accepted connections"
        );
        assert!(harness.sql.logins.borrow().is_empty());
        assert!(matches!(error.hints(), Hints::Suggestions(_)));
    }

    #[test]
    fn azure_sql_refuses_what_it_cannot_do_before_anything_is_made() {
        let mut harness = accepted();
        let error = run(
            &mut harness,
            &["--repo", AZURE_SQL[1], "--using", "https://x/y.bak"],
        )
        .unwrap_err();
        assert!(
            error.message().starts_with("--using cannot be used"),
            "{error}"
        );
        assert!(harness.runtime.events().is_empty());
        assert!(harness.sql.logins.borrow().is_empty());
        assert!(harness.config.config().contexts.is_empty());
    }

    #[test]
    fn a_name_of_the_azure_sql_image_in_another_registry_is_azure_sql_too() {
        let mut harness = accepted();
        run(
            &mut harness,
            &[
                "--registry",
                "r.example",
                "--repo",
                AZURE_SQL[1],
                "--tag",
                "t",
            ],
        )
        .unwrap();
        assert_eq!(
            harness.runtime.events()[0],
            "pull r.example/mssql/azure-sql-db-server:t native"
        );
    }

    #[test]
    fn a_user_database_is_created_and_owned_by_the_user() {
        let mut harness = accepted();
        run(&mut harness, &["--user-database", "db1"]).unwrap();
        let queries = harness.queries();
        assert_eq!(queries[0], "CREATE DATABASE [db1]");
        assert!(queries[1].contains("DEFAULT_DATABASE=[db1]"), "{queries:?}");
        assert_eq!(
            queries.last().unwrap(),
            "ALTER AUTHORIZATION ON DATABASE::[db1] TO [alice]"
        );
        assert!(
            harness
                .printed()
                .contains("Creating default database [db1]\n")
        );
    }

    #[test]
    fn a_database_name_with_quotes_or_non_ascii_is_refused_before_anything_starts() {
        for name in ["it's", "say\"hi", "back`tick", "dätabase"] {
            let mut harness = accepted();
            let error = run(&mut harness, &["-u", name]).unwrap_err();
            assert!(
                error
                    .message()
                    .contains("contains non-ASCII chars and/or quotes"),
                "{name}: {error}"
            );
            assert!(harness.runtime.events().is_empty(), "{name}");
        }
    }

    #[test]
    fn names_are_escaped_in_the_statements_that_use_them() {
        let mut harness = accepted();
        harness.os_user = "o'brien]x".to_string();
        run(&mut harness, &["-u", "a]b"]).unwrap();
        let queries = harness.queries();
        assert_eq!(queries[0], "CREATE DATABASE [a]]b]");
        assert!(
            queries[1].starts_with("CREATE LOGIN [o'brien]]x]\n"),
            "{queries:?}"
        );
        assert!(
            queries[2].contains("@loginame = N'o''brien]x'"),
            "{queries:?}"
        );
        assert!(queries.last().unwrap().ends_with("TO [o'brien]]x]"));
    }

    #[test]
    fn a_password_with_a_quote_is_escaped_in_the_statement() {
        let mut harness = accepted();
        run(
            &mut harness,
            &[
                "--password-special-chars",
                "'",
                "--password-min-special",
                "5",
            ],
        )
        .unwrap();
        let queries = harness.queries();
        let create = &queries[0];
        let literal_start = create.find("PASSWORD=N'").unwrap() + "PASSWORD=N'".len();
        let literal = create[literal_start..].split("',\n").next().unwrap();
        assert!(literal.contains("''"), "{literal}");
        assert!(!literal.replace("''", "").contains('\''), "{literal}");
    }

    #[test]
    fn using_downloads_the_backup_into_the_container_and_restores_it() {
        let mut harness = accepted();
        run(
            &mut harness,
            &["--using", "https://example.com/dbs/Sales.bak,sales2"],
        )
        .unwrap();

        let events = harness.runtime.events();
        let [.., mkdir, wget] = &events[..] else {
            panic!("{events:?}");
        };
        assert_eq!(
            mkdir,
            &format!(
                "exec {CONTAINER_ID} mkdir -p /var/opt/mssql/backup /var/opt/mssql/data/restored"
            )
        );
        // The URL is in the environment, not in the command.
        assert_eq!(
            wget,
            &format!("exec {CONTAINER_ID} sh -c wget -O \"$BACKUP_FILE\" \"$BACKUP_URL\"")
        );
        // The download and the restore are not held to the short limits.
        assert_eq!(
            harness.runtime.exec_timeouts.borrow().last(),
            Some(&DOWNLOAD_TIMEOUT)
        );
        assert_eq!(*harness.sql.limits.borrow(), [RESTORE_TIMEOUT]);
        assert_eq!(
            harness.runtime.exec_envs.borrow().last().unwrap(),
            &[
                (
                    "BACKUP_URL".to_string(),
                    "https://example.com/dbs/Sales.bak".to_string()
                ),
                (
                    "BACKUP_FILE".to_string(),
                    "/var/opt/mssql/backup/Sales.bak".to_string()
                ),
            ]
        );
        let queries = harness.queries();
        let restore = &queries[queries.len() - 2];
        assert!(
            restore.contains("DECLARE @backup NVARCHAR(MAX) = N'/var/opt/mssql/backup/Sales.bak'"),
            "{restore}"
        );
        assert!(
            restore.contains("DECLARE @database NVARCHAR(MAX) = N'sales2'"),
            "{restore}"
        );
        assert_eq!(
            queries.last().unwrap(),
            "ALTER LOGIN [alice] WITH DEFAULT_DATABASE = [sales2]"
        );
        let printed = harness.printed();
        assert!(printed.contains("Downloading Sales.bak\n"), "{printed}");
        assert!(printed.contains("Restoring database sales2\n"), "{printed}");
    }

    #[test]
    fn a_restored_database_is_named_after_the_file_without_a_name() {
        let mut harness = accepted();
        run(
            &mut harness,
            &["--using", "https://example.com/AdventureWorksLT.bak"],
        )
        .unwrap();
        assert!(
            harness
                .queries()
                .last()
                .unwrap()
                .ends_with("DEFAULT_DATABASE = [AdventureWorksLT]")
        );
    }

    #[test]
    fn a_download_that_fails_inside_the_container_is_reported_as_such() {
        let mut harness = accepted();
        harness.runtime.exec_results.borrow_mut().extend([
            ExecOutput {
                exit_code: Some(0),
                ..ExecOutput::default()
            },
            ExecOutput {
                exit_code: Some(4),
                stderr: "wget: unable to resolve host\n".into(),
                ..ExecOutput::default()
            },
        ]);
        let error = run(&mut harness, &["--using", "https://example.com/Sales.bak"]).unwrap_err();
        assert_eq!(
            error.message(),
            "Unable to download Sales.bak into the container: wget: unable to resolve host"
        );
    }

    #[test]
    fn a_using_value_that_cannot_work_is_refused_before_anything_starts() {
        let cases = [
            ("ftp://example.com/Sales.bak", "must be http or https"),
            ("https://example.com", "must have a path to .bak file"),
            ("https://example.com/Sales.mdf", "must be a .bak file"),
        ];
        for (using, hint) in cases {
            let mut harness = accepted();
            let error = run(&mut harness, &["--using", using]).unwrap_err();
            let Hints::Suggestions(hints) = error.hints() else {
                panic!("{using}: no suggestions");
            };
            assert!(hints[0].contains(hint), "{using}: {hints:?}");
            assert!(harness.runtime.events().is_empty(), "{using}");
        }
    }

    #[test]
    fn a_using_url_that_is_not_served_is_refused_before_anything_starts() {
        let mut harness = accepted();
        harness.web = super::super::testing::FakeWeb(false);
        let error = run(&mut harness, &["--using", "https://example.com/Sales.bak"]).unwrap_err();
        assert_eq!(error.message(), "Unable to download file");
        assert!(harness.runtime.events().is_empty());
    }

    #[test]
    fn using_values_are_split_into_a_url_and_a_database_name() {
        assert_eq!(
            split_using("https://x/a.bak,db"),
            ("https://x/a.bak", Some("db"))
        );
        assert_eq!(split_using("https://x/a.bak"), ("https://x/a.bak", None));
        assert_eq!(split_using("https://x/a.bak,"), ("https://x/a.bak", None));
        assert_eq!(split_using("https://x/a"), ("https://x/a", None));
        // A name that ends in .bak does not end the URL.
        assert_eq!(
            split_using("https://x/a.bak,db.bak"),
            ("https://x/a.bak", Some("db.bak"))
        );
        assert_eq!(
            split_using("https://x/a.bakery/b.bak"),
            ("https://x/a.bakery/b.bak", None)
        );
    }

    #[test]
    fn a_name_that_ends_in_bak_and_an_encoded_file_name_are_understood() {
        let mut harness = accepted();
        run(
            &mut harness,
            &["--using", "https://example.com/My%20Sales.bak,sales.bak"],
        )
        .unwrap();
        assert_eq!(
            harness.runtime.exec_envs.borrow().last().unwrap()[1],
            (
                "BACKUP_FILE".to_string(),
                "/var/opt/mssql/backup/My Sales.bak".to_string()
            )
        );
        assert_eq!(
            harness.queries().last().unwrap(),
            "ALTER LOGIN [alice] WITH DEFAULT_DATABASE = [sales.bak]"
        );

        let mut harness = accepted();
        run(
            &mut harness,
            &["--using", "https://example.com/My%20Sales.bak"],
        )
        .unwrap();
        assert!(
            harness
                .queries()
                .last()
                .unwrap()
                .ends_with("DEFAULT_DATABASE = [My Sales]")
        );
    }

    /// What the decoding was before it used `percent-encoding`.
    fn hand_written_percent_decode(text: &str) -> Option<String> {
        let bytes = text.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%'
                && let Some(escape) = text.get(index + 1..index + 3)
                && let Ok(byte) = u8::from_str_radix(escape, 16)
            {
                decoded.push(byte);
                index += 3;
            } else {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(decoded).ok()
    }

    fn percent_decoded(text: &str) -> Option<String> {
        percent_decode_str(text)
            .decode_utf8()
            .ok()
            .map(Cow::into_owned)
    }

    #[test]
    fn percent_decoding_is_what_the_hand_written_one_gave() {
        // Every string of up to four of these: escapes, bad escapes, a
        // truncated one, text that is not ASCII, and what makes bad UTF-8.
        let pieces = ["%", "a", "F", "0", "g", "é", "/", ".", "%C3", "%A9", "%FF"];
        let mut texts = vec![String::new()];
        let mut layer = vec![String::new()];
        for _ in 0..4 {
            layer = layer
                .iter()
                .flat_map(|text| pieces.iter().map(move |piece| format!("{text}{piece}")))
                .collect();
            texts.extend(layer.iter().cloned());
        }
        for text in &texts {
            assert_eq!(
                percent_decoded(text),
                hand_written_percent_decode(text),
                "{text:?}"
            );
        }
        assert_eq!(
            percent_decoded("My%20Sales%2Ebak").as_deref(),
            Some("My Sales.bak")
        );
        assert_eq!(percent_decoded("a%FFb"), None);
        // A `+` after the percent is not a number: the hand-written one took
        // `%+1` for the byte 1, which no escape means.
        assert_eq!(percent_decoded("a%+1").as_deref(), Some("a%+1"));
    }

    #[test]
    fn a_file_name_that_escapes_the_backup_folder_is_refused() {
        for using in [
            "https://example.com/..%2Fetc%2Fx.bak",
            "https://example.com/a%5Cb.bak",
            "https://example.com/a%00b.bak",
        ] {
            let mut harness = accepted();
            assert!(run(&mut harness, &["--using", using]).is_err(), "{using}");
            assert!(harness.runtime.events().is_empty(), "{using}");
        }
    }

    #[test]
    fn the_restore_script_escapes_what_it_embeds() {
        let script = restore_script("it's]", "O'Brien's.bak");
        assert!(
            script.contains("DECLARE @database NVARCHAR(MAX) = N'it''s]'"),
            "{script}"
        );
        assert!(
            script.contains("N'/var/opt/mssql/backup/O''Brien''s.bak'"),
            "{script}"
        );
        // The names reach the statements the script builds through variables.
        assert!(script.contains("REPLACE(@backup, N'''', N'''''')"));
        assert!(script.contains("REPLACE(@database, N']', N']]')"));
        assert!(script.contains("/var/opt/mssql/data/restored/' + @prefix + N'_' + CAST(FileID"));
        assert!(!script.contains("RIGHT(PhysicalName"));
    }

    #[test]
    fn restored_files_do_not_share_a_folder_with_a_user_database() {
        let mut harness = accepted();
        run(
            &mut harness,
            &[
                "--user-database",
                "Sales_1",
                "--using",
                "https://example.com/Sales.bak",
            ],
        )
        .unwrap();
        let queries = harness.queries();
        let restore = queries
            .iter()
            .find(|query| query.contains("RESTORE DATABASE"))
            .unwrap();
        // The database made in SQL Server's own folder keeps `Sales_1.mdf`
        // there; the backup's files, `Sales_<n>`, go to another folder.
        assert!(
            restore.contains("N'/var/opt/mssql/data/restored/' + @prefix"),
            "{restore}"
        );
        assert!(!restore.contains("N'/var/opt/mssql/data/' + @prefix"));
    }

    #[test]
    fn a_database_name_with_separators_does_not_move_the_restored_files() {
        let script = restore_script("../etc/x", "f.bak");
        assert!(
            script.contains("DECLARE @prefix NVARCHAR(MAX) = N'___etc_x'"),
            "{script}"
        );
        assert_eq!(file_prefix(""), "db");
        assert_eq!(file_prefix("Sales-2_db"), "Sales-2_db");
    }

    #[test]
    fn a_failed_download_does_not_repeat_the_url_in_the_error() {
        let mut harness = accepted();
        harness.runtime.exec_results.borrow_mut().extend([
            ExecOutput {
                exit_code: Some(0),
                ..ExecOutput::default()
            },
            ExecOutput {
                exit_code: Some(8),
                stderr: "--2026-- https://example.com/Sales.bak\nHTTP 403\n".into(),
                ..ExecOutput::default()
            },
        ]);
        let error = run(&mut harness, &["--using", "https://example.com/Sales.bak"]).unwrap_err();
        assert!(!error.message().contains("example.com"), "{error}");
        assert!(error.message().contains("<backup URL>"), "{error}");
    }

    #[test]
    fn empty_using_and_user_database_are_the_same_as_not_given() {
        let mut harness = accepted();
        run(&mut harness, &["--using", "", "--user-database", ""]).unwrap();
        assert!(
            !harness
                .queries()
                .iter()
                .any(|query| query.contains("CREATE DATABASE") || query.contains("RESTORE"))
        );
    }

    #[test]
    fn sa_is_reported_disabled_only_once_it_is() {
        let mut harness = accepted();
        *harness.sql.fail_on.borrow_mut() = Some("ALTER LOGIN [sa] DISABLE");
        run(&mut harness, &[]).unwrap_err();
        let printed = harness.printed();
        assert!(printed.contains("Creating user \"alice\"\n"), "{printed}");
        assert!(!printed.contains("Disabled"), "{printed}");
    }

    #[test]
    fn a_context_that_cannot_be_saved_takes_its_container_down() {
        let mut harness = accepted();
        let path = harness.config.path().to_path_buf();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let error = run(&mut harness, &[]).unwrap_err();
        assert!(error.message().contains("sqlconfig"), "{error}");
        assert_eq!(*error.hints(), Hints::None);
        let events = harness.runtime.events();
        assert_eq!(
            events[events.len() - 2..],
            [format!("stop {CONTAINER_ID}"), format!("rm {CONTAINER_ID}")]
        );
        assert!(harness.sql.logins.borrow().is_empty());
    }

    #[test]
    fn a_container_that_cannot_be_taken_down_is_named() {
        let mut harness = accepted();
        let path = harness.config.path().to_path_buf();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        *harness.runtime.fail.borrow_mut() = Some("rm");
        let error = run(&mut harness, &[]).unwrap_err();
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions: {error:?}");
        };
        assert!(hints[0].contains(CONTAINER_ID), "{hints:?}");
        assert!(hints[0].contains("docker rm --force"), "{hints:?}");
    }

    #[test]
    fn a_container_that_cannot_be_taken_down_on_a_runtime_no_command_reaches_names_the_runtime() {
        let mut harness = accepted();
        let path = harness.config.path().to_path_buf();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        *harness.runtime.fail.borrow_mut() = Some("rm");
        *harness.runtime.unreachable_by_command.borrow_mut() =
            Some("npipe:////./pipe/podman-machine-default".to_string());
        let error = run(&mut harness, &[]).unwrap_err();
        let Hints::Suggestions(hints) = error.hints() else {
            panic!("no suggestions: {error:?}");
        };
        assert!(hints[0].contains(CONTAINER_ID), "{hints:?}");
        assert!(
            hints[0].contains("npipe:////./pipe/podman-machine-default"),
            "{hints:?}"
        );
        assert!(!hints[0].contains(" rm "), "{hints:?}");
    }

    #[test]
    fn a_context_that_cannot_work_is_refused_before_a_container_is_started() {
        let mut harness = accepted();
        harness.os_user = String::new();
        let error = run(&mut harness, &[]).unwrap_err();
        assert!(error.message().contains("user name"), "{error}");
        assert!(harness.runtime.events().is_empty());
    }

    #[test]
    fn the_next_steps_name_the_config_file_when_it_is_not_the_default() {
        let mut harness = accepted();
        run(&mut harness, &[]).unwrap();
        let printed = harness.printed();
        let path = harness.config.path().display().to_string();
        for command in ["sqlcmd config view", "sqlcmd delete"] {
            assert!(
                printed.contains(&format!("{command} --sqlconfig {path}\n")),
                "{command} is not in:\n{printed}"
            );
        }
    }

    #[test]
    fn the_next_steps_connect_with_the_native_sqlcmd_and_label_what_only_go_sqlcmd_has() {
        let mut harness = accepted();
        run(&mut harness, &[]).unwrap();
        let printed = harness.printed();
        let user = harness.os_user.clone();
        // The query is one word, quoted for the shell the user has.
        let quote = if cfg!(windows) { '"' } else { '\'' };
        assert!(
            printed.contains(&format!(
                "sqlcmd -S 127.0.0.1,1433 -U {user} -C -Q {quote}SELECT @@version{quote}\n"
            )),
            "{printed}"
        );
        // The interactive hint has the same trust flag, and no password.
        assert!(
            printed.contains(&format!("sqlcmd -S 127.0.0.1,1433 -U {user} -C\n")),
            "{printed}"
        );
        assert!(!printed.contains(" -P "), "{printed}");
        assert!(!printed.contains("sqlcmd query"), "{printed}");
        assert!(
            printed.contains("View sqlcmd configuration (go-sqlcmd)"),
            "{printed}"
        );
        assert!(
            printed.contains("See connection strings (go-sqlcmd)"),
            "{printed}"
        );
    }

    #[test]
    fn the_next_steps_say_where_the_password_is_and_never_print_it() {
        let mut harness = accepted();
        // A folder with a space in its name, as a `--sqlconfig` can be in.
        let folder = harness.config.path().parent().unwrap().join("my config");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("sqlconfig");
        let mut config = ConfigFile::open(&path).unwrap();
        let options = create_options(&[]);
        harness
            .run(|env, _, out| options.run(env, &mut config, out))
            .unwrap();
        let printed = harness.printed();
        let password = login_password(&harness.queries());
        assert!(!printed.contains(&password), "{printed}");
        let user = harness.os_user.clone();
        assert!(
            printed.contains(&format!(
                "The password for {user} was generated and saved, base64 encoded, in {}. sqlcmd asks for it, or reads the SQLCMDPASSWORD environment variable\n",
                path.display()
            )),
            "{printed}"
        );
        // No command that carries it, and no go-sqlcmd command, which
        // `none` does not need.
        assert!(!printed.contains(" -P "), "{printed}");
        assert!(!printed.contains("To see it"), "{printed}");
        // The line comes after the examples it explains.
        let examples = printed.find("Run a query").unwrap();
        assert!(
            examples < printed.find("The password for").unwrap(),
            "{printed}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_password_protected_for_the_user_says_so_and_how_go_sqlcmd_shows_it() {
        let mut harness = accepted();
        run(&mut harness, &["--password-encryption", "dpapi"]).unwrap();
        let printed = harness.printed();
        let password = login_password(&harness.queries());
        assert!(!printed.contains(&password), "{printed}");
        assert!(
            printed.contains(
                "protected for your Windows user, so it cannot be read from the file by hand"
            ),
            "{printed}"
        );
        assert!(
            printed.contains("To see it, run sqlcmd config connection-strings")
                && printed.contains("(go-sqlcmd)"),
            "{printed}"
        );
        assert!(!printed.contains("base64"), "{printed}");
    }

    #[test]
    fn a_config_path_with_spaces_is_quoted_and_the_default_is_left_out() {
        let delete = || CommandLine::for_dialect("sqlcmd", Dialect::HERE).word("delete");
        #[cfg(not(windows))]
        assert_eq!(
            with_sqlconfig(delete(), Path::new("/a b/config")).text(),
            "sqlcmd delete --sqlconfig '/a b/config'"
        );
        #[cfg(windows)]
        assert_eq!(
            with_sqlconfig(delete(), Path::new("C:\\a b\\config")).text(),
            "sqlcmd delete --sqlconfig \"C:\\a b\\config\""
        );
        assert_eq!(
            with_sqlconfig(delete(), &ConfigFile::default_path()).text(),
            "sqlcmd delete"
        );
    }

    #[test]
    fn a_config_path_cmd_or_powershell_would_expand_is_shown_for_powershell() {
        let mut harness = accepted();
        // A folder with a `%` in its name, which cmd expands inside quotes.
        let folder = harness.config.path().parent().unwrap().join("50%off");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("sqlconfig");
        let mut config = ConfigFile::open(&path).unwrap();
        let (out, printed) =
            super::super::output::tests::output(super::super::output::Verbosity::INFO);
        harness.out = out;
        harness.printed = printed;
        let options = create_options(&[]);
        harness
            .run(|env, _, out| options.run(env, &mut config, out))
            .unwrap();
        let printed = harness.printed();
        if cfg!(windows) {
            // The command is for PowerShell, and the line says so.
            assert!(
                printed.contains("(PowerShell): ")
                    && printed.contains(&format!("--sqlconfig '{}'", path.display())),
                "{printed}"
            );
        } else {
            assert!(!printed.contains("(PowerShell)"), "{printed}");
        }
    }
}
