// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{
    fmt::{Debug, Display},
    sync::{Arc, PoisonError, Weak},
};

use mssql_tds::{
    connection::tds_client::{ResultSet, StatementResult, TdsClient, TdsRequest},
    core::TdsResult,
    error::Error as TdsError,
    message::{
        parameters::rpc_parameters::{RpcParameter, StatusFlags},
        transaction_management::TransactionIsolationLevel,
    },
    query::{metadata::ColumnMetadata, result::ReturnValue},
};
use napi::bindgen_prelude::{BigInt, Buffer, Either14, Null};
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard};
use tracing::instrument;

use crate::{
    binary_row_writer::BinaryRowWriter,
    datatypes::datetime::{
        NapiF64, NapiSqlDateTime, NapiSqlDateTime2, NapiSqlDateTimeOffset, NapiSqlTime,
    },
    ffidatatypes::{
        CollationMetadata, NapiDecimalParts, NapiSqlMoney, OutputParams, Parameter,
        ParameterDirection,
    },
};

/// The ordering is super important here as it defines the order in which napi will try to convert from one number
/// to another.
pub(crate) type RowDataType = Either14<
    NapiF64,               // A
    i32,                   // B
    BigInt,                // C
    bool,                  // D
    Buffer,                // E
    Null,                  // F
    NapiSqlDateTime,       // G
    u32,                   // H
    NapiSqlTime,           // I
    NapiSqlDateTime2,      // J
    NapiSqlDateTimeOffset, // K
    NapiSqlMoney,          // L
    NapiDecimalParts,      // M
    String,                // N
>;

#[napi(object)]
pub struct ChunkResult {
    pub data: Buffer,
    pub has_more: bool,
}

type MarsRequestCell = Mutex<Option<TdsRequest>>;
pub(crate) type MarsRequestSlot = Arc<MarsRequestCell>;

/// The MARS requests a connection created, which `close()` revokes. Closing
/// takes the list, and a request created after that is refused rather than
/// left running on the connection being closed.
pub(crate) struct MarsRequestRegistry(std::sync::Mutex<Option<Vec<Weak<MarsRequestCell>>>>);

impl MarsRequestRegistry {
    pub(crate) fn new() -> Self {
        Self(std::sync::Mutex::new(Some(Vec::new())))
    }

    /// `false` once `close()` took the list.
    fn register(&self, slot: &MarsRequestSlot) -> bool {
        let mut list = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(list) = list.as_mut() else {
            return false;
        };
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(slot));
        true
    }

    /// The requests still alive; none can register afterwards.
    fn close(&self) -> Vec<MarsRequestSlot> {
        let list = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        list.unwrap_or_default()
            .into_iter()
            .filter_map(|w| w.upgrade())
            .collect()
    }
}

#[napi]
pub struct Connection {
    pub(crate) tds_client: Arc<Mutex<TdsClient>>,
    pub(crate) collation: Option<CollationMetadata>,
    pub(crate) mars_enabled: bool,
    pub(crate) mars_requests: MarsRequestRegistry,
}

/// Starts the message of a command refused because a sibling's recovery of the
/// connection revoked its MARS request. `mssql-tds` revokes every request
/// created before the recovery except the one that ran it, and refuses its
/// next command before sending anything, so `lib/request.ts` runs the command
/// once more on a new request.
#[napi]
pub const MARS_REQUEST_REVOKED: &str = "MARS request revoked";

/// Concurrent MARS request handle backed by an independent `[MC-SMP]` session.
#[napi]
pub struct MarsRequest {
    inner: MarsRequestSlot,
}

impl Debug for MarsRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarsRequest").finish()
    }
}

fn convert_input_params(params: Vec<Parameter>) -> napi::Result<Vec<RpcParameter>> {
    params
        .into_iter()
        .map(|p| {
            let param_name = p.name.clone();
            let param_value = p.try_into().map_err(|e| {
                napi::Error::from_reason(format!("Parameter conversion failed: {e}"))
            })?;
            Ok(RpcParameter::new(
                Some(param_name),
                StatusFlags::NONE,
                param_value,
            ))
        })
        .collect()
}

fn convert_proc_params(params: Vec<Parameter>) -> napi::Result<Vec<RpcParameter>> {
    params
        .into_iter()
        .map(|p| {
            let options = match &p.direction {
                ParameterDirection::Input => StatusFlags::NONE,
                ParameterDirection::Output => StatusFlags::BY_REF_VALUE,
            };
            let param_name = p.name.clone();
            let param_value = p.try_into().map_err(|e| {
                napi::Error::from_reason(format!("Parameter conversion failed: {e}"))
            })?;
            Ok(RpcParameter::new(Some(param_name), options, param_value))
        })
        .collect()
}

/// The calls `Connection` and `MarsRequest` make on the connection's own client
/// or on a MARS request's session, so the two classes share one body per method.
trait RequestTarget {
    fn execute(&mut self, query: String)
    -> impl Future<Output = TdsResult<StatementResult>> + Send;
    fn execute_sp_executesql(
        &mut self,
        query: String,
        params: Vec<RpcParameter>,
    ) -> impl Future<Output = TdsResult<StatementResult>> + Send;
    fn execute_stored_procedure(
        &mut self,
        stored_proc_name: String,
        named_params: Vec<RpcParameter>,
    ) -> impl Future<Output = TdsResult<StatementResult>> + Send;
    fn advance_to_rows(&mut self) -> impl Future<Output = TdsResult<bool>> + Send;
    fn on_rows(&self) -> bool;
    fn get_metadata(&self) -> &[ColumnMetadata];
    fn next_row_into(
        &mut self,
        writer: &mut BinaryRowWriter,
    ) -> impl Future<Output = TdsResult<bool>> + Send;
    fn get_return_values(&self) -> Vec<ReturnValue>;
    fn close_query(&mut self) -> impl Future<Output = TdsResult<()>> + Send;
}

// Both receivers have these methods inherently, with the same signatures. The
// inherent methods take precedence over this trait's in the paths below, and
// `next_row_into` stays statically dispatched to the writer.
macro_rules! impl_request_target {
    ($receiver:ty) => {
        impl RequestTarget for $receiver {
            fn execute(
                &mut self,
                query: String,
            ) -> impl Future<Output = TdsResult<StatementResult>> + Send {
                <$receiver>::execute(self, query, ())
            }

            fn execute_sp_executesql(
                &mut self,
                query: String,
                params: Vec<RpcParameter>,
            ) -> impl Future<Output = TdsResult<StatementResult>> + Send {
                <$receiver>::execute_sp_executesql(self, query, params, ())
            }

            fn execute_stored_procedure(
                &mut self,
                stored_proc_name: String,
                named_params: Vec<RpcParameter>,
            ) -> impl Future<Output = TdsResult<StatementResult>> + Send {
                <$receiver>::execute_stored_procedure(
                    self,
                    stored_proc_name,
                    None,
                    Some(named_params),
                    (),
                )
            }

            fn advance_to_rows(&mut self) -> impl Future<Output = TdsResult<bool>> + Send {
                <$receiver>::advance_to_rows(self)
            }

            fn on_rows(&self) -> bool {
                <$receiver>::on_rows(self)
            }

            fn get_metadata(&self) -> &[ColumnMetadata] {
                ResultSet::get_metadata(self)
            }

            fn next_row_into(
                &mut self,
                writer: &mut BinaryRowWriter,
            ) -> impl Future<Output = TdsResult<bool>> + Send {
                <$receiver>::next_row_into(self, writer)
            }

            fn get_return_values(&self) -> Vec<ReturnValue> {
                <$receiver>::get_return_values(self)
            }

            fn close_query(&mut self) -> impl Future<Output = TdsResult<()>> + Send {
                <$receiver>::close_query(self)
            }
        }
    };
}

impl_request_target!(TdsClient);
impl_request_target!(TdsRequest);

fn reason<E: Display>(context: &'static str) -> impl FnOnce(E) -> napi::Error {
    move |e| napi::Error::from_reason(format!("{context}: {e}"))
}

/// Leaves `target` on the first row-returning result set so the next
/// `fetch_chunk` sees it, as `query_raw` does: execute stops on the first
/// statement boundary, which may be a statement without rows.
async fn position_on_rows(
    target: &mut impl RequestTarget,
    first: StatementResult,
) -> napi::Result<()> {
    if !matches!(first, StatementResult::Rows) {
        target
            .advance_to_rows()
            .await
            .map_err(reason("Failed to advance to first result set"))?;
    }
    Ok(())
}

const EXECUTE_FAILED: &str = "Failed to execute query";
const EXECUTE_WITH_PARAMS_FAILED: &str = "Failed to execute query with parameters";
const EXECUTE_PROC_FAILED: &str = "Failed to execute stored proc";

async fn execute_on(target: &mut impl RequestTarget, query: String) -> napi::Result<()> {
    let first = target
        .execute(query)
        .await
        .map_err(reason(EXECUTE_FAILED))?;
    position_on_rows(target, first).await
}

async fn execute_with_params_on(
    target: &mut impl RequestTarget,
    query: String,
    params: Vec<RpcParameter>,
) -> napi::Result<()> {
    let first = target
        .execute_sp_executesql(query, params)
        .await
        .map_err(reason(EXECUTE_WITH_PARAMS_FAILED))?;
    position_on_rows(target, first).await
}

async fn execute_proc_on(
    target: &mut impl RequestTarget,
    stored_proc_name: String,
    named_params: Vec<RpcParameter>,
) -> napi::Result<()> {
    let first = target
        .execute_stored_procedure(stored_proc_name, named_params)
        .await
        .map_err(reason(EXECUTE_PROC_FAILED))?;
    position_on_rows(target, first).await
}

/// A result set's binary buffer under construction, decoded by `decode.ts`.
struct Chunk {
    writer: BinaryRowWriter,
    col_name_indices: Vec<u32>,
    col_type_ids: Vec<u8>,
}

impl Chunk {
    fn start(metadata: &[ColumnMetadata]) -> Self {
        let mut writer = BinaryRowWriter::new(metadata.len() as u16);
        let col_names: Vec<String> = metadata.iter().map(|m| m.column_name.clone()).collect();
        let col_name_indices = writer.intern_column_names(&col_names);
        let col_type_ids = metadata.iter().map(|m| m.data_type as u8).collect();
        Self {
            writer,
            col_name_indices,
            col_type_ids,
        }
    }

    fn finish(self) -> Buffer {
        Buffer::from(
            self.writer
                .finalize(&self.col_name_indices, &self.col_type_ids, 0),
        )
    }
}

async fn query_raw_on(target: &mut impl RequestTarget, query: String) -> napi::Result<Vec<Buffer>> {
    let first = target
        .execute(query)
        .await
        .map_err(reason(EXECUTE_FAILED))?;
    raw_results_of(target, first).await
}

/// Every result set of the response `first` started, as `query_raw` returns them.
async fn raw_results_of(
    target: &mut impl RequestTarget,
    first: StatementResult,
) -> napi::Result<Vec<Buffer>> {
    let mut has_rows = matches!(first, StatementResult::Rows);
    if !has_rows {
        has_rows = target
            .advance_to_rows()
            .await
            .map_err(reason("Failed to advance to next result set"))?;
    }

    let mut buffers = Vec::new();
    while has_rows {
        let mut chunk = Chunk::start(target.get_metadata());
        while target
            .next_row_into(&mut chunk.writer)
            .await
            .map_err(reason("Failed to read row"))?
        {}
        buffers.push(chunk.finish());

        has_rows = target
            .advance_to_rows()
            .await
            .map_err(reason("Failed to advance to next result set"))?;
    }
    Ok(buffers)
}

async fn fetch_chunk_on(
    target: &mut impl RequestTarget,
    byte_budget: u32,
) -> napi::Result<Option<ChunkResult>> {
    if !target.on_rows() {
        return Ok(None);
    }

    let mut chunk = Chunk::start(target.get_metadata());
    let budget = byte_budget as usize;
    let mut has_more = false;
    while target
        .next_row_into(&mut chunk.writer)
        .await
        .map_err(reason("Failed to read row"))?
    {
        if chunk.writer.row_data_len() >= budget {
            has_more = true;
            break;
        }
    }
    Ok(Some(ChunkResult {
        data: chunk.finish(),
        has_more,
    }))
}

async fn next_result_set_on(target: &mut impl RequestTarget) -> napi::Result<bool> {
    target
        .advance_to_rows()
        .await
        .map_err(reason("Failed to get next result set"))
}

fn return_values_of(target: &impl RequestTarget) -> napi::Result<Option<Vec<OutputParams>>> {
    target
        .get_return_values()
        .into_iter()
        .map(OutputParams::try_from)
        .collect::<Result<_, _>>()
        .map(Some)
        .map_err(reason("Failed to convert return values"))
}

async fn close_query_on(target: &mut impl RequestTarget) -> napi::Result<()> {
    target
        .close_query()
        .await
        .map_err(reason("Failed to close query"))
}

impl MarsRequest {
    async fn request(&self) -> napi::Result<MappedMutexGuard<'_, TdsRequest>> {
        MutexGuard::try_map(self.inner.lock().await, Option::as_mut)
            .map_err(|_| napi::Error::from_reason("MARS request is closed or revoked".to_string()))
    }
}

/// Maps the outcome of the command that starts a response on `request`,
/// marking a revoked request's refusal with [`MARS_REQUEST_REVOKED`]: a usage
/// error on an idle request whose generation is no longer its connection's.
fn started_on<T>(
    request: &TdsRequest,
    started: TdsResult<T>,
    context: &'static str,
) -> napi::Result<T> {
    started.map_err(|error| {
        if matches!(error, TdsError::UsageError(_))
            && !request.has_open_batch()
            && !request.is_generation_current()
        {
            napi::Error::from_reason(format!("{MARS_REQUEST_REVOKED}: {context}: {error}"))
        } else {
            reason(context)(error)
        }
    })
}

#[napi]
impl MarsRequest {
    #[napi]
    pub async fn execute(&self, query: String) -> napi::Result<()> {
        let mut request = self.request().await?;
        let started = RequestTarget::execute(&mut *request, query).await;
        let first = started_on(&request, started, EXECUTE_FAILED)?;
        position_on_rows(&mut *request, first).await
    }

    #[napi]
    pub async fn execute_with_params(
        &self,
        query: String,
        params: Vec<Parameter>,
    ) -> napi::Result<()> {
        let params = convert_input_params(params)?;
        let mut request = self.request().await?;
        let started = RequestTarget::execute_sp_executesql(&mut *request, query, params).await;
        let first = started_on(&request, started, EXECUTE_WITH_PARAMS_FAILED)?;
        position_on_rows(&mut *request, first).await
    }

    #[napi]
    pub async fn execute_proc(
        &self,
        stored_proc_name: String,
        named_params: Vec<Parameter>,
    ) -> napi::Result<()> {
        let named_params = convert_proc_params(named_params)?;
        let mut request = self.request().await?;
        let started =
            RequestTarget::execute_stored_procedure(&mut *request, stored_proc_name, named_params)
                .await;
        let first = started_on(&request, started, EXECUTE_PROC_FAILED)?;
        position_on_rows(&mut *request, first).await
    }

    #[napi]
    pub async fn query_raw(&self, query: String) -> napi::Result<Vec<Buffer>> {
        let mut request = self.request().await?;
        let started = RequestTarget::execute(&mut *request, query).await;
        let first = started_on(&request, started, EXECUTE_FAILED)?;
        raw_results_of(&mut *request, first).await
    }

    #[napi]
    pub async fn fetch_chunk(&self, byte_budget: u32) -> napi::Result<Option<ChunkResult>> {
        fetch_chunk_on(&mut *self.request().await?, byte_budget).await
    }

    #[napi]
    pub async fn next_result_set(&self) -> napi::Result<bool> {
        next_result_set_on(&mut *self.request().await?).await
    }

    #[napi]
    pub async fn get_return_values(&self) -> napi::Result<Option<Vec<OutputParams>>> {
        return_values_of(&*self.request().await?)
    }

    #[napi]
    pub async fn close_query(&self) -> napi::Result<()> {
        let mut guard = self.inner.lock().await;
        match guard.as_mut() {
            Some(req) => close_query_on(req).await,
            None => Ok(()),
        }
    }

    #[napi]
    pub async fn close(&self) -> napi::Result<()> {
        let mut guard = self.inner.lock().await;
        if let Some(mut req) = guard.take() {
            req.close_query().await.map_err(|e| {
                napi::Error::from_reason(format!("Failed to close MARS request: {e}"))
            })?;
        }
        Ok(())
    }
}

impl Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection").finish()
    }
}

impl Connection {
    /// A MARS request on a session of its own, revoked by [`Connection::close`].
    async fn new_mars_request(&self) -> napi::Result<MarsRequest> {
        let request = {
            let client = self.tds_client.lock().await;
            client.create_request().map_err(|e| {
                napi::Error::from_reason(format!("Failed to create MARS request: {e}"))
            })?
        };
        let inner = Arc::new(Mutex::new(Some(request)));
        if !self.mars_requests.register(&inner) {
            return Err(napi::Error::from_reason("Connection is closed"));
        }
        Ok(MarsRequest { inner })
    }
}

#[napi]
impl Connection {
    #[napi]
    pub fn get_collation(&self) -> Option<CollationMetadata> {
        self.collation.clone()
    }

    #[napi]
    pub fn is_mars_enabled(&self) -> bool {
        self.mars_enabled
    }

    #[napi]
    pub async fn create_request(&self) -> napi::Result<MarsRequest> {
        self.new_mars_request().await
    }

    /// Runs `query` on a MARS request of its own and closes it, as
    /// `createRequest()`, then `queryRaw()` and `close()` on the request do,
    /// in one native call instead of three: each async call costs a round trip
    /// between the JS thread and the Tokio runtime.
    #[napi]
    pub async fn query_raw_on_new_request(&self, query: String) -> napi::Result<Vec<Buffer>> {
        let request = self.new_mars_request().await?;
        let buffers = request.query_raw(query).await;
        request.close().await?;
        buffers
    }

    #[napi]
    pub async fn execute(&self, query: String) -> napi::Result<()> {
        execute_on(&mut *self.tds_client.lock().await, query).await
    }

    #[napi]
    pub async fn execute_with_params(
        &self,
        query: String,
        params: Vec<Parameter>,
    ) -> napi::Result<()> {
        let params = convert_input_params(params)?;
        execute_with_params_on(&mut *self.tds_client.lock().await, query, params).await
    }

    /// Executes a stored procedure with named parameters.
    /// The execution executes and positions the client to the first result set.
    #[napi]
    pub async fn execute_proc(
        &self,
        stored_proc_name: String,
        named_params: Vec<Parameter>,
    ) -> napi::Result<()> {
        let named_params = convert_proc_params(named_params)?;
        execute_proc_on(
            &mut *self.tds_client.lock().await,
            stored_proc_name,
            named_params,
        )
        .await
    }

    /// Executes a query and returns all result sets as binary `Buffer`s,
    /// one per result set, avoiding per-row N-API boundary crossings.
    ///
    /// The buffer layout is decoded on the JS side by `decode.ts`.
    #[napi]
    pub async fn query_raw(&self, query: String) -> napi::Result<Vec<Buffer>> {
        query_raw_on(&mut *self.tds_client.lock().await, query).await
    }

    /// Fetch rows from the current result set into a binary buffer, stopping
    /// when the accumulated row data reaches `byte_budget` bytes or the result
    /// set is exhausted.
    ///
    /// Returns `None` when there is no active result set.
    #[napi]
    pub async fn fetch_chunk(&self, byte_budget: u32) -> napi::Result<Option<ChunkResult>> {
        fetch_chunk_on(&mut *self.tds_client.lock().await, byte_budget).await
    }

    #[napi]
    #[instrument]
    pub async fn next_result_set(&self) -> napi::Result<bool> {
        next_result_set_on(&mut *self.tds_client.lock().await).await
    }

    #[napi]
    #[instrument]
    pub async fn get_return_values(&self) -> napi::Result<Option<Vec<OutputParams>>> {
        return_values_of(&*self.tds_client.lock().await)
    }

    #[napi]
    pub async fn close_query(&self) -> napi::Result<()> {
        close_query_on(&mut *self.tds_client.lock().await).await
    }

    #[napi]
    pub async fn close(&self) -> napi::Result<()> {
        // Revoke any tracked MarsRequest wrappers before tearing down the physical connection.
        for req_arc in self.mars_requests.close() {
            let mut guard = req_arc.lock().await;
            let _ = guard.take();
        }
        let mut client = self.tds_client.lock().await;
        let result = client.close_connection().await;
        match result {
            Ok(_) => Ok(()),
            Err(e) => Err(napi::Error::from_reason(format!(
                "Failed to close connection: {e}"
            ))),
        }
    }

    #[napi]
    pub async fn begin_transaction(
        &self,
        isolation_level: NapiIsolationLevel,
        savepoint_name: Option<String>,
    ) -> napi::Result<()> {
        let mut client = self.tds_client.lock().await;
        let result = client
            .begin_transaction(isolation_level.into(), savepoint_name)
            .await;
        match result {
            Ok(_) => Ok(()),
            Err(e) => Err(napi::Error::from_reason(format!(
                "Failed to begin transaction: {e}"
            ))),
        }
    }

    #[napi]
    pub async fn commit_transaction(&self) -> napi::Result<()> {
        let mut client = self.tds_client.lock().await;
        let result = client.commit_transaction(None, None).await;
        match result {
            Ok(_) => Ok(()),
            Err(e) => Err(napi::Error::from_reason(format!(
                "Failed to commit transaction: {e}"
            ))),
        }
    }

    #[napi]
    pub async fn rollback_transaction(&self, name: Option<String>) -> napi::Result<()> {
        let mut client = self.tds_client.lock().await;
        let result = client.rollback_transaction(name, None).await;
        match result {
            Ok(_) => Ok(()),
            Err(e) => Err(napi::Error::from_reason(format!(
                "Failed to rollback transaction: {e}"
            ))),
        }
    }

    #[napi]
    pub async fn save_transaction(&self, savepoint_name: String) -> napi::Result<()> {
        let mut client = self.tds_client.lock().await;
        let result = client.save_transaction(savepoint_name).await;
        match result {
            Ok(_) => Ok(()),
            Err(e) => Err(napi::Error::from_reason(format!(
                "Failed to save transaction: {e}"
            ))),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
#[napi]
pub enum NapiIsolationLevel {
    NoChange = 0x00,
    ReadUncommitted = 0x01,
    ReadCommitted = 0x02,
    RepeatableRead = 0x03,
    Serializable = 0x04,
    Snapshot = 0x05,
}

impl From<NapiIsolationLevel> for TransactionIsolationLevel {
    fn from(level: NapiIsolationLevel) -> Self {
        match level {
            NapiIsolationLevel::NoChange => TransactionIsolationLevel::NoChange,
            NapiIsolationLevel::ReadUncommitted => TransactionIsolationLevel::ReadUncommitted,
            NapiIsolationLevel::ReadCommitted => TransactionIsolationLevel::ReadCommitted,
            NapiIsolationLevel::RepeatableRead => TransactionIsolationLevel::RepeatableRead,
            NapiIsolationLevel::Serializable => TransactionIsolationLevel::Serializable,
            NapiIsolationLevel::Snapshot => TransactionIsolationLevel::Snapshot,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request created while `close()` revokes the others is refused instead
    /// of running on the connection being closed.
    #[test]
    fn a_request_registered_after_close_began_is_refused() {
        let registry = MarsRequestRegistry::new();
        let before: MarsRequestSlot = Arc::new(Mutex::new(None));
        assert!(registry.register(&before));

        let revoked = registry.close();
        assert_eq!(revoked.len(), 1);
        assert!(Arc::ptr_eq(&revoked[0], &before));

        let after: MarsRequestSlot = Arc::new(Mutex::new(None));
        assert!(!registry.register(&after));
        assert!(registry.close().is_empty());
    }

    /// Creating and dropping MARS requests without closing the connection must
    /// not grow the registry without bound: expired weak entries are pruned on
    /// register while live requests stay registered.
    #[test]
    fn expired_requests_are_pruned_on_register() {
        let registry = MarsRequestRegistry::new();
        for _ in 0..16 {
            let transient: MarsRequestSlot = Arc::new(Mutex::new(None));
            assert!(registry.register(&transient));
        }

        let live_a: MarsRequestSlot = Arc::new(Mutex::new(None));
        assert!(registry.register(&live_a));
        assert_eq!(registry.0.lock().unwrap().as_ref().unwrap().len(), 1);

        for _ in 0..4 {
            let transient: MarsRequestSlot = Arc::new(Mutex::new(None));
            assert!(registry.register(&transient));
        }
        let live_b: MarsRequestSlot = Arc::new(Mutex::new(None));
        assert!(registry.register(&live_b));
        assert_eq!(registry.0.lock().unwrap().as_ref().unwrap().len(), 2);

        let revoked = registry.close();
        assert_eq!(revoked.len(), 2);
        assert!(Arc::ptr_eq(&revoked[0], &live_a));
        assert!(Arc::ptr_eq(&revoked[1], &live_b));
    }
}
