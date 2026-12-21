// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Server-side `[MC-SMP]` engine for `mssql-mock-tds`.

pub(crate) mod codec;
mod dispatch;
pub(crate) mod engine;
#[cfg(test)]
mod tests;
