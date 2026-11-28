use bytes::Bytes;
use quinn::Connection;

use audio_stream_protocol::AudioPacket;

use crate::TransportError;

pub struct DatagramSender {
    connection: Connection,
}

pub struct DatagramReceiver {
    connection: Connection,
}

impl DatagramSender {
    pub fn new(connection: Connection) -> Result<Self, TransportError> {
        if connection.max_datagram_size().is_none() {
            return Err(TransportError::DatagramUnsupported);
        }
        Ok(Self { connection })
    }

    pub fn max_payload_len(&self) -> usize {
        self.connection
            .max_datagram_size()
            .unwrap_or_default()
            .saturating_sub(audio_stream_protocol::AUDIO_PACKET_HEADER_LEN)
    }

    pub fn send(&self, packet: &AudioPacket) -> Result<(), TransportError> {
        let encoded = packet.encode();
        let allowed = self
            .connection
            .max_datagram_size()
            .ok_or(TransportError::DatagramUnsupported)?;
        let actual = encoded.len();
        if actual > allowed {
            return Err(TransportError::DatagramTooLarge {
                actual,
                maximum: allowed,
            });
        }
        self.connection
            .send_datagram(encoded)
            .map_err(|error| match error {
                quinn::SendDatagramError::UnsupportedByPeer
                | quinn::SendDatagramError::Disabled => TransportError::DatagramUnsupported,
                quinn::SendDatagramError::TooLarge => TransportError::DatagramTooLarge {
                    actual,
                    maximum: self.connection.max_datagram_size().unwrap_or_default(),
                },
                quinn::SendDatagramError::ConnectionLost(error) => error.into(),
            })
    }
}

impl DatagramReceiver {
    pub fn new(connection: Connection) -> Result<Self, TransportError> {
        if connection.max_datagram_size().is_none() {
            return Err(TransportError::DatagramUnsupported);
        }
        Ok(Self { connection })
    }

    pub async fn receive(&self) -> Result<AudioPacket, TransportError> {
        let encoded: Bytes = self
            .connection
            .read_datagram()
            .await
            .map_err(TransportError::from)?;
        AudioPacket::decode(encoded).map_err(|error| TransportError::Quinn(error.to_string()))
    }
}
