// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use mssql_tds::connection::client_context::TdsAuthenticationMethod;

use crate::api::odbc_types::{
    SQL_AU_AD_INTEGRATED, SQL_AU_AD_INTERACTIVE, SQL_AU_AD_MSI, SQL_AU_AD_PASSWORD, SQL_AU_AD_SPA,
    SQL_AU_NONE, SQL_AU_PASSWORD,
};

const AUTHENTICATION_ATTRIBUTES: &[(u32, &str)] = &[
    (SQL_AU_PASSWORD, "SqlPassword"),
    (SQL_AU_AD_INTEGRATED, "ActiveDirectoryIntegrated"),
    (SQL_AU_AD_PASSWORD, "ActiveDirectoryPassword"),
    (SQL_AU_AD_INTERACTIVE, "ActiveDirectoryInteractive"),
    (SQL_AU_AD_MSI, "ActiveDirectoryMSI"),
    (SQL_AU_AD_SPA, "ActiveDirectoryServicePrincipal"),
];

pub(crate) fn keyword_from_auth_attribute(value: u32) -> Option<&'static str> {
    AUTHENTICATION_ATTRIBUTES
        .iter()
        .find_map(|&(code, keyword)| (code == value).then_some(keyword))
}

/// Reports a native `SQL_AU_*` mode, not the negotiated authentication method.
/// Keywords without a native attribute code report `SQL_AU_NONE`.
pub(crate) fn auth_attribute_from_keyword(keyword: Option<&str>) -> u32 {
    let Some(keyword) = keyword else {
        return SQL_AU_NONE;
    };
    if keyword.eq_ignore_ascii_case("ActiveDirectoryManagedIdentity") {
        return SQL_AU_AD_MSI;
    }
    AUTHENTICATION_ATTRIBUTES
        .iter()
        .find_map(|&(code, canonical)| keyword.eq_ignore_ascii_case(canonical).then_some(code))
        .unwrap_or(SQL_AU_NONE)
}

/// Maps an ODBC connection-string `Authentication=` value to a [`TdsAuthenticationMethod`].
///
/// Case-insensitive. Returns `None` for unrecognized or empty values.
/// `SqlPassword` collapses to `Password` (same Login7 on the wire).
/// `ActiveDirectoryMSI` and `ActiveDirectoryManagedIdentity` both collapse to the
/// canonical `ActiveDirectoryManagedIdentity` method.
pub fn auth_method_from_keyword(value: &str) -> Option<TdsAuthenticationMethod> {
    match value.to_lowercase().as_str() {
        "sqlpassword" => Some(TdsAuthenticationMethod::Password),
        "activedirectoryintegrated" => Some(TdsAuthenticationMethod::ActiveDirectoryIntegrated),
        "activedirectorypassword" => Some(TdsAuthenticationMethod::ActiveDirectoryPassword),
        "activedirectoryinteractive" => Some(TdsAuthenticationMethod::ActiveDirectoryInteractive),
        // The classic C++ msodbcsql driver exposes only ActiveDirectoryMSI (dlgattr.h);
        // it resolves to the canonical ManagedIdentity method (mssql-tds has no separate
        // MSI workflow). #46177. We additionally accept ActiveDirectoryManagedIdentity as a
        // deliberate exceed-parity alias, matching MS Learn docs and sibling drivers
        // (JDBC/.NET/go-sqlcmd); msodbcsql and mssql-python accept only the MSI spelling. #46066
        "activedirectorymsi" | "activedirectorymanagedidentity" => {
            Some(TdsAuthenticationMethod::ActiveDirectoryManagedIdentity)
        }
        "activedirectoryserviceprincipal" => {
            Some(TdsAuthenticationMethod::ActiveDirectoryServicePrincipal)
        }
        "activedirectorydefault" => Some(TdsAuthenticationMethod::ActiveDirectoryDefault),
        "activedirectorydevicecodeflow" => {
            Some(TdsAuthenticationMethod::ActiveDirectoryDeviceCodeFlow)
        }
        "activedirectoryworkloadidentity" => {
            Some(TdsAuthenticationMethod::ActiveDirectoryWorkloadIdentity)
        }
        _ => None,
    }
}

/// Returns `true` if `value` is a recognized ODBC `Authentication=` keyword (case-insensitive).
/// An empty string is considered recognized (intentional reset).
pub fn is_recognized_keyword(value: &str) -> bool {
    value.is_empty() || auth_method_from_keyword(value).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognized_keywords_case_insensitive() {
        assert!(is_recognized_keyword("SqlPassword"));
        assert!(is_recognized_keyword("SQLPASSWORD"));
        assert!(is_recognized_keyword("sqlpassword"));
        assert!(is_recognized_keyword("ActiveDirectoryIntegrated"));
        assert!(is_recognized_keyword("activedirectoryintegrated"));
        assert!(is_recognized_keyword(""));
    }

    #[test]
    fn unrecognized_keyword() {
        assert!(!is_recognized_keyword("NotARealAuth"));
        assert!(!is_recognized_keyword("Sql Password"));
    }

    #[test]
    fn sqlpassword_collapses_to_password() {
        assert_eq!(
            auth_method_from_keyword("SqlPassword"),
            Some(TdsAuthenticationMethod::Password)
        );
    }

    #[test]
    fn empty_returns_none() {
        assert_eq!(auth_method_from_keyword(""), None);
    }

    #[test]
    fn msi_collapses_to_managed_identity() {
        // msodbcsql exposes only the ActiveDirectoryMSI keyword; it maps to the
        // canonical ManagedIdentity method (no separate MSI workflow in mssql-tds).
        assert_eq!(
            auth_method_from_keyword("ActiveDirectoryMSI"),
            Some(TdsAuthenticationMethod::ActiveDirectoryManagedIdentity)
        );
    }

    #[test]
    fn managed_identity_alias_maps_to_managed_identity() {
        // Exceed-parity alias (#46066): msodbcsql accepts only ActiveDirectoryMSI, but we
        // also accept ActiveDirectoryManagedIdentity to match MS docs and sibling drivers.
        assert_eq!(
            auth_method_from_keyword("ActiveDirectoryManagedIdentity"),
            Some(TdsAuthenticationMethod::ActiveDirectoryManagedIdentity)
        );
    }
}
