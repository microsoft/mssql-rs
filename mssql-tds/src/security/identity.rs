// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The operating-system identity integrated authentication logs in as, for a
//! caller that must know it before the login, such as a connection pool
//! choosing which sessions a caller may reuse.

use std::fmt;

use super::SecurityError;

/// Who integrated authentication from a thread logs in as, and from which
/// credentials. On Windows, the user's SID and logon session; elsewhere, the
/// Kerberos principal of the default credentials (`user@REALM`) and the
/// credential cache holding them. Compared by value; `Debug` never shows it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct IntegratedIdentity {
    principal: String,
    credential_cache: String,
}

impl IntegratedIdentity {
    /// An identity named by `principal`, in the form
    /// [`principal`](Self::principal) returns, with no credential cache.
    pub fn new(principal: String) -> Self {
        Self {
            principal,
            credential_cache: String::new(),
        }
    }

    /// The identity with its credentials held in `credential_cache`, as
    /// [`current_credential_cache`] names it.
    pub fn with_credential_cache(mut self, credential_cache: String) -> Self {
        self.credential_cache = credential_cache;
        self
    }

    /// The credential cache the identity's credentials were read from: the
    /// `KRB5CCNAME` value, empty for the library default. Two caches holding
    /// one principal's tickets are distinct credential contexts. Empty on
    /// Windows, where the logon session is part of the principal.
    pub fn credential_cache(&self) -> &str {
        &self.credential_cache
    }

    /// The identity's name: on Windows `sid:<hex>;logon:<hex>`, so two logon
    /// sessions of one user (such as `runas /netonly`) differ; elsewhere the
    /// Kerberos principal, which is what a GSSAPI login can be bound to with
    /// [`IntegratedAuthConfig::initiator`](super::IntegratedAuthConfig::initiator).
    pub fn principal(&self) -> &str {
        &self.principal
    }
}

impl fmt::Debug for IntegratedIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("IntegratedIdentity([REDACTED])")
    }
}

/// The identity integrated authentication from the current thread would log
/// in as: on Windows the thread's impersonation token, else the process's;
/// elsewhere the default Kerberos credentials' principal. Reading a Kerberos
/// credential cache can block, so call this off an async runtime's threads.
pub fn current_integrated_identity() -> Result<IntegratedIdentity, SecurityError> {
    platform::current_integrated_identity()
}

/// The credential cache a GSSAPI login uses now: the `KRB5CCNAME` value, or
/// empty for the library default. Always empty on Windows.
pub fn current_credential_cache() -> String {
    if cfg!(windows) {
        String::new()
    } else {
        std::env::var("KRB5CCNAME").unwrap_or_default()
    }
}

/// Whether the current thread impersonates another identity (Windows). A
/// login made for it on another thread would not log in as it unless that
/// thread impersonates it too. Always `false` elsewhere.
pub fn current_thread_impersonates() -> Result<bool, SecurityError> {
    platform::current_thread_impersonates()
}

#[cfg(windows)]
mod platform {
    use std::fmt::Write;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NO_TOKEN, HANDLE};
    use windows_sys::Win32::Security::{
        GetLengthSid, GetTokenInformation, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_STATISTICS,
        TOKEN_USER, TokenStatistics, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken,
    };

    use super::{IntegratedIdentity, SecurityError};

    /// An open token handle, closed on drop.
    struct Token(HANDLE);

    impl Drop for Token {
        fn drop(&mut self) {
            // SAFETY: a handle this owns, opened by OpenThreadToken or
            // OpenProcessToken.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn error(action: &str, error: std::io::Error) -> SecurityError {
        SecurityError::InternalError(format!("could not {action}: {error}"))
    }

    /// The current thread's impersonation token, or `None` when it does not
    /// impersonate.
    fn thread_token() -> Result<Option<Token>, SecurityError> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: GetCurrentThread returns a pseudo-handle valid on this
        // thread; `token` receives an owned handle on success.
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) };
        if opened != 0 {
            return Ok(Some(Token(token)));
        }
        let os_error = std::io::Error::last_os_error();
        if os_error.raw_os_error() == Some(ERROR_NO_TOKEN as i32) {
            Ok(None)
        } else {
            Err(error("read the thread's impersonation token", os_error))
        }
    }

    fn process_token() -> Result<Token, SecurityError> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: GetCurrentProcess returns a pseudo-handle; `token` receives
        // an owned handle on success.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(error(
                "read the process token",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(Token(token))
    }

    /// The token's information of `class`, in a buffer aligned for the
    /// structure it holds.
    fn information(
        token: &Token,
        class: TOKEN_INFORMATION_CLASS,
    ) -> Result<Vec<u64>, SecurityError> {
        let mut needed = 0u32;
        // SAFETY: a size query: no buffer, so nothing is written but `needed`.
        unsafe { GetTokenInformation(token.0, class, std::ptr::null_mut(), 0, &mut needed) };
        if needed == 0 {
            return Err(error(
                "size the token information",
                std::io::Error::last_os_error(),
            ));
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: `buffer` holds at least `needed` bytes.
        let read = unsafe {
            GetTokenInformation(
                token.0,
                class,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if read == 0 {
            return Err(error(
                "read the token information",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(buffer)
    }

    fn identity(token: &Token) -> Result<IntegratedIdentity, SecurityError> {
        let user = information(token, TokenUser)?;
        // SAFETY: GetTokenInformation(TokenUser) filled `user` with a
        // TOKEN_USER whose SID lies within the same buffer.
        let sid = unsafe {
            let user = &*(user.as_ptr().cast::<TOKEN_USER>());
            let length = GetLengthSid(user.User.Sid) as usize;
            std::slice::from_raw_parts(user.User.Sid.cast::<u8>(), length).to_vec()
        };
        let statistics = information(token, TokenStatistics)?;
        // SAFETY: GetTokenInformation(TokenStatistics) filled `statistics`
        // with a TOKEN_STATISTICS.
        let logon = unsafe { (*(statistics.as_ptr().cast::<TOKEN_STATISTICS>())).AuthenticationId };
        let mut principal = String::from("sid:");
        for byte in sid {
            let _ = write!(principal, "{byte:02x}");
        }
        let _ = write!(
            principal,
            ";logon:{:08x}{:08x}",
            logon.HighPart as u32, logon.LowPart
        );
        Ok(IntegratedIdentity::new(principal))
    }

    pub(super) fn current_integrated_identity() -> Result<IntegratedIdentity, SecurityError> {
        match thread_token()? {
            Some(token) => identity(&token),
            None => identity(&process_token()?),
        }
    }

    pub(super) fn current_thread_impersonates() -> Result<bool, SecurityError> {
        Ok(thread_token()?.is_some())
    }
}

#[cfg(unix)]
mod platform {
    use super::{IntegratedIdentity, SecurityError};

    pub(super) fn current_integrated_identity() -> Result<IntegratedIdentity, SecurityError> {
        // The cache first: if it changes before the principal is read, the
        // login's own check against this cache refuses the mismatch.
        let credential_cache = super::current_credential_cache();
        super::super::unix::default_principal_name().map(|principal| {
            IntegratedIdentity::new(principal).with_credential_cache(credential_cache)
        })
    }

    pub(super) fn current_thread_impersonates() -> Result<bool, SecurityError> {
        Ok(false)
    }
}

#[cfg(not(any(windows, unix)))]
mod platform {
    use super::{IntegratedIdentity, SecurityError};

    pub(super) fn current_integrated_identity() -> Result<IntegratedIdentity, SecurityError> {
        Err(SecurityError::NotSupported(
            "Integrated authentication is only supported on Windows and Unix platforms".to_string(),
        ))
    }

    pub(super) fn current_thread_impersonates() -> Result<bool, SecurityError> {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_shows_the_principal() {
        let identity = IntegratedIdentity::new("alice@EXAMPLE.LOCAL".to_string());
        assert_eq!(format!("{identity:?}"), "IntegratedIdentity([REDACTED])");
        assert_eq!(identity.principal(), "alice@EXAMPLE.LOCAL");
    }

    #[test]
    fn identities_compare_by_principal_and_credential_cache() {
        let alice = IntegratedIdentity::new("alice@EXAMPLE.LOCAL".to_string());
        assert_eq!(alice, alice.clone());
        assert_ne!(
            alice,
            IntegratedIdentity::new("bob@EXAMPLE.LOCAL".to_string())
        );
        let cached = alice
            .clone()
            .with_credential_cache("FILE:/tmp/a".to_string());
        assert_eq!(cached.credential_cache(), "FILE:/tmp/a");
        assert_ne!(alice, cached);
        assert_ne!(
            cached,
            alice
                .clone()
                .with_credential_cache("FILE:/tmp/b".to_string())
        );
        assert!(!format!("{cached:?}").contains("tmp"));
    }

    #[cfg(windows)]
    #[test]
    fn the_process_identity_names_its_sid_and_logon_session() {
        assert!(!current_thread_impersonates().unwrap());
        let identity = current_integrated_identity().unwrap();
        let principal = identity.principal();
        assert!(principal.starts_with("sid:01"), "SIDs have revision 1");
        let (_, logon) = principal.split_once(";logon:").unwrap();
        assert_eq!(logon.len(), 16);
        assert_eq!(current_integrated_identity().unwrap(), identity);
    }

    #[cfg(windows)]
    #[test]
    fn another_thread_without_impersonation_has_the_process_identity() {
        let here = current_integrated_identity().unwrap();
        let there = std::thread::spawn(current_integrated_identity)
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(here, there);
    }
}
