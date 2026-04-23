use crate::metrics::{MetricsSnapshot, PeerMetrics};
use crate::peer;
use crate::peers_file::{PeersFile, SavedPeer};
use crate::relay;
use crate::transport;
use meshgpu_core::capability::{CapabilityMessage, ModelCapability};
use meshgpu_core::translate::models_match;
use meshgpu_crypto::certs::NodeCert;
use meshgpu_crypto::identity::NodeIdentity;
use meshgpu_crypto::invite::InviteData;
use quinn::{Connection, Endpoint};
use rustls::pki_types::CertificateDer;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::task::JoinSet;

/// A connected peer with its QUIC connection and capabilities.
#[derive(Clone)]
pub struct ConnectedPeer {
    pub connection: Connection,
    pub capabilities: CapabilityMessage,
    pub public_key: [u8; 32],
    pub addr: SocketAddr,
    pub metrics: Arc<PeerMetrics>,
}

/// The mesh manager tracks peers and routes requests.
#[derive(Clone)]
pub struct Mesh {
    identity: Arc<NodeIdentity>,
    endpoint: Endpoint,
    peers: Arc<RwLock<HashMap<[u8; 32], ConnectedPeer>>>,
    our_capabilities: Arc<RwLock<CapabilityMessage>>,
    ollama_url: String,
    data_dir: Option<PathBuf>,
    trusted_keys: Arc<StdRwLock<HashSet<[u8; 32]>>>,
}

impl Mesh {
    /// Create a new mesh manager and start the QUIC endpoint.
    pub async fn new(
        identity: NodeIdentity,
        bind_addr: SocketAddr,
        node_name: String,
        ollama_url: String,
        data_dir: Option<PathBuf>,
    ) -> Result<Self, transport::TransportError> {
        let trusted_keys: Arc<StdRwLock<HashSet<[u8; 32]>>> =
            Arc::new(StdRwLock::new(HashSet::new()));
        let server_config = transport::build_server_config(&identity, Arc::clone(&trusted_keys))?;
        let endpoint = transport::create_endpoint(bind_addr, server_config).await?;

        let capabilities = CapabilityMessage {
            node_name,
            models: Vec::new(),
            accepting_requests: true,
            version: meshgpu_core::capability::PROTOCOL_VERSION,
        };

        Ok(Self {
            identity: Arc::new(identity),
            endpoint,
            peers: Arc::new(RwLock::new(HashMap::new())),
            our_capabilities: Arc::new(RwLock::new(capabilities)),
            ollama_url,
            data_dir,
            trusted_keys,
        })
    }

    /// Update our capabilities (e.g., after querying Ollama for models).
    pub async fn update_capabilities(&self, models: Vec<ModelCapability>) {
        let mut caps = self.our_capabilities.write().await;
        caps.models = models;
    }

    /// Get the local endpoint's address.
    pub fn local_addr(&self) -> SocketAddr {
        self.endpoint
            .local_addr()
            .expect("QUIC endpoint must have a bound address")
    }

    /// Connect to a peer without persisting the peers file.
    /// Used internally when batch-reconnecting saved peers so the file is
    /// written only once after all reconnects complete.
    async fn connect_to_peer_inner(
        &self,
        invite: &InviteData,
    ) -> Result<(), transport::TransportError> {
        let client_config = transport::build_client_config(&self.identity, invite.public_key)?;

        tracing::info!("Connecting to peer at {}...", invite.addr);
        let connection = self
            .endpoint
            .connect_with(client_config, invite.addr, "meshgpu.local")?
            .await?;
        tracing::info!("QUIC connection established with {}", invite.addr);

        let our_caps = self.our_capabilities.read().await.clone();
        let peer_caps = peer::exchange_capabilities(&connection, &our_caps)
            .await
            .map_err(|e| transport::TransportError::Tls(e.to_string()))?;

        tracing::info!(
            "Peer '{}' has {} models: {:?}",
            peer_caps.node_name,
            peer_caps.models.len(),
            peer_caps.models.iter().map(|m| &m.name).collect::<Vec<_>>()
        );

        let connected_peer = ConnectedPeer {
            connection,
            capabilities: peer_caps,
            public_key: invite.public_key,
            addr: invite.addr,
            metrics: Arc::new(PeerMetrics::new()),
        };

        {
            let mut trusted = self
                .trusted_keys
                .write()
                .expect("trusted_keys lock not poisoned");
            trusted.insert(invite.public_key);
        }

        self.peers
            .write()
            .await
            .insert(invite.public_key, connected_peer);
        Ok(())
    }

    /// Connect to a peer using an invite code and persist the peers file.
    pub async fn connect_to_peer(
        &self,
        invite: &InviteData,
    ) -> Result<(), transport::TransportError> {
        self.connect_to_peer_inner(invite).await?;
        self.save_peers().await;
        Ok(())
    }

    /// Accept incoming peer connections (run in a background task).
    pub async fn accept_connections(self: Arc<Self>) {
        tracing::info!("Accepting peer connections on {}", self.local_addr());
        while let Some(incoming) = self.endpoint.accept().await {
            let mesh = Arc::clone(&self);
            tokio::spawn(async move {
                match incoming.await {
                    Ok(connection) => {
                        if let Err(e) = mesh.handle_incoming(connection).await {
                            tracing::error!("Error handling incoming connection: {e}");
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to accept connection: {e}");
                    }
                }
            });
        }
    }

    /// Handle a new incoming QUIC connection.
    async fn handle_incoming(
        &self,
        connection: Connection,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let remote_addr = connection.remote_address();
        tracing::info!("Incoming connection from {remote_addr}");

        let mesh = self.clone();
        let conn = connection.clone();

        tokio::spawn(async move {
            loop {
                match conn.accept_bi().await {
                    Ok((send, mut recv)) => {
                        let mesh_clone = mesh.clone();
                        let conn_clone = conn.clone();
                        let ollama_url = mesh.ollama_url.clone();

                        tokio::spawn(async move {
                            // Read all stream data upfront to detect the stream type.
                            // Relay requests can be up to 32 MB; capability messages are tiny.
                            let data = match recv.read_to_end(32 * 1024 * 1024).await {
                                Ok(d) => d,
                                Err(e) => {
                                    tracing::error!("Failed to read incoming stream: {e}");
                                    return;
                                }
                            };

                            // If the first line deserializes as RelayHeader (has "method" +
                            // "stream"), this is a relay request. Otherwise it is a capability
                            // exchange message.
                            let is_relay = data
                                .iter()
                                .position(|&b| b == b'\n')
                                .and_then(|pos| {
                                    serde_json::from_slice::<relay::RelayHeader>(&data[..pos]).ok()
                                })
                                .is_some();

                            if is_relay {
                                if let Err(e) =
                                    relay::handle_relay_request_data(send, &data, &ollama_url).await
                                {
                                    tracing::error!("Error handling relay: {e}");
                                }
                            } else {
                                let our_caps = mesh_clone.our_capabilities.read().await.clone();
                                match peer::handle_capability_exchange_data(send, &data, &our_caps)
                                    .await
                                {
                                    Ok(peer_caps) => {
                                        tracing::info!(
                                            "Received capabilities from peer '{}'",
                                            peer_caps.node_name
                                        );

                                        // Reject connections where the peer cert cannot be parsed.
                                        let peer_key = match conn_clone.peer_identity().and_then(
                                            |certs: Box<dyn std::any::Any>| {
                                                let certs = certs
                                                    .downcast::<Vec<CertificateDer<'static>>>()
                                                    .ok()?;
                                                certs
                                                    .first()
                                                    .and_then(|c| NodeCert::extract_public_key(c))
                                            },
                                        ) {
                                            Some(k) => k,
                                            None => {
                                                tracing::warn!(
                                                    "Dropping inbound connection from {}: \
                                                     could not extract peer public key",
                                                    remote_addr
                                                );
                                                conn_clone
                                                    .close(0u32.into(), b"no verifiable identity");
                                                return;
                                            }
                                        };

                                        {
                                            let mut trusted = mesh_clone
                                                .trusted_keys
                                                .write()
                                                .expect("trusted_keys lock not poisoned");
                                            trusted.insert(peer_key);
                                        }

                                        let connected_peer = ConnectedPeer {
                                            connection: conn_clone,
                                            capabilities: peer_caps,
                                            public_key: peer_key,
                                            addr: remote_addr,
                                            metrics: Arc::new(PeerMetrics::new()),
                                        };
                                        mesh_clone
                                            .peers
                                            .write()
                                            .await
                                            .insert(peer_key, connected_peer);
                                        mesh_clone.save_peers().await;
                                    }
                                    Err(e) => {
                                        tracing::error!("Capability exchange failed: {e}");
                                    }
                                }
                            }
                        });
                    }
                    Err(quinn::ConnectionError::ApplicationClosed(_)) => {
                        tracing::info!("Peer disconnected");
                        break;
                    }
                    Err(e) => {
                        tracing::error!("Error accepting stream: {e}");
                        break;
                    }
                }
            }
        });

        Ok(())
    }

    /// Find peers that have the given model, sorted by routing score (best first).
    /// Model names are normalized so `llama3.2` and `llama3.2:latest` match.
    pub async fn find_peers_for_model(&self, model: &str) -> Vec<ConnectedPeer> {
        let peers = self.peers.read().await;
        let mut candidates: Vec<ConnectedPeer> = peers
            .values()
            .filter(|p| {
                p.capabilities.accepting_requests
                    && p.capabilities
                        .models
                        .iter()
                        .any(|m| models_match(&m.name, model))
            })
            .cloned()
            .collect();

        candidates.sort_by_key(|p| p.metrics.score());
        candidates
    }

    /// Find the single best peer for a model (convenience wrapper).
    pub async fn find_peer_for_model(&self, model: &str) -> Option<ConnectedPeer> {
        self.find_peers_for_model(model).await.into_iter().next()
    }

    /// Get list of all models available across the mesh.
    pub async fn all_mesh_models(&self) -> Vec<(String, String)> {
        let peers = self.peers.read().await;
        let mut models = Vec::new();
        for peer in peers.values() {
            for model in &peer.capabilities.models {
                models.push((model.name.clone(), peer.capabilities.node_name.clone()));
            }
        }
        models
    }

    /// Get a snapshot of connected peers for status display.
    pub async fn connected_peers(
        &self,
    ) -> Vec<(String, SocketAddr, Vec<String>, MetricsSnapshot, u64)> {
        let peers = self.peers.read().await;
        peers
            .values()
            .map(|p| {
                let models: Vec<String> = p
                    .capabilities
                    .models
                    .iter()
                    .map(|m| m.name.clone())
                    .collect();
                (
                    p.capabilities.node_name.clone(),
                    p.addr,
                    models,
                    p.metrics.snapshot(),
                    p.metrics.score(),
                )
            })
            .collect()
    }

    /// Get the identity for invite code generation.
    pub fn identity(&self) -> &NodeIdentity {
        &self.identity
    }

    /// Save current peers to the peers file.
    pub async fn save_peers(&self) {
        let Some(ref data_dir) = self.data_dir else {
            return;
        };
        let path = PeersFile::default_path(data_dir);
        let peers = self.peers.read().await;
        let mut file = PeersFile::default();
        for peer in peers.values() {
            file.add_peer(SavedPeer {
                addr: peer.addr,
                public_key: peer.public_key,
                node_name: peer.capabilities.node_name.clone(),
            });
        }
        drop(peers);
        if let Err(e) = file.save(&path).await {
            tracing::error!("Failed to save peers: {e}");
        }
    }

    /// Reconnect to all saved peers in parallel, with a per-peer timeout.
    /// Skips peers that are already connected. Saves the peers file once
    /// after all reconnects complete rather than on every attempt.
    pub async fn reconnect_saved_peers(&self, peer_timeout: Duration) {
        let Some(ref data_dir) = self.data_dir else {
            return;
        };
        let path = PeersFile::default_path(data_dir);
        let file = match PeersFile::load(&path).await {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("Failed to load peers file: {e}");
                return;
            }
        };

        if file.peers.is_empty() {
            return;
        }

        // Pre-populate trusted keys so the server verifier admits these peers
        // before we attempt outbound connections.
        {
            let mut trusted = self
                .trusted_keys
                .write()
                .expect("trusted_keys lock not poisoned");
            for saved in &file.peers {
                trusted.insert(saved.public_key);
            }
        }

        // Filter out peers that are already connected.
        let to_reconnect: Vec<_> = {
            let peers = self.peers.read().await;
            file.peers
                .into_iter()
                .filter(|saved| {
                    if peers.contains_key(&saved.public_key) {
                        tracing::debug!(
                            "Peer '{}' at {} already connected, skipping",
                            saved.node_name,
                            saved.addr
                        );
                        false
                    } else {
                        true
                    }
                })
                .collect()
        };

        if to_reconnect.is_empty() {
            return;
        }

        tracing::info!("Reconnecting to {} saved peers...", to_reconnect.len());

        let mut set: JoinSet<(String, SocketAddr, Result<(), transport::TransportError>)> =
            JoinSet::new();

        for saved in to_reconnect {
            let mesh_clone = self.clone();
            let invite = InviteData::new(saved.addr, saved.public_key);
            let name = saved.node_name;
            let addr = saved.addr;

            set.spawn(async move {
                let result = match tokio::time::timeout(
                    peer_timeout,
                    mesh_clone.connect_to_peer_inner(&invite),
                )
                .await
                {
                    Ok(inner) => inner,
                    Err(_) => Err(transport::TransportError::Tls(
                        "connection timed out".into(),
                    )),
                };
                (name, addr, result)
            });
        }

        while let Some(task_result) = set.join_next().await {
            match task_result {
                Ok((name, addr, Ok(()))) => {
                    tracing::info!("Reconnected to peer '{}' at {}", name, addr);
                }
                Ok((name, addr, Err(e))) => {
                    tracing::warn!("Failed to reconnect to '{}' at {}: {}", name, addr, e);
                }
                Err(e) => {
                    tracing::error!("Reconnect task panicked: {e}");
                }
            }
        }

        // Persist the updated peer list once after all reconnects complete.
        self.save_peers().await;
    }

    /// Get a snapshot of the peers map (for health checking).
    pub async fn peers_snapshot(&self) -> HashMap<[u8; 32], ConnectedPeer> {
        self.peers.read().await.clone()
    }

    /// Remove a peer from the active peers map without touching the peers file.
    /// Used by the health monitor when scheduling a reconnect attempt; the
    /// peers file is updated separately depending on reconnect outcome.
    pub async fn remove_peer_active_only(&self, key: &[u8; 32]) {
        self.peers.write().await.remove(key);
    }

    /// Remove peers by public key and save updated peers file.
    pub async fn remove_peers(&self, keys: &[[u8; 32]]) {
        let mut peers = self.peers.write().await;
        for key in keys {
            peers.remove(key);
        }
        drop(peers);
        self.save_peers().await;
    }

    /// Attempt to reconnect a single previously-connected peer.
    /// Returns true if the reconnect succeeded.
    pub async fn try_reconnect(
        &self,
        addr: std::net::SocketAddr,
        public_key: [u8; 32],
        timeout: std::time::Duration,
    ) -> bool {
        let invite = InviteData::new(addr, public_key);
        match tokio::time::timeout(timeout, self.connect_to_peer_inner(&invite)).await {
            Ok(Ok(())) => {
                self.save_peers().await;
                true
            }
            Ok(Err(e)) => {
                tracing::debug!("Reconnect attempt failed: {e}");
                false
            }
            Err(_) => {
                tracing::debug!("Reconnect attempt timed out");
                false
            }
        }
    }

    /// Persist a peer's info to the saved peers file even if the peer is not
    /// currently active. Used by the health monitor to keep disconnected peers
    /// in the file so they are retried on the next cycle.
    pub async fn retain_peer_in_file(
        &self,
        addr: std::net::SocketAddr,
        public_key: [u8; 32],
        node_name: &str,
    ) {
        let Some(ref data_dir) = self.data_dir else {
            return;
        };
        let path = PeersFile::default_path(data_dir);

        // Load, merge (deduplicated), then save.
        let mut file = PeersFile::load(&path).await.unwrap_or_default();
        file.add_peer(SavedPeer {
            addr,
            public_key,
            node_name: node_name.to_string(),
        });
        if let Err(e) = file.save(&path).await {
            tracing::error!("Failed to persist disconnected peer: {e}");
        }
    }

    /// Get the count of connected peers.
    pub async fn peer_count(&self) -> usize {
        self.peers.read().await.len()
    }
}
