// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::connection::blocking::off_runtime_thread;
use crate::connection::client_context::{ClientContext, TdsAuthenticationMethod, TransportContext};
use crate::connection::connect_stage;
use crate::connection::dns_cache::Resolution;
use crate::connection::session_recovery::SessionRecoveryData;
use crate::core::{EncryptionSetting, NegotiatedEncryptionSetting, TdsResult, Version};
use crate::error::{Error, SqlInfoMessage, SqlServerDiagnostics};
use crate::handler::sspi_handler::SspiAuthHandler;
use crate::io::packet_reader::TdsPacketReader;
use crate::io::reader_writer::NetworkReaderWriter;
use crate::io::token_stream::TdsTokenStreamReader;
use crate::message::login::{
    EnvChangeProperties, Feature, FeatureExtension, FeaturesRequest, FedAuthTokenRequest,
    LoginRequest, LoginRequestModel, LoginResponse, LoginResponseModel, LoginResponseStatus,
    SspiRequest,
};
use crate::message::login_options::TdsVersion;
use crate::message::messages::Request;
use crate::message::prelogin::{
    EncryptionType, PreloginRequest, PreloginRequestModel, PreloginResponse,
};
use crate::token::data_classification::DataClassificationVersion;
use crate::token::login_ack::LoginAckToken;
use crate::token::tokens::{SessionStateToken, SqlCollation};
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{debug, warn};
use uuid::Uuid;

pub(crate) struct HandlerFactory {
    pub(crate) context: ClientContext,
    /// Recovery data for session reconnection, passed separately from ClientContext
    /// since it is internal-only state not meant for library consumers.
    pub(crate) recovery_data: Option<Box<SessionRecoveryData>>,
    /// What the transport resolved a TCP host to; the login's DNS caching
    /// verdict publishes or removes it.
    pub(crate) dns_resolution: Option<Resolution>,
    /// Set for a diagnostic attempt that stops before login: the login
    /// handler sets it to `true` when it stops there.
    pub(crate) stop_before_login: Option<AtomicBool>,
}

impl HandlerFactory {
    /// Whether the login handler took the diagnostic stop before login.
    pub(crate) fn stopped_before_login(&self) -> bool {
        self.stop_before_login
            .as_ref()
            .is_some_and(|stopped| stopped.load(Ordering::Relaxed))
    }

    pub(crate) fn prelogin_handler(&self) -> PreloginHandler<'_> {
        PreloginHandler { factory: self }
    }

    pub(crate) fn login_handler<'a>(
        &'a self,
        prelogin_fedauth_supported: bool,
        login_stage: &'a tracing::Span,
        integrated: Option<IntegratedLogin>,
    ) -> LoginHandler<'a> {
        LoginHandler {
            factory: self,
            prelogin_fedauth_supported,
            login_stage,
            integrated,
        }
    }

    pub(crate) fn session_handler<'a>(
        &'a self,
        transport_context: &'a TransportContext,
    ) -> SessionHandler<'a, 'a> {
        SessionHandler {
            factory: self,
            transport_context,
        }
    }

    fn create_login_request<'a, 'b>(
        &'a self,
        prelogin_fedauth_supported: bool,
        transport_context: &'b TransportContext,
    ) -> LoginRequest<'a>
    where
        'b: 'a,
    {
        let model = self.create_login_model(prelogin_fedauth_supported, transport_context);
        LoginRequest { model }
    }

    fn create_login_model<'a, 'b>(
        &'a self,
        prelogin_fedauth_supported: bool,
        transport_context: &'b TransportContext,
    ) -> LoginRequestModel<'a>
    where
        'b: 'a,
    {
        LoginRequestModel::from_context(
            &self.context,
            prelogin_fedauth_supported,
            transport_context,
            self.recovery_data.as_deref(),
        )
    }

    fn create_login_response(&self) -> LoginResponse {
        LoginResponse::new()
    }
}

// The settings that can be negotiated during and after the login process as well.
#[derive(Debug)]
pub(crate) struct NegotiatedSettings {
    pub client_connection_id: Uuid,
    pub session_settings: SessionSettings,
    pub database_collation: SqlCollation,
    pub language: String,
    pub database: String,
    /// The database / language / collation negotiated at login. Captured once at
    /// construction and never mutated, so a connection reset (RESETCONNECTION)
    /// can restore the current values back to these login defaults.
    login_database: String,
    login_language: String,
    login_database_collation: SqlCollation,
    /// Character-set name from the login `CHARACTER_SET` `ENVCHANGE`, surfaced
    /// as `SQL_COLLATION_SEQ`. `None` when the server sends a `SQL_COLLATION`
    /// change instead, which modern servers do.
    pub char_set: Option<String>,
    /// TDS version from LoginAckToken, captured for session recovery validation.
    pub login_ack_tds_version: Option<TdsVersion>,
    /// Server program version from LoginAckToken, captured for session recovery validation.
    pub login_ack_server_version: Option<Version>,
    /// The instance name the server reported in the `ServerName` field of the
    /// INFO tokens it sent during login (`@@SERVERNAME`). Captured here rather
    /// than read back from `TdsClient::info_messages`, which is cleared at the
    /// start of every command and is empty on a pooled connection.
    pub server_reported_name: Option<String>,
    /// Counts every `ENV_DATABASE` the server has reported, plus every restore
    /// to login defaults.
    ///
    /// The name alone cannot detect every database change: `USE [master]` while
    /// already in `master` still produces an `ENVCHANGE`, and msodbcsql flags
    /// its `USER_NAME()` cache for refresh on *any* `ENV_DATABASE` token
    /// without comparing names (`sqlctokn.cpp:2866-2882`). Combined with an
    /// `EXECUTE AS`, that same-name event is the only signal that the database
    /// principal may have changed. Consumers caching per-database state pair
    /// this with the name so a same-name event still invalidates.
    pub database_change_count: u64,
    /// Whether any database collation this session has reported, at login or in
    /// a later `ENVCHANGE`, compared case-sensitively (`fIgnoreCase` clear).
    ///
    /// Sticky, as msodbcsql's `SERVCAP_ANSICASESENSITIVE` is: it only ever sets
    /// that flag (`sqlctokn.cpp:2994-2998`), so a connection that has used a
    /// case-sensitive database keeps reporting `SQL_IC_SENSITIVE` after
    /// switching back. Survives a connection reset and session recovery.
    pub case_sensitive_collation_seen: bool,
}

impl NegotiatedSettings {
    pub(crate) fn vector_version(&self) -> u8 {
        self.session_settings
            .supported_features
            .iter()
            .find(|f| f.feature_identifier() == FeatureExtension::Vector && f.is_acknowledged())
            .map_or(0, |f| f.negotiated_version())
    }

    fn new(
        session_settings: SessionSettings,
        database_collation: SqlCollation,
        language: String,
        database: String,
        char_set: Option<String>,
        login_ack_tds_version: Option<TdsVersion>,
        login_ack_server_version: Option<Version>,
    ) -> Self {
        NegotiatedSettings {
            client_connection_id: Uuid::nil(),
            session_settings,
            database_collation,
            login_database: database.clone(),
            login_language: language.clone(),
            login_database_collation: database_collation,
            language,
            database,
            char_set,
            login_ack_tds_version,
            login_ack_server_version,
            server_reported_name: None,
            database_change_count: 0,
            case_sensitive_collation_seen: !database_collation.ignore_case(),
        }
    }

    /// Records a database collation the server reported in an `ENVCHANGE`.
    pub(crate) fn apply_database_collation(&mut self, collation: SqlCollation) {
        self.database_collation = collation;
        self.case_sensitive_collation_seen |= !collation.ignore_case();
    }

    /// Restores the current database / language / collation to the values
    /// negotiated at login. Called when the server acknowledges a connection
    /// reset (RESETCONNECTION / RESETCONNECTIONSKIPTRAN), which returns the
    /// session to its login defaults.
    pub(crate) fn restore_login_defaults(&mut self) {
        self.database = self.login_database.clone();
        self.language = self.login_language.clone();
        self.database_collation = self.login_database_collation;
        // Counted like a server-reported change: the session's database is
        // being replaced, so per-database caches must not survive it even when
        // the login default happens to be the database already in use.
        self.database_change_count = self.database_change_count.wrapping_add(1);
    }

    /// Check if session recovery was acknowledged by the server in FEATUREEXTACK.
    pub(crate) fn is_session_recovery_acknowledged(&self) -> bool {
        self.session_settings
            .supported_features
            .iter()
            .any(|f| f.feature_identifier() == FeatureExtension::SRecovery && f.is_acknowledged())
    }

    /// Raw FEATUREEXTACK session-recovery baseline the server sent at login,
    /// which must be echoed back in the reconnect LOGIN7's initial state block.
    pub(crate) fn session_recovery_initial_state(&self) -> Option<&[u8]> {
        self.session_settings
            .supported_features
            .iter()
            .find(|f| f.feature_identifier() == FeatureExtension::SRecovery && f.is_acknowledged())
            .and_then(|f| f.session_recovery_initial_state())
    }

    /// Check if Always Encrypted (column encryption) was acknowledged by the
    /// server in FEATUREEXTACK.
    pub(crate) fn is_column_encryption_supported(&self) -> bool {
        self.session_settings.supported_features.iter().any(|f| {
            f.feature_identifier() == FeatureExtension::AlwaysEncrypted && f.is_acknowledged()
        })
    }

    #[allow(dead_code)]
    pub(crate) fn clone_for_mars_session(&self) -> Self {
        let Self {
            client_connection_id,
            session_settings,
            database_collation,
            language,
            database,
            login_database,
            login_language,
            login_database_collation,
            char_set,
            login_ack_tds_version,
            login_ack_server_version,
            server_reported_name,
            database_change_count,
            case_sensitive_collation_seen,
        } = self;
        Self {
            client_connection_id: *client_connection_id,
            session_settings: session_settings.clone_for_mars_session(),
            database_collation: *database_collation,
            language: language.clone(),
            database: database.clone(),
            login_database: login_database.clone(),
            login_language: login_language.clone(),
            login_database_collation: *login_database_collation,
            char_set: char_set.clone(),
            login_ack_tds_version: *login_ack_tds_version,
            login_ack_server_version: *login_ack_server_version,
            server_reported_name: server_reported_name.clone(),
            database_change_count: *database_change_count,
            case_sensitive_collation_seen: *case_sensitive_collation_seen,
        }
    }

    /// Moves the settings out, leaving a stand-in that owns no allocations.
    #[allow(dead_code)]
    pub(crate) fn take(&mut self) -> Self {
        let empty = SessionSettings {
            packet_size: 0,
            user_name: String::new(),
            supported_features: Vec::new(),
            mars_enabled: false,
            pre_login_has_fedauth_supported: false,
            negotiated_encryption_settings: NegotiatedEncryptionSetting::NoEncryption,
        };
        let stand_in = Self::new(
            empty,
            SqlCollation::default(),
            String::new(),
            String::new(),
            None,
            None,
            None,
        );
        std::mem::replace(self, stand_in)
    }
}

// The settings of the session that are negotiated during the login process. They dont change after login.
#[derive(Debug)]
pub(crate) struct SessionSettings {
    pub packet_size: u32,
    #[allow(dead_code)] // populated during login, consumed by future session introspection
    pub user_name: String,
    pub(crate) supported_features: Vec<Box<dyn Feature>>,
    #[allow(dead_code)] // populated during login, consumed by future MARS support
    pub(crate) mars_enabled: bool,
    #[allow(dead_code)] // populated during login, consumed by future auth flow
    pub pre_login_has_fedauth_supported: bool,
    #[allow(dead_code)] // populated during login, consumed by future encryption tracking
    pub negotiated_encryption_settings: NegotiatedEncryptionSetting,
}

impl SessionSettings {
    pub(crate) fn json_version(&self) -> Option<u8> {
        self.supported_features
            .iter()
            .find(|feature| feature.feature_identifier() == FeatureExtension::Json)
            .map(|feature| feature.negotiated_version())
            .filter(|version| *version != 0)
    }

    /// Data Classification version the server enabled at login, which fixes
    /// the `0xA3` token layout for the connection. `None` when the feature was
    /// not requested, not acknowledged, or acknowledged as disabled.
    pub(crate) fn data_classification_version(&self) -> Option<DataClassificationVersion> {
        self.supported_features
            .iter()
            .find_map(|f| f.negotiated_data_classification_version())
    }

    #[allow(dead_code)]
    pub(crate) fn clone_for_mars_session(&self) -> Self {
        let Self {
            packet_size,
            user_name,
            supported_features,
            mars_enabled,
            pre_login_has_fedauth_supported,
            negotiated_encryption_settings,
        } = self;
        Self {
            packet_size: *packet_size,
            user_name: user_name.clone(),
            supported_features: supported_features.iter().map(|f| f.clone_box()).collect(),
            mars_enabled: *mars_enabled,
            pre_login_has_fedauth_supported: *pre_login_has_fedauth_supported,
            negotiated_encryption_settings: *negotiated_encryption_settings,
        }
    }

    // Note that this destructively consumes the features list.
    fn new(
        context: &ClientContext,
        pre_login_has_fedauth_supported: bool,
        packet_size: u32,
        negotiated_encryption_settings: NegotiatedEncryptionSetting,
        features: &mut Vec<Box<dyn Feature>>,
    ) -> Self {
        let mut result = SessionSettings {
            packet_size,
            user_name: context.user_name.clone(),
            supported_features: vec![],
            mars_enabled: context.mars_enabled,
            pre_login_has_fedauth_supported,
            negotiated_encryption_settings,
        };
        result.supported_features.append(features);
        result
    }
}

// Helper function for fuzzing and tests to create test settings
#[cfg(any(fuzzing, test, feature = "test-util"))]
pub(crate) fn create_test_negotiated_settings_internal() -> NegotiatedSettings {
    let session_settings = SessionSettings {
        packet_size: 4096,
        user_name: "test".to_string(),
        supported_features: Vec::new(),
        mars_enabled: false,
        pre_login_has_fedauth_supported: false,
        negotiated_encryption_settings: NegotiatedEncryptionSetting::NoEncryption,
    };

    // Case-insensitive like a default (`_CI_AS`) database: fIgnoreCase,
    // fIgnoreKana and fIgnoreWidth.
    let database_collation = SqlCollation {
        info: 0,
        lcid_language_id: 0x0409,
        col_flags: 0x0D,
        sort_id: 0,
    };
    NegotiatedSettings {
        client_connection_id: Uuid::nil(),
        session_settings,
        database_collation,
        language: "us_english".to_string(),
        database: "master".to_string(),
        login_database: "master".to_string(),
        login_language: "us_english".to_string(),
        login_database_collation: database_collation,
        char_set: None,
        login_ack_tds_version: None,
        login_ack_server_version: None,
        server_reported_name: None,
        database_change_count: 0,
        case_sensitive_collation_seen: !database_collation.ignore_case(),
    }
}

pub(crate) struct SessionHandler<'a, 'b> {
    pub(crate) factory: &'a HandlerFactory,
    pub(crate) transport_context: &'b TransportContext,
}

/// Picks the server's own instance name (`@@SERVERNAME`) out of the INFO tokens
/// received during login. A token that left the field blank is skipped rather
/// than taken as the answer.
fn server_name_from_login_messages(messages: &[SqlInfoMessage]) -> Option<String> {
    messages
        .iter()
        .filter_map(|m| m.server_name.as_deref())
        .find(|name| !name.is_empty())
        .map(str::to_string)
}
impl<'a, 'b> SessionHandler<'a, 'b> {
    pub(crate) async fn execute<T: NetworkReaderWriter + TdsTokenStreamReader + TdsPacketReader>(
        &mut self,
        reader_writer: &mut T,
    ) -> TdsResult<(
        NegotiatedSettings,
        Vec<SqlInfoMessage>,
        Vec<SessionStateToken>,
    )> {
        let prelogin_stage = tracing::info_span!(
            target: connect_stage::TARGET,
            connect_stage::PRELOGIN,
            encryption = tracing::field::Empty,
            fed_auth_required = tracing::field::Empty,
            os_error = tracing::field::Empty,
            io_kind = tracing::field::Empty,
            error = tracing::field::Empty,
            ok = tracing::field::Empty
        );
        let pre_login_result = self
            .get_pre_login_result(reader_writer)
            .await
            .and_then(|result| self.validate_prelogin_result(&result).map(|()| result))
            .inspect_err(|e| connect_stage::record_error(&prelogin_stage, e))?;
        prelogin_stage.record(
            connect_stage::ENCRYPTION,
            tracing::field::debug(pre_login_result.encryption_setting),
        );
        prelogin_stage.record(
            connect_stage::FED_AUTH_REQUIRED,
            pre_login_result.is_fed_auth_supported,
        );
        prelogin_stage.record(connect_stage::OK, true);
        drop(prelogin_stage);

        // Note: This must happen before login because the login process can use the negotiated
        // encryption setting.
        reader_writer.notify_encryption_setting_change(pre_login_result.encryption_setting);

        // Includes the TLS handshake (its own stage) when encryption starts at login.
        let login_stage = tracing::info_span!(
            target: connect_stage::TARGET,
            connect_stage::LOGIN,
            spn = tracing::field::Empty,
            package = tracing::field::Empty,
            negotiated_package = tracing::field::Empty,
            negotiation_complete = tracing::field::Empty,
            spn_retry = tracing::field::Empty,
            authentication = tracing::field::Empty,
            os_error = tracing::field::Empty,
            io_kind = tracing::field::Empty,
            error = tracing::field::Empty,
            ok = tracing::field::Empty,
            redirected = tracing::field::Empty,
            host = tracing::field::Empty,
            port = tracing::field::Empty
        );
        let integrated = self.integrated_choice(&pre_login_result);
        let mut login_result = self
            .factory
            .login_handler(
                pre_login_result.is_fed_auth_supported,
                &login_stage,
                integrated,
            )
            .execute(reader_writer, self.transport_context)
            .await
            .inspect_err(|error| {
                // A routing redirect is not a failed login: the provider
                // follows it and logs in again there. The stage names where.
                // Nor is a diagnostic stop before login: LOGIN7 was never sent.
                if let Error::Redirection { host, port, .. } = error {
                    login_stage.record(connect_stage::REDIRECTED, true);
                    login_stage.record(connect_stage::HOST, host.as_str());
                    login_stage.record(connect_stage::PORT, *port);
                } else if !self.factory.stopped_before_login() {
                    connect_stage::record_error(&login_stage, error);
                }
            })?;
        self.validate_login_result(&mut login_result)
            .inspect_err(|e| connect_stage::record_error(&login_stage, e))?;
        // Inferring the session settings can still reject the response, so
        // the login stage succeeds only after it.
        let negotiated_settings = self
            .infer_negotiated_settings(&pre_login_result, &mut login_result)
            .inspect_err(|e| connect_stage::record_error(&login_stage, e))?;
        login_stage.record(connect_stage::OK, true);
        drop(login_stage);
        let info_messages = std::mem::take(&mut login_result.diagnostics.info_messages);
        let session_state_tokens = std::mem::take(&mut login_result.session_state_tokens);
        reader_writer.notify_session_setting_change(&negotiated_settings.session_settings);
        Ok((negotiated_settings, info_messages, session_state_tokens))
    }

    async fn get_pre_login_result<T: NetworkReaderWriter + TdsPacketReader>(
        &self,
        reader_writer: &mut T,
    ) -> TdsResult<PreloginResult> {
        let result = self
            .factory
            .prelogin_handler()
            .execute(reader_writer)
            .await?;
        Ok(result)
    }

    /// With [`ClientContext::entra_integrated_sspi_fallback`], how an
    /// `ActiveDirectoryIntegrated` login authenticates, as the ODBC driver
    /// decides it (`TdsSend.cpp`, `prelogin.cpp`): with Microsoft Entra only
    /// when the server's pre-login answer requires it and the connection is
    /// encrypted, otherwise with SSPI, with the context to log in with
    /// instead. The login records the choice once TLS is up.
    fn integrated_choice(&self, prelogin: &PreloginResult) -> Option<IntegratedLogin> {
        let context = &self.factory.context;
        if !context.entra_integrated_sspi_fallback
            || context.tds_authentication_method
                != TdsAuthenticationMethod::ActiveDirectoryIntegrated
        {
            return None;
        }
        let encrypted = matches!(
            prelogin.encryption_setting,
            NegotiatedEncryptionSetting::Strict | NegotiatedEncryptionSetting::Mandatory
        );
        if prelogin.is_fed_auth_supported && encrypted {
            return Some(IntegratedLogin::Entra);
        }
        let mut sspi = Box::new(context.clone());
        sspi.tds_authentication_method = TdsAuthenticationMethod::SSPI;
        Some(IntegratedLogin::Sspi(sspi))
    }

    fn validate_prelogin_result(&self, _result: &PreloginResult) -> TdsResult<()> {
        // TBDif sever does not support fed auth and client expects fed auth then throw an exception.
        Ok(())
    }

    fn validate_login_result(&self, result: &mut LoginResult) -> TdsResult<()> {
        // Check if login succeeded
        if result.status == LoginResponseStatus::Error {
            // Surface the full set of server-reported diagnostics (all ERROR
            // tokens plus any INFO/warning messages) so consumers can post them
            // to their diagnostic records, matching msodbcsql behavior.
            let diagnostics = std::mem::take(&mut result.diagnostics);
            if diagnostics.errors.is_empty() {
                // Login failed but the server sent no specific ERROR token.
                return Err(Error::ProtocolError(
                    "Login failed: Server did not send login acknowledgement".to_string(),
                ));
            }
            return Err(Error::from_sql_diagnostics(diagnostics));
        }
        Ok(())
    }

    fn infer_negotiated_settings(
        &self,
        prelogin_result: &PreloginResult,
        login_result: &mut LoginResult,
    ) -> TdsResult<NegotiatedSettings> {
        let change_props = &login_result.change_properties;
        let packet_size = change_props.packet_size as u32;
        let session_settings = SessionSettings::new(
            &self.factory.context,
            prelogin_result.is_fed_auth_supported,
            packet_size,
            prelogin_result.encryption_setting,
            &mut login_result.supported_features,
        );

        let database_collation = match change_props.database_collation {
            Some(ref collation) => *collation,
            None => {
                return Err(Error::ProtocolError(
                    "Database collation missing after login. Server must send database collation in EnvChange token.".to_string()
                ));
            }
        };

        let database = match change_props.database {
            Some(ref db) => db.clone(),
            None => {
                return Err(Error::ProtocolError(
                    "Database name missing after login. Server must send database name in EnvChange token.".to_string()
                ));
            }
        };

        let (login_ack_tds_version, login_ack_server_version) = match &login_result.login_ack {
            Some(ack) => (Some(ack.tds_version), Some(ack.prog_version)),
            None => (None, None),
        };

        let language = change_props.language.clone().unwrap_or_default();

        let mut settings = NegotiatedSettings::new(
            session_settings,
            database_collation,
            language,
            database,
            change_props.char_set.clone(),
            login_ack_tds_version,
            login_ack_server_version,
        );

        // Every INFO token carries the server's own instance name; the login
        // response always contains at least the 5701 database-context message.
        settings.server_reported_name =
            server_name_from_login_messages(&login_result.diagnostics.info_messages);
        settings.client_connection_id = prelogin_result.client_connection_id;

        Ok(settings)
    }
}

struct PreloginResult {
    client_connection_id: Uuid,
    encryption_setting: NegotiatedEncryptionSetting,
    is_fed_auth_supported: bool,
}

impl PreloginResult {}

pub(crate) struct PreloginHandler<'a> {
    factory: &'a HandlerFactory,
}

impl PreloginHandler<'_> {
    async fn execute<T: NetworkReaderWriter + TdsPacketReader>(
        &self,
        reader_writer: &mut T,
    ) -> TdsResult<PreloginResult> {
        // Create the request.
        let client_connection_id = Uuid::new_v4();
        if let Some(trace) = &self.factory.context.connection_trace {
            trace.begin_attempt(client_connection_id);
        }
        let request_model = PreloginRequestModel::new(
            client_connection_id,
            Option::from(self.factory.context.mars_enabled),
            Option::from(self.factory.context.encryption_options.mode),
            Option::from(self.factory.context.database_instance.as_str()),
            self.factory.context.driver_version,
        );
        let prelogin_request = PreloginRequest {
            model: &request_model,
        };

        // Serialize it. Note that the login process uses a timeout at a higher level than the request.
        let mut packet_writer = prelogin_request.create_packet_writer(reader_writer, None, None);
        prelogin_request.serialize(&mut packet_writer).await?;

        // Return result (which contains data model).
        let response = PreloginResponse {};

        let response_model = &response.deserialize(reader_writer).await?;
        if request_model.mars_enabled && !response_model.mars_enabled {
            return Err(Error::ProtocolError(
                "Server does not support MARS (Multiple Active Result Sets)".to_string(),
            ));
        }

        if !response_model.dbinstance_valid {
            warn!("Database instance validation failed");
        }

        if request_model.encryption_setting == EncryptionSetting::Strict {
            // If strict is used, the user is using TDS 8. The server's encryption response is
            // unused and the stream is already (and stays) encrypted.
            return Ok(PreloginResult {
                client_connection_id,
                encryption_setting: NegotiatedEncryptionSetting::Strict,
                is_fed_auth_supported: response_model.federated_auth_supported,
            });
        }

        match &response_model.encryption {
            EncryptionType::Off => {
                // The _only_ way the server would have sent Off would be if the
                // client asked for it to be off. If the server supports
                // encryption it will return On and if not returns Unsupported.
                if request_model.encryption_setting == EncryptionSetting::PreferOff {
                    Ok(PreloginResult {
                        client_connection_id,
                        encryption_setting: NegotiatedEncryptionSetting::LoginOnly,
                        is_fed_auth_supported: response_model.federated_auth_supported,
                    })
                } else {
                    Err(Error::ProtocolError(format!(
                        "Server disallowed encryption but client requires it (client: {:?}, server: Off)",
                        request_model.encryption_setting
                    )))
                }
            }
            EncryptionType::NotSupported => {
                if request_model.encryption_setting == EncryptionSetting::PreferOff {
                    Ok(PreloginResult {
                        client_connection_id,
                        encryption_setting: NegotiatedEncryptionSetting::NoEncryption,
                        is_fed_auth_supported: response_model.federated_auth_supported,
                    })
                } else {
                    Err(Error::ProtocolError(format!(
                        "Server does not support encryption but client requires it (client: {:?}, server: NotSupported)",
                        request_model.encryption_setting
                    )))
                }
            }
            _ => Ok(PreloginResult {
                client_connection_id,
                encryption_setting: NegotiatedEncryptionSetting::Mandatory,
                is_fed_auth_supported: response_model.federated_auth_supported,
            }),
        }
    }
}

struct LoginResult {
    supported_features: Vec<Box<dyn Feature>>,
    change_properties: EnvChangeProperties,
    status: LoginResponseStatus,
    login_ack: Option<LoginAckToken>,
    /// Server-reported diagnostics gathered across the login handshake: all
    /// ERROR tokens plus any INFO/warning messages. On success only the
    /// informational messages are populated; on failure the errors explain why.
    diagnostics: SqlServerDiagnostics,
    /// SESSIONSTATE tokens received during login — the baseline snapshot a
    /// reconnect's LOGIN7 session-recovery block must replay.
    session_state_tokens: Vec<SessionStateToken>,
}

/// How an `ActiveDirectoryIntegrated` login that falls back as the ODBC driver
/// does authenticates, chosen from the server's pre-login answer.
pub(crate) enum IntegratedLogin {
    /// With Microsoft Entra, as the factory's context does.
    Entra,
    /// With SSPI: the factory's context switched to it. Boxed: the handler
    /// lives in the connection's future.
    Sspi(Box<ClientContext>),
}

impl IntegratedLogin {
    /// As the login's connect stage records it.
    fn name(&self) -> &'static str {
        match self {
            IntegratedLogin::Entra => connect_stage::AUTHENTICATION_ENTRA,
            IntegratedLogin::Sspi(_) => connect_stage::AUTHENTICATION_SSPI,
        }
    }
}

pub struct LoginHandler<'a> {
    factory: &'a HandlerFactory,
    prelogin_fedauth_supported: bool,
    /// The login's connect stage, which records how an
    /// `ActiveDirectoryIntegrated` login authenticates and the SPN requested.
    login_stage: &'a tracing::Span,
    /// How an `ActiveDirectoryIntegrated` login authenticates, when it falls
    /// back as the ODBC driver does.
    integrated: Option<IntegratedLogin>,
}

impl LoginHandler<'_> {
    /// The context the login is made with.
    fn context(&self) -> &ClientContext {
        match &self.integrated {
            Some(IntegratedLogin::Sspi(context)) => context,
            _ => &self.factory.context,
        }
    }

    async fn execute<T: TdsTokenStreamReader + NetworkReaderWriter>(
        &self,
        reader_writer: &mut T,
        transport_context: &TransportContext,
    ) -> TdsResult<LoginResult> {
        let encryption = reader_writer.get_encryption_setting();
        if encryption != NegotiatedEncryptionSetting::Strict
            && encryption != NegotiatedEncryptionSetting::NoEncryption
        {
            // Note: We should not toggle encryption on if Strict is used because it is already,
            // and we shouldn't alter the streams.
            let tls_stage = tracing::info_span!(
                target: connect_stage::TARGET,
                connect_stage::TLS,
                os_error = tracing::field::Empty,
                io_kind = tracing::field::Empty,
                error = tracing::field::Empty,
                ok = tracing::field::Empty
            );
            reader_writer
                .enable_ssl()
                .await
                .inspect_err(|e| connect_stage::record_error(&tls_stage, e))?;
            tls_stage.record(connect_stage::OK, true);
            // Closed here, so the span times the handshake only, not the login.
            drop(tls_stage);
        }

        // A diagnostic attempt that stops before login has what it came for:
        // the handshake, and so the certificate. No credentials are sent.
        if let Some(stopped) = &self.factory.stop_before_login {
            stopped.store(true, Ordering::Relaxed);
            return Err(
                crate::connection_provider::tds_connection_provider::Diagnosis::stop_error(),
            );
        }

        // Recorded only now: a login whose TLS handshake failed sent nothing
        // to authenticate with.
        if let Some(integrated) = &self.integrated {
            self.login_stage
                .record(connect_stage::AUTHENTICATION, integrated.name());
        }
        let (request_model, mut sspi_handler) = self
            .send_login7_request(reader_writer, transport_context)
            .await?;
        let requested_features = request_model.features_request;
        let mut login_response = self
            .get_login_response(reader_writer, requested_features.clone())
            .await?;
        let mut info_messages = std::mem::take(&mut login_response.info_messages);

        // Handle SSPI challenge-response loop for integrated authentication
        while login_response.get_status() == LoginResponseStatus::WaitingForSspi {
            let sspi_challenge = login_response.sspi_token.take().ok_or_else(|| {
                Error::ProtocolError(
                    "Login response status is WaitingForSspi but no sspi_token present".to_string(),
                )
            })?;

            let handler = sspi_handler.take().ok_or_else(|| {
                Error::ProtocolError(
                    "Received SSPI challenge but no SSPI handler available".to_string(),
                )
            })?;

            debug!(
                "Processing SSPI challenge ({} bytes)",
                sspi_challenge.data.len()
            );

            // Process the challenge and generate response
            let (handler, response_opt) = handler
                .process_challenge_off_runtime(sspi_challenge.data)
                .await?;
            sspi_handler = Some(handler);
            match response_opt {
                Some(response_token) => {
                    debug!("Sending SSPI response ({} bytes)", response_token.len());

                    // Send SSPI response as packet type 0x11
                    let sspi_request = SspiRequest {
                        token_data: response_token,
                    };
                    let mut packet_writer =
                        sspi_request.create_packet_writer(reader_writer, None, None);
                    sspi_request.serialize(&mut packet_writer).await?;

                    // Get next response from server after sending our response
                    let mut next_login_response = self
                        .get_login_response(reader_writer, requested_features.clone())
                        .await?;
                    info_messages.append(&mut next_login_response.info_messages);
                    login_response = next_login_response;
                }
                None => {
                    // No response token needed from GSSAPI, but we still need to read
                    // the server's final response (LoginAck or next challenge)
                    debug!(
                        "SSPI authentication complete, no response needed - reading final server response"
                    );

                    // Read the final response from server
                    let mut next_login_response = self
                        .get_login_response(reader_writer, requested_features.clone())
                        .await?;
                    info_messages.append(&mut next_login_response.info_messages);
                    login_response = next_login_response;
                    // The final response was read - the while loop will now exit since status is no longer WaitingForSspi
                }
            }
        }

        // Handle the case where federated authentication was requested, and now we have to respond.
        login_response = if login_response.get_status() == LoginResponseStatus::WaitingForFedAuth {
            let fed_auth_info = match &login_response.fed_auth_info {
                Some(fed_auth_info) => fed_auth_info,
                None => {
                    return Err(Error::ProtocolError(
                        "Login response status is WaitingForFedAuth but no fed_auth_info present. Protocol error.".to_string()
                    ));
                }
            };
            let context = self.context();
            let entra_id_token_factory = context.entra_id_token_factory()?;

            let token = entra_id_token_factory
                .create_token(
                    fed_auth_info.spn.clone(),
                    fed_auth_info.sts_url.clone(),
                    context.tds_authentication_method.clone(),
                )
                .await?;
            let fed_auth_request = FedAuthTokenRequest {
                access_token_bytes: token,
            };

            let mut packet_writer =
                fed_auth_request.create_packet_writer(reader_writer, None, None);
            fed_auth_request.serialize(&mut packet_writer).await?;
            let mut next_login_response = self
                .get_login_response(reader_writer, requested_features)
                .await?;
            info_messages.append(&mut next_login_response.info_messages);
            next_login_response
        } else {
            login_response
        };

        let response_status = login_response.get_status();
        // Capture any server ERROR tokens from the terminal login response.
        // Only the terminal response can carry errors: an ERROR sets status to
        // Error (get_status prioritizes it), which ends the SSPI/FedAuth loop.
        let errors = std::mem::take(&mut login_response.errors);

        // Capture the features the server acknowledged in FEATUREEXTACK so the
        // negotiated state (e.g. session recovery, Always Encrypted) is observable
        // on the resulting NegotiatedSettings.
        let supported_features = login_response
            .features
            .get_acknowledged_features()
            .iter()
            .map(|f| f.clone_box())
            .collect();

        let session_state_tokens = std::mem::take(&mut login_response.session_state_tokens);

        Ok(LoginResult {
            supported_features,
            change_properties: login_response.change_properties,
            status: response_status,
            login_ack: login_response.success_token,
            diagnostics: SqlServerDiagnostics::new(errors, info_messages),
            session_state_tokens,
        })
    }

    async fn send_login7_request<'a, 'b>(
        &'a self,
        reader_writer: &mut impl NetworkReaderWriter,
        transport_context: &'b TransportContext,
    ) -> TdsResult<(LoginRequestModel<'a>, Option<SspiAuthHandler>)>
    where
        'b: 'a,
    {
        let context = self.context();
        let is_integrated_security = context.integrated_security();

        // If using integrated security, create SSPI handler and get initial token
        let (sspi_token, sspi_handler) = if is_integrated_security {
            let mut config = context.integrated_auth_config_for(transport_context);

            // Bind the authentication exchange to the TLS channel (Extended
            // Protection for Authentication). The token is only present when
            // the connection is encrypted and the TLS engine exposes it
            // (Windows Schannel-direct today); plaintext or engines without
            // support return `None`, leaving channel bindings unset.
            if let Some(token) = reader_writer.channel_binding_token() {
                debug!(
                    "Applying TLS channel binding token ({} bytes) for Extended Protection",
                    token.len()
                );
                config = config.with_channel_bindings(token);
            }

            let server = transport_context.get_server_name();
            let port = transport_context.get_port();

            debug!(
                "Creating SSPI handler for integrated authentication to {}:{}",
                server, port
            );

            let provider = context.security_context_provider.clone();
            // The handler records what its security context negotiates on the
            // login's stage itself: a failed round consumes it.
            let stage = self.login_stage.clone();
            let handler = off_runtime_thread(move || {
                // The package asked for, before the security context is made:
                // a context that cannot be made (no credentials, for one), or
                // is not made in time, still shows it. A custom provider's is
                // the one it names, if any; it need not be the built-in
                // context's. A provider may block naming it, as making its
                // context may, so neither runs on the runtime's thread. A
                // context that is made names its own below.
                let requested = match provider.as_deref() {
                    None => Some(config.requested_package().to_string()),
                    Some(provider) => provider.requested_package(&config),
                };
                if let Some(package) = requested {
                    stage.record(connect_stage::PACKAGE, package.as_str());
                }
                SspiAuthHandler::new(&config, &server, port, provider.as_deref(), stage)
            })
            .await?;
            self.login_stage
                .record(connect_stage::SPN, handler.target_spn());
            self.login_stage
                .record(connect_stage::PACKAGE, handler.package_name());
            let (handler, initial_token) = off_runtime_thread(move || {
                let mut handler = handler;
                let token = handler.get_initial_token()?;
                Ok((handler, token))
            })
            .await?;

            debug!(
                "Generated initial SSPI token ({} bytes) using {}",
                initial_token.len(),
                handler.package_name()
            );

            (Some(initial_token), Some(handler))
        } else {
            (None, None)
        };

        // Create the login request, optionally with SSPI token
        let mut request = if let Some(token) = sspi_token {
            LoginRequest {
                model: LoginRequestModel::from_context_with_sspi(
                    context,
                    self.prelogin_fedauth_supported,
                    transport_context,
                    token,
                    self.factory.recovery_data.as_deref(),
                ),
            }
        } else {
            self.factory
                .create_login_request(self.prelogin_fedauth_supported, transport_context)
        };
        if let Some(resolution) = &self.factory.dns_resolution {
            request
                .model
                .features_request
                .bind_dns_caching(resolution.clone());
        }

        // Note that the login process uses a timeout at a higher level than the request.
        let mut packet_writer = request.create_packet_writer(reader_writer, None, None);
        request.serialize(&mut packet_writer).await?;

        Ok((request.model, sspi_handler))
    }

    async fn get_login_response<T: TdsTokenStreamReader>(
        &self,
        reader_writer: &mut T,
        requested_features: FeaturesRequest,
    ) -> TdsResult<LoginResponseModel> {
        // Return the parsed response as-is (including any ERROR/INFO tokens).
        // The caller accumulates diagnostics across the multi-step login
        // handshake and decides success/failure once the flow completes, so a
        // server ERROR here must not discard INFO messages collected alongside
        // it.
        let response = self.factory.create_login_response();
        response
            .deserialize(reader_writer, requested_features)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        NegotiatedSettings, create_test_negotiated_settings_internal,
        server_name_from_login_messages,
    };
    use crate::error::SqlInfoMessage;
    use crate::message::features::always_encrypted::AlwaysEncryptedFeature;
    use crate::message::features::data_classification::DataClassificationFeature;
    use crate::message::features::session_recovery::SessionRecoveryFeature;
    use crate::message::login::Feature;
    use crate::token::data_classification::DataClassificationVersion;
    use crate::token::tokens::SqlCollation;

    fn info_message(server_name: Option<&str>) -> SqlInfoMessage {
        SqlInfoMessage {
            message: "Changed database context to 'master'.".to_string(),
            state: 1,
            class: 0,
            number: 5701,
            server_name: server_name.map(str::to_string),
            proc_name: None,
            line_number: None,
            ..Default::default()
        }
    }

    /// A connection reset returns the session to its login database, which is
    /// usually the database already in use — so the name carries no signal and
    /// a per-database cache would survive a reset that replaced the session.
    /// Counted like a server-reported change for that reason.
    #[test]
    fn restoring_login_defaults_counts_as_a_database_change() {
        let mut ns = create_test_negotiated_settings_internal();
        ns.database = "master".to_string();
        let before = ns.database_change_count;

        ns.restore_login_defaults();

        assert_eq!(ns.database, "master", "the login default is the same name");
        assert_eq!(
            ns.database_change_count,
            before.wrapping_add(1),
            "the session's database was replaced, so per-database state must not survive"
        );
    }

    /// msodbcsql keeps its case-sensitivity flags across a connection reset, so
    /// a reset back to a case-insensitive login database leaves the flag set.
    #[test]
    fn restoring_login_defaults_keeps_the_case_sensitive_flag() {
        let mut ns = create_test_negotiated_settings_internal();
        ns.case_sensitive_collation_seen = true;

        ns.restore_login_defaults();

        assert!(ns.case_sensitive_collation_seen);
    }

    #[test]
    fn the_login_collation_seeds_the_case_sensitive_flag() {
        let settings = |bytes: [u8; 5]| {
            NegotiatedSettings::new(
                create_test_negotiated_settings_internal().session_settings,
                SqlCollation::try_from(&bytes[..]).unwrap(),
                String::new(),
                "master".to_string(),
                None,
                None,
                None,
            )
        };
        for ci in [
            [0x09, 0x04, 0xD0, 0x00, 0x34], // SQL_Latin1_General_CP1_CI_AS
            [0x09, 0x04, 0xF0, 0x00, 0x00], // Latin1_General_CI_AI
            [0x09, 0x04, 0x10, 0x00, 0x00], // Latin1_General_CI_AS_KS_WS
        ] {
            assert!(!settings(ci).case_sensitive_collation_seen, "{ci:02x?}");
        }
        for cs in [
            [0x09, 0x04, 0xC0, 0x00, 0x00], // Latin1_General_CS_AS
            [0x09, 0x04, 0xE0, 0x00, 0x00], // Latin1_General_CS_AI
            [0x09, 0x04, 0x00, 0x02, 0x00], // Latin1_General_BIN2
            [0x09, 0x04, 0xC0, 0x00, 0x33], // SQL_Latin1_General_CP1_CS_AS
        ] {
            assert!(settings(cs).case_sensitive_collation_seen, "{cs:02x?}");
        }
    }

    #[test]
    fn server_name_comes_from_the_first_login_message_that_carries_one() {
        let messages = vec![info_message(Some("SQLPROD01")), info_message(Some("OTHER"))];
        assert_eq!(
            server_name_from_login_messages(&messages).as_deref(),
            Some("SQLPROD01")
        );
    }

    /// With the fallback, an `ActiveDirectoryIntegrated` login uses Microsoft
    /// Entra only when the server requires it on an encrypted connection, as
    /// the ODBC driver does, and SSPI otherwise. Without the fallback, and for
    /// other methods, the login is left as it is.
    #[test]
    fn active_directory_integrated_uses_entra_only_when_required_and_encrypted() {
        use super::{HandlerFactory, IntegratedLogin, PreloginResult};
        use crate::connection::client_context::{
            ClientContext, TdsAuthenticationMethod, TransportContext,
        };
        use crate::connection::connect_stage::{AUTHENTICATION_ENTRA, AUTHENTICATION_SSPI};
        use crate::core::NegotiatedEncryptionSetting::{
            self, LoginOnly, Mandatory, NoEncryption, Strict,
        };

        let choice = |method: &TdsAuthenticationMethod,
                      fallback: bool,
                      required: bool,
                      encryption: NegotiatedEncryptionSetting| {
            let factory = HandlerFactory {
                context: ClientContext {
                    tds_authentication_method: method.clone(),
                    entra_integrated_sspi_fallback: fallback,
                    ..Default::default()
                },
                recovery_data: None,
                dns_resolution: None,
                stop_before_login: None,
            };
            let transport = TransportContext::Tcp {
                host: "localhost".to_string(),
                port: 1433,
                instance_name: None,
            };
            let prelogin = PreloginResult {
                client_connection_id: uuid::Uuid::nil(),
                encryption_setting: encryption,
                is_fed_auth_supported: required,
            };
            let choice = factory
                .session_handler(&transport)
                .integrated_choice(&prelogin)?;
            if let IntegratedLogin::Sspi(context) = &choice {
                assert_eq!(
                    context.tds_authentication_method,
                    TdsAuthenticationMethod::SSPI
                );
            }
            Some(choice.name())
        };
        let integrated = TdsAuthenticationMethod::ActiveDirectoryIntegrated;
        let (entra, sspi) = (Some(AUTHENTICATION_ENTRA), Some(AUTHENTICATION_SSPI));
        assert_eq!(choice(&integrated, true, true, Mandatory), entra);
        assert_eq!(choice(&integrated, true, true, Strict), entra);
        assert_eq!(choice(&integrated, true, true, LoginOnly), sspi);
        assert_eq!(choice(&integrated, true, true, NoEncryption), sspi);
        assert_eq!(choice(&integrated, true, false, Mandatory), sspi);
        assert_eq!(choice(&integrated, false, false, NoEncryption), None);
        assert_eq!(
            choice(
                &TdsAuthenticationMethod::ActiveDirectoryPassword,
                true,
                false,
                NoEncryption
            ),
            None
        );
    }

    #[test]
    fn blank_and_absent_server_names_are_skipped_not_accepted() {
        // A token that left the field empty must not shadow a later one that
        // filled it in.
        let messages = vec![
            info_message(None),
            info_message(Some("")),
            info_message(Some("SQLPROD01")),
        ];
        assert_eq!(
            server_name_from_login_messages(&messages).as_deref(),
            Some("SQLPROD01")
        );
    }

    #[test]
    fn no_usable_server_name_yields_none() {
        assert_eq!(server_name_from_login_messages(&[]), None);
        let blank = vec![info_message(None), info_message(Some(""))];
        assert_eq!(server_name_from_login_messages(&blank), None);
    }

    fn settings_with_ae(acknowledged: bool) -> NegotiatedSettings {
        let mut settings = create_test_negotiated_settings_internal();
        let mut feature = AlwaysEncryptedFeature::default();
        feature.set_acknowledged(acknowledged);
        settings
            .session_settings
            .supported_features
            .push(Box::new(feature));
        settings
    }

    #[test]
    fn is_column_encryption_supported_true_when_acknowledged() {
        let settings = settings_with_ae(true);
        assert!(settings.is_column_encryption_supported());
    }

    #[test]
    fn is_column_encryption_supported_false_when_feature_present_but_unacknowledged() {
        let settings = settings_with_ae(false);
        assert!(!settings.is_column_encryption_supported());
    }

    #[test]
    fn is_column_encryption_supported_false_when_feature_absent() {
        let settings = create_test_negotiated_settings_internal();
        assert!(!settings.is_column_encryption_supported());
    }

    fn settings_with_data_classification(ack: Option<&[u8]>) -> NegotiatedSettings {
        let mut settings = create_test_negotiated_settings_internal();
        let mut feature = DataClassificationFeature::new(DataClassificationVersion::Version2);
        if let Some(payload) = ack {
            feature.set_acknowledged(true);
            feature.deserialize(payload).unwrap();
        }
        settings
            .session_settings
            .supported_features
            .push(Box::new(feature));
        settings
    }

    #[test]
    fn data_classification_version_reports_the_acknowledged_version() {
        let settings = settings_with_data_classification(Some(&[0x01, 0x01]));
        assert_eq!(
            settings.session_settings.data_classification_version(),
            Some(DataClassificationVersion::Version1)
        );
    }

    #[test]
    fn data_classification_version_none_when_disabled_unacknowledged_or_absent() {
        for settings in [
            settings_with_data_classification(Some(&[0x02, 0x00])),
            settings_with_data_classification(None),
            create_test_negotiated_settings_internal(),
        ] {
            assert_eq!(
                settings.session_settings.data_classification_version(),
                None
            );
        }
    }

    fn settings_with_session_recovery(acknowledged: bool) -> NegotiatedSettings {
        let mut settings = create_test_negotiated_settings_internal();
        let mut feature = SessionRecoveryFeature::new(1);
        feature.set_acknowledged(acknowledged);
        settings
            .session_settings
            .supported_features
            .push(Box::new(feature));
        settings
    }

    #[test]
    fn is_session_recovery_acknowledged_true_when_acknowledged() {
        // Regression guard: acknowledged features are now captured into
        // NegotiatedSettings.session_settings.supported_features (previously
        // hardcoded empty), so session-recovery detection actually works.
        let settings = settings_with_session_recovery(true);
        assert!(settings.is_session_recovery_acknowledged());
    }

    #[test]
    fn is_session_recovery_acknowledged_false_when_unacknowledged() {
        let settings = settings_with_session_recovery(false);
        assert!(!settings.is_session_recovery_acknowledged());
    }

    #[test]
    fn is_session_recovery_acknowledged_false_when_feature_absent() {
        let settings = create_test_negotiated_settings_internal();
        assert!(!settings.is_session_recovery_acknowledged());
    }

    #[test]
    fn session_recovery_initial_state_returns_ack_payload() {
        let mut settings = create_test_negotiated_settings_internal();
        let mut feature = SessionRecoveryFeature::new(1);
        feature.set_acknowledged(true);
        feature.deserialize(&[0x07, 0x02, 0x01, 0x02]).unwrap();
        settings
            .session_settings
            .supported_features
            .push(Box::new(feature));

        assert_eq!(
            settings.session_recovery_initial_state(),
            Some([0x07, 0x02, 0x01, 0x02].as_slice())
        );
    }

    #[test]
    fn session_recovery_initial_state_none_without_feature() {
        let settings = create_test_negotiated_settings_internal();
        assert!(settings.session_recovery_initial_state().is_none());
    }
}
