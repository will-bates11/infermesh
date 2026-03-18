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
