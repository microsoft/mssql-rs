// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::core::TdsResult;
use crate::handler::handler_factory::NegotiatedSettings;
use crate::token::tokens::{EnvChangeContainer, EnvChangeToken, EnvChangeTokenSubType};
use tracing::{info, instrument};

/// Execution context tracks the state of the current connection session.
/// This includes transaction state and batch execution state.
#[derive(Debug)]
pub(crate) struct ExecutionContext {
    transaction_descriptor: u64,
    outstanding_requests: u32,
    has_open_batch: bool,
    #[cfg(test)]
    has_open_result_set: bool,
}

impl ExecutionContext {
    pub(crate) fn new() -> Self {
        Self {
            transaction_descriptor: 0,
            outstanding_requests: 1,
            has_open_batch: false,
            #[cfg(test)]
            has_open_result_set: false,
        }
    }

    // Consumed by MARS session-cache reuse in a follow-up PR (#953).
    #[allow(dead_code)]
    pub(crate) fn reset_for_mars_reuse(&mut self) {
        *self = Self::new();
    }

    pub(crate) fn get_transaction_descriptor(&self) -> u64 {
        self.transaction_descriptor
    }

    /// Returns true if a transaction is currently active.
    ///
    /// A transaction is considered active when the transaction_descriptor
    /// is non-zero, which occurs after a BEGIN TRANSACTION and before
    /// COMMIT or ROLLBACK.
    pub(crate) fn has_active_transaction(&self) -> bool {
        self.transaction_descriptor != 0
    }

    pub(crate) fn get_outstanding_requests(&self) -> u32 {
        self.outstanding_requests
    }

    // No span: a MARS primary checks this on every public call's return.
    pub fn has_open_batch(&self) -> bool {
        self.has_open_batch
    }

    #[cfg(test)]
    pub fn has_open_result_set(&self) -> bool {
        self.has_open_result_set
    }

    #[instrument(skip(self))]
    pub(crate) fn set_has_open_batch(&mut self, has_open_batch: bool) {
        self.has_open_batch = has_open_batch;
    }

    #[cfg(test)]
    #[instrument(skip(self))]
    pub(crate) fn set_has_open_result_set(&mut self, has_open_result_set: bool) {
        self.has_open_result_set = has_open_result_set;
    }

    /// Sets the transaction descriptor directly.
    ///
    /// Used by the connection-reset path to mirror the server discarding the
    /// transaction on a full RESETCONNECTION, and by tests (including downstream
    /// crates via `test-util`) to reach guards that depend on an active
    /// transaction.
    pub(crate) fn set_transaction_descriptor(&mut self, descriptor: u64) {
        self.transaction_descriptor = descriptor;
    }

    /// Applies an ENVCHANGE token to the connection session state.
    ///
    /// Transaction-descriptor changes are tracked on the execution context
    /// itself. Database / language / collation changes are written through to
    /// `negotiated_settings`, which is the authoritative store for the session
    /// values negotiated during and after login.
    pub(crate) fn capture_change_property(
        &mut self,
        change_token: &EnvChangeToken,
        negotiated_settings: &mut NegotiatedSettings,
    ) -> TdsResult<()> {
        let sub_type = change_token.sub_type;
        let change_type = &change_token.change_type;

        match &sub_type {
            EnvChangeTokenSubType::BeginTransaction
            | EnvChangeTokenSubType::CommitTransaction
            | EnvChangeTokenSubType::RollbackTransaction
            | EnvChangeTokenSubType::EnlistDtcTransaction
            | EnvChangeTokenSubType::DefectTransaction => {
                if let EnvChangeContainer::UInt64(u64_change) = change_type {
                    self.transaction_descriptor = *u64_change.new_value();
                    Ok(())
                } else {
                    Err(crate::error::Error::ProtocolError(format!(
                        "Expected UInt64 change container, but got: {change_token:?}",
                    )))
                }
            }
            EnvChangeTokenSubType::TransactionEnded => {
                // Always clears the descriptor whichever side (OLDVALUE or NEWVALUE)
                // carried the ended descriptor (see docs/protocols/spec-ambiguities.md,
                // MS-TDS 2.2.7.9).
                if let EnvChangeContainer::UInt64(_) = change_type {
                    self.transaction_descriptor = 0;
                    Ok(())
                } else {
                    Err(crate::error::Error::ProtocolError(format!(
                        "Expected UInt64 change container, but got: {change_token:?}",
                    )))
                }
            }
            EnvChangeTokenSubType::Database => {
                if let EnvChangeContainer::String(string_change) = change_type {
                    info!("Database change detected: {}", string_change.new_value());
                    negotiated_settings.database = string_change.new_value().clone();
                    // Counted on every token, not only when the name differs:
                    // `USE [master]` while already in `master` still reports a
                    // change, and it is the only signal a per-database cache
                    // gets that the principal may have changed under an
                    // `EXECUTE AS`. msodbcsql flags its own refresh the same
                    // unconditional way (`sqlctokn.cpp:2866-2882`).
                    negotiated_settings.database_change_count =
                        negotiated_settings.database_change_count.wrapping_add(1);
                    Ok(())
                } else {
                    Err(crate::error::Error::ProtocolError(format!(
                        "Expected String change container, but got: {change_token:?}",
                    )))
                }
            }
            EnvChangeTokenSubType::Language => {
                if let EnvChangeContainer::String(string_change) = change_type {
                    negotiated_settings.language = string_change.new_value().clone();
                    Ok(())
                } else {
                    Err(crate::error::Error::ProtocolError(format!(
                        "Expected String change container, but got: {change_token:?}",
                    )))
                }
            }
            EnvChangeTokenSubType::SqlCollation => {
                if let EnvChangeContainer::SqlCollation(collation_change) = change_type {
                    info!("Collation change detected: {:?}", collation_change);
                    if let Some(collation) = *collation_change.new_value() {
                        negotiated_settings.apply_database_collation(collation);
                    }
                    Ok(())
                } else {
                    Err(crate::error::Error::ProtocolError(format!(
                        "Expected Collation change container, but got: {change_token:?}",
                    )))
                }
            }
            EnvChangeTokenSubType::PacketSize => Err(crate::error::Error::ProtocolError(
                "packet_size change unexpected".to_string(),
            )),
            EnvChangeTokenSubType::CharacterSet => {
                if let EnvChangeContainer::String(string_change) = change_type {
                    let new_char_set = string_change.new_value();
                    negotiated_settings.char_set = if new_char_set.is_empty() {
                        None
                    } else {
                        Some(new_char_set.clone())
                    };
                    Ok(())
                } else {
                    Err(crate::error::Error::ProtocolError(format!(
                        "Expected String change container, but got: {change_token:?}",
                    )))
                }
            }
            EnvChangeTokenSubType::UnicodeDataSortingLocalId => {
                Err(crate::error::Error::UnimplementedFeature {
                    feature: "UnicodeDataSortingLocalId environment change".to_string(),
                    context: "capture_change_property".to_string(),
                })
            }
            EnvChangeTokenSubType::UnicodeDataSortingComparisonFlags => {
                Err(crate::error::Error::UnimplementedFeature {
                    feature: "UnicodeDataSortingComparisonFlags environment change".to_string(),
                    context: "capture_change_property".to_string(),
                })
            }
            EnvChangeTokenSubType::DatabaseMirroringPartner => {
                Err(crate::error::Error::UnimplementedFeature {
                    feature: "DatabaseMirroringPartner environment change".to_string(),
                    context: "capture_change_property".to_string(),
                })
            }
            EnvChangeTokenSubType::PromoteTransaction => {
                Err(crate::error::Error::UnimplementedFeature {
                    feature: "PromoteTransaction environment change".to_string(),
                    context: "capture_change_property".to_string(),
                })
            }
            EnvChangeTokenSubType::TransactionManagerAddress => {
                Err(crate::error::Error::UnimplementedFeature {
                    feature: "TransactionManagerAddress environment change".to_string(),
                    context: "capture_change_property".to_string(),
                })
            }
            EnvChangeTokenSubType::ResetConnection => {
                // Server acknowledgement that the connection was reset to login
                // defaults (in response to a RESETCONNECTION / RESETCONNECTIONSKIPTRAN
                // request). The full client-side transition — restoring the
                // negotiated database/language/collation and clearing
                // session-bound caches — is applied by
                // `TdsClient::on_reset_connection_ack`, which runs before this
                // token is captured, so nothing is done here beyond logging.
                info!("Connection reset acknowledged by server");
                Ok(())
            }
            EnvChangeTokenSubType::UserInstanceName => {
                Err(crate::error::Error::UnimplementedFeature {
                    feature: "UserInstanceName environment change".to_string(),
                    context: "capture_change_property".to_string(),
                })
            }
            EnvChangeTokenSubType::Routing | EnvChangeTokenSubType::EnhancedRouting => {
                Err(crate::error::Error::UnimplementedFeature {
                    feature: "Routing environment change".to_string(),
                    context: "capture_change_property".to_string(),
                })
            }
            EnvChangeTokenSubType::Unknown(value) => {
                // Log unknown environment change subtypes but don't fail
                info!("Unknown environment change subtype: {}", value);
                Ok(())
            }
        }
    }
}

pub(crate) const ALREADY_EXECUTING_ERROR: &str = "There is an open batch on the current connection. It must be closed or fully consumed before executing another operation.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::tokens::{
        EnvChangeContainer, EnvChangeToken, EnvChangeTokenSubType, SqlCollation,
    };

    /// Fresh `NegotiatedSettings` for exercising `capture_change_property`'s
    /// database / language / collation write-through.
    fn new_ns() -> NegotiatedSettings {
        crate::handler::handler_factory::create_test_negotiated_settings_internal()
    }

    #[test]
    fn test_new_execution_context() {
        let ctx = ExecutionContext::new();
        assert_eq!(ctx.get_transaction_descriptor(), 0);
        assert_eq!(ctx.get_outstanding_requests(), 1);
        assert!(!ctx.has_open_batch());
        assert!(!ctx.has_open_result_set());
        assert!(!ctx.has_active_transaction());
    }

    #[test]
    fn test_has_active_transaction() {
        let mut ctx = ExecutionContext::new();

        // Initially no active transaction
        assert!(!ctx.has_active_transaction());
        assert_eq!(ctx.get_transaction_descriptor(), 0);

        // Simulate BEGIN TRANSACTION by setting a non-zero descriptor
        // (In practice this happens via ENVCHANGE token processing)
        let begin_txn_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::BeginTransaction,
            change_type: (0u64, 12345678u64).into(),
        };
        ctx.capture_change_property(&begin_txn_token, &mut new_ns())
            .unwrap();

        // Now transaction is active
        assert!(ctx.has_active_transaction());
        assert_eq!(ctx.get_transaction_descriptor(), 12345678);

        // Simulate COMMIT TRANSACTION by setting descriptor back to 0
        let commit_txn_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::CommitTransaction,
            change_type: (12345678u64, 0u64).into(),
        };
        ctx.capture_change_property(&commit_txn_token, &mut new_ns())
            .unwrap();

        // Transaction is no longer active
        assert!(!ctx.has_active_transaction());
        assert_eq!(ctx.get_transaction_descriptor(), 0);
    }

    #[test]
    fn test_set_has_open_batch() {
        let mut ctx = ExecutionContext::new();
        assert!(!ctx.has_open_batch());
        ctx.set_has_open_batch(true);
        assert!(ctx.has_open_batch());
        ctx.set_has_open_batch(false);
        assert!(!ctx.has_open_batch());
    }

    #[test]
    fn test_set_has_open_result_set() {
        let mut ctx = ExecutionContext::new();
        assert!(!ctx.has_open_result_set());
        ctx.set_has_open_result_set(true);
        assert!(ctx.has_open_result_set());
        ctx.set_has_open_result_set(false);
        assert!(!ctx.has_open_result_set());
    }

    #[test]
    fn test_capture_begin_transaction() {
        let mut ctx = ExecutionContext::new();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::BeginTransaction,
            change_type: EnvChangeContainer::from((0_u64, 12345_u64)),
        };
        ctx.capture_change_property(&change_token, &mut new_ns())
            .unwrap();
        assert_eq!(ctx.get_transaction_descriptor(), 12345);
    }

    #[test]
    fn test_capture_commit_transaction() {
        let mut ctx = ExecutionContext::new();
        ctx.transaction_descriptor = 999;
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::CommitTransaction,
            change_type: EnvChangeContainer::from((999_u64, 0_u64)),
        };
        ctx.capture_change_property(&change_token, &mut new_ns())
            .unwrap();
        assert_eq!(ctx.get_transaction_descriptor(), 0);
    }

    #[test]
    fn test_capture_rollback_transaction() {
        let mut ctx = ExecutionContext::new();
        ctx.transaction_descriptor = 888;
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::RollbackTransaction,
            change_type: EnvChangeContainer::from((888_u64, 0_u64)),
        };
        ctx.capture_change_property(&change_token, &mut new_ns())
            .unwrap();
        assert_eq!(ctx.get_transaction_descriptor(), 0);
    }

    #[test]
    fn test_capture_database_change() {
        let mut ctx = ExecutionContext::new();
        let mut ns = new_ns();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::Database,
            change_type: EnvChangeContainer::from(("OldDB".to_string(), "NewDB".to_string())),
        };
        let before = ns.database_change_count;
        ctx.capture_change_property(&change_token, &mut ns).unwrap();
        assert_eq!(ns.database, "NewDB");
        assert_eq!(ns.database_change_count, before.wrapping_add(1));
    }

    /// `USE [X]` while already in `X` reports an `ENV_DATABASE` whose old and
    /// new names are equal. The name alone therefore cannot tell a consumer
    /// anything changed, which is why the count advances regardless — msodbcsql
    /// flags its `USER_NAME()` refresh on any such token without comparing
    /// names (`sqlctokn.cpp:2866-2882`), and combined with an `EXECUTE AS` this
    /// is the only signal that the database principal moved.
    #[test]
    fn test_capture_database_change_counts_a_same_name_event() {
        let mut ctx = ExecutionContext::new();
        let mut ns = new_ns();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::Database,
            change_type: EnvChangeContainer::from(("master".to_string(), "master".to_string())),
        };
        let before = ns.database_change_count;

        ctx.capture_change_property(&change_token, &mut ns).unwrap();

        assert_eq!(ns.database, "master", "the name is unchanged, as expected");
        assert_eq!(
            ns.database_change_count,
            before.wrapping_add(1),
            "a same-name database change must still be counted; the name cannot carry this"
        );
    }

    #[test]
    fn test_capture_language_change() {
        let mut ctx = ExecutionContext::new();
        let mut ns = new_ns();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::Language,
            change_type: EnvChangeContainer::from(("".to_string(), "us_english".to_string())),
        };
        ctx.capture_change_property(&change_token, &mut ns).unwrap();
        assert_eq!(ns.language, "us_english");
    }

    #[test]
    fn test_capture_sql_collation() {
        let mut ctx = ExecutionContext::new();
        let mut ns = new_ns();
        let collation = SqlCollation {
            info: 0,
            lcid_language_id: 1033,
            col_flags: 0,
            sort_id: 52,
        };
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::SqlCollation,
            change_type: EnvChangeContainer::from((Some(SqlCollation::default()), Some(collation))),
        };
        ctx.capture_change_property(&change_token, &mut ns).unwrap();
        assert_eq!(ns.database_collation.lcid_language_id, 1033);
    }

    #[test]
    fn test_database_change_writes_through_to_negotiated_settings() {
        let mut ctx = ExecutionContext::new();
        let mut ns = new_ns();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::Database,
            change_type: EnvChangeContainer::from(("master".to_string(), "tempdb".to_string())),
        };
        ctx.capture_change_property(&change_token, &mut ns).unwrap();
        assert_eq!(ns.database, "tempdb");
    }

    #[test]
    fn test_language_change_writes_through_to_negotiated_settings() {
        let mut ctx = ExecutionContext::new();
        let mut ns = new_ns();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::Language,
            change_type: EnvChangeContainer::from(("".to_string(), "français".to_string())),
        };
        ctx.capture_change_property(&change_token, &mut ns).unwrap();
        assert_eq!(ns.language, "français");
    }

    #[test]
    fn test_collation_change_writes_through_to_negotiated_settings() {
        let mut ctx = ExecutionContext::new();
        let mut ns = new_ns();
        let collation = SqlCollation {
            info: 0,
            lcid_language_id: 1036,
            col_flags: 0,
            sort_id: 52,
        };
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::SqlCollation,
            change_type: EnvChangeContainer::from((Some(SqlCollation::default()), Some(collation))),
        };
        ctx.capture_change_property(&change_token, &mut ns).unwrap();
        assert_eq!(ns.database_collation.lcid_language_id, 1036);
    }

    /// TDS collation bytes: a little-endian LCID-and-flags word, then the SQL
    /// sort ID. Bit 20 of the word is `fIgnoreCase`.
    fn collation(bytes: [u8; 5]) -> SqlCollation {
        SqlCollation::try_from(&bytes[..]).unwrap()
    }

    const CI_AS: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34]; // SQL_Latin1_General_CP1_CI_AS
    const CI_AI: [u8; 5] = [0x09, 0x04, 0xF0, 0x00, 0x00]; // Latin1_General_CI_AI
    const CI_AS_KS_WS: [u8; 5] = [0x09, 0x04, 0x10, 0x00, 0x00]; // Latin1_General_CI_AS_KS_WS
    const CS_AS: [u8; 5] = [0x09, 0x04, 0xC0, 0x00, 0x00]; // Latin1_General_CS_AS
    const CS_AI: [u8; 5] = [0x09, 0x04, 0xE0, 0x00, 0x00]; // Latin1_General_CS_AI
    const BIN2: [u8; 5] = [0x09, 0x04, 0x00, 0x02, 0x00]; // Latin1_General_BIN2
    const SQL_CS_AS: [u8; 5] = [0x09, 0x04, 0xC0, 0x00, 0x33]; // SQL_Latin1_General_CP1_CS_AS

    fn capture_collation(ctx: &mut ExecutionContext, ns: &mut NegotiatedSettings, bytes: [u8; 5]) {
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::SqlCollation,
            change_type: EnvChangeContainer::from((
                Some(ns.database_collation),
                Some(collation(bytes)),
            )),
        };
        ctx.capture_change_property(&change_token, ns).unwrap();
    }

    fn ns_with_case_insensitive_collation() -> NegotiatedSettings {
        let mut ns = new_ns();
        ns.database_collation = collation(CI_AS);
        ns.case_sensitive_collation_seen = false;
        ns
    }

    /// Only `fIgnoreCase` matters; the accent, kana and width bits do not.
    #[test]
    fn each_case_insensitive_collation_leaves_the_flag_clear() {
        for bytes in [CI_AS, CI_AI, CI_AS_KS_WS] {
            let mut ctx = ExecutionContext::new();
            let mut ns = ns_with_case_insensitive_collation();
            capture_collation(&mut ctx, &mut ns, bytes);
            assert!(!ns.case_sensitive_collation_seen, "{bytes:02x?}");
        }
    }

    #[test]
    fn each_case_sensitive_collation_sets_the_flag() {
        for bytes in [CS_AS, CS_AI, BIN2, SQL_CS_AS] {
            let mut ctx = ExecutionContext::new();
            let mut ns = ns_with_case_insensitive_collation();
            capture_collation(&mut ctx, &mut ns, bytes);
            assert!(ns.case_sensitive_collation_seen, "{bytes:02x?}");
        }
    }

    /// msodbcsql only ever sets `SERVCAP_ANSICASESENSITIVE`
    /// (`sqlctokn.cpp:2994-2998`): `USE` back to a case-insensitive database
    /// keeps the connection case-sensitive.
    #[test]
    fn the_flag_survives_a_change_back_to_a_case_insensitive_collation() {
        let mut ctx = ExecutionContext::new();
        let mut ns = ns_with_case_insensitive_collation();
        capture_collation(&mut ctx, &mut ns, CS_AS);
        capture_collation(&mut ctx, &mut ns, CI_AS);
        assert!(ns.database_collation.ignore_case());
        assert!(ns.case_sensitive_collation_seen);
    }

    #[test]
    fn a_collation_change_without_a_new_value_leaves_the_flag_clear() {
        let mut ctx = ExecutionContext::new();
        let mut ns = ns_with_case_insensitive_collation();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::SqlCollation,
            change_type: EnvChangeContainer::from((Some(collation(CS_AS)), None)),
        };
        ctx.capture_change_property(&change_token, &mut ns).unwrap();
        assert!(!ns.case_sensitive_collation_seen);
    }

    #[test]
    fn test_capture_enlist_dtc_transaction() {
        let mut ctx = ExecutionContext::new();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::EnlistDtcTransaction,
            change_type: EnvChangeContainer::from((0_u64, 54321_u64)),
        };
        ctx.capture_change_property(&change_token, &mut new_ns())
            .unwrap();
        assert_eq!(ctx.get_transaction_descriptor(), 54321);
    }

    #[test]
    fn test_capture_defect_transaction() {
        let mut ctx = ExecutionContext::new();
        ctx.transaction_descriptor = 777;
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::DefectTransaction,
            change_type: EnvChangeContainer::from((777_u64, 0_u64)),
        };
        ctx.capture_change_property(&change_token, &mut new_ns())
            .unwrap();
        assert_eq!(ctx.get_transaction_descriptor(), 0);
    }

    #[test]
    fn test_capture_unknown_subtype() {
        let mut ctx = ExecutionContext::new();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::Unknown(255),
            change_type: EnvChangeContainer::from((0_u64, 0_u64)),
        };
        // Should not error on unknown subtype
        assert!(
            ctx.capture_change_property(&change_token, &mut new_ns())
                .is_ok()
        );
    }

    #[test]
    fn test_capture_packet_size_error() {
        let mut ctx = ExecutionContext::new();
        let change_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::PacketSize,
            change_type: EnvChangeContainer::from((0_u64, 0_u64)),
        };
        assert!(
            ctx.capture_change_property(&change_token, &mut new_ns())
                .is_err()
        );
    }

    #[test]
    fn test_already_executing_error_constant() {
        assert!(ALREADY_EXECUTING_ERROR.contains("open batch"));
    }

    // --- Type mismatch error tests ---

    #[test]
    fn test_transaction_with_non_uint64_container() {
        let mut ctx = ExecutionContext::new();
        for sub_type in [
            EnvChangeTokenSubType::BeginTransaction,
            EnvChangeTokenSubType::CommitTransaction,
            EnvChangeTokenSubType::RollbackTransaction,
            EnvChangeTokenSubType::EnlistDtcTransaction,
            EnvChangeTokenSubType::DefectTransaction,
            EnvChangeTokenSubType::TransactionEnded,
        ] {
            let token = EnvChangeToken {
                sub_type,
                change_type: EnvChangeContainer::from(("a".to_string(), "b".to_string())),
            };
            let err = ctx
                .capture_change_property(&token, &mut new_ns())
                .unwrap_err();
            assert!(
                matches!(err, crate::error::Error::ProtocolError(ref msg) if msg.contains("UInt64")),
                "Expected ProtocolError for {sub_type:?}, got: {err:?}"
            );
        }
    }

    #[test]
    fn test_database_with_non_string_container() {
        let mut ctx = ExecutionContext::new();
        let token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::Database,
            change_type: EnvChangeContainer::from((0_u64, 1_u64)),
        };
        let err = ctx
            .capture_change_property(&token, &mut new_ns())
            .unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ProtocolError(ref msg) if msg.contains("String"))
        );
    }

    #[test]
    fn test_language_with_non_string_container() {
        let mut ctx = ExecutionContext::new();
        let token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::Language,
            change_type: EnvChangeContainer::from((0_u64, 1_u64)),
        };
        let err = ctx
            .capture_change_property(&token, &mut new_ns())
            .unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ProtocolError(ref msg) if msg.contains("String"))
        );
    }

    #[test]
    fn test_sql_collation_with_non_collation_container() {
        let mut ctx = ExecutionContext::new();
        let token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::SqlCollation,
            change_type: EnvChangeContainer::from(("a".to_string(), "b".to_string())),
        };
        let err = ctx
            .capture_change_property(&token, &mut new_ns())
            .unwrap_err();
        assert!(
            matches!(err, crate::error::Error::ProtocolError(ref msg) if msg.contains("Collation"))
        );
    }

    #[test]
    fn test_character_set_env_change_updates_and_clears() {
        let mut ctx = ExecutionContext::new();
        let mut ns = new_ns();
        let set_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::CharacterSet,
            change_type: EnvChangeContainer::from((String::new(), "iso_1".to_string())),
        };
        ctx.capture_change_property(&set_token, &mut ns).unwrap();
        assert_eq!(ns.char_set.as_deref(), Some("iso_1"));

        let clear_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::CharacterSet,
            change_type: EnvChangeContainer::from(("iso_1".to_string(), String::new())),
        };
        ctx.capture_change_property(&clear_token, &mut ns).unwrap();
        assert_eq!(ns.char_set, None);

        let bad_token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::CharacterSet,
            change_type: EnvChangeContainer::from((0_u64, 1_u64)),
        };
        let err = ctx
            .capture_change_property(&bad_token, &mut ns)
            .unwrap_err();
        assert!(matches!(err, crate::error::Error::ProtocolError(_)));
    }

    #[test]
    fn test_reset_for_mars_reuse_restores_initial_state() {
        let mut ctx = ExecutionContext::new();
        ctx.set_transaction_descriptor(0xDEAD_BEEF);
        ctx.set_has_open_batch(true);
        ctx.set_has_open_result_set(true);
        ctx.reset_for_mars_reuse();
        assert_eq!(ctx.get_transaction_descriptor(), 0);
        assert!(!ctx.has_open_batch());
        assert!(!ctx.has_open_result_set());
        assert_eq!(ctx.get_outstanding_requests(), 1);
    }

    #[test]
    fn test_transaction_ended_env_change_clears_descriptor() {
        for (old_val, new_val) in [
            (0x1122_3344_5566_7788_u64, 0_u64),
            (0_u64, 0x1122_3344_5566_7788_u64),
        ] {
            let mut ctx = ExecutionContext::new();
            let mut ns = new_ns();
            ctx.set_transaction_descriptor(0x1122_3344_5566_7788);
            let token = EnvChangeToken {
                sub_type: EnvChangeTokenSubType::TransactionEnded,
                change_type: EnvChangeContainer::from((old_val, new_val)),
            };
            ctx.capture_change_property(&token, &mut ns).unwrap();
            assert_eq!(
                ctx.get_transaction_descriptor(),
                0,
                "old={old_val:#x} new={new_val:#x}"
            );
        }
    }

    // --- Unimplemented feature tests ---

    #[test]
    fn test_unimplemented_env_change_subtypes() {
        let mut ctx = ExecutionContext::new();
        let dummy = EnvChangeContainer::from((0_u64, 0_u64));
        let unimplemented_subtypes = [
            EnvChangeTokenSubType::UnicodeDataSortingLocalId,
            EnvChangeTokenSubType::UnicodeDataSortingComparisonFlags,
            EnvChangeTokenSubType::DatabaseMirroringPartner,
            EnvChangeTokenSubType::PromoteTransaction,
            EnvChangeTokenSubType::TransactionManagerAddress,
            EnvChangeTokenSubType::UserInstanceName,
            EnvChangeTokenSubType::Routing,
            EnvChangeTokenSubType::EnhancedRouting,
        ];
        for sub_type in unimplemented_subtypes {
            let token = EnvChangeToken {
                sub_type,
                change_type: dummy.clone(),
            };
            let err = ctx
                .capture_change_property(&token, &mut new_ns())
                .unwrap_err();
            assert!(
                matches!(err, crate::error::Error::UnimplementedFeature { .. }),
                "Expected UnimplementedFeature for {sub_type:?}, got: {err:?}"
            );
        }
    }

    #[test]
    fn test_reset_connection_env_change_is_accepted() {
        // The server sends a ResetConnection ENVCHANGE to acknowledge a
        // RESETCONNECTION / RESETCONNECTIONSKIPTRAN request. It must be
        // accepted gracefully rather than treated as an unimplemented feature.
        let mut ctx = ExecutionContext::new();
        let token = EnvChangeToken {
            sub_type: EnvChangeTokenSubType::ResetConnection,
            change_type: EnvChangeContainer::from((Vec::<u8>::new(), Vec::<u8>::new())),
        };
        assert!(ctx.capture_change_property(&token, &mut new_ns()).is_ok());
    }
}
