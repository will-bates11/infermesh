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

        // Cheap Arc clone: acquires the read lock only long enough to bump refcount.
        let snapshot = mesh.peers_snapshot().await;

        let disconnected: Vec<_> = snapshot
            .iter()
            .filter(|(_, peer)| peer.connection.close_reason().is_some())
            .map(|(&key, peer)| {
                (
                    key,
                    peer.addr,
                    peer.public_key,
                    peer.capabilities.node_name.clone(),
                    // Identify the specific dead connection so a concurrent
                    // reconnect that replaces it is not evicted by mistake.
                    peer.connection.stable_id(),
                )
            })
            .collect();

        for (key, addr, public_key, node_name, dead_stable_id) in disconnected {
            tracing::info!(
                peer = %node_name,
                addr = %addr,
                "peer disconnected, attempting reconnect"
            );

            // Remove from active map so routing skips this peer immediately,
            // but only if it is still the dead connection we observed.
            mesh.remove_peer_active_only(&key, dead_stable_id).await;

            if mesh
                .try_reconnect(addr, public_key, RECONNECT_TIMEOUT)
                .await
            {
                tracing::info!(peer = %node_name, addr = %addr, "reconnected to peer");
            } else {
                tracing::warn!(
                    peer = %node_name,
                    addr = %addr,
                    "could not reconnect to peer; will retry next cycle"
                );
                // Keep peer in the file so it is retried on the next cycle.
                mesh.retain_peer_in_file(addr, public_key, &node_name).await;
            }
        }

        // Dial every saved peer that is not connected: one that just failed
        // above, one that was already down on an earlier cycle, and one that
        // was unreachable when this node started.
        Arc::clone(&mesh).retry_saved_peers(RECONNECT_TIMEOUT).await;
    }
}
