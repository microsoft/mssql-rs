// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Microsoft Entra authentication (`-G`) in `sqlcmd diagnose`.
//!
//! An access token that sqlcmd reads from a file (`-G -P <file>`, without
//! `-U`) is sent as sqlcmd sends it. Integrated authentication (`-G` without
//! `-U` or `-P`) and the methods a data source names (service principal,
//! managed identity, interactive sign-in) acquire their token through the
//! shared credential providers of `mssql-tds` (`azure-authentication`
//! feature), which the client calls when the server asks for it
//! ([`Acquiring`]). `ActiveDirectoryPassword` has no credential provider yet:
//! the client goes as far as the server's request for a token
//! ([`TokenRequest`]), and the login is not evaluated. No token or credential
//! is ever reported.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use mssql_tds::connection::client_context::{
    CloneableEntraIdTokenFactory, EntraIdTokenFactory, TdsAuthenticationMethod,
};
use mssql_tds::core::TdsResult;
use mssql_tds::error::Error;

use super::Authentication;

/// The largest access token file sqlcmd reads (`ACCESSTOKEN_MAX`).
pub const ACCESS_TOKEN_FILE_MAX: u64 = 1_048_576;

/// An access token, as sqlcmd reads it from the file `-P` names. Its `Debug`
/// output never shows it, and it cannot be copied: the one value moves to the
/// client.
pub struct AccessToken(String);

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccessToken(..)")
    }
}

impl AccessToken {
    /// The token, to hand to the client.
    pub fn into_inner(self) -> String {
        self.0
    }
}

/// Why the access token in the file `-P` names cannot be sent as sqlcmd
/// sends it.
#[derive(Debug)]
pub enum TokenFileError {
    /// There is no file at the path.
    NotFound(std::io::Error),
    /// The file could not be read.
    Unreadable(std::io::Error),
    /// The file is larger than sqlcmd reads ([`ACCESS_TOKEN_FILE_MAX`]).
    TooLarge(u64),
    /// The file is not UTF-16LE text (an odd number of bytes, or an unpaired
    /// surrogate), the form in which sqlcmd passes the token to the driver.
    NotUtf16,
    /// The file was not read within the time limit: a pipe no one writes to,
    /// or a share that does not answer.
    TimedOut,
}

impl TokenFileError {
    /// The error code connection input reports.
    pub fn code(&self) -> &'static str {
        match self {
            TokenFileError::NotFound(_) => "accessTokenFileNotFound",
            TokenFileError::Unreadable(_) => "accessTokenFileUnreadable",
            TokenFileError::TooLarge(_) => "accessTokenFileTooLarge",
            TokenFileError::NotUtf16 => "accessTokenFileNotUtf16",
            TokenFileError::TimedOut => "accessTokenFileTimedOut",
        }
    }
}

/// Reads the access token as sqlcmd does: the file's bytes, which sqlcmd
/// passes to the driver as they are and the driver sends as the token, so
/// they are UTF-16LE. The client sends the token it is given as UTF-16LE, so
/// it sends the same bytes.
pub fn read_access_token(path: &Path) -> Result<AccessToken, TokenFileError> {
    use std::io::Read;
    // Opened first, as sqlcmd opens it: what cannot be opened (a directory,
    // on Windows) cannot be read, whatever its size.
    let mut file = std::fs::File::open(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => TokenFileError::NotFound(error),
        _ => TokenFileError::Unreadable(error),
    })?;
    let size = file.metadata().map_err(TokenFileError::Unreadable)?.len();
    if size > ACCESS_TOKEN_FILE_MAX {
        return Err(TokenFileError::TooLarge(size));
    }
    // At most one byte more than sqlcmd reads: a file that grew since is
    // still too large. The buffer takes the file's size at once; a pipe or a
    // device reports none.
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    file.by_ref()
        .take(ACCESS_TOKEN_FILE_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(TokenFileError::Unreadable)?;
    let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if read > ACCESS_TOKEN_FILE_MAX {
        return Err(TokenFileError::TooLarge(read));
    }
    if bytes.len() % 2 != 0 {
        return Err(TokenFileError::NotUtf16);
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair));
    let mut token = String::with_capacity(bytes.len() / 2);
    for c in char::decode_utf16(units) {
        token.push(c.map_err(|_| TokenFileError::NotUtf16)?);
    }
    Ok(AccessToken(token))
}

/// Stands in for the credential provider of a method that needs one: it
/// records that the server asked for a token, which comes after pre-login,
/// TLS and the login request, and gets none, so the login stops there. The
/// authority and resource the server names are not looked at.
#[derive(Clone, Debug, Default)]
pub struct TokenRequest(Arc<AtomicBool>);

impl TokenRequest {
    /// Whether the server asked for a token.
    pub fn made(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// A request the server already made, for tests that replay an attempt.
    #[cfg(test)]
    pub(crate) fn already_made() -> Self {
        let request = Self::default();
        request.0.store(true, Ordering::SeqCst);
        request
    }
}

#[async_trait]
impl EntraIdTokenFactory for TokenRequest {
    async fn create_token(
        &self,
        _spn: String,
        _sts_url: String,
        _auth_method: TdsAuthenticationMethod,
    ) -> TdsResult<Vec<u8>> {
        self.0.store(true, Ordering::SeqCst);
        Err(Error::UsageError(
            "sqlcmd diagnose does not acquire Microsoft Entra tokens".to_string(),
        ))
    }
}

/// Whether the credential provider failed to give the token the server asked
/// for, which the client's own error does not say: a failed login after a
/// token was sent is the server's.
#[derive(Clone, Debug, Default)]
pub struct TokenAcquisition(Arc<AtomicBool>);

impl TokenAcquisition {
    /// Whether the provider was asked for a token and returned an error.
    pub fn failed(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// A credential provider that acquires the token, with a note of whether it
/// failed to. A failure ends the login there (see the implementation) and is
/// reported without the provider's own error.
pub struct Acquiring {
    acquisition: TokenAcquisition,
    provider: Box<dyn CloneableEntraIdTokenFactory>,
}

impl Acquiring {
    /// `provider`'s outcome is recorded in `acquisition`.
    pub fn new(
        acquisition: TokenAcquisition,
        provider: Box<dyn CloneableEntraIdTokenFactory>,
    ) -> Self {
        Self {
            acquisition,
            provider,
        }
    }
}

impl std::fmt::Debug for Acquiring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Acquiring(..)")
    }
}

impl Clone for Acquiring {
    fn clone(&self) -> Self {
        Self {
            acquisition: self.acquisition.clone(),
            provider: self.provider.clone_box(),
        }
    }
}

#[async_trait]
impl EntraIdTokenFactory for Acquiring {
    async fn create_token(
        &self,
        spn: String,
        sts_url: String,
        auth_method: TdsAuthenticationMethod,
    ) -> TdsResult<Vec<u8>> {
        match self.provider.create_token(spn, sts_url, auth_method).await {
            Ok(token) => Ok(token),
            Err(_) => {
                self.acquisition.0.store(true, Ordering::SeqCst);
                // A token the provider cannot give would not come on another
                // transport either, and the client tries the next one after
                // any transient error (a `ConnectionError`, which is how the
                // providers report most failures): it would ask again, and
                // show an interactive sign-in a second time, and the error
                // the attempt ends on would be the last transport's. This one
                // ends it. The provider's own error, which can name the
                // tenant, the application or the account, goes no further.
                Err(Error::UsageError(
                    "the credential provider did not give a Microsoft Entra token".to_string(),
                ))
            }
        }
    }
}

/// The shared credential provider for `authentication`, or `None` for a
/// method that has none here: `ActiveDirectoryPassword` still has no
/// provider, and the others are not Microsoft Entra token methods.
/// `login_timeout_secs` bounds how long Windows retries a transient
/// failure of the integrated sign-in. Constructing a provider acquires
/// nothing: a token is requested when the server asks for it.
pub(super) fn credential_provider(
    authentication: &Authentication,
    login_timeout_secs: Option<u32>,
    server: &str,
) -> Option<Box<dyn CloneableEntraIdTokenFactory>> {
    use mssql_tds::security::azure_authentication::{
        AzureTokenFactory, CredentialConfig, IntegratedTokenFactory, Secret,
    };
    match authentication {
        Authentication::EntraIntegrated => {
            Some(Box::new(IntegratedTokenFactory::new(login_timeout_secs)))
        }
        Authentication::EntraServicePrincipal { client_id, secret } => Some(Box::new(
            AzureTokenFactory::new(CredentialConfig::ServicePrincipalSecret {
                client_id: client_id.clone(),
                secret: Secret::from(secret.clone()),
            }),
        )),
        Authentication::EntraManagedIdentity { client_id } => Some(Box::new(
            AzureTokenFactory::new(CredentialConfig::ManagedIdentity {
                client_id: client_id.clone(),
            }),
        )),
        // The sign-in window exists on Windows only, as in the ODBC driver;
        // elsewhere that driver signs in as the operating-system identity.
        #[cfg(windows)]
        Authentication::EntraInteractive { login_hint } => Some(Box::new(
            mssql_tds::security::azure_authentication::InteractiveTokenFactory::new(
                login_hint.clone(),
                server.to_string(),
            ),
        )),
        #[cfg(not(windows))]
        Authentication::EntraInteractive { .. } => {
            let _ = server;
            Some(Box::new(IntegratedTokenFactory::new(login_timeout_secs)))
        }
        _ => None,
    }
}

/// Token files for tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A new path in the temporary directory, for a file of `kind`.
    fn temp_path(kind: &str) -> PathBuf {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        std::env::temp_dir().join(format!(
            "mssql-sqlcmd-{kind}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ))
    }

    /// A file in the temporary directory, removed when dropped.
    pub(crate) struct TempFile(pub(crate) PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A new temporary file holding `bytes`.
    pub(crate) fn file_with(bytes: &[u8]) -> TempFile {
        let path = temp_path("token");
        std::fs::write(&path, bytes).unwrap();
        TempFile(path)
    }

    /// An empty directory in the temporary directory, removed when dropped.
    pub(crate) struct TempDirectory(pub(crate) PathBuf);

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    /// A new empty temporary directory: a path sqlcmd cannot read a token
    /// from. Its path has no trailing separator, which Windows would report
    /// as not found.
    pub(crate) fn directory() -> TempDirectory {
        let path = temp_path("token-directory");
        std::fs::create_dir(&path).unwrap();
        TempDirectory(path)
    }

    /// A FIFO in the temporary directory that no one writes to: a reader's
    /// open waits for a writer. Dropped, it lets a reader still waiting go
    /// (to an empty read) and is removed.
    #[cfg(unix)]
    pub(crate) struct Fifo(pub(crate) PathBuf);

    #[cfg(unix)]
    impl Fifo {
        pub(crate) fn new() -> Self {
            use std::os::unix::ffi::OsStrExt;
            let path = temp_path("token-fifo");
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: `c_path` is a valid NUL-terminated path.
            let made = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(made, 0, "mkfifo: {}", std::io::Error::last_os_error());
            Fifo(path)
        }
    }

    #[cfg(unix)]
    impl Drop for Fifo {
        fn drop(&mut self) {
            use std::os::unix::fs::OpenOptionsExt;
            // Without blocking: with no reader waiting this just fails.
            drop(
                std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&self.0),
            );
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// `text` as UTF-16LE bytes, the form sqlcmd's token files take.
    pub(crate) fn utf16le(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{directory, file_with, utf16le};
    use super::*;

    #[test]
    fn a_utf16le_file_is_the_token_the_client_sends_back_as_its_bytes() {
        let file = file_with(&utf16le("eyJ0eXAi.eyJhdWQi.c2ln"));
        let token = read_access_token(&file.0).unwrap().into_inner();
        assert_eq!(token, "eyJ0eXAi.eyJhdWQi.c2ln");
        assert_eq!(utf16le(&token), std::fs::read(&file.0).unwrap());
    }

    #[test]
    fn a_token_never_shows_in_debug_output() {
        let file = file_with(&utf16le("secret-token-value"));
        let token = read_access_token(&file.0).unwrap();
        assert!(!format!("{token:?}").contains("secret"));
    }

    #[test]
    fn files_sqlcmd_cannot_send_are_told_apart() {
        let missing = std::env::temp_dir().join("mssql-sqlcmd-no-such-token-file");
        assert_eq!(
            read_access_token(&missing).unwrap_err().code(),
            "accessTokenFileNotFound"
        );
        let odd = file_with(b"abc");
        assert_eq!(
            read_access_token(&odd.0).unwrap_err().code(),
            "accessTokenFileNotUtf16"
        );
        // An unpaired surrogate is not text either.
        let surrogate = file_with(&[0x00, 0xD8, 0x41, 0x00]);
        assert_eq!(
            read_access_token(&surrogate.0).unwrap_err().code(),
            "accessTokenFileNotUtf16"
        );
        let max = usize::try_from(ACCESS_TOKEN_FILE_MAX).unwrap();
        let big = file_with(&vec![0x41; max + 2]);
        match read_access_token(&big.0) {
            Err(TokenFileError::TooLarge(size)) => assert_eq!(size, ACCESS_TOKEN_FILE_MAX + 2),
            other => panic!("{other:?}"),
        }
        // As large as sqlcmd reads is not too large.
        let largest = file_with(&vec![0x41; max]);
        assert!(read_access_token(&largest.0).is_ok());
        // A directory is not a file to read.
        let directory = directory();
        assert_eq!(
            read_access_token(&directory.0).unwrap_err().code(),
            "accessTokenFileUnreadable"
        );
    }

    /// A device or a pipe reports no size, so the size check passes it: what
    /// it gives is still read only up to one byte more than sqlcmd reads.
    #[cfg(unix)]
    #[test]
    fn a_file_with_no_size_is_still_read_only_up_to_the_limit() {
        match read_access_token(Path::new("/dev/zero")) {
            Err(TokenFileError::TooLarge(read)) => assert_eq!(read, ACCESS_TOKEN_FILE_MAX + 1),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_token_request_is_recorded_and_gets_no_token() {
        let request = TokenRequest::default();
        // The client holds its own clone of the factory.
        let registered = request.clone();
        assert!(!request.made());
        let factory: &dyn EntraIdTokenFactory = &registered;
        let result = factory
            .create_token(
                "https://database.windows.net/".to_string(),
                "https://login.microsoftonline.com/tenant/".to_string(),
                TdsAuthenticationMethod::ActiveDirectoryPassword,
            )
            .await;
        assert!(result.is_err());
        assert!(request.made());
    }

    /// A provider that gives a token, or fails with an error that names the
    /// tenant.
    #[derive(Clone)]
    struct Provider(Result<&'static str, &'static str>);

    #[async_trait]
    impl EntraIdTokenFactory for Provider {
        async fn create_token(
            &self,
            _spn: String,
            _sts_url: String,
            _auth_method: TdsAuthenticationMethod,
        ) -> TdsResult<Vec<u8>> {
            match self.0 {
                Ok(token) => Ok(testing::utf16le(token)),
                Err(text) => Err(Error::ConnectionError(text.to_string())),
            }
        }
    }

    async fn ask(provider: &Acquiring) -> TdsResult<Vec<u8>> {
        let factory: &dyn EntraIdTokenFactory = provider;
        factory
            .create_token(
                "https://database.windows.net/".to_string(),
                "https://login.microsoftonline.com/tenant/".to_string(),
                TdsAuthenticationMethod::ActiveDirectoryServicePrincipal,
            )
            .await
    }

    #[tokio::test]
    async fn a_token_the_provider_gives_goes_to_the_client_and_is_not_a_failure() {
        let acquisition = TokenAcquisition::default();
        let provider = Acquiring::new(acquisition.clone(), Box::new(Provider(Ok("token"))));
        assert_eq!(ask(&provider).await.unwrap(), testing::utf16le("token"));
        assert!(!acquisition.failed());
    }

    /// The client tries the next transport after a transient error (a
    /// `ConnectionError`, how the providers report most failures), which would
    /// ask the provider again, show an interactive window a second time and end
    /// the attempt on the last transport's error. A failure is therefore
    /// another kind of error, which ends the login, and it carries nothing of
    /// the provider's.
    #[tokio::test]
    async fn a_provider_that_fails_ends_the_login_and_its_error_goes_no_further() {
        let acquisition = TokenAcquisition::default();
        let provider = Acquiring::new(
            acquisition.clone(),
            Box::new(Provider(Err("AADSTS7000215 for tenant sentinel-tenant"))),
        );
        let error = ask(&provider).await.unwrap_err();
        assert!(acquisition.failed());
        assert!(matches!(error, Error::UsageError(_)), "{error:?}");
        assert!(!error.to_string().contains("sentinel-tenant"), "{error}");
        assert!(!error.to_string().contains("AADSTS"), "{error}");
        // A clone, as the client holds, shares the note.
        let held = provider.clone();
        assert!(ask(&held).await.is_err());
        assert!(acquisition.failed());
    }

    /// Diagnose's tests register stand-in providers, so this is the only test
    /// of which methods the shared ones are made for.
    #[test]
    fn only_the_methods_that_acquire_a_token_have_a_shared_provider() {
        let provider_for = |authentication: &Authentication| {
            credential_provider(authentication, Some(8), "tcp:db01,1433").is_some()
        };
        let acquiring = [
            Authentication::EntraIntegrated,
            Authentication::EntraServicePrincipal {
                client_id: "id".to_string(),
                secret: "secret".to_string(),
            },
            Authentication::EntraManagedIdentity { client_id: None },
            Authentication::EntraInteractive { login_hint: None },
        ];
        for authentication in &acquiring {
            assert!(
                authentication.acquires_token() && provider_for(authentication),
                "{authentication:?}"
            );
        }
        let others = [
            Authentication::SqlPassword {
                user: "sa".to_string(),
                password: "x".to_string(),
            },
            Authentication::Integrated,
            Authentication::EntraPassword {
                user: "alice@contoso.com".to_string(),
                password: "x".to_string(),
            },
            Authentication::EntraAccessToken {
                file: "token".to_string(),
            },
            Authentication::Other {
                name: "ActiveDirectoryDeviceCode".to_string(),
            },
        ];
        for authentication in &others {
            assert!(
                !authentication.acquires_token() && !provider_for(authentication),
                "{authentication:?}"
            );
        }
    }

    /// The shared service-principal provider, not a stand-in, behind the
    /// wrapper: a server-provided authority it refuses (not HTTPS) fails
    /// before any request is made, so no network is needed, and the failure
    /// is the wrapper's: noted, and with neither the secret, the client id
    /// nor the authority in what goes on.
    #[tokio::test]
    async fn the_shared_service_principal_provider_fails_through_the_wrapper_without_a_request() {
        let acquisition = TokenAcquisition::default();
        let authentication = Authentication::EntraServicePrincipal {
            client_id: "sentinel-client-id".to_string(),
            secret: "Sentinel-client-secret".to_string(),
        };
        let provider = Acquiring::new(
            acquisition.clone(),
            credential_provider(&authentication, None, "tcp:db01,1433").unwrap(),
        );
        let factory: &dyn EntraIdTokenFactory = &provider;
        let error = factory
            .create_token(
                "https://database.windows.net/".to_string(),
                "http://sentinel-authority.invalid/sentinel-tenant".to_string(),
                TdsAuthenticationMethod::ActiveDirectoryServicePrincipal,
            )
            .await
            .unwrap_err();
        assert!(acquisition.failed());
        assert!(matches!(error, Error::UsageError(_)), "{error:?}");
        for sentinel in ["sentinel", "Sentinel"] {
            assert!(!error.to_string().contains(sentinel), "{error}");
        }
    }
}
