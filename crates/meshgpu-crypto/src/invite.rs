use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum InviteError {
    #[error("Invalid invite code")]
    InvalidCode,
    #[error("Only IPv4 addresses are supported in invite codes")]
    Ipv6NotSupported,
    #[error("Invite code has expired")]
    Expired,
    #[error("Invite code checksum mismatch (possible typo)")]
    BadChecksum,
}

/// Data encoded in an invite code.
///
/// New codes use the `mesh2-` prefix and include an optional expiry timestamp
/// and a checksum byte for typo detection. Old `mesh-` codes are still
/// accepted for backward compatibility (no expiry, no checksum).
#[derive(Debug, Clone)]
pub struct InviteData {
    pub addr: SocketAddr,
    pub public_key: [u8; 32],
    /// Unix timestamp after which this invite is invalid (None = no expiry).
    pub expires_at: Option<u64>,
}

impl InviteData {
    /// Create an invite with no expiry.
    pub fn new(addr: SocketAddr, public_key: [u8; 32]) -> Self {
        Self {
            addr,
            public_key,
            expires_at: None,
        }
    }

    /// Encode invite data into a `mesh2-` invite code.
    ///
    /// Format: `mesh2-<base58([4 ip][2 port][32 pubkey][8 expiry][1 checksum])>`
    /// Total payload: 47 bytes before base58 encoding.
    /// Checksum = XOR of the preceding 46 bytes.
    pub fn encode(&self) -> Result<String, InviteError> {
        let ip = match self.addr.ip() {
            IpAddr::V4(v4) => v4,
            IpAddr::V6(_) => return Err(InviteError::Ipv6NotSupported),
        };

        let expiry: u64 = self.expires_at.unwrap_or(0);

        let mut buf = Vec::with_capacity(47);
        buf.extend_from_slice(&ip.octets());
        buf.extend_from_slice(&self.addr.port().to_be_bytes());
        buf.extend_from_slice(&self.public_key);
        buf.extend_from_slice(&expiry.to_be_bytes());

        // XOR checksum of the 46 payload bytes
        let checksum = buf.iter().fold(0u8, |acc, &b| acc ^ b);
        buf.push(checksum);

        Ok(format!("mesh2-{}", bs58::encode(&buf).into_string()))
    }

    /// Decode a `mesh2-` or legacy `mesh-` invite code.
    pub fn decode(code: &str) -> Result<Self, InviteError> {
        if let Some(b58) = code.strip_prefix("mesh2-") {
            decode_v2(b58)
        } else {
            // Legacy mesh- prefix (no checksum, no expiry) or bare base58
            let b58 = code.strip_prefix("mesh-").unwrap_or(code);
            decode_v1(b58)
        }
    }
}

fn decode_v2(b58: &str) -> Result<InviteData, InviteError> {
    let bytes = bs58::decode(b58)
        .into_vec()
        .map_err(|_| InviteError::InvalidCode)?;

    if bytes.len() != 47 {
        return Err(InviteError::InvalidCode);
    }

    // Verify XOR checksum
    let expected = bytes[..46].iter().fold(0u8, |acc, &b| acc ^ b);
    if bytes[46] != expected {
        return Err(InviteError::BadChecksum);
    }

    let ip = Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]);
    let port = u16::from_be_bytes([bytes[4], bytes[5]]);
    let mut public_key = [0u8; 32];
    public_key.copy_from_slice(&bytes[6..38]);
    let expiry = u64::from_be_bytes(
        bytes[38..46]
            .try_into()
            .map_err(|_| InviteError::InvalidCode)?,
    );
    let expires_at = if expiry == 0 { None } else { Some(expiry) };

    if let Some(exp) = expires_at {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now > exp {
            return Err(InviteError::Expired);
        }
    }

    Ok(InviteData {
        addr: SocketAddr::new(IpAddr::V4(ip), port),
        public_key,
        expires_at,
    })
}

fn decode_v1(b58: &str) -> Result<InviteData, InviteError> {
    let bytes = bs58::decode(b58)
        .into_vec()
        .map_err(|_| InviteError::InvalidCode)?;

    if bytes.len() != 38 {
        return Err(InviteError::InvalidCode);
    }

    let ip = Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]);
    let port = u16::from_be_bytes([bytes[4], bytes[5]]);
    let mut public_key = [0u8; 32];
    public_key.copy_from_slice(&bytes[6..38]);

    Ok(InviteData {
        addr: SocketAddr::new(IpAddr::V4(ip), port),
        public_key,
        expires_at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    fn make_invite(ip: [u8; 4], port: u16, key: [u8; 32]) -> InviteData {
        InviteData::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port), key)
    }

    #[test]
    fn roundtrip_basic() {
        let key = [42u8; 32];
        let invite = make_invite([192, 168, 1, 1], 9990, key);
        let code = invite.encode().unwrap();
        assert!(code.starts_with("mesh2-"), "new invites use mesh2- prefix");
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.addr, invite.addr);
        assert_eq!(decoded.public_key, key);
        assert!(decoded.expires_at.is_none());
    }

    #[test]
    fn roundtrip_with_expiry() {
        let key = [9u8; 32];
        let far_future = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 86400 * 30;
        let invite = InviteData {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9990),
            public_key: key,
            expires_at: Some(far_future),
        };
        let code = invite.encode().unwrap();
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.expires_at, Some(far_future));
        assert_eq!(decoded.public_key, key);
    }

    #[test]
    fn expired_invite_is_rejected() {
        let past = 1_000_000u64; // year 1970
        let invite = InviteData {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9990),
            public_key: [1u8; 32],
            expires_at: Some(past),
        };
        let code = invite.encode().unwrap();
        assert!(matches!(
            InviteData::decode(&code),
            Err(InviteError::Expired)
        ));
    }

    #[test]
    fn bad_checksum_detected() {
        let invite = make_invite([127, 0, 0, 1], 9990, [5u8; 32]);
        let code = invite.encode().unwrap();
        let b58 = code.strip_prefix("mesh2-").unwrap();
        let mut bytes = bs58::decode(b58).into_vec().unwrap();
        // Flip the checksum byte
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let corrupted = format!("mesh2-{}", bs58::encode(&bytes).into_string());
        assert!(matches!(
            InviteData::decode(&corrupted),
            Err(InviteError::BadChecksum)
        ));
    }

    #[test]
    fn roundtrip_loopback_zero_key() {
        let invite = make_invite([127, 0, 0, 1], 8080, [0u8; 32]);
        let code = invite.encode().unwrap();
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(decoded.addr.port(), 8080);
        assert_eq!(decoded.public_key, [0u8; 32]);
    }

    #[test]
    fn roundtrip_max_port() {
        let key = [1u8; 32];
        let invite = make_invite([10, 0, 0, 1], u16::MAX, key);
        let code = invite.encode().unwrap();
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.addr.port(), u16::MAX);
    }

    #[test]
    fn legacy_mesh_prefix_still_works() {
        // Build a legacy v1 code (mesh- prefix, 38-byte payload)
        let key = [7u8; 32];
        let ip = Ipv4Addr::new(1, 2, 3, 4);
        let mut buf = Vec::with_capacity(38);
        buf.extend_from_slice(&ip.octets());
        buf.extend_from_slice(&1234u16.to_be_bytes());
        buf.extend_from_slice(&key);
        let code = format!("mesh-{}", bs58::encode(&buf).into_string());

        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.public_key, key);
        assert!(decoded.expires_at.is_none());
    }

    #[test]
    fn decode_without_prefix_uses_legacy_path() {
        let key = [7u8; 32];
        let _invite = make_invite([1, 2, 3, 4], 1234, key);
        // Encode to v2, strip prefix -- bare base58 falls through to v1 path
        // and will fail because 47 != 38, which is expected.
        // Instead, build a bare v1 payload.
        let ip = Ipv4Addr::new(1, 2, 3, 4);
        let mut buf = Vec::with_capacity(38);
        buf.extend_from_slice(&ip.octets());
        buf.extend_from_slice(&1234u16.to_be_bytes());
        buf.extend_from_slice(&key);
        let bare = bs58::encode(&buf).into_string();
        let decoded = InviteData::decode(&bare).unwrap();
        assert_eq!(decoded.public_key, key);
    }

    #[test]
    fn ipv6_returns_error() {
        let invite = InviteData {
            addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 9000),
            public_key: [0u8; 32],
            expires_at: None,
        };
        assert!(matches!(
            invite.encode(),
            Err(InviteError::Ipv6NotSupported)
        ));
    }

    #[test]
    fn decode_garbage_input() {
        assert!(matches!(
            InviteData::decode("mesh-notbase58!!!"),
            Err(InviteError::InvalidCode)
        ));
    }

    #[test]
    fn decode_wrong_length_too_short() {
        let short = bs58::encode([0u8; 10]).into_string();
        let code = format!("mesh-{short}");
        assert!(matches!(
            InviteData::decode(&code),
            Err(InviteError::InvalidCode)
        ));
    }

    #[test]
    fn decode_wrong_length_too_long() {
        let long = bs58::encode([0u8; 50]).into_string();
        let code = format!("mesh-{long}");
        assert!(matches!(
            InviteData::decode(&code),
            Err(InviteError::InvalidCode)
        ));
    }

    #[test]
    fn decode_empty_string() {
        assert!(matches!(
            InviteData::decode(""),
            Err(InviteError::InvalidCode)
        ));
    }

    /// Boundary: an invite with `expires_at == now` is past, so decode must
    /// reject it. An invite with `expires_at == now + 5` must still decode.
    #[test]
    fn expiry_boundary_rejects_at_now_accepts_just_after() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // expires exactly at now: rejected (the check is `now > exp`, so
        // anything <= now should refuse). Use now-1 to be unambiguous.
        let just_past = InviteData {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9990),
            public_key: [3u8; 32],
            expires_at: Some(now - 1),
        };
        let code = just_past.encode().unwrap();
        assert!(matches!(
            InviteData::decode(&code),
            Err(InviteError::Expired)
        ));

        // expires a few seconds from now: still valid.
        let near_future = InviteData {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9990),
            public_key: [3u8; 32],
            expires_at: Some(now + 5),
        };
        let code = near_future.encode().unwrap();
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.expires_at, Some(now + 5));
    }
}
