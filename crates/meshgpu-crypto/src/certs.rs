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
pub struct NodeCert {
    pub cert_der: CertificateDer<'static>,
    pub key_der: PrivateKeyDer<'static>,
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
        let key_pair = KeyPair::from_pkcs8_der_and_sign_algo(
            &pkcs8_der,
            &PKCS_ED25519,
        )?;

        let mut params = CertificateParams::new(vec!["meshgpu.local".to_string()])?;
        params.distinguished_name.push(
            rcgen::DnType::CommonName,
            rcgen::DnValue::Utf8String(format!("meshgpu-{}", identity.fingerprint())),
        );

        let cert = params.self_signed(&key_pair)?;
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_bytes));

        Ok(Self { cert_der, key_der })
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
