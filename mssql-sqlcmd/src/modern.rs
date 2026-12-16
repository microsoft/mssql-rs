// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The modern commands: `create`, `start`, `stop` and `delete`, the commands
//! go-sqlcmd has that make and manage SQL Server containers.
//!
//! They keep their state in the sqlconfig file ([`config`]) in go-sqlcmd's
//! format, so the two tools can manage each other's containers.

pub mod config;
pub mod secret;
