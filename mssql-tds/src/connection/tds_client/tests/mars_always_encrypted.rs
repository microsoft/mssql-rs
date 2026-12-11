// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Always Encrypted on a MARS connection: every client of the connection, the
//! primary and each session client, uses the login's settings, keys and
//! describes.

use super::*;
use crate::connection::client_context::ColumnEncryptionSetting;
use crate::connection::multi_subnet_failover::{
    MultiSubnetFailoverPolicy, MultiSubnetFailoverSource,
};
use crate::connection::transport::network_transport::SmpTransportTemplate;
use crate::connection::transport::smp::INITIAL_SMP_WINDOW;
use crate::core::EncryptionSetting;
use crate::message::features::always_encrypted::AlwaysEncryptedFeature;
use crate::message::login::Feature;
use crate::query::metadata::CekTableEntry;
use crate::security::describe_parameter_encryption::DescribeParameterEncryptionResult;
use crate::security::query_metadata_cache::QueryMetadataCache;

const SQL: &str = "INSERT INTO t (val) VALUES (@val)";
const PARAMS: &str = "@val int";
const POLICY: MultiSubnetFailoverPolicy = MultiSubnetFailoverPolicy {
    enabled: true,
    source: MultiSubnetFailoverSource::Connection,
    inapplicable: None,
};

/// A MARS connection whose login enabled Always Encrypted, which the server
/// acknowledged, as `activate_mars` leaves it: the connection holds the login's
/// recovery context and the primary keeps an empty one. `tokens` answer the
/// primary; the returned duplex end keeps the connection's sessions open.
fn always_encrypted_mars(
    tokens: Vec<Tokens>,
) -> (TdsClient, Arc<MarsConnection>, tokio::io::DuplexStream) {
    let mut primary = create_test_client_with_tokens(tokens);
    let mut feature = AlwaysEncryptedFeature::default();
    feature.set_acknowledged(true);
    primary
        .negotiated_settings
        .session_settings
        .supported_features
        .push(Box::new(feature));
    let login = primary
        .recovery_context
        .client_context
        .as_mut()
        .expect("the login's context");
    login.column_encryption_setting = ColumnEncryptionSetting::Enabled;
    login.resolved_multi_subnet_failover = Some(POLICY);

    let (stream, peer) = tokio::io::duplex(64 * 1024);
    let template = SmpTransportTemplate {
        encryption: None,
        packet_size: 4096,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: true,
        data_classification_version: None,
    };
    let recovery = std::mem::replace(&mut *primary.recovery_context, RecoveryContext::new());
    let mars = MarsConnection::new(
        SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW),
        template,
        &primary.negotiated_settings,
        recovery,
    );
    primary.mars = Some(Arc::clone(&mars));
    primary.mars_state = Some(Box::new(MarsClientState::new_primary()));
    (primary, mars, peer)
}

/// A describe reporting no keys and no encrypted parameters.
fn empty_describe_response() -> Vec<Tokens> {
    vec![
        int_col_metadata(1),
        done_more(),
        int_col_metadata(1),
        done_no_more(),
    ]
}

#[tokio::test]
async fn every_mars_client_uses_the_logins_always_encrypted_settings() {
    let (mut primary, mars, _peer) = always_encrypted_mars(Vec::new());
    let mut session = mars.build_session_client(None).unwrap();
    // The connection's database, apart from each client's own.
    mars.shared_env.lock().unwrap().database = "elsewhere".to_string();
    let result_set = Arc::new(ColMetadataToken {
        cek_table: vec![CekTableEntry {
            database_id: 5,
            cek_id: 1,
            cek_version: 1,
            cek_md_version: [0; 8],
            encrypted_cek_values: Vec::new(),
        }],
        ..ColMetadataToken::default()
    });

    let mut cek_caches = Vec::new();
    for client in [&mut primary, &mut *session] {
        client.current_command_ce_setting = ExecutionColumnEncryptionSetting::UseConnectionSetting;
        assert_eq!(
            client.effective_command_ce_setting(),
            ExecutionColumnEncryptionSetting::Enabled
        );
        assert!(client.should_encrypt_parameters());
        assert!(client.should_encrypt_bulk_copy());
        let (_, cek_cache, _) = client.cloned_ce_key_material().unwrap();
        cek_caches.push(cek_cache);
        assert!(
            client
                .resolve_cell_decryptor(&result_set)
                .await
                .unwrap()
                .is_some()
        );
        let secondary = client
            .secondary_client_context()
            .expect("the login's settings");
        assert_eq!(
            secondary.column_encryption_setting,
            ColumnEncryptionSetting::Enabled
        );
        assert_ne!(client.negotiated_settings.database, "elsewhere");
        assert_eq!(secondary.database, "elsewhere");
        assert_eq!(secondary.multi_subnet_failover_policy(), Some(POLICY));
        assert_eq!(client.multi_subnet_failover_policy(), Some(POLICY));
    }
    assert!(
        Arc::ptr_eq(&cek_caches[0], &cek_caches[1]),
        "the connection's clients unwrap keys into one cache"
    );
}

/// Admits the primary's command as `mars_admit_primary` does, but keeps the
/// transport that answers it with canned tokens.
async fn admit(primary: &mut TdsClient, mars: &Arc<MarsConnection>) {
    let admitted = mars.admit_request(None, true, None, None).await.unwrap();
    let state = primary.mars_state.as_mut().unwrap();
    state.request_interval = Some(admitted.token.interval());
    state.primary_token = Some(admitted.token);
}

async fn cached(mars: &Arc<MarsConnection>, database: &str) -> CachedDescribe {
    let probe = mars.admit_request(None, true, None, None).await.unwrap();
    assert!(
        probe.token.interval().admitted_alone(),
        "cache check must run alone or cached_describe bypasses"
    );
    mars.cached_describe(
        Some(probe.token.interval()),
        database,
        &QueryMetadataCache::key(database, SQL),
    )
}

/// One client's describe serves the others, and every client counts the
/// connection's round trips.
#[tokio::test]
async fn a_describe_made_by_one_mars_client_serves_the_others() {
    let (mut primary, mars, _peer) = always_encrypted_mars(empty_describe_response());
    admit(&mut primary, &mars).await;

    let described = primary
        .describe_parameters_cached(SQL, PARAMS, false, None, None)
        .await
        .unwrap();
    primary.close_query().await.unwrap();

    // Admitted alone after the primary finishes, the session hits the cache;
    // a miss would wait for a server this session has not got.
    let admitted = mars.admit_request(None, true, None, None).await.unwrap();
    let mut session = mars.build_admitted_client(&admitted).unwrap();
    let served = tokio::time::timeout(
        Duration::from_secs(5),
        session.describe_parameters_cached(SQL, PARAMS, false, None, None),
    )
    .await
    .expect("served from the connection's cache")
    .unwrap();

    assert!(Arc::ptr_eq(&described, &served));
    assert_eq!(primary.describe_round_trips(), 1);
    assert_eq!(session.describe_round_trips(), 1);
}

/// A request's own describe serves the primary too: what a request learns,
/// admitted alone, is the connection's.
#[tokio::test]
async fn a_describe_made_by_a_request_serves_the_primary() {
    let (mut primary, mars, _peer) = always_encrypted_mars(Vec::new());
    let admitted = mars.admit_request(None, true, None, None).await.unwrap();
    let mut request = create_test_client_with_tokens(empty_describe_response());
    request.mars = Some(Arc::clone(&mars));
    let mut state = MarsClientState::new_child();
    state.request_interval = Some(admitted.token.interval());
    request.mars_state = Some(Box::new(state));

    let described = request
        .describe_parameters_cached(SQL, PARAMS, false, None, None)
        .await
        .unwrap();
    drop(admitted);
    admit(&mut primary, &mars).await;
    // A miss would wait for a server the primary has not got.
    let served = tokio::time::timeout(
        Duration::from_secs(5),
        primary.describe_parameters_cached(SQL, PARAMS, false, None, None),
    )
    .await
    .expect("served from the connection's cache")
    .unwrap();

    assert!(Arc::ptr_eq(&described, &served));
    assert_eq!(primary.describe_round_trips(), 1);
}

/// The describe's response ends before the statement it describes is sent,
/// which the primary sends with its command's session and admission.
#[tokio::test]
async fn the_primary_keeps_its_admission_across_its_describe() {
    let (mut primary, mars, _peer) = always_encrypted_mars(empty_describe_response());
    admit(&mut primary, &mars).await;

    primary
        .describe_parameters_cached(SQL, PARAMS, false, None, None)
        .await
        .unwrap();

    assert!(primary.mars_primary_admitted());
    // The statement's own response ends the command.
    primary.close_query().await.unwrap();
    assert!(!primary.mars_primary_admitted());
}

/// Another request may already have changed the database on the server, with
/// its response unread, when a describe beside it runs, or may start while it
/// runs: either way the describe serves only its own command.
#[tokio::test]
async fn a_describe_made_beside_another_request_is_not_shared() {
    for other_running_first in [true, false] {
        let (mut primary, mars, _peer) = always_encrypted_mars(empty_describe_response());
        let running = if other_running_first {
            Some(mars.admit_request(None, true, None, None).await.unwrap())
        } else {
            None
        };
        admit(&mut primary, &mars).await;
        let beside = match running {
            Some(running) => running,
            None => mars.admit_request(None, true, None, None).await.unwrap(),
        };

        primary
            .describe_parameters_cached(SQL, PARAMS, false, None, None)
            .await
            .unwrap();

        let database = primary.negotiated_settings.database.clone();
        primary.close_query().await.unwrap();
        drop(beside);
        assert!(
            matches!(cached(&mars, &database).await, CachedDescribe::Miss(_)),
            "other request running first: {other_running_first}"
        );
    }
}

/// A client that sees another database than the connection is known to be in
/// describes for itself: it neither uses the connection's cache nor fills it.
#[tokio::test]
async fn a_mars_client_in_another_database_keeps_its_describe_to_itself() {
    let (mut primary, mars, _peer) = always_encrypted_mars(empty_describe_response());
    admit(&mut primary, &mars).await;
    assert_ne!(primary.negotiated_settings.database, "elsewhere");
    primary.negotiated_settings.database = "elsewhere".to_string();
    // Cached while the connection was known to be in that database.
    let earlier = Arc::new(DescribeParameterEncryptionResult::new());
    mars.shared_prepared
        .lock()
        .unwrap()
        .query_metadata_cache
        .insert(
            QueryMetadataCache::key("elsewhere", SQL),
            Arc::clone(&earlier),
        );

    let described = primary
        .describe_parameters_cached(SQL, PARAMS, false, None, None)
        .await
        .unwrap();

    assert_eq!(primary.describe_round_trips(), 1);
    assert!(!Arc::ptr_eq(&described, &earlier));
    primary.close_query().await.unwrap();
    mars.shared_env.lock().unwrap().database = "elsewhere".to_string();
    assert!(matches!(
        cached(&mars, "elsewhere").await,
        CachedDescribe::Hit(kept) if Arc::ptr_eq(&kept, &earlier)
    ));
}

/// A primary command that fails after its admission but before sending its
/// request, as it can on a key it cannot unwrap, ends before the next command
/// is admitted, so the two do not overlap.
#[tokio::test]
async fn a_primary_command_that_failed_before_sending_ends_before_the_next() {
    let (mut primary, _mars, _peer) = always_encrypted_mars(Vec::new());
    primary.check_and_reconnect(None, None).await.unwrap();
    primary.check_and_reconnect(None, None).await.unwrap();

    let interval = primary.mars_state.as_ref().unwrap().request_interval;
    assert!(interval.is_some_and(RequestInterval::admitted_alone));
}

/// A command dropped during its describe ends its hold with it, so the cleanup
/// that follows ends the command.
#[tokio::test]
async fn a_command_dropped_during_its_describe_ends_with_close_query() {
    let (mut primary, mars, _peer) = always_encrypted_mars(empty_describe_response());
    admit(&mut primary, &mars).await;
    let transaction_request = Arc::clone(&mars.txn_barrier).write_owned().await;

    let describe = primary.describe_parameters_cached(SQL, PARAMS, false, None, None);
    let dropped = tokio::time::timeout(Duration::from_millis(50), describe).await;
    assert!(
        dropped.is_err(),
        "the describe waits behind the transaction"
    );
    drop(transaction_request);

    primary.close_query().await.unwrap();
    assert!(!primary.mars_primary_admitted());
    assert_eq!(mars.active_request_count(), 0);
}
