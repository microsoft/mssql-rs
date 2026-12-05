// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Stamping a MARS request with the connection's transaction descriptor waits
//! behind a transaction manager request within the stamping request's bounds.

use super::*;
use crate::connection::transport::network_transport::SmpTransportTemplate;
use crate::connection::transport::smp::INITIAL_SMP_WINDOW;
use crate::core::EncryptionSetting;

/// A primary client of a MARS connection, as `activate_mars` leaves it; the
/// returned duplex end keeps the connection open.
fn mars_primary() -> (TdsClient, Arc<MarsConnection>, tokio::io::DuplexStream) {
    let mut primary = create_test_client_with_tokens(Vec::new());
    let (stream, peer) = tokio::io::duplex(64 * 1024);
    let template = SmpTransportTemplate {
        encryption: None,
        packet_size: 4096,
        encryption_setting: EncryptionSetting::PreferOff,
        use_tds74_tls_wrapping: false,
        column_encryption_supported: false,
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

/// The wait for a transaction request holding the barrier ends at the stamping
/// request's budget or cancellation, and what it took is charged, in whole
/// seconds, to the budget its packet writer starts with.
#[tokio::test(start_paused = true)]
async fn stamping_waits_for_a_transaction_request_within_its_bounds() {
    let (mut primary, mars, _peer) = mars_primary();

    let transaction_request = Arc::clone(&mars.txn_barrier).write_owned().await;
    let released = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        drop(transaction_request);
    });
    let mut budget = Some(5);
    let stamp = primary
        .stamp_mars_transaction(&mut budget, None)
        .await
        .unwrap();
    assert!(stamp.is_some());
    assert_eq!(budget, Some(3));
    drop(stamp);
    released.await.unwrap();

    let transaction_request = Arc::clone(&mars.txn_barrier).write_owned().await;
    let started = tokio::time::Instant::now();
    let mut budget = Some(2);
    let expired = tokio::time::timeout(
        Duration::from_secs(60),
        primary.stamp_mars_transaction(&mut budget, None),
    )
    .await
    .expect("the wait ends at the budget");
    assert!(
        matches!(expired, Err(crate::error::Error::TimeoutError(_))),
        "{expired:?}"
    );
    assert_eq!(started.elapsed(), Duration::from_secs(2));

    let cancel = CancelHandle::new();
    let cancel_soon = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel.cancel();
    };
    let started = tokio::time::Instant::now();
    let mut unbounded = None;
    let (cancelled, ()) = tokio::join!(
        tokio::time::timeout(
            Duration::from_secs(60),
            primary.stamp_mars_transaction(&mut unbounded, Some(&cancel)),
        ),
        cancel_soon
    );
    let cancelled = cancelled.expect("the wait ends at the cancellation");
    assert!(
        matches!(
            cancelled,
            Err(crate::error::Error::OperationCancelledError(_))
        ),
        "{cancelled:?}"
    );
    assert_eq!(started.elapsed(), Duration::from_secs(1));
    drop(transaction_request);
}

/// An absolute deadline earlier than the budget, a bulk copy's, ends the wait at
/// that deadline.
#[tokio::test(start_paused = true)]
async fn an_absolute_deadline_ends_the_wait_before_the_budget() {
    let (mut primary, mars, _peer) = mars_primary();
    let transaction_request = Arc::clone(&mars.txn_barrier).write_owned().await;
    let started = tokio::time::Instant::now();
    let deadline = (started + Duration::from_secs(1)).into_std();
    let mut budget = Some(30);
    let expired = tokio::time::timeout(
        Duration::from_secs(60),
        primary.stamp_mars_transaction_within(&mut budget, Some(deadline), None),
    )
    .await
    .expect("the wait ends at the deadline");
    assert!(
        matches!(expired, Err(crate::error::Error::TimeoutError(_))),
        "{expired:?}"
    );
    assert_eq!(started.elapsed(), Duration::from_secs(1));
    drop(transaction_request);
}
