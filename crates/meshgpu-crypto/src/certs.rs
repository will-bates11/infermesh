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
    /// Searches for the subjectPublicKeyInfo containing Ed25519 OID followed
    /// by a BIT STRING with exactly 33 bytes (1 padding + 32 key bytes).
    pub fn extract_public_key(cert_der: &CertificateDer<'_>) -> Option<[u8; 32]> {
        let cert_bytes = cert_der.as_ref();
        // Ed25519 OID is 06 03 2b 65 70
        let oid = [0x06, 0x03, 0x2b, 0x65, 0x70];

        // Search all occurrences — the OID appears multiple times in a self-signed
        // Ed25519 cert (signatureAlgorithm, subjectPublicKeyInfo, etc.)
        let mut search_start = 0;
        while let Some(rel_pos) = cert_bytes[search_start..]
            .windows(oid.len())
            .position(|w| w == oid)
        {
            let pos = search_start + rel_pos;
            let after_oid = pos + oid.len();

            // Check if next bytes are BIT STRING (03) with length 33 (21) and padding 00
            if after_oid + 3 + 32 <= cert_bytes.len()
                && cert_bytes[after_oid] == 0x03
                && cert_bytes[after_oid + 1] == 0x21
                && cert_bytes[after_oid + 2] == 0x00
            {
                let key_start = after_oid + 3;
                let mut key = [0u8; 32];
                key.copy_from_slice(&cert_bytes[key_start..key_start + 32]);
                return Some(key);
            }

            search_start = pos + 1;
        }
        None
    }
}
