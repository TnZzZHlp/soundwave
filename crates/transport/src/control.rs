use std::time::Duration;

use quinn::{RecvStream, SendStream};
use tokio::io::AsyncWriteExt;

use audio_stream_protocol::ControlMessage;

use crate::TransportError;

pub const MAX_CONTROL_MESSAGE_BYTES: usize = 4 * 1024;
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);
const LENGTH_BYTES: usize = 2;

/// Length-delimited postcard writer over a reliable QUIC stream.
pub struct ControlWriter {
    stream: SendStream,
}

/// Length-delimited postcard reader over a reliable QUIC stream.
pub struct ControlReader {
    stream: RecvStream,
    frame: [u8; MAX_CONTROL_MESSAGE_BYTES + LENGTH_BYTES],
    filled: usize,
}

impl ControlWriter {
    pub const fn new(stream: SendStream) -> Self {
        Self { stream }
    }

    pub async fn send(&mut self, message: &ControlMessage) -> Result<(), TransportError> {
        tokio::time::timeout(CONTROL_TIMEOUT, self.send_frame(message))
            .await
            .map_err(|_| TransportError::ControlTimeout)?
    }

    async fn send_frame(&mut self, message: &ControlMessage) -> Result<(), TransportError> {
        let encoded = message
            .encode()
            .map_err(|error| TransportError::Quinn(error.to_string()))?;
        if encoded.len() > MAX_CONTROL_MESSAGE_BYTES {
            return Err(TransportError::ControlMessageTooLarge {
                actual: encoded.len(),
                maximum: MAX_CONTROL_MESSAGE_BYTES,
            });
        }
        let length =
            u16::try_from(encoded.len()).map_err(|_| TransportError::ControlMessageTooLarge {
                actual: encoded.len(),
                maximum: MAX_CONTROL_MESSAGE_BYTES,
            })?;
        self.stream
            .write_all(&length.to_be_bytes())
            .await
            .map_err(|error| TransportError::Quinn(error.to_string()))?;
        self.stream
            .write_all(&encoded)
            .await
            .map_err(|error| TransportError::Quinn(error.to_string()))?;
        self.stream
            .flush()
            .await
            .map_err(|error| TransportError::Quinn(error.to_string()))
    }
}

impl ControlReader {
    pub const fn new(stream: RecvStream) -> Self {
        Self {
            stream,
            frame: [0; MAX_CONTROL_MESSAGE_BYTES + LENGTH_BYTES],
            filled: 0,
        }
    }

    pub async fn receive(&mut self) -> Result<ControlMessage, TransportError> {
        self.read_to(LENGTH_BYTES).await?;
        let length = usize::from(u16::from_be_bytes([self.frame[0], self.frame[1]]));
        if length > MAX_CONTROL_MESSAGE_BYTES {
            return Err(TransportError::ControlMessageTooLarge {
                actual: length,
                maximum: MAX_CONTROL_MESSAGE_BYTES,
            });
        }

        let end = LENGTH_BYTES + length;
        self.read_to(end).await?;
        self.filled = 0;
        ControlMessage::decode(&self.frame[LENGTH_BYTES..end])
            .map_err(|error| TransportError::Quinn(error.to_string()))
    }

    async fn read_to(&mut self, end: usize) -> Result<(), TransportError> {
        while self.filled < end {
            let read = self
                .stream
                .read(&mut self.frame[self.filled..end])
                .await
                .map_err(|error| TransportError::Quinn(error.to_string()))?
                .ok_or_else(|| TransportError::Quinn("control stream ended".into()))?;
            self.filled += read;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use quinn::Endpoint;

    use super::*;
    use crate::{make_pinned_client_config, make_server_config};

    #[tokio::test]
    async fn cancelled_read_preserves_partial_header_and_body() {
        let (config, identity) = make_server_config().unwrap();
        let server = Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let mut client = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client.set_default_client_config(
            make_pinned_client_config(identity.sha256_fingerprint).unwrap(),
        );
        let client_conn = client
            .connect(server.local_addr().unwrap(), "soundwave.local")
            .unwrap();
        let (client_conn, server_conn) = tokio::join!(client_conn, async {
            server.accept().await.unwrap().await.unwrap()
        });
        let client_conn = client_conn.unwrap();

        let (mut send, _) = client_conn.open_bi().await.unwrap();
        let message = ControlMessage::AudioIdle {
            next_sequence: u32::MAX,
        };
        let body = message.encode().unwrap();
        let header = u16::try_from(body.len()).unwrap().to_be_bytes();
        send.write_all(&header[..1]).await.unwrap();
        let (_, recv) = server_conn.accept_bi().await.unwrap();
        let mut reader = ControlReader::new(recv);

        let interrupt = Duration::from_millis(100);
        assert!(
            tokio::time::timeout(interrupt, reader.receive())
                .await
                .is_err()
        );
        assert_eq!(reader.filled, 1);
        send.write_all(&header[1..]).await.unwrap();
        send.write_all(&body[..1]).await.unwrap();
        assert!(
            tokio::time::timeout(interrupt, reader.receive())
                .await
                .is_err()
        );
        assert_eq!(reader.filled, LENGTH_BYTES + 1);
        send.write_all(&body[1..]).await.unwrap();
        let mut writer = ControlWriter::new(send);
        writer.send(&ControlMessage::Stop).await.unwrap();
        assert_eq!(reader.receive().await.unwrap(), message);
        assert_eq!(reader.receive().await.unwrap(), ControlMessage::Stop);
    }
}
