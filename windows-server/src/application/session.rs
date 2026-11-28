use std::sync::{Arc, atomic::Ordering};

use anyhow::Context;
use audio_stream_transport::CONTROL_TIMEOUT;
use quinn::{Connection, VarInt};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{
    audio::{PcmBlock, transmission::AudioTransmissionGate},
    network::server::{self, Handshake, StreamCounters},
};

use super::{
    hub::CaptureHub,
    registry::{ReceiverRegistry, Reconnect},
};

/// Serves one receiver for as long as its QUIC connection lives.
///
/// Every receiver owns its handshake, packet duration, sequence counter and
/// counters, so a slow or lossy phone only degrades its own stream. The
/// captured audio itself comes from the shared [`CaptureHub`].
pub async fn run(
    connection: Connection,
    hub: CaptureHub,
    registry: ReceiverRegistry,
    server_shutdown: CancellationToken,
    transmission: AudioTransmissionGate,
) -> anyhow::Result<()> {
    let peer = connection.remote_address();
    let session_stop = server_shutdown.child_token();
    let setup = async {
        let handshake =
            tokio::time::timeout(CONTROL_TIMEOUT, server::perform_handshake(&connection))
                .await
                .context("receiver handshake timed out")??;
        let capture = hub
            .subscribe()
            .await
            .context("could not subscribe the receiver to shared capture")?;
        Ok::<_, anyhow::Error>((handshake, capture))
    };
    let setup = tokio::select! {
        () = session_stop.cancelled() => return Ok(()),
        setup = setup => setup,
    };
    let (handshake, (blocks, capture_stop)) = match setup {
        Ok(setup) => setup,
        Err(error) => {
            connection.close(VarInt::from_u32(0), b"stream setup failed");
            return Err(error);
        }
    };

    let counters = Arc::new(StreamCounters::default());
    let result = serve(
        &connection,
        &registry,
        session_stop,
        handshake,
        (blocks, capture_stop),
        counters.clone(),
        transmission,
    )
    .await;
    connection.close(VarInt::from_u32(0), b"stream stopped");
    hub.unsubscribe().await;

    info!(
        peer = %peer,
        packets = counters.packets_sent.load(Ordering::Relaxed),
        network_dropped = counters.packets_dropped.load(Ordering::Relaxed),
        capture_dropped = hub.dropped_blocks(),
        "receiver stream stopped"
    );
    println!(
        "Client disconnected. Packets: {}  Dropped: {}",
        counters.packets_sent.load(Ordering::Relaxed),
        counters.packets_dropped.load(Ordering::Relaxed),
    );
    result
}

async fn serve(
    connection: &Connection,
    registry: &ReceiverRegistry,
    stop: CancellationToken,
    handshake: Handshake,
    (blocks, capture_stop): (broadcast::Receiver<Arc<PcmBlock>>, CancellationToken),
    counters: Arc<StreamCounters>,
    transmission: AudioTransmissionGate,
) -> anyhow::Result<()> {
    let Handshake {
        mut writer,
        mut reader,
        frame_duration_ms,
        reconnect_token,
        attempt,
    } = handshake;
    let (control_sender, control_receiver) = tokio::sync::mpsc::channel(16);
    let guard = registry.register_session(
        connection.remote_address(),
        control_sender.clone(),
        Some(Reconnect {
            token: reconnect_token,
            attempt,
            stop: stop.clone(),
        }),
    )?;
    let playback = registry.playback_gate(guard.id());
    let stream = async {
        server::start_stream(&mut writer, frame_duration_ms).await?;
        println!(
            "\nClient connected:\n{}\n\nStreaming...",
            connection.remote_address()
        );
        tokio::select! {
            () = server::process_control_messages(&mut reader, &mut writer, connection, &stop, control_receiver, registry, guard.id()) => Ok(()),
            result = server::send_datagrams(connection.clone(), blocks, frame_duration_ms, stop.clone(), counters, transmission, server::ReceiverOutput { controls: control_sender, playback }) => Ok(result?),
        }
    };
    tokio::select! {
        () = stop.cancelled() => Ok(()),
        () = capture_stop.cancelled() => anyhow::bail!("shared capture has stopped"),
        result = stream => result,
    }
}
