// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! UserAgent V2 application IDs from msodbcsql.h. Unregistered `u16` IDs are valid.

/// No registered application was specified.
pub const SQL_REGISTERED_APPLICATION_UNKNOWN: u16 = 0x0000;
/// Python.
pub const SQL_REGISTERED_APPLICATION_PYTHON: u16 = 0x0001;
/// PHP.
pub const SQL_REGISTERED_APPLICATION_PHP: u16 = 0x0002;
/// Django on Python.
pub const SQL_REGISTERED_APPLICATION_PYTHON_DJANGO: u16 = 0x0003;
/// SQL Server command-line utility.
pub const SQL_REGISTERED_APPLICATION_SQLCMD: u16 = 0x0004;
/// Bulk copy utility.
pub const SQL_REGISTERED_APPLICATION_BCP: u16 = 0x0005;
/// SQLAlchemy on Python.
pub const SQL_REGISTERED_APPLICATION_PYTHON_SQLALCHEMY: u16 = 0x0006;
/// SQL Server Configuration Manager.
pub const SQL_REGISTERED_APPLICATION_SSCM: u16 = 0x0007;
/// Microsoft Dynamics.
pub const SQL_REGISTERED_APPLICATION_DYNAMICS: u16 = 0x0008;
/// Legacy SQL Server ODBC driver.
pub const SQL_REGISTERED_APPLICATION_SQLSRV32: u16 = 0x0009;
