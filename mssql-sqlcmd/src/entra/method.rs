// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The `--authentication-method` values this module acquires a token for.
//!
//! The names and what each takes are go-sqlcmd's, which is the reference for
//! them. Methods that classic sqlcmd's ODBC driver already provides
//! (`ActiveDirectoryInteractive`, `ActiveDirectoryPassword`, ...) are not here.

/// An `--authentication-method` this module acquires a token for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// Tries the credentials a developer or a service is likely to have, in turn.
    Default,
    /// A service principal's client secret.
    ServicePrincipal,
    /// The signed-in Azure CLI (`az`).
    AzCli,
    /// The signed-in Azure Developer CLI (`azd`).
    AzureDeveloperCli,
    /// A Kubernetes workload identity (a federated token file).
    WorkloadIdentity,
    /// A signed client assertion for a service principal.
    ClientAssertion,
    /// An Azure Pipelines service connection.
    AzurePipelines,
    /// A credential described by the `AZURE_*` environment variables.
    Environment,
}

impl Method {
    /// Every method, in the order they are listed in messages.
    pub const ALL: [Method; 8] = [
        Method::Default,
        Method::ServicePrincipal,
        Method::AzCli,
        Method::AzureDeveloperCli,
        Method::WorkloadIdentity,
        Method::ClientAssertion,
        Method::AzurePipelines,
        Method::Environment,
    ];

    /// The name go-sqlcmd gives the method.
    pub fn name(self) -> &'static str {
        match self {
            Method::Default => "ActiveDirectoryDefault",
            Method::ServicePrincipal => "ActiveDirectoryServicePrincipal",
            Method::AzCli => "ActiveDirectoryAzCli",
            Method::AzureDeveloperCli => "ActiveDirectoryAzureDeveloperCli",
            Method::WorkloadIdentity => "ActiveDirectoryWorkloadIdentity",
            Method::ClientAssertion => "ActiveDirectoryClientAssertion",
            Method::AzurePipelines => "ActiveDirectoryAzurePipelines",
            Method::Environment => "ActiveDirectoryEnvironment",
        }
    }

    /// The method a name stands for, in any case. `ActiveDirectoryApplication`
    /// is another name for the service principal method.
    pub fn parse(name: &str) -> Option<Method> {
        if name.eq_ignore_ascii_case("ActiveDirectoryApplication") {
            return Some(Method::ServicePrincipal);
        }
        Method::ALL
            .into_iter()
            .find(|method| method.name().eq_ignore_ascii_case(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_method_is_found_by_its_name_in_any_case() {
        for method in Method::ALL {
            assert_eq!(Method::parse(method.name()), Some(method));
            assert_eq!(
                Method::parse(&method.name().to_ascii_uppercase()),
                Some(method)
            );
            assert_eq!(
                Method::parse(&method.name().to_ascii_lowercase()),
                Some(method)
            );
        }
    }

    #[test]
    fn the_application_name_is_the_service_principal() {
        assert_eq!(
            Method::parse("ActiveDirectoryApplication"),
            Some(Method::ServicePrincipal)
        );
    }

    #[test]
    fn other_names_are_not_methods_of_this_module() {
        for name in [
            "",
            "ActiveDirectory",
            "ActiveDirectoryInteractive",
            "ActiveDirectoryPassword",
            "SqlPassword",
            "Default",
        ] {
            assert_eq!(Method::parse(name), None, "{name}");
        }
    }
}
