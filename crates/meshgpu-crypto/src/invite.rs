use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum InviteError {
    #[error("Invalid invite code")]
    InvalidCode,
    #[error("Only IPv4 addresses are supported in invite codes")]
    Ipv6NotSupported,
}

/// Data encoded in an invite code.
#[derive(Debug, Clone)]
pub struct InviteData {
    pub addr: SocketAddr,
    pub public_key: [u8; 32],
}

impl InviteData {
    /// Encode invite data into a human-readable invite code.
    /// Format: "mesh-<base58([4 ip][2 port][32 pubkey])>"
    pub fn encode(&self) -> Result<String, InviteError> {
        let ip = match self.addr.ip() {
            IpAddr::V4(v4) => v4,
            IpAddr::V6(_) => return Err(InviteError::Ipv6NotSupported),
        };

        let mut buf = Vec::with_capacity(38);
        buf.extend_from_slice(&ip.octets());
        buf.extend_from_slice(&self.addr.port().to_be_bytes());
        buf.extend_from_slice(&self.public_key);

        Ok(format!("mesh-{}", bs58::encode(&buf).into_string()))
    }

    /// Decode an invite code back into address and public key.
    pub fn decode(code: &str) -> Result<Self, InviteError> {
        let b58 = code.strip_prefix("mesh-").unwrap_or(code);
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

        Ok(Self {
            addr: SocketAddr::new(IpAddr::V4(ip), port),
            public_key,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    fn make_invite(ip: [u8; 4], port: u16, key: [u8; 32]) -> InviteData {
        InviteData {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port),
            public_key: key,
        }
    }

    #[test]
    fn roundtrip_basic() {
        let key = [42u8; 32];
        let invite = make_invite([192, 168, 1, 1], 9990, key);
        let code = invite.encode().unwrap();
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.addr, invite.addr);
        assert_eq!(decoded.public_key, key);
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
    fn decode_without_prefix() {
        let key = [7u8; 32];
        let invite = make_invite([1, 2, 3, 4], 1234, key);
        let code = invite.encode().unwrap();
        let stripped = code.strip_prefix("mesh-").unwrap();
        let decoded = InviteData::decode(stripped).unwrap();
        assert_eq!(decoded.public_key, key);
    }

    #[test]
    fn ipv6_returns_error() {
        let invite = InviteData {
            addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 9000),
            public_key: [0u8; 32],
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
}
