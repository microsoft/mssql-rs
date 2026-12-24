// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Unix GSSAPI context implementation.
//!
//! This module implements the `SecurityContext` trait using GSSAPI for
//! Kerberos authentication on Linux and macOS.
//!
//! # TDS Login Flow with GSSAPI/Kerberos
//!
//! The integrated authentication flow with SQL Server follows this sequence:
//!
//! ```text
//! ┌─────────┐                              ┌─────────┐
//! │ Client  │                              │ Server  │
//! └────┬────┘                              └────┬────┘
//!      │                                        │
//!      │  1. GssapiContext::new()               │
//!      │     - Import SPN, prepare context      │
//!      │                                        │
//!      │  2. generate_token(None)               │
//!      │     - Create initial Kerberos token    │
//!      │                                        │
//!      │  ───── LOGIN7 + SSPI token ──────────► │
//!      │                                        │
//!      │  ◄──── SSPI token (if more needed) ─── │
//!      │                                        │
//!      │  3. generate_token(Some(server_token)) │
//!      │     - Process server challenge         │
//!      │     - Check is_complete()              │
//!      │                                        │
//!      │  ───── SSPI response ────────────────► │
//!      │        (repeat until complete)         │
//!      │                                        │
//!      │  ◄──── LOGINACK ─────────────────────  │
//!      │                                        │
//!      │  4. Drop                               │
//!      │     - Release GSSAPI resources         │
//! ```
//!
//! ## Prerequisites
//!
//! - Valid Kerberos TGT must exist (run `kinit user@REALM`)
//! - SQL Server must have an SPN registered in Active Directory
//! - Client must be able to reach the KDC (Key Distribution Center)

use super::gssapi_ffi::{
    self, GSS_C_CONF_FLAG, GSS_C_DELEG_FLAG, GSS_C_INTEG_FLAG, GSS_C_MUTUAL_FLAG,
    GSS_C_NO_CHANNEL_BINDINGS, GSS_C_NO_CONTEXT, GSS_C_NO_CREDENTIAL, GSS_C_NO_OID,
    GSS_C_SEQUENCE_FLAG, GSS_S_COMPLETE, GSS_S_CONTINUE_NEEDED, GssBufferDesc, GssCredIdT,
    GssCtxIdT, GssNameT, GssOid, GssOmUint32, get_gss_nt_service_name, get_gssapi_error,
    gss_delete_sec_context, gss_import_name, gss_init_sec_context, gss_release_buffer,
    gss_release_cred, gss_release_name, kerberos_principal_name, spnego_mechanism,
};
use crate::security::error::gssapi_status;
use crate::security::{
    IntegratedAuthConfig, IntegratedIdentity, Negotiation, SecurityContext, SecurityError,
    SspiAuthToken, spn::make_spn_canonicalized,
};
use std::ptr;

/// Wrapper for GSSAPI context handle that implements Send + Sync.
///
/// GSSAPI library is designed to be thread-safe, so wrapping these
/// opaque handles is safe.
#[derive(Debug)]
struct GssCtxHandle(GssCtxIdT);

// SAFETY: GSSAPI is thread-safe and the handle is only used through FFI calls
unsafe impl Send for GssCtxHandle {}
unsafe impl Sync for GssCtxHandle {}

impl Default for GssCtxHandle {
    fn default() -> Self {
        Self(GSS_C_NO_CONTEXT)
    }
}

/// Wrapper for GSSAPI name handle that implements Send + Sync.
#[derive(Debug)]
struct GssNameHandle(GssNameT);

// SAFETY: GSSAPI is thread-safe and the handle is only used through FFI calls
unsafe impl Send for GssNameHandle {}
unsafe impl Sync for GssNameHandle {}

impl Default for GssNameHandle {
    fn default() -> Self {
        Self(ptr::null_mut())
    }
}

/// Initiator credentials acquired for a required principal, released on drop.
#[derive(Debug)]
struct GssCredHandle(GssCredIdT);

// SAFETY: GSSAPI is thread-safe and the handle is only used through FFI calls
unsafe impl Send for GssCredHandle {}
unsafe impl Sync for GssCredHandle {}

impl GssCredHandle {
    /// The identity's own credentials, from its own credential cache, so that
    /// the login uses them whatever the default cache is by then. Fails when
    /// that cache no longer holds the principal's tickets.
    fn for_identity(identity: &IntegratedIdentity) -> Result<Self, SecurityError> {
        let cache = std::ffi::CString::new(identity.credential_cache())
            .ok()
            .filter(|cache| !cache.is_empty())
            .ok_or_else(|| {
                SecurityError::InternalError(
                    "the required Kerberos identity names no credential cache".to_string(),
                )
            })?;
        let mut minor: GssOmUint32 = 0;
        let mut name: GssNameT = ptr::null_mut();
        let mut buffer = GssBufferDesc::from_str(identity.principal());
        // SAFETY: `buffer` borrows the principal, which outlives the call;
        // `name` receives a name this releases below.
        let major = unsafe {
            gss_import_name(
                &mut minor,
                &mut buffer,
                kerberos_principal_name(),
                &mut name,
            )
        };
        if major != GSS_S_COMPLETE {
            return Err(SecurityError::GssapiError {
                major,
                minor,
                message: "Failed to import the required Kerberos principal".to_string(),
            });
        }
        // SAFETY: `name` was imported above, and released once, after its use.
        unsafe {
            let credential = gssapi_ffi::acquire_cred_from_cache(name, &cache);
            gss_release_name(&mut minor, &mut name);
            credential.map(Self)
        }
    }
}

impl Drop for GssCredHandle {
    fn drop(&mut self) {
        if self.0.is_null() || !gssapi_ffi::is_gssapi_available() {
            return;
        }
        let mut minor: GssOmUint32 = 0;
        // SAFETY: a credential this acquired and has not released.
        unsafe { gss_release_cred(&mut minor, &mut self.0) };
    }
}

/// GSSAPI security context for Kerberos authentication.
///
/// This struct manages the GSSAPI authentication state. It requires a valid
/// Kerberos ticket (TGT) to be present in the credential cache (run `kinit`).
///
/// # Login Flow Usage
///
/// 1. Created via `new()` during connection setup, before sending LOGIN7
/// 2. `generate_token(None)` called to get initial token for LOGIN7 packet
/// 3. `generate_token(Some(token))` called for each server SSPI challenge
/// 4. Dropped after authentication completes or connection closes
pub struct GssapiContext {
    /// The SPN being used for authentication
    spn: String,

    /// The name handed to `gss_import_name`, preserving the port and realm.
    imported_name: String,

    /// GSSAPI context handle
    ctx_handle: GssCtxHandle,

    /// GSSAPI target name (imported SPN)
    target_name: GssNameHandle,

    /// Credentials for the identity [`bound`](Self::bound) names; `None` uses the
    /// default credentials.
    credential: Option<GssCredHandle>,

    /// Whether authentication is complete
    is_complete: bool,

    /// Channel bindings for extended protection
    #[allow(dead_code)]
    channel_bindings: Option<Vec<u8>>,

    /// Mechanism and request flags passed to gss_init_sec_context.
    purpose: ContextPurpose,

    /// The mechanism gss_init_sec_context reported using, once it did.
    mechanism: Option<String>,

    /// Whether the established context provides confidentiality (sealing),
    /// as the library reported when it completed.
    confidentiality: bool,
}

/// What a [GssapiContext] authenticates to, which fixes its mechanism and
/// request flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContextPurpose {
    /// TDS login: default (Kerberos) mechanism with mutual authentication and
    /// credential delegation.
    TdsLogin,
    /// HTTP Negotiate (RFC 4559): SPNEGO with mutual authentication and no
    /// delegation, so the TGT is never forwarded to the web server.
    HttpNegotiate,
    /// A SASL GSSAPI bind to an LDAP server (RFC 4752): Kerberos V5 itself,
    /// with mutual authentication, sequencing, integrity and confidentiality
    /// for the security layer, and no delegation. A completed context
    /// without the first three is refused.
    Directory,
}

impl ContextPurpose {
    fn mechanism(self) -> GssOid {
        match self {
            Self::TdsLogin => GSS_C_NO_OID,
            Self::HttpNegotiate => spnego_mechanism(),
            Self::Directory => gssapi_ffi::kerberos_mechanism(),
        }
    }

    fn req_flags(self) -> GssOmUint32 {
        match self {
            Self::TdsLogin => GSS_C_MUTUAL_FLAG | GSS_C_DELEG_FLAG,
            Self::HttpNegotiate => GSS_C_MUTUAL_FLAG,
            Self::Directory => {
                GSS_C_MUTUAL_FLAG | GSS_C_SEQUENCE_FLAG | GSS_C_INTEG_FLAG | GSS_C_CONF_FLAG
            }
        }
    }
}

impl GssapiContext {
    /// Creates a new GSSAPI security context.
    ///
    /// # Login Flow
    ///
    /// Called during connection setup, **before** the LOGIN7 packet is constructed.
    /// The handler factory creates this context when `TdsAuthenticationMethod::SSPI`
    /// is specified in the client configuration.
    ///
    /// # Arguments
    ///
    /// * `config` - Configuration for integrated authentication
    /// * `server` - The server hostname (should be FQDN for Kerberos)
    /// * `port` - The server port
    ///
    /// # Returns
    ///
    /// A new GSSAPI context, or an error if initialization fails.
    ///
    /// # Errors
    ///
    /// - `SecurityError::LoadLibraryFailed` if GSSAPI library is not available
    /// - `SecurityError::NoCredentials` if no Kerberos ticket is available
    /// - `SecurityError::InvalidSpn` if the SPN cannot be imported
    pub fn new(
        config: &IntegratedAuthConfig,
        server: &str,
        port: u16,
    ) -> Result<Self, SecurityError> {
        Self::for_login(config, None, server, port)
    }

    /// Like [`new`](Self::new), but the login uses `initiator`'s own
    /// credentials, from the credential cache it names, instead of the default
    /// ones (from kinit). Fails if that cache no longer holds the principal's
    /// tickets, rather than authenticating as someone else.
    pub fn bound(
        config: &IntegratedAuthConfig,
        initiator: &IntegratedIdentity,
        server: &str,
        port: u16,
    ) -> Result<Self, SecurityError> {
        Self::for_login(config, Some(initiator), server, port)
    }

    fn for_login(
        config: &IntegratedAuthConfig,
        initiator: Option<&IntegratedIdentity>,
        server: &str,
        port: u16,
    ) -> Result<Self, SecurityError> {
        // Check GSSAPI availability first
        Self::check_availability()?;

        let spn = config
            .server_spn
            .clone()
            .unwrap_or_else(|| make_spn_canonicalized(server, None, port));
        let credential = initiator.map(GssCredHandle::for_identity).transpose()?;
        let (imported_name, target_name) = import_name(&spn)?;

        Ok(Self {
            spn,
            imported_name,
            ctx_handle: GssCtxHandle::default(),
            target_name: GssNameHandle(target_name),
            credential,
            is_complete: false,
            channel_bindings: config.channel_bindings.clone(),
            purpose: ContextPurpose::TdsLogin,
            mechanism: None,
            confidentiality: false,
        })
    }

    /// Creates a context for HTTP Negotiate authentication to HTTP@host.
    ///
    /// Used for the ADFS WS-Trust request in Entra integrated authentication,
    /// where msodbcsql uses curl's CURLAUTH_GSSNEGOTIATE
    /// (AzureADAuth.cpp Request): SPNEGO, mutual authentication, and no
    /// delegation, since msodbcsql never sets CURLOPT_GSSAPI_DELEGATION.
    pub fn for_http_negotiate(host: &str) -> Result<Self, SecurityError> {
        Self::check_availability()?;
        let spn = format!("HTTP@{host}");
        let (imported_name, target_name) = import_name(&spn)?;
        Ok(Self {
            imported_name,
            spn,
            ctx_handle: GssCtxHandle::default(),
            target_name: GssNameHandle(target_name),
            credential: None,
            is_complete: false,
            channel_bindings: None,
            purpose: ContextPurpose::HttpNegotiate,
            mechanism: None,
            confidentiality: false,
        })
    }

    /// Creates a context for a SASL GSSAPI bind (RFC 4752) to the LDAP
    /// service on `host` (`ldap@host`), such as a directory lookup: the
    /// user's Kerberos credentials are never delegated to it.
    pub fn for_ldap(host: &str) -> Result<Self, SecurityError> {
        Self::check_availability()?;
        let spn = format!("ldap@{host}");
        let (imported_name, target_name) = import_name(&spn)?;
        Ok(Self {
            imported_name,
            spn,
            ctx_handle: GssCtxHandle::default(),
            target_name: GssNameHandle(target_name),
            credential: None,
            is_complete: false,
            channel_bindings: None,
            purpose: ContextPurpose::Directory,
            mechanism: None,
            confidentiality: false,
        })
    }

    /// `message` protected for the peer once the context is established:
    /// signed, and sealed when `seal`. The token, and whether it was sealed.
    /// Exclusive, as GSSAPI does not let two threads use one context at once:
    /// wrapping advances its sequence state.
    pub fn wrap(&mut self, seal: bool, message: &[u8]) -> Result<(Vec<u8>, bool), SecurityError> {
        let context = self.established()?;
        // SAFETY: an established context of this library, used by this
        // thread alone.
        unsafe { gssapi_ffi::wrap(context, seal, message) }
    }

    /// The message in a token from the peer, verified (and unsealed) once
    /// the context is established, and whether it was sealed. Exclusive, as
    /// [`wrap`](Self::wrap) is.
    pub fn unwrap(&mut self, token: &[u8]) -> Result<(Vec<u8>, bool), SecurityError> {
        let context = self.established()?;
        // SAFETY: an established context of this library, used by this
        // thread alone.
        unsafe { gssapi_ffi::unwrap(context, token) }
    }

    /// The most a message may hold, once the context is established, for its
    /// token from [`wrap`](Self::wrap) to take no more than `token` bytes:
    /// signed, and sealed when `seal`. A SASL security layer's buffers are
    /// kept to the size the peer takes this way (RFC 4752 3.1).
    pub fn wrap_size_limit(&self, seal: bool, token: usize) -> Result<usize, SecurityError> {
        let context = self.established()?;
        let token = u32::try_from(token).unwrap_or(u32::MAX);
        // SAFETY: an established context of this library, which the call
        // only reads.
        let most = unsafe { gssapi_ffi::wrap_size_limit(context, seal, token) }?;
        Ok(usize::try_from(most).unwrap_or(usize::MAX))
    }

    fn established(&self) -> Result<GssCtxIdT, SecurityError> {
        if self.is_complete && self.ctx_handle.0 != GSS_C_NO_CONTEXT {
            Ok(self.ctx_handle.0)
        } else {
            Err(SecurityError::InternalError(
                "the security context is not established".to_string(),
            ))
        }
    }

    /// Whether the established context provides confidentiality, so that a
    /// message can be sealed: for a SASL security layer, which RFC 4752 lets
    /// offer it only then.
    pub fn confidentiality(&self) -> bool {
        self.is_complete && self.confidentiality
    }

    /// Takes the context as complete, as gss_init_sec_context reported it:
    /// with `actual_mech` and `ret_flags`, whose confidentiality it keeps. A
    /// directory bind's context must be one RFC 4752 lets a security layer be
    /// agreed on.
    fn completed(
        &mut self,
        actual_mech: GssOid,
        ret_flags: GssOmUint32,
    ) -> Result<(), SecurityError> {
        self.confidentiality = if self.purpose == ContextPurpose::Directory {
            // SAFETY: the library's answer to the call that completed the
            // context, or a test's.
            let kerberos = unsafe { gssapi_ffi::is_kerberos_mechanism(actual_mech) };
            directory_protection(kerberos, ret_flags)?
        } else {
            ret_flags & GSS_C_CONF_FLAG != 0
        };
        self.is_complete = true;
        Ok(())
    }

    /// Why gss_init_sec_context failed, with both codes: the minor one is the
    /// mechanism's (Kerberos's) own, which says what failed. With credentials
    /// bound to a required principal, only the codes: the library's text can
    /// name that principal and its credential cache file.
    fn init_failure(&self, major: GssOmUint32, minor: GssOmUint32) -> SecurityError {
        let message = if self.credential.is_some() {
            format!(
                "Kerberos authentication with the required principal's credentials failed \
                 (major=0x{major:08X}, minor=0x{minor:08X})"
            )
        } else if major & 0xFFFF0000 == gssapi_ffi::GSS_S_NO_CRED {
            format!(
                "No Kerberos credentials available. Run 'kinit' to obtain a ticket. {}",
                get_gssapi_error(major, minor)
            )
        } else {
            get_gssapi_error(major, minor)
        };
        SecurityError::GssapiError {
            major,
            minor,
            message,
        }
    }

    /// Checks if GSSAPI is available on this system.
    ///
    /// # Login Flow
    ///
    /// Called early during connection setup to fail fast if GSSAPI libraries
    /// are not installed. This prevents confusing errors later in the flow.
    pub fn check_availability() -> Result<(), SecurityError> {
        if gssapi_ffi::is_gssapi_available() {
            Ok(())
        } else {
            Err(SecurityError::LoadLibraryFailed(
                "libgssapi_krb5.so: GSSAPI library not available".to_string(),
            ))
        }
    }
}

impl SecurityContext for GssapiContext {
    fn package_name(&self) -> &str {
        match self.purpose {
            ContextPurpose::TdsLogin | ContextPurpose::Directory => "Kerberos",
            ContextPurpose::HttpNegotiate => "Negotiate",
        }
    }

    /// Generates or continues GSSAPI authentication.
    ///
    /// # Login Flow
    ///
    /// - **First call** (`server_token = None`): Called when constructing the LOGIN7
    ///   packet. The returned token is embedded in the SSPI data section of LOGIN7.
    ///
    /// - **Subsequent calls** (`server_token = Some(...)`): Called when the server
    ///   responds with an SSPI token (parsed by `sspi_parser`). The client must
    ///   respond with another token until `is_complete()` returns true.
    ///
    /// # Returns
    ///
    /// An `SspiAuthToken` containing:
    /// - `data`: The GSSAPI token bytes to send to the server
    /// - `is_complete`: Whether authentication is finished
    fn generate_token(
        &mut self,
        server_token: Option<&[u8]>,
    ) -> Result<SspiAuthToken, SecurityError> {
        let mut minor_status: GssOmUint32 = 0;
        let mut output_token = GssBufferDesc::default();
        let mut ret_flags: GssOmUint32 = 0;
        let mut time_rec: GssOmUint32 = 0;

        // Prepare input token buffer
        let mut input_token_desc;
        let input_token = match server_token {
            Some(data) if !data.is_empty() => {
                input_token_desc = GssBufferDesc::from_slice(data);
                &mut input_token_desc as *mut GssBufferDesc
            }
            _ => ptr::null_mut(),
        };

        let req_flags = self.purpose.req_flags();
        let mut actual_mech: GssOid = ptr::null_mut();

        // The required principal's credentials, else the default ones (from kinit).
        let credential = self
            .credential
            .as_ref()
            .map_or(GSS_C_NO_CREDENTIAL, |credential| credential.0);

        // Call gss_init_sec_context
        let major_status = unsafe {
            gss_init_sec_context(
                &mut minor_status,
                credential,
                &mut self.ctx_handle.0,
                self.target_name.0,
                self.purpose.mechanism(),
                req_flags,
                0,                         // No time limit
                GSS_C_NO_CHANNEL_BINDINGS, // Channel bindings not supported on non-Windows
                input_token,
                &mut actual_mech,
                &mut output_token,
                &mut ret_flags,
                &mut time_rec,
            )
        };

        // Check result
        let is_complete = major_status == GSS_S_COMPLETE;
        let continue_needed = major_status == GSS_S_CONTINUE_NEEDED;

        if !is_complete && !continue_needed {
            return Err(self.init_failure(major_status, minor_status));
        }

        if let Some(oid) = gssapi_ffi::oid_to_string(actual_mech) {
            self.mechanism = mechanism_name(&oid);
        }

        // Copy output token to Vec<u8>
        let token_data = unsafe { output_token.to_vec() };

        // Release the output token buffer
        if !output_token.value.is_null() {
            unsafe {
                gss_release_buffer(&mut minor_status, &mut output_token);
            }
        }

        if is_complete {
            self.completed(actual_mech, ret_flags)?;
        }

        Ok(SspiAuthToken {
            data: token_data,
            is_complete,
        })
    }

    fn is_complete(&self) -> bool {
        self.is_complete
    }

    fn spn(&self) -> &str {
        &self.spn
    }

    fn imported_name(&self) -> &str {
        &self.imported_name
    }

    fn negotiation(&self) -> Negotiation {
        Negotiation {
            package: self.mechanism.clone(),
            complete: self.is_complete && self.mechanism.is_some(),
            retried_without_spn: false,
        }
    }
}

/// Whether a completed SASL GSSAPI context (RFC 4752) is one a security
/// layer can be agreed on: Kerberos V5, which the bind requests, mutually
/// authenticated, with integrity and sequencing; and whether it also
/// provides confidentiality. Another mechanism, or a context without one of
/// those protections, is GSSAPI's own failure to give them.
fn directory_protection(kerberos: bool, ret_flags: GssOmUint32) -> Result<bool, SecurityError> {
    if !kerberos {
        return Err(SecurityError::GssapiError {
            major: gssapi_status::GSS_S_BAD_MECH,
            minor: 0,
            message: "The directory's security context did not use Kerberos V5".to_string(),
        });
    }
    let missing: Vec<&str> = [
        (GSS_C_MUTUAL_FLAG, "mutual authentication"),
        (GSS_C_INTEG_FLAG, "integrity"),
        (GSS_C_SEQUENCE_FLAG, "sequencing"),
    ]
    .into_iter()
    .filter(|(flag, _)| ret_flags & flag == 0)
    .map(|(_, name)| name)
    .collect();
    if !missing.is_empty() {
        return Err(SecurityError::GssapiError {
            major: gssapi_status::GSS_S_UNAVAILABLE,
            minor: 0,
            message: format!(
                "The directory's security context lacks {}",
                missing.join(", ")
            ),
        });
    }
    Ok(ret_flags & GSS_C_CONF_FLAG != 0)
}

/// The name of the GSSAPI mechanism whose OID the library wrote as `oid`:
/// `Kerberos`, `NTLM` (gss-ntlmssp) or `Negotiate` (SPNEGO), otherwise the
/// OID in dotted form; `None` for text with no OID in it.
fn mechanism_name(oid: &str) -> Option<String> {
    let dotted = oid
        .split(|c: char| !c.is_ascii_digit())
        .filter(|arc| !arc.is_empty())
        .collect::<Vec<_>>()
        .join(".");
    Some(match dotted.as_str() {
        "" => return None,
        "1.2.840.113554.1.2.2" => "Kerberos".to_string(),
        "1.3.6.1.4.1.311.2.2.10" => "NTLM".to_string(),
        "1.3.6.1.5.5.2" => "Negotiate".to_string(),
        _ => dotted,
    })
}

/// # Login Flow
///
/// Called when the connection is closed or authentication fails. Releases
/// GSSAPI resources including the security context handle and imported name.
impl Drop for GssapiContext {
    fn drop(&mut self) {
        // Only release resources if GSSAPI library is available.
        // If it was unloaded or never loaded, we can't call the cleanup functions.
        if !gssapi_ffi::is_gssapi_available() {
            return;
        }

        let mut minor_status: GssOmUint32 = 0;

        // Delete security context if it was created
        if self.ctx_handle.0 != GSS_C_NO_CONTEXT {
            unsafe {
                gss_delete_sec_context(&mut minor_status, &mut self.ctx_handle.0, ptr::null_mut());
            }
        }

        // Release target name
        if !self.target_name.0.is_null() {
            unsafe {
                gss_release_name(&mut minor_status, &mut self.target_name.0);
            }
        }
    }
}

fn import_name(spn: &str) -> Result<(String, GssNameT), SecurityError> {
    let mut minor_status: GssOmUint32 = 0;
    let mut target_name: GssNameT = ptr::null_mut();

    let (gssapi_name, name_type) = gssapi_name(spn);
    let mut name_buffer = GssBufferDesc::from_str(&gssapi_name);
    let name_type = match name_type {
        GssapiNameType::HostBasedService => get_gss_nt_service_name(),
        GssapiNameType::KerberosPrincipal => kerberos_principal_name(),
    };

    let major_status = unsafe {
        gss_import_name(
            &mut minor_status,
            &mut name_buffer,
            name_type,
            &mut target_name,
        )
    };

    if major_status != GSS_S_COMPLETE {
        let error_msg = get_gssapi_error(major_status, minor_status);
        return Err(SecurityError::InvalidSpnFormat(format!(
            "Failed to import SPN '{}': {}",
            spn, error_msg
        )));
    }

    Ok((gssapi_name, target_name))
}

#[derive(Debug, PartialEq, Eq)]
enum GssapiNameType {
    HostBasedService,
    KerberosPrincipal,
}

// Match .NET pal_gssapi.c NetSecurityNative_ImportPrincipalName: preserve an
// explicit realm as a principal; otherwise change only the service separator.
fn gssapi_name(spn: &str) -> (String, GssapiNameType) {
    if let Some((service, host)) = spn.split_once('/') {
        if spn.contains('@') {
            (spn.to_string(), GssapiNameType::KerberosPrincipal)
        } else {
            (
                format!("{service}@{host}"),
                GssapiNameType::HostBasedService,
            )
        }
    } else {
        (spn.to_string(), GssapiNameType::HostBasedService)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gssapi_context_creation() {
        let config = IntegratedAuthConfig::new();
        let result = GssapiContext::new(&config, "server.contoso.com", 1433);

        // This may fail if GSSAPI is not available (no krb5 installed),
        // but should at least not panic
        if let Ok(ctx) = result {
            assert_eq!(ctx.spn(), "MSSQLSvc/server.contoso.com:1433");
            assert_eq!(ctx.imported_name(), "MSSQLSvc@server.contoso.com:1433");
            assert!(!ctx.is_complete());
        }
    }

    #[test]
    fn test_gssapi_context_with_explicit_spn() {
        let config = IntegratedAuthConfig::with_spn("MSSQLSvc/custom:5000".to_string());
        if let Ok(ctx) = GssapiContext::new(&config, "server", 1433) {
            assert_eq!(ctx.spn(), "MSSQLSvc/custom:5000");
            assert_eq!(ctx.imported_name(), "MSSQLSvc@custom:5000");
        }
    }

    #[test]
    fn the_imported_name_is_the_one_gssapi_receives() {
        if !gssapi_ffi::is_gssapi_available() {
            println!("Skipping GSSAPI import test: library unavailable");
            return;
        }
        for (config, spn, imported) in [
            (
                IntegratedAuthConfig::new(),
                "MSSQLSvc/sql.example.local:14333",
                "MSSQLSvc@sql.example.local:14333",
            ),
            (
                IntegratedAuthConfig::with_spn("MSSQLSvc/sql.example.local:14333".to_string()),
                "MSSQLSvc/sql.example.local:14333",
                "MSSQLSvc@sql.example.local:14333",
            ),
            (
                IntegratedAuthConfig::with_spn(
                    "MSSQLSvc/sql.example.local:14333@EXAMPLE.LOCAL".to_string(),
                ),
                "MSSQLSvc/sql.example.local:14333@EXAMPLE.LOCAL",
                "MSSQLSvc/sql.example.local:14333@EXAMPLE.LOCAL",
            ),
        ] {
            let ctx = GssapiContext::new(&config, "sql.example.local", 14333).unwrap();
            assert_eq!(ctx.spn(), spn);
            assert_eq!(ctx.imported_name(), imported);
        }
    }

    #[test]
    fn test_gssapi_package_name() {
        let config = IntegratedAuthConfig::new();
        if let Ok(ctx) = GssapiContext::new(&config, "server", 1433) {
            assert_eq!(ctx.package_name(), "Kerberos");
        }
    }

    #[test]
    fn test_gssapi_check_availability() {
        // This should succeed if GSSAPI library is installed
        let result = GssapiContext::check_availability();
        // Don't assert - just check it doesn't panic
        let _ = result;
    }

    #[test]
    fn test_gssapi_generate_token_no_credentials() {
        // This test verifies behavior when no Kerberos ticket is available
        let config = IntegratedAuthConfig::new();
        if let Ok(mut ctx) = GssapiContext::new(&config, "server.contoso.com", 1433) {
            let result = ctx.generate_token(None);
            // Should fail with NoCredentials error if no kinit was run
            // or succeed if there's a valid ticket
            match result {
                Ok(token) => {
                    // Got a token - kinit must have been run
                    assert!(!token.data.is_empty());
                }
                Err(SecurityError::NoCredentials) => {
                    // Expected when no kinit
                }
                Err(e) => {
                    // Other errors might occur depending on system config
                    println!("Got error: {:?}", e);
                }
            }
        }
    }

    #[test]
    fn a_required_principal_without_credentials_makes_no_context() {
        let identity = IntegratedIdentity::new("nobody-pooled@NO-SUCH-REALM.INVALID".to_string())
            .with_credential_cache("FILE:/nonexistent/pooled-ccache".to_string());
        match GssapiContext::bound(
            &IntegratedAuthConfig::new(),
            &identity,
            "server.contoso.com",
            1433,
        ) {
            Ok(_) => panic!("a principal without credentials must not yield a context"),
            Err(SecurityError::GssapiError { message, .. }) => {
                assert!(message.contains("required"), "{message}");
                assert!(!message.contains("nobody-pooled"), "{message}");
                assert!(!message.contains("pooled-ccache"), "{message}");
            }
            Err(SecurityError::LoadLibraryFailed(_) | SecurityError::NotSupported(_)) => {}
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    /// A bound login whose token cannot be generated reports the codes only:
    /// the library's text for the bound credentials could name the principal
    /// and its cache file. An unbound login keeps the library's text.
    #[test]
    fn a_bound_token_failure_reports_only_the_codes() {
        if !gssapi_ffi::is_gssapi_available() {
            return;
        }
        let major = gssapi_ffi::GSS_S_NO_CRED;
        let minor = 0x96C7_3A8D;
        let mut bound = under_way(ContextPurpose::TdsLogin);
        // A null handle is the default credential; drop releases nothing.
        bound.credential = Some(GssCredHandle(GSS_C_NO_CREDENTIAL));
        let SecurityError::GssapiError {
            major: reported_major,
            minor: reported_minor,
            message,
        } = bound.init_failure(major, minor)
        else {
            panic!("a GSSAPI failure");
        };
        assert_eq!((reported_major, reported_minor), (major, minor));
        assert!(message.contains("required principal"), "{message}");
        assert!(message.contains("0x96C73A8D"), "{message}");
        assert!(!message.contains("Major:") && !message.contains("Minor:"));
        assert!(!message.contains("kinit"), "{message}");

        let unbound = under_way(ContextPurpose::TdsLogin);
        let SecurityError::GssapiError { message, .. } = unbound.init_failure(major, minor) else {
            panic!("a GSSAPI failure");
        };
        assert!(
            message.contains(&get_gssapi_error(major, minor)),
            "{message}"
        );

        // The same through token generation: the failure path is the bound one.
        let (imported_name, target_name) =
            import_name("MSSQLSvc/server.no-such-realm.invalid:1433").unwrap();
        let mut generating = under_way(ContextPurpose::TdsLogin);
        generating.imported_name = imported_name;
        generating.target_name = GssNameHandle(target_name);
        generating.credential = Some(GssCredHandle(GSS_C_NO_CREDENTIAL));
        match generating.generate_token(None) {
            Err(SecurityError::GssapiError { message, .. }) => {
                assert!(message.contains("required principal"), "{message}");
                assert!(!message.contains("Major:") && !message.contains("Minor:"));
            }
            other => panic!("no ticket for an invalid realm's service: {other:?}"),
        }
    }

    /// The mechanism gss_init_sec_context reports is named from the OID as
    /// the library writes it, MIT's braced form or a dotted one; one without
    /// a name is shown dotted.
    #[test]
    fn mechanisms_are_named_by_their_oid() {
        let name = |oid: &str| mechanism_name(oid);
        assert_eq!(
            name("{ 1 2 840 113554 1 2 2 }").as_deref(),
            Some("Kerberos")
        );
        // MIT's length counts the terminating NUL.
        assert_eq!(
            name("{ 1 2 840 113554 1 2 2 }\0").as_deref(),
            Some("Kerberos")
        );
        assert_eq!(name("1.2.840.113554.1.2.2").as_deref(), Some("Kerberos"));
        assert_eq!(name("{ 1 3 6 1 4 1 311 2 2 10 }").as_deref(), Some("NTLM"));
        assert_eq!(name("{ 1 3 6 1 5 5 2 }").as_deref(), Some("Negotiate"));
        // The pre-RFC 1964 Kerberos OID.
        assert_eq!(name("{ 1 3 5 1 5 2 }").as_deref(), Some("1.3.5.1.5.2"));
        assert_eq!(name(""), None);
        assert_eq!(name("{ }"), None);
    }

    /// A context reports a negotiated mechanism only once the library said
    /// which one it used.
    #[test]
    fn a_context_reports_no_mechanism_before_the_library_names_one() {
        let config = IntegratedAuthConfig::new();
        if let Ok(ctx) = GssapiContext::new(&config, "server.contoso.com", 1433) {
            assert_eq!(ctx.negotiation(), Negotiation::default());
        }
    }

    #[test]
    fn http_negotiate_uses_spnego_without_delegation() {
        // Delegation toward a web server would forward the user's TGT to it.
        let flags = ContextPurpose::HttpNegotiate.req_flags();
        assert_eq!(flags & GSS_C_DELEG_FLAG, 0);
        assert_ne!(flags & GSS_C_MUTUAL_FLAG, 0);
        let oid = unsafe { &*ContextPurpose::HttpNegotiate.mechanism() };
        let bytes = unsafe { std::slice::from_raw_parts(oid.elements as *const u8, 6) };
        let length = oid.length;
        assert_eq!(length, 6);
        assert_eq!(bytes, [0x2b, 0x06, 0x01, 0x05, 0x05, 0x02]);
        // The TDS login path keeps its existing mechanism and flags.
        assert!(ContextPurpose::TdsLogin.mechanism().is_null());
        assert_eq!(
            ContextPurpose::TdsLogin.req_flags(),
            GSS_C_MUTUAL_FLAG | GSS_C_DELEG_FLAG
        );
    }

    #[test]
    fn http_negotiate_targets_the_http_service() {
        if let Ok(ctx) = GssapiContext::for_http_negotiate("adfs.contoso.com") {
            assert_eq!(ctx.spn(), "HTTP@adfs.contoso.com");
            assert_eq!(ctx.package_name(), "Negotiate");
        }
    }

    #[test]
    fn test_gssapi_hostbased_names_preserve_suffixes() {
        for (spn, expected) in [
            (
                "MSSQLSvc/sql.example.local:1433",
                "MSSQLSvc@sql.example.local:1433",
            ),
            (
                "MSSQLSvc/sql.example.local:14333",
                "MSSQLSvc@sql.example.local:14333",
            ),
            ("MSSQLSvc/server:INSTANCE1", "MSSQLSvc@server:INSTANCE1"),
            ("MSSQLSvc@host", "MSSQLSvc@host"),
            ("MSSQLSvc@host:14333", "MSSQLSvc@host:14333"),
            ("MSSQLSvc/server", "MSSQLSvc@server"),
            ("MSSQLSvc/::1:1433", "MSSQLSvc@::1:1433"),
            (
                "MSSQLSvc/[2001:db8::1]:14333",
                "MSSQLSvc@[2001:db8::1]:14333",
            ),
            ("HTTP@adfs.contoso.com", "HTTP@adfs.contoso.com"),
        ] {
            assert_eq!(
                gssapi_name(spn),
                (expected.to_string(), GssapiNameType::HostBasedService),
                "{spn}"
            );
        }
    }

    #[test]
    fn a_directory_bind_protects_its_messages_without_delegation() {
        // A directory lookup has no reason to forward the user's TGT.
        let flags = ContextPurpose::Directory.req_flags();
        assert_eq!(flags & GSS_C_DELEG_FLAG, 0);
        for wanted in [
            GSS_C_MUTUAL_FLAG,
            GSS_C_SEQUENCE_FLAG,
            GSS_C_INTEG_FLAG,
            GSS_C_CONF_FLAG,
        ] {
            assert_ne!(flags & wanted, 0, "{wanted}");
        }
        // RFC 4752's GSSAPI mechanism is Kerberos V5 itself, not SPNEGO or
        // the library's default.
        assert!(unsafe {
            gssapi_ffi::is_kerberos_mechanism(ContextPurpose::Directory.mechanism())
        });
        assert!(!unsafe { gssapi_ffi::is_kerberos_mechanism(spnego_mechanism()) });
        assert!(!unsafe { gssapi_ffi::is_kerberos_mechanism(ptr::null_mut()) });
        if let Ok(mut ctx) = GssapiContext::for_ldap("dc.example.local") {
            assert_eq!(ctx.spn(), "ldap@dc.example.local");
            assert_eq!(ctx.package_name(), "Kerberos");
            // Nothing is protected before the context is established.
            assert!(matches!(
                ctx.wrap(true, b"message"),
                Err(SecurityError::InternalError(_))
            ));
            assert!(matches!(
                ctx.unwrap(b"token"),
                Err(SecurityError::InternalError(_))
            ));
            assert!(matches!(
                ctx.wrap_size_limit(true, 1 << 16),
                Err(SecurityError::InternalError(_))
            ));
            assert!(!ctx.confidentiality());
        }
    }

    /// A context for `purpose` as one under way, with no library state.
    fn under_way(purpose: ContextPurpose) -> GssapiContext {
        GssapiContext {
            spn: "ldap@dc.example.local".to_string(),
            imported_name: "ldap@dc.example.local".to_string(),
            ctx_handle: GssCtxHandle::default(),
            target_name: GssNameHandle::default(),
            credential: None,
            is_complete: false,
            channel_bindings: None,
            purpose,
            mechanism: None,
            confidentiality: false,
        }
    }

    /// A directory bind's context completes only as one RFC 4752 lets a
    /// security layer be agreed on: Kerberos V5's, mutually authenticated,
    /// with integrity and sequencing, as the library reports it. Another
    /// mechanism, or any of those missing, is refused and the context is
    /// not taken as established; confidentiality is offered only when the
    /// library reports it. Other contexts complete as the library says, with
    /// the confidentiality it reports.
    #[test]
    fn a_directory_context_completes_only_with_kerberos_and_its_protections() {
        let protections = GSS_C_MUTUAL_FLAG | GSS_C_INTEG_FLAG | GSS_C_SEQUENCE_FLAG;
        let kerberos = gssapi_ffi::kerberos_mechanism();

        let mut sealed = under_way(ContextPurpose::Directory);
        sealed
            .completed(kerberos, protections | GSS_C_CONF_FLAG)
            .unwrap();
        assert!(sealed.is_complete() && sealed.confidentiality());

        let mut signed = under_way(ContextPurpose::Directory);
        signed.completed(kerberos, protections).unwrap();
        assert!(signed.is_complete() && !signed.confidentiality());

        let mut other = under_way(ContextPurpose::Directory);
        match other.completed(spnego_mechanism(), protections | GSS_C_CONF_FLAG) {
            Err(SecurityError::GssapiError { major, .. }) => {
                assert_eq!(major, gssapi_status::GSS_S_BAD_MECH)
            }
            result => panic!("{result:?}"),
        }
        assert!(!other.is_complete());

        for missing in [GSS_C_MUTUAL_FLAG, GSS_C_INTEG_FLAG, GSS_C_SEQUENCE_FLAG] {
            let mut lacking = under_way(ContextPurpose::Directory);
            match lacking.completed(kerberos, (protections | GSS_C_CONF_FLAG) & !missing) {
                Err(SecurityError::GssapiError { major, .. }) => {
                    assert_eq!(major, gssapi_status::GSS_S_UNAVAILABLE, "{missing}")
                }
                result => panic!("{missing}: {result:?}"),
            }
            assert!(!lacking.is_complete(), "{missing}");
            assert!(!lacking.confidentiality(), "{missing}");
        }

        let mut login = under_way(ContextPurpose::TdsLogin);
        login.completed(ptr::null_mut(), GSS_C_MUTUAL_FLAG).unwrap();
        assert!(login.is_complete());
        // With the confidentiality the library reports.
        assert!(!login.confidentiality());
        for purpose in [ContextPurpose::TdsLogin, ContextPurpose::HttpNegotiate] {
            let mut sealing = under_way(purpose);
            sealing
                .completed(ptr::null_mut(), GSS_C_MUTUAL_FLAG | GSS_C_CONF_FLAG)
                .unwrap();
            assert!(sealing.is_complete() && sealing.confidentiality());
        }
    }

    #[test]
    fn test_gssapi_realm_qualified_names_are_principals() {
        for spn in [
            "MSSQLSvc/sql.example.local:1433@EXAMPLE.LOCAL",
            "MSSQLSvc/sql.example.local:14333@OTHER.REALM",
            "MSSQLSvc/server:INSTANCE1@EXAMPLE.LOCAL",
            "MSSQLSvc/server@EXAMPLE.LOCAL",
        ] {
            assert_eq!(
                gssapi_name(spn),
                (spn.to_string(), GssapiNameType::KerberosPrincipal)
            );
        }
    }
}
