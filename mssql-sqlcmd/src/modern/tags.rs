// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `sqlcmd create mssql get-tags`: the versions of SQL Server there are
//! images of.

use super::error::CommandError;
use super::output::Output;
use crate::container::registry;

const REGISTRY: &str = "https://mcr.microsoft.com";
const REPOSITORY: &str = "mssql/server";

/// Prints the tags of the SQL Server image, one per line, as a YAML list.
pub fn get_tags(out: &mut Output) -> Result<(), CommandError> {
    let tags = registry::list_tags(REGISTRY, REPOSITORY)?;
    let text =
        serde_norway::to_string(&tags).map_err(|error| CommandError::new(error.to_string()))?;
    out.line(&text);
    Ok(())
}
