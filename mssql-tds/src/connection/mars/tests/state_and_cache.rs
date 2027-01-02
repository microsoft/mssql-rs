// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

#[test]
fn recv_window_targets_bytes_only_on_verified_servers() {
    let v = |major| Some(Version::new(major, 0, 0, 0));
    let window = |base, max| SmpRecvWindow { base, max };
    // Unverified or unknown servers keep the MC-SMP 3.1.3.1 default and never grow.
    assert_eq!(mars_recv_window(8000, None), window(4, 4));
    assert_eq!(mars_recv_window(8000, v(13)), window(4, 4));
    // SQL Server 2017+: about 512 KiB of credit, growing to about 8 MiB, clamped
    // to 4..=64 and base..=1024 packets.
    assert_eq!(mars_recv_window(8000, v(14)), window(64, 1024));
    assert_eq!(mars_recv_window(16_384, v(17)), window(32, 512));
    assert_eq!(mars_recv_window(32_767, v(16)), window(16, 256));
    assert_eq!(
        mars_recv_window(512, v(16)),
        window(MAX_SMP_RECV_WINDOW, MAX_GROWN_SMP_RECV_WINDOW)
    );
    assert_eq!(
        mars_recv_window(0, v(16)),
        window(MAX_SMP_RECV_WINDOW, MAX_GROWN_SMP_RECV_WINDOW)
    );
    // Lower clamp: packet size larger than the byte budget still yields >= base >= 4.
    assert_eq!(
        mars_recv_window(256 * 1024, v(16)),
        window(INITIAL_SMP_WINDOW, 32)
    );
    assert_eq!(
        mars_recv_window(16 * 1024 * 1024, v(16)),
        window(INITIAL_SMP_WINDOW, INITIAL_SMP_WINDOW)
    );
}

#[test]
fn lifecycle_republishes_generation_on_guard_drop_and_tracks_solo_activity() {
    let lc = Lifecycle::new(ConnectionLifecycleState::Live {
        active_requests: 0,
        reset: ResetPhase::Idle,
        generation: 1,
    });
    assert_eq!(lc.generation(), 1);
    assert!(!lc.only_this_request_active());

    {
        let mut guard = lc.lock();
        *guard = ConnectionLifecycleState::Live {
            active_requests: 1,
            reset: ResetPhase::Armed(ResetConnectionMode::Reset),
            generation: 2,
        };
        // Guard drop republishes the atomic generation while the lock is held.
        assert_eq!(lc.generation(), 1);
    }
    assert_eq!(lc.generation(), 2);
    assert!(lc.only_this_request_active());

    {
        let mut guard = lc.lock();
        *guard = ConnectionLifecycleState::Live {
            active_requests: 2,
            reset: ResetPhase::InFlight(ResetConnectionMode::ResetSkipTran),
            generation: 2,
        };
        assert_eq!(
            *guard,
            ConnectionLifecycleState::Live {
                active_requests: 2,
                reset: ResetPhase::InFlight(ResetConnectionMode::ResetSkipTran),
                generation: 2,
            }
        );
    }
    assert!(!lc.only_this_request_active());

    for (state, expected_gen) in [
        (ConnectionLifecycleState::BrokenIdle { generation: 5 }, 5),
        (ConnectionLifecycleState::Recovering { generation: 6 }, 6),
        (ConnectionLifecycleState::BrokenUnrecoverable, 0),
    ] {
        *lc.lock() = state;
        assert_eq!(lc.generation(), expected_gen);
        assert!(!lc.only_this_request_active());
    }
}

#[test]
fn lifecycle_recovers_from_poisoned_mutex_and_publishes_generation() {
    let lc = Arc::new(Lifecycle::new(ConnectionLifecycleState::Live {
        active_requests: 0,
        reset: ResetPhase::Idle,
        generation: 3,
    }));
    let lc_poison = Arc::clone(&lc);
    let _ = std::thread::spawn(move || {
        let mut guard = lc_poison.lock();
        *guard = ConnectionLifecycleState::BrokenIdle { generation: 4 };
        panic!("intentional poison");
    })
    .join();

    // Drop of LifecycleGuard during unwind still published generation 4,
    // and lock() recovers from PoisonError.
    assert_eq!(lc.generation(), 4);
    assert_eq!(
        *lc.lock(),
        ConnectionLifecycleState::BrokenIdle { generation: 4 }
    );
    *lc.lock() = ConnectionLifecycleState::BrokenUnrecoverable;
    assert_eq!(lc.generation(), 0);
}

#[test]
fn lifecycle_interval_overlap_detects_concurrent_and_subsequent_admissions() {
    let lc = Lifecycle::new(ConnectionLifecycleState::Live {
        active_requests: 0,
        reset: ResetPhase::Idle,
        generation: 1,
    });

    // Missing interval is always treated as raced.
    assert!(lc.overlapped_now(None));

    let first = {
        let _guard = lc.lock();
        let interval = lc.next_interval(1);
        assert!(interval.admitted_alone());
        assert!(!lc.overlapped(Some(interval)));
        interval
    };
    assert!(!lc.overlapped_now(Some(first)));

    // A second request admitted while the first is still running overlaps both.
    let second = {
        let _guard = lc.lock();
        let interval = lc.next_interval(2);
        assert!(!interval.admitted_alone());
        assert!(lc.overlapped(Some(interval)));
        assert!(lc.overlapped(Some(first)));
        interval
    };
    assert!(lc.overlapped_now(Some(first)));
    assert!(lc.overlapped_now(Some(second)));

    // A later solo request is not overlapped until another request arrives.
    let third = {
        let _guard = lc.lock();
        lc.next_interval(1)
    };
    assert!(third.admitted_alone());
    assert!(!lc.overlapped_now(Some(third)));
    assert!(lc.overlapped_now(Some(first)));
    assert!(lc.overlapped_now(Some(second)));
}

#[tokio::test(start_paused = true)]
async fn command_deadline_earliest_deadline_and_seconds_until() {
    assert_eq!(command_deadline(None), None);
    assert_eq!(command_deadline(Some(0)), None);

    let now = tokio::time::Instant::now();
    assert_eq!(
        command_deadline(Some(5)),
        Some(now + Duration::from_secs(5))
    );

    let earlier = now + Duration::from_secs(2);
    let later = now + Duration::from_secs(9);
    assert_eq!(earliest_deadline(None, None), None);
    assert_eq!(earliest_deadline(Some(earlier), None), Some(earlier));
    assert_eq!(earliest_deadline(None, Some(later)), Some(later));
    assert_eq!(earliest_deadline(Some(earlier), Some(later)), Some(earlier));
    assert_eq!(earliest_deadline(Some(later), Some(earlier)), Some(earlier));

    // seconds_until: unbounded, exact whole seconds, sub-second round-up, saturation, expiry.
    assert_eq!(seconds_until(None, "op").unwrap(), None);
    assert_eq!(
        seconds_until(Some(now + Duration::from_secs(3)), "op").unwrap(),
        Some(3)
    );
    assert_eq!(
        seconds_until(Some(now + Duration::from_nanos(1)), "op").unwrap(),
        Some(1)
    );
    assert_eq!(
        seconds_until(Some(now + Duration::from_millis(2_001)), "op").unwrap(),
        Some(3)
    );
    assert_eq!(
        seconds_until(
            Some(now + Duration::from_secs(u64::from(u32::MAX) + 10)),
            "op"
        )
        .unwrap(),
        Some(u32::MAX)
    );

    let err = seconds_until(Some(now), "waiting for slot").unwrap_err();
    assert!(
        matches!(
            &err,
            Error::TimeoutError(TimeoutErrorType::String(msg))
                if msg == "Timed out waiting for slot"
        ),
        "{err:?}"
    );
    tokio::time::advance(Duration::from_secs(3)).await;
    assert!(matches!(
        seconds_until(Some(earlier), "past deadline"),
        Err(Error::TimeoutError(_))
    ));

    // Sub-millisecond offset (+500us) still reports exact expiry and rounds up sub-ms remaining.
    tokio::time::advance(Duration::from_micros(500)).await;
    let mid_tick = tokio::time::Instant::now();
    assert!(matches!(
        seconds_until(Some(mid_tick), "subms exact"),
        Err(Error::TimeoutError(_))
    ));
    assert_eq!(
        seconds_until(Some(mid_tick + Duration::from_micros(100)), "subms left").unwrap(),
        Some(1)
    );
}

#[tokio::test(start_paused = true)]
async fn bounded_wait_enforces_bias_cancellation_deadline_and_completion() {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    struct CountingReady {
        polls: Arc<AtomicUsize>,
    }

    impl std::future::Future for CountingReady {
        type Output = usize;

        fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            let n = self.polls.fetch_add(1, Ordering::SeqCst) + 1;
            Poll::Ready(n)
        }
    }

    struct PendingThenReady {
        polls: Arc<AtomicUsize>,
        ready_after_first: bool,
    }

    impl std::future::Future for PendingThenReady {
        type Output = usize;

        fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            let n = self.polls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.ready_after_first {
                Poll::Ready(n)
            } else {
                self.ready_after_first = true;
                Poll::Pending
            }
        }
    }

    let now = tokio::time::Instant::now();

    // Ready value succeeds when uncancelled and unexpired.
    let val = bounded_wait(
        std::future::ready(42),
        Some(now + Duration::from_secs(5)),
        Some(&CancelHandle::new()),
        "ready op",
    )
    .await
    .unwrap();
    assert_eq!(val, 42);

    // Unbounded ready value succeeds with no deadline or cancel handle.
    assert_eq!(
        bounded_wait(std::future::ready(7), None, None, "unbounded")
            .await
            .unwrap(),
        7
    );

    // Biased select: cancellation beats both an expired deadline and a ready future
    // without polling the inner future.
    let cancelled = CancelHandle::new();
    cancelled.cancel();
    let polls = Arc::new(AtomicUsize::new(0));
    let err = bounded_wait(
        CountingReady {
            polls: Arc::clone(&polls),
        },
        Some(now),
        Some(&cancelled),
        "acquiring session",
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, Error::OperationCancelledError(msg) if msg == "Request cancelled while acquiring session"),
        "{err:?}"
    );
    assert_eq!(polls.load(Ordering::SeqCst), 0);

    // Sub-millisecond expiry (+500us inside Tokio's 1ms timer wheel tick):
    // sleep_until rounds up to the next ms tick, yet bounded_wait must reject
    // an already-expired ready future at entry with zero inner polls.
    tokio::time::advance(Duration::from_micros(500)).await;
    let mid_tick = tokio::time::Instant::now();
    for (label, deadline) in [
        ("exact subms", mid_tick),
        (
            "past within same tick",
            mid_tick - Duration::from_micros(100),
        ),
    ] {
        let polls = Arc::new(AtomicUsize::new(0));
        let err = bounded_wait(
            CountingReady {
                polls: Arc::clone(&polls),
            },
            Some(deadline),
            None,
            "waiting for reset",
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                &err,
                Error::TimeoutError(TimeoutErrorType::String(msg))
                    if msg == "Timed out waiting for reset"
            ),
            "{label}: {err:?}"
        );
        assert_eq!(
            polls.load(Ordering::SeqCst),
            0,
            "{label}: expired wait must not poll inner future"
        );
    }

    // Sub-millisecond expiry on re-poll: first poll before deadline returns Pending
    // (1 poll); advancing 500us crosses the deadline while still in the same 1ms
    // timer wheel tick, so the second poll must time out without re-polling work.
    tokio::time::advance(Duration::from_micros(500)).await;
    let tick_start = tokio::time::Instant::now();
    let repoll_count = Arc::new(AtomicUsize::new(0));
    let fut = bounded_wait(
        PendingThenReady {
            polls: Arc::clone(&repoll_count),
            ready_after_first: false,
        },
        Some(tick_start + Duration::from_micros(500)),
        None,
        "repoll expiry",
    );
    tokio::pin!(fut);
    assert!(futures::poll!(&mut fut).is_pending());
    assert_eq!(repoll_count.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_micros(500)).await;
    match futures::poll!(&mut fut) {
        Poll::Ready(Err(Error::TimeoutError(TimeoutErrorType::String(msg)))) => {
            assert_eq!(msg, "Timed out repoll expiry");
        }
        other => panic!("expected TimeoutError on sub-ms re-poll, got {other:?}"),
    }
    assert_eq!(
        repoll_count.load(Ordering::SeqCst),
        1,
        "re-poll past sub-ms deadline must not poll inner future again"
    );

    // Pending future resolves before its deadline.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let sender = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = tx.send(99);
    });
    let got = bounded_wait(
        rx,
        Some(tokio::time::Instant::now() + Duration::from_secs(1)),
        None,
        "pending ok",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(got, 99);
    sender.await.unwrap();

    // Pending future times out once the deadline elapses.
    let dl = tokio::time::Instant::now() + Duration::from_millis(100);
    let err = bounded_wait(
        std::future::pending::<()>(),
        Some(dl),
        None,
        "pending timeout",
    )
    .await
    .unwrap_err();
    assert!(matches!(
        &err,
        Error::TimeoutError(TimeoutErrorType::String(msg)) if msg == "Timed out pending timeout"
    ));
    assert!(
        tokio::time::Instant::now() >= dl
            && tokio::time::Instant::now() <= dl + Duration::from_millis(1),
        "pending timeout must fire within one timer tick of `dl`"
    );

    // Pending future stops when cancelled mid-wait.
    let cancel = CancelHandle::new();
    let cancel_token = cancel.cancel_token.clone();
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        cancel_token.cancel();
    });
    let err = bounded_wait(
        std::future::pending::<()>(),
        Some(tokio::time::Instant::now() + Duration::from_secs(10)),
        Some(&cancel),
        "pending cancel",
    )
    .await
    .unwrap_err();
    assert!(matches!(
        &err,
        Error::OperationCancelledError(msg) if msg == "Request cancelled while pending cancel"
    ));
    trigger.await.unwrap();
}

#[tokio::test]
async fn spawn_reaping_finished_drops_completed_entries_before_spawning() {
    let runtime = tokio::runtime::Handle::current();
    let mut set = JoinSet::new();
    let ran = Arc::new(AtomicUsize::new(0));

    for _ in 0..4 {
        let ran = Arc::clone(&ran);
        set.spawn(async move {
            ran.fetch_add(1, Ordering::SeqCst);
        });
    }
    while ran.load(Ordering::SeqCst) < 4 {
        tokio::task::yield_now().await;
    }
    // Give JoinSet's task completion queue a turn so all 4 are finished.
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    assert_eq!(set.len(), 4);

    let ran_last = Arc::clone(&ran);
    spawn_reaping_finished(
        &mut set,
        async move {
            ran_last.fetch_add(1, Ordering::SeqCst);
        },
        &runtime,
    );
    assert_eq!(
        set.len(),
        1,
        "completed tasks must be reaped before spawning the new one"
    );
    while set.join_next().await.is_some() {}
    assert_eq!(ran.load(Ordering::SeqCst), 5);
}

/// Parses a real fixed-byte `[MS-TDS] 2.2.7.9` transaction `ENVCHANGE` token
/// through `TdsTokenStreamReader` / `EnvChangeTokenParser` and returns
/// `(sub_type, old_val, new_val)`.
async fn parse_txn_envchange(
    sub_type: EnvChangeTokenSubType,
    new_bytes: &[u8],
    old_bytes: &[u8],
) -> (EnvChangeTokenSubType, u64, u64) {
    use crate::connection::transport::ssl_handler::SslHandler;
    use crate::core::EncryptionOptions;
    use crate::io::token_stream::ParserContext;
    use crate::token::tokens::{EnvChangeContainer, TokenType, Tokens};
    use tokio::io::AsyncWriteExt;

    let mut body = Vec::new();
    body.push(sub_type.as_u8());
    body.push(new_bytes.len() as u8);
    body.extend_from_slice(new_bytes);
    body.push(old_bytes.len() as u8);
    body.extend_from_slice(old_bytes);

    let mut payload = Vec::with_capacity(3 + body.len());
    payload.push(TokenType::EnvChange as u8);
    payload.extend_from_slice(&(body.len() as u16).to_le_bytes());
    payload.extend_from_slice(&body);

    let total_len = (8 + payload.len()) as u16;
    let mut packet = Vec::with_capacity(total_len as usize);
    packet.push(PacketType::TabularResult as u8);
    packet.push(PacketStatusFlags::Eom as u8);
    packet.extend_from_slice(&total_len.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 1, 0]);
    packet.extend_from_slice(&payload);

    let (client_stream, mut server) = duplex(1024);
    server.write_all(&packet).await.unwrap();
    let mut transport = NetworkTransport::new(
        Box::new(client_stream),
        SslHandler {
            server_host_name: String::new(),
            encryption_options: EncryptionOptions::new(),
        },
        4096,
        EncryptionSetting::PreferOff,
        false,
    );
    let token = transport
        .receive_token(&ParserContext::default(), None, None)
        .await
        .unwrap();
    match token {
        Tokens::EnvChange(env) => match env.change_type {
            EnvChangeContainer::UInt64(pair) => {
                (env.sub_type, *pair.old_value(), *pair.new_value())
            }
            other => panic!("expected UInt64 ENVCHANGE, got {other:?}"),
        },
        other => panic!("expected EnvChange token, got {other:?}"),
    }
}

#[tokio::test]
async fn transaction_state_cas_and_ambiguous_non_tm_begin_from_real_envchange_parser() {
    let mut st = TransactionState::default();
    assert_eq!((st.descriptor(), st.epoch()), (0, 0));

    let desc_aa = 0xAAu64.to_le_bytes();
    let desc_bb = 0xBBu64.to_le_bytes();
    let desc_cc = 0xCCu64.to_le_bytes();
    let desc_dd = 0xDDu64.to_le_bytes();

    // Ending notifications while idle are no-ops and do not bump epoch.
    let (sub, old, new) =
        parse_txn_envchange(EnvChangeTokenSubType::CommitTransaction, &[], &desc_aa).await;
    for from_tm in [false, true] {
        st.apply_envchange(sub, old, new, from_tm).unwrap();
        assert_eq!((st.descriptor(), st.epoch()), (0, 0));
    }

    // Unrelated ENVCHANGE subtype is ignored.
    st.apply_envchange(EnvChangeTokenSubType::Database, 0, 0x11, true)
        .unwrap();
    assert_eq!((st.descriptor(), st.epoch()), (0, 0));

    // Begin from TM sets descriptor and bumps epoch (NEW-side from parser: (0, 0xAA)).
    let (sub, old, new) =
        parse_txn_envchange(EnvChangeTokenSubType::BeginTransaction, &desc_aa, &[]).await;
    assert_eq!((old, new), (0, 0xAA));
    st.apply_envchange(sub, old, new, true).unwrap();
    assert_eq!((st.descriptor(), st.epoch()), (0xAA, 1));

    // Idempotent repeat of active descriptor succeeds even when non-TM.
    st.apply_envchange(sub, old, new, false).unwrap();
    assert_eq!((st.descriptor(), st.epoch()), (0xAA, 2));
    let e2 = st.epoch();

    // Every ending subtype (including NEW-side DefectTransaction 12 and both OLD-side
    // and NEW-side TransactionEnded 17 layouts) ignores a stale descriptor when non-TM.
    type EndCase<'a> = (
        &'a str,
        EnvChangeTokenSubType,
        &'a [u8],
        &'a [u8],
        (u64, u64),
    );
    let stale_end_cases: &[EndCase<'_>] = &[
        (
            "Commit OLD-side stale",
            EnvChangeTokenSubType::CommitTransaction,
            &[],
            &desc_bb,
            (0xBB, 0),
        ),
        (
            "Rollback OLD-side stale",
            EnvChangeTokenSubType::RollbackTransaction,
            &[],
            &desc_bb,
            (0xBB, 0),
        ),
        (
            "Defect NEW-side stale",
            EnvChangeTokenSubType::DefectTransaction,
            &desc_bb,
            &[],
            (0, 0xBB),
        ),
        (
            "TransactionEnded OLD-side stale",
            EnvChangeTokenSubType::TransactionEnded,
            &[],
            &desc_bb,
            (0xBB, 0),
        ),
        (
            "TransactionEnded NEW-side stale",
            EnvChangeTokenSubType::TransactionEnded,
            &desc_bb,
            &[],
            (0, 0xBB),
        ),
    ];
    for &(label, sub_type, new_b, old_b, expected_pair) in stale_end_cases {
        let (sub, old, new) = parse_txn_envchange(sub_type, new_b, old_b).await;
        assert_eq!((old, new), expected_pair, "{label}: parser layout");
        st.apply_envchange(sub, old, new, false).unwrap();
        assert_eq!((st.descriptor(), st.epoch()), (0xAA, e2), "{label}");
    }

    // Unexpected non-TM Begin or Enlist while another descriptor is active fails closed
    // without mutating descriptor or epoch.
    for sub_type in [
        EnvChangeTokenSubType::BeginTransaction,
        EnvChangeTokenSubType::EnlistDtcTransaction,
    ] {
        let (sub, old, new) = parse_txn_envchange(sub_type, &desc_cc, &[]).await;
        assert_eq!((old, new), (0, 0xCC));
        let err = st.apply_envchange(sub, old, new, false).unwrap_err();
        assert!(matches!(err, Error::ProtocolError(_)), "{sub_type:?}");
        assert_eq!((st.descriptor(), st.epoch()), (0xAA, e2), "{sub_type:?}");
    }

    // Authoritative TM Begin (e.g. commit+begin chain) replaces active descriptor.
    let (sub, old, new) =
        parse_txn_envchange(EnvChangeTokenSubType::BeginTransaction, &desc_cc, &[]).await;
    st.apply_envchange(sub, old, new, true).unwrap();
    assert_eq!((st.descriptor(), st.epoch()), (0xCC, e2 + 1));

    // Every ending subtype clears an active descriptor and bumps epoch when parsed from
    // real wire bytes (covering OLD-side Commit/Rollback, NEW-side DefectTransaction 12,
    // and both OLD-side and NEW-side TransactionEnded 17).
    let matching_end_cases: &[EndCase<'_>] = &[
        (
            "Commit OLD-side match",
            EnvChangeTokenSubType::CommitTransaction,
            &[],
            &desc_cc,
            (0xCC, 0),
        ),
        (
            "Rollback OLD-side match",
            EnvChangeTokenSubType::RollbackTransaction,
            &[],
            &desc_cc,
            (0xCC, 0),
        ),
        (
            "Defect NEW-side match",
            EnvChangeTokenSubType::DefectTransaction,
            &desc_cc,
            &[],
            (0, 0xCC),
        ),
        (
            "TransactionEnded OLD-side match",
            EnvChangeTokenSubType::TransactionEnded,
            &[],
            &desc_cc,
            (0xCC, 0),
        ),
        (
            "TransactionEnded NEW-side match",
            EnvChangeTokenSubType::TransactionEnded,
            &desc_cc,
            &[],
            (0, 0xCC),
        ),
    ];
    for &(label, sub_type, new_b, old_b, expected_pair) in matching_end_cases {
        st.apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xCC, true)
            .unwrap();
        let prev_epoch = st.epoch();
        let (sub, old, new) = parse_txn_envchange(sub_type, new_b, old_b).await;
        assert_eq!((old, new), expected_pair, "{label}: parser layout");
        st.apply_envchange(sub, old, new, false).unwrap();
        assert_eq!(
            (st.descriptor(), st.epoch()),
            (0, prev_epoch + 1),
            "{label}"
        );
    }

    // Wrong-side descriptor is NOT falsely accepted for Commit, Rollback, or Defect.
    st.apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xCC, true)
        .unwrap();
    let prev_epoch = st.epoch();
    st.apply_envchange(EnvChangeTokenSubType::CommitTransaction, 0, 0xCC, false)
        .unwrap();
    st.apply_envchange(EnvChangeTokenSubType::RollbackTransaction, 0, 0xCC, false)
        .unwrap();
    st.apply_envchange(EnvChangeTokenSubType::DefectTransaction, 0xCC, 0, false)
        .unwrap();
    assert_eq!((st.descriptor(), st.epoch()), (0xCC, prev_epoch));

    // Explicit reset() clears active descriptor and advances epoch.
    st.reset();
    assert_eq!((st.descriptor(), st.epoch()), (0, prev_epoch + 1));

    // Non-TM EnlistDtcTransaction from idle sets descriptor; TM Commit clears even
    // when old_val does not match.
    let prev_epoch = st.epoch();
    let (sub, old, new) =
        parse_txn_envchange(EnvChangeTokenSubType::EnlistDtcTransaction, &desc_dd, &[]).await;
    st.apply_envchange(sub, old, new, false).unwrap();
    assert_eq!((st.descriptor(), st.epoch()), (0xDD, prev_epoch + 1));

    let (sub, old, new) =
        parse_txn_envchange(EnvChangeTokenSubType::CommitTransaction, &[], &desc_bb).await;
    st.apply_envchange(sub, old, new, true).unwrap();
    assert_eq!((st.descriptor(), st.epoch()), (0, prev_epoch + 2));
}

#[test]
fn env_fields_mark_tracks_only_the_four_connection_env_subtypes() {
    let mut fields = EnvFields::default();
    assert!(!fields.any());
    for unrelated in [
        EnvChangeTokenSubType::PacketSize,
        EnvChangeTokenSubType::BeginTransaction,
        EnvChangeTokenSubType::ResetConnection,
        EnvChangeTokenSubType::Routing,
    ] {
        fields.mark(unrelated);
        assert!(!fields.any(), "{unrelated:?}");
    }

    let subtypes = [
        EnvChangeTokenSubType::Database,
        EnvChangeTokenSubType::Language,
        EnvChangeTokenSubType::CharacterSet,
        EnvChangeTokenSubType::SqlCollation,
    ];
    let mut distinct = Vec::new();
    for sub_type in subtypes {
        let mut f = EnvFields::default();
        f.mark(sub_type);
        assert!(f.any(), "{sub_type:?}");
        assert!(!distinct.contains(&f), "{sub_type:?} must mark its own bit");
        distinct.push(f);
    }
}

#[test]
fn shared_env_state_publishes_only_changed_fields_and_tracks_uncertainty() {
    // CI login collation (`fIgnoreCase` bit 0x01 set), CS batch/resync collations (0x01 clear).
    let login_collation = SqlCollation {
        info: 0x0000_0409,
        lcid_language_id: 0x0409,
        col_flags: 0xD1,
        sort_id: 52,
    };
    let batch_collation = SqlCollation {
        info: 0x0000_0407,
        lcid_language_id: 0x0407,
        col_flags: 0xD0,
        sort_id: 0,
    };
    let resync_collation = SqlCollation {
        info: 0x0000_040C,
        lcid_language_id: 0x040C,
        col_flags: 0xD0,
        sort_id: 0,
    };
    assert!(login_collation.ignore_case());
    assert!(!batch_collation.ignore_case());
    assert!(!resync_collation.ignore_case());

    let mut ns = create_test_negotiated_settings_internal();
    ns.database = "master".to_string();
    ns.language = "us_english".to_string();
    ns.char_set = Some("iso_1".to_string());
    ns.database_collation = login_collation;
    ns.case_sensitive_collation_seen = false;
    ns.database_change_count = 10;

    let mut env = SharedEnvState::from_negotiated(&ns);
    assert!(env.is_known_in_database("master"));
    assert!(!env.is_known_in_database("tempdb"));
    assert_eq!(env.active_env_mutators(), 0);
    assert!(!env.is_uncertain());
    assert!(!env.case_sensitive_collation_seen());
    assert_eq!(env.resync_epoch(), Some(10));

    let only = |sub_type: EnvChangeTokenSubType| {
        let mut fields = EnvFields::default();
        fields.mark(sub_type);
        fields
    };

    // Publish each of the 4 fields individually while every other field on `batch` holds stale data.
    let mut batch = create_test_negotiated_settings_internal();
    batch.database = "tempdb".to_string();
    batch.language = "stale_lang".to_string();
    batch.char_set = Some("stale_cs".to_string());
    batch.database_collation = batch_collation;
    batch.case_sensitive_collation_seen = false;

    env.begin_batch_mutation();
    assert_eq!(env.active_env_mutators(), 1);
    assert_eq!(env.resync_epoch(), None);
    assert!(!env.commit_batch_mutation(only(EnvChangeTokenSubType::Database), &batch, false));
    assert_eq!(env.database(), "tempdb");
    assert_eq!(env.language(), "us_english");
    assert_eq!(env.char_set(), Some("iso_1"));
    assert_eq!(env.database_collation(), login_collation);
    assert!(!env.case_sensitive_collation_seen());
    assert_eq!(env.database_change_count(), 11);
    assert_eq!(env.active_env_mutators(), 0);
    assert!(env.is_known_in_database("tempdb"));

    batch.database = "stale_db".to_string();
    batch.char_set = Some("cp850".to_string());
    env.begin_batch_mutation();
    assert!(!env.commit_batch_mutation(only(EnvChangeTokenSubType::CharacterSet), &batch, false));
    assert_eq!(env.database(), "tempdb");
    assert_eq!(env.char_set(), Some("cp850"));
    assert_eq!(env.database_collation(), login_collation);

    batch.char_set = Some("stale_cs".to_string());
    env.begin_batch_mutation();
    assert!(!env.commit_batch_mutation(only(EnvChangeTokenSubType::SqlCollation), &batch, false));
    assert_eq!(env.char_set(), Some("cp850"));
    assert_eq!(env.database_collation(), batch_collation);
    assert!(env.case_sensitive_collation_seen());

    // A raced change publishes its field and marks env_state_uncertain.
    batch.language = "Deutsch".to_string();
    env.begin_batch_mutation();
    assert!(env.commit_batch_mutation(only(EnvChangeTokenSubType::Language), &batch, true));
    assert_eq!(env.language(), "Deutsch");
    assert!(env.is_uncertain());
    assert!(!env.is_known_in_database("tempdb"));

    // A later unraced commit does NOT clear an already-uncertain environment.
    batch.database = "model".to_string();
    env.begin_batch_mutation();
    assert!(!env.commit_batch_mutation(only(EnvChangeTokenSubType::Database), &batch, false));
    assert_eq!(env.database(), "model");
    assert!(env.is_uncertain());

    // apply_resync rejects `None` (probe started during a mutation that since ended),
    // stale epoch, or active mutators, and applies on exact epoch when idle.
    let current_epoch = env.database_change_count();
    assert_eq!(
        env.apply_resync(None, Some("none_epoch".to_string()), None, None),
        Some(current_epoch)
    );
    assert!(env.is_uncertain());
    assert_eq!(env.database(), "model");

    assert_eq!(
        env.apply_resync(
            Some(current_epoch - 1),
            Some("stale".to_string()),
            None,
            None
        ),
        Some(current_epoch)
    );
    assert!(env.is_uncertain());
    assert_eq!(env.database(), "model");

    env.begin_batch_mutation();
    assert_eq!(
        env.apply_resync(Some(current_epoch), Some("blocked".to_string()), None, None),
        Some(current_epoch)
    );
    env.abort_batch_mutation(false);
    let resync_epoch = env.resync_epoch();
    assert_eq!(resync_epoch, Some(current_epoch + 1));
    assert_eq!(
        env.apply_resync(
            resync_epoch,
            Some("msdb".to_string()),
            Some("Français".to_string()),
            Some(resync_collation),
        ),
        None
    );
    assert!(!env.is_uncertain());
    assert_eq!(env.database(), "msdb");
    assert_eq!(env.language(), "Français");
    assert_eq!(env.database_collation(), resync_collation);
    assert_eq!(env.database_change_count(), current_epoch + 2);

    // copy_into copies all environment fields and ORs sticky `case_sensitive_collation_seen`.
    let mut synced = create_test_negotiated_settings_internal();
    synced.database_collation = login_collation;
    synced.case_sensitive_collation_seen = false;
    let copied_version = env.copy_into(&mut synced);
    assert_eq!(copied_version, env.database_change_count());
    assert_eq!(synced.database, "msdb");
    assert_eq!(synced.language, "Français");
    assert_eq!(synced.char_set.as_deref(), Some("cp850"));
    assert_eq!(synced.database_collation, resync_collation);
    assert!(synced.case_sensitive_collation_seen);
    assert_eq!(synced.database_change_count, copied_version);

    // mark_uncertain marks uncertain and bumps database_change_count.
    let before_uncertain = env.database_change_count();
    env.mark_uncertain();
    assert!(env.is_uncertain());
    assert_eq!(
        env.database_change_count(),
        before_uncertain.wrapping_add(1)
    );

    // adopt_recovered replaces environment from recovered settings, resets mutators, and clears uncertainty.
    env.begin_batch_mutation();
    assert_eq!(env.active_env_mutators(), 1);
    let mut recovered = create_test_negotiated_settings_internal();
    recovered.database = "recovered_db".to_string();
    recovered.language = "Italian".to_string();
    recovered.char_set = Some("utf8".to_string());
    recovered.database_collation = login_collation;
    recovered.case_sensitive_collation_seen = false;
    let before_recover = env.database_change_count();
    env.adopt_recovered(&recovered);
    assert!(!env.is_uncertain());
    assert_eq!(env.active_env_mutators(), 0);
    assert_eq!(env.database(), "recovered_db");
    assert_eq!(env.language(), "Italian");
    assert_eq!(env.char_set(), Some("utf8"));
    assert_eq!(env.database_collation(), login_collation);
    assert!(
        env.case_sensitive_collation_seen(),
        "sticky flag survives recovery onto a CI database"
    );
    assert_eq!(env.database_change_count(), before_recover.wrapping_add(1));

    // restore_login_defaults restores all 4 login fields, resets mutator count, clears
    // uncertainty, and preserves sticky `case_sensitive_collation_seen`.
    env.begin_batch_mutation();
    env.mark_uncertain();
    let prev_count = env.database_change_count();
    env.restore_login_defaults();
    assert!(!env.is_uncertain());
    assert_eq!(env.active_env_mutators(), 0);
    assert_eq!(env.database(), "master");
    assert_eq!(env.language(), "us_english");
    assert_eq!(env.char_set(), Some("iso_1"));
    assert_eq!(env.database_collation(), login_collation);
    assert!(env.case_sensitive_collation_seen());
    assert_eq!(env.database_change_count(), prev_count.wrapping_add(1));
    assert!(env.is_known_in_database("master"));

    // abort_batch_mutation decrements active_env_mutators, marks uncertain, and bumps count.
    env.begin_batch_mutation();
    let before_abort = env.database_change_count();
    env.abort_batch_mutation(false);
    assert_eq!(env.active_env_mutators(), 0);
    assert!(env.is_uncertain());
    assert_eq!(env.database_change_count(), before_abort.wrapping_add(1));
}

#[test]
fn shared_env_state_preserves_sticky_case_sensitive_collation_flag() {
    let ci_collation = SqlCollation {
        info: 0x0000_0409,
        lcid_language_id: 0x0409,
        col_flags: 0xD1,
        sort_id: 52,
    };
    let cs_collation = SqlCollation {
        info: 0x0000_0409,
        lcid_language_id: 0x0409,
        col_flags: 0xD0,
        sort_id: 51,
    };
    assert!(ci_collation.ignore_case());
    assert!(!cs_collation.ignore_case());

    let ci_settings = || {
        let mut s = create_test_negotiated_settings_internal();
        s.database = "ci_db".to_string();
        s.database_collation = ci_collation;
        s.case_sensitive_collation_seen = false;
        s
    };

    // 1. Starts false on CI login, stays false on CI copy_into; flips true on CS batch
    //    (even when batch switches CS -> CI before ending!) and survives switch back to CI,
    //    restore_login_defaults, adopt_recovered(CI), and apply_resync(CI).
    let mut env = SharedEnvState::from_negotiated(&ci_settings());
    assert!(!env.case_sensitive_collation_seen());
    let mut target = ci_settings();
    env.copy_into(&mut target);
    assert!(!target.case_sensitive_collation_seen);

    let mut batch = ci_settings();
    // Simulate `USE cs_db; USE ci_db;` within one batch: final collation is CI, sticky flag is true.
    batch.apply_database_collation(cs_collation);
    batch.apply_database_collation(ci_collation);
    assert!(batch.database_collation.ignore_case());
    assert!(batch.case_sensitive_collation_seen);

    let mut fields = EnvFields::default();
    fields.mark(EnvChangeTokenSubType::SqlCollation);
    env.begin_batch_mutation();
    env.commit_batch_mutation(fields, &batch, false);
    assert!(env.case_sensitive_collation_seen());

    // A subsequent pure-CI batch commit must not clear the sticky CS flag (`|=`, not `=`).
    env.begin_batch_mutation();
    env.commit_batch_mutation(fields, &ci_settings(), false);
    assert!(
        env.case_sensitive_collation_seen(),
        "commit_batch_mutation with CI batch must keep sticky CS flag true"
    );

    let mut fresh = ci_settings();
    env.copy_into(&mut fresh);
    assert!(
        fresh.case_sensitive_collation_seen,
        "copy_into must propagate sticky CS flag even when current collation is CI"
    );

    env.restore_login_defaults();
    let mut after_reset = ci_settings();
    env.copy_into(&mut after_reset);
    assert!(
        after_reset.case_sensitive_collation_seen,
        "sticky CS flag must survive restore_login_defaults"
    );

    env.adopt_recovered(&ci_settings());
    let mut after_recover = ci_settings();
    env.copy_into(&mut after_recover);
    assert!(
        after_recover.case_sensitive_collation_seen,
        "sticky CS flag must survive adopt_recovered with CI settings"
    );

    let epoch = env.resync_epoch();
    assert_eq!(
        env.apply_resync(epoch, None, None, Some(ci_collation)),
        None
    );
    let mut after_resync = ci_settings();
    env.copy_into(&mut after_resync);
    assert!(after_resync.case_sensitive_collation_seen);

    // 2. Seeding from either a CS login collation or a CI login carrying the
    //    sticky flag sets `case_sensitive_collation_seen` at creation.
    let mut cs_login = ci_settings();
    cs_login.database_collation = cs_collation;
    let from_cs = SharedEnvState::from_negotiated(&cs_login);
    assert!(from_cs.case_sensitive_collation_seen());

    let mut ci_sticky_login = ci_settings();
    ci_sticky_login.case_sensitive_collation_seen = true;
    let from_ci_sticky = SharedEnvState::from_negotiated(&ci_sticky_login);
    assert!(
        from_ci_sticky.case_sensitive_collation_seen(),
        "from_negotiated must preserve pre-existing sticky flag on a CI collation"
    );

    // 3. `apply_resync` with CS collation flips a CI SharedEnvState to true.
    let mut env_resync = SharedEnvState::from_negotiated(&ci_settings());
    let epoch = env_resync.resync_epoch();
    assert_eq!(
        env_resync.apply_resync(epoch, None, None, Some(cs_collation)),
        None
    );
    assert!(env_resync.case_sensitive_collation_seen());
    let mut out = ci_settings();
    env_resync.copy_into(&mut out);
    assert!(out.case_sensitive_collation_seen);

    // 4. `adopt_recovered` flips a CI SharedEnvState to true via EITHER the
    //    sticky flag alone (CI collation) OR a CS collation alone (flag false).
    let mut env_rec_flag = SharedEnvState::from_negotiated(&ci_settings());
    let mut flag_only_rec = ci_settings();
    flag_only_rec.case_sensitive_collation_seen = true;
    env_rec_flag.adopt_recovered(&flag_only_rec);
    assert!(
        env_rec_flag.case_sensitive_collation_seen(),
        "adopt_recovered must honor sticky flag even with CI collation"
    );
    let mut out = ci_settings();
    env_rec_flag.copy_into(&mut out);
    assert!(out.case_sensitive_collation_seen);

    let mut env_rec_col = SharedEnvState::from_negotiated(&ci_settings());
    let mut col_only_rec = ci_settings();
    col_only_rec.database_collation = cs_collation;
    assert!(!col_only_rec.case_sensitive_collation_seen);
    env_rec_col.adopt_recovered(&col_only_rec);
    assert!(
        env_rec_col.case_sensitive_collation_seen(),
        "adopt_recovered must honor CS collation even when sticky flag is false"
    );
    let mut out = ci_settings();
    env_rec_col.copy_into(&mut out);
    assert!(out.case_sensitive_collation_seen);

    // 5. `copy_into` into a target that already saw CS preserves target's true flag.
    let env_ci = SharedEnvState::from_negotiated(&ci_settings());
    let mut already_cs = ci_settings();
    already_cs.case_sensitive_collation_seen = true;
    env_ci.copy_into(&mut already_cs);
    assert!(already_cs.case_sensitive_collation_seen);

    // 6. `abort_batch_mutation` preserves false on CI abort, flips sticky true
    //    when a cancelled/aborted batch observed a CS collation before failing,
    //    and keeps true across a later CI abort (`|=`, not `=`).
    let mut env_abort = SharedEnvState::from_negotiated(&ci_settings());
    env_abort.begin_batch_mutation();
    env_abort.abort_batch_mutation(false);
    assert!(!env_abort.case_sensitive_collation_seen());
    env_abort.begin_batch_mutation();
    env_abort.abort_batch_mutation(true);
    assert!(env_abort.case_sensitive_collation_seen());
    env_abort.begin_batch_mutation();
    env_abort.abort_batch_mutation(false);
    assert!(
        env_abort.case_sensitive_collation_seen(),
        "abort_batch_mutation(false) must not clear sticky CS flag"
    );
    let mut after_abort = ci_settings();
    env_abort.copy_into(&mut after_abort);
    assert!(after_abort.case_sensitive_collation_seen);
}

#[test]
fn shared_prepared_state_clear_empties_every_cache() {
    let mut prepared = SharedPreparedState::new();
    let id = StatementId::from_raw_for_test(1);
    let describe = Arc::new(DescribeParameterEncryptionResult::default());
    let key = QueryMetadataCache::key("master", "SELECT @p");

    prepared.prepared_handles.insert(id, 42);
    prepared
        .prepared_param_encryption
        .insert(id, Arc::clone(&describe));
    prepared
        .query_metadata_cache
        .insert(key.clone(), Arc::clone(&describe));
    assert_eq!(prepared.prepared_handles.get(&id), Some(&42));
    assert!(prepared.prepared_param_encryption.contains_key(&id));
    assert!(prepared.query_metadata_cache.get(&key).is_some());

    prepared.clear_for_reset_or_reconnect();
    assert!(prepared.prepared_handles.is_empty());
    assert!(prepared.prepared_param_encryption.is_empty());
    assert!(prepared.query_metadata_cache.get(&key).is_none());
}

#[tokio::test(start_paused = true)]
async fn session_cache_lifo_capacity_zero_cap_dirty_rejection_and_clear() {
    let (mux, mut server) = growing_mux(1024);

    // Capacity 0 rejects both ungrown and grown sessions without panicking.
    let mut zero_cache = MarsSessionCache::new(0);
    let ungrown = mux.open_session().unwrap();
    let ungrown_sid = ungrown.sid();
    let rejected = zero_cache.push(NetworkTransport::from_smp_session(
        ungrown,
        &test_template(),
    ));
    assert!(rejected.is_some());
    assert_eq!(zero_cache.len(), 0);
    drop(rejected);
    assert_eq!(
        next_fin_or_data(&mut server).await.flags_and_sid(),
        (SmpFlags::Fin, ungrown_sid)
    );

    let grown = mux.open_session().unwrap();
    let grown_sid = grown.sid();
    retrieve_fast(&mut server, &grown, 1, 64).await;
    assert_eq!(grown.granted_growth(), 192);
    let rejected = zero_cache.push(NetworkTransport::from_smp_session(grown, &test_template()));
    assert!(rejected.is_some());
    assert_eq!(zero_cache.len(), 0);
    drop(rejected);
    assert_eq!(
        next_fin_or_data(&mut server).await.flags_and_sid(),
        (SmpFlags::Fin, grown_sid)
    );

    // Dirty transport is rejected without entering the cache.
    let mut cache = MarsSessionCache::new(2);
    let dirty_session = mux.open_session().unwrap();
    let dirty_sid = dirty_session.sid();
    let mut dirty = NetworkTransport::from_smp_session(dirty_session, &test_template());
    dirty.abort_transport();
    assert_eq!(
        next_fin_or_data(&mut server).await.flags_and_sid(),
        (SmpFlags::Fin, dirty_sid)
    );
    let rejected_dirty = cache.push(dirty).expect("dirty transport rejected");
    assert!(!rejected_dirty.is_smp_clean());
    assert_eq!(rejected_dirty.granted_growth(), 0);
    assert_eq!(cache.len(), 0);

    // Ungrown sessions pop LIFO, and a third into a cap-2 cache is rejected.
    let s1 = mux.open_session().unwrap();
    let s2 = mux.open_session().unwrap();
    let s3 = mux.open_session().unwrap();
    let (id1, id2, id3) = (s1.sid(), s2.sid(), s3.sid());
    assert!(
        cache
            .push(NetworkTransport::from_smp_session(s1, &test_template()))
            .is_none()
    );
    assert!(
        cache
            .push(NetworkTransport::from_smp_session(s2, &test_template()))
            .is_none()
    );
    assert_eq!(cache.len(), 2);

    let extra = cache
        .push(NetworkTransport::from_smp_session(s3, &test_template()))
        .expect("full cache rejects extra ungrown session");
    assert_eq!(cached_sid(&extra), (id3, 0));
    drop(extra);
    assert_eq!(
        next_fin_or_data(&mut server).await.flags_and_sid(),
        (SmpFlags::Fin, id3)
    );

    let popped_first = cache.pop().unwrap();
    assert!(popped_first.is_smp_clean());
    assert_eq!(cached_sid(&popped_first), (id2, 0));
    assert_eq!(cache.len(), 1);

    // clear() returns remaining entries and preserves capacity.
    let cleared = cache.clear();
    assert_eq!(cleared.len(), 1);
    assert_eq!(cached_sid(&cleared[0]), (id1, 0));
    assert_eq!(cache.len(), 0);
    assert!(cache.pop().is_none());

    let s4 = mux.open_session().unwrap();
    assert!(
        cache
            .push(NetworkTransport::from_smp_session(s4, &test_template()))
            .is_none()
    );
    assert_eq!(cache.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn session_cache_grown_priority_tie_replacement_and_full_displacement() {
    // Pool of 512 - 64 = 448 packets so two 192-growth sessions leave 64 for a 256-growth session.
    let (mux, mut server) = growing_mux(512);
    let mut cache = MarsSessionCache::new(2);

    let a = mux.open_session().unwrap();
    let b = mux.open_session().unwrap();
    let d = mux.open_session().unwrap();
    let (a_sid, b_sid, d_sid) = (a.sid(), b.sid(), d.sid());

    retrieve_fast(&mut server, &a, 1, 64).await;
    retrieve_fast(&mut server, &b, 1, 64).await;
    assert_eq!(
        (
            a.granted_growth(),
            b.granted_growth(),
            mux.growth_pool_available()
        ),
        (192, 192, 64)
    );

    // Grown session `a` cached first, followed by ungrown `u`: `pop()` returns `a` first.
    let u = mux.open_session().unwrap();
    let u_sid = u.sid();
    assert!(
        cache
            .push(NetworkTransport::from_smp_session(a, &test_template()))
            .is_none()
    );
    assert!(
        cache
            .push(NetworkTransport::from_smp_session(u, &test_template()))
            .is_none()
    );
    assert_eq!(cache.len(), 2);

    // Tie in growth: cached `a` stays, newcomer `b` is rejected and closed.
    let rejected_b = cache
        .push(NetworkTransport::from_smp_session(b, &test_template()))
        .expect("tie keeps cached grown session");
    assert_eq!(cached_sid(&rejected_b), (b_sid, 192));
    drop(rejected_b);
    assert_eq!(
        next_fin_or_data(&mut server).await.flags_and_sid(),
        (SmpFlags::Fin, b_sid)
    );
    assert_eq!(mux.growth_pool_available(), 256);

    // Strictly greater growth: `d` (256) replaces `a` (192) while `u` stays cached.
    retrieve_fast(&mut server, &d, 1, 64).await;
    retrieve_fast(&mut server, &d, 65, 256).await;
    assert_eq!((d.granted_growth(), mux.growth_pool_available()), (256, 0));

    let replaced_a = cache
        .push(NetworkTransport::from_smp_session(d, &test_template()))
        .expect("more growth replaces cached grown session");
    assert_eq!(cached_sid(&replaced_a), (a_sid, 192));
    drop(replaced_a);
    assert_eq!(
        next_fin_or_data(&mut server).await.flags_and_sid(),
        (SmpFlags::Fin, a_sid)
    );
    assert_eq!((cache.len(), mux.growth_pool_available()), (2, 192));

    // Popping hands out grown `d` before ungrown `u`.
    let popped_d = cache.pop().unwrap();
    assert_eq!(cached_sid(&popped_d), (d_sid, 256));
    let popped_u = cache.pop().unwrap();
    assert_eq!(cached_sid(&popped_u), (u_sid, 0));
    assert_eq!(cache.len(), 0);

    // Grown session pushed into a full cache of ungrown sessions displaces the oldest (index 0).
    let oldest = mux.open_session().unwrap();
    let newer = mux.open_session().unwrap();
    let (oldest_sid, newer_sid) = (oldest.sid(), newer.sid());
    assert!(
        cache
            .push(NetworkTransport::from_smp_session(oldest, &test_template()))
            .is_none()
    );
    assert!(
        cache
            .push(NetworkTransport::from_smp_session(newer, &test_template()))
            .is_none()
    );
    let CachedMarsSession::Transport(d_net) = popped_d else {
        panic!("expected transport");
    };
    let displaced = cache
        .push(d_net)
        .expect("full cache displaces oldest ungrown entry for grown session");
    assert_eq!(cached_sid(&displaced), (oldest_sid, 0));
    drop(displaced);
    assert_eq!(
        next_fin_or_data(&mut server).await.flags_and_sid(),
        (SmpFlags::Fin, oldest_sid)
    );
    assert_eq!(cache.len(), 2);
    assert_eq!(cached_sid(&cache.pop().unwrap()), (d_sid, 256));
    assert_eq!(cached_sid(&cache.pop().unwrap()), (newer_sid, 0));
}

#[tokio::test(start_paused = true)]
async fn session_cache_push_and_push_clean_client_prepare_reused_sessions() {
    let (mux, mut server) = growing_mux(1024);
    let mut cache = MarsSessionCache::new(DEFAULT_MARS_SESSION_CACHE_CAPACITY);

    let seed_session_state = |transport: &mut NetworkTransport| -> Arc<AtomicUsize> {
        let hook_hits = Arc::new(AtomicUsize::new(0));
        let hook_hits_clone = Arc::clone(&hook_hits);
        transport.set_on_reset_enqueued(Some(Arc::new(move || {
            hook_hits_clone.fetch_add(1, Ordering::SeqCst);
        })));
        transport.set_reset_mode(ResetConnectionMode::Reset);
        transport.note_reset_dispatched();
        transport.set_pending_bulk_load_preamble(true);
        hook_hits
    };

    // Non-network (Dynamic) client is rejected cleanly without caching.
    let dynamic_client = Box::new(crate::test_client_support::tds_client_from_tokens(
        Vec::new(),
    ));
    let rejected_dynamic = cache
        .push_clean_client(dynamic_client)
        .expect("dynamic transport client cannot be cached");
    assert!(!rejected_dynamic.is_smp_clean());
    assert_eq!(rejected_dynamic.granted_growth(), 0);
    assert_eq!(cache.len(), 0);

    // Seed per-request state on BOTH a grown child client (`push_clean_client`)
    // and an ungrown transport (`push`) after consuming arena-allocating frames,
    // then verify reuse clears all per-request state and releases the SMP
    // receive arenas through BOTH cache admission paths.
    let grown = mux.open_session().unwrap();
    let grown_sid = grown.sid();
    // 64 frames grow the window (+192) and land on an exact 8-frame arena
    // boundary; the 65th allocates a fresh receive arena with 56,000 bytes left.
    retrieve_fast(&mut server, &grown, 1, 65).await;
    assert!(
        grown.recv_arena_capacity() > 0,
        "precondition: grown session allocated receive arena before caching"
    );
    let mut client = build_smp_client(grown);
    let client_hook_hits = seed_session_state(
        client
            .transport
            .as_network_mut()
            .expect("SMP client transport"),
    );
    assert!(cache.push_clean_client(client).is_none());

    let ungrown_session = mux.open_session().unwrap();
    retrieve_fast(&mut server, &ungrown_session, 1, 1).await;
    assert!(
        ungrown_session.recv_arena_capacity() > 0,
        "precondition: ungrown session allocated receive arena before caching"
    );
    let mut ungrown = NetworkTransport::from_smp_session(ungrown_session, &test_template());
    let transport_hook_hits = seed_session_state(&mut ungrown);
    assert!(cache.push(ungrown).is_none());
    assert_eq!(cache.len(), 2);

    let mut popped_client = cache.pop().unwrap();
    assert!(matches!(popped_client, CachedMarsSession::Client(_)));
    assert!(popped_client.is_smp_clean());
    assert_eq!(cached_sid(&popped_client), (grown_sid, 192));

    let mut popped_transport = cache.pop().unwrap();
    assert!(matches!(popped_transport, CachedMarsSession::Transport(_)));
    assert!(popped_transport.is_smp_clean());

    let mut pkt = vec![0u8; 16];
    pkt[0] = PacketType::SqlBatch as u8;
    pkt[1] = PacketStatusFlags::Eom as u8 | PacketStatusFlags::ResetConnection as u8;
    pkt[2] = 0;
    pkt[3] = 16;
    pkt[6] = 1;

    // Borrow both popped entries without dropping the first while its response is
    // owed (dropping an unsettled transport retires the shared SMP connection).
    for (label, entry, hook_hits) in [
        ("push_clean_client", &mut popped_client, client_hook_hits),
        ("push", &mut popped_transport, transport_hook_hits),
    ] {
        let transport = match entry {
            CachedMarsSession::Client(c) => c.transport.as_network_mut().expect("SMP network"),
            CachedMarsSession::Transport(net) => net,
        };
        assert_eq!(
            transport.smp_recv_arena_capacity(),
            Some(0),
            "{label}: SMP receive arenas released before idling in session cache"
        );
        assert_eq!(
            transport.take_reset_mode(),
            ResetConnectionMode::None,
            "{label}: reset arm cleared"
        );
        assert!(
            !transport.take_reset_dispatched(),
            "{label}: reset_dispatched cleared"
        );
        transport.send(&pkt).await.unwrap();
        assert_eq!(
            hook_hits.load(Ordering::SeqCst),
            0,
            "{label}: cleared reset hook must not fire on reused session"
        );
        assert!(
            !transport.awaiting_bulk_load(),
            "{label}: cleared pending_bulk_load_preamble must not promote awaiting_bulk_load"
        );
    }
}

/// If a dropped outbound request (with or without `RESETCONNECTION`) remains
/// queued behind a blocked sibling write, reading and consuming a stale EOM
/// response must NOT clear `response_owed` / `response_done` or report
/// `is_smp_clean() == true`: both `MarsSessionCache::push` and
/// `MarsSessionCache::push_clean_client` must reject the session BEFORE the
/// blocked sibling drains without clearing its tracking handle, and only admit
/// it once the queued request has been settled via `ATTENTION` + `DONE_ATTN`.
#[tokio::test(start_paused = true)]
async fn session_cache_rejects_session_with_pending_queued_send_after_stale_eom() {
    use crate::connection::transport::network_transport::SmpSettlement;
    use crate::io::token_stream::ParserContext;
    use crate::token::tokens::{TokenType, Tokens};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn make_done_packet(status: u16) -> Vec<u8> {
        let mut token = Vec::with_capacity(13);
        token.push(TokenType::Done as u8);
        token.extend_from_slice(&status.to_le_bytes());
        token.extend_from_slice(&0u16.to_le_bytes());
        token.extend_from_slice(&0u64.to_le_bytes());
        let len = (8 + token.len()) as u16;
        let mut pkt = Vec::with_capacity(len as usize);
        pkt.push(PacketType::TabularResult as u8);
        pkt.push(PacketStatusFlags::Eom as u8);
        pkt.extend_from_slice(&len.to_be_bytes());
        pkt.extend_from_slice(&[0, 0, 1, 0]);
        pkt.extend_from_slice(&token);
        pkt
    }

    async fn read_frame(server: &mut tokio::io::DuplexStream) -> (SmpHeader, Vec<u8>) {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
            .await
            .expect("frame header in time")
            .unwrap();
        let hdr = SmpHeader::decode(&raw).unwrap();
        let mut payload = vec![0u8; hdr.payload_len()];
        server.read_exact(&mut payload).await.unwrap();
        (hdr, payload)
    }

    for split_stale in [false, true] {
        for (base_case, use_client_path, armed_reset) in [
            ("push_clean_client with reset", true, true),
            ("push_clean_client without reset", true, false),
            ("push transport with reset", false, true),
            ("push transport without reset", false, false),
        ] {
            let case = format!("{base_case} split_stale={split_stale}");
            let (client_side, mut server) = duplex(256);
            let mux = SmpMultiplexer::start(Box::new(client_side), INITIAL_SMP_WINDOW);
            let sibling_session = mux.open_session().unwrap();
            let ours = mux.open_session().unwrap();
            let sid = ours.sid();
            let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
            server.read_exact(&mut syns).await.unwrap();

            let busy = vec![0xAA; 1024];
            sibling_session
                .send_data_with_hook(&busy, None, None, false, false, || {})
                .await
                .unwrap();
            let mut sibling_header = [0u8; SMP_HEADER_SIZE];
            server.read_exact(&mut sibling_header).await.unwrap();

            let mut cache = MarsSessionCache::new(DEFAULT_MARS_SESSION_CACHE_CAPACITY);
            let stale = make_done_packet(0x0000);
            let (piece1, piece2) = if split_stale {
                (&stale[..10], &stale[10..])
            } else {
                (&stale[..], &[][..])
            };
            let mut p1_hdr = [0u8; SMP_HEADER_SIZE];
            SmpHeader::data(sid, piece1.len(), 1, INITIAL_SMP_WINDOW)
                .unwrap()
                .encode(&mut p1_hdr);
            let next_ack_seq = if split_stale { 3 } else { 2 };

            if use_client_path {
                let mut client = build_smp_client(ours);
                if armed_reset {
                    client.prepare_reset_connection(false);
                }
                {
                    let exec = client.execute("SELECT 1".to_string(), ());
                    tokio::pin!(exec);
                    assert!(futures::poll!(&mut exec).is_pending(), "{case}: queued");
                }
                server.write_all(&p1_hdr).await.unwrap();
                server.write_all(piece1).await.unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !client
                        .transport
                        .as_network()
                        .unwrap()
                        .smp_session_for_test()
                        .has_queued_recv_bytes()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("stale piece 1 dispatched");

                client.execution_context.set_has_open_batch(true);
                client.current_result_set_has_been_read_till_end = true;
                if split_stale {
                    // Dequeue piece 1 (emptying recv_queue while parking on piece 2),
                    // then drain sibling so stamp_cmd runs BEFORE piece 2 arrives!
                    let close_fut = client.close_query();
                    tokio::pin!(close_fut);
                    assert!(
                        futures::poll!(&mut close_fut).is_pending(),
                        "{case}: parked after dequeuing piece 1"
                    );
                    let mut drain = vec![0u8; busy.len()];
                    server.read_exact(&mut drain).await.unwrap();
                    let (sync_res, sid_payloads) =
                        tokio::join!(sibling_session.send_data(b"sync", None, None), async {
                            let mut payloads = Vec::new();
                            loop {
                                let (hdr, payload) = read_frame(&mut server).await;
                                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_session.sid() {
                                    assert_eq!(payload, b"sync", "{case}");
                                    break payloads;
                                }
                                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                                    payloads.push(payload);
                                }
                            }
                        });
                    sync_res.unwrap();
                    assert!(
                        sid_payloads.is_empty(),
                        "{case}: queued start must be refused after piece 1 was dequeued"
                    );
                    let mut p2_hdr = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, piece2.len(), 2, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut p2_hdr);
                    server.write_all(&p2_hdr).await.unwrap();
                    server.write_all(piece2).await.unwrap();
                    close_fut.await.unwrap();
                } else {
                    client.close_query().await.unwrap();
                }

                {
                    let net = client.transport.as_network().unwrap();
                    assert!(
                        net.smp_response_owed(),
                        "{case}: response_owed preserved across stale EOM"
                    );
                    assert!(!net.is_smp_clean(), "{case}: not clean after stale EOM");
                    assert_eq!(net.smp_settlement(), SmpSettlement::Attention, "{case}");
                }

                let Some(CachedMarsSession::Client(mut client)) = cache.push_clean_client(client)
                else {
                    panic!("{case}: push_clean_client must reject unsettled session");
                };
                assert_eq!(cache.len(), 0, "{case}");
                if armed_reset {
                    assert!(client.reset_pending(), "{case}: reset arm preserved");
                    if !split_stale {
                        assert_eq!(
                            client.transport.as_writer().take_settled_reset_dispatched(),
                            None,
                            "{case}: tracking handle preserved across rejected cache admission"
                        );
                    }
                }

                if !split_stale {
                    let mut drain = vec![0u8; busy.len()];
                    server.read_exact(&mut drain).await.unwrap();
                    let (sync_res, sid_payloads) =
                        tokio::join!(sibling_session.send_data(b"sync", None, None), async {
                            let mut payloads = Vec::new();
                            loop {
                                let (hdr, payload) = read_frame(&mut server).await;
                                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_session.sid() {
                                    assert_eq!(payload, b"sync", "{case}");
                                    break payloads;
                                }
                                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                                    payloads.push(payload);
                                }
                            }
                        });
                    sync_res.unwrap();
                    assert!(
                        sid_payloads.is_empty(),
                        "{case}: queued start refused over dequeued stale EOM"
                    );
                }

                let settle_fut = client
                    .transport
                    .as_network_mut()
                    .unwrap()
                    .settle_smp_session(tokio::time::Instant::now() + Duration::from_secs(5));
                let server_ack = async {
                    let attn = loop {
                        let (hdr, payload) = read_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                            break payload;
                        }
                    };
                    assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET, "{case}");
                    let ack = make_done_packet(0x0020);
                    let mut ack_hdr = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, ack.len(), next_ack_seq, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut ack_hdr);
                    server.write_all(&ack_hdr).await.unwrap();
                    server.write_all(&ack).await.unwrap();
                };
                let (settle_res, ()) = tokio::join!(settle_fut, server_ack);
                settle_res.unwrap();
                assert!(client.transport.as_network().unwrap().is_smp_clean());
                if armed_reset {
                    assert_eq!(
                        client.transport.as_writer().take_settled_reset_dispatched(),
                        Some(false),
                        "{case}: refused queued reset must report Some(false)"
                    );
                }
                assert!(cache.push_clean_client(client).is_none(), "{case}: cached");
                assert_eq!(cache.len(), 1, "{case}");
            } else {
                let mut transport = NetworkTransport::from_smp_session(ours, &test_template());
                let mut req = vec![0u8; 16];
                req[0] = PacketType::SqlBatch as u8;
                req[1] = PacketStatusFlags::Eom as u8
                    | if armed_reset {
                        PacketStatusFlags::ResetConnection as u8
                    } else {
                        0
                    };
                req[3] = 16;
                req[6] = 1;
                {
                    let send = transport.send(&req);
                    tokio::pin!(send);
                    assert!(futures::poll!(&mut send).is_pending(), "{case}: queued");
                }
                server.write_all(&p1_hdr).await.unwrap();
                server.write_all(piece1).await.unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !transport.smp_session_for_test().has_queued_recv_bytes() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("stale piece 1 dispatched");

                let ctx = ParserContext::default();
                if split_stale {
                    let recv_fut = transport.receive_token(&ctx, None, None);
                    tokio::pin!(recv_fut);
                    assert!(
                        futures::poll!(&mut recv_fut).is_pending(),
                        "{case}: parked after dequeuing piece 1"
                    );
                    let mut drain = vec![0u8; busy.len()];
                    server.read_exact(&mut drain).await.unwrap();
                    let (sync_res, sid_payloads) =
                        tokio::join!(sibling_session.send_data(b"sync", None, None), async {
                            let mut payloads = Vec::new();
                            loop {
                                let (hdr, payload) = read_frame(&mut server).await;
                                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_session.sid() {
                                    assert_eq!(payload, b"sync", "{case}");
                                    break payloads;
                                }
                                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                                    payloads.push(payload);
                                }
                            }
                        });
                    sync_res.unwrap();
                    assert!(
                        sid_payloads.is_empty(),
                        "{case}: queued start refused after piece 1 dequeued"
                    );
                    let mut p2_hdr = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, piece2.len(), 2, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut p2_hdr);
                    server.write_all(&p2_hdr).await.unwrap();
                    server.write_all(piece2).await.unwrap();
                    let token = recv_fut.await.unwrap();
                    assert!(matches!(token, Tokens::Done(_)), "{case}: {token:?}");
                } else {
                    let token = transport.receive_token(&ctx, None, None).await.unwrap();
                    assert!(matches!(token, Tokens::Done(_)), "{case}: {token:?}");
                }

                assert!(
                    transport.smp_response_owed(),
                    "{case}: response_owed preserved across stale EOM"
                );
                assert!(!transport.is_smp_clean(), "{case}");
                assert_eq!(
                    transport.smp_settlement(),
                    SmpSettlement::Attention,
                    "{case}"
                );

                let Some(CachedMarsSession::Transport(mut transport)) = cache.push(transport)
                else {
                    panic!("{case}: push must reject unsettled session");
                };
                assert_eq!(cache.len(), 0, "{case}");
                if armed_reset && !split_stale {
                    assert_eq!(
                        NetworkWriter::take_settled_reset_dispatched(&mut transport),
                        None,
                        "{case}: tracking handle preserved across rejected push"
                    );
                }

                if !split_stale {
                    let mut drain = vec![0u8; busy.len()];
                    server.read_exact(&mut drain).await.unwrap();
                    let (sync_res, sid_payloads) =
                        tokio::join!(sibling_session.send_data(b"sync", None, None), async {
                            let mut payloads = Vec::new();
                            loop {
                                let (hdr, payload) = read_frame(&mut server).await;
                                if hdr.flags == SmpFlags::Data && hdr.sid == sibling_session.sid() {
                                    assert_eq!(payload, b"sync", "{case}");
                                    break payloads;
                                }
                                if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                                    payloads.push(payload);
                                }
                            }
                        });
                    sync_res.unwrap();
                    assert!(
                        sid_payloads.is_empty(),
                        "{case}: queued start refused over dequeued stale EOM"
                    );
                }

                let settle_fut = transport
                    .settle_smp_session(tokio::time::Instant::now() + Duration::from_secs(5));
                let server_ack = async {
                    let attn = loop {
                        let (hdr, payload) = read_frame(&mut server).await;
                        if hdr.flags == SmpFlags::Data && hdr.sid == sid {
                            break payload;
                        }
                    };
                    assert_eq!(attn, crate::test_packet_support::ATTENTION_PACKET, "{case}");
                    let ack = make_done_packet(0x0020);
                    let mut ack_hdr = [0u8; SMP_HEADER_SIZE];
                    SmpHeader::data(sid, ack.len(), next_ack_seq, INITIAL_SMP_WINDOW)
                        .unwrap()
                        .encode(&mut ack_hdr);
                    server.write_all(&ack_hdr).await.unwrap();
                    server.write_all(&ack).await.unwrap();
                };
                let (settle_res, ()) = tokio::join!(settle_fut, server_ack);
                settle_res.unwrap();
                assert!(transport.is_smp_clean(), "{case}");
                if armed_reset {
                    assert_eq!(
                        NetworkWriter::take_settled_reset_dispatched(&mut transport),
                        Some(false),
                        "{case}: refused queued reset must report Some(false)"
                    );
                }
                assert!(cache.push(transport).is_none(), "{case}: cached");
                assert_eq!(cache.len(), 1, "{case}");
            }
        }
    }
}

trait HeaderExt {
    fn flags_and_sid(&self) -> (SmpFlags, u16);
}

impl HeaderExt for SmpHeader {
    fn flags_and_sid(&self) -> (SmpFlags, u16) {
        (self.flags, self.sid)
    }
}

#[test]
fn negotiated_settings_clone_for_mars_session_and_take_preserve_all_fields() {
    use crate::core::NegotiatedEncryptionSetting;
    use crate::message::features::jsonfeature::JsonFeature;
    use crate::message::login_options::TdsVersion;

    let mut ns = create_test_negotiated_settings_internal();
    let conn_id = uuid::Uuid::new_v4();
    ns.client_connection_id = conn_id;
    ns.session_settings.packet_size = 8192;
    ns.session_settings.user_name = "alice".to_string();
    ns.session_settings.mars_enabled = true;
    ns.session_settings.pre_login_has_fedauth_supported = true;
    ns.session_settings.negotiated_encryption_settings = NegotiatedEncryptionSetting::Mandatory;
    ns.session_settings
        .supported_features
        .push(Box::new(JsonFeature::default()));
    let cs_coll = SqlCollation {
        info: 0,
        lcid_language_id: 0x0409,
        col_flags: 0x00,
        sort_id: 0,
    };
    ns.apply_database_collation(cs_coll);
    ns.database = "appdb".to_string();
    ns.language = "Deutsch".to_string();
    ns.char_set = Some("cp850".to_string());
    ns.login_ack_tds_version = Some(TdsVersion::V7_4);
    ns.login_ack_server_version = Some(Version::new(16, 0, 1000, 6));
    ns.server_reported_name = Some("SQL16".to_string());
    ns.database_change_count = 4;

    let cloned = ns.clone_for_mars_session();
    assert_eq!(cloned.client_connection_id, conn_id);
    assert_eq!(cloned.session_settings.packet_size, 8192);
    assert_eq!(cloned.session_settings.user_name, "alice");
    assert!(cloned.session_settings.mars_enabled);
    assert!(cloned.session_settings.pre_login_has_fedauth_supported);
    assert_eq!(
        cloned.session_settings.negotiated_encryption_settings,
        NegotiatedEncryptionSetting::Mandatory
    );
    assert_eq!(cloned.session_settings.supported_features.len(), 1);
    assert_eq!(cloned.database_collation, cs_coll);
    assert!(cloned.case_sensitive_collation_seen);
    assert_eq!(cloned.database, "appdb");
    assert_eq!(cloned.language, "Deutsch");
    assert_eq!(cloned.char_set.as_deref(), Some("cp850"));
    assert_eq!(cloned.login_ack_tds_version, Some(TdsVersion::V7_4));
    assert_eq!(
        cloned.login_ack_server_version,
        Some(Version::new(16, 0, 1000, 6))
    );
    assert_eq!(cloned.server_reported_name.as_deref(), Some("SQL16"));
    assert_eq!(cloned.database_change_count, 4);

    // Mutating the clone does not affect the source, and restore_login_defaults
    // on the clone restores the original login defaults captured before clone.
    let mut restored = cloned;
    restored.restore_login_defaults();
    assert_eq!(restored.database, "master");
    assert_eq!(restored.language, "us_english");

    let taken = ns.take();
    assert_eq!(taken.client_connection_id, conn_id);
    assert_eq!(taken.database, "appdb");
    assert!(taken.case_sensitive_collation_seen);
    assert_eq!(taken.session_settings.packet_size, 8192);
    assert_eq!(ns.client_connection_id, uuid::Uuid::nil());
    assert_eq!(ns.session_settings.packet_size, 0);
    assert!(ns.database.is_empty());
    assert!(ns.language.is_empty());
    assert!(ns.session_settings.supported_features.is_empty());
}

#[test]
fn shared_env_record_case_sensitive_collation_advances_change_count_once() {
    let ns = create_test_negotiated_settings_internal();
    let mut env = SharedEnvState::from_negotiated(&ns);
    assert!(!env.case_sensitive_collation_seen());
    let initial = env.database_change_count();

    env.record_case_sensitive_collation();
    assert!(env.case_sensitive_collation_seen());
    assert_eq!(env.database_change_count(), initial.wrapping_add(1));

    // Idempotent once set: does not spuriously bump database_change_count.
    env.record_case_sensitive_collation();
    assert!(env.case_sensitive_collation_seen());
    assert_eq!(env.database_change_count(), initial.wrapping_add(1));
}

#[tokio::test]
async fn environment_changes_race_requests_whose_intervals_overlap() {
    let (client_stream, _server_stream) = duplex(1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let ns = create_test_negotiated_settings_internal();
    let mars = MarsConnection::new(mux, test_template(), &ns, RecoveryContext::new());
    let raced = |interval: Option<RequestInterval>| mars.lifecycle.overlapped_now(interval);

    let first = mars.admit_request(None, true, None, None).await.unwrap();
    let first_interval = first.token.interval();
    assert!(first_interval.admitted_alone());
    assert!(!raced(Some(first_interval)));

    let second = mars.admit_request(None, true, None, None).await.unwrap();
    assert!(!second.token.interval().admitted_alone());
    assert!(raced(Some(second.token.interval())));
    assert!(raced(Some(first_interval)));
    drop(second);
    assert!(raced(Some(first_interval)));
    drop(first);

    let next = mars.admit_request(None, true, None, None).await.unwrap();
    assert!(next.token.interval().admitted_alone());
    assert!(!raced(Some(next.token.interval())));
    assert!(raced(None));
}

#[tokio::test(start_paused = true)]
async fn grown_sessions_are_cached_with_their_growth_and_handed_out_first() {
    let (mux, mars, mut server) = growing_mars(1024);
    let grown = mux.open_session().unwrap();
    let ungrown = mux.open_session().unwrap();
    let grown_sid = grown.sid();
    retrieve_fast(&mut server, &grown, 1, 64).await;
    assert_eq!(
        (grown.granted_growth(), mux.growth_pool_available()),
        (192, 768)
    );
    assert!(mars.window_growths() >= 1);

    mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));
    mars.checkin_session(NetworkTransport::from_smp_session(
        ungrown,
        &test_template(),
    ));
    assert_eq!(mars.cached_session_count(), 2);

    let reused = mars.checkout_session().unwrap();
    assert_eq!(cached_net_sid(&reused), (grown_sid, 192));
    reused
        .smp_session_for_test()
        .send_data(b"next request", None, None)
        .await
        .unwrap();
    let request = next_fin_or_data(&mut server).await;
    assert_eq!(
        (request.flags, request.sid, request.seqnum, request.wndw),
        (SmpFlags::Data, grown_sid, 1, 64 + 256),
        "retrieved packets plus the grown window"
    );
    assert_eq!(mux.growth_pool_available(), 768);
}

#[tokio::test(start_paused = true)]
async fn the_cache_keeps_the_grown_session_holding_the_most_growth() {
    let (mux, mars, mut server) = growing_mars(512);
    let a = mux.open_session().unwrap();
    let b = mux.open_session().unwrap();
    let d = mux.open_session().unwrap();
    let (a_sid, b_sid, d_sid) = (a.sid(), b.sid(), d.sid());
    retrieve_fast(&mut server, &a, 1, 64).await;
    retrieve_fast(&mut server, &b, 1, 64).await;
    assert_eq!(
        (
            a.granted_growth(),
            b.granted_growth(),
            mux.growth_pool_available()
        ),
        (192, 192, 64)
    );

    mars.checkin_session(NetworkTransport::from_smp_session(a, &test_template()));
    mars.checkin_session(NetworkTransport::from_smp_session(b, &test_template()));
    let fin = next_fin_or_data(&mut server).await;
    assert_eq!(
        (fin.flags, fin.sid),
        (SmpFlags::Fin, b_sid),
        "a tie keeps the cached one"
    );
    assert_eq!(
        (mars.cached_session_count(), mux.growth_pool_available()),
        (1, 256)
    );

    let a = mars.checkout_session().unwrap();
    assert_eq!(cached_net_sid(&a), (a_sid, 192));
    retrieve_fast(&mut server, &d, 1, 64).await;
    retrieve_fast(&mut server, &d, 65, 256).await;
    assert_eq!((d.granted_growth(), mux.growth_pool_available()), (256, 0));

    mars.checkin_session(a);
    mars.checkin_session(NetworkTransport::from_smp_session(d, &test_template()));
    let fin = next_fin_or_data(&mut server).await;
    assert_eq!(
        (fin.flags, fin.sid),
        (SmpFlags::Fin, a_sid),
        "more growth replaces it"
    );
    assert_eq!(
        (mars.cached_session_count(), mux.growth_pool_available()),
        (1, 192)
    );
    assert_eq!(
        cached_net_sid(&mars.checkout_session().unwrap()),
        (d_sid, 256)
    );
}

#[tokio::test(start_paused = true)]
async fn a_grown_session_displaces_the_oldest_entry_of_a_full_cache() {
    let (mux, mars, mut server) = growing_mars(1024);
    let ungrown: Vec<_> = (0..DEFAULT_MARS_SESSION_CACHE_CAPACITY)
        .map(|_| mux.open_session().unwrap())
        .collect();
    let oldest = ungrown[0].sid();
    let grown = mux.open_session().unwrap();
    let grown_sid = grown.sid();
    retrieve_fast(&mut server, &grown, 1, 64).await;
    for session in ungrown {
        mars.checkin_session(NetworkTransport::from_smp_session(
            session,
            &test_template(),
        ));
    }
    mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));

    let fin = next_fin_or_data(&mut server).await;
    assert_eq!((fin.flags, fin.sid), (SmpFlags::Fin, oldest));
    assert!(!mars.with_env(SharedEnvState::is_uncertain));
    assert!(!mars.session_recovery_disabled());
    assert_eq!(
        (mars.cached_session_count(), mux.growth_pool_available()),
        (DEFAULT_MARS_SESSION_CACHE_CAPACITY, 768)
    );
    assert_eq!(
        cached_net_sid(&mars.checkout_session().unwrap()),
        (grown_sid, 192)
    );
}

#[tokio::test(start_paused = true)]
async fn a_cached_grown_session_the_server_closes_returns_its_growth() {
    use tokio::io::AsyncWriteExt;

    let (mux, mars, mut server) = growing_mars(1024);
    let grown = mux.open_session().unwrap();
    let grown_sid = grown.sid();
    retrieve_fast(&mut server, &grown, 1, 64).await;
    mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));
    assert_eq!(mux.growth_pool_available(), 768);

    let mut raw = [0u8; SMP_HEADER_SIZE];
    SmpHeader::fin(grown_sid, 64, 4).encode(&mut raw);
    server.write_all(&raw).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while mux.growth_pool_available() != 960 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the FIN returns the growth");

    let fresh = mars.checkout_session().unwrap();
    let (sid, growth) = cached_net_sid(&fresh);
    assert_ne!(sid, grown_sid);
    assert_eq!((growth, mars.cached_session_count()), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn session_clients_cache_their_grown_sessions() {
    let (mux, mars, mut server) = growing_mars(1024);
    let grown = mux.open_session().unwrap();
    let grown_sid = grown.sid();
    retrieve_fast(&mut server, &grown, 1, 64).await;
    mars.checkin_session(NetworkTransport::from_smp_session(grown, &test_template()));

    let client = mars.build_session_client(None).unwrap();
    assert_eq!(mars.cached_session_count(), 0);
    mars.checkin_client(client);
    assert_eq!(
        (mars.cached_session_count(), mux.growth_pool_available()),
        (1, 768)
    );
    assert_eq!(
        cached_net_sid(&mars.checkout_session().unwrap()),
        (grown_sid, 192)
    );
}

#[tokio::test]
async fn cached_sessions_hold_no_receive_arena_across_both_checkin_paths() {
    use tokio::io::AsyncWriteExt;

    for use_client in [false, true] {
        let (client_stream, mut server) = duplex(64 * 1024);
        let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
        let ns = create_test_negotiated_settings_internal();
        let mars = MarsConnection::new(
            Arc::clone(&mux),
            test_template(),
            &ns,
            RecoveryContext::new(),
        );
        let session = mux.open_session().unwrap();
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(session.sid(), 2000, 1, 4)
            .unwrap()
            .encode(&mut raw);
        server.write_all(&raw).await.unwrap();
        server.write_all(&[5; 2000]).await.unwrap();
        assert_eq!(session.recv_data().await.unwrap().unwrap().len(), 2000);
        assert!(session.recv_arena_capacity() > 0);

        let transport = NetworkTransport::from_smp_session(session, &test_template());
        if use_client {
            let client = Box::new(TdsClient::new_mars_session(
                AnyTransport::network(transport),
                ns,
                ExecutionContext::new(),
                None,
                Arc::clone(&mars),
            ));
            mars.checkin_client(client);
        } else {
            mars.checkin_session(transport);
        }
        assert_eq!(mars.cached_session_count(), 1, "use_client={use_client}");
        let cached = mars.checkout_session().unwrap();
        assert_eq!(
            cached.smp_recv_arena_capacity(),
            Some(0),
            "use_client={use_client}"
        );
    }
}

#[tokio::test]
async fn checkout_sees_a_fin_that_arrived_while_a_response_streams() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (client_stream, mut server) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let ns = create_test_negotiated_settings_internal();
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &ns,
        RecoveryContext::new(),
    );
    let streaming = mux.open_session().unwrap();
    let cached = mux.open_session().unwrap();
    let cached_sid = cached.sid();
    let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
    server.read_exact(&mut syns).await.unwrap();
    mars.checkin_session(NetworkTransport::from_smp_session(cached, &test_template()));
    assert_eq!(mars.cached_session_count(), 1);
    streaming.set_streaming(true);
    let mut fin = [0u8; SMP_HEADER_SIZE];
    SmpHeader::fin(cached_sid, 0, 4).encode(&mut fin);
    server.write_all(&fin).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let _fresh = mars.checkout_session().unwrap();
    assert_eq!(mars.cached_session_count(), 0);
    let mut frames = Vec::new();
    for _ in 0..2 {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
            .await
            .expect("frame in time")
            .unwrap();
        let hdr = SmpHeader::decode(&raw).unwrap();
        frames.push((hdr.flags, hdr.sid));
    }
    assert_eq!(frames, [(SmpFlags::Fin, cached_sid), (SmpFlags::Syn, 2)]);
}

#[tokio::test]
async fn checkout_bypasses_the_cache_when_it_cannot_read_what_arrived() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (client_stream, mut server) = duplex(64 * 1024);
    let window = SmpRecvWindow { base: 16, max: 16 };
    let mux = SmpMultiplexer::start(Box::new(client_stream), window);
    let ns = create_test_negotiated_settings_internal();
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &ns,
        RecoveryContext::new(),
    );
    let streaming = mux.open_session().unwrap();
    let cached = mux.open_session().unwrap();
    let cached_sid = cached.sid();
    let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
    server.read_exact(&mut syns).await.unwrap();
    mars.checkin_session(NetworkTransport::from_smp_session(cached, &test_template()));
    streaming.set_streaming(true);
    let mut arrived = Vec::new();
    for seq in 1..=9 {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(streaming.sid(), 1, seq, 4)
            .unwrap()
            .encode(&mut raw);
        arrived.extend_from_slice(&raw);
        arrived.push(0);
    }
    let mut fin = [0u8; SMP_HEADER_SIZE];
    SmpHeader::fin(cached_sid, 0, 4).encode(&mut fin);
    arrived.extend_from_slice(&fin);
    server.write_all(&arrived).await.unwrap();

    let _fresh = mars.checkout_session().unwrap();
    assert_eq!(mars.cached_session_count(), 1, "the cache is not used");
    let mut raw = [0u8; SMP_HEADER_SIZE];
    tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
        .await
        .expect("SYN in time")
        .unwrap();
    let syn = SmpHeader::decode(&raw).unwrap();
    assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, 2));
}

#[tokio::test]
async fn checkout_sees_a_fin_that_arrived_before_the_last_stream_ended() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (client_stream, mut server) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let ns = create_test_negotiated_settings_internal();
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &ns,
        RecoveryContext::new(),
    );
    let streaming = mux.open_session().unwrap();
    let cached = mux.open_session().unwrap();
    let cached_sid = cached.sid();
    let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
    server.read_exact(&mut syns).await.unwrap();
    mars.checkin_session(NetworkTransport::from_smp_session(cached, &test_template()));
    streaming.set_streaming(true);
    let mut fin = [0u8; SMP_HEADER_SIZE];
    SmpHeader::fin(cached_sid, 0, 4).encode(&mut fin);
    server.write_all(&fin).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    streaming.set_streaming(false);
    let _fresh = mars.checkout_session().unwrap();
    assert_eq!(mars.cached_session_count(), 0);
    let mut frames = Vec::new();
    for _ in 0..2 {
        let mut raw = [0u8; SMP_HEADER_SIZE];
        tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
            .await
            .expect("frame in time")
            .unwrap();
        let hdr = SmpHeader::decode(&raw).unwrap();
        frames.push((hdr.flags, hdr.sid));
    }
    assert_eq!(frames, [(SmpFlags::Fin, cached_sid), (SmpFlags::Syn, 2)]);
}

#[tokio::test]
async fn checkout_trusts_no_cached_session_out_of_cooperative_budget() {
    use std::task::Poll;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (client_stream, mut server) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let ns = create_test_negotiated_settings_internal();
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &ns,
        RecoveryContext::new(),
    );
    let streaming = mux.open_session().unwrap();
    let cached = mux.open_session().unwrap();
    let cached_sid = cached.sid();
    let mut syns = [0u8; 2 * SMP_HEADER_SIZE];
    server.read_exact(&mut syns).await.unwrap();
    mars.checkin_session(NetworkTransport::from_smp_session(cached, &test_template()));
    streaming.set_streaming(true);
    let mut fin = [0u8; SMP_HEADER_SIZE];
    SmpHeader::fin(cached_sid, 0, 4).encode(&mut fin);
    server.write_all(&fin).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    (0..1000).for_each(|n| tx.send(n).unwrap());
    std::future::poll_fn(|cx| {
        while rx.poll_recv(cx).is_ready() {}
        assert!(!tokio::task::coop::has_budget_remaining());
        drop(mars.checkout_session().unwrap());
        Poll::Ready(())
    })
    .await;

    assert_eq!(mars.cached_session_count(), 1, "the cache is not used");
    let mut raw = [0u8; SMP_HEADER_SIZE];
    tokio::time::timeout(Duration::from_secs(5), server.read_exact(&mut raw))
        .await
        .expect("SYN in time")
        .unwrap();
    let syn = SmpHeader::decode(&raw).unwrap();
    assert_eq!((syn.flags, syn.sid), (SmpFlags::Syn, 2));
}

#[tokio::test]
async fn admission_sees_an_end_of_stream_that_arrived_while_a_response_streamed() {
    use tokio::io::AsyncReadExt;

    let (client_stream, mut server) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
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
    let streaming = mux.open_session().unwrap();
    let mut syn = [0u8; SMP_HEADER_SIZE];
    server.read_exact(&mut syn).await.unwrap();
    streaming.set_streaming(true);
    drop(server);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!mux.is_dead(), "nobody reads while the response streams");

    drop(streaming);
    assert!(mars.multiplexer.lock().unwrap().idle_catch_up_pending());
    let admitted = mars.admit_request_until(None, false, None, None).await;
    assert!(
        matches!(&admitted, Err(Error::ConnectionClosed(msg)) if msg.contains("does not permit recovery")),
        "{:?}",
        admitted.map(|_| ())
    );
}

#[tokio::test]
async fn cached_sessions_drop_a_reset_armed_on_them() {
    let (client_stream, _server) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let ns = create_test_negotiated_settings_internal();
    let mars = MarsConnection::new(
        Arc::clone(&mux),
        test_template(),
        &ns,
        RecoveryContext::new(),
    );
    let mut transport =
        NetworkTransport::from_smp_session(mux.open_session().unwrap(), &test_template());
    transport.set_reset_mode(ResetConnectionMode::Reset);
    transport.note_reset_dispatched();
    mars.checkin_session(transport);

    let mut reused = mars.checkout_session().unwrap();
    assert_eq!(reused.take_reset_mode(), ResetConnectionMode::None);
    assert!(!reused.take_reset_dispatched());
}

#[tokio::test]
async fn sessions_holding_part_of_a_message_are_not_cached_and_retire_without_fin() {
    use tokio::io::AsyncReadExt;

    let (client_stream, mut server) = duplex(64 * 1024);
    let mux = SmpMultiplexer::start(Box::new(client_stream), INITIAL_SMP_WINDOW);
    let ns = create_test_negotiated_settings_internal();
    let mut rec = RecoveryContext::new();
    rec.session_recovery_negotiated = true;
    rec.client_context = Some(Arc::new(ClientContext {
        connect_retry_count: 1,
        ..Default::default()
    }));
    let mars = MarsConnection::new(Arc::clone(&mux), test_template(), &ns, rec);
    let mut transport =
        NetworkTransport::from_smp_session(mux.open_session().unwrap(), &test_template());
    // Partial SQL batch packet without EOM (`MS-TDS 2.2.3.1.2`).
    transport
        .send(&[0x01, 0x00, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00])
        .await
        .unwrap();
    assert_eq!(transport.smp_settlement(), SmpSettlement::Withdrawal);
    assert!(!transport.is_smp_clean());

    mars.checkin_session(transport);
    assert_eq!(mars.cached_session_count(), 0);
    // Synchronous retirement: connection is dead immediately upon return.
    assert!(mars.is_dead());
    assert!(matches!(
        *mars.lifecycle.lock(),
        ConnectionLifecycleState::BrokenUnrecoverable
    ));

    let mut flags = Vec::new();
    loop {
        let mut first = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(5), server.read(&mut first))
            .await
            .expect("the retired connection ends its stream")
            .unwrap();
        if n == 0 {
            break;
        }
        let mut raw = [0u8; SMP_HEADER_SIZE];
        raw[0] = first[0];
        server
            .read_exact(&mut raw[1..])
            .await
            .expect("no truncated SMP header before EOF");
        let header = SmpHeader::decode(&raw).unwrap();
        let mut payload = vec![0u8; header.length as usize - SMP_HEADER_SIZE];
        server.read_exact(&mut payload).await.unwrap();
        flags.push(header.flags);
    }
    assert!(!flags.contains(&SmpFlags::Fin), "{flags:?}");
}

#[tokio::test]
async fn checkin_session_handles_non_live_ended_discard_close_and_active_txn_invalidation() {
    use crate::io::packet_reader::TdsPacketReader;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 1. Clean session checked into a non-Live (BrokenIdle) connection is dropped, not cached.
    {
        let (mars, _server) = recoverable_mars();
        let transport = mars.checkout_session().unwrap();
        mars.on_physical_transport_failure(&|| false);
        assert!(mars.awaits_recovery());
        mars.checkin_session(transport);
        assert_eq!(mars.cached_session_count(), 0);
    }

    // 2. Peer-ended session (`SmpSettlement::Ended`) closes cleanly without invalidating
    // shared env, disabling recovery, or killing the connection.
    {
        let (mars, mut server) = recoverable_mars();
        let transport = mars.checkout_session().unwrap();
        let sid = transport.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let mut fin = [0u8; SMP_HEADER_SIZE];
        SmpHeader::fin(sid, 0, 4).encode(&mut fin);
        server.write_all(&fin).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while transport.smp_settlement() != SmpSettlement::Ended {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("peer FIN observed");

        mars.checkin_session(transport);
        assert_eq!(mars.cached_session_count(), 0);
        assert!(!mars.is_dead());
        assert!(!mars.with_env(SharedEnvState::is_uncertain));
        assert!(!mars.session_recovery_disabled());
        let mut reply_fin = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut reply_fin).await.unwrap();
        let hdr = SmpHeader::decode(&reply_fin).unwrap();
        assert_eq!((hdr.flags, hdr.sid), (SmpFlags::Fin, sid));
    }

    // 3. `SmpSettlement::Discard` (complete response unread) invalidates shared env,
    // clears query metadata cache, disables session recovery, and keeps connection alive
    // outside a transaction; inside an active transaction, it also retires the connection.
    for with_txn in [false, true] {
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
                .apply_envchange(EnvChangeTokenSubType::BeginTransaction, 0, 0xCAFE, true)
                .unwrap();
        }
        let mut transport = mars.checkout_session().unwrap();
        let sid = transport.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let mut hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, pkt.len(), 1, 4)
            .unwrap()
            .encode(&mut hdr);
        server.write_all(&hdr).await.unwrap();
        server.write_all(&pkt).await.unwrap();
        let _ = TdsPacketReader::read_byte(&mut transport).await.unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Discard);

        let before_count = mars.with_env(SharedEnvState::database_change_count);
        mars.checkin_session(transport);
        assert_eq!(mars.cached_session_count(), 0, "with_txn={with_txn}");
        assert!(
            mars.with_env(SharedEnvState::is_uncertain),
            "with_txn={with_txn}"
        );
        assert_eq!(
            mars.with_env(SharedEnvState::database_change_count),
            before_count.wrapping_add(1),
            "with_txn={with_txn}"
        );
        assert!(mars.session_recovery_disabled(), "with_txn={with_txn}");
        assert!(
            mars.shared_prepared
                .lock()
                .unwrap()
                .query_metadata_cache
                .get(&QueryMetadataCache::key("master", "SELECT 1"))
                .is_none(),
            "with_txn={with_txn}"
        );
        assert_eq!(mars.is_dead(), with_txn, "with_txn={with_txn}");
    }

    // 4. `SmpSettlement::Close` (dead local session, no active request) also invalidates
    // shared state without crashing or caching.
    {
        let (mars, mut server) = recoverable_mars();
        let mut transport = mars.checkout_session().unwrap();
        let sid = transport.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        let pkt = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let extra = tds_tabular_packet(&tds_done_token(0x0000, 0));
        let combined = [pkt, extra].concat();
        let mut hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, combined.len(), 1, 4)
            .unwrap()
            .encode(&mut hdr);
        server.write_all(&hdr).await.unwrap();
        server.write_all(&combined).await.unwrap();
        let _ = TdsPacketReader::read_byte(&mut transport).await.unwrap();
        assert_eq!(transport.smp_settlement(), SmpSettlement::Close);

        mars.checkin_session(transport);
        assert_eq!(mars.cached_session_count(), 0);
        assert!(mars.with_env(SharedEnvState::is_uncertain));
        assert!(mars.session_recovery_disabled());
        assert!(!mars.is_dead());
    }

    // 5. `SmpSettlement::Tail` (final DONE already consumed, only empty EOM framing tail left)
    // closes cleanly without invalidating shared env, disabling recovery, or retiring.
    {
        use crate::io::token_stream::ParserContext;

        let (mars, mut server) = recoverable_mars();
        let mut transport = mars.checkout_session().unwrap();
        let sid = transport.smp_session_for_test().sid();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        // Send a request so `response_owed` is true, then answer with a non-EOM DONE packet
        // (leaving the empty EOM framing tail unsent).
        let req = tds_tabular_packet(b"q");
        transport.send(&req).await.unwrap();
        let _ = next_fin_or_data(&mut server).await;

        let mut done_non_eom = tds_tabular_packet(&tds_done_token(0x0000, 0));
        done_non_eom[1] = 0x00; // clear EOM
        let mut hdr = [0u8; SMP_HEADER_SIZE];
        SmpHeader::data(sid, done_non_eom.len(), 1, 8)
            .unwrap()
            .encode(&mut hdr);
        server.write_all(&hdr).await.unwrap();
        server.write_all(&done_non_eom).await.unwrap();
        let token = transport
            .receive_token(&ParserContext::None(()), None, None)
            .await
            .unwrap();
        assert!(matches!(token, crate::token::tokens::Tokens::Done(_)));
        assert_eq!(transport.smp_settlement(), SmpSettlement::Tail);

        mars.checkin_session(transport);
        assert_eq!(mars.cached_session_count(), 0);
        assert!(!mars.is_dead());
        assert!(!mars.with_env(SharedEnvState::is_uncertain));
        assert!(!mars.session_recovery_disabled());
    }
}

#[tokio::test]
async fn checkin_client_guards_every_client_clause_before_clearing_and_propagates_sticky_collation()
{
    use tokio::io::AsyncReadExt;

    // 1. Every client-level dirty clause must prevent caching; retiring clauses
    // (`transaction_response_pending`, `reset_awaiting_ack`) must retire the
    // connection immediately, response-skipping clauses must invalidate shared
    // state without retiring (when no txn is active), and unused `reset_armed`
    // remains cacheable with its reset cleared.
    let cases = [
        ("not_child", false, false, false),
        ("probe_found_dead", false, false, false),
        ("open_batch", false, false, true),
        ("active_row", false, false, true),
        ("parked_token", false, false, true),
        ("statement_error_completion_pending", false, false, true),
        ("failed_statement_done_pending", false, false, true),
        ("transaction_response_pending", false, true, false),
        ("reset_awaiting_ack", false, true, false),
        ("reset_armed", true, false, false),
    ];

    for (clause, expect_cached, expect_dead, expect_invalidated) in cases {
        let (mars, _server) = recoverable_mars();
        let mut client = mars.build_session_client(None).unwrap();
        assert_eq!(
            client.classify_for_mars_disposition(),
            MarsSessionDisposition::Cacheable,
            "{clause}: fresh clean"
        );
        client.set_mars_dirty_clause_for_test(clause);
        assert_eq!(
            client.classify_for_mars_disposition() == MarsSessionDisposition::Cacheable,
            expect_cached,
            "{clause}: classify_for_mars_disposition"
        );

        mars.checkin_client(client);
        assert_eq!(
            mars.cached_session_count(),
            usize::from(expect_cached),
            "{clause}: cached count"
        );
        assert_eq!(mars.is_dead(), expect_dead, "{clause}: is_dead");
        if expect_invalidated {
            assert!(
                mars.with_env(SharedEnvState::is_uncertain),
                "{clause}: env uncertain"
            );
            assert!(
                mars.session_recovery_disabled(),
                "{clause}: recovery disabled"
            );
        } else if !expect_dead {
            assert!(
                !mars.with_env(SharedEnvState::is_uncertain),
                "{clause}: env stays known"
            );
            assert!(
                !mars.session_recovery_disabled(),
                "{clause}: recovery stays enabled"
            );
        }
    }

    // 2. Dirty transport (`Withdrawal`) on a child client retires without caching and
    // skips recycling settings into `spare_settings`.
    {
        let (mars, mut server) = recoverable_mars();
        let mut client = mars.build_session_client(None).unwrap();
        let mut syn = [0u8; SMP_HEADER_SIZE];
        server.read_exact(&mut syn).await.unwrap();
        client
            .transport
            .as_writer()
            .send(&[0x01, 0x00, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00])
            .await
            .unwrap();
        assert_eq!(
            client.classify_for_mars_disposition(),
            MarsSessionDisposition::Retire
        );

        mars.checkin_client(client);
        assert_eq!(mars.cached_session_count(), 0);
        assert!(mars.is_dead());
        assert!(mars.spare_settings.lock().unwrap().is_empty());
    }

    // 3. Clean child checked in while connection is `BrokenIdle` is rejected without caching.
    {
        let (mars, _server) = recoverable_mars();
        let client = mars.build_session_client(None).unwrap();
        mars.on_physical_transport_failure(&|| false);
        assert!(mars.awaits_recovery());
        mars.checkin_client(client);
        assert_eq!(mars.cached_session_count(), 0);
    }

    // 4. Sticky `case_sensitive_collation_seen` observed on a child client propagates
    // into `SharedEnvState` on both `checkin_client` and dropped `recycle_session_settings`,
    // and flows into subsequent fresh and cached session clients.
    for via_checkin in [true, false] {
        let (mars, _server) = recoverable_mars();
        assert!(!mars.with_env(SharedEnvState::case_sensitive_collation_seen));
        let mut client = mars.build_session_client(None).unwrap();
        assert!(!client.negotiated_settings.case_sensitive_collation_seen);
        let cs = SqlCollation {
            info: 0,
            lcid_language_id: 0x0409,
            col_flags: 0x00,
            sort_id: 0,
        };
        client.negotiated_settings.apply_database_collation(cs);
        assert!(client.negotiated_settings.case_sensitive_collation_seen);

        if via_checkin {
            mars.checkin_client(client);
        } else {
            drop(client);
        }
        assert!(
            mars.with_env(SharedEnvState::case_sensitive_collation_seen),
            "via_checkin={via_checkin}"
        );
        let next = mars.build_session_client(None).unwrap();
        assert!(
            next.negotiated_settings.case_sensitive_collation_seen,
            "via_checkin={via_checkin}"
        );
    }
}
