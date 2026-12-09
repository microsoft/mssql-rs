// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Stamping a MARS request with the connection's transaction descriptor waits
//! behind a transaction manager request within the stamping request's bounds.

use super::*;

/// The wait for a transaction request holding the barrier ends at the stamping
/// request's budget or cancellation, and what it took is charged, in whole
/// seconds, to the budget its packet writer starts with.
#[tokio::test(start_paused = true)]
async fn stamping_waits_for_a_transaction_request_within_its_bounds() {
    let (mut primary, mars, _peer) = mars_primary();
    let admitted = mars.admit_request(None, true, None, None).await.unwrap();
    let state = primary.mars_state.as_mut().unwrap();
    state.request_interval = Some(admitted.token.interval());
    state.primary_token = Some(admitted.token);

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
    let admitted = mars.admit_request(None, true, None, None).await.unwrap();
    let state = primary.mars_state.as_mut().unwrap();
    state.request_interval = Some(admitted.token.interval());
    state.primary_token = Some(admitted.token);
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
