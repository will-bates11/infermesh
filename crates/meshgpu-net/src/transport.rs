use meshgpu_crypto::certs::NodeCert;
use parking_lot::RwLock;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::crypto::rustls::QuicServerConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, Error as TlsError, SignatureScheme};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;

/// How often each side sends a QUIC keep-alive ping. An alive peer therefore
/// pings well within [`MESH_MAX_IDLE`], so an otherwise-idle mesh connection
/// stays up indefinitely; only a peer that stops answering is torn down.
const MESH_KEEPALIVE: Duration = Duration::from_secs(2);

/// How long a connection may go without acknowledged traffic before QUIC
/// declares it dead. Kept to a few missed keep-alives (not the protocol
/// maximum) so an abruptly-dead peer -- SIGKILL, crash, network partition --
/// is detected quickly: its connection then errors, in-flight relay reads
/// fail instead of hanging, the routing loop fails over to a healthy peer, and
/// the health monitor evicts it. Previously this was 300s, so a dead peer
/// stayed the preferred route with requests hanging for up to 5 minutes (#88).
///
/// This is what bounds how long a request to a silently-dead peer stalls, and
/// it is deliberately the *only* thing that bounds it. An application-level
/// deadline on time-to-first-byte looks like the more precise fix but cannot
/// work: a relayed request produces no bytes until the responder's backend
/// produces its first token, and a large model with a long prompt can take
/// tens of seconds to do that. Any first-byte deadline short enough to catch a
/// dead peer would also abort a healthy one mid prompt-eval. Transport
/// liveness is the only signal that distinguishes "gone" from "still working",
/// so the keep-alive cadence above, not a timer around the read, is the knob
/// that matters (#117).
const MESH_MAX_IDLE: Duration = Duration::from_secs(10);

/// Shared trust-set type used by the verifier and the mesh manager.
/// `parking_lot::RwLock` is used so the verifier (called inside rustls' TLS
/// handshake) cannot deadlock on poisoning and so reads are cheap.
pub type TrustedKeys = Arc<RwLock<HashSet<[u8; 32]>>>;

/// Short-lived, single-use admission grants for hole-punching, keyed by the
/// expected requester's Ed25519 public key with a wall-clock expiry. A
/// rendezvous-brokered PunchHint records its requester here instead of in the
/// permanent `TrustedKeys` set, so an unused or failed punch never leaves a
/// lasting trust grant and the `--no-tofu` allowlist is not widened beyond the
/// punch window. The client-cert verifier consults this in addition to
/// `TrustedKeys`.
pub type PendingPunchKeys = Arc<RwLock<HashMap<[u8; 32], Instant>>>;

#[derive(Error, Debug)]
pub enum TransportError {
    #[error("Quinn error: {0}")]
    Quinn(#[from] quinn::ConnectionError),
    #[error("Connect error: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS error: {0}")]
    Tls(String),
    #[error("Certificate error: {0}")]
    Cert(String),
    #[error("Peer identity mismatch")]
    IdentityMismatch,
}

/// Build a Quinn server config from a node's identity.
/// Only peers whose Ed25519 public key is in `trusted_keys` are accepted.
/// When `trusted_keys` is empty AND `accept_any` is true, the node admits any
/// peer with a valid Ed25519 cert (trust-on-first-use bootstrap, used for
/// invite redemption). When `accept_any` is false, an empty trust set rejects
/// all inbound connections so unknown peers cannot join until the operator
/// adds them out of band.
pub fn build_server_config(
    node_cert: &NodeCert,
    trusted_keys: TrustedKeys,
    pending_punch_keys: PendingPunchKeys,
    accept_any: Arc<AtomicBool>,
) -> Result<quinn::ServerConfig, TransportError> {
    let client_verifier = Arc::new(TrustedClientsVerifier {
        trusted_keys,
        pending_punch_keys,
        accept_any,
    });
    let mut tls_config = rustls::ServerConfig::builder()
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(vec![node_cert.cert_der()], node_cert.private_key_der())
        .map_err(|e| TransportError::Tls(e.to_string()))?;

    tls_config.alpn_protocols = vec![b"meshgpu/1".to_vec()];

    let quic_config =
        QuicServerConfig::try_from(tls_config).map_err(|e| TransportError::Tls(e.to_string()))?;

    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_config));

    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(MESH_KEEPALIVE));
    transport.max_idle_timeout(Some(
        MESH_MAX_IDLE
            .try_into()
            .expect("the idle timeout fits in a VarInt"),
    ));
    server_config.transport_config(Arc::new(transport));

    Ok(server_config)
}

/// Build a Quinn client config that verifies a specific peer's public key.
pub fn build_client_config(
    node_cert: &NodeCert,
    expected_peer_key: [u8; 32],
) -> Result<quinn::ClientConfig, TransportError> {
    let verifier = Arc::new(PeerKeyVerifier { expected_peer_key });

    let mut tls_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![node_cert.cert_der()], node_cert.private_key_der())
        .map_err(|e| TransportError::Tls(e.to_string()))?;

    tls_config.alpn_protocols = vec![b"meshgpu/1".to_vec()];

    let quic_config =
        QuicClientConfig::try_from(tls_config).map_err(|e| TransportError::Tls(e.to_string()))?;

    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_config));

    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(MESH_KEEPALIVE));
    transport.max_idle_timeout(Some(
        MESH_MAX_IDLE
            .try_into()
            .expect("the idle timeout fits in a VarInt"),
    ));
    client_config.transport_config(Arc::new(transport));

    Ok(client_config)
}

/// Start a QUIC endpoint that can both listen and connect.
pub async fn create_endpoint(
    bind_addr: SocketAddr,
    server_config: quinn::ServerConfig,
) -> Result<quinn::Endpoint, TransportError> {
    let endpoint = quinn::Endpoint::server(server_config, bind_addr)?;
    Ok(endpoint)
}

fn verify_ed25519(
    key_bytes: &[u8; 32],
    message: &[u8],
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, TlsError> {
    if dss.scheme != SignatureScheme::ED25519 {
        return Err(TlsError::General(format!(
            "unsupported signature scheme: {:?}",
            dss.scheme
        )));
    }

    let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(key_bytes)
        .map_err(|e| TlsError::General(format!("invalid Ed25519 public key: {e}")))?;

    let sig_bytes: &[u8; 64] = dss
        .signature()
        .try_into()
        .map_err(|_| TlsError::General("invalid Ed25519 signature length".into()))?;

    let signature = ed25519_dalek::Signature::from_bytes(sig_bytes);

    verifying_key
        .verify_strict(message, &signature)
        .map_err(|e| TlsError::General(format!("Ed25519 signature verification failed: {e}")))?;

    Ok(HandshakeSignatureValid::assertion())
}

/// Custom TLS certificate verifier that checks the peer's Ed25519 public key.
#[derive(Debug)]
struct PeerKeyVerifier {
    expected_peer_key: [u8; 32],
}

impl ServerCertVerifier for PeerKeyVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let peer_key = NodeCert::extract_public_key(end_entity)
            .ok_or_else(|| TlsError::General("cannot extract public key from cert".into()))?;

        if peer_key != self.expected_peer_key {
            return Err(TlsError::General("peer identity mismatch".into()));
        }

        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.2 is not supported".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        _cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_ed25519(&self.expected_peer_key, message, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// Client-certificate verifier that checks the connecting peer is in the trusted-keys set.
/// When the trusted set is empty AND `accept_any` is true, the verifier admits any peer
/// presenting a valid Ed25519 cert. This is the trust-on-first-use bootstrap path used
/// during invite redemption. When `accept_any` is false an empty trust set rejects
/// every connection. Each TOFU admission is logged at WARN level so operators can
/// audit who joined during the open window.
#[derive(Debug)]
struct TrustedClientsVerifier {
    trusted_keys: TrustedKeys,
    pending_punch_keys: PendingPunchKeys,
    accept_any: Arc<AtomicBool>,
}

impl ClientCertVerifier for TrustedClientsVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        let peer_key = NodeCert::extract_public_key(end_entity).ok_or_else(|| {
            TlsError::General("cannot extract public key from client cert".into())
        })?;

        if self.trusted_keys.read().contains(&peer_key) {
            return Ok(ClientCertVerified::assertion());
        }

        // A rendezvous-brokered punch may have pre-authorized this key for a
        // short window. This grant is time-bounded and never persisted, so it
        // admits the in-flight punch handshake without permanently widening
        // the trust set (even under --no-tofu).
        if self
            .pending_punch_keys
            .read()
            .get(&peer_key)
            .is_some_and(|expiry| *expiry > Instant::now())
        {
            return Ok(ClientCertVerified::assertion());
        }

        if self.accept_any.load(Ordering::Relaxed) {
            let fingerprint = bs58::encode(&peer_key[..8]).into_string();
            tracing::warn!(
                fingerprint = %fingerprint,
                "TOFU bootstrap admit: unknown peer accepted because no matching trusted key. \
                Run with --no-tofu after the mesh is established to disable this.",
            );
            return Ok(ClientCertVerified::assertion());
        }

        Err(TlsError::General(
            "peer not in trusted set and TOFU bootstrap is disabled".into(),
        ))
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("TLS 1.2 is not supported".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        let peer_key = NodeCert::extract_public_key(cert).ok_or_else(|| {
            TlsError::General("cannot extract public key from client cert".into())
        })?;
        verify_ed25519(&peer_key, message, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshgpu_crypto::identity::NodeIdentity;
    use std::time::Duration;

    fn cert_for(id: &NodeIdentity) -> CertificateDer<'static> {
        NodeCert::generate(id).unwrap().cert_der()
    }

    fn client_verifier(
        trusted: &[[u8; 32]],
        pending: &[([u8; 32], Instant)],
        accept_any: bool,
    ) -> TrustedClientsVerifier {
        TrustedClientsVerifier {
            trusted_keys: Arc::new(RwLock::new(trusted.iter().copied().collect())),
            pending_punch_keys: Arc::new(RwLock::new(pending.iter().copied().collect())),
            accept_any: Arc::new(AtomicBool::new(accept_any)),
        }
    }

    #[test]
    fn admits_trusted_key_when_tofu_disabled() {
        let id = NodeIdentity::generate();
        let cert = cert_for(&id);
        let v = client_verifier(&[id.public_key_bytes()], &[], false);
        assert!(v.verify_client_cert(&cert, &[], UnixTime::now()).is_ok());
    }

    #[test]
    fn rejects_untrusted_key_when_tofu_disabled() {
        // This is the --no-tofu hardened path: an unknown key must be denied.
        let id = NodeIdentity::generate();
        let cert = cert_for(&id);
        let v = client_verifier(&[], &[], false);
        assert!(v.verify_client_cert(&cert, &[], UnixTime::now()).is_err());
    }

    #[test]
    fn admits_unknown_key_under_tofu_bootstrap() {
        let id = NodeIdentity::generate();
        let cert = cert_for(&id);
        let v = client_verifier(&[], &[], true);
        assert!(v.verify_client_cert(&cert, &[], UnixTime::now()).is_ok());
    }

    #[test]
    fn admits_via_unexpired_pending_punch_grant_even_when_tofu_disabled() {
        // A rendezvous-brokered punch grant must admit the requester's
        // handshake for its window without the key being permanently trusted.
        let id = NodeIdentity::generate();
        let cert = cert_for(&id);
        let v = client_verifier(
            &[],
            &[(
                id.public_key_bytes(),
                Instant::now() + Duration::from_secs(30),
            )],
            false,
        );
        assert!(v.verify_client_cert(&cert, &[], UnixTime::now()).is_ok());
    }

    #[test]
    fn rejects_expired_pending_punch_grant_when_tofu_disabled() {
        let id = NodeIdentity::generate();
        let cert = cert_for(&id);
        let v = client_verifier(
            &[],
            &[(
                id.public_key_bytes(),
                Instant::now() - Duration::from_secs(1),
            )],
            false,
        );
        assert!(v.verify_client_cert(&cert, &[], UnixTime::now()).is_err());
    }

    #[test]
    fn rejects_malformed_client_cert_even_under_tofu() {
        let v = client_verifier(&[], &[], true);
        let bad = CertificateDer::from(vec![1, 2, 3, 4]);
        assert!(v.verify_client_cert(&bad, &[], UnixTime::now()).is_err());
    }

    #[test]
    fn client_verifier_supports_only_ed25519() {
        let v = client_verifier(&[], &[], false);
        assert_eq!(v.supported_verify_schemes(), vec![SignatureScheme::ED25519]);
    }

    #[test]
    fn peer_key_verifier_admits_matching_and_rejects_mismatched_server_cert() {
        let id = NodeIdentity::generate();
        let cert = cert_for(&id);
        let server_name = ServerName::try_from("meshgpu.local").unwrap();

        let matching = PeerKeyVerifier {
            expected_peer_key: id.public_key_bytes(),
        };
        assert!(
            matching
                .verify_server_cert(&cert, &[], &server_name, &[], UnixTime::now())
                .is_ok()
        );

        let mismatched = PeerKeyVerifier {
            expected_peer_key: [0u8; 32],
        };
        assert!(
            mismatched
                .verify_server_cert(&cert, &[], &server_name, &[], UnixTime::now())
                .is_err()
        );
    }

    #[test]
    fn peer_key_verifier_rejects_malformed_server_cert() {
        let v = PeerKeyVerifier {
            expected_peer_key: [7u8; 32],
        };
        let server_name = ServerName::try_from("meshgpu.local").unwrap();
        let bad = CertificateDer::from(vec![9, 9, 9]);
        assert!(
            v.verify_server_cert(&bad, &[], &server_name, &[], UnixTime::now())
                .is_err()
        );
    }
}
