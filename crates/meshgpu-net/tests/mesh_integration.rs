use meshgpu_crypto::identity::NodeIdentity;
use meshgpu_crypto::invite::InviteData;
use meshgpu_net::mesh::Mesh;
use std::net::SocketAddr;
use std::sync::Arc;

fn init_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

async fn make_mesh(name: &str) -> Mesh {
    let identity = NodeIdentity::generate();
    let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    Mesh::new(
        identity,
        bind,
        name.to_string(),
        "http://localhost:11434".to_string(),
        None,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn test_two_node_capability_exchange() {
    init_crypto();

    let mesh1 = make_mesh("node1").await;
    let mesh2 = make_mesh("node2").await;

    let invite = InviteData {
        addr: mesh1.local_addr(),
        public_key: mesh1.identity().public_key_bytes(),
    };

    let mesh1 = Arc::new(mesh1);
    let mesh1_listener = Arc::clone(&mesh1);
    tokio::spawn(async move {
        mesh1_listener.accept_connections().await;
    });

    mesh2.connect_to_peer(&invite).await.unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    assert_eq!(mesh2.peer_count().await, 1);
    assert_eq!(mesh1.peer_count().await, 1);

    let peers = mesh2.connected_peers().await;
    assert_eq!(peers[0].0, "node1");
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
        let invite = InviteData {
            addr: addr1,
            public_key: pk1,
        };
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
