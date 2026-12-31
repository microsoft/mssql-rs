// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

#[tokio::test]
async fn reconnect_fails_when_not_negotiated() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = false;

    let result = client.reconnect(Duration::from_secs(10), None).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("Session not recoverable"),
        "Expected SessionNotRecoverable, got: {err}"
    );
}

#[tokio::test]
async fn abort_partial_request_preserves_recovery_after_safe_shutdown() {
    let transport = TestTransport::new();
    let closes = Arc::clone(&transport.close_calls);
    let mut client = create_test_client_with_transport(transport);
    client.recovery_context.session_recovery_negotiated = true;
    client.execution_context.set_has_open_batch(true);

    client.abort_partial_request().await;

    assert!(client.is_session_recovery_enabled());
    assert!(!client.has_open_batch());
    assert!(client.is_connection_dead());
    assert_eq!(closes.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reconnect_fails_when_no_client_context() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    client.recovery_context.client_context = None;

    let result = client.reconnect(Duration::from_secs(10), None).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("No client context"),
        "Expected no client context error, got: {err}"
    );
}

#[tokio::test]
async fn reconnect_fails_when_transaction_active() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    client.execution_context.set_transaction_descriptor(999);

    let result = client.reconnect(Duration::from_secs(10), None).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("Session not recoverable"),
        "Expected SessionNotRecoverable, got: {err}"
    );
}

#[tokio::test]
async fn reconnect_fails_when_batch_open() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    client.execution_context.set_has_open_batch(true);

    let result = client.reconnect(Duration::from_secs(10), None).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("Session not recoverable"),
        "Expected SessionNotRecoverable, got: {err}"
    );
}

#[tokio::test]
async fn reconnect_fails_with_zero_timeout() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;

    let err = client.reconnect(Duration::ZERO, None).await.unwrap_err();
    assert!(
        matches!(err, crate::error::Error::TimeoutError(_)),
        "{err:?}"
    );
    assert!(client.is_session_recovery_enabled());
}

/// Covers the elapsed branch of `attempt_within` directly, since nothing
/// in `reconnect`'s own tests can provoke it: every failure a test can
/// reach today (no server, bad recovery state, ...) returns well before
/// any deadline. `start_paused` lets the timeout fire on a fake clock
/// instead of a real, slow connect attempt.
#[tokio::test(start_paused = true)]
async fn attempt_within_times_out_when_the_future_never_completes() {
    let remaining = Duration::from_secs(5);
    let handle = tokio::spawn(attempt_within(
        remaining,
        std::future::pending::<TdsResult<()>>(),
    ));

    tokio::time::advance(remaining + Duration::from_millis(1)).await;

    let result = handle.await.expect("attempt_within task panicked");
    match result {
        Err(crate::error::Error::TimeoutError(_)) => {}
        other => panic!("expected a TimeoutError once the deadline elapses, got {other:?}"),
    }
}

#[tokio::test]
async fn reconnect_preserves_invalid_connection_configuration() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    // The synthetic context has no resolved connection policy.
    let err = client
        .reconnect(Duration::from_secs(1), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, crate::error::Error::ImplementationError(_)),
        "Expected the original configuration error, got: {err}"
    );
}

#[tokio::test]
async fn reconnect_increments_recovery_count_tracking() {
    // Verify initial state
    let client = create_test_client();
    assert_eq!(client.recovery_context.recovery_count, 0);
}

// ── Pre-execution dead connection check tests ──

#[tokio::test]
async fn check_and_reconnect_skips_when_not_negotiated() {
    let mut client = create_test_client();
    // session_recovery_negotiated is false by default
    assert!(!client.recovery_context.session_recovery_negotiated);

    // Should return Ok(Duration::ZERO) even though transport is "dead"
    let elapsed = client.check_and_reconnect(Some(5), None).await.unwrap();
    assert_eq!(elapsed, Duration::ZERO);
    assert_eq!(client.requests_admitted(), 1);
}

#[tokio::test]
async fn check_and_reconnect_rejects_after_close_connection() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;

    client.close_connection().await.unwrap();
    assert!(!client.recovery_context.session_recovery_negotiated);

    // A dead transport must neither be resurrected nor reused once the
    // caller closed it.
    assert!(matches!(
        client.check_and_reconnect(Some(5), None).await,
        Err(crate::error::Error::ConnectionClosed(_))
    ));
}

#[tokio::test]
async fn check_and_reconnect_skips_when_retry_count_zero() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    if let Some(ref mut ctx) = client.recovery_context.client_context {
        ctx.connect_retry_count = 0;
    }

    // Should skip even with dead transport because retry count is 0
    let elapsed = client.check_and_reconnect(Some(5), None).await.unwrap();
    assert_eq!(elapsed, Duration::ZERO);
    assert_eq!(client.requests_admitted(), 1);
}

#[tokio::test]
async fn check_and_reconnect_returns_error_when_dead_and_not_recoverable() {
    for block in [
        |c: &mut TdsClient| c.execution_context.set_transaction_descriptor(42),
        |c: &mut TdsClient| c.execution_context.set_has_open_batch(true),
        |c: &mut TdsClient| {
            c.recovery_context
                .session_state_table
                .update_state(5, 1, false, vec![1])
        },
        |c: &mut TdsClient| {
            c.recovery_context
                .session_state_table
                .master_recovery_disabled = true
        },
    ] {
        let mut client = create_test_client();
        client.recovery_context.session_recovery_negotiated = true;
        client.transport.close_transport().await.unwrap();
        block(&mut client);

        for _ in 0..2 {
            let err = client.check_and_reconnect(Some(5), None).await.unwrap_err();
            assert!(
                matches!(err, crate::error::Error::ConnectionClosed(_)),
                "{err:?}"
            );
        }
        assert_eq!(client.requests_admitted(), 0);
    }
}

#[tokio::test]
async fn check_and_reconnect_attempts_reconnect_when_dead_and_recoverable() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    client.transport.close_transport().await.unwrap();
    // The closed TestTransport returns is_connection_dead() = true,
    // recovery is possible (no txn, no open batch, negotiated=true).
    // Recovery is attempted, then rejects the unresolved synthetic context.
    let result = client.check_and_reconnect(Some(1), None).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        matches!(err, crate::error::Error::ImplementationError(_)),
        "Expected a reconnect attempt's configuration error, got: {err}"
    );
    assert_eq!(client.requests_admitted(), 0);
}

#[tokio::test]
async fn check_and_reconnect_recovers_a_retired_session_on_a_live_socket() {
    // A fatal ERROR token or a failed drain retires the session while the
    // socket still polls healthy. Trusting that poll would send the next
    // command over a connection the client already reports as dead.
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    client.transport.mark_known_dead();
    assert!(
        !client.transport.is_connection_dead(),
        "socket is still open"
    );

    let err = client.check_and_reconnect(Some(1), None).await.unwrap_err();
    assert!(
        matches!(err, crate::error::Error::ImplementationError(_)),
        "Expected a reconnect attempt, got: {err}"
    );
}

#[tokio::test]
async fn check_and_reconnect_skips_when_no_client_context() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    client.recovery_context.client_context = None;

    // connect_retry_count defaults to 0 when no client context → skip
    let elapsed = client.check_and_reconnect(Some(5), None).await.unwrap();
    assert_eq!(elapsed, Duration::ZERO);
}

#[test]
fn a_response_is_recent_only_within_the_interval() {
    use super::liveness::response_is_recent;
    let at = Instant::now();
    let interval = TEST_LIVENESS_INTERVAL;
    assert!(!response_is_recent(None, at, interval));
    assert!(response_is_recent(Some(at), at, interval));
    assert!(response_is_recent(Some(at), at + interval, interval));
    assert!(!response_is_recent(
        Some(at),
        at + interval + Duration::from_nanos(1),
        interval
    ));
    assert!(response_is_recent(Some(at + interval), at, interval));
}

#[tokio::test]
async fn zero_liveness_interval_polls_every_request() {
    let mut client = create_test_client();
    assert_eq!(
        client.transport.last_response_at(),
        None,
        "no clock is read"
    );
    client.recovery_context.session_recovery_negotiated = true;
    client.transport.close_transport().await.unwrap();
    client
        .transport
        .restart_response_clock(Instant::now() + Duration::from_secs(3600));

    assert_reconnect_attempted(client.check_and_reconnect(Some(1), None).await);
}

#[tokio::test]
async fn liveness_poll_is_skipped_within_the_interval() {
    let mut client = create_throttled_test_client();
    client.transport.close_transport().await.unwrap();
    // Hold the window open regardless of scheduling delays.
    client
        .transport
        .restart_response_clock(Instant::now() + Duration::from_secs(3600));

    let elapsed = client.check_and_reconnect(Some(1), None).await.unwrap();
    assert_eq!(elapsed, Duration::ZERO);
    assert_eq!(client.requests_admitted(), 1);

    client.expire_liveness_check_for_test();
    assert_reconnect_attempted(client.check_and_reconnect(Some(1), None).await);
    assert_eq!(client.requests_admitted(), 1);
}

/// A poll that finds the socket dead does not reopen the window, so a request
/// refused recovery is followed by one that polls and is refused again, never
/// by one sent on the dead socket.
#[tokio::test]
async fn a_dead_poll_does_not_reopen_the_window() {
    let mut client = create_throttled_test_client();
    client.transport.close_transport().await.unwrap();
    client.execution_context.set_transaction_descriptor(42);
    client.expire_liveness_check_for_test();
    for attempt in 0..2 {
        assert!(
            matches!(
                client.check_and_reconnect(Some(1), None).await,
                Err(crate::error::Error::ConnectionClosed(_))
            ),
            "attempt {attempt}"
        );
    }
    assert_eq!(client.requests_admitted(), 0);
}

/// The forced probe polls the socket inside the window the pre-send check
/// honors, and its dead verdict makes the next request recover in that window.
#[tokio::test]
async fn forced_probe_ignores_the_liveness_window() {
    let mut client = create_throttled_test_client();
    client
        .transport
        .restart_response_clock(Instant::now() + Duration::from_secs(3600));
    assert!(!client.probe_connection_dead());

    client.transport.close_transport().await.unwrap();
    assert!(client.probe_connection_dead());
    assert!(
        !client.is_connection_dead(),
        "the cached verdict waits for a failed request, as in msodbcsql"
    );

    assert_reconnect_attempted(client.check_and_reconnect(Some(1), None).await);
    assert_eq!(client.requests_admitted(), 0);
}

#[tokio::test]
async fn forced_probe_reports_a_known_dead_connection() {
    let mut client = create_throttled_test_client();
    client.mark_connection_dead();
    assert!(client.probe_connection_dead());
}

/// A recovered session is probed afresh, not judged by the dead socket it
/// replaced.
#[tokio::test]
async fn forced_probe_verdict_clears_on_recovery() {
    let mut client = create_throttled_test_client();
    client.transport.close_transport().await.unwrap();
    assert!(client.probe_connection_dead());

    client
        .adopt_recovered_session(
            AnyTransport::dynamic(TestTransport::new()),
            crate::handler::handler_factory::create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            Vec::new(),
            &[],
        )
        .unwrap();
    assert!(!client.probe_connection_dead());
    client.check_and_reconnect(Some(1), None).await.unwrap();
    assert_eq!(client.requests_admitted(), 1);
}

#[tokio::test]
async fn response_clock_restarts_at_login_and_recovery_but_not_at_a_poll() {
    let before = Instant::now();
    let mut client = create_throttled_test_client();
    assert!(
        client
            .transport
            .last_response_at()
            .is_some_and(|at| at >= before),
        "login"
    );

    client.expire_liveness_check_for_test();
    let expired = client.transport.last_response_at();
    client.check_and_reconnect(Some(1), None).await.unwrap();
    assert_eq!(client.transport.last_response_at(), expired, "poll");

    let before = Instant::now();
    client
        .adopt_recovered_session(
            AnyTransport::dynamic(TestTransport::new()),
            crate::handler::handler_factory::create_test_negotiated_settings_internal(),
            ExecutionContext::new(),
            Vec::new(),
            &[],
        )
        .unwrap();
    assert!(
        client
            .transport
            .last_response_at()
            .is_some_and(|at| at >= before),
        "recovery"
    );
}
// ── deduct_timeout tests ──

#[test]
fn request_timeout_clock_is_skipped_without_budget() {
    let client = create_test_client();
    assert!(client.request_timeout_start().is_none());
}

#[test]
fn request_timeout_clock_is_kept_for_exhausted_budget() {
    let mut client = create_test_client();
    client.remaining_request_timeout = Some(Duration::ZERO);

    let start = client
        .request_timeout_start()
        .expect("an explicit zero budget must still be measured");
    client.update_remaining_timeout(start);

    assert_eq!(client.remaining_request_timeout, Some(Duration::ZERO));
}

#[tokio::test]
async fn response_tokens_preserve_unlimited_and_finite_timeout_budgets() {
    use crate::token::tokens::ReturnStatusToken;

    for budget in [None, Some(Duration::ZERO), Some(Duration::from_secs(1))] {
        let transport = TestTransport::with_tokens(vec![
            Tokens::ReturnStatus(ReturnStatusToken { value: 1 }),
            Tokens::ReturnStatus(ReturnStatusToken { value: 2 }),
        ]);
        let timeouts = transport.receive_timeouts.clone();
        let mut client = create_test_client_with_transport(transport);
        client.remaining_request_timeout = budget;
        let context = ParserContext::None(());

        assert!(matches!(
            client.next_response_token(&context).await.unwrap(),
            Tokens::ReturnStatus(ReturnStatusToken { value: 1 })
        ));
        let remaining = client.remaining_request_timeout;
        match budget {
            None => assert_eq!(remaining, None),
            Some(budget) => assert!(remaining.unwrap() <= budget),
        }
        assert!(matches!(
            client.next_response_token(&context).await.unwrap(),
            Tokens::ReturnStatus(ReturnStatusToken { value: 2 })
        ));
        assert_eq!(*timeouts.lock().unwrap(), vec![budget, remaining]);
    }
}

#[tokio::test]
async fn replaying_a_parked_token_does_not_charge_the_timeout_again() {
    use crate::token::tokens::ReturnStatusToken;

    let transport = TestTransport::new();
    let timeouts = transport.receive_timeouts.clone();
    let mut client = create_test_client_with_transport(transport);
    client.parked_token = Some(Box::new(Tokens::ReturnStatus(ReturnStatusToken {
        value: 42,
    })));
    client.remaining_request_timeout = Some(Duration::from_secs(1));

    assert!(matches!(
        client
            .next_response_token(&ParserContext::None(()))
            .await
            .unwrap(),
        Tokens::ReturnStatus(ReturnStatusToken { value: 42 })
    ));
    assert_eq!(
        client.remaining_request_timeout,
        Some(Duration::from_secs(1))
    );
    assert!(timeouts.lock().unwrap().is_empty());
}

#[test]
fn deduct_timeout_subtracts_elapsed() {
    let result = TdsClient::deduct_timeout(Some(30), Duration::from_secs(12));
    assert_eq!(
        result,
        CommandTimeoutBudget::Remaining(NonZeroU32::new(18).unwrap())
    );
    let resolved = result.into_timeout().unwrap();
    assert_eq!(resolved.seconds(), Some(18));
    assert_eq!(resolved.duration(), Some(Duration::from_secs(18)));
}

#[test]
fn fully_consumed_positive_budget_errors_before_timeout_conversion() {
    let result = TdsClient::deduct_timeout(Some(5), Duration::from_secs(10));
    assert_eq!(result, CommandTimeoutBudget::Exhausted);
    assert!(matches!(
        result.into_timeout(),
        Err(crate::error::Error::TimeoutError(_))
    ));
}

#[test]
fn exact_budget_boundary_is_exhausted_not_infinite() {
    // elapsed == timeout: remaining is exactly 0, which must be Exhausted,
    // never the `Some(0) == infinite` widening the old helper applied.
    let result = TdsClient::deduct_timeout(Some(10), Duration::from_secs(10));
    assert_eq!(result, CommandTimeoutBudget::Exhausted);
    assert!(matches!(
        result.into_timeout(),
        Err(crate::error::Error::TimeoutError(_))
    ));
}

#[test]
fn deduct_timeout_passes_through_none() {
    let result = TdsClient::deduct_timeout(None, Duration::from_secs(10));
    assert_eq!(result, CommandTimeoutBudget::None);
}

#[test]
fn deduct_timeout_zero_elapsed() {
    let result = TdsClient::deduct_timeout(Some(30), Duration::ZERO);
    assert_eq!(
        result,
        CommandTimeoutBudget::Remaining(NonZeroU32::new(30).unwrap())
    );
}

#[test]
fn deduct_timeout_preserves_partial_seconds() {
    for (timeout, elapsed, remaining) in [
        (1, Duration::from_nanos(1), 1),
        (1, Duration::from_millis(999), 1),
        (30, Duration::from_millis(1900), 29),
    ] {
        let result = TdsClient::deduct_timeout(Some(timeout), elapsed);
        assert_eq!(
            result,
            CommandTimeoutBudget::Remaining(NonZeroU32::new(remaining).unwrap())
        );
    }
}

#[test]
fn deduct_timeout_charges_cumulative_elapsed_time() {
    for (elapsed, remaining) in [(600, Some(1)), (1200, None)] {
        let result = TdsClient::deduct_timeout(Some(1), Duration::from_millis(elapsed));
        match remaining {
            Some(remaining) => {
                assert_eq!(result.into_timeout().unwrap().seconds(), Some(remaining));
            }
            None => assert!(matches!(
                result.into_timeout(),
                Err(crate::error::Error::TimeoutError(_))
            )),
        }
    }
}

/// A reconnect that consumes the whole command budget must fail the call
/// before any bytes reach the wire — not fall through with an unbounded
/// timeout. This exercises the real `execute` entry point, which the
/// helper-only `deduct_timeout` tests do not.
#[tokio::test]
async fn execute_exhausted_reconnect_budget_writes_no_request() {
    let transport = TestTransport::new();
    let sent = Arc::clone(&transport.sent);
    let mut client = create_test_client_with_transport(transport);
    client.reconnect_elapsed_for_test = Some(Duration::from_secs(1));

    let error = client
        .execute(
            "SELECT 1".to_string(),
            ExecuteOptions::new().timeout_secs(1),
        )
        .await
        .expect_err("execute should fail before serialization");

    assert!(matches!(
        &error,
        crate::error::Error::TimeoutError(crate::error::TimeoutErrorType::String(message))
            if message == "command timeout exhausted"
    ));
    assert!(sent.lock().unwrap().is_empty());
}

/// Same guarantee for the cursor RPC family: one representative call-site
/// covers the shared `into_timeout()?` gate across all cursor operations.
#[tokio::test]
async fn cursor_open_exhausted_reconnect_budget_writes_no_request() {
    use crate::connection::cursor_ops::CursorClient;

    let transport = TestTransport::new();
    let sent = Arc::clone(&transport.sent);
    let mut client = create_test_client_with_transport(transport);
    client.reconnect_elapsed_for_test = Some(Duration::from_secs(1));

    let error = client
        .cursor_open(
            "SELECT 1",
            crate::cursor::CursorScrollOption::FORWARD_ONLY,
            crate::cursor::CursorConcurrency::READONLY,
            0,
            Some(1),
            None,
        )
        .await
        .expect_err("cursor_open should fail before serialization");

    assert!(matches!(
        &error,
        crate::error::Error::TimeoutError(crate::error::TimeoutErrorType::String(message))
            if message == "command timeout exhausted"
    ));
    assert!(sent.lock().unwrap().is_empty());
}

// Public Recovery API ──────────────────────────────────────

#[test]
fn is_session_recovery_enabled_returns_false_by_default() {
    let client = create_test_client();
    assert!(!client.is_session_recovery_enabled());
}

#[test]
fn is_session_recovery_enabled_returns_true_when_negotiated() {
    let mut client = create_test_client();
    client.recovery_context.session_recovery_negotiated = true;
    assert!(client.is_session_recovery_enabled());
}

#[test]
fn connection_recovery_count_starts_at_zero() {
    let client = create_test_client();
    assert_eq!(client.connection_recovery_count(), 0);
}

#[test]
fn connection_recovery_count_reflects_recovery_count() {
    let mut client = create_test_client();
    client.recovery_context.recovery_count = 3;
    assert_eq!(client.connection_recovery_count(), 3);
}

// ── execute_prepared / unprepare: StatementId-keyed handle map ──

pub(super) fn sid(raw: u64) -> StatementId {
    StatementId::from_raw_for_test(raw)
}

#[tokio::test]
async fn execute_prepared_open_batch_guard_precedes_recovery_and_map_lookup() {
    let mut client = create_test_client();
    client.execution_context.set_has_open_batch(true);
    let mut statement = PreparedStatement::materialized_for_test("SELECT 1", sid(1));
    client.prepared_handles.insert(sid(1), 55);
    let mut orphaned = Some(sid(9));

    let result = client
        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
        .await;

    // Re-entering with an open batch is a local usage error reported before
    // any recovery I/O or handle-map lookup, so nothing is consumed.
    assert!(matches!(result, Err(UsageError(_))));
    assert_eq!(orphaned, Some(sid(9)));
    assert_eq!(statement.id(), Some(sid(1)));
    assert_eq!(client.prepared_handles.get(&sid(1)), Some(&55));
    assert_eq!(client.connection_recovery_count(), 0);
}

// A piggyback needs a prepare to ride on, so an orphan handed in alongside a
// still-live statement stays with the caller rather than being dropped.
#[tokio::test]
async fn execute_prepared_leaves_orphan_untouched_on_the_execute_path() {
    let mut client = create_test_client();
    let mut statement = PreparedStatement::materialized_for_test("SELECT 1", sid(1));
    client.prepared_handles.insert(sid(1), 55);
    client.prepared_handles.insert(sid(9), 77);
    let mut orphaned = Some(sid(9));

    let result = client
        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
        .await;

    assert!(result.is_err(), "no server behind the test transport");
    assert_eq!(orphaned, Some(sid(9)));
    assert_eq!(
        client.prepared_handles.get(&sid(9)),
        Some(&77),
        "the orphan is still releasable via unprepare"
    );
}

// ── execute_prepared: reuse-vs-reprepare branch ──
//
// The RPC name serializes as PROC_ID_SWITCH (0xFFFF) followed by the proc id
// as i16 LE, so sp_prepexec (13) is `FF FF 0D 00` and sp_execute (12) is
// `FF FF 0C 00`. Asserting on those bytes pins which branch actually reached
// the wire, which the returned `StatementResult` alone cannot show.

#[tokio::test]
async fn execute_prepared_materializes_an_unmaterialized_statement() {
    let (mut client, sent) = create_capturing_client(vec![
        Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
        done_no_more(),
    ]);
    let mut statement = PreparedStatement::new("SELECT 1");
    let mut orphaned = None;

    client
        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
        .await
        .expect("sp_prepexec should succeed against the queued tokens");

    let statement_id = statement
        .id()
        .expect("the first execute must materialize the statement");
    assert_eq!(client.prepared_handles.get(&statement_id).copied(), Some(9));
    assert!(
        sent.lock()
            .unwrap()
            .windows(4)
            .any(|w| w == [0xFF, 0xFF, 0x0D, 0x00]),
        "a statement with no identity must go out as sp_prepexec"
    );
}

#[tokio::test]
async fn execute_prepared_reprepares_when_the_id_has_no_live_handle() {
    // The state a reconnect leaves behind: the caller's statement keeps its
    // id but the map that resolved it is gone. That id must not address the
    // new session's plan.
    let (mut client, sent) = create_capturing_client(vec![
        Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
        done_no_more(),
    ]);
    let stale = sid(99);
    let mut statement = PreparedStatement::materialized_for_test("SELECT 1", stale);
    let mut orphaned = None;

    client
        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
        .await
        .expect("sp_prepexec should succeed against the queued tokens");

    let statement_id = statement.id().expect("re-prepare must re-materialize");
    assert_ne!(
        statement_id, stale,
        "a re-prepare must issue a fresh identity, not revive the dead one"
    );
    assert_eq!(client.prepared_handles.get(&statement_id).copied(), Some(9));
    assert!(!client.prepared_handles.contains_key(&stale));
    assert!(
        sent.lock()
            .unwrap()
            .windows(4)
            .any(|w| w == [0xFF, 0xFF, 0x0D, 0x00]),
        "an id with no live handle must re-prepare via sp_prepexec"
    );
}

#[tokio::test]
async fn execute_prepared_reuses_a_live_handle_via_sp_execute() {
    let (mut client, sent) = create_capturing_client(vec![done_no_more()]);
    let statement_id = sid(1);
    let mut statement = PreparedStatement::materialized_for_test("SELECT 1", statement_id);
    client.prepared_handles.insert(statement_id, 55);
    let mut orphaned = None;

    client
        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
        .await
        .expect("sp_execute should succeed against the queued DONE token");

    assert_eq!(
        statement.id(),
        Some(statement_id),
        "reuse must keep the statement's identity"
    );
    let bytes = sent.lock().unwrap().clone();
    assert!(
        bytes.windows(4).any(|w| w == [0xFF, 0xFF, 0x0C, 0x00]),
        "a live handle must be reused via sp_execute, not re-prepared"
    );
    // The @handle positional: name length 0x00, status 0x00 (NONE — a
    // re-prepare would send 0x01/BY_REF_VALUE here), INTN 0x26, max size
    // 0x04, value length 0x04, then the handle (55) little-endian.
    let expected = [0x00, 0x00, 0x26, 0x04, 0x04, 0x37, 0x00, 0x00, 0x00];
    assert!(
        bytes.windows(expected.len()).any(|w| w == expected),
        "sp_execute must address the cached handle on the wire"
    );
}

// ── Autocommit OutstandingRequestCount wire format ──
//
// MS-TDS 2.2.5.3.2 requires OutstandingRequestCount to be 1 on every
// request while the connection has no active transaction descriptor
// (autocommit mode). It used to come from a single process-wide `static`
// counter (see the fix for the "outstanding request count" bug), so it
// grew across *every* non-transactional request issued anywhere in the
// test binary — even ones from unrelated connections — instead of
// staying pinned at 1 per request.

/// Extracts, in wire order, the OutstandingRequestCount carried by every
/// autocommit TransactionDescriptor (ALL_HEADERS) header found in `sent`.
fn autocommit_outstanding_request_counts(sent: &[u8]) -> Vec<u32> {
    // TransactionDescriptorHeader::write_async serializes, in order:
    // HeaderLength=18 (u32 LE), HeaderType=0x0002 (u16 LE),
    // TransactionDescriptor=0 (u64 LE — autocommit), then
    // OutstandingRequestCount (u32 LE), which this scan reads off the end.
    const PREFIX: [u8; 14] = [18, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    sent.windows(PREFIX.len())
        .enumerate()
        .filter(|(_, window)| *window == PREFIX)
        .map(|(i, _)| {
            let start = i + PREFIX.len();
            u32::from_le_bytes(sent[start..start + 4].try_into().unwrap())
        })
        .collect()
}

/// Repro for the bug fixed by replacing the static counter: two
/// interleaved, independent connections must each see a constant `1`,
/// never a value influenced by requests sent on the other connection.
#[tokio::test]
async fn autocommit_requests_always_report_outstanding_count_of_one() {
    let (mut client_a, sent_a) = create_capturing_client(vec![done_no_more(), done_no_more()]);
    let (mut client_b, sent_b) = create_capturing_client(vec![done_no_more()]);

    client_a.execute("SELECT 1".to_string(), ()).await.unwrap();
    client_b.execute("SELECT 2".to_string(), ()).await.unwrap();
    client_a.execute("SELECT 3".to_string(), ()).await.unwrap();

    let counts_a = autocommit_outstanding_request_counts(&sent_a.lock().unwrap());
    let counts_b = autocommit_outstanding_request_counts(&sent_b.lock().unwrap());

    assert_eq!(
        counts_a,
        vec![1, 1],
        "connection A's autocommit requests must each report count 1"
    );
    assert_eq!(
        counts_b,
        vec![1],
        "connection B's autocommit request must report count 1, \
         not a value bumped by connection A's requests"
    );
}

// The server can report an error and still return a `@handle` for the plan
// it allocated. The drain records that handle, so the statement must carry
// the id naming it or the entry — and the server-side plan — is unreachable.
#[tokio::test]
async fn execute_prepared_keeps_the_handle_reachable_when_the_batch_errors() {
    use crate::token::tokens::ErrorToken;

    let mut client = create_test_client_with_tokens(vec![
        Tokens::Error(ErrorToken {
            number: 50000,
            state: 1,
            severity: 16,
            message: "prepexec failed".to_string(),
            server_name: String::new(),
            proc_name: String::new(),
            line_number: 1,
        }),
        Tokens::ReturnValue(ae_return_value_token("@handle", ColumnValues::Int(9), None)),
        done_no_more(),
    ]);
    let mut statement = PreparedStatement::new("SELECT 1");
    let mut orphaned = None;

    let result = client
        .execute_prepared(&mut statement, Vec::new(), &mut orphaned, ())
        .await;

    assert!(result.is_err(), "the batch reported an error");
    let statement_id = statement
        .id()
        .expect("the statement must carry the id even though the execute failed");
    assert_eq!(
        client.prepared_handles.get(&statement_id).copied(),
        Some(9),
        "the captured handle must stay addressable so unprepare can release it"
    );

    client.close_query().await.ok();
    client.unprepare(statement_id, ()).await.ok();
    assert!(
        !client.prepared_handles.contains_key(&statement_id),
        "the caller can release the plan the failed prepare left behind"
    );
}

#[test]
fn take_result_set_description_preserves_matching_classification_and_clears_client() {
    use crate::token::data_classification::{
        DataClassificationMetadata, DataClassificationVersion, SensitivityRank,
    };

    let mut client = create_test_client();
    assert!(client.take_result_set_description().is_none());

    let metadata = int_column_metadata(2);
    let other_metadata = int_column_metadata(2);
    let classification = DataClassificationMetadata {
        version: DataClassificationVersion::Version2,
        sensitivity_labels: Vec::new(),
        information_types: Vec::new(),
        rank: Some(SensitivityRank::Medium),
        columns: Vec::new(),
    };

    // Matching metadata allocation surfaces classification and supports clearing.
    client.current_metadata = Some(Arc::clone(&metadata));
    client.current_data_classification = Some(Box::new(ResultSetClassification {
        metadata: Arc::clone(&metadata),
        classification: classification.clone(),
    }));
    let mut description = client
        .take_result_set_description()
        .expect("description taken from client with current metadata");
    assert!(client.current_metadata.is_none());
    assert!(client.current_data_classification.is_none());
    assert_eq!(description.columns().len(), 2);
    assert_eq!(
        description.data_classification().and_then(|c| c.rank),
        Some(SensitivityRank::Medium)
    );
    description.clear_classification();
    assert!(description.data_classification().is_none());

    // Mismatched metadata allocation hides stale classification.
    client.current_metadata = Some(Arc::clone(&metadata));
    client.current_data_classification = Some(Box::new(ResultSetClassification {
        metadata: other_metadata,
        classification,
    }));
    let mismatched = client
        .take_result_set_description()
        .expect("description taken even when classification allocation differs");
    assert_eq!(mismatched.columns().len(), 2);
    assert!(mismatched.data_classification().is_none());
}

// Unboxed, the reconnect's connect future made this about 16 KiB on x64, on the
// recovery path's application-thread stack.
#[test]
fn reconnect_future_holds_a_boxed_connect() {
    use crate::connection::session_recovery::SessionStateTable;

    const MAX: usize = 4096;
    let context = ClientContext::default();
    let snapshot = SessionStateTable::new().snapshot(None, None, None);
    let size = std::mem::size_of_val(&reconnect_with_policy(
        &context,
        &snapshot,
        Duration::ZERO,
        None,
    ));
    assert!(
        size <= MAX,
        "reconnect_with_policy future is {size} B, expected <= {MAX} B"
    );
}

#[tokio::test]
async fn reconnect_with_policy_honors_cancellation_retry_count_and_interval_budget() {
    use crate::connection::session_recovery::SessionStateTable;
    use tokio::sync::Notify;

    let snapshot = SessionStateTable::new().snapshot(None, None, None);

    // Zero budget before the first attempt reports TimeoutError immediately.
    let one_retry = ClientContext {
        connect_retry_count: 1,
        ..Default::default()
    };
    let err = reconnect_with_policy(&one_retry, &snapshot, Duration::ZERO, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, crate::error::Error::TimeoutError(_)),
        "expected TimeoutError for zero budget, got: {err:?}"
    );

    // Already-cancelled handle aborts immediately before connecting.
    let cancel = CancelHandle::new();
    cancel.cancel();
    let err = reconnect_with_policy(&one_retry, &snapshot, Duration::from_secs(5), Some(&cancel))
        .await
        .unwrap_err();
    assert!(
        matches!(err, crate::error::Error::OperationCancelledError(_)),
        "expected cancellation error, got: {err:?}"
    );

    // Local TCP listener that accepts and immediately drops 3 connections to
    // trigger transient failures for exhaustion, interval-budget, and sleep-cancel cases.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(Notify::new());
    let accepted_server = Arc::clone(&accepted);
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            drop(stream);
            accepted_server.notify_one();
        }
    });

    // Exhausting connect_retry_count within the budget reports SessionRecoveryFailed.
    let mut exhausted_ctx = ClientContext::with_data_source(&format!("tcp:127.0.0.1,{port}"));
    exhausted_ctx.encryption_options.mode = crate::core::EncryptionSetting::PreferOff;
    exhausted_ctx.connect_retry_count = 1;
    exhausted_ctx.connect_retry_interval = 1;
    exhausted_ctx.connect_timeout = 2;
    exhausted_ctx.prepare_for_connect().unwrap();
    let err = reconnect_with_policy(&exhausted_ctx, &snapshot, Duration::from_secs(5), None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            crate::error::Error::SessionRecoveryFailed { attempts: 1, .. }
        ),
        "expected 1-attempt SessionRecoveryFailed on retry exhaustion, got: {err:?}"
    );
    accepted.notified().await;

    // A transient connect failure with a retry interval longer than the remaining
    // budget stops after attempt 1 without sleeping 60s and reports TimeoutError.
    let mut transient_ctx = ClientContext::with_data_source(&format!("tcp:127.0.0.1,{port}"));
    transient_ctx.encryption_options.mode = crate::core::EncryptionSetting::PreferOff;
    transient_ctx.connect_retry_count = 3;
    transient_ctx.connect_retry_interval = 60;
    transient_ctx.connect_timeout = 2;
    transient_ctx.prepare_for_connect().unwrap();
    let err = tokio::time::timeout(
        Duration::from_secs(5),
        Box::pin(reconnect_with_policy(
            &transient_ctx,
            &snapshot,
            Duration::from_secs(3),
            None,
        )),
    )
    .await
    .expect("must not sleep through a 60s retry interval on a 3s budget")
    .unwrap_err();
    assert!(
        matches!(err, crate::error::Error::TimeoutError(_)),
        "expected TimeoutError when retry interval exceeds remaining budget, got: {err:?}"
    );
    accepted.notified().await;

    // A transient failure followed by a cancellable retry sleep aborts promptly
    // when the CancelHandle fires during the sleep.
    let mut sleep_ctx = ClientContext::with_data_source(&format!("tcp:127.0.0.1,{port}"));
    sleep_ctx.encryption_options.mode = crate::core::EncryptionSetting::PreferOff;
    sleep_ctx.connect_retry_count = 3;
    sleep_ctx.connect_retry_interval = 10;
    sleep_ctx.connect_timeout = 2;
    sleep_ctx.prepare_for_connect().unwrap();
    let sleep_cancel = CancelHandle::new();
    let trigger = sleep_cancel.child_handle();
    let accepted_cancel = Arc::clone(&accepted);
    let canceller = tokio::spawn(async move {
        accepted_cancel.notified().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        sleep_cancel.cancel();
    });
    let err = reconnect_with_policy(
        &sleep_ctx,
        &snapshot,
        Duration::from_secs(30),
        Some(&trigger),
    )
    .await
    .unwrap_err();
    canceller.await.unwrap();
    server.await.unwrap();
    assert!(
        matches!(err, crate::error::Error::OperationCancelledError(_)),
        "expected cancellation during retry sleep, got: {err:?}"
    );
}
