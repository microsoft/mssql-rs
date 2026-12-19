// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The liveness decision of the pre-send connection check, and the response
//! clock that lets it skip its socket poll.

use super::*;

/// Whether a complete server response arrived within `interval` before `now`.
/// A response is better evidence of a live connection than a socket poll,
/// which only shows the local kernel has not seen a close yet.
pub(super) fn response_is_recent(
    last_response: Option<Instant>,
    now: Instant,
    interval: Duration,
) -> bool {
    last_response.is_some_and(|at| now.saturating_duration_since(at) <= interval)
}

impl TdsClient {
    /// Whether the pre-send connection check finds the connection dead: by its
    /// cached verdict, or by a non-blocking socket poll. A cached verdict is
    /// authoritative: a session retired by a fatal ERROR token or a failed
    /// drain stays unusable however healthy its socket still looks.
    ///
    /// The poll is skipped while a complete response arrived within
    /// [`ClientContext::liveness_check_interval`], as SqlClient's
    /// `ValidateSNIConnection` does. A poll that finds the socket dead needs no
    /// caching: only a response, login or recovery restarts that window, and a
    /// dead socket delivers none, so the next check polls again.
    pub(super) fn connection_found_dead(&self) -> bool {
        self.transport.connection_known_dead()
            || (!self.liveness_poll_skipped() && self.transport.is_connection_dead())
    }

    fn liveness_poll_skipped(&self) -> bool {
        let interval = self.liveness_check_interval();
        !interval.is_zero()
            && response_is_recent(self.transport.last_response_at(), Instant::now(), interval)
    }

    fn liveness_check_interval(&self) -> Duration {
        self.recovery_context
            .client_context
            .as_ref()
            .map_or(Duration::ZERO, |ctx| ctx.liveness_check_interval)
    }

    /// Starts recording complete responses when the context sets a liveness
    /// check interval, counting from now. Called right after login and after
    /// recovery, each of which has just read a complete response. With a zero
    /// interval no clock is read per response.
    pub(super) fn start_response_clock(&mut self) {
        if !self.liveness_check_interval().is_zero() {
            self.transport.restart_response_clock(Instant::now());
        }
    }

    /// Makes the next pre-send check poll the socket, as if the liveness check
    /// interval had passed since the last complete response.
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn expire_liveness_check_for_test(&mut self) {
        let interval = self.liveness_check_interval();
        self.transport.restart_response_clock(
            Instant::now()
                .checked_sub(interval + Duration::from_millis(1))
                .expect("the monotonic clock predates the poll interval"),
        );
    }
}
