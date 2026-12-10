// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::core::TdsResult;
use crate::io::packet_writer::PacketWriter;
use crate::message::messages::{PacketType, Request};
use async_trait::async_trait;

pub(crate) struct AttentionRequest {}

impl AttentionRequest {
    pub fn new() -> Self {
        AttentionRequest {}
    }
}

#[async_trait]
impl Request for AttentionRequest {
    fn packet_type(&self) -> PacketType {
        PacketType::Attention
    }

    async fn serialize<'a, 'b>(&'a self, packet_writer: &'a mut PacketWriter<'b>) -> TdsResult<()>
    where
        'b: 'a,
    {
        // An attention signal carries no data (MS-TDS 2.2.3.1.1).
        packet_writer.finalize_without_data().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::packet_writer::tests::MockNetworkWriter;
    use crate::io::reader_writer::NetworkWriter;
    use crate::message::messages::ResetConnectionMode;

    /// An attention signal carries no data (MS-TDS 2.2.3.1.1), so the message is
    /// the 8-byte packet header alone, and it leaves a pending reset to the next
    /// request (MS-TDS 2.2.3.1.2).
    #[tokio::test]
    async fn an_attention_is_its_packet_header_alone() {
        // Type 6, Status EOM, Length 8 (big-endian), SPID 0, PacketID 1, Window 0.
        const ATTENTION: [u8; 8] = [0x06, 0x01, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00];
        for pending in [ResetConnectionMode::None, ResetConnectionMode::Reset] {
            let mut mock = MockNetworkWriter::new(4096);
            mock.set_reset_mode(pending);
            let attention = AttentionRequest::new();
            let mut packet_writer = attention.create_packet_writer(&mut mock, None, None);
            attention.serialize(&mut packet_writer).await.unwrap();
            assert_eq!(mock.data, ATTENTION, "{pending:?} pending");
            assert_eq!(mock.take_reset_mode(), pending);
        }
    }
}
