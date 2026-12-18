// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Microsoft Entra access tokens for classic sqlcmd's `--authentication-method`.
//!
//! Native sqlcmd connects through its ODBC driver, which takes a token it was
//! handed (`SQL_COPT_SS_ACCESS_TOKEN`) as it takes the one `-G -P <file>` reads.
//! This module is where the token for the methods the driver has no keyword for
//! comes from: it builds the Azure SDK credential a method names, asks it for a
//! token for Azure SQL and returns the token for native sqlcmd to hand to the
//! driver.
//!
//! The methods, the inputs each takes and the names are go-sqlcmd's. See
//! [`Method`] for the methods here and [`Inputs`] for what each is given.
//!
//! Where it differs from go-sqlcmd:
//! - go takes the tenant, when `-U` gives none, and the audience from the
//!   server's login response. A token is acquired here before sqlcmd connects,
//!   so the tenant comes from `AZURE_TENANT_ID` and the audience from the name
//!   of the server ([`scope_for_server`]).
//! - A service principal's client certificate is not supported.
//! - The `Default` chain leaves out Visual Studio, Visual Studio Code and Azure
//!   PowerShell.

mod chain;
mod credentials;
mod error;
mod inputs;
mod method;

use std::sync::Arc;
use std::time::Duration;

use azure_core::credentials::TokenCredential;

pub use credentials::Programs;
pub use error::EntraError;
pub use inputs::{Env, Inputs, ProcessEnv, scope_for_server, split_client_and_tenant};
pub use method::Method;

/// An access token as the ODBC driver takes it: the token's characters as
/// UTF-16 code units, which it sends as they are.
///
/// Its `Debug` output never shows it, and its memory is cleared when it is
/// dropped.
pub struct Token(Vec<u16>);

impl Token {
    /// The token, as UTF-16 code units.
    pub fn units(&self) -> &[u16] {
        &self.0
    }

    /// The token, moved out of this value. The caller is then the one who
    /// clears it.
    pub fn into_units(mut self) -> Vec<u16> {
        std::mem::take(&mut self.0)
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(<hidden>)")
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        clear(&mut self.0);
    }
}

/// Overwrites `units` with zeros in a way the compiler may not drop.
pub fn clear(units: &mut [u16]) {
    for unit in units {
        // SAFETY: `unit` is a valid, aligned, exclusive reference.
        unsafe { std::ptr::write_volatile(unit, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// A token for the Azure SQL server `inputs.server` names, from the credential
/// `method` stands for. `timeout` bounds the whole request; `None` waits as long
/// as the credential does.
pub fn acquire_token(
    method: Method,
    inputs: &Inputs,
    timeout: Option<Duration>,
) -> Result<Token, EntraError> {
    acquire_token_with(method, inputs, &ProcessEnv, &None, timeout)
}

/// [`acquire_token`] with the environment and the way `az` and `azd` are run
/// given, for tests.
pub fn acquire_token_with(
    method: Method,
    inputs: &Inputs,
    env: &dyn Env,
    programs: &Programs,
    timeout: Option<Duration>,
) -> Result<Token, EntraError> {
    let credential = credentials::build(method, inputs, env, programs)?;
    request(credential, scope_for_server(&inputs.server), timeout)
}

/// Asks `credential` for a token for `scope`.
fn request(
    credential: Arc<dyn TokenCredential>,
    scope: &str,
    timeout: Option<Duration>,
) -> Result<Token, EntraError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| EntraError::Runtime(error.to_string()))?;
    let token = runtime.block_on(async {
        let scopes = [scope];
        let get = credential.get_token(&scopes, None);
        match timeout {
            Some(limit) => tokio::time::timeout(limit, get)
                .await
                .map_err(|_| EntraError::TimedOut(limit.as_secs()))?,
            None => get.await,
        }
        .map_err(|error| EntraError::Credential(error.to_string()))
    })?;
    Ok(Token(token.token.secret().encode_utf16().collect()))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::process::Output;

    use azure_core::Error;
    use azure_core::credentials::Secret;
    use azure_core::error::ErrorKind;
    use azure_identity::Executor;

    use super::chain::tests::Scripted;
    use super::inputs::tests::FakeEnv;
    use super::*;

    fn inputs(user: &str, password: &str) -> Inputs {
        Inputs {
            user: user.into(),
            password: password.into(),
            server: "s.database.windows.net".into(),
        }
    }

    fn text(token: &Token) -> String {
        String::from_utf16(token.units()).unwrap()
    }

    #[test]
    fn a_credentials_token_is_returned_as_utf16_for_the_audience_of_the_server() {
        let credential = Scripted::token("eyJ0b2tlbg");
        let token = request(
            credential.clone(),
            scope_for_server("s.database.windows.net"),
            None,
        )
        .unwrap();
        assert_eq!(text(&token), "eyJ0b2tlbg");
        assert_eq!(
            *credential.scopes.lock().unwrap(),
            ["https://database.windows.net/.default"]
        );
    }

    #[test]
    fn a_credential_that_fails_is_the_error() {
        let error = request(Scripted::failing("no way"), "scope", None).unwrap_err();
        assert!(matches!(error, EntraError::Credential(_)), "{error}");
        assert!(error.to_string().contains("no way"), "{error}");
    }

    #[test]
    fn a_request_that_takes_too_long_is_timed_out() {
        #[derive(Debug)]
        struct Slow;

        #[async_trait::async_trait]
        impl TokenCredential for Slow {
            async fn get_token(
                &self,
                _scopes: &[&str],
                _options: Option<azure_core::credentials::TokenRequestOptions<'_>>,
            ) -> azure_core::Result<azure_core::credentials::AccessToken> {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Err(Error::with_message(ErrorKind::Credential, "late"))
            }
        }
        let started = std::time::Instant::now();
        let error = request(Arc::new(Slow), "scope", Some(Duration::from_millis(200))).unwrap_err();
        assert!(matches!(error, EntraError::TimedOut(_)), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_token_is_cleared_when_it_goes() {
        let mut units: Vec<u16> = "secret".encode_utf16().collect();
        clear(&mut units);
        assert!(units.iter().all(|unit| *unit == 0));
        assert_eq!(format!("{:?}", Token(vec![1, 2])), "Token(<hidden>)");
    }

    /// Answers every program the way `az account get-access-token` does.
    #[derive(Debug)]
    struct FakeAz {
        token: &'static str,
        calls: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl Executor for FakeAz {
        async fn run(&self, program: &OsStr, args: &[&OsStr]) -> std::io::Result<Output> {
            let line = std::iter::once(program)
                .chain(args.iter().copied())
                .map(|part| part.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ");
            self.calls.lock().unwrap().push(line.clone());
            // `azd` and `az` print their tokens in different shapes.
            let json = if line.contains("azd") {
                format!(
                    r#"{{"token":"{}","expiresOn":"2099-01-01T00:00:00Z"}}"#,
                    self.token
                )
            } else {
                format!(
                    r#"{{"accessToken":"{}","expiresOn":"2099-01-01 00:00:00.000000","expires_on":4070908800,"tokenType":"Bearer"}}"#,
                    self.token
                )
            };
            Ok(Output {
                status: success(),
                stdout: json.into_bytes(),
                stderr: Vec::new(),
            })
        }
    }

    #[cfg(unix)]
    fn success() -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(0)
    }

    #[cfg(windows)]
    fn success() -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(0)
    }

    fn fake_az(token: &'static str) -> (Arc<FakeAz>, Programs) {
        let az = Arc::new(FakeAz {
            token,
            calls: Default::default(),
        });
        let programs: Programs = Some(az.clone());
        (az, programs)
    }

    #[test]
    fn the_azure_cli_method_asks_az_for_the_audience_of_the_server() {
        let (az, programs) = fake_az("from-az");
        let token = acquire_token_with(
            Method::AzCli,
            &inputs("", ""),
            &FakeEnv::default(),
            &programs,
            None,
        )
        .unwrap();
        assert_eq!(text(&token), "from-az");
        let calls = az.calls.lock().unwrap().join("\n");
        assert!(calls.contains("az"), "{calls}");
        assert!(calls.contains("https://database.windows.net"), "{calls}");
    }

    #[test]
    fn the_azure_developer_cli_method_asks_azd() {
        let (az, programs) = fake_az("from-azd");
        let token = acquire_token_with(
            Method::AzureDeveloperCli,
            &inputs("", ""),
            &FakeEnv::default(),
            &programs,
            None,
        )
        .unwrap();
        assert_eq!(text(&token), "from-azd");
        assert!(az.calls.lock().unwrap().join("\n").contains("azd"));
    }

    /// Needs a signed-in Azure CLI and network access, so it only runs on
    /// request: `cargo test -p mssql-sqlcmd --lib -- --ignored real_azure_cli`.
    #[test]
    #[ignore = "needs a signed-in Azure CLI"]
    fn a_real_azure_cli_token_is_for_azure_sql() {
        let token = acquire_token(
            Method::AzCli,
            &inputs("", ""),
            Some(Duration::from_secs(120)),
        )
        .expect("a token from the signed-in Azure CLI");
        let jwt = text(&token);
        let claims = jwt.split('.').nth(1).expect("a JWT has three parts");
        let json = String::from_utf8(base64url(claims)).unwrap();
        assert!(
            json.contains("\"aud\":\"https://database.windows.net"),
            "the audience is not Azure SQL's: {}",
            json.split("\"aud\"")
                .nth(1)
                .unwrap_or_default()
                .chars()
                .take(60)
                .collect::<String>()
        );
    }

    /// Needs a signed-in Azure CLI and network access, so it only runs on
    /// request: `cargo test -p mssql-sqlcmd --lib -- --ignored real_default`.
    #[test]
    #[ignore = "needs a signed-in Azure CLI"]
    fn a_real_default_chain_gets_a_token_from_the_azure_cli() {
        let started = std::time::Instant::now();
        let token = acquire_token(
            Method::Default,
            &inputs("", ""),
            Some(Duration::from_secs(120)),
        )
        .expect("a token from the default chain");
        eprintln!("the default chain took {:?}", started.elapsed());
        assert_eq!(text(&token).split('.').count(), 3);
    }

    /// The bytes of base64url `text`, which JWT parts are in.
    fn base64url(text: &str) -> Vec<u8> {
        let mut bits = 0u32;
        let mut count = 0;
        let mut bytes = Vec::new();
        for c in text.bytes() {
            let value = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'-' | b'+' => 62,
                b'_' | b'/' => 63,
                _ => continue,
            };
            bits = (bits << 6) | u32::from(value);
            count += 6;
            if count >= 8 {
                count -= 8;
                bytes.push((bits >> count) as u8);
                bits &= (1 << count) - 1;
            }
        }
        bytes
    }

    #[test]
    fn the_methods_that_need_a_client_id_say_so() {
        for method in [
            Method::ServicePrincipal,
            Method::ClientAssertion,
            Method::AzurePipelines,
            Method::WorkloadIdentity,
        ] {
            let error = acquire_token_with(
                method,
                &inputs("", "secret"),
                &FakeEnv::default(),
                &None,
                None,
            )
            .unwrap_err();
            assert!(
                matches!(error, EntraError::MissingClientId(_)),
                "{method:?}: {error}"
            );
            assert!(error.to_string().contains(method.name()), "{error}");
        }
    }

    #[test]
    fn the_tenant_comes_from_the_user_name_or_the_environment() {
        let error = acquire_token_with(
            Method::ServicePrincipal,
            &inputs("app", "secret"),
            &FakeEnv::default(),
            &None,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                EntraError::MissingTenantId {
                    variable: "AZURE_TENANT_ID",
                    ..
                }
            ),
            "{error}"
        );

        // With one given, the next thing that is missing is what is reported.
        let error = acquire_token_with(
            Method::ServicePrincipal,
            &inputs("app@00000000-0000-0000-0000-000000000000", ""),
            &FakeEnv::default(),
            &None,
            None,
        )
        .unwrap_err();
        assert!(matches!(error, EntraError::MissingSecret { .. }), "{error}");

        let error = acquire_token_with(
            Method::ServicePrincipal,
            &inputs("app", ""),
            &FakeEnv::with(&[("AZURE_TENANT_ID", "00000000-0000-0000-0000-000000000000")]),
            &None,
            None,
        )
        .unwrap_err();
        assert!(matches!(error, EntraError::MissingSecret { .. }), "{error}");
    }

    #[test]
    fn a_client_certificate_is_refused_and_not_ignored() {
        let env = FakeEnv::with(&[("AZURE_CLIENT_CERTIFICATE_PATH", "/tmp/cert.pem")]);
        let error = acquire_token_with(
            Method::ServicePrincipal,
            &inputs("app@00000000-0000-0000-0000-000000000000", "secret"),
            &env,
            &None,
            None,
        )
        .unwrap_err();
        assert!(matches!(error, EntraError::Unsupported { .. }), "{error}");
    }

    #[test]
    fn the_pipelines_method_needs_its_variables() {
        let env = FakeEnv::with(&[
            ("AZURESUBSCRIPTION_CLIENT_ID", "client"),
            (
                "AZURESUBSCRIPTION_TENANT_ID",
                "00000000-0000-0000-0000-000000000000",
            ),
        ]);
        let error = acquire_token_with(Method::AzurePipelines, &inputs("", ""), &env, &None, None)
            .unwrap_err();
        assert!(
            matches!(
                error,
                EntraError::MissingVariable {
                    variable: "AZURESUBSCRIPTION_SERVICE_CONNECTION_ID",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn the_workload_identity_method_needs_its_token_file() {
        let env = FakeEnv::with(&[
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_TENANT_ID", "00000000-0000-0000-0000-000000000000"),
        ]);
        let error =
            acquire_token_with(Method::WorkloadIdentity, &inputs("", ""), &env, &None, None)
                .unwrap_err();
        assert!(
            matches!(
                error,
                EntraError::MissingVariable {
                    variable: "AZURE_FEDERATED_TOKEN_FILE",
                    ..
                }
            ),
            "{error}"
        );
    }

    #[test]
    fn the_environment_method_reports_the_first_variable_it_lacks() {
        let error = acquire_token_with(
            Method::Environment,
            &inputs("", ""),
            &FakeEnv::default(),
            &None,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                EntraError::MissingVariable {
                    variable: "AZURE_TENANT_ID",
                    ..
                }
            ),
            "{error}"
        );

        let env = FakeEnv::with(&[
            ("AZURE_TENANT_ID", "00000000-0000-0000-0000-000000000000"),
            ("AZURE_CLIENT_ID", "client"),
            ("AZURE_USERNAME", "someone"),
        ]);
        let error = acquire_token_with(Method::Environment, &inputs("", ""), &env, &None, None)
            .unwrap_err();
        assert!(matches!(error, EntraError::Unsupported { .. }), "{error}");
    }

    #[test]
    fn a_secret_given_is_never_in_an_error() {
        let error = acquire_token_with(
            Method::ServicePrincipal,
            &inputs("app@not-a-tenant!", "hunter2-secret"),
            &FakeEnv::default(),
            &None,
            None,
        )
        .unwrap_err();
        assert!(!error.to_string().contains("hunter2-secret"), "{error}");
        let _ = Secret::from("unused");
    }
}
