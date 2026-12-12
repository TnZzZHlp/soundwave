use bytes::{Buf, BufMut, Bytes, BytesMut};

use crate::PacketError;

/// Bytes occupied by the fixed audio datagram header.
pub const AUDIO_PACKET_HEADER_LEN: usize = 12;

/// A single real-time audio datagram.
///
/// `sequence` increments once per PCM frame. `timestamp` is the source sample
/// position, not wall-clock time. Header integers are encoded in network byte
/// order (big endian); PCM payload remains little-endian signed 16-bit samples.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioPacket {
    pub sequence: u32,
    pub timestamp: u64,
    pub payload: Bytes,
}

impl AudioPacket {
    pub fn new(sequence: u32, timestamp: u64, payload: impl Into<Bytes>) -> Self {
        Self {
            sequence,
            timestamp,
            payload: payload.into(),
        }
    }

    /// Serializes this packet into the exact wire format used in QUIC datagrams.
    pub fn encode(&self) -> Bytes {
        let mut encoded = BytesMut::with_capacity(AUDIO_PACKET_HEADER_LEN + self.payload.len());
        encoded.put_u32(self.sequence);
        encoded.put_u64(self.timestamp);
        encoded.extend_from_slice(&self.payload);
        encoded.freeze()
    }

    pub fn encode_i16_pcm_into(
        sequence: u32,
        timestamp: u64,
        samples: &[i16],
        buf: &mut BytesMut,
    ) -> Bytes {
        let len = AUDIO_PACKET_HEADER_LEN + size_of_val(samples);
        buf.clear();
        buf.reserve(len);
        buf.put_u32(sequence);
        buf.put_u64(timestamp);
        buf.resize(len, 0);
        for (dst, sample) in buf[AUDIO_PACKET_HEADER_LEN..]
            .chunks_exact_mut(2)
            .zip(samples)
        {
            dst.copy_from_slice(&sample.to_le_bytes());
        }
        buf.split().freeze()
    }

    /// Parses a packet from its wire format.
    pub fn decode(encoded: impl AsRef<[u8]>) -> Result<Self, PacketError> {
        let encoded = encoded.as_ref();
        let (sequence, timestamp) = Self::decode_header(encoded)?;
        Ok(Self {
            sequence,
            timestamp,
            payload: Bytes::copy_from_slice(&encoded[AUDIO_PACKET_HEADER_LEN..]),
        })
    }

    pub fn decode_bytes(mut encoded: Bytes) -> Result<Self, PacketError> {
        let (sequence, timestamp) = Self::decode_header(&encoded)?;
        encoded.advance(AUDIO_PACKET_HEADER_LEN);
        Ok(Self {
            sequence,
            timestamp,
            payload: encoded,
        })
    }

    fn decode_header(mut encoded: &[u8]) -> Result<(u32, u64), PacketError> {
        if encoded.len() < AUDIO_PACKET_HEADER_LEN {
            return Err(PacketError::TooShort {
                actual: encoded.len(),
                minimum: AUDIO_PACKET_HEADER_LEN,
            });
        }

        Ok((encoded.get_u32(), encoded.get_u64()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_round_trip_is_lossless() {
        let packet = AudioPacket::new(
            0x0102_0304,
            0x0102_0304_0506_0708,
            vec![0x34, 0x12, 0x78, 0x56],
        );
        let encoded = packet.encode();

        assert_eq!(
            encoded.as_ref(),
            &[
                0x01, 0x02, 0x03, 0x04, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x34, 0x12,
                0x78, 0x56
            ]
        );
        assert_eq!(AudioPacket::decode(&encoded).unwrap(), packet);
        let mut slab = BytesMut::with_capacity(64);
        let pcm = AudioPacket::encode_i16_pcm_into(
            packet.sequence,
            packet.timestamp,
            &[0x1234, 0x5678],
            &mut slab,
        );
        assert_eq!(pcm, encoded);
        let payload_ptr = pcm[AUDIO_PACKET_HEADER_LEN..].as_ptr();
        let decoded = AudioPacket::decode_bytes(pcm).unwrap();
        assert_eq!(decoded.payload.as_ptr(), payload_ptr);
        assert_eq!(decoded, packet);
    }

    #[test]
    fn too_short_packet_is_rejected() {
        assert!(matches!(
            AudioPacket::decode([1, 2, 3]),
            Err(PacketError::TooShort { .. })
        ));
    }
}
