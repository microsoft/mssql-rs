// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Reuses the parsed COLMETADATA that a re-executed statement receives again.

use std::sync::Arc;

use crate::connection::transport::buffers::TdsReadBuffer;
use crate::token::tokens::ColMetadataToken;

/// Largest payload kept. Bounds the copy each connection retains until its
/// next result set.
const MAX_PAYLOAD_BYTES: usize = 16 * 1024;

/// The last COLMETADATA payload, the bytes after the token type, with what it
/// parsed to.
///
/// The parser reads the payload left to right and decides where it ends only
/// from bytes it has already consumed; its only other input is whether Always
/// Encrypted was negotiated. So buffered bytes that start with the cached
/// payload, under the same setting, hold exactly that token and parse to
/// `metadata`.
#[derive(Debug)]
pub(crate) struct ColMetadataCache {
    payload: Vec<u8>,
    column_encryption_supported: bool,
    metadata: Arc<ColMetadataToken>,
}

impl ColMetadataCache {
    /// Consumes the cached payload from the front of `buffer` and returns its
    /// metadata, or leaves `buffer` untouched when the payload is not there.
    pub(crate) fn take(
        &self,
        buffer: &mut TdsReadBuffer,
        column_encryption_supported: bool,
    ) -> Option<Arc<ColMetadataToken>> {
        if self.column_encryption_supported != column_encryption_supported
            || !buffer.get_buffered_slice().starts_with(&self.payload)
        {
            return None;
        }
        buffer.consume_bytes(self.payload.len()).ok()?;
        Some(Arc::clone(&self.metadata))
    }

    /// EXPERIMENT (sync spike): whether [`Self::take`] would hit on `payload`,
    /// the bytes after the token type, without consuming anything.
    pub(crate) fn matches(&self, payload: &[u8], column_encryption_supported: bool) -> bool {
        self.column_encryption_supported == column_encryption_supported
            && payload.starts_with(&self.payload)
    }

    /// EXPERIMENT (sync spike): the cached payload's length.
    pub(crate) fn payload_len(&self) -> usize {
        self.payload.len()
    }

    /// Makes `payload`, which just parsed to `metadata`, the entry in `slot`,
    /// or empties `slot` when the payload must not be reused.
    pub(crate) fn store(
        slot: &mut Option<Box<Self>>,
        payload: &[u8],
        column_encryption_supported: bool,
        metadata: &Arc<ColMetadataToken>,
    ) {
        if !Self::is_cacheable(payload, metadata) {
            *slot = None;
            return;
        }
        match slot.as_deref_mut() {
            Some(cache) => {
                cache.payload.clear();
                // Amortized growth could double the retained capacity past the cap.
                cache.payload.reserve_exact(payload.len());
                cache.payload.extend_from_slice(payload);
                cache.column_encryption_supported = column_encryption_supported;
                cache.metadata = Arc::clone(metadata);
            }
            None => {
                *slot = Some(Box::new(Self {
                    payload: payload.to_vec(),
                    column_encryption_supported,
                    metadata: Arc::clone(metadata),
                }));
            }
        }
    }

    /// An empty payload would match every later token. Always Encrypted
    /// metadata is never shared: the cell decryptor is memoized per metadata
    /// allocation, and sharing one across executions would skip re-resolving
    /// keys.
    fn is_cacheable(payload: &[u8], metadata: &ColMetadataToken) -> bool {
        !payload.is_empty()
            && payload.len() <= MAX_PAYLOAD_BYTES
            && metadata.cek_table.is_empty()
            && metadata
                .columns
                .iter()
                .all(|column| column.crypto_metadata.is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::metadata::CekTableEntry;
    use crate::test_client_support::int_columns;

    fn metadata() -> Arc<ColMetadataToken> {
        Arc::new(ColMetadataToken {
            column_count: 1,
            columns: int_columns(1),
            cek_table: Vec::new(),
        })
    }

    fn buffer_holding(bytes: &[u8]) -> TdsReadBuffer {
        let mut buffer = TdsReadBuffer::new(MAX_PAYLOAD_BYTES * 2);
        buffer.working_buffer[..bytes.len()].copy_from_slice(bytes);
        buffer.reset_to_length(bytes.len());
        buffer
    }

    fn cached(payload: &[u8], column_encryption_supported: bool) -> Box<ColMetadataCache> {
        let mut slot = None;
        ColMetadataCache::store(&mut slot, payload, column_encryption_supported, &metadata());
        slot.expect("payload is cacheable")
    }

    #[test]
    fn take_consumes_exactly_the_cached_payload() {
        let cache = cached(&[1, 2, 3], false);
        let mut buffer = buffer_holding(&[1, 2, 3, 9]);

        let taken = cache.take(&mut buffer, false).unwrap();

        assert!(Arc::ptr_eq(&taken, &cache.metadata));
        assert_eq!(buffer.get_buffered_slice(), &[9]);
    }

    #[test]
    fn take_leaves_the_buffer_alone_on_a_miss() {
        let cache = cached(&[1, 2, 3], false);
        for (bytes, column_encryption_supported) in [
            (&[1, 2, 3][..], true),
            (&[1, 2, 4][..], false),
            (&[1, 2][..], false),
        ] {
            let mut buffer = buffer_holding(bytes);
            assert!(
                cache
                    .take(&mut buffer, column_encryption_supported)
                    .is_none()
            );
            assert_eq!(buffer.get_buffered_slice(), bytes);
        }
    }

    #[test]
    fn payloads_over_the_cap_are_not_cached() {
        let mut slot = Some(cached(&[7; MAX_PAYLOAD_BYTES - 1], false));
        ColMetadataCache::store(&mut slot, &[7; MAX_PAYLOAD_BYTES], false, &metadata());
        let payload = &slot.as_ref().unwrap().payload;
        assert_eq!(payload.len(), MAX_PAYLOAD_BYTES);
        assert!(
            payload.capacity() <= MAX_PAYLOAD_BYTES,
            "{}",
            payload.capacity()
        );

        ColMetadataCache::store(&mut slot, &[7; MAX_PAYLOAD_BYTES + 1], false, &metadata());
        assert!(slot.is_none());
    }

    #[test]
    fn empty_and_encrypted_payloads_are_not_cached() {
        let encrypted = Arc::new(ColMetadataToken {
            cek_table: vec![CekTableEntry {
                database_id: 1,
                cek_id: 1,
                cek_version: 1,
                cek_md_version: [0; 8],
                encrypted_cek_values: Vec::new(),
            }],
            ..(*metadata()).clone()
        });
        for (payload, metadata) in [(&[][..], metadata()), (&[1][..], encrypted)] {
            let mut slot = Some(cached(&[2], false));
            ColMetadataCache::store(&mut slot, payload, false, &metadata);
            assert!(slot.is_none());
        }
    }
}
