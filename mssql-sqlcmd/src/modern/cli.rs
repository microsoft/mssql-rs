// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The modern commands' command line, and what each command does.

use std::path::PathBuf;

use clap::{Args, CommandFactory, Parser, Subcommand};

use super::config::ConfigFile;
use super::create::CreateMssql;
use super::environment::Environment;
use super::error::CommandError;
use super::lifecycle::{self, Delete};
use super::output::Output;
use super::tags;

#[derive(Debug, Parser)]
#[command(
    name = "sqlcmd",
    disable_version_flag = true,
    // `-h` is the classic sqlcmd's headers option, and is never routed here,
    // and nothing routes `sqlcmd help`: only what works is listed. The
    // commands have the usual `-h, --help` of their own.
    disable_help_subcommand = true,
    // The options are written out because the default listing has `-h, --help`
    // and `-h` is not an option here: it is classic sqlcmd's headers option.
    help_template = "\
{about}

{usage-heading} {usage}

Commands:
{subcommands}

Options:
      --sqlconfig <SQLCONFIG>  configuration file
      --verbosity <VERBOSITY>  log level, error=0, warn=1, info=2, debug=3, trace=4 [default: 2]
      --help                   Print help

{after-help}",
    about = "Modern sqlcmd commands",
    after_help = "The classic sqlcmd options (-S, -Q, -i, ...) are listed by: sqlcmd -?"
)]
pub struct Cli {
    /// configuration file
    #[arg(long, global = true)]
    pub sqlconfig: Option<PathBuf>,

    /// log level, error=0, warn=1, info=2, debug=3, trace=4
    #[arg(
        long,
        global = true,
        default_value_t = 2,
        allow_negative_numbers = true
    )]
    pub verbosity: i32,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install/Create SQL Server, Azure SQL, and Tools
    #[command(visible_alias = "install")]
    Create {
        #[command(subcommand)]
        target: CreateTarget,
    },

    /// Start current context
    Start,

    /// Stop current context
    Stop,

    /// Uninstall/Delete the current context
    #[command(visible_aliases = ["uninstall", "drop", "remove"])]
    Delete(Delete),
}

#[derive(Debug, Subcommand)]
pub enum CreateTarget {
    /// Install/Create SQL Server in a container
    Mssql(Box<Mssql>),
}

#[derive(Debug, Args)]
pub struct Mssql {
    #[command(flatten)]
    pub options: CreateMssql,

    #[command(subcommand)]
    pub command: Option<MssqlCommand>,
}

#[derive(Debug, Subcommand)]
pub enum MssqlCommand {
    /// Get tags available for mssql install
    #[command(name = "get-tags", visible_aliases = ["gt", "lt"])]
    GetTags,
}

/// Whether `argument`, the first on sqlcmd's command line, names a modern
/// command, or is `--help`, which lists them, or is one of the options that
/// come before the command (`--sqlconfig`, `--verbosity`, alone or as
/// `--name=value`). Classic sqlcmd has none of them; its own help is `-?`.
pub fn is_modern_command(argument: &str) -> bool {
    let option = argument.split_once('=').map_or(argument, |(name, _)| name);
    matches!(argument, "--help")
        || matches!(option, "--sqlconfig" | "--verbosity")
        || Cli::command().get_subcommands().any(|command| {
            command.get_name() == argument
                || command.get_all_aliases().any(|alias| alias == argument)
        })
}

/// Runs the command the user asked for.
pub fn dispatch(cli: &Cli, env: &Environment<'_>, out: &mut Output) -> Result<(), CommandError> {
    let open = || {
        let path = cli
            .sqlconfig
            .clone()
            .unwrap_or_else(ConfigFile::default_path);
        ConfigFile::open(path)
    };
    // Only the commands that use the file open it: listing tags does not need
    // one, and works when the file is unreadable.
    match &cli.command {
        Command::Create {
            target: CreateTarget::Mssql(mssql),
        } => match mssql.command {
            Some(MssqlCommand::GetTags) => tags::get_tags(&mssql.options, out),
            None => mssql.options.run(env, &mut open()?, out),
        },
        Command::Start => lifecycle::start(env, &open()?, out),
        Command::Stop => lifecycle::stop(env, &open()?, out),
        Command::Delete(delete) => delete.run(env, &mut open()?, out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::RuntimeRequest;

    fn parse(arguments: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("sqlcmd").chain(arguments.iter().copied()))
    }

    #[test]
    fn the_modern_commands_and_their_aliases_are_recognized() {
        for argument in [
            "create",
            "install",
            "start",
            "stop",
            "delete",
            "uninstall",
            "drop",
            "remove",
            "--help",
            "--sqlconfig",
            "--verbosity",
            "--sqlconfig=x.yaml",
            "--verbosity=4",
        ] {
            assert!(is_modern_command(argument), "{argument}");
        }
    }

    #[test]
    fn classic_options_and_other_words_are_not_modern_commands() {
        for argument in [
            "-S",
            "-Q",
            "-?",
            "-h",
            "mssql",
            "get-tags",
            "",
            "--sqlconfigs",
            "--verbosity-x=1",
            "sqlconfig",
        ] {
            assert!(!is_modern_command(argument), "{argument:?}");
        }
    }

    #[test]
    fn the_top_level_help_lists_only_what_works() {
        let help = Cli::command().render_help().to_string();
        for expected in ["create", "start", "stop", "delete", "sqlcmd -?", "--help"] {
            assert!(help.contains(expected), "{expected} is not in:\n{help}");
        }
        // `sqlcmd -h` is the classic headers option and `sqlcmd help` is not
        // routed, so neither is offered.
        assert!(!help.contains("-h,"), "{help}");
        let commands: Vec<&str> = help
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        assert!(!commands.contains(&"help"), "{help}");
        // The commands keep the usual help flag.
        let start = Cli::command()
            .find_subcommand("start")
            .unwrap()
            .clone()
            .render_help()
            .to_string();
        assert!(start.contains("-h, --help"), "{start}");
    }

    #[test]
    fn the_options_before_the_command_work_as_well_as_after_it() {
        let before = parse(&["--sqlconfig", "x.yaml", "--verbosity", "4", "start"]).unwrap();
        assert_eq!(before.sqlconfig, Some(PathBuf::from("x.yaml")));
        assert_eq!(before.verbosity, 4);
        let equals = parse(&["--sqlconfig=y.yaml", "--verbosity=0", "stop"]).unwrap();
        assert_eq!(equals.sqlconfig, Some(PathBuf::from("y.yaml")));
        assert_eq!(equals.verbosity, 0);
        let after = parse(&["start", "--sqlconfig", "z.yaml"]).unwrap();
        assert_eq!(after.sqlconfig, Some(PathBuf::from("z.yaml")));
        // Every way the line can start is one the library takes.
        for first in ["--sqlconfig", "--verbosity=4", "start"] {
            assert!(is_modern_command(first), "{first}");
        }
    }

    #[test]
    fn top_level_help_is_the_long_flag_only() {
        let error = parse(&["--help"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        assert_eq!(
            parse(&["help"]).unwrap_err().kind(),
            clap::error::ErrorKind::InvalidSubcommand
        );
        // The commands take -h.
        assert_eq!(
            parse(&["start", "-h"]).unwrap_err().kind(),
            clap::error::ErrorKind::DisplayHelp
        );
    }

    #[test]
    fn create_mssql_has_go_sqlcmds_defaults() {
        let cli = parse(&["create", "mssql"]).unwrap();
        let Command::Create {
            target: CreateTarget::Mssql(mssql),
        } = cli.command
        else {
            panic!("not create mssql");
        };
        let options = mssql.options;
        assert_eq!(options.registry, "mcr.microsoft.com");
        assert_eq!(options.repo, "mssql/server");
        assert_eq!(options.tag, "latest");
        assert_eq!(
            (options.password_length, options.password_min_special),
            (50, 10)
        );
        assert_eq!(options.password_special_chars, "!@#$%&*");
        assert_eq!(options.architecture, None);
        assert_eq!(options.os, "linux");
        assert_eq!(options.collation, "SQL_Latin1_General_CP1_CI_AS");
        assert_eq!(options.errorlog_wait_line, "The default language");
        assert_eq!(options.port, 0);
        assert!(!options.accept_eula && !options.cached);
        assert_eq!(options.runtime, RuntimeRequest::Auto);
        assert_eq!(cli.verbosity, 2);
    }

    #[test]
    fn the_runtime_is_a_name_an_address_or_auto() {
        let runtime = |value: &str| {
            let cli = parse(&["create", "mssql", "--runtime", value]).unwrap();
            let Command::Create {
                target: CreateTarget::Mssql(mssql),
            } = cli.command
            else {
                panic!("not create mssql");
            };
            mssql.options.runtime
        };
        assert_eq!(runtime("docker"), RuntimeRequest::Name("docker".into()));
        assert_eq!(runtime("Auto"), RuntimeRequest::Auto);
        assert_eq!(
            runtime("unix:///run/user/1000/podman/podman.sock"),
            RuntimeRequest::Address("unix:///run/user/1000/podman/podman.sock".into())
        );
        assert!(parse(&["create", "mssql", "--runtime", " "]).is_err());
        assert!(parse(&["create", "mssql", "--runtime"]).is_err());
    }

    #[test]
    fn create_mssql_takes_its_options_and_the_install_alias() {
        let cli = parse(&[
            "install",
            "mssql",
            "--tag",
            "2022-latest",
            "-c",
            "mine",
            "-u",
            "db1",
            "--using",
            "https://aka.ms/x.bak,db2",
            "--accept-eula",
            "--port",
            "1500",
            "--sqlconfig",
            "x.yaml",
            "--verbosity",
            "4",
        ])
        .unwrap();
        let Command::Create {
            target: CreateTarget::Mssql(mssql),
        } = cli.command
        else {
            panic!("not create mssql");
        };
        let options = mssql.options;
        assert_eq!(options.tag, "2022-latest");
        assert_eq!(options.context_name.as_deref(), Some("mine"));
        assert_eq!(options.user_database.as_deref(), Some("db1"));
        assert_eq!(options.using.as_deref(), Some("https://aka.ms/x.bak,db2"));
        assert!(options.accept_eula);
        assert_eq!(options.port, 1500);
        assert_eq!(cli.sqlconfig, Some(PathBuf::from("x.yaml")));
        assert_eq!(cli.verbosity, 4);
    }

    #[test]
    fn get_tags_has_aliases() {
        for name in ["get-tags", "gt", "lt"] {
            let cli = parse(&["create", "mssql", name]).unwrap();
            let Command::Create {
                target: CreateTarget::Mssql(mssql),
            } = cli.command
            else {
                panic!("not create mssql");
            };
            assert!(
                matches!(mssql.command, Some(MssqlCommand::GetTags)),
                "{name}"
            );
        }
    }

    #[test]
    fn get_tags_takes_the_repository_given_before_it() {
        let cli = parse(&[
            "create",
            "mssql",
            "--repo",
            "mssql/azure-sql-db-server",
            "get-tags",
        ])
        .unwrap();
        let Command::Create {
            target: CreateTarget::Mssql(mssql),
        } = cli.command
        else {
            panic!("not create mssql");
        };
        assert!(matches!(mssql.command, Some(MssqlCommand::GetTags)));
        assert_eq!(mssql.options.repo, "mssql/azure-sql-db-server");
    }

    #[test]
    fn delete_has_aliases_and_flags() {
        for name in ["delete", "uninstall", "drop", "remove"] {
            let cli = parse(&[name, "--yes", "--force"]).unwrap();
            let Command::Delete(delete) = cli.command else {
                panic!("not delete");
            };
            assert!(delete.yes && delete.force, "{name}");
        }
    }

    #[test]
    fn password_encryption_must_be_a_known_method() {
        assert!(parse(&["create", "mssql", "--password-encryption", "rot13"]).is_err());
        assert!(parse(&["create", "mssql", "--password-encryption", "none"]).is_ok());
    }

    #[test]
    fn start_and_stop_take_no_arguments() {
        assert!(matches!(parse(&["start"]).unwrap().command, Command::Start));
        assert!(matches!(parse(&["stop"]).unwrap().command, Command::Stop));
        assert!(parse(&["start", "extra"]).is_err());
    }
}
