// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The kinds of image `create mssql` makes a container of, and what each one
//! needs that the others do not.
//!
//! The kind is read from the image's repository, so `create` and the commands
//! that work on its container later (`delete`) agree without anything saved
//! in the sqlconfig file that go-sqlcmd would not keep. To support another
//! image, add a [`Profile`] and let the compiler point out what it must say.

use std::net::{IpAddr, Ipv4Addr};

use super::create::{CreateMssql, DEFAULT_COLLATION, DEFAULT_ERRORLOG_WAIT_LINE};
use super::error::CommandError;
use crate::container::{EnvVar, Platform};
use crate::i18n::tr;

/// The repository of the Azure SQL Database container image.
const AZURE_SQL_REPOSITORY: &str = "mssql/azure-sql-db-server";

/// SQL Server's own database that every SQL Server container has.
pub(super) const MASTER_DATABASE_FILE: &str = "/var/opt/mssql/data/master.mdf";

/// The databases SQL Server keeps for itself, which `delete` does not mind
/// losing.
const SQL_SERVER_SYSTEM_FILES: &[&str] = &[
    "/var/opt/mssql/data/msdbdata.mdf",
    "/var/opt/mssql/data/tempdb.mdf",
    "/var/opt/mssql/data/model.mdf",
    "/var/opt/mssql/data/model_msdbdata.mdf",
    "/var/opt/mssql/data/model_replicatedmaster.mdf",
    MASTER_DATABASE_FILE,
];

/// What the Azure SQL image keeps besides those: its logical master, which is
/// not a database of the user's, and is not in `sys.databases`.
const AZURE_SQL_SYSTEM_FILES: &[&str] = &["/var/opt/mssql/data/sqldbdev_logical_master.mdf"];

/// How many times the Azure SQL image is tried when it is started, two
/// seconds apart: about three minutes, where it takes ten seconds on a
/// computer that is not busy.
const AZURE_SQL_LOGIN_ATTEMPTS: u32 = 90;

/// An image `create mssql` knows how to make a container of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Profile {
    /// SQL Server, `mcr.microsoft.com/mssql/server`, which is what go-sqlcmd
    /// makes.
    SqlServer,
    /// Azure SQL Database, `mcr.microsoft.com/mssql/azure-sql-db-server`.
    AzureSql,
}

/// The login the user is given to connect with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Account {
    /// A new login named after the user of this computer, a sysadmin; `sa` is
    /// then disabled, as its password has been in the container's environment.
    OsUser,
    /// `sa`, as it was started with.
    Sa,
}

/// How `create` knows SQL Server in the container can be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Readiness {
    /// A line in the container's log, waited for as long as the log goes on,
    /// as go-sqlcmd does.
    ErrorLog,
    /// A login that works, tried this many times in all.
    Login { attempts: u32 },
}

impl Profile {
    /// The profile of the image `image`, such as
    /// `mcr.microsoft.com/mssql/azure-sql-db-server:latest`.
    pub(super) fn of_image(image: &str) -> Self {
        let name = image.split('@').next().unwrap_or(image);
        // A colon after the last slash starts the tag; before it, a port.
        let name = match name.rsplit_once(':') {
            Some((name, tag)) if !tag.contains('/') => name,
            _ => name,
        };
        let name = name.to_ascii_lowercase();
        let is_azure_sql = name == AZURE_SQL_REPOSITORY
            || name
                .strip_suffix(AZURE_SQL_REPOSITORY)
                .is_some_and(|prefix| prefix.ends_with('/'));
        if is_azure_sql {
            Self::AzureSql
        } else {
            Self::SqlServer
        }
    }

    pub(super) fn account(self) -> Account {
        match self {
            Self::SqlServer => Account::OsUser,
            Self::AzureSql => Account::Sa,
        }
    }

    pub(super) fn readiness(self) -> Readiness {
        match self {
            Self::SqlServer => Readiness::ErrorLog,
            Self::AzureSql => Readiness::Login {
                attempts: AZURE_SQL_LOGIN_ATTEMPTS,
            },
        }
    }

    /// The address on this computer the container's port is published on.
    /// go-sqlcmd publishes SQL Server's on every address; the Azure SQL image,
    /// which keeps `sa` and its password, only on this computer's.
    pub(super) fn host_address(self) -> IpAddr {
        match self {
            Self::SqlServer => Ipv4Addr::UNSPECIFIED.into(),
            Self::AzureSql => Ipv4Addr::LOCALHOST.into(),
        }
    }

    /// The platform to ask for. The SQL Server image is asked for as the
    /// options say (`amd64` unless told otherwise, as go-sqlcmd does); the
    /// Azure SQL image has one for each architecture, so it is left to the
    /// runtime unless the user names an architecture.
    pub(super) fn platform(self, os: &str, architecture: Option<&str>) -> Option<Platform> {
        let architecture = match self {
            Self::SqlServer => Some(architecture.unwrap_or("amd64")),
            Self::AzureSql => architecture,
        };
        architecture.map(|architecture| Platform {
            os: os.to_string(),
            architecture: architecture.to_string(),
        })
    }

    /// What the container is started with: the environment variables the image
    /// reads. The Azure SQL image stops at start when it is given
    /// `MSSQL_COLLATION`, whatever the value.
    pub(super) fn environment(self, sa_password: &str, collation: &str) -> Vec<EnvVar> {
        let mut environment = vec![
            EnvVar::new("ACCEPT_EULA", "Y"),
            EnvVar::new("MSSQL_SA_PASSWORD", sa_password),
        ];
        if self == Self::SqlServer {
            environment.push(EnvVar::new("MSSQL_COLLATION", collation));
        }
        environment
    }

    /// Whether `file` is one of the database files SQL Server keeps for itself,
    /// so that `delete` does not take it for a user's database.
    pub(super) fn is_system_database_file(self, file: &str) -> bool {
        SQL_SERVER_SYSTEM_FILES.contains(&file)
            || (self == Self::AzureSql && AZURE_SQL_SYSTEM_FILES.contains(&file))
    }

    /// Refuses an option that asks for what this image cannot do, before
    /// anything is downloaded or started.
    pub(super) fn check_options(
        self,
        options: &CreateMssql,
        image: &str,
    ) -> Result<(), CommandError> {
        let unsupported = match self {
            Self::SqlServer => None,
            Self::AzureSql => azure_sql_unsupported(options),
        };
        match unsupported {
            None => Ok(()),
            Some((option, hint)) => Err(CommandError::new(tr(
                "modern.create.option_not_supported",
                &[("option", &option), ("image", &image)],
            ))
            .with_suggestions(vec![hint])),
        }
    }
}

/// The first option the Azure SQL image cannot honour, and why. It does not
/// restore backups, does not let `sa`'s default database change, does not take
/// a collation, and is ready when `sa` can log in, so its log is not read.
fn azure_sql_unsupported(options: &CreateMssql) -> Option<(&'static str, String)> {
    if options.using().is_some() {
        Some(("--using", tr("modern.create.azure_sql_hint_using", &[])))
    } else if options.user_database().is_some() {
        Some((
            "--user-database",
            tr("modern.create.azure_sql_hint_user_database", &[]),
        ))
    } else if options.collation != DEFAULT_COLLATION {
        Some((
            "--collation",
            tr(
                "modern.create.azure_sql_hint_collation",
                &[("collation", &DEFAULT_COLLATION)],
            ),
        ))
    } else if options.errorlog_wait_line != DEFAULT_ERRORLOG_WAIT_LINE {
        Some((
            "--errorlog-wait-line",
            tr("modern.create.azure_sql_hint_errorlog_wait_line", &[]),
        ))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::create_options;
    use super::*;

    #[test]
    fn the_azure_sql_repository_is_recognized_whatever_the_registry_or_tag() {
        for image in [
            "mcr.microsoft.com/mssql/azure-sql-db-server:latest",
            "mcr.microsoft.com/mssql/azure-sql-db-server",
            "MCR.microsoft.com/mssql/azure-sql-db-server:Latest",
            "localhost:5000/mssql/azure-sql-db-server:latest",
            "registry.example.com/team/mssql/azure-sql-db-server:1",
            "mssql/azure-sql-db-server@sha256:abcd",
            "mssql/azure-sql-db-server",
        ] {
            assert_eq!(Profile::of_image(image), Profile::AzureSql, "{image}");
        }
    }

    #[test]
    fn other_images_are_sql_server() {
        for image in [
            "mcr.microsoft.com/mssql/server:2022-latest",
            "mcr.microsoft.com/mssql/server:latest",
            "localhost:5000/mssql/server",
            "mcr.microsoft.com/xmssql/azure-sql-db-server:latest",
            "mcr.microsoft.com/mssql/azure-sql-db-server2:latest",
            "mcr.microsoft.com/azure-sql-db-server:latest",
            "",
        ] {
            assert_eq!(Profile::of_image(image), Profile::SqlServer, "{image}");
        }
    }

    #[test]
    fn sql_server_is_made_as_go_sqlcmd_makes_it() {
        let profile = Profile::SqlServer;
        assert_eq!(profile.account(), Account::OsUser);
        assert_eq!(profile.readiness(), Readiness::ErrorLog);
        assert_eq!(profile.host_address(), IpAddr::from(Ipv4Addr::UNSPECIFIED));
        assert_eq!(
            profile.platform("linux", None).unwrap().to_string(),
            "linux/amd64"
        );
        let names: Vec<_> = profile
            .environment("secret", "Latin1_General_CI_AS")
            .into_iter()
            .map(|var| var.name)
            .collect();
        assert_eq!(
            names,
            ["ACCEPT_EULA", "MSSQL_SA_PASSWORD", "MSSQL_COLLATION"]
        );
    }

    #[test]
    fn azure_sql_keeps_sa_waits_for_a_login_and_stays_on_this_computer() {
        let profile = Profile::AzureSql;
        assert_eq!(profile.account(), Account::Sa);
        assert!(matches!(profile.readiness(), Readiness::Login { .. }));
        assert_eq!(profile.host_address(), IpAddr::from(Ipv4Addr::LOCALHOST));
        let names: Vec<_> = profile
            .environment("secret", DEFAULT_COLLATION)
            .into_iter()
            .map(|var| var.name)
            .collect();
        assert_eq!(names, ["ACCEPT_EULA", "MSSQL_SA_PASSWORD"]);
    }

    #[test]
    fn azure_sql_takes_the_hosts_platform_unless_an_architecture_is_named() {
        let profile = Profile::AzureSql;
        assert_eq!(profile.platform("linux", None), None);
        assert_eq!(
            profile
                .platform("linux", Some("arm64"))
                .unwrap()
                .to_string(),
            "linux/arm64"
        );
    }

    #[test]
    fn the_azure_sql_image_has_its_own_system_database() {
        let logical_master = "/var/opt/mssql/data/sqldbdev_logical_master.mdf";
        assert!(Profile::AzureSql.is_system_database_file(logical_master));
        assert!(!Profile::SqlServer.is_system_database_file(logical_master));
        for profile in [Profile::SqlServer, Profile::AzureSql] {
            assert!(profile.is_system_database_file(MASTER_DATABASE_FILE));
            assert!(!profile.is_system_database_file("/var/opt/mssql/data/Sales.mdf"));
        }
    }

    #[test]
    fn azure_sql_refuses_the_options_it_cannot_honour() {
        let image = "mcr.microsoft.com/mssql/azure-sql-db-server:latest";
        for (arguments, option) in [
            (&["--using", "https://x/y.bak"][..], "--using"),
            (&["--user-database", "db1"], "--user-database"),
            (&["--collation", "Latin1_General_CI_AS"], "--collation"),
            (&["--errorlog-wait-line", "ready"], "--errorlog-wait-line"),
        ] {
            let options = create_options(arguments);
            let error = Profile::AzureSql
                .check_options(&options, image)
                .unwrap_err();
            assert_eq!(
                error.message(),
                format!("{option} cannot be used with the Azure SQL image {image}")
            );
            assert!(Profile::SqlServer.check_options(&options, image).is_ok());
        }
    }

    #[test]
    fn azure_sql_accepts_the_defaults_given_explicitly() {
        let options = create_options(&[
            "--collation",
            DEFAULT_COLLATION,
            "--errorlog-wait-line",
            DEFAULT_ERRORLOG_WAIT_LINE,
            "--using",
            "",
            "--user-database",
            "",
        ]);
        assert!(Profile::AzureSql.check_options(&options, "i").is_ok());
    }
}
