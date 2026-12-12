// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use crate::datatypes::decoder::PlpColumnStream;
use crate::datatypes::row_writer::ColumnCapture;

/// The owned [`CursorColumn`] for a column read into a [`ColumnCapture`].
fn captured_column(
    capture: ColumnCapture,
    read: ColumnRead,
    target: usize,
) -> TdsResult<CursorColumn> {
    Ok(match read {
        ColumnRead::Written => CursorColumn::Value {
            value: capture.value.ok_or_else(|| {
                crate::error::Error::ProtocolError(format!(
                    "Decoder produced no value for non-null column {target}"
                ))
            })?,
            variant_base: capture.variant_base,
        },
        ColumnRead::PlpStreaming { collation } => CursorColumn::PlpStreaming { collation },
        ColumnRead::AlreadyConsumed => CursorColumn::AlreadyConsumed,
        ColumnRead::RowEnded => CursorColumn::RowEnded,
    })
}

impl TdsClient {
    pub(crate) fn active_plp_reached_end(&self) -> bool {
        match &self.active_row_read_state {
            ActiveRowReadState::PlpPaused(plp_state) => plp_state.reached_end(),
            _ => true,
        }
    }

    /// Declared total length (wire bytes) of the active PLP value when the
    /// server sent a known-length header; `None` when no PLP stream is active
    /// or the value is unknown-length (streamed).
    pub(crate) fn active_plp_known_len(&self) -> Option<u64> {
        match &self.active_row_read_state {
            ActiveRowReadState::PlpPaused(plp_state) => plp_state.known_len(),
            _ => None,
        }
    }

    /// Cumulative wire bytes consumed from the active PLP value across all
    /// chunks; `0` when no PLP stream is active.
    pub(crate) fn active_plp_total_read(&self) -> usize {
        match &self.active_row_read_state {
            ActiveRowReadState::PlpPaused(plp_state) => plp_state.total_read(),
            _ => 0,
        }
    }

    pub(crate) async fn read_active_plp_bytes(&mut self, out: &mut [u8]) -> TdsResult<usize> {
        let ActiveRowReadState::PlpPaused(plp_state) = &mut self.active_row_read_state else {
            // No active stream is a sequencing error, not EOF: returning `Ok(0)`
            // here is indistinguishable from a legitimately exhausted stream, so
            // a mis-ordered call would silently yield an empty value instead of
            // surfacing the bug.
            return Err(UsageError(
                "read_active_plp_bytes called with no active PLP stream; \
                 read_row_column must report CursorColumn::PlpStreaming first"
                    .to_string(),
            ));
        };

        let start = Instant::now();
        let result = self
            .transport
            .read_active_plp_bytes(
                plp_state,
                self.remaining_request_timeout,
                self.cancel_handle.as_ref(),
                out,
            )
            .await;
        self.update_remaining_timeout(start);
        match result {
            Ok(read) => Ok(read),
            Err(error) => {
                let error = self.fail_read(error);
                self.abort_pending_prepare_capture();
                Err(error)
            }
        }
    }

    /// Streams the next chunk of the active PLP column into `out`, returning the
    /// bytes written and whether the stream is now finished ([`PlpChunk`]).
    ///
    /// This is the public continuation for [`CursorColumn::PlpStreaming`]: after
    /// [`read_row_column`](Self::read_row_column) reports a PLP column, call this
    /// in a loop until [`PlpChunk::reached_end`] is `true`, then resume the
    /// cursor with the next [`read_row_column`](Self::read_row_column).
    ///
    /// # Errors
    ///
    /// Returns `UsageError` when no PLP stream is active — i.e. when called
    /// without a preceding [`CursorColumn::PlpStreaming`] from
    /// [`read_row_column`](Self::read_row_column). This is a sequencing error,
    /// deliberately distinct from a legitimately exhausted stream (which reports
    /// `read == 0, reached_end == true`).
    #[instrument(skip(self, out), level = "info")]
    pub async fn read_active_plp_chunk(&mut self, out: &mut [u8]) -> TdsResult<PlpChunk> {
        let mut call = self.primary_read()?;
        let result = call.read_active_plp_chunk_impl(out).await;
        call.complete(result)
    }

    pub(super) async fn read_active_plp_chunk_impl(
        &mut self,
        out: &mut [u8],
    ) -> TdsResult<PlpChunk> {
        let read = self.read_active_plp_bytes(out).await?;
        Ok(PlpChunk {
            read,
            reached_end: self.active_plp_reached_end(),
            known_total: self.active_plp_known_len(),
            total_read: self.active_plp_total_read(),
        })
    }

    /// Attempts to consume the next PLP output chunk entirely from buffered bytes.
    pub fn try_read_active_plp_chunk(&mut self, out: &mut [u8]) -> TdsResult<CursorPoll<PlpChunk>> {
        self.report_interrupted_call()?;
        let result = self.try_read_active_plp_chunk_inner(out);
        self.end_walk_on_try_read_error(result)
    }

    pub(super) fn try_read_active_plp_chunk_inner(
        &mut self,
        out: &mut [u8],
    ) -> TdsResult<CursorPoll<PlpChunk>> {
        if self
            .cancel_handle
            .as_ref()
            .is_some_and(|handle| handle.cancel_token.is_cancelled())
        {
            return Ok(CursorPoll::Pending);
        }
        let start = self.request_timeout_start();
        let read = match &mut self.active_row_read_state {
            ActiveRowReadState::PlpPaused(plp_state) => self
                .transport
                .try_read_buffered_plp(plp_state, out)
                .map_err(Self::buffered_read_error)?,
            _ => {
                return Err(UsageError(
                    "try_read_active_plp_chunk called with no active PLP stream".to_string(),
                ));
            }
        };
        let Some(read) = read else {
            return Ok(CursorPoll::Pending);
        };
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }
        Ok(CursorPoll::Ready(PlpChunk {
            read,
            reached_end: self.active_plp_reached_end(),
            known_total: self.active_plp_known_len(),
            total_read: self.active_plp_total_read(),
        }))
    }

    /// Decodes the next row directly into a [`RowWriter`], returning `true` if
    /// a row was written or `false` when the result set is exhausted.
    ///
    /// This is the **push** entry point used by bulk consumers (Arrow / N-API /
    /// `next_row`). It always decodes a full row (`ColumnPolicy::DecodeAll`) and
    /// never pauses. If the pull cursor
    /// ([`next_row_cursor`](Self::next_row_cursor)) left a row *partially* read,
    /// this returns a [`UsageError`] rather than silently draining and skipping
    /// that row; a fully-consumed or absent row is accepted.
    ///
    /// Buffered, unencrypted, non-PLP rows are decoded synchronously first.
    /// Incomplete rows continue asynchronously with the same writer; other
    /// unsupported buffered shapes use `receive_row_into`. All paths bypass the
    /// intermediate `RowToken { all_values }`. Concrete writers stay concrete
    /// through the production transport and decode chain.
    /// [`ResultSet::next_row_into`] provides the same operation through
    /// statically dispatched trait calls.
    // `#[instrument]` adds enough state to exceed the 4096 B budget once the
    // lazy timeout future is inlined. Successful rows still emit `Row Received`.
    pub async fn next_row_into<W>(&mut self, writer: &mut W) -> TdsResult<bool>
    where
        W: RowWriter + Send + ?Sized,
    {
        let mut call = self.primary_read()?;
        let result = call.next_row_into_impl(writer).await;
        call.complete(result)
    }

    pub(super) async fn next_row_into_impl<W>(&mut self, writer: &mut W) -> TdsResult<bool>
    where
        W: RowWriter + Send + ?Sized,
    {
        // Every error return below must abort the pending prepare capture. A
        // wrapper that centralizes this cleanup exceeds the row-future size budget.
        // End-of-set reads are idempotent even after advancing clears metadata.
        if self.current_result_set_has_been_read_till_end {
            return Ok(false);
        }

        if self.current_metadata.is_none() {
            self.abort_pending_prepare_capture();
            return Err(UsageError(
                "No metadata found while fetching the next row. Have you called the execute method or was the query supposed to return resultset?".to_string(),
            ));
        }

        // The push path decodes whole rows and never pauses, so it must not run
        // while the pull cursor has a row *partially* read: silently draining it
        // would discard that row and return the *next* one, mapping the caller's
        // earlier `next_row_cursor() == true` to a row it never sees. An absent
        // (`Idle`) row is fine because there is nothing left to skip.
        match &self.active_row_read_state {
            ActiveRowReadState::Idle => {}
            ActiveRowReadState::RowPaused(_) | ActiveRowReadState::PlpPaused(_) => {
                self.abort_pending_prepare_capture();
                return Err(UsageError(
                    "next_row_into called while a pull-cursor row is still active; \
                     advance the cursor with next_row_cursor before using the push row API"
                        .to_string(),
                ));
            }
        }

        match self.try_next_buffered_row_into(writer) {
            Ok(BufferedRowPoll::Complete) => {
                info!("Row Received");
                return Ok(true);
            }
            Ok(BufferedRowPoll::Partial) => {
                if let Err(error) = self.finish_row_into_impl(writer).await {
                    self.abort_pending_prepare_capture();
                    return Err(error);
                }
                info!("Row Received");
                return Ok(true);
            }
            Ok(BufferedRowPoll::Exhausted) => return Ok(false),
            Ok(BufferedRowPoll::Pending) => {}
            Err(error) => {
                self.abort_pending_prepare_capture();
                return Err(error);
            }
        }

        let metadata = Arc::clone(self.current_metadata.as_ref().unwrap());
        let decryptor = match self.resolve_cell_decryptor(&metadata).await {
            Ok(decryptor) => decryptor,
            Err(error) => {
                self.abort_pending_prepare_capture();
                return Err(error);
            }
        };
        let parser_context = ParserContext::ColumnMetadata(metadata, decryptor);
        loop {
            let start = Instant::now();
            let result = match self
                .transport
                .receive_row_into(
                    &parser_context,
                    self.remaining_request_timeout,
                    self.cancel_handle.as_ref(),
                    ColumnPolicy::DecodeAll,
                    writer,
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    let error = self.fail_read(error);
                    self.abort_pending_prepare_capture();
                    return Err(error);
                }
            };
            self.update_remaining_timeout(start);

            match result {
                RowReadResult::RowWritten => {
                    writer.end_row();
                    info!("Row Received");
                    return Ok(true);
                }
                RowReadResult::RowPaused(_) | RowReadResult::PlpPaused(_) => {
                    // DecodeAll never pauses; a pause here is a protocol/logic error.
                    self.abort_pending_prepare_capture();
                    return Err(
                        self.end_walk_on_read_error(crate::error::Error::ProtocolError(
                            "Unexpected pause while decoding a full row (ColumnPolicy::DecodeAll)"
                                .to_string(),
                        )),
                    );
                }
                RowReadResult::Token(token) => {
                    let handled = match Box::pin(self.handle_row_read_token(token)).await {
                        Ok(handled) => handled,
                        Err(error) => {
                            let error = self.end_walk_on_read_error(error);
                            self.abort_pending_prepare_capture();
                            return Err(error);
                        }
                    };
                    if let Some(has_row) = handled {
                        return Ok(has_row);
                    }
                }
            }
        }
    }

    /// Attempts to position the cursor from bytes already buffered by the transport.
    /// A row parked by lookahead is claimed without reading from the transport.
    ///
    /// Returns [`CursorPoll::Pending`] without consuming bytes or cursor state
    /// when the current row must first be drained, the next token needs async
    /// parsing, encryption keys need resolving, or the row header is incomplete.
    /// A current row with nothing left to read, including a trailing PLP value
    /// read to its end, is retired either way: draining it reads nothing.
    pub fn try_next_row_cursor(&mut self) -> TdsResult<CursorPoll<bool>> {
        self.report_interrupted_call()?;
        let result = self.try_next_row_cursor_inner();
        self.end_walk_on_try_read_error(result)
    }

    pub(super) fn try_next_row_cursor_inner(&mut self) -> TdsResult<CursorPoll<bool>> {
        if self.row_already_positioned {
            self.row_already_positioned = false;
            return Ok(CursorPoll::Ready(true));
        }

        let Some(metadata) = self.current_metadata.as_ref().map(Arc::clone) else {
            return Err(UsageError(
                "No metadata found while fetching the next row. Have you called the execute method or was the query supposed to return resultset?".to_string(),
            ));
        };
        if self.current_result_set_has_been_read_till_end {
            return Ok(CursorPoll::Ready(false));
        }
        if self.cancel_requested() || !self.row_fully_read() {
            return Ok(CursorPoll::Pending);
        }

        // Resolving a CEK can call an async key-store provider. Keep encrypted
        // result sets on the existing async path.
        if !metadata.cek_table.is_empty()
            || metadata
                .columns
                .iter()
                .any(|column| column.crypto_metadata.is_some())
        {
            return Ok(CursorPoll::Pending);
        }

        // Before the header read: an NBCROW header refills the transport's
        // bitmap buffer only once the previous row no longer holds it.
        self.retire_fully_read_row();
        let context = ParserContext::ColumnMetadata(metadata, None);
        let start = self.request_timeout_start();
        let pause_state = self
            .transport
            .try_receive_row_header(&context)
            .map_err(Self::buffered_read_error)?;
        let Some(pause_state) = pause_state else {
            return Ok(CursorPoll::Pending);
        };
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }
        self.park_row(pause_state);
        Ok(CursorPoll::Ready(true))
    }

    /// Parks a positioned row in the box the last finished row left, if any.
    fn park_row(&mut self, pause_state: RowPauseState) {
        let parked = match self.spare_row_pause.take() {
            Some(mut spare) => {
                *spare = pause_state;
                spare
            }
            None => Box::new(pause_state),
        };
        self.active_row_read_state = ActiveRowReadState::RowPaused(parked);
    }

    /// Parks a row paused at a PLP column in the last PLP pause's box, if any.
    fn park_plp(&mut self, plp_state: PlpPauseState) {
        let parked = match self.spare_plp_pause.take() {
            Some(mut spare) => {
                *spare = plp_state;
                spare
            }
            None => Box::new(plp_state),
        };
        self.active_row_read_state = ActiveRowReadState::PlpPaused(parked);
    }

    /// Moves a parked row out of its box, keeping the box for [`Self::park_row`].
    fn unpark_row(&mut self, mut parked: Box<RowPauseState>) -> RowPauseState {
        let vacant = Self::vacant_row_pause(&parked.metadata);
        let pause_state = std::mem::replace(&mut *parked, vacant);
        self.spare_row_pause = Some(parked);
        pause_state
    }

    /// Moves the row out of a PLP pause, keeping the box for
    /// [`Self::park_plp`]. The stream left in it is plain data, overwritten
    /// when the box is reused.
    fn unpark_plp_row(&mut self, mut parked: Box<PlpPauseState>) -> RowPauseState {
        let vacant = Self::vacant_row_pause(&parked.row_pause_state.metadata);
        let pause_state = std::mem::replace(&mut parked.row_pause_state, vacant);
        self.spare_plp_pause = Some(parked);
        pause_state
    }

    /// The state a kept box holds. Like [`Self::keep_row_pause`], it holds no
    /// NBC bitmap: the transport reuses its bitmap buffer only while nothing
    /// else holds it.
    fn vacant_row_pause(metadata: &Arc<ColMetadataToken>) -> RowPauseState {
        RowPauseState {
            next_column_index: 0,
            metadata: Arc::clone(metadata),
            nbc_null_bitmap: None,
            decryptor: None,
        }
    }

    /// Keeps a finished row's box for [`Self::park_row`]. The row's NBC bitmap
    /// and decryptor go now: the transport reuses its bitmap buffer only while
    /// nothing else holds it.
    fn keep_row_pause(&mut self, mut pause_state: Box<RowPauseState>) {
        pause_state.nbc_null_bitmap = None;
        pause_state.decryptor = None;
        self.spare_row_pause = Some(pause_state);
    }

    /// Puts a row back after one of its columns was read, or keeps its box
    /// once that was the last column.
    fn after_row_column(&mut self, pause_state: Box<RowPauseState>) {
        if pause_state.next_column_index < pause_state.columns().len() {
            self.active_row_read_state = ActiveRowReadState::RowPaused(pause_state);
        } else {
            self.keep_row_pause(pause_state);
        }
    }

    /// [`Self::after_row_column`] for a row already out of its box.
    fn after_unparked_row_column(&mut self, pause_state: RowPauseState) {
        if pause_state.next_column_index < pause_state.columns().len() {
            self.park_row(pause_state);
        }
    }

    /// The positioned row's state, including the row of a PLP stream read to
    /// its end: no bytes of that value remain before the row's next column.
    fn readable_row(&self) -> Option<&RowPauseState> {
        match &self.active_row_read_state {
            ActiveRowReadState::RowPaused(pause_state) => Some(pause_state),
            ActiveRowReadState::PlpPaused(plp_state) if plp_state.reached_end() => {
                Some(&plp_state.row_pause_state)
            }
            _ => None,
        }
    }

    /// Advances the positioned row past a column read from buffered bytes. A
    /// finished PLP stream gives its row back; the row's box is kept once no
    /// column remains.
    fn finish_buffered_column(&mut self, next_column_index: usize) -> TdsResult<()> {
        match std::mem::replace(&mut self.active_row_read_state, ActiveRowReadState::Idle) {
            ActiveRowReadState::RowPaused(mut pause_state) => {
                pause_state.next_column_index = next_column_index;
                self.after_row_column(pause_state);
                Ok(())
            }
            ActiveRowReadState::PlpPaused(plp_state) => {
                let mut pause_state = self.unpark_plp_row(plp_state);
                pause_state.next_column_index = next_column_index;
                self.after_unparked_row_column(pause_state);
                Ok(())
            }
            ActiveRowReadState::Idle => Err(crate::error::Error::ImplementationError(
                "buffered column decode lost its row pause state".to_string(),
            )),
        }
    }

    /// Opens the stream of a PLP column whose header was read from buffered
    /// bytes. A finished stream's box is reused in place.
    fn begin_buffered_plp(
        &mut self,
        next_column_index: usize,
        plp_stream: PlpColumnStream,
    ) -> TdsResult<()> {
        match std::mem::replace(&mut self.active_row_read_state, ActiveRowReadState::Idle) {
            ActiveRowReadState::RowPaused(pause_state) => {
                let mut row_pause_state = self.unpark_row(pause_state);
                row_pause_state.next_column_index = next_column_index;
                self.park_plp(PlpPauseState {
                    row_pause_state,
                    plp_stream,
                });
                Ok(())
            }
            ActiveRowReadState::PlpPaused(mut plp_state) => {
                plp_state.row_pause_state.next_column_index = next_column_index;
                plp_state.plp_stream = plp_stream;
                self.active_row_read_state = ActiveRowReadState::PlpPaused(plp_state);
                Ok(())
            }
            ActiveRowReadState::Idle => Err(crate::error::Error::ImplementationError(
                "buffered PLP decode lost its row pause state".to_string(),
            )),
        }
    }

    /// Whether the positioned row has nothing left on the wire: every column
    /// was read, including the whole of a trailing PLP value.
    fn row_fully_read(&self) -> bool {
        match &self.active_row_read_state {
            ActiveRowReadState::Idle => true,
            ActiveRowReadState::RowPaused(pause_state) => {
                pause_state.next_column_index >= pause_state.columns().len()
            }
            ActiveRowReadState::PlpPaused(plp_state) => {
                plp_state.reached_end()
                    && plp_state.row_pause_state.next_column_index
                        >= plp_state.row_pause_state.columns().len()
            }
        }
    }

    /// Retires a fully read row without I/O, keeping its boxes, as draining it
    /// would: the drain reads nothing once no column remains.
    fn retire_fully_read_row(&mut self) {
        match std::mem::replace(&mut self.active_row_read_state, ActiveRowReadState::Idle) {
            ActiveRowReadState::RowPaused(pause_state) => self.keep_row_pause(pause_state),
            ActiveRowReadState::PlpPaused(plp_state) => {
                self.unpark_plp_row(plp_state);
            }
            ActiveRowReadState::Idle => {}
        }
    }

    fn cancel_requested(&self) -> bool {
        self.cancel_handle
            .as_ref()
            .is_some_and(|handle| handle.cancel_token.is_cancelled())
    }

    /// Attempts to decode the next row directly into `writer` from bytes already
    /// buffered by the transport.
    ///
    /// [`BufferedRowPoll::Pending`] is non-destructive. A
    /// [`BufferedRowPoll::Partial`] result may already have written a row prefix;
    /// the same writer must be passed to [`Self::finish_row_into`].
    pub fn try_next_buffered_row_into<W>(&mut self, writer: &mut W) -> TdsResult<BufferedRowPoll>
    where
        W: RowWriter + Send + ?Sized,
    {
        self.report_interrupted_call()?;
        let result = self.try_next_buffered_row_into_inner(writer);
        self.end_walk_on_try_read_error(result)
    }

    pub(super) fn try_next_buffered_row_into_inner<W>(
        &mut self,
        writer: &mut W,
    ) -> TdsResult<BufferedRowPoll>
    where
        W: RowWriter + Send + ?Sized,
    {
        if self.current_metadata.is_none() {
            return Err(UsageError(
                "No metadata found while fetching the next row. Have you called the execute method or was the query supposed to return resultset?".to_string(),
            ));
        }
        if self.current_result_set_has_been_read_till_end {
            return Ok(BufferedRowPoll::Exhausted);
        }
        if !matches!(self.active_row_read_state, ActiveRowReadState::Idle)
            || self
                .cancel_handle
                .as_ref()
                .is_some_and(|handle| handle.cancel_token.is_cancelled())
            || !self.buffered_row_support()
        {
            return Ok(BufferedRowPoll::Pending);
        }
        let metadata = Arc::clone(
            self.current_metadata
                .as_ref()
                .ok_or_else(|| UsageError("Buffered row metadata was cleared".to_string()))?,
        );

        let context = ParserContext::ColumnMetadata(metadata, None);
        let start = self.request_timeout_start();
        let Some(mut pause_state) = self
            .transport
            .try_receive_row_header(&context)
            .map_err(Self::buffered_read_error)?
        else {
            return Ok(BufferedRowPoll::Pending);
        };
        let complete = self
            .transport
            .try_read_buffered_row_into(&mut pause_state, writer)
            .map_err(Self::buffered_read_error)?;
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }

        if complete {
            writer.end_row();
            Ok(BufferedRowPoll::Complete)
        } else {
            self.park_row(pause_state);
            Ok(BufferedRowPoll::Partial)
        }
    }

    /// Attempts to position a row and capture its inline prefix from buffered bytes.
    pub fn try_next_buffered_row_prefix_into<W>(
        &mut self,
        prefix_len: usize,
        writer: &mut W,
    ) -> TdsResult<BufferedRowPoll>
    where
        W: RowWriter + Send + ?Sized,
    {
        self.report_interrupted_call()?;
        let result = self.try_next_buffered_row_prefix_into_inner(prefix_len, writer);
        self.end_walk_on_try_read_error(result)
    }

    pub(super) fn try_next_buffered_row_prefix_into_inner<W>(
        &mut self,
        prefix_len: usize,
        writer: &mut W,
    ) -> TdsResult<BufferedRowPoll>
    where
        W: RowWriter + Send + ?Sized,
    {
        if self.current_metadata.is_none() {
            return Err(UsageError(
                "No metadata found while fetching the next row. Have you called the execute method or was the query supposed to return resultset?".to_string(),
            ));
        }
        if self.current_result_set_has_been_read_till_end {
            return Ok(BufferedRowPoll::Exhausted);
        }
        if !matches!(self.active_row_read_state, ActiveRowReadState::Idle)
            || self
                .cancel_handle
                .as_ref()
                .is_some_and(|handle| handle.cancel_token.is_cancelled())
            || self.current_result_bufferable_prefix_len() != Some(prefix_len)
        {
            return Ok(BufferedRowPoll::Pending);
        }
        let metadata = Arc::clone(
            self.current_metadata
                .as_ref()
                .ok_or_else(|| UsageError("Buffered row metadata was cleared".to_string()))?,
        );
        let context = ParserContext::ColumnMetadata(metadata, None);
        let start = self.request_timeout_start();
        let Some(mut pause_state) = self
            .transport
            .try_receive_row_header(&context)
            .map_err(Self::buffered_read_error)?
        else {
            return Ok(BufferedRowPoll::Pending);
        };
        let complete = self
            .transport
            .try_read_buffered_row_prefix_into(&mut pause_state, prefix_len, writer)
            .map_err(Self::buffered_read_error)?;
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }
        self.park_row(pause_state);
        Ok(if complete {
            BufferedRowPoll::Complete
        } else {
            BufferedRowPoll::Partial
        })
    }

    /// Positions the cursor on the next row without decoding any column
    /// (ODBC `SQLFetch`). Returns `Ok(true)` when positioned on a row and
    /// `Ok(false)` when the result set is exhausted.
    ///
    /// After this returns `true`, individual columns are pulled with
    /// [`read_row_column`](Self::read_row_column). Any previously positioned row
    /// is drained first; its remaining column bytes are read and discarded rather
    /// than returned to the caller. Use this directly, or after
    /// [`Self::try_next_row_cursor`] returns [`CursorPoll::Pending`].
    #[instrument(skip(self), level = "info")]
    pub async fn next_row_cursor(&mut self) -> TdsResult<bool> {
        let mut call = self.primary_read()?;
        let result = call.next_row_cursor_impl().await;
        call.complete(result)
    }

    pub(super) async fn next_row_cursor_impl(&mut self) -> TdsResult<bool> {
        // A previous `peek_past_current_row` already read this row's header
        // off the wire and parked it in `active_row_read_state` — hand it
        // over as-is instead of draining it (see `drain_active_row_if_needed`,
        // which would otherwise treat an unread `RowPaused` as abandoned).
        if self.row_already_positioned {
            self.row_already_positioned = false;
            return Ok(true);
        }

        if self.current_metadata.is_none() {
            return Err(UsageError(
                "No metadata found while fetching the next row. Have you called the execute method or was the query supposed to return resultset?".to_string(),
            ));
        }

        // Idempotent at end-of-set: once the terminating DONE has been read the
        // wire holds nothing more for this result set until the caller advances
        // (SQLMoreResults). Re-reading here would block on a packet the server
        // will never send, so report exhaustion without touching the transport.
        if self.current_result_set_has_been_read_till_end {
            return Ok(false);
        }

        self.drain_active_row_if_needed().await?;

        let metadata = Arc::clone(self.current_metadata.as_ref().unwrap());
        let decryptor = self.resolve_cell_decryptor(&metadata).await?;
        let parser_context = ParserContext::ColumnMetadata(metadata, decryptor);
        loop {
            let start = self.request_timeout_start();
            let header = self
                .transport
                .receive_row_header(
                    &parser_context,
                    self.remaining_request_timeout,
                    self.cancel_handle.as_ref(),
                )
                .await;
            if let Some(start) = start {
                self.update_remaining_timeout(start);
            }
            let header = match header {
                Ok(header) => header,
                Err(error) => return Err(self.fail_read(error)),
            };

            match header {
                RowHeader::Positioned(pause_state) => {
                    // Positioned before column 0; columns are pulled lazily via
                    // `read_row_column`. A zero-column row parks here too and
                    // drains as a no-op on the next advance.
                    self.park_row(pause_state);
                    return Ok(true);
                }
                RowHeader::Token(token) => {
                    let handled = match Box::pin(self.handle_row_read_token(token)).await {
                        Ok(handled) => handled,
                        Err(error) => return Err(self.end_walk_on_read_error(error)),
                    };
                    if let Some(has_row) = handled {
                        return Ok(has_row);
                    }
                }
            }
        }
    }

    /// Attempts to peek ahead to the next row from buffered bytes and preserves
    /// it for the next cursor advance.
    ///
    /// ODBC execution uses this before its first fetch so an ERROR token sent
    /// after COLMETADATA is reported by SQLExecDirect/SQLExecute. The ODBC busy
    /// gate also uses it after delivering a row to discover whether another
    /// row follows or the wire is now idle.
    ///
    /// A row found by [`CursorPoll::Ready`] is parked for the next
    /// [`next_row_cursor`](Self::next_row_cursor) call. [`CursorPoll::Pending`]
    /// leaves the peek for [`peek_past_current_row`](Self::peek_past_current_row).
    pub fn try_peek_past_current_row(&mut self) -> TdsResult<CursorPoll<bool>> {
        let poll = self.try_next_row_cursor()?;
        if let CursorPoll::Ready(has_row) = poll {
            self.row_already_positioned = has_row;
        }
        Ok(poll)
    }

    /// Peeks past the fully consumed row, parking the next row if one exists.
    ///
    /// Call this before the first row is positioned, or after every column of
    /// the current row has been read. Like `next_row_cursor`, it discards any
    /// unread columns from an already-positioned row.
    pub async fn peek_past_current_row(&mut self) -> TdsResult<bool> {
        let mut call = self.primary_read()?;
        let result = call.peek_past_current_row_impl().await;
        call.complete(result)
    }

    pub(super) async fn peek_past_current_row_impl(&mut self) -> TdsResult<bool> {
        let has_row = self.next_row_cursor_impl().await?;
        self.row_already_positioned = has_row;
        Ok(has_row)
    }

    /// Attempts to decode the next sequential column from buffered bytes.
    ///
    /// Returns [`CursorPoll::Pending`] without consuming bytes or cursor state
    /// for PLP, encrypted, skipped, unsupported, or incomplete columns. The
    /// caller then continues with [`Self::read_row_column`].
    pub fn try_read_row_column(&mut self, target: usize) -> TdsResult<CursorPoll<CursorColumn>> {
        self.report_interrupted_call()?;
        let result = self.try_read_row_column_inner(target);
        self.end_walk_on_try_read_error(result)
    }

    pub(super) fn try_read_row_column_inner(
        &mut self,
        target: usize,
    ) -> TdsResult<CursorPoll<CursorColumn>> {
        let mut capture = ColumnCapture::default();
        match self.try_read_row_column_into_inner(target, &mut capture)? {
            CursorPoll::Ready(read) => {
                Ok(CursorPoll::Ready(captured_column(capture, read, target)?))
            }
            CursorPoll::Pending => Ok(CursorPoll::Pending),
        }
    }

    /// [`Self::try_read_row_column`] decoding the value into `writer`, under
    /// its column index, instead of returning it.
    ///
    /// The writer is called only for [`ColumnRead::Written`], and never
    /// receives [`RowWriter::end_row`]. Continue a [`CursorPoll::Pending`]
    /// with [`Self::read_row_column_into`] and the same writer.
    pub fn try_read_row_column_into<W>(
        &mut self,
        target: usize,
        writer: &mut W,
    ) -> TdsResult<CursorPoll<ColumnRead>>
    where
        W: RowWriter + ?Sized,
    {
        self.report_interrupted_call()?;
        let result = self.try_read_row_column_into_inner(target, writer);
        self.end_walk_on_try_read_error(result)
    }

    pub(super) fn try_read_row_column_into_inner<W>(
        &mut self,
        target: usize,
        writer: &mut W,
    ) -> TdsResult<CursorPoll<ColumnRead>>
    where
        W: RowWriter + ?Sized,
    {
        if matches!(self.active_row_read_state, ActiveRowReadState::Idle) {
            return Ok(CursorPoll::Ready(ColumnRead::RowEnded));
        }
        let in_plp = matches!(self.active_row_read_state, ActiveRowReadState::PlpPaused(_));
        let Some(pause_state) = self.readable_row() else {
            return Ok(CursorPoll::Pending);
        };
        let next_column = pause_state.next_column_index;
        let column_count = pause_state.columns().len();
        let is_null = pause_state.nbc_null_bitmap.as_ref().is_some_and(|bitmap| {
            target < column_count && bitmap[target / 8] & (1 << (target % 8)) != 0
        });
        let is_plp = pause_state
            .columns()
            .get(target)
            .is_some_and(|metadata| metadata.is_plp());
        if self.cancel_requested() {
            return Ok(CursorPoll::Pending);
        }
        // After a PLP stream the async path settles the stream before judging
        // any column but the next one.
        if in_plp && target != next_column {
            return Ok(CursorPoll::Pending);
        }
        if target >= column_count {
            return Err(UsageError(format!(
                "read_row_column target column {target} is out of range (row has {column_count} columns)"
            )));
        }
        if target < next_column {
            return Ok(CursorPoll::Ready(ColumnRead::AlreadyConsumed));
        }
        if target != next_column {
            // Skipping intervening columns can require arbitrarily shaped
            // decoders. The async path remains authoritative for that case.
            return Ok(CursorPoll::Pending);
        }

        if is_null {
            writer.write_null(target);
            self.finish_buffered_column(target + 1)?;
            return Ok(CursorPoll::Ready(ColumnRead::Written));
        }

        if is_plp {
            let begun = match &self.active_row_read_state {
                ActiveRowReadState::RowPaused(pause_state) => {
                    self.transport.try_begin_buffered_plp(pause_state, target)
                }
                ActiveRowReadState::PlpPaused(plp_state) => self
                    .transport
                    .try_begin_buffered_plp(&plp_state.row_pause_state, target),
                ActiveRowReadState::Idle => Ok(None),
            }
            .map_err(Self::buffered_read_error)?;
            return match begun {
                Some(Some(plp_stream)) => {
                    let collation = plp_stream.collation();
                    self.begin_buffered_plp(target + 1, plp_stream)?;
                    Ok(CursorPoll::Ready(ColumnRead::PlpStreaming { collation }))
                }
                Some(None) => {
                    writer.write_null(target);
                    self.finish_buffered_column(target + 1)?;
                    Ok(CursorPoll::Ready(ColumnRead::Written))
                }
                None => Ok(CursorPoll::Pending),
            };
        }

        let start = self.request_timeout_start();
        let decoded = match &mut self.active_row_read_state {
            ActiveRowReadState::RowPaused(pause_state) => self
                .transport
                .try_read_buffered_column_into(pause_state, target, writer),
            ActiveRowReadState::PlpPaused(plp_state) => self
                .transport
                .try_read_buffered_column_into(&mut plp_state.row_pause_state, target, writer),
            ActiveRowReadState::Idle => Ok(false),
        }
        .map_err(Self::buffered_read_error)?;
        if !decoded {
            return Ok(CursorPoll::Pending);
        }
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }
        self.finish_buffered_column(target + 1)?;
        Ok(CursorPoll::Ready(ColumnRead::Written))
    }

    /// Attempts to consume one complete buffered PLP column without opening a stream.
    pub fn try_read_row_plp_complete(
        &mut self,
        target: usize,
        out: &mut [u8],
    ) -> TdsResult<CursorPoll<Option<PlpChunk>>> {
        self.report_interrupted_call()?;
        let result = self.try_read_row_plp_complete_inner(target, out);
        self.end_walk_on_try_read_error(result)
    }

    pub(super) fn try_read_row_plp_complete_inner(
        &mut self,
        target: usize,
        out: &mut [u8],
    ) -> TdsResult<CursorPoll<Option<PlpChunk>>> {
        if self.cancel_requested() {
            return Ok(CursorPoll::Pending);
        }
        let Some(pause_state) = self.readable_row() else {
            return Ok(CursorPoll::Pending);
        };
        if target != pause_state.next_column_index || target >= pause_state.columns().len() {
            return Ok(CursorPoll::Pending);
        }
        let is_null = pause_state
            .nbc_null_bitmap
            .as_ref()
            .is_some_and(|bitmap| bitmap[target / 8] & (1 << (target % 8)) != 0);
        let result = if is_null {
            Some(None)
        } else {
            match &self.active_row_read_state {
                ActiveRowReadState::RowPaused(pause_state) => self
                    .transport
                    .try_read_complete_buffered_plp_column(pause_state, target, out),
                ActiveRowReadState::PlpPaused(plp_state) => self
                    .transport
                    .try_read_complete_buffered_plp_column(&plp_state.row_pause_state, target, out),
                ActiveRowReadState::Idle => Ok(None),
            }
            .map_err(Self::buffered_read_error)?
        };
        let Some(result) = result else {
            return Ok(CursorPoll::Pending);
        };
        self.finish_buffered_column(target + 1)?;
        Ok(CursorPoll::Ready(result.map(
            |(read, known_total, total_read)| PlpChunk {
                read,
                reached_end: true,
                known_total,
                total_read,
            },
        )))
    }

    /// Attempts to finish the positioned row through `writer` from bytes already
    /// buffered by the transport.
    ///
    /// `false` means the buffered prefix was consumed and the same writer must be
    /// passed to [`Self::finish_row_into`] to decode the remainder.
    pub fn try_finish_row_into<W>(&mut self, writer: &mut W) -> TdsResult<bool>
    where
        W: RowWriter + Send + ?Sized,
    {
        self.report_interrupted_call()?;
        let result = self.try_finish_row_into_inner(writer);
        self.end_walk_on_try_read_error(result)
    }

    pub(super) fn try_finish_row_into_inner<W>(&mut self, writer: &mut W) -> TdsResult<bool>
    where
        W: RowWriter + Send + ?Sized,
    {
        if self
            .cancel_handle
            .as_ref()
            .is_some_and(|handle| handle.cancel_token.is_cancelled())
        {
            return Ok(false);
        }

        let start = self.request_timeout_start();
        let complete = match &mut self.active_row_read_state {
            ActiveRowReadState::RowPaused(pause_state) => self
                .transport
                .try_read_buffered_row_into(pause_state, writer)
                .map_err(Self::buffered_read_error)?,
            ActiveRowReadState::PlpPaused(_) => return Ok(false),
            ActiveRowReadState::Idle => {
                return Err(UsageError(
                    "try_finish_row_into called without a positioned row".to_string(),
                ));
            }
        };
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }
        if complete {
            if let ActiveRowReadState::RowPaused(pause_state) =
                std::mem::replace(&mut self.active_row_read_state, ActiveRowReadState::Idle)
            {
                self.keep_row_pause(pause_state);
            }
            writer.end_row();
        }
        Ok(complete)
    }

    /// Attempts to finish an inline row prefix from bytes already buffered.
    pub fn try_finish_row_prefix_into<W>(
        &mut self,
        prefix_len: usize,
        writer: &mut W,
    ) -> TdsResult<bool>
    where
        W: RowWriter + Send + ?Sized,
    {
        self.report_interrupted_call()?;
        let result = self.try_finish_row_prefix_into_inner(prefix_len, writer);
        self.end_walk_on_try_read_error(result)
    }

    pub(super) fn try_finish_row_prefix_into_inner<W>(
        &mut self,
        prefix_len: usize,
        writer: &mut W,
    ) -> TdsResult<bool>
    where
        W: RowWriter + Send + ?Sized,
    {
        if self
            .cancel_handle
            .as_ref()
            .is_some_and(|handle| handle.cancel_token.is_cancelled())
        {
            return Ok(false);
        }
        let start = self.request_timeout_start();
        let complete = match &mut self.active_row_read_state {
            ActiveRowReadState::RowPaused(pause_state) => self
                .transport
                .try_read_buffered_row_prefix_into(pause_state, prefix_len, writer)
                .map_err(Self::buffered_read_error)?,
            ActiveRowReadState::PlpPaused(_) => return Ok(false),
            ActiveRowReadState::Idle => {
                return Err(UsageError(
                    "try_finish_row_prefix_into called without a positioned row".to_string(),
                ));
            }
        };
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }
        Ok(complete)
    }

    /// Returns whether the current result can be consumed as complete rows
    /// without changing the pull cursor's PLP streaming behavior.
    #[inline]
    pub fn current_result_supports_row_into(&self) -> bool {
        let Some(metadata) = self.current_metadata.as_ref() else {
            return false;
        };
        if let Some(cached) = self.buffered_row_support.as_ref()
            && Arc::ptr_eq(metadata, &cached.metadata)
        {
            return cached.whole_row;
        }
        Self::metadata_supports_buffered_rows(metadata)
    }

    /// Returns the contiguous non-PLP prefix eligible for fetch-time capture.
    pub fn current_result_bufferable_prefix_len(&mut self) -> Option<usize> {
        self.buffered_row_support();
        self.buffered_row_support
            .as_ref()
            .and_then(|support| support.prefix_len)
    }

    /// Returns and caches whole-row eligibility for the current metadata allocation.
    pub(super) fn buffered_row_support(&mut self) -> bool {
        let Some(metadata) = self.current_metadata.as_ref() else {
            return false;
        };
        if let Some(cached) = self.buffered_row_support.as_ref()
            && Arc::ptr_eq(metadata, &cached.metadata)
        {
            return cached.whole_row;
        }

        let whole_row = Self::metadata_supports_buffered_rows(metadata);
        let prefix_len = if metadata.cek_table.is_empty()
            && metadata
                .columns
                .iter()
                .all(|column| column.crypto_metadata.is_none())
        {
            metadata
                .columns
                .iter()
                .position(|column| column.is_plp())
                .filter(|prefix_len| *prefix_len > 0)
        } else {
            None
        };
        self.buffered_row_support = Some(Box::new(BufferedRowSupport {
            metadata: Arc::clone(metadata),
            whole_row,
            prefix_len,
        }));
        whole_row
    }

    /// Checks whether every column can use the non-streaming, non-encrypted row path.
    pub(super) fn metadata_supports_buffered_rows(metadata: &ColMetadataToken) -> bool {
        metadata.cek_table.is_empty()
            && metadata
                .columns
                .iter()
                .all(|column| !column.is_plp() && column.crypto_metadata.is_none())
    }

    /// Finishes a row partially consumed by [`Self::try_finish_row_into`].
    pub async fn finish_row_into<W>(&mut self, writer: &mut W) -> TdsResult<()>
    where
        W: RowWriter + Send + ?Sized,
    {
        let mut call = self.primary_read()?;
        let result = call.finish_row_into_impl(writer).await;
        call.complete(result)
    }

    pub(super) async fn finish_row_into_impl<W>(&mut self, writer: &mut W) -> TdsResult<()>
    where
        W: RowWriter + Send + ?Sized,
    {
        let state = std::mem::replace(&mut self.active_row_read_state, ActiveRowReadState::Idle);
        let pause_state = match state {
            ActiveRowReadState::RowPaused(pause_state) => self.unpark_row(pause_state),
            state => {
                self.active_row_read_state = state;
                return Err(UsageError(
                    "finish_row_into called without a resumable positioned row".to_string(),
                ));
            }
        };

        let start = self.request_timeout_start();
        let result = self
            .transport
            .resume_row_into(
                pause_state,
                self.remaining_request_timeout,
                self.cancel_handle.as_ref(),
                ColumnPolicy::DecodeAll,
                writer,
            )
            .await;
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }

        // The arms that fail have consumed row bytes, so a `Continue` walk ends.
        let outcome = match result {
            Ok(RowReadResult::RowWritten) => {
                writer.end_row();
                Ok(())
            }
            Ok(RowReadResult::RowPaused(pause_state)) => {
                self.park_row(pause_state);
                Err(crate::error::Error::ProtocolError(
                    "DecodeAll unexpectedly paused while finishing a row".to_string(),
                ))
            }
            Ok(RowReadResult::PlpPaused(pause_state)) => {
                self.park_plp(pause_state);
                Err(crate::error::Error::ProtocolError(
                    "DecodeAll unexpectedly paused at a PLP value while finishing a row"
                        .to_string(),
                ))
            }
            Ok(RowReadResult::Token(_)) => Err(crate::error::Error::ProtocolError(
                "row continuation returned a control token".to_string(),
            )),
            Err(error) => {
                let error = self.fail_read(error);
                self.abort_pending_prepare_capture();
                Err(error)
            }
        };
        outcome.map_err(|error| self.end_walk_on_read_error(error))
    }

    /// Finishes a partially buffered inline prefix and pauses before its first PLP.
    pub async fn finish_row_prefix_into<W>(
        &mut self,
        prefix_len: usize,
        writer: &mut W,
    ) -> TdsResult<()>
    where
        W: RowWriter + Send + ?Sized,
    {
        let mut call = self.primary_read()?;
        let result = call.finish_row_prefix_into_impl(prefix_len, writer).await;
        call.complete(result)
    }

    pub(super) async fn finish_row_prefix_into_impl<W>(
        &mut self,
        prefix_len: usize,
        writer: &mut W,
    ) -> TdsResult<()>
    where
        W: RowWriter + Send + ?Sized,
    {
        let state = std::mem::replace(&mut self.active_row_read_state, ActiveRowReadState::Idle);
        let pause_state = match state {
            ActiveRowReadState::RowPaused(pause_state) => self.unpark_row(pause_state),
            state => {
                self.active_row_read_state = state;
                return Err(UsageError(
                    "finish_row_prefix_into called without a resumable positioned row".to_string(),
                ));
            }
        };
        let start = self.request_timeout_start();
        let result = self
            .transport
            .resume_row_into(
                pause_state,
                self.remaining_request_timeout,
                self.cancel_handle.as_ref(),
                ColumnPolicy::DecodePrefix(prefix_len),
                writer,
            )
            .await;
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }
        // The arms that fail have consumed row bytes, so a `Continue` walk ends.
        let outcome = match result {
            Ok(RowReadResult::RowPaused(pause_state))
                if pause_state.next_column_index == prefix_len =>
            {
                self.park_row(pause_state);
                Ok(())
            }
            Ok(RowReadResult::RowPaused(pause_state)) => {
                self.park_row(pause_state);
                Err(crate::error::Error::ProtocolError(
                    "Inline prefix decode paused at the wrong column".to_string(),
                ))
            }
            Ok(RowReadResult::RowWritten) => Err(crate::error::Error::ProtocolError(
                "Inline prefix decode consumed the complete row".to_string(),
            )),
            Ok(RowReadResult::PlpPaused(pause_state)) => {
                self.park_plp(pause_state);
                Err(crate::error::Error::ProtocolError(
                    "Inline prefix decode consumed the PLP header".to_string(),
                ))
            }
            Ok(RowReadResult::Token(_)) => Err(crate::error::Error::ProtocolError(
                "Inline prefix continuation returned a control token".to_string(),
            )),
            Err(error) => {
                let error = self.fail_read(error);
                self.abort_pending_prepare_capture();
                Err(error)
            }
        };
        outcome.map_err(|error| self.end_walk_on_read_error(error))
    }

    /// Pulls column `target` (0-based) of the currently positioned row,
    /// skipping any intervening columns (ODBC `SQLGetData`). Forward-only:
    /// `target` must be at or after the cursor's next undecoded column.
    ///
    /// Returns:
    /// - [`CursorColumn::Value`] with the decoded value for non-PLP columns,
    /// - [`CursorColumn::PlpStreaming`] when `target` is a PLP column whose
    ///   bytes must be pulled via [`read_active_plp_chunk`](Self::read_active_plp_chunk),
    /// - [`CursorColumn::AlreadyConsumed`] if `target` was already read or skipped
    ///   while the row remains positioned,
    /// - [`CursorColumn::RowEnded`] when no row is positioned.
    ///
    /// Use this directly, or after [`Self::try_read_row_column`] returns
    /// [`CursorPoll::Pending`].
    ///
    /// # Errors
    ///
    /// Returns `UsageError` when `target` is out of range **and** a row is
    /// still positioned with unread columns (partially read). When no row is
    /// positioned -- including after the final column has been read -- an
    /// out-of-range or backward `target` yields [`CursorColumn::RowEnded`]
    /// instead of an error.
    ///
    /// # Notes
    ///
    /// Reading the final column advances the cursor to idle, so a subsequent
    /// backward or out-of-range request returns [`CursorColumn::RowEnded`]. A
    /// caller that needs to distinguish "I rewound past the last column" from
    /// "no row is positioned" must track the column it last read itself (as the
    /// ODBC layer does).
    ///
    /// A `true` return from [`next_row_cursor`](Self::next_row_cursor) does not
    /// guarantee `read_row_column(0)` yields a value: a zero-column row is
    /// positioned with a column count of 0, so `read_row_column(0)` is
    /// out-of-range and returns `UsageError`.
    // Avoid a span for every SQLGetData column; row and token events retain observability.
    pub async fn read_row_column(&mut self, target: usize) -> TdsResult<CursorColumn> {
        let mut call = self.primary_read()?;
        let result = call.read_row_column_impl(target).await;
        call.complete(result)
    }

    pub(super) async fn read_row_column_impl(&mut self, target: usize) -> TdsResult<CursorColumn> {
        let mut capture = ColumnCapture::default();
        let read = self.read_row_column_into_impl(target, &mut capture).await?;
        captured_column(capture, read, target).map_err(|error| self.end_walk_on_read_error(error))
    }

    /// [`Self::read_row_column`] decoding the value into `writer`, under its
    /// column index, instead of returning it, so a caller that keeps its own
    /// storage does not materialize the value.
    ///
    /// The writer is called only for [`ColumnRead::Written`], and never
    /// receives [`RowWriter::end_row`]. Errors are those of
    /// [`Self::read_row_column`].
    pub async fn read_row_column_into<W>(
        &mut self,
        target: usize,
        writer: &mut W,
    ) -> TdsResult<ColumnRead>
    where
        W: RowWriter + Send + ?Sized,
    {
        let mut call = self.primary_read()?;
        let result = call.read_row_column_into_impl(target, writer).await;
        call.complete(result)
    }

    pub(super) async fn read_row_column_into_impl<W>(
        &mut self,
        target: usize,
        writer: &mut W,
    ) -> TdsResult<ColumnRead>
    where
        W: RowWriter + Send + ?Sized,
    {
        match std::mem::replace(&mut self.active_row_read_state, ActiveRowReadState::Idle) {
            ActiveRowReadState::Idle => Ok(ColumnRead::RowEnded),
            ActiveRowReadState::RowPaused(pause_state) => {
                let pause_state = self.unpark_row(pause_state);
                self.resume_to_column(pause_state, target, writer).await
            }
            ActiveRowReadState::PlpPaused(mut plp_state) => {
                self.drain_active_plp(&mut plp_state).await?;
                let pause_state = self.unpark_plp_row(plp_state);
                self.resume_to_column(pause_state, target, writer).await
            }
        }
    }

    pub(super) async fn resume_to_column<W>(
        &mut self,
        pause_state: RowPauseState,
        target: usize,
        writer: &mut W,
    ) -> TdsResult<ColumnRead>
    where
        W: RowWriter + Send + ?Sized,
    {
        let column_count = pause_state.columns().len();
        if target >= column_count {
            // Out-of-range: decoding with ColumnPolicy::DecodeOne(target) would skip
            // every remaining column and report RowWritten, silently consuming
            // the row. Reject without touching the transport and keep the
            // cursor positioned so valid pulls still work. ODBC validates the
            // column index first, so this guards the public API against other
            // callers.
            self.park_row(pause_state);
            return Err(UsageError(format!(
                "read_row_column target column {target} is out of range (row has {column_count} columns)"
            )));
        }

        if target < pause_state.next_column_index {
            // Forward-only: the target column's bytes are already gone. Keep the
            // cursor where it is so later (valid) pulls still work.
            self.park_row(pause_state);
            return Ok(ColumnRead::AlreadyConsumed);
        }

        let start = self.request_timeout_start();
        let result = self
            .transport
            .resume_row_into(
                pause_state,
                self.remaining_request_timeout,
                self.cancel_handle.as_ref(),
                ColumnPolicy::DecodeOne(target),
                writer,
            )
            .await;
        if let Some(start) = start {
            self.update_remaining_timeout(start);
        }
        let result = match result {
            Ok(result) => result,
            Err(error) => return Err(self.fail_read(error)),
        };

        match result {
            RowReadResult::RowPaused(next_pause) => {
                self.park_row(next_pause);
                Ok(ColumnRead::Written)
            }
            RowReadResult::RowWritten => {
                // `target` was the last column; the row is now fully consumed.
                // Advance the cursor to idle — a later out-of-range or backward
                // pull reports `RowEnded`. Callers needing to distinguish a
                // rewind from "no row positioned" track the column themselves.
                self.active_row_read_state = ActiveRowReadState::Idle;
                Ok(ColumnRead::Written)
            }
            RowReadResult::PlpPaused(plp_state) => {
                let collation = plp_state.collation();
                self.park_plp(plp_state);
                Ok(ColumnRead::PlpStreaming { collation })
            }
            RowReadResult::Token(_) => Err(self.end_walk_on_read_error(
                crate::error::Error::ProtocolError(
                    "Unexpected token while resuming to a target column".to_string(),
                ),
            )),
        }
    }

    /// Drains any partially read current row so the stream is aligned on the
    /// next ROW/NBCROW (or terminating) token. Skips remaining column bytes
    /// without materializing them.
    pub(super) async fn drain_active_row_if_needed(&mut self) -> TdsResult<()> {
        if matches!(self.active_row_read_state, ActiveRowReadState::Idle) {
            return Ok(());
        }

        // Whatever is parked is being discarded now (as an abandoned row, not
        // handed to a caller), so a stale peek can no longer be honored.
        self.row_already_positioned = false;

        // A cancelled drain still reports the cancellation, as the async read would.
        if !self.cancel_requested() && self.row_fully_read() {
            self.retire_fully_read_row();
            return Ok(());
        }

        // Mixing the pull and push APIs is rare. Keep that large continuation
        // out of every ordinary row-fetch future, paying only on this recovery path.
        Box::pin(self.drain_active_row()).await
    }

    pub(super) async fn drain_active_row(&mut self) -> TdsResult<()> {
        match std::mem::replace(&mut self.active_row_read_state, ActiveRowReadState::Idle) {
            ActiveRowReadState::Idle => Ok(()),
            ActiveRowReadState::RowPaused(pause_state) => {
                let pause_state = self.unpark_row(pause_state);
                let mut sink = DiscardRowWriter;
                self.resume_row_loop(pause_state, ColumnPolicy::SkipAll, &mut sink)
                    .await?;
                Ok(())
            }
            ActiveRowReadState::PlpPaused(mut plp_state) => {
                self.drain_active_plp(&mut plp_state).await?;
                let pause_state = self.unpark_plp_row(plp_state);
                let mut sink = DiscardRowWriter;
                self.resume_row_loop(pause_state, ColumnPolicy::SkipAll, &mut sink)
                    .await?;
                Ok(())
            }
        }
    }

    /// Reads and discards all remaining bytes of an active PLP stream.
    ///
    /// The scratch buffer is heap-allocated rather than a stack array: it is live
    /// across the await below, so a stack array would be stored inline in this
    /// future and propagate into every caller that awaits it — `read_row_column`
    /// directly, plus `drain_rows`, `next_row_into` and `next_row_cursor` via
    /// `drain_active_row`. Abandoning a partially read PLP column is rare and
    /// already network-bound, so one allocation there is negligible; an 8 KiB
    /// per-row state machine is not.
    pub(super) async fn drain_active_plp(
        &mut self,
        plp_state: &mut PlpPauseState,
    ) -> TdsResult<()> {
        if plp_state.reached_end() {
            return Ok(());
        }
        let mut buffer = vec![0u8; 8192];
        while !plp_state.reached_end() {
            let start = Instant::now();
            let read = self
                .transport
                .read_active_plp_bytes(
                    plp_state,
                    self.remaining_request_timeout,
                    self.cancel_handle.as_ref(),
                    &mut buffer,
                )
                .await;
            self.update_remaining_timeout(start);
            let read = match read {
                Ok(read) => read,
                Err(error) => return Err(self.fail_read(error)),
            };

            if read == 0 && !plp_state.reached_end() {
                return Err(
                    self.end_walk_on_read_error(crate::error::Error::ProtocolError(
                        "Active PLP drain made no progress before end-of-stream".to_string(),
                    )),
                );
            }
        }
        Ok(())
    }

    pub(super) async fn resume_row_loop<W>(
        &mut self,
        pause_state: RowPauseState,
        plan: ColumnPolicy,
        writer: &mut W,
    ) -> TdsResult<bool>
    where
        W: RowWriter + Send + ?Sized,
    {
        let current = pause_state;
        let start = Instant::now();
        let result = self
            .transport
            .resume_row_into(
                current,
                self.remaining_request_timeout,
                self.cancel_handle.as_ref(),
                plan,
                writer,
            )
            .await;
        self.update_remaining_timeout(start);
        let result = match result {
            Ok(result) => result,
            Err(error) => return Err(self.fail_read(error)),
        };
        match result {
            RowReadResult::RowWritten => {
                writer.end_row();
                info!("Row Received");
                Ok(true)
            }
            RowReadResult::RowPaused(next_pause) => {
                self.park_row(next_pause);
                Ok(true)
            }
            RowReadResult::PlpPaused(plp_state) => {
                self.park_plp(plp_state);
                Ok(true)
            }
            RowReadResult::Token(token) => {
                let handled = match self.handle_row_read_token(token).await {
                    Ok(handled) => handled,
                    Err(error) => return Err(self.end_walk_on_read_error(error)),
                };
                if let Some(has_row) = handled {
                    Ok(has_row)
                } else {
                    // This should not happen in normal resume flow; keep as a defensive guard.
                    Err(
                        self.end_walk_on_read_error(crate::error::Error::ProtocolError(
                            "Unexpected token during row resume".to_string(),
                        )),
                    )
                }
            }
        }
    }

    pub(super) async fn handle_row_read_token(&mut self, token: Tokens) -> TdsResult<Option<bool>> {
        self.observe_prepared_batch_done(&token)?;
        // Once a statement error has been collected under `Continue`, the server
        // feeds this loop until the row set's DONE; bound it like the look-ahead
        // between results. Rows do not pass through here, so a long row set is
        // not counted.
        if !self.row_set_errors.is_empty() {
            self.row_set_error_tokens += 1;
            if self.row_set_error_tokens > MAX_TOKENS_AFTER_STATEMENT_ERROR {
                return Err(
                    self.abandon_failed_statement(Self::too_many_tokens_after_statement_error())
                );
            }
        }
        match token {
            Tokens::DoneInProc(done) => self.handle_row_done(done, true),
            Tokens::DoneProc(done) | Tokens::Done(done) => self.handle_row_done(done, false),
            Tokens::Order(order_token) => {
                info!(?order_token);
                Ok(None)
            }
            Tokens::EnvChange(env_change) => {
                info!(?env_change);
                self.apply_env_change_token(&env_change)?;
                Ok(None)
            }
            Tokens::SessionState(session_state) => {
                self.apply_session_state_token(&session_state)?;
                Ok(None)
            }
            Tokens::ReturnValue(return_value_token) => {
                let return_value = self.finalize_return_value(return_value_token)?;
                self.push_return_value(return_value);
                Ok(None)
            }
            Tokens::Error(error_token) => {
                info!(?error_token);
                // Ahead of the `Continue` check: a prepared batch reports errors
                // on the row, which is also all `read_prepared_batch_result` does,
                // so returning it here as well would both double-report and make
                // the channel depend on whether the statement returned a result set.
                if self.prepared_batch.is_some() {
                    self.record_error_token(&error_token);
                    return Ok(None);
                }
                let error = self.record_error_token(&error_token);
                if self.continues_after(&error_token) {
                    if self.row_set_errors.len() >= MAX_ERRORS_PER_FAILED_STATEMENT {
                        return Err(self
                            .abandon_failed_statement(Self::too_many_errors_for_one_statement()));
                    }
                    self.row_set_error_bytes += Self::error_text_bytes(&error);
                    if self.row_set_error_bytes > MAX_ERROR_TEXT_BYTES_PER_FAILED_STATEMENT {
                        return Err(self.abandon_failed_statement(
                            Self::too_much_error_text_for_one_statement(),
                        ));
                    }
                    // A failed statement can send several ERROR tokens before the
                    // DONE that ends its row set. Collect them here and return
                    // them together from that DONE (see `handle_row_done`), so the
                    // statement fails once, with every diagnostic. Rows cannot be
                    // put back once decoded, so this path collects rather than
                    // looking ahead as `advance_to_result_boundary` does.
                    self.row_set_errors.push(error);
                    self.statement_error_completion_pending = true;
                    return Ok(None);
                }
                let mut all_errors = self.take_row_set_errors();
                all_errors.push(error);
                let drain_result = self.drain_stream().await;
                // Reset batch state before propagating: the error terminates the
                // batch regardless of whether the drain fully consumed it, so a
                // subsequent `close_query` / `advance` does not block trying to
                // read a stream we have given up on.
                self.execution_context.set_has_open_batch(false);
                self.abort_mars_batch_env_if_dirty();
                self.current_result_set_has_been_read_till_end = true;
                self.current_metadata = None;
                match drain_result {
                    Ok(drain_errors) => all_errors.extend(drain_errors),
                    Err(e) => {
                        warn!(error = ?e, "Drain after statement error failed; retiring the connection");
                        // Mirrors the ERROR arm in `advance_to_result_boundary`:
                        // the SQL error still surfaces, but a stream we gave up on
                        // must not be handed back to a pool as `SqlServerError`.
                        self.retire_after_failed_drain(&e);
                    }
                }
                Err(crate::error::Error::from_sql_errors(all_errors))
            }
            Tokens::ColMetadata(_) => Err(crate::error::Error::UsageError(
                "Unexpected ColMetadata token encountered while reading rows. \
                     This typically indicates the API was not used correctly - \
                     you may need to call advance_to_rows() to advance to the next result set."
                    .to_string(),
            )),
            Tokens::Info(info_token) => {
                info!(?info_token);
                self.capture_info_message(&info_token);
                Ok(None)
            }
            Tokens::TabName | Tokens::ColInfo => Ok(None),
            // Classification is read with its COLMETADATA (see
            // `read_result_set_classification`); one reaching the row loop was
            // not attached there, and attaching it now could pair it with rows
            // already returned.
            Tokens::DataClassification(_) => Ok(None),
            _ => Err(crate::error::Error::ProtocolError(format!(
                "Unexpected token while finding the next row: {token:?}"
            ))),
        }
    }

    pub(super) fn handle_row_done(
        &mut self,
        done: DoneToken,
        ended_with_done_in_proc: bool,
    ) -> TdsResult<Option<bool>> {
        info!("done while get_next_row: {:?}", done);

        // A prepared batch carries its errors and counts in `PreparedBatchResult`;
        // only row-producing rows reach here, so taking them from this DONE too
        // would double-report and make the channel depend on the result shape.
        if self.prepared_batch.is_none() {
            self.validate_done_error(&done, ended_with_done_in_proc)?;
            // This DONE closes a row set, so its count is the row count even when
            // tagged `SQLSELECT` — that tag is only bogus on variable assignment.
            self.last_result_row_count = done.has_count().then_some(done.row_count);
        }

        let count = self.count_map.entry(done.cur_cmd).or_insert(0);
        *count = count.saturating_add(done.row_count);
        self.current_result_set_has_been_read_till_end = true;
        self.current_result_ended_with_done_in_proc = ended_with_done_in_proc;
        let has_more = done.has_more() || self.prepared_batch.is_some();
        if !has_more {
            info!("No more rows for current command: {:?}", done.cur_cmd);
            self.execution_context.set_has_open_batch(false);
        }
        // Errors collected from the row set under `Continue` are returned now,
        // together, once the DONE that ends it has been processed: the row set is
        // closed and the batch state reflects the DONE's MORE flag. The failed
        // row set's count is not reported; its outcome is the `Err`.
        if !self.row_set_errors.is_empty() {
            self.last_result_row_count = None;
            if !has_more {
                self.abort_mars_batch_env_if_dirty();
            }
            return Err(crate::error::Error::from_sql_errors(
                self.take_row_set_errors(),
            ));
        }
        if !has_more {
            self.commit_mars_batch_env_if_dirty();
        }
        self.release_mars_primary_session_if_clean();
        Ok(Some(false))
    }
}
