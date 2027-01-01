// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::io::packet_writer::TdsPacketWriter;

async fn read_peer_frame(server: &mut tokio::io::DuplexStream) -> (SmpHeader, Vec<u8>) {
    use tokio::io::AsyncReadExt;
    let mut raw = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut raw).await.unwrap();
    let hdr = SmpHeader::decode(&raw).unwrap();
    let mut payload = vec![0u8; hdr.payload_len()];
    if !payload.is_empty() {
        server.read_exact(&mut payload).await.unwrap();
    }
    (hdr, payload)
}

#[tokio::test]
async fn debug_and_observability_accessors_report_live_state() {
    let (client_stream, _server) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let mut tmpl = test_template();
    tmpl.server_spid = 77;
    let mut rec = RecoveryContext::new();
    rec.session_recovery_negotiated = true;
    rec.client_context = Some(Box::new(ClientContext {
        connect_retry_count: 2,
        ..Default::default()
    }));
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        tmpl,
        &create_test_negotiated_settings_internal(),
        rec,
    );

    assert_eq!(mars.template().server_spid, 77);
    assert_eq!(mars.current_generation(), 1);
    assert!(!mars.is_dead());
    assert!(!mars.awaits_recovery());
    assert!(!mars.reset_pending());
    assert_eq!(mars.active_request_count(), 0);
    assert_eq!(mars.cached_session_count(), 0);
    assert_eq!(mars.window_growths(), 0);
    assert!(!mars.session_recovery_disabled());
    assert_eq!(mars.current_transaction_descriptor(), 0);

    let dbg = format!("{mars:?}");
    assert!(dbg.contains("MarsConnection"), "{dbg}");
    assert!(dbg.contains("cached_sessions: 0"), "{dbg}");

    assert_eq!(mars.unparsed_settlements(), MarsSettlementCounts::default());
    *mars.unparsed_settlements.lock().unwrap() = MarsSettlementCounts {
        tails: 1,
        withdrawals: 2,
        attentions: 1,
    };
    assert_eq!(
        mars.unparsed_settlements(),
        MarsSettlementCounts {
            tails: 1,
            withdrawals: 2,
            attentions: 1,
        }
    );

    // `abort_transport` triggers physical failure hook -> BrokenIdle.
    mars.abort_transport();
    driver_ended(&mux).await;
    assert!(mars.awaits_recovery());
    assert!(!mars.is_dead());
    assert_eq!(mars.active_request_count(), 0);
}

#[tokio::test]
async fn lifecycle_active_failure_never_enters_broken_idle() {
    let (mars, _server) = recoverable_mars();
    let op = mars.admit_request(None, true, None, None).await.unwrap();
    assert!(format!("{:?}", op.token).contains("ActiveRequestToken"));
    assert_eq!(mars.active_request_count(), 1);

    mars.on_physical_transport_failure(&|| false);
    assert_eq!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::BrokenUnrecoverable
    );
    drop(op);
    assert_eq!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::BrokenUnrecoverable
    );
    assert!(mars.is_dead());
    assert!(!mars.awaits_recovery());
}

#[tokio::test]
async fn lifecycle_idle_failure_checks_every_recovery_eligibility_guard() {
    // Positive controls: Idle and Armed resets both enter BrokenIdle and clear cache.
    for armed_reset in [false, true] {
        let (mars, _server) = recoverable_mars();
        let net = mars.checkout_session().unwrap();
        mars.checkin_session(net);
        assert_eq!(mars.cached_session_count(), 1);
        if armed_reset {
            mars.try_prepare_reset(false).unwrap();
        }
        let expected_gen = mars.current_generation();
        mars.on_physical_transport_failure(&|| false);
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenIdle {
                generation: expected_gen
            },
            "armed_reset={armed_reset}"
        );
        assert!(mars.awaits_recovery(), "armed_reset={armed_reset}");
        assert!(!mars.is_dead(), "armed_reset={armed_reset}");
        assert_eq!(mars.cached_session_count(), 0, "armed_reset={armed_reset}");

        // A second physical failure while already BrokenIdle fails closed.
        mars.on_physical_transport_failure(&|| false);
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable,
            "armed_reset={armed_reset}: second failure"
        );
        assert!(mars.is_dead());
    }

    // Negative controls: tripping any single guard forces BrokenUnrecoverable.
    let reject_cases = [
        "reset_in_flight",
        "active_txn",
        "retry_count_zero",
        "no_login_context",
        "not_negotiated",
        "validation_failed",
        "master_recovery_disabled",
        "retired",
    ];
    for case in reject_cases {
        let (client_stream, _server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = case != "not_negotiated";
        rec.validation_failed = case == "validation_failed";
        rec.session_state_table.master_recovery_disabled = case == "master_recovery_disabled";
        rec.client_context = if case == "no_login_context" {
            None
        } else {
            Some(Box::new(ClientContext {
                connect_retry_count: if case == "retry_count_zero" { 0 } else { 1 },
                ..Default::default()
            }))
        };
        let mars = MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        if case == "active_txn" {
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x99, true)
                .unwrap();
        }
        if case == "reset_in_flight" {
            *mars.lifecycle.lock() = ConnectionLifecycleState::Live {
                active_requests: 0,
                reset: ResetPhase::InFlight(ResetConnectionMode::Reset),
                generation: 1,
            };
        }

        mars.on_physical_transport_failure(&|| case == "retired");
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable,
            "{case}: must enter BrokenUnrecoverable"
        );
        assert!(mars.is_dead(), "{case}");
    }

    // Recovering and BrokenUnrecoverable ignore physical-failure callbacks.
    {
        let (mars, _server) = recoverable_mars();
        *mars.lifecycle.lock() = ConnectionLifecycleState::Recovering { generation: 4 };
        mars.on_physical_transport_failure(&|| true);
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::Recovering { generation: 4 }
        );
        mars.mark_unrecoverable();
        mars.on_physical_transport_failure(&|| false);
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable
        );
    }
}

#[tokio::test]
async fn published_generation_tracks_lifecycle_transitions() {
    let (mars, _server) = recoverable_mars();
    let published = |mars: &MarsConnection| (mars.current_generation(), mars.is_dead());

    assert_eq!(published(&mars), (1, false));
    assert_eq!(mars.try_revoke_if_idle().unwrap(), 2);
    assert_eq!(published(&mars), (2, false));

    let op = mars.admit_request(None, true, None, None).await.unwrap();
    assert_eq!(op.generation, 2);
    drop(op);

    mars.on_physical_transport_failure(&|| false);
    assert_eq!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::BrokenIdle { generation: 2 }
    );
    assert_eq!(published(&mars), (2, false));
    assert_eq!(mars.try_revoke_if_idle().unwrap(), 3);
    assert_eq!(published(&mars), (3, false));

    mars.mark_unrecoverable();
    assert_eq!(published(&mars), (0, true));
}

#[tokio::test]
async fn physical_failure_evaluates_txn_and_recovery_eligibility_under_lifecycle_lock() {
    // 1. Concurrent BEGIN completion + last admission release racing failure.
    {
        let (mars, _server) = recoverable_mars();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let lc = mars.lifecycle.lock();
        let mars_t = Arc::clone(&mars);
        let fail_thread = std::thread::spawn(move || {
            mars_t.on_physical_transport_failure(&|| false);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mars.lifecycle.waiting_count_for_test() < 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "failure thread must reach lifecycle lock before state change"
            );
            std::thread::yield_now();
        }

        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xABCD, true)
            .unwrap();
        let mut lc = lc;
        if let ConnectionLifecycleState::Live {
            active_requests, ..
        } = &mut *lc
        {
            *active_requests = 0;
        }
        drop(lc);
        fail_thread.join().unwrap();
        std::mem::forget(op);

        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable
        );
        assert!(mars.is_dead());
    }

    // 2. Concurrent SESSIONSTATE recovery-disable + last admission release.
    {
        let (mars, _server) = recoverable_mars();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let lc = mars.lifecycle.lock();
        let mars_t = Arc::clone(&mars);
        let fail_thread = std::thread::spawn(move || {
            mars_t.on_physical_transport_failure(&|| false);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mars.lifecycle.waiting_count_for_test() < 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "failure thread must reach lifecycle lock before state change"
            );
            std::thread::yield_now();
        }

        mars.shared_recovery
            .lock()
            .unwrap()
            .session_state_table
            .master_recovery_disabled = true;
        let mut lc = lc;
        if let ConnectionLifecycleState::Live {
            active_requests, ..
        } = &mut *lc
        {
            *active_requests = 0;
        }
        drop(lc);
        fail_thread.join().unwrap();
        std::mem::forget(op);

        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable
        );
        assert!(mars.is_dead());
    }

    // 3. Positive control: genuinely idle connection enters BrokenIdle.
    {
        let (mars, _server) = recoverable_mars();
        mars.on_physical_transport_failure(&|| false);
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenIdle { generation: 1 }
        );
        assert!(!mars.is_dead());
    }
}

#[tokio::test]
async fn a_failure_asks_whether_the_connection_was_retired_under_the_lifecycle_lock() {
    let (mars, _server) = recoverable_mars();
    let asked_under_lock = std::cell::Cell::new(None);
    mars.on_physical_transport_failure(&|| {
        asked_under_lock.set(Some(mars.lifecycle.try_lock_state_is_contended()));
        true
    });
    assert_eq!(asked_under_lock.get(), Some(true));
    assert_eq!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::BrokenUnrecoverable
    );
}

#[tokio::test]
async fn a_failure_published_before_activation_leaves_the_connection_broken_idle() {
    let (client_stream, server_stream) = duplex(1024);
    drop(server_stream);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    driver_ended(&mux).await;
    let mut rec = RecoveryContext::new();
    rec.session_recovery_negotiated = true;
    rec.client_context = Some(Box::new(ClientContext {
        connect_retry_count: 1,
        ..Default::default()
    }));
    let mars = MarsConnection::new(
        mux,
        test_template(),
        &create_test_negotiated_settings_internal(),
        rec,
    );
    assert_eq!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::BrokenIdle { generation: 1 }
    );
    assert!(mars.awaits_recovery());
}

#[tokio::test]
async fn try_revoke_if_idle_and_try_prepare_reset_enforce_quiescence_and_mode_precedence() {
    let (mars, _server) = recoverable_mars();

    // Active request blocks both revoke and prepare_reset.
    let op = mars.admit_request(None, true, None, None).await.unwrap();
    assert!(matches!(
        mars.try_revoke_if_idle(),
        Err(Error::UsageError(m)) if m.contains("1 request(s)")
    ));
    assert!(matches!(
        mars.try_prepare_reset(false),
        Err(Error::UsageError(m)) if m.contains("1 request(s)")
    ));
    drop(op);

    // Seed transaction, prepared state, env mutation, and session-state recovery flag.
    mars.txn_state
        .lock()
        .unwrap()
        .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55, true)
        .unwrap();
    mars.shared_prepared
        .lock()
        .unwrap()
        .prepared_handles
        .insert(StatementId::from_raw_for_test(1), 42);
    {
        let mut batch = create_test_negotiated_settings_internal();
        batch.database = "otherdb".to_string();
        let mut fields = EnvFields::default();
        fields.mark(EnvChangeTokenSubType::Database);
        let mut env = mars.shared_env.lock().unwrap();
        env.begin_batch_mutation();
        env.commit_batch_mutation(fields, &batch, true);
    }

    // preserve_transaction = true keeps txn descriptor, clears prepared/env, arms ResetSkipTran.
    let g2 = mars.try_prepare_reset(true).unwrap();
    assert_eq!(g2, 2);
    assert!(mars.reset_pending());
    assert_eq!(mars.current_transaction_descriptor(), 0x55);
    assert!(
        mars.shared_prepared
            .lock()
            .unwrap()
            .prepared_handles
            .is_empty()
    );
    assert_eq!(mars.with_env(|e| e.database().to_string()), "master");
    assert!(!mars.with_env(SharedEnvState::is_uncertain));
    assert_eq!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::Live {
            active_requests: 0,
            reset: ResetPhase::Armed(ResetConnectionMode::ResetSkipTran),
            generation: 2,
        }
    );

    // Upgrading Armed(ResetSkipTran) -> try_prepare_reset(false) clears txn and arms Reset.
    let g3 = mars.try_prepare_reset(false).unwrap();
    assert_eq!(g3, 3);
    assert_eq!(mars.current_transaction_descriptor(), 0);
    assert_eq!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::Live {
            active_requests: 0,
            reset: ResetPhase::Armed(ResetConnectionMode::Reset),
            generation: 3,
        }
    );

    // Regression: calling try_prepare_reset(true) AFTER Armed(Reset) must NOT downgrade
    // to ResetSkipTran (client already cleared txn descriptor on the earlier full reset).
    let g4 = mars.try_prepare_reset(true).unwrap();
    assert_eq!(g4, 4);
    assert_eq!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::Live {
            active_requests: 0,
            reset: ResetPhase::Armed(ResetConnectionMode::Reset),
            generation: 4,
        }
    );

    // Reset in flight blocks both revoke and prepare_reset even when active_requests == 0.
    let AdmittedMarsOp {
        mut reset_guard,
        token,
        ..
    } = mars.admit_request(None, true, None, None).await.unwrap();
    drop(token);
    assert!(mars.reset_pending());
    assert!(matches!(
        mars.try_revoke_if_idle(),
        Err(Error::UsageError(m)) if m.contains("in flight")
    ));
    assert!(matches!(
        mars.try_prepare_reset(false),
        Err(Error::UsageError(m)) if m.contains("in flight")
    ));
    reset_guard.as_mut().unwrap().mark_acknowledged();
    drop(reset_guard);
    assert!(!mars.reset_pending());

    // Generation wrapping skips 0 (0 is reserved for BrokenUnrecoverable).
    *mars.lifecycle.lock() = ConnectionLifecycleState::Live {
        active_requests: 0,
        reset: ResetPhase::Idle,
        generation: u64::MAX,
    };
    assert_eq!(mars.try_revoke_if_idle().unwrap(), 1);
    *mars.lifecycle.lock() = ConnectionLifecycleState::BrokenIdle {
        generation: u64::MAX,
    };
    assert_eq!(mars.try_prepare_reset(false).unwrap(), 1);
    assert_eq!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::BrokenIdle { generation: 1 }
    );

    // Recovering rejects both with UsageError.
    *mars.lifecycle.lock() = ConnectionLifecycleState::Recovering { generation: 1 };
    assert!(matches!(
        mars.try_revoke_if_idle(),
        Err(Error::UsageError(m)) if m.contains("recovery")
    ));
    assert!(matches!(
        mars.try_prepare_reset(false),
        Err(Error::UsageError(m)) if m.contains("recovery")
    ));

    // BrokenUnrecoverable rejects both with ConnectionClosed.
    mars.mark_unrecoverable();
    assert!(matches!(
        mars.try_revoke_if_idle(),
        Err(Error::ConnectionClosed(_))
    ));
    assert!(matches!(
        mars.try_prepare_reset(false),
        Err(Error::ConnectionClosed(_))
    ));
}

#[tokio::test]
async fn reset_publishes_its_generation_after_its_invalidations() {
    for broken in [false, true] {
        let (mars, _server) = recoverable_mars();
        if broken {
            mars.on_physical_transport_failure(&|| false);
        }
        let before = mars.current_generation();
        let env = mars.shared_env.lock().unwrap();
        let resetting = std::thread::spawn({
            let mars = Arc::clone(&mars);
            move || mars.try_prepare_reset(false)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !mars.lifecycle.try_lock_state_is_contended() {
            assert!(
                std::time::Instant::now() < deadline,
                "the reset never began"
            );
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(mars.current_generation(), before, "broken: {broken}");
        drop(env);
        assert_eq!(resetting.join().unwrap().unwrap(), before + 1);
        assert_eq!(mars.current_generation(), before + 1);
    }
}

#[tokio::test]
async fn claim_and_check_internal_transaction_enforce_exclusivity_and_lifecycle() {
    let (mars, _server) = recoverable_mars();

    // Idle connection: own=0 succeeds, own=1 fails (exceeds active_requests=0).
    assert!(matches!(
        mars.claim_internal_transaction(1),
        Err(Error::UsageError(_))
    ));
    let claim = mars.claim_internal_transaction(0).unwrap();
    let owner_weak = Arc::downgrade(&claim);
    assert!(mars.check_internal_transaction(&owner_weak).is_ok());
    assert!(matches!(
        mars.check_internal_transaction(&Weak::new()),
        Err(Error::UsageError(m)) if m.contains("internal transaction is open")
    ));
    // Duplicate claim while held is refused.
    assert!(matches!(
        mars.claim_internal_transaction(0),
        Err(Error::UsageError(_))
    ));
    drop(claim);
    assert!(mars.check_internal_transaction(&Weak::new()).is_ok());

    // Sole admitted reset carrier (active=1, InFlight, own=1) CAN claim,
    // while non-carrier (own=0) CANNOT claim during InFlight — even once
    // active_requests == 0 while the reset guard is still unsettled.
    mars.try_prepare_reset(true).unwrap();
    let AdmittedMarsOp {
        mut reset_guard,
        token,
        ..
    } = mars.admit_request(None, true, None, None).await.unwrap();
    assert!(matches!(
        mars.claim_internal_transaction(0),
        Err(Error::UsageError(_))
    ));
    assert!(matches!(
        mars.claim_internal_transaction(2),
        Err(Error::UsageError(_))
    ));
    let carrier_claim = mars.claim_internal_transaction(1).unwrap();
    let carrier_owner = Arc::downgrade(&carrier_claim);
    // Caller-side pre-dispatch gate: owner is allowed while non-owner siblings
    // (even if admitted later) are refused by `check_internal_transaction`.
    assert!(mars.check_internal_transaction(&carrier_owner).is_ok());
    assert!(matches!(
        mars.check_internal_transaction(&Weak::new()),
        Err(Error::UsageError(m)) if m.contains("internal transaction is open")
    ));
    drop(carrier_claim);
    drop(token);
    assert_eq!(mars.active_request_count(), 0);
    assert!(matches!(
        mars.claim_internal_transaction(0),
        Err(Error::UsageError(m)) if m.contains("in-flight connection reset")
    ));
    reset_guard.as_mut().unwrap().mark_acknowledged();
    drop(reset_guard);

    // While a claim is held, `admit_request` itself does not check ownership;
    // callers enforce exclusivity via `check_internal_transaction`.
    let held_claim = mars.claim_internal_transaction(0).unwrap();
    let held_owner = Arc::downgrade(&held_claim);
    let sibling_admitted = mars.admit_request(None, true, None, None).await.unwrap();
    assert!(mars.check_internal_transaction(&held_owner).is_ok());
    assert!(matches!(
        mars.check_internal_transaction(&Weak::new()),
        Err(Error::UsageError(m)) if m.contains("internal transaction is open")
    ));
    drop(sibling_admitted);
    drop(held_claim);

    // Two concurrent active requests refuse a single-session claim (own=1).
    let a = mars.admit_request(None, true, None, None).await.unwrap();
    let b = mars.admit_request(None, true, None, None).await.unwrap();
    assert!(matches!(
        mars.claim_internal_transaction(1),
        Err(Error::UsageError(_))
    ));
    drop(b);
    let solo_claim = mars.claim_internal_transaction(1).unwrap();
    drop(solo_claim);
    drop(a);

    // BrokenIdle allows own=0 (primary before recovery) and rejects own=1.
    mars.on_physical_transport_failure(&|| false);
    assert!(matches!(
        mars.claim_internal_transaction(1),
        Err(Error::UsageError(_))
    ));
    let idle_claim = mars.claim_internal_transaction(0).unwrap();
    drop(idle_claim);

    // Recovering rejects with UsageError.
    *mars.lifecycle.lock() = ConnectionLifecycleState::Recovering { generation: 2 };
    assert!(matches!(
        mars.claim_internal_transaction(0),
        Err(Error::UsageError(m)) if m.contains("recovery")
    ));

    // BrokenUnrecoverable rejects with ConnectionClosed.
    mars.mark_unrecoverable();
    assert!(matches!(
        mars.claim_internal_transaction(0),
        Err(Error::ConnectionClosed(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn wait_until_idle_wakes_on_all_transitions_and_enforces_bounds() {
    async fn assert_parked(waiter: &tokio::task::JoinHandle<TdsResult<()>>) {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiter.is_finished(),
            "returned before the connection was idle"
        );
    }

    // 1. Fast-path already idle (Live Idle, Live Armed, BrokenIdle), plus
    // already-cancelled and already-expired deadline rejection even when idle.
    let (mars, _server) = recoverable_mars();
    mars.wait_until_idle(None, None).await.unwrap();

    let cancelled = CancelHandle::new();
    cancelled.cancel();
    let now = tokio::time::Instant::now();
    assert!(matches!(
        mars.wait_until_idle(Some(now), Some(&cancelled)).await,
        Err(Error::OperationCancelledError(_))
    ));
    assert!(matches!(
        mars.wait_until_idle(Some(now), None).await,
        Err(Error::TimeoutError(_))
    ));

    mars.try_prepare_reset(false).unwrap();
    mars.wait_until_idle(Some(now + Duration::from_secs(1)), None)
        .await
        .unwrap();

    // 2. Wakes when last ActiveRequestToken drops.
    let AdmittedMarsOp {
        mut reset_guard,
        token,
        ..
    } = mars.admit_request(None, true, None, None).await.unwrap();
    reset_guard.as_mut().unwrap().mark_acknowledged();
    drop(reset_guard);
    let waiter = tokio::spawn({
        let mars = Arc::clone(&mars);
        async move { mars.wait_until_idle(None, None).await }
    });
    assert_parked(&waiter).await;
    drop(token);
    waiter.await.unwrap().unwrap();

    // 3. Wakes when in-flight ResetCarrierGuard settles after token dropped.
    mars.try_prepare_reset(false).unwrap();
    let AdmittedMarsOp {
        mut reset_guard,
        token,
        ..
    } = mars.admit_request(None, true, None, None).await.unwrap();
    drop(token);
    let waiter = tokio::spawn({
        let mars = Arc::clone(&mars);
        async move { mars.wait_until_idle(None, None).await }
    });
    assert_parked(&waiter).await;
    reset_guard.as_mut().unwrap().mark_acknowledged();
    drop(reset_guard);
    waiter.await.unwrap().unwrap();

    // 4. Wakes when Recovering returns to BrokenIdle via reset_notify.
    mars.on_physical_transport_failure(&|| false);
    mars.wait_until_idle(None, None).await.unwrap();
    let generation = mars.current_generation();
    *mars.lifecycle.lock() = ConnectionLifecycleState::Recovering { generation };
    let waiter = tokio::spawn({
        let mars = Arc::clone(&mars);
        async move { mars.wait_until_idle(None, None).await }
    });
    assert_parked(&waiter).await;
    *mars.lifecycle.lock() = ConnectionLifecycleState::BrokenIdle { generation };
    mars.reset_notify.notify_waiters();
    waiter.await.unwrap().unwrap();

    // 5. Timeout and cancel while parked, and wake with ConnectionClosed on mark_unrecoverable.
    let (mars, _server) = recoverable_mars();
    let active = mars.admit_request(None, true, None, None).await.unwrap();
    let err = mars
        .wait_until_idle(
            Some(tokio::time::Instant::now() + Duration::from_millis(50)),
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::TimeoutError(_)), "{err:?}");

    let cancel = CancelHandle::new();
    let cancel_t = cancel.cancel_token.clone();
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_t.cancel();
    });
    let err = mars
        .wait_until_idle(
            Some(tokio::time::Instant::now() + Duration::from_secs(5)),
            Some(&cancel),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::OperationCancelledError(_)), "{err:?}");
    trigger.await.unwrap();

    let waiter = tokio::spawn({
        let mars = Arc::clone(&mars);
        async move { mars.wait_until_idle(None, None).await }
    });
    assert_parked(&waiter).await;
    mars.mark_unrecoverable();
    assert!(matches!(
        waiter.await.unwrap(),
        Err(Error::ConnectionClosed(_))
    ));
    drop(active);
}

#[tokio::test]
async fn reset_carrier_guard_rearms_acknowledges_withdraws_and_fails_closed() {
    // 1. Dropped BEFORE dispatch -> re-arms ResetPhase::Armed(mode) and wakes sibling.
    {
        let (mars, _server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        assert_eq!(
            op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
            Some(ResetConnectionMode::Reset)
        );
        let dbg = format!("{:?}", op.reset_guard.as_ref().unwrap());
        assert!(dbg.contains("ResetCarrierGuard"), "{dbg}");

        let sibling = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling.is_finished(), "sibling waits behind InFlight");
        drop(op);
        assert!(!mars.is_dead());
        // Sibling claims the re-armed reset!
        let mut sibling_op = tokio::time::timeout(Duration::from_secs(5), sibling)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            sibling_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
            Some(ResetConnectionMode::Reset)
        );
        sibling_op.reset_guard.as_mut().unwrap().mark_acknowledged();
        // Second mark_acknowledged is an idempotent no-op.
        sibling_op.reset_guard.as_mut().unwrap().mark_acknowledged();
        assert!(!mars.reset_pending());
        drop(sibling_op);
    }

    // 2. Dropped AFTER dispatch without ack -> fails closed (BrokenUnrecoverable).
    // Also deterministically pins `AdmittedMarsOp` field drop order (`reset_guard`
    // before `token`): holding `session_cache` pauses `mark_unrecoverable()` inside
    // `ResetCarrierGuard::drop` before `idle_notify` fires, so `idle_notify` stays
    // pending iff `token` has NOT dropped yet (swapping the two fields lets `token`
    // drop first and fire `idle_notify` prematurely, failing this assertion).
    {
        let (mars, _server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        (op.reset_guard.as_ref().unwrap().dispatched_hook())(None);

        let idle_notified = mars.idle_notify.notified();
        tokio::pin!(idle_notified);
        idle_notified.as_mut().enable();

        let cache_lock = mars.session_cache.lock().unwrap();
        let dropper = std::thread::spawn(move || drop(op));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !mars.lifecycle.try_lock_state_is_contended() {
            assert!(
                std::time::Instant::now() < deadline,
                "ResetCarrierGuard::drop never entered mark_unrecoverable"
            );
            std::thread::yield_now();
        }
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            std::future::Future::poll(idle_notified.as_mut(), &mut cx).is_pending(),
            "token must not drop (and fire idle_notify) before ResetCarrierGuard settles"
        );
        drop(cache_lock);
        dropper.join().unwrap();

        assert!(mars.is_dead());
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::BrokenUnrecoverable
        );
    }

    // 3. `release_withdrawn` after dispatch re-arms ResetPhase::Armed(mode),
    // and is a no-op if already acknowledged.
    {
        let (mars, _server) = recoverable_mars();
        mars.try_prepare_reset(true).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let guard = op.reset_guard.take().unwrap();
        (guard.dispatched_hook())(None);
        guard.release_withdrawn();
        assert!(!mars.is_dead());
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                active_requests: 1,
                reset: ResetPhase::Armed(ResetConnectionMode::ResetSkipTran),
                generation: 2,
            }
        );
        drop(op);

        // release_withdrawn after mark_acknowledged does not re-arm.
        let mut op2 = mars.admit_request(None, true, None, None).await.unwrap();
        let mut guard2 = op2.reset_guard.take().unwrap();
        (guard2.dispatched_hook())(None);
        guard2.mark_acknowledged();
        guard2.release_withdrawn();
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                active_requests: 1,
                reset: ResetPhase::Idle,
                generation: 2,
            }
        );
        drop(op2);
    }
}

/// Real wire-level carrier tests: verifies that `reset_acked` is set only by a
/// dispatched non-pre-stamp `ENVCHANGE 18` through `TdsClient`, and that
/// `reset_withdrawn` is set by a real `EOM | IGNORE` withdrawal answered with
/// `DONE_ERROR` through `TdsClient::withdraw_message` (and NOT on `DONE_SRVERROR`).
#[tokio::test]
async fn carrier_reset_ack_and_withdrawal_settle_through_real_tds_client_paths() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 1. Real dispatched RESETCONNECTION + ENVCHANGE 18 -> reset_acked = true -> Idle.
    {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();

        let peer = tokio::spawn(async move {
            // Read SYN + SQL batch DATA packet.
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let data_hdr = next_fin_or_data(&mut server).await;
            assert_eq!((data_hdr.flags, data_hdr.sid), (SmpFlags::Data, sid));
            let mut tokens = tds_envchange_reset().to_vec();
            tokens.extend_from_slice(&tds_done_token(0x0000, 0));
            let pkt = tds_tabular_packet(&tokens);
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, 8)
                .unwrap()
                .encode(&mut hdr);
            server.write_all(&hdr).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let _server = peer.await.unwrap();
        assert!(client.mars_reset_was_acknowledged());
        settle_carrier_guard(&mut client, &mut op.reset_guard);
        assert!(!mars.reset_pending());
        assert!(!mars.is_dead());
        // None guard is a safe no-op.
        let mut none_guard = None;
        settle_carrier_guard(&mut client, &mut none_guard);
        mars.checkin_client(client);
        drop(op);
    }

    // 2. Real partial-message withdrawal (`EOM | IGNORE`) answered with `DONE_ERROR`
    // sets `reset_withdrawn` and re-arms `ResetPhase::Armed(Reset)` via `settle_carrier_guard`.
    {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();

        let peer = tokio::spawn(async move {
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let p1 = next_fin_or_data(&mut server).await;
            assert_eq!((p1.flags, p1.sid), (SmpFlags::Data, sid));
            let ignore_pkt = next_fin_or_data(&mut server).await;
            assert_eq!((ignore_pkt.flags, ignore_pkt.sid), (SmpFlags::Data, sid));
            let pkt = tds_tabular_packet(&tds_done_token(0x0002, 0));
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, 8)
                .unwrap()
                .encode(&mut hdr);
            server.write_all(&hdr).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server
        });

        assert!(client.test_withdraw_partial_reset_message().await);
        let _server = peer.await.unwrap();
        assert!(!client.mars_reset_was_acknowledged());
        settle_carrier_guard(&mut client, &mut op.reset_guard);
        assert!(op.reset_guard.is_none());
        assert!(!mars.is_dead());
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                active_requests: 1,
                reset: ResetPhase::Armed(ResetConnectionMode::Reset),
                generation: 2,
            }
        );
        mars.checkin_client(client);
        drop(op);
    }

    // 3. Withdrawal answered with `DONE_SRVERROR` does NOT hand back the reset
    // (transport is retired).
    {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();

        let peer = tokio::spawn(async move {
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let _p1 = next_fin_or_data(&mut server).await;
            let _ignore = next_fin_or_data(&mut server).await;
            // DONE_SRVERROR (0x0100) | DONE_ERROR (0x0002)
            let pkt = tds_tabular_packet(&tds_done_token(0x0102, 0));
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, 8)
                .unwrap()
                .encode(&mut hdr);
            server.write_all(&hdr).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server
        });

        assert!(
            !client.test_withdraw_partial_reset_message().await,
            "DONE_SRVERROR withdrawal must fail closed"
        );
        let _server = peer.await.unwrap();
        assert!(!client.take_mars_reset_withdrawn());
        assert!(client.transport.connection_known_dead());
        assert!(mars.is_dead());
        mars.checkin_client(client);
        drop(op);
    }

    // 4. Stale `ENVCHANGE 18` arriving while reset is still `Armed` (never dispatched)
    // must NOT set `reset_acked`, and `settle_carrier_guard` must leave the carrier
    // guard unacknowledged (still `InFlight`).
    {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        // Inject an unsolicited ENVCHANGE 18 + DONE without ever sending a request
        // (client stays in `ResetAckState::Armed`, never `AwaitingAck`).
        let mut tokens = tds_envchange_reset().to_vec();
        tokens.extend_from_slice(&tds_done_token(0x0000, 0));
        let pkt = tds_tabular_packet(&tokens);
        let mut hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, 8)
            .unwrap()
            .encode(&mut hdr);
        server.write_all(&hdr).await.unwrap();
        server.write_all(&pkt).await.unwrap();

        client.drain_stream().await.unwrap();
        assert!(!client.mars_reset_was_acknowledged());
        settle_carrier_guard(&mut client, &mut op.reset_guard);
        assert!(
            matches!(
                *mars.lifecycle.lock(),
                ConnectionLifecycleState::Live {
                    reset: ResetPhase::InFlight(ResetConnectionMode::Reset),
                    ..
                }
            ),
            "un-dispatched stale ENVCHANGE 18 must not clear InFlight reset"
        );
        mars.checkin_client(client);
        drop(op);
        // Because carrier was never dispatched, dropping op re-arms `Reset`.
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                active_requests: 0,
                reset: ResetPhase::Armed(ResetConnectionMode::Reset),
                generation: 2,
            }
        );
    }
}

#[tokio::test(start_paused = true)]
async fn admit_request_until_covers_gates_bounds_unpublished_failure_and_w1_5_seam() {
    let now = tokio::time::Instant::now();

    // 1. Entry cancellation and expired deadline reject without mutating active_requests or reset.
    {
        let (mars, _server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let cancelled = CancelHandle::new();
        cancelled.cancel();
        let err = mars
            .admit_request_until(None, true, Some(now), Some(&cancelled))
            .await
            .err()
            .expect("cancelled");
        assert!(matches!(err, Error::OperationCancelledError(_)), "{err:?}");
        let err = mars
            .admit_request_until(None, true, Some(now), None)
            .await
            .err()
            .expect("expired");
        assert!(matches!(err, Error::TimeoutError(_)), "{err:?}");
        assert_eq!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                active_requests: 0,
                reset: ResetPhase::Armed(ResetConnectionMode::Reset),
                generation: 2,
            }
        );
    }

    // 2. Stale caller_generation is rejected in Live, BrokenIdle, and Recovering.
    {
        let (mars, _server) = recoverable_mars();
        assert_eq!(mars.try_revoke_if_idle().unwrap(), 2);
        let err = mars
            .admit_request_until(Some(1), true, None, None)
            .await
            .err()
            .expect("stale in Live");
        assert!(
            matches!(&err, Error::UsageError(m) if m.contains("revoked")),
            "{err:?}"
        );

        mars.on_physical_transport_failure(&|| false);
        let err = mars
            .admit_request_until(Some(1), true, None, None)
            .await
            .err()
            .expect("stale in BrokenIdle");
        assert!(
            matches!(&err, Error::UsageError(m) if m.contains("revoked")),
            "{err:?}"
        );

        *mars.lifecycle.lock() = ConnectionLifecycleState::Recovering { generation: 2 };
        let err = mars
            .admit_request_until(Some(1), true, None, None)
            .await
            .err()
            .expect("stale in Recovering");
        assert!(
            matches!(&err, Error::UsageError(m) if m.contains("revoked")),
            "{err:?}"
        );
    }

    // 3. WaitRecovery wakes once recovery finishes (Live) or fails (BrokenUnrecoverable),
    // and enforces timeout/cancel while parked.
    {
        let (mars, _server) = recoverable_mars();
        *mars.lifecycle.lock() = ConnectionLifecycleState::Recovering { generation: 1 };
        let err = mars
            .admit_request_until(
                Some(1),
                true,
                Some(tokio::time::Instant::now() + Duration::from_millis(30)),
                None,
            )
            .await
            .err()
            .expect("timeout in WaitRecovery");
        assert!(matches!(err, Error::TimeoutError(_)), "{err:?}");

        let waiting = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request_until(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!waiting.is_finished());
        *mars.lifecycle.lock() = ConnectionLifecycleState::Live {
            active_requests: 0,
            reset: ResetPhase::Idle,
            generation: 2,
        };
        mars.reset_notify.notify_waiters();
        let op = waiting.await.unwrap().unwrap();
        assert_eq!(op.generation, 2);
        drop(op);
    }

    // 4. Unpublished physical failure race: when `mux.is_dead()` is already true
    // while `lifecycle` is still `Live`, admission waits for `on_physical_transport_failure`
    // rather than incrementing `active_requests` and turning a recoverable idle failure
    // into `BrokenUnrecoverable`.
    {
        // (a) Real retired-session abort where `abort_requested` flips `mux.is_dead()`
        // before the driver task runs `mark_dead` / `on_physical_transport_failure`.
        let (mars, _server) = recoverable_mars();
        let session = mars.multiplexer.lock().unwrap().open_session().unwrap();
        session.retire_connection();
        assert!(mars.multiplexer.lock().unwrap().is_dead());
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                active_requests: 0,
                ..
            }
        ));
        let res = mars.admit_request_until(None, true, None, None).await;
        assert!(
            matches!(res, Err(Error::ConnectionClosed(_))),
            "must wait for unpublished failure instead of admitting on a dead mux: {:?}",
            res.map(|_| ())
        );
        assert!(mars.is_dead());
    }
    {
        // (b) Recoverable idle failure: `mux.is_dead()` is true while `lifecycle` is
        // still `Live` (simulating `mark_dead` having flipped `dead` before its hook
        // acquires `lifecycle`). Admission parks in `Step::WaitFailure` without
        // bumping `active_requests`, so `on_physical_transport_failure` enters
        // `BrokenIdle` (not `BrokenUnrecoverable`) and wakes the waiter.
        let (mars, _server) = recoverable_mars();
        let (dead_client, dead_peer) = duplex(64);
        drop(dead_peer);
        let dead_mux = SmpMultiplexer::start(Box::new(dead_client), INITIAL_SMP_WINDOW);
        driver_ended(&dead_mux).await;
        let _old_mux = std::mem::replace(
            &mut *mars.multiplexer.lock().unwrap(),
            Arc::clone(&dead_mux),
        );
        assert!(matches!(
            *mars.lifecycle.lock(),
            ConnectionLifecycleState::Live {
                active_requests: 0,
                ..
            }
        ));

        let waiting = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request_until(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiting.is_finished(),
            "admission must park in WaitFailure while failure is unpublished"
        );
        assert_eq!(mars.active_request_count(), 0);

        // WaitFailure also respects its own deadline when failure remains unpublished.
        let timed_out = mars
            .admit_request_until(
                None,
                true,
                Some(tokio::time::Instant::now() + Duration::from_millis(20)),
                None,
            )
            .await;
        assert!(matches!(timed_out, Err(Error::TimeoutError(_))));

        mars.on_physical_transport_failure(&|| false);
        let res = waiting.await.unwrap();
        assert!(
            matches!(&res, Err(Error::SessionNotRecoverable(m)) if m.contains("W1-5")),
            "{:?}",
            res.map(|_| ())
        );
        assert!(mars.awaits_recovery());
        assert!(!mars.is_dead());
    }

    // 5. BrokenIdle with allow_recovery=true (W1-4/W1-5 seam) leaves BrokenIdle intact,
    // while allow_recovery=false transitions to BrokenUnrecoverable + ConnectionClosed,
    // and BrokenUnrecoverable rejects with ConnectionClosed.
    {
        let (mars, _server) = recoverable_mars();
        mars.on_physical_transport_failure(&|| false);
        assert!(mars.awaits_recovery());

        let err = mars
            .admit_request_until(Some(1), true, None, None)
            .await
            .err()
            .expect("W1-5 seam error");
        assert!(
            matches!(&err, Error::SessionNotRecoverable(m) if m.contains("W1-5")),
            "{err:?}"
        );
        assert!(
            mars.awaits_recovery(),
            "seam must leave BrokenIdle intact for W1-5"
        );
        assert!(!mars.is_dead());

        let err = mars
            .admit_request_until(Some(1), false, None, None)
            .await
            .err()
            .expect("allow_recovery=false");
        assert!(
            matches!(&err, Error::ConnectionClosed(m) if m.contains("does not permit recovery")),
            "{err:?}"
        );
        assert!(mars.is_dead());

        let err = mars
            .admit_request_until(None, true, None, None)
            .await
            .err()
            .expect("BrokenUnrecoverable");
        assert!(matches!(err, Error::ConnectionClosed(_)), "{err:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn admit_and_wait_until_idle_recheck_deadline_after_lifecycle_lock_contention() {
    // Deterministic pre-lock pause hook (`before_lifecycle_lock_for_test`):
    // each task passes its entry `check_bounds` at T+0s (against a T+10s deadline),
    // pauses immediately before `self.lifecycle.lock()`, signals `entered_rx`,
    // then paused time advances to T+15s before release so ONLY the under-lock
    // `check_bounds` can observe the expired deadline.

    // 1. Live admission crossing deadline before acquiring `lifecycle` does not admit.
    {
        let (mars, _server) = recoverable_mars();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *mars.before_lifecycle_lock_for_test.lock().unwrap() = Some((entered_tx, release_rx));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let waiter = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move {
                mars.admit_request_until(None, true, Some(deadline), None)
                    .await
            }
        });
        entered_rx.await.unwrap();
        tokio::time::advance(Duration::from_secs(15)).await;
        let _ = release_tx.send(());

        let res = waiter.await.unwrap();
        assert!(
            matches!(res, Err(Error::TimeoutError(_))),
            "expected TimeoutError after pre-lock expiry, got {:?}",
            res.map(|_| ())
        );
        assert_eq!(mars.active_request_count(), 0);
    }

    // 2. BrokenIdle admission (allow_recovery = false) crossing deadline before
    // acquiring `lifecycle` returns TimeoutError without poisoning BrokenIdle.
    {
        let (mars, _server) = recoverable_mars();
        mars.on_physical_transport_failure(&|| false);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *mars.before_lifecycle_lock_for_test.lock().unwrap() = Some((entered_tx, release_rx));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let waiter = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move {
                mars.admit_request_until(None, false, Some(deadline), None)
                    .await
            }
        });
        entered_rx.await.unwrap();
        tokio::time::advance(Duration::from_secs(15)).await;
        let _ = release_tx.send(());

        let res = waiter.await.unwrap();
        assert!(
            matches!(res, Err(Error::TimeoutError(_))),
            "expected TimeoutError, got {:?}",
            res.map(|_| ())
        );
        assert!(
            mars.awaits_recovery(),
            "expired admission must not poison BrokenIdle"
        );
    }

    // 3. Already-idle `wait_until_idle` crossing deadline before acquiring
    // `lifecycle` rejects with TimeoutError instead of returning Ok(()).
    {
        let (mars, _server) = recoverable_mars();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *mars.before_lifecycle_lock_for_test.lock().unwrap() = Some((entered_tx, release_rx));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let waiter = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.wait_until_idle(Some(deadline), None).await }
        });
        entered_rx.await.unwrap();
        tokio::time::advance(Duration::from_secs(15)).await;
        let _ = release_tx.send(());

        let res = waiter.await.unwrap();
        assert!(matches!(res, Err(Error::TimeoutError(_))), "{res:?}");
    }
}

#[tokio::test]
async fn build_session_client_syncs_env_recycles_settings_and_resets_cached_client() {
    let (mars, _server) = recoverable_mars();
    let marker = || Some("recycled-marker".to_string());

    // 1. Settings recycling within same login + env re-sync + rejection across new login.
    let mut first = mars.build_session_client(None).unwrap();
    first.negotiated_settings.server_reported_name = marker();
    drop(first);
    {
        let mut batch = create_test_negotiated_settings_internal();
        batch.database = "db2".to_string();
        let mut fields = EnvFields::default();
        fields.mark(EnvChangeTokenSubType::Database);
        let mut env = mars.shared_env.lock().unwrap();
        env.begin_batch_mutation();
        env.commit_batch_mutation(fields, &batch, false);
    }

    let second = mars.build_session_client(None).unwrap();
    assert_eq!(second.negotiated_settings.server_reported_name, marker());
    assert_eq!(second.negotiated_settings.database, "db2");
    drop(second);

    let new_login = uuid::Uuid::new_v4();
    mars.negotiated_template
        .lock()
        .unwrap()
        .client_connection_id = new_login;
    let third = mars.build_session_client(None).unwrap();
    assert_eq!(third.negotiated_settings.client_connection_id, new_login);
    assert_eq!(third.negotiated_settings.server_reported_name, None);
    assert_eq!(third.negotiated_settings.database, "db2");
    drop(third);

    // 2. Cached client reuse: sync_env_into_client epoch skip + local edit overwritten
    // on cache reuse + client_connection_id refresh + txn descriptor & interval reattachment.
    let mut cached = mars.build_session_client(None).unwrap();
    let cached_sid = cached
        .transport
        .as_network()
        .unwrap()
        .smp_session_for_test()
        .sid();
    let synced_v = cached.mars_synced_env_version();
    assert!(synced_v.is_some());

    // Calling sync_env_into_client at the same version skips overwriting local database.
    cached.negotiated_settings.database = "local_only".to_string();
    mars.sync_env_into_client(&mut cached);
    assert_eq!(cached.negotiated_settings.database, "local_only");

    // Checking the client in clears `synced_env_version` so reuse MUST overwrite `local_only`!
    mars.checkin_client(cached);
    assert_eq!(mars.cached_session_count(), 1);
    mars.txn_state
        .lock()
        .unwrap()
        .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x777, true)
        .unwrap();
    let op = mars.admit_request(None, true, None, None).await.unwrap();
    let reused = mars
        .build_session_client(Some(op.token.interval()))
        .unwrap();
    assert_eq!(
        reused
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid(),
        cached_sid
    );
    assert_eq!(reused.negotiated_settings.database, "db2");
    assert_eq!(reused.execution_context.get_transaction_descriptor(), 0x777);
    assert!(
        reused
            .mars_request_interval_for_test()
            .unwrap()
            .admitted_alone()
    );

    // Check in again, rotate `client_connection_id` on `negotiated_template`,
    // and verify the clean SMP session is kept while login settings refresh.
    mars.checkin_client(reused);
    drop(op);
    let rotated = uuid::Uuid::new_v4();
    mars.negotiated_template
        .lock()
        .unwrap()
        .client_connection_id = rotated;
    let refreshed = mars.build_session_client(None).unwrap();
    assert_eq!(
        refreshed
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid(),
        cached_sid
    );
    assert_eq!(refreshed.negotiated_settings.client_connection_id, rotated);
    assert_eq!(refreshed.negotiated_settings.database, "db2");
    drop(refreshed);

    // 3. `prepare_for_mars_cache` resets every per-command field and breaks the
    // `Arc<MarsConnection>` back-link.
    let mut dirty = mars.build_session_client(None).unwrap();
    let strong_before = Arc::strong_count(&mars);
    assert!(dirty.has_mars_backlink_for_test());
    dirty.dirty_fields_for_mars_cache_test();
    dirty.prepare_for_mars_cache();
    assert_eq!(Arc::strong_count(&mars), strong_before - 1);
    dirty.assert_clean_after_prepare_for_mars_cache();
    drop(dirty);

    // 4. `recycle_session_settings` enforces capacity cap and skips recycling once dead.
    let (mars2, _server2) = recoverable_mars();
    for _ in 0..(DEFAULT_MARS_SESSION_CACHE_CAPACITY + 4) {
        mars2.recycle_session_settings(create_test_negotiated_settings_internal());
    }
    assert_eq!(
        mars2.spare_settings.lock().unwrap().len(),
        DEFAULT_MARS_SESSION_CACHE_CAPACITY
    );
    mars2.spare_settings.lock().unwrap().clear();
    mars2.mark_unrecoverable();
    mars2.recycle_session_settings(create_test_negotiated_settings_internal());
    assert!(mars2.spare_settings.lock().unwrap().is_empty());
}

/// Regression: `abort_transport` must drop the `multiplexer` mutex guard before
/// calling `SmpMultiplexer::abort()`, whose synchronous failure hook acquires
/// `lifecycle` — otherwise concurrent admission (`lifecycle -> multiplexer`)
/// hits an ABBA deadlock.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_transport_releases_multiplexer_lock_before_invoking_failure_hook() {
    // 1. Deterministic lock-inversion proof: hold `lifecycle` so the failure hook
    // invoked synchronously by `abort()` parks on `lifecycle.lock()`, then assert
    // `multiplexer.try_lock()` still succeeds (proving `multiplexer` was released).
    {
        let (mars, _server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let lc = mars.lifecycle.lock();
        let abort_thread = std::thread::spawn({
            let mars = Arc::clone(&mars);
            move || mars.abort_transport()
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !mux.is_dead() {
            assert!(
                std::time::Instant::now() < deadline,
                "abort_transport never entered mux.abort()"
            );
            std::thread::yield_now();
        }
        // Give the abort thread a moment to park on `lifecycle.lock()`.
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            mars.multiplexer.try_lock().is_ok(),
            "abort_transport must release `multiplexer` before calling `mux.abort()`"
        );
        drop(lc);
        abort_thread.join().unwrap();
        assert!(mars.awaits_recovery());
    }

    // 2. Live concurrent barrier race: first `abort_transport` vs `admit_request_until`
    // must always finish within a bounded timeout without ABBA deadlock.
    for _ in 0..16 {
        let (mars, _server) = recoverable_mars();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let abort_handle = std::thread::spawn({
            let mars = Arc::clone(&mars);
            let barrier = Arc::clone(&barrier);
            move || {
                barrier.wait();
                mars.abort_transport();
            }
        });
        let admit_task = tokio::spawn({
            let mars = Arc::clone(&mars);
            let barrier = Arc::clone(&barrier);
            async move {
                barrier.wait();
                mars.admit_request_until(None, false, None, None).await
            }
        });
        let res = tokio::time::timeout(Duration::from_secs(5), admit_task)
            .await
            .expect("concurrent abort_transport + admit_request_until must not deadlock")
            .unwrap();
        abort_handle.join().unwrap();
        match res {
            Ok(op) => drop(op),
            Err(Error::ConnectionClosed(_)) => {}
            Err(other) => panic!("unexpected admission outcome: {other:?}"),
        }
    }
}

/// Regression (variant): `checkout_cached_or_open` must release `session_cache`
/// before checking or dropping a stale cached entry (a `while let` scrutinee
/// would keep the temporary `MutexGuard` alive through `drop(entry)`).
#[tokio::test]
async fn checkout_drops_stale_cached_client_outside_session_cache_lock() {
    use async_trait::async_trait;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::io::packet_writer::PacketWriter;
    use crate::message::login::{Feature, FeatureExtension};

    #[derive(Debug)]
    struct DropProbeFeature {
        mars: Weak<MarsConnection>,
        dropped: Arc<AtomicBool>,
        saw_cache_locked: Arc<AtomicBool>,
    }

    impl Drop for DropProbeFeature {
        fn drop(&mut self) {
            if let Some(mars) = self.mars.upgrade() {
                self.saw_cache_locked
                    .store(mars.session_cache.try_lock().is_err(), Ordering::SeqCst);
            }
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl Feature for DropProbeFeature {
        fn feature_identifier(&self) -> FeatureExtension {
            FeatureExtension::Json
        }
        fn is_requested(&self) -> bool {
            false
        }
        fn data_length(&self) -> i32 {
            0
        }
        async fn serialize(&self, _packet_writer: &mut PacketWriter) -> TdsResult<()> {
            Ok(())
        }
        fn deserialize(&mut self, _data: &[u8]) -> TdsResult<()> {
            Ok(())
        }
        fn is_acknowledged(&self) -> bool {
            false
        }
        fn set_acknowledged(&mut self, _acknowledged: bool) {}
        fn clone_box(&self) -> Box<dyn Feature> {
            Box::new(Self {
                mars: Weak::new(),
                dropped: Arc::new(AtomicBool::new(false)),
                saw_cache_locked: Arc::new(AtomicBool::new(false)),
            })
        }
    }

    let (mars, mut server) = recoverable_mars();
    let dropped = Arc::new(AtomicBool::new(false));
    let saw_cache_locked = Arc::new(AtomicBool::new(false));

    let mut client = mars.build_session_client(None).unwrap();
    let sid = client
        .transport
        .as_network()
        .unwrap()
        .smp_session_for_test()
        .sid();
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut syn).await.unwrap();
    client
        .negotiated_settings
        .session_settings
        .supported_features
        .push(Box::new(DropProbeFeature {
            mars: Arc::downgrade(&mars),
            dropped: Arc::clone(&dropped),
            saw_cache_locked: Arc::clone(&saw_cache_locked),
        }));
    mars.checkin_client(client);
    assert_eq!(mars.cached_session_count(), 1);
    assert!(!dropped.load(Ordering::SeqCst));

    // Peer closes the cached session so `checkout_cached_or_open` pops it,
    // sees `!entry.is_smp_clean()`, and drops it before opening a fresh session.
    let mut fin = [0u8; SMP_HEADER_SIZE];
    SmpHeader::fin(sid, 0, 4).encode(&mut fin);
    server.write_all(&fin).await.unwrap();
    let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
    assert!(mux.see_arrived().await);

    let fresh = mars.checkout_session().unwrap();
    assert_ne!(fresh.smp_session_for_test().sid(), sid);
    assert!(
        dropped.load(Ordering::SeqCst),
        "stale cached client must be dropped during checkout"
    );
    assert!(
        !saw_cache_locked.load(Ordering::SeqCst),
        "checkout_cached_or_open must release `session_cache` before dropping a stale cached entry"
    );
}

/// Regression: a queued `RESETCONNECTION` / `RESETCONNECTIONSKIPTRAN` frame
/// refused with zero wire bytes (stale inbound payload at stamp time or peer
/// `FIN` before stamp) must re-arm the reset on the healthy shared connection
/// and wake a waiting sibling to carry the sole retry reset bit, whereas a
/// still-`Pending` or stamped-without-ACK carrier must fail closed.
#[tokio::test(start_paused = true)]
async fn reset_carrier_rearms_on_confirmed_zero_byte_refusal_and_fails_closed_on_pending_or_stamped()
 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn read_peer_frame(server: &mut tokio::io::DuplexStream) -> (SmpHeader, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        let mut raw = [0u8; SMP_HEADER_SIZE];
        tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
            .await
            .expect("peer frame in time")
            .unwrap();
        let hdr = SmpHeader::decode(&raw).unwrap();
        let mut payload = vec![0u8; hdr.payload_len()];
        if !payload.is_empty() {
            server.read_exact(&mut payload).await.unwrap();
        }
        (hdr, payload)
    }

    // 1. Confirmed zero-byte refusal (both stale-data stamp refusal and peer-FIN
    // refusal) across both `Reset` and `ResetSkipTran`, via both direct drop and
    // `settle_carrier_guard`: re-arms and hands the sole retry reset bit to a
    // waiting sibling while keeping the shared connection alive.
    for (preserve_txn, expected_mode, expected_flag) in [
        (
            false,
            ResetConnectionMode::Reset,
            PacketStatusFlags::ResetConnection as u8,
        ),
        (
            true,
            ResetConnectionMode::ResetSkipTran,
            PacketStatusFlags::ResetConnectionSkipTran as u8,
        ),
    ] {
        for refusal_kind in ["stale_data_drop", "peer_fin_settle"] {
            let case = format!("mode={expected_mode:?} kind={refusal_kind}");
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

            mars.try_prepare_reset(preserve_txn).unwrap();
            let mut op = mars.admit_request(None, true, None, None).await.unwrap();
            let mut client = mars.build_admitted_client(&op).unwrap();
            let carrier_sid = client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            server.read_exact(&mut syn).await.unwrap();

            // Start a waiting sibling parked on `ResetPhase::InFlight`.
            let sibling_admit = tokio::spawn({
                let mars = Arc::clone(&mars);
                async move { mars.admit_request(None, true, None, None).await }
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(!sibling_admit.is_finished(), "{case}: sibling parked");

            // Wedge outbound writes behind `blocker` so the carrier's reset frame
            // queues in `SmpDriver` with a `TrackedSendHandle`.
            let busy = vec![0xBB; 1024];
            blocker
                .send_data_with_hook(&busy, None, None, false, false, || {})
                .await
                .unwrap();
            let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut sib_hdr).await.unwrap();

            let mut carrier_pkt = tds_tabular_packet(b"q");
            carrier_pkt[0] = PacketType::SqlBatch as u8;
            carrier_pkt[1] |= expected_flag;
            let (send_res, sync_res, carrier_written) = {
                let send_fut = client.transport.as_writer().send(&carrier_pkt);
                tokio::pin!(send_fut);
                assert!(
                    futures::poll!(&mut send_fut).is_pending(),
                    "{case}: carrier frame queued"
                );

                // Inject the refusal trigger while `blocker` still holds the driver
                // wedged on the full 256-byte duplex buffer.
                if refusal_kind == "stale_data_drop" {
                    let stale = tds_tabular_packet(&tds_done_token(0x0000, 0));
                    let mut hdr = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(carrier_sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut hdr);
                    server.write_all(&hdr).await.unwrap();
                    server.write_all(&stale).await.unwrap();
                    for _ in 0..16 {
                        tokio::task::yield_now().await;
                    }
                } else {
                    let mut fin = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::fin(carrier_sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
                    server.write_all(&fin).await.unwrap();
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while !op.reset_guard.as_ref().unwrap().was_refused_unstamped() {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                        }
                    })
                    .await
                    .expect("peer FIN linearized refusal");
                }

                // Drain `blocker`, await refusal of `send_fut`, and verify zero carrier DATA bytes.
                let mut drain = vec![0u8; busy.len()];
                server.read_exact(&mut drain).await.unwrap();
                tokio::join!(send_fut, blocker.send_data(b"sync", None, None), async {
                    let mut written = Vec::new();
                    loop {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                            assert_eq!(payload, b"sync", "{case}");
                            break written;
                        }
                        if hdr.flags == SmpFlags::Data && hdr.sid == carrier_sid {
                            written.push(payload);
                        }
                    }
                })
            };
            assert!(send_res.is_err(), "{case}: send must fail with refusal");
            sync_res.unwrap();
            assert!(
                carrier_written.is_empty(),
                "{case}: refused carrier must write zero bytes"
            );
            assert!(
                op.reset_guard.as_ref().unwrap().was_refused_unstamped(),
                "{case}: carrier guard observed confirmed refusal"
            );

            if refusal_kind == "peer_fin_settle" {
                settle_carrier_guard(&mut client, &mut op.reset_guard);
                assert!(op.reset_guard.is_none(), "{case}: guard settled");
            }
            // Drop failed carrier client + op; shared connection must stay alive!
            drop(client);
            drop(op);
            assert!(!mars.is_dead(), "{case}: shared mux must survive refusal");

            // Waiting sibling wakes and claims the sole retry reset bit — verify
            // the reset flag reaches the actual wire TDS packet header!
            let sibling_op = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
                .await
                .expect("sibling woke")
                .unwrap()
                .unwrap();
            assert_eq!(
                sibling_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                Some(expected_mode),
                "{case}: sibling carries re-armed reset"
            );
            let mut sibling_client = mars.build_admitted_client(&sibling_op).unwrap();
            let sibling_sid = sibling_client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            let mut retry_writer = crate::io::packet_writer::PacketWriter::new(
                PacketType::SqlBatch,
                sibling_client.transport.as_writer(),
                None,
                None,
            );
            retry_writer.write_async(b"SELECT 2").await.unwrap();
            let (finalize_res, retry_payload) = tokio::join!(retry_writer.finalize(), async {
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await;
                    if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                        break payload;
                    }
                }
            });
            finalize_res.unwrap();
            assert_eq!(
                retry_payload[1]
                    & (PacketStatusFlags::ResetConnection as u8
                        | PacketStatusFlags::ResetConnectionSkipTran as u8),
                expected_flag,
                "{case}: sibling retry wire packet must carry exact reset bit"
            );
            sibling_op.reset_guard.unwrap().mark_acknowledged();
            drop(sibling_client);
        }
    }

    // 2. Control (Pending): dropping carrier while its queued reset is still
    // `Pending` behind a blocked sibling write MUST fail closed.
    {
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
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        server.read_exact(&mut syn).await.unwrap();

        let busy = vec![0xCC; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending());
        }
        assert!(!op.reset_guard.as_ref().unwrap().was_refused_unstamped());
        settle_carrier_guard(&mut client, &mut op.reset_guard);
        assert!(op.reset_guard.is_some(), "Pending guard must stay armed");
        drop(op);
        assert!(mars.is_dead(), "Pending carrier drop must fail closed");
        drop(client);
    }

    // 3. Control (Stamped): dropping carrier after the reset frame was written
    // to the wire without ACK MUST fail closed.
    {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnection as u8;
        client.transport.as_writer().send(&pkt).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        assert!(!op.reset_guard.as_ref().unwrap().was_refused_unstamped());
        settle_carrier_guard(&mut client, &mut op.reset_guard);
        assert!(op.reset_guard.is_some());
        drop(op);
        assert!(mars.is_dead(), "Stamped unacked carrier must fail closed");
        drop(client);
    }
}

/// Regression: dropping an attached child `TdsClient` directly (without calling
/// `checkin_client`) after `execute` returns at a counted `DONE_MORE` with an
/// unread `ENVCHANGE` + final `DONE` already framed in the same EOM packet
/// (`response_owed == false`) must run the same shared-state invalidation and
/// active-transaction retirement as `checkin_client`, while a clean direct drop
/// still recycles settings without invalidating shared state.
#[tokio::test]
async fn direct_child_drop_matches_checkin_invalidation_and_retires_active_txn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (via_checkin, with_txn) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("via_checkin={via_checkin} with_txn={with_txn}");
        let (mars, mut server) = recoverable_mars();
        mars.shared_prepared
            .lock()
            .unwrap()
            .query_metadata_cache
            .insert(
                QueryMetadataCache::key("master", "SELECT 1"),
                Arc::new(DescribeParameterEncryptionResult::default()),
            );
        if with_txn {
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xBEEF, true)
                .unwrap();
        }
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars
            .build_session_client(Some(op.token.interval()))
            .unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();

        // Counted DONE_MORE (0x0011 = MORE | COUNT) + ENVCHANGE Database("tempdb") + final DONE
        // all inside ONE EOM packet: `execute` returns after the first counted DONE_MORE while
        // `response_owed` is already false and ENVCHANGE + final DONE sit unread in `tds_read_buffer`.
        let peer = tokio::spawn(async move {
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let _ = next_fin_or_data(&mut server).await;
            let mut tokens = tds_done_token(0x0011, 1).to_vec();
            // ENVCHANGE type 1 (Database): new="db2", old="master"
            let mut env_body = vec![1u8];
            for s in ["db2", "master"] {
                let units: Vec<u16> = s.encode_utf16().collect();
                env_body.push(units.len() as u8);
                for u in units {
                    env_body.extend_from_slice(&u.to_le_bytes());
                }
            }
            tokens.push(0xE3);
            tokens.extend_from_slice(&(env_body.len() as u16).to_le_bytes());
            tokens.extend_from_slice(&env_body);
            tokens.extend_from_slice(&tds_done_token(0x0000, 0));
            let pkt = tds_tabular_packet(&tokens);
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, 8)
                .unwrap()
                .encode(&mut hdr);
            server.write_all(&hdr).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server
        });

        client
            .execute("UPDATE t SET x=1; USE db2".to_string(), ())
            .await
            .unwrap();
        let _server = peer.await.unwrap();
        assert!(client.has_open_batch(), "{case}: stopped at DONE_MORE");
        assert!(
            !client.transport.as_network().unwrap().smp_response_owed(),
            "{case}: EOM already cleared response_owed"
        );
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            SmpSettlement::Discard,
            "{case}"
        );

        let before_count = mars.with_env(SharedEnvState::database_change_count);
        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        drop(op);

        assert_eq!(mars.cached_session_count(), 0, "{case}");
        assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
        assert_eq!(
            mars.with_env(SharedEnvState::database_change_count),
            before_count.wrapping_add(1),
            "{case}"
        );
        assert!(mars.session_recovery_disabled(), "{case}");
        assert!(
            mars.shared_prepared
                .lock()
                .unwrap()
                .query_metadata_cache
                .get(&QueryMetadataCache::key("master", "SELECT 1"))
                .is_none(),
            "{case}"
        );
        assert_eq!(mars.is_dead(), with_txn, "{case}");
    }

    // Clean control: directly dropping a clean child recycles settings without
    // invalidating shared env, disabling recovery, or retiring the connection.
    {
        let (mars, _server) = recoverable_mars();
        let client = mars.build_session_client(None).unwrap();
        drop(client);
        assert!(!mars.is_dead());
        assert!(!mars.with_env(SharedEnvState::is_uncertain));
        assert!(!mars.session_recovery_disabled());
        assert_eq!(mars.spare_settings.lock().unwrap().len(), 1);
    }
}

/// Regression: retiring a child client solely for client-level state
/// (`transaction_response_pending` or `ResetAckState::AwaitingAck`) while its
/// SMP transport is `Clean` must abort the multiplexer *before* dropping the
/// session so zero `SMUX_FIN` frames can be enqueued or written to the peer
/// even while another thread runs `SmpDriver` and `mark_unrecoverable` waits
/// on `lifecycle`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retiring_client_on_clean_transport_aborts_mux_before_session_drop_emitting_zero_fin() {
    use tokio::io::AsyncReadExt;

    for clause in ["transaction_response_pending", "reset_awaiting_ack"] {
        for via_checkin in [true, false] {
            let case = format!("clause={clause} via_checkin={via_checkin}");
            let (mars, mut server) = recoverable_mars();
            let mut client = mars.build_session_client(None).unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            assert_eq!(
                client.transport.as_network().unwrap().smp_settlement(),
                SmpSettlement::Clean,
                "{case}: transport itself is Clean"
            );
            client.set_mars_dirty_clause_for_test(clause);

            // Hold `lifecycle` until `dropper` is deterministically parked on
            // `mark_unrecoverable`'s `lifecycle.lock()`: if transport drop ran
            // before `mark_unrecoverable`, `SmpSession::drop` would enqueue
            // `SMUX_FIN` and the worker would flush it to `server` while parked.
            let lc = mars.lifecycle.lock();
            let mars_t = Arc::clone(&mars);
            let dropper = std::thread::spawn(move || {
                if via_checkin {
                    mars_t.checkin_client(client);
                } else {
                    drop(client);
                }
            });
            let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
            while mars.lifecycle.waiting_count_for_test() == 0 {
                assert!(
                    std::time::Instant::now() < wait_deadline,
                    "{case}: dropper never reached lifecycle.lock()"
                );
                std::thread::yield_now();
            }
            // Give the multi-thread SMP driver a deterministic turn while
            // `dropper` stays blocked on `lifecycle`.
            tokio::task::yield_now().await;
            drop(lc);
            dropper.join().unwrap();
            assert!(mars.is_dead(), "{case}");

            let mut flags = Vec::new();
            loop {
                let mut first = [0u8; 1];
                let n = tokio::time::timeout(Duration::from_secs(5), server.read(&mut first))
                    .await
                    .expect("retired stream closes")
                    .unwrap();
                if n == 0 {
                    break;
                }
                let mut raw = [0u8; SMP_HEADER_SIZE];
                raw[0] = first[0];
                server.read_exact(&mut raw[1..]).await.unwrap();
                let hdr = SmpHeader::decode(&raw).unwrap();
                let mut payload = vec![0u8; hdr.payload_len()];
                if !payload.is_empty() {
                    server.read_exact(&mut payload).await.unwrap();
                }
                flags.push(hdr.flags);
            }
            assert!(
                !flags.contains(&SmpFlags::Fin),
                "{case}: must emit zero FIN frames on client-state retirement, got {flags:?}"
            );
        }
    }
}

/// Regression: unsolicited `DATA` arriving on an idle cached session makes it
/// dirty (`Close` / `Discard`); popping it in `checkout_cached_or_open` or
/// rejecting a newly-dirty entry in `checkin_session` / `checkin_client` must
/// run shared invalidation (and active-txn retirement) outside the cache lock,
/// while clean evictions and clean peer `FIN`s leave shared state intact.
#[tokio::test]
async fn dirty_cached_session_disposal_invalidates_shared_state_across_checkout_and_checkin() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 1. Unsolicited DATA arrives on an idle cached session -> `checkout_session`
    // pops it as stale and disposes via `dispose_rejected_cached_session`.
    for with_txn in [false, true] {
        let (mars, mut server) = recoverable_mars();
        if with_txn {
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x4242, true)
                .unwrap();
        }
        let client = mars.build_session_client(None).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        mars.checkin_client(client);
        assert_eq!(mars.cached_session_count(), 1);

        // Peer sends unsolicited DATA on the idle cached session.
        let unsolicited = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let mut hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, unsolicited.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut hdr);
        server.write_all(&hdr).await.unwrap();
        server.write_all(&unsolicited).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let res = mars.checkout_session();
        assert!(
            mars.with_env(SharedEnvState::is_uncertain),
            "with_txn={with_txn}"
        );
        assert!(mars.session_recovery_disabled(), "with_txn={with_txn}");
        assert_eq!(mars.is_dead(), with_txn, "with_txn={with_txn}");
        if with_txn {
            assert!(res.is_err(), "active txn retired mux before open_session");
        } else {
            let fresh = res.unwrap();
            assert_ne!(fresh.smp_session_for_test().sid(), sid);
        }
    }

    // 2. Clean eviction (cache full) leaves shared env and recovery intact.
    {
        let (mars, _server) = recoverable_mars();
        for _ in 0..=DEFAULT_MARS_SESSION_CACHE_CAPACITY {
            let net = NetworkTransport::from_smp_session(
                mars.multiplexer.lock().unwrap().open_session().unwrap(),
                &test_template(),
            );
            mars.checkin_session(net);
        }
        assert_eq!(
            mars.cached_session_count(),
            DEFAULT_MARS_SESSION_CACHE_CAPACITY
        );
        assert!(!mars.with_env(SharedEnvState::is_uncertain));
        assert!(!mars.session_recovery_disabled());
        assert!(!mars.is_dead());
    }

    // 3. Newly-dirty rejected push in BOTH `checkin_session` and `checkin_client`:
    // session passes initial `Clean` check, pauses on `lifecycle.lock()`, peer
    // delivers unsolicited `DATA`, and `push` / `push_clean_client` rejects it
    // into `dispose_rejected_cached_session` outside locks.
    for via_client in [false, true] {
        for with_txn in [false, true] {
            let case = format!("via_client={via_client} with_txn={with_txn}");
            let (mars, mut server) = recoverable_mars();
            if with_txn {
                mars.txn_state
                    .lock()
                    .unwrap()
                    .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x6161, true)
                    .unwrap();
            }
            let (sid, session_handle, checkin_task) = if via_client {
                let client = mars.build_session_client(None).unwrap();
                let net = client.transport.as_network().unwrap();
                let sid = net.smp_session_for_test().sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                let lc = mars.lifecycle.lock();
                let mars_t = Arc::clone(&mars);
                let handle = std::thread::spawn(move || mars_t.checkin_client(client));
                (sid, lc, handle)
            } else {
                let transport = mars.checkout_session().unwrap();
                let sid = transport.smp_session_for_test().sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                let lc = mars.lifecycle.lock();
                let mars_t = Arc::clone(&mars);
                let handle = std::thread::spawn(move || mars_t.checkin_session(transport));
                (sid, lc, handle)
            };

            let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
            while mars.lifecycle.waiting_count_for_test() == 0 {
                assert!(
                    std::time::Instant::now() < wait_deadline,
                    "{case}: checkin never reached lifecycle.lock()"
                );
                std::thread::yield_now();
            }

            // Deliver unsolicited DATA while checkin is parked right before cache push.
            let unsolicited = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, unsolicited.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut hdr);
            server.write_all(&hdr).await.unwrap();
            server.write_all(&unsolicited).await.unwrap();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            assert!(mux.see_arrived().await, "{case}");

            drop(session_handle);
            checkin_task.join().unwrap();

            assert_eq!(mars.cached_session_count(), 0, "{case}");
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
            assert!(mars.session_recovery_disabled(), "{case}");
            assert_eq!(mars.is_dead(), with_txn, "{case}");
        }
    }
}

/// Regression: on a `current_thread` runtime, dropping an idle peer at epoch 0
/// (or after a prior catch-up) and immediately calling `admit_request_until`
/// without yielding must probe the stream (`ReuseProbe::Stopped`), wait for
/// driver publication without incrementing `active_requests`, and preserve
/// `BrokenIdle` (returning the explicit `W1-5` error), while `checkout_session`
/// refuses to open a new SID on a known-EOF mux and a live-busy stream still
/// admits and opens normally.
#[tokio::test]
async fn idle_eof_on_current_thread_gates_admission_and_checkout_preserving_broken_idle() {
    // 1. Epoch-0 idle peer EOF on `current_thread`, immediate `admit_request_until`
    // without yielding first: must enter `BrokenIdle` (NOT `BrokenUnrecoverable`).
    {
        let (mars, server) = recoverable_mars();
        drop(server);
        assert!(
            !mars.multiplexer.lock().unwrap().is_dead(),
            "driver task has not polled EOF yet on current_thread"
        );
        assert!(!mars.multiplexer.lock().unwrap().idle_catch_up_pending());

        let res = mars.admit_request_until(None, true, None, None).await;
        assert!(
            matches!(&res, Err(Error::SessionNotRecoverable(m)) if m.contains("W1-5")),
            "expected W1-5 seam error on BrokenIdle, got {:?}",
            res.map(|_| ())
        );
        assert!(
            mars.awaits_recovery(),
            "idle disconnect must stay BrokenIdle"
        );
        assert!(!mars.is_dead());
    }

    // 2. Post-catch-up idle peer EOF on `current_thread`: after an earlier catch-up
    // completed, a fresh idle EOF still preserves `BrokenIdle`.
    {
        let (mars, server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        assert!(mux.see_arrived().await);
        drop(server);
        assert!(!mux.is_dead());

        let res = mars.admit_request_until(None, true, None, None).await;
        assert!(
            matches!(&res, Err(Error::SessionNotRecoverable(m)) if m.contains("W1-5")),
            "{:?}",
            res.map(|_| ())
        );
        assert!(mars.awaits_recovery());
        assert!(!mars.is_dead());
    }

    // 3. Direct `checkout_session` on a known-EOF mux (before driver polls)
    // refuses to open a new SID instead of falling through to `open_session`.
    {
        let (mars, server) = recoverable_mars();
        drop(server);
        let err = mars.checkout_session().unwrap_err();
        assert!(matches!(err, Error::ConnectionClosed(_)), "{err:?}");
        assert_eq!(mars.multiplexer.lock().unwrap().active_sid_count(), 0);
    }

    // 4. Busy-live control (out of cooperative budget on a healthy live peer):
    // `probe_arrived()` returns `Busy`, NOT `Stopped`, so admission succeeds.
    {
        let (mars, _server) = recoverable_mars();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        (0..1000).for_each(|n| tx.send(n).unwrap());
        let probed = std::future::poll_fn(|cx| {
            while rx.poll_recv(cx).is_ready() {}
            assert!(!tokio::task::coop::has_budget_remaining());
            std::task::Poll::Ready(mars.multiplexer.lock().unwrap().probe_arrived())
        })
        .await;
        assert_eq!(probed, crate::connection::transport::smp::ReuseProbe::Busy);
        let op = mars
            .admit_request_until(None, true, None, None)
            .await
            .unwrap();
        assert_eq!(mars.active_request_count(), 1);
        drop(op);
    }
}

/// Regression: parsed partial-message withdrawal (`EOM | IGNORE`) on a MARS
/// session accepts only `[INFO*] DONE(DONE_ERROR)` (`MS-TDS 2.2.1.7`);
/// state-mutating answers (`ENVCHANGE 10 + SESSIONSTATE + DONE_ERROR`),
/// `ERROR 4002 + DONE_ERROR`, or non-error `DONE(0x0000)` fail closed, retire
/// the shared connection without re-arming `ResetSkipTran` / `Reset`, and wake
/// waiting siblings with `ConnectionClosed` instead of leaking stale txn state.
#[tokio::test]
async fn parsed_mars_withdrawal_retires_on_state_mutating_or_unexpected_answers() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let info_3621: [u8; 17] = [
        0xAB, 0x0E, 0x00, 0x25, 0x0E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];
    let envchange_rollback_abcd: [u8; 14] = [
        0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08, 0xCD, 0xAB, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    // Valid MS-TDS 2.2.7.21 SESSIONSTATE token: length=5 (seqno=1 + status=0x01).
    let session_state: [u8; 10] = [0xE4, 0x05, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01];
    let error_4002: [u8; 17] = [
        0xAA, 0x0E, 0x00, 0xA2, 0x0F, 0x00, 0x00, 0x04, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];

    let answers: [(&str, Vec<u8>, bool); 5] = [
        ("plain DONE_ERROR", tds_done_token(0x0002, 0).to_vec(), true),
        (
            "INFO 3621 + DONE_ERROR",
            [&info_3621[..], &tds_done_token(0x0002, 0)].concat(),
            true,
        ),
        (
            "ENVCHANGE 10 + SESSIONSTATE + DONE_ERROR",
            [
                &envchange_rollback_abcd[..],
                &session_state,
                &tds_done_token(0x0002, 0),
            ]
            .concat(),
            false,
        ),
        (
            "ERROR 4002 + DONE_ERROR",
            [&error_4002[..], &tds_done_token(0x0002, 0)].concat(),
            false,
        ),
        (
            "DONE without ERROR",
            tds_done_token(0x0000, 0).to_vec(),
            false,
        ),
    ];

    for (mode_label, arm_reset) in [
        ("ResetSkipTran", Some(true)),
        ("Reset", Some(false)),
        ("NoReset", None),
    ] {
        for (ans_label, reply_tokens, expect_clean) in &answers {
            let case = format!("{mode_label} / {ans_label}");
            let (mars, mut server) = recoverable_mars();
            if arm_reset != Some(false) {
                mars.txn_state
                    .lock()
                    .unwrap()
                    .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xABCD, true)
                    .unwrap();
            }
            if let Some(preserve_txn) = arm_reset {
                mars.try_prepare_reset(preserve_txn).unwrap();
            }
            let mut op = mars.admit_request(None, true, None, None).await.unwrap();
            let mut client = mars.build_admitted_client(&op).unwrap();
            let sid = client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();

            let sibling = if arm_reset.is_some() {
                let task = tokio::spawn({
                    let mars = Arc::clone(&mars);
                    async move { mars.admit_request(None, true, None, None).await }
                });
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                assert!(!task.is_finished(), "{case}: sibling parked on reset");
                Some(task)
            } else {
                None
            };

            let reply = reply_tokens.clone();
            let peer = tokio::spawn(async move {
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                let _p1 = next_fin_or_data(&mut server).await;
                let _ignore = next_fin_or_data(&mut server).await;
                let pkt = tds_tabular_packet(&reply);
                let mut hdr = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 1, 8)
                    .unwrap()
                    .encode(&mut hdr);
                server.write_all(&hdr).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                server
            });

            let ok = client.test_withdraw_partial_reset_message().await;
            let _server = peer.await.unwrap();
            assert_eq!(ok, *expect_clean, "{case}: withdrawal outcome");

            if *expect_clean {
                assert!(!mars.is_dead(), "{case}: clean withdrawal keeps mars alive");
                settle_carrier_guard(&mut client, &mut op.reset_guard);
                mars.checkin_client(client);
                drop(op);
                if let Some(preserve_txn) = arm_reset {
                    let expected_mode = if preserve_txn {
                        ResetConnectionMode::ResetSkipTran
                    } else {
                        ResetConnectionMode::Reset
                    };
                    let sib_op = tokio::time::timeout(Duration::from_secs(5), sibling.unwrap())
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                    assert_eq!(
                        sib_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                        Some(expected_mode),
                        "{case}: sibling claims re-armed reset"
                    );
                    if preserve_txn {
                        assert_eq!(mars.current_transaction_descriptor(), 0xABCD, "{case}");
                    }
                    sib_op.reset_guard.unwrap().release_withdrawn();
                }
            } else {
                assert!(
                    !client.take_mars_reset_withdrawn(),
                    "{case}: must NOT hand back reset on state-mutating/unexpected withdrawal"
                );
                assert!(mars.is_dead(), "{case}: must retire shared connection");
                mars.checkin_client(client);
                drop(op);
                if let Some(task) = sibling {
                    let sib_res = tokio::time::timeout(Duration::from_secs(5), task)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(
                        matches!(sib_res, Err(Error::ConnectionClosed(_))),
                        "{case}: waiting sibling must observe ConnectionClosed, got {:?}",
                        sib_res.map(|_| ())
                    );
                }
            }
        }
    }
}

/// Regression: `invalidate_skipped_response` with an active transaction must
/// transition to `BrokenUnrecoverable` atomically under the same `lifecycle`
/// lock (never releasing `lifecycle` while still `Live`), so no concurrent
/// `admit_request_until` can slip in and observe uncertain/stale txn state.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalidate_skipped_response_retires_atomically_under_single_lifecycle_lock() {
    // 1a. Active transaction: exact single-lock-acquisition atomicity —
    // `invalidate_skipped_response` must transition to `BrokenUnrecoverable`
    // without ever releasing and reacquiring `lifecycle`.
    {
        let (mars, _server) = recoverable_mars();
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xCAFE, true)
            .unwrap();
        let before_locks = mars.lifecycle.lock_count_for_test();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        mars.invalidate_skipped_response();
        // Wait for SmpDriver to exit and complete any deferred
        // `on_physical_transport_failure` callback when `SmpReadCell` was held
        // during `mux.abort()` under CI load.
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while mux.read_cell().is_some() {
            assert!(std::time::Instant::now() < dl);
            tokio::task::yield_now().await;
        }
        // `invalidate_skipped_response` acquires `lifecycle` once; `mux.abort()`
        // invokes `on_physical_transport_failure` which acquires `lifecycle` once
        // more (no-op on `BrokenUnrecoverable`), for a total of 2 (never 3).
        assert_eq!(
            mars.lifecycle.lock_count_for_test() - before_locks,
            2,
            "invalidate_skipped_response must not release and reacquire lifecycle before BrokenUnrecoverable"
        );
        assert!(mars.is_dead());
    }

    // 1b. Concurrent admission parked behind `invalidate_skipped_response`
    // (paused on `session_cache` right after `mark_uncertain` + `BrokenUnrecoverable`)
    // must fail with `ConnectionClosed`, never `Ok`.
    {
        let (mars, _server) = recoverable_mars();
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xCAFE, true)
            .unwrap();
        let cache_lock = mars.session_cache.lock().unwrap();
        let invalidator = std::thread::spawn({
            let mars = Arc::clone(&mars);
            move || mars.invalidate_skipped_response()
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !mars.with_env(SharedEnvState::is_uncertain) {
            assert!(
                std::time::Instant::now() < deadline,
                "invalidate_skipped_response never marked env uncertain"
            );
            std::thread::yield_now();
        }
        assert!(
            mars.lifecycle.try_lock_state_is_contended(),
            "lifecycle lock must stay held continuously across mark_uncertain and BrokenUnrecoverable"
        );
        let admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request_until(None, true, None, None).await }
        });
        drop(cache_lock);
        invalidator.join().unwrap();
        let admit_res = admit.await.unwrap();
        assert!(
            matches!(admit_res, Err(Error::ConnectionClosed(_))),
            "concurrent admission must be rejected, got {:?}",
            admit_res.map(|_| ())
        );
        assert!(mars.is_dead());
    }

    // 2. Non-txn control: `invalidate_skipped_response` marks env uncertain and
    // disables recovery while leaving the connection `Live` and admitting requests.
    {
        let (mars, _server) = recoverable_mars();
        mars.invalidate_skipped_response();
        assert!(mars.with_env(SharedEnvState::is_uncertain));
        assert!(mars.session_recovery_disabled());
        assert!(!mars.is_dead());
        let op = mars
            .admit_request_until(None, true, None, None)
            .await
            .unwrap();
        drop(op);
    }
}

#[tokio::test]
async fn checkin_session_with_unsettled_transport_retires_without_fin() {
    use crate::connection::transport::smp::{SMP_HEADER_SIZE, SmpFlags, SmpHeader};
    use crate::message::messages::PacketType;
    use tokio::io::AsyncReadExt;

    let (mars, mut server) = recoverable_mars();
    let mut transport = mars.checkout_session().unwrap();

    // Send an EOM request so the transport has `SmpSettlement::Attention` (response owed).
    let mut pkt = tds_tabular_packet(b"q");
    pkt[0] = PacketType::SqlBatch as u8;
    transport.send(&pkt).await.unwrap();

    // Read SYN + DATA on the server side so the wire is drained up to this point.
    let mut saw_data = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !saw_data {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        tokio::time::timeout_at(deadline, server.read_exact(&mut raw))
            .await
            .unwrap()
            .unwrap();
        let hdr = SmpHeader::decode(&raw).unwrap();
        let payload_len = (hdr.length as usize).saturating_sub(SMP_HEADER_SIZE);
        if payload_len > 0 {
            let mut body = vec![0u8; payload_len];
            server.read_exact(&mut body).await.unwrap();
        }
        if hdr.flags == SmpFlags::Data {
            saw_data = true;
        }
    }
    assert_eq!(transport.smp_settlement(), SmpSettlement::Attention);

    // Passing the unsettled transport to `checkin_session` must route through
    // `dispose_rejected_cached_session`'s `Retire` arm: abort mux before drop,
    // no SMUX_FIN emitted.
    mars.checkin_session(transport);
    assert!(mars.is_dead());
    assert_eq!(mars.cached_session_count(), 0);

    let mut first = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(2), server.read(&mut first))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        n, 0,
        "unsettled checkin_session must abort without SMUX_FIN"
    );
}

/// Regression: `admit_request_until` must recheck cancellation, deadline, and
/// `mux.is_dead()` immediately *after* `probe_arrived()` returns `Clean` or
/// `Busy`, before incrementing `active_requests` or claiming an armed reset.
#[tokio::test]
async fn admit_rechecks_cancel_deadline_and_mux_death_after_idle_probe() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    type ReadHook = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    struct ArmedHookStream {
        inner: tokio::io::DuplexStream,
        hook: ReadHook,
    }
    impl AsyncRead for ArmedHookStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(cb) = self.hook.lock().unwrap().take() {
                cb();
            }
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for ArmedHookStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }
    impl Stream for ArmedHookStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    let make_mars = || {
        let (client_stream, server_stream) = duplex(64 * 1024);
        let hook: ReadHook = Arc::new(std::sync::Mutex::new(None));
        let stream = ArmedHookStream {
            inner: client_stream,
            hook: Arc::clone(&hook),
        };
        let mux = SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW);
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        (mux, mars, hook, server_stream)
    };

    // 1. Cancel fires during `probe_arrived()` while stream returns `Pending`:
    // zero admissions, armed reset stays unclaimed for next sibling.
    {
        let (_mux, mars, hook, _server) = make_mars();
        tokio::task::yield_now().await;
        mars.try_prepare_reset(false).unwrap();
        let cancel = CancelHandle::new();
        let cancel_hook = cancel.cancel_token.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            cancel_hook.cancel();
        }));
        let res = mars
            .admit_request_until(None, true, None, Some(&cancel))
            .await;
        assert!(
            matches!(res, Err(Error::OperationCancelledError(_))),
            "cancel during probe_arrived must reject: {:?}",
            res.map(|_| ())
        );
        assert_eq!(mars.active_request_count(), 0);
        assert!(mars.reset_pending(), "armed reset must stay unclaimed");

        let sibling = mars
            .admit_request_until(None, true, None, None)
            .await
            .unwrap();
        assert_eq!(
            sibling.reset_guard.as_ref().map(ResetCarrierGuard::mode),
            Some(ResetConnectionMode::Reset)
        );
        sibling.reset_guard.unwrap().mark_acknowledged();
    }

    // 2. Deadline expires during `probe_arrived()` while stream returns `Pending`.
    {
        let (_mux, mars, hook, _server) = make_mars();
        tokio::task::yield_now().await;
        mars.try_prepare_reset(false).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(15);
        *hook.lock().unwrap() = Some(Box::new(move || {
            while tokio::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
        }));
        let res = mars
            .admit_request_until(None, true, Some(deadline), None)
            .await;
        assert!(
            matches!(res, Err(Error::TimeoutError(_))),
            "deadline expired during probe must reject: {:?}",
            res.map(|_| ())
        );
        assert_eq!(mars.active_request_count(), 0);
        assert!(mars.reset_pending(), "armed reset must stay unclaimed");

        let sibling = mars
            .admit_request_until(None, true, None, None)
            .await
            .unwrap();
        assert_eq!(
            sibling.reset_guard.as_ref().map(ResetCarrierGuard::mode),
            Some(ResetConnectionMode::Reset)
        );
        sibling.reset_guard.unwrap().mark_acknowledged();
    }

    // 3. Shared retirement requested during `probe_arrived()` (`ReuseProbe::Clean`
    // returned, but `mux.is_dead()` is now `true`): routes to `WaitFailure`, never
    // counts admission or claims armed reset, ends `BrokenUnrecoverable`.
    {
        let (mux, mars, hook, _server) = make_mars();
        tokio::task::yield_now().await;
        let session = mux.open_session().unwrap();
        mars.try_prepare_reset(false).unwrap();
        *hook.lock().unwrap() = Some(Box::new(move || {
            session.retire_connection();
        }));
        let res = mars.admit_request_until(None, true, None, None).await;
        assert!(
            matches!(res, Err(Error::ConnectionClosed(_))),
            "retire during probe must reject: {:?}",
            res.map(|_| ())
        );
        assert!(mars.is_dead());
        assert_eq!(mars.active_request_count(), 0);
    }

    // 4. Non-retired `mux.abort()` on another thread during `probe_arrived()` on an
    // idle recoverable connection: `admit_request_until` sees `mux.is_dead()` after
    // `probe_arrived()`, routes to `Step::WaitFailure` WITHOUT incrementing
    // `active_requests`, so the failure hook publishes `BrokenIdle` (not `BrokenUnrecoverable`).
    {
        let (mux, mars, hook, _server) = make_mars();
        tokio::task::yield_now().await;
        let mux_t = Arc::clone(&mux);
        *hook.lock().unwrap() = Some(Box::new(move || {
            std::thread::spawn(move || mux_t.abort());
            let spin_end = std::time::Instant::now() + Duration::from_secs(2);
            while !mux.is_dead() {
                assert!(std::time::Instant::now() < spin_end);
                std::thread::yield_now();
            }
        }));
        let res = mars.admit_request_until(None, true, None, None).await;
        assert!(
            matches!(&res, Err(Error::SessionNotRecoverable(m)) if m.contains("W1-5")),
            "idle abort during probe must preserve BrokenIdle, got {:?}",
            res.map(|_| ())
        );
        assert!(mars.awaits_recovery());
        assert!(!mars.is_dead());
    }

    // 5a. `ReuseProbe::Busy` with closed peer while I/O lock is held: idle
    // admission must route through `Step::CatchUp` outside `lifecycle` rather
    // than incrementing `active_requests`, so once the lock releases, EOF
    // preserves `BrokenIdle` instead of turning `BrokenUnrecoverable` (`5111362284`).
    {
        let (mux, mars, _hook, server) = make_mars();
        let cell = mux.read_cell().unwrap();
        let held = cell.try_lock_io().unwrap();
        drop(server); // Peer closes while I/O lock is held!
        assert_eq!(
            mux.probe_arrived(),
            crate::connection::transport::smp::ReuseProbe::Busy
        );
        let admit = mars.admit_request_until(None, true, None, None);
        tokio::pin!(admit);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(
            std::future::Future::poll(admit.as_mut(), &mut cx).is_pending(),
            "idle Busy probe must park in Step::CatchUp instead of admitting before EOF check"
        );
        assert_eq!(
            mars.active_request_count(),
            0,
            "active_requests must stay 0 during idle Busy catch-up"
        );
        drop(held);
        let res = admit.await;
        assert!(
            matches!(&res, Err(Error::SessionNotRecoverable(m)) if m.contains("W1-5")),
            "closed peer behind held I/O lock must preserve BrokenIdle, got {:?}",
            res.map(|_| ())
        );
        assert!(mars.awaits_recovery());
        assert!(!mars.is_dead());
    }

    // 5b. `ReuseProbe::Busy` live control: held I/O lock parks in `Step::CatchUp`
    // and admits cleanly once the lock releases without livelocking.
    {
        let (mux, mars, _hook, _server) = make_mars();
        let cell = mux.read_cell().unwrap();
        let held = cell.try_lock_io().unwrap();
        assert_eq!(
            mux.probe_arrived(),
            crate::connection::transport::smp::ReuseProbe::Busy
        );
        let admit = mars.admit_request_until(None, true, None, None);
        tokio::pin!(admit);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(admit.as_mut(), &mut cx).is_pending());
        drop(held);
        let op = admit.await.unwrap();
        assert_eq!(mars.active_request_count(), 1);
        drop(op);
    }
}

/// Regression: clean peer `FIN` (zero unread `DATA`) refusing a request start
/// must NOT invalidate shared state or kill a preserved active transaction `D`
/// across `ResetSkipTran`, no-txn `Reset`, and non-reset starts (both awaited
/// and dropped send futures), while genuine unsolicited `DATA` + `FIN` DOES
/// invalidate and retire active transaction `D`.
#[tokio::test]
async fn peer_fin_refusal_preserves_active_txn_and_recovery_while_data_plus_fin_invalidates() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (label, arm_reset, with_txn, peer_sends_data) in [
        (
            "ResetSkipTran clean FIN preserves txn",
            Some(true),
            true,
            false,
        ),
        ("Reset clean FIN keeps recovery", Some(false), false, false),
        ("NoReset clean FIN preserves txn", None, true, false),
        ("ResetSkipTran DATA+FIN retires txn", Some(true), true, true),
        ("Reset DATA+FIN invalidates env", Some(false), false, true),
    ] {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        if with_txn {
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
                .unwrap();
        }
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        if let Some(preserve_txn) = arm_reset {
            mars.try_prepare_reset(preserve_txn).unwrap();
        }
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = arm_reset.map(|_| {
            let mars = Arc::clone(&mars);
            tokio::spawn(async move { mars.admit_request(None, true, None, None).await })
        });
        if let Some(ref task) = sibling_admit {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(!task.is_finished(), "{label}: sibling parked");
        }

        // Wedge outbound writes behind `blocker`.
        let busy = vec![0xBB; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let expected_flag = match arm_reset {
            Some(true) => PacketStatusFlags::ResetConnectionSkipTran as u8,
            Some(false) => PacketStatusFlags::ResetConnection as u8,
            None => 0,
        };
        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= expected_flag;
        let send_res = {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(
                futures::poll!(&mut send_fut).is_pending(),
                "{label}: start queued"
            );

            if peer_sends_data {
                let stale = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut hdr = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(carrier_sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut hdr);
                server.write_all(&hdr).await.unwrap();
                server.write_all(&stale).await.unwrap();
            }
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, u32::from(peer_sends_data), INITIAL_SMP_WINDOW)
                .encode(&mut fin);
            server.write_all(&fin).await.unwrap();

            let mut drain = vec![0u8; busy.len()];
            server.read_exact(&mut drain).await.unwrap();
            let (res, sync_res, _) =
                tokio::join!(send_fut, blocker.send_data(b"sync", None, None), async {
                    loop {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                            assert_eq!(payload, b"sync", "{label}");
                            break;
                        }
                        assert!(
                            !(hdr.flags == SmpFlags::Data && hdr.sid == carrier_sid),
                            "{label}: refused start wrote DATA"
                        );
                    }
                });
            sync_res.unwrap();
            res
        };
        assert!(send_res.is_err(), "{label}: refused start must fail");

        if op.reset_guard.is_some() {
            settle_carrier_guard(&mut client, &mut op.reset_guard);
        }
        drop(client);
        drop(op);

        if peer_sends_data {
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{label}");
            assert!(mars.session_recovery_disabled(), "{label}");
            assert_eq!(mars.is_dead(), with_txn, "{label}");
            if let Some(task) = sibling_admit {
                let res = tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .unwrap()
                    .unwrap();
                if with_txn {
                    assert!(matches!(res, Err(Error::ConnectionClosed(_))), "{label}");
                } else {
                    res.unwrap().reset_guard.unwrap().mark_acknowledged();
                }
            }
        } else {
            assert!(!mars.is_dead(), "{label}: clean FIN must not kill mux");
            assert!(
                !mars.with_env(SharedEnvState::is_uncertain),
                "{label}: clean FIN must not mark env uncertain"
            );
            assert!(
                !mars.session_recovery_disabled(),
                "{label}: clean FIN must keep session recovery enabled"
            );
            if with_txn {
                assert_eq!(
                    mars.txn_state.lock().unwrap().descriptor(),
                    0x55AA,
                    "{label}: preserved txn descriptor must survive clean FIN refusal"
                );
            }
            if let Some(task) = sibling_admit {
                let sibling_op = tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let mut sibling_client = mars.build_admitted_client(&sibling_op).unwrap();
                let sibling_sid = sibling_client
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                let mut rw = crate::io::packet_writer::PacketWriter::new(
                    PacketType::SqlBatch,
                    sibling_client.transport.as_writer(),
                    None,
                    None,
                );
                rw.write_async(b"SELECT 1").await.unwrap();
                let (fin_res, wire) = tokio::join!(rw.finalize(), async {
                    loop {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                            break payload;
                        }
                    }
                });
                fin_res.unwrap();
                assert_eq!(
                    wire[1]
                        & (PacketStatusFlags::ResetConnection as u8
                            | PacketStatusFlags::ResetConnectionSkipTran as u8),
                    expected_flag,
                    "{label}: sibling wire packet must carry retry reset bit"
                );
                sibling_op.reset_guard.unwrap().mark_acknowledged();
                drop(sibling_client);
            }
        }
    }
}

/// Regression: externally dropping a queued first-packet send future *before*
/// `SmpDriver` refuses it (stale `DATA` or clean peer `FIN`, EOM or non-EOM)
/// must still reconcile the refused start's own transport obligations
/// (`response_owed` / `mid_message` / `reset_dispatched`) before child drop or
/// check-in so the shared mux survives and a blocked sibling carries the retry
/// reset on the wire — while `Pending` and `Stamped` dropped futures stay fail-closed.
#[tokio::test]
async fn dropped_send_future_refusal_reconciles_obligations_while_pending_and_stamped_retire() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (case, is_eom, refusal_is_fin, via_checkin) in [
        ("eom_stale_data_drop", true, false, false),
        ("non_eom_stale_data_checkin", false, false, true),
        ("eom_clean_fin_drop", true, true, false),
        ("non_eom_clean_fin_checkin", false, true, true),
    ] {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        if refusal_is_fin {
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xCAFE, true)
                .unwrap();
        }
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(refusal_is_fin).unwrap();
        let expected_flag = if refusal_is_fin {
            PacketStatusFlags::ResetConnectionSkipTran as u8
        } else {
            PacketStatusFlags::ResetConnection as u8
        };
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        // Wedge driver behind `blocker`.
        let busy = vec![0xAA; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        // Poll send future ONCE until queued, then EXTERNALLY DROP IT before refusal!
        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] = if is_eom {
            PacketStatusFlags::Eom as u8 | expected_flag
        } else {
            expected_flag
        };
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(
                futures::poll!(&mut send_fut).is_pending(),
                "{case}: frame queued"
            );
            // Dropped right here WITHOUT awaiting refusal!
        }

        // Now deliver the refusal trigger and drain `blocker` so the driver
        // stamps/refuses the orphaned frame with zero bytes written.
        if refusal_is_fin {
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        } else {
            let stale = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(carrier_sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut hdr);
            server.write_all(&hdr).await.unwrap();
            server.write_all(&stale).await.unwrap();
            let mux_c = Arc::clone(&mux);
            assert!(mux_c.see_arrived().await, "{case}");
        }

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{case}");
                    break;
                }
                assert!(
                    !(hdr.flags == SmpFlags::Data && hdr.sid == carrier_sid),
                    "{case}: dropped refused start must write zero DATA"
                );
            }
        });
        sync_res.unwrap();
        assert!(
            op.reset_guard.as_ref().unwrap().was_refused_unstamped(),
            "{case}: driver marked dropped start refused"
        );

        // Settle guard and release child (both direct drop and checkin_client).
        settle_carrier_guard(&mut client, &mut op.reset_guard);
        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        drop(op);

        assert!(
            !mars.is_dead(),
            "{case}: shared mux must survive dropped refused start"
        );
        if refusal_is_fin {
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0xCAFE,
                "{case}"
            );
            assert!(!mars.with_env(SharedEnvState::is_uncertain), "{case}");
            assert!(!mars.session_recovery_disabled(), "{case}");
        } else {
            assert!(
                mars.with_env(SharedEnvState::is_uncertain),
                "{case}: genuine unread stale DATA must still invalidate"
            );
            assert!(mars.session_recovery_disabled(), "{case}");
        }

        // Blocked sibling wakes and sends the retry reset bit on the wire!
        let sibling_op = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut sibling_client = mars.build_admitted_client(&sibling_op).unwrap();
        let sibling_sid = sibling_client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut rw = crate::io::packet_writer::PacketWriter::new(
            PacketType::SqlBatch,
            sibling_client.transport.as_writer(),
            None,
            None,
        );
        rw.write_async(b"SELECT 3").await.unwrap();
        let (fin_res, wire) = tokio::join!(rw.finalize(), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_sid {
                    break payload;
                }
            }
        });
        fin_res.unwrap();
        assert_eq!(
            wire[1]
                & (PacketStatusFlags::ResetConnection as u8
                    | PacketStatusFlags::ResetConnectionSkipTran as u8),
            expected_flag,
            "{case}: sibling wire packet must carry retry reset bit"
        );
        sibling_op.reset_guard.unwrap().mark_acknowledged();
        drop(sibling_client);
    }

    // Stamped control: externally dropped queued start IS stamped & written to
    // the wire before drop -> must fail closed (`Retire`, `mars.is_dead() == true`).
    {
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

        // Wedge driver behind `blocker` so the carrier start queues cleanly.
        let busy = vec![0xDD; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(
                futures::poll!(&mut send_fut).is_pending(),
                "stamped control: start queued"
            );
            // Externally drop `send_fut` without awaiting completion.
        }

        // Drain `blocker` and observe the orphaned start stamped & written to the wire.
        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let saw_carrier_data = loop {
            let (hdr, _) = read_peer_frame(&mut server).await;
            if hdr.flags == SmpFlags::Data && hdr.sid == carrier_sid {
                break true;
            }
        };
        assert!(saw_carrier_data);
        drop(client);
        drop(op);
        assert!(
            mars.is_dead(),
            "stamped unacked dropped start must fail closed"
        );
    }
}

/// Regression: MARS parsed withdrawal (`EOM | IGNORE`) validates through EOM
/// and zero trailing bytes across all buffer tiers, rejects nonterminal
/// `DONE(0x0082)` (`RPC_IN_BATCH`) in sync with `is_clean_withdrawal_done`,
/// and retires `mars` *immediately* on the first disqualifying token (before
/// another `.await`) or if the withdrawal future is dropped mid-await.
#[tokio::test]
async fn mars_parsed_withdrawal_enforces_eom_tail_zero_trailing_and_eager_retirement() {
    use crate::connection::transport::network_transport::is_clean_withdrawal_done;
    use crate::token::tokens::DoneStatus;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Pin shared `DONE` mask (used by both parsed and unparsed `answers_withdrawal`).
    assert!(is_clean_withdrawal_done(DoneStatus::ERROR));
    assert!(is_clean_withdrawal_done(
        DoneStatus::ERROR | DoneStatus::IN_XACT
    ));
    assert!(!is_clean_withdrawal_done(
        DoneStatus::ERROR | DoneStatus::RPC_IN_BATCH
    ));
    assert!(!is_clean_withdrawal_done(
        DoneStatus::ERROR | DoneStatus::MORE
    ));
    assert!(!is_clean_withdrawal_done(
        DoneStatus::ERROR | DoneStatus::ATTN
    ));
    assert!(!is_clean_withdrawal_done(
        DoneStatus::ERROR | DoneStatus::SERVER_ERROR
    ));

    let envchange_rollback: [u8; 14] = [
        0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08, 0x88, 0x77, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let info_token: [u8; 17] = [
        0xAB, 0x0E, 0x00, 0x25, 0x0E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];

    let non_eom_tabular = |payload: &[u8]| {
        let mut p = tds_tabular_packet(payload);
        p[1] = 0x00; // non-EOM
        p
    };

    // (a) Split non-EOM `DONE_ERROR` + empty EOM tail -> drains cleanly, re-arms reset,
    // check-in keeps mux alive and sibling survives!
    {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let (ok, ()) = tokio::join!(client.test_withdraw_partial_reset_message(), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                    break;
                }
            }
            let p1 = non_eom_tabular(&tds_done_token(0x0002, 0));
            let p2 = tds_tabular_packet(&[]); // empty EOM tail
            for (seq, pkt) in [(1u32, &p1), (2u32, &p2)] {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(pkt).await.unwrap();
            }
        });
        assert!(ok, "split non-EOM DONE_ERROR + empty EOM must succeed");
        settle_carrier_guard(&mut client, &mut op.reset_guard);
        mars.checkin_client(client);
        drop(op);
        assert!(!mars.is_dead(), "mux must stay alive after split EOM tail");
        assert!(mars.reset_pending(), "reset must be re-armed");
        assert_eq!(mars.cached_session_count(), 1);
    }

    // (b) Missing / timed-out empty EOM tail -> fails closed and retires mux.
    {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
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

        let dl = tokio::time::Instant::now() + Duration::from_millis(80);
        let (ok, ()) = tokio::join!(
            client.test_withdraw_partial_reset_message_with_deadline(Some(dl)),
            async {
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await;
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                        break;
                    }
                }
                // Send non-EOM DONE_ERROR and NEVER send the empty EOM tail!
                let p1 = non_eom_tabular(&tds_done_token(0x0002, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&p1).await.unwrap();
            }
        );
        assert!(!ok, "missing EOM tail must fail closed");
        assert!(mars.is_dead());
        drop(client);
        drop(op);
    }

    // (c) Same-packet trailing ENVCHANGE after DONE_ERROR in one EOM packet -> fails closed.
    // (d) Separately queued stale SMP DATA frame after clean DONE_ERROR EOM -> fails closed.
    // (e) DONE(0x0082) (`DONE_ERROR | RPC_IN_BATCH`) + DONE(0x0002) -> fails closed.
    for (case, frames) in [
        (
            "same_packet_trailing_envchange",
            vec![tds_tabular_packet(
                &[&tds_done_token(0x0002, 0)[..], &envchange_rollback[..]].concat(),
            )],
        ),
        (
            "queued_stale_frame_after_eom",
            vec![
                tds_tabular_packet(&tds_done_token(0x0002, 0)),
                tds_tabular_packet(&envchange_rollback),
            ],
        ),
        (
            "done_rpc_in_batch_0x0082_then_done_error",
            vec![tds_tabular_packet(
                &[
                    &tds_done_token(0x0082, 0)[..],
                    &tds_done_token(0x0002, 0)[..],
                ]
                .concat(),
            )],
        ),
    ] {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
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

        let (ok, ()) = tokio::join!(client.test_withdraw_partial_reset_message(), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                    break;
                }
            }
            for (idx, pkt) in frames.iter().enumerate() {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), (idx + 1) as u32, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(pkt).await.unwrap();
            }
        });
        assert!(!ok, "{case}: must fail closed");
        assert!(mars.is_dead(), "{case}: must retire shared mux");
        assert!(
            !client.take_mars_reset_withdrawn(),
            "{case}: must NOT hand back reset"
        );
        drop(client);
        drop(op);
    }

    // (f1) Eager retirement BEFORE awaiting suffix on NoReset withdrawal with active txn D:
    // Server sends ONLY `ENVCHANGE 10(D)` (non-EOM) and withholds terminal `DONE`.
    // Withdrawal must immediately return `false` and retire `mars` so a sibling cannot admit.
    {
        let (mars, mut server) = recoverable_mars();
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x7788, true)
            .unwrap();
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

        let (ok, ()) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(2),
                client.test_withdraw_partial_reset_message(),
            ),
            async {
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await;
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                        break;
                    }
                }
                // Send ONLY non-EOM ENVCHANGE 10(0x7788) and hold the suffix forever!
                let p1 = non_eom_tabular(&envchange_rollback);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&p1).await.unwrap();
            }
        );
        assert!(!ok.expect("must retire immediately without waiting for terminal DONE"));
        assert!(mars.is_dead(), "must retire immediately on ENVCHANGE 10");
        // Even BEFORE dropping `client` or `op`, a concurrent sibling must be refused!
        let sib = mars.admit_request(None, true, None, None).await;
        assert!(matches!(sib, Err(Error::ConnectionClosed(_))));
        drop(client);
        drop(op);
    }

    // (f2) Dropping a parked NoReset withdrawal future mid-await retires `mars`
    // immediately via `MarsWithdrawalGuard`, before `client` or `op` is dropped!
    {
        let (mars, mut server) = recoverable_mars();
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x7788, true)
            .unwrap();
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

        {
            let withdraw_fut = client.test_withdraw_partial_reset_message();
            tokio::pin!(withdraw_fut);
            // Drive until EOM | IGNORE hits the wire and withdrawal parks awaiting reply.
            let (polled, ()) = tokio::join!(
                async {
                    for _ in 0..8 {
                        if futures::poll!(&mut withdraw_fut).is_ready() {
                            return true;
                        }
                        tokio::task::yield_now().await;
                    }
                    false
                },
                async {
                    loop {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data
                            && hdr.sid == sid
                            && payload[1] & 0x03 == 0x03
                        {
                            break;
                        }
                    }
                }
            );
            assert!(!polled, "withdrawal must be parked waiting for server DONE");
            // Drop `withdraw_fut` right here while `client` and `op` remain alive!
        }
        assert!(
            mars.is_dead(),
            "dropping parked withdrawal future must immediately retire mars"
        );
        let sib = mars.admit_request(None, true, None, None).await;
        assert!(matches!(sib, Err(Error::ConnectionClosed(_))));
        drop(client);
        drop(op);
    }

    // (f3) Control: INFO-only prefix (non-EOM) + DONE(DONE_ERROR) (EOM) on NoReset
    // with active txn D completes cleanly and preserves txn D!
    {
        let (mars, mut server) = recoverable_mars();
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x7788, true)
            .unwrap();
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

        let (ok, ()) = tokio::join!(client.test_withdraw_partial_reset_message(), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                    break;
                }
            }
            let p1 = non_eom_tabular(&info_token);
            let p2 = tds_tabular_packet(&tds_done_token(0x0002, 0));
            for (seq, pkt) in [(1u32, &p1), (2u32, &p2)] {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(pkt).await.unwrap();
            }
        });
        assert!(ok, "INFO prefix + DONE_ERROR must succeed");
        assert!(!mars.is_dead());
        assert_eq!(mars.txn_state.lock().unwrap().descriptor(), 0x7788);
        mars.checkin_client(client);
        drop(op);
    }
}

/// Regression: physical EOF while an idle cached session (`Client` or
/// `Transport`) holds unsolicited unread `DATA` (`DONE_SRVERROR` + `FIN` or
/// unread `ENVCHANGE`) must publish `BrokenUnrecoverable` (never `BrokenIdle`),
/// whereas clean `FIN` + EOF or plain idle + EOF must preserve `BrokenIdle`.
#[tokio::test]
async fn physical_eof_with_dirty_cached_session_publishes_broken_unrecoverable_not_broken_idle() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Valid MS-TDS 2.2.7.9 ENVCHANGE Database token: 11-byte body
    // (type=1, newlen=2 + "db" UTF-16LE, oldlen=2 + "ma" UTF-16LE).
    let envchange_db: [u8; 14] = [
        0xE3, 0x0B, 0x00, 0x01, 0x02, b'd', 0x00, b'b', 0x00, 0x02, b'm', 0x00, b'a', 0x00,
    ];

    for via_client in [true, false] {
        for (case, payload_and_fin, expect_broken_idle) in [
            (
                "done_srverror_plus_fin_then_eof",
                Some((tds_tabular_packet(&tds_done_token(0x0102, 0)), true)),
                false,
            ),
            (
                "unread_envchange_data_then_eof",
                Some((tds_tabular_packet(&envchange_db), false)),
                false,
            ),
            ("clean_fin_then_eof", None, true),
        ] {
            let label = format!("via_client={via_client} {case}");
            let (mars, mut server) = recoverable_mars();
            let sid = if via_client {
                let client = mars.build_session_client(None).unwrap();
                let sid = client
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                mars.checkin_client(client);
                sid
            } else {
                let transport = mars.checkout_session().unwrap();
                let sid = transport.smp_session_for_test().sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                mars.checkin_session(transport);
                sid
            };
            assert_eq!(mars.cached_session_count(), 1, "{label}");

            match payload_and_fin {
                Some((pkt, send_fin)) => {
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&pkt).await.unwrap();
                    if send_fin {
                        let mut fin = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                        server.write_all(&fin).await.unwrap();
                    }
                }
                None => {
                    let mut fin = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
                    server.write_all(&fin).await.unwrap();
                }
            }
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            assert!(mux.see_arrived().await, "{label}");

            // Physical EOF on idle connection!
            drop(server);
            driver_ended(&mux).await;

            assert_eq!(mars.cached_session_count(), 0, "{label}");
            assert_eq!(
                mars.awaits_recovery(),
                expect_broken_idle,
                "{label}: awaits_recovery mismatch"
            );
            assert_eq!(
                mars.is_dead(),
                !expect_broken_idle,
                "{label}: is_dead mismatch"
            );
        }
    }
}

/// Regression: when `probe_smp_arrived()` returns `ReuseProbe::Busy` after a
/// MARS withdrawal EOM (partial frame in `io.rx` or inline dispatch budget
/// exhausted), `withdraw_mars_sent_message` must await catch-up within
/// `effective_deadline` so hidden trailing same-SID `DATA` fails closed (and
/// held partial frames time out or retire on drop) without blanket-rejecting
/// unrelated busy-live sibling frames.
#[tokio::test]
async fn mars_withdrawal_busy_catches_up_partial_and_backlog_trailing_data_without_rejecting_busy_siblings()
 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let trailing_env: [u8; 14] = [
        0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08, 0x88, 0x77, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    // (a) Split same-SID trailing DATA (SMP header + partial payload held past
    // EOM -> `InlineRead::Incomplete` -> `ReuseProbe::Busy`): must time out and
    // retire with zero reset hand-back.
    {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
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

        let dl = tokio::time::Instant::now() + Duration::from_millis(80);
        let (ok, ()) = tokio::join!(
            client.test_withdraw_partial_reset_message_with_deadline(Some(dl)),
            async {
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await;
                    if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                        break;
                    }
                }
                let done_pkt = tds_tabular_packet(&tds_done_token(0x0002, 0));
                let trailing_pkt = tds_tabular_packet(&trailing_env);
                let mut h1 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h1);
                let mut h2 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, trailing_pkt.len(), 2, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h2);
                // Write complete DONE_ERROR EOM + partial trailing frame (header + 4 bytes), holding the rest!
                let mut coalesced = Vec::new();
                coalesced.extend_from_slice(&h1);
                coalesced.extend_from_slice(&done_pkt);
                coalesced.extend_from_slice(&h2);
                coalesced.extend_from_slice(&trailing_pkt[..4]);
                server.write_all(&coalesced).await.unwrap();
            }
        );
        assert!(!ok, "held partial trailing frame must fail closed");
        assert!(mars.is_dead());
        assert!(!client.take_mars_reset_withdrawn());
        drop(client);
        drop(op);
    }

    // (b) Beyond-inline-budget backlog (60 frames > MAX_INLINE_FRAMES=8, inside
    // the 64-frame base receive window):
    //   - `same_sid_trailing = true`: trailing same-SID DATA sits behind 60 sibling frames -> fails closed!
    //   - `same_sid_trailing = false`: 60 unrelated sibling frames only -> succeeds cleanly!
    for same_sid_trailing in [true, false] {
        let case = format!("same_sid_trailing={same_sid_trailing}");
        let (mux, mars, mut server) = growing_mars(256);
        let sibling_session = mux.open_session().unwrap();
        let sib_sid = sibling_session.sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let (ok, ()) = tokio::join!(client.test_withdraw_partial_reset_message(), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                    break;
                }
            }
            let done_pkt = tds_tabular_packet(&tds_done_token(0x0002, 0));
            let sib_pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut batch = Vec::new();
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, done_pkt.len(), 1, 64)
                .unwrap()
                .encode(&mut h);
            batch.extend_from_slice(&h);
            batch.extend_from_slice(&done_pkt);
            // 60 sibling DATA frames exceed MAX_INLINE_FRAMES (8) within the 64-frame window.
            for seq in 1u32..=60 {
                SmpHeader::data(sib_sid, sib_pkt.len(), seq, 64)
                    .unwrap()
                    .encode(&mut h);
                batch.extend_from_slice(&h);
                batch.extend_from_slice(&sib_pkt);
            }
            if same_sid_trailing {
                let trail = tds_tabular_packet(&trailing_env);
                SmpHeader::data(sid, trail.len(), 2, 64)
                    .unwrap()
                    .encode(&mut h);
                batch.extend_from_slice(&h);
                batch.extend_from_slice(&trail);
            }
            server.write_all(&batch).await.unwrap();
        });

        assert_eq!(ok, !same_sid_trailing, "{case}");
        if same_sid_trailing {
            assert!(
                mars.is_dead(),
                "{case}: must retire on hidden trailing DATA"
            );
            assert!(!client.take_mars_reset_withdrawn(), "{case}");
        } else {
            assert!(
                !mars.is_dead(),
                "{case}: busy sibling frames must not retire"
            );
            settle_carrier_guard(&mut client, &mut op.reset_guard);
            assert!(mars.reset_pending(), "{case}: reset must re-arm");
        }
        drop(client);
        drop(op);
        drop(sibling_session);
    }

    // (c) Dropping the withdrawal future while parked in `Busy` catch-up (held
    // partial frame) immediately retires `mars` via `MarsWithdrawalGuard`.
    {
        let (mars, mut server) = recoverable_mars();
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x8899, true)
            .unwrap();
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

        {
            let fut = client.test_withdraw_partial_reset_message();
            tokio::pin!(fut);
            let (ready, ()) = tokio::join!(
                async {
                    for _ in 0..16 {
                        if futures::poll!(&mut fut).is_ready() {
                            return true;
                        }
                        tokio::task::yield_now().await;
                    }
                    false
                },
                async {
                    loop {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data
                            && hdr.sid == sid
                            && payload[1] & 0x03 == 0x03
                        {
                            break;
                        }
                    }
                    let done_pkt = tds_tabular_packet(&tds_done_token(0x0002, 0));
                    let trailing_pkt = tds_tabular_packet(&trailing_env);
                    let mut h1 = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h1);
                    let mut h2 = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, trailing_pkt.len(), 2, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h2);
                    let mut coalesced = Vec::new();
                    coalesced.extend_from_slice(&h1);
                    coalesced.extend_from_slice(&done_pkt);
                    coalesced.extend_from_slice(&h2);
                    coalesced.extend_from_slice(&trailing_pkt[..3]);
                    server.write_all(&coalesced).await.unwrap();
                }
            );
            assert!(!ready, "must stay parked in Busy catch-up");
            // Drop `fut` while `client` and `op` are still alive!
        }
        assert!(
            mars.is_dead(),
            "dropping withdrawal during Busy catch-up must retire mars immediately"
        );
        let sib = mars.admit_request(None, true, None, None).await;
        assert!(matches!(sib, Err(Error::ConnectionClosed(_))));
        drop(client);
        drop(op);
    }
}

/// Regression: MARS withdrawal is bounded to strictly ONE TDS message (failing
/// on premature EOM after `INFO`, empty EOM, or mid-token EOM even when a
/// second `DONE_ERROR` EOM follows) AND arms `MarsWithdrawalGuard` before
/// flushing `EOM | IGNORE` (so dropping during blocked `IGNORE` flush retires
/// immediately and an already-expired deadline sends zero `IGNORE` bytes).
#[tokio::test]
async fn mars_withdrawal_bounds_single_message_eom_and_guards_ignore_flush() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let info_token: [u8; 17] = [
        0xAB, 0x0E, 0x00, 0x25, 0x0E, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];

    // (a) Premature EOM variants: INFO-only EOM (alone and with second DONE_ERROR EOM),
    // empty EOM + second DONE_ERROR EOM, and mid-INFO EOM + second EOM.
    for (case, packets) in [
        (
            "info_only_eom_then_done_error_eom",
            vec![
                tds_tabular_packet(&info_token),
                tds_tabular_packet(&tds_done_token(0x0002, 0)),
            ],
        ),
        ("info_only_eom_alone", vec![tds_tabular_packet(&info_token)]),
        (
            "empty_eom_then_done_error_eom",
            vec![
                tds_tabular_packet(&[]),
                tds_tabular_packet(&tds_done_token(0x0002, 0)),
            ],
        ),
        (
            "mid_info_eom_then_rest_and_done_error",
            vec![
                tds_tabular_packet(&info_token[..5]),
                tds_tabular_packet(&[&info_token[5..], &tds_done_token(0x0002, 0)].concat()),
            ],
        ),
    ] {
        let (mars, mut server) = recoverable_mars();
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x4455, true)
            .unwrap();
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

        let (ok, ()) = tokio::join!(client.test_withdraw_partial_reset_message(), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                    break;
                }
            }
            for (idx, pkt) in packets.iter().enumerate() {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), (idx + 1) as u32, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(pkt).await.unwrap();
            }
        });
        assert!(!ok, "{case}: premature EOM must fail closed");
        assert!(mars.is_dead(), "{case}: must retire shared mux");
        let sib = mars.admit_request(None, true, None, None).await;
        assert!(
            matches!(sib, Err(Error::ConnectionClosed(_))),
            "{case}: NoReset sibling must be refused"
        );
        drop(client);
        drop(op);
    }

    // (b) Dropping the withdrawal future while `cancel_current_message()` is
    // blocked flushing `EOM | IGNORE` behind a wedged sibling immediately retires
    // `mars` BEFORE `client` or `op` is dropped (`5110920729`).
    {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x3344, true)
            .unwrap();
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        // Write packet 1 (non-EOM) and drain it on the peer so `mid_message == true`.
        let mut pw = crate::io::packet_writer::PacketWriter::new(
            PacketType::SqlBatch,
            client.transport.as_writer(),
            None,
            None,
        );
        let (write_res, ()) = tokio::join!(pw.write_async(&[0x41u8; 4096]), async {
            loop {
                let (hdr, _) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break;
                }
            }
        });
        write_res.unwrap();
        let suspended = pw.suspend();

        // Wedge `SmpDriver` behind `blocker` so `IGNORE` flush suspends!
        let busy = vec![0xEE; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        {
            let withdraw_fut = client.test_withdraw_suspended_with_deadline(suspended, None);
            tokio::pin!(withdraw_fut);
            assert!(
                futures::poll!(&mut withdraw_fut).is_pending(),
                "IGNORE flush must suspend behind wedged sibling"
            );
            // Drop `withdraw_fut` BEFORE `client` or `op` drops!
        }
        assert!(
            mars.is_dead(),
            "dropping withdrawal while IGNORE flush is parked must retire mars immediately"
        );
        let sib = mars.admit_request(None, true, None, None).await;
        assert!(matches!(sib, Err(Error::ConnectionClosed(_))));
        drop(client);
        drop(op);
    }

    // (c) Already-expired deadline before `IGNORE` flush sends ZERO `IGNORE` bytes and retires `mars`.
    {
        let (mars, mut server) = recoverable_mars();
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

        let mut pw = crate::io::packet_writer::PacketWriter::new(
            PacketType::SqlBatch,
            client.transport.as_writer(),
            None,
            None,
        );
        let (write_res, ()) = tokio::join!(pw.write_async(&[0x42u8; 4096]), async {
            loop {
                let (hdr, _) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break;
                }
            }
        });
        write_res.unwrap();
        let suspended = pw.suspend();

        let expired = tokio::time::Instant::now() - Duration::from_millis(1);
        let ok = client
            .test_withdraw_suspended_with_deadline(suspended, Some(expired))
            .await;
        assert!(!ok);
        assert!(mars.is_dead(), "expired withdrawal must retire mars");

        // Verify zero IGNORE packets were written to the peer before abort closed the stream.
        let mut first = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(2), server.read(&mut first))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            n, 0,
            "already-expired deadline must write zero IGNORE bytes"
        );
        drop(client);
        drop(op);
    }
}

/// Regression: MARS withdrawal enforces per-poll exact deadline gating
/// (`Instant::now() >= effective_deadline`, including fractional-millisecond
/// `+500µs` timer-wheel boundaries) across token reads, late empty EOM framing
/// tails, and post-EOM probing (`5110920772`).
#[tokio::test(start_paused = true)]
async fn mars_withdrawal_enforces_per_poll_exact_deadline_at_fractional_ms_boundary() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // (a) Pending-to-ready DONE_ERROR arriving +500µs past `effective_deadline`:
    // `bounded_wait` must reject on re-poll without completing withdrawal or re-arming reset.
    // (b) Pending-to-ready empty EOM tail arriving +500µs past `effective_deadline`
    // after a non-EOM DONE_ERROR: must reject without completing withdrawal or re-arming reset.
    for split_tail in [false, true] {
        let case = format!("split_tail={split_tail}");
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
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

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        let dl = tokio::time::Instant::now() + Duration::from_millis(10);
        let ok = {
            let fut = client.test_withdraw_partial_reset_message_with_deadline(Some(dl));
            tokio::pin!(fut);

            // Drive until IGNORE hits the wire (and for `split_tail`, non-EOM DONE_ERROR is consumed)
            // and the future parks awaiting the final packet.
            let (parked_ready, ()) = tokio::join!(
                async {
                    for _ in 0..16 {
                        if futures::poll!(&mut fut).is_ready() {
                            return true;
                        }
                        tokio::task::yield_now().await;
                    }
                    false
                },
                async {
                    loop {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data
                            && hdr.sid == sid
                            && payload[1] & 0x03 == 0x03
                        {
                            break;
                        }
                    }
                    if split_tail {
                        let mut p1 = tds_tabular_packet(&tds_done_token(0x0002, 0));
                        p1[1] = 0x00; // non-EOM
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&p1).await.unwrap();
                    }
                }
            );
            assert!(!parked_ready, "{case}: must park awaiting EOM packet");

            // Advance paused clock by 10ms + 500µs (sub-millisecond past deadline!)
            // AND deliver the ready EOM packet BEFORE re-polling `fut`.
            tokio::time::advance(Duration::from_micros(10_500)).await;
            let final_pkt = if split_tail {
                tds_tabular_packet(&[])
            } else {
                tds_tabular_packet(&tds_done_token(0x0002, 0))
            };
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(
                sid,
                final_pkt.len(),
                if split_tail { 2 } else { 1 },
                INITIAL_SMP_WINDOW,
            )
            .unwrap()
            .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&final_pkt).await.unwrap();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            assert!(mux.see_arrived().await, "{case}");

            // Now re-poll `fut`: the final EOM packet is already queued in `session.recv_queue`,
            // yet `Instant::now() >= dl` (+500µs) MUST win, fail closed, and retire `mars`!
            fut.await
        };
        assert!(
            !ok,
            "{case}: ready packet +500us past deadline must NOT succeed"
        );
        assert!(
            client
                .transport
                .as_network()
                .unwrap()
                .has_unframed_smp_bytes(),
            "{case}: per-poll exact bounded_wait must reject without consuming the late EOM packet"
        );
        assert!(mars.is_dead(), "{case}: must retire shared mux on expiry");
        assert!(
            !client.take_mars_reset_withdrawn(),
            "{case}: must NOT hand back reset on expiry"
        );
        let sib_res = tokio::time::timeout(Duration::from_secs(2), sibling_admit)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(sib_res, Err(Error::ConnectionClosed(_))),
            "{case}: waiting sibling must observe closure, got {:?}",
            sib_res.map(|_| ())
        );
        drop(client);
        drop(op);
    }
}

/// Regression: `settle_carrier_guard` (and reverse-order `ResetCarrierGuard::drop`)
/// must run dirty-refusal invalidation/retirement *while still holding
/// `ResetPhase::InFlight`* before waking waiting siblings — so a `DATA + FIN`
/// refusal with active transaction `D` immediately fails the waiting sibling
/// even when polled *between* `settle_carrier_guard` and `drop(client)`, while
/// a clean peer `FIN` wakes the sibling with descriptor `D` intact.
#[tokio::test]
async fn settle_carrier_guard_invalidates_dirty_refusal_before_waking_waiting_sibling() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (case, drop_send_fut, peer_sends_data, with_txn, reverse_drop_order) in [
        ("awaited_data_fin_txn_settle", false, true, true, false),
        ("dropped_data_fin_txn_settle", true, true, true, false),
        ("awaited_data_fin_notxn_settle", false, true, false, false),
        ("reverse_drop_order_data_fin_txn", false, true, true, true),
        ("awaited_clean_fin_txn_settle", false, false, true, false),
        ("dropped_clean_fin_txn_settle", true, false, true, false),
    ] {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        if with_txn {
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
                .unwrap();
        }
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(with_txn).unwrap();
        let expected_flag = if with_txn {
            PacketStatusFlags::ResetConnectionSkipTran as u8
        } else {
            PacketStatusFlags::ResetConnection as u8
        };
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        // Park a waiting sibling on `ResetPhase::InFlight`.
        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        // Wedge driver behind `blocker`.
        let busy = vec![0xAB; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= expected_flag;
        if drop_send_fut {
            {
                let send_fut = client.transport.as_writer().send(&pkt);
                tokio::pin!(send_fut);
                assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
            }
            if peer_sends_data {
                let stale = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(carrier_sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&stale).await.unwrap();
            }
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, u32::from(peer_sends_data), INITIAL_SMP_WINDOW)
                .encode(&mut fin);
            server.write_all(&fin).await.unwrap();

            let mut drain = vec![0u8; busy.len()];
            server.read_exact(&mut drain).await.unwrap();
            let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await;
                    if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                        assert_eq!(payload, b"sync", "{case}");
                        break;
                    }
                }
            });
            sync_res.unwrap();
        } else {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
            if peer_sends_data {
                let stale = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(carrier_sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&stale).await.unwrap();
            }
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, u32::from(peer_sends_data), INITIAL_SMP_WINDOW)
                .encode(&mut fin);
            server.write_all(&fin).await.unwrap();

            let mut drain = vec![0u8; busy.len()];
            server.read_exact(&mut drain).await.unwrap();
            let (send_res, sync_res, ()) =
                tokio::join!(send_fut, blocker.send_data(b"sync", None, None), async {
                    loop {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                            assert_eq!(payload, b"sync", "{case}");
                            break;
                        }
                    }
                });
            assert!(send_res.is_err(), "{case}");
            sync_res.unwrap();
        }
        assert!(
            op.reset_guard.as_ref().unwrap().was_refused_unstamped(),
            "{case}"
        );

        // Settle guard (or drop `op` first in reverse order) — AND KEEP `client`
        // ALIVE while polling the waiting sibling!
        let before_env_count = mars.with_env(SharedEnvState::database_change_count);
        if reverse_drop_order {
            drop(op);
        } else {
            settle_carrier_guard(&mut client, &mut op.reset_guard);
        }

        // Poll sibling BEFORE `drop(client)`!
        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling must wake")
            .unwrap();

        if peer_sends_data && with_txn {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{case}: sibling must be rejected BEFORE drop(client), got {:?}",
                sib_res.map(|_| ())
            );
            assert!(mars.is_dead(), "{case}");
        } else if peer_sends_data {
            assert!(
                mars.with_env(SharedEnvState::is_uncertain),
                "{case}: env must already be uncertain before sibling wakes"
            );
            assert!(
                mars.session_recovery_disabled(),
                "{case}: recovery must already be disabled before sibling wakes"
            );
            assert_eq!(
                mars.with_env(SharedEnvState::database_change_count),
                before_env_count.wrapping_add(1),
                "{case}"
            );
            let sib_op = sib_res.unwrap();
            sib_op.reset_guard.unwrap().mark_acknowledged();
            // Now drop `client` and verify NO duplicate invalidation runs!
            drop(client);
            assert_eq!(
                mars.with_env(SharedEnvState::database_change_count),
                before_env_count.wrapping_add(1),
                "{case}: drop(client) must not double-invalidate"
            );
            continue;
        } else {
            // Clean FIN refusal: sibling wakes BEFORE drop(client), claims retry reset,
            // and preserves descriptor 0x55AA!
            let sib_op = sib_res.unwrap();
            assert_eq!(
                sib_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                Some(ResetConnectionMode::ResetSkipTran),
                "{case}"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            assert!(!mars.with_env(SharedEnvState::is_uncertain), "{case}");
            assert!(!mars.session_recovery_disabled(), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
        drop(client);
    }
}

/// Regression: if `effective_deadline` expires *during* the final post-EOM
/// `probe_smp_arrived()` call, withdrawal must still time out and retire `mars`
/// without handing back the reset (`5110920772`).
#[tokio::test]
async fn mars_withdrawal_rejects_deadline_expired_during_post_eom_probe() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

    type ReadHook = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    struct PostEomProbeStream {
        inner: tokio::io::DuplexStream,
        hook_on_post_eom_probe: ReadHook,
    }
    impl AsyncRead for PostEomProbeStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for PostEomProbeStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }
    impl Stream for PostEomProbeStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
        // Only `read_inline_for_reuse` (`probe_smp_arrived`) invokes
        // `is_connection_dead` on `Poll::Pending`, never `SmpDriver` or
        // `drain_withdrawal_answer`.
        fn is_connection_dead(&self) -> bool {
            if let Some(cb) = self.hook_on_post_eom_probe.lock().unwrap().take() {
                cb();
            }
            false
        }
    }

    let (client_stream, mut server) = duplex(64 * 1024);
    let hook: ReadHook = Arc::new(std::sync::Mutex::new(None));
    let fired = Arc::new(AtomicBool::new(false));
    let mux = SmpMultiplexer::start(
        Box::new(PostEomProbeStream {
            inner: client_stream,
            hook_on_post_eom_probe: Arc::clone(&hook),
        }),
        INITIAL_SMP_WINDOW,
    );
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &create_test_negotiated_settings_internal(),
        RecoveryContext::new(),
    );
    mars.try_prepare_reset(false).unwrap();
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

    let dl = tokio::time::Instant::now() + Duration::from_millis(500);
    let hook_for_server = Arc::clone(&hook);
    let fired_for_hook = Arc::clone(&fired);
    let (ok, ()) = tokio::join!(
        client.test_withdraw_partial_reset_message_with_deadline(Some(dl)),
        async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                    break;
                }
            }
            let done_pkt = tds_tabular_packet(&tds_done_token(0x0002, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            *hook_for_server.lock().unwrap() = Some(Box::new(move || {
                fired_for_hook.store(true, Ordering::Release);
                while tokio::time::Instant::now() < dl {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }));
            server.write_all(&h).await.unwrap();
            server.write_all(&done_pkt).await.unwrap();
        }
    );
    assert!(
        fired.load(Ordering::Acquire),
        "hook must fire during post-EOM probe"
    );
    assert!(
        !ok,
        "deadline expiring during post-EOM probe must fail closed"
    );
    assert!(mars.is_dead());
    assert!(!client.take_mars_reset_withdrawn());
    drop(client);
    drop(op);
    drop(server);
}

/// Regression: dirty-refusal disposal and invalidation must be strictly
/// once-only across BOTH `settle_carrier_guard` -> `checkin_client` AND reverse
/// `drop(op)` -> `drop(client)` / `checkin_client` — exactly 1 env epoch bump,
/// 1 real (non-empty) `NegotiatedSettings` recycle, and a sibling transaction
/// started *between* the two calls survives intact.
#[tokio::test]
async fn dirty_refusal_disposes_and_invalidates_once_protecting_later_sibling_transaction() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for sequence in [
        "settle_then_checkin",
        "reverse_drop_then_drop",
        "reverse_drop_then_checkin",
    ] {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mut tmpl_ns = create_test_negotiated_settings_internal();
        let expected_cid = uuid::Uuid::from_u128(0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF01);
        tmpl_ns.client_connection_id = expected_cid;
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &tmpl_ns,
            RecoveryContext::new(),
        );
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{sequence}");

        // Wedge driver behind `blocker` and inject stale DATA + FIN refusal.
        let busy = vec![0xBC; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{sequence}");
        }
        let stale = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(carrier_sid, stale.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&stale).await.unwrap();
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(carrier_sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{sequence}");
                    break;
                }
            }
        });
        sync_res.unwrap();
        assert!(
            op.reset_guard.as_ref().unwrap().was_refused_unstamped(),
            "{sequence}"
        );

        let before_epoch = mars.with_env(SharedEnvState::database_change_count);
        if sequence == "settle_then_checkin" {
            settle_carrier_guard(&mut client, &mut op.reset_guard);
        } else {
            drop(op);
        }
        assert_eq!(
            mars.with_env(SharedEnvState::database_change_count),
            before_epoch.wrapping_add(1),
            "{sequence}: first disposal must increment env epoch once"
        );

        // Waiting sibling wakes, acknowledges reset, and STARTS A NEW TRANSACTION `0x9999`
        // *before* the old failed carrier client is checked in or dropped!
        let sib_op = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        sib_op.reset_guard.unwrap().mark_acknowledged();
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x9999, true)
            .unwrap();

        // Now complete the second teardown step (`checkin_client` or `drop(client)`).
        match sequence {
            "settle_then_checkin" | "reverse_drop_then_checkin" => mars.checkin_client(client),
            "reverse_drop_then_drop" => drop(client),
            _ => unreachable!(),
        }

        // Exactly 1 env epoch increment, 1 real (non-empty) settings recycle,
        // and the sibling's new transaction `0x9999` + shared mux survive!
        assert_eq!(
            mars.with_env(SharedEnvState::database_change_count),
            before_epoch.wrapping_add(1),
            "{sequence}: must NOT run a second invalidation"
        );
        {
            let spares = mars.spare_settings.lock().unwrap();
            assert_eq!(
                spares.len(),
                1,
                "{sequence}: must recycle exactly 1 settings"
            );
            assert_eq!(
                spares[0].client_connection_id, expected_cid,
                "{sequence}: recycled settings must be real, not an empty stand-in"
            );
        }
        assert!(
            !mars.is_dead(),
            "{sequence}: sibling's new transaction must NOT be killed by old refusal"
        );
        assert_eq!(
            mars.txn_state.lock().unwrap().descriptor(),
            0x9999,
            "{sequence}"
        );
    }
}

/// Regression: reverse-order `drop(op)` before `drop(client)` with active
/// transaction `D` must still detect dirty refusals when (a) `SmpDriver` refused
/// on an 8-byte `DATA` header prefix in `io.rx` (`session.recv_queue` still empty)
/// or (b) `frame_previous_response` / `require_drained` rejected pre-enqueue
/// (`on_reset_enqueued` never fired), failing the waiting sibling immediately
/// before `drop(client)` — while clean peer `FIN` still re-arms and preserves `D`.
#[tokio::test]
async fn reverse_drop_invalidates_rx_prefix_and_pre_enqueue_dirty_refusals_before_waking_sibling() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for trigger in [
        "rx_8byte_prefix",
        "pre_enqueue_dirty",
        "dequeued_into_read_buffer",
        "clean_fin_control",
    ] {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(true).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{trigger}");

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnectionSkipTran as u8;

        match trigger {
            "rx_8byte_prefix" => {
                // Wedge driver behind `blocker`, queue reset start, drop future,
                // then deliver ONLY the first 8 bytes of an SMP DATA header for
                // `carrier_sid` so `io.rx` holds the prefix while `recv_queue` is empty!
                let busy = vec![0xCD; 1024];
                blocker
                    .send_data_with_hook(&busy, None, None, false, false, || {})
                    .await
                    .unwrap();
                let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut sib_hdr).await.unwrap();

                {
                    let send_fut = client.transport.as_writer().send(&pkt);
                    tokio::pin!(send_fut);
                    assert!(futures::poll!(&mut send_fut).is_pending(), "{trigger}");
                }
                let mut data_hdr = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(carrier_sid, 21, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut data_hdr);
                // Write ONLY 8 bytes (SMID + FLAGS + SID + LENGTH): never completes a frame,
                // so `session.has_queued_recv_bytes()` stays `false` while `holds_payload_for(rx, sid)` is `true`!
                server.write_all(&data_hdr[..8]).await.unwrap();

                let mut drain = vec![0u8; busy.len()];
                server.read_exact(&mut drain).await.unwrap();
                let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
                    loop {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                            assert_eq!(payload, b"sync", "{trigger}");
                            break;
                        }
                    }
                });
                sync_res.unwrap();
                assert!(
                    !client
                        .transport
                        .as_network()
                        .unwrap()
                        .smp_session_for_test()
                        .has_queued_recv_bytes(),
                    "{trigger}: recv_queue must be empty (prefix sits in io.rx)"
                );
                assert!(
                    op.reset_guard.as_ref().unwrap().was_refused_dirty(),
                    "{trigger}: TrackedSendHandle must record dirty refusal from io.rx prefix"
                );
            }
            "pre_enqueue_dirty" => {
                // Deliver unsolicited DATA BEFORE `send()` so `frame_previous_response`
                // rejects pre-enqueue and `on_reset_enqueued` NEVER fires (`dispatched == false`).
                let stale = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(carrier_sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&stale).await.unwrap();
                assert!(mux.see_arrived().await);
                let err = client.transport.as_writer().send(&pkt).await.unwrap_err();
                assert!(matches!(err, Error::ProtocolError(_)), "{err:?}");
                assert!(
                    !op.reset_guard.as_ref().unwrap().was_refused_unstamped(),
                    "{trigger}: pre-enqueue rejection never fired on_reset_enqueued"
                );
            }
            "dequeued_into_read_buffer" => {
                // Deliver unsolicited DATA and dequeue it out of `session.recv_queue`
                // into `SmpTransportIo::pending` / `tds_read_buffer` (`5111362196`):
                // `session.has_queued_recv_bytes()` is now `false`, yet reverse
                // `drop(op)` must still detect the dirty carrier and retire txn `D`!
                let stale = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(carrier_sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&stale).await.unwrap();
                assert!(mux.see_arrived().await);
                // Read 1 byte into `tds_read_buffer` so `SmpTransportIo::poll_read`
                // empties `session.recv_queue` into `tds_read_buffer` / `pending`.
                let _ = crate::io::packet_reader::TdsPacketReader::read_byte(
                    client.transport.as_network_mut().unwrap(),
                )
                .await
                .unwrap();
                assert!(
                    !client
                        .transport
                        .as_network()
                        .unwrap()
                        .smp_session_for_test()
                        .has_queued_recv_bytes(),
                    "{trigger}: session.recv_queue must be empty after dequeue"
                );
            }
            "clean_fin_control" => {
                let busy = vec![0xCE; 1024];
                blocker
                    .send_data_with_hook(&busy, None, None, false, false, || {})
                    .await
                    .unwrap();
                let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut sib_hdr).await.unwrap();
                {
                    let send_fut = client.transport.as_writer().send(&pkt);
                    tokio::pin!(send_fut);
                    assert!(futures::poll!(&mut send_fut).is_pending(), "{trigger}");
                }
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(carrier_sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&fin).await.unwrap();
                let mut drain = vec![0u8; busy.len()];
                server.read_exact(&mut drain).await.unwrap();
                let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
                    loop {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                            assert_eq!(payload, b"sync", "{trigger}");
                            break;
                        }
                    }
                });
                sync_res.unwrap();
                assert!(op.reset_guard.as_ref().unwrap().was_refused_unstamped());
                assert!(!op.reset_guard.as_ref().unwrap().was_refused_dirty());
            }
            _ => unreachable!(),
        }

        // Reverse drop order: drop `op` BEFORE `client` and poll waiting sibling immediately!
        drop(op);
        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling must wake")
            .unwrap();
        if trigger == "clean_fin_control" {
            let sib_op = sib_res.unwrap();
            assert_eq!(
                sib_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                Some(ResetConnectionMode::ResetSkipTran)
            );
            assert_eq!(mars.txn_state.lock().unwrap().descriptor(), 0x55AA);
            assert!(!mars.is_dead());
            sib_op.reset_guard.unwrap().mark_acknowledged();
        } else {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{trigger}: reverse drop must retire before waking sibling, got {:?}",
                sib_res.map(|_| ())
            );
            assert!(mars.is_dead(), "{trigger}");
        }
        drop(client);
    }
}

/// Regression: with NO active transaction, queued `DONE_SRVERROR + FIN` behind
/// a dropped reset send must retire the shared mux *immediately* before waking
/// a waiting sibling on BOTH reverse `drop(op)` before `drop(client)` AND normal
/// `settle_carrier_guard` — whereas an ordinary non-fatal `DONE + FIN` keeps
/// the mux alive and hands the retry reset to the sibling.
#[tokio::test]
async fn reverse_drop_and_settle_retire_immediately_on_queued_done_srverror_without_active_txn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (case, fatal_done, reverse_drop) in [
        ("reverse_drop_done_srverror_fin", true, true),
        ("settle_done_srverror_fin", true, false),
        ("reverse_drop_ordinary_done_fin_control", false, true),
    ] {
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
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        let busy = vec![0xDE; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
        }

        let done_status = if fatal_done { 0x0102 } else { 0x0000 };
        let reply = tds_tabular_packet(&tds_done_token(done_status, 0));
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(carrier_sid, reply.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&reply).await.unwrap();
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(carrier_sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{case}");
                    break;
                }
            }
        });
        sync_res.unwrap();
        assert!(op.reset_guard.as_ref().unwrap().was_refused_unstamped());

        if reverse_drop {
            drop(op);
        } else {
            settle_carrier_guard(&mut client, &mut op.reset_guard);
        }

        // Poll sibling BEFORE `drop(client)`!
        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .unwrap()
            .unwrap();
        if fatal_done {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{case}: DONE_SRVERROR + FIN must retire before waking sibling, got {:?}",
                sib_res.map(|_| ())
            );
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert!(!mars.is_dead(), "{case}");
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
        drop(client);
    }
}

/// Regression: `withdraw_mars_sent_message` propagates `effective_deadline`
/// through `PacketWriter` -> `NetworkWriter::send_until` -> `send_smp_until`,
/// so `entry.core` mutex contention crossing `effective_deadline` inside
/// `write_inline` emits zero `EOM | IGNORE` bytes and retires `mars`.
#[tokio::test(start_paused = true)]
async fn mars_withdrawal_ignore_send_enforces_under_lock_smp_deadline_across_core_contention() {
    use tokio::io::AsyncReadExt;

    let (mars, mut server) = recoverable_mars();
    mars.try_prepare_reset(false).unwrap();
    let op = mars.admit_request(None, true, None, None).await.unwrap();
    let mut client = mars.build_admitted_client(&op).unwrap();
    let session_weak = client
        .transport
        .as_network()
        .and_then(NetworkTransport::smp_session_weak)
        .unwrap();
    let sid = client
        .transport
        .as_network()
        .unwrap()
        .smp_session_for_test()
        .sid();
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut syn).await.unwrap();

    // Send packet 1 (non-EOM) and drain it on `server`.
    let mut pw = crate::io::packet_writer::PacketWriter::new(
        PacketType::SqlBatch,
        client.transport.as_writer(),
        None,
        None,
    );
    let (write_res, ()) = tokio::join!(pw.write_async(&[0x51u8; 4096]), async {
        loop {
            let (hdr, _) = read_peer_frame(&mut server).await;
            if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                break;
            }
        }
    });
    write_res.unwrap();
    let suspended = pw.suspend();

    // Hold `entry.core` on a helper thread so `write_inline` passes its entry
    // check, fires `set_before_write_inline_core_lock`, and blocks on `entry.core`
    // while we advance paused time past `effective_deadline`.
    let dl = tokio::time::Instant::now() + Duration::from_millis(10);
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (unlock_tx, unlock_rx) = std::sync::mpsc::channel::<()>();
    let session_for_holder = session_weak.upgrade().unwrap();
    let holder = std::thread::spawn(move || {
        let _core_guard = session_for_holder.lock_core_for_test();
        locked_tx.send(()).unwrap();
        unlock_rx.recv().unwrap();
    });
    locked_rx.recv().unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let handle = tokio::runtime::Handle::current();
    let worker = std::thread::spawn(move || {
        let _rt = handle.enter();
        crate::connection::transport::smp::set_before_write_inline_core_lock(move || {
            entered_tx.send(()).unwrap();
        });
        let polled = {
            let fut = client.test_withdraw_suspended_with_deadline(suspended, Some(dl));
            tokio::pin!(fut);
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            std::future::Future::poll(fut.as_mut(), &mut cx)
        };
        (polled, client)
    });

    entered_rx.recv().unwrap();
    tokio::time::advance(Duration::from_millis(15)).await;
    unlock_tx.send(()).unwrap();
    holder.join().unwrap();

    let (polled, mut client) = worker.join().unwrap();
    assert_eq!(
        polled,
        std::task::Poll::Ready(false),
        "under-lock deadline expiry inside write_inline must reject IGNORE send"
    );
    assert!(mars.is_dead(), "failed IGNORE send must retire mars");
    assert!(!client.take_mars_reset_withdrawn());

    // Confirm ZERO `EOM | IGNORE` DATA frames ever hit the wire before abort closed the stream.
    let mut first = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(2), server.read(&mut first))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 0, "under-lock expired IGNORE must write zero wire bytes");
    drop(client);
    drop(op);
}

/// Regression: MARS withdrawal validates complete `INFO` tokens against the
/// `MS-TDS 2.2.7.13` `buffered_info_token` layout (rejecting `AB 00 00`,
/// truncated `INFO`, mismatched declared length, and unpaired UTF-16 surrogates),
/// while still accepting a structurally valid `INFO` token split across non-EOM
/// packets followed by `DONE_ERROR`.
#[tokio::test]
async fn mars_withdrawal_rejects_malformed_info_tokens_and_accepts_split_valid_info() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Valid MS-TDS 2.2.7.13 INFO token: Number=3621, State=0, Class=0, MsgText="hi" (2 UTF-16LE),
    // Server="", Proc="", Line=1 -> body_len = 14 + 4 = 18 (0x12, 0x00), total 21 bytes.
    let valid_info: [u8; 21] = [
        0xAB, 0x12, 0x00, 0x25, 0x0E, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, b'h', 0x00, b'i', 0x00,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
    ];
    let mut unpaired_info = valid_info;
    unpaired_info[11..13].copy_from_slice(&0xD800_u16.to_le_bytes());

    let mut mismatched_len_info = Vec::from(valid_info);
    mismatched_len_info[1..3].copy_from_slice(&20u16.to_le_bytes()); // declares 20, body is 18 + 2 extra zeros
    mismatched_len_info.extend_from_slice(&[0x00, 0x00]);

    let done_err = tds_done_token(0x0002, 0);

    let cases: [(&str, Vec<Vec<u8>>, bool); 5] = [
        (
            "empty_info_AB_00_00_plus_done_error",
            vec![tds_tabular_packet(
                &[&[0xAB, 0x00, 0x00][..], &done_err].concat(),
            )],
            false,
        ),
        (
            "truncated_info_body_before_eom",
            vec![tds_tabular_packet(&valid_info[..9])],
            false,
        ),
        (
            "mismatched_info_declared_length_plus_done_error",
            vec![tds_tabular_packet(
                &[&mismatched_len_info[..], &done_err].concat(),
            )],
            false,
        ),
        (
            "unpaired_utf16_surrogate_info_plus_done_error",
            vec![tds_tabular_packet(
                &[&unpaired_info[..], &done_err].concat(),
            )],
            false,
        ),
        (
            "valid_info_split_across_non_eom_and_eom_done_error",
            vec![
                {
                    let mut p1 = tds_tabular_packet(&valid_info[..8]);
                    p1[1] = 0x00; // non-EOM
                    p1
                },
                tds_tabular_packet(&[&valid_info[8..], &done_err].concat()),
            ],
            true,
        ),
    ];

    for (case, packets, expect_ok) in cases {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let (ok, ()) = tokio::join!(client.test_withdraw_partial_reset_message(), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                    break;
                }
            }
            for (idx, pkt) in packets.iter().enumerate() {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), (idx + 1) as u32, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(pkt).await.unwrap();
            }
        });

        assert_eq!(ok, expect_ok, "{case}");
        if expect_ok {
            assert!(!mars.is_dead(), "{case}");
            settle_carrier_guard(&mut client, &mut op.reset_guard);
            assert!(mars.reset_pending(), "{case}");
            mars.checkin_client(client);
        } else {
            assert!(mars.is_dead(), "{case}: malformed INFO must retire mux");
            assert!(!client.take_mars_reset_withdrawn(), "{case}");
            drop(client);
        }
        drop(op);
    }
}

/// Regression: when child disposal (`TdsClient::drop` / `checkin_client`) is
/// concurrently `InProgress` on thread 1 and `ResetCarrierGuard::drop` runs on
/// thread 2, the guard must hand off barrier release rather than releasing
/// `ResetPhase::InFlight` early:
/// - on dirty `DATA + FIN` with active txn `D`, the waiting sibling stays
///   parked while thread 1 is paused mid-disposal and observes `ConnectionClosed`
///   once thread 1 retires `mars`;
/// - on clean peer `FIN` with active txn `D`, thread 1 completes the deferred
///   `InFlight -> Armed(ResetSkipTran)` handoff and wakes the sibling with `D` intact.
#[tokio::test]
async fn concurrent_disposal_holds_reset_barrier_until_invalidation_completes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (case, peer_sends_data) in [
        ("dirty_data_fin_concurrent_drop", true),
        ("clean_fin_concurrent_drop_control", false),
    ] {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(true).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        let busy = vec![0xDF; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnectionSkipTran as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
        }
        if peer_sends_data {
            let stale = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(carrier_sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&stale).await.unwrap();
        }
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(carrier_sid, u32::from(peer_sends_data), INITIAL_SMP_WINDOW)
            .encode(&mut fin);
        server.write_all(&fin).await.unwrap();

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{case}");
                    break;
                }
            }
        });
        sync_res.unwrap();
        assert!(op.reset_guard.as_ref().unwrap().was_refused_unstamped());

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        client
            .mars_disposition()
            .unwrap()
            .arm_pause_in_disposal_for_test(entered_tx, resume_rx);

        let disposer = std::thread::spawn(move || drop(client));
        entered_rx.recv().unwrap();

        // Drop `op` while thread 1 is paused mid-disposal (`InProgress`).
        drop(op);
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !sibling_admit.is_finished(),
            "{case}: sibling must stay parked while child disposal is InProgress"
        );

        resume_tx.send(()).unwrap();
        disposer.join().unwrap();

        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling must wake once disposal finishes")
            .unwrap();
        if peer_sends_data {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{case}: dirty disposal must reject sibling, got {:?}",
                sib_res.map(|_| ())
            );
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert_eq!(
                sib_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                Some(ResetConnectionMode::ResetSkipTran),
                "{case}: clean FIN must complete deferred InFlight -> Armed handoff"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            assert!(!mars.is_dead(), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
    }
}

/// Regression: an incremental `UnframedTdsServerErrorScanner` across dequeued
/// SMP chunks and remaining `session.recv_queue` detects `DONE_SRVERROR` split
/// at byte 4 of the TDS header OR mid-`DONE` across two `DATA` frames + `FIN`
/// (with no active txn) on reverse `drop(op)` before `drop(client)`, retiring
/// immediately before waking siblings — while a split nonfatal `DONE` stays live.
#[tokio::test]
async fn reverse_drop_incremental_scanner_catches_split_header_and_split_done_srverror() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (case, split_at, fatal_done, mode) in [
        (
            "split_header_byte4_done_srverror_both_dequeued",
            4usize,
            true,
            "both_dequeued",
        ),
        (
            "split_mid_done_srverror_both_dequeued",
            12usize,
            true,
            "both_dequeued",
        ),
        (
            "split_header_byte4_nonfatal_both_dequeued",
            4usize,
            false,
            "both_dequeued",
        ),
        (
            "split_header_byte4_done_srverror_suffix_queued",
            4usize,
            true,
            "first_dequeued_second_queued",
        ),
        (
            "split_mid_done_srverror_suffix_queued",
            12usize,
            true,
            "first_dequeued_second_queued",
        ),
        (
            "split_header_byte4_nonfatal_suffix_queued",
            4usize,
            false,
            "first_dequeued_second_queued",
        ),
    ] {
        let (mars, mut server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        // Split the 21-byte EOM TDS packet at `split_at` across two SMP DATA frames + FIN.
        let done_status = if fatal_done { 0x0102 } else { 0x0000 };
        let full_pkt = tds_tabular_packet(&tds_done_token(done_status, 0));
        assert_eq!(full_pkt.len(), 21);
        let (part1, part2) = full_pkt.split_at(split_at);
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());

        if mode == "both_dequeued" {
            for (seq, chunk) in [(1u32, part1), (2u32, part2)] {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(carrier_sid, chunk.len(), seq, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(chunk).await.unwrap();
            }
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");

            // Read 1 payload byte so `SmpTransportIo::poll_read` dequeues BOTH split
            // chunks (`part1` and `part2`) into `tds_read_buffer` (emptying `recv_queue`)!
            let _ = crate::io::packet_reader::TdsPacketReader::read_byte(
                client.transport.as_network_mut().unwrap(),
            )
            .await
            .unwrap();
            assert!(
                !client
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .has_queued_recv_bytes(),
                "{case}: recv_queue emptied into tds_read_buffer"
            );
        } else {
            // Deliver ONLY `part1` first and poll `read_byte` once so `part1` is
            // dequeued into `disp.fatal_scanner` while `part2` has not arrived yet.
            let mut h1 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(carrier_sid, part1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h1);
            server.write_all(&h1).await.unwrap();
            server.write_all(part1).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");
            {
                let read_fut = crate::io::packet_reader::TdsPacketReader::read_byte(
                    client.transport.as_network_mut().unwrap(),
                );
                tokio::pin!(read_fut);
                assert!(futures::poll!(&mut read_fut).is_pending(), "{case}");
            }
            assert!(
                !client
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .has_queued_recv_bytes(),
                "{case}: part1 dequeued out of recv_queue"
            );
            // Deliver `part2` + `FIN` so `part2` stays in `recv_queue` while
            // `part1` is already fed into `disp.fatal_scanner`.
            let mut h2 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(carrier_sid, part2.len(), 2, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h2);
            server.write_all(&h2).await.unwrap();
            server.write_all(part2).await.unwrap();
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");
            assert!(
                client
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .has_queued_recv_bytes(),
                "{case}: part2 must remain queued in recv_queue"
            );
        }

        // Reverse drop: drop `op` BEFORE `client` and poll sibling immediately!
        drop(op);
        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .unwrap()
            .unwrap();
        if fatal_done {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{case}: split DONE_SRVERROR must retire before waking sibling, got {:?}",
                sib_res.map(|_| ())
            );
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert!(!mars.is_dead(), "{case}");
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
        drop(client);
    }
}

/// Regression: if a queued `ResetSkipTran` start is refused over a pre-stamp
/// rollback `ENVCHANGE + DONE + FIN` reply and the child *fully consumes* that
/// stale reply (leaving `recv_queue` and `tds_read_buffer` empty) before
/// teardown, `dirty_inbound` / `was_refused_dirty` history MUST still block the
/// clean-`FIN` (`Reject`) exemption across `settle_carrier_guard`, child-first
/// `Drop`/`checkin_client`, and reverse `drop(op)` — whereas a truly empty clean
/// `FIN` still preserves descriptor `D` and re-arms `ResetSkipTran`.
#[tokio::test]
async fn consumed_pre_stamp_rollback_reply_blocks_clean_fin_exemption_across_all_teardown_orders() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let envchange_rollback: [u8; 14] = [
        0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08, 0xAA, 0x55, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    for (order, peer_sends_rollback) in [
        ("settle_first", true),
        ("child_first_drop", true),
        ("child_first_checkin", true),
        ("reverse_op_first", true),
        ("settle_first", false),
        ("child_first_drop", false),
        ("reverse_op_first", false),
    ] {
        let case = format!("order={order} rollback={peer_sends_rollback}");
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(true).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        let busy = vec![0xEA; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnectionSkipTran as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
        }

        let rollback_pkt =
            tds_tabular_packet(&[&envchange_rollback[..], &tds_done_token(0x0000, 0)].concat());
        if peer_sends_rollback {
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(carrier_sid, rollback_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&rollback_pkt).await.unwrap();
        }
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(
            carrier_sid,
            u32::from(peer_sends_rollback),
            INITIAL_SMP_WINDOW,
        )
        .encode(&mut fin);
        server.write_all(&fin).await.unwrap();

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{case}");
                    break;
                }
            }
        });
        sync_res.unwrap();
        assert!(op.reset_guard.as_ref().unwrap().was_refused_unstamped());

        if peer_sends_rollback {
            // Fully consume ALL 27 payload bytes of the pre-stamp rollback reply
            // on the child so BOTH `session.recv_queue` AND `tds_read_buffer` are empty!
            let payload_len = rollback_pkt.len() - 8;
            let net = client.transport.as_network_mut().unwrap();
            for _ in 0..payload_len {
                let _ = crate::io::packet_reader::TdsPacketReader::read_byte(net)
                    .await
                    .unwrap();
            }
            assert!(
                !net.smp_session_for_test().has_queued_recv_bytes(),
                "{case}"
            );
            assert_eq!(net.tds_read_buffer_remaining_for_test(), 0, "{case}");
        }

        match order {
            "settle_first" => {
                settle_carrier_guard(&mut client, &mut op.reset_guard);
                drop(client);
                drop(op);
            }
            "child_first_drop" => {
                drop(client);
                drop(op);
            }
            "child_first_checkin" => {
                mars.checkin_client(client);
                drop(op);
            }
            "reverse_op_first" => {
                drop(op);
                drop(client);
            }
            _ => unreachable!(),
        }

        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .unwrap()
            .unwrap();
        if peer_sends_rollback {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{case}: consumed pre-stamp rollback MUST block clean-FIN exemption and retire txn, got {:?}",
                sib_res.map(|_| ())
            );
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert_eq!(
                sib_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                Some(ResetConnectionMode::ResetSkipTran),
                "{case}"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            assert!(!mars.is_dead(), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
    }
}

/// Regression: if `entry.core` lock contention inside `net.smp_settlement()`
/// (after `probe_smp_arrived()` already returned cleanly before expiry!) carries
/// past `effective_deadline`, the final deadline check *after* `smp_settlement()`
/// must still reject, retire `mars`, and prevent reset hand-back — while an
/// in-budget control completes cleanly.
#[tokio::test(start_paused = true)]
async fn mars_withdrawal_enforces_deadline_expired_during_final_smp_settlement_lock() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for expire_during_settlement in [true, false] {
        let case = format!("expire_during_settlement={expire_during_settlement}");
        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let session_weak = client
            .transport
            .as_network()
            .and_then(NetworkTransport::smp_session_weak)
            .unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        // Send packet 1 (non-EOM) and drain it on `server`.
        let mut pw = crate::io::packet_writer::PacketWriter::new(
            PacketType::SqlBatch,
            client.transport.as_writer(),
            None,
            None,
        );
        let (w_res, ()) = tokio::join!(pw.write_async(&[0x55u8; 4096]), async {
            loop {
                let (hdr, _) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break;
                }
            }
        });
        w_res.unwrap();
        let suspended = pw.suspend();

        // Deterministically pause `worker` inside `net.smp_settlement()` right
        // before `session.state()` locks `entry.core` (which runs unconditionally
        // after `probe_smp_arrived()` / `see_smp_arrived()`), with zero sleeps!
        let dl = tokio::time::Instant::now() + Duration::from_millis(20);
        let (entered_settlement_tx, entered_settlement_rx) = std::sync::mpsc::channel();
        let (release_settlement_tx, release_settlement_rx) = std::sync::mpsc::channel::<()>();
        session_weak
            .upgrade()
            .unwrap()
            .set_before_state_lock_for_test(move || {
                let _ = entered_settlement_tx.send(());
                let _ = release_settlement_rx.recv();
            });

        // Drive withdrawal on a worker thread entered into the paused Tokio runtime
        // so the main task can advance paused time while `worker` is deterministically
        // parked inside `net.smp_settlement()`!
        let rt_handle = tokio::runtime::Handle::current();
        let worker = std::thread::spawn(move || {
            let _rt = rt_handle.enter();
            let ok = futures::executor::block_on(
                client.test_withdraw_suspended_with_deadline(suspended, Some(dl)),
            );
            (ok, client)
        });

        // Read IGNORE on `server` without parking the `start_paused` runtime
        // (parking all Tokio tasks while an OS worker thread is starting would
        // let Tokio auto-advance paused time to `SmpDriver`'s `stall_sleep`!).
        let read_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let frame_fut = read_peer_frame(&mut server);
            tokio::pin!(frame_fut);
            let (hdr, payload) = loop {
                if let std::task::Poll::Ready(frame) = futures::poll!(&mut frame_fut) {
                    break frame;
                }
                assert!(
                    std::time::Instant::now() < read_deadline,
                    "{case}: timed out waiting for IGNORE frame"
                );
                tokio::task::yield_now().await;
            };
            if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                break;
            }
        }
        let done_pkt = tds_tabular_packet(&tds_done_token(0x0002, 0));
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&done_pkt).await.unwrap();

        // Wait deterministically for `worker` to enter `net.smp_settlement()`'s
        // `session.state()` lock without parking the `start_paused` runtime.
        let wait_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while entered_settlement_rx.try_recv().is_err() {
            assert!(
                std::time::Instant::now() < wait_deadline,
                "{case}: worker never entered net.smp_settlement()"
            );
            tokio::task::yield_now().await;
        }
        if expire_during_settlement {
            tokio::time::advance(Duration::from_millis(25)).await;
        } else {
            tokio::time::advance(Duration::from_millis(5)).await;
        }
        release_settlement_tx.send(()).unwrap();

        let (ok, mut client) = worker.join().unwrap();
        assert_eq!(ok, !expire_during_settlement, "{case}");
        if expire_during_settlement {
            assert!(
                mars.is_dead(),
                "{case}: must retire when settlement crosses deadline"
            );
            assert!(!client.take_mars_reset_withdrawn(), "{case}");
            let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{case}");
            drop(client);
            drop(op);
        } else {
            assert!(!mars.is_dead(), "{case}: in-budget settlement must succeed");
            settle_carrier_guard(&mut client, &mut op.reset_guard);
            mars.checkin_client(client);
            drop(op);
            let sib_op = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
        drop(server);
    }
}

/// Regression: a zero-length SMP `DATA` frame (`LENGTH == 16`, `MC-SMP 2.2.5`)
/// followed by peer `FIN` carries zero response bytes and must NOT mark a
/// pending `ResetSkipTran` send dirty (`5111679451`) — preserving the active
/// transaction descriptor `D` across reverse `drop(op)`, `settle_carrier_guard`,
/// and child-first `Drop` (both before and after the reader skips the empty frame).
#[tokio::test]
async fn empty_data_frame_plus_fin_refusal_preserves_active_txn_across_all_teardown_orders() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (order, reader_skips_empty) in [
        ("reverse_op_first", false),
        ("reverse_op_first", true),
        ("settle_first", false),
        ("child_first_drop", false),
    ] {
        let case = format!("order={order} reader_skips_empty={reader_skips_empty}");
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(true).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        let busy = vec![0xEB; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnectionSkipTran as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
        }

        // Send a zero-length SMP DATA frame (MC-SMP 2.2.5) followed by peer FIN!
        let mut empty_data = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(carrier_sid, 0, 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut empty_data);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(carrier_sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&empty_data).await.unwrap();
        server.write_all(&fin).await.unwrap();

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{case}");
                    break;
                }
            }
        });
        sync_res.unwrap();
        assert!(
            op.reset_guard.as_ref().unwrap().was_refused_unstamped(),
            "{case}"
        );
        assert!(
            !op.reset_guard.as_ref().unwrap().was_refused_dirty(),
            "{case}: zero-length DATA + FIN must NOT mark refusal dirty"
        );

        if reader_skips_empty {
            // Skipping the empty DATA frame reaches peer FIN (ConnectionClosed EOF) cleanly.
            let err = crate::io::packet_reader::TdsPacketReader::read_byte(
                client.transport.as_network_mut().unwrap(),
            )
            .await
            .unwrap_err();
            assert!(matches!(err, Error::ConnectionClosed(_)), "{case}: {err:?}");
        }

        match order {
            "reverse_op_first" => {
                drop(op);
                drop(client);
            }
            "settle_first" => {
                settle_carrier_guard(&mut client, &mut op.reset_guard);
                drop(client);
                drop(op);
            }
            "child_first_drop" => {
                drop(client);
                drop(op);
            }
            _ => unreachable!(),
        }

        let sib_op = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling must wake")
            .unwrap()
            .unwrap_or_else(|e| panic!("{case}: empty DATA + FIN must preserve txn, got {e:?}"));
        assert_eq!(
            sib_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
            Some(ResetConnectionMode::ResetSkipTran),
            "{case}"
        );
        assert_eq!(
            mars.txn_state.lock().unwrap().descriptor(),
            0x55AA,
            "{case}"
        );
        assert!(!mars.with_env(SharedEnvState::is_uncertain), "{case}");
        assert!(!mars.is_dead(), "{case}");
        sib_op.reset_guard.unwrap().mark_acknowledged();
    }
}

/// Regression (`5111926653` / guard-first concurrent disposal race):
/// 1. Thread 1 (`ResetCarrierGuard::drop`) passes `on_carrier_guard_drop` on
///    `DisposalStage::Open` -> `CheckReverseDrop` and pauses.
/// 2. Thread 2 (`drop(client)` -> `dispose_non_clean_client`) claims `disposal =
///    InProgress` and `invalidation = InProgress` and pauses before `lifecycle`.
/// 3. Thread 1 resumes, sees `claim_invalidation() == false` and `!mars.is_dead()`,
///    and MUST defer re-arm via `try_release_rearm` rather than releasing
///    `ResetPhase::InFlight` while Thread 2's invalidation/retirement is still
///    in flight. Also covers the clean-FIN control where Thread 2's completion
///    releases the deferred `ResetSkipTran` with descriptor `D` intact.
#[tokio::test]
async fn guard_first_race_defers_rearm_until_in_progress_invalidation_finishes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for peer_sends_data in [true, false] {
        let case = format!("peer_sends_data={peer_sends_data}");
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(true).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        let busy = vec![0xD1; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnectionSkipTran as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
        }

        if peer_sends_data {
            let done_pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(carrier_sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&done_pkt).await.unwrap();
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        } else {
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        }

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{case}");
                    break;
                }
            }
        });
        sync_res.unwrap();

        let disp = client.mars_disposition().unwrap();
        let (guard_hit_tx, guard_hit_rx) = std::sync::mpsc::channel();
        let (guard_release_tx, guard_release_rx) = std::sync::mpsc::channel();
        disp.arm_pause_after_open_in_guard_for_test(guard_hit_tx, guard_release_rx);
        let (child_hit_tx, child_hit_rx) = std::sync::mpsc::channel();
        let (child_release_tx, child_release_rx) = std::sync::mpsc::channel();
        if peer_sends_data {
            disp.arm_pause_after_claim_invalidation_for_test(child_hit_tx, child_release_rx);
        } else {
            disp.arm_pause_in_disposal_for_test(child_hit_tx, child_release_rx);
        }

        // Thread 1 enters `ResetCarrierGuard::drop`, observes `Open` -> `CheckReverseDrop`,
        // and pauses before inspecting `dirty` or calling `claim_invalidation()`.
        let t1 = std::thread::spawn(move || drop(op));
        guard_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Thread 2 enters `dispose_non_clean_client`, sets `disposal = InProgress`
        // (and on dirty, claims `invalidation = InProgress`) and pauses before `lifecycle`.
        let t2 = std::thread::spawn(move || drop(client));
        child_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Release Thread 1 and wait for `ResetCarrierGuard::drop` to finish completely:
        // it MUST defer re-arm instead of releasing `InFlight` while Thread 2 is parked!
        guard_release_tx.send(()).unwrap();
        t1.join().unwrap();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !sibling_admit.is_finished(),
            "{case}: guard-first drop must NOT wake sibling while disposal/invalidation is InProgress"
        );
        assert!(!mars.is_dead(), "{case}");

        // Release Thread 2 to complete invalidation/retirement or clean Reject.
        child_release_tx.send(()).unwrap();
        t2.join().unwrap();

        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .unwrap()
            .unwrap();
        if peer_sends_data {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{case}: sibling must see ConnectionClosed after retirement"
            );
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert_eq!(
                sib_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                Some(ResetConnectionMode::ResetSkipTran),
                "{case}"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            assert!(!mars.is_dead(), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
    }
}

/// Regression: zero-length SMP `DATA` (`MC-SMP 2.2.5`) followed by peer `FIN`
/// carries zero skipped response bytes on cached `Client` & `Transport` entries,
/// clean withdrawals, and idle physical EOF (`BrokenIdle`) — whereas a 1-byte
/// `DATA` + `FIN` control MUST invalidate/retire on every one of those paths.
#[tokio::test]
async fn empty_data_plus_fin_on_cached_sessions_withdrawal_and_idle_eof() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // (a) Cached `Client` and cached `Transport` checkout disposal with active txn D.
    for (cached_kind, payload_len) in [
        ("client", 0usize),
        ("client", 1usize),
        ("transport", 0usize),
        ("transport", 1usize),
    ] {
        let case = format!("cached={cached_kind} payload_len={payload_len}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        let cached_sid = if cached_kind == "client" {
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let client = mars.build_admitted_client(&op).unwrap();
            let sid = client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            server.read_exact(&mut syn).await.unwrap();
            mars.checkin_client(client);
            drop(op);
            sid
        } else {
            let net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            server.read_exact(&mut syn).await.unwrap();
            mars.checkin_session(net);
            sid
        };
        assert_eq!(mars.cached_session_count(), 1, "{case}");

        let mut data_hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(cached_sid, payload_len, 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut data_hdr);
        server.write_all(&data_hdr).await.unwrap();
        if payload_len > 0 {
            server.write_all(&vec![0x04; payload_len]).await.unwrap();
        }
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(cached_sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        let res = mars.checkout_session();
        if payload_len == 0 {
            let fresh = res.unwrap();
            assert_ne!(fresh.smp_session_for_test().sid(), cached_sid, "{case}");
            assert!(!mars.is_dead(), "{case}");
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            assert!(!mars.with_env(SharedEnvState::is_uncertain), "{case}");
        } else {
            assert!(mars.is_dead(), "{case}");
            assert!(res.is_err(), "{case}");
        }
    }

    // (b) Clean withdrawal followed by empty DATA + FIN (succeeds) vs 1-byte DATA + FIN (retires).
    for payload_len in [0usize, 1usize] {
        let case = format!("withdrawal payload_len={payload_len}");
        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut pw = crate::io::packet_writer::PacketWriter::new(
            PacketType::SqlBatch,
            client.transport.as_writer(),
            None,
            None,
        );
        let (w_res, ()) = tokio::join!(pw.write_async(&[0x55u8; 4096]), async {
            loop {
                let (hdr, _) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                    break;
                }
            }
        });
        w_res.unwrap();
        let suspended = pw.suspend();

        let done_pkt = tds_tabular_packet(&tds_done_token(0x0002, 0));
        let mut h1 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h1);
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, payload_len, 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);

        let server_task = tokio::spawn(async move {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == sid && payload[1] & 0x03 == 0x03 {
                    break;
                }
            }
            server.write_all(&h1).await.unwrap();
            server.write_all(&done_pkt).await.unwrap();
            server.write_all(&h2).await.unwrap();
            if payload_len > 0 {
                server.write_all(&vec![0xFF; payload_len]).await.unwrap();
            }
            server.write_all(&fin).await.unwrap();
            server
        });

        let ok = client
            .test_withdraw_suspended_with_deadline(suspended, None)
            .await;
        let _server = server_task.await.unwrap();
        if payload_len == 0 {
            assert!(
                ok,
                "{case}: clean withdrawal + empty DATA + FIN must succeed"
            );
            assert!(!mars.is_dead(), "{case}");
            settle_carrier_guard(&mut client, &mut op.reset_guard);
            assert!(mars.reset_pending(), "{case}: reset must be handed back");
        } else {
            assert!(
                !ok,
                "{case}: trailing 1-byte DATA + FIN must fail withdrawal"
            );
            assert!(mars.is_dead(), "{case}");
        }
        drop(client);
        drop(op);
    }

    // (c) Idle physical EOF (`on_physical_transport_failure`) with cached empty DATA + FIN
    // enters `BrokenIdle`, whereas 1-byte DATA + FIN enters `BrokenUnrecoverable`.
    for payload_len in [0usize, 1usize] {
        let case = format!("idle_eof payload_len={payload_len}");
        let (mars, mut server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());

        let net = mars.checkout_session().unwrap();
        let cached_sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        mars.checkin_session(net);

        let mut data_hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(cached_sid, payload_len, 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut data_hdr);
        server.write_all(&data_hdr).await.unwrap();
        if payload_len > 0 {
            server.write_all(&vec![0x04; payload_len]).await.unwrap();
        }
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(cached_sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");
        drop(server);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !mars.awaits_recovery() && !mars.is_dead() {
            assert!(std::time::Instant::now() < deadline, "{case}");
            let _ = mux.probe_arrived();
            tokio::task::yield_now().await;
        }
        if payload_len == 0 {
            assert!(
                mars.awaits_recovery(),
                "{case}: empty DATA + FIN allows BrokenIdle"
            );
            assert!(!mars.is_dead(), "{case}");
        } else {
            assert!(
                mars.is_dead(),
                "{case}: 1-byte DATA + FIN must disqualify BrokenIdle"
            );
            assert!(!mars.awaits_recovery(), "{case}");
        }
    }
}

/// Regression: on a multi-request checkout (both reset-carrier after verified
/// `ENVCHANGE 18 + DONE` and non-reset after clean `DONE`), Request 1's clean
/// response bytes MUST NOT poison Request 2's clean peer-`FIN` refusal —
/// preserving active transaction `D` — while a genuinely dirty `DATA + FIN` on
/// Request 2 MUST still invalidate and retire `D`.
#[tokio::test]
async fn multi_request_clean_first_reply_preserves_second_send_clean_fin_refusal() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // ENVCHANGE type 18 (ResetConnectionSkipTran, old_len=0, new_len=0).
    let envchange_reset_skip_tran: [u8; 6] = [0xE3, 0x03, 0x00, 0x12, 0x00, 0x00];

    for (with_reset, second_dirty, queued_before_fin) in [
        (true, false, false),
        (true, true, false),
        (false, false, false),
        (false, true, false),
        (true, false, true),
        (true, true, true),
        (false, false, true),
        (false, true, true),
    ] {
        let case = format!(
            "with_reset={with_reset} second_dirty={second_dirty} queued_before_fin={queued_before_fin}"
        );
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let blocker = if queued_before_fin {
            let b = mux.open_session().unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            Some(b)
        } else {
            None
        };
        if with_reset {
            mars.try_prepare_reset(true).unwrap();
        }
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        // Request 1: send real batch, receive clean reply (`[ENVCHANGE 18] + DONE`),
        // and consume it cleanly through `TdsClient::execute` + `close_query`.
        let mut reply1_body = Vec::new();
        if with_reset {
            reply1_body.extend_from_slice(&envchange_reset_skip_tran);
        }
        reply1_body.extend_from_slice(&tds_done_token(0x0000, 0));
        let reply1 = tds_tabular_packet(&reply1_body);

        let srv_req1 = tokio::spawn(async move {
            let (hdr, payload) = read_peer_frame(&mut server).await;
            assert_eq!(hdr.flags, SmpFlags::Data);
            assert_eq!(hdr.sid, sid);
            if with_reset {
                assert_ne!(
                    payload[1] & PacketStatusFlags::ResetConnectionSkipTran as u8,
                    0
                );
            }
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, reply1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&reply1).await.unwrap();
            server
        });
        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        client.close_query().await.unwrap();
        let mut server = srv_req1.await.unwrap();
        if with_reset {
            assert!(client.mars_reset_was_acknowledged(), "{case}");
            settle_carrier_guard(&mut client, &mut op.reset_guard);
        }
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            SmpSettlement::Clean,
            "{case}"
        );

        if let Some(blocker) = blocker {
            // Queue Request 2 behind a blocked sibling BEFORE `FIN` arrives,
            // exercising `tracked_send_start_epoch` on a second start!
            // `busy` must exceed `duplex(1024)` capacity so `SmpDriver` stays wedged.
            let busy = vec![0xC4; 2048];
            blocker
                .send_data_with_hook(&busy, None, None, false, false, || {})
                .await
                .unwrap();
            let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut sib_hdr).await.unwrap();

            let mut pkt2 = tds_tabular_packet(b"q2");
            pkt2[0] = PacketType::SqlBatch as u8;
            {
                let send_fut = client.transport.as_writer().send(&pkt2);
                tokio::pin!(send_fut);
                assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
            }
            if second_dirty {
                let dirty_pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, dirty_pkt.len(), 2, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&dirty_pkt).await.unwrap();
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&fin).await.unwrap();
            } else {
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&fin).await.unwrap();
            }
            let mut drain = vec![0u8; busy.len()];
            server.read_exact(&mut drain).await.unwrap();
            let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
                loop {
                    let (hdr, payload) = read_peer_frame(&mut server).await;
                    if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                        assert_eq!(payload, b"sync", "{case}");
                        break;
                    }
                }
            });
            sync_res.unwrap();
        } else {
            // Request 2: peer sends clean `FIN` (or dirty `DATA + FIN`) before Request 2.
            if second_dirty {
                let dirty_pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, dirty_pkt.len(), 2, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&dirty_pkt).await.unwrap();
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&fin).await.unwrap();
            } else {
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&fin).await.unwrap();
            }
            assert!(mux.see_arrived().await, "{case}");

            let err = client
                .execute("SELECT 2".to_string(), ())
                .await
                .unwrap_err();
            assert!(
                matches!(err, Error::ConnectionClosed(_) | Error::ProtocolError(_)),
                "{case}: {err:?}"
            );
        }

        mars.checkin_client(client);
        drop(op);
        if second_dirty {
            assert!(mars.is_dead(), "{case}: dirty 2nd reply must retire txn D");
        } else {
            assert!(
                !mars.is_dead(),
                "{case}: clean 2nd peer FIN must NOT be poisoned by 1st reply"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            assert!(!mars.with_env(SharedEnvState::is_uncertain), "{case}");
        }
    }
}

/// Regression: when the shared I/O cell is contended during reverse `drop(op)`
/// on an already peer-closed (`FinReceived`) SID, `has_unscannable_rx_payload`
/// MUST NOT over-retire a nonfatal `DONE + FIN` (survives + invalidates), while
/// still retiring a queued `DONE_SRVERROR + FIN`.
#[tokio::test]
async fn contended_io_probe_on_fin_received_sid_classifies_queue_without_over_retiring() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for fatal_done in [false, true] {
        let case = format!("fatal_done={fatal_done}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        let done_status = if fatal_done { 0x0102 } else { 0x0000 };
        let pkt = tds_tabular_packet(&tds_done_token(done_status, 0));
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(carrier_sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(carrier_sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        // Hold the I/O cell across `drop(op)` so `mux_rx_holds_payload()` returns `None`!
        let cell = mux.read_cell().unwrap();
        let io_guard = cell.try_lock_io().unwrap();
        assert_eq!(
            client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .mux_rx_holds_payload(),
            None,
            "{case}: I/O cell must be contended"
        );
        drop(op);
        drop(io_guard);

        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .unwrap()
            .unwrap();
        if fatal_done {
            assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{case}");
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert!(
                !mars.is_dead(),
                "{case}: contended FinReceived nonfatal DONE must survive"
            );
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
        drop(client);
    }
}

/// Regression: if an unwind interrupts `dispose_non_clean_client` after a
/// concurrent `ResetCarrierGuard::drop` handed off `deferred_rearm`,
/// `FinishDisposal::drop` MUST fail closed (`mark_unrecoverable()`) before
/// clearing `InProgress` and discard the deferred re-arm so waiting siblings
/// observe `ConnectionClosed` with zero reuse.
#[tokio::test]
async fn finish_disposal_unwind_fails_closed_without_rearming_deferred_carrier() {
    use std::panic::AssertUnwindSafe;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (client_stream, mut server) = duplex(1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &create_test_negotiated_settings_internal(),
        RecoveryContext::new(),
    );
    mars.try_prepare_reset(false).unwrap();
    let op = mars.admit_request(None, true, None, None).await.unwrap();
    let client = mars.build_admitted_client(&op).unwrap();
    let carrier_sid = client
        .transport
        .as_network()
        .unwrap()
        .smp_session_for_test()
        .sid();
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut syn).await.unwrap();

    let sibling_admit = tokio::spawn({
        let mars = Arc::clone(&mars);
        async move { mars.admit_request(None, true, None, None).await }
    });
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(!sibling_admit.is_finished());

    let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
    let mut h = [0u8; SMP_HEADER_SIZE];
    SmpHeader::data(carrier_sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
        .unwrap()
        .encode(&mut h);
    server.write_all(&h).await.unwrap();
    server.write_all(&pkt).await.unwrap();
    let mut fin = [0u8; SMP_HEADER_SIZE];
    SmpHeader::fin(carrier_sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
    server.write_all(&fin).await.unwrap();
    assert!(mux.see_arrived().await);

    let disp = client.mars_disposition().unwrap();
    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    disp.arm_pause_in_disposal_for_test(hit_tx, release_rx);
    disp.arm_panic_in_disposal_for_test();

    let t = std::thread::spawn(move || {
        std::panic::catch_unwind(AssertUnwindSafe(move || drop(client)))
    });
    hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Hand off `deferred_rearm` while disposal is `InProgress`.
    drop(op);
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(!sibling_admit.is_finished());

    // Trigger unwind inside disposal before invalidation completes!
    release_tx.send(()).unwrap();
    assert!(t.join().unwrap().is_err(), "injected panic must unwind");

    assert!(mars.is_dead(), "unwound disposal must fail closed");
    let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(sib_res, Err(Error::ConnectionClosed(_))),
        "sibling must see ConnectionClosed after unwound disposal, got {:?}",
        sib_res.map(|_| ())
    );
}

/// Regression (`5111926724`): when a queued **non-reset** start is dropped
/// behind a blocked sibling, stale rollback `DATA` arrives and is completely
/// consumed by the child *before* peer `FIN` arrives, `SmpFlags::Fin` MUST
/// still freeze `TRACKED_SEND_REFUSED_DIRTY` via `tracked_send_start_epoch` so
/// disposal retires active transaction `D` — while zero-length `DATA` skipped
/// before `FIN` preserves `D`.
#[tokio::test]
async fn non_reset_start_consumed_data_before_fin_retires_active_txn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let envchange_rollback: [u8; 14] = [
        0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08, 0xAA, 0x55, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    for (send_real_rollback, via_checkin) in
        [(true, false), (true, true), (false, false), (false, true)]
    {
        let case = format!("real_rollback={send_real_rollback} via_checkin={via_checkin}");
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        // NO reset armed: non-reset child checkout!
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        assert!(op.reset_guard.is_none(), "{case}");
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let busy = vec![0xE2; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
        }

        // Step 1: deliver rollback DATA (or empty DATA) and consume it BEFORE FIN!
        if send_real_rollback {
            let mut body = Vec::new();
            body.extend_from_slice(&envchange_rollback);
            body.extend_from_slice(&tds_done_token(0x0000, 0));
            let stale = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&stale).await.unwrap();
            for _ in 0..body.len() {
                let _ = crate::io::packet_reader::TdsPacketReader::read_byte(
                    client.transport.as_network_mut().unwrap(),
                )
                .await
                .unwrap();
            }
        } else {
            let mut empty = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, 0, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut empty);
            server.write_all(&empty).await.unwrap();
            // First verify the empty DATA frame was genuinely queued in `recv_queue`,
            // then poll `read_byte` once to dequeue/skip it before FIN arrives!
            assert!(mux.see_arrived().await, "{case}");
            let queued_len = client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .inspect_recv_queue(std::collections::VecDeque::len);
            assert_eq!(
                queued_len, 1,
                "{case}: empty DATA frame must be queued first"
            );
            let read_fut = crate::io::packet_reader::TdsPacketReader::read_byte(
                client.transport.as_network_mut().unwrap(),
            );
            tokio::pin!(read_fut);
            assert!(futures::poll!(&mut read_fut).is_pending(), "{case}");
        }
        let remaining_frames = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .inspect_recv_queue(std::collections::VecDeque::len);
        assert_eq!(
            remaining_frames, 0,
            "{case}: recv_queue must have 0 frames BEFORE FIN arrives"
        );

        // Step 2: deliver peer FIN while blocker still holds the driver write slot!
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{case}");
                    break;
                }
            }
        });
        sync_res.unwrap();

        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        drop(op);

        if send_real_rollback {
            assert!(
                mars.is_dead(),
                "{case}: consumed stale rollback before FIN on non-reset start must retire txn D"
            );
        } else {
            assert!(
                !mars.is_dead(),
                "{case}: zero-byte DATA before FIN must preserve active txn D"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            assert!(!mars.with_env(SharedEnvState::is_uncertain), "{case}");
        }
    }
}

/// Regression: an open (`!FinReceived`) SID with an 8-byte SMP `DATA` header
/// prefix withheld in `io.rx` MUST retire the shared connection (even with NO
/// active transaction) across ALL four teardown paths (`reverse_op_first`,
/// `settle_first`, `child_first_drop`, `child_first_checkin`), whereas a fully
/// queued nonfatal `DONE + FIN` control survives and invalidates across all four.
#[tokio::test]
async fn open_sid_unscannable_rx_prefix_retires_across_all_teardown_orders_without_txn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (order, withheld_prefix) in [
        ("reverse_op_first", true),
        ("settle_first", true),
        ("child_first_drop", true),
        ("child_first_checkin", true),
        ("reverse_op_first", false),
        ("settle_first", false),
        ("child_first_drop", false),
        ("child_first_checkin", false),
    ] {
        let case = format!("order={order} withheld_prefix={withheld_prefix}");
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        // No active transaction (`descriptor == 0`).
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let busy = vec![0xF3; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
        }

        if withheld_prefix {
            let mut data_hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(carrier_sid, 21, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut data_hdr);
            server.write_all(&data_hdr[..8]).await.unwrap();
        } else {
            let done_pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(carrier_sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&done_pkt).await.unwrap();
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(carrier_sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        }

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{case}");
                    break;
                }
            }
        });
        sync_res.unwrap();

        match order {
            "reverse_op_first" => {
                drop(op);
                drop(client);
            }
            "settle_first" => {
                settle_carrier_guard(&mut client, &mut op.reset_guard);
                // Poll a sibling IMMEDIATELY while `op.token` is still alive
                // (so idle probe is skipped at admission), with a bounded timeout!
                let sib_res = tokio::time::timeout(
                    Duration::from_secs(5),
                    mars.admit_request(None, true, None, None),
                )
                .await
                .expect("sibling admission must not hang");
                if withheld_prefix {
                    assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{case}");
                    assert!(mars.is_dead(), "{case}");
                } else {
                    let sib_op = sib_res.unwrap();
                    assert!(!mars.is_dead(), "{case}");
                    assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
                    sib_op.reset_guard.unwrap().mark_acknowledged();
                }
                drop(client);
                drop(op);
                continue;
            }
            "child_first_drop" => {
                drop(client);
                drop(op);
            }
            "child_first_checkin" => {
                mars.checkin_client(client);
                drop(op);
            }
            _ => unreachable!(),
        }

        let sib_res = tokio::time::timeout(
            Duration::from_secs(5),
            mars.admit_request(None, true, None, None),
        )
        .await
        .expect("sibling admission must not hang");
        if withheld_prefix {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{case}: withheld open-SID io.rx prefix must retire before sibling admission"
            );
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert!(!mars.is_dead(), "{case}");
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
    }
}

/// Regression: `settle_carrier_guard` and `checkin_client` MUST classify
/// strictly once and pass that verdict into `dispose_classified_client`, so
/// transient I/O-cell contention on the first classification (`Retire`) cannot
/// downgrade to `Invalidate` inside disposal and strand `ResetPhase::InFlight`.
#[tokio::test]
async fn single_classification_prevents_stranding_inflight_reset_when_io_contention_clears() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for entry in ["settle_carrier_guard", "checkin_client"] {
        let (client_stream, mut server) = duplex(256);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        // No active transaction (`descriptor == 0`).
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{entry}");

        // Queue reset start behind `blocker`, deliver nonfatal `DONE` (open SID, NO FIN!).
        let busy = vec![0xB1; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        pkt[1] |= PacketStatusFlags::ResetConnection as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{entry}");
        }
        let done_pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(carrier_sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&done_pkt).await.unwrap();

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{entry}");
                    break;
                }
            }
        });
        sync_res.unwrap();
        assert!(
            op.reset_guard.as_ref().unwrap().was_refused_dirty(),
            "{entry}"
        );

        // Hold I/O cell across the first classification so it returns `Retire`,
        // then release the I/O cell while parked at `pause_in_disposal`!
        let disp = client.mars_disposition().unwrap();
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        disp.arm_pause_in_disposal_for_test(hit_tx, release_rx);

        let cell = mux.read_cell().unwrap();
        let io_guard = cell.try_lock_io().unwrap();
        let mars_t = Arc::clone(&mars);
        let worker = std::thread::spawn(move || {
            if entry == "settle_carrier_guard" {
                settle_carrier_guard(&mut client, &mut op.reset_guard);
                (Some(client), op)
            } else {
                mars_t.checkin_client(client);
                (None, op)
            }
        });

        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Release I/O contention BEFORE disposal runs its match arm!
        drop(io_guard);
        release_tx.send(()).unwrap();
        let (maybe_client, op) = worker.join().unwrap();

        assert!(
            mars.is_dead(),
            "{entry}: preclassified Retire must still retire after contention clears"
        );
        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling must NOT hang on stranded ResetPhase::InFlight")
            .unwrap();
        assert!(
            matches!(sib_res, Err(Error::ConnectionClosed(_))),
            "{entry}"
        );
        drop(maybe_client);
        drop(op);
        let idle = tokio::time::timeout(Duration::from_secs(5), mars.wait_until_idle(None, None))
            .await
            .expect("wait_until_idle must not hang");
        assert!(matches!(idle, Err(Error::ConnectionClosed(_))), "{entry}");
    }
}

/// Regression: an 8-byte same-SID SMP `DATA` header prefix buffered in `io.rx`
/// MUST retire the shared connection even when a clean armed child is abandoned
/// with NO prior send (child-first `Drop`/`checkin_client` and reverse `drop(op)`)
/// or when a clean cached session is evicted — whereas an unrelated sibling's
/// `io.rx` prefix and a contended-I/O clean check-in MUST stay alive and re-arm.
#[tokio::test]
async fn no_send_same_sid_rx_prefix_retires_across_disposal_orders_and_cache_eviction() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (order, same_sid) in [
        ("child_first_drop", true),
        ("child_first_checkin", true),
        ("reverse_op_first", true),
        ("child_first_drop", false),
        ("child_first_checkin", false),
        ("reverse_op_first", false),
    ] {
        let case = format!("order={order} same_sid={same_sid}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let other = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let client = mars.build_admitted_client(&op).unwrap();
        let carrier_sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        // Buffer an 8-byte SMP DATA header prefix in `io.rx` with NO send on `client`!
        let target_sid = if same_sid { carrier_sid } else { other.sid() };
        let mut data_hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(target_sid, 21, 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut data_hdr);
        server.write_all(&data_hdr[..8]).await.unwrap();
        // Pull the 8-byte prefix into `io.rx` via `probe_arrived()`.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
            assert!(std::time::Instant::now() < deadline, "{case}");
            tokio::task::yield_now().await;
        }
        assert_eq!(
            client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .mux_rx_holds_payload(),
            Some(same_sid),
            "{case}: io.rx must hold prefix strictly for target_sid"
        );

        let AdmittedMarsOp {
            reset_guard, token, ..
        } = op;
        match order {
            "child_first_drop" => {
                drop(client);
                if same_sid {
                    // Must ALREADY be dead before `reset_guard` or `token` drops!
                    assert!(mars.is_dead(), "{case}");
                }
                drop(reset_guard);
            }
            "child_first_checkin" => {
                mars.checkin_client(client);
                if same_sid {
                    assert!(mars.is_dead(), "{case}");
                }
                drop(reset_guard);
            }
            "reverse_op_first" => {
                drop(reset_guard);
                if same_sid {
                    // Reverse guard drop MUST retire BEFORE `client` drops!
                    assert!(mars.is_dead(), "{case}");
                }
                drop(client);
            }
            _ => unreachable!(),
        }

        // Inspect reset-barrier outcome BEFORE releasing `token` (so idle
        // catch-up does not mask a missed retirement or block on `other`'s
        // intentionally incomplete 8-byte header).
        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling admission must not hang")
            .unwrap();
        if same_sid {
            assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{case}");
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert!(
                !mars.is_dead(),
                "{case}: sibling-only io.rx bytes must stay live"
            );
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
        drop(token);
    }

    // Contended-I/O clean check-in control: holding the I/O cell must NOT retire a clean session.
    {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let client = mars.build_admitted_client(&op).unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let cell = mux.read_cell().unwrap();
        let io_guard = cell.try_lock_io().unwrap();
        mars.checkin_client(client);
        drop(io_guard);
        drop(op);
        assert!(
            !mars.is_dead(),
            "contended I/O cell on a clean check-in must never falsely retire"
        );
        assert_eq!(mars.cached_session_count(), 1);
    }
}

/// Regression: on a dropped **non-reset** start with NO active transaction,
/// consuming a fatal `DONE_SRVERROR` reply (complete before `FIN` or split
/// across two TDS packets with `tds_read_buffer` reset in between) MUST still
/// retire the shared connection on both `checkin_client` and direct `Drop`,
/// whereas consuming a nonfatal `DONE` before `FIN` invalidates and stays live.
#[tokio::test]
async fn non_reset_consumed_and_split_fatal_done_before_fin_retires_without_txn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (mode, via_checkin) in [
        ("complete_fatal", false),
        ("complete_fatal", true),
        ("split_packet_fatal", false),
        ("split_packet_fatal", true),
        ("complete_nonfatal_control", false),
        ("complete_nonfatal_control", true),
    ] {
        let case = format!("mode={mode} via_checkin={via_checkin}");
        let (client_stream, mut server) = duplex(512);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        // No active transaction (`descriptor == 0`), no reset armed.
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let op = mars.admit_request(None, true, None, None).await.unwrap();
        assert!(op.reset_guard.is_none(), "{case}");
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        server.read_exact(&mut syn).await.unwrap();

        let busy = vec![0xE5; 1024];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        {
            let send_fut = client.transport.as_writer().send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");
        }

        if mode == "split_packet_fatal" {
            let done = tds_done_token(0x0102, 0);
            let mut pkt1 = tds_tabular_packet(&done[..3]);
            pkt1[1] = 0x00; // non-EOM packet 1 (`FD 02 01`)
            let pkt2 = tds_tabular_packet(&done[3..]); // EOM packet 2 (remaining 10 bytes)
            let mut h1 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h1);
            server.write_all(&h1).await.unwrap();
            server.write_all(&pkt1).await.unwrap();
            for _ in 0..3 {
                let _ = crate::io::packet_reader::TdsPacketReader::read_byte(
                    client.transport.as_network_mut().unwrap(),
                )
                .await
                .unwrap();
            }
            // Poll byte 4 -> Pending, resetting/compacting `tds_read_buffer` across packets!
            {
                let next_fut = crate::io::packet_reader::TdsPacketReader::read_byte(
                    client.transport.as_network_mut().unwrap(),
                );
                tokio::pin!(next_fut);
                assert!(futures::poll!(&mut next_fut).is_pending(), "{case}");
            }
            let mut h2 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt2.len(), 2, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h2);
            server.write_all(&h2).await.unwrap();
            server.write_all(&pkt2).await.unwrap();
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        } else {
            let status = if mode == "complete_fatal" {
                0x0102
            } else {
                0x0000
            };
            let done = tds_done_token(status, 0);
            let stale = tds_tabular_packet(&done);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&stale).await.unwrap();
            for _ in 0..done.len() {
                let _ = crate::io::packet_reader::TdsPacketReader::read_byte(
                    client.transport.as_network_mut().unwrap(),
                )
                .await
                .unwrap();
            }
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        }

        let mut drain = vec![0u8; busy.len()];
        server.read_exact(&mut drain).await.unwrap();
        let (sync_res, ()) = tokio::join!(blocker.send_data(b"sync", None, None), async {
            loop {
                let (hdr, payload) = read_peer_frame(&mut server).await;
                if hdr.flags == SmpFlags::Data && hdr.sid == blocker.sid() {
                    assert_eq!(payload, b"sync", "{case}");
                    break;
                }
            }
        });
        sync_res.unwrap();

        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        drop(op);

        if mode == "complete_nonfatal_control" {
            assert!(
                !mars.is_dead(),
                "{case}: nonfatal DONE without txn stays live"
            );
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
        } else {
            assert!(
                mars.is_dead(),
                "{case}: fatal DONE_SRVERROR on non-reset checkout must retire without txn"
            );
        }
    }
}

/// Regression: `NetworkTransport::settle_smp_session` MUST retain no-skip
/// provenance (`ended_cleanly = true`) across `set_known_dead()` when a zero-byte
/// `DATA` frame (`MC-SMP 2.2.5`) precedes `FIN` after a clean withdrawal, clean
/// framing tail, or idle session — preserving an active transaction on
/// `mars.checkin_session` — while strictly excluding `Attention` and 1-byte `DATA`.
#[tokio::test]
async fn settle_smp_session_preserves_no_skip_for_empty_data_fin_on_checkin_session() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for scenario in [
        "withdrawal_empty_data_fin",
        "tail_empty_data_fin",
        "idle_empty_data_fin",
        "attention_empty_data_fin_control",
        "withdrawal_1byte_data_fin_control",
    ] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let dl = tokio::time::Instant::now() + Duration::from_secs(5);
        match scenario {
            "withdrawal_empty_data_fin" | "withdrawal_1byte_data_fin_control" => {
                let extra = usize::from(scenario == "withdrawal_1byte_data_fin_control");
                let mut partial = tds_tabular_packet(b"part");
                partial[0] = PacketType::SqlBatch as u8;
                partial[1] = 0x00;
                net.send(&partial).await.unwrap();
                let _ = read_peer_frame(&mut server).await;
                assert_eq!(
                    net.smp_settlement(),
                    SmpSettlement::Withdrawal,
                    "{scenario}"
                );
                let srv = tokio::spawn(async move {
                    let _ = read_peer_frame(&mut server).await; // IGNORE
                    let ans = tds_tabular_packet(&tds_done_token(0x0002, 0));
                    let mut h1 = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, ans.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h1);
                    let mut h2 = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, extra, 2, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h2);
                    let mut fin = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
                    server.write_all(&h1).await.unwrap();
                    server.write_all(&ans).await.unwrap();
                    server.write_all(&h2).await.unwrap();
                    if extra > 0 {
                        server.write_all(&[0xEE]).await.unwrap();
                    }
                    server.write_all(&fin).await.unwrap();
                    server
                });
                let err = net.settle_smp_session(dl).await.unwrap_err();
                assert!(
                    matches!(err, Error::ConnectionClosed(_)),
                    "{scenario}: {err:?}"
                );
                let _server = srv.await.unwrap();
            }
            "tail_empty_data_fin" => {
                let mut req = tds_tabular_packet(b"q");
                req[0] = PacketType::SqlBatch as u8;
                net.send(&req).await.unwrap();
                let _ = read_peer_frame(&mut server).await;
                let done = tds_done_token(0x0000, 0);
                let mut pkt1 = tds_tabular_packet(&done);
                pkt1[1] = 0x00; // non-EOM DONE
                let tail = tds_tabular_packet(&[]); // EOM empty framing tail
                let mut h1 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt1.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h1);
                server.write_all(&h1).await.unwrap();
                server.write_all(&pkt1).await.unwrap();
                for _ in 0..done.len() {
                    let _ = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net)
                        .await
                        .unwrap();
                }
                crate::io::packet_reader::TdsPacketReader::note_response_done(&mut net);
                assert_eq!(net.smp_settlement(), SmpSettlement::Tail, "{scenario}");
                let mut h2 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, tail.len(), 2, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h2);
                let mut h3 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, 0, 3, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h3);
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 3, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&h2).await.unwrap();
                server.write_all(&tail).await.unwrap();
                server.write_all(&h3).await.unwrap();
                server.write_all(&fin).await.unwrap();
                let err = net.settle_smp_session(dl).await.unwrap_err();
                assert!(
                    matches!(err, Error::ConnectionClosed(_)),
                    "{scenario}: {err:?}"
                );
            }
            "idle_empty_data_fin" => {
                let mut h1 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, 0, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h1);
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&h1).await.unwrap();
                server.write_all(&fin).await.unwrap();
                assert!(mux.see_arrived().await, "{scenario}");
                assert_eq!(net.smp_settlement(), SmpSettlement::Close, "{scenario}");
                let err = net.settle_smp_session(dl).await.unwrap_err();
                assert!(
                    matches!(err, Error::ConnectionClosed(_)),
                    "{scenario}: {err:?}"
                );
            }
            "attention_empty_data_fin_control" => {
                let mut req = tds_tabular_packet(b"q");
                req[0] = PacketType::SqlBatch as u8;
                net.send(&req).await.unwrap();
                let _ = read_peer_frame(&mut server).await;
                assert_eq!(net.smp_settlement(), SmpSettlement::Attention, "{scenario}");
                let srv = tokio::spawn(async move {
                    let _ = read_peer_frame(&mut server).await; // ATTENTION
                    let attn = tds_tabular_packet(&tds_done_token(0x0020, 0));
                    let mut h1 = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, attn.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h1);
                    let mut h2 = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, 0, 2, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h2);
                    let mut fin = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
                    server.write_all(&h1).await.unwrap();
                    server.write_all(&attn).await.unwrap();
                    server.write_all(&h2).await.unwrap();
                    server.write_all(&fin).await.unwrap();
                    server
                });
                let err = net.settle_smp_session(dl).await.unwrap_err();
                assert!(
                    matches!(err, Error::ConnectionClosed(_)),
                    "{scenario}: {err:?}"
                );
                let _server = srv.await.unwrap();
            }
            _ => unreachable!(),
        }

        // Low-level `SmpSettlement::Close` contract for queued 0-byte DATA is preserved.
        assert_eq!(net.smp_settlement(), SmpSettlement::Close, "{scenario}");
        mars.checkin_session(net);

        let expect_survive = matches!(
            scenario,
            "withdrawal_empty_data_fin" | "tail_empty_data_fin" | "idle_empty_data_fin"
        );
        if expect_survive {
            assert!(!mars.is_dead(), "{scenario}: must preserve active txn D");
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{scenario}"
            );
            assert!(!mars.with_env(SharedEnvState::is_uncertain), "{scenario}");
        } else {
            assert!(
                mars.is_dead(),
                "{scenario}: must invalidate and retire txn D"
            );
        }
    }
}

/// Regression: when a 13-byte `DONE_SRVERROR` is split across two TDS packets
/// (`FD 02 01` in non-EOM packet 1 consumed and `tds_read_buffer` reset on next
/// byte poll, remaining 10 bytes in EOM packet 2 + `FIN` queued in `recv_queue`),
/// BOTH child-first (`Drop`/`checkin_client`) and reverse `drop(op)` MUST
/// continue the persisted incremental scanner across `recv_queue` and retire
/// even without an active transaction — while split nonfatal `DONE` stays live.
#[tokio::test]
async fn child_first_and_reverse_disposal_catch_packet_split_done_srverror_after_buffer_reset() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (order, fatal_done) in [
        ("child_first_drop", true),
        ("child_first_checkin", true),
        ("reverse_op_first", true),
        ("child_first_drop", false),
        ("child_first_checkin", false),
        ("reverse_op_first", false),
    ] {
        let case = format!("order={order} fatal_done={fatal_done}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.try_prepare_reset(false).unwrap();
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

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        let status = if fatal_done { 0x0102 } else { 0x0000 };
        let done = tds_done_token(status, 0);
        let mut pkt1 = tds_tabular_packet(&done[..3]);
        pkt1[1] = 0x00; // non-EOM packet 1 (`FD 02 01` or `FD 00 00`)
        let pkt2 = tds_tabular_packet(&done[3..]); // EOM packet 2 (remaining 10 bytes)

        let mut h1 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt1.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h1);
        server.write_all(&h1).await.unwrap();
        server.write_all(&pkt1).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        for _ in 0..3 {
            let _ = crate::io::packet_reader::TdsPacketReader::read_byte(
                client.transport.as_network_mut().unwrap(),
            )
            .await
            .unwrap();
        }
        // Poll byte 4 -> Pending, resetting `tds_read_buffer` so packet 1's prefix
        // lives ONLY in the persisted incremental scanner!
        {
            let next_fut = crate::io::packet_reader::TdsPacketReader::read_byte(
                client.transport.as_network_mut().unwrap(),
            );
            tokio::pin!(next_fut);
            assert!(futures::poll!(&mut next_fut).is_pending(), "{case}");
        }

        // Queue EOM packet 2 + FIN in `recv_queue` without dequeuing it.
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt2.len(), 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&h2).await.unwrap();
        server.write_all(&pkt2).await.unwrap();
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        match order {
            "child_first_drop" => {
                drop(client);
                drop(op);
            }
            "child_first_checkin" => {
                mars.checkin_client(client);
                drop(op);
            }
            "reverse_op_first" => {
                drop(op);
                drop(client);
            }
            _ => unreachable!(),
        }

        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling admission must not hang")
            .unwrap();
        if fatal_done {
            assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{case}");
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert!(!mars.is_dead(), "{case}");
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
    }
}

/// Regression: acquiring `lifecycle` BEFORE leaf lock `phase` in
/// `ResetCarrierGuard::drop` closes the window where a late child disposal
/// claims `InProgress` after `CheckReverseDrop` finished but before the guard
/// acquires `lifecycle` to transition `ResetPhase::InFlight -> Armed`.
#[tokio::test]
async fn late_disposal_claim_before_rearm_lifecycle_lock_defers_rearm_atomically() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for peer_sends_data in [true, false] {
        let case = format!("peer_sends_data={peer_sends_data}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        mars.try_prepare_reset(true).unwrap();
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

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        // Arm Thread 1 (`drop(op)`) to pause AFTER `CheckReverseDrop` sees a
        // clean undispatched session, right before acquiring `lifecycle`!
        let disp = client.mars_disposition().unwrap();
        let (rearm_hit_tx, rearm_hit_rx) = std::sync::mpsc::channel();
        let (rearm_release_tx, rearm_release_rx) = std::sync::mpsc::channel();
        disp.arm_pause_before_rearm_lifecycle_for_test(rearm_hit_tx, rearm_release_rx);

        let t1 = std::thread::spawn(move || drop(op));
        rearm_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Hold `lifecycle` and release Thread 1 so Thread 1 is genuinely
        // blocked *waiting on `mars.lifecycle.lock()`* when late disposal runs!
        let lc_hold = mars.lifecycle.lock();
        rearm_release_tx.send(()).unwrap();
        let wait_dl = std::time::Instant::now() + Duration::from_secs(5);
        while mars.lifecycle.waiting_count_for_test() == 0 {
            assert!(
                std::time::Instant::now() < wait_dl,
                "{case}: Thread 1 never blocked waiting on lifecycle"
            );
            std::thread::yield_now();
        }

        // NOW deliver `DATA + FIN` (or clean `FIN`) and start Thread 2 (`drop(client)`),
        // pausing Thread 2 AFTER it claims `disposal = InProgress` (+ `invalidation = InProgress`)!
        if peer_sends_data {
            let done_pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&done_pkt).await.unwrap();
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        } else {
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        }
        assert!(mux.see_arrived().await, "{case}");

        let (child_hit_tx, child_hit_rx) = std::sync::mpsc::channel();
        let (child_release_tx, child_release_rx) = std::sync::mpsc::channel();
        if peer_sends_data {
            disp.arm_pause_after_claim_invalidation_for_test(child_hit_tx, child_release_rx);
        } else {
            disp.arm_pause_in_disposal_for_test(child_hit_tx, child_release_rx);
        }
        let t2 = std::thread::spawn(move || drop(client));
        child_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Release `lifecycle` so Thread 1 acquires `lifecycle -> phase`: it MUST
        // observe `InProgress` and defer re-arm instead of waking `sibling_admit`!
        drop(lc_hold);
        t1.join().unwrap();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !sibling_admit.is_finished(),
            "{case}: late disposal claim must prevent guard from publishing Armed"
        );
        assert!(!mars.is_dead(), "{case}");

        child_release_tx.send(()).unwrap();
        t2.join().unwrap();

        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling admission must not hang")
            .unwrap();
        if peer_sends_data {
            assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{case}");
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert_eq!(
                sib_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                Some(ResetConnectionMode::ResetSkipTran),
                "{case}"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            assert!(!mars.is_dead(), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
    }
}

/// Regression (`5112210598`): when an **awaited** queued non-reset start is
/// marked `TRACKED_SEND_REFUSED_DIRTY` (stale rollback `DATA` consumed before
/// peer `FIN`) and its `send().await` resolves with `Error::ConnectionClosed`
/// while `!session.is_dead()` (e.g. graceful shutdown tearing down queued
/// commands before `publish()` marks `mux` dead), `send_smp_until` MUST consult
/// `rb.track.was_refused_dirty()` before discarding `refused_start_rollback`
/// so `refused_start_clean` stays `false` and check-in retires active txn `D`
/// — while an awaited clean `FIN` (zero `DATA`) preserves `D`.
#[tokio::test]
async fn awaited_queued_start_refused_dirty_with_connection_closed_retires_active_txn() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

    // Stream wrapper that lets `busy`'s flush complete (countdown 1 -> 0) and
    // returns `Poll::Pending` on the coalesced 7-frame batch's flush (while
    // `Shutdown(true)` has already entered `in_graceful_teardown` inside
    // `start_batch`), so `SmpDriver` stays in `WriteState::Flushing` forever,
    // never stamps any session `FIN`, keeps `!session.is_dead()` and
    // `session.state() == FinReceived`, and runs `poll_teardown_cmds` to fail
    // `send_fut` with `Error::ConnectionClosed`.
    struct PendingShutdownStream {
        inner: tokio::io::DuplexStream,
        flushes_before_pause: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl AsyncRead for PendingShutdownStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for PendingShutdownStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let rem = self
                .flushes_before_pause
                .load(std::sync::atomic::Ordering::Acquire);
            if rem == 0 {
                return Poll::Pending;
            }
            if rem < usize::MAX {
                self.flushes_before_pause
                    .store(rem - 1, std::sync::atomic::Ordering::Release);
            }
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }
    impl Stream for PendingShutdownStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
        fn is_connection_dead(&self) -> bool {
            false
        }
    }

    let envchange_rollback: [u8; 14] = [
        0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08, 0xAA, 0x55, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    for send_rollback_before_fin in [true, false] {
        let case = format!("send_rollback_before_fin={send_rollback_before_fin}");
        let (client_stream, mut server) = duplex(2048);
        let flushes_before_pause = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        let mux = SmpMultiplexer::start(
            Box::new(PendingShutdownStream {
                inner: client_stream,
                flushes_before_pause: Arc::clone(&flushes_before_pause),
            }),
            INITIAL_SMP_WINDOW,
        );
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let blocker = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let blocker2 = mux.open_session().unwrap();
        server.read_exact(&mut syn).await.unwrap();

        let op = mars.admit_request(None, true, None, None).await.unwrap();
        assert!(op.reset_guard.is_none(), "{case}");
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        server.read_exact(&mut syn).await.unwrap();

        // Wedge the driver write path behind `blocker` (`busy = 3072` on `duplex(2048)`
        // leaves 1024 bytes after `sib_hdr`, so draining 2048 bytes leaves 1024 bytes
        // free for all 7 coalesced tiny frames + `Shutdown(true)` in ONE turn).
        let busy = vec![0xD9; 3072];
        blocker
            .send_data_with_hook(&busy, None, None, false, false, || {})
            .await
            .unwrap();
        let mut sib_hdr = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut sib_hdr).await.unwrap();

        let mut pkt = tds_tabular_packet(b"q");
        pkt[0] = PacketType::SqlBatch as u8;
        let session = net.smp_session_weak().unwrap().upgrade().unwrap();

        let err = {
            // Queue 7 tiny blocker frames (3 on `blocker` + 4 on `blocker2`,
            // staying within `MAX_LOCAL_INFLIGHT_SENDS_PER_SID = 4` per SID) +
            // `Shutdown(true)` (#8 = `MAX_FRAMES_PER_POLL`) so `poll_writes`
            // exits with `BudgetReached` BEFORE stamping ANY session `FIN`
            // (keeping `sid` strictly in `FinReceived` independent of `HashMap`
            // order) and `poll_teardown_cmds` completes `send_fut` (#9) with
            // `Error::ConnectionClosed`!
            for _ in 0..3 {
                blocker
                    .send_data_with_hook(b"x", None, None, false, false, || {})
                    .await
                    .unwrap();
            }
            for _ in 0..4 {
                blocker2
                    .send_data_with_hook(b"y", None, None, false, false, || {})
                    .await
                    .unwrap();
            }
            let shutdown_fut = mux.shutdown(true);
            tokio::pin!(shutdown_fut);
            let _ = futures::poll!(&mut shutdown_fut);

            let send_fut = net.send(&pkt);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");

            if send_rollback_before_fin {
                let mut body = Vec::new();
                body.extend_from_slice(&envchange_rollback);
                body.extend_from_slice(&tds_done_token(0x0000, 0));
                let stale = tds_tabular_packet(&body);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, stale.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&stale).await.unwrap();
                // Dispatch + consume `stale` inline (advancing `recv_payload_epoch`
                // and emptying `recv_queue`) BEFORE peer `FIN` arrives!
                assert_eq!(
                    mux.probe_arrived(),
                    crate::connection::transport::smp::ReuseProbe::Clean,
                    "{case}"
                );
                let got = session.try_recv_data().unwrap();
                assert_eq!(got.as_deref(), Some(stale.as_slice()), "{case}");
            }
            assert!(!session.has_queued_recv_bytes(), "{case}");

            // Deliver peer FIN and dispatch it inline via `probe_arrived()` so
            // `SmpFlags::Fin` freezes `TRACKED_SEND_REFUSED_DIRTY` (or clean
            // `TRACKED_SEND_REFUSED`) while `send_fut` is still awaited!
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, u32::from(send_rollback_before_fin), INITIAL_SMP_WINDOW)
                .encode(&mut fin);
            server.write_all(&fin).await.unwrap();
            assert_eq!(
                mux.probe_arrived(),
                crate::connection::transport::smp::ReuseProbe::Clean,
                "{case}"
            );

            // Allow `busy`'s flush (`1 -> 0`), then hold the coalesced 7-frame
            // batch's `poll_flush` at `Pending` while `Shutdown(true)` has
            // already populated `shutdown_sessions` (`in_graceful_teardown == true`),
            // so `poll_teardown_cmds` fails `send_fut` with `Error::ConnectionClosed`
            // and `SmpDriver` never leaves `WriteState::Flushing` or stamps any `FIN`!
            flushes_before_pause.store(1, std::sync::atomic::Ordering::Release);
            let mut drain = vec![0u8; 2048];
            server.read_exact(&mut drain).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), send_fut)
                .await
                .expect("awaited send must complete")
                .unwrap_err()
        };
        assert!(
            matches!(err, Error::ConnectionClosed(_)),
            "{case}: expected ConnectionClosed from teardown drain, got {err:?}"
        );
        assert!(
            !session.is_dead(),
            "{case}: mux must still be live when awaited send finishes"
        );
        assert_eq!(
            session.state(),
            crate::connection::transport::smp::SmpSessionState::FinReceived,
            "{case}: sid must still be FinReceived (not Closed) when classifying refusal"
        );
        assert_eq!(
            net.is_clean_peer_fin_without_payload(),
            !send_rollback_before_fin,
            "{case}: awaited ConnectionClosed refusal must honor TrackedSendHandle dirty bit"
        );

        mars.checkin_session(net);
        drop(op);
        if send_rollback_before_fin {
            assert!(
                mars.is_dead(),
                "{case}: dirty awaited ConnectionClosed must retire txn D"
            );
        } else {
            assert!(
                !mars.is_dead(),
                "{case}: clean awaited FIN must preserve txn D"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            mux.abort();
        }
    }
}

/// Regression: `checkin_session` MUST retire immediately when its first `io.rx`
/// probe confirms a same-SID `DATA` prefix (`Some(true)`), never delegating to
/// a second probe that could see contended `None` and drop a `Clean` session
/// without retiring — while a clean contended check-in still caches cleanly.
#[tokio::test]
async fn checkin_session_retires_immediately_on_confirmed_rx_prefix_without_double_probe() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Dirty leg: `Some(true)` on probe 1, then I/O cell held (`None`) across the rest!
    {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut data_hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, 21, 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut data_hdr);
        server.write_all(&data_hdr[..8]).await.unwrap();
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
            assert!(std::time::Instant::now() < dl);
            tokio::task::yield_now().await;
        }

        // After probe 1 confirms `Some(true)`, spawn a helper thread to lock
        // the I/O cell so any second probe returns `None`!
        let (release_io_tx, release_io_rx) = std::sync::mpsc::channel::<()>();
        let holder_slot: Arc<std::sync::Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let holder_for_hook = Arc::clone(&holder_slot);
        let cell = mux.read_cell().unwrap();
        *mars.after_checkin_session_rx_probe_for_test.lock().unwrap() = Some(Box::new(move || {
            let (locked_tx, locked_rx) = std::sync::mpsc::channel();
            let h = std::thread::spawn(move || {
                let _guard = cell
                    .try_lock_io()
                    .expect("I/O cell free right after probe 1");
                locked_tx.send(()).unwrap();
                let _ = release_io_rx.recv();
            });
            locked_rx.recv().unwrap();
            *holder_for_hook.lock().unwrap() = Some(h);
        }));

        mars.checkin_session(net);
        let _ = release_io_tx.send(());
        if let Some(h) = holder_slot.lock().unwrap().take() {
            h.join().unwrap();
        }
        assert!(
            mars.is_dead(),
            "confirmed same-SID io.rx prefix must retire even if I/O cell becomes contended"
        );
        assert_eq!(mars.cached_session_count(), 0);
    }

    // Clean-contention control: holding I/O cell across `checkin_session` caches cleanly.
    {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let net = mars.checkout_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let cell = mux.read_cell().unwrap();
        let io_guard = cell.try_lock_io().unwrap();
        mars.checkin_session(net);
        drop(io_guard);
        assert!(!mars.is_dead());
        assert_eq!(mars.cached_session_count(), 1);
    }
}

/// Regression: an ordinary (non-reset) child MUST NOT run an unfed
/// `carrier_disposition` scanner over `recv_queue`. When a nonfatal TDS packet
/// (starting with `COLMETADATA 0x81`) is split across two SMP `DATA` frames and
/// the queued second SMP frame begins with a literal 21-byte EOM `DONE_SRVERROR`
/// byte sequence inside a binary column followed by real ordinary `DONE(0x0000)`
/// + `FIN`, disposal MUST stay live — whereas a real split `DONE_SRVERROR`
/// control MUST retire.
#[tokio::test]
async fn ordinary_child_split_binary_continuation_with_done_srverror_bytes_does_not_retire() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for is_real_fatal in [false, true] {
        let case = format!("is_real_fatal={is_real_fatal}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        assert!(op.reset_guard.is_none(), "{case}");
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let fake_srverror_pkt = tds_tabular_packet(&tds_done_token(0x0102, 0));
        assert_eq!(fake_srverror_pkt.len(), 21);

        let (smp1, smp2) = if !is_real_fatal {
            // Real valid MS-TDS 2.2.7.4/2.2.7.20 `BIGVARBINARY(100)` COLMETADATA
            // + `ROW (0xD1)` carrying the 21-byte fake `DONE_SRVERROR` packet inside
            // its binary column value + real ordinary 13-byte `DONE(0x0000)`.
            // Split right before the embedded fake `DONE_SRVERROR` bytes across SMP frames!
            let mut payload = vec![
                0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xA5, 0x64, 0x00, 0x01, b'b',
                0x00, 0xD1, 0x15, 0x00,
            ];
            let split_at =
                crate::io::packet_writer::PacketWriter::PACKET_HEADER_SIZE + payload.len();
            payload.extend_from_slice(&fake_srverror_pkt);
            payload.extend_from_slice(&tds_done_token(0x0000, 0));
            let full_pkt = tds_tabular_packet(&payload);
            (full_pkt[..split_at].to_vec(), full_pkt[split_at..].to_vec())
        } else {
            // Real 21-byte EOM `DONE_SRVERROR` packet split at byte 4 across two SMP frames.
            (
                fake_srverror_pkt[..4].to_vec(),
                fake_srverror_pkt[4..].to_vec(),
            )
        };

        let mut h1 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, smp1.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h1);
        server.write_all(&h1).await.unwrap();
        server.write_all(&smp1).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        // Dequeue ONLY SMP frame 1 into `tds_read_buffer` (`Pending` waiting for frame 2).
        {
            let read_fut = crate::io::packet_reader::TdsPacketReader::read_byte(
                client.transport.as_network_mut().unwrap(),
            );
            tokio::pin!(read_fut);
            assert!(futures::poll!(&mut read_fut).is_pending(), "{case}");
        }

        // Queue SMP frame 2 + FIN in `recv_queue` without dequeuing it.
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, smp2.len(), 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&h2).await.unwrap();
        server.write_all(&smp2).await.unwrap();
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        mars.checkin_client(client);
        drop(op);
        if is_real_fatal {
            assert!(
                mars.is_dead(),
                "{case}: real split DONE_SRVERROR must retire"
            );
        } else {
            assert!(
                !mars.is_dead(),
                "{case}: binary continuation resembling DONE_SRVERROR must NOT spuriously retire"
            );
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
        }
    }
}

/// Regression (`5112584182`): physical EOF arriving after a truncated nonempty
/// SMP `DATA` frame (bytes still sitting in `io.rx` without `see_arrived()`)
/// MUST publish `BrokenUnrecoverable` (NOT `BrokenIdle`) for both cached
/// `Client` and `Transport` sessions, while complete zero-length `DATA` + EOF
/// and clean EOF still publish `BrokenIdle`.
#[tokio::test]
async fn idle_eof_with_truncated_rx_data_publishes_broken_unrecoverable_not_broken_idle() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (cached_kind, wire_case) in [
        ("client", "truncated_nonempty_data_eof"),
        ("transport", "truncated_nonempty_data_eof"),
        ("client", "complete_empty_data_eof_control"),
        ("transport", "clean_eof_control"),
    ] {
        let case = format!("cached={cached_kind} wire={wire_case}");
        let (mars, mut server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let mut syn = [0u8; SMP_HEADER_SIZE];

        let cached_sid = if cached_kind == "client" {
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let client = mars.build_admitted_client(&op).unwrap();
            let sid = client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            server.read_exact(&mut syn).await.unwrap();
            mars.checkin_client(client);
            drop(op);
            sid
        } else {
            let net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            server.read_exact(&mut syn).await.unwrap();
            mars.checkin_session(net);
            sid
        };
        assert_eq!(mars.cached_session_count(), 1, "{case}");

        match wire_case {
            "truncated_nonempty_data_eof" => {
                // Header declares 21 payload bytes, write only 3 bytes, then immediate EOF!
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(cached_sid, 21, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&[0x04, 0x01, 0x00]).await.unwrap();
                drop(server);
            }
            "complete_empty_data_eof_control" => {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(cached_sid, 0, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                drop(server);
            }
            "clean_eof_control" => {
                drop(server);
            }
            _ => unreachable!(),
        }

        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while !mars.awaits_recovery() && !mars.is_dead() {
            assert!(std::time::Instant::now() < dl, "{case}");
            let _ = mux.probe_arrived();
            tokio::task::yield_now().await;
        }
        if wire_case == "truncated_nonempty_data_eof" {
            assert!(
                mars.is_dead(),
                "{case}: truncated nonempty DATA + EOF must publish BrokenUnrecoverable"
            );
            assert!(!mars.awaits_recovery(), "{case}");
        } else {
            assert!(
                mars.awaits_recovery(),
                "{case}: clean/empty-DATA EOF allows BrokenIdle"
            );
            assert!(!mars.is_dead(), "{case}");
        }
    }
}

/// Regression: sending `ATTENTION` inside `settle_smp_session` MUST NOT wipe
/// `inbound_fatal_scanner`'s persisted non-EOM tail; a `DONE_SRVERROR` split
/// across a compacted non-EOM packet (`FD 02 01` read, next byte `Pending`) and
/// a post-`ATTENTION` EOM suffix followed by `DONE_ATTN` MUST retire the shared
/// multiplexer, while a nonfatal split `DONE` + `DONE_ATTN` keeps siblings alive.
#[tokio::test]
async fn settle_smp_session_attention_preserves_split_done_srverror_across_buffer_compaction() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for fatal_done in [true, false] {
        let case = format!("fatal_done={fatal_done}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let status = if fatal_done { 0x0102 } else { 0x0000 };
        let done = tds_done_token(status, 0);
        // Lead with `COLMETADATA (0x81)` so prefix walking stops and only
        // `drain_unparsed_inner`'s EOM tail (seeded from `inbound_fatal_scanner`
        // after `tds_read_buffer` compaction!) can recognize the split DONE!
        let mut pkt1_body = vec![0x81u8, 0x00, 0x00];
        pkt1_body.extend_from_slice(&done[..3]);
        let mut pkt1 = tds_tabular_packet(&pkt1_body);
        pkt1[1] = 0x00; // non-EOM packet 1 (`81 00 00` + `FD 02 01` or `FD 00 00`)
        let pkt2 = tds_tabular_packet(&done[3..]); // EOM packet 2 (remaining 10 bytes)

        let mut h1 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt1.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h1);
        server.write_all(&h1).await.unwrap();
        server.write_all(&pkt1).await.unwrap();
        for _ in 0..pkt1_body.len() {
            let _ = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net)
                .await
                .unwrap();
        }
        // Poll next byte -> Pending, compacting/resetting `tds_read_buffer`!
        {
            let next_fut = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net);
            tokio::pin!(next_fut);
            assert!(futures::poll!(&mut next_fut).is_pending(), "{case}");
        }
        assert_eq!(net.smp_settlement(), SmpSettlement::Attention, "{case}");

        let srv = tokio::spawn(async move {
            let (hdr, payload) = read_peer_frame(&mut server).await;
            assert_eq!(hdr.sid, sid);
            assert_eq!(payload[0], PacketType::Attention as u8);
            // Send the 10-byte EOM suffix of the split DONE, followed by a
            // separate normal EOM `DONE_ATTN`.
            let attn = tds_tabular_packet(&tds_done_token(0x0020, 0));
            let mut h2 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt2.len(), 2, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h2);
            let mut h3 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, attn.len(), 3, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h3);
            server.write_all(&h2).await.unwrap();
            server.write_all(&pkt2).await.unwrap();
            server.write_all(&h3).await.unwrap();
            server.write_all(&attn).await.unwrap();
            server
        });

        let dl = tokio::time::Instant::now() + Duration::from_secs(5);
        let res = net.settle_smp_session(dl).await;
        let _server = srv.await.unwrap();
        if fatal_done {
            assert!(
                matches!(res, Err(Error::ConnectionClosed(_))),
                "{case}: split DONE_SRVERROR during ATTENTION settle must fail closed, got {res:?}"
            );
            assert!(mux.is_dead(), "{case}: shared mux must be retired");
        } else {
            res.unwrap();
            assert!(
                !mux.is_dead(),
                "{case}: nonfatal split DONE + DONE_ATTN stays live"
            );
        }
    }
}

/// Regression: verified `ENVCHANGE 18` resets stale-dirty carrier history (so a
/// clean second request is never poisoned), while keeping `SmpTransportIo`'s
/// continuous `inbound_fatal_scanner` alive through the reply's EOM — so an
/// `ENVCHANGE 18` + `FD 02 01` non-EOM packet followed by external drop and
/// queued EOM suffix + `FIN` still retires siblings even with NO active txn.
#[tokio::test]
async fn reset_ack_keeps_inbound_fatal_scanner_alive_for_split_done_srverror_before_eom() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let envchange_reset: [u8; 6] = [0xE3, 0x03, 0x00, 0x12, 0x00, 0x00]; // ResetConnection (18)

    for fatal_done in [true, false] {
        let case = format!("fatal_done={fatal_done}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let status = if fatal_done { 0x0102 } else { 0x0000 };
        let done = tds_done_token(status, 0);
        // Valid 1-column INT4 `COLMETADATA (0x81)`: count=1, user_type=0 (u32),
        // flags=0 (u16), type=0x38 (Int4), col_name="" (u8 len=0).
        // `execute()` verifies `ENVCHANGE 18` (detaching `carrier_disposition`),
        // stops on `COLMETADATA` (which disables prefix walking), and then
        // `close_query()` consumes `FD 02 01` and compacts `tds_read_buffer` —
        // proving ONLY `inbound_fatal_scanner`'s persisted tail + EOM `pkt2`
        // catches the split `DONE_SRVERROR`!
        let colmetadata_int4: [u8; 11] = [
            0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x38, 0x00,
        ];
        let mut pkt1_body = Vec::new();
        pkt1_body.extend_from_slice(&envchange_reset);
        pkt1_body.extend_from_slice(&colmetadata_int4);
        pkt1_body.extend_from_slice(&done[..3]);
        let mut pkt1 = tds_tabular_packet(&pkt1_body);
        pkt1[1] = 0x00; // non-EOM packet 1 (`ENVCHANGE 18` + `COLMETADATA` + `FD 02 01`/`FD 00 00`)
        let pkt2 = tds_tabular_packet(&done[3..]); // EOM packet 2 (remaining 10 bytes)

        let srv_task = tokio::spawn(async move {
            let (hdr, payload) = read_peer_frame(&mut server).await;
            assert_eq!(hdr.sid, sid);
            assert_ne!(payload[1] & PacketStatusFlags::ResetConnection as u8, 0);
            let mut h1 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h1);
            server.write_all(&h1).await.unwrap();
            server.write_all(&pkt1).await.unwrap();
            server
        });
        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let mut server = srv_task.await.unwrap();
        assert!(client.mars_reset_was_acknowledged(), "{case}");
        // Poll `close_query()` once so `DoneTokenParser` consumes `FD 02 01`
        // and parks on `Pending` (compacting `tds_read_buffer`), then drop it!
        {
            let close_fut = client.close_query();
            tokio::pin!(close_fut);
            assert!(futures::poll!(&mut close_fut).is_pending(), "{case}");
        }

        // Queue EOM packet 2 (remaining 10 bytes) + peer `FIN`, then settle & check in!
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt2.len(), 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&h2).await.unwrap();
        server.write_all(&pkt2).await.unwrap();
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        settle_carrier_guard(&mut client, &mut op.reset_guard);
        mars.checkin_client(client);
        drop(op);

        if fatal_done {
            assert!(
                mars.is_dead(),
                "{case}: split DONE_SRVERROR after ENVCHANGE ACK must still retire siblings"
            );
        } else {
            assert!(
                !mars.is_dead(),
                "{case}: nonfatal split DONE after ACK stays live"
            );
            assert!(mars.with_env(SharedEnvState::is_uncertain), "{case}");
        }
    }
}

/// Regression: `checkin_client` MUST claim `DisposalStage::InProgress` BEFORE
/// `classify_for_mars_cache()` inspects mutable inbound state, so a concurrent
/// `ResetCarrierGuard::drop` resuming while `checkin_client` is parked inside
/// `session.state()` defers re-arm instead of waking siblings ahead of retirement.
#[tokio::test]
async fn checkin_client_claims_inprogress_before_classifying_preventing_guard_rearm() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for peer_sends_data in [true, false] {
        let case = format!("peer_sends_data={peer_sends_data}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        mars.try_prepare_reset(true).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let client = mars.build_admitted_client(&op).unwrap();
        let session = client
            .transport
            .as_network()
            .and_then(NetworkTransport::smp_session_weak)
            .unwrap()
            .upgrade()
            .unwrap();
        let sid = session.sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        // Pause Thread 1 (`drop(op)`) after its clean initial scan, before `lifecycle`.
        let disp = client.mars_disposition().unwrap();
        let (rearm_hit_tx, rearm_hit_rx) = std::sync::mpsc::channel();
        let (rearm_release_tx, rearm_release_rx) = std::sync::mpsc::channel();
        disp.arm_pause_before_rearm_lifecycle_for_test(rearm_hit_tx, rearm_release_rx);
        let t1 = std::thread::spawn(move || drop(op));
        rearm_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        if peer_sends_data {
            let done_pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, done_pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&done_pkt).await.unwrap();
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        } else {
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
        }
        assert!(mux.see_arrived().await, "{case}");

        // Pause Thread 2 (`checkin_client`) INSIDE `classify_for_mars_cache()`
        // (via `session.state()` hook) — BEFORE `apply_disposal_verdict` runs!
        let (cls_hit_tx, cls_hit_rx) = std::sync::mpsc::channel();
        let (cls_release_tx, cls_release_rx) = std::sync::mpsc::channel::<()>();
        session.set_before_state_lock_for_test(move || {
            let _ = cls_hit_tx.send(());
            let _ = cls_release_rx.recv();
        });
        let mars_t = Arc::clone(&mars);
        let t2 = std::thread::spawn(move || mars_t.checkin_client(client));
        cls_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Resume & join Thread 1 while Thread 2 is parked inside classification:
        // `checkin_client` MUST already have claimed `InProgress`, so Thread 1
        // defers re-arm instead of waking `sibling_admit`!
        rearm_release_tx.send(()).unwrap();
        t1.join().unwrap();
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        assert!(
            !sibling_admit.is_finished(),
            "{case}: checkin_client must hold InProgress across classify_for_mars_cache"
        );
        assert!(!mars.is_dead(), "{case}");

        cls_release_tx.send(()).unwrap();
        t2.join().unwrap();

        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling admission must not hang")
            .unwrap();
        if peer_sends_data {
            assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{case}");
            assert!(mars.is_dead(), "{case}");
        } else {
            let sib_op = sib_res.unwrap();
            assert_eq!(
                sib_op.reset_guard.as_ref().map(ResetCarrierGuard::mode),
                Some(ResetConnectionMode::ResetSkipTran),
                "{case}"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            assert!(!mars.is_dead(), "{case}");
            sib_op.reset_guard.unwrap().mark_acknowledged();
        }
    }
}

/// Regression: if an 8-byte same-SID `DATA` prefix arrives into `io.rx` *after*
/// `checkin_session` or `checkin_client` passed its initial clean check while
/// waiting to acquire `lifecycle`, cache admission MUST reject and retire it
/// (keeping the cache empty), while an unrelated sibling prefix caches cleanly.
#[tokio::test]
async fn cache_push_rejects_and_retires_late_same_sid_io_rx_prefix_under_lifecycle_lock() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (entry_kind, same_sid) in [
        ("checkin_session", true),
        ("checkin_session", false),
        ("checkin_client", true),
        ("checkin_client", false),
    ] {
        let case = format!("entry={entry_kind} same_sid={same_sid}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let other = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let (sid, worker) = if entry_kind == "checkin_session" {
            let net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            server.read_exact(&mut syn).await.unwrap();
            let lc = mars.lifecycle.lock();
            let mars_t = Arc::clone(&mars);
            let h = std::thread::spawn(move || mars_t.checkin_session(net));
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            while mars.lifecycle.waiting_count_for_test() == 0 {
                assert!(std::time::Instant::now() < dl, "{case}");
                std::thread::yield_now();
            }
            (sid, (h, lc, None))
        } else {
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let client = mars.build_admitted_client(&op).unwrap();
            let sid = client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            server.read_exact(&mut syn).await.unwrap();
            let lc = mars.lifecycle.lock();
            let mars_t = Arc::clone(&mars);
            let h = std::thread::spawn(move || mars_t.checkin_client(client));
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            while mars.lifecycle.waiting_count_for_test() == 0 {
                assert!(std::time::Instant::now() < dl, "{case}");
                std::thread::yield_now();
            }
            (sid, (h, lc, Some(op)))
        };
        let (h, lc, op) = worker;

        // While `lc` is held (after initial classification already passed!),
        // pull an 8-byte SMP DATA prefix into `io.rx`!
        let target_sid = if same_sid { sid } else { other.sid() };
        let mut data_hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(target_sid, 21, 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut data_hdr);
        server.write_all(&data_hdr[..8]).await.unwrap();
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
            assert!(std::time::Instant::now() < dl, "{case}");
            tokio::task::yield_now().await;
        }

        drop(lc);
        h.join().unwrap();
        drop(op);

        if same_sid {
            assert!(
                mars.is_dead(),
                "{case}: late same-SID io.rx prefix must reject cache push and retire"
            );
            assert_eq!(mars.cached_session_count(), 0, "{case}");
        } else {
            assert!(
                !mars.is_dead(),
                "{case}: sibling-only prefix must cache cleanly"
            );
            assert_eq!(mars.cached_session_count(), 1, "{case}");
        }
    }
}

/// Regression: when a clean non-reset request start parks on SMP send-window
/// credit wait *before enqueue* (so no `TrackedSendHandle` exists), peer
/// rollback `DATA + FIN` fails it with `ConnectionClosed`. `send_smp_until`
/// MUST snapshot `start_epoch` before the wait and mark the refusal dirty so
/// consuming the stale bytes before check-in still retires active txn `D` —
/// while zero-length `DATA + FIN` preserves `D` with zero request bytes on wire.
#[tokio::test]
async fn credit_wait_pre_enqueue_fin_with_rollback_data_retires_active_txn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let envchange_rollback: [u8; 14] = [
        0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08, 0xAA, 0x55, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    for send_rollback in [true, false] {
        let case = format!("send_rollback={send_rollback}");
        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        // Exhaust `INITIAL_SMP_WINDOW` (4) send credits with 4 completed
        // single-packet requests (server never advances `wndw` past 4!).
        for seq in 1..=INITIAL_SMP_WINDOW {
            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            net.send(&req).await.unwrap();
            let (hdr, _) = read_peer_frame(&mut server).await;
            assert_eq!((hdr.flags, hdr.sid, hdr.seqnum), (SmpFlags::Data, sid, seq));
            let done = tds_done_token(0x0000, 0);
            let reply = tds_tabular_packet(&done);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, reply.len(), seq, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&reply).await.unwrap();
            for _ in 0..done.len() {
                let _ = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net)
                    .await
                    .unwrap();
            }
            crate::io::packet_reader::TdsPacketReader::note_response_done(&mut net);
            assert_eq!(net.smp_settlement(), SmpSettlement::Clean, "{case}");
        }

        // Request 5 parks on SMP send-window credit wait BEFORE enqueue (zero TrackedSendHandle!).
        let mut req5 = tds_tabular_packet(b"req5");
        req5[0] = PacketType::SqlBatch as u8;
        let next_recv_seq = INITIAL_SMP_WINDOW + 1;
        let err = {
            let send_fut = net.send(&req5);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending(), "{case}");

            if send_rollback {
                let mut body = Vec::new();
                body.extend_from_slice(&envchange_rollback);
                body.extend_from_slice(&tds_done_token(0x0000, 0));
                let stale = tds_tabular_packet(&body);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, stale.len(), next_recv_seq, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&stale).await.unwrap();
            } else {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, 0, next_recv_seq, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
            }
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, next_recv_seq, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();

            tokio::time::timeout(Duration::from_secs(5), send_fut)
                .await
                .expect("credit-wait send must fail on peer FIN")
                .unwrap_err()
        };
        assert!(matches!(err, Error::ConnectionClosed(_)), "{case}: {err:?}");

        // Consume the stale rollback (or skip empty DATA) BEFORE check-in!
        if send_rollback {
            let total = envchange_rollback.len() + 13;
            for _ in 0..total {
                let _ = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net)
                    .await
                    .unwrap();
            }
        } else {
            let eof = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net)
                .await
                .unwrap_err();
            assert!(matches!(eof, Error::ConnectionClosed(_)), "{case}: {eof:?}");
        }

        mars.checkin_session(net);
        if send_rollback {
            assert!(
                mars.is_dead(),
                "{case}: credit-wait pre-enqueue rollback DATA + FIN must retire txn D"
            );
        } else {
            assert!(
                !mars.is_dead(),
                "{case}: credit-wait zero-byte DATA + FIN must preserve txn D"
            );
            assert_eq!(
                mars.txn_state.lock().unwrap().descriptor(),
                0x55AA,
                "{case}"
            );
            // Prove zero outgoing `req5` `DATA` bytes ever hit the wire: the next
            // frame emitted for `sid` on check-in is strictly `FIN`, never `DATA`.
            let next = next_fin_or_data(&mut server).await;
            assert_eq!(
                (next.flags, next.sid),
                (SmpFlags::Fin, sid),
                "{case}: refused credit-wait send must emit zero outgoing DATA frames"
            );
        }
    }

    // Isolated epoch-change leg: drain the stale rollback frame directly off
    // `session_weak` WHILE `net.send(&req5)` is still parked on credit wait
    // (BEFORE `FIN` arrives), so `has_queued_recv_bytes()` is FALSE at refusal
    // time and ONLY `start_epoch != recv_payload_epoch()` detects it!
    {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let mut net = mars.checkout_session().unwrap();
        let session_weak = net.smp_session_weak().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        for seq in 1..=INITIAL_SMP_WINDOW {
            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            net.send(&req).await.unwrap();
            let (hdr, _) = read_peer_frame(&mut server).await;
            assert_eq!((hdr.flags, hdr.sid, hdr.seqnum), (SmpFlags::Data, sid, seq));
            let done = tds_done_token(0x0000, 0);
            let reply = tds_tabular_packet(&done);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, reply.len(), seq, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&reply).await.unwrap();
            for _ in 0..done.len() {
                let _ = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net)
                    .await
                    .unwrap();
            }
            crate::io::packet_reader::TdsPacketReader::note_response_done(&mut net);
            assert_eq!(net.smp_settlement(), SmpSettlement::Clean);
        }

        let mut req5 = tds_tabular_packet(b"req5");
        req5[0] = PacketType::SqlBatch as u8;
        let next_recv_seq = INITIAL_SMP_WINDOW + 1;
        let err = {
            let send_fut = net.send(&req5);
            tokio::pin!(send_fut);
            assert!(futures::poll!(&mut send_fut).is_pending());

            // Deliver rollback DATA and DRAIN it from `recv_queue` BEFORE peer FIN!
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, 1, next_recv_seq, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&[0xE3]).await.unwrap();
            assert!(mux.see_arrived().await);

            let live_session = session_weak.upgrade().unwrap();
            let drained = live_session.try_recv_data().unwrap();
            assert_eq!(drained.as_deref(), Some(&[0xE3u8][..]));
            assert!(
                !live_session.has_queued_recv_bytes(),
                "recv_queue must be empty before FIN so only start_epoch catches the stale DATA"
            );

            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, next_recv_seq, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();

            tokio::time::timeout(Duration::from_secs(5), send_fut)
                .await
                .expect("credit-wait send must fail on peer FIN")
                .unwrap_err()
        };
        assert!(matches!(err, Error::ConnectionClosed(_)));
        mars.checkin_session(net);
        assert!(
            mars.is_dead(),
            "isolated pre-FIN epoch drain during credit wait must retire active txn"
        );
    }
}

/// Regression (`5112584221`): `UnframedTdsServerErrorScanner`'s message-prefix
/// token walker MUST detect class-20+ `ERROR` (`0xAA`, `MS-TDS 2.2.7.10`) +
/// ordinary `DONE_ERROR(0x0002)` + `FIN` across chunk boundaries (queued,
/// already consumed, and preceded by `ENVCHANGE`), retiring siblings even with
/// NO active transaction — while nonfatal `ERROR(class=16)` and a `COLMETADATA`
/// + `ROW` carrying an embedded `ERROR(class=20)` byte pattern stay live.
#[tokio::test]
async fn fatal_class_20_error_token_without_done_srverror_retires_across_queued_and_consumed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let build_error_token = |class: u8| -> Vec<u8> {
        // MS-TDS 2.2.7.10: 0xAA + len(u16 LE) + Number(u32) + State(u8) + Class(u8)
        // + Msg("hi": 2 UTF-16LE chars = 4 bytes) + Server("") + Proc("") + Line(u32)
        // body_len = 4 + 1 + 1 + 2 + 4 + 1 + 1 + 4 = 18 (0x12, 0x00).
        vec![
            0xAA, 0x12, 0x00, 0x50, 0xC3, 0x00, 0x00, 0x01, class, 0x02, 0x00, b'h', 0x00, b'i',
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        ]
    };
    // Real MS-TDS 2.2.7.9 Database (0x01) ENVCHANGE: new="d", old="m" (len = 7).
    let envchange_db: [u8; 10] = [0xE3, 0x07, 0x00, 0x01, 0x01, b'd', 0x00, 0x01, b'm', 0x00];

    for case in [
        "queued_split_error20_reverse_drop",
        "consumed_error20_before_fin_non_reset",
        "envchange_plus_error20_child_first",
        "error16_nonfatal_control",
        "colmetadata_row_embedded_error20_control",
    ] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let use_reset = matches!(
            case,
            "queued_split_error20_reverse_drop"
                | "envchange_plus_error20_child_first"
                | "error16_nonfatal_control"
        );
        if use_reset {
            mars.try_prepare_reset(false).unwrap();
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

        let sibling_admit = use_reset.then(|| {
            tokio::spawn({
                let mars = Arc::clone(&mars);
                async move { mars.admit_request(None, true, None, None).await }
            })
        });
        if sibling_admit.is_some() {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        }

        let mut body = Vec::new();
        match case {
            "queued_split_error20_reverse_drop" | "consumed_error20_before_fin_non_reset" => {
                body.extend_from_slice(&build_error_token(20));
                body.extend_from_slice(&tds_done_token(0x0002, 0)); // DONE_ERROR only (NO SRVERROR!)
            }
            "envchange_plus_error20_child_first" => {
                body.extend_from_slice(&envchange_db);
                body.extend_from_slice(&build_error_token(21));
                body.extend_from_slice(&tds_done_token(0x0002, 0));
            }
            "error16_nonfatal_control" => {
                body.extend_from_slice(&build_error_token(16));
                body.extend_from_slice(&tds_done_token(0x0002, 0));
            }
            "colmetadata_row_embedded_error20_control" => {
                // Real valid MS-TDS 2.2.7.4/2.2.7.20 `BIGVARBINARY(100)` COLMETADATA
                // + `ROW (0xD1)` carrying an embedded `ERROR(20)` byte pattern inside
                // its binary column value + `DONE(0x0000)`.
                let err20 = build_error_token(20);
                body.extend_from_slice(&[
                    0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xA5, 0x64, 0x00, 0x01,
                    b'b', 0x00, 0xD1,
                ]);
                body.extend_from_slice(&(err20.len() as u16).to_le_bytes());
                body.extend_from_slice(&err20);
                body.extend_from_slice(&tds_done_token(0x0000, 0));
            }
            _ => unreachable!(),
        }
        let pkt = tds_tabular_packet(&body);
        // Split right across the `Class` byte (offset 8 + 8 = 16) into two SMP chunks!
        let (part1, part2) = pkt.split_at(16);
        for (seq, chunk) in [(1u32, part1), (2u32, part2)] {
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, chunk.len(), seq, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(chunk).await.unwrap();
        }
        if case == "consumed_error20_before_fin_non_reset" {
            for _ in 0..body.len() {
                let _ = crate::io::packet_reader::TdsPacketReader::read_byte(
                    client.transport.as_network_mut().unwrap(),
                )
                .await
                .unwrap();
            }
        }
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        match case {
            "queued_split_error20_reverse_drop" => {
                drop(op);
                drop(client);
            }
            _ => {
                mars.checkin_client(client);
                drop(op);
            }
        }

        let expect_fatal = matches!(
            case,
            "queued_split_error20_reverse_drop"
                | "consumed_error20_before_fin_non_reset"
                | "envchange_plus_error20_child_first"
        );
        if let Some(sib) = sibling_admit {
            let sib_res = tokio::time::timeout(Duration::from_secs(5), sib)
                .await
                .expect("sibling must wake")
                .unwrap();
            if expect_fatal {
                assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{case}");
            } else {
                let sib_op = sib_res.unwrap();
                sib_op.reset_guard.unwrap().mark_acknowledged();
            }
        }
        assert_eq!(mars.is_dead(), expect_fatal, "{case}");
    }
}

/// Regression (`5112584252`): `ResetCarrierGuard::drop` MUST keep `phase` locked
/// across the `ResetPhase::InFlight -> Armed` write (under `lifecycle -> phase`)
/// so no concurrent `claim_disposal` / `claim_invalidation` can slip between the
/// phase check and publishing `Armed`.
#[tokio::test]
async fn rearm_keeps_phase_lock_held_across_reset_armed_transition() {
    use tokio::io::AsyncReadExt;

    let (client_stream, mut server) = duplex(1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &create_test_negotiated_settings_internal(),
        RecoveryContext::new(),
    );
    mars.try_prepare_reset(true).unwrap();
    let op = mars.admit_request(None, true, None, None).await.unwrap();
    let client = mars.build_admitted_client(&op).unwrap();
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut syn).await.unwrap();

    let disp = client.mars_disposition().unwrap();
    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    disp.arm_pause_after_rearm_phase_check_for_test(hit_tx, release_rx);

    let t1 = std::thread::spawn(move || drop(op));
    hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // While Thread 1 is parked right between the `phase` check and `*reset = Armed`,
    // `phase` MUST still be locked so another thread cannot claim `InProgress`!
    let disp_t2 = Arc::clone(&disp);
    let claimed_during_window =
        std::thread::spawn(move || disp_t2.try_claim_disposal_nonblocking_for_test())
            .join()
            .unwrap();
    assert!(
        !claimed_during_window,
        "phase lock must remain held across ResetPhase::Armed assignment"
    );

    release_tx.send(()).unwrap();
    t1.join().unwrap();
    drop(client);
    assert!(!mars.is_dead());
    assert!(mars.reset_pending());
}

fn build_error_token_for_test(class: u8) -> Vec<u8> {
    // MS-TDS 2.2.7.10: 0xAA + len(u16 LE=18) + Number(u32) + State(u8) + Class(u8)
    // + Msg("hi": 2 UTF-16LE chars) + Server("") + Proc("") + Line(u32).
    vec![
        0xAA, 0x12, 0x00, 0x50, 0xC3, 0x00, 0x00, 0x01, class, 0x02, 0x00, b'h', 0x00, b'i', 0x00,
        0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
    ]
}

fn build_colmetadata_int4_for_test() -> Vec<u8> {
    // MS-TDS 2.2.7.4: COLMETADATA (0x81), 1 col, UserType=0, Flags=0, INT4 (0x38), ColName="a".
    vec![
        0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x38, 0x01, b'a', 0x00,
    ]
}

fn build_colmetadata_bigvarbinary_for_test(max_len: u16) -> Vec<u8> {
    // MS-TDS 2.2.7.4: COLMETADATA (0x81), 1 col, BIGVARBINARY(max_len), ColName="b".
    let mut out = vec![0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xA5];
    out.extend_from_slice(&max_len.to_le_bytes());
    out.extend_from_slice(&[0x01, b'b', 0x00]);
    out
}

fn build_row_bigvarbinary_for_test(value: &[u8]) -> Vec<u8> {
    // MS-TDS 2.2.7.20: ROW (0xD1) + u16 len + bytes.
    let mut out = vec![0xD1];
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value);
    out
}

/// Regression (Finding #9): deterministic paused-time cache-eviction test
/// proving a grown session evicting `oldest_sid` with an 8-byte same-SID
/// `io.rx` prefix retires the shared connection without wall-clock flakiness.
#[tokio::test(start_paused = true)]
async fn grown_session_cache_eviction_retires_when_oldest_has_same_sid_rx_prefix() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (mux, mars, mut server) = growing_mars(1024);
    let ungrown: Vec<_> = (0..DEFAULT_MARS_SESSION_CACHE_CAPACITY)
        .map(|_| mux.open_session().unwrap())
        .collect();
    let oldest_sid = ungrown[0].sid();
    let grown = mux.open_session().unwrap();
    retrieve_fast(&mut server, &grown, 1, 64).await;
    assert!(
        grown.granted_growth() > 0,
        "newcomer must have positive window growth to evict oldest_sid"
    );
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

    // `5113762858`: pre-admit a sibling BEFORE the partial frame lands so
    // `preadmitted` is already past admission when eviction runs.
    let preadmitted = mars.admit_request(None, true, None, None).await.unwrap();

    let mut data_hdr = [0u8; SMP_HEADER_SIZE];
    SmpHeader::data(oldest_sid, 21, 1, INITIAL_SMP_WINDOW)
        .unwrap()
        .encode(&mut data_hdr);
    server.write_all(&data_hdr[..8]).await.unwrap();
    while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
        tokio::task::yield_now().await;
    }

    // Pause right after `finish_cache_push` drops `lifecycle` to prove the
    // evicted `oldest_sid` with same-SID `io.rx` prefix was promoted to
    // `Retire` UNDER `lifecycle` (blocking pre-admitted sibling
    // `build_admitted_client` with zero `SYN` bytes on the wire!).
    let (evict_hit_tx, evict_hit_rx) = std::sync::mpsc::channel();
    let (evict_rel_tx, evict_rel_rx) = std::sync::mpsc::channel();
    *mars.after_cache_push_for_test.lock().unwrap() = Some(Box::new(move || {
        evict_hit_tx.send(()).unwrap();
        evict_rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }));

    let mars_checkin = Arc::clone(&mars);
    let net_grown = NetworkTransport::from_smp_session(grown, &test_template());
    let worker = std::thread::spawn(move || mars_checkin.checkin_session(net_grown));
    // Wait without parking the paused runtime while the OS thread runs.
    loop {
        match evict_hit_rx.try_recv() {
            Ok(()) => break,
            Err(std::sync::mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                panic!("checkin_session exited without reaching after_cache_push_for_test");
            }
        }
    }
    // Drain all prior SYN/ACK frames from `server` before checking out so we can
    // assert ZERO new SYN bytes hit the wire after `build_admitted_client` fails!
    let mut drain_buf = [0u8; 4096];
    while let Ok(Ok(n)) =
        tokio::time::timeout(Duration::from_millis(10), server.read(&mut drain_buf)).await
    {
        if n == 0 {
            break;
        }
    }
    assert!(
        mars.is_dead() && mux.is_dead(),
        "evicting oldest_sid with same-SID io.rx prefix must publish BrokenUnrecoverable + stop gate under lifecycle"
    );
    assert!(
        matches!(
            mars.build_admitted_client(&preadmitted),
            Err(Error::ConnectionClosed(_))
        ),
        "pre-admitted sibling checkout must fail immediately during post-eviction pause (zero SYN)"
    );
    // Verify ZERO new SYN bytes reached the wire after the refused checkout
    // (either stream closed cleanly with `Ok(0)` or timed out with no bytes)!
    match tokio::time::timeout(Duration::from_millis(10), server.read(&mut drain_buf)).await {
        Ok(Ok(0)) | Err(_) => {}
        other => {
            panic!("refused pre-admitted sibling checkout emitted unexpected wire bytes: {other:?}")
        }
    }
    evict_rel_tx.send(()).unwrap();
    worker.join().unwrap();
    drop(preadmitted);
    assert!(
        mars.is_dead(),
        "evicting cached session `oldest_sid` with same-SID io.rx prefix must retire"
    );
}

/// Regression (`5112908261` + Finding #1): unparsed `ATTENTION` drain MUST
/// retire immediately when `inbound_fatal_scanner` latches a class-20+ `ERROR`
/// — both when followed by a normal `DONE_ATTN(0x0020)` and when the remaining
/// packet suffix stalls — while class-16 `ERROR` + `DONE_ATTN` stays live.
#[tokio::test]
async fn attention_drain_retires_on_scanner_class_20_error_before_done_attn_and_on_stalled_suffix()
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for case in [
        "error20_then_done_attn",
        "error20_stalled_packet_suffix",
        "error16_then_done_attn_control",
    ] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let (hdr, _) = read_peer_frame(&mut server).await;
        assert_eq!((hdr.flags, hdr.sid, hdr.seqnum), (SmpFlags::Data, sid, 1));

        // Drive the server reply concurrently so `settle_smp_session` sends
        // ATTENTION and drains the server's packets.
        let server_task = tokio::spawn(async move {
            let (attn_hdr, _) = read_peer_frame(&mut server).await;
            assert_eq!(attn_hdr.flags, SmpFlags::Data);
            match case {
                "error20_then_done_attn" => {
                    let mut p1_body = build_error_token_for_test(20);
                    p1_body.extend_from_slice(&tds_done_token(0x0002, 0));
                    let p1 = tds_tabular_packet(&p1_body);
                    let p2 = tds_tabular_packet(&tds_done_token(0x0020, 0)); // DONE_ATTN
                    for (seq, pkt) in [(1u32, p1), (2u32, p2)] {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                    }
                }
                "error20_stalled_packet_suffix" => {
                    // Declare a TDS packet with 20 trailing bytes that NEVER arrive!
                    let err20 = build_error_token_for_test(20);
                    let declared_len = (crate::io::packet_writer::PacketWriter::PACKET_HEADER_SIZE
                        + err20.len()
                        + 20) as u16;
                    let mut partial_pkt = vec![
                        PacketType::TabularResult as u8,
                        0x01, // EOM
                        (declared_len >> 8) as u8,
                        (declared_len & 0xFF) as u8,
                        0,
                        0,
                        1,
                        0,
                    ];
                    partial_pkt.extend_from_slice(&err20);
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, partial_pkt.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&partial_pkt).await.unwrap();
                    // Hold `server` open without sending the remaining 20 bytes!
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                "error16_then_done_attn_control" => {
                    let mut p1_body = build_error_token_for_test(16);
                    p1_body.extend_from_slice(&tds_done_token(0x0002, 0));
                    let p1 = tds_tabular_packet(&p1_body);
                    let p2 = tds_tabular_packet(&tds_done_token(0x0020, 0));
                    for (seq, pkt) in [(1u32, p1), (2u32, p2)] {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                    }
                }
                _ => unreachable!(),
            }
            server
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        // Must resolve quickly (well below the 10s deadline even on stalled suffix!).
        let res = tokio::time::timeout(Duration::from_secs(2), net.settle_smp_session(deadline))
            .await
            .expect("fatal scanner must retire immediately without waiting for timeout");

        if case == "error16_then_done_attn_control" {
            assert!(res.is_ok(), "{case}: {res:?}");
            assert!(!mux.is_dead(), "{case}: class-16 control must stay live");
            assert!(!mars.is_dead(), "{case}: class-16 control must stay live");
        } else {
            assert!(res.is_err(), "{case}: class-20 error must fail settlement");
            assert!(
                mux.is_dead(),
                "{case}: class-20 error must retire mux immediately"
            );
            assert!(
                net.smp_session_for_test().connection_retired(),
                "{case}: session must flag connection_retired"
            );
            let sib = mars.admit_request(None, true, None, None).await;
            assert!(
                matches!(sib, Err(Error::ConnectionClosed(_))),
                "{case}: sibling admission must fail immediately"
            );
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "{case}: driver must publish BrokenUnrecoverable"
            );
        }
        server_task.abort();
    }
}

/// Regression (Finding #7): when SMP chunk 1 holds a non-EOM TDS packet PLUS
/// the second TDS packet's 8-byte header and its 1st payload byte (`00`),
/// `drain_unparsed_inner` MUST NOT double-count that read-ahead `00` byte via
/// tail reseeding and miss `DONE_SRVERROR` before accepting a later `DONE_ATTN`.
#[tokio::test]
async fn attention_drain_split_inside_second_tds_packet_payload_does_not_double_count_readahead() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for is_fatal in [true, false] {
        let case = if is_fatal {
            "fatal_srverror"
        } else {
            "nonfatal_done_error"
        };
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        // 13-byte DONE token split across packet 1 (!EOM: first 3 bytes `FD, status_lo, status_hi`)
        // and packet 2 (EOM: remaining 10 bytes starting with `00`).
        let status = if is_fatal { 0x0102u16 } else { 0x0002u16 };
        let done = tds_done_token(status, 0);
        let mut pkt1 = tds_tabular_packet(&done[..3]);
        pkt1[1] = 0x00; // !EOM
        let pkt2 = tds_tabular_packet(&done[3..]);
        // Chunk 1 = ALL of pkt1 + pkt2's 8-byte header + pkt2's 1st payload byte (`00`)!
        let hdr_len = crate::io::packet_writer::PacketWriter::PACKET_HEADER_SIZE;
        let mut chunk1 = pkt1;
        chunk1.extend_from_slice(&pkt2[..hdr_len + 1]);
        let chunk2 = pkt2[hdr_len + 1..].to_vec();

        let mut h1 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, chunk1.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h1);
        server.write_all(&h1).await.unwrap();
        server.write_all(&chunk1).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        // Read the 3 payload bytes of pkt1 so pkt2's header+1st byte are dequeued
        // into `inbound_fatal_scanner` AND parked in `tds_read_buffer.pending_bytes`,
        // then start a 4th read that compacts `tds_read_buffer` and returns `Pending`!
        for _ in 0..3 {
            let _ = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net)
                .await
                .unwrap();
        }
        {
            let fut = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net);
            tokio::pin!(fut);
            assert!(futures::poll!(&mut fut).is_pending(), "{case}");
        }

        // Now settle via ATTENTION while server delivers chunk2 + DONE_ATTN!
        let server_task = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await; // ATTENTION
            let attn = tds_tabular_packet(&tds_done_token(0x0020, 0));
            for (seq, bytes) in [(2u32, chunk2), (3u32, attn)] {
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, bytes.len(), seq, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&bytes).await.unwrap();
            }
            server
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let res = net.settle_smp_session(deadline).await;
        if is_fatal {
            assert!(
                res.is_err(),
                "{case}: split DONE_SRVERROR must fail ATTENTION drain"
            );
            assert!(
                mux.is_dead(),
                "{case}: split DONE_SRVERROR must retire mux immediately"
            );
            assert!(net.smp_session_for_test().connection_retired(), "{case}");
            let sib = mars.admit_request(None, true, None, None).await;
            assert!(matches!(sib, Err(Error::ConnectionClosed(_))), "{case}");
            assert!(mars.is_dead() && !mars.awaits_recovery(), "{case}");
        } else {
            assert!(
                res.is_ok(),
                "{case}: nonfatal split DONE_ERROR + DONE_ATTN must succeed"
            );
            assert!(!mux.is_dead(), "{case}: nonfatal control must stay live");
            assert!(!mars.is_dead(), "{case}: nonfatal control must stay live");
        }
        let _ = server_task.await;
    }
}

/// Regression (`5112908163` + Finding #1): `MarsConnection::checkin_session`
/// MUST retire a `NetworkTransport` whose `inbound_fatal_scanner` latched a
/// class-20+ `ERROR` even when the reply was fully consumed (`SmpSettlement::Clean`),
/// instead of caching it and erasing fatal history.
#[tokio::test]
async fn checkin_session_retires_consumed_fatal_error20_transport_instead_of_caching() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for class in [20u8, 16u8] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let mut body = build_error_token_for_test(class);
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();

        for _ in 0..body.len() {
            let _ = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net)
                .await
                .unwrap();
        }
        crate::io::packet_reader::TdsPacketReader::note_response_done(&mut net);
        assert_eq!(net.smp_settlement(), SmpSettlement::Clean, "class={class}");

        mars.checkin_session(net);
        if class >= 20 {
            assert!(
                mars.is_dead(),
                "class={class}: must retire on checkin_session"
            );
            assert_eq!(mars.cached_session_count(), 0, "class={class}");
        } else {
            assert!(
                !mars.is_dead(),
                "class={class}: class-16 control stays live"
            );
            assert_eq!(mars.cached_session_count(), 1, "class={class}");
        }
    }
}

/// Regression (Finding #2): when a same-SID 8-byte `io.rx` prefix arrives
/// *after* the outer lifecycle probe and `session_cache.push*` observes
/// `Some(true)` inside the inner probe, contending `SmpReadCell` immediately
/// after `push*` returns MUST still retire the shared connection (for both
/// `checkin_session` and `checkin_client`) rather than re-probing to `None`.
#[tokio::test]
async fn inner_cache_push_preserves_positive_rx_probe_under_post_push_contention() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (path, same_sid) in [
        ("transport", true),
        ("client", true),
        ("transport", false),
        ("client", false),
    ] {
        let case = format!("path={path} same_sid={same_sid}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let other = mux.open_session().unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let (target_sid, checkin_fn): (u16, Box<dyn FnOnce() + Send>) = if path == "transport" {
            let net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            server.read_exact(&mut syn).await.unwrap();
            let mars = Arc::clone(&mars);
            (sid, Box::new(move || mars.checkin_session(net)))
        } else {
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let client = mars.build_admitted_client(&op).unwrap();
            let sid = client
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            server.read_exact(&mut syn).await.unwrap();
            let mars = Arc::clone(&mars);
            (
                sid,
                Box::new(move || {
                    mars.checkin_client(client);
                    drop(op);
                }),
            )
        };

        // Keep a live non-reset sibling token (`active_requests > 0`) so
        // admission skips the idle probe — verifying Finding #4: `Retire`
        // publishes `BrokenUnrecoverable` under the existing `lifecycle` lock
        // before `after_cache_push_for_test` even runs, blocking sibling admission!
        let _active_hold = mars.admit_request(None, true, None, None).await.unwrap();

        // Hold `session_cache` on a helper thread so the check-in thread passes
        // the outer lifecycle probe (while `io.rx` is still EMPTY!) and blocks
        // waiting on `session_cache` without holding a `MutexGuard` across `.await`.
        let (cache_locked_tx, cache_locked_rx) = std::sync::mpsc::channel();
        let (cache_unlock_tx, cache_unlock_rx) = std::sync::mpsc::channel::<()>();
        let cache_holder = std::thread::spawn({
            let mars = Arc::clone(&mars);
            move || {
                let _cache_guard = mars.session_cache.lock().unwrap();
                cache_locked_tx.send(()).unwrap();
                cache_unlock_rx.recv().unwrap();
            }
        });
        cache_locked_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("cache holder must lock session_cache");

        // Deterministic pre-cache-lock signal (zero sleep, fixes `5113248607`):
        // fires after `worker` passed the outer probe and acquired `lifecycle`,
        // immediately before blocking on `session_cache`.
        let (at_cache_lock_tx, at_cache_lock_rx) = std::sync::mpsc::channel();
        *mars.before_session_cache_lock_for_test.lock().unwrap() = Some(Box::new(move || {
            at_cache_lock_tx
                .send(())
                .expect("signal before session_cache lock");
        }));

        let (after_hit_tx, after_hit_rx) = std::sync::mpsc::channel();
        let (after_rel_tx, after_rel_rx) = std::sync::mpsc::channel();
        if same_sid {
            *mars.after_cache_push_for_test.lock().unwrap() = Some(Box::new(move || {
                after_hit_tx.send(()).expect("post-push signal");
                after_rel_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("post-push release handshake must complete");
            }));
        }

        let worker = std::thread::spawn(checkin_fn);
        at_cache_lock_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker must pass outer probe and reach session_cache lock");

        // Now write the 8-byte `io.rx` prefix AFTER the outer probe passed!
        let prefix_sid = if same_sid { target_sid } else { other.sid() };
        let mut data_hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(prefix_sid, 21, 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut data_hdr);
        server.write_all(&data_hdr[..8]).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
            assert!(std::time::Instant::now() < deadline, "{case}");
            tokio::task::yield_now().await;
        }

        // Release `session_cache`: inner `push*` runs and sees `Some(same_sid)`!
        cache_unlock_tx.send(()).unwrap();
        cache_holder.join().unwrap();

        if same_sid {
            after_hit_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("post-push hook must fire");
            // Finding #4: while `worker` is paused right AFTER `lifecycle`
            // drops (and BEFORE `mux.abort()` runs), `BrokenUnrecoverable` MUST
            // already be published so a concurrent sibling admission (`active > 0`)
            // is refused immediately!
            assert!(
                mars.is_dead(),
                "{case}: inner Retire must publish BrokenUnrecoverable before releasing lifecycle"
            );
            let sib_during_pause = mars.admit_request(None, true, None, None).await;
            assert!(
                matches!(sib_during_pause, Err(Error::ConnectionClosed(_))),
                "{case}: concurrent sibling must be refused during post-push pause"
            );
            // Finding #12: even the ALREADY pre-admitted `_active_hold` sibling
            // MUST fail `build_admitted_client` immediately with zero `SYN` bytes!
            let preadmitted_checkout = mars.build_admitted_client(&_active_hold);
            assert!(
                matches!(preadmitted_checkout, Err(Error::ConnectionClosed(_))),
                "{case}: pre-admitted sibling checkout must fail immediately during post-push pause"
            );
            assert!(
                mux.is_dead(),
                "{case}: lock-free stop gate must mark mux dead under lifecycle before pause"
            );
            // Contend `SmpReadCell` right AFTER `push*` returns so any re-probe
            // would return `None`!
            let cell = mux.read_cell().unwrap();
            let _io_hold = cell.try_lock_io().unwrap();
            after_rel_tx.send(()).unwrap();
            worker.join().unwrap();
            drop(_io_hold);
            assert!(
                mars.is_dead(),
                "{case}: inner positive rx_probe must retire even under post-push I/O contention"
            );
        } else {
            worker.join().unwrap();
            assert!(!mars.is_dead(), "{case}: sibling-SID prefix must stay live");
            assert_eq!(mars.cached_session_count(), 1, "{case}");
        }
    }
}

/// Regression (Finding #3): a truncated partial `DATA` frame buffered in `io.rx`
/// MUST publish `BrokenUnrecoverable` (never `BrokenIdle`) on BOTH driver
/// runtime shutdown (`SmpDriver::drop`) AND direct `mars.abort_transport()`,
/// while clean empty-`io.rx` shutdown and direct abort still publish `BrokenIdle`.
#[test]
fn truncated_rx_prefix_retires_broken_unrecoverable_on_driver_shutdown_and_direct_abort() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (trigger, with_truncated_rx) in [
        ("driver_shutdown", true),
        ("direct_abort", true),
        ("driver_shutdown", false),
        ("direct_abort", false),
    ] {
        let case = format!("trigger={trigger} with_truncated_rx={with_truncated_rx}");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mars, _server_keep) = rt.block_on(async {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            mars.checkin_session(net);
            assert_eq!(mars.cached_session_count(), 1, "{case}");

            if with_truncated_rx {
                let mut data_hdr = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, 21, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut data_hdr);
                server.write_all(&data_hdr[..8]).await.unwrap();
                while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
                    tokio::task::yield_now().await;
                }
            }
            (mars, server)
        });

        match trigger {
            "driver_shutdown" => {
                // Dropping the runtime drops `SmpDriver` without delivering peer EOF.
                drop(rt);
            }
            "direct_abort" => {
                mars.abort_transport();
                drop(rt);
            }
            _ => unreachable!(),
        }

        if with_truncated_rx {
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "{case}: buffered partial io.rx must publish BrokenUnrecoverable, not BrokenIdle"
            );
        } else {
            assert!(
                !mars.is_dead() && mars.awaits_recovery(),
                "{case}: clean empty-io.rx failure must publish BrokenIdle"
            );
        }
    }
}

/// Regression (Finding #4): per MS-TDS 2.2.7.9, `ENVCHANGE` subtype `0x0F`
/// (`PromoteTransaction`) has outer `Length = 1` followed *outside* that length
/// by an `L_VARBYTE` (4-byte length + DTC payload) + `0x00` old value. The
/// scanner MUST NOT interpret DTC payload bytes containing an `ERROR(20)` pattern
/// as TDS tokens, while still catching a genuine trailing `DONE_SRVERROR` at EOM.
#[tokio::test]
async fn envchange_0x0f_promote_transaction_does_not_misframe_scanner_into_false_fatal() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for trailing_srverror in [false, true] {
        let case = if trailing_srverror {
            "promote_txn_plus_real_done_srverror"
        } else {
            "promote_txn_embedded_error20_nonfatal"
        };
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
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

        let fake_err20 = build_error_token_for_test(20);
        // MS-TDS 2.2.7.9 PromoteTransaction (0x0F):
        // 0xE3 + Length=1 (0x01, 0x00) + Type=0x0F + L_VARBYTE(u32 len + payload) + OldValue=0x00.
        // Use a valid 121-byte (0x00000079 LE) DTC payload so a broken walker
        // that skips only Length=1 reads `[0x79, 0x00, 0x00, 0x00, 0x00]` as
        // `RETURNSTATUS` and aligns straight onto the embedded `ERROR(20)` (`0xAA`)!
        let mut dtc_payload = Vec::with_capacity(0x79);
        dtc_payload.push(0x00);
        dtc_payload.extend_from_slice(&fake_err20);
        dtc_payload.resize(0x79, 0x00);
        let mut body = vec![0xE3, 0x01, 0x00, 0x0F];
        body.extend_from_slice(&(dtc_payload.len() as u32).to_le_bytes());
        body.extend_from_slice(&dtc_payload);
        body.push(0x00);
        body.extend_from_slice(&tds_done_token(
            if trailing_srverror { 0x0102 } else { 0x0000 },
            0,
        ));
        let pkt = tds_tabular_packet(&body);
        // Split across chunks right after the subtype byte!
        let (p1, p2) = pkt.split_at(12);
        for (seq, chunk) in [(1u32, p1), (2u32, p2)] {
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, chunk.len(), seq, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(chunk).await.unwrap();
        }
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        mars.checkin_client(client);
        drop(op);
        assert_eq!(mars.is_dead(), trailing_srverror, "{case}");
    }
}

/// Regression (Finding #5 / `5112584221`): multi-RPC prefixes beginning with
/// `RETURNSTATUS` (`0x79`, MS-TDS 2.2.7.18) + `DONEPROC(MORE | RPC_IN_BATCH)`
/// MUST keep the prefix walker active so a following `ERROR(20)` or non-terminal
/// `DONEPROC(MORE | DONE_SRVERROR)` retires the shared connection across chunk
/// splits, while `ERROR(16)` stays live.
#[tokio::test]
async fn returnstatus_and_non_terminal_done_srverror_in_multi_rpc_prefix_retire() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for case in [
        "returnstatus_doneproc_error20",
        "returnstatus_doneproc_error16_control",
        "returnstatus_non_terminal_done_srverror_then_ok_done",
    ] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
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

        // RETURNSTATUS(0): 0x79 + 4-byte i32(0).
        let mut body = vec![0x79, 0x00, 0x00, 0x00, 0x00];
        let doneproc = |status: u16| {
            let mut d = tds_done_token(status, 0);
            d[0] = 0xFE; // DONEPROC
            d
        };
        match case {
            "returnstatus_doneproc_error20" => {
                body.extend_from_slice(&doneproc(0x0081)); // MORE | RPC_IN_BATCH
                body.extend_from_slice(&build_error_token_for_test(20));
                body.extend_from_slice(&doneproc(0x0002)); // DONE_ERROR only (no SRVERROR)
            }
            "returnstatus_doneproc_error16_control" => {
                body.extend_from_slice(&doneproc(0x0081));
                body.extend_from_slice(&build_error_token_for_test(16));
                body.extend_from_slice(&doneproc(0x0002));
            }
            "returnstatus_non_terminal_done_srverror_then_ok_done" => {
                body.extend_from_slice(&doneproc(0x0181)); // MORE | RPC_IN_BATCH | DONE_SRVERROR
                body.extend_from_slice(&tds_done_token(0x0000, 0)); // final DONE has NO SRVERROR!
            }
            _ => unreachable!(),
        }
        let pkt = tds_tabular_packet(&body);
        // Split across chunks right inside RETURNSTATUS's 4-byte payload!
        let (p1, p2) = pkt.split_at(11);
        for (seq, chunk) in [(1u32, p1), (2u32, p2)] {
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, chunk.len(), seq, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(chunk).await.unwrap();
        }
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        mars.checkin_client(client);
        drop(op);
        let expect_fatal = case != "returnstatus_doneproc_error16_control";
        assert_eq!(mars.is_dead(), expect_fatal, "{case}");
    }
}

/// Regression (Finding #6): `settle_carrier_guard` MUST retire the shared
/// connection BEFORE publishing `ResetPhase::Idle` / waking waiting siblings
/// whenever fatal evidence (`DONE_SRVERROR` or post-`COLMETADATA` `ERROR(20)`)
/// is already buffered/queued after `ENVCHANGE 18` ACK — checked BEFORE
/// `checkin_client` runs — while a nonfatal ACK control admits the sibling.
#[tokio::test]
async fn acked_reset_retires_before_waking_sibling_when_fatal_reply_already_buffered() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for case in [
        "envchange18_plus_split_done_srverror",
        "envchange18_plus_colmetadata_error20",
        "envchange18_plus_exact_boundary_colmetadata_packet2_error20",
        "envchange18_nonfatal_control",
    ] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let sibling_admit = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move { mars.admit_request(None, true, None, None).await }
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!sibling_admit.is_finished(), "{case}");

        // Send SQLBatch via real `TdsClient::execute` so `ENVCHANGE 18` is parsed
        // and `mars_reset_was_acknowledged()` becomes true!
        let server_task = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await; // SqlBatch carrying RESETCONNECTION
            let envchange_18 = [0xE3, 0x03, 0x00, 0x12, 0x00, 0x00];
            match case {
                "envchange18_plus_split_done_srverror" => {
                    // Packet 1: ENVCHANGE 18 + COLMETADATA (so `execute` returns Rows while
                    // `DONE_SRVERROR` is already queued in packet 2!).
                    let mut p1_body = envchange_18.to_vec();
                    p1_body.extend_from_slice(&build_colmetadata_int4_for_test());
                    let mut p1 = tds_tabular_packet(&p1_body);
                    p1[1] = 0x00; // !EOM
                    let p2 = tds_tabular_packet(&tds_done_token(0x0102, 0));
                    for (seq, pkt) in [(1u32, p1), (2u32, p2)] {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                    }
                }
                "envchange18_plus_colmetadata_error20" => {
                    let mut body = envchange_18.to_vec();
                    body.extend_from_slice(&build_colmetadata_int4_for_test());
                    body.extend_from_slice(&build_error_token_for_test(20));
                    body.extend_from_slice(&tds_done_token(0x0002, 0));
                    let pkt = tds_tabular_packet(&body);
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&pkt).await.unwrap();
                }
                "envchange18_plus_exact_boundary_colmetadata_packet2_error20" => {
                    // Exact non-EOM packet boundary after COLMETADATA (`consume_bytes`
                    // resets `buffer_length = 0` with `!end_of_message`), with ERROR(20)
                    // + DONE_ERROR queued in packet 2 and NO peer FIN!
                    let mut p1_body = envchange_18.to_vec();
                    p1_body.extend_from_slice(&build_colmetadata_int4_for_test());
                    let mut p1 = tds_tabular_packet(&p1_body);
                    p1[1] = 0x00; // !EOM
                    let mut p2_body = build_error_token_for_test(20);
                    p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
                    let p2 = tds_tabular_packet(&p2_body);
                    for (seq, pkt) in [(1u32, p1), (2u32, p2)] {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                    }
                }
                "envchange18_nonfatal_control" => {
                    let mut body = envchange_18.to_vec();
                    body.extend_from_slice(&build_colmetadata_int4_for_test());
                    body.extend_from_slice(&tds_done_token(0x0000, 0));
                    let pkt = tds_tabular_packet(&body);
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&pkt).await.unwrap();
                }
                _ => unreachable!(),
            }
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let _server = server_task.await.unwrap();
        if case == "envchange18_plus_colmetadata_error20" {
            // `5114461635`: re-arm after `COLMETADATA` already retired `mux`!
            assert!(mux.is_dead(), "{case}");
        } else {
            assert!(mux.see_arrived().await, "{case}");
        }
        assert!(client.mars_reset_was_acknowledged(), "{case}");

        // Settle the carrier guard WITHOUT calling `checkin_client` yet!
        settle_carrier_guard(&mut client, &mut op.reset_guard);

        let sib_res = tokio::time::timeout(Duration::from_secs(5), sibling_admit)
            .await
            .expect("sibling must resolve immediately after settle_carrier_guard")
            .unwrap();
        if case == "envchange18_nonfatal_control" {
            assert!(
                sib_res.is_ok(),
                "{case}: nonfatal ACK must admit waiting sibling"
            );
            assert!(!mars.is_dead(), "{case}");
        } else {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{case}: fatal buffered reply must reject sibling BEFORE checkin_client"
            );
            assert!(mars.is_dead(), "{case}");
        }
        mars.checkin_client(client);
        drop(op);
    }
}

/// Regression (Finding #8): after real `TdsClient::execute()` parses valid
/// `COLMETADATA` and returns `Rows`, dropping/checking in the client with an
/// unread `ERROR(class=20)` + `DONE_ERROR` (same EOM packet or split across
/// packets) MUST retire the shared connection even with no active transaction,
/// while `ERROR(class=16)` and a real binary `ROW (0xD1)` carrying an embedded
/// `ERROR(20)` byte pattern stay live.
#[tokio::test]
async fn unread_error20_after_parsed_colmetadata_retires_while_real_row_payload_stays_live() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for case in [
        "same_eom_error20_fin",
        "two_packet_exact_boundary_error20_fin",
        "same_eom_error16_fin_control",
        "two_packet_exact_boundary_error16_fin_control",
        "real_binary_row_embedded_error20_fin_control",
    ] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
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

        let server_task = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await;
            let last_seq = match case {
                "same_eom_error20_fin" | "same_eom_error16_fin_control" => {
                    let class = if case == "same_eom_error20_fin" {
                        20
                    } else {
                        16
                    };
                    let mut body = build_colmetadata_int4_for_test();
                    body.extend_from_slice(&build_error_token_for_test(class));
                    body.extend_from_slice(&tds_done_token(0x0002, 0));
                    let pkt = tds_tabular_packet(&body);
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&pkt).await.unwrap();
                    1u32
                }
                "two_packet_exact_boundary_error20_fin"
                | "two_packet_exact_boundary_error16_fin_control" => {
                    let class = if case == "two_packet_exact_boundary_error20_fin" {
                        20
                    } else {
                        16
                    };
                    let mut p1 = tds_tabular_packet(&build_colmetadata_int4_for_test());
                    p1[1] = 0x00; // !EOM — COLMETADATA ends at exact packet boundary!
                    let mut p2_body = build_error_token_for_test(class);
                    p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
                    let p2 = tds_tabular_packet(&p2_body);
                    for (seq, pkt) in [(1u32, p1), (2u32, p2)] {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                    }
                    2u32
                }
                "real_binary_row_embedded_error20_fin_control" => {
                    let mut body = build_colmetadata_bigvarbinary_for_test(100);
                    body.extend_from_slice(&build_row_bigvarbinary_for_test(
                        &build_error_token_for_test(20),
                    ));
                    body.extend_from_slice(&tds_done_token(0x0000, 0));
                    let pkt = tds_tabular_packet(&body);
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&pkt).await.unwrap();
                    1u32
                }
                _ => unreachable!(),
            };
            // Always send peer FIN so `smp_settlement()` is `Close` (not
            // `Attention`), ensuring only the fatal scanner retires class 20
            // while class 16 controls strictly stay live!
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, last_seq, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&fin).await.unwrap();
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let _server = server_task.await.unwrap();
        if case == "same_eom_error20_fin" {
            // `5114461635`: `COLMETADATA` re-arm immediately sees buffered ERROR(20)
            // and retires `mux` before any second read or check-in!
            assert!(mux.is_dead(), "{case}");
        } else {
            assert!(mux.see_arrived().await, "{case}");
        }
        assert_eq!(
            client.transport.as_network().unwrap().smp_settlement(),
            SmpSettlement::Close,
            "{case}: peer FIN must produce Close so Attention does not mask class-20 vs class-16"
        );

        // Abandon the open result set without reading rows!
        mars.checkin_client(client);
        drop(op);
        let expect_fatal = matches!(
            case,
            "same_eom_error20_fin" | "two_packet_exact_boundary_error20_fin"
        );
        assert_eq!(mars.is_dead(), expect_fatal, "{case}");
    }
}

/// Regression (`5112908213`): after a validated MARS withdrawal (both parsed
/// `withdraw_mars_sent_message` and unparsed `settle_smp_session` withdrawal),
/// `carrier_disposition` MUST be detached (matching `ENVCHANGE 18` ACK) so a
/// subsequent successful request followed by a clean zero-`DATA` peer `FIN`
/// refusal on the same checkout does NOT poison shared state or retire an
/// active sibling transaction.
#[tokio::test]
async fn withdrawal_detaches_carrier_disposition_so_later_clean_request_and_fin_preserve_active_txn()
 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for path in ["parsed_withdrawal", "unparsed_withdrawal"] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.try_prepare_reset(false).unwrap();
        let mut op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut client = mars.build_admitted_client(&op).unwrap();
        let sid = client
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        // 1. Send a partial (non-EOM) packet on the armed reset carrier and
        //    complete a validated withdrawal via either parsed or unparsed path.
        let mut pw = crate::io::packet_writer::PacketWriter::new(
            PacketType::SqlBatch,
            client.transport.as_writer(),
            None,
            None,
        );
        let (write_res, ()) = tokio::join!(pw.write_async(&[0x51u8; 4096]), async {
            let _ = read_peer_frame(&mut server).await;
        });
        write_res.unwrap();
        let suspended = pw.suspend();

        let server_withdraw = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await; // EOM | IGNORE
            let reply = tds_tabular_packet(&tds_done_token(0x0002, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, reply.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&reply).await.unwrap();
            server
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        if path == "parsed_withdrawal" {
            assert!(
                client
                    .test_withdraw_suspended_with_deadline(suspended, Some(deadline))
                    .await,
                "{path}: validated parsed withdrawal must succeed"
            );
            settle_carrier_guard(&mut client, &mut op.reset_guard);
        } else {
            drop(suspended);
            client
                .transport
                .as_network_mut()
                .unwrap()
                .settle_smp_session(deadline)
                .await
                .unwrap();
            op.reset_guard.take().unwrap().release_withdrawn();
        }
        let mut server = server_withdraw.await.unwrap();
        assert!(
            !client
                .transport
                .as_network()
                .unwrap()
                .has_carrier_disposition(),
            "{path}: validated withdrawal must detach carrier_disposition"
        );
        // Clear the re-armed reset on a sibling so we can seed an active sibling txn.
        let mut reset_op = mars.admit_request(None, true, None, None).await.unwrap();
        reset_op.reset_guard.as_mut().unwrap().mark_acknowledged();
        drop(reset_op);
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();

        // 2. Run a subsequent clean request/reply on the SAME checkout.
        let server_clean = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await; // SELECT 1
            let reply = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, reply.len(), 2, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&reply).await.unwrap();
            server
        });
        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let mut server = server_clean.await.unwrap();

        // 3. Peer sends a clean FIN-only close before the next request starts.
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{path}");

        let err = client
            .execute("SELECT 2".to_string(), ())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ConnectionClosed(_)), "{path}");

        mars.checkin_client(client);
        drop(op);
        assert!(
            !mars.is_dead(),
            "{path}: clean FIN after post-withdrawal request must preserve active sibling txn"
        );
        assert_eq!(
            mars.txn_state.lock().unwrap().descriptor(),
            0x55AA,
            "{path}"
        );
    }
}

/// Regression (Finding #1): when a driver read or inline read is paused inside
/// `poll_read` while writing a partial SMP frame into `io.rx` and a concurrent
/// `mux.abort()` or `SmpDriver::drop` runs, terminal failure-hook publication
/// MUST synchronize with the `SmpReadCell` holder so `!io.rx.is_empty()` is
/// observed before the one-shot hook runs (`BrokenUnrecoverable`), while true
/// empty-cell contention still publishes `BrokenIdle`.
#[test]
fn in_flight_partial_read_in_driver_and_inline_synchronizes_terminal_hook_against_abort_and_drop() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    enum ReadAction {
        FillAndPause {
            bytes: Vec<u8>,
            hit_tx: std::sync::mpsc::Sender<()>,
            rel_rx: std::sync::mpsc::Receiver<()>,
        },
        PendingAndPause {
            hit_tx: std::sync::mpsc::Sender<()>,
            rel_rx: std::sync::mpsc::Receiver<()>,
        },
    }

    struct HookedPartialStream {
        action: Arc<std::sync::Mutex<Option<ReadAction>>>,
    }
    impl AsyncRead for HookedPartialStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let next = self.action.lock().unwrap().take();
            match next {
                Some(ReadAction::FillAndPause {
                    bytes,
                    hit_tx,
                    rel_rx,
                }) => {
                    buf.put_slice(&bytes);
                    hit_tx.send(()).expect("signal in-flight partial read");
                    rel_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release in-flight partial read");
                    Poll::Ready(Ok(()))
                }
                Some(ReadAction::PendingAndPause { hit_tx, rel_rx }) => {
                    hit_tx.send(()).expect("signal empty-cell read");
                    rel_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("release empty-cell read");
                    Poll::Pending
                }
                None => Poll::Pending,
            }
        }
    }
    impl AsyncWrite for HookedPartialStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for HookedPartialStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    let make_recoverable = |mux: Arc<SmpMultiplexer>| {
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        )
    };

    let mut partial_hdr = [0u8; SMP_HEADER_SIZE];
    SmpHeader::data(0, 21, 1, INITIAL_SMP_WINDOW)
        .unwrap()
        .encode(&mut partial_hdr);

    // 1. Driver read paused mid-partial-read + concurrent `mux.abort()` -> BrokenUnrecoverable.
    // 3. Driver read paused with empty `io.rx` (`Pending`) + `mux.abort()` -> BrokenIdle control.
    for (case, fill_partial) in [
        ("driver_read_plus_abort", true),
        ("empty_cell_contention_control", false),
    ] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let action: Arc<std::sync::Mutex<Option<ReadAction>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *action.lock().unwrap() = Some(if fill_partial {
            ReadAction::FillAndPause {
                bytes: partial_hdr[..8].to_vec(),
                hit_tx,
                rel_rx,
            }
        } else {
            ReadAction::PendingAndPause { hit_tx, rel_rx }
        });

        let (mux, mars) = rt.block_on(async {
            let stream = HookedPartialStream {
                action: Arc::clone(&action),
            };
            let mux = SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW);
            let mars = make_recoverable(Arc::clone(&mux));
            (mux, mars)
        });

        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("driver must enter poll_read");
        // Abort while `SmpDriver` holds `SmpIoGuard` inside `poll_read`!
        mux.abort();
        // Release `poll_read`: `SmpIoGuard::drop` runs and fires the deferred hook!
        rel_tx.send(()).unwrap();
        drop(rt);
        drop(mux);

        if fill_partial {
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "{case}: in-flight partial read during abort must publish BrokenUnrecoverable"
            );
        } else {
            assert!(
                !mars.is_dead() && mars.awaits_recovery(),
                "{case}: true empty-cell contention during abort must preserve BrokenIdle"
            );
        }
    }

    // 2. Inline read paused mid-partial-read + concurrent `SmpDriver::drop` -> BrokenUnrecoverable.
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let action: Arc<std::sync::Mutex<Option<ReadAction>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (mux, mars) = rt.block_on(async {
            let stream = HookedPartialStream {
                action: Arc::clone(&action),
            };
            let mux = SmpMultiplexer::start(Box::new(stream), INITIAL_SMP_WINDOW);
            let mars = make_recoverable(Arc::clone(&mux));
            // Let `SmpDriver` run one initial poll (`Poll::Pending`, empty `io.rx`).
            tokio::task::yield_now().await;
            (mux, mars)
        });

        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *action.lock().unwrap() = Some(ReadAction::FillAndPause {
            bytes: partial_hdr[..8].to_vec(),
            hit_tx,
            rel_rx,
        });

        let mux_inline = Arc::clone(&mux);
        let inline_worker = std::thread::spawn(move || {
            let _ = mux_inline.probe_arrived();
        });
        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("inline reader must enter poll_read");

        // Drop the driver runtime while `inline_worker` holds `InlineIo`!
        drop(rt);
        rel_tx.send(()).unwrap();
        inline_worker.join().unwrap();
        drop(mux);

        assert!(
            mars.is_dead() && !mars.awaits_recovery(),
            "in-flight inline partial read during SmpDriver::drop must publish BrokenUnrecoverable"
        );
    }
}

/// Regression (Finding #2): after graceful shutdown discards initial buffered
/// `io.rx` bytes and the next read returns `Pending`, direct `abort` and
/// `SmpDriver::drop` MUST observe the actually empty `io.rx` (`!truncated`),
/// while a live non-shutdown partial frame in `io.rx` still publishes
/// `BrokenUnrecoverable`.
#[test]
fn graceful_shutdown_initial_rx_discard_then_pending_matches_clean_empty_abort_and_drop() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

    // Keeps `poll_shutdown` pending so `SmpDriver` stays parked right after
    // `drain_rx_on_shutdown` discards initial `io.rx` bytes and hits `Pending`.
    struct PendingShutdownStream {
        inner: tokio::io::DuplexStream,
        bytes_read: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl AsyncRead for PendingShutdownStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let before = buf.filled().len();
            let res = Pin::new(&mut self.inner).poll_read(cx, buf);
            if matches!(res, Poll::Ready(Ok(()))) {
                let n = buf.filled().len() - before;
                self.bytes_read
                    .fetch_add(n, std::sync::atomic::Ordering::AcqRel);
            }
            res
        }
    }
    impl AsyncWrite for PendingShutdownStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }
    impl Stream for PendingShutdownStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for (trigger, frame_kind) in [
        ("abort_after_shutdown_discard", "complete_fin"),
        ("drop_after_shutdown_discard", "complete_fin"),
        ("abort_after_shutdown_discard", "partial_data"),
        ("drop_after_shutdown_discard", "partial_data"),
    ] {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let bytes_read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (mars, mux, _server_keep) = rt.block_on(async {
            let (client_stream, mut server) = duplex(64 * 1024);
            let mux = SmpMultiplexer::start(
                Box::new(PendingShutdownStream {
                    inner: client_stream,
                    bytes_read: Arc::clone(&bytes_read),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            let net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            mars.checkin_session(net);

            // Buffer either a complete peer `FIN` control frame (sent AFTER
            // shutdown enters drain via `PendingShutdownStream`, or initial
            // partial 8-byte `DATA` header in `io.rx` before shutdown!).
            if frame_kind == "complete_fin" {
                // Split peer FIN (4 B initial + 12 B during drain -> complete control frame!).
                let mut fin_hdr = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin_hdr);
                server.write_all(&fin_hdr[..4]).await.unwrap();
                while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
                    tokio::task::yield_now().await;
                }
                let mux_shut = Arc::clone(&mux);
                let _shut = tokio::spawn(async move { mux_shut.shutdown(true).await });
                let mut fin = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut fin).await.unwrap();
                server.write_all(&fin_hdr[4..]).await.unwrap();
            } else {
                let mut data_hdr = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, 21, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut data_hdr);
                server.write_all(&data_hdr[..8]).await.unwrap();
                while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
                    tokio::task::yield_now().await;
                }
                assert!(
                    !mux.read_cell()
                        .unwrap()
                        .try_lock_io()
                        .unwrap()
                        .rx()
                        .is_empty()
                );
                let mux_shut = Arc::clone(&mux);
                let _shut = tokio::spawn(async move { mux_shut.shutdown(true).await });
                let mut fin = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut fin).await.unwrap();
            }
            let expected_bytes = if frame_kind == "complete_fin" {
                SMP_HEADER_SIZE
            } else {
                8
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while bytes_read.load(std::sync::atomic::Ordering::Acquire) < expected_bytes
                || !mux
                    .read_cell()
                    .expect("driver stays alive while poll_shutdown is Pending")
                    .try_lock_io()
                    .is_some_and(|io| io.rx().is_empty())
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{trigger}/{frame_kind}"
                );
                tokio::task::yield_now().await;
            }
            (mars, mux, server)
        });

        match trigger {
            "abort_after_shutdown_discard" => {
                mux.abort();
                drop(rt);
            }
            "drop_after_shutdown_discard" => {
                drop(rt);
            }
            _ => unreachable!(),
        }
        if frame_kind == "complete_fin" {
            assert!(
                !mux.had_truncated_rx_on_failure(),
                "{trigger}/{frame_kind}: complete control FIN discarded during shutdown must not report truncated"
            );
            assert!(
                !mars.is_dead() && mars.awaits_recovery(),
                "{trigger}/{frame_kind}: complete control FIN discarded during shutdown must preserve BrokenIdle"
            );
        } else {
            assert!(
                mux.had_truncated_rx_on_failure(),
                "{trigger}/{frame_kind}: partial non-empty DATA discarded during shutdown must stay sticky truncated (#4/#5115587176)"
            );
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "{trigger}/{frame_kind}: partial non-empty DATA discarded during shutdown must publish BrokenUnrecoverable"
            );
        }
    }
}

/// Regression (Finding #5): an externally dropped `read_row_column(0)` future
/// replaces `active_row_read_state` with `Idle` while binary column bytes
/// shaped like `ERROR(class=20)` sit at `tds_read_buffer` offset 0. Explicit
/// `NetworkTransport` token-boundary provenance MUST be cleared before `.await`
/// so checking in the client only invalidates this session (siblings survive!),
/// whereas a real post-`COLMETADATA` `ERROR(20)` still retires.
#[tokio::test]
async fn externally_dropped_read_row_column_with_binary_error20_bytes_does_not_false_retire() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (client_stream, mut server) = duplex(1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &create_test_negotiated_settings_internal(),
        RecoveryContext::new(),
    );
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

    let err20 = build_error_token_for_test(20);
    assert_eq!(err20.len(), 21);

    // Packet 1 (!EOM): BIGVARBINARY(100) COLMETADATA + ROW(0xD1) declaring 22
    // bytes + ONLY the first 21 bytes (which equal `ERROR(class=20)`!).
    let mut p1_body = build_colmetadata_bigvarbinary_for_test(100);
    p1_body.push(0xD1); // ROW
    p1_body.extend_from_slice(&22u16.to_le_bytes());
    p1_body.extend_from_slice(&err20);
    let mut p1 = tds_tabular_packet(&p1_body);
    p1[1] = 0x00; // !EOM

    let server_p1 = tokio::spawn(async move {
        let _ = read_peer_frame(&mut server).await;
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&p1).await.unwrap();
        server
    });

    client.execute("SELECT b".to_string(), ()).await.unwrap();
    let mut server = server_p1.await.unwrap();

    // Position on the row, poll `read_row_column(0)` once to `Pending`, then
    // externally DROP the future! `active_row_read_state` is now `Idle` while
    // the 21 `ERROR(20)`-shaped binary column bytes sit at `tds_read_buffer` offset 0!
    assert!(client.next_row_cursor().await.unwrap());
    {
        let col_fut = client.read_row_column(0);
        tokio::pin!(col_fut);
        assert!(futures::poll!(&mut col_fut).is_pending());
    }

    // Queue the 22nd value byte + ordinary DONE(0x0000) + FIN!
    let mut p2_body = vec![0x42u8];
    p2_body.extend_from_slice(&tds_done_token(0x0000, 0));
    let p2 = tds_tabular_packet(&p2_body);
    let mut h2 = [0u8; SMP_HEADER_SIZE];
    SmpHeader::data(sid, p2.len(), 2, INITIAL_SMP_WINDOW)
        .unwrap()
        .encode(&mut h2);
    let mut fin = [0u8; SMP_HEADER_SIZE];
    SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
    server.write_all(&h2).await.unwrap();
    server.write_all(&p2).await.unwrap();
    server.write_all(&fin).await.unwrap();
    assert!(mux.see_arrived().await);

    mars.checkin_client(client);
    drop(op);
    assert!(
        !mars.is_dead(),
        "externally dropped read_row_column with ERROR(20)-shaped binary value must NOT retire siblings"
    );
}

/// Regression (Finding #7): after `next_row_cursor()` consumes `DONE(MORE)`
/// between result sets (`current_result_set_has_been_read_till_end == true`
/// while the batch stays open), an unread `ERROR(class=20)` + `DONE_ERROR` +
/// `FIN` MUST retire the shared connection with no active transaction, while
/// `ERROR(class=16)` stays live.
#[tokio::test]
async fn post_done_more_between_results_unread_error20_retires_while_class_16_stays_live() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for path in ["async_next_row_cursor", "sync_try_next_row_cursor"] {
        for class in [20u8, 16u8] {
            let case = format!("path={path} class={class}");
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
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

            let server_task = tokio::spawn(async move {
                let _ = read_peer_frame(&mut server).await;
                let mut body = build_colmetadata_int4_for_test();
                body.extend_from_slice(&tds_done_token(0x0001, 0)); // DONE(MORE)
                body.extend_from_slice(&build_error_token_for_test(class));
                body.extend_from_slice(&tds_done_token(0x0002, 0)); // DONE_ERROR (no SRVERROR)
                let pkt = tds_tabular_packet(&body);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                server.write_all(&fin).await.unwrap();
                server
            });

            client
                .execute("SELECT 1; EXEC fail".to_string(), ())
                .await
                .unwrap();
            let _server = server_task.await.unwrap();
            if class >= 20 {
                // `5114461635`: `COLMETADATA` re-arm walks `DONE(MORE)` and
                // retires `mux` immediately on buffered `ERROR(20)`, while
                // `next_row_cursor` / `try_next_row_cursor` still read buffered
                // `DONE(MORE)` cleanly!
                assert!(mux.is_dead(), "{case}");
            } else {
                assert!(mux.see_arrived().await, "{case}");
            }

            if path == "async_next_row_cursor" {
                assert!(
                    !client.next_row_cursor().await.unwrap(),
                    "{case}: first result set has 0 rows and ends with DONE(MORE)"
                );
            } else {
                assert_eq!(
                    client.try_next_row_cursor().unwrap(),
                    crate::connection::tds_client::CursorPoll::Ready(false),
                    "{case}: buffered fast path consumes DONE(MORE) via consume_buffered_token"
                );
            }
            assert_eq!(
                client.transport.as_network().unwrap().smp_settlement(),
                SmpSettlement::Close,
                "{case}"
            );

            mars.checkin_client(client);
            drop(op);
            assert_eq!(
                mars.is_dead(),
                class >= 20,
                "{case}: post-DONE(MORE) unread ERROR(class) must retire iff class >= 20"
            );
        }
    }
}

/// Regression (Finding #1 / `5113443168`): when a concurrent `mux.abort()` runs
/// while `admit_request_until` (holding `lifecycle`) or inner `checkin_session`
/// / `checkin_client` cache push (holding `lifecycle` + `session_cache`) owns
/// `SmpIoGuard`, the deferred physical-failure hook MUST run ONLY after all
/// outer `MarsConnection` locks drop — never self-deadlocking — while still
/// publishing exact `BrokenIdle` vs `BrokenUnrecoverable`.
#[test]
fn deferred_hook_does_not_self_deadlock_under_admit_or_cache_push_lifecycle_lock() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

    enum ProbeAction {
        Pending {
            hit_tx: std::sync::mpsc::Sender<()>,
            rel_rx: std::sync::mpsc::Receiver<()>,
        },
        Partial {
            bytes: Vec<u8>,
            hit_tx: std::sync::mpsc::Sender<()>,
            rel_rx: std::sync::mpsc::Receiver<()>,
        },
    }
    struct ProbePauseStream(Arc<std::sync::Mutex<Option<ProbeAction>>>);
    impl AsyncRead for ProbePauseStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            match self.0.lock().unwrap().take() {
                Some(ProbeAction::Pending { hit_tx, rel_rx }) => {
                    hit_tx.send(()).unwrap();
                    rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    Poll::Pending
                }
                Some(ProbeAction::Partial {
                    bytes,
                    hit_tx,
                    rel_rx,
                }) => {
                    buf.put_slice(&bytes);
                    hit_tx.send(()).unwrap();
                    rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    Poll::Ready(Ok(()))
                }
                None => Poll::Pending,
            }
        }
    }
    impl AsyncWrite for ProbePauseStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for ProbePauseStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    let make_rec = |mux: Arc<SmpMultiplexer>| {
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        MarsConnection::new(
            mux,
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        )
    };

    let mut partial_hdr = [0u8; SMP_HEADER_SIZE];
    SmpHeader::data(0, 21, 1, INITIAL_SMP_WINDOW)
        .unwrap()
        .encode(&mut partial_hdr);

    // Leg A: actual idle `admit_request_until` holding `lifecycle` across `probe_arrived`.
    for fill_partial in [false, true] {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let action: Arc<std::sync::Mutex<Option<ProbeAction>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (mux, mars) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(ProbePauseStream(Arc::clone(&action))),
                INITIAL_SMP_WINDOW,
            );
            let mars = make_rec(Arc::clone(&mux));
            tokio::task::yield_now().await;
            (mux, mars)
        });
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *action.lock().unwrap() = Some(if fill_partial {
            ProbeAction::Partial {
                bytes: partial_hdr[..8].to_vec(),
                hit_tx,
                rel_rx,
            }
        } else {
            ProbeAction::Pending { hit_tx, rel_rx }
        });

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mars_admit = Arc::clone(&mars);
        let worker = std::thread::spawn(move || {
            let res = rt.block_on(mars_admit.admit_request_until(None, true, None, None));
            let _ = done_tx.send(res.map(|_| ()));
            drop(rt);
        });

        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("admit_request_until must enter probe_arrived under lifecycle");
        // Complete `mux.abort()` BEFORE releasing `poll_read` so `terminal_hook_deferred` is set!
        mux.abort();
        rel_tx.send(()).unwrap();

        let res = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("admit_request_until must not self-deadlock on deferred hook");
        worker.join().unwrap();
        drop(mux);

        if fill_partial {
            assert!(matches!(res, Err(Error::ConnectionClosed(_))));
            assert!(mars.is_dead() && !mars.awaits_recovery());
        } else {
            assert!(matches!(res, Err(Error::SessionNotRecoverable(_))));
            assert!(!mars.is_dead() && mars.awaits_recovery());
        }
    }

    // Leg B: inner `checkin_session` & `checkin_client` holding `lifecycle` + `session_cache`.
    for (kind, with_partial_rx) in [
        ("transport", false),
        ("transport", true),
        ("client", false),
        ("client", true),
    ] {
        let case = format!("kind={kind} with_partial_rx={with_partial_rx}");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, item_sid, checkin_fn) = rt.block_on(async {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let mut syn = [0u8; SMP_HEADER_SIZE];
            if kind == "transport" {
                let net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                server.read_exact(&mut syn).await.unwrap();
                let mars_c = Arc::clone(&mars);
                let cb: Box<dyn FnOnce() + Send> = Box::new(move || mars_c.checkin_session(net));
                (mars, mux, server, sid, cb)
            } else {
                let op = mars.admit_request(None, true, None, None).await.unwrap();
                let client = mars.build_admitted_client(&op).unwrap();
                let sid = client
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                server.read_exact(&mut syn).await.unwrap();
                let mars_c = Arc::clone(&mars);
                let cb: Box<dyn FnOnce() + Send> = Box::new(move || {
                    drop(op);
                    mars_c.checkin_client(client);
                });
                (mars, mux, server, sid, cb)
            }
        });

        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        if with_partial_rx {
            // Buffer a partial frame for a DIFFERENT SID (99) so the outer probe
            // sees `Some(false)` and enters the inner `lifecycle` + `session_cache`
            // probe with non-empty `io.rx`!
            rt.block_on(async {
                let mut hdr = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(item_sid.wrapping_add(50), 21, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut hdr);
                server.write_all(&hdr[..8]).await.unwrap();
                while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
                    tokio::task::yield_now().await;
                }
            });
        }

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mars_hook = Arc::clone(&mars);
        let worker = std::thread::spawn(move || {
            // Arm `before_probe_rx_unlock` strictly when entering inner `session_cache` lock!
            *mars_hook.before_session_cache_lock_for_test.lock().unwrap() =
                Some(Box::new(move || {
                    crate::connection::transport::smp::set_before_probe_rx_unlock_for_test(
                        move || {
                            hit_tx.send(()).unwrap();
                            rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        },
                    );
                }));
            checkin_fn();
            let _ = done_tx.send(());
        });

        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("inner cache probe must hold lifecycle + session_cache + SmpIoGuard");
        // Complete `mux.abort()` while inner probe holds all three locks!
        mux.abort();
        rel_tx.send(()).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("inner cache push must not self-deadlock on deferred hook");
        worker.join().unwrap();
        drop(rt);
        drop(mux);

        if with_partial_rx {
            assert!(mars.is_dead() && !mars.awaits_recovery(), "{case}");
        } else {
            assert!(
                !mars.is_dead() && mars.awaits_recovery() && !mars.session_recovery_disabled(),
                "{case}: clean physically-dead transport must preserve BrokenIdle AND session recovery"
            );
        }
    }

    // Leg B2 (Finding #8): incoming transport carrying queued non-empty payload
    // when `mux.abort()` runs during inner cache probe MUST disable recovery
    // BEFORE firing `deferred_hook` -> `BrokenUnrecoverable` (never `BrokenIdle`
    // alongside `session_recovery_disabled() == true`!).
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, net, sid) = rt.block_on(async {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            (mars, mux, server, net, sid)
        });
        // Pause right BEFORE `session_cache` lock so `net` passed the outer
        // `SmpSettlement::Clean` check, inject an unread DATA reply into `sid`'s
        // session queue, then pause inside `before_probe_rx_unlock` and abort!
        let (pre_hit_tx, pre_hit_rx) = std::sync::mpsc::channel();
        let (pre_rel_tx, pre_rel_rx) = std::sync::mpsc::channel();
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mars_hook = Arc::clone(&mars);
        let worker = std::thread::spawn(move || {
            *mars_hook.before_session_cache_lock_for_test.lock().unwrap() =
                Some(Box::new(move || {
                    pre_hit_tx.send(()).unwrap();
                    pre_rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    crate::connection::transport::smp::set_before_probe_rx_unlock_for_test(
                        move || {
                            hit_tx.send(()).unwrap();
                            rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        },
                    );
                }));
            mars_hook.checkin_session(net);
            let _ = done_tx.send(());
        });
        pre_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        rt.block_on(async {
            let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            assert!(mux.see_arrived().await);
        });
        pre_rel_tx.send(()).unwrap();
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        mux.abort();
        rel_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        drop(rt);
        drop(mux);
        assert!(
            mars.is_dead() && !mars.awaits_recovery() && mars.session_recovery_disabled(),
            "queued unread payload disposed during cache-probe abort must settle BrokenUnrecoverable, never BrokenIdle + recovery disabled"
        );
    }

    // Leg C (Round-12 Finding #1 / `5113443168` unwind): if `poll_read` inside
    // `admit_request_until` OR `before_probe_rx_unlock` inside inner cache push
    // PANICS after `mux.abort()` set `terminal_hook_deferred`, `SmpIoGuard::drop`
    // MUST deposit the claimed hook into the caller's outer pre-lock sink and
    // fire it only AFTER `lifecycle` / `session_cache` unwind (zero self-deadlock!).
    {
        enum PanicAction {
            Panic(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>),
        }
        struct PanicReadStream(Arc<std::sync::Mutex<Option<PanicAction>>>);
        impl AsyncRead for PanicReadStream {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                if let Some(PanicAction::Panic(hit_tx, rel_rx)) = self.0.lock().unwrap().take() {
                    hit_tx.send(()).unwrap();
                    rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    panic!("simulated poll_read panic while holding lifecycle + SmpIoGuard");
                }
                Poll::Pending
            }
        }
        impl AsyncWrite for PanicReadStream {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        impl Stream for PanicReadStream {
            fn tls_handshake_starting(&mut self) {}
            fn tls_handshake_completed(&mut self) {}
            fn delimits_writes(&self) -> bool {
                false
            }
        }

        // C1: panic inside `admit_request_until` -> `probe_arrived_into`.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let action: Arc<std::sync::Mutex<Option<PanicAction>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (mux, mars) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(PanicReadStream(Arc::clone(&action))),
                INITIAL_SMP_WINDOW,
            );
            let mars = make_rec(Arc::clone(&mux));
            tokio::task::yield_now().await;
            (mux, mars)
        });
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *action.lock().unwrap() = Some(PanicAction::Panic(hit_tx, rel_rx));

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let mars_admit = Arc::clone(&mars);
        let worker = std::thread::spawn(move || {
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = rt.block_on(mars_admit.admit_request_until(None, true, None, None));
            }));
            let _ = done_tx.send(unwound.is_err());
            drop(rt);
        });
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        mux.abort();
        rel_tx.send(()).unwrap();
        let panicked = done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("panic unwind during probe_arrived must NOT self-deadlock");
        assert!(panicked);
        worker.join().unwrap();
        drop(mux);
        assert!(
            !mars.is_dead() && mars.awaits_recovery(),
            "outer DeferredFailureHook::drop must still publish failure cleanly after unwind"
        );

        // C2: panic inside inner `checkin_session` (`lifecycle` + `session_cache` + `SmpIoGuard`).
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mars2, mux2, _server2, net2) = rt2.block_on(async {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let net = mars.checkout_session().unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            (mars, mux, server, net)
        });
        let (hit2_tx, hit2_rx) = std::sync::mpsc::channel();
        let (rel2_tx, rel2_rx) = std::sync::mpsc::channel();
        let (done2_tx, done2_rx) = std::sync::mpsc::channel();
        let mars2_hook = Arc::clone(&mars2);
        let worker2 = std::thread::spawn(move || {
            *mars2_hook
                .before_session_cache_lock_for_test
                .lock()
                .unwrap() = Some(Box::new(move || {
                crate::connection::transport::smp::set_before_probe_rx_unlock_for_test(move || {
                    hit2_tx.send(()).unwrap();
                    rel2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    panic!("simulated panic inside inner cache probe");
                });
            }));
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                mars2_hook.checkin_session(net2);
            }));
            let _ = done2_tx.send(unwound.is_err());
        });
        hit2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        mux2.abort();
        rel2_tx.send(()).unwrap();
        let panicked2 = done2_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("panic unwind during inner cache probe must NOT self-deadlock");
        assert!(panicked2);
        worker2.join().unwrap();
        drop(rt2);
        drop(mux2);
        assert!(
            !mars2.is_dead() && mars2.awaits_recovery(),
            "outer DeferredFailureHook::drop must still publish failure cleanly after cache-probe unwind"
        );
    }
}

/// Regression (Finding #2): when `SmpDriver::drop` holds the I/O cell inside
/// `stream.abort()` and a concurrent `mux.abort()` wins `dead.swap(true)` and
/// sets `terminal_hook_deferred`, releasing `SmpDriver::drop`'s guard MUST
/// publish the failure hook once so `admit_request_until` never hangs in `Live`.
#[test]
fn driver_drop_abort_race_still_publishes_failure_hook_without_hanging_admission() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct AbortPauseStream {
        hit_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        rel_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }
    impl AsyncRead for AbortPauseStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for AbortPauseStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for AbortPauseStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
        fn abort(&mut self) {
            if let Some(tx) = self.hit_tx.lock().unwrap().take() {
                tx.send(()).unwrap();
            }
            if let Some(rx) = self.rel_rx.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
    }

    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
    let (rel_tx, rel_rx) = std::sync::mpsc::channel();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mux, mars) = rt.block_on(async {
        let mux = SmpMultiplexer::start(
            Box::new(AbortPauseStream {
                hit_tx: std::sync::Mutex::new(Some(hit_tx)),
                rel_rx: std::sync::Mutex::new(Some(rel_rx)),
            }),
            INITIAL_SMP_WINDOW,
        );
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        tokio::task::yield_now().await;
        (mux, mars)
    });

    let dropper = std::thread::spawn(move || drop(rt));
    hit_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("SmpDriver::drop must enter stream.abort() holding SmpIoGuard");

    // Concurrent `mux.abort()` wins `dead.swap(true)` and defers the hook!
    mux.abort();
    rel_tx.send(()).unwrap();
    dropper.join().unwrap();

    // Hook MUST have fired: `mars` is no longer `Live` (`BrokenIdle`) and
    // `admit_request_until(allow_recovery = false)` finishes promptly!
    assert!(!mars.is_dead() && mars.awaits_recovery());
    let check_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let res = check_rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(2),
            mars.admit_request_until(None, false, None, None),
        )
        .await
    });
    assert!(matches!(res, Ok(Err(Error::ConnectionClosed(_)))));
    drop(mux);
}

/// Regression (Finding #3 / `5113443128`): Guard A unlocks with empty `io.rx`
/// and pauses before Step 3; Guard B acquires the cell and starts a partial
/// read; concurrent `mux.abort()` sets `terminal_hook_deferred`; Guard A
/// resumes BEFORE Guard B finishes. Guard A MUST NOT swap `deferred` unlocked
/// or publish `BrokenIdle` — Guard B MUST claim it under exclusive ownership
/// and publish `BrokenUnrecoverable`!
#[test]
fn prior_io_guard_does_not_steal_current_reader_deferred_handoff() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    type PartialReadAction = (
        Vec<u8>,
        std::sync::mpsc::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    );
    struct PartialReadStream {
        action: Arc<std::sync::Mutex<Option<PartialReadAction>>>,
    }
    impl AsyncRead for PartialReadStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some((bytes, hit_tx, rel_rx)) = self.action.lock().unwrap().take() {
                buf.put_slice(&bytes);
                hit_tx.send(()).unwrap();
                rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                return Poll::Ready(Ok(()));
            }
            Poll::Pending
        }
    }
    impl AsyncWrite for PartialReadStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for PartialReadStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let action = Arc::new(std::sync::Mutex::new(None));
    let (mux, mars) = rt.block_on(async {
        let mux = SmpMultiplexer::start(
            Box::new(PartialReadStream {
                action: Arc::clone(&action),
            }),
            INITIAL_SMP_WINDOW,
        );
        let mut rec = RecoveryContext::new();
        rec.session_recovery_negotiated = true;
        rec.client_context = Some(Box::new(ClientContext {
            connect_retry_count: 1,
            ..Default::default()
        }));
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            rec,
        );
        tokio::task::yield_now().await;
        (mux, mars)
    });

    // 1. Thread A acquires Guard A (empty `io.rx`), unlocks, and pauses right before Step 3!
    let (a_unlocked_tx, a_unlocked_rx) = std::sync::mpsc::channel();
    let (a_resume_tx, a_resume_rx) = std::sync::mpsc::channel();
    let cell_a = mux.read_cell().unwrap();
    let thread_a = std::thread::spawn(move || {
        crate::connection::transport::smp::set_after_io_guard_unlock(move || {
            a_unlocked_tx.send(()).unwrap();
            a_resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let guard_a = cell_a.try_lock_io().expect("Guard A locks empty cell");
        drop(guard_a);
    });
    a_unlocked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // 2. Thread B acquires Guard B via `probe_arrived()` and fills 8 partial bytes!
    let mut partial_hdr = [0u8; SMP_HEADER_SIZE];
    SmpHeader::data(0, 21, 1, INITIAL_SMP_WINDOW)
        .unwrap()
        .encode(&mut partial_hdr);
    let (b_in_read_tx, b_in_read_rx) = std::sync::mpsc::channel();
    let (b_resume_tx, b_resume_rx) = std::sync::mpsc::channel();
    *action.lock().unwrap() = Some((partial_hdr[..8].to_vec(), b_in_read_tx, b_resume_rx));
    let mux_b = Arc::clone(&mux);
    let thread_b = std::thread::spawn(move || {
        let _ = mux_b.probe_arrived();
    });
    b_in_read_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // 3. Concurrent `mux.abort()` fails `try_lock` (B holds it) and sets `deferred = true`!
    mux.abort();

    // 4. Resume Guard A FIRST and join it: A MUST NOT steal B's handoff!
    a_resume_tx.send(()).unwrap();
    thread_a.join().unwrap();
    assert!(
        !mars.awaits_recovery(),
        "Guard A must NOT publish BrokenIdle while Guard B holds the cell"
    );

    // 5. Now resume Guard B: B finishes partial read and publishes BrokenUnrecoverable!
    b_resume_tx.send(()).unwrap();
    thread_b.join().unwrap();
    drop(rt);
    drop(mux);

    assert!(
        mars.is_dead() && !mars.awaits_recovery(),
        "Guard B must observe its 8-byte partial read and publish BrokenUnrecoverable"
    );
}

/// Regression (Finding #4): when `SmpDriver` consumes `request_abort()`'s wake
/// while `publish_terminal_hook` holds `SmpReadCell.io` (setting `task_wanted`
/// and parking), `publish_terminal_hook` MUST run `notify_driver_if_wanted`
/// after unlocking so `stream.abort()` and pending writes complete promptly
/// without any further external wake.
#[test]
fn direct_abort_wakes_driver_when_publish_terminal_hook_contends_cell() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct PendingWriteAbortTrackStream {
        aborted: Arc<AtomicBool>,
        abort_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        syn_flushed_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        data_pending_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        block_writes: Arc<AtomicBool>,
    }
    impl AsyncRead for PendingWriteAbortTrackStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for PendingWriteAbortTrackStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.block_writes.load(Ordering::Acquire) {
                if let Some(tx) = self.data_pending_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                Poll::Pending
            } else {
                Poll::Ready(Ok(buf.len()))
            }
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if let Some(tx) = self.syn_flushed_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for PendingWriteAbortTrackStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
        fn abort(&mut self) {
            self.aborted.store(true, Ordering::Release);
            if let Some(tx) = self.abort_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let aborted = Arc::new(AtomicBool::new(false));
    let block_writes = Arc::new(AtomicBool::new(false));
    let (abort_tx, abort_rx) = std::sync::mpsc::channel();
    let (syn_tx, syn_rx) = std::sync::mpsc::channel();
    let (data_pending_tx, data_pending_rx) = std::sync::mpsc::channel();
    let (mux, write_task) = rt.block_on(async {
        let mux = SmpMultiplexer::start(
            Box::new(PendingWriteAbortTrackStream {
                aborted: Arc::clone(&aborted),
                abort_tx: std::sync::Mutex::new(Some(abort_tx)),
                syn_flushed_tx: std::sync::Mutex::new(Some(syn_tx)),
                data_pending_tx: std::sync::Mutex::new(Some(data_pending_tx)),
                block_writes: Arc::clone(&block_writes),
            }),
            INITIAL_SMP_WINDOW,
        );
        let session = mux.open_session().unwrap();
        // Deterministic SYN flush signal (zero sleep!).
        syn_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("SYN must flush");
        block_writes.store(true, Ordering::Release);
        let write_task = tokio::spawn(async move {
            session
                .send_data_with_hook(b"queued", None, None, true, false, || {})
                .await
        });
        data_pending_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("DATA write must reach Poll::Pending");
        assert!(!write_task.is_finished());
        (mux, write_task)
    });

    // Deterministic handshake (Findings #3 & #4): acquire `cell.lock_io()`
    // *after* `data_pending_rx` fires so we are 100% certain the driver's
    // `poll_write -> Pending` turn unlocked `SmpReadCell`, install all hooks
    // while holding `free`, then drop `free` before calling `mux.abort()`!
    let cell = mux.read_cell().unwrap();
    let free = cell.lock_io();
    let (prelock_rel_tx, prelock_rel_rx) = std::sync::mpsc::channel();
    let (lock_failed_tx, lock_failed_rx) = std::sync::mpsc::channel();
    let hook_entered = Arc::new(AtomicBool::new(false));
    cell.set_before_driver_cell_lock(move || {
        prelock_rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    cell.set_after_driver_lock_failed(move || {
        lock_failed_tx.send(()).unwrap();
    });
    let cell_for_hook = Arc::clone(&cell);
    let hook_entered_c = Arc::clone(&hook_entered);
    crate::connection::transport::smp::set_inside_publish_terminal_hook(move || {
        hook_entered_c.store(true, Ordering::SeqCst);
        prelock_rel_tx.send(()).unwrap();
        lock_failed_rx.recv_timeout(Duration::from_secs(5)).expect(
            "driver must fail BOTH lock_for_driver attempts while publish_terminal_hook holds cell",
        );
        assert!(cell_for_hook.is_task_wanted());
    });
    drop(free);

    // Keep `mux` alive and issue NO other external wake!
    mux.abort();

    assert!(
        hook_entered.load(Ordering::SeqCst),
        "inside_publish_terminal_hook must have executed"
    );
    abort_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("publish_terminal_hook must wake driver to call stream.abort()");
    assert!(aborted.load(Ordering::Acquire));
    let write_res = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), write_task).await })
        .expect("pending write must complete promptly")
        .unwrap();
    assert!(matches!(write_res, Err(Error::ConnectionClosed(_))));
    drop(mux);
    drop(rt);
}

/// Regression (Finding #5): while terminal failure hook execution is deferred
/// behind a paused empty driver read (`mux.is_dead() == true`, `lifecycle == Live`),
/// dropping an active request token OR calling `try_prepare_reset(false)` with
/// an active transaction MUST transition directly to `BrokenUnrecoverable` (never
/// allowing the delayed hook to publish `BrokenIdle`), while the genuinely idle
/// control still publishes `BrokenIdle`.
#[test]
fn deferred_death_preserves_active_request_and_txn_disqualifiers_against_broken_idle() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    type EmptyReadHook = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
    struct PauseEmptyReadStream(Arc<std::sync::Mutex<Option<EmptyReadHook>>>);
    impl AsyncRead for PauseEmptyReadStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some((hit_tx, rel_rx)) = self.0.lock().unwrap().take() {
                hit_tx.send(()).unwrap();
                rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Poll::Pending
        }
    }
    impl AsyncWrite for PauseEmptyReadStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for PauseEmptyReadStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for case in [
        "empty_idle_control",
        "active_op_dropped_during_pause",
        "active_txn_try_prepare_reset_during_pause",
    ] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let hook = Arc::new(std::sync::Mutex::new(None));
        let (mux, mars, active_op) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(PauseEmptyReadStream(Arc::clone(&hook))),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            let op = if case == "active_op_dropped_during_pause" {
                Some(mars.admit_request(None, true, None, None).await.unwrap())
            } else {
                None
            };
            if case == "active_txn_try_prepare_reset_during_pause" {
                mars.txn_state
                    .lock()
                    .unwrap()
                    .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
                    .unwrap();
            }
            (mux, mars, op)
        });

        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *hook.lock().unwrap() = Some((hit_tx, rel_rx));
        // Trigger one driver read poll by waking the driver via an inline probe on a helper thread.
        let mux_probe = Arc::clone(&mux);
        let reader = std::thread::spawn(move || {
            let _ = mux_probe.probe_arrived();
        });
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Abort while `reader` holds `SmpIoGuard` with empty `io.rx` (defers hook!).
        mux.abort();

        match case {
            "active_op_dropped_during_pause" => {
                drop(active_op);
            }
            "active_txn_try_prepare_reset_during_pause" => {
                let err = mars.try_prepare_reset(false).unwrap_err();
                assert!(matches!(err, Error::ConnectionClosed(_)), "{case}: {err:?}");
            }
            "empty_idle_control" => {}
            _ => unreachable!(),
        }

        rel_tx.send(()).unwrap();
        reader.join().unwrap();
        drop(rt);
        drop(mux);

        if case == "empty_idle_control" {
            assert!(!mars.is_dead() && mars.awaits_recovery(), "{case}");
        } else {
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "{case}: disqualifier during deferred window must produce BrokenUnrecoverable"
            );
        }
    }
}

/// Regression (Finding #6 / `5113443077`): completing a row via the client-only
/// `NBCROW` trailing bitmap-NULL fast path OR via buffered / async streamed PLP
/// `reached_end` on the last column MUST restore verified token-boundary
/// provenance so trailing `ERROR(20) + DONE_ERROR + FIN` retires siblings while
/// `ERROR(16)` stays live.
#[tokio::test]
async fn completed_nbcrow_trailing_null_and_streamed_plp_rows_restore_verified_boundary() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // MS-TDS 2.2.7.4: 1-col nullable INTN(4) COLMETADATA (0x26, max_len=4).
    let colmeta_intn_nullable: &[u8] = &[
        0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x26, 0x04, 0x01, b'n', 0x00,
    ];
    // MS-TDS 2.2.7.4: 1-col VARBINARY(MAX) PLP COLMETADATA (0xA5, max_len=0xFFFF).
    let colmeta_plp: &[u8] = &[
        0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0xA5, 0xFF, 0xFF, 0x01, b'p', 0x00,
    ];

    for kind in ["nbcrow_trailing_null", "buffered_plp", "async_plp"] {
        for class in [20u8, 16u8] {
            let case = format!("kind={kind} class={class}");
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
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

            let server_task = tokio::spawn(async move {
                let _ = read_peer_frame(&mut server).await;
                match kind {
                    "nbcrow_trailing_null" => {
                        let mut body = colmeta_intn_nullable.to_vec();
                        body.extend_from_slice(&[0xD2, 0x01]); // NBCROW: col 0 is NULL!
                        body.extend_from_slice(&build_error_token_for_test(class));
                        body.extend_from_slice(&tds_done_token(0x0002, 0));
                        let pkt = tds_tabular_packet(&body);
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        let mut fin = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                        server.write_all(&fin).await.unwrap();
                    }
                    "buffered_plp" => {
                        let mut body = colmeta_plp.to_vec();
                        // ROW + PLP unknown total (0xFFFF_FFFF_FFFF_FFFE) + chunk(2, "ab") + terminator(0)
                        body.push(0xD1);
                        body.extend_from_slice(&0xFFFF_FFFF_FFFF_FFFEu64.to_le_bytes());
                        body.extend_from_slice(&2u32.to_le_bytes());
                        body.extend_from_slice(b"ab");
                        body.extend_from_slice(&0u32.to_le_bytes());
                        body.extend_from_slice(&build_error_token_for_test(class));
                        body.extend_from_slice(&tds_done_token(0x0002, 0));
                        let pkt = tds_tabular_packet(&body);
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        let mut fin = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                        server.write_all(&fin).await.unwrap();
                    }
                    "async_plp" => {
                        // Packet 1 (!EOM): COLMETADATA + ROW + PLP header + chunk 1 ("ab")
                        let mut p1_body = colmeta_plp.to_vec();
                        p1_body.push(0xD1);
                        p1_body.extend_from_slice(&0xFFFF_FFFF_FFFF_FFFEu64.to_le_bytes());
                        p1_body.extend_from_slice(&2u32.to_le_bytes());
                        p1_body.extend_from_slice(b"ab");
                        let mut p1 = tds_tabular_packet(&p1_body);
                        p1[1] = 0x00; // !EOM
                        // Packet 2 (EOM): PLP terminator (0) + ERROR(class) + DONE_ERROR
                        let mut p2_body = 0u32.to_le_bytes().to_vec();
                        p2_body.extend_from_slice(&build_error_token_for_test(class));
                        p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
                        let p2 = tds_tabular_packet(&p2_body);
                        for (seq, pkt) in [(1u32, p1), (2u32, p2)] {
                            let mut h = [0u8; SMP_HEADER_SIZE];
                            SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                                .unwrap()
                                .encode(&mut h);
                            server.write_all(&h).await.unwrap();
                            server.write_all(&pkt).await.unwrap();
                        }
                        let mut fin = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
                        server.write_all(&fin).await.unwrap();
                    }
                    _ => unreachable!(),
                }
                server
            });

            client.execute("SELECT 1".to_string(), ()).await.unwrap();
            let _server = server_task.await.unwrap();
            assert!(mux.see_arrived().await, "{case}");

            match kind {
                "nbcrow_trailing_null" => {
                    assert_eq!(
                        client.try_next_row_cursor().unwrap(),
                        crate::connection::tds_client::CursorPoll::Ready(true),
                        "{case}"
                    );
                    let col = client.try_read_row_column(0).unwrap();
                    assert!(
                        matches!(
                            col,
                            crate::connection::tds_client::CursorPoll::Ready(
                                crate::connection::tds_client::CursorColumn::Value {
                                    value: crate::datatypes::column_values::ColumnValues::Null,
                                    ..
                                }
                            )
                        ),
                        "{case}"
                    );
                }
                "buffered_plp" => {
                    assert_eq!(
                        client.try_next_row_cursor().unwrap(),
                        crate::connection::tds_client::CursorPoll::Ready(true),
                        "{case}"
                    );
                    let col = client.try_read_row_column(0).unwrap();
                    assert!(
                        matches!(
                            col,
                            crate::connection::tds_client::CursorPoll::Ready(
                                crate::connection::tds_client::CursorColumn::PlpStreaming { .. }
                            )
                        ),
                        "{case}"
                    );
                    let mut buf = [0u8; 8];
                    loop {
                        let chunk = client.try_read_active_plp_chunk(&mut buf).unwrap();
                        match chunk {
                            crate::connection::tds_client::CursorPoll::Ready(c) => {
                                if c.reached_end {
                                    break;
                                }
                            }
                            crate::connection::tds_client::CursorPoll::Pending => {
                                panic!("{case}: single-packet buffered PLP must not return Pending")
                            }
                        }
                    }
                }
                "async_plp" => {
                    assert!(client.next_row_cursor().await.unwrap(), "{case}");
                    let col = client.read_row_column(0).await.unwrap();
                    assert!(
                        matches!(
                            col,
                            crate::connection::tds_client::CursorColumn::PlpStreaming { .. }
                        ),
                        "{case}"
                    );
                    let mut buf = [0u8; 8];
                    loop {
                        let chunk = client.read_active_plp_chunk(&mut buf).await.unwrap();
                        if chunk.reached_end {
                            break;
                        }
                    }
                }
                _ => unreachable!(),
            }
            assert_eq!(
                client.transport.as_network().unwrap().smp_settlement(),
                SmpSettlement::Close,
                "{case}"
            );

            mars.checkin_client(client);
            drop(op);
            assert_eq!(mars.is_dead(), class >= 20, "{case}");
        }
    }
}

/// Regression (Finding #7): after `receive_token(COLMETADATA)` re-arms
/// `inbound_fatal_scanner.prefix` (which stops in O(1) on `0xD1` `ROW`), ANY
/// raw `TdsPacketReader` consumption (`try_read_slice(3)` or `read_uint24`)
/// landing on `ERROR(20)`-shaped `BIGVARBINARY` column bytes MUST never
/// false-retire during `checkin_session`!
#[tokio::test]
async fn raw_reader_methods_after_colmetadata_invalidate_verified_boundary() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for raw_method in ["try_read_slice", "read_uint24"] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let mut body = build_colmetadata_bigvarbinary_for_test(100);
        body.extend_from_slice(&build_row_bigvarbinary_for_test(
            &build_error_token_for_test(20),
        ));
        body.extend_from_slice(&tds_done_token(0x0000, 0));
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{raw_method}");

        let tok = net
            .receive_token(
                &crate::io::token_stream::ParserContext::None(()),
                None,
                None,
            )
            .await
            .unwrap();
        assert!(matches!(tok, crate::token::tokens::Tokens::ColMetadata(_)));

        // Consume `0xD1` + 2-byte length via raw reader method, landing directly
        // on the `ERROR(20)`-shaped binary column bytes!
        if raw_method == "try_read_slice" {
            let hdr = crate::io::packet_reader::TdsPacketReader::try_read_slice(&mut net, 3)
                .expect("3 row header bytes buffered");
            assert_eq!(hdr[0], 0xD1);
        } else {
            let hdr = crate::io::packet_reader::TdsPacketReader::read_uint24(&mut net)
                .await
                .unwrap();
            assert_eq!(hdr & 0xFF, 0xD1);
        }

        mars.checkin_session(net);
        assert!(
            !mars.is_dead(),
            "{raw_method}: raw consumption into BIGVARBINARY ERROR(20) bytes must NOT retire mux"
        );
    }
}

/// Regression (Finding #8): `receive_data_classification` (V1 and V2) MUST
/// stamp verified token-boundary provenance on completion so a trailing
/// `ERROR(20) + DONE_ERROR + FIN` retires siblings while `ERROR(16)` and a real
/// binary `ROW` carrying `ERROR(20)` bytes stay live.
#[tokio::test]
async fn data_classification_restores_verified_boundary_for_trailing_error20() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Valid MS-TDS DATACLASSIFICATION (0xA3) token with 1 label, 1 info type,
    // and 1 column referencing them (version 1 or 2).
    let build_dc_token = |version: u8| -> Vec<u8> {
        let mut t = vec![0xA3];
        // Labels: count=1, name="L" (1 UTF-16LE), id="1" (1 UTF-16LE)
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&[1, b'L', 0, 1, b'1', 0]);
        // InfoTypes: count=1, name="T", id="2"
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&[1, b'T', 0, 1, b'2', 0]);
        if version >= 2 {
            // Overall sensitivity rank (i32)
            t.extend_from_slice(&10i32.to_le_bytes());
        }
        // Columns: count=1, SensitivityProperties count=1 (label_idx=0, info_idx=0[, rank=10])
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&1u16.to_le_bytes());
        t.extend_from_slice(&0u16.to_le_bytes());
        t.extend_from_slice(&0u16.to_le_bytes());
        if version >= 2 {
            t.extend_from_slice(&10i32.to_le_bytes());
        }
        t
    };

    for version in [
        crate::token::data_classification::DataClassificationVersion::Version1,
        crate::token::data_classification::DataClassificationVersion::Version2,
    ] {
        for case in ["error20", "error16_control", "binary_row_control"] {
            let tag = format!("v={version:?} case={case}");
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mut tmpl = test_template();
            tmpl.data_classification_version = Some(version);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                tmpl,
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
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

            let dc = build_dc_token(version as u8);
            let server_task = tokio::spawn(async move {
                let _ = read_peer_frame(&mut server).await;
                let mut body = if case == "binary_row_control" {
                    build_colmetadata_bigvarbinary_for_test(100)
                } else {
                    build_colmetadata_int4_for_test()
                };
                body.extend_from_slice(&dc);
                match case {
                    "error20" => {
                        body.extend_from_slice(&build_error_token_for_test(20));
                        body.extend_from_slice(&tds_done_token(0x0002, 0));
                    }
                    "error16_control" => {
                        body.extend_from_slice(&build_error_token_for_test(16));
                        body.extend_from_slice(&tds_done_token(0x0002, 0));
                    }
                    "binary_row_control" => {
                        body.extend_from_slice(&build_row_bigvarbinary_for_test(
                            &build_error_token_for_test(20),
                        ));
                        body.extend_from_slice(&tds_done_token(0x0000, 0));
                    }
                    _ => unreachable!(),
                }
                let pkt = tds_tabular_packet(&body);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                server.write_all(&fin).await.unwrap();
                server
            });

            client.execute("SELECT 1".to_string(), ()).await.unwrap();
            let _server = server_task.await.unwrap();
            if case == "error20" {
                // `5114461635`: `DATACLASSIFICATION` re-arm retires `mux` immediately!
                assert!(mux.is_dead(), "{tag}");
            } else {
                assert!(mux.see_arrived().await, "{tag}");
            }

            mars.checkin_client(client);
            drop(op);
            assert_eq!(mars.is_dead(), case == "error20", "{tag}");
        }
    }
}

/// Regression (Finding #9): re-arming `inbound_fatal_scanner.prefix` directly
/// at proven boundaries ensures ALL low-level exits (`Drop`, `close`, `abort`,
/// and `!EOM` `settle_smp_session` with a later `DONE_ATTN`) retire the shared
/// mux on post-`COLMETADATA` `ERROR(20)` while keeping siblings alive on
/// `ERROR(16)`.
#[tokio::test]
async fn raw_drop_close_abort_and_settle_retire_on_verified_boundary_error20() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for exit in ["drop", "close", "abort", "settle_not_eom_then_done_attn"] {
        for class in [20u8, 16u8] {
            let case = format!("exit={exit} class={class}");
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            let mut net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            net.send(&req).await.unwrap();
            let _ = read_peer_frame(&mut server).await;

            if exit == "settle_not_eom_then_done_attn" {
                // Packet 1 (!EOM): COLMETADATA; Packet 2 (!EOM): ERROR(class) + DONE_ERROR
                let mut p1 = tds_tabular_packet(&build_colmetadata_int4_for_test());
                p1[1] = 0x00;
                let mut p2_body = build_error_token_for_test(class);
                p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
                let mut p2 = tds_tabular_packet(&p2_body);
                p2[1] = 0x00;
                for (seq, pkt) in [(1u32, p1), (2u32, p2)] {
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&pkt).await.unwrap();
                }
                assert!(mux.see_arrived().await, "{case}");
                let tok = net
                    .receive_token(
                        &crate::io::token_stream::ParserContext::None(()),
                        None,
                        None,
                    )
                    .await
                    .unwrap();
                assert!(matches!(tok, crate::token::tokens::Tokens::ColMetadata(_)));

                let server_attn = tokio::spawn(async move {
                    if class < 20 {
                        let (hdr, payload) = read_peer_frame(&mut server).await;
                        assert_eq!(hdr.flags, SmpFlags::Data);
                        assert_eq!(payload, crate::test_packet_support::ATTENTION_PACKET);
                        let attn = tds_tabular_packet(&tds_done_token(0x0020, 0));
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, attn.len(), 3, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&attn).await.unwrap();
                    }
                    server
                });
                let dl = tokio::time::Instant::now() + Duration::from_secs(5);
                let res = net.settle_smp_session(dl).await;
                if class >= 20 {
                    assert!(
                        matches!(res, Err(Error::ConnectionClosed(_))),
                        "{case}: class 20 must fail settle with ConnectionClosed, got {res:?}"
                    );
                    assert!(mux.is_dead(), "{case}: class 20 must retire mux");
                } else {
                    assert!(
                        res.is_ok(),
                        "{case}: class 16 must settle cleanly on DONE_ATTN: {res:?}"
                    );
                    assert!(!mux.is_dead(), "{case}: class 16 must keep siblings alive");
                }
                let _ = server_attn.await.unwrap();
            } else {
                // Packet 1 (!EOM): COLMETADATA is parsed FIRST while P2 has not
                // yet arrived (re-arming `inbound_fatal_scanner.prefix` on a LIVE
                // mux!), then P2 (EOM: ERROR(class) + DONE_ERROR) arrives into
                // `recv_queue` so ONLY `drop`/`close`/`abort` retires it!
                let mut p1 = tds_tabular_packet(&build_colmetadata_int4_for_test());
                p1[1] = 0x00; // !EOM
                let mut h1 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h1);
                server.write_all(&h1).await.unwrap();
                server.write_all(&p1).await.unwrap();
                assert!(mux.see_arrived().await, "{case}");
                let tok = net
                    .receive_token(
                        &crate::io::token_stream::ParserContext::None(()),
                        None,
                        None,
                    )
                    .await
                    .unwrap();
                assert!(matches!(tok, crate::token::tokens::Tokens::ColMetadata(_)));
                assert!(
                    !mux.is_dead(),
                    "{case}: mux must still be live before P2 arrives"
                );

                let mut p2_body = build_error_token_for_test(class);
                p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
                let p2 = tds_tabular_packet(&p2_body);
                let mut h2 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, p2.len(), 2, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h2);
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&h2).await.unwrap();
                server.write_all(&p2).await.unwrap();
                server.write_all(&fin).await.unwrap();
                assert!(mux.see_arrived().await, "{case}");
                assert!(
                    !mux.is_dead(),
                    "{case}: mux must still be live before exit={exit} runs"
                );

                match exit {
                    "drop" => drop(net),
                    "close" => {
                        let _ = net.close_transport().await;
                        drop(net);
                    }
                    "abort" => {
                        net.abort_transport();
                        drop(net);
                    }
                    _ => unreachable!(),
                }
                assert_eq!(mux.is_dead(), class >= 20, "{case}");
            }
        }
    }
}

/// Regression (Finding #10): after exact-packet-end `COLMETADATA`, polling
/// `next_row_cursor()` until parked waiting for packet 2 (0 bytes consumed) and
/// externally dropping that future MUST preserve the `consumed_bytes` verified
/// boundary so arriving `ERROR(20) + DONE_ERROR + FIN` still retires siblings,
/// while `ERROR(16)` stays live.
#[tokio::test]
async fn zero_progress_dropped_next_row_cursor_preserves_verified_boundary_for_arriving_error20() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for class in [20u8, 16u8] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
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

        let server_p1 = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await;
            let mut p1 = tds_tabular_packet(&build_colmetadata_int4_for_test());
            p1[1] = 0x00; // !EOM — withhold packet 2!
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&p1).await.unwrap();
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let mut server = server_p1.await.unwrap();

        // Poll `next_row_cursor()` to Pending waiting for packet 2's byte 0, then drop!
        {
            let fut = client.next_row_cursor();
            tokio::pin!(fut);
            assert!(futures::poll!(&mut fut).is_pending(), "class={class}");
        }

        // Now deliver packet 2: ERROR(class) + DONE_ERROR + FIN!
        let mut p2_body = build_error_token_for_test(class);
        p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
        let p2 = tds_tabular_packet(&p2_body);
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, p2.len(), 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&h2).await.unwrap();
        server.write_all(&p2).await.unwrap();
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "class={class}");

        mars.checkin_client(client);
        drop(op);
        assert_eq!(mars.is_dead(), class >= 20, "class={class}");
    }
}

/// Regression (Finding #11): `poll_shutdown -> Ready(Err)` routes through
/// `Terminal::ShutDown` before `poll_drain_shutdown_reads` discards `io.rx`;
/// sampling `!io.rx().is_empty()` on `Terminal::ShutDown` MUST still publish
/// `BrokenUnrecoverable` when an 8-byte partial frame sits in `io.rx`.
#[tokio::test]
async fn terminal_shutdown_error_with_buffered_rx_retires_broken_unrecoverable() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

    struct ErrShutdownStream(tokio::io::DuplexStream);
    impl AsyncRead for ErrShutdownStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for ErrShutdownStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(std::io::Error::other("shutdown failed")))
        }
    }
    impl Stream for ErrShutdownStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    let (client_stream, mut server) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(
        Box::new(ErrShutdownStream(client_stream)),
        INITIAL_SMP_WINDOW,
    );
    let mut rec = RecoveryContext::new();
    rec.session_recovery_negotiated = true;
    rec.client_context = Some(Box::new(ClientContext {
        connect_retry_count: 1,
        ..Default::default()
    }));
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &create_test_negotiated_settings_internal(),
        rec,
    );
    let net = mars.checkout_session().unwrap();
    let sid = net.smp_session_for_test().sid();
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut syn).await.unwrap();
    mars.checkin_session(net);

    let mut data_hdr = [0u8; SMP_HEADER_SIZE];
    SmpHeader::data(sid, 21, 1, INITIAL_SMP_WINDOW)
        .unwrap()
        .encode(&mut data_hdr);
    server.write_all(&data_hdr[..8]).await.unwrap();
    while mux.probe_arrived() != crate::connection::transport::smp::ReuseProbe::Busy {
        tokio::task::yield_now().await;
    }

    let _ = mux.shutdown(true).await;
    assert!(
        mux.had_truncated_rx_on_failure(),
        "poll_shutdown error with buffered 8-byte io.rx must record truncation"
    );
    assert!(
        mars.is_dead() && !mars.awaits_recovery(),
        "Terminal::ShutDown error with nonempty io.rx must publish BrokenUnrecoverable"
    );
}

/// Regression (Finding #13): if `SmpDriver::poll_loop` samples `abort == false`
/// before acquiring `SmpReadCell` and `mux.abort()` publishes terminal failure
/// before `lock_for_driver()` succeeds, the driver MUST recheck abort/death
/// *after* locking the cell so zero post-publication `DATA` bytes hit the wire
/// and the queued write fails cleanly.
#[test]
fn driver_prelock_abort_race_writes_zero_post_publication_bytes() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct CountingWriteStream {
        bytes_written: Arc<AtomicUsize>,
        reads_polled: Arc<AtomicUsize>,
    }
    impl AsyncRead for CountingWriteStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            self.reads_polled.fetch_add(1, Ordering::SeqCst);
            Poll::Pending
        }
    }
    impl AsyncWrite for CountingWriteStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.bytes_written.fetch_add(buf.len(), Ordering::SeqCst);
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for CountingWriteStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let bytes_written = Arc::new(AtomicUsize::new(0));
    let reads_polled = Arc::new(AtomicUsize::new(0));
    let (mux, session) = rt.block_on(async {
        let mux = SmpMultiplexer::start(
            Box::new(CountingWriteStream {
                bytes_written: Arc::clone(&bytes_written),
                reads_polled: Arc::clone(&reads_polled),
            }),
            INITIAL_SMP_WINDOW,
        );
        let session = mux.open_session().unwrap();
        // Wait until SYN (16 bytes) has been flushed.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while bytes_written.load(Ordering::SeqCst) < SMP_HEADER_SIZE {
            assert!(std::time::Instant::now() < deadline);
            tokio::task::yield_now().await;
        }
        (mux, session)
    });
    let written_before = bytes_written.load(Ordering::SeqCst);

    // Scope the pre-lock hook to THIS `SmpReadCell` (zero global hooks!) and
    // arm it strictly inside `on_enqueued` so the frame is confirmed queued in
    // `cmd_rx` BEFORE `mux.abort()` runs (Finding #10).
    let cell = mux.read_cell().unwrap();
    let (enq_tx, enq_rx) = std::sync::mpsc::channel();
    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
    let (rel_tx, rel_rx) = std::sync::mpsc::channel();
    let cell_for_enq = Arc::clone(&cell);
    let hit_tx_slot = std::sync::Mutex::new(Some(hit_tx));
    let rel_rx_slot = std::sync::Mutex::new(Some(rel_rx));
    let enq_tx_slot = std::sync::Mutex::new(Some(enq_tx));

    // Hold `cell` briefly so the driver cannot dequeue our queued frames before
    // `on_enqueued` installs `before_driver_cell_lock`. Also queue a second
    // session's `SYN` (whose `stamp_syn()` does not check `core.dead`) so
    // post-lock abort recheck is load-bearing even after `mux.abort()` ran `fail_all`!
    let held = cell.lock_io();
    let _queued_syn = mux.open_session().unwrap();
    let write_task = rt.spawn(async move {
        session
            .send_data_with_hook(b"after-abort", None, None, true, false, move || {
                if let (Some(htx), Some(rrx)) = (
                    hit_tx_slot.lock().unwrap().take(),
                    rel_rx_slot.lock().unwrap().take(),
                ) {
                    cell_for_enq.set_before_driver_cell_lock(move || {
                        htx.send(()).unwrap();
                        rrx.recv_timeout(Duration::from_secs(5)).unwrap();
                    });
                }
                if let Some(etx) = enq_tx_slot.lock().unwrap().take() {
                    let _ = etx.send(());
                }
            })
            .await
    });
    enq_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("DATA frame must be confirmed queued in cmd_rx before releasing cell");
    drop(held);
    hit_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("driver must pause right before lock_for_driver() with frames queued");

    // Publish terminal failure while driver is paused pre-lock!
    let reads_before = reads_polled.load(Ordering::SeqCst);
    mux.abort();
    rel_tx.send(()).unwrap();

    let res = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), write_task).await })
        .expect("queued write must fail promptly")
        .unwrap();
    assert!(matches!(res, Err(Error::ConnectionClosed(_))));
    assert_eq!(
        bytes_written.load(Ordering::SeqCst),
        written_before,
        "driver must write ZERO bytes (neither DATA nor SYN) after mux.abort() published terminal failure"
    );
    assert_eq!(
        reads_polled.load(Ordering::SeqCst),
        reads_before,
        "driver must poll ZERO reads after post-lock abort recheck"
    );
    drop(mux);
    drop(rt);

    // Leg 2: lock-free stop gate (`request_abort_lock_free`, used under `lifecycle`)
    // published while driver is paused pre-lock with NO queued writes MUST
    // skip `poll_read` and finish driver teardown cleanly.
    let rt2 = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let reads2 = Arc::new(AtomicUsize::new(0));
    let bytes2 = Arc::new(AtomicUsize::new(0));
    let mux2 = rt2.block_on(async {
        let mux = SmpMultiplexer::start(
            Box::new(CountingWriteStream {
                bytes_written: Arc::clone(&bytes2),
                reads_polled: Arc::clone(&reads2),
            }),
            INITIAL_SMP_WINDOW,
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while reads2.load(Ordering::SeqCst) == 0 {
            assert!(std::time::Instant::now() < deadline);
            tokio::task::yield_now().await;
        }
        mux
    });
    let cell2 = mux2.read_cell().unwrap();
    let (h2_tx, h2_rx) = std::sync::mpsc::channel();
    let (r2_tx, r2_rx) = std::sync::mpsc::channel();
    cell2.set_before_driver_cell_lock(move || {
        h2_tx.send(()).unwrap();
        r2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    // Wake driver cleanly without writing or aborting yet.
    cell2.set_task_wanted(true);
    {
        let _g = cell2.lock_io();
    }
    h2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let reads2_before = reads2.load(Ordering::SeqCst);
    mux2.request_abort_lock_free();
    r2_tx.send(()).unwrap();
    drop(cell2);
    // Wait until driver finishes teardown cleanly.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while mux2.read_cell().is_some() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(
        reads2.load(Ordering::SeqCst),
        reads2_before,
        "post-lock abort recheck must skip poll_read after request_abort_lock_free"
    );
    drop(mux2);
    drop(rt2);
}

/// Regression (Round-12 Finding #2): both `finish_disposal_and_rearm` and
/// `finish_invalidation_and_rearm` MUST transition to `BrokenUnrecoverable`
/// when `mux.is_dead()` is already true during a deferred terminal failure
/// (never transitioning `InFlight -> Armed` and letting the delayed hook
/// publish `BrokenIdle`), while the live control still re-arms cleanly.
#[test]
fn deferred_rearm_retires_broken_unrecoverable_when_mux_died_during_disposal_and_invalidation() {
    use tokio::io::AsyncReadExt;

    for (mode, abort_while_in_progress) in [
        ("disposal", true),
        ("disposal", false),
        ("invalidation", true),
        ("invalidation", false),
    ] {
        let case = format!("mode={mode} abort_while_in_progress={abort_while_in_progress}");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_mars, mux, _server) = rt.block_on(async {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let mut client = mars.build_admitted_client(&op).unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            let disp = client.mars_disposition().unwrap();
            if mode == "disposal" {
                assert!(disp.claim_disposal());
            } else {
                assert!(disp.claim_invalidation());
            }
            // Drop `op` while live: `ResetCarrierGuard::drop` defers rearm to
            // disposal/invalidation, and `ActiveRequestToken` drops `active` to 0!
            drop(op);
            assert_eq!(mars.active_request_count(), 0, "{case}");

            let cell_holder = mux.read_cell();
            let held = if abort_while_in_progress {
                let guard = cell_holder.as_ref().unwrap().lock_io();
                // Abort while empty cell is held (defers hook, `mux.is_dead() == true`, `lifecycle == Live`)!
                mux.abort();
                Some(guard)
            } else {
                None
            };

            // Now finish disposal/invalidation BEFORE releasing the empty cell!
            if mode == "disposal" {
                mars.finish_disposal_and_rearm(&disp, None, None);
            } else {
                mars.finish_invalidation_and_rearm(&disp);
            }
            drop(held);
            client.disarm_mars_drop();
            drop(client);
            if abort_while_in_progress {
                assert!(
                    mars.is_dead() && !mars.awaits_recovery(),
                    "{case}: deferred re-arm on dead mux must publish BrokenUnrecoverable, not BrokenIdle"
                );
            } else {
                assert!(
                    !mars.is_dead() && mars.reset_pending(),
                    "{case}: live control must re-arm reset cleanly"
                );
            }
            (mars, mux, server)
        });
        drop(rt);
        drop(mux);
    }
}

/// Regression (Round-12 Finding #6): if `mux.abort()` runs while `SmpDriver`
/// already owns the cell and is flushing Frame A, releasing Frame A's flush
/// MUST NOT dequeue, stamp, or write queued Frame B!
#[test]
fn poll_writes_mid_turn_abort_during_frame_a_flush_never_stamps_frame_b() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    type FlushHook = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
    struct PauseOnSecondFlushStream {
        flushes: AtomicUsize,
        bytes_written: Arc<AtomicUsize>,
        syn_flushed_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        pause_on_flush_2: Arc<std::sync::Mutex<Option<FlushHook>>>,
        saw_frame_b: Arc<AtomicBool>,
    }
    impl AsyncRead for PauseOnSecondFlushStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for PauseOnSecondFlushStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if buf.windows(7).any(|w| w == b"frame-B") {
                self.saw_frame_b.store(true, Ordering::SeqCst);
            }
            self.bytes_written.fetch_add(buf.len(), Ordering::SeqCst);
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let n = self.flushes.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1
                && let Some(tx) = self.syn_flushed_tx.lock().unwrap().take()
            {
                let _ = tx.send(());
            } else if n == 2
                && let Some((hit_tx, rel_rx)) = self.pause_on_flush_2.lock().unwrap().take()
            {
                hit_tx.send(()).unwrap();
                rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for PauseOnSecondFlushStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        // Disable coalescing so Frame A flushes on its own before Frame B is dequeued!
        fn delimits_writes(&self) -> bool {
            true
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let bytes_written = Arc::new(AtomicUsize::new(0));
    let saw_frame_b = Arc::new(AtomicBool::new(false));
    let (syn_tx, syn_rx) = std::sync::mpsc::channel();
    let (flush_hit_tx, flush_hit_rx) = std::sync::mpsc::channel();
    let (flush_rel_tx, flush_rel_rx) = std::sync::mpsc::channel();
    let pause_on_flush_2 = Arc::new(std::sync::Mutex::new(Some((flush_hit_tx, flush_rel_rx))));

    let (mux, task_a, task_b) = rt.block_on(async {
        let mux = SmpMultiplexer::start(
            Box::new(PauseOnSecondFlushStream {
                flushes: AtomicUsize::new(0),
                bytes_written: Arc::clone(&bytes_written),
                syn_flushed_tx: std::sync::Mutex::new(Some(syn_tx)),
                pause_on_flush_2: Arc::clone(&pause_on_flush_2),
                saw_frame_b: Arc::clone(&saw_frame_b),
            }),
            INITIAL_SMP_WINDOW,
        );
        let session = Arc::new(mux.open_session().unwrap());
        syn_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let (enq_b_tx, enq_b_rx) = std::sync::mpsc::channel();
        let s_a = Arc::clone(&session);
        let task_a = tokio::spawn(async move {
            s_a.send_data_with_hook(b"frame-A", None, None, true, false, || {})
                .await
        });
        // Wait until Frame A is paused inside `poll_flush` (driver holds the cell!).
        flush_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Queue Frame B while Frame A is paused in `poll_flush`!
        let s_b = Arc::clone(&session);
        let enq_b_slot = std::sync::Mutex::new(Some(enq_b_tx));
        let task_b = tokio::spawn(async move {
            s_b.send_data_with_hook(b"frame-B", None, None, true, false, move || {
                if let Some(tx) = enq_b_slot.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            })
            .await
        });
        enq_b_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        (mux, task_a, task_b)
    });

    // Abort while Frame A is still in `poll_flush`, then release Frame A's flush!
    mux.abort();
    flush_rel_tx.send(()).unwrap();

    let res_a = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), task_a).await })
        .unwrap()
        .unwrap();
    let res_b = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), task_b).await })
        .unwrap()
        .unwrap();
    assert!(
        res_a.is_ok(),
        "Frame A already wrote and flushed: {res_a:?}"
    );
    assert!(
        matches!(res_b, Err(Error::ConnectionClosed(_))),
        "Frame B must fail after mid-turn abort: {res_b:?}"
    );
    assert!(
        !saw_frame_b.load(Ordering::SeqCst),
        "ZERO bytes of Frame B may be written after mid-turn abort"
    );
    drop(mux);
    drop(rt);
}

/// Regression (Round-12 Findings #4 & #5 / `5112584221` & `5113762898`):
/// re-arming `inbound_fatal_scanner.prefix` directly at proven boundaries
/// catches (A) late packet-2 `ERROR(20)` arriving only AFTER peer sees
/// `ATTENTION` (whole, split across packet 1/2 + `DONE_ATTN`, and stalled
/// suffix) and (B) 1-byte-progress (`0xAA`) and post-severity dropped
/// `next_row_cursor()` futures, while class-16 and binary-`ROW` controls stay live.
#[tokio::test]
async fn rearmed_scanner_catches_late_post_attention_and_one_byte_dropped_error20() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Part A: late post-ATTENTION continuations after parsed COLMETADATA (!EOM).
    for case in [
        "late_pkt2_error20",
        "split_error20_then_done_attn",
        "split_error20_stalled_suffix",
        "late_pkt2_error16_control",
        "late_pkt2_binary_row_control",
    ] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let err20 = build_error_token_for_test(20);
        let mut p1_body = if case == "late_pkt2_binary_row_control" {
            build_colmetadata_bigvarbinary_for_test(100)
        } else {
            build_colmetadata_int4_for_test()
        };
        if matches!(
            case,
            "split_error20_then_done_attn" | "split_error20_stalled_suffix"
        ) {
            // Put the first 9 bytes (`0xAA .. class=20`) in packet 1 (!EOM)
            // and withhold the rest until AFTER peer receives ATTENTION!
            p1_body.extend_from_slice(&err20[..9]);
        }
        let mut p1 = tds_tabular_packet(&p1_body);
        p1[1] = 0x00; // !EOM
        let mut h1 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h1);
        server.write_all(&h1).await.unwrap();
        server.write_all(&p1).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        let tok = net
            .receive_token(
                &crate::io::token_stream::ParserContext::None(()),
                None,
                None,
            )
            .await
            .unwrap();
        assert!(matches!(tok, crate::token::tokens::Tokens::ColMetadata(_)));

        let server_task = tokio::spawn(async move {
            let (hdr, payload) = read_peer_frame(&mut server).await;
            assert_eq!(hdr.flags, SmpFlags::Data);
            assert_eq!(payload, crate::test_packet_support::ATTENTION_PACKET);
            match case {
                "late_pkt2_error20" | "late_pkt2_error16_control" => {
                    let class = if case == "late_pkt2_error20" { 20 } else { 16 };
                    let mut p2_body = build_error_token_for_test(class);
                    p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
                    let p2 = tds_tabular_packet(&p2_body);
                    let p3 = tds_tabular_packet(&tds_done_token(0x0020, 0));
                    for (seq, pkt) in [(2u32, p2), (3u32, p3)] {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                    }
                }
                "split_error20_then_done_attn" => {
                    let mut p2_body = err20[9..].to_vec();
                    p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
                    let p2 = tds_tabular_packet(&p2_body);
                    let p3 = tds_tabular_packet(&tds_done_token(0x0020, 0));
                    for (seq, pkt) in [(2u32, p2), (3u32, p3)] {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                    }
                }
                "split_error20_stalled_suffix" => {
                    let tail = &err20[9..];
                    let declared_len = (crate::io::packet_writer::PacketWriter::PACKET_HEADER_SIZE
                        + tail.len()
                        + 20) as u16;
                    let mut partial = vec![
                        PacketType::TabularResult as u8,
                        0x01,
                        (declared_len >> 8) as u8,
                        (declared_len & 0xFF) as u8,
                        0,
                        0,
                        2,
                        0,
                    ];
                    partial.extend_from_slice(tail);
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, partial.len(), 2, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&partial).await.unwrap();
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                "late_pkt2_binary_row_control" => {
                    let mut p2_body = build_row_bigvarbinary_for_test(&err20);
                    p2_body.extend_from_slice(&tds_done_token(0x0000, 0));
                    let p2 = tds_tabular_packet(&p2_body);
                    let p3 = tds_tabular_packet(&tds_done_token(0x0020, 0));
                    for (seq, pkt) in [(2u32, p2), (3u32, p3)] {
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                    }
                }
                _ => unreachable!(),
            }
            server
        });

        let dl = tokio::time::Instant::now() + Duration::from_secs(10);
        let res = tokio::time::timeout(Duration::from_secs(2), net.settle_smp_session(dl))
            .await
            .expect("late/stalled post-ATTENTION fatal error must resolve promptly");
        let expect_fatal = matches!(
            case,
            "late_pkt2_error20" | "split_error20_then_done_attn" | "split_error20_stalled_suffix"
        );
        if expect_fatal {
            assert!(
                matches!(res, Err(Error::ConnectionClosed(_))),
                "{case}: {res:?}"
            );
            assert!(mux.is_dead(), "{case}: must retire mux immediately");
        } else {
            assert!(res.is_ok(), "{case}: {res:?}");
            assert!(!mux.is_dead(), "{case}: control must stay live");
        }
        if case == "split_error20_stalled_suffix" {
            server_task.abort();
        } else {
            let _ = server_task.await.unwrap();
        }
    }

    // Part B (Finding #5): 1-byte progress (`0xAA`) and post-severity dropped `next_row_cursor()`.
    for (split_offset, class) in [(1usize, 20u8), (9, 20), (1, 16), (9, 16)] {
        let case = format!("split_offset={split_offset} class={class}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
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

        let err_tok = build_error_token_for_test(class);
        let err_prefix = err_tok[..split_offset].to_vec();
        let err_suffix = err_tok[split_offset..].to_vec();

        let server_p1 = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await;
            let mut p1_body = build_colmetadata_int4_for_test();
            p1_body.extend_from_slice(&err_prefix);
            let mut p1 = tds_tabular_packet(&p1_body);
            p1[1] = 0x00; // !EOM
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&p1).await.unwrap();
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let mut server = server_p1.await.unwrap();

        // Poll `next_row_cursor()` to consume `0xAA` (or through severity), park, and DROP!
        {
            let fut = client.next_row_cursor();
            tokio::pin!(fut);
            assert!(futures::poll!(&mut fut).is_pending(), "{case}");
        }

        // Now deliver the rest of ERROR + plain DONE_ERROR + FIN in packet 2!
        let mut p2_body = err_suffix;
        p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
        let p2 = tds_tabular_packet(&p2_body);
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, p2.len(), 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&h2).await.unwrap();
        server.write_all(&p2).await.unwrap();
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        mars.checkin_client(client);
        drop(op);
        assert_eq!(mars.is_dead(), class >= 20, "{case}");
    }
}

/// Regression (Round-12 Finding #7): in an all-NULL `NBCROW` (`D2 01`), or
/// after reading the last non-NULL column when all trailing columns are
/// bitmap-NULL (`D2 02`), zero wire bytes remain for the row — `inbound_fatal_scanner`
/// MUST re-arm immediately at cursor positioning / last non-NULL column without
/// requiring the caller to pull the NULL column(s), while a non-NULL `NBCROW`
/// (`D2 00`) carrying `ERROR(20)`-shaped binary bytes stays live.
#[tokio::test]
async fn nbcrow_all_null_and_trailing_null_rearm_scanner_at_wire_row_end() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let colmeta_1_intn: &[u8] = &[
        0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x26, 0x04, 0x01, b'a', 0x00,
    ];
    let colmeta_2_int4_intn: &[u8] = &[
        0x81, 0x02, 0x00, // 2 cols
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x38, 0x01, b'a', 0x00, // col 0: INT4
        0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x26, 0x04, 0x01, b'b',
        0x00, // col 1: nullable INTN
    ];

    for case in [
        "pos_only_sync_all_null_err20",
        "pos_only_async_all_null_err20",
        "pos_only_sync_all_null_err16_control",
        "two_col_after_col0_trailing_null_err20",
        "two_col_after_col0_trailing_null_err16_control",
        "pos_only_non_null_binary_err20_control",
    ] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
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

        let server_task = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await;
            let mut body = Vec::new();
            match case {
                "pos_only_sync_all_null_err20"
                | "pos_only_async_all_null_err20"
                | "pos_only_sync_all_null_err16_control" => {
                    let class = if case.contains("err20") { 20 } else { 16 };
                    body.extend_from_slice(colmeta_1_intn);
                    body.extend_from_slice(&[0xD2, 0x01]); // all-NULL NBCROW
                    body.extend_from_slice(&build_error_token_for_test(class));
                    body.extend_from_slice(&tds_done_token(0x0002, 0));
                }
                "two_col_after_col0_trailing_null_err20"
                | "two_col_after_col0_trailing_null_err16_control" => {
                    let class = if case.contains("err20") { 20 } else { 16 };
                    body.extend_from_slice(colmeta_2_int4_intn);
                    body.extend_from_slice(&[0xD2, 0x02]); // col 0 non-NULL, col 1 NULL
                    body.extend_from_slice(&42i32.to_le_bytes());
                    body.extend_from_slice(&build_error_token_for_test(class));
                    body.extend_from_slice(&tds_done_token(0x0002, 0));
                }
                "pos_only_non_null_binary_err20_control" => {
                    let mut cm = build_colmetadata_bigvarbinary_for_test(100);
                    cm[7] = 0x01; // nullable flag
                    body.extend_from_slice(&cm);
                    let err20 = build_error_token_for_test(20);
                    body.extend_from_slice(&[0xD2, 0x00]); // col 0 NON-NULL!
                    body.extend_from_slice(&(err20.len() as u16).to_le_bytes());
                    body.extend_from_slice(&err20);
                    body.extend_from_slice(&tds_done_token(0x0000, 0));
                }
                _ => unreachable!(),
            }
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server.write_all(&fin).await.unwrap();
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let _server = server_task.await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        match case {
            "pos_only_async_all_null_err20" => {
                assert!(client.next_row_cursor().await.unwrap(), "{case}");
            }
            "pos_only_sync_all_null_err20"
            | "pos_only_sync_all_null_err16_control"
            | "pos_only_non_null_binary_err20_control" => {
                assert_eq!(
                    client.try_next_row_cursor().unwrap(),
                    crate::connection::tds_client::CursorPoll::Ready(true),
                    "{case}"
                );
            }
            "two_col_after_col0_trailing_null_err20"
            | "two_col_after_col0_trailing_null_err16_control" => {
                assert_eq!(
                    client.try_next_row_cursor().unwrap(),
                    crate::connection::tds_client::CursorPoll::Ready(true),
                    "{case}"
                );
                let _ = client.try_read_row_column(0).unwrap(); // do NOT pull col 1!
            }
            _ => unreachable!(),
        }

        mars.checkin_client(client);
        drop(op);
        let expect_fatal = matches!(
            case,
            "pos_only_sync_all_null_err20"
                | "pos_only_async_all_null_err20"
                | "two_col_after_col0_trailing_null_err20"
        );
        assert_eq!(mars.is_dead(), expect_fatal, "{case}");
    }
}

/// Regression (Round-12 Finding #9): consuming `COLMETADATA` + `ERROR(20)` +
/// `DONE_ERROR` completely via raw `net.receive_token` (with NO `FIN`, leaving
/// `SmpSettlement::Clean`) MUST latch fatal severity into `inbound_fatal_scanner`
/// so `checkin_session` retires instead of caching a fatal transport, while
/// `ERROR(16)` caches cleanly.
#[tokio::test]
async fn raw_receive_token_consumed_error20_after_colmetadata_retires_instead_of_caching() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (with_raw_row, class) in [(false, 20u8), (false, 16u8), (true, 20u8), (true, 16u8)] {
        let case = format!("with_raw_row={with_raw_row} class={class}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        // Open a live sibling session to verify `5114057259`: parsing ERROR(20)
        // via raw `net.receive_token` MUST retire the shared mux IMMEDIATELY
        // (blocking sibling sends BEFORE `t3` / BEFORE `checkin_session`!).
        let mut sibling = mars.checkout_session().unwrap();
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let mut body = build_colmetadata_int4_for_test();
        if with_raw_row {
            // Raw-consumed ROW leaves `inbound_fatal_scanner` Inactive, making
            // `note_smp_parsed_token` the sole guard for the following ERROR(20)!
            body.push(0xD1);
            body.extend_from_slice(&7i32.to_le_bytes());
        }
        body.extend_from_slice(&build_error_token_for_test(class));
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        let ctx = crate::io::token_stream::ParserContext::None(());
        let t1 = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(t1, crate::token::tokens::Tokens::ColMetadata(_)));
        if with_raw_row {
            assert!(!mux.is_dead(), "{case}: still live before ERROR token");
            use crate::io::packet_reader::TdsPacketReader;
            assert_eq!(net.read_byte().await.unwrap(), 0xD1, "{case}");
            assert_eq!(net.read_int32().await.unwrap(), 7, "{case}");
            let t2 = net.receive_token(&ctx, None, None).await.unwrap();
            assert!(matches!(t2, crate::token::tokens::Tokens::Error(_)));
        } else {
            // `5114461635`: when `ERROR(20)` sits immediately after `COLMETADATA`
            // (already buffered in `working_buffer`), `rearm_smp_fatal_scanner_at_token_boundary`
            // retires the shared mux IMMEDIATELY on `receive_token(COLMETADATA)`
            // BEFORE any second read or teardown, while `t2`/`t3` stay readable!
            if class >= 20 {
                assert!(
                    mux.is_dead(),
                    "{case}: re-arm after COLMETADATA must retire mux immediately before next read"
                );
                assert!(
                    matches!(sibling.send(&req).await, Err(Error::ConnectionClosed(_))),
                    "{case}: sibling send must fail immediately after COLMETADATA re-arm"
                );
                assert!(
                    matches!(
                        mars.admit_request(None, true, None, None).await,
                        Err(Error::ConnectionClosed(_))
                    ),
                    "{case}: sibling admission must fail immediately after COLMETADATA re-arm"
                );
            } else {
                assert!(
                    !mux.is_dead(),
                    "{case}: class-16 control stays live after COLMETADATA"
                );
            }
            let t2 = net.receive_token(&ctx, None, None).await.unwrap();
            assert!(matches!(t2, crate::token::tokens::Tokens::Error(_)));
        }
        if class >= 20 {
            assert!(
                mux.is_dead(),
                "{case}: raw receive_token(ERROR 20) must retire shared mux IMMEDIATELY before check-in"
            );
            assert!(
                matches!(sibling.send(&req).await, Err(Error::ConnectionClosed(_))),
                "{case}: sibling send must fail immediately before check-in"
            );
        } else {
            assert!(!mux.is_dead(), "{case}: class-16 control stays live");
            sibling.send(&req).await.unwrap();
            let _ = read_peer_frame(&mut server).await;
        }
        let t3 = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(t3, crate::token::tokens::Tokens::Done(_)));

        mars.checkin_session(net);
        drop(sibling);
        if class >= 20 {
            assert!(mars.is_dead(), "{case}: must retire instead of caching");
            assert_eq!(mars.cached_session_count(), 0, "{case}");
        } else {
            assert!(!mars.is_dead(), "{case}: class-16 control stays live");
            assert_eq!(mars.cached_session_count(), 1, "{case}");
        }
    }

    // Also pin `5114461635`'s Branch 2 (`tds_read_buffer.pending_bytes`) and
    // Branch 3 (`smp.pending`) immediate-retirement paths right after `COLMETADATA`!
    for tier in ["pending_bytes", "smp_pending"] {
        for class in [20u8, 16u8] {
            let case = format!("tier={tier} class={class}");
            let (client_stream, mut server) = duplex(16 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            let mut net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let mut sibling = mars.checkout_session().unwrap();
            server.read_exact(&mut syn).await.unwrap();

            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            net.send(&req).await.unwrap();
            let _ = read_peer_frame(&mut server).await;

            let cm = build_colmetadata_int4_for_test();
            let build_info_token = |total_bytes: usize| -> Vec<u8> {
                let body_len = total_bytes - 3;
                let msg_chars = (body_len - 14) / 2;
                assert_eq!(3 + 14 + msg_chars * 2, total_bytes);
                let mut out = Vec::with_capacity(total_bytes);
                out.push(0xAB); // INFO
                out.extend_from_slice(&(body_len as u16).to_le_bytes());
                out.extend_from_slice(&0i32.to_le_bytes()); // number
                out.push(0); // state
                out.push(0); // class
                out.extend_from_slice(&(msg_chars as u16).to_le_bytes());
                for _ in 0..msg_chars {
                    out.extend_from_slice(&(b'x' as u16).to_le_bytes());
                }
                out.push(0); // server_name len
                out.push(0); // proc_name len
                out.extend_from_slice(&1i32.to_le_bytes()); // line_number
                out
            };
            let mut coalesced = Vec::new();
            if tier == "smp_pending" {
                // Two 4096 B !EOM packets (P1a + P1b = 8192 B = exact `working_buffer`
                // capacity) so P2 sits strictly in `smp.pending` with `pending_bytes == 0`.
                // `build_info_token` needs odd `total_bytes`, so pad P1a with 1 byte? No:
                // 4096 - 8 = 4088 is even, so put a 13 B `DONE(MORE)` + 4075 B `INFO` = 4088 B!
                let mut p1a_body = tds_done_token(0x0001, 0).to_vec();
                p1a_body.extend_from_slice(&build_info_token(4096 - 8 - p1a_body.len()));
                let mut p1a = tds_tabular_packet(&p1a_body);
                assert_eq!(p1a.len(), 4096);
                p1a[1] = 0x00; // !EOM
                coalesced.extend_from_slice(&p1a);

                let mut p1b_body = build_info_token(4096 - 8 - cm.len());
                p1b_body.extend_from_slice(&cm);
                let mut p1b = tds_tabular_packet(&p1b_body);
                assert_eq!(p1b.len(), 4096);
                p1b[1] = 0x00; // !EOM
                coalesced.extend_from_slice(&p1b);
            } else {
                let mut p1 = tds_tabular_packet(&cm);
                p1[1] = 0x00; // !EOM
                coalesced.extend_from_slice(&p1);
            }

            let mut p2_body = build_error_token_for_test(class);
            p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
            let p2 = tds_tabular_packet(&p2_body);
            coalesced.extend_from_slice(&p2);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, coalesced.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&coalesced).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");

            let ctx = crate::io::token_stream::ParserContext::None(());
            if tier == "smp_pending" {
                let t_done = net.receive_token(&ctx, None, None).await.unwrap();
                assert!(
                    matches!(t_done, crate::token::tokens::Tokens::Done(_)),
                    "{case}"
                );
                let t0a = net.receive_token(&ctx, None, None).await.unwrap();
                assert!(
                    matches!(t0a, crate::token::tokens::Tokens::Info(_)),
                    "{case}"
                );
                let t0b = net.receive_token(&ctx, None, None).await.unwrap();
                assert!(
                    matches!(t0b, crate::token::tokens::Tokens::Info(_)),
                    "{case}"
                );
            }
            let t1 = net.receive_token(&ctx, None, None).await.unwrap();
            assert!(
                matches!(t1, crate::token::tokens::Tokens::ColMetadata(_)),
                "{case}"
            );
            if class >= 20 {
                assert!(
                    mux.is_dead(),
                    "{case}: {tier} re-arm after COLMETADATA must retire mux immediately"
                );
                assert!(
                    matches!(sibling.send(&req).await, Err(Error::ConnectionClosed(_))),
                    "{case}: sibling send must fail immediately"
                );
                assert!(
                    matches!(
                        mars.admit_request(None, true, None, None).await,
                        Err(Error::ConnectionClosed(_))
                    ),
                    "{case}: sibling admission must fail immediately"
                );
            } else {
                assert!(!mux.is_dead(), "{case}: class-16 control stays live");
                sibling.send(&req).await.unwrap();
                let _ = read_peer_frame(&mut server).await;
            }
            let t2 = net.receive_token(&ctx, None, None).await.unwrap();
            assert!(
                matches!(t2, crate::token::tokens::Tokens::Error(_)),
                "{case}"
            );
            let t3 = net.receive_token(&ctx, None, None).await.unwrap();
            assert!(
                matches!(t3, crate::token::tokens::Tokens::Done(_)),
                "{case}"
            );
            mars.checkin_session(net);
            drop(sibling);
            assert_eq!(mars.is_dead(), class >= 20, "{case}");
        }
    }
}

/// Regression (`5113762914`): `SmpDriver::poll_loop` and `SmpDriver::drop` MUST
/// publish a callback-free stop gate (`request_abort()`) *before* calling
/// `io.stream.abort()`, so a concurrent `try_prepare_reset(false)` during a
/// paused `stream.abort()` observes `mux.is_dead() == true`, refuses to wipe
/// the active transaction, and ensures `BrokenUnrecoverable` (never `BrokenIdle`).
#[test]
fn try_prepare_reset_during_paused_driver_stream_abort_preserves_broken_unrecoverable() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct EofAndPauseAbortStream {
        deliver_eof: Arc<std::sync::atomic::AtomicBool>,
        read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        hit_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        rel_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }
    impl AsyncRead for EofAndPauseAbortStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.deliver_eof.load(std::sync::atomic::Ordering::Acquire) {
                Poll::Ready(Ok(()))
            } else {
                *self.read_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
    impl AsyncWrite for EofAndPauseAbortStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for EofAndPauseAbortStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
        fn abort(&mut self) {
            if let Some(tx) = self.hit_tx.lock().unwrap().take() {
                tx.send(()).unwrap();
            }
            if let Some(rx) = self.rel_rx.lock().unwrap().take() {
                rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        }
    }

    for path in ["poll_loop_eof", "driver_drop"] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let deliver_eof = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let (mux, mars) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(EofAndPauseAbortStream {
                    deliver_eof: Arc::clone(&deliver_eof),
                    read_waker: Arc::clone(&read_waker),
                    hit_tx: std::sync::Mutex::new(Some(hit_tx)),
                    rel_rx: std::sync::Mutex::new(Some(rel_rx)),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
                .unwrap();
            (mux, mars)
        });

        let mut rt = Some(rt);
        let dropper = if path == "poll_loop_eof" {
            // Wait for `SmpDriver::poll_loop` to register its read waker, then
            // trigger EOF directly inside `SmpDriver::poll_loop`!
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let waker = loop {
                if let Some(w) = read_waker.lock().unwrap().take() {
                    break w;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            };
            deliver_eof.store(true, std::sync::atomic::Ordering::Release);
            waker.wake();
            None
        } else {
            let rt_drop = rt.take().unwrap();
            Some(std::thread::spawn(move || drop(rt_drop)))
        };

        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("driver must pause inside stream.abort()");

        // While paused inside `stream.abort()`, `try_prepare_reset(false)` MUST
        // observe the stop gate and fail without wiping `txn_state`!
        let err = mars.try_prepare_reset(false).unwrap_err();
        assert!(matches!(err, Error::ConnectionClosed(_)), "{path}: {err:?}");
        assert_eq!(
            mars.txn_state.lock().unwrap().descriptor(),
            0x55AA,
            "{path}"
        );

        rel_tx.send(()).unwrap();
        if let Some(d) = dropper {
            d.join().unwrap();
        } else {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !mars.is_dead() && !mars.awaits_recovery() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            drop(rt.take());
        }
        drop(mux);
        assert!(
            mars.is_dead() && !mars.awaits_recovery(),
            "{path}: active txn at stream.abort() must publish BrokenUnrecoverable, never BrokenIdle"
        );
    }
}

/// Regression (Round-13 Finding #1): on a write-delimiting stream with 2 open
/// SIDs, starting graceful shutdown, pausing FIN A's flush, and running
/// `mux.abort()` MUST prevent FIN B from being stamped/written and MUST prevent
/// `poll_shutdown` from ever being called!
#[test]
fn graceful_fin_fanout_mid_turn_abort_writes_zero_second_fin_and_skips_shutdown() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    type FlushHook = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
    struct FinFanoutStream {
        fins_written: Arc<AtomicUsize>,
        shutdown_called: Arc<AtomicBool>,
        syns_flushed: AtomicUsize,
        two_syns_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        pause_fin_a_flush: Arc<std::sync::Mutex<Option<FlushHook>>>,
        in_fin_a: AtomicBool,
    }
    impl AsyncRead for FinFanoutStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for FinFanoutStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if let Ok(raw) =
                <[u8; SMP_HEADER_SIZE]>::try_from(&buf[..buf.len().min(SMP_HEADER_SIZE)])
                && let Ok(hdr) = SmpHeader::decode(&raw)
                && hdr.flags == SmpFlags::Fin
            {
                let n = self.fins_written.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 1 {
                    self.in_fin_a.store(true, Ordering::SeqCst);
                }
            }
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.in_fin_a.swap(false, Ordering::SeqCst) {
                if let Some((hit_tx, rel_rx)) = self.pause_fin_a_flush.lock().unwrap().take() {
                    hit_tx.send(()).unwrap();
                    rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            } else if self.syns_flushed.fetch_add(1, Ordering::SeqCst) + 1 == 2
                && let Some(tx) = self.two_syns_tx.lock().unwrap().take()
            {
                let _ = tx.send(());
            }
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            self.shutdown_called.store(true, Ordering::SeqCst);
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for FinFanoutStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            true
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let fins_written = Arc::new(AtomicUsize::new(0));
    let shutdown_called = Arc::new(AtomicBool::new(false));
    let (syns_tx, syns_rx) = std::sync::mpsc::channel();
    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
    let (rel_tx, rel_rx) = std::sync::mpsc::channel();
    let (mux, _s1, _s2, shutdown_task) = rt.block_on(async {
        let mux = SmpMultiplexer::start(
            Box::new(FinFanoutStream {
                fins_written: Arc::clone(&fins_written),
                shutdown_called: Arc::clone(&shutdown_called),
                syns_flushed: AtomicUsize::new(0),
                two_syns_tx: std::sync::Mutex::new(Some(syns_tx)),
                pause_fin_a_flush: Arc::new(std::sync::Mutex::new(Some((hit_tx, rel_rx)))),
                in_fin_a: AtomicBool::new(false),
            }),
            INITIAL_SMP_WINDOW,
        );
        let s1 = mux.open_session().unwrap();
        let s2 = mux.open_session().unwrap();
        syns_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mux_c = Arc::clone(&mux);
        let shutdown_task = tokio::spawn(async move { mux_c.shutdown(true).await });
        (mux, s1, s2, shutdown_task)
    });

    hit_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("FIN A must pause in poll_flush");
    // Abort concurrently while driver owns the cell inside FIN A's flush!
    mux.abort();
    rel_tx.send(()).unwrap();

    let res = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), shutdown_task).await })
        .unwrap()
        .unwrap();
    assert!(
        matches!(res, Err(Error::ConnectionClosed(_))),
        "graceful shutdown aborted mid-FIN-fanout must fail: {res:?}"
    );
    assert_eq!(
        fins_written.load(Ordering::SeqCst),
        1,
        "ZERO FIN B bytes may be stamped or written after mid-turn abort"
    );
    assert!(
        !shutdown_called.load(Ordering::SeqCst),
        "poll_shutdown must NOT be called after mid-turn abort"
    );
    drop(mux);
    drop(rt);
}

/// Regression (Round-13 Finding #2): on a write-delimiting stream, if `mux.abort()`
/// completes after `poll_writes` dequeued Frame B and while `stamp_cmd` is about
/// to acquire `entry.core`, Frame B MUST NOT be stamped (no sequence advance),
/// MUST write zero bytes, and MUST fail with `ConnectionClosed`!
#[test]
fn stamp_under_core_lock_mid_turn_abort_writes_zero_bytes_and_never_advances_seq() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct DelimitedTrackStream {
        syn_flushed_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        bytes_written: Arc<AtomicUsize>,
        saw_frame_b: Arc<AtomicBool>,
    }
    impl AsyncRead for DelimitedTrackStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for DelimitedTrackStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if buf.windows(7).any(|w| w == b"frame-B") {
                self.saw_frame_b.store(true, Ordering::SeqCst);
            }
            self.bytes_written.fetch_add(buf.len(), Ordering::SeqCst);
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if let Some(tx) = self.syn_flushed_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for DelimitedTrackStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            true
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let bytes_written = Arc::new(AtomicUsize::new(0));
    let saw_frame_b = Arc::new(AtomicBool::new(false));
    let (syn_tx, syn_rx) = std::sync::mpsc::channel();
    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
    let (rel_tx, rel_rx) = std::sync::mpsc::channel();
    let (mux, session, task_b) = rt.block_on(async {
        let mux = SmpMultiplexer::start(
            Box::new(DelimitedTrackStream {
                syn_flushed_tx: std::sync::Mutex::new(Some(syn_tx)),
                bytes_written: Arc::clone(&bytes_written),
                saw_frame_b: Arc::clone(&saw_frame_b),
            }),
            INITIAL_SMP_WINDOW,
        );
        let session = Arc::new(mux.open_session().unwrap());
        syn_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let cell = mux.read_cell().unwrap();
        cell.set_before_stamp_cmd_core_lock(move || {
            hit_tx.send(()).unwrap();
            rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let s_b = Arc::clone(&session);
        let task_b = tokio::spawn(async move {
            s_b.send_data_with_hook(b"frame-B", None, None, true, false, || {})
                .await
        });
        (mux, session, task_b)
    });

    hit_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("driver must dequeue Frame B and pause right before entry.core.lock()");
    let written_before = bytes_written.load(Ordering::SeqCst);
    // Complete `mux.abort()` while driver holds the cell inside `stamp_cmd`!
    mux.abort();
    rel_tx.send(()).unwrap();

    let res = rt
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), task_b).await })
        .unwrap()
        .unwrap();
    assert!(matches!(res, Err(Error::ConnectionClosed(_))), "{res:?}");
    assert!(!saw_frame_b.load(Ordering::SeqCst));
    assert_eq!(bytes_written.load(Ordering::SeqCst), written_before);
    assert_eq!(
        session.seq_num_for_send(),
        0,
        "aborted DATA frame must NOT advance session sequence number"
    );
    drop(mux);
    drop(rt);
}

/// Regression (Round-13 Findings #3, #9, #11): unified `stage_fatal_failure`
/// stop gate (A) blocks `try_prepare_reset(false)` and active-token drop on
/// `current_thread` immediately after inline EOF before the driver runs,
/// (B) preserves the exact original `Io(ConnectionReset)` error during and after
/// paused `stream.abort()` even against a concurrent `mux.abort()`, and
/// (C) protects `Terminal::ShutDown` errors across the post-unlock window!
#[test]
fn staged_fatal_stop_gate_preserves_original_error_and_blocks_reset_across_inline_eof_stream_abort_and_shutdown()
 {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    // Leg A1 (#3): inline EOF on `current_thread` with active txn, NO yield before `try_prepare_reset(false)`.
    for with_active_txn in [true, false] {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux) = rt.block_on(async {
            let (mars, server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            if with_active_txn {
                mars.txn_state
                    .lock()
                    .unwrap()
                    .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
                    .unwrap();
            }
            drop(server);
            // Inline EOF records `io.fatal` + `stage_fatal_failure` BEFORE driver runs!
            assert_eq!(
                mux.probe_arrived(),
                crate::connection::transport::smp::ReuseProbe::Stopped
            );
            // WITHOUT yielding to the driver, attempt `try_prepare_reset(false)`!
            let res = mars.try_prepare_reset(false);
            assert!(
                matches!(res, Err(Error::ConnectionClosed(_))),
                "with_active_txn={with_active_txn}: reset must fail while inline failure is pending: {res:?}"
            );
            if with_active_txn {
                assert_eq!(mars.txn_state.lock().unwrap().descriptor(), 0x55AA);
            }
            // Now let the driver run and publish `io.fatal`.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !mars.is_dead() && !mars.awaits_recovery() {
                assert!(std::time::Instant::now() < deadline);
                tokio::task::yield_now().await;
            }
            (mars, mux)
        });
        drop(rt);
        drop(mux);
        if with_active_txn {
            assert!(mars.is_dead() && !mars.awaits_recovery());
        } else {
            assert!(!mars.is_dead() && mars.awaits_recovery());
        }
    }

    // Leg A2 (#3): active admitted op dropped after inline EOF BEFORE driver poll -> `BrokenUnrecoverable`.
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux) = rt.block_on(async {
            let (mars, server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            drop(server);
            assert_eq!(
                mux.probe_arrived(),
                crate::connection::transport::smp::ReuseProbe::Stopped
            );
            // Drop active token WITHOUT yielding to driver!
            drop(op);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !mars.is_dead() && !mars.awaits_recovery() {
                assert!(std::time::Instant::now() < deadline);
                tokio::task::yield_now().await;
            }
            (mars, mux)
        });
        drop(rt);
        drop(mux);
        assert!(
            mars.is_dead() && !mars.awaits_recovery(),
            "active op dropped after inline EOF before driver poll must settle BrokenUnrecoverable"
        );
    }

    // Leg B (#9): `Err(ConnectionReset)` preserves original `Io(ConnectionReset)`
    // during AND after paused `stream.abort()`, even when `mux.abort()` races!
    {
        struct ResetAndPauseAbortStream {
            trigger: Arc<AtomicBool>,
            waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
            hit_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            rel_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }
        impl AsyncRead for ResetAndPauseAbortStream {
            fn poll_read(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                if self.trigger.load(Ordering::Acquire) {
                    Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "peer reset",
                    )))
                } else {
                    *self.waker.lock().unwrap() = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }
        impl AsyncWrite for ResetAndPauseAbortStream {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        impl Stream for ResetAndPauseAbortStream {
            fn tls_handshake_starting(&mut self) {}
            fn tls_handshake_completed(&mut self) {}
            fn delimits_writes(&self) -> bool {
                false
            }
            fn abort(&mut self) {
                if let Some(tx) = self.hit_tx.lock().unwrap().take() {
                    tx.send(()).unwrap();
                }
                if let Some(rx) = self.rel_rx.lock().unwrap().take() {
                    rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let trigger = Arc::new(AtomicBool::new(false));
        let waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let (mux, session) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(ResetAndPauseAbortStream {
                    trigger: Arc::clone(&trigger),
                    waker: Arc::clone(&waker),
                    hit_tx: std::sync::Mutex::new(Some(hit_tx)),
                    rel_rx: std::sync::Mutex::new(Some(rel_rx)),
                }),
                INITIAL_SMP_WINDOW,
            );
            let session = mux.open_session().unwrap();
            (mux, session)
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let w = loop {
            if let Some(w) = waker.lock().unwrap().take() {
                break w;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        };
        trigger.store(true, Ordering::Release);
        w.wake();
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // During paused `stream.abort()`: concurrent `mux.abort()` MUST NOT
        // overwrite `ConnectionReset`, AND an empty-queue session read MUST see
        // `Error::Io(ConnectionReset)` right now!
        mux.abort();
        let during_err = rt
            .block_on(session.recv_data())
            .expect_err("read during paused stream.abort must fail");
        assert!(
            matches!(&during_err, Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset),
            "during paused stream.abort must preserve Io(ConnectionReset), got {during_err:?}"
        );
        rel_tx.send(()).unwrap();
        // Wait until `SmpDriver` has actually exited and dropped its strong cell!
        let exit_dl = std::time::Instant::now() + Duration::from_secs(5);
        while mux.read_cell().is_some() {
            assert!(
                std::time::Instant::now() < exit_dl,
                "SmpDriver must exit after stream.abort() resumes"
            );
            std::thread::yield_now();
        }
        let after_err = rt
            .block_on(session.recv_data())
            .expect_err("read after stream.abort must fail");
        assert!(
            matches!(&after_err, Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset),
            "after stream.abort must preserve Io(ConnectionReset), got {after_err:?}"
        );
        drop(mux);
        drop(rt);
    }

    // Leg C (#11): failing `poll_shutdown` (`Terminal::ShutDown`) with empty RX +
    // active txn + post-unlock pause BEFORE `publish` MUST still block `try_prepare_reset(false)`!
    {
        struct FailShutdownStream {
            hit_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
            rel_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }
        impl AsyncRead for FailShutdownStream {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }
        }
        impl AsyncWrite for FailShutdownStream {
            fn poll_write(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                // Arm `after_io_guard_unlock` on the driver's OWN thread so it
                // pauses right after `drop(io)` and strictly BEFORE `self.publish(terminal)`!
                if let (Some(htx), Some(rrx)) = (
                    self.hit_tx.lock().unwrap().take(),
                    self.rel_rx.lock().unwrap().take(),
                ) {
                    crate::connection::transport::smp::set_after_io_guard_unlock(move || {
                        htx.send(()).unwrap();
                        rrx.recv_timeout(Duration::from_secs(5)).unwrap();
                    });
                }
                Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "shutdown err",
                )))
            }
        }
        impl Stream for FailShutdownStream {
            fn tls_handshake_starting(&mut self) {}
            fn tls_handshake_completed(&mut self) {}
            fn delimits_writes(&self) -> bool {
                false
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let (mux, mars, sd_task) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(FailShutdownStream {
                    hit_tx: std::sync::Mutex::new(Some(hit_tx)),
                    rel_rx: std::sync::Mutex::new(Some(rel_rx)),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
                .unwrap();
            let mux_c = Arc::clone(&mux);
            let sd_task = tokio::spawn(async move { mux_c.shutdown(true).await });
            (mux, mars, sd_task)
        });
        hit_rx.recv_timeout(Duration::from_secs(5)).expect(
            "driver must pause right after cell unlock and before Terminal::ShutDown publish",
        );
        let err = mars.try_prepare_reset(false).unwrap_err();
        assert!(
            matches!(err, Error::ConnectionClosed(_)),
            "Terminal::ShutDown pre-unlock stop gate must block try_prepare_reset(false): {err:?}"
        );
        assert_eq!(mars.txn_state.lock().unwrap().descriptor(), 0x55AA);
        rel_tx.send(()).unwrap();
        let sd_res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), sd_task).await })
            .expect("shutdown task must complete promptly")
            .expect("shutdown task must not panic");
        assert!(
            matches!(&sd_res, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::BrokenPipe),
            "failing poll_shutdown must propagate BrokenPipe, got {sd_res:?}"
        );
        assert!(
            mars.is_dead() && !mars.awaits_recovery(),
            "active txn during Terminal::ShutDown must publish BrokenUnrecoverable, never BrokenIdle"
        );
        drop(mux);
        drop(rt);
    }
}

/// Regression (Round-13 Findings #5 & #10):
/// - Leg A (#5): cross-thread `mux.abort()` during `after_cache_push_for_test`
///   for a dirty incoming entry MUST settle `BrokenUnrecoverable` (never
///   `BrokenIdle && session_recovery_disabled()`), and calling
///   `invalidate_skipped_response()` on an already-`BrokenIdle` connection MUST
///   upgrade it to `BrokenUnrecoverable`.
/// - Leg B (#10): dirty grown-session eviction with an active txn (`0x55AA`)
///   carrying nonfatal `ENVCHANGE(rollback) + DONE` (no `io.rx` prefix, no
///   fatal error) MUST retire under `lifecycle` BEFORE `after_cache_push_for_test`,
///   so a pre-admitted sibling's `build_admitted_client` fails immediately
///   instead of checking out the newly cached entry with a stale txn!
#[tokio::test(start_paused = true)]
async fn dirty_cache_push_reconciles_under_lifecycle_for_cross_thread_abort_and_active_txn_eviction()
 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Leg A1 (#5): cross-thread `mux.abort()` during `after_cache_push_for_test`.
    {
        let (mars, mut server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let (pre_hit_tx, pre_hit_rx) = std::sync::mpsc::channel();
        let (pre_rel_tx, pre_rel_rx) = std::sync::mpsc::channel();
        let (after_hit_tx, after_hit_rx) = std::sync::mpsc::channel();
        let (after_rel_tx, after_rel_rx) = std::sync::mpsc::channel();
        *mars.before_session_cache_lock_for_test.lock().unwrap() = Some(Box::new(move || {
            pre_hit_tx.send(()).unwrap();
            pre_rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        *mars.after_cache_push_for_test.lock().unwrap() = Some(Box::new(move || {
            after_hit_tx.send(()).unwrap();
            after_rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }));

        let mars_c = Arc::clone(&mars);
        let worker = std::thread::spawn(move || mars_c.checkin_session(net));
        loop {
            match pre_hit_rx.try_recv() {
                Ok(()) => break,
                Err(std::sync::mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => panic!("missed pre hook"),
            }
        }
        let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        assert!(mux.see_arrived().await);
        pre_rel_tx.send(()).unwrap();

        loop {
            match after_hit_rx.try_recv() {
                Ok(()) => break,
                Err(std::sync::mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => panic!("missed after hook"),
            }
        }
        // Cross-thread abort while paused between `lifecycle` unlock and drop!
        mux.abort();
        after_rel_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(
            mars.is_dead() && !mars.awaits_recovery() && mars.session_recovery_disabled(),
            "cross-thread abort during after_cache_push must settle BrokenUnrecoverable, never BrokenIdle + recovery disabled"
        );
    }

    // Leg A2 (#5): direct `invalidate_skipped_response` on `BrokenIdle` upgrades to `BrokenUnrecoverable`.
    {
        let (mars, server) = recoverable_mars();
        drop(server);
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        while !mars.awaits_recovery() {
            tokio::task::yield_now().await;
        }
        assert!(!mars.is_dead() && mars.awaits_recovery() && !mars.session_recovery_disabled());
        mars.invalidate_skipped_response();
        assert!(mars.is_dead() && !mars.awaits_recovery() && mars.session_recovery_disabled());
        drop(mux);
    }

    // Leg B (#10): dirty grown-session eviction with active txn retires UNDER `lifecycle`!
    {
        let (mux, mars, mut server) = growing_mars(1024);
        let ungrown: Vec<_> = (0..DEFAULT_MARS_SESSION_CACHE_CAPACITY)
            .map(|_| mux.open_session().unwrap())
            .collect();
        let oldest_sid = ungrown[0].sid();
        let grown = mux.open_session().unwrap();
        retrieve_fast(&mut server, &grown, 1, 64).await;
        assert!(grown.granted_growth() > 0);
        for s in ungrown {
            mars.checkin_session(NetworkTransport::from_smp_session(s, &test_template()));
        }
        // Set an active transaction and pre-admit a sibling BEFORE dirty eviction!
        mars.txn_state
            .lock()
            .unwrap()
            .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
            .unwrap();
        let preadmitted = mars.admit_request(None, true, None, None).await.unwrap();

        // Queue a COMPLETE nonfatal rollback reply on `oldest_sid` (no `io.rx` prefix, no fatal!).
        let mut rollback_body = vec![0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08];
        rollback_body.extend_from_slice(&0x55AAu64.to_le_bytes());
        rollback_body.extend_from_slice(&tds_done_token(0x0000, 0));
        let pkt = tds_tabular_packet(&rollback_body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(oldest_sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        assert!(mux.see_arrived().await);

        // Leg B2 (Round-14 Finding #1 + Round-15 Finding #13.1): hold
        // `shared_recovery` and signal strictly AFTER `push` installed `grown_sid`
        // into `session_cache` (via `before_reconcile_rejected_for_test`) so
        // `session_cache` is provably populated with `grown_sid` while `lifecycle`
        // is held and `finish_cache_push` parks on `shared_recovery`!
        let grown_sid = grown.sid();
        let rec_hold = mars.shared_recovery.lock().unwrap();
        let (reconcile_tx, reconcile_rx) = std::sync::mpsc::channel();
        *mars.before_reconcile_rejected_for_test.lock().unwrap() = Some(Box::new(move || {
            reconcile_tx.send(()).unwrap();
        }));
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *mars.after_cache_push_for_test.lock().unwrap() = Some(Box::new(move || {
            hit_tx.send(()).unwrap();
            rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }));

        let mars_c = Arc::clone(&mars);
        let net_grown = NetworkTransport::from_smp_session(grown, &test_template());
        let worker = std::thread::spawn(move || mars_c.checkin_session(net_grown));
        reconcile_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker must finish installing grown_sid and enter reconciliation");
        // Verify `grown_sid` is visibly installed in `session_cache` right now
        // while `worker` holds `lifecycle` and waits on `shared_recovery`!
        {
            let cache_snap = mars.session_cache.lock().unwrap();
            assert_eq!(cache_snap.len(), DEFAULT_MARS_SESSION_CACHE_CAPACITY);
            assert!(
                cache_snap.iter_sids_for_test().any(|s| s == grown_sid),
                "grown_sid {grown_sid} must be installed in session_cache before reconciliation"
            );
        }
        // Launch pre-admitted sibling checkout WHILE `finish_cache_push` is
        // parked on `shared_recovery` inside `lifecycle`!
        let (sib_started_tx, sib_started_rx) = std::sync::mpsc::channel();
        let (sib_done_tx, sib_done_rx) = std::sync::mpsc::channel();
        let mars_sib = Arc::clone(&mars);
        let preadmitted_sib = preadmitted;
        let sib_worker = std::thread::spawn(move || {
            sib_started_tx.send(()).unwrap();
            let res = mars_sib.build_admitted_client(&preadmitted_sib);
            let _ = sib_done_tx.send(res.map(|_| ()));
            drop(preadmitted_sib);
        });
        // Wait deterministically until `sib_worker` is actually parked on
        // `mars.lifecycle.lock()` while `shared_recovery` is still held!
        sib_started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let wait_dl = std::time::Instant::now() + Duration::from_secs(5);
        while mars.lifecycle.waiting_count_for_test() < 1 {
            assert!(
                matches!(
                    sib_done_rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                ),
                "pre-admitted sibling checkout must NOT succeed before lifecycle reconciliation finishes"
            );
            assert!(
                std::time::Instant::now() < wait_dl,
                "pre-admitted sibling checkout must block on lifecycle while dirty eviction is reconciling"
            );
            std::thread::yield_now();
        }
        assert!(
            matches!(
                sib_done_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ),
            "pre-admitted sibling checkout must stay blocked while lifecycle is held"
        );
        drop(rec_hold);

        loop {
            match hit_rx.try_recv() {
                Ok(()) => break,
                Err(std::sync::mpsc::TryRecvError::Empty) => tokio::task::yield_now().await,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => panic!("missed eviction hook"),
            }
        }
        assert!(
            mars.is_dead() && mux.is_dead(),
            "dirty eviction with active txn must retire UNDER lifecycle"
        );
        assert_eq!(mars.cached_session_count(), 0);
        let sib_res = sib_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("serialized pre-admitted sibling checkout must complete once lifecycle drops");
        assert!(
            matches!(sib_res, Err(Error::ConnectionClosed(_))),
            "pre-admitted sibling must fail with ConnectionClosed instead of popping newly cached entry carrying stale txn: {sib_res:?}"
        );
        rel_tx.send(()).unwrap();
        worker.join().unwrap();
        sib_worker.join().unwrap();
    }
}

/// Regression (Round-13 Findings #6 & #12):
/// - Leg A (#6): bare idle transport checked in AFTER `driver_ended` drops its
///   `SmpReadCell` (`Weak::upgrade() == None`) MUST preserve `BrokenIdle` and
///   `!session_recovery_disabled()` on empty EOF, while partial-frame EOF MUST
///   settle `BrokenUnrecoverable`.
/// - Leg B (#12): clean bare child (`build_session_client(None)`) checked in or
///   dropped right after `mux.abort()` MUST preserve `BrokenIdle` and
///   `!session_recovery_disabled()`, while a child holding unread `DATA` MUST
///   settle `BrokenUnrecoverable`.
#[tokio::test]
async fn clean_physical_death_after_driver_exit_and_on_bare_child_preserves_broken_idle() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Leg A (#6): bare transport checked in AFTER `driver_ended`!
    for with_partial_eof in [false, true] {
        let (mars, mut server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        if with_partial_eof {
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, 21, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut hdr);
            server.write_all(&hdr[..8]).await.unwrap();
        }
        drop(server);
        // Wait for `SmpDriver` to fully exit and drop its `Arc<SmpReadCell>`!
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while mux.read_cell().is_some() {
            assert!(std::time::Instant::now() < deadline);
            tokio::task::yield_now().await;
        }
        mars.checkin_session(net);
        if with_partial_eof {
            assert!(mars.is_dead() && !mars.awaits_recovery());
        } else {
            assert!(
                !mars.is_dead() && mars.awaits_recovery() && !mars.session_recovery_disabled(),
                "empty EOF after driver_ended must preserve BrokenIdle + session recovery"
            );
        }
    }

    // Leg B (#12): clean bare child (`build_session_client(None)`) vs dirty child!
    for (exit_kind, dirty) in [
        ("checkin", false),
        ("drop", false),
        ("checkin", true),
        ("drop", true),
    ] {
        let case = format!("exit={exit_kind} dirty={dirty}");
        let (mars, mut server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let child = mars.build_session_client(None).unwrap();
        let sid = child
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        if dirty {
            let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");
        }
        mux.abort();
        if exit_kind == "checkin" {
            mars.checkin_client(child);
        } else {
            drop(child);
        }
        if dirty {
            assert!(
                mars.is_dead() && !mars.awaits_recovery() && mars.session_recovery_disabled(),
                "{case}: dirty child must retire BrokenUnrecoverable"
            );
        } else {
            assert!(
                !mars.is_dead() && mars.awaits_recovery() && !mars.session_recovery_disabled(),
                "{case}: clean bare child after physical death must preserve BrokenIdle + recovery"
            );
        }
    }
}

/// Regression (Round-13 Finding #7): on an attached armed-but-unsent reset
/// carrier child, consuming `COLMETADATA` via the network reader MUST mirror
/// the re-armed `inbound_fatal_scanner` into `carrier_disposition` so a
/// reverse-order `op`-before-`child` drop retires the shared connection and
/// fails a waiting sibling *before* `child` is dropped (both same-packet and
/// split `recv_queue` continuations), while a class-16 control stays live.
#[tokio::test]
async fn reverse_drop_after_colmetadata_mirrors_fatal_rearm_to_carrier_disposition() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (split_queue, class) in [(false, 20u8), (true, 20u8), (false, 16u8), (true, 16u8)] {
        let case = format!("split_queue={split_queue} class={class}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        mars.try_prepare_reset(false).unwrap();
        let op = mars.admit_request(None, true, None, None).await.unwrap();
        let mut child = mars.build_admitted_client(&op).unwrap();
        let sid = child
            .transport
            .as_network()
            .unwrap()
            .smp_session_for_test()
            .sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let err_tok = build_error_token_for_test(class);
        if split_queue {
            // Packet 1 (!EOM): COLMETADATA + first 4 bytes of ERROR;
            // Packet 2 (EOM) + FIN: remaining bytes of ERROR + DONE_ERROR (still in recv_queue!).
            let mut p1_body = build_colmetadata_int4_for_test();
            p1_body.extend_from_slice(&err_tok[..4]);
            let mut p1 = tds_tabular_packet(&p1_body);
            p1[1] = 0x00;
            let mut h1 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h1);
            server.write_all(&h1).await.unwrap();
            server.write_all(&p1).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");
        } else {
            // Packet 1 (!EOM): COLMETADATA only, so `receive_token(COLMETADATA)`
            // re-arms + mirrors while mux stays LIVE, then P2 + FIN lands in
            // `recv_queue` and ONLY `drop(op)`'s reverse-drop check retires it!
            let mut p1 = tds_tabular_packet(&build_colmetadata_int4_for_test());
            p1[1] = 0x00;
            let mut h1 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h1);
            server.write_all(&h1).await.unwrap();
            server.write_all(&p1).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");
        }

        // Parse ONLY COLMETADATA via raw network reader (re-arming + mirroring!).
        let ctx = crate::io::token_stream::ParserContext::None(());
        let tok = child
            .transport
            .as_network_mut()
            .unwrap()
            .receive_token(&ctx, None, None)
            .await
            .unwrap();
        assert!(matches!(tok, crate::token::tokens::Tokens::ColMetadata(_)));
        assert!(
            !mux.is_dead(),
            "{case}: mux must stay live before P2 arrives"
        );

        // Deliver packet 2 + FIN into `session.recv_queue` WITHOUT reading it!
        let mut p2_body = if split_queue {
            err_tok[4..].to_vec()
        } else {
            err_tok.clone()
        };
        p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
        let p2 = tds_tabular_packet(&p2_body);
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, p2.len(), 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&h2).await.unwrap();
        server.write_all(&p2).await.unwrap();
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");
        assert!(
            !mux.is_dead(),
            "{case}: mux must stay live until reverse drop(op) inspects recv_queue"
        );

        // Park a waiting sibling deterministically on the reset gate (`Pending`),
        // then drop `op` BEFORE `child`!
        let sib_fut = mars.admit_request(None, true, None, None);
        tokio::pin!(sib_fut);
        assert!(
            futures::poll!(&mut sib_fut).is_pending(),
            "{case}: sibling must be parked on ResetPhase::InFlight before reverse drop"
        );

        drop(op); // Reverse-order drop: `child` is STILL ALIVE!
        let sib_res = tokio::time::timeout(Duration::from_secs(2), sib_fut)
            .await
            .expect("waiting sibling must resolve promptly");
        if class >= 20 {
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{case}: waiting sibling must fail BEFORE child drop"
            );
            assert!(
                mars.is_dead(),
                "{case}: mux/mars must retire BEFORE child drop"
            );
        } else {
            assert!(
                sib_res.is_ok(),
                "{case}: class-16 control must re-arm and admit sibling"
            );
            assert!(!mars.is_dead(), "{case}");
        }
        drop(child);
    }
}

/// Regression (Round-14 Finding #2 / `5112584221`): one coalesced SMP `DATA`
/// carrying `P1 (!EOM, COLMETADATA)` + `P2 (EOM, ROW, ERROR(20), plain DONE_ERROR)`
/// followed by `FIN` MUST preserve `prefix_dropped = true` when `P2`'s EOM resets
/// `probe.prefix = ExpectToken`, so finishing the `ROW` still re-arms and catches
/// `ERROR(20)` (retiring the shared connection instead of merely invalidating!).
#[tokio::test]
async fn coalesced_eom_readahead_preserves_prefix_dropped_across_row_to_error20() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (coalesced, class) in [(true, 20u8), (false, 20u8), (true, 16u8), (false, 16u8)] {
        let case = format!("coalesced={coalesced} class={class}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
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

        let server_task = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await;
            let mut p1 = tds_tabular_packet(&build_colmetadata_int4_for_test());
            p1[1] = 0x00; // !EOM
            let mut p2_body = vec![0xD1];
            p2_body.extend_from_slice(&99i32.to_le_bytes());
            p2_body.extend_from_slice(&build_error_token_for_test(class));
            p2_body.extend_from_slice(&tds_done_token(0x0002, 0));
            let p2 = tds_tabular_packet(&p2_body);
            if coalesced {
                let mut combined = p1;
                combined.extend_from_slice(&p2);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, combined.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&h).await.unwrap();
                server.write_all(&combined).await.unwrap();
                server.write_all(&fin).await.unwrap();
            } else {
                for (seq, pkt) in [(1u32, p1), (2u32, p2)] {
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, pkt.len(), seq, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&pkt).await.unwrap();
                }
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&fin).await.unwrap();
            }
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let _server = server_task.await.unwrap();
        assert!(mux.see_arrived().await, "{case}");
        // Position and decode the single INT4 column (reaching wire-row end).
        assert!(client.next_row_cursor().await.unwrap(), "{case}");
        let val = client.read_row_column(0).await.unwrap();
        assert!(
            matches!(
                val,
                crate::connection::tds_client::CursorColumn::Value {
                    value: crate::datatypes::column_values::ColumnValues::Int(99),
                    ..
                }
            ),
            "{case}: got {val:?}"
        );

        // Check in with NO active txn: class 20 MUST retire (not merely invalidate)!
        mars.checkin_client(client);
        drop(op);
        assert_eq!(mars.is_dead(), class >= 20, "{case}");
    }
}

/// Regression (Round-14 Findings #3 & #9 + Round-15 Finding #3):
/// - Finding #3: right after inline `Io(ConnectionReset)` before yielding to
///   the driver (even with `SmpReadCell` contended), `open_session`, non-awaited
///   `send_data`, `session.is_dead()`, and `build_admitted_client` MUST all fail
///   immediately with the exact staged `Io(ConnectionReset)` error while empty-queue
///   `recv_data` awaits driver publication and then resolves with `Io(ConnectionReset)`.
/// - Finding #9 / R15 #3: lock-free `request_retire()` while `!dead` always
///   wins over staged errors (including concurrent empty/nonempty slot races and
///   direct `abort`), while plain `mux.abort()` preserves `Io(ConnectionReset)`
///   and late retirement after publication leaves `Io(ConnectionReset)` intact!
#[test]
fn staged_failure_pending_gates_open_send_read_and_respects_retired_precedence() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct ScriptedIoErrStream {
        fail_read: Arc<AtomicBool>,
    }
    impl AsyncRead for ScriptedIoErrStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.fail_read.load(Ordering::Acquire) {
                Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "rst-inline",
                )))
            } else {
                Poll::Pending
            }
        }
    }
    impl AsyncWrite for ScriptedIoErrStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for ScriptedIoErrStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    // Part A (#3): no-yield inline `Io(ConnectionReset)` with contended cell!
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let fail_read = Arc::new(AtomicBool::new(false));
            let mux = SmpMultiplexer::start(
                Box::new(ScriptedIoErrStream {
                    fail_read: Arc::clone(&fail_read),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            let s1 = mux.open_session().unwrap();
            let preadmitted = mars.admit_request(None, true, None, None).await.unwrap();
            tokio::task::yield_now().await; // let SYN flush

            // Trigger inline `Io(ConnectionReset)` via `probe_arrived()` WITHOUT yielding!
            fail_read.store(true, Ordering::Release);
            assert_eq!(
                mux.probe_arrived(),
                crate::connection::transport::smp::ReuseProbe::Stopped
            );

            // Hold cell (`Busy`) and verify ALL external gates without yielding:
            let cell = mux.read_cell().unwrap();
            let _held = cell.lock_io();
            assert!(s1.is_dead());
            let open_err = mux.open_session().unwrap_err();
            assert!(
                matches!(&open_err, Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "open_session must fail with staged Io(ConnectionReset), got {open_err:?}"
            );
            assert!(matches!(
                mars.build_admitted_client(&preadmitted),
                Err(Error::ConnectionClosed(_) | Error::Io(_))
            ));
            let send_err = s1
                .send_data_with_hook(b"late", None, None, false, false, || {})
                .await
                .unwrap_err();
            assert!(
                matches!(&send_err, Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "non-awaited send must fail with staged Io(ConnectionReset), got {send_err:?}"
            );
            // An empty-queue reader waits for `SmpDriver` publication (so
            // `mux.is_dead()` and `on_physical_failure` hold once `recv_data`
            // resolves, matching `an_end_of_stream_read_inline_fails_every_session_once`),
            // then resolves with the exact staged `Io(ConnectionReset)` error!
            let recv_fut = s1.recv_data();
            tokio::pin!(recv_fut);
            assert!(futures::poll!(&mut recv_fut).is_pending());
            drop(_held);
            let recv_err = recv_fut.await.unwrap_err();
            assert!(
                matches!(&recv_err, Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "empty reader must resolve with exact staged Io(ConnectionReset), got {recv_err:?}"
            );
            assert!(mux.is_dead());
            drop(preadmitted);
        });
    }

    // Part B (#9): retire-before-publication vs late-retirement vs plain abort!
    for mode in [
        "retire_before_publish",
        "retire_after_publish",
        "plain_abort",
    ] {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let fail_read = Arc::new(AtomicBool::new(false));
            let mux = SmpMultiplexer::start(
                Box::new(ScriptedIoErrStream {
                    fail_read: Arc::clone(&fail_read),
                }),
                INITIAL_SMP_WINDOW,
            );
            let hook_saw_retired = Arc::new(AtomicBool::new(false));
            let hook_flag = Arc::clone(&hook_saw_retired);
            mux.set_on_physical_failure(move |is_retired| {
                hook_flag.store(is_retired(), Ordering::SeqCst);
            });
            let s1 = mux.open_session().unwrap();
            tokio::task::yield_now().await;

            fail_read.store(true, Ordering::Release);
            assert_eq!(
                mux.probe_arrived(),
                crate::connection::transport::smp::ReuseProbe::Stopped
            );
            match mode {
                "retire_before_publish" => {
                    s1.retire_connection();
                    let err_before = s1.recv_data().await.unwrap_err();
                    assert!(
                        matches!(&err_before, Error::ConnectionClosed(m) if m.contains("retired")),
                        "{mode}: pre-publish retire must upgrade staged Io to Retired, got {err_before:?}"
                    );
                    while !mux.is_dead() {
                        tokio::task::yield_now().await;
                    }
                    tokio::task::yield_now().await;
                    let err_after = mux.dead_error();
                    assert!(
                        matches!(&err_after, Error::ConnectionClosed(m) if m.contains("retired")),
                        "{mode}: published error must stay Retired, got {err_after:?}"
                    );
                    assert!(hook_saw_retired.load(Ordering::SeqCst), "{mode}");
                }
                "retire_after_publish" => {
                    // Let driver publish `Io(ConnectionReset)` first.
                    while !mux.is_dead() {
                        tokio::task::yield_now().await;
                    }
                    s1.retire_connection();
                    let err = mux.dead_error();
                    assert!(
                        matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                        "{mode}: late retire after publish must preserve Io(ConnectionReset), got {err:?}"
                    );
                }
                "plain_abort" => {
                    mux.abort();
                    let err = mux.dead_error();
                    assert!(
                        matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                        "{mode}: plain abort must preserve staged Io(ConnectionReset), got {err:?}"
                    );
                    assert!(!hook_saw_retired.load(Ordering::SeqCst), "{mode}");
                }
                _ => unreachable!(),
            }
        });
    }
}

/// Regression (Round-14 Finding #4): while an in-flight `poll_read` holds
/// `SmpReadCell` having filled a *complete* nonempty `DATA` frame (or partial
/// frame) for an idle SID and `mux.abort()` runs, checking in the bare transport
/// OR bare child *while the cell is still held* MUST NOT treat the unfinalized
/// mux as clean (`BrokenIdle`), AND releasing the paused read MUST leave the
/// complete post-abort frame in `io.rx` -> `BrokenUnrecoverable`!
#[test]
fn complete_inflight_data_during_abort_never_publishes_broken_idle_on_checkin() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    type Pause = (
        Vec<u8>,
        std::sync::mpsc::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    );
    struct InflightFillStream {
        waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        next_read: Arc<std::sync::Mutex<Option<Pause>>>,
        syn_flushed_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        armed: Arc<AtomicBool>,
    }
    impl AsyncRead for InflightFillStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.armed.load(Ordering::Acquire)
                && let Some((bytes, hit_tx, rel_rx)) = self.next_read.lock().unwrap().take()
            {
                if !bytes.is_empty() {
                    buf.put_slice(&bytes);
                }
                hit_tx.send(()).unwrap();
                rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                if bytes.is_empty() {
                    return Poll::Pending;
                }
                return Poll::Ready(Ok(()));
            }
            *self.waker.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        }
    }
    impl AsyncWrite for InflightFillStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if let Some(tx) = self.syn_flushed_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for InflightFillStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for (kind, payload_mode) in [
        ("transport", "complete"),
        ("transport", "partial"),
        ("child", "complete"),
        ("child", "partial"),
    ] {
        let case = format!("kind={kind} payload_mode={payload_mode}");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
            Arc::new(std::sync::Mutex::new(None));
        let next_read: Arc<std::sync::Mutex<Option<Pause>>> = Arc::new(std::sync::Mutex::new(None));
        let armed = Arc::new(AtomicBool::new(false));
        let (syn_tx, syn_rx) = std::sync::mpsc::channel();
        let (mars, mux, sid, checkin_fn) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(InflightFillStream {
                    waker: Arc::clone(&waker),
                    next_read: Arc::clone(&next_read),
                    syn_flushed_tx: std::sync::Mutex::new(Some(syn_tx)),
                    armed: Arc::clone(&armed),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            if kind == "transport" {
                let net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                syn_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let mars_c = Arc::clone(&mars);
                let f: Box<dyn FnOnce() + Send> = Box::new(move || mars_c.checkin_session(net));
                (mars, mux, sid, f)
            } else {
                let child = mars.build_session_client(None).unwrap();
                let sid = child
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                syn_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                let mars_c = Arc::clone(&mars);
                let f: Box<dyn FnOnce() + Send> = Box::new(move || mars_c.checkin_client(child));
                (mars, mux, sid, f)
            }
        });

        let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let mut frame = vec![0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode((&mut frame[..SMP_HEADER_SIZE]).try_into().unwrap());
        frame.extend_from_slice(&pkt);
        let wire_bytes = if payload_mode == "partial" {
            frame[..8].to_vec()
        } else {
            frame
        };

        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *next_read.lock().unwrap() = Some((wire_bytes, hit_tx, rel_rx));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let w = loop {
            if let Some(w) = waker.lock().unwrap().take() {
                break w;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        };
        armed.store(true, Ordering::Release);
        w.wake();

        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("driver poll_read must fill frame and pause while holding cell");
        // Abort AND check in while driver still holds cell with filled frame!
        mux.abort();
        checkin_fn();
        rel_tx.send(()).unwrap();
        drop(rt);
        drop(mux);
        assert!(
            mars.is_dead() && !mars.awaits_recovery(),
            "{case}: in-flight complete/partial DATA during abort must settle BrokenUnrecoverable, never BrokenIdle"
        );
    }

    // Round-15 Finding #13.2: NO-check-in leg proving `poll_reads` itself stops
    // BEFORE dispatching the complete in-flight frame out of `io.rx`!
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
            Arc::new(std::sync::Mutex::new(None));
        let next_read: Arc<std::sync::Mutex<Option<Pause>>> = Arc::new(std::sync::Mutex::new(None));
        let armed = Arc::new(AtomicBool::new(false));
        let (syn_tx, syn_rx) = std::sync::mpsc::channel();
        let (mars, mux, net, sid) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(InflightFillStream {
                    waker: Arc::clone(&waker),
                    next_read: Arc::clone(&next_read),
                    syn_flushed_tx: std::sync::Mutex::new(Some(syn_tx)),
                    armed: Arc::clone(&armed),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            let net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            syn_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            (mars, mux, net, sid)
        });
        let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let mut frame = vec![0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode((&mut frame[..SMP_HEADER_SIZE]).try_into().unwrap());
        frame.extend_from_slice(&pkt);
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *next_read.lock().unwrap() = Some((frame, hit_tx, rel_rx));
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        let w = loop {
            if let Some(w) = waker.lock().unwrap().take() {
                break w;
            }
            assert!(std::time::Instant::now() < dl);
            std::thread::yield_now();
        };
        armed.store(true, Ordering::Release);
        w.wake();
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Abort WITHOUT checking in `net`!
        mux.abort();
        rel_tx.send(()).unwrap();
        let dl2 = std::time::Instant::now() + Duration::from_secs(5);
        while mux.read_cell().is_some() {
            assert!(std::time::Instant::now() < dl2);
            std::thread::yield_now();
        }
        assert!(
            mux.had_truncated_rx_on_failure(),
            "poll_reads must leave complete post-abort frame in io.rx (not dispatch it!)"
        );
        assert_eq!(
            net.smp_session_for_test().recv_queue_len(),
            0,
            "complete post-abort frame must NOT have been dispatched into session recv_queue"
        );
        assert!(mars.is_dead() && !mars.awaits_recovery());
        drop(net);
        drop(rt);
        drop(mux);
    }
}

/// Regression (Round-14 Finding #5): reading row 1 via positioned cursor
/// (re-arming row 1's wire end) and then row 2 via raw `receive_row_into` on a
/// `VARBINARY(MAX)` PLP column (`RowReadResult::PlpPaused`, both buffered and
/// async) MUST reset `active_row_wire_end_col` for row 2 so finishing row 2's
/// PLP terminator re-arms and catches a trailing `ERROR(20) + DONE_ERROR + FIN`!
#[tokio::test]
async fn plp_paused_second_row_resets_wire_end_and_catches_trailing_error20() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 1-col VARBINARY(MAX) (PLP: 0xA5, max_len = 0xFFFF).
    let mut colmeta = vec![0x81, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xA5];
    colmeta.extend_from_slice(&0xFFFFu16.to_le_bytes());
    colmeta.extend_from_slice(&[0x01, b'p', 0x00]);
    let plp_row = |payload: &[u8]| -> Vec<u8> {
        let mut r = vec![0xD1];
        r.extend_from_slice(&(payload.len() as u64).to_le_bytes()); // total length
        r.extend_from_slice(&(payload.len() as u32).to_le_bytes()); // chunk 1 len
        r.extend_from_slice(payload);
        r.extend_from_slice(&0u32.to_le_bytes()); // terminator
        r
    };

    for (async_plp, class, binary_control) in [
        (false, 20u8, false),
        (true, 20u8, false),
        (false, 16u8, false),
        (true, 16u8, false),
        (false, 20u8, true),
    ] {
        let case = format!("async_plp={async_plp} class={class} binary_control={binary_control}");
        let (client_stream, mut server) = duplex(2048);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let mut body = colmeta.clone();
        body.extend_from_slice(&plp_row(b"r1"));
        if binary_control {
            // Row 2 carries ERROR(20)-shaped bytes INSIDE its PLP value + clean DONE!
            body.extend_from_slice(&plp_row(&build_error_token_for_test(20)));
            body.extend_from_slice(&tds_done_token(0x0000, 2));
        } else {
            body.extend_from_slice(&plp_row(b"r2"));
            body.extend_from_slice(&build_error_token_for_test(class));
            body.extend_from_slice(&tds_done_token(0x0002, 2));
        }
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        let ctx = crate::io::token_stream::ParserContext::None(());
        let tok = net.receive_token(&ctx, None, None).await.unwrap();
        let meta = match tok {
            crate::token::tokens::Tokens::ColMetadata(m) => m,
            other => panic!("expected ColMetadata, got {other:?}"),
        };
        let row_ctx = crate::io::token_stream::ParserContext::ColumnMetadata(meta, None);

        // Row 1 via positioned cursor + complete buffered PLP (clears `active_row_wire_end_col`).
        let ps1 = net.try_receive_row_header(&row_ctx).unwrap().unwrap();
        let mut out1 = [0u8; 8];
        let r1 = net
            .try_read_complete_buffered_plp_column(&ps1, 0, &mut out1)
            .unwrap();
        assert!(matches!(r1, Some(Some((2, _, _)))), "{case}");

        // Row 2 via raw `receive_row_into` pausing directly in `PlpPaused`!
        let mut writer = crate::datatypes::row_writer::DiscardRowWriter;
        let res2 = net
            .receive_row_into(
                &row_ctx,
                None,
                None,
                crate::io::token_stream::ColumnPolicy::DecodeOne(0),
                &mut writer,
            )
            .await
            .unwrap();
        let mut plp_state = match res2 {
            crate::io::token_stream::RowReadResult::PlpPaused(p) => p,
            other => panic!("{case}: expected PlpPaused, got {other:?}"),
        };
        let mut out2 = [0u8; 128];
        loop {
            let mut rb = tokio::io::ReadBuf::new(&mut out2);
            if async_plp {
                let n = net
                    .read_active_plp_bytes(&mut plp_state, None, None, &mut rb)
                    .await
                    .unwrap();
                if n == 0 && plp_state.reached_end() {
                    break;
                }
            } else {
                let n = net
                    .try_read_buffered_plp(&mut plp_state, &mut rb)
                    .unwrap()
                    .unwrap();
                if n == 0 && plp_state.reached_end() {
                    break;
                }
            }
        }
        assert!(plp_state.reached_end(), "{case}");

        mars.checkin_session(net);
        let expect_fatal = !binary_control && class >= 20;
        assert_eq!(mars.is_dead(), expect_fatal, "{case}");
    }
}

/// Regression (Round-14 Finding #6): pins linear O(N) work (no `O(N^2)`
/// rescanning) on BOTH mixed SMP runs:
/// 1. `N = 80` packed `DONE(MORE)` tokens followed by `COLMETADATA` + `ERROR(20)`
///    in one packet (`stop_payload_pos` bounds scanned bytes to `O(1)` per token!).
/// 2. `N = 128` leading `NBCROW` bitmap-NULL columns followed by a non-NULL last
///    column (`active_row_wire_end_col` scans the bitmap ONCE per row!).
#[tokio::test]
async fn mixed_packed_done_colmetadata_and_leading_null_nbcrow_stay_linear_on_smp() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Part 1: 80 packed DONE(MORE) + COLMETADATA + ERROR(20) + DONE_ERROR.
    {
        let (client_stream, mut server) = duplex(4096);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let n_dones = 80usize;
        let mut body = Vec::new();
        for _ in 0..n_dones {
            body.extend_from_slice(&tds_done_token(0x0001, 0)); // DONE_MORE
        }
        body.extend_from_slice(&build_colmetadata_int4_for_test());
        body.extend_from_slice(&build_error_token_for_test(20));
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let body_len = body.len();
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        assert!(mux.see_arrived().await);

        let ctx = crate::io::token_stream::ParserContext::None(());
        for _ in 0..n_dones {
            let t = net.receive_token(&ctx, None, None).await.unwrap();
            assert!(matches!(t, crate::token::tokens::Tokens::Done(_)));
        }
        let cm = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(cm, crate::token::tokens::Tokens::ColMetadata(_)));
        let (scan_bytes, _) = net.smp_rearm_perf_counters_for_test();
        assert!(
            scan_bytes <= body_len,
            "packed DONE(MORE)+COLMETADATA must scan O(N) bytes (<= {body_len}), scanned {scan_bytes}"
        );
        mars.checkin_session(net);
        assert!(
            mars.is_dead(),
            "trailing ERROR(20) after COLMETADATA must still retire"
        );
    }

    // Part 2: 128-column NBCROW with 127 leading NULLs + non-NULL col 127 + ERROR(20).
    {
        let (client_stream, mut server) = duplex(8192);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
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

        let cols = 128usize;
        let server_task = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await;
            let mut body = vec![0x81, (cols & 0xFF) as u8, (cols >> 8) as u8];
            for _ in 0..cols {
                body.extend_from_slice(&[
                    0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x26, 0x04, 0x01, b'c', 0x00,
                ]);
            }
            body.push(0xD2); // NBCROW
            let mut bitmap = vec![0xFFu8; cols / 8];
            bitmap[15] = 0x7F; // col 127 non-NULL; cols 0..127 all NULL
            body.extend_from_slice(&bitmap);
            body.push(4); // INTN len=4
            body.extend_from_slice(&77i32.to_le_bytes());
            body.extend_from_slice(&build_error_token_for_test(20));
            body.extend_from_slice(&tds_done_token(0x0002, 1));
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server.write_all(&fin).await.unwrap();
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let _server = server_task.await.unwrap();
        assert!(mux.see_arrived().await);
        assert!(client.next_row_cursor().await.unwrap());
        for col in 0..cols {
            let v = client.read_row_column(col).await.unwrap();
            if col < cols - 1 {
                assert!(
                    matches!(
                        v,
                        crate::connection::tds_client::CursorColumn::Value {
                            value: crate::datatypes::column_values::ColumnValues::Null,
                            ..
                        }
                    ),
                    "col={col}: {v:?}"
                );
            } else {
                assert!(
                    matches!(
                        v,
                        crate::connection::tds_client::CursorColumn::Value {
                            value: crate::datatypes::column_values::ColumnValues::Int(77),
                            ..
                        }
                    ),
                    "col={col}: {v:?}"
                );
            }
        }
        let (_, bitmap_scans) = client
            .transport
            .as_network()
            .unwrap()
            .smp_rearm_perf_counters_for_test();
        assert_eq!(
            bitmap_scans, 1,
            "128-col NBCROW must compute wire_row_end_col ONCE per row, not on every column"
        );
        mars.checkin_client(client);
        drop(op);
        assert!(mars.is_dead(), "ERROR(20) after col 127 must retire");
    }
}

/// Regression (Round-14 Finding #7): when `SmpDriver::poll_reads` observes peer
/// EOF with `eof_grace_cmds > 0` (yielding before `Terminal::Failed`),
/// `peer_eof_observed` MUST immediately block `try_prepare_reset(false)` so an
/// active transaction descriptor (`0x55AA`) cannot be wiped into `BrokenIdle`,
/// while an idle control still settles `BrokenIdle`!
#[test]
fn polled_eof_grace_yield_blocks_try_prepare_reset_preserving_active_txn() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct EofGraceStream {
        deliver_eof: Arc<AtomicBool>,
        on_eof: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl AsyncRead for EofGraceStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.deliver_eof.load(Ordering::Acquire) {
                if let Some(cb) = self.on_eof.lock().unwrap().take() {
                    cb();
                }
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }
    impl AsyncWrite for EofGraceStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for EofGraceStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            true
        }
    }

    for with_active_txn in [true, false] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let deliver_eof = Arc::new(AtomicBool::new(false));
        let (pause_hit_tx, pause_hit_rx) = std::sync::mpsc::channel();
        let (pause_rel_tx, pause_rel_rx) = std::sync::mpsc::channel();
        type EofCb = Box<dyn FnOnce() + Send>;
        let on_eof_slot: Arc<std::sync::Mutex<Option<EofCb>>> =
            Arc::new(std::sync::Mutex::new(None));
        let on_eof_c = Arc::clone(&on_eof_slot);
        let (mux, mars, sessions) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(EofGraceStream {
                    deliver_eof: Arc::clone(&deliver_eof),
                    on_eof: std::sync::Mutex::new(Some(Box::new(move || {
                        if let Some(cb) = on_eof_c.lock().unwrap().take() {
                            cb();
                        }
                    }))),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            if with_active_txn {
                mars.txn_state
                    .lock()
                    .unwrap()
                    .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
                    .unwrap();
            }
            // Hold cell while queuing 10 SYNs (> MAX_FRAMES_PER_POLL = 8) + arming EOF.
            // Install Poll-2 pre-lock pause strictly INSIDE `poll_read(EOF)` so Poll 2
            // is 100% deterministically paused right after Poll 1's `eof_grace_cmds` yield!
            let cell = mux.read_cell().unwrap();
            let cell_for_eof = Arc::clone(&cell);
            *on_eof_slot.lock().unwrap() = Some(Box::new(move || {
                cell_for_eof.set_before_driver_cell_lock(move || {
                    pause_hit_tx.send(()).unwrap();
                    pause_rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                });
            }));
            let held = cell.lock_io();
            let sessions: Vec<_> = (0..10).map(|_| mux.open_session().unwrap()).collect();
            deliver_eof.store(true, Ordering::Release);
            drop(held);
            (mux, mars, sessions)
        });
        pause_hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("driver must yield after EOF grace and pause right before Poll 2");
        assert!(
            !mux.is_dead(),
            "during eof_grace_cmds yield mux.is_dead() is still false (grace intact)"
        );
        // Round-15 Finding #1: during `eof_grace_cmds` yield, new SID opens,
        // new `DATA` sends (both inline and queued), AND new sibling admission
        // MUST all be rejected immediately!
        assert!(
            matches!(mux.open_session(), Err(Error::ConnectionClosed(_))),
            "open_session must fail during eof_grace_cmds yield"
        );
        let send_err = rt.block_on(sessions[0].send_data_with_hook(
            b"post-eof",
            None,
            None,
            false,
            false,
            || {},
        ));
        assert!(
            matches!(send_err, Err(Error::ConnectionClosed(_))),
            "new DATA send must fail during eof_grace_cmds yield: {send_err:?}"
        );
        let err = mars.try_prepare_reset(false);
        assert!(
            matches!(err, Err(Error::ConnectionClosed(_))),
            "with_active_txn={with_active_txn}: reset during eof_grace_cmds yield must fail: {err:?}"
        );
        if with_active_txn {
            assert_eq!(mars.txn_state.lock().unwrap().descriptor(), 0x55AA);
        }
        pause_rel_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !mars.is_dead() && !mars.awaits_recovery() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        drop(sessions);
        drop(rt);
        drop(mux);
        if with_active_txn {
            assert!(mars.is_dead() && !mars.awaits_recovery());
        } else {
            assert!(!mars.is_dead() && mars.awaits_recovery());
        }
    }
}

/// Regression (Round-14 Finding #8): when `stamp_cmd` hits the under-`entry.core`
/// abort arm for a tracked start (`track_stamp_refusal = true`), it MUST preserve
/// `was_refused_dirty()` when stale inbound `DATA` is queued/dequeued (while
/// leaving an empty control clean-refused) and release the reserved send slot!
#[test]
fn stamp_under_core_lock_abort_preserves_dirty_tracked_start_refusal() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct DirtyAbortTrackStream {
        syn_flushed_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        inbound: std::sync::Mutex<Vec<u8>>,
    }
    impl AsyncRead for DirtyAbortTrackStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let mut data = self.inbound.lock().unwrap();
            if data.is_empty() {
                Poll::Pending
            } else {
                let take = data.len().min(buf.remaining());
                buf.put_slice(&data[..take]);
                data.drain(..take);
                Poll::Ready(Ok(()))
            }
        }
    }
    impl AsyncWrite for DirtyAbortTrackStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if let Some(tx) = self.syn_flushed_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for DirtyAbortTrackStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            true
        }
    }

    for dirty in [true, false] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (syn_tx, syn_rx) = std::sync::mpsc::channel();
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let (mux, session, handle_slot, task) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(DirtyAbortTrackStream {
                    syn_flushed_tx: std::sync::Mutex::new(Some(syn_tx)),
                    inbound: std::sync::Mutex::new(Vec::new()),
                }),
                INITIAL_SMP_WINDOW,
            );
            let session = Arc::new(mux.open_session().unwrap());
            syn_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let cell = mux.read_cell().unwrap();
            let sid = session.sid();
            let s_hook = Arc::clone(&session);
            cell.set_before_stamp_cmd_core_lock(move || {
                if dirty {
                    // Inject a non-empty stale DATA frame into `session`'s recv_queue
                    // BEFORE `stamp_cmd` locks `entry.core` and `mux.abort()` runs!
                    let mut core = s_hook.lock_core_for_test();
                    let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
                    let hdr = SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW).unwrap();
                    core.on_recv_data(&hdr, &pkt).unwrap();
                }
                hit_tx.send(()).unwrap();
                rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });

            let handle_slot: Arc<
                std::sync::Mutex<
                    Option<crate::connection::transport::smp::shared::TrackedSendHandle>,
                >,
            > = Arc::new(std::sync::Mutex::new(None));
            let hs = Arc::clone(&handle_slot);
            let s_c = Arc::clone(&session);
            let task = tokio::spawn(async move {
                s_c.send_data_gated(
                    b"tracked",
                    None,
                    None,
                    crate::connection::transport::smp::SendOptions {
                        await_write: true,
                        inline: false,
                        require_drained: true,
                        track_stamp_refusal: true,
                    },
                    None,
                    move |h| {
                        *hs.lock().unwrap() = h;
                    },
                )
                .await
            });
            (mux, session, handle_slot, task)
        });

        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        mux.abort();
        rel_tx.send(()).unwrap();

        let res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(3), task).await })
            .unwrap()
            .unwrap();
        assert!(
            matches!(res, Err(Error::ConnectionClosed(_))),
            "dirty={dirty}: {res:?}"
        );
        let handle = handle_slot
            .lock()
            .unwrap()
            .clone()
            .expect("tracked handle must be recorded");
        assert!(handle.was_refused(), "dirty={dirty}");
        assert_eq!(
            handle.was_refused_dirty(),
            dirty,
            "dirty={dirty}: under-core abort must preserve dirty refusal evidence"
        );
        assert_eq!(
            session.lock_core_for_test().reserved_sends(),
            0,
            "dirty={dirty}: reserved send slot must be released"
        );
        drop(mux);
        drop(rt);
    }
}

/// Regression (Round-14 Finding #10): when `mux.abort()` runs mid-write while
/// `poll_write` accepts byte 1 and returns `Ready(Ok(1))`, BOTH the inline
/// write loop (`smp/io.rs::write_frame_held`) AND the driver write/flush state
/// machine (`smp/driver.rs::WriteState::Flushing`) MUST stop immediately with
/// zero further `poll_write` / `poll_flush` calls and fail the awaited send!
#[test]
fn inline_write_loop_and_driver_flush_abort_stops_post_abort_io() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    type Pause = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
    struct PartialWritePauseStream {
        syn_flushed_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        arm_pause: Arc<AtomicBool>,
        pause: std::sync::Mutex<Option<Pause>>,
        full_write_on_pause: bool,
        write_calls_after_arm: Arc<AtomicUsize>,
        flush_calls_after_arm: Arc<AtomicUsize>,
        bytes_after_arm: Arc<AtomicUsize>,
    }
    impl AsyncRead for PartialWritePauseStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for PartialWritePauseStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.arm_pause.load(Ordering::Acquire) {
                self.write_calls_after_arm.fetch_add(1, Ordering::SeqCst);
                let n = if self.full_write_on_pause {
                    buf.len()
                } else {
                    1
                };
                self.bytes_after_arm.fetch_add(n, Ordering::SeqCst);
                if let Some((hit_tx, rel_rx)) = self.pause.lock().unwrap().take() {
                    hit_tx.send(()).unwrap();
                    rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                return Poll::Ready(Ok(n));
            }
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.arm_pause.load(Ordering::Acquire) {
                self.flush_calls_after_arm.fetch_add(1, Ordering::SeqCst);
                return Poll::Ready(Ok(()));
            }
            if let Some(tx) = self.syn_flushed_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for PartialWritePauseStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for (mode, inline, full_write) in [
        ("inline_partial_write", true, false),
        ("inline_before_flush", true, true),
        ("driver_before_flush", false, true),
    ] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let arm_pause = Arc::new(AtomicBool::new(false));
        let write_calls = Arc::new(AtomicUsize::new(0));
        let flush_calls = Arc::new(AtomicUsize::new(0));
        let bytes_after = Arc::new(AtomicUsize::new(0));
        let (syn_tx, syn_rx) = std::sync::mpsc::channel();
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let (mux, task) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(PartialWritePauseStream {
                    syn_flushed_tx: std::sync::Mutex::new(Some(syn_tx)),
                    arm_pause: Arc::clone(&arm_pause),
                    pause: std::sync::Mutex::new(Some((hit_tx, rel_rx))),
                    full_write_on_pause: full_write,
                    write_calls_after_arm: Arc::clone(&write_calls),
                    flush_calls_after_arm: Arc::clone(&flush_calls),
                    bytes_after_arm: Arc::clone(&bytes_after),
                }),
                INITIAL_SMP_WINDOW,
            );
            let session = mux.open_session().unwrap();
            syn_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            // Ensure driver has parked and released the cell before arming inline write!
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            arm_pause.store(true, Ordering::Release);
            let task = tokio::spawn(async move {
                session
                    .send_data_with_hook(b"payload-body", None, None, true, inline, || {})
                    .await
            });
            (mux, task)
        });
        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("write must pause after accepting initial bytes");
        mux.abort();
        rel_tx.send(()).unwrap();

        let res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(3), task).await })
            .unwrap()
            .unwrap();
        assert!(
            matches!(res, Err(Error::ConnectionClosed(_))),
            "{mode}: awaited write aborted mid-turn must fail, got {res:?}"
        );
        assert_eq!(
            write_calls.load(Ordering::SeqCst),
            1,
            "{mode}: zero post-abort poll_write calls allowed"
        );
        assert_eq!(
            flush_calls.load(Ordering::SeqCst),
            0,
            "{mode}: zero post-abort poll_flush calls allowed"
        );
        // Round-15 Finding #13.3: assert exact inline vs driver frame path!
        assert_eq!(
            mux.data_frame_paths(),
            if inline { (1, 0) } else { (0, 1) },
            "{mode}: must prove inline vs driver path via data_frame_paths()"
        );
        if !full_write {
            assert_eq!(
                bytes_after.load(Ordering::SeqCst),
                1,
                "{mode}: zero post-abort bytes written"
            );
        }
        drop(mux);
        drop(rt);
    }
}

/// Regression (Round-14 Finding #11): on a bare raw `NetworkTransport` checkout
/// (recoverable MARS, no admission token), if physical EOF publishes `BrokenIdle`
/// first and the caller then parses buffered `ERROR(20)` via `receive_token` and
/// drops `net` without calling `checkin_session`, late `request_retire()` MUST
/// invalidate `BrokenIdle` immediately (before AND after raw `Drop`), while a
/// class-16 control stays `BrokenIdle`.
#[tokio::test]
async fn bare_raw_late_retirement_invalidates_broken_idle_before_and_after_drop() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for class in [20u8, 16u8] {
        let (mars, mut server) = recoverable_mars();
        let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        // Include a raw-read ROW before ERROR(class) so `t1 = COLMETADATA` stops
        // at ROW (keeping `mux` live after `5114461635`), physical EOF enters
        // `BrokenIdle`, and `t2 = ERROR(class)` exercises late retirement!
        let mut body = build_colmetadata_int4_for_test();
        body.push(0xD1);
        body.extend_from_slice(&1i32.to_le_bytes());
        body.extend_from_slice(&build_error_token_for_test(class));
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        assert!(mux.see_arrived().await);

        let ctx = crate::io::token_stream::ParserContext::None(());
        let t1 = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(t1, crate::token::tokens::Tokens::ColMetadata(_)));
        {
            use crate::io::packet_reader::TdsPacketReader;
            assert_eq!(net.read_byte().await.unwrap(), 0xD1);
            assert_eq!(net.read_int32().await.unwrap(), 1);
        }

        // Physical EOF arrives while bare `net` holds buffered ERROR(class) + DONE_ERROR:
        // no admission token is active -> failure hook publishes `BrokenIdle` first!
        drop(server);
        while !mars.awaits_recovery() {
            tokio::task::yield_now().await;
        }
        assert!(!mars.is_dead() && mars.awaits_recovery());

        // Now parse buffered ERROR(class) from `working_buffer` (NO `checkin_session`!):
        let t2 = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(t2, crate::token::tokens::Tokens::Error(_)));
        if class >= 20 {
            // BEFORE raw Drop: late retirement already invalidates `BrokenIdle`!
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "class 20 late retire must invalidate BrokenIdle BEFORE raw drop"
            );
            assert!(matches!(
                mars.admit_request(None, true, None, None).await,
                Err(Error::ConnectionClosed(_))
            ));
            assert!(matches!(
                mars.try_prepare_reset(false),
                Err(Error::ConnectionClosed(_))
            ));
        } else {
            assert!(!mars.is_dead() && mars.awaits_recovery());
        }

        // Raw Drop without calling `checkin_session`:
        drop(net);
        if class >= 20 {
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "class 20 late retire must stay BrokenUnrecoverable AFTER raw drop"
            );
        } else {
            assert!(
                !mars.is_dead() && mars.awaits_recovery(),
                "class 16 control must preserve BrokenIdle"
            );
        }
    }
}

/// Regression (Round-14 Finding #12): pausing an armed-unsent reset carrier
/// child right between `poll_recv_chunk_with_budget` dequeue and
/// `carrier_disposition.feed_inbound_chunk`, then dropping `op` on another
/// thread, MUST detect `epoch != synced_dequeue_epoch` and defer re-arm to
/// child disposal (zero early sibling admission!), then retire on `ERROR(20)`
/// or re-arm cleanly on `ERROR(16)` once child resumes and disposes!
#[test]
fn reverse_drop_during_dequeue_to_mirror_gap_defers_rearm_without_early_sibling_admission() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for class in [20u8, 16u8] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, _mux, _server, mut child, op, disp, hit_rx, rel_tx) = rt.block_on(async {
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let disp = child.mars_disposition().unwrap();
            let sid = child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            let mut body = build_error_token_for_test(class);
            body.extend_from_slice(&tds_done_token(0x0002, 0));
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server.write_all(&fin).await.unwrap();
            assert!(mux.see_arrived().await);

            let (hit_tx, hit_rx) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            disp.arm_pause_before_mirror_for_test(hit_tx, rel_rx);
            (mars, mux, server, child, op, disp, hit_rx, rel_tx)
        });

        // Start child reading (dequeues the chunk under `entry.core`, bumping
        // `recv_payload_epoch`, then pauses strictly BEFORE `feed_inbound_chunk`!).
        let child_task = rt.spawn(async move {
            let ctx = crate::io::token_stream::ParserContext::None(());
            let tok = child
                .transport
                .as_network_mut()
                .unwrap()
                .receive_token(&ctx, None, None)
                .await
                .unwrap();
            assert!(matches!(tok, crate::token::tokens::Tokens::Error(_)));
            child
        });
        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("child must pause between dequeue and carrier_disposition mirror");

        // Direct `futures::poll!` proof (Round-15 Finding #6): poll sibling
        // `Pending` strictly BEFORE and strictly AFTER `drop(op)`!
        rt.block_on(async {
            let sib_fut = mars.admit_request(None, true, None, None);
            tokio::pin!(sib_fut);
            assert!(
                futures::poll!(&mut sib_fut).is_pending(),
                "class={class}: sibling must be parked before op drop"
            );
            drop(op);
            assert!(
                futures::poll!(&mut sib_fut).is_pending(),
                "class={class}: sibling must STAY Pending during dequeue-to-mirror gap after op drop"
            );
            assert!(!disp.is_disposed());

            // Release mirror pause, then check in `child`!
            rel_tx.send(()).unwrap();
            let child = child_task.await.unwrap();
            mars.checkin_client(child);

            let sib_res = tokio::time::timeout(Duration::from_secs(5), sib_fut)
                .await
                .expect("sibling must resolve once child disposal finishes");
            if class >= 20 {
                assert!(
                    matches!(sib_res, Err(Error::ConnectionClosed(_))),
                    "class 20 must retire and fail waiting sibling"
                );
                assert!(mars.is_dead());
            } else {
                assert!(
                    sib_res.is_ok(),
                    "class 16 must re-arm and admit waiting sibling"
                );
                assert!(!mars.is_dead());
            }
        });
        drop(rt);
    }

    // Leg B (Round-15 Finding #6): child finishes disposal FIRST (`DisposalStage::Done`)
    // while guard is paused right before `defer_rearm_until_disposal` -> class 16
    // MUST honor `DisposalFinished` and stay live (never spuriously retiring!),
    // while class 20 retires cleanly!
    for class in [16u8, 20u8] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (
            mars,
            _mux,
            _server,
            mut child,
            op,
            disp,
            mir_hit_rx,
            mir_rel_tx,
            def_hit_rx,
            def_rel_tx,
        ) = rt.block_on(async {
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let disp = child.mars_disposition().unwrap();
            let sid = child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let mut body = build_error_token_for_test(class);
            body.extend_from_slice(&tds_done_token(0x0002, 0));
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server.write_all(&fin).await.unwrap();
            assert!(mux.see_arrived().await);
            let (mh_tx, mh_rx) = std::sync::mpsc::channel();
            let (mr_tx, mr_rx) = std::sync::mpsc::channel();
            let (dh_tx, dh_rx) = std::sync::mpsc::channel();
            let (dr_tx, dr_rx) = std::sync::mpsc::channel();
            disp.arm_pause_before_mirror_for_test(mh_tx, mr_rx);
            disp.arm_pause_before_defer_for_test(dh_tx, dr_rx);
            (
                mars, mux, server, child, op, disp, mh_rx, mr_tx, dh_rx, dr_tx,
            )
        });

        let child_task = rt.spawn(async move {
            let ctx = crate::io::token_stream::ParserContext::None(());
            let tok = child
                .transport
                .as_network_mut()
                .unwrap()
                .receive_token(&ctx, None, None)
                .await
                .unwrap();
            assert!(matches!(tok, crate::token::tokens::Tokens::Error(_)));
            child
        });
        mir_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Drop `op` on a separate thread so it pauses strictly BEFORE `defer_rearm_until_disposal`!
        let op_dropper = std::thread::spawn(move || drop(op));
        def_hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("guard must pause right before defer_rearm_until_disposal");

        // Now let child resume, finish mirroring, and finish `checkin_client` (`DisposalStage::Done`) FIRST!
        mir_rel_tx.send(()).unwrap();
        let child = rt.block_on(child_task).unwrap();
        mars.checkin_client(child);
        assert!(disp.is_disposed());

        // Release guard: on class 16 it MUST re-arm (NOT spuriously retire!); on class 20 stays dead!
        def_rel_tx.send(()).unwrap();
        op_dropper.join().unwrap();
        let sib_res = rt.block_on(mars.admit_request(None, true, None, None));
        if class >= 20 {
            assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))));
            assert!(mars.is_dead());
        } else {
            assert!(
                sib_res.is_ok(),
                "class 16 child-first completion must re-arm cleanly, not spuriously retire"
            );
            assert!(!mars.is_dead());
        }
        drop(rt);
    }

    // Leg C (Round-15 Finding #11): confirmed positive same-SID `io.rx` prefix
    // MUST retire immediately BEFORE taking the `in_flight_dequeue` defer return
    // (even if the 8-byte prefix later completes as nonfatal + FIN before child check-in!),
    // while an unrelated-SID 8-byte prefix still defers cleanly!
    for same_sid_prefix in [true, false] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, mut child, op, sid, weak_sess, hit_rx, rel_tx) =
            rt.block_on(async {
                let (client_stream, mut server) = duplex(1024);
                let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                let mars = MarsConnection::new(
                    Arc::clone(&mux),
                    test_template(),
                    &create_test_negotiated_settings_internal(),
                    RecoveryContext::new(),
                );
                mars.try_prepare_reset(false).unwrap();
                let op = mars.admit_request(None, true, None, None).await.unwrap();
                let child = mars.build_admitted_client(&op).unwrap();
                let disp = child.mars_disposition().unwrap();
                let weak_sess = child
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_weak()
                    .unwrap();
                let sid = child
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();

                // Send nonfatal DATA #1 WITHOUT FIN, wait for arrival.
                let p1 = tds_tabular_packet(&tds_done_token(0x0001, 0));
                let mut h1 = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h1);
                server.write_all(&h1).await.unwrap();
                server.write_all(&p1).await.unwrap();
                assert!(mux.see_arrived().await);

                let (hit_tx, hit_rx) = std::sync::mpsc::channel();
                let (rel_tx, rel_rx) = std::sync::mpsc::channel();
                disp.arm_pause_before_mirror_for_test(hit_tx, rel_rx);
                (mars, mux, server, child, op, sid, weak_sess, hit_rx, rel_tx)
            });

        let child_task = rt.spawn(async move {
            let ctx = crate::io::token_stream::ParserContext::None(());
            let tok = child
                .transport
                .as_network_mut()
                .unwrap()
                .receive_token(&ctx, None, None)
                .await
                .unwrap();
            assert!(matches!(tok, crate::token::tokens::Tokens::Done(_)));
            child
        });
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Buffer an 8-byte nonempty DATA prefix in `io.rx` (for `sid` vs unrelated SID)!
        let target_sid = if same_sid_prefix {
            sid
        } else {
            sid.wrapping_add(77)
        };
        let p2 = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(target_sid, p2.len(), 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        rt.block_on(async {
            // Let `SmpDriver` ingest `h2[..8]` with zero hot-loop contention on
            // `cell` so `task_wanted` stays false and `SmpDriver` is quiescent
            // when `drop(op)` runs `mux_rx_holds_payload()`.
            server.write_all(&h2[..8]).await.unwrap();
            let sess = weak_sess.upgrade().unwrap();
            let cell = mux.read_cell().unwrap();
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                let len = cell.try_lock_io().map(|io| io.rx().len());
                if len == Some(8) && sess.mux_rx_holds_payload() == Some(same_sid_prefix) {
                    break;
                }
                assert!(std::time::Instant::now() < dl);
            }
        });

        // Drop `op` during the dequeue-to-mirror gap with 8-byte prefix in `io.rx`!
        drop(op);
        if same_sid_prefix {
            assert!(
                mars.is_dead(),
                "confirmed same-SID io.rx prefix must retire IMMEDIATELY instead of deferring"
            );
        } else {
            assert!(
                !mars.is_dead(),
                "unrelated-SID io.rx prefix must defer cleanly to child disposal"
            );
        }

        rel_tx.send(()).unwrap();
        let child = rt.block_on(child_task).unwrap();
        mars.checkin_client(child);
        drop(rt);
    }
}

/// Regression (Round-15 Finding #2): after a late class-20 `request_retire()`
/// on a `BrokenIdle` connection, EVERY lifecycle observer and transition
/// (`current_generation`, `is_dead`, `awaits_recovery`, `claim_internal_transaction`,
/// `wait_until_idle`, `try_prepare_reset`, `try_revoke_if_idle`, `admit_request`)
/// MUST agree immediately when called **first** on its own independent fixture
/// (without calling `admit_request` beforehand), while class 16 preserves `BrokenIdle`.
#[tokio::test]
async fn late_retirement_updates_every_lifecycle_observer_first_without_admission() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for observer in [
        "generation",
        "claim_internal_txn",
        "wait_until_idle",
        "try_prepare_reset",
        "try_revoke_if_idle",
        "admit_request",
    ] {
        for class in [20u8, 16u8] {
            let case = format!("observer={observer} class={class}");
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let mut net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            net.send(&req).await.unwrap();
            let _ = read_peer_frame(&mut server).await;

            // Put a raw-read ROW before ERROR so `t1 = COLMETADATA` stays live,
            // physical EOF publishes `BrokenIdle`, and `t2 = ERROR(class)` runs
            // late retirement!
            let mut body = build_colmetadata_int4_for_test();
            body.push(0xD1);
            body.extend_from_slice(&1i32.to_le_bytes());
            body.extend_from_slice(&build_error_token_for_test(class));
            body.extend_from_slice(&tds_done_token(0x0002, 0));
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");

            let ctx = crate::io::token_stream::ParserContext::None(());
            let _ = net.receive_token(&ctx, None, None).await.unwrap();
            {
                use crate::io::packet_reader::TdsPacketReader;
                assert_eq!(net.read_byte().await.unwrap(), 0xD1);
                assert_eq!(net.read_int32().await.unwrap(), 1);
            }
            drop(server);
            while !mars.awaits_recovery() {
                tokio::task::yield_now().await;
            }
            let _ = net.receive_token(&ctx, None, None).await.unwrap();
            drop(net);

            // Call ONLY the targeted observer FIRST (never calling `admit_request` first!):
            match observer {
                "generation" => {
                    if class >= 20 {
                        assert_eq!(mars.current_generation(), 0, "{case}");
                        assert!(mars.is_dead() && !mars.awaits_recovery(), "{case}");
                    } else {
                        assert_ne!(mars.current_generation(), 0, "{case}");
                        assert!(!mars.is_dead() && mars.awaits_recovery(), "{case}");
                    }
                }
                "claim_internal_txn" => {
                    let res = mars.claim_internal_transaction(0);
                    if class >= 20 {
                        assert!(
                            matches!(res, Err(Error::ConnectionClosed(_))),
                            "{case}: {res:?}"
                        );
                    } else {
                        assert!(
                            res.is_ok(),
                            "{case}: BrokenIdle must allow claim_internal_txn: {res:?}"
                        );
                    }
                }
                "wait_until_idle" => {
                    let res = mars.wait_until_idle(None, None).await;
                    if class >= 20 {
                        assert!(
                            matches!(res, Err(Error::ConnectionClosed(_))),
                            "{case}: {res:?}"
                        );
                    } else {
                        assert!(
                            res.is_ok(),
                            "{case}: BrokenIdle must return Ok(()): {res:?}"
                        );
                    }
                }
                "try_prepare_reset" => {
                    let res = mars.try_prepare_reset(false);
                    if class >= 20 {
                        assert!(
                            matches!(res, Err(Error::ConnectionClosed(_))),
                            "{case}: {res:?}"
                        );
                    } else {
                        assert!(
                            matches!(res, Ok(g) if g > 0),
                            "{case}: BrokenIdle must bump generation: {res:?}"
                        );
                    }
                }
                "try_revoke_if_idle" => {
                    let res = mars.try_revoke_if_idle();
                    if class >= 20 {
                        assert!(
                            matches!(res, Err(Error::ConnectionClosed(_))),
                            "{case}: {res:?}"
                        );
                    } else {
                        assert!(
                            matches!(res, Ok(g) if g > 0),
                            "{case}: BrokenIdle must bump generation: {res:?}"
                        );
                    }
                }
                "admit_request" => {
                    let res = mars.admit_request(None, true, None, None).await;
                    if class >= 20 {
                        assert!(matches!(res, Err(Error::ConnectionClosed(_))), "{case}");
                    } else {
                        assert!(
                            matches!(res, Err(Error::SessionNotRecoverable(_))),
                            "{case}"
                        );
                    }
                }
                _ => unreachable!(),
            }
        }
    }
}

/// Regression (Round-15 Finding #3): lock-free `request_retire()` vs
/// `stage_fatal_failure` (on BOTH empty and nonempty `fatal_error` slot) and
/// vs `mark_dead_with_cell(Closed)` MUST always yield `Retired` when retirement
/// happened before publication (`!dead`), while plain `abort` preserves staged
/// `Io(ConnectionReset)` and late retirement preserves published `Io(ConnectionReset)`.
#[test]
fn lock_free_request_retire_beats_concurrent_stage_and_abort_races() {
    use crate::connection::transport::smp::shared::{FatalSmpError, SmpShared};

    // 1. Empty slot: `request_retire()` runs BEFORE `stage_fatal_failure(Io)`!
    let s1 = SmpShared::new();
    s1.request_retire();
    s1.stage_fatal_failure(FatalSmpError::io(
        "read",
        std::io::Error::new(std::io::ErrorKind::ConnectionReset, "rst"),
    ));
    assert!(matches!(
        s1.dead_error(),
        Error::ConnectionClosed(m) if m.contains("retired")
    ));
    s1.mark_dead(FatalSmpError::Closed("abort".into()));
    assert!(matches!(
        s1.dead_error(),
        Error::ConnectionClosed(m) if m.contains("retired")
    ));

    // 2. Nonempty slot: `stage_fatal_failure(Io)` runs BEFORE `request_retire()`!
    let s2 = SmpShared::new();
    s2.stage_fatal_failure(FatalSmpError::io(
        "read",
        std::io::Error::new(std::io::ErrorKind::ConnectionReset, "rst"),
    ));
    s2.request_retire();
    assert!(matches!(
        s2.dead_error(),
        Error::ConnectionClosed(m) if m.contains("retired")
    ));
    s2.mark_dead(FatalSmpError::Closed("abort".into()));
    assert!(matches!(
        s2.dead_error(),
        Error::ConnectionClosed(m) if m.contains("retired")
    ));

    // 3. Direct `abort` (`mark_dead(Closed)`) AFTER `request_retire()` on empty slot!
    let s3 = SmpShared::new();
    s3.request_retire();
    s3.mark_dead(FatalSmpError::Closed("abort".into()));
    assert!(matches!(
        s3.dead_error(),
        Error::ConnectionClosed(m) if m.contains("retired")
    ));

    // 4. Plain `abort` preserves staged `Io(ConnectionReset)`!
    let s4 = SmpShared::new();
    s4.stage_fatal_failure(FatalSmpError::io(
        "read",
        std::io::Error::new(std::io::ErrorKind::ConnectionReset, "rst"),
    ));
    s4.request_abort();
    s4.mark_dead(FatalSmpError::Closed("abort".into()));
    assert!(matches!(
        s4.dead_error(),
        Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset
    ));

    // 5. Late `request_retire()` AFTER publication (`dead == true`) preserves published `Io`!
    s4.request_retire();
    assert!(s4.retire_requested());
    assert!(matches!(
        s4.dead_error(),
        Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset
    ));

    // 6. Concurrent `mark_dead(Io)` vs lock-free `request_retire()` (#16.1, #17.4):
    // single `SeqCst` RMW on `lifecycle_bits` strictly couples the observed atomic
    // winner to the published error: `retire_won == true` -> `Retired`,
    // `retire_won == false` -> `Io(ConnectionReset)`.
    for _ in 0..64 {
        let s = Arc::new(SmpShared::new());
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let s_r = Arc::clone(&s);
        let b_r = Arc::clone(&barrier);
        let t = std::thread::spawn(move || {
            b_r.wait();
            s_r.request_retire_inner()
        });
        barrier.wait();
        s.mark_dead(FatalSmpError::io(
            "read",
            std::io::Error::new(std::io::ErrorKind::ConnectionReset, "rst"),
        ));
        let retire_won = t.join().unwrap();
        assert!(s.retire_requested());
        if retire_won {
            assert!(
                matches!(s.dead_error(), Error::ConnectionClosed(ref m) if m.contains("retired")),
                "retire linearized before mark_dead must publish Retired, got: {:?}",
                s.dead_error()
            );
        } else {
            assert!(
                matches!(s.dead_error(), Error::Io(ref e) if e.kind() == std::io::ErrorKind::ConnectionReset),
                "mark_dead linearized before retire must publish Io(ConnectionReset), got: {:?}",
                s.dead_error()
            );
        }
    }
}

/// Regression (Round-15 Finding #4): checking in or dropping a clean bare raw
/// transport or bare child IMMEDIATELY after inline EOF (`mux.probe_arrived() ==
/// Stopped`) on `current_thread` WITHOUT yielding to the driver MUST observe
/// `terminal_rx_finalized_clean() == true` and preserve `BrokenIdle` +
/// `!session_recovery_disabled()`, while partial-frame EOF or queued `DATA`
/// settles `BrokenUnrecoverable`.
#[test]
fn clean_inline_eof_before_driver_poll_preserves_broken_idle_across_raw_and_child() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (kind, payload_mode) in [
        ("raw_checkin", "empty"),
        ("child_checkin", "empty"),
        ("child_drop", "empty"),
        ("raw_checkin", "partial_eof"),
        ("child_checkin", "queued_data"),
    ] {
        let case = format!("kind={kind} payload_mode={payload_mode}");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux) = rt.block_on(async {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let mut syn = [0u8; SMP_HEADER_SIZE];
            enum Handle {
                Raw(NetworkTransport),
                Child(Box<TdsClient>),
            }
            let (handle, sid) = if kind == "raw_checkin" {
                let net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                server.read_exact(&mut syn).await.unwrap();
                (Handle::Raw(net), sid)
            } else {
                let child = mars.build_session_client(None).unwrap();
                let sid = child
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                server.read_exact(&mut syn).await.unwrap();
                (Handle::Child(child), sid)
            };
            if payload_mode == "partial_eof" {
                let mut hdr = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, 21, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut hdr);
                server.write_all(&hdr[..8]).await.unwrap();
            } else if payload_mode == "queued_data" {
                let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                assert!(mux.see_arrived().await, "{case}");
            }
            drop(server);
            // Inline EOF BEFORE driver runs!
            assert_eq!(
                mux.probe_arrived(),
                crate::connection::transport::smp::ReuseProbe::Stopped,
                "{case}"
            );
            // Check in / drop IMMEDIATELY WITHOUT yielding to driver!
            match (kind, handle) {
                ("raw_checkin", Handle::Raw(net)) => mars.checkin_session(net),
                ("child_checkin", Handle::Child(child)) => mars.checkin_client(child),
                ("child_drop", Handle::Child(child)) => drop(child),
                _ => unreachable!(),
            }
            // Now let driver run and publish failure hook!
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            while !mars.is_dead() && !mars.awaits_recovery() {
                assert!(std::time::Instant::now() < dl);
                tokio::task::yield_now().await;
            }
            (mars, mux)
        });
        drop(rt);
        drop(mux);
        if payload_mode == "empty" {
            assert!(
                !mars.is_dead() && mars.awaits_recovery() && !mars.session_recovery_disabled(),
                "{case}: clean inline EOF before driver poll must preserve BrokenIdle + recovery"
            );
        } else {
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "{case}: partial/queued payload must settle BrokenUnrecoverable"
            );
        }
    }
}

/// Regression (Round-15 Findings #5 & #10):
/// - Finding #5: `N = 40` vs `2N = 80` coalesced non-EOM `DONE(MORE)` packets
///   followed by EOM `COLMETADATA + ERROR(class)` in ONE SMP `DATA` frame scan
///   strictly O(1) constant bytes (`scan_2n == scan_n`), zero quadratic rescanning!
/// - Finding #10: zero-progress `working_buffer` compaction (polled & dropped
///   `read_bytes(&mut [0; 35])` after `DONE(MORE)`, moving `COLMETADATA + ERROR(20)`
///   to offset `0`) MUST still re-arm after `COLMETADATA` and retire on class 20
///   (while class-16 control stays live)!
#[tokio::test]
async fn multi_packet_coalesced_done_colmetadata_is_o1_and_compaction_catches_error20() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Part A (#5): N=40 vs 2N=80 coalesced non-EOM DONE(MORE) packets!
    let mut scan_counts = Vec::new();
    for (n_pkts, class) in [(40usize, 20u8), (80, 20), (40, 16)] {
        let case = format!("n_pkts={n_pkts} class={class}");
        let (client_stream, mut server) = duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let mut coalesced = Vec::new();
        for _ in 0..n_pkts {
            let mut p = tds_tabular_packet(&tds_done_token(0x0001, 0));
            p[1] = 0x00; // !EOM
            coalesced.extend_from_slice(&p);
        }
        let mut last_body = build_colmetadata_int4_for_test();
        last_body.extend_from_slice(&build_error_token_for_test(class));
        last_body.extend_from_slice(&tds_done_token(0x0002, 0));
        coalesced.extend_from_slice(&tds_tabular_packet(&last_body));

        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, coalesced.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&coalesced).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        let ctx = crate::io::token_stream::ParserContext::None(());
        for _ in 0..n_pkts {
            let t = net.receive_token(&ctx, None, None).await.unwrap();
            assert!(matches!(t, crate::token::tokens::Tokens::Done(_)));
        }
        let cm = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(cm, crate::token::tokens::Tokens::ColMetadata(_)));
        let (scan_bytes, _) = net.smp_rearm_perf_counters_for_test();
        if class == 20 {
            scan_counts.push(scan_bytes);
        }
        mars.checkin_session(net);
        assert_eq!(mars.is_dead(), class >= 20, "{case}");
    }
    assert_eq!(
        scan_counts[0], scan_counts[1],
        "N=40 vs 2N=80 coalesced DONE(MORE) packets must scan constant O(1) bytes: {scan_counts:?}"
    );

    // Part B (#10): zero-progress buffer compaction before `COLMETADATA`!
    for class in [20u8, 16u8] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let err_tok = build_error_token_for_test(class);
        let mut p1_body = tds_done_token(0x0001, 0).to_vec(); // 13 B
        p1_body.extend_from_slice(&build_colmetadata_int4_for_test()); // 13 B
        p1_body.extend_from_slice(&err_tok); // >= 21 B
        let mut p1 = tds_tabular_packet(&p1_body);
        p1[1] = 0x00; // !EOM
        let mut h1 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h1);
        server.write_all(&h1).await.unwrap();
        server.write_all(&p1).await.unwrap();
        assert!(mux.see_arrived().await);

        let ctx = crate::io::token_stream::ParserContext::None(());
        let t_done = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(t_done, crate::token::tokens::Tokens::Done(_)));

        // Force `working_buffer` compaction to offset 0 via a dropped `Pending`
        // `read_bytes` call larger than remaining bytes in P1!
        {
            use crate::io::packet_reader::TdsPacketReader;
            let mut scratch = vec![0u8; p1_body.len()];
            let fut = net.read_bytes(&mut scratch);
            tokio::pin!(fut);
            assert!(futures::poll!(&mut fut).is_pending());
        }

        let cm = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(cm, crate::token::tokens::Tokens::ColMetadata(_)));

        // Deliver P2 plain DONE_ERROR + FIN and check in!
        let p2 = tds_tabular_packet(&tds_done_token(0x0002, 0));
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, p2.len(), 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
        if class >= 20 {
            // `5114461635`: re-arm after `COLMETADATA` already retired `mux`!
            assert!(mux.is_dead(), "class={class}");
        } else {
            server.write_all(&h2).await.unwrap();
            server.write_all(&p2).await.unwrap();
            server.write_all(&fin).await.unwrap();
            assert!(mux.see_arrived().await);
        }

        mars.checkin_session(net);
        assert_eq!(mars.is_dead(), class >= 20, "class={class}");
    }
}

/// Regression (Round-15 Finding #7): when `ResetCarrierGuard::drop` pauses at
/// `before_rearm_lifecycle` after invalidating a `COLMETADATA + ERROR(class)`
/// reply, and the child consumes `COLMETADATA` during that pause (mirroring
/// `fatal_inbound` / advancing `scanner_sync_gen`), `with_rearm_allowed` MUST
/// refuse `InFlight -> Armed` and retire before child drop on class 20!
#[test]
fn with_rearm_allowed_retires_on_late_fatal_mirror_during_before_rearm_lifecycle_pause() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for class in [20u8, 16u8] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, _mux, _server, mut child, op, pause_hit_rx, pause_rel_tx) = rt.block_on(async {
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let disp = child.mars_disposition().unwrap();
            let sid = child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            // Queue COLMETADATA + ERROR(class) + DONE_ERROR + FIN (byte-0 scanner stops at COLMETADATA).
            let mut body = build_colmetadata_int4_for_test();
            body.extend_from_slice(&build_error_token_for_test(class));
            body.extend_from_slice(&tds_done_token(0x0002, 0));
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server.write_all(&fin).await.unwrap();
            assert!(mux.see_arrived().await);

            let (hit_tx, hit_rx) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            disp.arm_pause_before_rearm_lifecycle_for_test(hit_tx, rel_rx);
            (mars, mux, server, child, op, hit_rx, rel_tx)
        });

        let (sib_tx, sib_rx) = std::sync::mpsc::channel();
        let mars_sib = Arc::clone(&mars);
        let sib_task = rt.spawn(async move {
            let res = mars_sib.admit_request(None, true, None, None).await;
            let _ = sib_tx.send(res.map(|_| ()));
        });

        // Drop `op` -> scans up to COLMETADATA, invalidates, pauses at `before_rearm_lifecycle`!
        let op_dropper = std::thread::spawn(move || drop(op));
        pause_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // During pause, child consumes `COLMETADATA` (re-arming & mirroring `fatal_inbound` on class 20!).
        rt.block_on(async {
            let ctx = crate::io::token_stream::ParserContext::None(());
            let cm = child
                .transport
                .as_network_mut()
                .unwrap()
                .receive_token(&ctx, None, None)
                .await
                .unwrap();
            assert!(matches!(cm, crate::token::tokens::Tokens::ColMetadata(_)));
        });

        // Release guard while `child` is STILL ALIVE!
        pause_rel_tx.send(()).unwrap();
        op_dropper.join().unwrap();

        if class >= 20 {
            let sib_res = sib_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "class 20 late mirror must reject waiting sibling BEFORE child drop: {sib_res:?}"
            );
            assert!(mars.is_dead());
        } else {
            // Class 16: child advanced `scanner_sync_gen` while Open -> MUST stay
            // deferred (`Pending`) strictly BEFORE `checkin_client(child)`, then
            // admit cleanly once child disposes with zero retirement!
            rt.block_on(async {
                let probe_fut = mars.admit_request(None, true, None, None);
                tokio::pin!(probe_fut);
                assert!(
                    futures::poll!(&mut probe_fut).is_pending(),
                    "class 16 must remain deferred (Pending) before child disposal!"
                );
            });
            assert!(
                matches!(sib_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
                "class 16 waiting sibling must stay parked before child disposal"
            );
            mars.checkin_client(child);
            let sib_res = sib_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                sib_res.is_ok(),
                "class 16 control must stay live: {sib_res:?}"
            );
            assert!(!mars.is_dead());
            rt.block_on(sib_task).unwrap();
            drop(rt);
            continue;
        }
        rt.block_on(sib_task).unwrap();
        drop(child);
        drop(rt);
    }

    // Leg B (independent defense-in-depth oracle for #7): even while the
    // multiplexer itself is STILL LIVE, calling `disp.mark_fatal_inbound()`
    // during `before_rearm_lifecycle` pause MUST cause `with_rearm_allowed`
    // to refuse `InFlight -> Armed` and retire before child drop!
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, _server, child, op, disp, hit_rx, rel_tx) = rt.block_on(async {
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let disp = child.mars_disposition().unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let (hit_tx, hit_rx) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            disp.arm_pause_before_rearm_lifecycle_for_test(hit_tx, rel_rx);
            (mars, mux, server, child, op, disp, hit_rx, rel_tx)
        });
        let op_dropper = std::thread::spawn(move || drop(op));
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!mux.is_dead(), "mux stays live for defense-in-depth leg");
        disp.mark_fatal_inbound();
        rel_tx.send(()).unwrap();
        op_dropper.join().unwrap();
        assert!(
            mars.is_dead(),
            "with_rearm_allowed must retire on late fatal_inbound even while mux was still live"
        );
        drop(child);
        drop(rt);
    }
}

/// Regression (Round-15 Finding #8): when pre-admitted Checkout A pops a dirty
/// cached session (rollback + active txn `0x55AA`, OR fatal `ERROR(20)`), it
/// MUST reconcile under `lifecycle` BEFORE releasing `lifecycle`, so pre-admitted
/// Checkout B serializes on `lifecycle` (`waiting_count_for_test() >= 1`) and
/// fails with `Err(ConnectionClosed)` + zero `SYN` bytes instead of opening a
/// fresh session carrying the stale txn — while clean peer `FIN` admits B!
#[tokio::test]
async fn dirty_popped_checkout_reconciles_under_lifecycle_blocking_sibling_checkout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for mode in ["rollback_active_txn", "fatal_error20", "clean_peer_fin"] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        // Populate sole cached session.
        let net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        mars.checkin_session(net);
        assert_eq!(mars.cached_session_count(), 1);

        if mode == "rollback_active_txn" {
            mars.txn_state
                .lock()
                .unwrap()
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
                .unwrap();
        }
        let op_a = mars.admit_request(None, true, None, None).await.unwrap();
        let op_b = mars.admit_request(None, true, None, None).await.unwrap();

        match mode {
            "rollback_active_txn" => {
                let mut body = vec![0xE3, 0x0B, 0x00, 0x0A, 0x00, 0x08];
                body.extend_from_slice(&0x55AAu64.to_le_bytes());
                body.extend_from_slice(&tds_done_token(0x0000, 0));
                let pkt = tds_tabular_packet(&body);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
            }
            "fatal_error20" => {
                let mut body = build_error_token_for_test(20);
                body.extend_from_slice(&tds_done_token(0x0002, 0));
                let pkt = tds_tabular_packet(&body);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
            }
            "clean_peer_fin" => {
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&fin).await.unwrap();
            }
            _ => unreachable!(),
        }
        assert!(mux.see_arrived().await, "{mode}");

        // Pause Checkout A right inside `reconcile_rejected_cached_entry_locked` (UNDER `lifecycle`!).
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *mars.before_reconcile_rejected_for_test.lock().unwrap() = Some(Box::new(move || {
            hit_tx.send(()).unwrap();
            rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }));

        let mars_a = Arc::clone(&mars);
        let thread_a = std::thread::spawn(move || {
            let r = mars_a.build_admitted_client(&op_a);
            drop(op_a);
            r.map(|_| ())
        });
        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Checkout A must pause inside under-lifecycle reconciliation");

        // Launch pre-admitted Checkout B WHILE A holds `lifecycle`!
        let (b_tx, b_rx) = std::sync::mpsc::channel();
        let mars_b = Arc::clone(&mars);
        let thread_b = std::thread::spawn(move || {
            let r = mars_b.build_admitted_client(&op_b);
            drop(op_b);
            let _ = b_tx.send(r.map(|_| ()));
        });
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while mars.lifecycle.waiting_count_for_test() < 1 {
            assert!(
                matches!(b_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)),
                "{mode}: Checkout B must NOT race past Checkout A's under-lifecycle reconciliation"
            );
            assert!(std::time::Instant::now() < dl);
            std::thread::yield_now();
        }
        rel_tx.send(()).unwrap();

        let res_a = thread_a.join().unwrap();
        let res_b = b_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        thread_b.join().unwrap();
        if mode == "clean_peer_fin" {
            assert!(
                res_a.is_ok() && res_b.is_ok(),
                "{mode}: clean peer FIN must succeed"
            );
            assert!(!mars.is_dead(), "{mode}");
        } else {
            assert!(
                matches!(res_a, Err(Error::ConnectionClosed(_)))
                    && matches!(res_b, Err(Error::ConnectionClosed(_))),
                "{mode}: both checkouts must fail with ConnectionClosed: A={res_a:?}, B={res_b:?}"
            );
            assert!(mars.is_dead(), "{mode}");
            let mut buf = [0u8; 64];
            match tokio::time::timeout(Duration::from_millis(10), server.read(&mut buf)).await {
                Ok(Ok(0)) | Err(_) => {}
                other => {
                    panic!("{mode}: refused Checkout B emitted unexpected wire bytes: {other:?}")
                }
            }
        }
    }
}

/// Regression (Round-15 Finding #9): peer half-close EOF observed in
/// `poll_drain_shutdown_reads` during a pending graceful shutdown MUST set
/// `peer_eof_observed` so `try_prepare_reset(false)` refuses to wipe an active
/// transaction descriptor (`0x55AA`) into `BrokenIdle` (vs idle control).
#[test]
fn shutdown_drain_eof_blocks_try_prepare_reset_preserving_active_txn() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct ShutdownDrainEofStream {
        shutdown_pending: Arc<AtomicBool>,
        shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        drain_eof_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        deliver_eof: Arc<AtomicBool>,
    }
    impl AsyncRead for ShutdownDrainEofStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.deliver_eof.load(Ordering::Acquire) {
                if let Some(tx) = self.drain_eof_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }
    impl AsyncWrite for ShutdownDrainEofStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.shutdown_pending.load(Ordering::Acquire) {
                self.deliver_eof.store(true, Ordering::Release);
                *self.shutdown_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "shutdown failed",
                )))
            }
        }
    }
    impl Stream for ShutdownDrainEofStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for with_active_txn in [true, false] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let shutdown_pending = Arc::new(AtomicBool::new(true));
        let deliver_eof = Arc::new(AtomicBool::new(false));
        let shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (eof_tx, eof_rx) = std::sync::mpsc::channel();
        let (mux, mars, sd_task) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(ShutdownDrainEofStream {
                    shutdown_pending: Arc::clone(&shutdown_pending),
                    shutdown_waker: Arc::clone(&shutdown_waker),
                    drain_eof_tx: std::sync::Mutex::new(Some(eof_tx)),
                    deliver_eof: Arc::clone(&deliver_eof),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            if with_active_txn {
                mars.txn_state
                    .lock()
                    .unwrap()
                    .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0x55AA, true)
                    .unwrap();
            }
            let mux_c = Arc::clone(&mux);
            let sd_task = tokio::spawn(async move { mux_c.shutdown(true).await });
            (mux, mars, sd_task)
        });

        // Wait until `poll_drain_shutdown_reads` has observed peer EOF while `poll_shutdown` is still Pending!
        eof_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("poll_drain_shutdown_reads must observe peer EOF");
        // Ensure driver finished the poll_drain_shutdown_reads turn and released cell.
        let cell = mux.read_cell().unwrap();
        let _free = cell.lock_io();
        drop(_free);
        drop(cell);

        let err = mars.try_prepare_reset(false);
        assert!(
            matches!(err, Err(Error::ConnectionClosed(_))),
            "with_active_txn={with_active_txn}: reset after shutdown-drain EOF must fail: {err:?}"
        );
        if with_active_txn {
            assert_eq!(mars.txn_state.lock().unwrap().descriptor(), 0x55AA);
        }

        // Complete `poll_shutdown` -> Err(BrokenPipe).
        shutdown_pending.store(false, Ordering::Release);
        if let Some(w) = shutdown_waker.lock().unwrap().take() {
            w.wake();
        }
        let sd_res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), sd_task).await })
            .unwrap()
            .unwrap();
        assert!(matches!(sd_res, Err(Error::Io(_))));
        drop(rt);
        drop(mux);
        if with_active_txn {
            assert!(mars.is_dead() && !mars.awaits_recovery());
        } else {
            assert!(!mars.is_dead() && mars.awaits_recovery());
        }
    }
}

/// Regression (Round-15 Finding #12): both `drain_remaining_cmds` (abort before
/// dequeue) AND `poll_teardown_cmds` (graceful shutdown teardown) MUST check
/// same-SID `io.rx` prefix evidence when refusing a queued tracked start so
/// `was_refused_dirty()` matches `stamp_cmd` (vs unrelated-SID prefix control)!
#[test]
fn drain_and_teardown_cmds_preserve_same_sid_rx_prefix_dirty_refusal() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

    struct SharedPrefixStream {
        prefix: Arc<std::sync::Mutex<Option<Vec<u8>>>>,
        read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        shutdown_pending: Arc<AtomicBool>,
        shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        shutdown_entered_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }
    impl AsyncRead for SharedPrefixStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(bytes) = self.prefix.lock().unwrap().take() {
                buf.put_slice(&bytes);
                Poll::Ready(Ok(()))
            } else {
                *self.read_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
    impl AsyncWrite for SharedPrefixStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if let Some(tx) = self.shutdown_entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if self.shutdown_pending.load(Ordering::Acquire) {
                *self.shutdown_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }
    }
    impl Stream for SharedPrefixStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for (path, same_sid) in [
        ("drain_remaining_cmds", true),
        ("drain_remaining_cmds", false),
        ("poll_teardown_cmds", true),
        ("poll_teardown_cmds", false),
    ] {
        let case = format!("path={path} same_sid={same_sid}");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        if path == "poll_teardown_cmds" {
            rt.block_on(async {
                let read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
                    Arc::new(std::sync::Mutex::new(None));
                let shutdown_pending = Arc::new(AtomicBool::new(true));
                let shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
                    Arc::new(std::sync::Mutex::new(None));
                let shared_prefix: Arc<std::sync::Mutex<Option<Vec<u8>>>> =
                    Arc::new(std::sync::Mutex::new(None));
                let (sd_tx, sd_rx) = std::sync::mpsc::channel();
                let mux = SmpMultiplexer::start(
                    Box::new(SharedPrefixStream {
                        prefix: Arc::clone(&shared_prefix),
                        read_waker: Arc::clone(&read_waker),
                        shutdown_pending: Arc::clone(&shutdown_pending),
                        shutdown_waker: Arc::clone(&shutdown_waker),
                        shutdown_entered_tx: std::sync::Mutex::new(Some(sd_tx)),
                    }),
                    INITIAL_SMP_WINDOW,
                );
                let s1 = Arc::new(mux.open_session().unwrap());
                let sid = s1.sid();
                let target_sid = if same_sid { sid } else { sid.wrapping_add(44) };
                let mut hdr = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(target_sid, 21, 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut hdr);
                *shared_prefix.lock().unwrap() = Some(hdr[..8].to_vec());
                if let Some(w) = read_waker.lock().unwrap().take() {
                    w.wake();
                }
                let dl_rx = std::time::Instant::now() + Duration::from_secs(5);
                loop {
                    let _ = mux.probe_arrived();
                    if mux.read_cell().unwrap().lock_io().rx().len() == 8 {
                        break;
                    }
                    assert!(std::time::Instant::now() < dl_rx, "{case}");
                    tokio::task::yield_now().await;
                }

                // Hold `cell` while queuing `Shutdown` (#0) strictly ahead of
                // `DATA` (#1): `s1` is still `Established` when `DATA` enqueues,
                // and once `cell` drops, `SmpDriver` processes `Shutdown` (#0),
                // parks in `poll_shutdown` (`Poll::Pending`), and refuses `DATA`
                // (#1) strictly inside `poll_teardown_cmds` (never `stamp_cmd`,
                // never `drain_remaining_cmds`)!
                let cell = mux.read_cell().unwrap();
                let held = cell.lock_io();
                let sd_fut = mux.shutdown(true);
                tokio::pin!(sd_fut);
                assert!(
                    futures::poll!(&mut sd_fut).is_pending(),
                    "{case}: Shutdown must enqueue synchronously and park"
                );
                let handle_slot: Arc<
                    std::sync::Mutex<
                        Option<crate::connection::transport::smp::shared::TrackedSendHandle>,
                    >,
                > = Arc::new(std::sync::Mutex::new(None));
                let hs = Arc::clone(&handle_slot);
                let (enq_tx, enq_rx) = std::sync::mpsc::channel();
                let enq_slot = std::sync::Mutex::new(Some(enq_tx));
                let s_c = Arc::clone(&s1);
                let send_task = tokio::spawn(async move {
                    s_c.send_data_gated(
                        b"tracked",
                        None,
                        None,
                        crate::connection::transport::smp::SendOptions {
                            await_write: true,
                            inline: false,
                            require_drained: true,
                            track_stamp_refusal: true,
                        },
                        None,
                        move |h| {
                            *hs.lock().unwrap() = h;
                            if let Some(tx) = enq_slot.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        },
                    )
                    .await
                });
                enq_rx.recv_timeout(Duration::from_secs(5)).unwrap();

                // Release `cell`: driver processes `Shutdown`, enters `poll_shutdown`
                // (`Poll::Pending`), and refuses `DATA` in `poll_teardown_cmds`!
                drop(held);
                drop(cell);
                sd_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("driver must enter poll_shutdown");

                let res = tokio::time::timeout(Duration::from_secs(5), send_task)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(res, Err(Error::ConnectionClosed(_))), "{case}: {res:?}");
                // Assert STILL inside `poll_loop` (`poll_teardown_cmds` refused it, NOT `drain_remaining_cmds`!)
                assert!(
                    mux.read_cell().is_some(),
                    "{case}: refusal must come from poll_teardown_cmds while poll_shutdown is Pending"
                );
                let handle = handle_slot.lock().unwrap().clone().unwrap();
                assert!(handle.was_refused(), "{case}");
                assert_eq!(
                    handle.was_refused_dirty(),
                    same_sid,
                    "{case}: poll_teardown_cmds must preserve same-SID io.rx prefix dirty refusal"
                );
                // Release `poll_shutdown` and clean up.
                shutdown_pending.store(false, Ordering::Release);
                if let Some(w) = shutdown_waker.lock().unwrap().take() {
                    w.wake();
                }
                let _ = tokio::time::timeout(Duration::from_secs(5), sd_fut).await;
            });
            continue;
        }
        rt.block_on(async {
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let s1 = Arc::new(mux.open_session().unwrap());
            let sid = s1.sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            // Buffer an 8-byte nonempty DATA prefix in `io.rx`!
            let target_sid = if same_sid { sid } else { sid.wrapping_add(44) };
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(target_sid, 21, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut hdr);
            server.write_all(&hdr[..8]).await.unwrap();
            let dl_rx = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let _ = mux.probe_arrived();
                if mux.read_cell().unwrap().lock_io().rx().len() == 8 {
                    break;
                }
                assert!(std::time::Instant::now() < dl_rx, "{case}");
                tokio::task::yield_now().await;
            }

            // Hold cell so queued tracked start sits in `cmd_rx` unstamped until abort!
            let cell = mux.read_cell().unwrap();
            let held = cell.lock_io();
            let handle_slot: Arc<
                std::sync::Mutex<
                    Option<crate::connection::transport::smp::shared::TrackedSendHandle>,
                >,
            > = Arc::new(std::sync::Mutex::new(None));
            let hs = Arc::clone(&handle_slot);
            let (enq_tx, enq_rx) = std::sync::mpsc::channel();
            let enq_slot = std::sync::Mutex::new(Some(enq_tx));
            let s_c = Arc::clone(&s1);

            let send_task = tokio::spawn(async move {
                s_c.send_data_gated(
                    b"tracked",
                    None,
                    None,
                    crate::connection::transport::smp::SendOptions {
                        await_write: true,
                        inline: false,
                        require_drained: true,
                        track_stamp_refusal: true,
                    },
                    None,
                    move |h| {
                        *hs.lock().unwrap() = h;
                        if let Some(tx) = enq_slot.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                    },
                )
                .await
            });
            enq_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            mux.abort();
            drop(held);
            drop(cell);

            let res = tokio::time::timeout(Duration::from_secs(5), send_task)
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(res, Err(Error::ConnectionClosed(_))),
                "{case}: {res:?}"
            );
            let handle = handle_slot.lock().unwrap().clone().unwrap();
            assert!(handle.was_refused(), "{case}");
            assert_eq!(
                handle.was_refused_dirty(),
                same_sid,
                "{case}: same-SID io.rx prefix must mark tracked start refused-dirty"
            );
        });
    }
}

/// Regression (Round-15 Finding #14): pausing `dispatch_frame` right before
/// `entry.core.lock()` (after `io.rx` already split/advanced a complete `DATA`
/// frame), calling `mux.abort()`, reading the empty SID (-> terminal `Err`),
/// and releasing `dispatch_frame` MUST NOT push payload into `recv_queue`
/// (`Err -> Err`!), MUST set `had_truncated_rx_on_failure()`, and MUST settle
/// `BrokenUnrecoverable` (never `BrokenIdle`) — vs already-queued `data -> Err` control!
#[test]
fn dispatch_frame_under_core_death_toctou_never_delivers_after_error_and_retires() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Leg A: pause right before `entry.core.lock()` -> abort -> read Err -> release -> STILL Err + BrokenUnrecoverable!
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, session, hit_rx, rel_tx) = rt.block_on(async {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let session = mux.open_session().unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let (hit_tx, hit_rx) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            session.set_before_dispatch_core_lock_for_test(move || {
                hit_tx.send(()).unwrap();
                rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            (mars, mux, server, session, hit_rx, rel_tx)
        });

        let sid = session.sid();
        let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        rt.block_on(async {
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
        });
        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("dispatch_frame must pause strictly before entry.core.lock()");

        // Abort while driver is paused inside `dispatch_frame` (after `io.rx` advanced!).
        mux.abort();
        // First read sees terminal error (`Err`).
        let r1 = rt.block_on(session.recv_data());
        assert!(
            matches!(r1, Err(Error::ConnectionClosed(_))),
            "first read: {r1:?}"
        );

        // Release `dispatch_frame`: under-core check MUST discard frame and mark truncated RX!
        rel_tx.send(()).unwrap();
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while mux.read_cell().is_some() {
            assert!(std::time::Instant::now() < dl);
            std::thread::yield_now();
        }
        // Second read MUST STILL return `Err` (never payload after error)!
        let r2 = rt.block_on(session.recv_data());
        assert!(
            matches!(r2, Err(Error::ConnectionClosed(_))),
            "second read after terminal Err must NEVER return payload: {r2:?}"
        );
        assert!(mux.had_truncated_rx_on_failure());
        assert!(mars.is_dead() && !mars.awaits_recovery());
        drop(rt);
    }

    // Leg B control: frame already queued BEFORE `mux.abort()` stays readable (`data -> Err`).
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (mars, mut server) = recoverable_mars();
            let mux = Arc::clone(&mars.multiplexer.lock().unwrap());
            let session = mux.open_session().unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(session.sid(), pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            assert!(mux.see_arrived().await);
            mux.abort();
            assert!(session.recv_data().await.unwrap().is_some());
            assert!(matches!(
                session.recv_data().await,
                Err(Error::ConnectionClosed(_))
            ));
        });
    }
}

/// Regression (Round-15 Finding #15): pausing an outbound reset carrier *inside*
/// inline `poll_flush` (after the stream accepted the reset bytes!) or right
/// before releasing `entry.core` on a queued send, then dropping `AdmittedMarsOp`
/// concurrently on another thread, MUST observe `dispatched == true` and fail
/// closed (`BrokenUnrecoverable`) — NEVER re-arming and handing a second sibling
/// a duplicate reset before ACK!
#[test]
fn outbound_reset_carrier_publishes_dispatched_before_inline_flush_and_queue_handoff() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    type Pause = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
    struct PauseResetFlushStream {
        syn_flushed_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        arm_flush_pause: Arc<AtomicBool>,
        pause: std::sync::Mutex<Option<Pause>>,
    }
    impl AsyncRead for PauseResetFlushStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }
    impl AsyncWrite for PauseResetFlushStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.arm_flush_pause.load(Ordering::Acquire)
                && let Some((hit_tx, rel_rx)) = self.pause.lock().unwrap().take()
            {
                hit_tx.send(()).unwrap();
                rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                return Poll::Ready(Ok(()));
            }
            if let Some(tx) = self.syn_flushed_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for PauseResetFlushStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for mode in ["inline_flush_pause", "queued_handoff_pause"] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let arm_flush_pause = Arc::new(AtomicBool::new(false));
        let (syn_tx, syn_rx) = std::sync::mpsc::channel();
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let (mars, mux, mut client, op) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(PauseResetFlushStream {
                    syn_flushed_tx: std::sync::Mutex::new(Some(syn_tx)),
                    arm_flush_pause: Arc::clone(&arm_flush_pause),
                    pause: std::sync::Mutex::new(Some((hit_tx, rel_rx))),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let client = mars.build_admitted_client(&op).unwrap();
            syn_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            // Ensure cell is free so inline path runs for `inline_flush_pause`.
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            (mars, mux, client, op)
        });

        let sib_task = {
            let m = Arc::clone(&mars);
            rt.spawn(async move { m.admit_request(None, true, None, None).await })
        };

        arm_flush_pause.store(true, Ordering::Release);
        if mode == "queued_handoff_pause" {
            // Hold cell across `try_enqueue_data`, wait until atomic `dispatch_gate`
            // flips to `CARRIER_DISPATCHED` under `entry.core`, and drop `op`
            // BEFORE releasing `cell` (proving queued dispatch commitment is
            // visible right at `core` handoff, before driver flush!).
            let cell_for_queue = mux.read_cell().unwrap();
            let guard_for_queue = cell_for_queue.lock_io();
            let send_task = rt.spawn(async move {
                let mut req = tds_tabular_packet(b"q");
                req[0] = PacketType::SqlBatch as u8;
                req[1] |= PacketStatusFlags::ResetConnection as u8;
                let _ = client.transport.as_network_mut().unwrap().send(&req).await;
                client
            });
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            while !op
                .reset_guard
                .as_ref()
                .is_some_and(|g| g.is_dispatched_for_test())
                || mux.data_frame_paths().1 == 0
            {
                assert!(std::time::Instant::now() < dl);
                std::thread::yield_now();
            }
            drop(op);
            assert!(
                mars.is_dead(),
                "{mode}: dropping dispatched queued reset carrier at core handoff must retire!"
            );
            drop(guard_for_queue);
            drop(cell_for_queue);
            // Release flush pause if driver entered it before seeing abort.
            let _ = rel_tx.send(());
            let sib_res = rt
                .block_on(async { tokio::time::timeout(Duration::from_secs(5), sib_task).await })
                .unwrap()
                .unwrap();
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{mode}: waiting sibling must NOT receive a duplicate reset!"
            );
            let client = rt.block_on(send_task).unwrap();
            assert_eq!(
                mux.data_frame_paths(),
                (0, 1),
                "{mode}: must take queued path"
            );
            mars.checkin_client(client);
            drop(mux);
            drop(rt);
            continue;
        }
        let send_task = rt.spawn(async move {
            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            req[1] |= PacketStatusFlags::ResetConnection as u8;
            let _ = client.transport.as_network_mut().unwrap().send(&req).await;
            client
        });

        // Wait until stream has ACCEPTED the reset bytes and is paused in `poll_flush`!
        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reset carrier must pause in poll_flush after submitting bytes");
        assert!(
            op.reset_guard.as_ref().unwrap().is_dispatched_for_test(),
            "inline write must publish dispatched == true BEFORE poll_flush!"
        );

        // Drop `op` concurrently while reset bytes are paused in `poll_flush`!
        drop(op);
        assert!(
            mars.is_dead(),
            "{mode}: dropping dispatched reset carrier mid-flush must retire, NOT re-arm!"
        );
        rel_tx.send(()).unwrap();

        let sib_res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), sib_task).await })
            .unwrap()
            .unwrap();
        assert!(
            matches!(sib_res, Err(Error::ConnectionClosed(_))),
            "{mode}: waiting sibling must NOT receive a duplicate reset!"
        );
        let client = rt.block_on(send_task).unwrap();
        assert_eq!(
            mux.data_frame_paths(),
            (1, 0),
            "{mode}: must take inline path"
        );
        mars.checkin_client(client);
        drop(mux);
        drop(rt);
    }
}

/// Regression (Round-16 Finding #1): peer half-close EOF observed in
/// `poll_drain_shutdown_reads` during graceful teardown (wedged `FIN` write,
/// wedged `FIN` flush, OR wedged `poll_shutdown`) MUST NOT block
/// `poll_teardown_cmds` from receiving `shutdown(false)` escalation — BOTH
/// shutdown waiters must resolve promptly with errors instead of hanging!
#[test]
fn eof_half_close_during_teardown_still_allows_ungraceful_shutdown_escalation() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum WedgeAt {
        FinWrite,
        FinFlush,
        Shutdown,
    }
    struct WedgedTeardownStream {
        wedge: WedgeAt,
        writes: Arc<std::sync::atomic::AtomicUsize>,
        syn_flushed: Arc<AtomicBool>,
        deliver_eof: Arc<AtomicBool>,
        eof_delivered_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        wedged_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }
    impl AsyncRead for WedgedTeardownStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.deliver_eof.load(Ordering::Acquire) {
                if let Some(tx) = self.eof_delivered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                Poll::Ready(Ok(()))
            } else {
                *self.read_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
    impl AsyncWrite for WedgedTeardownStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let n = self.writes.fetch_add(1, Ordering::AcqRel) + 1;
            // Write #1 is SYN; write #2 is graceful teardown's FIN.
            if n >= 2 && self.wedge == WedgeAt::FinWrite {
                if let Some(tx) = self.wedged_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                return Poll::Pending;
            }
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let n = self.writes.load(Ordering::Acquire);
            if n >= 2 && self.wedge == WedgeAt::FinFlush {
                if let Some(tx) = self.wedged_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                return Poll::Pending;
            }
            if n == 1 {
                self.syn_flushed.store(true, Ordering::Release);
            }
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.wedge == WedgeAt::Shutdown {
                if let Some(tx) = self.wedged_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                return Poll::Pending;
            }
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for WedgedTeardownStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for (name, wedge) in [
        ("fin_write", WedgeAt::FinWrite),
        ("fin_flush", WedgeAt::FinFlush),
        ("poll_shutdown", WedgeAt::Shutdown),
    ] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let syn_flushed = Arc::new(AtomicBool::new(false));
            let deliver_eof = Arc::new(AtomicBool::new(false));
            let read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
                Arc::new(std::sync::Mutex::new(None));
            let (eof_tx, eof_rx) = std::sync::mpsc::channel();
            let (wedge_tx, wedge_rx) = std::sync::mpsc::channel();
            let mux = SmpMultiplexer::start(
                Box::new(WedgedTeardownStream {
                    wedge,
                    writes: Arc::clone(&writes),
                    syn_flushed: Arc::clone(&syn_flushed),
                    deliver_eof: Arc::clone(&deliver_eof),
                    eof_delivered_tx: std::sync::Mutex::new(Some(eof_tx)),
                    read_waker: Arc::clone(&read_waker),
                    wedged_tx: std::sync::Mutex::new(Some(wedge_tx)),
                }),
                INITIAL_SMP_WINDOW,
            );
            let _s1 = mux.open_session().unwrap();
            // Wait until initial SYN flushed completely!
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            while !syn_flushed.load(Ordering::Acquire) {
                assert!(std::time::Instant::now() < dl);
                tokio::task::yield_now().await;
            }
            // Start graceful shutdown and wait until it wedges inside teardown,
            // THEN deliver peer half-close EOF via `poll_drain_shutdown_reads`!
            let mux_g = Arc::clone(&mux);
            let graceful_task = tokio::spawn(async move { mux_g.shutdown(true).await });
            wedge_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|e| panic!("{name}: must wedge in teardown: {e}"));
            deliver_eof.store(true, Ordering::Release);
            if let Some(w) = read_waker.lock().unwrap().take() {
                w.wake();
            }
            eof_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|e| {
                    panic!("{name}: poll_drain_shutdown_reads must observe EOF: {e}")
                });
            // Ensure driver returned `Pending` after observing EOF (`peer_read_eof == true`).
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            drop(cell);

            // Now escalate with ungraceful `shutdown(false)`: BOTH waiters MUST
            // resolve promptly with errors instead of hanging forever!
            let ungraceful_res = tokio::time::timeout(Duration::from_secs(3), mux.shutdown(false))
                .await
                .unwrap_or_else(|_| panic!("{name}: shutdown(false) hung after half-close EOF!"));
            let graceful_res = tokio::time::timeout(Duration::from_secs(3), graceful_task)
                .await
                .unwrap_or_else(|_| {
                    panic!("{name}: graceful shutdown waiter hung after escalation!")
                })
                .unwrap();
            assert!(
                matches!(ungraceful_res, Err(Error::ConnectionClosed(_))),
                "{name}: ungraceful waiter: {ungraceful_res:?}"
            );
            assert!(
                matches!(graceful_res, Err(Error::ConnectionClosed(_))),
                "{name}: graceful waiter: {graceful_res:?}"
            );
        });
    }
}

/// Regression (Round-16 Finding #2): when `inbound_fatal_scanner.found` is
/// ALREADY latched on entry to `rearm_smp_fatal_scanner_at_token_boundary`
/// (e.g. `COLMETADATA + DONE(0x0102)` or `COLMETADATA + ERROR(20) + DONE(0x0102)`),
/// `receive_token(COLMETADATA)` MUST still call `mark_connection_broken()`
/// immediately so siblings fail right after `COLMETADATA` while buffered
/// diagnostics stay readable (vs plain `DONE(0x0002)` control).
#[tokio::test]
async fn already_latched_done_srverror_retires_immediately_after_colmetadata() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for case in [
        "done_srverror_only",
        "error20_plus_done_srverror",
        "plain_done_control",
    ] {
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let mut sibling = mars.checkout_session().unwrap();
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        let mut body = build_colmetadata_int4_for_test();
        if case == "error20_plus_done_srverror" {
            body.extend_from_slice(&build_error_token_for_test(20));
        }
        let done_status = if case == "plain_done_control" {
            0x0002u16
        } else {
            0x0102u16
        };
        body.extend_from_slice(&tds_done_token(done_status, 0));
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        let ctx = crate::io::token_stream::ParserContext::None(());
        let cm = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(cm, crate::token::tokens::Tokens::ColMetadata(_)));

        let expect_fatal = case != "plain_done_control";
        if expect_fatal {
            assert!(
                mux.is_dead(),
                "{case}: pre-latched DONE_SRVERROR must retire mux immediately after COLMETADATA"
            );
            assert!(
                matches!(sibling.send(&req).await, Err(Error::ConnectionClosed(_))),
                "{case}: sibling send must fail immediately after COLMETADATA"
            );
            assert!(
                matches!(
                    mars.admit_request(None, true, None, None).await,
                    Err(Error::ConnectionClosed(_))
                ),
                "{case}: sibling admission must fail immediately after COLMETADATA"
            );
        } else {
            assert!(!mux.is_dead(), "{case}: plain DONE control must stay live");
            sibling.send(&req).await.unwrap();
            let _ = read_peer_frame(&mut server).await;
        }
        // Buffered diagnostics remain readable!
        if case == "error20_plus_done_srverror" {
            let err = net.receive_token(&ctx, None, None).await.unwrap();
            assert!(matches!(err, crate::token::tokens::Tokens::Error(_)));
        }
        let done = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(done, crate::token::tokens::Tokens::Done(_)));
        mars.checkin_session(net);
        drop(sibling);
        assert_eq!(mars.is_dead(), expect_fatal, "{case}");
    }
}

/// Regression (Round-16 Findings #3, #10 & Copilot `thread:5114772698`):
/// 1. Commit-wins-first: pause `ResetCarrierGuard::drop` at `before_rearm_lifecycle`,
///    let the child dispatch the reset (inline AND queued), then resume guard ->
///    guard observes `CARRIER_DISPATCHED`, refuses `Armed`, and retires (zero
///    duplicate reset to waiting sibling!).
/// 2. Guard-wins-first: `ResetCarrierGuard::drop` seals `CARRIER_RELEASED` and
///    re-arms BEFORE the orphaned child attempts an inline OR queued reset send ->
///    child's send is refused with `Err(ConnectionClosed)`, zero wire bytes, and
///    credit released!
/// 3. Re-entrant `on_enqueued` callback (#10): invoking `session.state()` inside
///    `send_data_with_hook` on BOTH inline and queued paths completes cleanly
///    with zero `entry.core` / `SmpReadCell` self-deadlock!
#[test]
fn outbound_reset_vs_guard_before_rearm_lifecycle_single_atomic_winner_and_reentrant_hook() {
    use tokio::io::AsyncReadExt;

    // 1. Commit-wins-first during `before_rearm_lifecycle` (inline AND queued)!
    for inline in [true, false] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, mut child, op, hit_rx, rel_tx) = rt.block_on(async {
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let disp = child.mars_disposition().unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            drop(cell);
            let (hit_tx, hit_rx) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            disp.arm_pause_before_rearm_lifecycle_for_test(hit_tx, rel_rx);
            (mars, mux, server, child, op, hit_rx, rel_tx)
        });

        let sib_task = {
            let m = Arc::clone(&mars);
            rt.spawn(async move { m.admit_request(None, true, None, None).await })
        };
        let dropper = std::thread::spawn(move || drop(op));
        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("guard must pause at before_rearm_lifecycle");

        // Child commits reset while guard is paused!
        let send_task = if inline {
            rt.spawn(async move {
                let mut req = tds_tabular_packet(b"q");
                req[0] = PacketType::SqlBatch as u8;
                req[1] |= PacketStatusFlags::ResetConnection as u8;
                child
                    .transport
                    .as_network_mut()
                    .unwrap()
                    .send(&req)
                    .await
                    .unwrap();
                child
            })
        } else {
            let cell = mux.read_cell().unwrap();
            let held = cell.lock_io();
            let t = rt.spawn(async move {
                let mut req = tds_tabular_packet(b"q");
                req[0] = PacketType::SqlBatch as u8;
                req[1] |= PacketStatusFlags::ResetConnection as u8;
                let _ = child.transport.as_network_mut().unwrap().send(&req).await;
                child
            });
            // Wait until queued send claims the path and releases `core`!
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            while mux.data_frame_paths().1 == 0 {
                assert!(std::time::Instant::now() < dl);
                std::thread::yield_now();
            }
            drop(held);
            drop(cell);
            t
        };
        // Read the committed reset frame on server so `inline` send completes cleanly.
        let frame = rt.block_on(read_peer_frame(&mut server));
        assert!(!frame.1.is_empty());
        let child = rt.block_on(send_task).unwrap();
        assert_eq!(
            mux.data_frame_paths(),
            if inline { (1, 0) } else { (0, 1) },
            "inline={inline}: path mismatch"
        );

        // Resume guard: MUST see `CARRIER_DISPATCHED` and retire (NEVER `Armed`)!
        rel_tx.send(()).unwrap();
        dropper.join().unwrap();
        assert!(
            mars.is_dead(),
            "inline={inline}: guard resuming after child dispatch must retire!"
        );
        let sib_res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), sib_task).await })
            .unwrap()
            .unwrap();
        assert!(
            matches!(sib_res, Err(Error::ConnectionClosed(_))),
            "inline={inline}: sibling must NOT get duplicate reset"
        );
        mars.checkin_client(child);
        drop(rt);
    }

    // 2. Guard-wins-first: orphaned child's subsequent inline AND queued reset
    //    send is rejected BEFORE writing any wire byte (zero duplicate reset)!
    for inline in [true, false] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let mut child = mars.build_admitted_client(&op).unwrap();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            drop(cell);

            // Guard drops and seals `CARRIER_RELEASED` FIRST!
            drop(op);
            assert!(!mars.is_dead(), "inline={inline}: clean undispatched re-arm stays live");
            // Sibling validly claims the re-armed reset!
            let sib_op = mars.admit_request(None, true, None, None).await.unwrap();
            assert!(sib_op.reset_guard.is_some());

            // Orphaned child now tries to send its reset (inline vs queued): MUST be rejected
            // with zero wire bytes emitted!
            let send_res = if inline {
                let mut req = tds_tabular_packet(b"stale-reset");
                req[0] = PacketType::SqlBatch as u8;
                req[1] |= PacketStatusFlags::ResetConnection as u8;
                child.transport.as_network_mut().unwrap().send(&req).await
            } else {
                let cell = mux.read_cell().unwrap();
                let _held = cell.lock_io();
                let mut req = tds_tabular_packet(b"stale-reset");
                req[0] = PacketType::SqlBatch as u8;
                req[1] |= PacketStatusFlags::ResetConnection as u8;
                child.transport.as_network_mut().unwrap().send(&req).await
            };
            assert!(
                matches!(send_res, Err(Error::ConnectionClosed(_))),
                "inline={inline}: orphaned child send after guard release must be rejected: {send_res:?}"
            );
            assert_eq!(mux.data_frame_paths(), (0, 0), "inline={inline}: zero frames sent");
            let mut buf = [0u8; 64];
            assert!(
                tokio::time::timeout(Duration::from_millis(20), server.read(&mut buf))
                    .await
                    .is_err(),
                "inline={inline}: rejected send must emit zero wire bytes"
            );
            assert_eq!(
                child
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .lock_core_for_test()
                    .reserved_sends(),
                0,
                "inline={inline}: rejected send must release reserved credit"
            );
            drop(sib_op);
            drop(child);
        });
    }

    // 3. Re-entrant `on_enqueued` callback calling `session.state()` AND non-blocking
    //    `SmpReadCell::try_lock_io()` (#10, #17.2, #18.1): run on a dedicated OS thread
    //    with a `current_thread` runtime + bounded channel wait so (a) `SmpDriver`
    //    cannot concurrently race for `entry.core` / `SmpReadCell` during `on_enqueued`
    //    and (b) any lock held across `on_enqueued` fails promptly instead of hanging.
    for inline in [true, false] {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let (client_stream, mut server) = duplex(1024);
                let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                let s1 = Arc::new(mux.open_session().unwrap());
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                let cell = mux.read_cell().unwrap();
                let _free = cell.lock_io();
                drop(_free);
                let s_hook = Arc::clone(&s1);
                let cell_hook = Arc::clone(&cell);
                let saw_state = Arc::new(AtomicBool::new(false));
                let ss = Arc::clone(&saw_state);
                s1.send_data_with_hook(b"reentrant", None, None, true, inline, move || {
                    assert!(
                        s_hook.try_lock_core_for_test().is_some(),
                        "inline={inline}: entry.core must be unlocked during on_enqueued"
                    );
                    assert!(
                        cell_hook.try_lock_io().is_some(),
                        "inline={inline}: SmpReadCell must be unlocked during on_enqueued"
                    );
                    let st = s_hook.state();
                    assert_eq!(
                        st,
                        crate::connection::transport::smp::SmpSessionState::Established
                    );
                    ss.store(true, Ordering::Release);
                })
                .await
                .unwrap();
                assert!(saw_state.load(Ordering::Acquire), "inline={inline}");
                assert_eq!(
                    mux.data_frame_paths(),
                    if inline { (1, 0) } else { (0, 1) },
                    "inline={inline}: callback test must exercise the intended send path"
                );
                let _ = read_peer_frame(&mut server).await;
            });
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap_or_else(|_| {
                panic!("inline={inline}: re-entrant session.state() hook deadlocked!")
            });
        worker.join().unwrap();
    }
}

/// Regression (Round-16 Finding #4): starting from an EMPTY carrier, pausing
/// `ResetCarrierGuard::drop` at `before_rearm_lifecycle` after its queue
/// snapshot, and delivering late `DATA + FIN` (either left queued in
/// `recv_queue` OR popped by the child and paused at `before_mirror`!) MUST
/// cause `with_rearm_allowed` to observe changed lock-free `payload_epochs()`,
/// refuse `InFlight -> Armed`, and defer until child disposal (class 20 retires,
/// class 16 invalidates & admits sibling).
#[test]
fn reverse_guard_rearms_defers_across_late_queued_and_pre_mirror_dequeued_data() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for late_mode in ["queued_only", "pre_mirror_dequeued"] {
        for class in [20u8, 16u8] {
            let case = format!("late_mode={late_mode} class={class}");
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let (mars, mux, mut server, mut child, op, disp, sid, hit_rx, rel_tx) =
                rt.block_on(async {
                    let (client_stream, mut server) = duplex(1024);
                    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                    let mars = MarsConnection::new(
                        Arc::clone(&mux),
                        test_template(),
                        &create_test_negotiated_settings_internal(),
                        RecoveryContext::new(),
                    );
                    mars.try_prepare_reset(false).unwrap();
                    let op = mars.admit_request(None, true, None, None).await.unwrap();
                    let child = mars.build_admitted_client(&op).unwrap();
                    let disp = child.mars_disposition().unwrap();
                    let sid = child
                        .transport
                        .as_network()
                        .unwrap()
                        .smp_session_for_test()
                        .sid();
                    let mut syn = [0u8; SMP_HEADER_SIZE];
                    server.read_exact(&mut syn).await.unwrap();
                    let (hit_tx, hit_rx) = std::sync::mpsc::channel();
                    let (rel_tx, rel_rx) = std::sync::mpsc::channel();
                    disp.arm_pause_before_rearm_lifecycle_for_test(hit_tx, rel_rx);
                    (mars, mux, server, child, op, disp, sid, hit_rx, rel_tx)
                });

            // Drop `op` while carrier is completely empty -> pauses at `before_rearm_lifecycle`!
            let dropper = std::thread::spawn(move || drop(op));
            hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            // Deliver late `ERROR(class) + DONE + FIN` into `recv_queue`!
            let mut body = build_error_token_for_test(class);
            body.extend_from_slice(&tds_done_token(0x0002, 0));
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            rt.block_on(async {
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                server.write_all(&fin).await.unwrap();
                assert!(mux.see_arrived().await, "{case}");
            });

            let (mir_rel_tx, child_holder) = if late_mode == "pre_mirror_dequeued" {
                let (mh_tx, mh_rx) = std::sync::mpsc::channel();
                let (mr_tx, mr_rx) = std::sync::mpsc::channel();
                disp.arm_pause_before_mirror_for_test(mh_tx, mr_rx);
                let t = rt.spawn(async move {
                    let ctx = crate::io::token_stream::ParserContext::None(());
                    let tok = child
                        .transport
                        .as_network_mut()
                        .unwrap()
                        .receive_token(&ctx, None, None)
                        .await
                        .unwrap();
                    assert!(matches!(tok, crate::token::tokens::Tokens::Error(_)));
                    child
                });
                mh_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                (Some(mr_tx), Ok(t))
            } else {
                (None, Err(child))
            };

            // Release guard: MUST detect changed `payload_epochs()` and DEFER (sibling stays Pending)!
            rel_tx.send(()).unwrap();
            dropper.join().unwrap();

            rt.block_on(async {
                let sib_fut = mars.admit_request(None, true, None, None);
                tokio::pin!(sib_fut);
                assert!(
                    futures::poll!(&mut sib_fut).is_pending(),
                    "{case}: sibling MUST remain Pending until child disposes late data!"
                );

                // Now finish child disposal!
                if let Some(tx) = mir_rel_tx {
                    tx.send(()).unwrap();
                }
                let child = match child_holder {
                    Ok(t) => t.await.unwrap(),
                    Err(c) => c,
                };
                mars.checkin_client(child);

                let sib_res = tokio::time::timeout(Duration::from_secs(5), sib_fut)
                    .await
                    .expect("sibling must resolve once child disposal finishes");
                if class >= 20 {
                    assert!(
                        matches!(sib_res, Err(Error::ConnectionClosed(_))),
                        "{case}: class 20 must retire and fail sibling"
                    );
                    assert!(mars.is_dead(), "{case}");
                } else {
                    assert!(
                        sib_res.is_ok(),
                        "{case}: class 16 must invalidate and admit sibling"
                    );
                    assert!(!mars.is_dead(), "{case}");
                }
            });
            drop(rt);
        }
    }
}

/// Regression (Round-16 Finding #5):
/// 1. Position-9 tracked start behind graceful `Shutdown` + 8 filler commands:
///    even after `poll_drain_shutdown_reads` discards `io.rx` on turn 1,
///    `note_rx_payload_sids` preserves per-SID dirty refusal for command #9 on
///    turn 2 (`same_sid == true` -> dirty, `false` -> clean)!
/// 2. Contended `SmpReadCell` runtime `SmpDriver::drop`: when `try_lock_io`
///    fails during driver drop, `terminal_rx_uninspected` fails closed and marks
///    drained tracked starts conservatively dirty!
#[test]
fn tracked_dirty_refusal_survives_teardown_budget_overflow_and_contended_driver_drop() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

    struct SharedPrefixPendingShutdownStream {
        prefix: Arc<std::sync::Mutex<Option<Vec<u8>>>>,
        read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        shutdown_pending: Arc<AtomicBool>,
        shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        shutdown_entered_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }
    impl AsyncRead for SharedPrefixPendingShutdownStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(bytes) = self.prefix.lock().unwrap().take() {
                buf.put_slice(&bytes);
                Poll::Ready(Ok(()))
            } else {
                *self.read_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
    impl AsyncWrite for SharedPrefixPendingShutdownStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if let Some(tx) = self.shutdown_entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if self.shutdown_pending.load(Ordering::Acquire) {
                *self.shutdown_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }
    }
    impl Stream for SharedPrefixPendingShutdownStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    // Part 1: position-9 tracked start behind 8 filler commands after Shutdown!
    for same_sid in [true, false] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
                Arc::new(std::sync::Mutex::new(None));
            let shutdown_pending = Arc::new(AtomicBool::new(true));
            let shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
                Arc::new(std::sync::Mutex::new(None));
            let shared_prefix: Arc<std::sync::Mutex<Option<Vec<u8>>>> =
                Arc::new(std::sync::Mutex::new(None));
            let (sd_tx, sd_rx) = std::sync::mpsc::channel();
            let mux = SmpMultiplexer::start(
                Box::new(SharedPrefixPendingShutdownStream {
                    prefix: Arc::clone(&shared_prefix),
                    read_waker: Arc::clone(&read_waker),
                    shutdown_pending: Arc::clone(&shutdown_pending),
                    shutdown_waker: Arc::clone(&shutdown_waker),
                    shutdown_entered_tx: std::sync::Mutex::new(Some(sd_tx)),
                }),
                INITIAL_SMP_WINDOW,
            );
            let s1 = Arc::new(mux.open_session().unwrap());
            let s2 = Arc::new(mux.open_session().unwrap());
            let s3 = Arc::new(mux.open_session().unwrap());
            let sid = s1.sid();
            let target_sid = if same_sid { sid } else { sid.wrapping_add(44) };
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(target_sid, 21, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut hdr);
            *shared_prefix.lock().unwrap() = Some(hdr[..8].to_vec());
            if let Some(w) = read_waker.lock().unwrap().take() {
                w.wake();
            }
            let dl_rx = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                if mux.read_cell().unwrap().try_lock_io().map(|io| io.rx().len()) == Some(8) {
                    break;
                }
                assert!(std::time::Instant::now() < dl_rx);
            }

            let cell = mux.read_cell().unwrap();
            let held = cell.lock_io();
            let sd_fut = mux.shutdown(true);
            tokio::pin!(sd_fut);
            assert!(futures::poll!(&mut sd_fut).is_pending());

            // Queue 9 filler DATA commands across 3 sessions (3 FINs <= 8, so
            // Poll 1 finishes all 3 FINs, enters `WriteState::ShuttingDown`,
            // drains 8 fillers in `poll_teardown_cmds`, AND runs
            // `poll_drain_shutdown_reads` discarding `io.rx` BEFORE `pos9` is
            // popped on Poll 2!).
            for sess in [&s2, &s3] {
                for _ in 0..4 {
                    sess.send_data_gated(
                        b"fill",
                        None,
                        None,
                        crate::connection::transport::smp::SendOptions {
                            await_write: false,
                            inline: false,
                            require_drained: false,
                            track_stamp_refusal: false,
                        },
                        None,
                        |_| {},
                    )
                    .await
                    .unwrap();
                }
            }
            s1.send_data_gated(
                b"fill",
                None,
                None,
                crate::connection::transport::smp::SendOptions {
                    await_write: false,
                    inline: false,
                    require_drained: false,
                    track_stamp_refusal: false,
                },
                None,
                |_| {},
            )
            .await
            .unwrap();

            // Queue tracked start as command #9!
            let handle_slot: Arc<
                std::sync::Mutex<
                    Option<crate::connection::transport::smp::shared::TrackedSendHandle>,
                >,
            > = Arc::new(std::sync::Mutex::new(None));
            let hs = Arc::clone(&handle_slot);
            let (enq_tx, enq_rx) = std::sync::mpsc::channel();
            let enq_slot = std::sync::Mutex::new(Some(enq_tx));
            let s_c = Arc::clone(&s1);
            let send_task = tokio::spawn(async move {
                s_c.send_data_gated(
                    b"pos9",
                    None,
                    None,
                    crate::connection::transport::smp::SendOptions {
                        await_write: true,
                        inline: false,
                        require_drained: true,
                        track_stamp_refusal: true,
                    },
                    None,
                    move |h| {
                        *hs.lock().unwrap() = h;
                        if let Some(tx) = enq_slot.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                    },
                )
                .await
            });
            enq_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            drop(held);
            drop(cell);
            sd_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let res = tokio::time::timeout(Duration::from_secs(5), send_task)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(res, Err(Error::ConnectionClosed(_))));
            let handle = handle_slot.lock().unwrap().clone().unwrap();
            assert!(handle.was_refused());
            assert_eq!(
                handle.was_refused_dirty(),
                same_sid,
                "same_sid={same_sid}: command #9 must preserve per-SID dirty refusal after turn-1 io.rx discard"
            );

            shutdown_pending.store(false, Ordering::Release);
            if let Some(w) = shutdown_waker.lock().unwrap().take() {
                w.wake();
            }
            tokio::time::timeout(Duration::from_secs(5), sd_fut)
                .await
                .expect("graceful shutdown must complete once poll_shutdown unblocks")
                .expect("graceful shutdown should finish cleanly");
        });
    }

    // Part 2: contended `SmpReadCell` runtime `SmpDriver::drop` fails closed (dirty)!
    // Keep `server` alive across the tuple so the peer does not trigger EOF before
    // the tracked start is enqueued and `rt.shutdown_background()` runs (#5).
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mux, s1, cell, handle_slot, _server) = rt.block_on(async {
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let s1 = Arc::new(mux.open_session().unwrap());
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let mut hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(s1.sid(), 21, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut hdr);
            server.write_all(&hdr[..8]).await.unwrap();
            let cell = mux.read_cell().unwrap();
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                if cell.try_lock_io().map(|io| io.rx().len()) == Some(8) {
                    break;
                }
                assert!(std::time::Instant::now() < dl);
            }
            let handle_slot: Arc<
                std::sync::Mutex<
                    Option<crate::connection::transport::smp::shared::TrackedSendHandle>,
                >,
            > = Arc::new(std::sync::Mutex::new(None));
            (mux, s1, cell, handle_slot, server)
        });
        // Hold `cell` while enqueuing tracked start AND shutting down runtime (`SmpDriver::drop`)!
        let held = cell.lock_io();
        assert_eq!(held.rx().len(), 8, "partial header must stay in held cell");
        let hs = Arc::clone(&handle_slot);
        let (enq_tx, enq_rx) = std::sync::mpsc::channel();
        let enq_slot = std::sync::Mutex::new(Some(enq_tx));
        let s_c = Arc::clone(&s1);
        let _send_task = rt.spawn(async move {
            let _ = s_c
                .send_data_gated(
                    b"contended-drop",
                    None,
                    None,
                    crate::connection::transport::smp::SendOptions {
                        await_write: true,
                        inline: false,
                        require_drained: true,
                        track_stamp_refusal: true,
                    },
                    None,
                    move |h| {
                        *hs.lock().unwrap() = h;
                        if let Some(tx) = enq_slot.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                    },
                )
                .await;
        });
        enq_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let handle = handle_slot.lock().unwrap().clone().unwrap();
        assert!(
            handle.is_pending(),
            "tracked start must still be Pending under held cell before runtime Drop"
        );
        // Shut down runtime while `held` still owns `cell` -> `SmpDriver::drop` hits contended `try_lock_io()`!
        rt.shutdown_background();
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while !handle.was_refused() {
            assert!(std::time::Instant::now() < dl);
            std::thread::yield_now();
        }
        assert!(
            handle.was_refused_dirty(),
            "contended SmpDriver::drop must fail closed and mark drained tracked start refused-dirty"
        );
        drop(held);
        drop(cell);
        drop(s1);
        drop(mux);
        drop(_server);
    }
}

/// Regression (Round-16 Findings #6, #12 & #14 / `5112584221`):
/// - Part A (#6): `COLMETADATA` + raw-read `INT4 ROW` + parsed AND buffered
///   `DONE(MORE)` + `ERROR(class) + DONE_ERROR + FIN` MUST re-arm after
///   `DONE(MORE)` and retire on class 20 while keeping class 16 live.
/// - Part B (#14): nonfatal body-length-14 `ERROR` with `0xFFFF` `MsgText`
///   followed by `ERROR(20) + plain DONE` MUST re-arm once the real parser
///   finishes the `0xFFFF` `ERROR` and retire on class 20 (vs normal empty-msg).
/// - Part C (#12): `N = 40` vs `2N = 80` coalesced `!EOM` `ROW` packets in one
///   SMP `DATA` frame MUST visit strictly linear `O(N)` bytes (early `break` on
///   `Inactive` in `feed_framed_prefix_until_inactive`) while still catching a
///   trailing `ERROR(20)` vs nonfatal control!
#[tokio::test]
async fn raw_row_then_done_more_and_ffff_msgtext_error_rearm_and_coalesced_rows_stay_linear() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Part A (#6): raw-read INT4 ROW -> parsed & buffered DONE(MORE) -> ERROR(class)!
    for via_buffered in [false, true] {
        for class in [20u8, 16u8] {
            let case = format!("via_buffered={via_buffered} class={class}");
            let (client_stream, mut server) = duplex(1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            let mut net = mars.checkout_session().unwrap();
            let sid = net.smp_session_for_test().sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            net.send(&req).await.unwrap();
            let _ = read_peer_frame(&mut server).await;

            let mut body = build_colmetadata_int4_for_test();
            body.push(0xD1);
            body.extend_from_slice(&42i32.to_le_bytes());
            body.extend_from_slice(&tds_done_token(0x0001, 0)); // DONE(MORE)
            body.extend_from_slice(&build_error_token_for_test(class));
            body.extend_from_slice(&tds_done_token(0x0002, 0));
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server.write_all(&fin).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");

            let ctx = crate::io::token_stream::ParserContext::None(());
            let cm = net.receive_token(&ctx, None, None).await.unwrap();
            assert!(matches!(cm, crate::token::tokens::Tokens::ColMetadata(_)));
            {
                use crate::io::packet_reader::TdsPacketReader;
                assert_eq!(net.read_byte().await.unwrap(), 0xD1, "{case}");
                assert_eq!(net.read_int32().await.unwrap(), 42, "{case}");
            }
            assert!(!mux.is_dead(), "{case}: still live before DONE(MORE)");
            if via_buffered {
                net.consume_buffered_token(13, false).unwrap();
            } else {
                let d = net.receive_token(&ctx, None, None).await.unwrap();
                assert!(matches!(d, crate::token::tokens::Tokens::Done(_)));
            }
            assert_eq!(
                mux.is_dead(),
                class >= 20,
                "{case}: DONE(MORE) after raw ROW must re-arm and retire immediately on class 20"
            );
            mars.checkin_session(net);
            assert_eq!(mars.is_dead(), class >= 20, "{case}");
        }
    }

    // Part B (#14): nonfatal body-length-14 ERROR with `0xFFFF` MsgText -> ERROR(class) + DONE!
    for (ffff_msg, class) in [(true, 20u8), (true, 16u8), (false, 20u8)] {
        let case = format!("ffff_msg={ffff_msg} class={class}");
        let (client_stream, mut server) = duplex(1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
        let mut net = mars.checkout_session().unwrap();
        let sid = net.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();

        let mut req = tds_tabular_packet(b"q");
        req[0] = PacketType::SqlBatch as u8;
        net.send(&req).await.unwrap();
        let _ = read_peer_frame(&mut server).await;

        // Nonfatal ERROR token (class 16), body length = 14:
        // number(4) + state(1) + class(1) + msg_len(2: 0xFFFF or 0x0000) + srv(1) + proc(1) + line(4) = 14.
        let mut body = vec![0xAA];
        body.extend_from_slice(&14u16.to_le_bytes());
        body.extend_from_slice(&50001i32.to_le_bytes());
        body.push(1);
        body.push(16);
        let msg_len = if ffff_msg { 0xFFFFu16 } else { 0u16 };
        body.extend_from_slice(&msg_len.to_le_bytes());
        body.push(0); // server_name len
        body.push(0); // proc_name len
        body.extend_from_slice(&1i32.to_le_bytes());
        body.extend_from_slice(&build_error_token_for_test(class));
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        server.write_all(&h).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        server.write_all(&fin).await.unwrap();
        assert!(mux.see_arrived().await, "{case}");

        let ctx = crate::io::token_stream::ParserContext::None(());
        let first_err = net.receive_token(&ctx, None, None).await.unwrap();
        assert!(matches!(first_err, crate::token::tokens::Tokens::Error(_)));
        assert_eq!(
            mux.is_dead(),
            class >= 20,
            "{case}: completing 0xFFFF MsgText nonfatal ERROR must re-arm and catch following ERROR(20)"
        );
        mars.checkin_session(net);
        assert_eq!(mars.is_dead(), class >= 20, "{case}");
    }

    // Part C (#12): N = 40 vs 2N = 80 coalesced `!EOM` ROW packets -> strictly O(N) visited bytes!
    let mut row_scans = Vec::new();
    for (n_rows, class) in [(40usize, 20u8), (80, 20), (40, 16)] {
        let case = format!("n_rows={n_rows} class={class}");
        let (client_stream, mut server) = duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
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

        let server_task = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await;
            let mut coalesced = Vec::new();
            let mut p_cm = tds_tabular_packet(&build_colmetadata_int4_for_test());
            p_cm[1] = 0x00; // !EOM
            coalesced.extend_from_slice(&p_cm);
            for i in 0..n_rows {
                let mut r_body = vec![0xD1];
                r_body.extend_from_slice(&(i as i32).to_le_bytes());
                let mut p_row = tds_tabular_packet(&r_body);
                p_row[1] = 0x00; // !EOM
                coalesced.extend_from_slice(&p_row);
            }
            let mut tail = build_error_token_for_test(class);
            tail.extend_from_slice(&tds_done_token(0x0002, 0));
            coalesced.extend_from_slice(&tds_tabular_packet(&tail));

            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, coalesced.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            server.write_all(&h).await.unwrap();
            server.write_all(&coalesced).await.unwrap();
            server.write_all(&fin).await.unwrap();
            server
        });

        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let _server = server_task.await.unwrap();
        for _ in 0..n_rows {
            assert!(client.next_row_cursor().await.unwrap(), "{case}");
            let _ = client.read_row_column(0).await.unwrap();
        }
        let (scan_bytes, _) = client
            .transport
            .as_network()
            .unwrap()
            .smp_rearm_perf_counters_for_test();
        if class == 20 {
            row_scans.push(scan_bytes);
        }
        mars.checkin_client(client);
        drop(op);
        assert_eq!(mars.is_dead(), class >= 20, "{case}");
    }
    // Linear O(N): doubling N from 40 to 80 must at most ~double visited bytes (never 4x O(N^2)!).
    assert!(
        row_scans[1] <= row_scans[0] * 2 + 64,
        "coalesced !EOM ROW packets must scan linearly O(N), not O(N^2): {row_scans:?}"
    );
}

/// Regression (Round-16 Finding #7): when one SMP `DATA` frame holds
/// `P1 (!EOM, COLMETADATA)` plus a **partial** `P2` (8-byte header declaring
/// `ERROR(20) + DONE`, complete `ERROR(20)` body, trailing `DONE` withheld!)
/// in EITHER `pending_bytes` OR `smp.pending`, eager retirement after
/// `COLMETADATA` MUST block siblings immediately AND `TdsClient`'s next read
/// MUST still surface the exact SQL `50000` (class 20) diagnostic instead of
/// `ConnectionClosed` (crossed against complete-packet control)!
#[tokio::test]
async fn early_retirement_preserves_complete_error20_diagnostic_in_partial_second_packet() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for tier in ["pending_bytes", "smp_pending"] {
        for partial_p2 in [true, false] {
            let case = format!("tier={tier} partial_p2={partial_p2}");
            let (client_stream, mut server) = duplex(16 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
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
            let mut sibling = mars.checkout_session().unwrap();
            server.read_exact(&mut syn).await.unwrap();

            let cm = build_colmetadata_int4_for_test();
            let build_info_token = |total_bytes: usize| -> Vec<u8> {
                let body_len = total_bytes - 3;
                let msg_chars = (body_len - 14) / 2;
                let mut out = Vec::with_capacity(total_bytes);
                out.push(0xAB);
                out.extend_from_slice(&(body_len as u16).to_le_bytes());
                out.extend_from_slice(&0i32.to_le_bytes());
                out.push(0);
                out.push(0);
                out.extend_from_slice(&(msg_chars as u16).to_le_bytes());
                for _ in 0..msg_chars {
                    out.extend_from_slice(&(b'x' as u16).to_le_bytes());
                }
                out.push(0);
                out.push(0);
                out.extend_from_slice(&1i32.to_le_bytes());
                out
            };

            let server_task = tokio::spawn(async move {
                let _ = read_peer_frame(&mut server).await;
                let mut coalesced = Vec::new();
                if tier == "smp_pending" {
                    // Fill exact `working_buffer` (8192 B = 2 * 4096 B) so P2 sits in `smp.pending`!
                    let mut p1a_body = tds_done_token(0x0001, 0).to_vec();
                    p1a_body.extend_from_slice(&build_info_token(4096 - 8 - p1a_body.len()));
                    let mut p1a = tds_tabular_packet(&p1a_body);
                    p1a[1] = 0x00;
                    coalesced.extend_from_slice(&p1a);

                    let mut p1b_body = build_info_token(4096 - 8 - cm.len());
                    p1b_body.extend_from_slice(&cm);
                    let mut p1b = tds_tabular_packet(&p1b_body);
                    p1b[1] = 0x00;
                    coalesced.extend_from_slice(&p1b);
                } else {
                    let mut p1 = tds_tabular_packet(&cm);
                    p1[1] = 0x00;
                    coalesced.extend_from_slice(&p1);
                }

                let err20 = build_error_token_for_test(20);
                let done = tds_done_token(0x0002, 0);
                let mut p2_full_body = err20.clone();
                p2_full_body.extend_from_slice(&done);
                let p2_full = tds_tabular_packet(&p2_full_body);
                if partial_p2 {
                    // Withhold trailing `DONE` bytes while keeping P2's full declared header!
                    coalesced.extend_from_slice(&p2_full[..8 + err20.len()]);
                } else {
                    coalesced.extend_from_slice(&p2_full);
                }
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, coalesced.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&coalesced).await.unwrap();
                server
            });

            client.execute("SELECT 1".to_string(), ()).await.unwrap();
            let _server = server_task.await.unwrap();
            // Sibling MUST be blocked immediately right after `execute` (`COLMETADATA`)!
            assert!(
                mux.is_dead(),
                "{case}: mux must retire immediately on COLMETADATA"
            );
            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            assert!(
                matches!(sibling.send(&req).await, Err(Error::ConnectionClosed(_))),
                "{case}: sibling send must fail immediately"
            );
            assert!(
                matches!(
                    mars.admit_request(None, true, None, None).await,
                    Err(Error::ConnectionClosed(_))
                ),
                "{case}: sibling admission must fail immediately"
            );

            // Caller's next read MUST still surface the exact SQL 50000 (class 20) error!
            let row_err = client
                .next_row_cursor()
                .await
                .expect_err("must return SQL Server error, not Ok");
            match row_err {
                Error::SqlServerError { diagnostics } => {
                    assert_eq!(
                        diagnostics.errors[0].number, 50000,
                        "{case}: wrong SQL error number"
                    );
                    assert_eq!(
                        diagnostics.errors[0].class, 20,
                        "{case}: wrong SQL severity"
                    );
                }
                other => panic!("{case}: expected SqlServerError(50000, class 20), got {other:?}"),
            }
            mars.checkin_client(client);
            drop(op);
            drop(sibling);
        }
    }
}

/// Regression (Round-16 Findings #8 & #11):
/// - Both polled EOF (`eof_grace_cmds` pause) AND idle shutdown-drain EOF pause
///   atomically publish `PEER_EOF_OBSERVED | TERMINAL_RX_FINALIZED` (+ `TRUNCATED_RX`
///   iff non-empty) so checking in an untouched bare raw transport or bare child
///   at EITHER pause preserves `BrokenIdle` (while partial/queued payload settles
///   `BrokenUnrecoverable`).
/// - Direct `SmpShared` check: `stage_fatal_failure_with_rx` and `note_peer_eof_with_rx`
///   never expose `terminal_rx_finalized_clean()` without `is_stopping_or_dead()`.
#[test]
fn polled_and_shutdown_eof_atomically_finalize_terminal_rx_with_stop_gate() {
    use crate::connection::transport::network_transport::Stream;
    use crate::connection::transport::smp::shared::{FatalSmpError, SmpShared};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    // Part 0 (#11): single-bitmask invariant on `SmpShared`!
    {
        let s = SmpShared::new();
        assert!(!s.is_stopping_or_dead() && !s.terminal_rx_finalized_clean());
        s.stage_fatal_failure_with_rx(
            FatalSmpError::io(
                "read",
                std::io::Error::new(std::io::ErrorKind::ConnectionReset, "rst"),
            ),
            false,
        );
        assert!(s.is_stopping_or_dead() && s.terminal_rx_finalized_clean());
        assert!(matches!(
            s.dead_error(),
            Error::Io(e) if e.kind() == std::io::ErrorKind::ConnectionReset
        ));

        let s2 = SmpShared::new();
        s2.note_peer_eof_with_rx(false);
        assert!(s2.is_stopping_or_dead() && s2.terminal_rx_finalized_clean());

        let s3 = SmpShared::new();
        s3.note_peer_eof_with_rx(true);
        assert!(
            s3.is_stopping_or_dead()
                && !s3.terminal_rx_finalized_clean()
                && s3.truncated_rx_on_failure()
        );
    }

    // Part 1 (#8): idle bare raw + bare child check-in at polled `eof_grace_cmds` pause!
    struct EofGraceCheckinStream {
        deliver_eof: Arc<AtomicBool>,
        prefix: std::sync::Mutex<Option<Vec<u8>>>,
        on_eof: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }
    impl AsyncRead for EofGraceCheckinStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(p) = self.prefix.lock().unwrap().take() {
                buf.put_slice(&p);
                return Poll::Ready(Ok(()));
            }
            if self.deliver_eof.load(Ordering::Acquire) {
                if let Some(cb) = self.on_eof.lock().unwrap().take() {
                    cb();
                }
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }
    impl AsyncWrite for EofGraceCheckinStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for EofGraceCheckinStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for (kind, with_partial) in [
        ("raw_checkin", false),
        ("child_checkin", false),
        ("raw_checkin", true),
    ] {
        let case = format!("polled_eof kind={kind} with_partial={with_partial}");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let deliver_eof = Arc::new(AtomicBool::new(false));
        let (pause_hit_tx, pause_hit_rx) = std::sync::mpsc::channel();
        let (pause_rel_tx, pause_rel_rx) = std::sync::mpsc::channel();
        type EofCallbackSlot = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;
        let on_eof_slot: EofCallbackSlot = Arc::new(std::sync::Mutex::new(None));
        let on_eof_c = Arc::clone(&on_eof_slot);
        let partial_bytes = if with_partial {
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(0, 21, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            Some(h[..8].to_vec())
        } else {
            None
        };
        let (mux, mars, sessions) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(EofGraceCheckinStream {
                    deliver_eof: Arc::clone(&deliver_eof),
                    prefix: std::sync::Mutex::new(partial_bytes),
                    on_eof: std::sync::Mutex::new(Some(Box::new(move || {
                        if let Some(cb) = on_eof_c.lock().unwrap().take() {
                            cb();
                        }
                    }))),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            let cell = mux.read_cell().unwrap();
            let cell_for_eof = Arc::clone(&cell);
            *on_eof_slot.lock().unwrap() = Some(Box::new(move || {
                cell_for_eof.set_before_driver_cell_lock(move || {
                    pause_hit_tx.send(()).unwrap();
                    pause_rel_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                });
            }));
            let held = cell.lock_io();
            let bare_raw = (kind == "raw_checkin").then(|| mars.checkout_session().unwrap());
            let bare_child =
                (kind == "child_checkin").then(|| mars.build_session_client(None).unwrap());
            let fillers: Vec<_> = (0..10).map(|_| mux.open_session().unwrap()).collect();
            deliver_eof.store(true, Ordering::Release);
            drop(held);
            (mux, mars, (bare_raw, bare_child, fillers))
        });
        pause_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Check in untouched bare session DURING `eof_grace_cmds` pause!
        let (bare_raw, bare_child, fillers) = sessions;
        if let Some(net) = bare_raw {
            mars.checkin_session(net);
        }
        if let Some(child) = bare_child {
            mars.checkin_client(child);
        }
        pause_rel_tx.send(()).unwrap();
        let dl = std::time::Instant::now() + Duration::from_secs(5);
        while !mars.is_dead() && !mars.awaits_recovery() {
            assert!(std::time::Instant::now() < dl);
            std::thread::yield_now();
        }
        drop(fillers);
        drop(rt);
        drop(mux);
        if with_partial {
            assert!(mars.is_dead() && !mars.awaits_recovery(), "{case}");
        } else {
            assert!(
                !mars.is_dead() && mars.awaits_recovery() && !mars.session_recovery_disabled(),
                "{case}: clean polled EOF check-in during grace pause must preserve BrokenIdle!"
            );
        }
    }

    // Part 2 (#8): idle bare raw check-in at shutdown-drain EOF pause!
    struct ShutdownDrainCheckinStream {
        shutdown_pending: Arc<AtomicBool>,
        shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        prefix: std::sync::Mutex<Option<Vec<u8>>>,
        drain_eof_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        deliver_eof: Arc<AtomicBool>,
    }
    impl AsyncRead for ShutdownDrainCheckinStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(p) = self.prefix.lock().unwrap().take() {
                buf.put_slice(&p);
                return Poll::Ready(Ok(()));
            }
            if self.deliver_eof.load(Ordering::Acquire) {
                if let Some(tx) = self.drain_eof_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
    }
    impl AsyncWrite for ShutdownDrainCheckinStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.shutdown_pending.load(Ordering::Acquire) {
                self.deliver_eof.store(true, Ordering::Release);
                *self.shutdown_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "shutdown failed",
                )))
            }
        }
    }
    impl Stream for ShutdownDrainCheckinStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for with_partial in [false, true] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let shutdown_pending = Arc::new(AtomicBool::new(true));
        let deliver_eof = Arc::new(AtomicBool::new(false));
        let shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (eof_tx, eof_rx) = std::sync::mpsc::channel();
        let partial_bytes = if with_partial {
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(0, 21, 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            Some(h[..8].to_vec())
        } else {
            None
        };
        let (mux, mars, bare, sd_task) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(ShutdownDrainCheckinStream {
                    shutdown_pending: Arc::clone(&shutdown_pending),
                    shutdown_waker: Arc::clone(&shutdown_waker),
                    prefix: std::sync::Mutex::new(partial_bytes),
                    drain_eof_tx: std::sync::Mutex::new(Some(eof_tx)),
                    deliver_eof: Arc::clone(&deliver_eof),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            let bare = mars.checkout_session().unwrap();
            let mux_c = Arc::clone(&mux);
            let sd_task = tokio::spawn(async move { mux_c.shutdown(true).await });
            (mux, mars, bare, sd_task)
        });
        eof_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let cell = mux.read_cell().unwrap();
        let _free = cell.lock_io();
        drop(_free);
        drop(cell);

        // Check in untouched bare session DURING shutdown-drain EOF pause!
        mars.checkin_session(bare);

        shutdown_pending.store(false, Ordering::Release);
        if let Some(w) = shutdown_waker.lock().unwrap().take() {
            w.wake();
        }
        let sd_res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), sd_task).await })
            .expect("shutdown task must complete once poll_shutdown unblocks")
            .expect("shutdown join handle must not panic");
        assert!(
            matches!(sd_res, Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::BrokenPipe),
            "shutdown task must propagate the scripted BrokenPipe error, got: {sd_res:?}"
        );
        drop(rt);
        drop(mux);
        if with_partial {
            assert!(mars.is_dead() && !mars.awaits_recovery());
        } else {
            assert!(
                !mars.is_dead() && mars.awaits_recovery() && !mars.session_recovery_disabled(),
                "clean shutdown-drain EOF check-in must preserve BrokenIdle!"
            );
        }
    }
}

/// Regression (Round-16 Finding #15): if `mux.abort()` runs while an empty
/// `poll_read` probe is paused before returning `Poll::Pending`, BOTH sync
/// `probe_arrived()` and async `see_arrived()` MUST recheck `is_stopping_or_dead()`
/// and return `ReuseProbe::Stopped` / `false` (never `ReuseProbe::Clean` / `true`)
/// vs live control!
#[test]
fn direct_probe_and_see_arrived_return_stopped_after_concurrent_abort_during_pending() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct AbortOnReadStream {
        init_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        arm: Arc<AtomicBool>,
        hit_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        rel_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }
    impl AsyncRead for AbortOnReadStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(tx) = self.init_tx.lock().unwrap().take() {
                let _ = tx.send(());
                return Poll::Pending;
            }
            if self.arm.load(Ordering::Acquire)
                && let Some(tx) = self.hit_tx.lock().unwrap().take()
            {
                let _ = tx.send(());
                if let Some(rx) = self.rel_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
            Poll::Pending
        }
    }
    impl AsyncWrite for AbortOnReadStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for AbortOnReadStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    for (mode, do_abort) in [
        ("probe_arrived", true),
        ("probe_arrived", false),
        ("see_arrived", true),
        ("see_arrived", false),
    ] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let arm = Arc::new(AtomicBool::new(false));
        let (init_tx, init_rx) = std::sync::mpsc::channel();
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let mux = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(AbortOnReadStream {
                    init_tx: std::sync::Mutex::new(Some(init_tx)),
                    arm: Arc::clone(&arm),
                    hit_tx: std::sync::Mutex::new(Some(hit_tx)),
                    rel_rx: std::sync::Mutex::new(Some(rel_rx)),
                }),
                INITIAL_SMP_WINDOW,
            );
            // Wait until SmpDriver's initial poll has run `poll_read` AND released `cell`!
            init_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            mux
        });
        arm.store(true, Ordering::Release);
        let mux_p = Arc::clone(&mux);
        if mode == "probe_arrived" {
            let probe_thread = std::thread::spawn(move || mux_p.probe_arrived());
            hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if do_abort {
                mux.abort();
            }
            rel_tx.send(()).unwrap();
            let res = probe_thread.join().unwrap();
            assert_eq!(
                res,
                if do_abort {
                    crate::connection::transport::smp::ReuseProbe::Stopped
                } else {
                    crate::connection::transport::smp::ReuseProbe::Clean
                },
                "mode={mode} do_abort={do_abort}: {res:?}"
            );
        } else {
            let see_task = rt.spawn(async move { mux_p.see_arrived().await });
            hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if do_abort {
                mux.abort();
            }
            rel_tx.send(()).unwrap();
            let res = rt
                .block_on(async { tokio::time::timeout(Duration::from_secs(5), see_task).await })
                .unwrap()
                .unwrap();
            assert_eq!(res, !do_abort, "mode={mode} do_abort={do_abort}: {res}");
        }
        drop(mux);
        drop(rt);
    }
}

/// Regression (Round-17 Finding #1): when a fatal `ERROR(20)` (`Msg 50000`) is
/// split across `P1 (!EOM)` and a **partial** `P2` (with trailing `DONE`
/// withheld) at 3 split points (right after tag `0xAA`, right before severity
/// byte 9, and mid-`MsgText`) through BOTH `pending_bytes` AND `smp.pending`,
/// sibling sends/admissions MUST fail immediately upon retirement AND the
/// caller's next read MUST still surface the exact SQL `50000` class 20 error
/// (crossed with class 16 non-fatal control keeping the mux live).
#[tokio::test]
async fn split_fatal_error_across_p1_and_partial_p2_preserves_sql_50000_and_retires_mux() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let cm = build_colmetadata_int4_for_test();
    let build_single_odd_info_token = |total_bytes: usize| -> Vec<u8> {
        assert!(
            total_bytes >= 17 && total_bytes % 2 == 1,
            "single UTF-16 INFO token must be odd and >= 17 bytes, got {total_bytes}"
        );
        let body_len = total_bytes - 3;
        let msg_chars = (body_len - 14) / 2;
        let mut out = Vec::with_capacity(total_bytes);
        out.push(0xAB);
        out.extend_from_slice(&(body_len as u16).to_le_bytes());
        out.extend_from_slice(&0i32.to_le_bytes());
        out.push(0);
        out.push(0);
        out.extend_from_slice(&(msg_chars as u16).to_le_bytes());
        for _ in 0..msg_chars {
            out.extend_from_slice(&(b'x' as u16).to_le_bytes());
        }
        out.push(0);
        out.push(0);
        out.extend_from_slice(&1i32.to_le_bytes());
        assert_eq!(
            out.len(),
            total_bytes,
            "declared INFO body must match exact bytes"
        );
        out
    };
    let build_info_padding = move |total_bytes: usize| -> Vec<u8> {
        if total_bytes % 2 == 1 {
            build_single_odd_info_token(total_bytes)
        } else {
            // Two valid odd-sized INFO tokens sum to an exact even byte count (#8).
            let mut out = build_single_odd_info_token(17);
            out.extend_from_slice(&build_single_odd_info_token(total_bytes - 17));
            assert_eq!(out.len(), total_bytes);
            out
        }
    };

    for tier in ["pending_bytes", "smp_pending"] {
        for split_offset in [1usize, 8, 12] {
            for class in [20u8, 16u8] {
                let case = format!("tier={tier} split={split_offset} class={class}");
                let (client_stream, mut server) = duplex(32 * 1024);
                let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                let mars = MarsConnection::new(
                    Arc::clone(&mux),
                    test_template(),
                    &create_test_negotiated_settings_internal(),
                    RecoveryContext::new(),
                );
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
                let mut sibling = mars.checkout_session().unwrap();
                server.read_exact(&mut syn).await.unwrap();

                let err_tok = build_error_token_for_test(class);
                assert!(err_tok.len() > split_offset);
                let done = tds_done_token(0x0002, 0);

                let cm_c = cm.clone();
                let server_task = tokio::spawn(async move {
                    let _ = read_peer_frame(&mut server).await;
                    let mut coalesced = Vec::new();
                    if tier == "smp_pending" {
                        // Fill exact 8192 B `working_buffer` so P2 sits in `smp.pending`!
                        let mut p1a_body = tds_done_token(0x0001, 0).to_vec();
                        p1a_body.extend_from_slice(&build_info_padding(4096 - 8 - p1a_body.len()));
                        let mut p1a = tds_tabular_packet(&p1a_body);
                        p1a[1] = 0x00;
                        assert_eq!(p1a.len(), 4096, "P1a must be exact 4096 B");
                        coalesced.extend_from_slice(&p1a);

                        let tail_len = cm_c.len() + split_offset;
                        let mut p1b_body = build_info_padding(4096 - 8 - tail_len);
                        p1b_body.extend_from_slice(&cm_c);
                        p1b_body.extend_from_slice(&err_tok[..split_offset]);
                        let mut p1b = tds_tabular_packet(&p1b_body);
                        p1b[1] = 0x00;
                        assert_eq!(p1b.len(), 4096, "P1b must be exact 4096 B");
                        assert_eq!(p1a.len() + p1b.len(), 8192);
                        coalesced.extend_from_slice(&p1b);
                    } else {
                        let mut p1_body = cm_c;
                        p1_body.extend_from_slice(&err_tok[..split_offset]);
                        let mut p1 = tds_tabular_packet(&p1_body);
                        p1[1] = 0x00;
                        coalesced.extend_from_slice(&p1);
                    }

                    // P2 declares `err_tok[split_offset..] + done` in its TDS header
                    // but withholds the trailing `DONE` bytes on the wire (partial P2)!
                    let mut p2_full_body = err_tok[split_offset..].to_vec();
                    p2_full_body.extend_from_slice(&done);
                    let p2_full = tds_tabular_packet(&p2_full_body);
                    let p2_partial_len = 8 + (err_tok.len() - split_offset);
                    if class >= 20 {
                        coalesced.extend_from_slice(&p2_full[..p2_partial_len]);
                    } else {
                        coalesced.extend_from_slice(&p2_full);
                    }

                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, coalesced.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&coalesced).await.unwrap();
                    server
                });

                client.execute("SELECT 1".to_string(), ()).await.unwrap();
                let _server = server_task.await.unwrap();
                if class >= 20 {
                    assert!(
                        mux.is_dead(),
                        "{case}: split ERROR(20) across P1 + partial P2 must retire mux immediately"
                    );
                    let mut req = tds_tabular_packet(b"q");
                    req[0] = PacketType::SqlBatch as u8;
                    assert!(
                        matches!(sibling.send(&req).await, Err(Error::ConnectionClosed(_))),
                        "{case}: sibling must be blocked immediately"
                    );
                    let row_err = client
                        .next_row_cursor()
                        .await
                        .expect_err("must surface exact SQL 50000 class 20 error");
                    match row_err {
                        Error::SqlServerError { diagnostics } => {
                            assert_eq!(diagnostics.errors[0].number, 50000, "{case}");
                            assert_eq!(diagnostics.errors[0].class, 20, "{case}");
                        }
                        other => {
                            panic!("{case}: expected SqlServerError(50000, 20), got {other:?}")
                        }
                    }
                } else {
                    assert!(!mux.is_dead(), "{case}: class 16 must keep mux live");
                    let row_err = client.next_row_cursor().await.expect_err("class 16 error");
                    match row_err {
                        Error::SqlServerError { diagnostics } => {
                            assert_eq!(diagnostics.errors[0].class, 16, "{case}");
                        }
                        other => panic!("{case}: expected class 16 SqlServerError, got {other:?}"),
                    }
                }
                mars.checkin_client(client);
                drop(op);
                drop(sibling);
            }
        }
    }
}

/// Regression (Round-17 Finding #2): zero-column `ROW` (`0xD1`, 1 byte) and
/// `NBCROW` (`0xD2`, 1 byte) leave `parser_pos == stop_payload_pos` right after
/// consuming the 1-byte row token; `rearm_inbound_fatal_scanner_after_parse`
/// MUST use strict `<` so it immediately re-arms on the unread trailing
/// `ERROR(20)` across both single-packet buffered and multi-packet replies
/// (crossed against class 16 controls).
#[tokio::test]
async fn zero_column_row_and_nbcrow_rearm_fatal_scanner_across_buffered_and_packet_boundaries() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for row_tag in [0xD1u8, 0xD2u8] {
        for multi_packet in [false, true] {
            for class in [20u8, 16u8] {
                let case =
                    format!("row_tag=0x{row_tag:02X} multi_packet={multi_packet} class={class}");
                let (client_stream, mut server) = duplex(16 * 1024);
                let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                let mars = MarsConnection::new(
                    Arc::clone(&mux),
                    test_template(),
                    &create_test_negotiated_settings_internal(),
                    RecoveryContext::new(),
                );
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

                let server_task = tokio::spawn(async move {
                    let _ = read_peer_frame(&mut server).await;
                    let cm_zero = [0x81u8, 0x00, 0x00];
                    let mut tail = build_error_token_for_test(class);
                    tail.extend_from_slice(&tds_done_token(0x0002, 0));

                    let wire = if multi_packet {
                        let mut p1_body = cm_zero.to_vec();
                        p1_body.push(row_tag);
                        let mut p1 = tds_tabular_packet(&p1_body);
                        p1[1] = 0x00;
                        let p2 = tds_tabular_packet(&tail);
                        let mut out = p1;
                        out.extend_from_slice(&p2);
                        out
                    } else {
                        let mut body = cm_zero.to_vec();
                        body.push(row_tag);
                        body.extend_from_slice(&tail);
                        tds_tabular_packet(&body)
                    };

                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, wire.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    let mut fin = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&wire).await.unwrap();
                    server.write_all(&fin).await.unwrap();
                    server
                });

                client.execute("SELECT 1".to_string(), ()).await.unwrap();
                let _server = server_task.await.unwrap();
                let ctx = crate::io::token_stream::ParserContext::ColumnMetadata(
                    Arc::new(crate::token::tokens::ColMetadataToken {
                        column_count: 0,
                        columns: vec![],
                        cek_table: vec![],
                    }),
                    None,
                );
                let tok = client
                    .transport
                    .as_network_mut()
                    .unwrap()
                    .receive_token(&ctx, None, None)
                    .await
                    .unwrap();
                assert!(
                    matches!(tok, crate::token::tokens::Tokens::Row(_)),
                    "{case}: expected Row/NbcRow, got {tok:?}"
                );

                mars.checkin_client(client);
                drop(op);
                assert_eq!(
                    mars.is_dead(),
                    class >= 20,
                    "{case}: zero-column row must re-arm fatal scanner for trailing class {class}"
                );
            }
        }
    }
}

/// Regression (Round-17 Finding #3): when an active sibling transaction `D` is
/// open under `try_prepare_reset(true)` and an orphaned carrier loses the
/// `CarrierDispatchGate` race (both inline and queued), disposing that clean
/// losing orphan (`checkin_client` and `drop`) MUST preserve `D`, recovery, and
/// sibling I/O — whereas a dirty orphan with unread peer `DATA` still
/// invalidates/retires as required.
#[test]
fn clean_losing_carrier_orphan_disposal_preserves_sibling_txn_and_recovery() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for inline in [true, false] {
        for dispose_mode in ["checkin", "drop"] {
            for dirty_control in [false, true] {
                let case = format!("inline={inline} dispose={dispose_mode} dirty={dirty_control}");
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async {
                    let (client_stream, mut server) = duplex(8 * 1024);
                    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                    let mars = MarsConnection::new(
                        Arc::clone(&mux),
                        test_template(),
                        &create_test_negotiated_settings_internal(),
                        RecoveryContext::new(),
                    );
                    mars.txn_state
                        .lock()
                        .unwrap()
                        .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xCAFE, true)
                        .unwrap();
                    mars.try_prepare_reset(true).unwrap();
                    let op = mars.admit_request(None, true, None, None).await.unwrap();
                    let mut child = mars.build_admitted_client(&op).unwrap();
                    let sid = child
                        .transport
                        .as_network()
                        .unwrap()
                        .smp_session_for_test()
                        .sid();
                    let mut syn = [0u8; SMP_HEADER_SIZE];
                    server.read_exact(&mut syn).await.unwrap();
                    let cell = mux.read_cell().unwrap();
                    let _free = cell.lock_io();
                    drop(_free);

                    // Guard drops first and seals `CARRIER_RELEASED`!
                    drop(op);
                    let mut sib_op = mars.admit_request(None, true, None, None).await.unwrap();
                    let mut sib = mars.build_admitted_client(&sib_op).unwrap();
                    server.read_exact(&mut syn).await.unwrap();
                    // Explicitly await cell release after sibling SYN so the inline
                    // leg actually enters `write_inline` without racing the driver (`#5`).
                    let _free_sib = cell.lock_io();
                    drop(_free_sib);

                    // Orphan attempts reset send after gate release -> clean local rejection!
                    let send_res = if inline {
                        let mut req = tds_tabular_packet(b"orphan");
                        req[0] = PacketType::SqlBatch as u8;
                        req[1] |= PacketStatusFlags::ResetConnection as u8;
                        child.transport.as_network_mut().unwrap().send(&req).await
                    } else {
                        let _held = cell.lock_io();
                        let mut req = tds_tabular_packet(b"orphan");
                        req[0] = PacketType::SqlBatch as u8;
                        req[1] |= PacketStatusFlags::ResetConnection as u8;
                        child.transport.as_network_mut().unwrap().send(&req).await
                    };
                    assert!(
                        matches!(send_res, Err(Error::ConnectionClosed(_))),
                        "{case}: orphan must be rejected cleanly"
                    );

                    if dirty_control {
                        let mut body = build_error_token_for_test(16);
                        body.extend_from_slice(&tds_done_token(0x0002, 0));
                        let pkt = tds_tabular_packet(&body);
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&pkt).await.unwrap();
                        assert!(mux.see_arrived().await, "{case}");
                    }

                    if dispose_mode == "checkin" {
                        mars.checkin_client(child);
                    } else {
                        drop(child);
                    }

                    if dirty_control {
                        assert!(
                            mars.is_dead() && !mars.awaits_recovery(),
                            "{case}: dirty orphan with unread peer DATA under active txn must retire MarsConnection"
                        );
                    } else {
                        assert_eq!(
                            mars.txn_state.lock().unwrap().descriptor(),
                            0xCAFE,
                            "{case}: clean losing carrier orphan must NOT kill active sibling txn D!"
                        );
                        assert!(
                            !mars.is_dead() && !mars.session_recovery_disabled(),
                            "{case}: clean losing orphan must preserve MarsConnection & recovery!"
                        );
                        let sib_sid = sib
                            .transport
                            .as_network()
                            .unwrap()
                            .smp_session_for_test()
                            .sid();
                        let srv = tokio::spawn(async move {
                            loop {
                                let (hdr, _) = read_peer_frame(&mut server).await;
                                if hdr.sid == sib_sid && hdr.flags == SmpFlags::Data {
                                    break;
                                }
                            }
                            let mut body = tds_envchange_reset().to_vec();
                            body.extend_from_slice(&tds_done_token(0x0000, 0));
                            let reply = tds_tabular_packet(&body);
                            let mut h = [0u8; SMP_HEADER_SIZE];
                            SmpHeader::data(sib_sid, reply.len(), 1, INITIAL_SMP_WINDOW)
                                .unwrap()
                                .encode(&mut h);
                            server.write_all(&h).await.unwrap();
                            server.write_all(&reply).await.unwrap();
                            server
                        });
                        sib.execute("SELECT 1".to_string(), ()).await.unwrap();
                        let _server = srv.await.unwrap();
                    }
                    sib_op.reset_guard.as_mut().unwrap().mark_acknowledged();
                    mars.checkin_client(sib);
                    drop(sib_op);
                });
            }
        }
    }
}

/// Regression (Round-17 Finding #4 & Copilot thread 5115040206): unparsed
/// settlement on the SAME checkout — both withdrawal (`DONE_ERROR`) AND
/// `ATTENTION` (`DONE_ATTN`) — MUST advance `delivered_payload_bytes` in lockstep
/// with the scanner's `total_payload_bytes` so a subsequent reply on that same
/// checkout (`COLMETADATA` + unread `ERROR(20) + DONE_ERROR + FIN`) re-arms
/// accurately and retires the physical connection on non-txn check-in (crossed
/// against class 16 controls).
#[tokio::test]
async fn same_checkout_withdrawal_and_attention_do_not_skew_delivered_payload_bytes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for path in ["withdrawal", "attention"] {
        for class in [20u8, 16u8] {
            let case = format!("path={path} class={class}");
            let (client_stream, mut server) = duplex(16 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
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

            // 1. Run unparsed settlement (`withdrawal` or `attention`) consuming
            //    13 payload bytes (`DONE_ERROR` or `DONE_ATTN`) without parsed reads!
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut server = if path == "withdrawal" {
                let mut pw = crate::io::packet_writer::PacketWriter::new(
                    PacketType::SqlBatch,
                    client.transport.as_writer(),
                    None,
                    None,
                );
                let (write_res, ()) = tokio::join!(pw.write_async(&[0x51u8; 4096]), async {
                    let _ = read_peer_frame(&mut server).await;
                });
                write_res.unwrap();
                let suspended = pw.suspend();
                let srv = tokio::spawn(async move {
                    let _ = read_peer_frame(&mut server).await; // EOM | IGNORE
                    let reply = tds_tabular_packet(&tds_done_token(0x0002, 0));
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, reply.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&reply).await.unwrap();
                    server
                });
                drop(suspended);
                client
                    .transport
                    .as_network_mut()
                    .unwrap()
                    .settle_smp_session(deadline)
                    .await
                    .unwrap();
                srv.await.unwrap()
            } else {
                // Send an EOM batch (moving session to PendingResponse) then cancel via ATTENTION!
                let mut pw = crate::io::packet_writer::PacketWriter::new(
                    PacketType::SqlBatch,
                    client.transport.as_writer(),
                    None,
                    None,
                );
                let srv = tokio::spawn(async move {
                    let _ = read_peer_frame(&mut server).await; // SqlBatch
                    let _ = read_peer_frame(&mut server).await; // Attention
                    let reply = tds_tabular_packet(&tds_done_token(0x0020, 0));
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, reply.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&reply).await.unwrap();
                    server
                });
                pw.write_async(b"SELECT 1").await.unwrap();
                pw.finalize().await.unwrap();
                client
                    .transport
                    .as_network_mut()
                    .unwrap()
                    .settle_smp_session(deadline)
                    .await
                    .unwrap();
                srv.await.unwrap()
            };

            // 2. On the SAME checkout (no cache reset!), run a second query whose
            //    reply is `COLMETADATA(13 B) + ERROR(class) + DONE_ERROR + FIN`,
            //    parse ONLY `COLMETADATA`, and check in (non-txn)!
            let server_step2 = tokio::spawn(async move {
                let _ = read_peer_frame(&mut server).await;
                let mut body = build_colmetadata_int4_for_test();
                body.extend_from_slice(&build_error_token_for_test(class));
                body.extend_from_slice(&tds_done_token(0x0002, 0));
                let pkt = tds_tabular_packet(&body);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 2, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                server.write_all(&fin).await.unwrap();
                server
            });
            client.execute("SELECT 1".to_string(), ()).await.unwrap();
            let _server = server_step2.await.unwrap();

            mars.checkin_client(client);
            drop(op);
            assert_eq!(
                mars.is_dead(),
                class >= 20,
                "{case}: same-checkout retry after {path} must not skip unread class-{class} error"
            );
        }
    }
}

/// Regression (Round-17 Finding #7): checking out a clean, credit-exhausted
/// cached SID as reset carrier and releasing the `ResetCarrierGuard` EITHER
/// before the send OR while the orphan is parked on `send_window_notify` MUST
/// fail the orphan promptly with `Err(ConnectionClosed)`, zero wire bytes, zero
/// leaked reservation, and a live working sibling.
#[test]
fn released_carrier_fails_promptly_before_and_during_credit_wait_without_leaking_credit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for inline in [true, false] {
        for release_while_parked in [false, true] {
            let case = format!("inline={inline} release_while_parked={release_while_parked}");
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let (client_stream, mut server) = duplex(16 * 1024);
                let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                let mars = MarsConnection::new(
                    Arc::clone(&mux),
                    test_template(),
                    &create_test_negotiated_settings_internal(),
                    RecoveryContext::new(),
                );

                // Exhaust all `INITIAL_SMP_WINDOW` credits cleanly without peer window growth,
                // then check the clean credit-exhausted SID back into `session_cache`!
                let mut net = mars.checkout_session().unwrap();
                let sid = net.smp_session_for_test().sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                for seq in 1..=INITIAL_SMP_WINDOW {
                    let mut req = tds_tabular_packet(b"q");
                    req[0] = PacketType::SqlBatch as u8;
                    net.send(&req).await.unwrap();
                    let (hdr, _) = read_peer_frame(&mut server).await;
                    assert_eq!((hdr.flags, hdr.sid, hdr.seqnum), (SmpFlags::Data, sid, seq));
                    let done = tds_done_token(0x0000, 0);
                    let reply = tds_tabular_packet(&done);
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, reply.len(), seq, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&reply).await.unwrap();
                    for _ in 0..done.len() {
                        let _ = crate::io::packet_reader::TdsPacketReader::read_byte(&mut net)
                            .await
                            .unwrap();
                    }
                    crate::io::packet_reader::TdsPacketReader::note_response_done(&mut net);
                }
                assert_eq!(net.smp_settlement(), SmpSettlement::Clean);
                mars.checkin_session(net);
                assert_eq!(mars.cached_session_count(), 1);

                // Check out that exact credit-exhausted SID as reset carrier!
                mars.try_prepare_reset(false).unwrap();
                let op = mars.admit_request(None, true, None, None).await.unwrap();
                let mut child = mars.build_admitted_client(&op).unwrap();
                assert_eq!(
                    child
                        .transport
                        .as_network()
                        .unwrap()
                        .smp_session_for_test()
                        .sid(),
                    sid,
                    "{case}: carrier must reuse the cached credit-exhausted SID"
                );

                let mut req = tds_tabular_packet(b"reset-no-credit");
                req[0] = PacketType::SqlBatch as u8;
                req[1] |= PacketStatusFlags::ResetConnection as u8;

                // Hold `SmpReadCell` on `inline == false` so `write_inline` returns
                // `Busy` and `multiplexer.rs`'s queued pre-credit gate is exercised!
                let cell = mux.read_cell().unwrap();
                let _held = (!inline).then(|| cell.lock_io());

                let send_res = if !release_while_parked {
                    drop(op);
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        child.transport.as_network_mut().unwrap().send(&req),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("{case}: released carrier hung waiting for credit!"))
                } else {
                    // Explicitly poll `send(&req)` once to `Poll::Pending` (confirming
                    // credit-wait registration on `send_window_notify`, zero reserved
                    // sends, and no reliance on sleep timing — `#14.1`) before drop(op)!
                    let mut send_fut = Box::pin(child.transport.as_network_mut().unwrap().send(&req));
                    assert!(
                        futures::poll!(send_fut.as_mut()).is_pending(),
                        "{case}: orphan must park in send_window_notify credit wait before guard release"
                    );
                    drop(op);
                    tokio::time::timeout(Duration::from_secs(2), send_fut)
                        .await
                        .unwrap_or_else(|_| {
                            panic!("{case}: parked carrier was NOT woken by guard release!")
                        })
                };
                drop(_held);
                drop(cell);

                assert!(
                    matches!(send_res, Err(Error::ConnectionClosed(_))),
                    "{case}: released carrier must fail locally, got {send_res:?}"
                );
                assert_eq!(
                    child
                        .transport
                        .as_network()
                        .unwrap()
                        .smp_session_for_test()
                        .lock_core_for_test()
                        .reserved_sends(),
                    0,
                    "{case}: zero leaked credit reservations"
                );
                let mut probe_buf = [0u8; 64];
                assert!(
                    tokio::time::timeout(Duration::from_millis(20), server.read(&mut probe_buf))
                        .await
                        .is_err(),
                    "{case}: zero bytes may hit the wire"
                );
                mars.checkin_client(child);

                assert!(!mars.is_dead(), "{case}: MarsConnection must remain live");
                let mut sib_op = mars.admit_request(None, true, None, None).await.unwrap();
                let mut sib = mars.build_admitted_client(&sib_op).unwrap();
                server.read_exact(&mut syn).await.unwrap();
                let sib_sid = sib
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                let srv = tokio::spawn(async move {
                    loop {
                        let (hdr, _) = read_peer_frame(&mut server).await;
                        if hdr.sid == sib_sid && hdr.flags == SmpFlags::Data {
                            break;
                        }
                    }
                    let mut body = tds_envchange_reset().to_vec();
                    body.extend_from_slice(&tds_done_token(0x0000, 0));
                    let reply = tds_tabular_packet(&body);
                    let mut h = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sib_sid, reply.len(), 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut h);
                    server.write_all(&h).await.unwrap();
                    server.write_all(&reply).await.unwrap();
                    server
                });
                sib.execute("SELECT 1".to_string(), ()).await.unwrap();
                let _server = srv.await.unwrap();
                sib_op.reset_guard.as_mut().unwrap().mark_acknowledged();
                mars.checkin_client(sib);
                drop(sib_op);
            });
        }
    }
}

/// Regression (Round-17 Findings #9 & #13):
/// 1. Pausing `ResetCarrierGuard::drop` at `after_rearm_phase_check` (AFTER
///    `with_rearm_allowed` checked `phase` and took its epoch snapshot!) and
///    delivering late queued `ERROR(20) + FIN` (vs `ERROR(16)`) MUST roll back
///    `Armed -> InFlight` so NO sibling admits before child disposal, then
///    child disposal retires class 20 vs admits sibling on class 16.
/// 2. Pausing at `before_rearm_lifecycle` and landing an undispatched 8-byte
///    same-SID `DATA` header in `io.rx` (`has_confirmed_rx_payload() == true`)
///    MUST likewise defer re-arm until child disposal (blocking early sibling
///    admission and retiring on completed `ERROR(20) + FIN`), whereas an 8-byte
///    unrelated-SID header or control frame does NOT block immediate re-arm.
#[test]
fn rearm_defers_across_after_phase_check_late_queued_and_undispatched_partial_rx() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Part 1 (#9): `after_rearm_phase_check` pause + late queued `ERROR(20)` vs `ERROR(16)`.
    for class in [20u8, 16u8] {
        let case = format!("part1_after_phase_check class={class}");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, child, op, sid, hit_rx, rel_tx) = rt.block_on(async {
            let (client_stream, mut server) = duplex(8 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let disp = child.mars_disposition().unwrap();
            let sid = child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let (hit_tx, hit_rx) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            disp.arm_pause_after_rearm_phase_check_for_test(hit_tx, rel_rx);
            (mars, mux, server, child, op, sid, hit_rx, rel_tx)
        });

        let dropper = std::thread::spawn(move || drop(op));
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let mut body = build_error_token_for_test(class);
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        rt.block_on(async {
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server.write_all(&fin).await.unwrap();
            assert!(mux.see_arrived().await, "{case}");
        });
        assert!(
            child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .has_queued_recv_bytes(),
            "{case}: precondition — late DATA must remain queued in child"
        );

        rel_tx.send(()).unwrap();
        dropper.join().unwrap();

        // Poll sibling `admit_request` directly to `Poll::Pending` + assert
        // `reset_pending()` stays `true` (proving `InFlight` deferral without
        // sleep-based timing assumptions — `#14.1`)!
        assert!(
            mars.reset_pending(),
            "{case}: reset barrier must stay InFlight before child disposal"
        );
        let mut sib_fut = Box::pin(mars.admit_request(None, true, None, None));
        rt.block_on(async {
            assert!(
                futures::poll!(sib_fut.as_mut()).is_pending(),
                "{case}: sibling MUST NOT admit before child disposal inspects late queued DATA!"
            );
        });

        mars.checkin_client(child);
        let sib_res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), sib_fut).await })
            .unwrap();
        if class >= 20 {
            assert!(mars.is_dead(), "{case}: class 20 must retire mux");
            assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{case}");
        } else {
            assert!(!mars.is_dead(), "{case}: class 16 must keep mux live");
            let mut sop = sib_res.unwrap();
            assert!(sop.reset_guard.is_some(), "{case}");
            sop.reset_guard.as_mut().unwrap().mark_acknowledged();
            drop(sop);
        }
        drop(rt);
    }

    // Part 2 (#13): undispatched 8-byte same-SID DATA header vs unrelated-SID control!
    for mode in [
        "same_sid_data_20",
        "same_sid_data_16",
        "unrelated_sid_control",
    ] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, child, op, sid, other_sid, hit_rx, rel_tx) =
            rt.block_on(async {
                let (client_stream, mut server) = duplex(8 * 1024);
                let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                let mars = MarsConnection::new(
                    Arc::clone(&mux),
                    test_template(),
                    &create_test_negotiated_settings_internal(),
                    RecoveryContext::new(),
                );
                let other = mars.checkout_session().unwrap();
                let other_sid = other.smp_session_for_test().sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();

                mars.try_prepare_reset(false).unwrap();
                let op = mars.admit_request(None, true, None, None).await.unwrap();
                let child = mars.build_admitted_client(&op).unwrap();
                let disp = child.mars_disposition().unwrap();
                let sid = child
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                server.read_exact(&mut syn).await.unwrap();
                let (hit_tx, hit_rx) = std::sync::mpsc::channel();
                let (rel_tx, rel_rx) = std::sync::mpsc::channel();
                disp.arm_pause_before_rearm_lifecycle_for_test(hit_tx, rel_rx);
                drop(other);
                let mut fin_o = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut fin_o).await.unwrap();
                (mars, mux, server, child, op, sid, other_sid, hit_rx, rel_tx)
            });

        let dropper = std::thread::spawn(move || drop(op));
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let class = if mode == "same_sid_data_16" {
            16u8
        } else {
            20u8
        };
        let mut body = build_error_token_for_test(class);
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let pkt = tds_tabular_packet(&body);
        let mut full_hdr = [0u8; SMP_HEADER_SIZE];
        if mode == "unrelated_sid_control" {
            SmpHeader::ack(other_sid, 0, INITIAL_SMP_WINDOW).encode(&mut full_hdr);
        } else {
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut full_hdr);
        }

        rt.block_on(async {
            server.write_all(&full_hdr[..8]).await.unwrap();
            let cell = mux.read_cell().unwrap();
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                if cell.try_lock_io().map(|io| io.rx().len()) == Some(8) {
                    break;
                }
                assert!(std::time::Instant::now() < dl, "{mode}");
            }
        });
        assert_eq!(
            child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .has_confirmed_rx_payload(),
            mode != "unrelated_sid_control",
            "{mode}: precondition on has_confirmed_rx_payload"
        );

        rel_tx.send(()).unwrap();
        dropper.join().unwrap();

        if mode == "unrelated_sid_control" {
            // Complete the remaining 8 bytes of `other_sid`'s ACK (unrelated partial
            // frame must not have deferred carrier re-arm; sibling MUST admit while
            // `child` is still undisposed!).
            rt.block_on(async {
                server.write_all(&full_hdr[8..]).await.unwrap();
            });
            let mut sop = rt
                .block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        mars.admit_request(None, true, None, None),
                    )
                    .await
                    .expect(
                        "unrelated-SID control prefix must not block re-arm before child disposal",
                    )
                })
                .unwrap();
            assert!(sop.reset_guard.is_some());
            sop.reset_guard.as_mut().unwrap().mark_acknowledged();
            drop(sop);
            mars.checkin_client(child);
        } else {
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            rt.block_on(async {
                server.write_all(&full_hdr[8..]).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                server.write_all(&fin).await.unwrap();
                assert!(mux.see_arrived().await, "{mode}");
            });
            assert!(
                mars.reset_pending(),
                "{mode}: undispatched 8-byte same-SID DATA header must keep reset barrier InFlight"
            );
            let mut sib_fut = Box::pin(mars.admit_request(None, true, None, None));
            rt.block_on(async {
                assert!(
                    futures::poll!(sib_fut.as_mut()).is_pending(),
                    "{mode}: undispatched 8-byte same-SID DATA header must defer re-arm until child disposal!"
                );
            });
            mars.checkin_client(child);
            let sib_res = rt
                .block_on(async { tokio::time::timeout(Duration::from_secs(5), sib_fut).await })
                .unwrap();
            if class >= 20 {
                assert!(mars.is_dead(), "{mode}");
                assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{mode}");
            } else {
                assert!(!mars.is_dead(), "{mode}");
                let mut sop = sib_res.unwrap();
                sop.reset_guard.as_mut().unwrap().mark_acknowledged();
                drop(sop);
            }
        }
        drop(rt);
    }
}

/// Regression (Round-17 Findings #10 & #15):
/// - Pausing a queued reset carrier right AFTER `drop(core)` and BEFORE its
///   post-unlock `on_enqueued` callback, delivering a clean peer `FIN` to
///   irrevocably refuse that generation, and dropping `ResetCarrierGuard` while
///   `on_enqueued` is still paused MUST observe the pre-bound clean refusal
///   lock-free (keeping `phase` a strict leaf lock), re-arm cleanly, and
///   preserve the active sibling and transaction `D`!
/// - Controls: still-`Pending` (no `FIN`) and stamped-then-`FIN` MUST retire.
#[test]
fn queued_reset_clean_fin_before_callback_rearms_lock_free_preserving_sibling_and_txn() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

    struct WriteGateDuplex {
        inner: DuplexStream,
        block_writes: Arc<AtomicBool>,
        write_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        write_blocked_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }
    impl AsyncRead for WriteGateDuplex {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for WriteGateDuplex {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.block_writes.load(Ordering::Acquire) {
                *self.write_waker.lock().unwrap() = Some(cx.waker().clone());
                if let Some(tx) = self.write_blocked_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                return Poll::Pending;
            }
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }
    impl Stream for WriteGateDuplex {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            true
        }
    }

    for outcome in ["clean_fin_refused", "still_pending", "stamped_then_fin"] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let block_writes = Arc::new(AtomicBool::new(false));
        let write_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
            Arc::new(std::sync::Mutex::new(None));
        let (wb_tx, wb_rx) = std::sync::mpsc::channel();

        let (mars, mux, mut server, mut child, op, sid, sib_net, cell, cb_hit_rx, cb_rel_tx) = rt
            .block_on(async {
                let (client_stream, mut server) = duplex(16 * 1024);
                let mux = SmpMultiplexer::start(
                    Box::new(WriteGateDuplex {
                        inner: client_stream,
                        block_writes: Arc::clone(&block_writes),
                        write_waker: Arc::clone(&write_waker),
                        write_blocked_tx: std::sync::Mutex::new(Some(wb_tx)),
                    }),
                    INITIAL_SMP_WINDOW,
                );
                let mars = MarsConnection::new(
                    Arc::clone(&mux),
                    test_template(),
                    &create_test_negotiated_settings_internal(),
                    RecoveryContext::new(),
                );
                let sib_net = mars.checkout_session().unwrap();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();

                mars.txn_state
                    .lock()
                    .unwrap()
                    .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xBEEF, true)
                    .unwrap();
                mars.try_prepare_reset(true).unwrap();
                let op = mars.admit_request(None, true, None, None).await.unwrap();
                let child = mars.build_admitted_client(&op).unwrap();
                let sid = child
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                server.read_exact(&mut syn).await.unwrap();
                let cell = mux.read_cell().unwrap();
                let _free = cell.lock_io();
                drop(_free);

                let (cb_hit_tx, cb_hit_rx) = std::sync::mpsc::channel();
                let (cb_rel_tx, cb_rel_rx) = std::sync::mpsc::channel();
                mux.set_before_data_enqueued_callback_for_test(move || {
                    let _ = cb_hit_tx.send(());
                    let _ = cb_rel_rx.recv_timeout(Duration::from_secs(5));
                });
                (
                    mars, mux, server, child, op, sid, sib_net, cell, cb_hit_rx, cb_rel_tx,
                )
            });

        // For `clean_fin_refused`, wedge a sibling write in `WriteState::Writing`
        // BEFORE enqueuing the carrier's queued reset so `SmpDriver` cannot stamp
        // the carrier's reset while `poll_reads` dispatches the clean peer `FIN`!
        let sib_task = if outcome == "clean_fin_refused" {
            block_writes.store(true, Ordering::Release);
            let mut s = sib_net;
            let t = rt.spawn(async move {
                let mut req = tds_tabular_packet(b"sib-blocked");
                req[0] = PacketType::SqlBatch as u8;
                let _ = s.send(&req).await;
                s
            });
            wb_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("sibling write must block in poll_write");
            Some(t)
        } else {
            drop(sib_net);
            let _ = rt.block_on(read_peer_frame(&mut server)); // consume sibling FIN
            None
        };

        let held = cell.lock_io();
        let handle = rt.handle().clone();
        let send_task = std::thread::spawn(move || {
            handle.block_on(async move {
                let mut req = tds_tabular_packet(b"queued-reset");
                req[0] = PacketType::SqlBatch as u8;
                req[1] |= PacketStatusFlags::ResetConnection as u8;
                let res = child.transport.as_network_mut().unwrap().send(&req).await;
                (child, res)
            })
        });
        cb_hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("queued carrier must pause right after drop(core) before on_enqueued");

        match outcome {
            "clean_fin_refused" => {
                // Deliver clean peer FIN behind the blocked sibling write!
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
                rt.block_on(async {
                    server.write_all(&fin).await.unwrap();
                });
                drop(held);
                assert!(rt.block_on(mux.see_arrived()));
                assert!(
                    op.reset_guard.as_ref().unwrap().was_refused_unstamped(),
                    "FIN dispatched behind blocked sibling write must irrevocably refuse pre-bound generation before on_enqueued"
                );
                // Drop guard while `on_enqueued` is STILL paused -> lock-free re-arm!
                drop(op);
                cb_rel_tx.send(()).unwrap();
                // Unblock sibling write so `send_task` and `sib_task` finish cleanly.
                block_writes.store(false, Ordering::Release);
                if let Some(w) = write_waker.lock().unwrap().take() {
                    w.wake();
                }
                let (sib_frame_hdr, _) = rt.block_on(read_peer_frame(&mut server));
                assert_ne!(
                    sib_frame_hdr.sid, sid,
                    "refused carrier must never hit the wire"
                );
                let (child, send_res) = send_task.join().unwrap();
                assert!(matches!(send_res, Err(Error::ConnectionClosed(_))));
                // Answer the sibling's `sib-blocked` request cleanly before dropping it
                // so no unanswered sibling retires the live connection (`#14.2`)!
                let done = tds_done_token(0x0000, 0);
                let sib_reply = tds_tabular_packet(&done);
                let mut rh = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sib_frame_hdr.sid, sib_reply.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut rh);
                rt.block_on(async {
                    server.write_all(&rh).await.unwrap();
                    server.write_all(&sib_reply).await.unwrap();
                });
                if let Some(t) = sib_task {
                    let mut s = rt.block_on(t).unwrap();
                    rt.block_on(async {
                        for _ in 0..done.len() {
                            let _ = crate::io::packet_reader::TdsPacketReader::read_byte(&mut s)
                                .await
                                .unwrap();
                        }
                        crate::io::packet_reader::TdsPacketReader::note_response_done(&mut s);
                    });
                    mars.checkin_session(s);
                }
                mars.checkin_client(child);
                assert!(
                    !mars.is_dead(),
                    "clean_fin_refused: lock-free pre-bound tracker must re-arm without killing mux!"
                );
                assert_eq!(
                    mars.txn_state.lock().unwrap().descriptor(),
                    0xBEEF,
                    "clean_fin_refused: active txn D must survive!"
                );
                // Verify a fresh sibling claims the re-armed `ResetConnectionSkipTran` mode (`#14.2`)!
                let mut retry_op = rt
                    .block_on(mars.admit_request(None, true, None, None))
                    .unwrap();
                assert_eq!(
                    retry_op.reset_guard.as_ref().map(|g| g.mode()),
                    Some(ResetConnectionMode::ResetSkipTran),
                    "clean_fin_refused: fresh sibling must inherit ResetSkipTran ownership"
                );
                retry_op.reset_guard.as_mut().unwrap().mark_acknowledged();
                drop(retry_op);
            }
            "still_pending" => {
                drop(op);
                drop(held);
                cb_rel_tx.send(()).unwrap();
                let (child, _send_res) = send_task.join().unwrap();
                assert!(
                    mars.is_dead(),
                    "still_pending: indeterminate Pending send must retire!"
                );
                mars.checkin_client(child);
            }
            "stamped_then_fin" => {
                drop(held);
                // Trigger a driver poll via a harmless catch-up + wait for stamped DATA on wire.
                let read_task = rt.spawn(async move {
                    let f = read_peer_frame(&mut server).await;
                    (server, f)
                });
                let _ = rt.block_on(mux.see_arrived());
                let (mut server, (hdr, _)) = rt
                    .block_on(async {
                        tokio::time::timeout(Duration::from_secs(5), read_task).await
                    })
                    .unwrap()
                    .unwrap();
                assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Data, sid));
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 0, INITIAL_SMP_WINDOW).encode(&mut fin);
                rt.block_on(async {
                    server.write_all(&fin).await.unwrap();
                    assert!(mux.see_arrived().await);
                });
                drop(op);
                cb_rel_tx.send(()).unwrap();
                let (child, _send_res) = send_task.join().unwrap();
                assert!(
                    mars.is_dead(),
                    "stamped_then_fin: stamped carrier must retire!"
                );
                mars.checkin_client(child);
            }
            _ => unreachable!(),
        }
        drop(cell);
        drop(rt);
    }
}

/// Regression (Round-17 Finding #11): end-to-end idle `poll_shutdown`-pending
/// MARS drain MUST preserve `BrokenIdle` on empty EOF, complete peer `FIN`,
/// `ACK + 0-byte DATA + FIN`, and split peer `FIN` (4 B + 12 B), while
/// converting truncated `FIN` or 1-byte non-empty `DATA` into `BrokenUnrecoverable`.
#[test]
fn idle_shutdown_drain_complete_control_frames_preserve_broken_idle_vs_truncated_and_payload() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct ChunkedShutdownDrainStream {
        shutdown_pending: Arc<AtomicBool>,
        shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        chunks: std::sync::Mutex<std::collections::VecDeque<Vec<u8>>>,
        drain_eof_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        deliver_eof: Arc<AtomicBool>,
    }
    impl AsyncRead for ChunkedShutdownDrainStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if !self.deliver_eof.load(Ordering::Acquire) {
                return Poll::Pending;
            }
            if let Some(chunk) = self.chunks.lock().unwrap().pop_front() {
                buf.put_slice(&chunk);
                return Poll::Ready(Ok(()));
            }
            if let Some(tx) = self.drain_eof_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            Poll::Ready(Ok(()))
        }
    }
    impl AsyncWrite for ChunkedShutdownDrainStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if self.shutdown_pending.load(Ordering::Acquire) {
                self.deliver_eof.store(true, Ordering::Release);
                *self.shutdown_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }
    }
    impl Stream for ChunkedShutdownDrainStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    let enc = |hdr: SmpHeader, body: &[u8]| {
        let mut out = vec![0u8; SMP_HEADER_SIZE + body.len()];
        let arr: &mut [u8; SMP_HEADER_SIZE] = (&mut out[..SMP_HEADER_SIZE]).try_into().unwrap();
        hdr.encode(arr);
        out[SMP_HEADER_SIZE..].copy_from_slice(body);
        out
    };
    let fin = enc(SmpHeader::fin(0, 0, INITIAL_SMP_WINDOW), &[]);
    let ack = enc(SmpHeader::ack(0, 0, INITIAL_SMP_WINDOW), &[]);
    let empty_data = enc(SmpHeader::data(0, 0, 1, INITIAL_SMP_WINDOW).unwrap(), &[]);
    let nonempty_data = enc(SmpHeader::data(0, 1, 1, INITIAL_SMP_WINDOW).unwrap(), b"x");
    let mut ack_empty_fin = Vec::new();
    ack_empty_fin.extend_from_slice(&ack);
    ack_empty_fin.extend_from_slice(&empty_data);
    ack_empty_fin.extend_from_slice(&fin);

    let cases: &[(&str, Vec<Vec<u8>>, bool)] = &[
        ("empty", vec![], true),
        ("complete_fin", vec![fin.clone()], true),
        ("ack_empty_data_fin", vec![ack_empty_fin], true),
        (
            "split_fin",
            vec![fin[..4].to_vec(), fin[4..].to_vec()],
            true,
        ),
        ("truncated_fin", vec![fin[..8].to_vec()], false),
        ("nonempty_data", vec![nonempty_data], false),
    ];

    for (label, chunks, expect_broken_idle) in cases {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let shutdown_pending = Arc::new(AtomicBool::new(true));
        let shutdown_waker = Arc::new(std::sync::Mutex::new(None));
        let deliver_eof = Arc::new(AtomicBool::new(false));
        let (eof_tx, eof_rx) = std::sync::mpsc::channel();
        let (mux, mars, bare, sd_task) = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(ChunkedShutdownDrainStream {
                    shutdown_pending: Arc::clone(&shutdown_pending),
                    shutdown_waker: Arc::clone(&shutdown_waker),
                    chunks: std::sync::Mutex::new(chunks.iter().cloned().collect()),
                    drain_eof_tx: std::sync::Mutex::new(Some(eof_tx)),
                    deliver_eof: Arc::clone(&deliver_eof),
                }),
                INITIAL_SMP_WINDOW,
            );
            let mut rec = RecoveryContext::new();
            rec.session_recovery_negotiated = true;
            rec.client_context = Some(Box::new(ClientContext {
                connect_retry_count: 1,
                ..Default::default()
            }));
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                rec,
            );
            let bare = mars.checkout_session().unwrap();
            let mux_c = Arc::clone(&mux);
            let sd_task = tokio::spawn(async move { mux_c.shutdown(true).await });
            (mux, mars, bare, sd_task)
        });
        eof_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let cell = mux.read_cell().unwrap();
        let _free = cell.lock_io();
        drop(_free);
        drop(cell);

        mars.checkin_session(bare);
        shutdown_pending.store(false, Ordering::Release);
        if let Some(w) = shutdown_waker.lock().unwrap().take() {
            w.wake();
        }
        rt.block_on(async { tokio::time::timeout(Duration::from_secs(5), sd_task).await })
            .unwrap()
            .unwrap()
            .unwrap();
        drop(rt);
        drop(mux);
        if *expect_broken_idle {
            assert!(
                !mars.is_dead() && mars.awaits_recovery() && !mars.session_recovery_disabled(),
                "case={label}: complete control frame during shutdown drain must preserve BrokenIdle!"
            );
        } else {
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "case={label}: truncated or non-empty DATA during shutdown drain must set BrokenUnrecoverable!"
            );
        }
    }
}

/// Regression (Round-17 Finding #12 — driver-owned `see_arrived`): when the
/// driver's own `poll_read` fires `mux.abort()` while `see_arrived()` is
/// awaiting a new catch-up epoch, `see_arrived()` MUST return `false` (never
/// `true` via a post-abort `caught_up` ACK or unchecked epoch-hit return).
#[test]
fn driver_owned_see_arrived_returns_false_when_abort_fires_during_driver_poll_read() {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct DriverAbortOnRead {
        init_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        arm: Arc<AtomicBool>,
        hit_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        rel_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }
    impl AsyncRead for DriverAbortOnRead {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(tx) = self.init_tx.lock().unwrap().take() {
                let _ = tx.send(());
                return Poll::Pending;
            }
            if self.arm.load(Ordering::Acquire)
                && let Some(tx) = self.hit_tx.lock().unwrap().take()
            {
                let _ = tx.send(());
                if let Some(rx) = self.rel_rx.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
            Poll::Pending
        }
    }
    impl AsyncWrite for DriverAbortOnRead {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    impl Stream for DriverAbortOnRead {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    // Sub-case 1: abort fires during driver's `poll_read` while `see_arrived`
    // is already paused past `:264` (`is_stopping_or_dead`) right before `:267`
    // (`caught_up_to`).
    // Sub-case 2: driver cleanly completes `poll_read` (`caught_up_to(epoch) == true`)
    // AND THEN `mux.abort()` fires while `see_arrived` is paused past `:264`
    // right before `:267`, directly exercising `:268`'s `!is_stopping_or_dead()`.
    for abort_after_clean_poll in [false, true] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let arm = Arc::new(AtomicBool::new(false));
        let (init_tx, init_rx) = std::sync::mpsc::channel();
        let (hit_tx, hit_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        let mux = rt.block_on(async {
            let mux = SmpMultiplexer::start(
                Box::new(DriverAbortOnRead {
                    init_tx: std::sync::Mutex::new(Some(init_tx)),
                    arm: Arc::clone(&arm),
                    hit_tx: std::sync::Mutex::new(Some(hit_tx)),
                    rel_rx: std::sync::Mutex::new(Some(rel_rx)),
                }),
                INITIAL_SMP_WINDOW,
            );
            init_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            mux
        });

        let (sa_hit_tx, sa_hit_rx) = std::sync::mpsc::channel();
        let (sa_rel_tx, sa_rel_rx) = std::sync::mpsc::channel();
        mux.set_before_see_arrived_epoch_check_for_test(move || {
            let _ = sa_hit_tx.send(());
            let _ = sa_rel_rx.recv_timeout(Duration::from_secs(5));
        });

        arm.store(true, Ordering::Release);
        let handle = rt.handle().clone();
        let mux_s = Arc::clone(&mux);
        let see_thread = std::thread::spawn(move || handle.block_on(mux_s.see_arrived()));
        sa_hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("see_arrived must pause past :264 before :267");
        // Wake SmpDriver (e.g. via a session open) so the driver runs its own
        // `poll_read` on the new catch-up epoch while `see_arrived` is paused!
        let _wake_drv = mux.open_session().unwrap();
        hit_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("driver's own poll_read must pause on the new catch-up epoch");
        if abort_after_clean_poll {
            // Let driver cleanly complete `poll_read` and advance `caught_up` FIRST!
            rel_tx.send(()).unwrap();
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            drop(cell);
            mux.abort();
        } else {
            mux.abort();
            rel_tx.send(()).unwrap();
        }
        sa_rel_tx.send(()).unwrap();
        let res = see_thread.join().unwrap();
        assert!(
            !res,
            "abort_after_clean_poll={abort_after_clean_poll}: driver-owned see_arrived must return false after abort"
        );
        drop(mux);
        drop(rt);
    }
}

/// Regression (Round-17 Finding #16): parsing ONLY `COLMETADATA` out of a
/// single EOM `[COLMETADATA, ROW, DONE]` reply, settling with `Discard`
/// (`discard_unread`), and then running a second request on the SAME checkout
/// whose `ERROR(20) + DONE_ERROR + FIN` reply stays unread (both queued-only
/// and framed-into-buffer) MUST NOT leave the wire scanner poisoned in
/// `Inactive` — check-in/drop MUST retire the mux (crossed against class 16
/// controls).
#[tokio::test]
async fn partial_read_then_discard_does_not_poison_next_message_fatal_scan_on_same_checkout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for queued_only in [true, false] {
        for class in [20u8, 16u8] {
            let case = format!("queued_only={queued_only} class={class}");
            let (client_stream, mut server) = duplex(16 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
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

            // 1. Single EOM `[COLMETADATA, ROW, DONE]`: parse ONLY `COLMETADATA` so
            //    `rearm_inbound_fatal_scanner_after_parse` sees unread `ROW` AFTER the
            //    wire scanner already reached EOM and reset `prefix = ExpectToken`!
            let server_step1 = tokio::spawn(async move {
                let _ = read_peer_frame(&mut server).await;
                let mut body = build_colmetadata_int4_for_test();
                body.push(0xD1);
                body.extend_from_slice(&42i32.to_le_bytes());
                body.extend_from_slice(&tds_done_token(0x0000, 1));
                let pkt = tds_tabular_packet(&body);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                server
            });
            client.execute("SELECT 42".to_string(), ()).await.unwrap();
            let mut server = server_step1.await.unwrap();

            // Discard unread `[ROW, DONE]` via `settle_smp_session` (resets clean)!
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            client
                .transport
                .as_network_mut()
                .unwrap()
                .settle_smp_session(deadline)
                .await
                .unwrap();

            // 2. Send req 2 on the SAME checkout -> server sends `ERROR(class) + DONE + FIN`!
            let server_step2 = tokio::spawn(async move {
                let _ = read_peer_frame(&mut server).await;
                let mut body = build_error_token_for_test(class);
                body.extend_from_slice(&tds_done_token(0x0002, 0));
                let pkt = tds_tabular_packet(&body);
                let mut h = [0u8; SMP_HEADER_SIZE];
                SmpHeader::data(sid, pkt.len(), 2, INITIAL_SMP_WINDOW)
                    .unwrap()
                    .encode(&mut h);
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 2, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                server.write_all(&fin).await.unwrap();
                server
            });
            let mut req2 = tds_tabular_packet(b"second");
            req2[0] = PacketType::SqlBatch as u8;
            client
                .transport
                .as_network_mut()
                .unwrap()
                .send(&req2)
                .await
                .unwrap();
            let _server = server_step2.await.unwrap();
            assert!(mux.see_arrived().await, "{case}");
            if !queued_only {
                let net = client.transport.as_network_mut().unwrap();
                let b = crate::io::packet_reader::TdsPacketReader::read_byte(net)
                    .await
                    .unwrap();
                assert_eq!(b, 0xAA, "{case}: leading byte must be ERROR token tag");
            }

            mars.checkin_client(client);
            drop(op);
            assert_eq!(
                mars.is_dead(),
                class >= 20,
                "{case}: Discard after partial EOM read must NOT leave scanner Inactive for next message!"
            );
        }
    }
}

/// Regression (Round-18 Finding #2): holding `cmd_gate` past a queued send's
/// deadline OR cancelling its `CancelHandle` while waiting on `cmd_gate` MUST
/// reject the send under `cmd_gate` BEFORE pushing into `cmd_rx` (rolling back
/// credit & dispatch gate) with ZERO wire bytes emitted and an unskipped SMP
/// sequence number (`seq = 1`) on the next clean send.
#[test]
fn cmd_gate_contention_rechecks_deadline_and_cancel_without_writing_or_skipping_seq() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for reason in ["deadline", "cancel"] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mux, mut server, s1, cell) = rt.block_on(async {
            let (client_stream, mut server) = duplex(8 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let s1 = Arc::new(mux.open_session().unwrap());
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            (mux, server, s1, cell)
        });

        // Hold `cell` so `s1.send_data_gated` takes the queued path, AND hold
        // `cmd_gate` past the 20ms deadline (or until `cancel_token` cancels)!
        let held_cell = cell.lock_io();
        let held_gate = mux.lock_cmd_gate_for_test();
        let cancel = Arc::new(CancelHandle::new());
        let cancel_c = Arc::clone(&cancel);
        let deadline =
            (reason == "deadline").then(|| tokio::time::Instant::now() + Duration::from_millis(25));
        let s1_t = Arc::clone(&s1);
        let handle = rt.handle().clone();
        let send_thread = std::thread::spawn(move || {
            handle.block_on(async move {
                s1_t.send_data_gated(
                    b"must-not-write",
                    deadline,
                    Some(&cancel_c),
                    crate::connection::transport::smp::SendOptions {
                        await_write: true,
                        inline: false,
                        require_drained: false,
                        track_stamp_refusal: false,
                    },
                    None,
                    |_| {},
                )
                .await
            })
        });

        if reason == "deadline" {
            std::thread::sleep(Duration::from_millis(50));
        } else {
            std::thread::sleep(Duration::from_millis(15));
            cancel.cancel();
        }
        drop(held_gate);
        drop(held_cell);
        drop(cell);

        let err = send_thread.join().unwrap().unwrap_err();
        if reason == "deadline" {
            assert!(
                matches!(err, Error::TimeoutError(_)),
                "{reason}: expected TimeoutError under cmd_gate, got {err:?}"
            );
        } else {
            assert!(
                matches!(err, Error::OperationCancelledError(_)),
                "{reason}: expected OperationCancelledError under cmd_gate, got {err:?}"
            );
        }
        assert_eq!(
            s1.lock_core_for_test().reserved_sends(),
            0,
            "{reason}: rejected cmd_gate send must release reserved credit"
        );
        // Zero bytes hit the wire AND the next clean send still uses seq == 1!
        rt.block_on(async {
            let mut probe = [0u8; 64];
            assert!(
                tokio::time::timeout(Duration::from_millis(20), server.read(&mut probe))
                    .await
                    .is_err(),
                "{reason}: zero wire bytes may be emitted"
            );
            s1.send_data(b"clean-after", None, None).await.unwrap();
            let (hdr, body) = read_peer_frame(&mut server).await;
            assert_eq!(
                hdr.seqnum, 1,
                "{reason}: rejected send must not skip SMP seqnum"
            );
            assert_eq!(body, b"clean-after");
            server.write_all(&[]).await.unwrap();
        });
        drop(s1);
        drop(mux);
        drop(rt);
    }
}

/// Regression (Round-18 Finding #4 & Copilot thread 5115587176): discarding
/// non-empty `DATA` or malformed framing during graceful shutdown MUST publish
/// sticky shared dirty-RX evidence (`FLAG_TRUNCATED_RX`) BEFORE discard so
/// **every** subsequent terminal exit (`ConnectionReset` read error,
/// `poll_shutdown` `Ok(())` completion, direct `mux.abort()`, and `SmpDriver::drop`
/// without EOF) publishes `BrokenUnrecoverable` (`had_truncated_rx_on_failure == true`),
/// while complete control frames (`FIN`, `ACK`, 0-byte `DATA`) stay clean (`BrokenIdle`).
#[test]
fn shutdown_discard_nonempty_data_and_malformed_stay_truncated_across_read_error_completion_abort_and_drop()
 {
    use crate::connection::transport::network_transport::Stream;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    #[derive(Clone, Copy)]
    enum ExitKind {
        ReadReset,
        ShutdownOk,
        DirectAbort,
        DriverDrop,
    }

    struct ShutdownExitStream {
        chunks: std::sync::Mutex<std::collections::VecDeque<Vec<u8>>>,
        enter_drain: Arc<AtomicBool>,
        consumed_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        trigger_read_reset: Arc<AtomicBool>,
        read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
        shutdown_pending: Arc<AtomicBool>,
        shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>>,
    }
    impl AsyncRead for ShutdownExitStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if !self.enter_drain.load(Ordering::Acquire) {
                return Poll::Pending;
            }
            if let Some(chunk) = self.chunks.lock().unwrap().pop_front() {
                buf.put_slice(&chunk);
                return Poll::Ready(Ok(()));
            }
            if let Some(tx) = self.consumed_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if self.trigger_read_reset.load(Ordering::Acquire) {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "peer reset after shutdown discard",
                )));
            }
            *self.read_waker.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        }
    }
    impl AsyncWrite for ShutdownExitStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            self.enter_drain.store(true, Ordering::Release);
            if self.shutdown_pending.load(Ordering::Acquire) {
                *self.shutdown_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }
    }
    impl Stream for ShutdownExitStream {
        fn tls_handshake_starting(&mut self) {}
        fn tls_handshake_completed(&mut self) {}
        fn delimits_writes(&self) -> bool {
            false
        }
    }

    let enc = |hdr: SmpHeader, body: &[u8]| {
        let mut out = vec![0u8; SMP_HEADER_SIZE + body.len()];
        let arr: &mut [u8; SMP_HEADER_SIZE] = (&mut out[..SMP_HEADER_SIZE]).try_into().unwrap();
        hdr.encode(arr);
        out[SMP_HEADER_SIZE..].copy_from_slice(body);
        out
    };
    let complete_fin = enc(SmpHeader::fin(0, 0, INITIAL_SMP_WINDOW), &[]);
    let nonempty_data = enc(SmpHeader::data(0, 1, 1, INITIAL_SMP_WINDOW).unwrap(), b"x");
    let malformed = vec![0xFFu8; SMP_HEADER_SIZE];

    for (payload_label, bytes, expect_truncated) in [
        ("complete_fin", complete_fin, false),
        ("nonempty_data", nonempty_data, true),
        ("malformed", malformed, true),
    ] {
        for exit in [
            ExitKind::ReadReset,
            ExitKind::ShutdownOk,
            ExitKind::DirectAbort,
            ExitKind::DriverDrop,
        ] {
            let case = format!(
                "payload={payload_label} exit={}",
                match exit {
                    ExitKind::ReadReset => "read_reset",
                    ExitKind::ShutdownOk => "shutdown_ok",
                    ExitKind::DirectAbort => "direct_abort",
                    ExitKind::DriverDrop => "driver_drop",
                }
            );
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let enter_drain = Arc::new(AtomicBool::new(false));
            let trigger_read_reset = Arc::new(AtomicBool::new(false));
            let read_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
                Arc::new(std::sync::Mutex::new(None));
            let shutdown_pending = Arc::new(AtomicBool::new(true));
            let shutdown_waker: Arc<std::sync::Mutex<Option<std::task::Waker>>> =
                Arc::new(std::sync::Mutex::new(None));
            let (consumed_tx, consumed_rx) = std::sync::mpsc::channel();
            let (mux, mars, sd_task) = rt.block_on(async {
                let mux = SmpMultiplexer::start(
                    Box::new(ShutdownExitStream {
                        chunks: std::sync::Mutex::new(std::collections::VecDeque::from([
                            bytes.clone()
                        ])),
                        enter_drain: Arc::clone(&enter_drain),
                        consumed_tx: std::sync::Mutex::new(Some(consumed_tx)),
                        trigger_read_reset: Arc::clone(&trigger_read_reset),
                        read_waker: Arc::clone(&read_waker),
                        shutdown_pending: Arc::clone(&shutdown_pending),
                        shutdown_waker: Arc::clone(&shutdown_waker),
                    }),
                    INITIAL_SMP_WINDOW,
                );
                let mut rec = RecoveryContext::new();
                rec.session_recovery_negotiated = true;
                rec.client_context = Some(Box::new(ClientContext {
                    connect_retry_count: 1,
                    ..Default::default()
                }));
                let mars = MarsConnection::new(
                    Arc::clone(&mux),
                    test_template(),
                    &create_test_negotiated_settings_internal(),
                    rec,
                );
                let net = mars.checkout_session().unwrap();
                mars.checkin_session(net);
                let mux_c = Arc::clone(&mux);
                let sd_task = tokio::spawn(async move { mux_c.shutdown(true).await });
                (mux, mars, sd_task)
            });

            // Wait until `ShutdownRxDiscardScanner` has consumed `bytes` and hit `Pending`
            // (so `io.rx` is completely EMPTY before the terminal exit runs!).
            consumed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let cell = mux.read_cell().unwrap();
            assert!(
                cell.lock_io().rx().is_empty(),
                "{case}: io.rx must be empty after discard before terminal exit"
            );
            drop(cell);

            match exit {
                ExitKind::ReadReset => {
                    trigger_read_reset.store(true, Ordering::Release);
                    if let Some(w) = read_waker.lock().unwrap().take() {
                        w.wake();
                    }
                    let _ = rt.block_on(async {
                        tokio::time::timeout(Duration::from_secs(5), sd_task).await
                    });
                    drop(rt);
                }
                ExitKind::ShutdownOk => {
                    shutdown_pending.store(false, Ordering::Release);
                    if let Some(w) = shutdown_waker.lock().unwrap().take() {
                        w.wake();
                    }
                    rt.block_on(async {
                        tokio::time::timeout(Duration::from_secs(5), sd_task).await
                    })
                    .unwrap()
                    .unwrap()
                    .unwrap();
                    drop(rt);
                }
                ExitKind::DirectAbort => {
                    mux.abort();
                    let _ = rt.block_on(async {
                        tokio::time::timeout(Duration::from_secs(5), sd_task).await
                    });
                    drop(rt);
                }
                ExitKind::DriverDrop => {
                    drop(rt);
                }
            }
            assert_eq!(
                mux.had_truncated_rx_on_failure(),
                expect_truncated,
                "{case}: had_truncated_rx_on_failure mismatch"
            );
            if expect_truncated {
                assert!(
                    mars.is_dead() && !mars.awaits_recovery(),
                    "{case}: discarded non-empty DATA/malformed must publish BrokenUnrecoverable!"
                );
            } else {
                assert!(
                    !mars.is_dead() && mars.awaits_recovery() && !mars.session_recovery_disabled(),
                    "{case}: complete FIN must preserve BrokenIdle!"
                );
            }
            drop(mux);
        }
    }
}

/// Regression (Round-18 Finding #5): disposing a clean losing carrier orphan
/// while `SmpReadCell` is held MUST defer RX verification via `SmpReadCell`'s
/// Dekker handoff rather than spuriously retiring sibling transaction `D`:
/// - When the busy cell is **empty**, `D`, recovery, and sibling I/O survive.
/// - When the busy cell actually holds a **same-SID `DATA` prefix**, releasing
///   the cell immediately retires `MarsConnection`.
#[test]
fn clean_orphan_disposal_under_busy_cell_preserves_sibling_txn_on_empty_and_retires_on_prefix() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for cell_has_prefix in [false, true] {
        for dispose_mode in ["checkin", "drop"] {
            let case = format!("cell_has_prefix={cell_has_prefix} dispose={dispose_mode}");
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let (client_stream, mut server) = duplex(8 * 1024);
                let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                let mars = MarsConnection::new(
                    Arc::clone(&mux),
                    test_template(),
                    &create_test_negotiated_settings_internal(),
                    RecoveryContext::new(),
                );
                mars.txn_state
                    .lock()
                    .unwrap()
                    .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xFACE, true)
                    .unwrap();
                mars.try_prepare_reset(true).unwrap();
                let op = mars.admit_request(None, true, None, None).await.unwrap();
                let mut child = mars.build_admitted_client(&op).unwrap();
                let sid = child
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                let cell = mux.read_cell().unwrap();
                let _free = cell.lock_io();
                drop(_free);

                // Release carrier guard -> sibling claims reset; orphan loses gate cleanly!
                drop(op);
                let mut sib_op = mars.admit_request(None, true, None, None).await.unwrap();
                let mut sib = mars.build_admitted_client(&sib_op).unwrap();
                server.read_exact(&mut syn).await.unwrap();
                let _free2 = cell.lock_io();
                drop(_free2);

                let mut req = tds_tabular_packet(b"orphan");
                req[0] = PacketType::SqlBatch as u8;
                req[1] |= PacketStatusFlags::ResetConnection as u8;
                assert!(matches!(
                    child.transport.as_network_mut().unwrap().send(&req).await,
                    Err(Error::ConnectionClosed(_))
                ));

                if cell_has_prefix {
                    // Land an 8-byte same-SID DATA prefix inside `io.rx` BEFORE locking cell!
                    let mut hdr = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, 21, 1, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut hdr);
                    server.write_all(&hdr[..8]).await.unwrap();
                    let dl = std::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        if cell.try_lock_io().map(|io| io.rx().len()) == Some(8) {
                            break;
                        }
                        assert!(std::time::Instant::now() < dl, "{case}");
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }

                // Hold `SmpReadCell` across the entire orphan disposal!
                let held = cell.lock_io();
                if dispose_mode == "checkin" {
                    mars.checkin_client(child);
                } else {
                    drop(child);
                }
                // Release `SmpReadCell` -> triggers Dekker deferred RX verifier!
                drop(held);
                drop(cell);

                if cell_has_prefix {
                    assert!(
                        mars.is_dead() && !mars.awaits_recovery(),
                        "{case}: busy cell holding same-SID DATA prefix must retire on release!"
                    );
                    drop(sib);
                    drop(sib_op);
                } else {
                    assert!(
                        !mars.is_dead() && !mars.session_recovery_disabled(),
                        "{case}: empty busy cell must preserve MarsConnection & recovery!"
                    );
                    assert_eq!(
                        mars.txn_state.lock().unwrap().descriptor(),
                        0xFACE,
                        "{case}: empty busy cell must preserve sibling transaction D!"
                    );
                    let sib_sid = sib
                        .transport
                        .as_network()
                        .unwrap()
                        .smp_session_for_test()
                        .sid();
                    let srv = tokio::spawn(async move {
                        loop {
                            let (hdr, _) = read_peer_frame(&mut server).await;
                            if hdr.sid == sib_sid && hdr.flags == SmpFlags::Data {
                                break;
                            }
                        }
                        let mut body = tds_envchange_reset().to_vec();
                        body.extend_from_slice(&tds_done_token(0x0000, 0));
                        let reply = tds_tabular_packet(&body);
                        let mut h = [0u8; SMP_HEADER_SIZE];
                        SmpHeader::data(sib_sid, reply.len(), 1, INITIAL_SMP_WINDOW)
                            .unwrap()
                            .encode(&mut h);
                        server.write_all(&h).await.unwrap();
                        server.write_all(&reply).await.unwrap();
                        server
                    });
                    sib.execute("SELECT 1".to_string(), ()).await.unwrap();
                    let _server = srv.await.unwrap();
                    sib_op.reset_guard.as_mut().unwrap().mark_acknowledged();
                    mars.checkin_client(sib);
                    drop(sib_op);
                }
            });
        }
    }
}

/// Regression (Round-18 Finding #6): monotonic tier order (`io.rx` BEFORE
/// `entry.core`) ensures bytes transferring from `io.rx` into `entry.core`
/// between the two checks can NEVER slip past both checks and publish `Armed`
/// while the old child holds fatal `ERROR(20) + FIN` (contrasted against an
/// unrelated-SID control frame).
#[test]
fn rx_to_queue_transfer_between_rearm_tiers_cannot_publish_armed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for same_sid in [true, false] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (
            mars,
            mux,
            mut server,
            child,
            op,
            sid,
            other_sid,
            pre_hit_rx,
            pre_rel_tx,
            mid_hit_rx,
            mid_rel_tx,
        ) = rt.block_on(async {
            let (client_stream, mut server) = duplex(8 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            let other = mars.checkout_session().unwrap();
            let other_sid = other.smp_session_for_test().sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();

            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let disp = child.mars_disposition().unwrap();
            let sid = child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            server.read_exact(&mut syn).await.unwrap();

            let (pre_hit_tx, pre_hit_rx) = std::sync::mpsc::channel();
            let (pre_rel_tx, pre_rel_rx) = std::sync::mpsc::channel();
            disp.arm_pause_before_rearm_lifecycle_for_test(pre_hit_tx, pre_rel_rx);

            let (mid_hit_tx, mid_hit_rx) = std::sync::mpsc::channel();
            let (mid_rel_tx, mid_rel_rx) = std::sync::mpsc::channel();
            disp.arm_pause_between_rearm_tiers_for_test(mid_hit_tx, mid_rel_rx);
            drop(other);
            let mut fin_o = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut fin_o).await.unwrap();
            (
                mars, mux, server, child, op, sid, other_sid, pre_hit_rx, pre_rel_tx, mid_hit_rx,
                mid_rel_tx,
            )
        });

        let dropper = std::thread::spawn(move || drop(op));
        pre_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Land 8-byte header in `io.rx` BEFORE entering the two under-lifecycle tier checks!
        let mut body = build_error_token_for_test(20);
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let pkt = tds_tabular_packet(&body);
        let mut hdr = [0u8; SMP_HEADER_SIZE];
        if same_sid {
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut hdr);
        } else {
            SmpHeader::ack(other_sid, 0, INITIAL_SMP_WINDOW).encode(&mut hdr);
        }
        rt.block_on(async {
            server.write_all(&hdr[..8]).await.unwrap();
            let cell = mux.read_cell().unwrap();
            let dl = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if cell.try_lock_io().map(|io| io.rx().len()) == Some(8) {
                    break;
                }
                assert!(std::time::Instant::now() < dl);
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });

        // Resume into under-lifecycle tier 1 -> pause strictly BETWEEN tier 1 and tier 2!
        pre_rel_tx.send(()).unwrap();
        mid_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // While paused between tier 1 and tier 2, complete the frame and let SmpDriver
        // transfer it monotonically out of `io.rx` into `entry.core` (leaving `io.rx` empty)!
        rt.block_on(async {
            server.write_all(&hdr[8..]).await.unwrap();
            if same_sid {
                server.write_all(&pkt).await.unwrap();
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&fin).await.unwrap();
            }
            assert!(mux.see_arrived().await);
        });

        mid_rel_tx.send(()).unwrap();
        dropper.join().unwrap();

        if same_sid {
            // Tier 1 ALREADY observed the 8-byte same-SID prefix (and Tier 2 ALSO
            // observes the advanced epoch!) -> reset barrier stays `InFlight`, zero
            // early sibling admission, and child disposal retires MarsConnection!
            assert!(mars.reset_pending());
            let mut sib_fut = Box::pin(mars.admit_request(None, true, None, None));
            rt.block_on(async {
                assert!(
                    futures::poll!(sib_fut.as_mut()).is_pending(),
                    "same_sid: rx->queue transfer must NOT publish Armed before child disposal!"
                );
            });
            mars.checkin_client(child);
            let res = rt
                .block_on(async { tokio::time::timeout(Duration::from_secs(5), sib_fut).await })
                .unwrap();
            assert!(mars.is_dead());
            assert!(matches!(res, Err(Error::ConnectionClosed(_))));
        } else {
            let mut sop = rt
                .block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        mars.admit_request(None, true, None, None),
                    )
                    .await
                    .unwrap()
                })
                .unwrap();
            assert!(sop.reset_guard.is_some());
            sop.reset_guard.as_mut().unwrap().mark_acknowledged();
            drop(sop);
            mars.checkin_client(child);
        }
        drop(rt);
    }
}

/// Regression (Round-18 Finding #7 & Copilot thread 5115587153):
/// 1. (`#7`) When `ERROR(16) + DONE_ERROR + FIN` arrives during `before_rearm_lifecycle`
///    and `checkin_client` finishes (reconciling class-16 non-fatally and marking
///    `Done`) BEFORE the guard resumes, the guard MUST preserve the live mux
///    (while `ERROR(20)` retires it).
/// 2. (`5115587153`) When an undispatched carrier is cleanly checked into
///    `session_cache` (`DisposalFinished`) while `op` is retained and a waiting
///    sibling is parked on `admit_request`, fatal `DATA(EOM DONE_SRVERROR)` (or
///    `ERROR(20)`) arriving on the cached SID BEFORE `drop(op)` MUST retire
///    `MarsConnection`, clear `session_cache`, and reject the waiting sibling
///    BEFORE checkout (paired with clean control admitting the sibling).
#[test]
fn completed_disposal_preserves_reconciled_class16_while_retiring_post_cache_fatal_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Part 1 (#7): `before_rearm_lifecycle` -> `ERROR(16)` vs `ERROR(20)` -> `checkin_client` -> resume guard!
    for class in [16u8, 20u8] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, child, op, sid, hit_rx, rel_tx) = rt.block_on(async {
            let (client_stream, mut server) = duplex(8 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let disp = child.mars_disposition().unwrap();
            let sid = child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let (hit_tx, hit_rx) = std::sync::mpsc::channel();
            let (rel_tx, rel_rx) = std::sync::mpsc::channel();
            disp.arm_pause_before_rearm_lifecycle_for_test(hit_tx, rel_rx);
            (mars, mux, server, child, op, sid, hit_rx, rel_tx)
        });

        let dropper = std::thread::spawn(move || drop(op));
        hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let mut body = build_error_token_for_test(class);
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let pkt = tds_tabular_packet(&body);
        let mut h = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h);
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
        rt.block_on(async {
            server.write_all(&h).await.unwrap();
            server.write_all(&pkt).await.unwrap();
            server.write_all(&fin).await.unwrap();
            assert!(mux.see_arrived().await);
        });

        // Finish `checkin_client` BEFORE resuming the guard!
        mars.checkin_client(child);
        rel_tx.send(()).unwrap();
        dropper.join().unwrap();

        if class >= 20 {
            assert!(mars.is_dead(), "class 20 must retire mux");
        } else {
            assert!(
                !mars.is_dead(),
                "completed non-fatal class-16 child disposal must NOT be over-retired by guard (#7)!"
            );
            let mut sop = rt
                .block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        mars.admit_request(None, true, None, None),
                    )
                    .await
                    .unwrap()
                })
                .unwrap();
            assert!(sop.reset_guard.is_some());
            sop.reset_guard.as_mut().unwrap().mark_acknowledged();
            drop(sop);
        }
        drop(rt);
    }

    // Part 2 (Copilot 5115587153): clean carrier cached (`DisposalFinished`) while
    // `op` is retained -> post-cache `DONE_SRVERROR` / `ERROR(20)` vs clean control!
    for mode in [
        "post_cache_done_srverror",
        "post_cache_error20",
        "clean_control",
    ] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, op, sid) = rt.block_on(async {
            let (client_stream, mut server) = duplex(8 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let sid = child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            // Check in cleanly into `session_cache` while STILL retaining `op`!
            mars.checkin_client(child);
            assert_eq!(mars.cached_session_count(), 1);
            (mars, mux, server, op, sid)
        });

        // Park a waiting sibling on `admit_request` BEFORE dropping `op`!
        let mut sib_fut = Box::pin(mars.admit_request(None, true, None, None));
        rt.block_on(async {
            assert!(futures::poll!(sib_fut.as_mut()).is_pending());
        });

        if mode != "clean_control" {
            let body = if mode == "post_cache_done_srverror" {
                tds_done_token(0x0100, 0).to_vec() // DONE_SRVERROR (MS-TDS 2.2.7.6)
            } else {
                let mut b = build_error_token_for_test(20);
                b.extend_from_slice(&tds_done_token(0x0002, 0));
                b
            };
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            rt.block_on(async {
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                assert!(mux.see_arrived().await);
            });
        }

        drop(op);
        let sib_res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), sib_fut).await })
            .unwrap();
        if mode == "clean_control" {
            assert!(!mars.is_dead(), "{mode}");
            let mut sop = sib_res.unwrap();
            assert!(sop.reset_guard.is_some());
            sop.reset_guard.as_mut().unwrap().mark_acknowledged();
            drop(sop);
        } else {
            assert!(
                mars.is_dead() && !mars.awaits_recovery(),
                "{mode}: post-cache fatal DATA must retire MarsConnection on DisposalFinished!"
            );
            assert_eq!(
                mars.cached_session_count(),
                0,
                "{mode}: fatal DisposalFinished must empty session_cache!"
            );
            assert!(
                matches!(sib_res, Err(Error::ConnectionClosed(_))),
                "{mode}: waiting sibling must be refused BEFORE checkout!"
            );
        }
        drop(rt);
    }
}

/// Regression (Round-18 Finding #9): when an empty `SmpReadCell` is transiently
/// held during `ResetCarrierGuard::drop` while the clean child is still alive,
/// releasing `SmpReadCell` MUST trigger the Dekker deferred RX verifier and
/// immediately unblock a waiting sibling **before** the clean child drops
/// (whereas a busy cell actually holding a same-SID `DATA` prefix stays fenced
/// until child disposal).
#[test]
fn transient_busy_cell_unblocks_clean_reset_barrier_on_handoff_before_child_drop() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for cell_has_prefix in [false, true] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, child, op, sid, cell) = rt.block_on(async {
            let (client_stream, mut server) = duplex(8 * 1024);
            let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
            let mars = MarsConnection::new(
                Arc::clone(&mux),
                test_template(),
                &create_test_negotiated_settings_internal(),
                RecoveryContext::new(),
            );
            mars.try_prepare_reset(false).unwrap();
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            let child = mars.build_admitted_client(&op).unwrap();
            let sid = child
                .transport
                .as_network()
                .unwrap()
                .smp_session_for_test()
                .sid();
            let mut syn = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut syn).await.unwrap();
            let cell = mux.read_cell().unwrap();
            let _free = cell.lock_io();
            drop(_free);
            (mars, mux, server, child, op, sid, cell)
        });

        let mut body = build_error_token_for_test(20);
        body.extend_from_slice(&tds_done_token(0x0002, 0));
        let pkt = tds_tabular_packet(&body);
        let mut hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut hdr);
        if cell_has_prefix {
            rt.block_on(async {
                server.write_all(&hdr[..8]).await.unwrap();
                let dl = std::time::Instant::now() + Duration::from_secs(5);
                loop {
                    if cell.try_lock_io().map(|io| io.rx().len()) == Some(8) {
                        break;
                    }
                    assert!(std::time::Instant::now() < dl);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            });
        }

        // Hold `SmpReadCell` across `drop(op)` while keeping `child` alive!
        let held = cell.lock_io();
        drop(op);
        assert!(
            mars.reset_pending(),
            "cell_has_prefix={cell_has_prefix}: reset barrier must stay InFlight while cell is held"
        );

        let mut sib_fut = Box::pin(mars.admit_request(None, true, None, None));
        rt.block_on(async {
            assert!(futures::poll!(sib_fut.as_mut()).is_pending());
        });

        // Release the transiently held `SmpReadCell` WITHOUT dropping `child` yet!
        drop(held);
        drop(cell);

        if !cell_has_prefix {
            // Empty busy cell -> Dekker release verifier immediately publishes `Armed`
            // and admits the waiting sibling BEFORE `child` is dropped!
            let mut sop = rt
                .block_on(async {
                    tokio::time::timeout(Duration::from_secs(2), sib_fut)
                        .await
                        .expect("sibling must NOT hang after empty busy cell releases!")
                })
                .unwrap();
            assert!(sop.reset_guard.is_some());
            sop.reset_guard.as_mut().unwrap().mark_acknowledged();
            drop(sop);
            mars.checkin_client(child);
        } else {
            // Real same-SID prefix -> stays fenced (`Pending`) until child disposal!
            rt.block_on(async {
                server.write_all(&hdr[8..]).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                let mut fin = [0u8; SMP_HEADER_SIZE];
                SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
                server.write_all(&fin).await.unwrap();
                assert!(mux.see_arrived().await);
                assert!(
                    futures::poll!(sib_fut.as_mut()).is_pending(),
                    "dirty busy cell must stay fenced until child disposal!"
                );
            });
            mars.checkin_client(child);
            let res = rt
                .block_on(async { tokio::time::timeout(Duration::from_secs(2), sib_fut).await })
                .unwrap();
            assert!(mars.is_dead());
            assert!(matches!(res, Err(Error::ConnectionClosed(_))));
        }
        drop(rt);
    }
}

/// Regression (Round-18 Finding #12): when `P1 (!EOM, COLMETADATA)` arrives in
/// SMP `DATA` frame 1, `next_row_cursor` parks `Pending`, and a **separate**
/// SMP `DATA` frame 2 delivers partial `P2` through the last byte of a complete
/// `ERROR(20)` (withholding `DONE` and `FIN` so the stream hits `Pending`
/// without EOF!), typed reads MUST immediately retire the mux (blocking
/// siblings) and surface SQL `50000` class 20 without hanging — contrasted
/// against incomplete `ERROR(20)` and class-16 partial `P2` (both stay `Pending`).
#[tokio::test]
async fn separate_smp_data_partial_p2_fatal_retires_and_surfaces_sql50000_on_pending() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for mode in [
        "complete_error20_partial_p2",
        "incomplete_error20",
        "complete_error16_partial_p2",
    ] {
        let (client_stream, mut server) = duplex(16 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &create_test_negotiated_settings_internal(),
            RecoveryContext::new(),
        );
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
        let mut sibling = mars.checkout_session().unwrap();
        server.read_exact(&mut syn).await.unwrap();

        // Frame 1: P1 (!EOM, COLMETADATA) ONLY!
        let server_p1 = tokio::spawn(async move {
            let _ = read_peer_frame(&mut server).await;
            let mut p1 = tds_tabular_packet(&build_colmetadata_int4_for_test());
            p1[1] = 0x00; // !EOM
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, p1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            server.write_all(&h).await.unwrap();
            server.write_all(&p1).await.unwrap();
            server
        });
        client.execute("SELECT 1".to_string(), ()).await.unwrap();
        let mut server = server_p1.await.unwrap();

        // Park `next_row_cursor` at `Pending` waiting for P2!
        let mut row_fut = Box::pin(client.next_row_cursor());
        assert!(
            futures::poll!(row_fut.as_mut()).is_pending(),
            "{mode}: next_row_cursor must park Pending after P1"
        );

        // Frame 2 (SEPARATE SMP DATA frame!): partial P2 with `DONE` & `FIN` withheld!
        let class = if mode == "complete_error16_partial_p2" {
            16u8
        } else {
            20u8
        };
        let err_tok = build_error_token_for_test(class);
        let done = tds_done_token(0x0002, 0);
        let mut p2_full_body = err_tok.clone();
        p2_full_body.extend_from_slice(&done);
        let p2_full = tds_tabular_packet(&p2_full_body);
        let send_len = if mode == "incomplete_error20" {
            8 + err_tok.len() - 2
        } else {
            8 + err_tok.len()
        };
        let p2_partial = &p2_full[..send_len];
        let mut h2 = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, p2_partial.len(), 2, INITIAL_SMP_WINDOW)
            .unwrap()
            .encode(&mut h2);
        server.write_all(&h2).await.unwrap();
        server.write_all(p2_partial).await.unwrap();

        if mode == "complete_error20_partial_p2" {
            let row_err = tokio::time::timeout(Duration::from_secs(2), row_fut)
                .await
                .expect("complete ERROR(20) in stalled partial P2 must NOT hang on Pending!")
                .expect_err("must surface SqlServerError(50000, 20)");
            match row_err {
                Error::SqlServerError { diagnostics } => {
                    assert_eq!(diagnostics.errors[0].number, 50000);
                    assert_eq!(diagnostics.errors[0].class, 20);
                }
                other => panic!("{mode}: expected SqlServerError(50000, 20), got {other:?}"),
            }
            assert!(
                mux.is_dead(),
                "{mode}: mux must retire immediately on stalled partial P2 fatal"
            );
            let mut req = tds_tabular_packet(b"q");
            req[0] = PacketType::SqlBatch as u8;
            assert!(matches!(
                sibling.send(&req).await,
                Err(Error::ConnectionClosed(_))
            ));
        } else {
            // Incomplete ERROR(20) and class-16 partial P2 MUST stay Pending & keep mux live!
            assert!(
                tokio::time::timeout(Duration::from_millis(40), row_fut.as_mut())
                    .await
                    .is_err(),
                "{mode}: must remain Pending until remaining bytes arrive"
            );
            assert!(!mux.is_dead(), "{mode}: mux must stay live");
            // Complete P2 cleanly so the test drops cleanly!
            let rest = &p2_full[send_len..];
            let mut h3 = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, rest.len(), 3, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h3);
            server.write_all(&h3).await.unwrap();
            server.write_all(rest).await.unwrap();
            let err = tokio::time::timeout(Duration::from_secs(2), row_fut)
                .await
                .unwrap()
                .unwrap_err();
            assert!(
                matches!(err, Error::SqlServerError { .. }),
                "{mode}: {err:?}"
            );
        }
        mars.checkin_client(client);
        drop(op);
        drop(sibling);
    }
}

/// Regression (Round-18 Finding #13): pausing direct `drop(child)` right AFTER
/// clean no-send classification (`arm_pause_in_disposal_for_test`), delivering
/// late `ERROR(20) + FIN`, nonfatal `ERROR(16) + FIN` with active txn `D`,
/// nonfatal `ERROR(16) + FIN` without txn, or clean no-data, and dropping `op`
/// (`DeferredToDisposal`) MUST revalidate late queue/RX evidence inside
/// `FinishDisposal` BEFORE publishing `Armed`!
#[test]
fn late_fatal_and_skipped_data_after_clean_classification_caught_by_deferred_finisher() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for mode in ["error20", "error16_with_txn", "error16_no_txn", "clean"] {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (mars, mux, mut server, child, op, sid, disp_hit_rx, disp_rel_tx) =
            rt.block_on(async {
                let (client_stream, mut server) = duplex(8 * 1024);
                let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
                let mars = MarsConnection::new(
                    Arc::clone(&mux),
                    test_template(),
                    &create_test_negotiated_settings_internal(),
                    RecoveryContext::new(),
                );
                if mode == "error16_with_txn" {
                    mars.txn_state
                        .lock()
                        .unwrap()
                        .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xD00D, true)
                        .unwrap();
                }
                mars.try_prepare_reset(mode == "error16_with_txn").unwrap();
                let op = mars.admit_request(None, true, None, None).await.unwrap();
                let child = mars.build_admitted_client(&op).unwrap();
                let disp = child.mars_disposition().unwrap();
                let sid = child
                    .transport
                    .as_network()
                    .unwrap()
                    .smp_session_for_test()
                    .sid();
                let mut syn = [0u8; SMP_HEADER_SIZE];
                server.read_exact(&mut syn).await.unwrap();
                let (disp_hit_tx, disp_hit_rx) = std::sync::mpsc::channel();
                let (disp_rel_tx, disp_rel_rx) = std::sync::mpsc::channel();
                disp.arm_pause_in_disposal_for_test(disp_hit_tx, disp_rel_rx);
                (mars, mux, server, child, op, sid, disp_hit_rx, disp_rel_tx)
            });

        // Start direct `drop(child)` -> classifies Clean -> pauses in `apply_disposal_verdict`!
        let child_dropper = std::thread::spawn(move || drop(child));
        disp_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        if mode != "clean" {
            let class = if mode == "error20" { 20u8 } else { 16u8 };
            let mut body = build_error_token_for_test(class);
            body.extend_from_slice(&tds_done_token(0x0002, 0));
            let pkt = tds_tabular_packet(&body);
            let mut h = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, pkt.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut h);
            let mut fin = [0u8; SMP_HEADER_SIZE];
            SmpHeader::fin(sid, 1, INITIAL_SMP_WINDOW).encode(&mut fin);
            rt.block_on(async {
                server.write_all(&h).await.unwrap();
                server.write_all(&pkt).await.unwrap();
                server.write_all(&fin).await.unwrap();
                assert!(mux.see_arrived().await, "{mode}");
            });
        }

        // Drop `op` while disposal is paused -> enters `DeferredToDisposal`!
        drop(op);
        let mut sib_fut = Box::pin(mars.admit_request(None, true, None, None));
        rt.block_on(async {
            assert!(futures::poll!(sib_fut.as_mut()).is_pending(), "{mode}");
        });

        // Resume `drop(child)` -> `FinishDisposal` revalidates late queue/RX before releasing `Armed`!
        disp_rel_tx.send(()).unwrap();
        child_dropper.join().unwrap();

        let sib_res = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), sib_fut).await })
            .unwrap();
        match mode {
            "error20" | "error16_with_txn" => {
                assert!(
                    mars.is_dead() && !mars.awaits_recovery(),
                    "{mode}: deferred finisher must retire before admitting sibling!"
                );
                assert!(matches!(sib_res, Err(Error::ConnectionClosed(_))), "{mode}");
            }
            "error16_no_txn" => {
                assert!(!mars.is_dead(), "{mode}: nonfatal without txn stays live");
                assert!(
                    mars.session_recovery_disabled(),
                    "{mode}: deferred finisher must invalidate recovery before admitting sibling!"
                );
                let mut sop = sib_res.unwrap();
                assert!(sop.reset_guard.is_some());
                sop.reset_guard.as_mut().unwrap().mark_acknowledged();
                drop(sop);
            }
            "clean" => {
                assert!(
                    !mars.is_dead() && !mars.session_recovery_disabled(),
                    "{mode}"
                );
                let mut sop = sib_res.unwrap();
                assert!(sop.reset_guard.is_some());
                sop.reset_guard.as_mut().unwrap().mark_acknowledged();
                drop(sop);
            }
            _ => unreachable!(),
        }
        drop(rt);
    }
}
