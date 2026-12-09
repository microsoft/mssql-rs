// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Ownership of a connection's single TDS client.
//!
//! An operation checks the client out as a [`WireLease`], does its I/O
//! without holding the DBC mutex, and hands the lease back. The owner is
//! recorded in the same critical section as the checkout, so a concurrent
//! claim always sees the connection as busy, never as missing its client
//! (AB#49225). A statement can keep the wire reserved between calls while its
//! results are pending on it.

use std::collections::HashMap;
use std::ffi::c_void;
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::{Deref, DerefMut};

use mssql_tds::connection::tds_client::{MarsHandle, MarsSessionLease, TdsClient};
use tracing::warn;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireOwner {
    Statement(*mut c_void),
    /// A connection-scoped operation (commit, `USE`, ...).
    Connection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimPolicy {
    /// The wire must be unreserved.
    IdleOnly,
    /// The wire may also be reserved by the claimant itself.
    IdleOrOwn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaimError {
    /// Reserved by, or checked out to, another owner or another call of the
    /// same one.
    Busy(WireOwner),
    /// No client is installed.
    NoClient,
    /// MARS session checkout requires async admission (in-flight reset wait,
    /// idle session recovery, or uncertain-env resync); caller must drop the
    /// DBC lock, acquire via [`MarsHandle::acquire_session`], and register.
    NeedsAsyncMars,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeaseReturn {
    Release,
    /// The statement still has results pending. Treated as `Release` for a
    /// connection-scoped owner.
    KeepReservation,
}

#[derive(Debug)]
enum MarsStmtSlot {
    Reserved(MarsSessionLease),
    Leased(u64),
}

/// Hashes `HSTMT` addresses for [`ConnectionWire::mars_stmts`]. They are this
/// driver's own allocations, never keys a caller chooses, so `RandomState`'s
/// SipHash defends against nothing here, while every MARS fetch and
/// `SQLGetData` call hashes on claim and again on restore.
#[derive(Default)]
struct HandleHasher(u64);

impl Hasher for HandleHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_usize(usize::from(byte) ^ self.0 as usize);
        }
    }

    fn write_usize(&mut self, value: usize) {
        // Fibonacci hashing. Folding the high half down keeps the bucket index,
        // taken from the low bits, from collapsing on aligned addresses.
        let mixed = (value as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = mixed ^ (mixed >> 32);
    }
}

type MarsStmtMap = HashMap<*mut c_void, MarsStmtSlot, BuildHasherDefault<HandleHasher>>;

/// Invariants:
/// - Non-MARS: the single `client` is parked exactly when no lease is out; a
///   lease always has an owner; a connection-scoped owner never outlives its lease.
/// - MARS: `client` stays parked as the primary connection owner (except during
///   quiescent `claim_for_reset`); each statement has an independent slot in
///   `mars_stmts` so multiple `HSTMT`s run concurrently without cross-statement
///   `Busy` contention.
#[derive(Debug, Default)]
pub(crate) struct ConnectionWire {
    // Allocate once per connection, not a large client move on every rowset.
    client: Option<Box<TdsClient>>,
    /// Cached `self.client.as_deref().is_some_and(TdsClient::is_mars_enabled)`
    /// to avoid chasing `Box<TdsClient>` on every non-MARS claim/restore.
    mars_enabled: bool,
    owner: Option<WireOwner>,
    lease: Option<u64>,
    next_lease_id: u64,
    mars_stmts: MarsStmtMap,
    mars_conn_leases: Vec<u64>,
}

impl ConnectionWire {
    pub(crate) fn install(&mut self, client: TdsClient) {
        debug_assert!(
            self.client.is_none() && self.lease.is_none(),
            "installing a client over a live session"
        );
        self.mars_enabled = client.is_mars_enabled();
        self.client = Some(Box::new(client));
        self.owner = None;
        self.lease = None;
        self.mars_stmts.clear();
        self.mars_conn_leases.clear();
    }

    /// Any lease still out becomes stale.
    pub(crate) fn uninstall(&mut self) -> Option<TdsClient> {
        self.mars_enabled = false;
        self.owner = None;
        self.lease = None;
        self.mars_stmts.clear();
        self.mars_conn_leases.clear();
        self.client.take().map(|client| *client)
    }

    /// The parked client; `None` while a non-MARS (or reset) lease is out.
    pub(crate) fn client(&self) -> Option<&TdsClient> {
        self.client.as_deref()
    }

    #[inline]
    pub(crate) fn is_mars(&self) -> bool {
        debug_assert_eq!(
            self.mars_enabled,
            self.client
                .as_deref()
                .is_some_and(TdsClient::is_mars_enabled)
        );
        self.mars_enabled
    }

    pub(crate) fn mars_handle(&self) -> Option<MarsHandle> {
        self.client.as_deref().and_then(TdsClient::mars_handle)
    }

    #[inline]
    pub(crate) fn statement_owner(&self) -> Option<*mut c_void> {
        if self.is_mars() {
            return self.mars_stmts.keys().next().copied();
        }
        match self.owner {
            Some(WireOwner::Statement(handle)) => Some(handle),
            _ => None,
        }
    }

    /// Returns `true` if `statement` currently owns a reserved or leased session.
    #[inline]
    pub(crate) fn owns_statement(&self, statement: *mut c_void) -> bool {
        if self.is_mars() {
            self.mars_stmts.contains_key(&statement)
        } else {
            self.owner == Some(WireOwner::Statement(statement))
        }
    }

    /// No-op while a lease is out: its return decides the reservation.
    pub(crate) fn release_reservation(&mut self, statement: *mut c_void) {
        if self.is_mars() {
            if matches!(
                self.mars_stmts.get(&statement),
                Some(MarsStmtSlot::Reserved(_))
            ) {
                self.mars_stmts.remove(&statement);
            }
            return;
        }
        if self.lease.is_none() && self.owner == Some(WireOwner::Statement(statement)) {
            self.owner = None;
        }
    }

    fn check(&self, owner: WireOwner, policy: ClaimPolicy) -> Result<(), ClaimError> {
        if self.lease.is_some() {
            return Err(ClaimError::Busy(self.owner.unwrap_or(owner)));
        }
        match self.owner {
            Some(current) if !(policy == ClaimPolicy::IdleOrOwn && current == owner) => {
                Err(ClaimError::Busy(current))
            }
            _ if self.client.is_none() => Err(ClaimError::NoClient),
            _ => Ok(()),
        }
    }

    pub(crate) fn claim(
        &mut self,
        owner: WireOwner,
        policy: ClaimPolicy,
    ) -> Result<WireLease, ClaimError> {
        if self.is_mars() {
            if self.lease.is_some() {
                return Err(ClaimError::Busy(self.owner.unwrap_or(owner)));
            }
            return match owner {
                WireOwner::Statement(stmt) => match self.mars_stmts.get_mut(&stmt) {
                    Some(MarsStmtSlot::Leased(_)) => Err(ClaimError::Busy(owner)),
                    Some(slot) => {
                        if policy == ClaimPolicy::IdleOnly {
                            return Err(ClaimError::Busy(owner));
                        }
                        self.next_lease_id = self.next_lease_id.wrapping_add(1).max(1);
                        let id = self.next_lease_id;
                        let MarsStmtSlot::Reserved(session) =
                            std::mem::replace(slot, MarsStmtSlot::Leased(id))
                        else {
                            return Err(ClaimError::NoClient);
                        };
                        Ok(WireLease {
                            client: LeaseClient::Mars(session),
                            owner_ptr: WireLease::encode_owner(owner),
                            id,
                        })
                    }
                    None => {
                        let Some(handle) = self.mars_handle() else {
                            return Err(ClaimError::NoClient);
                        };
                        match handle.try_acquire_session_now() {
                            Ok(Some(session)) => {
                                self.next_lease_id = self.next_lease_id.wrapping_add(1).max(1);
                                let id = self.next_lease_id;
                                self.mars_stmts.insert(stmt, MarsStmtSlot::Leased(id));
                                Ok(WireLease {
                                    client: LeaseClient::Mars(session),
                                    owner_ptr: WireLease::encode_owner(owner),
                                    id,
                                })
                            }
                            Ok(None) => Err(ClaimError::NeedsAsyncMars),
                            Err(_) => Err(ClaimError::NoClient),
                        }
                    }
                },
                WireOwner::Connection => {
                    let Some(handle) = self.mars_handle() else {
                        return Err(ClaimError::NoClient);
                    };
                    match handle.try_acquire_session_now() {
                        Ok(Some(session)) => {
                            self.next_lease_id = self.next_lease_id.wrapping_add(1).max(1);
                            let id = self.next_lease_id;
                            self.mars_conn_leases.push(id);
                            Ok(WireLease {
                                client: LeaseClient::Mars(session),
                                owner_ptr: WireLease::encode_owner(owner),
                                id,
                            })
                        }
                        Ok(None) => Err(ClaimError::NeedsAsyncMars),
                        Err(_) => Err(ClaimError::NoClient),
                    }
                }
            };
        }

        self.check(owner, policy)?;
        let client = self.client.take().ok_or(ClaimError::NoClient)?;
        self.next_lease_id = self.next_lease_id.wrapping_add(1).max(1);
        self.owner = Some(owner);
        self.lease = Some(self.next_lease_id);
        Ok(WireLease {
            client: LeaseClient::Direct(client),
            owner_ptr: WireLease::encode_owner(owner),
            id: self.next_lease_id,
        })
    }

    /// Registers a [`MarsSessionLease`] acquired off-lock via
    /// [`MarsHandle::acquire_session`] after `claim()` returned `NeedsAsyncMars`.
    ///
    /// The caller waited without the DBC lock, so a disconnect and reconnect
    /// may have installed another MARS connection meanwhile. A session from
    /// the replaced connection is refused here, at the one registration point,
    /// rather than trusting every caller to check; dropping it settles it on
    /// the connection that issued it.
    pub(crate) fn register_async_mars_lease(
        &mut self,
        owner: WireOwner,
        session: MarsSessionLease,
    ) -> Result<WireLease, ClaimError> {
        if !self.is_mars()
            || !self
                .mars_handle()
                .is_some_and(|current| session.is_from(&current))
        {
            return Err(ClaimError::NoClient);
        }
        if self.lease.is_some() {
            return Err(ClaimError::Busy(self.owner.unwrap_or(owner)));
        }
        self.next_lease_id = self.next_lease_id.wrapping_add(1).max(1);
        let id = self.next_lease_id;
        match owner {
            WireOwner::Statement(stmt) => {
                if self.mars_stmts.contains_key(&stmt) {
                    return Err(ClaimError::Busy(owner));
                }
                self.mars_stmts.insert(stmt, MarsStmtSlot::Leased(id));
            }
            WireOwner::Connection => {
                self.mars_conn_leases.push(id);
            }
        }
        Ok(WireLease {
            client: LeaseClient::Mars(session),
            owner_ptr: WireLease::encode_owner(owner),
            id,
        })
    }

    /// Claims a connection-scoped lease exclusively: no statement or other
    /// connection lease may run concurrently until this lease is restored.
    ///
    /// Used by transaction-mode and transaction-ending operations whose
    /// work-state decisions and `DbcState` publications must exclude
    /// overlapping statements even under MARS; catalog and metadata lookups
    /// keep the shared `claim(WireOwner::Connection, ClaimPolicy::IdleOnly)`
    /// path.
    pub(crate) fn claim_exclusive_connection(&mut self) -> Result<WireLease, ClaimError> {
        if self.is_mars() {
            if self.lease.is_some() {
                return Err(ClaimError::Busy(
                    self.owner.unwrap_or(WireOwner::Connection),
                ));
            }
            if let Some(&stmt) = self.mars_stmts.keys().next() {
                return Err(ClaimError::Busy(WireOwner::Statement(stmt)));
            }
            if !self.mars_conn_leases.is_empty() {
                return Err(ClaimError::Busy(WireOwner::Connection));
            }
            let Some(handle) = self.mars_handle() else {
                return Err(ClaimError::NoClient);
            };
            return match handle.try_acquire_session_now() {
                Ok(Some(session)) => {
                    self.next_lease_id = self.next_lease_id.wrapping_add(1).max(1);
                    let id = self.next_lease_id;
                    self.owner = Some(WireOwner::Connection);
                    self.lease = Some(id);
                    Ok(WireLease {
                        client: LeaseClient::Mars(session),
                        owner_ptr: WireLease::encode_owner(WireOwner::Connection),
                        id,
                    })
                }
                Ok(None) => Err(ClaimError::NeedsAsyncMars),
                Err(_) => Err(ClaimError::NoClient),
            };
        }
        self.claim(WireOwner::Connection, ClaimPolicy::IdleOnly)
    }

    /// Registers a [`MarsSessionLease`] acquired off-lock for
    /// [`claim_exclusive_connection`](Self::claim_exclusive_connection),
    /// re-checking that no statement or other connection lease arrived while
    /// waiting.
    pub(crate) fn register_async_mars_lease_exclusive(
        &mut self,
        session: MarsSessionLease,
    ) -> Result<WireLease, ClaimError> {
        if !self.is_mars()
            || !self
                .mars_handle()
                .is_some_and(|current| session.is_from(&current))
        {
            return Err(ClaimError::NoClient);
        }
        if self.lease.is_some() {
            return Err(ClaimError::Busy(
                self.owner.unwrap_or(WireOwner::Connection),
            ));
        }
        if let Some(&stmt) = self.mars_stmts.keys().next() {
            return Err(ClaimError::Busy(WireOwner::Statement(stmt)));
        }
        if !self.mars_conn_leases.is_empty() {
            return Err(ClaimError::Busy(WireOwner::Connection));
        }
        self.next_lease_id = self.next_lease_id.wrapping_add(1).max(1);
        let id = self.next_lease_id;
        self.owner = Some(WireOwner::Connection);
        self.lease = Some(id);
        Ok(WireLease {
            client: LeaseClient::Mars(session),
            owner_ptr: WireLease::encode_owner(WireOwner::Connection),
            id,
        })
    }

    /// Claims the primary `TdsClient` exclusively for `SQL_ATTR_RESET_CONNECTION`.
    /// Under MARS, verifies no statement or connection sessions remain checked out
    /// or reserved before handing out the primary `TdsClient`, so the only MARS
    /// work left is a dropped session settling in the background, which the
    /// reset waits for.
    pub(crate) fn claim_for_reset(&mut self) -> Result<WireLease, ClaimError> {
        if self.is_mars() {
            if let Some(&stmt) = self.mars_stmts.keys().next() {
                return Err(ClaimError::Busy(WireOwner::Statement(stmt)));
            }
            if !self.mars_conn_leases.is_empty() || self.lease.is_some() {
                return Err(ClaimError::Busy(WireOwner::Connection));
            }
        }
        self.check(WireOwner::Connection, ClaimPolicy::IdleOnly)?;
        let client = self.client.take().ok_or(ClaimError::NoClient)?;
        self.mars_enabled = false;
        self.next_lease_id = self.next_lease_id.wrapping_add(1).max(1);
        self.owner = Some(WireOwner::Connection);
        self.lease = Some(self.next_lease_id);
        Ok(WireLease {
            client: LeaseClient::Direct(client),
            owner_ptr: WireLease::encode_owner(WireOwner::Connection),
            id: self.next_lease_id,
        })
    }

    /// The parked client for a read that completes under the DBC mutex.
    /// Reserves nothing.
    pub(crate) fn parked_client_mut(
        &mut self,
        owner: WireOwner,
        policy: ClaimPolicy,
    ) -> Result<&mut TdsClient, ClaimError> {
        if self.is_mars() {
            if self.lease.is_some() {
                return Err(ClaimError::Busy(self.owner.unwrap_or(owner)));
            }
            return match owner {
                WireOwner::Statement(stmt) => match self.mars_stmts.get_mut(&stmt) {
                    Some(MarsStmtSlot::Reserved(session)) => {
                        if policy == ClaimPolicy::IdleOnly {
                            Err(ClaimError::Busy(owner))
                        } else {
                            Ok(&mut *session)
                        }
                    }
                    Some(MarsStmtSlot::Leased(_)) => Err(ClaimError::Busy(owner)),
                    None => Err(ClaimError::NoClient),
                },
                WireOwner::Connection => self.client.as_deref_mut().ok_or(ClaimError::NoClient),
            };
        }
        self.check(owner, policy)?;
        self.client.as_deref_mut().ok_or(ClaimError::NoClient)
    }

    /// Whether `lease` is the one this wire has out, so its session is still
    /// this connection's.
    pub(crate) fn is_current(&self, lease: &WireLease) -> bool {
        self.lease == Some(lease.id)
    }

    /// Only after `parked_client_mut` succeeded for `statement` under the same
    /// lock.
    pub(crate) fn reserve(&mut self, statement: *mut c_void) {
        if self.is_mars() {
            // Reserved MARS statement slot already exists in `mars_stmts`.
            return;
        }
        let owner = WireOwner::Statement(statement);
        debug_assert!(self.check(owner, ClaimPolicy::IdleOrOwn).is_ok());
        self.owner = Some(owner);
    }

    /// Returns `false`, closing the lease's client, if the lease's session has
    /// been torn down since it was issued.
    pub(crate) fn restore(&mut self, lease: WireLease, how: LeaseReturn) -> bool {
        let (client, owner, id) = lease.into_parts();
        match client {
            LeaseClient::Mars(mut session) => {
                session.sync_post_token_state();
                match owner {
                    WireOwner::Statement(stmt) => {
                        let Some(slot) = self
                            .mars_stmts
                            .get_mut(&stmt)
                            .filter(|slot| matches!(slot, MarsStmtSlot::Leased(cur) if *cur == id))
                        else {
                            warn!(?owner, "stale MARS wire lease returned; releasing session");
                            session.release();
                            return false;
                        };
                        if how == LeaseReturn::KeepReservation {
                            *slot = MarsStmtSlot::Reserved(session);
                        } else {
                            self.mars_stmts.remove(&stmt);
                            session.release();
                        }
                        true
                    }
                    WireOwner::Connection => {
                        if self.lease == Some(id) {
                            debug_assert_eq!(self.owner, Some(WireOwner::Connection));
                            self.lease = None;
                            self.owner = None;
                            session.release();
                            return true;
                        }
                        let Some(pos) = self.mars_conn_leases.iter().position(|&cur| cur == id)
                        else {
                            warn!(
                                ?owner,
                                "stale MARS connection lease returned; releasing session"
                            );
                            session.release();
                            return false;
                        };
                        self.mars_conn_leases.swap_remove(pos);
                        session.release();
                        true
                    }
                }
            }
            LeaseClient::Direct(client) => {
                if self.lease != Some(id) {
                    warn!(?owner, "stale wire lease returned; closing its client");
                    return false;
                }
                debug_assert_eq!(self.owner, Some(owner));
                self.lease = None;
                self.mars_enabled = client.is_mars_enabled();
                self.client = Some(client);
                self.owner = match (how, owner) {
                    (LeaseReturn::KeepReservation, WireOwner::Statement(_)) => Some(owner),
                    _ => None,
                };
                true
            }
        }
    }
}

/// Fixture hooks that bypass the invariants.
#[cfg(test)]
impl ConnectionWire {
    pub(crate) fn is_leased_to(&self, owner: WireOwner) -> bool {
        if self.is_mars() {
            return match owner {
                WireOwner::Statement(stmt) => {
                    matches!(self.mars_stmts.get(&stmt), Some(MarsStmtSlot::Leased(_)))
                }
                WireOwner::Connection => !self.mars_conn_leases.is_empty() || self.lease.is_some(),
            };
        }
        self.lease.is_some() && self.owner == Some(owner)
    }

    pub(crate) fn owner(&self) -> Option<WireOwner> {
        self.owner
    }

    pub(crate) fn is_checked_out(&self) -> bool {
        self.lease.is_some()
            || !self.mars_conn_leases.is_empty()
            || self
                .mars_stmts
                .values()
                .any(|slot| matches!(slot, MarsStmtSlot::Leased(_)))
    }

    pub(crate) fn put_client_for_test(&mut self, client: TdsClient) {
        self.mars_enabled = client.is_mars_enabled();
        self.client = Some(Box::new(client));
        self.lease = None;
        self.mars_stmts.clear();
        self.mars_conn_leases.clear();
    }

    pub(crate) fn clear_client_for_test(&mut self) -> Option<TdsClient> {
        self.mars_enabled = false;
        self.mars_stmts.clear();
        self.mars_conn_leases.clear();
        self.client.take().map(|client| *client)
    }

    pub(crate) fn set_owner_for_test(&mut self, statement: Option<*mut c_void>) {
        self.owner = statement.map(WireOwner::Statement);
    }

    pub(crate) fn client_mut_for_test(&mut self) -> Option<&mut TdsClient> {
        self.client.as_deref_mut()
    }

    pub(crate) fn take_lease_for_test(&mut self, statement: *mut c_void) -> WireLease {
        self.owner = None;
        self.claim(WireOwner::Statement(statement), ClaimPolicy::IdleOnly)
            .expect("the fixture installed a client")
    }
}

#[derive(Debug)]
enum LeaseClient {
    Direct(Box<TdsClient>),
    Mars(MarsSessionLease),
}

/// A checked-out client, returned with [`ConnectionWire::restore`].
///
/// Dropping it instead closes the client and leaves the wire reserved until
/// `SQLDisconnect`; nothing can return it on drop, because `SQLDisconnect`
/// frees statements, and the leases parked on them, while holding the DBC lock.
#[derive(Debug)]
#[must_use = "a wire lease must be returned to its connection"]
pub(crate) struct WireLease {
    client: LeaseClient,
    /// `null_mut()` encodes `WireOwner::Connection`; non-null encodes `WireOwner::Statement(ptr)`.
    /// Keeps `size_of::<WireLease>() == 32` even with `LeaseClient` carrying `Direct | Mars`.
    owner_ptr: *mut c_void,
    id: u64,
}

impl WireLease {
    fn encode_owner(owner: WireOwner) -> *mut c_void {
        match owner {
            WireOwner::Connection => std::ptr::null_mut(),
            WireOwner::Statement(ptr) => ptr,
        }
    }

    pub(crate) fn owner(&self) -> WireOwner {
        if self.owner_ptr.is_null() {
            WireOwner::Connection
        } else {
            WireOwner::Statement(self.owner_ptr)
        }
    }

    fn into_parts(self) -> (LeaseClient, WireOwner, u64) {
        let owner = self.owner();
        (self.client, owner, self.id)
    }

    /// Belongs to no wire; returning it anywhere is stale.
    #[cfg(test)]
    pub(crate) fn detached_for_test(client: TdsClient, statement: *mut c_void) -> Self {
        Self {
            client: LeaseClient::Direct(Box::new(client)),
            owner_ptr: Self::encode_owner(WireOwner::Statement(statement)),
            id: 0,
        }
    }
}

impl Deref for WireLease {
    type Target = TdsClient;

    fn deref(&self) -> &TdsClient {
        match &self.client {
            LeaseClient::Direct(client) => client,
            LeaseClient::Mars(session) => session,
        }
    }
}

impl DerefMut for WireLease {
    fn deref_mut(&mut self) -> &mut TdsClient {
        match &mut self.client {
            LeaseClient::Direct(client) => client,
            LeaseClient::Mars(session) => session,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use mssql_tds::test_client_support::tds_client_from_tokens;

    use super::*;

    const STMT_A: *mut c_void = std::ptr::without_provenance_mut(1);
    const STMT_B: *mut c_void = std::ptr::without_provenance_mut(2);
    const COMMIT: WireOwner = WireOwner::Connection;

    fn connected_wire() -> ConnectionWire {
        let mut wire = ConnectionWire::default();
        wire.install(tds_client_from_tokens(Vec::new()));
        wire
    }

    /// Statement handles are aligned allocations, but the map takes its bucket
    /// index from the hash's low bits: those must still spread, or every MARS
    /// claim and restore would walk one chain. 1,024 keys hashed at random
    /// into 1,024 buckets fill about 647 of them.
    #[test]
    fn handle_hashes_spread_aligned_addresses() {
        use std::hash::Hash;
        let buckets: HashSet<u64> = (1..=1024_usize)
            .map(|index| {
                let mut hasher = HandleHasher::default();
                std::ptr::without_provenance_mut::<c_void>(index * 256).hash(&mut hasher);
                hasher.finish() & 1023
            })
            .collect();
        assert!(buckets.len() > 600, "{} of 1024 buckets", buckets.len());
    }

    #[test]
    fn leasing_keeps_the_client_allocation_in_place() {
        assert!(size_of::<WireLease>() <= 32);
        let mut wire = connected_wire();
        let address = std::ptr::from_ref(wire.client().unwrap());
        for _ in 0..3 {
            let lease = wire
                .claim(WireOwner::Statement(STMT_A), ClaimPolicy::IdleOrOwn)
                .unwrap();
            assert_eq!(std::ptr::from_ref::<TdsClient>(&lease), address);
            assert!(wire.restore(lease, LeaseReturn::KeepReservation));
            assert_eq!(std::ptr::from_ref(wire.client().unwrap()), address);
        }
    }

    #[test]
    fn claim_reserves_and_checks_out_together() {
        let mut wire = connected_wire();
        let lease = wire
            .claim(WireOwner::Statement(STMT_A), ClaimPolicy::IdleOrOwn)
            .unwrap();
        assert!(wire.is_checked_out());
        assert!(wire.client().is_none());
        assert_eq!(wire.statement_owner(), Some(STMT_A));
        assert!(wire.restore(lease, LeaseReturn::Release));
        assert_eq!(wire.owner(), None);
        assert!(wire.client().is_some());
    }

    #[test]
    fn checked_out_wire_is_busy_for_every_claimant() {
        for holder in [WireOwner::Statement(STMT_A), COMMIT] {
            let mut wire = connected_wire();
            let lease = wire.claim(holder, ClaimPolicy::IdleOnly).unwrap();
            for claimant in [WireOwner::Statement(STMT_B), COMMIT, holder] {
                for policy in [ClaimPolicy::IdleOnly, ClaimPolicy::IdleOrOwn] {
                    let busy = Err(ClaimError::Busy(holder));
                    assert_eq!(wire.claim(claimant, policy).map(|_| ()), busy);
                    assert_eq!(wire.parked_client_mut(claimant, policy).map(|_| ()), busy);
                }
            }
            assert!(wire.restore(lease, LeaseReturn::Release));
        }
    }

    #[test]
    fn kept_reservation_admits_only_its_owner_resuming() {
        let mut wire = connected_wire();
        let owner = WireOwner::Statement(STMT_A);
        let lease = wire.claim(owner, ClaimPolicy::IdleOrOwn).unwrap();
        assert!(wire.restore(lease, LeaseReturn::KeepReservation));
        assert!(!wire.is_checked_out());
        assert!(wire.client().is_some());
        assert_eq!(wire.statement_owner(), Some(STMT_A));

        let busy = Err(ClaimError::Busy(owner));
        let b = WireOwner::Statement(STMT_B);
        assert_eq!(wire.claim(b, ClaimPolicy::IdleOrOwn).map(|_| ()), busy);
        assert_eq!(wire.claim(COMMIT, ClaimPolicy::IdleOnly).map(|_| ()), busy);
        assert_eq!(wire.claim(owner, ClaimPolicy::IdleOnly).map(|_| ()), busy);

        let lease = wire.claim(owner, ClaimPolicy::IdleOrOwn).unwrap();
        assert!(wire.restore(lease, LeaseReturn::Release));
        assert_eq!(wire.owner(), None);
    }

    #[test]
    fn connection_owner_never_keeps_the_wire() {
        let mut wire = connected_wire();
        let lease = wire.claim(COMMIT, ClaimPolicy::IdleOnly).unwrap();
        assert!(wire.restore(lease, LeaseReturn::KeepReservation));
        assert_eq!(wire.owner(), None);
    }

    #[test]
    fn only_the_reserving_statement_releases_an_idle_reservation() {
        let mut wire = connected_wire();
        let owner = WireOwner::Statement(STMT_A);
        let lease = wire.claim(owner, ClaimPolicy::IdleOrOwn).unwrap();
        assert!(wire.is_leased_to(owner));
        wire.release_reservation(STMT_A);
        assert_eq!(wire.owner(), Some(owner));

        assert!(wire.restore(lease, LeaseReturn::KeepReservation));
        assert!(!wire.is_leased_to(owner));
        wire.release_reservation(STMT_B);
        assert_eq!(wire.owner(), Some(owner));
        wire.release_reservation(STMT_A);
        assert_eq!(wire.owner(), None);
    }

    #[test]
    fn parked_read_reserves_only_when_asked() {
        let mut wire = connected_wire();
        let owner = WireOwner::Statement(STMT_A);
        assert!(
            wire.parked_client_mut(owner, ClaimPolicy::IdleOrOwn)
                .is_ok()
        );
        assert_eq!(wire.owner(), None);

        wire.reserve(STMT_A);
        assert_eq!(wire.statement_owner(), Some(STMT_A));
        assert!(!wire.is_checked_out());
        assert!(
            wire.parked_client_mut(owner, ClaimPolicy::IdleOrOwn)
                .is_ok()
        );
        assert_eq!(
            wire.parked_client_mut(WireOwner::Statement(STMT_B), ClaimPolicy::IdleOrOwn)
                .map(|_| ()),
            Err(ClaimError::Busy(owner))
        );
    }

    #[test]
    fn missing_client_is_the_only_no_client_error() {
        let mut wire = ConnectionWire::default();
        let owner = WireOwner::Statement(STMT_A);
        assert_eq!(
            wire.claim(owner, ClaimPolicy::IdleOrOwn).map(|_| ()),
            Err(ClaimError::NoClient)
        );
        assert_eq!(wire.owner(), None);
    }

    #[test]
    fn stale_lease_does_not_replace_the_new_session() {
        let mut wire = connected_wire();
        let stale = wire
            .claim(WireOwner::Statement(STMT_A), ClaimPolicy::IdleOrOwn)
            .unwrap();
        assert!(wire.uninstall().is_none());
        wire.install(tds_client_from_tokens(Vec::new()));
        let current = wire
            .claim(WireOwner::Statement(STMT_B), ClaimPolicy::IdleOrOwn)
            .unwrap();

        assert!(!wire.restore(stale, LeaseReturn::Release));
        assert!(wire.is_checked_out());
        assert_eq!(wire.statement_owner(), Some(STMT_B));
        assert!(wire.restore(current, LeaseReturn::Release));
    }

    #[test]
    fn stale_lease_after_plain_disconnect_is_closed() {
        let mut wire = connected_wire();
        let stale = wire.claim(COMMIT, ClaimPolicy::IdleOnly).unwrap();
        assert!(wire.uninstall().is_none());
        assert!(!wire.restore(stale, LeaseReturn::Release));
        assert!(wire.client().is_none());
        assert_eq!(wire.owner(), None);
    }

    #[test]
    fn mars_cache_tracks_claim_for_reset_restore_and_uninstall() {
        use crate::api::odbc_types::SQL_SUCCESS;
        use crate::handles::{DbcHandle, handle_from_raw};
        use crate::test_support::{MockServer, TestHandles, connect_to_mock_with};

        let server = MockServer::start();
        let h = TestHandles::with_env_dbc_stmt();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mars = dbc.inner.lock().unwrap().wire.mars_handle().expect("MARS");
        let async_session = dbc
            .runtime
            .block_on(mars.acquire_session(true, None, None))
            .unwrap();

        let mut state = dbc.inner.lock().unwrap();
        assert!(state.wire.is_mars());

        // Checking out the primary client for reset clears the parked client
        // and must make `is_mars()` report false until restored, matching the
        // pre-cache behavior for a racing `register_async_mars_lease`.
        let reset_lease = state.wire.claim_for_reset().unwrap();
        assert!(!state.wire.is_mars());
        assert!(matches!(
            state
                .wire
                .register_async_mars_lease(WireOwner::Statement(h.stmt), async_session),
            Err(ClaimError::NoClient)
        ));

        assert!(state.wire.restore(reset_lease, LeaseReturn::Release));
        assert!(state.wire.is_mars());

        let _ = state.wire.uninstall();
        assert!(!state.wire.is_mars());
    }

    /// The async claim paths wait for MARS admission with the DBC lock
    /// released, so a disconnect and reconnect can install a new MARS
    /// connection before the session is registered. The session must be
    /// refused for every owner kind, leaving the new connection's bookkeeping
    /// untouched, while a session from the current connection still registers.
    #[test]
    fn session_from_a_replaced_mars_connection_is_not_registered() {
        use crate::api::SQLDisconnect;
        use crate::api::odbc_types::SQL_SUCCESS;
        use crate::handles::{DbcHandle, handle_from_raw};
        use crate::test_support::{MockServer, TestHandles, connect_to_mock_with};

        let server = MockServer::start();
        let h = TestHandles::with_env_dbc();
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let connect = || {
            assert_eq!(
                connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
                SQL_SUCCESS
            );
            dbc.inner.lock().unwrap().wire.mars_handle().expect("MARS")
        };
        let acquire = |handle: &MarsHandle| {
            dbc.runtime
                .block_on(handle.acquire_session(true, None, None))
                .unwrap()
        };

        let replaced = connect();
        let stale_stmt = acquire(&replaced);
        let stale_conn = acquire(&replaced);
        assert_eq!(unsafe { SQLDisconnect(h.dbc) }, SQL_SUCCESS);
        let current = connect();
        assert!(stale_stmt.is_from(&replaced) && !stale_stmt.is_from(&current));

        let mut state = dbc.inner.lock().unwrap();
        for (owner, session) in [
            (WireOwner::Statement(STMT_A), stale_stmt),
            (COMMIT, stale_conn),
        ] {
            assert!(matches!(
                state.wire.register_async_mars_lease(owner, session),
                Err(ClaimError::NoClient)
            ));
        }
        assert!(state.wire.mars_stmts.is_empty());
        assert!(state.wire.mars_conn_leases.is_empty());
        assert!(!state.wire.is_checked_out());
        drop(state);

        let fresh = acquire(&current);
        let mut state = dbc.inner.lock().unwrap();
        let lease = state
            .wire
            .register_async_mars_lease(WireOwner::Statement(STMT_A), fresh)
            .unwrap();
        assert_eq!(state.wire.statement_owner(), Some(STMT_A));
        assert!(state.wire.restore(lease, LeaseReturn::Release));
    }

    /// Multiple concurrent MARS connection leases (`WireOwner::Connection`)
    /// track cleanly without hashing, release in any order, and block reset
    /// until the last one returns.
    #[test]
    fn mars_connection_leases_release_out_of_order_and_keep_wire_lease_compact() {
        use crate::api::odbc_types::SQL_SUCCESS;
        use crate::handles::{DbcHandle, handle_from_raw};
        use crate::test_support::{MockServer, TestHandles, connect_to_mock_with};

        assert!(size_of::<WireLease>() <= 32);

        let server = MockServer::start();
        let h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mut state = dbc.inner.lock().unwrap();

        let first = state.wire.claim(COMMIT, ClaimPolicy::IdleOnly).unwrap();
        let second = state.wire.claim(COMMIT, ClaimPolicy::IdleOnly).unwrap();
        assert_eq!(state.wire.mars_conn_leases.len(), 2);
        assert!(matches!(
            state.wire.claim_for_reset(),
            Err(ClaimError::Busy(WireOwner::Connection))
        ));

        assert!(state.wire.restore(first, LeaseReturn::Release));
        assert_eq!(state.wire.mars_conn_leases.len(), 1);
        assert!(matches!(
            state.wire.claim_for_reset(),
            Err(ClaimError::Busy(WireOwner::Connection))
        ));

        assert!(state.wire.restore(second, LeaseReturn::Release));
        assert!(state.wire.mars_conn_leases.is_empty());
        let reset = state.wire.claim_for_reset().unwrap();
        assert!(state.wire.restore(reset, LeaseReturn::Release));
    }

    /// An exclusive MARS connection lease blocks statement claims, async
    /// statement registrations, shared connection leases, and resets until it
    /// is restored; conversely it refuses to start while any statement slot
    /// (leased or reserved) or shared connection lease is active, and rejects
    /// stale sessions from a replaced connection.
    #[test]
    fn exclusive_mars_connection_lease_fences_statements_and_shared_leases() {
        use crate::api::odbc_types::SQL_SUCCESS;
        use crate::handles::{DbcHandle, handle_from_raw};
        use crate::test_support::{MockServer, TestHandles, connect_to_mock_with};

        let server = MockServer::start();
        let h = TestHandles::with_env_dbc();
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let dbc = unsafe { handle_from_raw::<DbcHandle>(h.dbc) };
        let mars = dbc.inner.lock().unwrap().wire.mars_handle().unwrap();

        // Blocked by a leased statement slot.
        {
            let mut state = dbc.inner.lock().unwrap();
            let stmt_lease = state
                .wire
                .claim(WireOwner::Statement(STMT_A), ClaimPolicy::IdleOnly)
                .unwrap();
            assert_eq!(
                state.wire.claim_exclusive_connection().err(),
                Some(ClaimError::Busy(WireOwner::Statement(STMT_A)))
            );
            let async_session = dbc
                .runtime
                .block_on(mars.acquire_session(true, None, None))
                .unwrap();
            assert_eq!(
                state
                    .wire
                    .register_async_mars_lease_exclusive(async_session)
                    .err(),
                Some(ClaimError::Busy(WireOwner::Statement(STMT_A)))
            );
            // Also blocked by a reserved statement slot (pending rows).
            assert!(state.wire.restore(stmt_lease, LeaseReturn::KeepReservation));
            assert_eq!(
                state.wire.claim_exclusive_connection().err(),
                Some(ClaimError::Busy(WireOwner::Statement(STMT_A)))
            );
            state.wire.release_reservation(STMT_A);
        }

        // Blocked by a shared connection lease.
        {
            let mut state = dbc.inner.lock().unwrap();
            let shared = state.wire.claim(COMMIT, ClaimPolicy::IdleOnly).unwrap();
            assert_eq!(
                state.wire.claim_exclusive_connection().err(),
                Some(ClaimError::Busy(COMMIT))
            );
            let async_session = dbc
                .runtime
                .block_on(mars.acquire_session(true, None, None))
                .unwrap();
            assert_eq!(
                state
                    .wire
                    .register_async_mars_lease_exclusive(async_session)
                    .err(),
                Some(ClaimError::Busy(COMMIT))
            );
            assert!(state.wire.restore(shared, LeaseReturn::Release));
        }

        // While held, blocks statements, shared leases, another exclusive
        // claim, async registrations, parked reads, and reset; restoring
        // reopens admission.
        {
            let mut state = dbc.inner.lock().unwrap();
            let excl = state.wire.claim_exclusive_connection().unwrap();
            assert!(state.wire.is_leased_to(COMMIT));
            assert!(state.wire.is_checked_out());
            assert!(state.wire.client().is_some());
            assert_eq!(
                state
                    .wire
                    .claim(WireOwner::Statement(STMT_A), ClaimPolicy::IdleOnly)
                    .err(),
                Some(ClaimError::Busy(COMMIT))
            );
            assert_eq!(
                state.wire.claim(COMMIT, ClaimPolicy::IdleOnly).err(),
                Some(ClaimError::Busy(COMMIT))
            );
            assert_eq!(
                state.wire.claim_exclusive_connection().err(),
                Some(ClaimError::Busy(COMMIT))
            );
            assert_eq!(
                state.wire.claim_for_reset().err(),
                Some(ClaimError::Busy(COMMIT))
            );
            assert_eq!(
                state
                    .wire
                    .parked_client_mut(COMMIT, ClaimPolicy::IdleOnly)
                    .err(),
                Some(ClaimError::Busy(COMMIT))
            );
            let pending_stmt = dbc
                .runtime
                .block_on(mars.acquire_session(true, None, None))
                .unwrap();
            assert_eq!(
                state
                    .wire
                    .register_async_mars_lease(WireOwner::Statement(STMT_A), pending_stmt)
                    .err(),
                Some(ClaimError::Busy(COMMIT))
            );
            assert!(state.wire.restore(excl, LeaseReturn::Release));
            assert!(!state.wire.is_checked_out());

            // Async exclusive registration succeeds when idle and restores cleanly.
            let async_excl = dbc
                .runtime
                .block_on(mars.acquire_session(true, None, None))
                .unwrap();
            let lease = state
                .wire
                .register_async_mars_lease_exclusive(async_excl)
                .unwrap();
            assert_eq!(
                state
                    .wire
                    .claim(WireOwner::Statement(STMT_A), ClaimPolicy::IdleOnly)
                    .err(),
                Some(ClaimError::Busy(COMMIT))
            );
            assert!(state.wire.restore(lease, LeaseReturn::Release));
        }

        // Stale session from before disconnect/reconnect is refused.
        let stale = dbc
            .runtime
            .block_on(mars.acquire_session(true, None, None))
            .unwrap();
        assert_eq!(unsafe { crate::api::SQLDisconnect(h.dbc) }, SQL_SUCCESS);
        assert_eq!(
            connect_to_mock_with(&h, &server, ";MARS_Connection=Yes"),
            SQL_SUCCESS
        );
        let mut state = dbc.inner.lock().unwrap();
        assert_eq!(
            state.wire.register_async_mars_lease_exclusive(stale).err(),
            Some(ClaimError::NoClient)
        );
        let fresh_mars = state.wire.mars_handle().unwrap();
        let fresh = dbc
            .runtime
            .block_on(fresh_mars.acquire_session(true, None, None))
            .unwrap();
        let lease = state
            .wire
            .register_async_mars_lease_exclusive(fresh)
            .unwrap();
        assert!(state.wire.restore(lease, LeaseReturn::Release));
    }
}
