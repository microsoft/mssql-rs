// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Private pooled-connection preparation shared by keying and physical opening.
//! Stable authentication uses trusted configuration; unknown identity is keyed
//! only from one already-resolved opaque token without inspecting its contents.

use std::{fmt, sync::OnceLock, time::Duration};

use mssql_tds::{
    connection::client_context::{
        ClientContext, ColumnEncryptionSetting, IPAddressPreference, TdsAuthenticationMethod,
        VectorVersion,
    },
    core::EncryptionSetting,
    message::login_options::ApplicationIntent,
    security::{IntegratedIdentity, fill_random, hmac_sha256},
};
use pyo3::{
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
    types::{PyBool, PyDict, PyString},
};

use crate::{
    async_errors::map_pool_error,
    connection::PyCoreConnection,
    pool::{
        auth::validate_tenant,
        connection::{
            AuthBinding, ConnectSpec, PoolKey, ResolvedAccessToken, TokenExpiry, TokenValidity,
        },
    },
};

// These are the outputs of Python's existing connection-string adaptation, not
// a second connection-string grammar. Keep unknown fields fail-closed.
const STRING_OPTIONS: &[&str] = &[
    "server",
    "user_name",
    "password",
    "database",
    "application_name",
    "authentication",
    "trusted_connection",
    "encryption",
    "trust_server_certificate",
    "host_name_in_certificate",
    "server_certificate",
    "server_spn",
    "multi_subnet_failover",
    "application_intent",
    "ip_address_preference",
];
const INTEGER_OPTIONS: &[&str] = &[
    "packet_size",
    "connect_retry_count",
    "connect_retry_interval",
    "keep_alive",
    "keep_alive_interval",
    "connect_timeout",
];

static PROCESS_KEY: OnceLock<Result<[u8; 32], &'static str>> = OnceLock::new();

/// Key and physical-open specification derived together from one frozen context.
pub(crate) struct PreparedSqlConnection {
    key: PoolKey,
    spec: ConnectSpec,
}

impl fmt::Debug for PreparedSqlConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PreparedSqlConnection([REDACTED])")
    }
}

impl PreparedSqlConnection {
    pub(crate) fn into_parts(self) -> (PoolKey, ConnectSpec) {
        (self.key, self.spec)
    }
}

fn invalid_options() -> PyErr {
    PyValueError::new_err("Invalid or unsupported pooled connection options")
}

/// The pooled authentication modes that can establish a binding before lookup.
enum PooledAuth {
    SqlPassword,
    SystemAssignedIdentity {
        tenant: String,
        principal_id: String,
    },
    /// The built-in selector is immutable configuration; it cannot switch accounts.
    UserAssignedIdentity {
        tenant: String,
    },
    ServicePrincipal {
        tenant: String,
    },
    /// The OS identity (Windows SID and logon session, or Kerberos principal
    /// and credential cache) read before lookup; each login is bound to it.
    Integrated(IntegratedIdentity),
}

/// A validated integrated-authentication context whose key waits for the
/// caller's identity, which may have to be read off the event loop.
pub(crate) struct PendingIntegrated {
    context: ClientContext,
}

impl fmt::Debug for PendingIntegrated {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PendingIntegrated([REDACTED])")
    }
}

impl PendingIntegrated {
    /// Keys the connection by `identity`; needs no Python state.
    pub(crate) fn bind(self, identity: IntegratedIdentity) -> PyResult<PreparedSqlConnection> {
        if identity.principal().is_empty()
            || identity.principal().contains('\0')
            || identity.credential_cache().contains('\0')
        {
            return Err(invalid_options());
        }
        fingerprint(
            self.context,
            PooledAuth::Integrated(identity),
            process_key()?,
        )
    }
}

/// Validates `Trusted_Connection=Yes` options. Supplied UID and PWD are ignored,
/// as ODBC ignores them, and never reach the key.
pub(crate) fn prepare_integrated_connection(
    options: &Bound<'_, PyDict>,
) -> PyResult<PendingIntegrated> {
    let options = validate_options(options)?;
    let mut context =
        PyCoreConnection::dict_to_client_context(&options).map_err(|_| invalid_options())?;
    if context.tds_authentication_method != TdsAuthenticationMethod::SSPI
        || !context.user_name.is_empty()
        || !context.password.is_empty()
        || context.access_token.is_some()
    {
        return Err(invalid_options());
    }
    context
        .prepare_for_connect()
        .map_err(|_| invalid_options())?;
    Ok(PendingIntegrated { context })
}

/// Consumes Python-adapted options, never customer-supplied pool fingerprints.
#[cfg(test)]
pub(crate) fn prepare_sql_connection(
    options: &Bound<'_, PyDict>,
) -> PyResult<PreparedSqlConnection> {
    prepare_connection(options, None, None, None)
}

/// Consumes Python-adapted options, never customer-supplied pool fingerprints.
/// Tenant and system-principal inputs are trusted caller configuration.
/// Server-supplied FEDAUTHINFO only arrives after lookup and is validated
/// against the selected tenant.
pub(crate) fn prepare_connection(
    options: &Bound<'_, PyDict>,
    entra_tenant: Option<&str>,
    managed_identity_tenant: Option<&str>,
    managed_identity_principal_id: Option<&str>,
) -> PyResult<PreparedSqlConnection> {
    let options = validate_options(options)?;
    let trusted_tenant = match (entra_tenant, managed_identity_tenant) {
        (Some(_), Some(_)) => return Err(invalid_options()),
        (Some(tenant), None) => Some((tenant, false)),
        (None, Some(tenant)) => Some((tenant, true)),
        (None, None) => None,
    };
    let has_supplied_password = options
        .get_item("password")?
        .map(|value| value.extract::<String>())
        .transpose()?
        .is_some_and(|password| !password.is_empty());
    let mut context =
        PyCoreConnection::dict_to_client_context(&options).map_err(|_| invalid_options())?;
    let auth = match (
        &context.tds_authentication_method,
        trusted_tenant,
        managed_identity_principal_id,
    ) {
        (TdsAuthenticationMethod::Password, None, None) => PooledAuth::SqlPassword,
        (
            TdsAuthenticationMethod::ActiveDirectoryMSI
            | TdsAuthenticationMethod::ActiveDirectoryManagedIdentity,
            Some((tenant, _)),
            principal_id,
        ) => {
            if has_supplied_password {
                return Err(invalid_options());
            }
            validate_tenant(tenant).map_err(|_| invalid_options())?;
            let auth = if context.user_name.is_empty() {
                let principal_id = normalize_uuid(principal_id.ok_or_else(invalid_options)?)?;
                PooledAuth::SystemAssignedIdentity {
                    tenant: tenant.to_ascii_lowercase(),
                    principal_id,
                }
            } else {
                if principal_id.is_some() {
                    return Err(invalid_options());
                }
                context.user_name = normalize_uuid(&context.user_name)?;
                PooledAuth::UserAssignedIdentity {
                    tenant: tenant.to_ascii_lowercase(),
                }
            };
            context.tds_authentication_method =
                TdsAuthenticationMethod::ActiveDirectoryManagedIdentity;
            auth
        }
        (TdsAuthenticationMethod::ActiveDirectoryServicePrincipal, Some((tenant, false)), None) => {
            validate_tenant(tenant).map_err(|_| invalid_options())?;
            context.user_name = normalize_uuid(&context.user_name)?;
            PooledAuth::ServicePrincipal {
                tenant: tenant.to_ascii_lowercase(),
            }
        }
        _ => return Err(invalid_options()),
    };
    context
        .prepare_for_connect()
        .map_err(|_| invalid_options())?;
    fingerprint(context, auth, process_key()?)
}

fn process_key() -> PyResult<&'static [u8; 32]> {
    PROCESS_KEY
        .get_or_init(|| {
            let mut secret = [0; 32];
            fill_random(&mut secret)
                .map(|()| secret)
                .map_err(|_| "Cannot initialize the private connection fingerprint key")
        })
        .as_ref()
        .map_err(|message| PyRuntimeError::new_err(*message))
}

/// Validates Python-adapted options for a caller-owned token provider before
/// the provider is awaited. The returned context is unprepared; the resolved
/// token is installed and the context finalized by
/// [`prepare_exact_token_connection`], which repeats every check.
pub(crate) fn prepare_exact_token_context(options: &Bound<'_, PyDict>) -> PyResult<ClientContext> {
    let options = validate_options(options)?;
    let context =
        PyCoreConnection::dict_to_client_context(&options).map_err(|_| invalid_options())?;
    // The provider is the only authentication source; adapted SQL-password
    // defaults with no principal are the sole accepted shape.
    if context.tds_authentication_method != TdsAuthenticationMethod::Password {
        return Err(invalid_options());
    }
    validate_exact_token_context(&context)?;
    context
        .clone()
        .prepare_for_connect()
        .map_err(|_| invalid_options())?;
    Ok(context)
}

fn validate_exact_token_context(context: &ClientContext) -> PyResult<()> {
    if !context.attach_db_file.is_empty()
        || context.access_token.is_some()
        || !context.auth_method_map.is_empty()
        || context.column_encryption_setting != ColumnEncryptionSetting::Disabled
        || context.enlist
        || context.entra_integrated_sspi_fallback
        || context.mars_enabled
        || !context.new_password.is_empty()
        || context.pooling
        || context.replication
        || context.requested_data_classification_version.is_some()
        || context.security_context_provider.is_some()
        || context.user_instance
        || context.vector_version != VectorVersion::V2
        || !context.user_name.is_empty()
        || !context.password.is_empty()
        || !context.change_password.is_empty()
        || context.connect_retry_count != 0
    {
        return Err(invalid_options());
    }
    Ok(())
}

/// Finalizes one pre-resolved token into the only spec a physical miss may use.
pub(crate) fn prepare_exact_token_connection(
    mut context: ClientContext,
    token: ResolvedAccessToken,
    margin: Duration,
) -> PyResult<PreparedSqlConnection> {
    validate_exact_token_context(&context)?;
    context.tds_authentication_method = TdsAuthenticationMethod::AccessToken;
    context
        .prepare_for_connect()
        .map_err(|_| invalid_options())?;
    fingerprint_exact_token(context, token, margin, process_key()?)
}

fn normalize_uuid(value: &str) -> PyResult<String> {
    uuid::Uuid::try_parse(value)
        .ok()
        .filter(|value| !value.is_nil())
        .map(|value| value.hyphenated().to_string())
        .ok_or_else(invalid_options)
}

fn validate_options<'py>(options: &Bound<'py, PyDict>) -> PyResult<Bound<'py, PyDict>> {
    for (key, value) in options.iter() {
        let key = key.extract::<String>().map_err(|_| invalid_options())?;
        if STRING_OPTIONS.contains(&key.as_str()) {
            if !value.is_instance_of::<PyString>() {
                return Err(invalid_options());
            }
        } else if INTEGER_OPTIONS.contains(&key.as_str()) {
            if value.is_instance_of::<PyBool>() || value.extract::<u32>().is_err() {
                return Err(invalid_options());
            }
        } else {
            return Err(invalid_options());
        }
    }
    let server = options
        .get_item("server")?
        .ok_or_else(invalid_options)?
        .extract::<String>()
        .map_err(|_| invalid_options())?;
    if server.is_empty() {
        return Err(invalid_options());
    }
    for field in STRING_OPTIONS {
        if let Some(value) = options.get_item(*field)? {
            let value = value.extract::<String>().map_err(|_| invalid_options())?;
            if value.contains('\0') {
                return Err(invalid_options());
            }
        }
    }
    for (field, minimum, maximum) in [
        ("connect_retry_count", 0, 255),
        ("connect_retry_interval", 1, 60),
    ] {
        if let Some(value) = options.get_item(field)? {
            let value = value.extract::<u32>()?;
            if !(minimum..=maximum).contains(&value) {
                return Err(invalid_options());
            }
        }
    }

    let normalized = options.copy()?;
    // Rust ODBC treats zero as unspecified and otherwise clamps packet size.
    let packet_size = options
        .get_item("packet_size")?
        .map(|value| value.extract::<u32>())
        .transpose()?
        .filter(|value| *value != 0)
        .map(|value| value.clamp(512, 32768))
        .unwrap_or_else(|| u32::from(ClientContext::default().packet_size));
    normalized.set_item("packet_size", packet_size)?;

    if let Some(value) = options.get_item("ip_address_preference")? {
        let value = value.extract::<String>()?;
        if !["ipv4first", "ipv6first", "useplatformdefault"]
            .iter()
            .any(|accepted| value.eq_ignore_ascii_case(accepted))
        {
            normalized.set_item("ip_address_preference", "IPv4First")?;
        }
    }
    if let Some(value) = options.get_item("encryption")? {
        let value = value.extract::<String>()?;
        if !["yes", "mandatory", "no", "optional", "strict"]
            .iter()
            .any(|accepted| value.eq_ignore_ascii_case(accepted))
        {
            return Err(invalid_options());
        }
    }
    Ok(normalized)
}

fn fingerprint(
    mut context: ClientContext,
    auth: PooledAuth,
    secret: &[u8; 32],
) -> PyResult<PreparedSqlConnection> {
    let (auth_mode, tenant, principal_id) = match &auth {
        PooledAuth::SqlPassword => ("sql-password", None, None),
        PooledAuth::SystemAssignedIdentity {
            tenant,
            principal_id,
        } => (
            "system-assigned-managed-identity",
            Some(tenant.as_str()),
            Some(principal_id.as_str()),
        ),
        PooledAuth::UserAssignedIdentity { tenant } => (
            "user-assigned-managed-identity",
            Some(tenant.as_str()),
            None,
        ),
        PooledAuth::ServicePrincipal { tenant } => (
            "client-secret-service-principal",
            Some(tenant.as_str()),
            None,
        ),
        PooledAuth::Integrated(identity) => ("integrated", None, Some(identity.principal())),
    };
    let mut client_secret = matches!(&auth, PooledAuth::ServicePrincipal { .. })
        .then(|| std::mem::take(&mut context.password));
    let mut credential_fingerprint = client_secret
        .as_ref()
        .map(|value| hmac_sha256(secret, value.as_bytes()))
        .transpose()
        .map_err(|_| PyRuntimeError::new_err("Credential fingerprint failed"))?;
    let mut auth_descriptor = match &auth {
        PooledAuth::SqlPassword => serde_json::to_vec(&(
            "mssql-python/sql-auth/v1",
            &context.user_name,
            &context.password,
        )),
        PooledAuth::SystemAssignedIdentity {
            tenant,
            principal_id,
        } => serde_json::to_vec(&(
            "mssql-python/managed-identity/v1",
            "system-assigned",
            "azure.identity.aio.ManagedIdentityCredential",
            "https://login.microsoftonline.com",
            "https://database.windows.net/.default",
            tenant,
            principal_id,
        )),
        PooledAuth::UserAssignedIdentity { tenant } => serde_json::to_vec(&(
            "mssql-python/managed-identity/v1",
            "user-assigned",
            "azure.identity.aio.ManagedIdentityCredential",
            "https://login.microsoftonline.com",
            "https://database.windows.net/.default",
            tenant,
            &context.user_name,
        )),
        PooledAuth::ServicePrincipal { tenant } => serde_json::to_vec(&(
            "mssql-python/service-principal/v1",
            "client-secret",
            "azure.identity.aio.ClientSecretCredential",
            "https://login.microsoftonline.com",
            "https://database.windows.net/.default",
            tenant,
            &context.user_name,
            credential_fingerprint.as_ref(),
        )),
        PooledAuth::Integrated(identity) => serde_json::to_vec(&(
            "mssql-python/integrated/v1",
            if cfg!(windows) { "sspi" } else { "gssapi" },
            identity.principal(),
            identity.credential_cache(),
        )),
    }
    .map_err(|_| invalid_options())?;
    let binding = hmac_sha256(secret, &auth_descriptor);
    auth_descriptor.fill(0);
    let binding =
        binding.map_err(|_| PyRuntimeError::new_err("Authentication fingerprint failed"))?;

    let mut descriptor = connection_descriptor(
        &context,
        auth_mode,
        tenant,
        principal_id,
        Some(&binding),
        credential_fingerprint
            .as_ref()
            .map(|fingerprint| fingerprint.as_slice()),
    )?;
    let key = hmac_sha256(secret, &descriptor);
    descriptor.fill(0);
    let key = key.map_err(|_| PyRuntimeError::new_err("Connection fingerprint failed"))?;
    if let Some(value) = &mut credential_fingerprint {
        value.fill(0);
    }
    let key = PoolKey::new(Box::new(key))
        .map_err(|_| PyRuntimeError::new_err("Invalid connection fingerprint"))?;
    let binding = AuthBinding::new(Box::new(binding))
        .map_err(|_| PyRuntimeError::new_err("Invalid authentication fingerprint"))?;
    let spec = match auth {
        PooledAuth::SqlPassword => ConnectSpec::new(context, binding),
        PooledAuth::SystemAssignedIdentity {
            tenant,
            principal_id,
        } => ConnectSpec::managed_identity(context, binding, tenant, Some(principal_id)),
        PooledAuth::UserAssignedIdentity { tenant } => {
            ConnectSpec::managed_identity(context, binding, tenant, None)
        }
        PooledAuth::ServicePrincipal { tenant } => {
            context.password = client_secret.take().ok_or_else(invalid_options)?;
            ConnectSpec::service_principal(context, binding, tenant)
        }
        PooledAuth::Integrated(identity) => ConnectSpec::integrated(context, binding, identity),
    };
    Ok(PreparedSqlConnection { key, spec })
}

fn fingerprint_exact_token(
    mut context: ClientContext,
    token: ResolvedAccessToken,
    margin: Duration,
    secret: &[u8; 32],
) -> PyResult<PreparedSqlConnection> {
    let (token, expires_on) = token.into_parts();
    let (expiry, auth_mode) = match expires_on {
        Some(expires_on) => (
            TokenExpiry::Known(TokenValidity::new(expires_on, margin).map_err(map_pool_error)?),
            "exact-access-token-known-expiry",
        ),
        None => (
            TokenExpiry::UnknownRawToken,
            "exact-access-token-unknown-expiry",
        ),
    };
    let mut binding_key = hmac_sha256(secret, b"mssql-python/exact-token-binding-key/v1")
        .map_err(|_| PyRuntimeError::new_err("Authentication fingerprint failed"))?;
    let binding = hmac_sha256(&binding_key, token.as_bytes());
    binding_key.fill(0);
    let binding =
        binding.map_err(|_| PyRuntimeError::new_err("Authentication fingerprint failed"))?;

    let mut descriptor =
        connection_descriptor(&context, auth_mode, None, None, Some(&binding), None)?;
    let key = hmac_sha256(secret, &descriptor);
    descriptor.fill(0);
    let key = key.map_err(|_| PyRuntimeError::new_err("Connection fingerprint failed"))?;

    // The family is the physical settings, not the token source, and keeps one
    // settled key. Identities sharing a pool with identical settings retire each
    // other's idle clients; use a pool per identity until a bounded family exists.
    let mut family_descriptor =
        connection_descriptor(&context, "exact-access-token", None, None, None, None)?;
    let family = hmac_sha256(secret, &family_descriptor);
    family_descriptor.fill(0);
    let family = family.map_err(|_| PyRuntimeError::new_err("Connection fingerprint failed"))?;

    context.access_token = Some(token);
    let key = PoolKey::exact_token(Box::new(key), Box::new(family))
        .map_err(|_| PyRuntimeError::new_err("Invalid connection fingerprint"))?;
    let binding = AuthBinding::new(Box::new(binding))
        .map_err(|_| PyRuntimeError::new_err("Invalid authentication fingerprint"))?;
    Ok(PreparedSqlConnection {
        key,
        spec: ConnectSpec::exact_token(context, binding, expiry),
    })
}

fn connection_descriptor(
    context: &ClientContext,
    auth_mode: &str,
    tenant: Option<&str>,
    principal_id: Option<&str>,
    auth_binding: Option<&[u8]>,
    credential_fingerprint: Option<&[u8]>,
) -> PyResult<Vec<u8>> {
    let encryption = match context.encryption_options.mode {
        EncryptionSetting::PreferOff => "optional",
        EncryptionSetting::On | EncryptionSetting::Required => "mandatory",
        EncryptionSetting::Strict => "strict",
    };
    let intent = match context.application_intent {
        ApplicationIntent::ReadOnly => "read-only",
        ApplicationIntent::ReadWrite => "read-write",
    };
    let ip_preference = match context.ipaddress_preference {
        IPAddressPreference::IPv4First => "ipv4-first",
        IPAddressPreference::IPv6First => "ipv6-first",
        IPAddressPreference::UsePlatformDefault => "platform-default",
    };
    let policy = context
        .multi_subnet_failover_policy()
        .ok_or_else(invalid_options)?;
    let certificate = context
        .encryption_options
        .server_certificate
        .as_ref()
        .map(|path| path.to_str().ok_or_else(invalid_options))
        .transpose()?;
    serde_json::to_vec(&(
        "mssql-python/async-pool/v4",
        (
            "endpoint",
            &context.data_source,
            &context.database_instance,
            policy.enabled,
            &context.failover_partner,
            context.ssrp_timeout_ms,
        ),
        (
            "login",
            auth_mode,
            tenant,
            principal_id,
            &context.user_name,
            &context.password,
            auth_binding,
            &context.database,
            &context.application_name,
            intent,
            &context.language,
            &context.workstation_id,
            &context.server_spn,
            &context.login_server_name,
        ),
        ("credential", credential_fingerprint),
        (
            "tls",
            encryption,
            context.encryption_options.trust_server_certificate,
            &context.encryption_options.host_name_in_cert,
            certificate,
        ),
        (
            "transport",
            context.packet_size,
            ip_preference,
            context.keep_alive_in_ms,
            context.keep_alive_interval_in_ms,
            context.connect_timeout,
            context.login_timeout,
            context.liveness_check_interval,
        ),
        (
            "recovery",
            context.connect_retry_count,
            context.connect_retry_interval,
        ),
        (
            "driver",
            &context.library_name,
            context.encode_driver_version(),
            &context.user_agent.library_name,
            &context.user_agent.driver_version,
            &context.user_agent.runtime,
            context.user_agent.application_id,
            context.user_agent.driver_properties,
        ),
    ))
    .map_err(|_| invalid_options())
}

#[cfg(test)]
mod tests;
