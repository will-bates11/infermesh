use meshgpu_crypto::certs::NodeCert;
use meshgpu_crypto::identity::NodeIdentity;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::crypto::rustls::QuicServerConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, Error as TlsError, SignatureScheme};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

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
pub fn build_server_config(identity: &NodeIdentity) -> Result<quinn::ServerConfig, TransportError> {
    let node_cert = NodeCert::generate(identity)
        .map_err(|e| TransportError::Cert(e.to_string()))?;

    let client_verifier = Arc::new(AcceptAnyClientCert);
    let mut tls_config = rustls::ServerConfig::builder()
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(vec![node_cert.cert_der], node_cert.key_der)
        .map_err(|e| TransportError::Tls(e.to_string()))?;

    tls_config.alpn_protocols = vec![b"meshgpu/1".to_vec()];

    let quic_config = QuicServerConfig::try_from(tls_config)
        .map_err(|e| TransportError::Tls(e.to_string()))?;

    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_config));

    // Keep mesh connections alive: send pings every 10s, allow up to 5 minutes idle.
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    transport.max_idle_timeout(Some(Duration::from_secs(300).try_into().unwrap()));
    server_config.transport_config(Arc::new(transport));

    Ok(server_config)
}

/// Build a Quinn client config that verifies a specific peer's public key.
pub fn build_client_config(
    identity: &NodeIdentity,
    expected_peer_key: [u8; 32],
) -> Result<quinn::ClientConfig, TransportError> {
    let node_cert = NodeCert::generate(identity)
        .map_err(|e| TransportError::Cert(e.to_string()))?;

    let verifier = Arc::new(PeerKeyVerifier { expected_peer_key });

    let mut tls_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![node_cert.cert_der], node_cert.key_der)
        .map_err(|e| TransportError::Tls(e.to_string()))?;

    tls_config.alpn_protocols = vec![b"meshgpu/1".to_vec()];

    let quic_config = QuicClientConfig::try_from(tls_config)
        .map_err(|e| TransportError::Tls(e.to_string()))?;

    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_config));

    // Keep mesh connections alive: send pings every 10s, allow up to 5 minutes idle.
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    transport.max_idle_timeout(Some(Duration::from_secs(300).try_into().unwrap()));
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
            .ok_or_else(|| TlsError::General("Cannot extract public key from cert".into()))?;

        if peer_key != self.expected_peer_key {
            return Err(TlsError::General("Peer identity mismatch".into()));
        }

        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// Accept any client certificate (we extract the public key after connection).
/// This enables mutual TLS so the server can read the client's identity.
#[derive(Debug)]
struct AcceptAnyClientCert;

impl ClientCertVerifier for AcceptAnyClientCert {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        // Accept any cert — we verify identity by extracting the Ed25519 public key
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}
