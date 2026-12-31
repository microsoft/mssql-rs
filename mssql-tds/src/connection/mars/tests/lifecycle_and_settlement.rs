// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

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
        let entered = Arc::new(AtomicBool::new(false));
        let entered_t = Arc::clone(&entered);
        let mars_t = Arc::clone(&mars);
        let fail_thread = std::thread::spawn(move || {
            entered_t.store(true, Ordering::Release);
            mars_t.on_physical_transport_failure(&|| false);
        });
        while !entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(40));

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
        let entered = Arc::new(AtomicBool::new(false));
        let entered_t = Arc::clone(&entered);
        let mars_t = Arc::clone(&mars);
        let fail_thread = std::thread::spawn(move || {
            entered_t.store(true, Ordering::Release);
            mars_t.on_physical_transport_failure(&|| false);
        });
        while !entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(40));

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

            // Waiting sibling wakes and claims the sole retry reset bit!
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
            assert_eq!(
                sibling_client.transport.as_writer().take_reset_mode(),
                expected_mode,
                "{case}: sibling transport armed with exact reset mode"
            );
            sibling_op.reset_guard.unwrap().release_withdrawn();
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

            // Hold `lifecycle` briefly while dropping the client on another thread:
            // if the transport were dropped *before* `mark_unrecoverable()`, `SmpSession::drop`
            // would enqueue `SMUX_FIN` and the driver worker would flush it to `server` while
            // `mark_unrecoverable()` waits on `lifecycle`.
            let lc = mars.lifecycle.lock();
            let mars_t = Arc::clone(&mars);
            let dropper = std::thread::spawn(move || {
                if via_checkin {
                    mars_t.checkin_client(client);
                } else {
                    drop(client);
                }
            });
            std::thread::sleep(Duration::from_millis(30));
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
        mars.invalidate_skipped_response();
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
