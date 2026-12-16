// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `sqlcmd create mssql`: SQL Server in a container, with a login for the
//! user, and an optional database restored from a backup on the web.

use clap::Args;
use reqwest::Url;

use super::config::{ConfigFile, NewContainerContext};
use super::environment::Environment;
use super::error::{CommandError, HintExample};
use super::output::Output;
use super::secret::{PasswordEncryption, PasswordPolicy, SecretError, generate_password};
use super::sql::{SqlLogin, SqlSession};
use crate::container::{ContainerId, EnvVar, LogWait, Platform, PortBinding, RunSpec};
use crate::i18n::tr;

const DEFAULT_CONTEXT_NAME: &str = "mssql";
const TDS_PORT: u16 = 1433;

/// Where the container's SQL Server keeps the backup it restores from.
const BACKUP_FOLDER: &str = "/var/opt/mssql/backup";

#[derive(Args, Clone, Debug)]
pub struct CreateMssql {
    /// Container registry
    #[arg(long, default_value = "mcr.microsoft.com")]
    pub registry: String,

    /// Container repository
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
    #[arg(long, default_value = "The default language")]
    pub errorlog_wait_line: String,

    /// Specify a custom name for the container rather than a randomly generated one
    #[arg(long)]
    pub name: Option<String>,

    /// Explicitly set the container hostname, it defaults to the container ID
    #[arg(long)]
    pub hostname: Option<String>,

    /// Specifies the image CPU architecture
    #[arg(long, default_value = "amd64")]
    pub architecture: String,

    /// Specifies the image operating system
    #[arg(long, default_value = "linux")]
    pub os: String,

    /// The SQL Server collation
    #[arg(long, default_value = "SQL_Latin1_General_CP1_CI_AS")]
    pub collation: String,

    /// Port (next available port from 1433 upwards used by default)
    #[arg(long, default_value_t = 0)]
    pub port: u16,

    /// Download (into container) and attach database (.bak) from URL
    #[arg(long)]
    pub using: Option<String>,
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
        self.create_container(&image, context_name, env, config, out)
    }

    fn create_container(
        &self,
        image: &str,
        context_name: &str,
        env: &Environment<'_>,
        config: &mut ConfigFile,
        out: &mut Output,
    ) -> Result<(), CommandError> {
        let sa_password = self.generate_password()?;
        let port = match self.port {
            0 => config
                .config()
                .free_tds_port(|port| (env.is_port_free)(port))?,
            port => port,
        };

        if let Some(using) = &self.using {
            validate_using_url(using, env)?;
        }
        if let Some(database) = &self.user_database
            && !is_valid_database_name(database)
        {
            return Err(CommandError::new(tr(
                "modern.create.database_name_invalid",
                &[("name", &format!("{database:?}"))],
            )));
        }

        if !self.cached {
            out.info(&tr("modern.create.downloading", &[("image", &image)]));
            self.pull_image(image, env)?;
        }

        out.info(&tr("modern.create.starting", &[("image", &image)]));
        let container_id = env.runtime.run(&self.run_spec(image, &sa_password, port))?;
        let previous_context = config.config().current_context.clone();

        let username = env.os_user;
        let password = self.generate_password()?;

        // Saved before SQL Server is ready, so `delete` can remove the
        // container even if SQL Server never comes up.
        let context_name = config
            .config_mut()
            .add_container_context(NewContainerContext {
                context_name,
                image,
                port,
                container_id: container_id.as_str(),
                username,
                password: &password,
                password_encryption: self.password_encryption,
            })?;
        config.save()?;
        out.info(&tr(
            "modern.create.context_created",
            &[
                ("context", &context_name),
                ("file", &config.path().display()),
            ],
        ));

        match env
            .runtime
            .wait_for_log(&container_id, &self.errorlog_wait_line, None)?
        {
            LogWait::Found => {}
            LogWait::StreamEnded => tracing::trace!(
                "the container's log ended without {:?}",
                self.errorlog_wait_line
            ),
        }

        out.info(&tr("modern.create.sa_disabled", &[("user", &username)]));
        let mut sql = env.sql.connect(&SqlLogin {
            address: "127.0.0.1".to_string(),
            port,
            username: "sa".to_string(),
            password: sa_password,
            database: "master".to_string(),
        })?;

        self.create_login(sql.as_mut(), username, &password, out)?;
        if let Some(using) = &self.using {
            restore_database(env, sql.as_mut(), &container_id, using, username, out)?;
        }

        let mut examples = vec![
            HintExample::new(
                tr("modern.hint.run_query", &[]),
                "sqlcmd query \"SELECT @@version\"",
            ),
            HintExample::new(tr("modern.hint.interactive", &[]), "sqlcmd query"),
        ];
        if !previous_context.is_empty() {
            examples.push(HintExample::new(
                tr("modern.hint.change_context", &[]),
                format!("sqlcmd config use-context {previous_context}"),
            ));
        }
        examples.extend([
            HintExample::new(tr("modern.hint.view_config", &[]), "sqlcmd config view"),
            HintExample::new(
                tr("modern.hint.connection_strings", &[]),
                "sqlcmd config connection-strings",
            ),
            HintExample::new(tr("modern.hint.remove", &[]), "sqlcmd delete"),
        ]);
        out.info_with_examples(&tr("modern.create.ready", &[("port", &port)]), &examples);
        Ok(())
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

    fn platform(&self) -> Platform {
        Platform {
            os: self.os.clone(),
            architecture: self.architecture.clone(),
        }
    }

    fn pull_image(&self, image: &str, env: &Environment<'_>) -> Result<(), CommandError> {
        env.runtime
            .pull(image, &self.platform(), &mut |line| {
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

    fn run_spec(&self, image: &str, sa_password: &str, port: u16) -> RunSpec {
        RunSpec {
            image: image.to_string(),
            name: self.name.clone().filter(|name| !name.is_empty()),
            hostname: self.hostname.clone().filter(|name| !name.is_empty()),
            platform: self.platform(),
            env: vec![
                EnvVar::new("ACCEPT_EULA", "Y"),
                EnvVar::new("MSSQL_SA_PASSWORD", sa_password),
                EnvVar::new("MSSQL_COLLATION", &self.collation),
            ],
            ports: vec![PortBinding {
                host_address: std::net::Ipv4Addr::UNSPECIFIED.into(),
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
        let default_database = self.user_database.as_deref().unwrap_or("master");
        if let Some(database) = &self.user_database {
            out.info(&tr(
                "modern.create.creating_database",
                &[("database", database)],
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
        if self.user_database.is_some() {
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

/// Stops early for a `--using` value that cannot work, before anything is
/// downloaded or started.
fn validate_using_url(using: &str, env: &Environment<'_>) -> Result<(), CommandError> {
    let url_text = extract_url(using);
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
    let file = url.path().rsplit('/').next().unwrap_or_default();
    if !file.ends_with(".bak") {
        return Err(
            CommandError::new(tr("modern.create.using_type_invalid", &[]))
                .with_suggestions(vec![tr("modern.create.using_hint_type", &[])]),
        );
    }
    if !env.web.exists(url_text) {
        return Err(
            CommandError::new(tr("modern.create.download_file_failed", &[]))
                .with_suggestions(vec![tr("modern.create.using_hint_missing", &[])]),
        );
    }
    Ok(())
}

/// The URL of a `--using` value, which is the URL of the backup optionally
/// followed by `,database-name`.
fn extract_url(using: &str) -> &str {
    using
        .rfind(".bak")
        .map_or(using, |index| &using[..index + ".bak".len()])
}

/// The name the restored database gets: the one after the comma in `--using`,
/// else the backup file's name without `.bak`.
fn database_name(using: &str) -> String {
    let Ok(url) = Url::parse(using) else {
        return String::new();
    };
    let token = url.path().rsplit('/').next().unwrap_or_default();
    match token.rfind(".bak") {
        Some(index) => match token.get(index + ".bak,".len()..) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => token[..index].to_string(),
        },
        None => String::new(),
    }
}

fn restore_database(
    env: &Environment<'_>,
    sql: &mut dyn SqlSession,
    container: &ContainerId,
    using: &str,
    username: &str,
    out: &mut Output,
) -> Result<(), CommandError> {
    let database = database_name(using);
    let url = extract_url(using);
    let file = url.rsplit('/').next().unwrap_or_default();

    out.info(&tr("modern.create.downloading_file", &[("file", &file)]));
    // Fails when the folder exists, which is no reason to stop.
    env.runtime.exec(container, &["mkdir", BACKUP_FOLDER])?;
    let destination = format!("{BACKUP_FOLDER}/{file}");
    let download = env
        .runtime
        .exec(container, &["wget", "-O", &destination, url])?;
    if download.exit_code != Some(0) {
        return Err(CommandError::caused_by(
            tr(
                "modern.create.download_into_container_failed",
                &[("file", &file)],
            ),
            download.stderr.trim(),
        ));
    }

    out.info(&tr("modern.create.restoring", &[("database", &database)]));
    query(sql, &restore_script(&database, file), out)?;
    query(
        sql,
        &format!(
            "ALTER LOGIN [{}] WITH DEFAULT_DATABASE = [{}]",
            bracket_escape(username),
            bracket_escape(&database)
        ),
        out,
    )
}

/// T-SQL that restores `file` in the backup folder as `database`, moving each
/// of the backup's files to where the container's SQL Server keeps its own.
fn restore_script(database: &str, file: &str) -> String {
    // Also quoted, as it is part of a string the script builds.
    let database = bracket_escape(&database.replace('\'', "''"));
    format!(
        r"SET NOCOUNT ON;

-- Build a SQL Statement to restore any .bak file to the Linux filesystem
DECLARE @sql NVARCHAR(max)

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

INSERT INTO @fileListTable
EXEC('RESTORE FILELISTONLY FROM DISK = ''{BACKUP_FOLDER}/{file}''')
SET @sql = 'RESTORE DATABASE [{database}] FROM DISK = ''{BACKUP_FOLDER}/{file}'' WITH '
SELECT @sql = @sql + char(13) + ' MOVE ''' + LogicalName + ''' TO ''/var/opt/mssql/' + LogicalName + '.' + RIGHT(PhysicalName,CHARINDEX('\',PhysicalName)) + ''','
FROM @fileListTable
WHERE IsPresent = 1
SET @sql = SUBSTRING(@sql, 1, LEN(@sql)-1)
EXEC(@sql)"
    )
}

#[cfg(test)]
mod tests {
    use super::super::error::Hints;
    use super::super::testing::{CONTAINER_ID, Harness, create_options};
    use super::*;
    use crate::container::ExecOutput;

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
            "Disabled \"sa\" account (and rotated \"sa\" password). Creating user \"alice\"\n",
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
        assert!(
            harness
                .printed()
                .contains("sqlcmd config use-context mssql\n")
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
        assert_eq!(spec.platform.to_string(), "linux/arm64");
        assert_eq!(spec.env[2].value, "Latin1_General_BIN");
        assert_eq!(
            harness.runtime.events()[0],
            "pull r.example/x/y:t linux/arm64"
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
            &format!("exec {CONTAINER_ID} mkdir /var/opt/mssql/backup")
        );
        assert_eq!(
            wget,
            &format!(
                "exec {CONTAINER_ID} wget -O /var/opt/mssql/backup/Sales.bak https://example.com/dbs/Sales.bak"
            )
        );
        let queries = harness.queries();
        let restore = &queries[queries.len() - 2];
        assert!(
            restore.contains(
                "RESTORE DATABASE [sales2] FROM DISK = ''/var/opt/mssql/backup/Sales.bak''"
            )
        );
        assert!(
            restore
                .contains("RESTORE FILELISTONLY FROM DISK = ''/var/opt/mssql/backup/Sales.bak''")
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
        assert_eq!(extract_url("https://x/a.bak,db"), "https://x/a.bak");
        assert_eq!(extract_url("https://x/a.bak"), "https://x/a.bak");
        assert_eq!(extract_url("https://x/a"), "https://x/a");
        assert_eq!(database_name("https://x/a.bak,db"), "db");
        assert_eq!(database_name("https://x/a.bak"), "a");
        assert_eq!(database_name("https://x/a.bak,"), "a");
        assert_eq!(database_name("https://x/"), "");
    }

    #[test]
    fn the_restore_script_escapes_the_database_name_it_embeds() {
        let script = restore_script("it's]", "f.bak");
        assert!(script.contains("RESTORE DATABASE [it''s]]]"), "{script}");
    }
}
