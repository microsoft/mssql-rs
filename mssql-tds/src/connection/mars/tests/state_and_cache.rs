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
    let err = bounded_wait(
        std::future::pending::<()>(),
        Some(tokio::time::Instant::now() + Duration::from_millis(100)),
        None,
        "pending timeout",
    )
    .await
    .unwrap_err();
    assert!(matches!(
        &err,
        Error::TimeoutError(TimeoutErrorType::String(msg)) if msg == "Timed out pending timeout"
    ));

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
    let login_collation = SqlCollation {
        info: 0x0000_0409,
        lcid_language_id: 0x0409,
        col_flags: 0xD0,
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
    let mut ns = create_test_negotiated_settings_internal();
    ns.database = "master".to_string();
    ns.language = "us_english".to_string();
    ns.char_set = Some("iso_1".to_string());
    ns.database_collation = login_collation;
    ns.database_change_count = 10;

    let mut env = SharedEnvState::from_negotiated(&ns);
    assert!(env.is_known_in_database("master"));
    assert!(!env.is_known_in_database("tempdb"));
    assert_eq!(env.active_env_mutators(), 0);
    assert!(!env.is_uncertain());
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

    env.begin_batch_mutation();
    assert_eq!(env.active_env_mutators(), 1);
    assert_eq!(env.resync_epoch(), None);
    assert!(!env.commit_batch_mutation(only(EnvChangeTokenSubType::Database), &batch, false));
    assert_eq!(env.database(), "tempdb");
    assert_eq!(env.language(), "us_english");
    assert_eq!(env.char_set(), Some("iso_1"));
    assert_eq!(env.database_collation(), login_collation);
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

    // apply_resync rejects stale epoch or active mutators, and applies on exact epoch when idle.
    let current_epoch = env.database_change_count();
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
    env.abort_batch_mutation();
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

    // copy_into copies all 5 fields into target NegotiatedSettings.
    let mut synced = create_test_negotiated_settings_internal();
    let copied_version = env.copy_into(&mut synced);
    assert_eq!(copied_version, env.database_change_count());
    assert_eq!(synced.database, "msdb");
    assert_eq!(synced.language, "Français");
    assert_eq!(synced.char_set.as_deref(), Some("cp850"));
    assert_eq!(synced.database_collation, resync_collation);
    assert_eq!(synced.database_change_count, copied_version);

    // mark_uncertain marks uncertain and bumps database_change_count.
    let before_uncertain = env.database_change_count();
    env.mark_uncertain();
    assert!(env.is_uncertain());
    assert_eq!(
        env.database_change_count(),
        before_uncertain.wrapping_add(1)
    );

    // adopt_recovered replaces environment from recovered settings and clears uncertainty.
    let mut recovered = create_test_negotiated_settings_internal();
    recovered.database = "recovered_db".to_string();
    recovered.language = "Italian".to_string();
    recovered.char_set = Some("utf8".to_string());
    recovered.database_collation = batch_collation;
    let before_recover = env.database_change_count();
    env.adopt_recovered(&recovered);
    assert!(!env.is_uncertain());
    assert_eq!(env.active_env_mutators(), 0);
    assert_eq!(env.database(), "recovered_db");
    assert_eq!(env.language(), "Italian");
    assert_eq!(env.char_set(), Some("utf8"));
    assert_eq!(env.database_collation(), batch_collation);
    assert_eq!(env.database_change_count(), before_recover.wrapping_add(1));

    // restore_login_defaults restores all 4 login fields, resets mutator count, and clears uncertainty.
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
    assert_eq!(env.database_change_count(), prev_count.wrapping_add(1));
    assert!(env.is_known_in_database("master"));

    // abort_batch_mutation decrements active_env_mutators, marks uncertain, and bumps count.
    env.begin_batch_mutation();
    let before_abort = env.database_change_count();
    env.abort_batch_mutation();
    assert_eq!(env.active_env_mutators(), 0);
    assert!(env.is_uncertain());
    assert_eq!(env.database_change_count(), before_abort.wrapping_add(1));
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
    // and an ungrown transport (`push`) before caching, then verify reuse clears
    // all per-request state through BOTH cache admission paths.
    let grown = mux.open_session().unwrap();
    let grown_sid = grown.sid();
    retrieve_fast(&mut server, &grown, 1, 64).await;
    let mut client = build_smp_client(grown);
    let client_hook_hits = seed_session_state(
        client
            .transport
            .as_network_mut()
            .expect("SMP client transport"),
    );
    assert!(cache.push_clean_client(client).is_none());

    let mut ungrown =
        NetworkTransport::from_smp_session(mux.open_session().unwrap(), &test_template());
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

trait HeaderExt {
    fn flags_and_sid(&self) -> (SmpFlags, u16);
}

impl HeaderExt for SmpHeader {
    fn flags_and_sid(&self) -> (SmpFlags, u16) {
        (self.flags, self.sid)
    }
}
