// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! High-signal unit and multi-threaded concurrency tests for
//! [`MarsConnection`] lifecycle, admission, reset coordination, session
//! caching, unified disposal, and `[MC-SMP]` dirty-RX `BrokenIdle` guards.

use std::sync::atomic::AtomicBool;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::io::packet_reader::TdsPacketReader;

fn make_mars() -> (
    Arc<SmpMultiplexer>,
    Arc<MarsConnection>,
    tokio::io::DuplexStream,
) {
    let (client_stream, server_stream) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &create_test_negotiated_settings_internal(),
        RecoveryContext::new(),
    );
    (mux, mars, server_stream)
}

fn build_error_token(severity: u8) -> Vec<u8> {
    let mut tok = Vec::new();
    tok.push(0xAA);
    let mut body = Vec::new();
    body.extend_from_slice(&50000i32.to_le_bytes()); // number
    body.push(1); // state
    body.push(severity); // class / severity
    body.extend_from_slice(&0u16.to_le_bytes()); // msg len = 0
    body.push(0); // server len = 0
    body.push(0); // proc len = 0
    body.extend_from_slice(&1i32.to_le_bytes()); // line
    tok.extend_from_slice(&(body.len() as u16).to_le_bytes());
    tok.extend_from_slice(&body);
    tok
}

async fn read_peer_frame(server: &mut tokio::io::DuplexStream) -> (SmpHeader, Vec<u8>) {
    let mut raw = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut raw).await.unwrap();
    let hdr = SmpHeader::decode(&raw).unwrap();
    let mut payload = vec![0u8; hdr.payload_len()];
    if !payload.is_empty() {
        server.read_exact(&mut payload).await.unwrap();
    }
    (hdr, payload)
}

/// Drains `server` all the way to bounded EOF (`Ok(0)`) after an abort,
/// rejecting read errors/timeouts and truncated headers/payloads, and asserts
/// zero `SMUX_FIN` frames for `sid` ever reached the wire (`thread:5119397930`).
async fn assert_no_fin_until_eof(server: &mut tokio::io::DuplexStream, sid: u16, case: &str) {
    let mut wire = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), server.read_to_end(&mut wire))
        .await
        .unwrap_or_else(|_| panic!("{case}: timed out waiting for server EOF after abort"))
        .unwrap_or_else(|e| panic!("{case}: read error draining server wire: {e:?}"));
    let mut pos = 0;
    while pos < wire.len() {
        assert!(
            pos + SMP_HEADER_SIZE <= wire.len(),
            "{case}: truncated SMP header tail ({} bytes) on wire",
            wire.len() - pos
        );
        let hdr = SmpHeader::decode(wire[pos..pos + SMP_HEADER_SIZE].try_into().unwrap())
            .unwrap_or_else(|e| panic!("{case}: invalid SMP header on wire: {e:?}"));
        let end = pos + SMP_HEADER_SIZE + hdr.payload_len();
        assert!(
            end <= wire.len(),
            "{case}: truncated SMP payload on wire (need {end}, have {})",
            wire.len()
        );
        assert!(
            !(hdr.flags == SmpFlags::Fin && hdr.sid == sid),
            "{case}: retired session {sid} MUST NOT emit SMUX_FIN on wire"
        );
        pos = end;
    }
}

#[tokio::test]
async fn mars_lifecycle_physical_failure_and_w1_4_w1_5_seam() {
    // 1. Clean idle EOF on a recovery-eligible connection enters `BrokenIdle`;
    //    `allow_recovery = true` returns the explicit W1-4/W1-5 seam error, and
    //    `allow_recovery = false` promotes to `BrokenUnrecoverable`.
    {
        let (mars, server) = recoverable_mars();
        assert_eq!(mars.current_generation(), 1);
        assert!(!mars.is_dead());
        assert!(!mars.awaits_recovery());
        assert!(format!("{mars:?}").contains("MarsConnection"));

        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        drop(server);
        driver_ended(&mux).await;

        assert!(mars.awaits_recovery());
        assert!(!mars.is_dead());
        assert_eq!(mars.current_generation(), 1);
        tokio::time::timeout(Duration::from_secs(5), mars.wait_until_idle(None, None))
            .await
            .expect("wait_until_idle must return on BrokenIdle")
            .unwrap();

        let seam = mars.admit_request(None, true, None, None).await;
        assert!(
            matches!(&seam, Err(Error::SessionNotRecoverable(m)) if m.contains("W1-5")),
            "expected explicit W1-4/W1-5 seam error, got {seam:?}"
        );
        assert!(mars.awaits_recovery());

        let no_rec = mars.admit_request(None, false, None, None).await;
        assert!(matches!(no_rec, Err(Error::ConnectionClosed(_))));
        assert!(mars.is_dead());
        assert!(!mars.awaits_recovery());
        assert_eq!(mars.current_generation(), 0);
    }

    // 2. Every disqualifier forces `BrokenUnrecoverable` on physical EOF:
    //    active_request, in_flight_reset, active_txn, internal_txn,
    //    active_env_mutator, recovery_disabled, retired, unread_cached_data,
    //    and truncated_rx.
    for disqualifier in [
        "active_request",
        "in_flight_reset",
        "active_txn",
        "internal_txn",
        "active_env_mutator",
        "recovery_disabled",
        "retired",
        "unread_cached_data",
        "truncated_rx",
    ] {
        let (mars, mut server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let mut _held_op = None;
        let mut _held_internal = None;
        match disqualifier {
            "active_request" => {
                _held_op = Some(mars.admit_request(None, true, None, None).await.unwrap());
            }
            "in_flight_reset" => {
                mars.try_prepare_reset(false).unwrap();
                _held_op = Some(mars.admit_request(None, true, None, None).await.unwrap());
            }
            "active_txn" => {
                let _ = mars.txn_state.lock().unwrap().apply_envchange(
                    EnvChangeTokenSubType::BeginTransaction,
                    0,
                    0x1234,
                    true,
                );
            }
            "internal_txn" => {
                _held_internal = Some(mars.claim_internal_transaction(0).unwrap());
            }
            "active_env_mutator" => {
                mars.shared_env.lock().unwrap().begin_batch_mutation();
            }
            "recovery_disabled" => {
                mars.shared_recovery
                    .lock()
                    .unwrap()
                    .session_state_table
                    .master_recovery_disabled = true;
            }
            "retired" => {
                mux.request_retire();
            }
            "unread_cached_data" => {
                let net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                mars.checkin_session(net);
                let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                assert!(mux.see_arrived().await);
            }
            "truncated_rx" => {
                let net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                mars.checkin_session(net);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, 16, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h[..8]).await.unwrap();
                let dl = std::time::Instant::now() + Duration::from_secs(5);
                while mux.read_cell().unwrap().lock_io().rx().len() < 8 {
                    assert!(std::time::Instant::now() < dl);
                    tokio::task::yield_now().await;
                }
            }
            _ => unreachable!(),
        }
        drop(server);
        driver_ended(&mux).await;

        assert!(
            mars.is_dead() && !mars.awaits_recovery(),
            "{disqualifier}: physical failure must produce BrokenUnrecoverable"
        );
        assert_eq!(mars.cached_session_count(), 0, "{disqualifier}");
    }

    // 3. `abort_transport` / `mark_unrecoverable` / counters.
    {
        let (mux, mars, _server) = make_mars();
        mars.count_unparsed_settlement(SmpSettlement::Tail);
        mars.count_unparsed_settlement(SmpSettlement::Withdrawal);
        mars.count_unparsed_settlement(SmpSettlement::Attention);
        let counts = mars.unparsed_settlements();
        assert_eq!(counts.tails, 1);
        assert_eq!(counts.withdrawals, 1);
        assert_eq!(counts.attentions, 1);
        assert_eq!(mars.window_growths(), 0);

        mars.abort_transport();
        driver_ended(&mux).await;
        assert!(mars.is_dead());
    }

    // 4. Admission never proceeds on a dead multiplexer or a `BrokenUnrecoverable` connection.
    {
        let (mux, mars, _server) = make_mars();
        let _held = mars.admit_request(None, true, None, None).await.unwrap();
        mux.request_retire();
        let racing = tokio::time::timeout(
            Duration::from_secs(5),
            mars.admit_request(None, true, None, None),
        )
        .await
        .expect("admission must wait for the published failure");
        assert!(
            matches!(racing, Err(Error::ConnectionClosed(_))),
            "{racing:?}"
        );
        assert!(mars.is_dead());
        let closed = tokio::time::timeout(
            Duration::from_secs(5),
            mars.admit_request(None, true, None, None),
        )
        .await
        .expect("admission must not park on BrokenUnrecoverable");
        assert!(
            matches!(closed, Err(Error::ConnectionClosed(_))),
            "{closed:?}"
        );
    }

    // 5. Physical failure reported as retired while already `BrokenIdle` promotes to `BrokenUnrecoverable`.
    {
        let (mars, server) = recoverable_mars();
        drop(server);
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        driver_ended(&mux).await;
        assert!(mars.awaits_recovery());
        mars.on_physical_transport_failure(&|| true);
        assert!(mars.is_dead() && !mars.awaits_recovery());
    }
}

#[tokio::test(start_paused = true)]
// `SmpDriver` acquires `read_cell` via non-blocking `try_lock`, so holding it
// across awaits on a `current_thread` test runtime cannot deadlock.
#[allow(clippy::await_holding_lock)]
async fn admit_request_until_gates_cancel_deadline_stale_gen_and_idle_catchup() {
    // 1. Concurrent admission + stale generation rejection.
    {
        let (_mux, mars, _server) = make_mars();
        let op1 = mars.admit_request(Some(1), true, None, None).await.unwrap();
        let op2 = mars.admit_request(Some(1), true, None, None).await.unwrap();
        assert_eq!(mars.active_request_count(), 2);
        assert_eq!(op1.generation, 1);
        assert!(op1.token.interval().admitted_alone());
        assert!(!op2.token.interval().admitted_alone());

        let stale = mars.admit_request(Some(99), true, None, None).await;
        assert!(matches!(stale, Err(Error::UsageError(_))));

        drop(op1);
        drop(op2);
        assert_eq!(mars.active_request_count(), 0);
    }

    // 2. Single-carrier `ResetPhase::Armed -> InFlight` barrier gates siblings
    //    until acknowledged, cancelled, timed out, or retired.
    {
        let (_mux, mars, _server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        assert!(mars.reset_pending());

        let mut carrier = mars.admit_request(None, true, None, None).await.unwrap();
        assert_eq!(
            carrier.reset_guard.as_ref().map(|g| g.mode()),
            Some(ResetConnectionMode::Reset)
        );

        // Cancelled while parked on reset gate.
        let cancel = CancelHandle::new();
        let child_cancel = cancel.child_handle();
        let mars_c = Arc::clone(&mars);
        let cancel_task = tokio::spawn(async move {
            mars_c
                .admit_request(None, true, None, Some(&child_cancel))
                .await
        });
        tokio::task::yield_now().await;
        cancel.cancel();
        assert!(matches!(
            cancel_task.await.unwrap(),
            Err(Error::OperationCancelledError(_))
        ));

        // Sub-millisecond deadline expiry while parked.
        let dl = tokio::time::Instant::now() + Duration::from_micros(500);
        let timed = mars.admit_request_until(None, true, Some(dl), None).await;
        assert!(matches!(timed, Err(Error::TimeoutError(_))));
        assert!(
            tokio::time::Instant::now() >= dl
                && tokio::time::Instant::now() <= dl + Duration::from_millis(1),
            "admission deadline must fire within one timer tick of `dl`"
        );

        // Parked sibling wakes cleanly once carrier acknowledges reset.
        let mars_w = Arc::clone(&mars);
        let waiter =
            tokio::spawn(async move { mars_w.admit_request(None, true, None, None).await });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!waiter.is_finished());
        carrier.reset_guard.as_mut().unwrap().mark_acknowledged();
        let sib = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(sib.reset_guard.is_none());
        assert!(!mars.reset_pending());
        drop(sib);
        drop(carrier);
    }

    // 3. Idle `ReuseProbe::Busy` routes through `Step::CatchUp`: enforces
    //    deadline (`<= dl + 1ms`) and cancellation while parked, then preserves
    //    `BrokenIdle` on closed peer without incrementing `active_requests`.
    {
        let (mars, server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let cell = mux.read_cell().unwrap();
        let held = cell.try_lock_io().unwrap();
        drop(server);

        // Sub-millisecond deadline while parked in `Step::CatchUp`.
        let dl = tokio::time::Instant::now() + Duration::from_micros(500);
        let timed = tokio::time::timeout(
            Duration::from_secs(5),
            mars.admit_request_until(None, true, Some(dl), None),
        )
        .await
        .expect("catch-up deadline must fire");
        assert!(
            matches!(&timed, Err(Error::TimeoutError(TimeoutErrorType::String(m))) if m.contains("reading what arrived")),
            "{timed:?}"
        );
        assert!(
            tokio::time::Instant::now() >= dl
                && tokio::time::Instant::now() <= dl + Duration::from_millis(1),
            "catch-up deadline must fire within one timer tick of `dl`"
        );

        // Cancellation while parked in `Step::CatchUp`.
        let cancel = CancelHandle::new();
        let child_cancel = cancel.child_handle();
        let mars_c = Arc::clone(&mars);
        let cancel_task = tokio::spawn(async move {
            mars_c
                .admit_request_until(None, true, None, Some(&child_cancel))
                .await
        });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!cancel_task.is_finished());
        cancel.cancel();
        let cancelled = tokio::time::timeout(Duration::from_secs(5), cancel_task)
            .await
            .expect("catch-up cancel must wake")
            .unwrap();
        assert!(
            matches!(&cancelled, Err(Error::OperationCancelledError(m)) if m.contains("reading what arrived")),
            "{cancelled:?}"
        );

        let admit = mars.admit_request_until(None, true, None, None);
        tokio::pin!(admit);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(admit.as_mut(), &mut cx).is_pending());
        assert_eq!(mars.active_request_count(), 0);

        drop(held);
        let res = admit.await;
        assert!(matches!(&res, Err(Error::SessionNotRecoverable(m)) if m.contains("W1-5")));
        assert!(mars.awaits_recovery());
    }

    // 4. Unpublished multiplexer retirement (`mux.is_dead()` while `Live`):
    //    `admit_request_until` enters `Step::WaitFailure` and enforces deadline
    //    (`<= dl + 1ms`) and cancellation, rejects `checkout_session` /
    //    `try_prepare_reset`, wakes with `ConnectionClosed` once published, and
    //    subsequent admission on `BrokenUnrecoverable` returns `ConnectionClosed`.
    {
        let (mux, mars, _server) = make_mars();
        let cell = mux.read_cell().unwrap();
        let held_io = cell.try_lock_io().unwrap();
        mux.request_retire();
        assert!(mux.is_dead() && !mars.is_dead());

        // `try_prepare_reset` and `checkout_session` reject a dead multiplexer while `Live`.
        assert!(matches!(
            mars.try_prepare_reset(false),
            Err(Error::ConnectionClosed(_))
        ));
        assert!(matches!(
            mars.checkout_session(),
            Err(Error::ConnectionClosed(_))
        ));

        // Sub-millisecond deadline while parked in `Step::WaitFailure`.
        let dl = tokio::time::Instant::now() + Duration::from_micros(500);
        let timed = tokio::time::timeout(
            Duration::from_secs(5),
            mars.admit_request_until(None, true, Some(dl), None),
        )
        .await
        .expect("unpublished-failure deadline must fire");
        assert!(
            matches!(&timed, Err(Error::TimeoutError(TimeoutErrorType::String(m))) if m.contains("awaiting the MARS connection failure")),
            "{timed:?}"
        );
        assert!(
            tokio::time::Instant::now() >= dl
                && tokio::time::Instant::now() <= dl + Duration::from_millis(1),
            "unpublished-failure deadline must fire within one timer tick of `dl`"
        );

        // Cancellation while parked in `Step::WaitFailure`.
        let cancel = CancelHandle::new();
        let child_cancel = cancel.child_handle();
        let mars_c = Arc::clone(&mars);
        let cancel_task = tokio::spawn(async move {
            mars_c
                .admit_request_until(None, true, None, Some(&child_cancel))
                .await
        });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!cancel_task.is_finished());
        cancel.cancel();
        let cancelled = tokio::time::timeout(Duration::from_secs(5), cancel_task)
            .await
            .expect("unpublished-failure cancel must wake")
            .unwrap();
        assert!(
            matches!(&cancelled, Err(Error::OperationCancelledError(m)) if m.contains("awaiting the MARS connection failure")),
            "{cancelled:?}"
        );

        // Parked waiter wakes with `ConnectionClosed` once driver publishes failure.
        let mars_w = Arc::clone(&mars);
        let waiter =
            tokio::spawn(async move { mars_w.admit_request(None, true, None, None).await });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!waiter.is_finished());
        drop(held_io);
        mux.request_retire();
        let published = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("published failure must wake waiter")
            .unwrap();
        assert!(matches!(published, Err(Error::ConnectionClosed(_))));
        assert!(mars.is_dead());

        // Subsequent admission on `BrokenUnrecoverable` returns `ConnectionClosed` immediately.
        let closed = tokio::time::timeout(
            Duration::from_secs(5),
            mars.admit_request(None, true, None, None),
        )
        .await
        .expect("admission must not park on BrokenUnrecoverable");
        assert!(matches!(closed, Err(Error::ConnectionClosed(_))));
    }
}

#[tokio::test]
async fn wait_until_idle_reset_prepare_revoke_and_internal_transaction() {
    let (_mux, mars, _server) = make_mars();

    // Prepare & revoke advance generation while preserving armed reset.
    assert_eq!(mars.try_prepare_reset(true).unwrap(), 2);
    assert_eq!(mars.current_generation(), 2);
    assert!(mars.reset_pending());
    assert_eq!(mars.try_revoke_if_idle().unwrap(), 3);
    assert_eq!(mars.current_generation(), 3);
    assert!(
        mars.reset_pending(),
        "try_revoke_if_idle must preserve an already-armed reset"
    );

    let mut op = mars.admit_request(Some(3), true, None, None).await.unwrap();
    assert_eq!(
        op.reset_guard.as_ref().map(|g| g.mode()),
        Some(ResetConnectionMode::ResetSkipTran)
    );
    op.reset_guard.as_mut().unwrap().mark_acknowledged();
    assert!(matches!(
        mars.try_prepare_reset(false),
        Err(Error::UsageError(_))
    ));
    assert!(matches!(
        mars.try_revoke_if_idle(),
        Err(Error::UsageError(_))
    ));

    // `wait_until_idle` waits until `op` drops.
    let mars_w = Arc::clone(&mars);
    let idle_fut = tokio::spawn(async move { mars_w.wait_until_idle(None, None).await });
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert!(!idle_fut.is_finished());

    // Internal transaction exclusivity (`thread:5119588673`): `own_requests`
    // MUST equal `active_requests` (rejecting BOTH understated AND overstated counts).
    assert!(matches!(
        mars.claim_internal_transaction(0),
        Err(Error::UsageError(_))
    ));
    assert!(matches!(
        mars.claim_internal_transaction(2),
        Err(Error::UsageError(_))
    ));
    let owner = mars.claim_internal_transaction(1).unwrap();
    assert!(
        mars.check_internal_transaction(&Arc::downgrade(&owner))
            .is_ok()
    );
    let other = Arc::new(());
    assert!(matches!(
        mars.check_internal_transaction(&Arc::downgrade(&other)),
        Err(Error::UsageError(_))
    ));
    assert!(matches!(
        mars.claim_internal_transaction(1),
        Err(Error::UsageError(_))
    ));
    drop(owner);
    assert!(mars.check_internal_transaction(&Weak::new()).is_ok());

    drop(op);
    tokio::time::timeout(Duration::from_secs(5), idle_fut)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Idle connection (`active_requests == 0`) MUST reject `claim_internal_transaction(1)`.
    assert!(matches!(
        mars.claim_internal_transaction(1),
        Err(Error::UsageError(_))
    ));
    let _ = mars.txn_state.lock().unwrap().apply_envchange(
        EnvChangeTokenSubType::BeginTransaction,
        0,
        0xCAFE_BEEF,
        true,
    );
    let gen_before_lease = mars.current_generation();
    let idle_owner = mars.claim_internal_transaction(0).unwrap();
    // While the internal transaction lease is held (even with `active_requests == 0`),
    // both `try_revoke_if_idle` and `try_prepare_reset` MUST reject without advancing
    // generation, arming reset, or clearing transaction state.
    assert!(matches!(
        mars.try_revoke_if_idle(),
        Err(Error::UsageError(_))
    ));
    assert!(matches!(
        mars.try_prepare_reset(false),
        Err(Error::UsageError(_))
    ));
    assert!(matches!(
        mars.try_prepare_reset(true),
        Err(Error::UsageError(_))
    ));
    assert_eq!(mars.current_generation(), gen_before_lease);
    assert!(!mars.reset_pending());
    assert_eq!(mars.current_transaction_descriptor(), 0xCAFE_BEEF);

    drop(idle_owner);
    // Once the lease is released, both pool transitions succeed cleanly.
    let gen_after_revoke = mars.try_revoke_if_idle().unwrap();
    assert_eq!(gen_after_revoke, gen_before_lease + 1);
    let gen_after_reset = mars.try_prepare_reset(false).unwrap();
    assert_eq!(gen_after_reset, gen_after_revoke + 1);
    assert!(mars.reset_pending());
    assert_eq!(mars.current_transaction_descriptor(), 0);
    tokio::time::timeout(Duration::from_secs(5), mars.wait_until_idle(None, None))
        .await
        .expect("wait_until_idle must return on Live with Armed reset and 0 active requests")
        .unwrap();

    // `wait_until_idle` and lifecycle mutators reject `BrokenUnrecoverable`.
    mars.mark_unrecoverable();
    assert_eq!(mars.active_request_count(), 0);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), mars.wait_until_idle(None, None))
            .await
            .expect("wait_until_idle must return on BrokenUnrecoverable"),
        Err(Error::ConnectionClosed(_))
    ));
    assert!(matches!(
        mars.claim_internal_transaction(0),
        Err(Error::ConnectionClosed(_))
    ));
    assert!(matches!(
        mars.try_revoke_if_idle(),
        Err(Error::ConnectionClosed(_))
    ));
    assert!(matches!(
        mars.try_prepare_reset(false),
        Err(Error::ConnectionClosed(_))
    ));
    assert!(matches!(
        mars.checkout_session(),
        Err(Error::ConnectionClosed(_))
    ));
}

/// Paused-clock regression covering every remaining W1-4 `wait_until_idle`
/// branch (`Recovering` is entered from W1-5 on):
/// 1. Idle connection rejects an already-expired deadline and already-cancelled handle.
/// 2. `ResetPhase::InFlight` with `active_requests == 0` keeps `wait_until_idle`
///    parked, enforces deadline (`TimeoutError`) and cancellation
///    (`OperationCancelledError`), and wakes via `reset_notify` on `mark_acknowledged()`.
/// 3. `mark_unrecoverable()` wakes a parked `wait_until_idle` with `ConnectionClosed`.
/// 4. Dropping an unsent `ResetCarrierGuard` re-arms `Armed` and wakes a parked
///    `wait_until_idle` with `Ok(())` via `reset_notify`.
/// 5. Dropping an unsent `ResetCarrierGuard` while `mux.is_dead()` retires the
///    connection, clears the session cache, and wakes `wait_until_idle` with `ConnectionClosed`.
#[tokio::test(start_paused = true)]
// `SmpDriver` acquires `read_cell` via non-blocking `try_lock`, so holding it
// across awaits on a `current_thread` test runtime cannot deadlock.
#[allow(clippy::await_holding_lock)]
async fn wait_until_idle_inflight_reset_bounds_and_wakeups() {
    // 1. Idle connection rejects expired deadline & cancelled handle at entry.
    {
        let (_mux, mars, _server) = make_mars();
        let expired = tokio::time::Instant::now();
        assert!(matches!(
            mars.wait_until_idle(Some(expired), None).await,
            Err(Error::TimeoutError(_))
        ));
        let cancel = CancelHandle::new();
        cancel.cancel();
        assert!(matches!(
            mars.wait_until_idle(None, Some(&cancel)).await,
            Err(Error::OperationCancelledError(_))
        ));
    }

    // 2. `ResetPhase::InFlight` with `active_requests == 0`: stays parked,
    //    enforces deadline & cancel, and wakes on `mark_acknowledged()` via `reset_notify`.
    {
        let (_mux, mars, _server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let AdmittedMarsOp {
            reset_guard, token, ..
        } = op;
        drop(token);
        assert_eq!(mars.active_request_count(), 0);
        let mut guard = reset_guard.unwrap();

        // While `ResetPhase::InFlight` (even with 0 active requests), revoke and
        // prepare-reset must both reject with `UsageError`.
        assert!(matches!(
            mars.try_revoke_if_idle(),
            Err(Error::UsageError(_))
        ));
        assert!(matches!(
            mars.try_prepare_reset(false),
            Err(Error::UsageError(_))
        ));

        // Sub-millisecond deadline while parked on InFlight reset.
        let dl = tokio::time::Instant::now() + Duration::from_micros(500);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), mars.wait_until_idle(Some(dl), None))
                .await
                .expect("wait_until_idle deadline must fire"),
            Err(Error::TimeoutError(_))
        ));
        assert!(
            tokio::time::Instant::now() >= dl
                && tokio::time::Instant::now() <= dl + Duration::from_millis(1),
            "inner deadline must fire within one timer tick of `dl`"
        );

        // Cancellation while parked on InFlight reset.
        let cancel = CancelHandle::new();
        let child_cancel = cancel.child_handle();
        let mars_c = Arc::clone(&mars);
        let cancel_waiter =
            tokio::spawn(async move { mars_c.wait_until_idle(None, Some(&child_cancel)).await });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!cancel_waiter.is_finished());
        cancel.cancel();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), cancel_waiter)
                .await
                .expect("cancelled wait_until_idle must wake")
                .unwrap(),
            Err(Error::OperationCancelledError(_))
        ));

        // Parked waiter stays Pending until `mark_acknowledged()` fires `reset_notify`.
        let mars_w = Arc::clone(&mars);
        let ack_waiter = tokio::spawn(async move { mars_w.wait_until_idle(None, None).await });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!ack_waiter.is_finished());
        guard.mark_acknowledged();
        tokio::time::timeout(Duration::from_secs(5), ack_waiter)
            .await
            .expect("mark_acknowledged must wake wait_until_idle via reset_notify")
            .unwrap()
            .unwrap();
        drop(guard);
    }

    // 3. `mark_unrecoverable()` wakes a parked `wait_until_idle` with `ConnectionClosed`.
    {
        let (_mux, mars, _server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let AdmittedMarsOp {
            reset_guard, token, ..
        } = op;
        drop(token);
        let guard = reset_guard.unwrap();

        let mars_w = Arc::clone(&mars);
        let close_waiter = tokio::spawn(async move { mars_w.wait_until_idle(None, None).await });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!close_waiter.is_finished());
        mars.mark_unrecoverable();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), close_waiter)
                .await
                .expect("mark_unrecoverable must wake wait_until_idle")
                .unwrap(),
            Err(Error::ConnectionClosed(_))
        ));
        drop(guard);
    }

    // 4. Dropping an unsent `ResetCarrierGuard` re-arms `Armed` and wakes a parked
    //    `wait_until_idle` with `Ok(())` via `reset_notify`.
    {
        let (_mux, mars, _server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let AdmittedMarsOp {
            reset_guard, token, ..
        } = op;
        drop(token);
        assert_eq!(mars.active_request_count(), 0);
        let guard = reset_guard.unwrap();

        let mars_w = Arc::clone(&mars);
        let rearm_waiter = tokio::spawn(async move { mars_w.wait_until_idle(None, None).await });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!rearm_waiter.is_finished());
        drop(guard);
        tokio::time::timeout(Duration::from_secs(5), rearm_waiter)
            .await
            .expect("dropping unsent ResetCarrierGuard must wake wait_until_idle via reset_notify")
            .unwrap()
            .unwrap();
        assert!(
            mars.reset_pending(),
            "unsent carrier drop must re-arm reset"
        );
    }

    // 5. Dropping an unsent `ResetCarrierGuard` while `mux.is_dead()` retires
    //    `MarsConnection`, clears the session cache, and wakes a parked `wait_until_idle`
    //    with `ConnectionClosed`.
    {
        let (mux, mars, mut server) = make_mars();
        let net = mars.checkout_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        mars.checkin_session(net);
        assert_eq!(mars.cached_session_count(), 1);

        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let AdmittedMarsOp {
            reset_guard, token, ..
        } = op;
        drop(token);
        let guard = reset_guard.unwrap();

        let cell = mux.read_cell().unwrap();
        let held_io = cell.try_lock_io().unwrap();
        mux.request_retire();
        assert!(mux.is_dead() && !mars.is_dead());
        assert_eq!(mars.cached_session_count(), 1);

        let mars_w = Arc::clone(&mars);
        let retire_waiter = tokio::spawn(async move { mars_w.wait_until_idle(None, None).await });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert!(!retire_waiter.is_finished());
        drop(guard);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(5), retire_waiter)
                .await
                .expect("unsent carrier drop on dead mux must wake wait_until_idle")
                .unwrap(),
            Err(Error::ConnectionClosed(_))
        ));
        assert!(mars.is_dead());
        assert_eq!(
            mars.cached_session_count(),
            0,
            "rearm_or_retire on dead mux must clear session cache before driver publishes failure"
        );
        drop(held_io);
    }
}

#[tokio::test]
async fn session_cache_checkout_checkin_client_reuse_settings_and_arena_release() {
    let (mux, mars, mut server) = growing_mars(1024);

    // 1. Checkout & checkin raw transport: arena released inside `prepare_for_session_cache`,
    //    then reused as a cached `NetworkTransport`.
    let net = mars.checkout_session().unwrap();
    let sid1 = net.smp_session_for_test().sid();
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut syn).await.unwrap();
    retrieve_fast(&mut server, net.smp_session_for_test(), 1, 2).await;
    assert!(net.smp_recv_arena_capacity().unwrap_or(0) > 0);
    mars.checkin_session(net);
    assert_eq!(mars.cached_session_count(), 1);

    let reused = mars.checkout_session().unwrap();
    assert_eq!(reused.smp_session_for_test().sid(), sid1);
    assert_eq!(reused.smp_recv_arena_capacity(), Some(0));
    mars.checkin_session(reused);

    // 2. Client reuse + `prepare_for_mars_cache`: local `negotiated_settings`
    //    mutation without bumping `shared_env` MUST be overwritten on
    //    re-checkout, and monotonic `next_statement_id` MUST NOT reset across
    //    cache round-trips so statement A cannot collide with statement B.
    let op = mars.admit_request(None, true, None, None).await.unwrap();
    let mut cli = mars.build_admitted_client(&op).unwrap();
    let stmt_a = cli.register_prepared_handle_for_test(77);
    assert_eq!(cli.prepared_handle_for_test(stmt_a), Some(77));
    cli.negotiated_settings.database = "local_unshared_db".to_string();
    cli.set_mars_dirty_clause_for_test("last_rows_affected");
    mars.checkin_client(cli);
    assert_eq!(mars.cached_session_count(), 1);

    // Without mutating `shared_env`, re-checkout MUST restore login `"master"`
    // on the same cached client and issue a strictly distinct StatementId.
    let mut cli_resynced = mars.build_admitted_client(&op).unwrap();
    assert_eq!(
        cli_resynced
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid(),
        sid1
    );
    let stmt_b = cli_resynced.register_prepared_handle_for_test(88);
    assert_ne!(
        stmt_b, stmt_a,
        "prepare_for_mars_cache must preserve monotonic next_statement_id across cache round-trips"
    );
    assert_eq!(
        cli_resynced.prepared_handle_for_test(stmt_a),
        None,
        "stale statement A handle must not resolve after cache round-trip"
    );
    assert_eq!(
        cli_resynced.prepared_handle_for_test(stmt_b),
        Some(88),
        "new statement B must resolve to its own server handle"
    );
    assert_eq!(
        cli_resynced.negotiated_settings.database, "master",
        "prepare_for_mars_cache must clear synced_env_version so stale local settings are overwritten"
    );
    assert_eq!(cli_resynced.last_rows_affected(), -1);
    assert!(cli_resynced.take_dml_result_counts().is_empty());
    mars.checkin_client(cli_resynced);

    // Mutate shared env -> next cached client checkout syncs updated database!
    {
        let mut env = mars.shared_env.lock().unwrap();
        env.begin_batch_mutation();
        let mut updated_ns = create_test_negotiated_settings_internal();
        updated_ns.database = "SalesDB".to_string();
        let mut fields = EnvFields::default();
        fields.mark(EnvChangeTokenSubType::Database);
        env.commit_batch_mutation(fields, &updated_ns, false);
    }
    let cli2 = mars.build_admitted_client(&op).unwrap();
    assert_eq!(cli2.negotiated_settings.database, "SalesDB");
    mars.checkin_client(cli2);
    drop(op);

    // 3. Capacity overflow evicts excess clean sessions without killing mux.
    let cap = DEFAULT_MARS_SESSION_CACHE_CAPACITY;
    let mut extra = Vec::new();
    for _ in 0..=cap {
        extra.push(mux.open_session().unwrap());
    }
    for s in extra {
        mars.checkin_session(NetworkTransport::from_smp_session(s, &test_template()));
    }
    assert_eq!(mars.cached_session_count(), cap);
    assert!(!mars.is_dead());

    // Cached `TdsClient` (`cli2` still in `session_cache`) must have cleared
    // its `Arc<MarsConnection>` back-link (`*mars = None`) so dropping the last
    // external handle drops `MarsConnection` without a reference cycle.
    let weak_mars = Arc::downgrade(&mars);
    drop(mars);
    assert!(
        weak_mars.upgrade().is_none(),
        "a cached client must not keep MarsConnection alive"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_disposal_dispositions_and_zero_fin_on_retire() {
    // 1. Clean peer `FIN` (`DropClean`) preserves active txn and session recovery!
    for via_checkin in [false, true] {
        let (mux, mars, mut server) = make_mars();
        let _ = mars.txn_state.lock().unwrap().apply_envchange(
            EnvChangeTokenSubType::BeginTransaction,
            0,
            0xAA01,
            true,
        );
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await);

        let env_before = mars.with_env(SharedEnvState::database_change_count);
        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        drop(op);
        assert!(!mars.is_dead(), "clean peer FIN must not kill active txn");
        assert!(!mars.session_recovery_disabled());
        assert_eq!(
            mars.with_env(SharedEnvState::database_change_count),
            env_before
        );
    }

    // 2. `InvalidateAndDrop` (`SmpSettlement::Discard`): disables recovery,
    //    charges `shared_env` +1, sends `FIN`, keeps siblings alive when no
    //    active txn; retires with ZERO `FIN` when an active txn is open.
    for (via_checkin, with_txn) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mux, mars, mut server) = make_mars();
        if with_txn {
            let _ = mars.txn_state.lock().unwrap().apply_envchange(
                EnvChangeTokenSubType::BeginTransaction,
                0,
                0xBB02,
                true,
            );
        }
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut tokens = tds_done_token(0x0011, 1).to_vec();
        tokens.extend_from_slice(&tds_done_token(0x0000, 0));
        let pkt = tds_tabular_packet(&tokens);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        assert!(mux.see_arrived().await);
        let _ = TdsPacketReader::read_byte(client.transport.as_network_mut().unwrap())
            .await
            .unwrap();
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            SmpSettlement::Discard
        );

        let env_before = mars.with_env(SharedEnvState::database_change_count);
        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        drop(op);

        assert!(mars.session_recovery_disabled());
        assert_eq!(
            mars.with_env(SharedEnvState::database_change_count),
            env_before + 1
        );
        if with_txn {
            assert!(mars.is_dead());
            driver_ended(&mux).await;
            assert_no_fin_until_eof(&mut server, sid, "discard_with_txn").await;
        } else {
            assert!(!mars.is_dead());
            let hdr = next_fin_or_data(&mut server).await;
            assert_eq!(hdr.flags, SmpFlags::Fin);
            assert_eq!(hdr.sid, sid);
        }
    }

    // 3. `Retire` (active unsettled request `Attention`, parked fatal tokens, and
    //    clean-transport client-level retiring clauses across `drop` and `checkin_client`):
    //    aborts mux BEFORE dropping transport so ZERO `SMUX_FIN` reaches wire.
    for (kind, via_checkin) in [
        ("unsettled_attention", false),
        ("parked_fatal_error", false),
        ("parked_done_srverror", false),
        ("transaction_response_pending", false),
        ("transaction_response_pending", true),
        ("reset_awaiting_ack", false),
        ("reset_awaiting_ack", true),
    ] {
        let (mux, mars, mut server) = make_mars();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        match kind {
            "unsettled_attention" => {
                let mut req = tds_tabular_packet(b"SELECT 1");
                req[0] = PacketType::SqlBatch as u8;
                let send_task = tokio::spawn(async move {
                    client.transport.as_writer().send(&req).await.unwrap();
                    client
                });
                let (hdr, _) = read_peer_frame(&mut server).await;
                assert_eq!(hdr.flags, SmpFlags::Data);
                let client = send_task.await.unwrap();
                assert_eq!(
                    client.transport.as_network().unwrap().smp_settlement(),
                    SmpSettlement::Attention
                );
                drop(client);
            }
            "parked_fatal_error"
            | "parked_done_srverror"
            | "transaction_response_pending"
            | "reset_awaiting_ack" => {
                client.set_mars_dirty_clause_for_test(kind);
                if via_checkin {
                    mars.checkin_client(client);
                } else {
                    drop(client);
                }
            }
            _ => unreachable!(),
        }
        drop(op);
        assert!(
            mars.is_dead(),
            "{kind} (via_checkin={via_checkin}): must retire BrokenUnrecoverable"
        );
        driver_ended(&mux).await;
        assert_no_fin_until_eof(&mut server, sid, kind).await;
    }
}

#[tokio::test]
async fn reset_carrier_guard_dispatch_gate_and_settle_carrier_guard() {
    // 1. Dropping guard BEFORE wire dispatch seals `CarrierDispatchGate`,
    //    re-arms `ResetPhase::Armed(mode)`, and rejects any late reset send.
    {
        let (_mux, mars, mut server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let AdmittedMarsOp {
            reset_guard, token, ..
        } = op;
        drop(reset_guard);
        assert!(!mars.is_dead());
        assert!(mars.reset_pending());

        // Late reset send after guard release MUST be rejected with zero bytes.
        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        req[1] |= PacketStatusFlags::ResetConnection as u8;
        let res = client.transport.as_writer().send(&req).await;
        assert!(matches!(res, Err(Error::ConnectionClosed(_))));

        mars.checkin_client(client);
        drop(token);

        let next = mars.admit_request(None, true, None, None).await.unwrap();
        assert_eq!(
            next.reset_guard.as_ref().map(|g| g.mode()),
            Some(ResetConnectionMode::Reset)
        );
        next.reset_guard.unwrap().mark_acknowledged();
        drop(next.token);
    }

    // 2. Dropping guard AFTER wire dispatch without ACK fails closed to
    //    `BrokenUnrecoverable`.
    {
        let (_mux, mars, mut server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        req[1] |= PacketStatusFlags::ResetConnection as u8;
        let send_task = tokio::spawn(async move {
            client.transport.as_writer().send(&req).await.unwrap();
            client
        });
        let (hdr, _) = read_peer_frame(&mut server).await;
        assert_eq!(hdr.flags, SmpFlags::Data);
        let client = send_task.await.unwrap();

        drop(op);
        assert!(mars.is_dead());
        drop(client);
    }

    // 3. `settle_carrier_guard`: acknowledged clears reset and wakes waiters.
    {
        let (_mux, mars, mut server) = make_mars();
        mars.try_prepare_reset(true).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        assert_eq!(
            op.reset_guard.as_ref().map(|g| g.mode()),
            Some(ResetConnectionMode::ResetSkipTran)
        );
        let mut client = mars.build_admitted_client(&op).unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        client.set_mars_reset_acked_for_test();
        settle_carrier_guard(&mut client, &mut op.reset_guard);
        assert!(!mars.reset_pending());
        mars.checkin_client(client);
        drop(op);
        assert!(!mars.is_dead());
    }
}

/// Real multi-threaded concurrency stress test (zero hooks, zero artificial
/// cell locks): dropping or checking in a partly read child
/// (`SmpSettlement::Discard` via `drop(client)`, `checkin_client`, and raw
/// `checkin_session`) while an admitted sibling continuously receives
/// high-throughput `DATA` frames MUST NOT kill the shared `MarsConnection` or
/// interrupt the sibling, and MUST emit `FIN` cleanly for every disposed child.
#[test]
fn partly_read_child_disposal_survives_concurrent_sibling_rx() {
    for exit_kind in ["drop_client", "checkin_client", "checkin_session"] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (client_stream, server_stream) = duplex(64 * 1024);
            let (mut server_rd, mut server_wr) = tokio::io::split(server_stream);
            let mux = SmpMultiplexer::start(Box::new(client_stream), 64);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );

            // Hold an admitted `AdmittedMarsOp` for the active streaming sibling `B`.
            let sib_op = mars.admit_request(None, true, None, None).await.unwrap();
            let sib_sess = mux.open_session().unwrap();
            let sib_sid = sib_sess.sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server_rd.read_exact(&mut syn).await.unwrap();
            let syn_hdr = SmpHeader::decode(&syn).unwrap();
            assert_eq!(syn_hdr.flags, SmpFlags::Syn);
            assert_eq!(syn_hdr.sid, sib_sid);

            let sib_wndw = Arc::new(AtomicUsize::new(64));
            let sib_wndw_notify = Arc::new(tokio::sync::Notify::new());
            let child_fins_seen = Arc::new(AtomicUsize::new(0));
            let (child_req_tx, mut child_req_rx) = tokio::sync::mpsc::unbounded_channel::<u16>();
            let (fin_reply_tx, mut fin_reply_rx) =
                tokio::sync::mpsc::unbounded_channel::<(u16, u32)>();

            let stop_sib = Arc::new(AtomicBool::new(false));
            let reader_task = tokio::spawn({
                let sib_wndw = Arc::clone(&sib_wndw);
                let sib_wndw_notify = Arc::clone(&sib_wndw_notify);
                let child_fins_seen = Arc::clone(&child_fins_seen);
                async move {
                    let mut hdr_buf = [0u8; SMP_HEADER_SIZE];
                    let mut scratch = vec![0u8; 4096];
                    let mut child_seq: std::collections::HashMap<u16, u32> =
                        std::collections::HashMap::new();
                    while server_rd.read_exact(&mut hdr_buf).await.is_ok() {
                        let hdr = SmpHeader::decode(&hdr_buf).unwrap();
                        let plen = hdr.payload_len();
                        if plen > scratch.len() {
                            scratch.resize(plen, 0);
                        }
                        if plen > 0 && server_rd.read_exact(&mut scratch[..plen]).await.is_err() {
                            break;
                        }
                        if hdr.sid == sib_sid {
                            sib_wndw.fetch_max(hdr.wndw as usize, Ordering::Release);
                            sib_wndw_notify.notify_one();
                        } else {
                            match hdr.flags {
                                SmpFlags::Syn => {
                                    child_seq.insert(hdr.sid, 0);
                                    if exit_kind == "checkin_session" {
                                        let _ = child_req_tx.send(hdr.sid);
                                    }
                                }
                                SmpFlags::Data => {
                                    let _ = child_req_tx.send(hdr.sid);
                                }
                                SmpFlags::Fin => {
                                    child_fins_seen.fetch_add(1, Ordering::Release);
                                    let last = child_seq.remove(&hdr.sid).unwrap_or(1);
                                    let _ = fin_reply_tx.send((hdr.sid, last));
                                }
                                SmpFlags::Ack => {}
                            }
                        }
                    }
                }
            });

            let mut resp_tokens = tds_done_token(0x0011, 1).to_vec();
            resp_tokens.extend_from_slice(&tds_done_token(0x0000, 0));
            let child_resp_pkt = tds_tabular_packet(&resp_tokens);
            let sib_chunk = vec![0x5Au8; 4096];

            let writer_task = tokio::spawn({
                let sib_wndw = Arc::clone(&sib_wndw);
                let sib_wndw_notify = Arc::clone(&sib_wndw_notify);
                let stop_sib = Arc::clone(&stop_sib);
                async move {
                    let mut sib_seq: u32 = 0;
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    loop {
                        while let Ok(csid) = child_req_rx.try_recv() {
                            SmpHeader::data(csid, child_resp_pkt.len(), 1, 64)
                                .unwrap()
                                .encode(&mut h);
                            if server_wr.write_all(&h).await.is_err()
                                || server_wr.write_all(&child_resp_pkt).await.is_err()
                            {
                                return;
                            }
                        }
                        while let Ok((csid, last_seq)) = fin_reply_rx.try_recv() {
                            SmpHeader::fin(csid, last_seq.max(1), 64).encode(&mut h);
                            if server_wr.write_all(&h).await.is_err() {
                                return;
                            }
                        }
                        if stop_sib.load(Ordering::Acquire) {
                            break;
                        }
                        if (sib_seq as usize) < sib_wndw.load(Ordering::Acquire) {
                            sib_seq += 1;
                            SmpHeader::data(sib_sid, sib_chunk.len(), sib_seq, 64)
                                .unwrap()
                                .encode(&mut h);
                            if server_wr.write_all(&h).await.is_err()
                                || server_wr.write_all(&sib_chunk).await.is_err()
                            {
                                return;
                            }
                        } else {
                            tokio::select! {
                                _ = sib_wndw_notify.notified() => {}
                                Some(csid) = child_req_rx.recv() => {
                                    SmpHeader::data(csid, child_resp_pkt.len(), 1, 64)
                                        .unwrap()
                                        .encode(&mut h);
                                    if server_wr.write_all(&h).await.is_err()
                                        || server_wr.write_all(&child_resp_pkt).await.is_err()
                                    {
                                        return;
                                    }
                                }
                                Some((csid, last_seq)) = fin_reply_rx.recv() => {
                                    SmpHeader::fin(csid, last_seq.max(1), 64).encode(&mut h);
                                    if server_wr.write_all(&h).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
            });

            let sib_bytes = Arc::new(AtomicUsize::new(0));
            let sib_task = tokio::spawn({
                let stop_sib = Arc::clone(&stop_sib);
                let sib_bytes = Arc::clone(&sib_bytes);
                async move {
                    while !stop_sib.load(Ordering::Acquire) {
                        match sib_sess.recv_data().await {
                            Ok(Some(buf)) => {
                                sib_bytes.fetch_add(buf.len(), Ordering::Relaxed);
                            }
                            Ok(None) => {
                                assert!(
                                    stop_sib.load(Ordering::Acquire),
                                    "{exit_kind}: sibling RX hit unexpected EOF before stop"
                                );
                                break;
                            }
                            Err(e) => panic!(
                                "{exit_kind}: sibling RX failed under partly-read child disposal: {e:?}"
                            ),
                        }
                    }
                }
            });

            let warm_dl = std::time::Instant::now() + Duration::from_secs(5);
            while sib_bytes.load(Ordering::Relaxed) < 64 * 1024 {
                assert!(std::time::Instant::now() < warm_dl, "{exit_kind}: warmup");
                tokio::task::yield_now().await;
            }

            const ITERS: usize = 200;
            for i in 0..ITERS {
                let op = tokio::time::timeout(
                    Duration::from_secs(5),
                    mars.admit_request(None, true, None, None),
                )
                .await
                .unwrap_or_else(|_| panic!("{exit_kind} iter {i}: admit_request timed out"))
                .unwrap_or_else(|e| panic!("{exit_kind} iter {i}: admit_request failed: {e:?}"));

                if exit_kind == "checkin_session" {
                    let mut net = mars.checkout_session().unwrap();
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        TdsPacketReader::read_byte(&mut net),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("{exit_kind} iter {i}: read_byte timed out"))
                    .unwrap();
                    assert_eq!(net.smp_settlement(), SmpSettlement::Discard);
                    mars.checkin_session(net);
                } else {
                    let mut client = mars.build_admitted_client(&op).unwrap();
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        client.execute("SELECT 1; SELECT 2".to_string(), ()),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("{exit_kind} iter {i}: execute timed out"))
                    .unwrap_or_else(|e| panic!("{exit_kind} iter {i}: execute failed: {e:?}"));
                    assert_eq!(
                        client.transport.as_network().unwrap().smp_settlement(),
                        SmpSettlement::Discard
                    );
                    if exit_kind == "checkin_client" {
                        mars.checkin_client(client);
                    } else {
                        drop(client);
                    }
                }
                drop(op);
                assert!(
                    !mars.is_dead(),
                    "{exit_kind} iter {i}: partly read child must not kill MarsConnection under concurrent sibling RX"
                );
            }

            let fin_dl = std::time::Instant::now() + Duration::from_secs(5);
            while child_fins_seen.load(Ordering::Acquire) < ITERS {
                assert!(
                    std::time::Instant::now() < fin_dl,
                    "{exit_kind}: expected {ITERS} child FINs, saw {}",
                    child_fins_seen.load(Ordering::Acquire)
                );
                tokio::task::yield_now().await;
            }
            assert!(!mars.is_dead());
            assert!(mars.session_recovery_disabled());
            assert!(
                !sib_task.is_finished(),
                "{exit_kind}: sibling RX task ended during disposal"
            );
            assert!(
                !writer_task.is_finished(),
                "{exit_kind}: server writer task ended during disposal"
            );
            assert!(
                !reader_task.is_finished(),
                "{exit_kind}: server reader task ended during disposal"
            );
            // Verify the streaming sibling continues receiving fresh frames
            // AFTER all 200 partly-read child disposals complete.
            let resume_from = sib_bytes.load(Ordering::Relaxed);
            let resume_dl = std::time::Instant::now() + Duration::from_secs(5);
            while sib_bytes.load(Ordering::Relaxed) < resume_from + 2 * 64 * 4096 {
                assert!(
                    std::time::Instant::now() < resume_dl,
                    "{exit_kind}: sibling stalled after disposal"
                );
                tokio::task::yield_now().await;
            }

            stop_sib.store(true, Ordering::Release);
            sib_wndw_notify.notify_one();
            // Abort and join `sib_task` first while `reader_task`/`writer_task`
            // keep the peer stream open so teardown cannot race an EOF error.
            for task in [sib_task, writer_task, reader_task] {
                task.abort();
                if let Err(e) = task.await
                    && e.is_panic()
                {
                    std::panic::resume_unwind(e.into_panic());
                }
            }
            drop(sib_op);
            drop(mars);
            drop(mux);
        });
        drop(rt);
    }
}

/// Regression (`thread:5118555395`): rejecting ANY nonempty `[MC-SMP]` `DATA`
/// frame (`SEQNUM` mismatch, unknown `SID`, regressed `WNDW`, post-`FIN` `DATA`)
/// on BOTH `SmpDriver::poll_reads` and inline `read_held` (`Buffered` and
/// `Taken`) MUST record sticky dirty-RX evidence before advancing `io.rx` so an
/// idle cached connection publishes `BrokenUnrecoverable` (never `BrokenIdle`),
/// whereas clean EOF and a rejected payloadless `ACK` remain recoverable `BrokenIdle`.
#[test]
fn rejected_nonempty_data_frame_disqualifies_broken_idle_on_driver_and_inline_paths() {
    for path in [
        "driver_poll_reads",
        "inline_read_held_buffered",
        "inline_read_held_taken",
    ] {
        for case in [
            "seqnum_mismatch",
            "unknown_sid",
            "regressed_window",
            "post_fin_data",
            "clean_eof_control",
            "rejected_payloadless_ack_control",
        ] {
            if path == "inline_read_held_taken"
                && matches!(
                    case,
                    "unknown_sid" | "clean_eof_control" | "rejected_payloadless_ack_control"
                )
            {
                continue;
            }
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            let (mars, mux, mut server, reader_net, frame, cell) = rt.block_on(async {
                let (mars, mut server) = recoverable_mars();
                let mux = Arc::clone(&mars.multiplexer.lock().unwrap());

                let net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();

                let mut body20 = build_error_token(20);
                body20.extend_from_slice(&tds_done_token(0x0002, 0));
                let p20 = tds_tabular_packet(&body20);

                let mut reader_net = None;
                if path == "inline_read_held_taken" {
                    reader_net = Some(net);
                } else {
                    mars.checkin_session(net);
                }

                if case == "post_fin_data" && path != "inline_read_held_taken" {
                    let mut fin = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
                    server.write_all(&fin).await.unwrap();
                    assert!(mux.see_arrived().await);
                }

                let mut frame = Vec::new();
                match case {
                    "seqnum_mismatch" => {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, p20.len(), 2, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        frame.extend_from_slice(&h);
                        frame.extend_from_slice(&p20);
                    }
                    "unknown_sid" => {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid.wrapping_add(77), p20.len(), 1, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        frame.extend_from_slice(&h);
                        frame.extend_from_slice(&p20);
                    }
                    "regressed_window" => {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, p20.len(), 1, INITIAL_SMP_WINDOW - 1)
                            .unwrap()
                            .encode(&mut h);
                        frame.extend_from_slice(&h);
                        frame.extend_from_slice(&p20);
                    }
                    "post_fin_data" => {
                        if path == "inline_read_held_taken" {
                            let mut fin = [0u8; SMP_HEADER_SIZE];
                            SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
                            frame.extend_from_slice(&fin);
                        }
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, p20.len(), 1, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        frame.extend_from_slice(&h);
                        frame.extend_from_slice(&p20);
                    }
                    "rejected_payloadless_ack_control" => {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::ack(sid, 0, INITIAL_SMP_WINDOW - 1).encode(&mut h);
                        frame.extend_from_slice(&h);
                    }
                    "clean_eof_control" => {}
                    _ => unreachable!(),
                }

                let cell = mux.read_cell().unwrap();
                (mars, mux, server, reader_net, frame, cell)
            });

            match path {
                "driver_poll_reads" => {
                    drop(cell);
                    rt.block_on(async {
                        if !frame.is_empty() {
                            server.write_all(&frame).await.unwrap();
                        }
                        drop(server);
                        driver_ended(&mux).await;
                    });
                }
                "inline_read_held_buffered" => {
                    let mut server = Some(server);
                    let held = cell.try_lock_io().unwrap();
                    rt.block_on(async {
                        if !frame.is_empty() {
                            server.as_mut().unwrap().write_all(&frame).await.unwrap();
                        } else {
                            drop(server.take());
                        }
                    });
                    drop(held);
                    drop(cell);
                    assert_eq!(mux.probe_arrived(), ReuseProbe::Stopped);
                    rt.block_on(driver_ended(&mux));
                    drop(server);
                }
                "inline_read_held_taken" => {
                    let net_taken = reader_net.unwrap();
                    let sess = net_taken.smp_session_for_test();
                    let mut budget = 8;
                    sess.set_streaming_with_budget(true, &mut budget);
                    let held = cell.try_lock_io().unwrap();
                    rt.block_on(async {
                        server.write_all(&frame).await.unwrap();
                    });
                    drop(held);
                    drop(cell);
                    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                    let _ = sess.poll_recv_data_with_budget(&mut cx, false, &mut budget);
                    assert!(
                        mux.had_truncated_rx_on_failure(),
                        "{path}/{case}: inline Taken read_held must latch truncated_rx immediately"
                    );
                    rt.block_on(driver_ended(&mux));
                    drop(net_taken);
                    drop(server);
                }
                _ => unreachable!(),
            }

            if matches!(
                case,
                "clean_eof_control" | "rejected_payloadless_ack_control"
            ) {
                assert!(
                    mars.awaits_recovery() && !mars.is_dead(),
                    "{path}/{case}: clean EOF / payloadless rejected ACK must stay recoverable BrokenIdle"
                );
            } else {
                assert!(
                    mars.is_dead() && !mars.awaits_recovery(),
                    "{path}/{case}: rejected nonempty DATA must produce BrokenUnrecoverable"
                );
                assert!(mux.had_truncated_rx_on_failure(), "{path}/{case}");
            }

            drop(mars);
            drop(mux);
            drop(rt);
        }
    }
}

/// Regression (Round-31 Blocker 1 + golden audit):
/// 1. `try_prepare_reset(false)` advances generation, fences prior handles
///    (`UsageError`), clears `txn_state` / `shared_recovery` deltas /
///    `shared_prepared` / `shared_env` back to login defaults, and emits wire
///    `RESETCONNECTION` (`0x08`) with transaction descriptor `0`.
/// 2. `try_prepare_reset(false)` followed by `try_prepare_reset(true)` never
///    downgrades `Reset` (`0x08`) to `ResetSkipTran` (`0x10`).
/// 3. `try_prepare_reset(true)` preserves active txn descriptor while clearing
///    env/prepared/recovery deltas and advancing generation.
/// 4. `try_prepare_reset(false)` followed by `try_revoke_if_idle()` advances
///    generation again, revokes prior handle, AND preserves armed `0x08` on wire.
/// 5. `try_prepare_reset` publishes the new generation strictly *after* its
///    invalidations complete under `lifecycle`.
/// 6. `BrokenIdle` clears `session_cache` on failure and supports both
///    `try_revoke_if_idle` and `try_prepare_reset`; `recycle_session_settings`
///    is a no-op once dead.
#[tokio::test]
async fn try_prepare_reset_and_try_revoke_enforce_pool_isolation_generation_and_invalidation_order()
{
    // 1. Full pool-borrower isolation: Borrower A dirties txn, env, prepared,
    //    and session-state table -> `try_prepare_reset(false)` -> Borrower B
    //    observes clean login defaults and sends wire `0x08` with txn_desc = 0!
    {
        let (_mux, mars, mut server) = make_mars();
        // Seed Borrower A state.
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(
                EnvChangeTokenSubType::BeginTransaction,
                0,
                0xAAAA_BBBB,
                true,
            )
            .unwrap();
        {
            let mut env = mars.shared_env.lock().unwrap();
            env.begin_batch_mutation();
            let mut dirty_ns = create_test_negotiated_settings_internal();
            dirty_ns.database = "borrower_a_db".to_string();
            let mut fields = EnvFields::default();
            fields.mark(EnvChangeTokenSubType::Database);
            env.commit_batch_mutation(fields, &dirty_ns, false);
        }
        {
            let mut prep = mars.shared_prepared.lock().unwrap();
            prep.prepared_handles
                .insert(StatementId::from_raw_for_test(1), 77);
        }
        {
            let mut rec = mars.shared_recovery.lock().unwrap();
            rec.session_state_table
                .update_state(1, 1, true, vec![0x01, 0x02]);
        }

        let new_gen = mars.try_prepare_reset(false).unwrap();
        assert_eq!(new_gen, 2);
        assert_eq!(mars.current_generation(), 2);

        // Borrower A's generation-1 handle is revoked!
        let old_res = mars.admit_request(Some(1), true, None, None).await;
        assert!(matches!(old_res, Err(Error::UsageError(_))));

        // All connection-scoped state was reset!
        assert_eq!(mars.current_transaction_descriptor(), 0);
        assert_eq!(mars.with_env(|e| e.database().to_string()), "master");
        assert!(
            mars.shared_prepared
                .lock()
                .unwrap()
                .prepared_handles
                .is_empty()
        );
        assert!(
            mars.shared_recovery
                .lock()
                .unwrap()
                .session_state_table
                .delta
                .iter()
                .all(Option::is_none)
        );

        // Borrower B (generation 2) receives login default database, txn_desc 0,
        // and sends wire `RESETCONNECTION` (0x08) with zero txn descriptor!
        let op_b = mars.admit_request(Some(2), true, None, None).await.unwrap();
        assert_eq!(
            op_b.reset_guard.as_ref().map(|g| g.mode()),
            Some(ResetConnectionMode::Reset)
        );
        let mut cli_b = mars.build_admitted_client(&op_b).unwrap();
        assert_eq!(cli_b.negotiated_settings.database, "master");
        assert_eq!(cli_b.execution_context.get_transaction_descriptor(), 0);

        let send_task = tokio::spawn(async move {
            cli_b.execute("SELECT 1".to_string(), ()).await.unwrap();
            cli_b
        });
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let (hdr, payload) = read_peer_frame(&mut server).await;
        assert_eq!(hdr.flags, SmpFlags::Data);
        assert_eq!(payload[0], PacketType::SqlBatch as u8);
        assert_ne!(
            payload[1] & (PacketStatusFlags::ResetConnection as u8),
            0,
            "Borrower B first wire packet must carry RESETCONNECTION (0x08)"
        );
        // ALL_HEADERS (starts at byte 8): total_len(4) + hdr_len(4) + hdr_type(2) + txn_desc(8)
        let txn_desc = u64::from_le_bytes(payload[18..26].try_into().unwrap());
        assert_eq!(
            txn_desc, 0,
            "Borrower B wire packet must carry transaction descriptor 0, not Borrower A's"
        );
        // Reply with ENVCHANGE(18) + DONE so send_task finishes cleanly.
        let mut resp = tds_envchange_reset().to_vec();
        resp.extend_from_slice(&tds_done_token(0x0000, 0));
        let pkt = tds_tabular_packet(&resp);
        let mut rh = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(hdr.sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut rh);
        server.write_all(&rh).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        let mut cli_b = send_task.await.unwrap();
        let mut guard_b = op_b.reset_guard;
        assert!(
            cli_b.mars_reset_was_acknowledged(),
            "real-wire ENVCHANGE(18) reply must mark reset acknowledged on carrier client"
        );
        settle_carrier_guard(&mut cli_b, &mut guard_b);
        mars.checkin_client(cli_b);
        drop(guard_b);
        drop(op_b.token);
        assert!(
            !mars.reset_pending(),
            "acknowledged carrier must clear pending reset"
        );
        assert!(
            !mars.is_dead(),
            "acknowledged carrier must leave MARS connection live"
        );
    }

    // 2. `try_prepare_reset(false)` then `try_prepare_reset(true)` MUST NOT
    //    downgrade `Reset` to `ResetSkipTran`, and `try_prepare_reset(false)`
    //    then `try_revoke_if_idle()` MUST bump generation AND preserve `0x08`!
    {
        let (_mux, mars, mut server) = make_mars();
        let g2 = mars.try_prepare_reset(false).unwrap();
        assert_eq!(g2, 2);
        let g3 = mars.try_prepare_reset(true).unwrap();
        assert_eq!(g3, 3);
        let g4 = mars.try_revoke_if_idle().unwrap();
        assert_eq!(g4, 4);
        assert_eq!(mars.current_generation(), 4);
        assert!(mars.reset_pending());

        // Revoked g3 handle MUST fail with UsageError!
        assert!(matches!(
            mars.admit_request(Some(3), true, None, None).await,
            Err(Error::UsageError(_))
        ));

        let op = mars.admit_request(Some(4), true, None, None).await.unwrap();
        assert_eq!(
            op.reset_guard.as_ref().map(|g| g.mode()),
            Some(ResetConnectionMode::Reset),
            "neither ResetSkipTran nor try_revoke_if_idle may downgrade or clear armed Reset"
        );
        let mut cli = mars.build_admitted_client(&op).unwrap();
        let send_task = tokio::spawn(async move {
            cli.execute("SELECT 1".to_string(), ()).await.unwrap();
            cli
        });
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let (hdr, payload) = read_peer_frame(&mut server).await;
        assert_eq!(hdr.flags, SmpFlags::Data);
        assert_ne!(
            payload[1] & (PacketStatusFlags::ResetConnection as u8),
            0,
            "wire packet after try_revoke_if_idle must still carry RESETCONNECTION (0x08)"
        );
        assert_eq!(
            payload[1] & (PacketStatusFlags::ResetConnectionSkipTran as u8),
            0,
            "must NOT be downgraded to ResetConnectionSkipTran (0x10)"
        );
        let mut resp = tds_envchange_reset().to_vec();
        resp.extend_from_slice(&tds_done_token(0x0000, 0));
        let pkt = tds_tabular_packet(&resp);
        let mut rh = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(hdr.sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut rh);
        server.write_all(&rh).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        let mut cli = send_task.await.unwrap();
        let mut guard = op.reset_guard;
        assert!(
            cli.mars_reset_was_acknowledged(),
            "real-wire ENVCHANGE(18) reply after try_revoke_if_idle must mark reset acknowledged"
        );
        settle_carrier_guard(&mut cli, &mut guard);
        mars.checkin_client(cli);
        drop(guard);
        drop(op.token);
        assert!(
            !mars.reset_pending(),
            "acknowledged carrier after try_revoke_if_idle must clear pending reset"
        );
        assert!(
            !mars.is_dead(),
            "acknowledged carrier after try_revoke_if_idle must leave MARS connection live"
        );
    }

    // 3. Fresh `try_prepare_reset(true)` preserves active txn descriptor while
    //    advancing generation and clearing env/prepared/recovery state.
    {
        let (_mux, mars, _server) = make_mars();
        let _ = mars.txn_state.lock().unwrap().apply_envchange(
            EnvChangeTokenSubType::BeginTransaction,
            0,
            0xCCCC_DDDD,
            true,
        );
        let g2 = mars.try_prepare_reset(true).unwrap();
        assert_eq!(g2, 2);
        assert_eq!(mars.current_transaction_descriptor(), 0xCCCC_DDDD);
        let op = mars.admit_request(Some(2), true, None, None).await.unwrap();
        assert_eq!(
            op.reset_guard.as_ref().map(|g| g.mode()),
            Some(ResetConnectionMode::ResetSkipTran)
        );
        op.reset_guard.unwrap().mark_acknowledged();
        drop(op.token);
    }

    // 4. `try_prepare_reset` publishes new generation strictly AFTER all
    //    invalidations finish under `lifecycle`!
    {
        let (_mux, mars, _server) = make_mars();
        mars.shared_prepared
            .lock()
            .unwrap()
            .prepared_handles
            .insert(StatementId::from_raw_for_test(9), 99);
        let env_guard = mars.shared_env.lock().unwrap();
        let mars_w = Arc::clone(&mars);
        let worker = std::thread::spawn(move || mars_w.try_prepare_reset(false));

        // Wait until worker entered `try_prepare_reset`, cleared `shared_prepared`,
        // and blocked on `shared_env.lock()` while holding `lifecycle`!
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while !mars
            .shared_prepared
            .lock()
            .unwrap()
            .prepared_handles
            .is_empty()
        {
            assert!(std::time::Instant::now() < dl);
            std::thread::yield_now();
        }
        assert_eq!(
            mars.current_generation(),
            1,
            "generation must NOT be published before shared_env invalidation completes!"
        );
        drop(env_guard);
        assert_eq!(worker.join().unwrap().unwrap(), 2);
        assert_eq!(mars.current_generation(), 2);
    }

    // 5. `BrokenIdle` clears `session_cache` on physical failure, supports both
    //    `try_revoke_if_idle` and `try_prepare_reset`, and `recycle_session_settings`
    //    is a no-op once dead.
    {
        let (mars, mut server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let net = mars.checkout_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        mars.checkin_session(net);
        assert_eq!(mars.cached_session_count(), 1);

        drop(server);
        driver_ended(&mux).await;
        assert!(mars.awaits_recovery());
        assert_eq!(
            mars.cached_session_count(),
            0,
            "BrokenIdle must clear cached sessions from the dead physical transport"
        );
        assert_eq!(mars.try_revoke_if_idle().unwrap(), 2);
        assert_eq!(mars.current_generation(), 2);
        assert_eq!(mars.try_prepare_reset(false).unwrap(), 3);
        assert_eq!(mars.current_generation(), 3);

        mars.mark_unrecoverable();
        mars.recycle_session_settings(create_test_negotiated_settings_internal());
        assert!(mars.spare_settings.lock().unwrap().is_empty());
    }
}

/// Regressions for `CarrierDispatchGate` and dirty-RX failure latching:
/// 1. Outbound write/flush failure while an 8-byte partial frame sits in
///    `io.rx` (and a rejected payloadless `ACK` coalesced with `DATA(ERROR 20)`)
///    latches `had_truncated_rx_on_failure()` in `SmpDriver::poll_loop` and
///    produces `BrokenUnrecoverable` (never `BrokenIdle`).
/// 2. Queued `RESETCONNECTION` refused at `SmpDriver::stamp_cmd` with zero
///    wire bytes (`was_refused_unstamped()`) re-arms `Reset` cleanly on
///    `ResetCarrierGuard::drop` without killing healthy siblings, while a
///    still-`Pending` queued reset remains fail-closed.
/// 3. Dropping `send(&reset_pkt)` while parked waiting for SMP send-window
///    credit rolls back `CarrierDispatchGate` via RAII so dropping
///    `ResetCarrierGuard` re-arms `Reset` cleanly instead of retiring.
/// 4. `mux.abort()` with buffered partial `io.rx` or a contended `SmpReadCell`
///    latches `had_truncated_rx_on_failure()` before `mark_dead` invokes the
///    physical failure hook, while clean empty-`io.rx` abort stays `BrokenIdle`.
#[tokio::test]
async fn reset_gate_refusal_credit_drop_and_dirty_rx_failure_latch() {
    // 1. `thread:5119397804`: outbound write error with 8-byte partial frame in
    //    `io.rx` -> `BrokenUnrecoverable` (NOT `BrokenIdle`)!
    {
        use std::io;
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

        struct FailWriteWithPartialRx {
            rx_prefix: Option<Vec<u8>>,
            fail_writes: Arc<AtomicBool>,
        }
        impl AsyncRead for FailWriteWithPartialRx {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                if let Some(bytes) = self.rx_prefix.take() {
                    buf.put_slice(&bytes);
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            }
        }
        impl AsyncWrite for FailWriteWithPartialRx {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.fail_writes.load(Ordering::Acquire) {
                    Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "injected outbound write error",
                    )))
                } else {
                    Poll::Ready(Ok(buf.len()))
                }
            }
            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        impl crate::connection::transport::network_transport::Stream for FailWriteWithPartialRx {
            fn tls_handshake_starting(&mut self) {}
            fn tls_handshake_completed(&mut self) {}
            fn delimits_writes(&self) -> bool {
                false
            }
        }

        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(0, 16, 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        for with_partial_rx in [true, false] {
            let fail_writes = Arc::new(AtomicBool::new(false));
            let stream = FailWriteWithPartialRx {
                rx_prefix: with_partial_rx.then(|| h[..8].to_vec()),
                fail_writes: Arc::clone(&fail_writes),
            };
            let mux = SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW);
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Arc::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );

            if with_partial_rx {
                let dl = std::time::Instant::now() + Duration::from_secs(5);
                while mux.read_cell().unwrap().lock_io().rx().len() < 8 {
                    assert!(std::time::Instant::now() < dl);
                    tokio::task::yield_now().await;
                }
            }
            fail_writes.store(true, Ordering::Release);
            let _ = mux.open_session();
            driver_ended(&mux).await;

            if with_partial_rx {
                assert!(
                    mux.had_truncated_rx_on_failure(),
                    "outbound write failure with non-empty io.rx must latch truncated_rx"
                );
                assert!(
                    mars.is_dead() && !mars.awaits_recovery(),
                    "outbound write failure with partial frame in io.rx MUST NOT enter BrokenIdle"
                );
            } else {
                assert!(
                    !mux.had_truncated_rx_on_failure() && mars.awaits_recovery() && !mars.is_dead(),
                    "clean write failure with empty io.rx must stay recoverable BrokenIdle"
                );
            }
        }

        // Rejected payloadless `ACK` coalesced with `DATA(ERROR 20)` in the
        // same read MUST produce `BrokenUnrecoverable` on BOTH driver and
        // inline paths (control: rejected `ACK` alone stays `BrokenIdle`).
        for path in ["driver", "inline"] {
            for with_trailing_data in [true, false] {
                let (mars, mut server) = recoverable_mars();
                let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
                let net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                mars.checkin_session(net);

                let mut wire = Vec::new();
                let mut ack = [0u8; SMP_HEADER_SIZE];
                SmpHeader::ack(sid, 0, INITIAL_SMP_WINDOW - 1).encode(&mut ack);
                wire.extend_from_slice(&ack);
                if with_trailing_data {
                    let mut body20 = build_error_token(20);
                    body20.extend_from_slice(&tds_done_token(0x0002, 0));
                    let p20 = tds_tabular_packet(&body20);
                    let mut dh = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, p20.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut dh);
                    wire.extend_from_slice(&dh);
                    wire.extend_from_slice(&p20);
                }

                if path == "driver" {
                    server.write_all(&wire).await.unwrap();
                    drop(server);
                    driver_ended(&mux).await;
                } else {
                    let cell = mux.read_cell().unwrap();
                    let held = cell.try_lock_io().unwrap();
                    // Non-blocking write into 64 KiB duplex while cell is held
                    // (keep guard out of `.await` by using `try_write` or a thread).
                    let (w_tx, w_rx) = std::sync::mpsc::channel();
                    let handle = tokio::runtime::Handle::current();
                    let wr_thread = std::thread::spawn(move || {
                        handle.block_on(async {
                            server.write_all(&wire).await.unwrap();
                        });
                        let _ = w_tx.send(server);
                    });
                    let server = w_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    wr_thread.join().unwrap();
                    drop(held);
                    drop(cell);
                    assert_eq!(mux.probe_arrived(), ReuseProbe::Stopped);
                    driver_ended(&mux).await;
                    drop(server);
                }

                if with_trailing_data {
                    assert!(
                        mars.is_dead() && !mars.awaits_recovery(),
                        "{path}: rejected ACK + coalesced DATA(ERROR 20) must produce BrokenUnrecoverable"
                    );
                    assert!(mux.had_truncated_rx_on_failure(), "{path}");
                } else {
                    assert!(
                        mars.awaits_recovery() && !mars.is_dead(),
                        "{path}: rejected payloadless ACK alone must stay recoverable BrokenIdle"
                    );
                }
            }
        }
    }

    // 2. `thread:5119397868`: queued `RESETCONNECTION` refused unstamped on
    //    peer `FIN` re-arms `Reset` cleanly without killing siblings, while a
    //    still-`Pending` queued reset remains fail-closed!
    for settle_refusal_before_drop in [true, false] {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        // Wedge driver write on `blocker` so the carrier's reset packet queues unstamped.
        let busy = vec![0xB7; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut bh = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut bh).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        req[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let fut = client.transport.as_writer().send(&req);
            tokio::pin!(fut);
            assert!(futures::poll!(&mut fut).is_pending());
        }

        if settle_refusal_before_drop {
            // Deliver clean peer `FIN` so `stamp_cmd` refuses the queued reset with 0 bytes!
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();

            let mut d = vec![0u8; busy.len()];
            server.read_exact(&mut d).await.unwrap();
            let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await;
                    if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                        assert_eq!(payload, b"sync");
                        break;
                    }
                }
            });
            sync_res.unwrap();

            drop(client);
            drop(op);
            assert!(
                !mars.is_dead(),
                "confirmed zero-byte stamp refusal must re-arm Reset without killing siblings"
            );
            let next = mars.admit_request(None, true, None, None).await.unwrap();
            assert_eq!(
                next.reset_guard.as_ref().map(|g| g.mode()),
                Some(ResetConnectionMode::Reset)
            );
            next.reset_guard.unwrap().mark_acknowledged();
            drop(next.token);
        } else {
            // Queued send is still `Pending` (neither stamped nor refused): MUST fail closed!
            drop(op);
            assert!(
                mars.is_dead(),
                "Pending queued reset guard drop must fail closed to BrokenUnrecoverable"
            );
            drop(client);
        }
    }

    // 3. `thread:5119397913`: dropping `send(&reset_pkt)` while awaiting SMP
    //    send-window credit rolls back `CarrierDispatchGate` via RAII!
    {
        let (mux, mars, mut server) = make_mars();
        let net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        // Exhaust all 4 packets of initial SMP send credit (`INITIAL_SMP_WINDOW = 4`)
        // directly on the raw SMP session so `net` stays clean (`response_owed = false`)
        // and caches with 0 send credit remaining.
        let mut req_norm = tds_tabular_packet(b"q");
        req_norm[0] = PacketType::SqlBatch as u8;
        let sess = net.smp_session_for_test();
        for seq in 1..=INITIAL_SMP_WINDOW {
            sess.send_data(&req_norm, None, None).await.unwrap();
            let (hdr, _) = read_peer_frame(&mut server).await;
            assert_eq!(hdr.flags, SmpFlags::Data);
            assert_eq!(hdr.seqnum, seq);
        }
        assert!(net.is_smp_clean());
        mars.checkin_session(net);

        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        assert_eq!(
            client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid(),
            sid
        );

        let mut req_reset = tds_tabular_packet(b"r");
        req_reset[0] = PacketType::SqlBatch as u8;
        req_reset[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            // Parks waiting for send credit (0 credit left); dropping the future
            // MUST roll back `CarrierDispatchGate` via `GateRollbackGuard`!
            let fut = client.transport.as_writer().send(&req_reset);
            tokio::pin!(fut);
            assert!(futures::poll!(&mut fut).is_pending());
        }

        mars.checkin_client(client);
        drop(op);
        assert!(
            !mars.is_dead(),
            "dropping reset send while waiting for send credit must roll back gate and keep mux alive"
        );
        let next = mars.admit_request(None, true, None, None).await.unwrap();
        assert_eq!(
            next.reset_guard.as_ref().map(|g| g.mode()),
            Some(ResetConnectionMode::Reset)
        );
        next.reset_guard.unwrap().mark_acknowledged();
        drop(next.token);
        let _ = mux;
    }

    // 4. `thread:5119588654`: `mux.abort()` with an 8-byte partial frame in
    //    `io.rx` (or held `SmpReadCell`) MUST latch `had_truncated_rx_on_failure`
    //    BEFORE invoking the physical failure hook (`BrokenUnrecoverable`),
    //    while clean empty-`io.rx` `mux.abort()` stays recoverable `BrokenIdle`.
    for mode in ["partial_rx", "held_cell", "clean_empty_control"] {
        let (mars, mut server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        mars.checkin_session(net);

        if mode == "partial_rx" {
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, 16, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h[..8]).await.unwrap();
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            while mux.read_cell().unwrap().lock_io().rx().len() < 8 {
                assert!(std::time::Instant::now() < dl);
                tokio::task::yield_now().await;
            }
        }

        if mode == "held_cell" {
            let cell = mux.read_cell().unwrap();
            let held = cell.try_lock_io().unwrap();
            mars.abort_transport();
            drop(held);
            drop(cell);
        } else {
            mars.abort_transport();
        }
        driver_ended(&mux).await;

        if mode == "clean_empty_control" {
            assert!(
                !mux.had_truncated_rx_on_failure() && mars.awaits_recovery() && !mars.is_dead(),
                "clean empty-io.rx abort must remain recoverable BrokenIdle"
            );
        } else {
            assert!(
                mux.had_truncated_rx_on_failure() && mars.is_dead() && !mars.awaits_recovery(),
                "{mode}: abort with partial/contended RX must produce BrokenUnrecoverable"
            );
        }
        drop(server);
    }
}

/// Deterministic contention test (paused clock): while another caller holds
/// `mars.multiplexer` in `Live` (`active_requests > 0`) or `BrokenIdle`
/// (`allow_recovery = false | true`), `admit_request_until` MUST recheck both
/// cancellation and the absolute deadline after acquiring `mars.multiplexer`
/// without incrementing `active_requests` or mutating `BrokenIdle`.
#[test]
fn admit_request_rechecks_cancel_and_deadline_after_multiplexer_lock_contention() {
    for bound_kind in ["cancel", "deadline"] {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        let (_mux, mars, _server, active_op, deadline) = rt.block_on(async {
            let (mux, mars, server) = make_mars();
            let active_op = mars.admit_request(None, true, None, None).await.unwrap();
            assert_eq!(mars.active_request_count(), 1);
            let deadline = (bound_kind == "deadline")
                .then(|| tokio::time::Instant::now() + Duration::from_millis(20));
            (mux, mars, server, active_op, deadline)
        });

        let mux_guard = mars.multiplexer.lock().unwrap();
        let cancel = CancelHandle::new();
        let child_cancel = cancel.child_handle();
        let mars_w = Arc::clone(&mars);
        let handle = rt.handle().clone();
        let worker = std::thread::spawn(move || {
            handle.block_on(async {
                mars_w
                    .admit_request_until(
                        None,
                        true,
                        deadline,
                        (bound_kind == "cancel").then_some(&child_cancel),
                    )
                    .await
            })
        });

        // Wait deterministically until `worker` has passed the pre-lock check,
        // acquired `lifecycle`, and parked on `mars.multiplexer.lock()`.
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while !mars.lifecycle.is_locked_for_test() {
            assert!(std::time::Instant::now() < dl, "{bound_kind}");
            std::thread::yield_now();
        }
        if bound_kind == "cancel" {
            cancel.cancel();
        } else {
            rt.block_on(tokio::time::advance(Duration::from_millis(25)));
        }
        drop(mux_guard);

        let res = worker.join().unwrap();
        if bound_kind == "cancel" {
            assert!(
                matches!(res, Err(Error::OperationCancelledError(_))),
                "cancel during multiplexer lock contention must fail cancelled, got {res:?}"
            );
        } else {
            assert!(
                matches!(res, Err(Error::TimeoutError(_))),
                "deadline expiry during multiplexer lock contention must time out, got {res:?}"
            );
        }
        assert_eq!(
            mars.active_request_count(),
            1,
            "{bound_kind}: rejected admission must not increment active_requests"
        );
        rt.block_on(async {
            drop(active_op);
        });
    }

    // `BrokenIdle` contention: recheck bounds after acquiring `mars.multiplexer`
    // before mutating `BrokenIdle` to `BrokenUnrecoverable` (`allow_recovery = false`)
    // or returning the W1-5 recovery error (`allow_recovery = true`).
    for allow_recovery in [false, true] {
        for bound_kind in ["cancel", "deadline"] {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            let (mars, deadline) = rt.block_on(async {
                let (mars, server) = recoverable_mars();
                let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
                drop(server);
                driver_ended(&mux).await;
                assert!(mars.awaits_recovery() && !mars.is_dead());
                let deadline = (bound_kind == "deadline")
                    .then(|| tokio::time::Instant::now() + Duration::from_millis(20));
                (mars, deadline)
            });

            let mux_guard = mars.multiplexer.lock().unwrap();
            let cancel = CancelHandle::new();
            let child_cancel = cancel.child_handle();
            let mars_w = Arc::clone(&mars);
            let handle = rt.handle().clone();
            let worker = std::thread::spawn(move || {
                handle.block_on(async {
                    mars_w
                        .admit_request_until(
                            None,
                            allow_recovery,
                            deadline,
                            (bound_kind == "cancel").then_some(&child_cancel),
                        )
                        .await
                })
            });

            let dl = std::time::Instant::now() + Duration::from_secs(5);
            while !mars.lifecycle.is_locked_for_test() {
                assert!(
                    std::time::Instant::now() < dl,
                    "BrokenIdle({allow_recovery}/{bound_kind})"
                );
                std::thread::yield_now();
            }
            if bound_kind == "cancel" {
                cancel.cancel();
            } else {
                rt.block_on(tokio::time::advance(Duration::from_millis(25)));
            }
            drop(mux_guard);

            let res = worker.join().unwrap();
            if bound_kind == "cancel" {
                assert!(
                    matches!(res, Err(Error::OperationCancelledError(_))),
                    "BrokenIdle({allow_recovery}): cancel during multiplexer contention must fail cancelled, got {res:?}"
                );
            } else {
                assert!(
                    matches!(res, Err(Error::TimeoutError(_))),
                    "BrokenIdle({allow_recovery}): deadline expiry during multiplexer contention must time out, got {res:?}"
                );
            }
            assert!(
                mars.awaits_recovery() && !mars.is_dead(),
                "BrokenIdle({allow_recovery}/{bound_kind}): rejected admission must leave BrokenIdle unchanged"
            );
        }
    }
}

/// Regression for both `SmpDriver::drop` dirty-RX latches (`driver.rs`):
/// tearing down the runtime before the driver publishes MUST latch
/// `had_truncated_rx_on_failure()` and produce `BrokenUnrecoverable` both when
/// a partial frame sits in `io.rx` and when `SmpReadCell` is held across drop,
/// while an empty unheld `io.rx` control still reaches recoverable `BrokenIdle`.
#[test]
fn smp_driver_drop_latches_dirty_rx_for_partial_frame_and_held_cell_vs_empty_control() {
    for mode in ["partial_rx", "held_cell", "clean_empty_control"] {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, server) = rt.block_on(async {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            mars.checkin_session(net);

            if mode == "partial_rx" {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, 16, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h[..8]).await.unwrap();
                let dl = std::time::Instant::now() + Duration::from_secs(5);
                while mux.read_cell().unwrap().lock_io().rx().len() < 8 {
                    assert!(std::time::Instant::now() < dl, "{mode}");
                    tokio::task::yield_now().await;
                }
            }

            // Keep `server` open so the driver has NOT published before drop.
            assert!(!mars.is_dead() && !mars.awaits_recovery());
            (mars, mux, server)
        });

        if mode == "held_cell" {
            let cell = mux.read_cell().unwrap();
            let held = cell.try_lock_io().unwrap();
            drop(rt);
            drop(held);
            drop(cell);
        } else {
            drop(rt);
        }

        if mode == "clean_empty_control" {
            assert!(
                !mux.had_truncated_rx_on_failure() && mars.awaits_recovery() && !mars.is_dead(),
                "clean empty-io.rx driver drop must remain recoverable BrokenIdle"
            );
        } else {
            assert!(
                mux.had_truncated_rx_on_failure() && mars.is_dead() && !mars.awaits_recovery(),
                "{mode}: driver drop with partial/contended RX must produce BrokenUnrecoverable"
            );
        }
        drop(server);
    }
}

/// Regression for `is_clean_physically_dead_without_payload()` across all three
/// disposal exits (`checkin_session`, `checkin_client`, `drop(client)`):
/// disposing a clean session after a clean physical EOF (`BrokenIdle`) MUST
/// preserve `awaits_recovery()` and keep `session_recovery_disabled() == false`,
/// whereas disposing a dead session that still holds unread payload MUST
/// invalidate recovery and retire `BrokenIdle` to `BrokenUnrecoverable`.
#[tokio::test]
async fn clean_dead_session_disposal_preserves_broken_idle_while_unread_payload_retires() {
    for exit_kind in ["checkin_session", "checkin_client", "drop_client"] {
        for with_unread_payload in [false, true] {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());

            let (sid, net_opt, client_opt) = if exit_kind == "checkin_session" {
                let net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                (sid, Some(net), None)
            } else {
                let client = mars.build_session_client(None).unwrap();
                let sid = client
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                (sid, None, Some(client))
            };
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            if with_unread_payload {
                let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                assert!(mux.see_arrived().await);
            }

            // Clean physical EOF drives the idle connection (`active_requests == 0`,
            // empty `io.rx`, empty `session_cache`) to `BrokenIdle`.
            drop(server);
            driver_ended(&mux).await;
            assert!(
                mars.awaits_recovery() && !mars.is_dead() && !mars.session_recovery_disabled(),
                "{exit_kind} (unread={with_unread_payload}): precondition BrokenIdle"
            );

            let net_ref = net_opt
                .as_ref()
                .or_else(|| client_opt.as_ref().and_then(|c| c.transport.as_network()))
                .unwrap();
            assert_eq!(net_ref.smp_settlement(), SmpSettlement::Close);
            assert_eq!(
                net_ref.is_clean_physically_dead_without_payload(),
                !with_unread_payload,
                "{exit_kind} (unread={with_unread_payload}): clean-dead predicate"
            );

            match exit_kind {
                "checkin_session" => mars.checkin_session(net_opt.unwrap()),
                "checkin_client" => mars.checkin_client(client_opt.unwrap()),
                "drop_client" => drop(client_opt.unwrap()),
                _ => unreachable!(),
            }

            if with_unread_payload {
                assert!(
                    mars.is_dead() && !mars.awaits_recovery() && mars.session_recovery_disabled(),
                    "{exit_kind}: dead session with unread payload must disable recovery and retire BrokenIdle"
                );
            } else {
                assert!(
                    mars.awaits_recovery() && !mars.is_dead() && !mars.session_recovery_disabled(),
                    "{exit_kind}: clean dead session disposal must preserve BrokenIdle and recovery"
                );
            }
        }
    }
}

/// Regression for `SmpSettlement::Tail` disposal (`tail_holds_payload()`):
/// across all three disposal exits (`checkin_session`, `checkin_client`,
/// `drop_client`) with and without an open transaction:
/// - nothing after final `DONE` and a queued empty 8-byte `TabularResult` `EOM`
///   header MUST classify as `DropClean` (preserving liveness, env, recovery,
///   and open transactions);
/// - trailing `ENVCHANGE` in the same non-EOM packet, in a second queued
///   packet, or a malformed/oversized tail header MUST classify as
///   `InvalidateAndDrop` (invalidating env + disabling recovery without txn,
///   and retiring `BrokenUnrecoverable` when a transaction is open).
#[tokio::test]
async fn tail_disposal_preserves_empty_framing_tails_and_invalidates_or_retires_trailing_payload() {
    use crate::io::token_stream::ParserContext;

    for exit_kind in ["checkin_session", "checkin_client", "drop_client"] {
        for with_txn in [false, true] {
            for case in [
                "nothing_after_done",
                "empty_eom_queued",
                "empty_eom_coalesced_pending_bytes",
                "valid_4_byte_prefix",
                "split_empty_eom_across_two_frames",
                "prefix_1_byte",
                "prefix_2_bytes",
                "prefix_3_bytes",
                "envchange_same_packet",
                "envchange_second_packet",
                "envchange_coalesced_pending_bytes",
                "non_eom_empty_header_queued",
                "ninth_byte_after_empty_eom",
                "wrong_packet_type_header",
                "oversized_len_hi_partial_header",
                "oversized_len_lo_partial_header",
            ] {
                let (mars, mut server) = recoverable_mars();
                let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
                if with_txn {
                    mars.txn_state
                        .lock()
                        .unwrap()
                        .apply_envchange(
                            EnvChangeTokenSubType::BeginTransaction,
                            0,
                            0xDEAD_BEEF,
                            true,
                        )
                        .unwrap();
                }

                let (sid, mut net_opt, mut client_opt) = if exit_kind == "checkin_session" {
                    let net = mars.checkout_session().unwrap();
                    let sid = net.smp_session_for_test().sid();
                    (sid, Some(net), None)
                } else {
                    let client = mars.build_session_client(None).unwrap();
                    let sid = client
                        .transport
                        .as_network()
                        .unwrap()
                        .smp_session_for_test()
                        .sid();
                    (sid, None, Some(client))
                };
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();

                let net_mut = net_opt
                    .as_mut()
                    .or_else(|| {
                        client_opt
                            .as_mut()
                            .and_then(|c| c.transport.as_network_mut())
                    })
                    .unwrap();
                let mut req = tds_tabular_packet(b"q");
                req[0] = PacketType::SqlBatch as u8;
                net_mut.send(&req).await.unwrap();
                let (req_hdr, _) = read_peer_frame(&mut server).await;
                assert_eq!(req_hdr.flags, SmpFlags::Data);

                let mut body = tds_done_token(0x0000, 0).to_vec();
                if case == "envchange_same_packet" {
                    body.extend_from_slice(&tds_envchange_reset());
                }
                let mut first_pkt = tds_tabular_packet(&body);
                first_pkt[1] = 0x00; // non-EOM
                if case == "empty_eom_coalesced_pending_bytes" {
                    first_pkt.extend_from_slice(&tds_tabular_packet(&[]));
                } else if case == "envchange_coalesced_pending_bytes" {
                    first_pkt.extend_from_slice(&tds_tabular_packet(&tds_envchange_reset()));
                }
                let mut h1 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, first_pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h1);
                server.write_all(&h1).await.unwrap();
                server.write_all(&first_pkt).await.unwrap();

                let token = net_mut
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                assert!(matches!(token, crate::token::tokens::Tokens::Done(_)));

                let tail_frames: Vec<Vec<u8>> = match case {
                    "nothing_after_done"
                    | "envchange_same_packet"
                    | "empty_eom_coalesced_pending_bytes"
                    | "envchange_coalesced_pending_bytes" => Vec::new(),
                    "empty_eom_queued" => vec![tds_tabular_packet(&[])],
                    "valid_4_byte_prefix" => vec![vec![0x04, 0x01, 0x00, 0x08]],
                    "split_empty_eom_across_two_frames" => {
                        let eom = tds_tabular_packet(&[]);
                        vec![eom[..3].to_vec(), eom[3..].to_vec()]
                    }
                    "prefix_1_byte" => vec![vec![0x04]],
                    "prefix_2_bytes" => vec![vec![0x04, 0x01]],
                    "prefix_3_bytes" => vec![vec![0x04, 0x01, 0x00]],
                    "envchange_second_packet" => vec![tds_tabular_packet(&tds_envchange_reset())],
                    "non_eom_empty_header_queued" => {
                        let mut p = tds_tabular_packet(&[]);
                        p[1] = 0x00;
                        vec![p]
                    }
                    "ninth_byte_after_empty_eom" => {
                        let mut p = tds_tabular_packet(&[]);
                        p.push(0x00);
                        vec![p]
                    }
                    "wrong_packet_type_header" => {
                        let mut p = tds_tabular_packet(&[]);
                        p[0] = PacketType::SqlBatch as u8;
                        vec![p]
                    }
                    "oversized_len_hi_partial_header" => vec![vec![0x04, 0x01, 0x01, 0x08]],
                    "oversized_len_lo_partial_header" => vec![vec![0x04, 0x01, 0x00, 0x10]],
                    _ => unreachable!(),
                };
                for (idx, bytes) in tail_frames.iter().enumerate() {
                    let mut hf = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, bytes.len(), (idx + 2) as u32, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut hf);
                    server.write_all(&hf).await.unwrap();
                    server.write_all(bytes).await.unwrap();
                }
                if !tail_frames.is_empty() {
                    assert!(mux.see_arrived().await);
                }

                assert_eq!(net_mut.smp_settlement(), SmpSettlement::Tail);
                let expects_payload = !matches!(
                    case,
                    "nothing_after_done"
                        | "empty_eom_queued"
                        | "empty_eom_coalesced_pending_bytes"
                        | "valid_4_byte_prefix"
                        | "split_empty_eom_across_two_frames"
                );
                if matches!(
                    case,
                    "empty_eom_queued"
                        | "empty_eom_coalesced_pending_bytes"
                        | "valid_4_byte_prefix"
                        | "split_empty_eom_across_two_frames"
                ) {
                    // Proves naive `has_unread_smp_data()` would false-positive
                    // on a queued, split, or coalesced empty EOM header.
                    assert!(net_mut.has_unread_smp_data());
                }
                assert_eq!(
                    net_mut.tail_holds_payload(),
                    expects_payload,
                    "{exit_kind}/{with_txn}/{case}: tail_holds_payload()"
                );

                match exit_kind {
                    "checkin_session" => mars.checkin_session(net_opt.unwrap()),
                    "checkin_client" => mars.checkin_client(client_opt.unwrap()),
                    "drop_client" => drop(client_opt.unwrap()),
                    _ => unreachable!(),
                }

                if !expects_payload {
                    assert!(
                        !mars.is_dead()
                            && !mars.with_env(SharedEnvState::is_uncertain)
                            && !mars.session_recovery_disabled(),
                        "{exit_kind}/{with_txn}/{case}: empty tail must DropClean"
                    );
                } else if with_txn {
                    assert!(
                        mars.is_dead()
                            && mars.with_env(SharedEnvState::is_uncertain)
                            && mars.session_recovery_disabled(),
                        "{exit_kind}/{with_txn}/{case}: non-empty tail with open txn must Retire"
                    );
                } else {
                    assert!(
                        !mars.is_dead()
                            && mars.with_env(SharedEnvState::is_uncertain)
                            && mars.session_recovery_disabled(),
                        "{exit_kind}/{with_txn}/{case}: non-empty tail without txn must InvalidateAndDrop"
                    );
                }
                drop(server);
            }
        }
    }
}

/// Regression for `build_session_client`: BOTH the fresh-client path
/// (`TdsClient::new_mars_session`) and the cached-client path
/// (`reattach_cached_mars_client`) MUST copy the shared transaction descriptor
/// into the child's `execution_context`.
#[tokio::test]
async fn build_session_client_propagates_transaction_descriptor_fresh_and_cached() {
    let (_mux, mars, mut server) = make_mars();
    mars.txn_state
        .lock()
        .unwrap()
        .apply_envchange(
            EnvChangeTokenSubType::BeginTransaction,
            0,
            0x1234_5678,
            true,
        )
        .unwrap();

    // Fresh client path (`session_cache` empty).
    let cli_fresh = mars.build_session_client(None).unwrap();
    let sid = cli_fresh
        .transport
        .as_network()
        .unwrap()
        .smp_session_for_test()
        .sid();
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut syn).await.unwrap();
    assert_eq!(
        cli_fresh.execution_context.get_transaction_descriptor(),
        0x1234_5678,
        "fresh build_session_client must copy shared transaction descriptor"
    );

    mars.checkin_client(cli_fresh);
    assert_eq!(mars.cached_session_count(), 1);

    // Cached client path (`reattach_cached_mars_client` after `prepare_for_mars_cache`
    // reset `execution_context` to descriptor 0).
    let cli_cached = mars.build_session_client(None).unwrap();
    assert_eq!(
        cli_cached
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid(),
        sid
    );
    assert_eq!(
        cli_cached.execution_context.get_transaction_descriptor(),
        0x1234_5678,
        "cached build_session_client must re-copy shared transaction descriptor"
    );
    mars.checkin_client(cli_cached);
}

/// Regression for dirty cached entries on BOTH stale pop (`checkout_cached_or_open`)
/// and full-cache eviction (`reconcile_session_disposal` `InvalidateAndDrop` and
/// `Retire` arms).
#[tokio::test(start_paused = true)]
async fn dirty_cached_entry_invalidates_or_retires_on_stale_pop_and_eviction() {
    // 1. Stale pop (`checkout_cached_or_open`): clean cached session receives an
    //    `ENVCHANGE` DATA frame while idle -> `InvalidateAndDrop` without txn,
    //    `Retire` with zero `SMUX_FIN` when an open transaction exists.
    for with_txn in [false, true] {
        let (mux, mars, mut server) = make_mars();
        if with_txn {
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(
                    EnvChangeTokenSubType::BeginTransaction,
                    0,
                    0xCAFE_1111,
                    true,
                )
                .unwrap();
        }
        let net1 = mars.checkout_session().unwrap();
        let sid1 = net1.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        mars.checkin_session(net1);
        assert_eq!(mars.cached_session_count(), 1);

        let env_pkt = tds_tabular_packet(&tds_envchange_reset());
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid1, env_pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&env_pkt).await.unwrap();
        assert!(mux.see_arrived().await);

        let res = mars.checkout_session();
        if with_txn {
            assert!(
                matches!(res, Err(Error::ConnectionClosed(_))),
                "stale pop with open txn must fail ConnectionClosed, got {res:?}"
            );
            assert!(mars.is_dead());
            assert!(mars.with_env(SharedEnvState::is_uncertain));
            assert!(mars.session_recovery_disabled());
            driver_ended(&mux).await;
            assert_no_fin_until_eof(&mut server, sid1, "stale_pop_txn").await;
        } else {
            let net2 = res.unwrap();
            assert_ne!(net2.smp_session_for_test().sid(), sid1);
            assert!(!mars.is_dead());
            assert!(mars.with_env(SharedEnvState::is_uncertain));
            assert!(mars.session_recovery_disabled());
            drop(net2);
        }
    }

    // 2. Full-cache eviction `InvalidateAndDrop` arm (with and without open txn).
    for with_txn in [false, true] {
        let (mux, mars, mut server) = growing_mars(1024);
        if with_txn {
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(
                    EnvChangeTokenSubType::BeginTransaction,
                    0,
                    0xCAFE_2222,
                    true,
                )
                .unwrap();
        }
        let ungrown: Vec<_> = (0..DEFAULT_MARS_SESSION_CACHE_CAPACITY)
            .map(|_| mux.open_session().unwrap())
            .collect();
        let oldest = ungrown[0].sid();
        let grown = mux.open_session().unwrap();
        retrieve_fast(&mut server, &grown, 1, 64).await;
        assert_eq!(grown.granted_growth(), 192);
        for session in ungrown {
            mars.checkin_session(NetworkTransport::from_smp_session(
                session,
                &test_template(),
            ));
        }
        assert_eq!(
            mars.cached_session_count(),
            DEFAULT_MARS_SESSION_CACHE_CAPACITY
        );

        let env_pkt = tds_tabular_packet(&tds_envchange_reset());
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(oldest, env_pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&env_pkt).await.unwrap();
        assert!(mux.see_arrived().await);

        mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));

        if with_txn {
            assert!(mars.is_dead());
            assert!(mars.with_env(SharedEnvState::is_uncertain));
            assert!(mars.session_recovery_disabled());
            driver_ended(&mux).await;
            assert_no_fin_until_eof(&mut server, oldest, "eviction_invalidate_txn").await;
        } else {
            assert!(!mars.is_dead() && !mux.is_dead());
            assert!(mars.with_env(SharedEnvState::is_uncertain));
            assert!(mars.session_recovery_disabled());
        }
    }

    // 3. Full-cache eviction `Retire` arm (unsettled oldest entry displaced by grown session).
    {
        let (mux, mars, mut server) = growing_mars(1024);
        let ungrown: Vec<_> = (0..DEFAULT_MARS_SESSION_CACHE_CAPACITY)
            .map(|_| mux.open_session().unwrap())
            .collect();
        let oldest = ungrown[0].sid();
        let grown = mux.open_session().unwrap();
        retrieve_fast(&mut server, &grown, 1, 64).await;
        assert_eq!(grown.granted_growth(), 192);
        for session in ungrown {
            mars.checkin_session(NetworkTransport::from_smp_session(
                session,
                &test_template(),
            ));
        }
        mars.session_cache
            .lock()
            .unwrap()
            .mark_oldest_unsettled_for_test();

        mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));

        assert!(mars.is_dead());
        assert_eq!(mars.cached_session_count(), 0);
        driver_ended(&mux).await;
        assert_no_fin_until_eof(&mut server, oldest, "eviction_retire").await;
    }
}

/// Regression for `is_clean_peer_fin_without_payload()`:
/// when the server sends a complete `EOM` response followed immediately by
/// `SMUX_FIN`, a fully read response MUST dispose cleanly (`DropClean`) while a
/// partly read response (`get_remaining_byte_count() > 0`) MUST invalidate
/// shared env and disable recovery (`InvalidateAndDrop`) across all three
/// disposal exits (`checkin_session`, `checkin_client`, `drop_client`).
#[tokio::test]
async fn peer_fin_after_eom_response_preserves_state_when_fully_read_and_invalidates_when_partly_read()
 {
    use crate::io::token_stream::ParserContext;

    for exit_kind in ["checkin_session", "checkin_client", "drop_client"] {
        for partly_read in [false, true] {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let (sid, mut net_opt, mut client_opt) = if exit_kind == "checkin_session" {
                let net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                (sid, Some(net), None)
            } else {
                let client = mars.build_session_client(None).unwrap();
                let sid = client
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                (sid, None, Some(client))
            };
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            let net_mut = net_opt
                .as_mut()
                .or_else(|| {
                    client_opt
                        .as_mut()
                        .and_then(|c| c.transport.as_network_mut())
                })
                .unwrap();
            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            net_mut.send(&req).await.unwrap();
            let (req_hdr, _) = read_peer_frame(&mut server).await;
            assert_eq!(req_hdr.flags, SmpFlags::Data);

            // Server sends a complete EOM response containing two DONE tokens
            // followed immediately by `SMUX_FIN`.
            let mut body = tds_done_token(0x0001, 0).to_vec(); // DONE_MORE
            body.extend_from_slice(&tds_done_token(0x0000, 0)); // final DONE
            let resp_pkt = tds_tabular_packet(&body);
            let mut h_data = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, resp_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h_data);
            let mut h_fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut h_fin);
            server.write_all(&h_data).await.unwrap();
            server.write_all(&resp_pkt).await.unwrap();
            server.write_all(&h_fin).await.unwrap();
            assert!(mux.see_arrived().await);

            if partly_read {
                // Reading 1 byte frames the EOM packet (`response_owed = false`,
                // `!smp_request_may_be_active()`), leaving unread payload bytes.
                let _ = TdsPacketReader::read_byte(net_mut).await.unwrap();
                assert_eq!(net_mut.smp_settlement(), SmpSettlement::Close);
                assert!(!net_mut.is_clean_peer_fin_without_payload());
            } else {
                let t1 = net_mut
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                let t2 = net_mut
                    .receive_token(&ParserContext::None(()), None, None)
                    .await
                    .unwrap();
                assert!(matches!(t1, crate::token::tokens::Tokens::Done(_)));
                assert!(matches!(t2, crate::token::tokens::Tokens::Done(_)));
                assert_eq!(net_mut.smp_settlement(), SmpSettlement::Ended);
                assert!(net_mut.is_clean_peer_fin_without_payload());
            }

            match exit_kind {
                "checkin_session" => mars.checkin_session(net_opt.unwrap()),
                "checkin_client" => mars.checkin_client(client_opt.unwrap()),
                "drop_client" => drop(client_opt.unwrap()),
                _ => unreachable!(),
            }

            assert!(
                !mars.is_dead() && !mux.is_dead(),
                "{exit_kind}/{partly_read}"
            );
            if partly_read {
                assert!(
                    mars.with_env(SharedEnvState::is_uncertain) && mars.session_recovery_disabled(),
                    "{exit_kind}: partly read EOM + peer FIN must InvalidateAndDrop"
                );
            } else {
                assert!(
                    !mars.with_env(SharedEnvState::is_uncertain)
                        && !mars.session_recovery_disabled(),
                    "{exit_kind}: fully read EOM + peer FIN must DropClean"
                );
            }
            drop(server);
        }
    }
}

/// Regression for `invalidate_skipped_response_locked` when a live
/// `internal_txn` lease is held before `BEGIN` updates `txn_state`
/// (`descriptor == 0`): `Discard`, payload-bearing `Tail`, and dirty cached
/// session stale-pop disposal MUST retire the connection with zero `SMUX_FIN`,
/// while releasing the lease restores non-retiring invalidation.
#[tokio::test]
async fn internal_txn_lease_with_zero_descriptor_retires_without_fin_on_invalidation_disposal() {
    use crate::io::token_stream::ParserContext;

    // 1. `SmpSettlement::Discard` via both `drop(client)` and `checkin_client(client)`
    //    with a live `internal_txn` lease and zero transaction descriptor, plus a
    //    dropped-lease control.
    for (via_checkin, hold_lease) in [(false, true), (true, true), (false, false)] {
        let (mux, mars, mut server) = make_mars();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let lease = mars.claim_internal_transaction(1).unwrap();
        assert_eq!(mars.current_transaction_descriptor(), 0);
        let _keep_alive = hold_lease.then_some(lease);

        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut tokens = tds_done_token(0x0011, 1).to_vec();
        tokens.extend_from_slice(&tds_done_token(0x0000, 0));
        let pkt = tds_tabular_packet(&tokens);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        assert!(mux.see_arrived().await);
        let _ = TdsPacketReader::read_byte(client.transport.as_network_mut().unwrap())
            .await
            .unwrap();
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            SmpSettlement::Discard
        );

        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        drop(op);

        assert!(mars.with_env(SharedEnvState::is_uncertain));
        assert!(mars.session_recovery_disabled());
        if hold_lease {
            assert!(
                mars.is_dead(),
                "Discard via_checkin={via_checkin} with live internal_txn lease must retire"
            );
            driver_ended(&mux).await;
            assert_no_fin_until_eof(&mut server, sid, "internal_txn_discard").await;
        } else {
            assert!(
                !mars.is_dead(),
                "Discard after dropping internal_txn lease must not retire"
            );
            let hdr = next_fin_or_data(&mut server).await;
            assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Fin, sid));
        }
    }

    // 2. Payload-bearing `SmpSettlement::Tail` via `checkin_session` while a
    //    zero-descriptor `internal_txn` lease is held retires with zero `SMUX_FIN`.
    {
        let (mux, mars, mut server) = make_mars();
        let _lease = mars.claim_internal_transaction(0).unwrap();
        assert_eq!(mars.current_transaction_descriptor(), 0);

        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let (req_hdr, _) = read_peer_frame(&mut server).await;
        assert_eq!(req_hdr.flags, SmpFlags::Data);

        let mut body = tds_done_token(0x0000, 0).to_vec();
        body.extend_from_slice(&tds_envchange_reset());
        let mut first_pkt = tds_tabular_packet(&body);
        first_pkt[1] = 0x00; // non-EOM
        let mut h1 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, first_pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h1);
        server.write_all(&h1).await.unwrap();
        server.write_all(&first_pkt).await.unwrap();

        let token = net
            .receive_token(&ParserContext::None(()), None, None)
            .await
            .unwrap();
        assert!(matches!(token, crate::token::tokens::Tokens::Done(_)));
        assert_eq!(net.smp_settlement(), SmpSettlement::Tail);

        mars.checkin_session(net);
        assert!(
            mars.is_dead(),
            "payload-bearing Tail with live internal_txn lease must retire"
        );
        driver_ended(&mux).await;
        assert_no_fin_until_eof(&mut server, sid, "internal_txn_tail").await;
    }

    // 3. Dirty cached session stale pop (`checkout_session`) while a
    //    zero-descriptor `internal_txn` lease is held fails `ConnectionClosed`
    //    and retires with zero `SMUX_FIN`.
    {
        let (mux, mars, mut server) = make_mars();
        let net1 = mars.checkout_session().unwrap();
        let sid1 = net1.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        mars.checkin_session(net1);
        assert_eq!(mars.cached_session_count(), 1);

        let _lease = mars.claim_internal_transaction(0).unwrap();
        assert_eq!(mars.current_transaction_descriptor(), 0);

        let env_pkt = tds_tabular_packet(&tds_envchange_reset());
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid1, env_pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        let frame = [h.as_slice(), &env_pkt].concat();
        server.write_all(&frame).await.unwrap();
        assert!(mux.see_arrived().await);

        let res = mars.checkout_session();
        assert!(
            matches!(res, Err(Error::ConnectionClosed(_))),
            "stale pop with live internal_txn lease must fail ConnectionClosed, got {res:?}"
        );
        assert!(mars.is_dead());
        driver_ended(&mux).await;
        assert_no_fin_until_eof(&mut server, sid1, "internal_txn_stale_pop").await;
    }
}

/// Regression for a dispatched `RESETCONNECTION` carrier whose EOM reply fails
/// to parse before the first token promotes `ResetAckState::Armed` to
/// `AwaitingAck`: both `drop(client)` and `checkin_client(client)` MUST
/// classify as `Retire` and abort the multiplexer before dropping transport
/// (emitting zero `SMUX_FIN` before `ResetCarrierGuard::drop` runs), while
/// undispatched, refused-unstamped, and acknowledged carriers preserve caching
/// and re-arming.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatched_reset_carrier_first_token_parse_failure_retires_without_fin_while_undispatched_and_refused_rearm()
 {
    // 1. First-token parse failure (`0x7F` unknown token + `DONE` EOM) after
    //    real `TdsClient::execute` dispatches `RESETCONNECTION`: both `drop`
    //    and `checkin_client` MUST retire immediately with zero `SMUX_FIN`.
    for via_checkin in [false, true] {
        let (mux, mars, mut server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();

        let mut bad_body = vec![0x7Fu8];
        bad_body.extend_from_slice(&tds_done_token(0x0000, 0));
        let bad_pkt = tds_tabular_packet(&bad_body);
        let server_task = tokio::spawn(async move {
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let (hdr, payload) = read_peer_frame(&mut server).await;
            assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Data, sid));
            assert_ne!(
                payload[1] & (PacketStatusFlags::ResetConnection as u8),
                0,
                "carrier batch must carry RESETCONNECTION bit"
            );
            let mut rh = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, bad_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut rh);
            let frame = [rh.as_slice(), &bad_pkt].concat();
            server.write_all(&frame).await.unwrap();
            server
        });

        let exec_res = client.execute("SELECT 1".to_string(), ()).await;
        let mut server = server_task.await.unwrap();
        assert!(
            exec_res.is_err(),
            "unknown first token 0x7F must fail execute"
        );
        assert!(
            client.reset_pending(),
            "reset remains Armed when first token fails to parse"
        );
        assert_eq!(
            client.classify_for_mars_disposition(),
            MarsSessionDisposition::Retire,
            "via_checkin={via_checkin}: dispatched Armed carrier on first-token parse failure must Retire"
        );

        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        assert!(
            mars.is_dead(),
            "via_checkin={via_checkin}: disposal must retire BEFORE ResetCarrierGuard drops"
        );
        driver_ended(&mux).await;
        assert_no_fin_until_eof(&mut server, sid, "first_token_parse_failure").await;
        drop(op);
    }

    // 2. Undispatched armed carrier stays `Cacheable` and re-arms on `op` drop.
    {
        let (_mux, mars, mut server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let client = mars.build_admitted_client(&op).unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        assert_eq!(
            client.classify_for_mars_disposition(),
            MarsSessionDisposition::Cacheable
        );
        mars.checkin_client(client);
        assert_eq!(mars.cached_session_count(), 1);
        assert!(!mars.is_dead());
        drop(op);
        assert!(!mars.is_dead());
        assert!(mars.reset_pending());
    }

    // 3. Refused-unstamped armed carrier (`was_refused_unstamped() == true`)
    //    MUST NOT retire on `drop` or `checkin_client` and MUST re-arm on `op` drop.
    for via_checkin in [false, true] {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let busy = vec![0xB7; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut bh = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut bh).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        req[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let fut = client.transport.as_writer().send(&req);
            tokio::pin!(fut);
            assert!(futures::poll!(&mut fut).is_pending());
        }

        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(carrier_sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();

        let mut d = vec![0u8; busy.len()];
        server.read_exact(&mut d).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync");
                    break;
                }
            }
        });
        sync_res.unwrap();

        assert_ne!(
            client.classify_for_mars_disposition(),
            MarsSessionDisposition::Retire,
            "via_checkin={via_checkin}: confirmed unstamped refusal must not Retire"
        );
        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        assert!(!mars.is_dead());
        drop(op);
        assert!(!mars.is_dead());
        assert!(mars.reset_pending());
        drop(blocker);
    }

    // 4. Acknowledged carrier (`ENVCHANGE 18` ResetConnection + `DONE` EOM)
    //    caches cleanly without retiring.
    {
        let (_mux, mars, mut server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();

        let mut ok_body = tds_envchange_reset().to_vec();
        ok_body.extend_from_slice(&tds_done_token(0x0000, 0));
        let ok_pkt = tds_tabular_packet(&ok_body);
        let server_task = tokio::spawn(async move {
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let (hdr, _) = read_peer_frame(&mut server).await;
            assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Data, sid));
            let mut rh = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, ok_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut rh);
            let frame = [rh.as_slice(), &ok_pkt].concat();
            server.write_all(&frame).await.unwrap();
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        client.close_query().await.unwrap();
        let _server = server_task.await.unwrap();
        assert!(client.mars_reset_was_acknowledged());
        settle_carrier_guard(&mut client, &mut op.reset_guard);
        assert_eq!(
            client.classify_for_mars_disposition(),
            MarsSessionDisposition::Cacheable
        );
        mars.checkin_client(client);
        drop(op);
        assert_eq!(mars.cached_session_count(), 1);
        assert!(!mars.is_dead());
        assert!(!mars.reset_pending());
    }

    // 5. Empty EOM reply after dispatching `RESETCONNECTION` (no tokens,
    //    `SmpSettlement::Clean`, still `Armed`): MUST retire without caching
    //    or emitting `SMUX_FIN` across both `drop` and `checkin_client`.
    for via_checkin in [false, true] {
        let (mux, mars, mut server) = make_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();

        let empty_pkt = tds_tabular_packet(&[]);
        let server_task = tokio::spawn(async move {
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let (hdr, payload) = read_peer_frame(&mut server).await;
            assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Data, sid));
            assert_ne!(payload[1] & (PacketStatusFlags::ResetConnection as u8), 0);
            let mut rh = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, empty_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut rh);
            let frame = [rh.as_slice(), &empty_pkt].concat();
            server.write_all(&frame).await.unwrap();
            server
        });

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        req[1] |= PacketStatusFlags::ResetConnection as u8;
        client.transport.as_writer().send(&req).await.unwrap();
        let mut server = server_task.await.unwrap();
        assert!(mux.see_arrived().await);
        // Frame the empty EOM packet so transport settles as `SmpSettlement::Clean`
        // while client `reset_state` remains `Armed` (0 tokens parsed).
        {
            let read_fut = TdsPacketReader::read_byte(client.transport.as_network_mut().unwrap());
            tokio::pin!(read_fut);
            assert!(futures::poll!(&mut read_fut).is_pending());
        }
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            SmpSettlement::Clean
        );
        assert!(client.reset_pending());
        assert_eq!(
            client.classify_for_mars_disposition(),
            MarsSessionDisposition::Retire
        );
        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        assert!(mars.is_dead());
        assert_eq!(mars.cached_session_count(), 0);
        driver_ended(&mux).await;
        assert_no_fin_until_eof(&mut server, sid, "empty_eom_reset_carrier").await;
        drop(op);
    }
}
