// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The modern commands: `create`, `start`, `stop` and `delete`, the commands
//! go-sqlcmd has that make and manage SQL Server containers.
//!
//! This is the part they stand on: the sqlconfig file ([`config`]) they keep
//! their state in, in go-sqlcmd's format so the two tools can manage each
//! other's containers; the passwords they make and store ([`secret`]); the
//! T-SQL session on `mssql-tds` ([`sql`]); and what they print ([`output`],
//! [`trace`]) and how they fail ([`error`]).

pub mod config;
pub mod error;
pub mod output;
pub mod secret;
pub mod sql;
pub mod trace;
