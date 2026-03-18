use crate::mesh::Mesh;
use std::sync::Arc;
use std::time::Duration;

/// Run a periodic health check loop. Removes peers whose QUIC connections are closed.
pub async fn run_health_monitor(mesh: Arc<Mesh>, interval: Duration) {
    loop {
        tokio::time::sleep(interval).await;

        let mut to_remove = Vec::new();

        {
            let peers = mesh.peers_snapshot().await;
            for (key, peer) in &peers {
                // Quinn connections expose close_reason() when closed
                if peer.connection.close_reason().is_some() {
                    tracing::info!(
                        "Peer '{}' at {} disconnected, removing",
                        peer.capabilities.node_name,
                        peer.addr
                    );
                    to_remove.push(*key);
                }
            }
        }

        if !to_remove.is_empty() {
            mesh.remove_peers(&to_remove).await;
        }
    }
}
