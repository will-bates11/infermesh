use crate::identity::NodeIdentity;
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum CertError {
    #[error("Certificate generation error: {0}")]
    RcgenError(#[from] rcgen::Error),
}

/// A self-signed TLS certificate derived from a node's Ed25519 identity.
///
/// The certificate and key DER bytes are kept around so callers can rebuild
/// fresh rustls value types without re-running the rcgen pipeline. rcgen
/// signing dominates the cost of generate(); cheaply cloning the bytes makes
/// per-connection client config construction effectively free.
pub struct NodeCert {
    cert_bytes: Vec<u8>,
    key_pkcs8_bytes: Vec<u8>,
}

/// Build a PKCS8 v2 DER encoding for an Ed25519 key (RFC 8410).
fn build_pkcs8_v2(seed: &[u8; 32], pubkey: &[u8; 32]) -> Vec<u8> {
    // PKCS8 v2 with public key for Ed25519:
    // SEQUENCE {
    //   INTEGER 1,
    //   SEQUENCE { OID 1.3.101.112 },
    //   OCTET STRING { OCTET STRING { 32-byte seed } },
    //   [1] EXPLICIT { BIT STRING { 00 || 32-byte pubkey } }
    // }
    let mut buf = Vec::with_capacity(85);
    // Outer SEQUENCE tag + length (83 bytes)
    buf.extend_from_slice(&[0x30, 0x53]);
    // INTEGER 1 (version v2)
    buf.extend_from_slice(&[0x02, 0x01, 0x01]);
    // SEQUENCE { OID 1.3.101.112 }
    buf.extend_from_slice(&[0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70]);
    // OCTET STRING (34 bytes) containing OCTET STRING (32 bytes) of seed
    buf.extend_from_slice(&[0x04, 0x22, 0x04, 0x20]);
    buf.extend_from_slice(seed);
    // [1] EXPLICIT (35 bytes) containing BIT STRING
    buf.extend_from_slice(&[0xa1, 0x23, 0x03, 0x21, 0x00]);
    buf.extend_from_slice(pubkey);
    buf
}

impl NodeCert {
    /// Generate a self-signed certificate from the node's identity.
    pub fn generate(identity: &NodeIdentity) -> Result<Self, CertError> {
        let seed = identity.signing_key().to_bytes();
        let pubkey = identity.public_key_bytes();
        let pkcs8_bytes = build_pkcs8_v2(&seed, &pubkey);

        let pkcs8_der = PrivatePkcs8KeyDer::from(pkcs8_bytes.clone());
        let key_pair = KeyPair::from_pkcs8_der_and_sign_algo(&pkcs8_der, &PKCS_ED25519)?;

        let mut params = CertificateParams::new(vec!["infermesh.local".to_string()])?;
        params.distinguished_name.push(
            rcgen::DnType::CommonName,
            rcgen::DnValue::Utf8String(format!("infermesh-{}", identity.fingerprint())),
        );

        let cert = params.self_signed(&key_pair)?;
        Ok(Self {
            cert_bytes: cert.der().to_vec(),
            key_pkcs8_bytes: pkcs8_bytes,
        })
    }

    /// Borrow a fresh rustls `CertificateDer` view over the cached cert bytes.
    pub fn cert_der(&self) -> CertificateDer<'static> {
        CertificateDer::from(self.cert_bytes.clone())
    }

    /// Build a fresh rustls `PrivateKeyDer` over the cached PKCS8 bytes.
    /// Rustls APIs take ownership of the key, so a new instance is built
    /// per call. The clone is just a Vec memcpy and is far cheaper than
    /// regenerating the cert through rcgen.
    pub fn private_key_der(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8_bytes.clone()))
    }

    /// Extract the Ed25519 public key bytes from a DER-encoded certificate.
    /// Uses x509-parser for proper ASN.1/DER parsing of subjectPublicKeyInfo.
    pub fn extract_public_key(cert_der: &CertificateDer<'_>) -> Option<[u8; 32]> {
        use x509_parser::prelude::*;

        // Ed25519 OID 1.3.101.112 encodes as bytes [0x2b, 0x65, 0x70]
        const ED25519_OID_BYTES: &[u8] = &[0x2b, 0x65, 0x70];

        let (_, cert) = parse_x509_certificate(cert_der.as_ref()).ok()?;
        let spki = cert.public_key();

        if spki.algorithm.algorithm.as_bytes() != ED25519_OID_BYTES {
            return None;
        }

        let key_data: &[u8] = &spki.subject_public_key.data;
        if key_data.len() != 32 {
            return None;
        }

        let mut key = [0u8; 32];
        key.copy_from_slice(key_data);
        Some(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::NodeIdentity;

    #[test]
    fn pkcs8_v2_has_expected_structure_and_length() {
        let seed = [0xABu8; 32];
        let pubkey = [0xCDu8; 32];
        let der = build_pkcs8_v2(&seed, &pubkey);

        // 2 (outer header) + 83 (declared body) = 85 bytes total.
        assert_eq!(der.len(), 85);
        assert_eq!(&der[0..2], &[0x30, 0x53], "outer SEQUENCE tag + length");
        assert_eq!(&der[2..5], &[0x02, 0x01, 0x01], "INTEGER version v2 (1)");
        assert_eq!(
            &der[5..12],
            &[0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70],
            "AlgorithmIdentifier with Ed25519 OID 1.3.101.112",
        );
        assert_eq!(
            &der[12..16],
            &[0x04, 0x22, 0x04, 0x20],
            "OCTET STRING wrapping the 32-byte seed",
        );
        assert_eq!(&der[16..48], &seed, "private seed bytes");
        assert_eq!(
            &der[48..53],
            &[0xa1, 0x23, 0x03, 0x21, 0x00],
            "[1] EXPLICIT BIT STRING wrapping the public key",
        );
        assert_eq!(&der[53..85], &pubkey, "public key bytes");
    }

    #[test]
    fn pkcs8_v2_output_is_accepted_by_rcgen() {
        // The encoder's whole job is to produce bytes rcgen's KeyPair will
        // load; if the DER is malformed this round-trip fails.
        let id = NodeIdentity::generate();
        let der = build_pkcs8_v2(&id.signing_key().to_bytes(), &id.public_key_bytes());
        let pkcs8 = PrivatePkcs8KeyDer::from(der);
        assert!(KeyPair::from_pkcs8_der_and_sign_algo(&pkcs8, &PKCS_ED25519).is_ok());
    }

    #[test]
    fn extract_public_key_round_trips_through_generated_cert() {
        let id = NodeIdentity::generate();
        let cert = NodeCert::generate(&id).unwrap();
        let extracted = NodeCert::extract_public_key(&cert.cert_der()).unwrap();
        assert_eq!(extracted, id.public_key_bytes());
    }

    #[test]
    fn extract_public_key_distinguishes_distinct_identities() {
        let a = NodeCert::generate(&NodeIdentity::generate()).unwrap();
        let b = NodeCert::generate(&NodeIdentity::generate()).unwrap();
        assert_ne!(
            NodeCert::extract_public_key(&a.cert_der()).unwrap(),
            NodeCert::extract_public_key(&b.cert_der()).unwrap(),
        );
    }

    #[test]
    fn extract_public_key_returns_none_on_malformed_der_without_panicking() {
        assert!(NodeCert::extract_public_key(&CertificateDer::from(Vec::new())).is_none());
        assert!(
            NodeCert::extract_public_key(&CertificateDer::from(b"not a certificate".to_vec()))
                .is_none()
        );
    }

    #[test]
    fn extract_public_key_returns_none_on_truncated_cert() {
        let cert = NodeCert::generate(&NodeIdentity::generate()).unwrap();
        let full = cert.cert_der();
        let bytes = full.as_ref();
        let truncated = CertificateDer::from(bytes[..bytes.len() / 2].to_vec());
        assert!(NodeCert::extract_public_key(&truncated).is_none());
    }
}
