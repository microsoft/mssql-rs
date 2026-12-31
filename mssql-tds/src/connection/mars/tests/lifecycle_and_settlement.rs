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
    drop(carrier_claim);
    drop(token);
    assert_eq!(mars.active_request_count(), 0);
    assert!(matches!(
        mars.claim_internal_transaction(0),
        Err(Error::UsageError(m)) if m.contains("in-flight connection reset")
    ));
    reset_guard.as_mut().unwrap().mark_acknowledged();
    drop(reset_guard);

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
    // Also verifies AdmittedMarsOp drops `reset_guard` before `token` so
    // `mark_unrecoverable` runs while `active_requests` is still nonzero.
    {
        let (mars, _server) = recoverable_mars();
        mars.try_prepare_reset(false).unwrap();
        {
            let op = mars.admit_request(None, true, None, None).await.unwrap();
            (op.reset_guard.as_ref().unwrap().dispatched_hook())();
        }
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
        (guard.dispatched_hook())();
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
        (guard2.dispatched_hook())();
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

        assert!(client.test_withdraw_partial_reset_message().await);
        let _server = peer.await.unwrap();
        assert!(!client.take_mars_reset_withdrawn());
        assert!(client.transport.connection_known_dead());
        mars.checkin_client(client);
        drop(op);
        assert!(mars.is_dead());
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admit_and_wait_until_idle_recheck_deadline_after_lifecycle_lock_contention() {
    // 1. Live admission under lock contention crossing deadline does not admit.
    {
        let (mars, _server) = recoverable_mars();
        let entered = Arc::new(AtomicBool::new(false));
        let entered_w = Arc::clone(&entered);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(80);
        let lc = mars.lifecycle.lock();
        let waiter = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move {
                entered_w.store(true, Ordering::Release);
                mars.admit_request_until(None, true, Some(deadline), None)
                    .await
            }
        });
        while !entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        // Let the worker thread pass the entry check and block on `lifecycle.lock()`,
        // then hold the lock past `deadline` so only the under-lock check can catch it.
        std::thread::sleep(Duration::from_millis(140));
        drop(lc);

        let res = waiter.await.unwrap();
        assert!(
            matches!(res, Err(Error::TimeoutError(_))),
            "expected TimeoutError after lock contention crossed deadline, got {:?}",
            res.map(|_| ())
        );
        assert_eq!(mars.active_request_count(), 0);
    }

    // 2. BrokenIdle admission (allow_recovery = false) crossing deadline under
    // lock contention returns TimeoutError without poisoning BrokenIdle.
    {
        let (mars, _server) = recoverable_mars();
        mars.on_physical_transport_failure(&|| false);
        let entered = Arc::new(AtomicBool::new(false));
        let entered_w = Arc::clone(&entered);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(80);
        let lc = mars.lifecycle.lock();
        let waiter = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move {
                entered_w.store(true, Ordering::Release);
                mars.admit_request_until(None, false, Some(deadline), None)
                    .await
            }
        });
        while !entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(140));
        drop(lc);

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

    // 3. Already-idle `wait_until_idle` crossing deadline under lock contention
    // rejects with TimeoutError instead of returning Ok(()).
    {
        let (mars, _server) = recoverable_mars();
        let entered = Arc::new(AtomicBool::new(false));
        let entered_w = Arc::clone(&entered);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(80);
        let lc = mars.lifecycle.lock();
        let waiter = tokio::spawn({
            let mars = Arc::clone(&mars);
            async move {
                entered_w.store(true, Ordering::Release);
                mars.wait_until_idle(Some(deadline), None).await
            }
        });
        while !entered.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(140));
        drop(lc);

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
