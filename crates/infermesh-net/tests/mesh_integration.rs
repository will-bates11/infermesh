use infermesh_crypto::identity::NodeIdentity;
use infermesh_crypto::invite::InviteData;
use infermesh_net::mesh::Mesh;
use std::net::SocketAddr;
use std::sync::Arc;

fn init_crypto() {
    let _ = infermesh_net::transport::crypto_provider().install_default();
}

async fn make_mesh(name: &str) -> Mesh {
    let identity = NodeIdentity::generate();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let backend: std::sync::Arc<dyn infermesh_core::backend::Backend> = std::sync::Arc::new(
        infermesh_core::backend_ollama::OllamaBackend::new("http://localhost:11434").unwrap(),
    );
    Mesh::new(
        identity,
        bind,
        name.to_string(),
        backend,
        None,
        true,
        infermesh_net::metrics::ScoreWeights::default(),
        None,
        infermesh_net::transport::TransportTimeouts::default(),
    )
    .await
    .unwrap()
}

/// Build a mesh rooted at `data_dir` (so it has a `peers.json` to reconcile
/// against), with an explicit `accept_any` (TOFU) setting.
async fn make_mesh_in(name: &str, data_dir: &std::path::Path, accept_any: bool) -> Mesh {
    let backend: Arc<dyn infermesh_core::backend::Backend> = Arc::new(
        infermesh_core::backend_ollama::OllamaBackend::new("http://localhost:11434").unwrap(),
    );
    Mesh::new(
        NodeIdentity::generate(),
        "127.0.0.1:0".parse().unwrap(),
        name.to_string(),
        backend,
        Some(data_dir.to_path_buf()),
        accept_any,
        infermesh_net::metrics::ScoreWeights::default(),
        None,
        infermesh_net::transport::TransportTimeouts::default(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_two_node_capability_exchange() {
    init_crypto();

    let mesh1 = make_mesh("node1").await;
    let mesh2 = make_mesh("node2").await;

    let invite = InviteData::new(mesh1.local_addr(), mesh1.identity().public_key_bytes());

    let mesh1 = Arc::new(mesh1);
    let mesh1_listener = Arc::clone(&mesh1);
    tokio::spawn(async move {
        mesh1_listener.accept_connections().await;
    });

    let mesh2 = Arc::new(mesh2);
    mesh2.connect_to_peer(&invite).await.unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    assert_eq!(mesh2.peer_count().await, 1);
    assert_eq!(mesh1.peer_count().await, 1);

    let peers = mesh2.connected_peers().await;
    assert_eq!(peers[0].node_name, "node1");
}

#[tokio::test]
async fn test_concurrent_connect_to_peer_deduplicates() {
    init_crypto();

    let mesh1 = make_mesh("target").await;
    let mesh2 = make_mesh("connector").await;

    let addr1 = mesh1.local_addr();
    let pk1 = mesh1.identity().public_key_bytes();

    let mesh1 = Arc::new(mesh1);
    let mesh1_listener = Arc::clone(&mesh1);
    tokio::spawn(async move {
        mesh1_listener.accept_connections().await;
    });

    let mesh2 = Arc::new(mesh2);
    let mut handles = vec![];
    for _ in 0..3 {
        let mesh2_clone = Arc::clone(&mesh2);
        let invite = InviteData::new(addr1, pk1);
        handles.push(tokio::spawn(async move {
            mesh2_clone.connect_to_peer(&invite).await
        }));
    }

    let mut successes = 0usize;
    for handle in handles {
        if handle.await.unwrap().is_ok() {
            successes += 1;
        }
    }
    assert!(successes >= 1, "at least one connect must succeed");

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        mesh2.peer_count().await,
        1,
        "deduplication must leave exactly 1 peer"
    );
}

/// Directory service: a peer registers, another peer looks it up,
/// gets the registered address back, and can dial it.
#[tokio::test]
async fn test_directory_register_then_lookup_works_over_real_quic() {
    init_crypto();

    let mut directory_mesh = make_mesh("directory").await;
    let _registry = directory_mesh.enable_directory();
    let dir_addr = directory_mesh.local_addr();
    let dir_key = directory_mesh.identity().public_key_bytes();
    let directory_mesh = Arc::new(directory_mesh);
    let dir_listener = Arc::clone(&directory_mesh);
    tokio::spawn(async move {
        dir_listener.accept_connections().await;
    });

    // Peer A: the one that wants to be findable.
    let mesh_a = make_mesh("alpha").await;
    let a_listen_port = mesh_a.local_addr().port();
    let a_key = mesh_a.identity().public_key_bytes();
    let mesh_a = Arc::new(mesh_a);
    let a_listener = Arc::clone(&mesh_a);
    tokio::spawn(async move {
        a_listener.accept_connections().await;
    });

    // Peer B: the one that will look A up.
    let mesh_b = make_mesh("beta").await;
    let mesh_b = Arc::new(mesh_b);
    let b_listener = Arc::clone(&mesh_b);
    tokio::spawn(async move {
        b_listener.accept_connections().await;
    });

    // Both peers connect to the directory.
    mesh_a
        .connect_to_peer(&InviteData::new(dir_addr, dir_key))
        .await
        .unwrap();
    mesh_b
        .connect_to_peer(&InviteData::new(dir_addr, dir_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // Grab A's connection to the directory and REGISTER.
    let snapshot = mesh_a.peers_snapshot().await;
    let dir_conn_for_a = snapshot
        .values()
        .find(|p| p.public_key == dir_key)
        .expect("alpha must have a connection to the directory")
        .connection
        .clone();
    let granted_ttl =
        infermesh_net::directory::send_register(&dir_conn_for_a, a_key, Some(a_listen_port), 600)
            .await
            .expect("register should succeed");
    assert_eq!(granted_ttl, 600);

    // From B, look A up via the same directory.
    let snapshot = mesh_b.peers_snapshot().await;
    let dir_conn_for_b = snapshot
        .values()
        .find(|p| p.public_key == dir_key)
        .expect("beta must have a connection to the directory")
        .connection
        .clone();
    let looked_up = infermesh_net::directory::send_lookup(&dir_conn_for_b, a_key)
        .await
        .expect("lookup should hit");
    assert_eq!(looked_up.port(), a_listen_port);

    // B can now dial A at the looked-up address. The mTLS handshake
    // pins A's identity so a malicious directory could not redirect us.
    mesh_b
        .connect_to_peer(&InviteData::new(looked_up, a_key))
        .await
        .expect("dialing the looked-up address must succeed");
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    // mesh_b is connected to both directory and alpha now.
    assert_eq!(mesh_b.peer_count().await, 2);
}

#[tokio::test]
async fn test_directory_lookup_miss_when_target_never_registered() {
    init_crypto();

    let mut directory_mesh = make_mesh("directory").await;
    let _registry = directory_mesh.enable_directory();
    let dir_addr = directory_mesh.local_addr();
    let dir_key = directory_mesh.identity().public_key_bytes();
    let directory_mesh = Arc::new(directory_mesh);
    let dir_listener = Arc::clone(&directory_mesh);
    tokio::spawn(async move {
        dir_listener.accept_connections().await;
    });

    let mesh_b = make_mesh("beta").await;
    let mesh_b = Arc::new(mesh_b);
    let b_listener = Arc::clone(&mesh_b);
    tokio::spawn(async move {
        b_listener.accept_connections().await;
    });

    mesh_b
        .connect_to_peer(&InviteData::new(dir_addr, dir_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    let snapshot = mesh_b.peers_snapshot().await;
    let conn = snapshot
        .values()
        .find(|p| p.public_key == dir_key)
        .unwrap()
        .connection
        .clone();
    let result = infermesh_net::directory::send_lookup(&conn, [99u8; 32]).await;
    assert!(matches!(
        result,
        Err(infermesh_net::directory::DirectoryError::NotFound)
    ));
}

/// End-to-end mesh3r flow: a redeemer with an open connection to the
/// rendezvous can use a rendezvous-brokered invite to reach a target
/// they have no direct address for.
#[tokio::test]
async fn test_mesh3r_invite_redeems_via_rendezvous() {
    init_crypto();

    let mut directory_mesh = make_mesh("directory").await;
    let _registry = directory_mesh.enable_directory();
    let dir_addr = directory_mesh.local_addr();
    let dir_key = directory_mesh.identity().public_key_bytes();
    let directory_mesh = Arc::new(directory_mesh);
    let dir_listener = Arc::clone(&directory_mesh);
    tokio::spawn(async move {
        dir_listener.accept_connections().await;
    });

    // Target peer registers itself with the directory.
    let mesh_target = make_mesh("target").await;
    let target_listen_port = mesh_target.local_addr().port();
    let target_key = mesh_target.identity().public_key_bytes();
    let mesh_target = Arc::new(mesh_target);
    let target_listener = Arc::clone(&mesh_target);
    tokio::spawn(async move {
        target_listener.accept_connections().await;
    });
    mesh_target
        .connect_to_peer(&InviteData::new(dir_addr, dir_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    // Register with the directory as our rendezvous. This both publishes our
    // address and marks the directory as a rendezvous we will accept brokered
    // PunchHints from.
    mesh_target
        .register_with_rendezvous(dir_key, Some(target_listen_port), 600)
        .await
        .unwrap();

    // Redeemer connects to the directory first, then uses a mesh3r
    // invite to find and dial the target.
    let mesh_redeemer = make_mesh("redeemer").await;
    let mesh_redeemer = Arc::new(mesh_redeemer);
    let redeemer_listener = Arc::clone(&mesh_redeemer);
    tokio::spawn(async move {
        redeemer_listener.accept_connections().await;
    });
    mesh_redeemer
        .connect_to_peer(&InviteData::new(dir_addr, dir_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let mesh3r_invite = InviteData::new_via_rendezvous(dir_addr, target_key);
    mesh_redeemer
        .connect_to_peer(&mesh3r_invite)
        .await
        .expect("rendezvous redemption should succeed");

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    // Redeemer is connected to BOTH directory and target.
    assert_eq!(mesh_redeemer.peer_count().await, 2);
    let names: Vec<String> = mesh_redeemer
        .connected_peers()
        .await
        .into_iter()
        .map(|p| p.node_name)
        .collect();
    assert!(names.iter().any(|n| n == "target"));
}

/// Security regression guard for the PunchHint hardening (#6). A peer that
/// is merely connected, but is NOT a registered rendezvous, must not be able
/// to use a pushed PunchHint to force the target into trusting an arbitrary
/// key and dialing an arbitrary address. Before the fix the target acted on
/// the hint unconditionally; now a hint from a non-rendezvous pusher is
/// dropped. We prove this through observable behavior: the named "victim"
/// node never sees the target dial it.
#[tokio::test]
async fn test_punch_hint_from_non_rendezvous_peer_is_ignored() {
    init_crypto();

    // The address the attacker will try to make the target dial.
    let mesh_victim = make_mesh("victim").await;
    let victim_addr = mesh_victim.local_addr();
    let victim_key = mesh_victim.identity().public_key_bytes();
    let mesh_victim = Arc::new(mesh_victim);
    let victim_listener = Arc::clone(&mesh_victim);
    tokio::spawn(async move {
        victim_listener.accept_connections().await;
    });

    // Target admits inbound peers (TOFU) so the attacker can establish a
    // connection at all, mirroring an admitted-but-untrusted peer or one
    // accepted during the bootstrap window.
    let mesh_target = make_mesh("target").await;
    let target_addr = mesh_target.local_addr();
    let target_key = mesh_target.identity().public_key_bytes();
    let mesh_target = Arc::new(mesh_target);
    let target_listener = Arc::clone(&mesh_target);
    tokio::spawn(async move {
        target_listener.accept_connections().await;
    });

    // Attacker connects to the target. The target never registered with the
    // attacker as a rendezvous, so the attacker is not in target's
    // rendezvous_keys.
    let mesh_attacker = make_mesh("attacker").await;
    let mesh_attacker = Arc::new(mesh_attacker);
    let attacker_listener = Arc::clone(&mesh_attacker);
    tokio::spawn(async move {
        attacker_listener.accept_connections().await;
    });
    mesh_attacker
        .connect_to_peer(&InviteData::new(target_addr, target_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // Push a PunchHint over the attacker's connection naming the victim's
    // key and address, exactly as a rendezvous would broker it.
    let conn = {
        let snap = mesh_attacker.peers_snapshot().await;
        snap.get(&target_key)
            .expect("attacker must hold a connection to the target")
            .connection
            .clone()
    };
    let hint = infermesh_net::directory::PunchHint::new(victim_key, victim_addr);
    let mut bytes = serde_json::to_vec(&hint).unwrap();
    bytes.push(b'\n');
    let (mut send, _recv) = conn.open_bi().await.unwrap();
    send.write_all(&bytes).await.unwrap();
    send.finish().unwrap();

    // Give the target ample time to (not) act on the hint.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    assert_eq!(
        mesh_victim.peer_count().await,
        0,
        "target must not dial an address supplied by a non-rendezvous peer",
    );
    assert!(
        !mesh_target.peers_snapshot().await.contains_key(&victim_key),
        "target must not connect to a key pushed by a non-rendezvous peer",
    );
}

#[tokio::test]
async fn test_mesh3r_redemption_fails_cleanly_when_rendezvous_not_already_open() {
    init_crypto();

    // No directory peer is created; the redeemer has no open connection
    // to the rendezvous address it's supposed to query. The redemption
    // must fail explicitly rather than hang.
    let mesh_redeemer = make_mesh("redeemer").await;
    let mesh_redeemer = Arc::new(mesh_redeemer);
    let listener = Arc::clone(&mesh_redeemer);
    tokio::spawn(async move {
        listener.accept_connections().await;
    });

    let invite = InviteData::new_via_rendezvous("127.0.0.1:1".parse().unwrap(), [0u8; 32]);
    let result = mesh_redeemer.connect_to_peer(&invite).await;
    assert!(result.is_err());
}

/// Hole-punching end-to-end via `RequestConnect`. The requester asks
/// the rendezvous to broker; the rendezvous pushes a PunchHint to the
/// target's open registered connection; both peers initiate outbound
/// `connect_with` toward each other simultaneously. On loopback this
/// trivially completes (no NAT to punch), but the protocol path is
/// the same one real NAT traversal will exercise.
#[tokio::test]
async fn test_request_connect_brokers_simultaneous_open_punch() {
    init_crypto();

    // Directory node.
    let mut directory_mesh = make_mesh("directory").await;
    let _registry = directory_mesh.enable_directory();
    let dir_addr = directory_mesh.local_addr();
    let dir_key = directory_mesh.identity().public_key_bytes();
    let directory_mesh = Arc::new(directory_mesh);
    let dir_listener = Arc::clone(&directory_mesh);
    tokio::spawn(async move {
        dir_listener.accept_connections().await;
    });

    // Target peer. Connects to the directory and registers itself.
    let mesh_target = make_mesh("target").await;
    let target_listen_port = mesh_target.local_addr().port();
    let target_key = mesh_target.identity().public_key_bytes();
    let mesh_target = Arc::new(mesh_target);
    let target_listener = Arc::clone(&mesh_target);
    tokio::spawn(async move {
        target_listener.accept_connections().await;
    });
    mesh_target
        .connect_to_peer(&InviteData::new(dir_addr, dir_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    // Register with the directory as our rendezvous so brokered PunchHints
    // pushed over this connection are honored.
    mesh_target
        .register_with_rendezvous(dir_key, Some(target_listen_port), 600)
        .await
        .unwrap();

    // Requester peer. Also connects to the directory first so it can
    // issue RequestConnect over that trusted channel.
    let mesh_requester = make_mesh("requester").await;
    let mesh_requester = Arc::new(mesh_requester);
    let requester_listener = Arc::clone(&mesh_requester);
    tokio::spawn(async move {
        requester_listener.accept_connections().await;
    });
    mesh_requester
        .connect_to_peer(&InviteData::new(dir_addr, dir_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // Issue the rendezvous-brokered redemption. The Mesh-internal
    // connect_via_rendezvous path uses RequestConnect (not Lookup), so
    // the directory pushes a PunchHint to the target on the requester's
    // behalf and the requester then connects toward target_addr.
    let invite = InviteData::new_via_rendezvous(dir_addr, target_key);
    mesh_requester.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // Both sides should now know about each other. With simultaneous
    // open there can momentarily be two connections per peer; the
    // dedup-by-pubkey insert into peers settles to one.
    let req_peers = mesh_requester.peers_snapshot().await;
    assert!(
        req_peers.contains_key(&target_key),
        "requester should hold a peer entry for the target after punch"
    );
    let tgt_peers = mesh_target.peers_snapshot().await;
    let requester_key = mesh_requester.identity().public_key_bytes();
    assert!(
        tgt_peers.contains_key(&requester_key),
        "target should hold a peer entry for the requester (via the punch-initiated connect)"
    );
}

/// Regression guard for #16: `remove_peer_active_only` must not evict a peer
/// whose stored connection differs from the (now stale) one the health
/// monitor snapshotted. A removal carrying a stale stable_id, what happens
/// when the peer has reconnected since the snapshot, must be a no-op; only a
/// matching id evicts.
#[tokio::test]
async fn remove_peer_active_only_only_evicts_the_snapshotted_connection() {
    init_crypto();

    let mesh1 = make_mesh("node1").await;
    let m1_key = mesh1.identity().public_key_bytes();
    let m1_addr = mesh1.local_addr();
    let mesh1 = Arc::new(mesh1);
    let m1_listener = Arc::clone(&mesh1);
    tokio::spawn(async move {
        m1_listener.accept_connections().await;
    });

    let mesh2 = Arc::new(make_mesh("node2").await);
    let m2_listener = Arc::clone(&mesh2);
    tokio::spawn(async move {
        m2_listener.accept_connections().await;
    });
    mesh2
        .connect_to_peer(&InviteData::new(m1_addr, m1_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(mesh2.peer_count().await, 1);

    // The connection id the health monitor would have snapshotted.
    let live_id = {
        let snap = mesh2.peers_snapshot().await;
        snap.get(&m1_key).unwrap().connection.stable_id()
    };

    // A removal carrying a stale id (as if the peer reconnected since the
    // snapshot) must leave the live entry untouched.
    mesh2
        .remove_peer_active_only(&m1_key, live_id.wrapping_add(1))
        .await;
    assert_eq!(
        mesh2.peer_count().await,
        1,
        "stale-id removal must be a no-op"
    );

    // A removal carrying the matching id evicts the dead connection.
    mesh2.remove_peer_active_only(&m1_key, live_id).await;
    assert_eq!(mesh2.peer_count().await, 0);
}

/// Regression guard for #11: the trusted-key set must be revocable without a
/// restart. A key that was admitted (here: pre-populated from peers.json at
/// startup) but is later removed from peers.json and is not currently
/// connected must be dropped by `reconcile_trusted_keys`, while a still-saved
/// key is kept.
#[tokio::test]
async fn reconcile_trusted_keys_drops_revoked_saved_peers() {
    use infermesh_net::peers_file::{PeersFile, SavedPeer};

    init_crypto();
    let dir = tempfile::tempdir().unwrap();

    // Two saved peers that no listener will answer for, so the startup
    // reconnect pre-trusts their keys (insert happens before the dial) but
    // neither becomes an active connection.
    let k1 = NodeIdentity::generate().public_key_bytes();
    let k2 = NodeIdentity::generate().public_key_bytes();
    let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let write_peers = |keys: &[[u8; 32]]| {
        let mut file = PeersFile::default();
        for k in keys {
            file.add_peer(SavedPeer {
                addr,
                public_key: *k,
                node_name: "saved".into(),
            });
        }
        file
    };
    let peers_path = PeersFile::default_path(dir.path());
    write_peers(&[k1, k2]).save(&peers_path).await.unwrap();

    // Build a --no-tofu node (accept_any = false) rooted at this data dir.
    let mesh = Arc::new(make_mesh_in("node", dir.path(), false).await);

    // Startup reconnect pre-trusts both saved keys (the dials time out fast).
    Arc::clone(&mesh)
        .reconnect_saved_peers(std::time::Duration::from_millis(150))
        .await;
    assert!(mesh.is_key_trusted(&k1));
    assert!(mesh.is_key_trusted(&k2));

    // Operator revokes k2 via `infermesh peers remove` (out-of-process rewrite
    // of peers.json), leaving only k1.
    write_peers(&[k1]).save(&peers_path).await.unwrap();

    mesh.reconcile_trusted_keys().await;

    assert!(
        mesh.is_key_trusted(&k1),
        "still-saved key must stay trusted"
    );
    assert!(
        !mesh.is_key_trusted(&k2),
        "revoked, non-active key must be dropped from the trusted set",
    );
}

/// A peer with a live connection must never be de-trusted by reconciliation,
/// even if it was removed from peers.json, so it is not locked out mid-session.
#[tokio::test]
async fn reconcile_trusted_keys_keeps_active_connections() {
    use infermesh_net::peers_file::PeersFile;

    init_crypto();
    let dir = tempfile::tempdir().unwrap();

    let mesh1 = Arc::new(make_mesh_in("node1", dir.path(), true).await);
    let m1_addr = mesh1.local_addr();
    let m1_key = mesh1.identity().public_key_bytes();
    let l1 = Arc::clone(&mesh1);
    tokio::spawn(async move {
        l1.accept_connections().await;
    });

    let mesh2 = Arc::new(make_mesh("node2").await);
    let l2 = Arc::clone(&mesh2);
    tokio::spawn(async move {
        l2.accept_connections().await;
    });
    mesh2
        .connect_to_peer(&InviteData::new(m1_addr, m1_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    let k2 = mesh2.identity().public_key_bytes();
    assert!(mesh1.is_key_trusted(&k2), "inbound peer should be trusted");

    // Revoke k2 from peers.json while it is still connected, then reconcile.
    PeersFile::default()
        .save(&PeersFile::default_path(dir.path()))
        .await
        .unwrap();
    mesh1.reconcile_trusted_keys().await;

    assert!(
        mesh1.is_key_trusted(&k2),
        "an active peer must not be de-trusted mid-session",
    );
}

/// Regression guard for #21: a control stream (here a directory REGISTER)
/// padded past the 64 KiB non-relay cap must be dropped before the handler
/// runs (not buffered up to the 32 MiB relay budget) while a normal-size
/// request over the same connection still succeeds.
#[tokio::test]
async fn oversized_control_stream_is_dropped_not_buffered() {
    use infermesh_net::directory::{DirectoryOp, DirectoryRequest};

    init_crypto();

    let mut dir_mesh = make_mesh("directory").await;
    let _registry = dir_mesh.enable_directory();
    let dir_addr = dir_mesh.local_addr();
    let dir_key = dir_mesh.identity().public_key_bytes();
    let dir_mesh = Arc::new(dir_mesh);
    let dir_listener = Arc::clone(&dir_mesh);
    tokio::spawn(async move {
        dir_listener.accept_connections().await;
    });

    let mesh_b = Arc::new(make_mesh("beta").await);
    let b_key = mesh_b.identity().public_key_bytes();
    let b_listener = Arc::clone(&mesh_b);
    tokio::spawn(async move {
        b_listener.accept_connections().await;
    });
    mesh_b
        .connect_to_peer(&InviteData::new(dir_addr, dir_key))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    let conn = {
        let snap = mesh_b.peers_snapshot().await;
        snap.get(&dir_key).unwrap().connection.clone()
    };

    // A valid directory REGISTER first line, then 128 KiB of padding, over
    // the 64 KiB non-relay cap.
    let req = DirectoryRequest {
        kind: "directory".to_string(),
        op: DirectoryOp::Register,
        public_key: b_key,
        ttl_seconds: Some(60),
        listen_port: Some(9990),
    };
    let mut bytes = serde_json::to_vec(&req).unwrap();
    bytes.push(b'\n');
    bytes.extend_from_slice(&vec![0u8; 128 * 1024]);

    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&bytes).await.unwrap();
    send.finish().unwrap();

    // The stream is dropped before handling, so there is no Registered reply.
    let registered = recv
        .read_to_end(64 * 1024)
        .await
        .ok()
        .map(|d| String::from_utf8_lossy(&d).contains("registered"))
        .unwrap_or(false);
    assert!(
        !registered,
        "an oversized control stream must be dropped, not processed",
    );

    // A normal-size register over the same connection still works, proving the
    // connection is healthy and the directory path is otherwise intact.
    let granted = infermesh_net::directory::send_register(&conn, b_key, Some(9990), 60)
        .await
        .expect("a normal-size register must still succeed");
    assert_eq!(granted, 60);
}

/// #108: a node's model list must reach peers that are already connected.
/// Capabilities used to be exchanged once at connect and never again, so a
/// model added afterwards stayed invisible for the life of the connection.
#[tokio::test]
async fn test_capability_refresh_reaches_connected_peers() {
    init_crypto();

    let mesh1 = Arc::new(make_mesh("node1").await);
    let mesh2 = Arc::new(make_mesh("node2").await);
    let invite = InviteData::new(mesh1.local_addr(), mesh1.identity().public_key_bytes());

    let listener = Arc::clone(&mesh1);
    tokio::spawn(async move {
        listener.accept_connections().await;
    });
    mesh2.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(mesh1.peer_count().await, 1);

    // node2 starts with nothing advertised.
    assert!(mesh1.all_mesh_models().await.is_empty());

    // node2 gains a model and pushes.
    let changed = mesh2
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "late-model".to_string(),
            ..Default::default()
        }])
        .await;
    assert!(changed, "a new model must count as a change");
    mesh2.broadcast_capabilities().await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let seen: Vec<String> = mesh1
        .all_mesh_models()
        .await
        .into_iter()
        .map(|(model, _peer)| model)
        .collect();
    assert!(
        seen.iter().any(|m| m == "late-model"),
        "peer must learn a model added after connect, saw {seen:?}"
    );

    // Re-publishing the same list is not a change, so it does not push.
    let unchanged = mesh2
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "late-model".to_string(),
            ..Default::default()
        }])
        .await;
    assert!(!unchanged, "an identical list must not count as a change");
}

/// A refresh must not reset the peer's scorer state. Rebuilding the
/// ConnectedPeer on every refresh would hand the scorer a fresh PeerMetrics
/// and silently erase the latency and failure history it routes on.
#[tokio::test]
async fn test_capability_refresh_preserves_peer_metrics() {
    init_crypto();

    let mesh1 = Arc::new(make_mesh("node1").await);
    let mesh2 = Arc::new(make_mesh("node2").await);
    let invite = InviteData::new(mesh1.local_addr(), mesh1.identity().public_key_bytes());

    let listener = Arc::clone(&mesh1);
    tokio::spawn(async move {
        listener.accept_connections().await;
    });
    mesh2.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Give node1's view of node2 some history.
    {
        let peers = mesh1.peers_snapshot().await;
        let peer = peers.values().next().expect("one peer");
        for _ in 0..3 {
            let guard = peer.metrics.start_request();
            peer.metrics.record_failure(guard);
        }
        assert_eq!(peer.metrics.snapshot().failures, 3);
    }

    mesh2
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "another".to_string(),
            ..Default::default()
        }])
        .await;
    mesh2.broadcast_capabilities().await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let peers = mesh1.peers_snapshot().await;
    let peer = peers.values().next().expect("peer still connected");
    assert_eq!(
        peer.metrics.snapshot().failures,
        3,
        "refresh must not reset the peer's failure history"
    );
    assert!(
        peer.capabilities.models.iter().any(|m| m.name == "another"),
        "and it must still have applied the new model list"
    );
}

/// `infermesh trust` edits the file out-of-process, so a running daemon has to
/// notice. Before this it kept whatever policy it read at startup, which meant
/// a revoked peer went on being served while the CLI reported success.
#[tokio::test]
async fn trust_policy_is_reloaded_when_the_file_changes() {
    init_crypto();
    let dir = tempfile::TempDir::new().unwrap();
    let mesh = make_mesh_in("reloader", dir.path(), true).await;
    let peer = [7u8; 32];
    let peer_hex: String = peer.iter().map(|b| format!("{b:02x}")).collect();

    // Nothing on disk yet, so the open default applies.
    let mut last_seen = None;
    assert!(
        mesh.reload_trust_policy_if_changed(&mut last_seen)
            .is_none()
    );
    assert!(mesh.trust_policy().default_allow);

    // Revoke the peer the way the CLI does: write the file, nothing else.
    let mut policy = infermesh_core::trust::TrustPolicy::default();
    policy.revoke_peer(&peer_hex).unwrap();
    policy
        .save(&infermesh_core::trust::TrustPolicy::default_path(
            dir.path(),
        ))
        .unwrap();

    let adopted = mesh
        .reload_trust_policy_if_changed(&mut last_seen)
        .expect("a changed file must be adopted");
    assert_eq!(adopted.grants.len(), 1);
    assert!(
        matches!(
            mesh.trust_policy().evaluate(&peer, "anything"),
            infermesh_core::trust::TrustDecision::Deny(_)
        ),
        "the live policy must be the one just written"
    );

    // An unchanged file must not be re-read on every tick.
    assert!(
        mesh.reload_trust_policy_if_changed(&mut last_seen)
            .is_none()
    );
}

/// A policy that cannot be parsed must leave the running one alone. Reverting
/// to the allow-all default because someone saved a syntax error mid-edit is
/// exactly the silent widening the startup loader already refuses to do.
#[tokio::test]
async fn a_damaged_trust_file_does_not_widen_the_live_policy() {
    init_crypto();
    let dir = tempfile::TempDir::new().unwrap();
    let mesh = make_mesh_in("keeper", dir.path(), true).await;
    let peer = [9u8; 32];
    let peer_hex: String = peer.iter().map(|b| format!("{b:02x}")).collect();
    let path = infermesh_core::trust::TrustPolicy::default_path(dir.path());

    let mut policy = infermesh_core::trust::TrustPolicy::default();
    policy.revoke_peer(&peer_hex).unwrap();
    policy.save(&path).unwrap();
    let mut last_seen = None;
    mesh.reload_trust_policy_if_changed(&mut last_seen)
        .expect("the good policy is adopted");

    // Now damage it, the way a half-finished hand edit would. Clearing
    // `last_seen` forces the reload attempt without depending on filesystem
    // timestamp resolution.
    std::fs::write(&path, "this is not { valid toml").unwrap();
    last_seen = None;
    assert!(
        mesh.reload_trust_policy_if_changed(&mut last_seen)
            .is_none(),
        "a damaged file must not be adopted"
    );
    assert!(
        matches!(
            mesh.trust_policy().evaluate(&peer, "anything"),
            infermesh_core::trust::TrustDecision::Deny(_)
        ),
        "the revocation already in effect must survive a damaged file"
    );
}

/// Split horizon: what we tell a peer must never include routes we learned
/// from that peer. Describing a path back through the node being told about it
/// costs a wasted round trip and, worse, makes the resulting failure name the
/// wrong machine.
#[tokio::test]
async fn a_peer_is_not_told_about_routes_it_taught_us() {
    init_crypto();
    let hub = std::sync::Arc::new(make_mesh("hub").await);
    let spoke_b = std::sync::Arc::new(make_mesh("spoke-b").await);
    let spoke_c = std::sync::Arc::new(make_mesh("spoke-c").await);

    hub.update_capabilities(vec![infermesh_core::capability::ModelCapability {
        name: "alpha".to_string(),
        ..Default::default()
    }])
    .await;
    spoke_b
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "beta".to_string(),
            ..Default::default()
        }])
        .await;
    spoke_c
        .update_capabilities(vec![infermesh_core::capability::ModelCapability {
            name: "gamma".to_string(),
            ..Default::default()
        }])
        .await;

    // Both spokes dial the hub; they never learn about each other directly.
    let invite = InviteData::new(hub.local_addr(), hub.identity().public_key_bytes());
    let listener = std::sync::Arc::clone(&hub);
    tokio::spawn(async move { listener.accept_connections().await });

    spoke_b.connect_to_peer(&invite).await.unwrap();
    spoke_c.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    hub.broadcast_capabilities().await;
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let b_key = spoke_b.identity().public_key_bytes();
    let c_key = spoke_c.identity().public_key_bytes();

    // The unfiltered view is what the hub can actually reach, and it is the
    // basis for change detection, so it must still list both spokes' models.
    let everything = hub.outbound_capabilities().await;
    assert!(
        everything.reachable.iter().any(|r| r.name == "beta"),
        "the hub really can reach beta: {:?}",
        everything.reachable
    );

    // But what it sends to B must not describe a route to B's own model that
    // runs back through B.
    let to_b = hub.outbound_capabilities_for(&b_key).await;
    assert!(
        !to_b.reachable.iter().any(|r| r.name == "beta"),
        "the hub told B it can reach beta, whose only route is back through B: {:?}",
        to_b.reachable
    );
    assert!(
        to_b.reachable.iter().any(|r| r.name == "gamma"),
        "gamma was learned from C, so B must still be told about it: {:?}",
        to_b.reachable
    );

    // And symmetrically for C.
    let to_c = hub.outbound_capabilities_for(&c_key).await;
    assert!(
        !to_c.reachable.iter().any(|r| r.name == "gamma"),
        "the hub told C it can reach gamma, whose only route is back through C: {:?}",
        to_c.reachable
    );
    assert!(
        to_c.reachable.iter().any(|r| r.name == "beta"),
        "beta was learned from B, so C must still be told about it: {:?}",
        to_c.reachable
    );
}

/// What a node advertises to a peer is cut down to what the trust policy lets
/// that peer use: the model list, the resident-model list, and whether the
/// node is worth asking at all. Checked on the advertisement itself, so it
/// covers what a peer is told on first contact as well as on every refresh.
#[tokio::test]
async fn advertisement_withholds_what_the_recipient_may_not_use() {
    use infermesh_core::capability::{LoadedModel, ModelCapability, PeerResources};
    use infermesh_core::trust::{TrustGrant, TrustPolicy, hex_encode_32};

    init_crypto();
    let node = make_mesh("node").await;
    node.update_capabilities(
        ["alpha", "llama-small", "llama-big"]
            .into_iter()
            .map(|name| ModelCapability {
                name: name.to_string(),
                ..Default::default()
            })
            .collect(),
    )
    .await;
    node.update_resources(Some(PeerResources {
        loaded: ["alpha", "llama-small"]
            .into_iter()
            .map(|name| LoadedModel {
                name: name.to_string(),
                size_bytes: Some(1),
                vram_bytes: Some(1),
            })
            .collect(),
    }))
    .await;

    let granted = [1u8; 32];
    let expired = [2u8; 32];
    let stranger = [3u8; 32];
    let grant = |key: &[u8; 32], expires_at| TrustGrant {
        peer: hex_encode_32(key),
        models: vec!["llama*".to_string()],
        rate_per_minute: None,
        expires_at,
        note: None,
        allow_pull: false,
    };
    let names = |caps: &infermesh_core::capability::CapabilityMessage| -> Vec<String> {
        caps.models.iter().map(|m| m.name.clone()).collect()
    };

    // Open policy: everyone is told everything, as before.
    let open = node.outbound_capabilities_for(&stranger).await;
    assert_eq!(names(&open), ["alpha", "llama-small", "llama-big"]);
    assert!(open.accepting_requests);
    assert_eq!(open.resources.as_ref().unwrap().loaded.len(), 2);

    node.set_and_save_trust_policy(TrustPolicy {
        default_allow: false,
        grants: vec![grant(&granted, None), grant(&expired, Some(1))],
    })
    .unwrap();

    // A grant for a pattern: the matching models, and only their residency.
    let partial = node.outbound_capabilities_for(&granted).await;
    assert_eq!(names(&partial), ["llama-small", "llama-big"]);
    assert!(partial.accepting_requests);
    let loaded: Vec<&str> = partial
        .resources
        .as_ref()
        .unwrap()
        .loaded
        .iter()
        .map(|l| l.name.as_str())
        .collect();
    assert_eq!(
        loaded,
        ["llama-small"],
        "a resident model the peer may not use must not be disclosed"
    );

    // No grant, and a grant that has run out: nothing at all. Not even an
    // empty residency list, which would still be a fact about this machine.
    for (who, key) in [("ungranted", &stranger), ("expired grant", &expired)] {
        let caps = node.outbound_capabilities_for(key).await;
        assert!(caps.models.is_empty(), "{who}: {:?}", names(&caps));
        assert!(caps.reachable.is_empty(), "{who}");
        assert!(caps.resources.is_none(), "{who}");
        assert!(
            !caps.accepting_requests,
            "{who}: a peer allowed nothing should stop considering this node"
        );
    }
}

/// A node that is shutting down tells its peers, so they route elsewhere
/// straight away and do not have to discover it by sending a request that
/// fails (#148).
#[tokio::test]
async fn a_draining_node_tells_peers_to_stop_routing_to_it() {
    use infermesh_core::capability::ModelCapability;

    init_crypto();
    let serving = Arc::new(make_mesh("serving").await);
    let asking = Arc::new(make_mesh("asking").await);
    serving
        .update_capabilities(vec![ModelCapability {
            name: "m1".to_string(),
            ..Default::default()
        }])
        .await;
    let listener = Arc::clone(&serving);
    tokio::spawn(async move { listener.accept_connections().await });

    let invite = infermesh_crypto::invite::InviteData::new(
        serving.local_addr(),
        serving.identity().public_key_bytes(),
    );
    asking.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    assert_eq!(
        asking.find_peers_for_model("m1").await.len(),
        1,
        "before the drain the peer is a candidate"
    );
    assert!(!serving.is_draining());
    assert_eq!(serving.relays_in_flight(), 0);

    serving.begin_drain().await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    assert!(serving.is_draining());
    assert!(
        asking.find_peers_for_model("m1").await.is_empty(),
        "a draining peer must drop out of routing without a failed request"
    );
    // And out of every listing, and out of what `asking` tells its own peers
    // it can reach. Otherwise the model is still offered to clients, and to
    // nodes further out, with nowhere for a request to go.
    assert!(
        asking.all_mesh_models().await.is_empty(),
        "a draining peer's models must not be listed"
    );
    assert!(asking.mesh_models_detailed().await.is_empty());
    assert!(
        asking.outbound_capabilities().await.reachable.is_empty(),
        "nor advertised onward as reachable"
    );
    assert_eq!(
        asking.peer_count().await,
        1,
        "the connection itself stays up"
    );
}

/// Routing hands back a `ConnectedPeer` per candidate on every request. Each
/// one used to carry its own deep copy of that peer's entire model catalogue
/// (#114). They now share the advertisement the peer table holds.
#[tokio::test]
async fn routing_candidates_share_the_peers_advertisement() {
    use infermesh_core::capability::ModelCapability;

    init_crypto();
    let serving = Arc::new(make_mesh("serving").await);
    let asking = Arc::new(make_mesh("asking").await);
    // A library of realistic size; the model asked for is one of many.
    serving
        .update_capabilities(
            (0..200)
                .map(|i| ModelCapability {
                    name: format!("model-{i}"),
                    family: Some("llama".to_string()),
                    parameter_size: Some("8B".to_string()),
                    quantization: Some("Q4_K_M".to_string()),
                    ..Default::default()
                })
                .collect(),
        )
        .await;
    let listener = Arc::clone(&serving);
    tokio::spawn(async move { listener.accept_connections().await });
    let invite = infermesh_crypto::invite::InviteData::new(
        serving.local_addr(),
        serving.identity().public_key_bytes(),
    );
    asking.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let first = asking.find_peers_for_model("model-7").await;
    let second = asking.find_peers_for_model("model-7").await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].capabilities.models.len(), 200);
    assert!(
        Arc::ptr_eq(&first[0].capabilities, &second[0].capabilities),
        "two routing decisions must see the same advertisement, not a copy each"
    );

    // A refresh swaps the advertisement for a new one; a candidate list
    // handed out before it keeps the one it was built from.
    serving
        .update_capabilities(vec![ModelCapability {
            name: "model-7".to_string(),
            ..Default::default()
        }])
        .await;
    serving.broadcast_capabilities().await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let after = asking.find_peers_for_model("model-7").await;
    assert_eq!(after[0].capabilities.models.len(), 1);
    assert!(!Arc::ptr_eq(&first[0].capabilities, &after[0].capabilities));
    assert_eq!(
        first[0].capabilities.models.len(),
        200,
        "an earlier candidate is not changed underneath its holder"
    );
}

/// A change in what one peer offers reaches a node two hops away at once,
/// not at the intermediate node's next refresh tick. Found by stopping a node
/// in a live three-node line: the hub dropped its model immediately, but the
/// node beyond the hub kept routing toward it for seconds.
#[tokio::test]
async fn a_peers_change_is_passed_on_to_the_next_hop_immediately() {
    use infermesh_core::capability::ModelCapability;

    init_crypto();
    let hub = Arc::new(make_mesh("hub").await);
    let near = Arc::new(make_mesh("near").await);
    let far = Arc::new(make_mesh("far").await);
    far.update_capabilities(vec![ModelCapability {
        name: "far-model".to_string(),
        ..Default::default()
    }])
    .await;
    let listener = Arc::clone(&hub);
    tokio::spawn(async move { listener.accept_connections().await });
    let invite = infermesh_crypto::invite::InviteData::new(
        hub.local_addr(),
        hub.identity().public_key_bytes(),
    );
    near.connect_to_peer(&invite).await.unwrap();
    far.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // One explicit push so `near` has learned the route; from here on no
    // test code prompts the hub to advertise anything.
    hub.broadcast_capabilities().await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        near.find_peers_for_model("far-model").await.len(),
        1,
        "near can reach far's model through the hub"
    );

    // `far` starts shutting down and tells the hub. Nothing calls the hub's
    // refresh; it has to pass the change on by itself.
    far.begin_drain().await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    assert!(
        near.find_peers_for_model("far-model").await.is_empty(),
        "the node two hops away must stop routing toward a draining node at once"
    );
}

/// A peer whose connection has closed stops counting at once, without
/// waiting for the health monitor's periodic sweep to remove it. Found by
/// killing the hub of a live mesh: the node next to it kept listing the
/// hub's models, and kept routing to it, for the rest of the sweep interval.
#[tokio::test]
async fn a_peer_with_a_closed_connection_is_not_offered_or_routed_to() {
    use infermesh_core::capability::ModelCapability;

    init_crypto();
    let serving = Arc::new(make_mesh("serving").await);
    let asking = Arc::new(make_mesh("asking").await);
    serving
        .update_capabilities(vec![ModelCapability {
            name: "m1".to_string(),
            ..Default::default()
        }])
        .await;
    let listener = Arc::clone(&serving);
    let accept = tokio::spawn(async move { listener.accept_connections().await });
    let invite = infermesh_crypto::invite::InviteData::new(
        serving.local_addr(),
        serving.identity().public_key_bytes(),
    );
    asking.connect_to_peer(&invite).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let before = asking.find_peers_for_model("m1").await;
    assert_eq!(before.len(), 1);

    // The connection goes away. No health monitor is running in this test,
    // so the peer is still in the table afterwards.
    before[0].connection.close(0u32.into(), b"gone");
    accept.abort();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        asking.peer_count().await,
        1,
        "the peer has not been swept yet; that is the case under test"
    );

    // Status says what happened to it, so it is not shown as healthy on the
    // strength of requests that succeeded before it died.
    let status = asking.connected_peers().await;
    assert!(
        !status[0].connected,
        "the peer must be reported disconnected"
    );

    assert!(
        asking.find_peers_for_model("m1").await.is_empty(),
        "a closed connection must not be a routing candidate"
    );
    assert!(
        asking.all_mesh_models().await.is_empty(),
        "nor may its models be listed"
    );
    assert!(asking.outbound_capabilities().await.reachable.is_empty());
}

/// A peer that restarts dials back in on a new connection. The node it
/// reaches may still hold the old, closed one, and used to keep it, ignoring
/// the live connection until its health monitor next swept: up to thirty
/// seconds of treating a peer that was back as gone. Found by restarting the
/// hub of a live mesh.
#[tokio::test]
async fn an_inbound_connection_replaces_a_dead_entry_for_the_same_peer() {
    use infermesh_core::capability::ModelCapability;

    init_crypto();
    let stays = Arc::new(make_mesh("stays").await);
    let restarts = Arc::new(make_mesh("restarts").await);
    restarts
        .update_capabilities(vec![ModelCapability {
            name: "m1".to_string(),
            ..Default::default()
        }])
        .await;
    for mesh in [&stays, &restarts] {
        let listener = Arc::clone(mesh);
        tokio::spawn(async move { listener.accept_connections().await });
    }
    let invite_to = |mesh: &Arc<Mesh>| {
        infermesh_crypto::invite::InviteData::new(
            mesh.local_addr(),
            mesh.identity().public_key_bytes(),
        )
    };

    stays.connect_to_peer(&invite_to(&restarts)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let held = stays.find_peers_for_model("m1").await;
    assert_eq!(held.len(), 1);

    // The connection dies. `restarts` forgets `stays`, as a restarted process
    // would have, and no health monitor runs here, so `stays` is left holding
    // the closed entry.
    held[0].connection.close(0u32.into(), b"restart");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let fingerprint = stays.identity().fingerprint();
    restarts.remove_peer_by_fingerprint(&fingerprint).await;
    assert!(stays.find_peers_for_model("m1").await.is_empty());
    assert_eq!(stays.peer_count().await, 1, "the dead entry is still held");

    // It comes back and dials in.
    restarts.connect_to_peer(&invite_to(&stays)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let back = stays.find_peers_for_model("m1").await;
    assert_eq!(
        back.len(),
        1,
        "the live inbound connection must replace the dead entry at once"
    );
    assert!(back[0].connection.close_reason().is_none());
    assert_eq!(stays.peer_count().await, 1, "replaced, not duplicated");
}

/// A saved peer that is offline must stay in `peers.json`.
///
/// Every save used to rewrite the file from the peers connected at that
/// moment, so a peer that was down when the node started was erased as soon
/// as the startup reconnect finished: never dialed again, and under
/// `--no-tofu` no longer admitted either.
#[tokio::test]
async fn offline_saved_peer_is_kept_in_the_peers_file() {
    use infermesh_net::peers_file::{PeersFile, SavedPeer};

    init_crypto();
    let dir = tempfile::tempdir().unwrap();
    let peers_path = PeersFile::default_path(dir.path());

    // A saved peer nobody is listening for.
    let offline_key = NodeIdentity::generate().public_key_bytes();
    let mut file = PeersFile::default();
    file.add_peer(SavedPeer {
        addr: "127.0.0.1:1".parse().unwrap(),
        public_key: offline_key,
        node_name: "offline".into(),
    });
    file.save(&peers_path).await.unwrap();

    let mesh = Arc::new(make_mesh_in("node", dir.path(), false).await);
    Arc::clone(&mesh)
        .reconnect_saved_peers(std::time::Duration::from_millis(150))
        .await;
    assert_eq!(mesh.peer_count().await, 0, "the dial cannot have succeeded");

    let after = PeersFile::load(&peers_path).await.unwrap();
    assert!(
        after.peers.iter().any(|p| p.public_key == offline_key),
        "a failed reconnect must not erase the saved peer"
    );

    // Another peer connecting causes a save. That must add the new peer
    // without dropping the one that is still offline.
    let other = Arc::new(make_mesh("other").await);
    let other_key = other.identity().public_key_bytes();
    let invite = InviteData::new(other.local_addr(), other_key);
    let listener = Arc::clone(&other);
    tokio::spawn(async move {
        listener.accept_connections().await;
    });
    mesh.connect_to_peer(&invite).await.unwrap();

    let after = PeersFile::load(&peers_path).await.unwrap();
    assert!(after.peers.iter().any(|p| p.public_key == other_key));
    assert!(
        after.peers.iter().any(|p| p.public_key == offline_key),
        "saving a newly connected peer must not erase an offline one"
    );
    assert!(mesh.is_key_trusted(&offline_key));
}

/// A saved peer that was unreachable at startup is connected by a later
/// retry once it is up, without it having to dial in.
#[tokio::test]
async fn retry_connects_a_saved_peer_that_came_up_later() {
    use infermesh_net::peers_file::{PeersFile, SavedPeer};

    init_crypto();
    let dir = tempfile::tempdir().unwrap();
    let peers_path = PeersFile::default_path(dir.path());

    // The peer exists but is not accepting connections yet.
    let late = Arc::new(make_mesh("late").await);
    let late_key = late.identity().public_key_bytes();
    let mut file = PeersFile::default();
    file.add_peer(SavedPeer {
        addr: late.local_addr(),
        public_key: late_key,
        node_name: "late".into(),
    });
    file.save(&peers_path).await.unwrap();

    let mesh = Arc::new(make_mesh_in("node", dir.path(), false).await);
    Arc::clone(&mesh)
        .reconnect_saved_peers(std::time::Duration::from_millis(200))
        .await;
    assert_eq!(mesh.peer_count().await, 0);

    // It comes up. The next retry cycle finds it in the file and connects.
    let listener = Arc::clone(&late);
    tokio::spawn(async move {
        listener.accept_connections().await;
    });
    Arc::clone(&mesh)
        .retry_saved_peers(std::time::Duration::from_secs(5))
        .await;

    assert_eq!(mesh.peer_count().await, 1);
    assert_eq!(mesh.connected_peers().await[0].node_name, "late");
}

/// The routing log scores a decision with the weights the node was started
/// with. Recording it with the defaults made the log disagree with the peer
/// table on any node that tunes `[mesh.routing]`.
#[tokio::test]
async fn score_weights_are_the_configured_ones() {
    init_crypto();
    let backend: Arc<dyn infermesh_core::backend::Backend> = Arc::new(
        infermesh_core::backend_ollama::OllamaBackend::new("http://localhost:11434").unwrap(),
    );
    let weights = infermesh_net::metrics::ScoreWeights {
        active_request_penalty_ms: 1234,
        ..Default::default()
    };
    let mesh = Mesh::new(
        NodeIdentity::generate(),
        "127.0.0.1:0".parse().unwrap(),
        "tuned".to_string(),
        backend,
        None,
        true,
        weights,
        None,
        infermesh_net::transport::TransportTimeouts::default(),
    )
    .await
    .unwrap();

    assert_eq!(mesh.score_weights().active_request_penalty_ms, 1234);
    let metrics = infermesh_net::metrics::PeerMetrics::default();
    let _in_flight = metrics.start_request();
    assert_ne!(
        metrics.score_with_weights(mesh.score_weights()),
        metrics.score(),
        "a tuned weight must change the recorded score"
    );
}

async fn make_mesh_bound(name: &str, bind: &str) -> Mesh {
    let backend: Arc<dyn infermesh_core::backend::Backend> = Arc::new(
        infermesh_core::backend_ollama::OllamaBackend::new("http://localhost:11434").unwrap(),
    );
    Mesh::new(
        NodeIdentity::generate(),
        bind.parse().unwrap(),
        name.to_string(),
        backend,
        None,
        true,
        infermesh_net::metrics::ScoreWeights::default(),
        None,
        infermesh_net::transport::TransportTimeouts::default(),
    )
    .await
    .unwrap()
}

/// A node listening on the IPv6 wildcard takes connections over both
/// families, and dials both. The daemon binds this way, so each direction
/// here is one an existing IPv4 mesh depends on, plus the IPv6 one that an
/// invite could always name and nothing answered.
#[tokio::test]
async fn wildcard_listener_serves_ipv4_and_ipv6() {
    init_crypto();
    let server = Arc::new(make_mesh_bound("server", "[::]:0").await);
    let port = server.local_addr().port();
    let accept = Arc::clone(&server);
    tokio::spawn(async move { accept.accept_connections().await });
    let key = server.identity().public_key_bytes();

    // An IPv4-only node dials the server's IPv4 address.
    let v4_client = Arc::new(make_mesh_bound("v4-client", "127.0.0.1:0").await);
    let v4: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    v4_client
        .connect_to_peer(&InviteData::new(v4, key))
        .await
        .expect("IPv4 must still reach a wildcard listener");

    // A second wildcard node dials the server's IPv6 address.
    let v6_client = Arc::new(make_mesh_bound("v6-client", "[::]:0").await);
    let v6: SocketAddr = format!("[::1]:{port}").parse().unwrap();
    v6_client
        .connect_to_peer(&InviteData::new(v6, key))
        .await
        .expect("IPv6 must reach a wildcard listener");

    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(server.peer_count().await, 2);
    for peer in server.connected_peers().await {
        assert_eq!(
            peer.addr.ip(),
            peer.addr.ip().to_canonical(),
            "{} is recorded at a mapped address",
            peer.node_name
        );
        assert!(peer.addr.ip().is_loopback(), "{}", peer.addr);
    }

    // A wildcard node dials an IPv4-only node: its one socket is IPv6, and
    // the IPv4 destination must still be reachable from it.
    let v4_only = Arc::new(make_mesh_bound("v4-only", "127.0.0.1:0").await);
    let v4_only_addr = v4_only.local_addr();
    let accept = Arc::clone(&v4_only);
    tokio::spawn(async move { accept.accept_connections().await });
    v6_client
        .connect_to_peer(&InviteData::new(
            v4_only_addr,
            v4_only.identity().public_key_bytes(),
        ))
        .await
        .expect("a wildcard node must still dial IPv4 peers");
}

/// An IPv4 peer seen through a dual-family socket arrives as an IPv4-mapped
/// IPv6 address. It is saved and shown as the IPv4 address it is.
#[test]
fn mapped_ipv4_addresses_are_made_plain() {
    use infermesh_net::transport::canonical_addr;
    let mapped: SocketAddr = "[::ffff:192.0.2.7]:9990".parse().unwrap();
    assert_eq!(canonical_addr(mapped), "192.0.2.7:9990".parse().unwrap());
    let v6: SocketAddr = "[2001:db8::1]:9990".parse().unwrap();
    assert_eq!(canonical_addr(v6), v6);
    let v4: SocketAddr = "192.0.2.7:9990".parse().unwrap();
    assert_eq!(canonical_addr(v4), v4);
}
