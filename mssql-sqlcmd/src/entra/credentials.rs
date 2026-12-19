// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Builds the Azure SDK credential for a method, from what go-sqlcmd gives that
//! method: the user name (`client id[@tenant id]`), the password, and the
//! environment variables the SDK's own credentials read.

use std::path::PathBuf;
use std::sync::Arc;

use azure_core::credentials::{Secret, TokenCredential};
use azure_core::http::ClientMethodOptions;
use azure_identity::{
    AzureCliCredential, AzureCliCredentialOptions, AzureDeveloperCliCredential,
    AzureDeveloperCliCredentialOptions, AzurePipelinesCredential, ClientAssertion,
    ClientAssertionCredential, ClientSecretCredential, Executor, ManagedIdentityCredential,
    WorkloadIdentityCredential, WorkloadIdentityCredentialOptions,
};

use super::chain::{Chain, Link};
use super::error::EntraError;
use super::inputs::{Env, Inputs, split_client_and_tenant};
use super::method::Method;

const TENANT_ID: &str = "AZURE_TENANT_ID";
const CLIENT_ID: &str = "AZURE_CLIENT_ID";
const CLIENT_SECRET: &str = "AZURE_CLIENT_SECRET";
const CLIENT_CERTIFICATE_PATH: &str = "AZURE_CLIENT_CERTIFICATE_PATH";
const FEDERATED_TOKEN_FILE: &str = "AZURE_FEDERATED_TOKEN_FILE";
const USERNAME: &str = "AZURE_USERNAME";
const PIPELINES_CLIENT_ID: &str = "AZURESUBSCRIPTION_CLIENT_ID";
const PIPELINES_TENANT_ID: &str = "AZURESUBSCRIPTION_TENANT_ID";
const PIPELINES_SERVICE_CONNECTION_ID: &str = "AZURESUBSCRIPTION_SERVICE_CONNECTION_ID";
const PIPELINES_SYSTEM_ACCESS_TOKEN: &str = "SYSTEM_ACCESSTOKEN";

/// What the credentials that run a program (`az`, `azd`) run it with.
pub type Programs = Option<Arc<dyn Executor>>;

/// The credential `method` stands for, built from `inputs` and `env`.
pub fn build(
    method: Method,
    inputs: &Inputs,
    env: &dyn Env,
    programs: &Programs,
) -> Result<Arc<dyn TokenCredential>, EntraError> {
    match method {
        Method::Default => Ok(default_chain(env, programs)),
        Method::ServicePrincipal => service_principal(inputs, env),
        Method::AzCli => azure_cli(programs),
        Method::AzureDeveloperCli => azure_developer_cli(programs),
        Method::WorkloadIdentity => workload_identity(inputs, env),
        Method::ClientAssertion => client_assertion(inputs, env),
        Method::AzurePipelines => azure_pipelines(inputs, env),
        Method::Environment => environment(env),
    }
}

fn credential_error(error: azure_core::Error) -> EntraError {
    EntraError::Credential(error.to_string())
}

fn client_and_tenant(
    method: Method,
    inputs: &Inputs,
    env: &dyn Env,
    tenant_variable: &'static str,
) -> Result<(String, String), EntraError> {
    let (client, tenant) = split_client_and_tenant(&inputs.user);
    if client.is_empty() {
        return Err(EntraError::MissingClientId(method));
    }
    let tenant = if tenant.is_empty() {
        env.var(tenant_variable)
            .ok_or(EntraError::MissingTenantId {
                method,
                variable: tenant_variable,
            })?
    } else {
        tenant.to_string()
    };
    Ok((client.to_string(), tenant))
}

fn service_principal(
    inputs: &Inputs,
    env: &dyn Env,
) -> Result<Arc<dyn TokenCredential>, EntraError> {
    let method = Method::ServicePrincipal;
    let (client, tenant) = client_and_tenant(method, inputs, env, TENANT_ID)?;
    // go-sqlcmd signs in with the certificate when this is set.
    if env.var(CLIENT_CERTIFICATE_PATH).is_some() {
        return Err(EntraError::Unsupported {
            what: "A client certificate (AZURE_CLIENT_CERTIFICATE_PATH)",
        });
    }
    if inputs.password.is_empty() {
        return Err(EntraError::MissingSecret {
            method,
            what: "the client secret as the password",
        });
    }
    let credential =
        ClientSecretCredential::new(&tenant, client, Secret::from(inputs.password.clone()), None)
            .map_err(credential_error)?;
    Ok(credential)
}

/// A client assertion that is the same every time.
#[derive(Clone)]
struct StaticAssertion(String);

impl std::fmt::Debug for StaticAssertion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StaticAssertion(<hidden>)")
    }
}

#[async_trait::async_trait]
impl ClientAssertion for StaticAssertion {
    async fn secret(
        &self,
        _options: Option<ClientMethodOptions<'_>>,
    ) -> azure_core::Result<String> {
        Ok(self.0.clone())
    }
}

fn client_assertion(
    inputs: &Inputs,
    env: &dyn Env,
) -> Result<Arc<dyn TokenCredential>, EntraError> {
    let method = Method::ClientAssertion;
    let (client, tenant) = client_and_tenant(method, inputs, env, TENANT_ID)?;
    if inputs.password.is_empty() {
        return Err(EntraError::MissingSecret {
            method,
            what: "the client assertion as the password",
        });
    }
    let credential = ClientAssertionCredential::new(
        tenant,
        client,
        StaticAssertion(inputs.password.clone()),
        None,
    )
    .map_err(credential_error)?;
    Ok(credential)
}

fn azure_pipelines(inputs: &Inputs, env: &dyn Env) -> Result<Arc<dyn TokenCredential>, EntraError> {
    let method = Method::AzurePipelines;
    let (client, tenant) = split_client_and_tenant(&inputs.user);
    let client = Some(client)
        .filter(|client| !client.is_empty())
        .map(str::to_string)
        .or_else(|| env.var(PIPELINES_CLIENT_ID))
        .ok_or(EntraError::MissingClientId(method))?;
    let tenant = Some(tenant)
        .filter(|tenant| !tenant.is_empty())
        .map(str::to_string)
        .or_else(|| env.var(PIPELINES_TENANT_ID))
        .ok_or(EntraError::MissingTenantId {
            method,
            variable: PIPELINES_TENANT_ID,
        })?;
    let connection =
        env.var(PIPELINES_SERVICE_CONNECTION_ID)
            .ok_or(EntraError::MissingVariable {
                method,
                variable: PIPELINES_SERVICE_CONNECTION_ID,
            })?;
    let system_token =
        env.var(PIPELINES_SYSTEM_ACCESS_TOKEN)
            .ok_or(EntraError::MissingVariable {
                method,
                variable: PIPELINES_SYSTEM_ACCESS_TOKEN,
            })?;
    let credential = AzurePipelinesCredential::new(
        tenant,
        client,
        &connection,
        Secret::from(system_token),
        None,
    )
    .map_err(credential_error)?;
    Ok(credential)
}

fn workload_identity(
    inputs: &Inputs,
    env: &dyn Env,
) -> Result<Arc<dyn TokenCredential>, EntraError> {
    let method = Method::WorkloadIdentity;
    let (client, tenant) = split_client_and_tenant(&inputs.user);
    let client = Some(client)
        .filter(|client| !client.is_empty())
        .map(str::to_string)
        .or_else(|| env.var(CLIENT_ID))
        .ok_or(EntraError::MissingClientId(method))?;
    let tenant = Some(tenant)
        .filter(|tenant| !tenant.is_empty())
        .map(str::to_string)
        .or_else(|| env.var(TENANT_ID))
        .ok_or(EntraError::MissingTenantId {
            method,
            variable: TENANT_ID,
        })?;
    let token_file = env
        .var(FEDERATED_TOKEN_FILE)
        .ok_or(EntraError::MissingVariable {
            method,
            variable: FEDERATED_TOKEN_FILE,
        })?;
    let options = WorkloadIdentityCredentialOptions {
        client_id: Some(client),
        tenant_id: Some(tenant),
        token_file_path: Some(PathBuf::from(token_file)),
        ..Default::default()
    };
    let credential = WorkloadIdentityCredential::new(Some(options)).map_err(credential_error)?;
    Ok(credential)
}

fn azure_cli(programs: &Programs) -> Result<Arc<dyn TokenCredential>, EntraError> {
    let options = AzureCliCredentialOptions {
        executor: programs.clone(),
        ..Default::default()
    };
    let credential = AzureCliCredential::new(Some(options)).map_err(credential_error)?;
    Ok(credential)
}

fn azure_developer_cli(programs: &Programs) -> Result<Arc<dyn TokenCredential>, EntraError> {
    let options = AzureDeveloperCliCredentialOptions {
        executor: programs.clone(),
        ..Default::default()
    };
    let credential = AzureDeveloperCliCredential::new(Some(options)).map_err(credential_error)?;
    Ok(credential)
}

/// The credential the `AZURE_TENANT_ID`, `AZURE_CLIENT_ID` and
/// `AZURE_CLIENT_SECRET` variables describe.
fn environment(env: &dyn Env) -> Result<Arc<dyn TokenCredential>, EntraError> {
    let method = Method::Environment;
    let tenant = env.var(TENANT_ID).ok_or(EntraError::MissingVariable {
        method,
        variable: TENANT_ID,
    })?;
    let client = env.var(CLIENT_ID).ok_or(EntraError::MissingVariable {
        method,
        variable: CLIENT_ID,
    })?;
    if let Some(secret) = env.var(CLIENT_SECRET) {
        let credential = ClientSecretCredential::new(&tenant, client, Secret::from(secret), None)
            .map_err(credential_error)?;
        return Ok(credential);
    }
    if env.var(CLIENT_CERTIFICATE_PATH).is_some() {
        return Err(EntraError::Unsupported {
            what: "A client certificate (AZURE_CLIENT_CERTIFICATE_PATH)",
        });
    }
    if env.var(USERNAME).is_some() {
        return Err(EntraError::Unsupported {
            what: "A user name and password (AZURE_USERNAME)",
        });
    }
    Err(EntraError::MissingVariable {
        method,
        variable: CLIENT_SECRET,
    })
}

/// The credentials a developer or a service is likely to have, tried in this
/// order: the environment's, a workload identity, a managed identity, the Azure
/// CLI and the Azure Developer CLI.
///
/// go's chain also tries Visual Studio, Visual Studio Code and Azure
/// PowerShell, which this one does not.
fn default_chain(env: &dyn Env, programs: &Programs) -> Arc<dyn TokenCredential> {
    Arc::new(default_links(env, programs))
}

fn default_links(env: &dyn Env, programs: &Programs) -> Chain {
    let link = |name: &'static str, built: Result<Arc<dyn TokenCredential>, EntraError>| Link {
        name,
        credential: built.map_err(|error| error.to_string()),
    };
    let none = Inputs::default();
    Chain::new(
        "DefaultAzureCredential",
        vec![
            link("EnvironmentCredential", environment(env)),
            link("WorkloadIdentityCredential", workload_identity(&none, env)),
            link(
                "ManagedIdentityCredential",
                ManagedIdentityCredential::new(None)
                    .map(|credential| credential as Arc<dyn TokenCredential>)
                    .map_err(credential_error),
            ),
            link("AzureCLICredential", azure_cli(programs)),
            link("AzureDeveloperCLICredential", azure_developer_cli(programs)),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::super::inputs::tests::FakeEnv;
    use super::*;

    #[test]
    fn the_default_chain_tries_the_credentials_in_go_sqlcmds_order() {
        let chain = default_links(&FakeEnv::default(), &None);
        let names: Vec<&str> = chain.links().iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "EnvironmentCredential",
                "WorkloadIdentityCredential",
                "ManagedIdentityCredential",
                "AzureCLICredential",
                "AzureDeveloperCLICredential",
            ]
        );
    }

    #[test]
    fn the_credentials_the_environment_does_not_set_up_are_unavailable() {
        let chain = default_links(&FakeEnv::default(), &None);
        let usable: Vec<bool> = chain.links().iter().map(|(_, usable)| *usable).collect();
        // Environment and workload identity need variables; the rest need none.
        assert_eq!(usable[..2], [false, false]);
        assert!(usable[3..].iter().all(|usable| *usable));

        let env = FakeEnv::with(&[
            ("AZURE_TENANT_ID", "00000000-0000-0000-0000-000000000000"),
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_CLIENT_SECRET", "secret"),
        ]);
        let chain = default_links(&env, &None);
        assert!(chain.links()[0].1, "the environment credential is set up");
    }
}
