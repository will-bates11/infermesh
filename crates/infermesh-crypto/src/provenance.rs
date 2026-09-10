//! Signed provenance for relay requests.
//!
//! A responder authenticates a direct peer through mTLS: the public key on the
//! connection is the peer that opened it. That is enough while every relay is
//! one hop, because the peer on the connection *is* the originator.
//!
//! Multi-hop breaks that. If B forwards C's request to A, the connection A
//! sees belongs to B, so evaluating the trust policy against the connection
//! would judge the request as B's. A peer denied by A could then launder a
//! request through any node A does trust, inverting A's explicit policy.
//!
//! So the originator signs, and the responder evaluates the signature rather
//! than the connection. A forwarder cannot forge the signature, and if it
//! substitutes its own identity the request is simply judged as its own, which
//! is correct.
//!
//! The signed material binds the originator, a timestamp, the relay method,
//! and a hash of the body. Binding the body matters: without it a forwarder
//! could keep a captured signature and attach it to a different request.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// How far out of step with our clock a request's timestamp may be before we
/// refuse it.
///
/// A captured signature stays replayable for this long, so the window trades
/// replay exposure against clock skew between nodes. Replay of an inference
/// request costs the responder compute rather than granting new authority, so
/// a window measured in minutes is the right order. The bound is symmetric so
/// a peer running slightly fast is not permanently refused.
pub const MAX_CLOCK_SKEW_SECS: u64 = 300;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProvenanceError {
    #[error("origin public key is not 64 hex characters")]
    BadOriginKey,
    #[error("signature is not 128 hex characters")]
    BadSignatureFormat,
    #[error("signature does not match the request")]
    BadSignature,
    #[error("request timestamp is {0} seconds out of step with this node")]
    ClockSkew(u64),
}

/// Domain-separation prefix for the relay signing payload. Part of the signed
/// bytes, so both peers must agree on it: changing it invalidates signatures
/// produced by any other value.
const RELAY_DOMAIN: &[u8] = b"infermesh-relay-v1";

/// Canonical bytes an originator signs for one relay request.
///
/// Domain-separated with a fixed prefix so a signature produced here can never
/// be mistaken for a signature over anything else this project signs.
fn signing_payload(origin: &[u8; 32], ts: u64, method: &str, body: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(body);
    let body_hash = hasher.finalize();

    let mut out =
        Vec::with_capacity(RELAY_DOMAIN.len() + 32 + 8 + method.len() + 1 + body_hash.len());
    out.extend_from_slice(RELAY_DOMAIN);
    out.extend_from_slice(origin);
    out.extend_from_slice(&ts.to_be_bytes());
    out.extend_from_slice(method.as_bytes());
    out.push(0);
    out.extend_from_slice(&body_hash);
    out
}

/// Sign a relay request, returning the hex signature to put on the wire.
pub fn sign_request(key: &SigningKey, ts: u64, method: &str, body: &[u8]) -> String {
    let origin = key.verifying_key().to_bytes();
    let sig = key.sign(&signing_payload(&origin, ts, method, body));
    hex_encode(&sig.to_bytes())
}

/// Verify a relay request's provenance.
///
/// `now` is passed in rather than read here so callers (and tests) control the
/// clock. Returns the verified originator key on success.
pub fn verify_request(
    origin_hex: &str,
    signature_hex: &str,
    ts: u64,
    now: u64,
    method: &str,
    body: &[u8],
) -> Result<[u8; 32], ProvenanceError> {
    let origin = hex_decode_32(origin_hex).ok_or(ProvenanceError::BadOriginKey)?;

    let skew = now.abs_diff(ts);
    if skew > MAX_CLOCK_SKEW_SECS {
        return Err(ProvenanceError::ClockSkew(skew));
    }

    let sig_bytes = hex_decode_64(signature_hex).ok_or(ProvenanceError::BadSignatureFormat)?;
    let signature = Signature::from_bytes(&sig_bytes);
    let verifying = VerifyingKey::from_bytes(&origin).map_err(|_| ProvenanceError::BadOriginKey)?;

    verifying
        .verify(&signing_payload(&origin, ts, method, body), &signature)
        .map_err(|_| ProvenanceError::BadSignature)?;
    Ok(origin)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn hex_pair(s: &str, i: usize) -> Option<u8> {
    u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()
}

pub fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = hex_pair(s, i)?;
    }
    Some(out)
}

fn hex_decode_64(s: &str) -> Option<[u8; 64]> {
    if s.len() != 128 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 64];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = hex_pair(s, i)?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    #[test]
    fn round_trips_a_valid_request() {
        let k = key(1);
        let origin = hex_encode(&k.verifying_key().to_bytes());
        let sig = sign_request(&k, 1000, "chat", b"{\"model\":\"m\"}");
        let got = verify_request(&origin, &sig, 1000, 1000, "chat", b"{\"model\":\"m\"}").unwrap();
        assert_eq!(got, k.verifying_key().to_bytes());
    }

    #[test]
    fn rejects_a_signature_from_a_different_key() {
        // The laundering case: B holds its own key but claims to be C.
        let c = key(2);
        let b = key(3);
        let sig = sign_request(&b, 1000, "chat", b"body");
        let claimed_origin = hex_encode(&c.verifying_key().to_bytes());
        assert_eq!(
            verify_request(&claimed_origin, &sig, 1000, 1000, "chat", b"body"),
            Err(ProvenanceError::BadSignature),
        );
    }

    #[test]
    fn rejects_a_signature_reused_on_a_different_body() {
        let k = key(4);
        let origin = hex_encode(&k.verifying_key().to_bytes());
        let sig = sign_request(&k, 1000, "chat", b"original body");
        assert_eq!(
            verify_request(&origin, &sig, 1000, 1000, "chat", b"swapped body"),
            Err(ProvenanceError::BadSignature),
        );
    }

    #[test]
    fn rejects_a_signature_reused_on_a_different_method() {
        let k = key(5);
        let origin = hex_encode(&k.verifying_key().to_bytes());
        let sig = sign_request(&k, 1000, "chat", b"body");
        assert_eq!(
            verify_request(&origin, &sig, 1000, 1000, "pull", b"body"),
            Err(ProvenanceError::BadSignature),
        );
    }

    #[test]
    fn rejects_a_stale_or_future_timestamp() {
        let k = key(6);
        let origin = hex_encode(&k.verifying_key().to_bytes());
        let sig = sign_request(&k, 1000, "chat", b"body");
        let too_old = 1000 + MAX_CLOCK_SKEW_SECS + 1;
        assert!(matches!(
            verify_request(&origin, &sig, 1000, too_old, "chat", b"body"),
            Err(ProvenanceError::ClockSkew(_)),
        ));
        // Symmetric: a peer running fast must not be permanently refused.
        let too_new = 1000 - (MAX_CLOCK_SKEW_SECS + 1);
        assert!(matches!(
            verify_request(&origin, &sig, 1000, too_new, "chat", b"body"),
            Err(ProvenanceError::ClockSkew(_)),
        ));
        // Just inside the window still verifies.
        assert!(
            verify_request(
                &origin,
                &sig,
                1000,
                1000 + MAX_CLOCK_SKEW_SECS,
                "chat",
                b"body"
            )
            .is_ok()
        );
    }

    #[test]
    fn rejects_malformed_inputs() {
        let k = key(7);
        let origin = hex_encode(&k.verifying_key().to_bytes());
        let sig = sign_request(&k, 1000, "chat", b"body");
        assert_eq!(
            verify_request("nothex", &sig, 1000, 1000, "chat", b"body"),
            Err(ProvenanceError::BadOriginKey),
        );
        assert_eq!(
            verify_request(&origin, "abc", 1000, 1000, "chat", b"body"),
            Err(ProvenanceError::BadSignatureFormat),
        );
    }

    #[test]
    fn hex_round_trips() {
        let bytes = [0u8, 15, 16, 255, 128];
        assert_eq!(hex_encode(&bytes), "000f10ff80");
        assert_eq!(hex_decode_32(&"ab".repeat(32)), Some([0xab; 32]));
        assert_eq!(hex_decode_32("ab"), None);
        assert_eq!(hex_decode_32(&"zz".repeat(32)), None);
    }
}
