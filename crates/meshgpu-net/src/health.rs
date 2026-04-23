use crate::mesh::Mesh;
use std::sync::Arc;
use std::time::Duration;

/// Reconnect timeout for each disconnected peer during health check cycles.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Run a periodic health check loop.
///
/// When a peer's QUIC connection is detected as closed, the monitor removes it
/// from the active peers map and immediately attempts to reconnect. If the
/// reconnect succeeds, the peer is restored. If it fails, the peer's info is
/// kept in the saved peers file so the next health check cycle will retry.
pub async fn run_health_monitor(mesh: Arc<Mesh>, interval: Duration) {
    loop {
        tokio::time::sleep(interval).await;

        // Snapshot the peers so we release the read lock before any reconnect.
        let snapshot = mesh.peers_snapshot().await;

        let disconnected: Vec<_> = snapshot
            .into_iter()
            .filter(|(_, peer)| peer.connection.close_reason().is_some())
            .map(|(key, peer)| {
                (
                    key,
                    peer.addr,
                    peer.public_key,
                    peer.capabilities.node_name.clone(),
                )
            })
            .collect();

        for (key, addr, public_key, node_name) in disconnected {
            tracing::info!(
                "Peer '{}' at {} disconnected, attempting reconnect",
                node_name,
                addr
            );

            // Remove from active map so routing skips this peer immediately.
            mesh.remove_peer_active_only(&key).await;

            if mesh
                .try_reconnect(addr, public_key, RECONNECT_TIMEOUT)
                .await
            {
                tracing::info!("Reconnected to peer '{}' at {}", node_name, addr);
            } else {
                tracing::warn!(
                    "Could not reconnect to peer '{}' at {}; will retry next cycle",
                    node_name,
                    addr
                );
                // Keep peer in the file so it is retried on the next cycle.
                mesh.retain_peer_in_file(addr, public_key, &node_name).await;
            }
        }
    }
}
