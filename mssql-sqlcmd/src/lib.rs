// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! sqlcmd components written in Rust.
//!
//! Native sqlcmd links this crate as a static library and calls it through the
//! C ABI in [`ffi`]. Native sqlcmd still parses the command line, connects and
//! runs the batches; this crate does only the work handed to it.
//!
//! - [`formatter`] renders results in a structured format. JSON
//!   (`--format json`) is the first one.
//! - [`diagnostics`] checks a connection stage by stage for
//!   `sqlcmd diagnose`, and reports it as text or JSON. It connects with
//!   `mssql-tds`, which is 64-bit only, so 32-bit builds leave it out.
//! - [`entra`] acquires Microsoft Entra access tokens for `--authentication-method`
//!   from the Azure SDK's credentials, for native sqlcmd to hand to its driver.
//! - [`telemetry`] exports one privacy-safe Application Insights usage event per
//!   run, built from [`caller`], [`device_id`] and [`server_info`].
//! - On Linux, `openssl_runtime` loads OpenSSL when it is first used instead
//!   of linking it, so native sqlcmd runs with OpenSSL 1.1, 3 or 4.

pub mod caller;
pub mod device_id;
#[cfg(target_pointer_width = "64")]
pub mod diagnostics;
#[cfg(target_pointer_width = "64")]
pub mod entra;
pub mod ffi;
pub mod formatter;
pub mod i18n;
mod ingestion;
#[cfg(all(target_pointer_width = "64", target_os = "linux"))]
mod openssl_runtime;
pub mod server_info;
pub mod telemetry;
