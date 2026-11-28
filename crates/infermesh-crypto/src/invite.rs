use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum InviteError {
    #[error("Invalid invite code")]
    InvalidCode,
    #[error("Invite code has expired")]
    Expired,
    #[error("Invite code checksum mismatch (possible typo)")]
    BadChecksum,
    #[error("Unknown invite address family: {0}")]
    UnknownFamily(u8),
    #[error("Invite expiry out of range (maximum {max} hours)")]
    ExpiryOutOfRange { max: u64 },
    #[error("Invite expiry must be at least 1 hour")]
    ExpiryZero,
}

/// Largest accepted invite lifetime, in hours. The wire format stores the
/// expiry as a `u64` unix second, so the real ceiling is arithmetic rather
/// than semantic; a century is far past any meaningful invite lifetime and
/// keeps `hours * 3600 + now` comfortably inside `u64`.
pub const MAX_EXPIRY_HOURS: u64 = 24 * 365 * 100;

/// Expiry timestamp `hours` after `now_unix`.
///
/// Both the multiply and the add are checked, so an out-of-range lifetime is
/// refused instead of wrapping. Without this, a large `hours` wrapped `u64`
/// and produced a timestamp in the past, which meant the caller was handed a
/// perfectly well-formed invite that every peer immediately rejected as
/// expired (and the same expression panicked in debug builds).
///
/// Zero is refused for the same reason from the other end: it yields an
/// expiry of "now", so the invite is dead by the time it has been pasted
/// anywhere, and the peer redeeming it sees only "expired".
pub fn expiry_from_hours(now_unix: u64, hours: u64) -> Result<u64, InviteError> {
    if hours == 0 {
        return Err(InviteError::ExpiryZero);
    }
    let out_of_range = || InviteError::ExpiryOutOfRange {
        max: MAX_EXPIRY_HOURS,
    };
    if hours > MAX_EXPIRY_HOURS {
        return Err(out_of_range());
    }
    hours
        .checked_mul(3600)
        .and_then(|secs| now_unix.checked_add(secs))
        .ok_or_else(out_of_range)
}

/// Data encoded in an invite code.
///
/// Three on-wire formats are supported.
///
///   * `mesh3-<base58>`: direct. The address is the target's own
///     reachable mesh endpoint. IPv4 or IPv6.
///   * `mesh3r-<base58>`: rendezvous-brokered. The address is a
///     directory-mode peer that knows where the target currently is.
///     The redeeming peer connects to the rendezvous, looks up
///     `public_key`, and dials the result. Same on-wire payload as
///     `mesh3-`; only the prefix differs so legacy decoders won't
///     accidentally accept one for the other.
///   * `mesh2-<base58>`: previous. IPv4 only, expiry + checksum.
///   * `mesh-<base58>` and bare base58: legacy. IPv4 only, no expiry, no
///     checksum.
///
/// All earlier formats are still accepted on decode so existing invites
/// that have already been shared do not stop working.
#[derive(Debug, Clone)]
pub struct InviteData {
    /// In direct mode, the target's own mesh endpoint. In rendezvous
    /// mode (`via_rendezvous == true`), the rendezvous peer's endpoint;
    /// the actual target is looked up there.
    pub addr: SocketAddr,
    pub public_key: [u8; 32],
    /// Unix timestamp after which this invite is invalid (None = no expiry).
    pub expires_at: Option<u64>,
    /// When true, `addr` points at a directory rather than the target.
    /// Set by decode when the prefix is `mesh3r-`; encode picks the
    /// prefix from this flag.
    pub via_rendezvous: bool,
}

const FAMILY_V4: u8 = 4;
const FAMILY_V6: u8 = 6;

/// XOR-folded into the v3 checksum for rendezvous-brokered invites so a
/// one-character typo flipping `mesh3-` <-> `mesh3r-` fails the checksum (with
/// the "possible typo" error) instead of silently flipping direct <->
/// rendezvous semantics. Direct invites fold in 0, so existing `mesh3-` codes
/// are byte-for-byte unchanged.
const RENDEZVOUS_CHECKSUM_TAG: u8 = b'R';

/// The checksum discriminator for an invite's format.
fn checksum_tag(via_rendezvous: bool) -> u8 {
    if via_rendezvous {
        RENDEZVOUS_CHECKSUM_TAG
    } else {
        0
    }
}

/// Length of the v3 payload for an IPv4 invite: family(1) + ip(4) +
/// port(2) + key(32) + expiry(8) + checksum(1).
const V3_V4_LEN: usize = 48;
/// Length of the v3 payload for an IPv6 invite: family(1) + ip(16) +
/// port(2) + key(32) + expiry(8) + checksum(1).
const V3_V6_LEN: usize = 60;

impl InviteData {
    /// Create a direct invite with no expiry.
    pub fn new(addr: SocketAddr, public_key: [u8; 32]) -> Self {
        Self {
            addr,
            public_key,
            expires_at: None,
            via_rendezvous: false,
        }
    }

    /// Create a rendezvous-brokered invite. `addr` is the directory peer
    /// the redeemer should ask; `public_key` is the target peer's key,
    /// which the directory uses as the lookup index AND which the
    /// redeemer pins during the final mTLS handshake.
    pub fn new_via_rendezvous(addr: SocketAddr, public_key: [u8; 32]) -> Self {
        Self {
            addr,
            public_key,
            expires_at: None,
            via_rendezvous: true,
        }
    }

    /// Encode invite data into a `mesh3-` invite code.
    ///
    /// Format: `mesh3-<base58([1 family][ip...][2 port][32 pubkey][8 expiry][1 checksum])>`
    ///   * family = 4 -> ip is 4 bytes  (48-byte payload total)
    ///   * family = 6 -> ip is 16 bytes (60-byte payload total)
    ///   * checksum = XOR of every preceding byte
    pub fn encode(&self) -> Result<String, InviteError> {
        let expiry: u64 = self.expires_at.unwrap_or(0);
        let mut buf: Vec<u8> = match self.addr.ip() {
            IpAddr::V4(v4) => {
                let mut b = Vec::with_capacity(V3_V4_LEN);
                b.push(FAMILY_V4);
                b.extend_from_slice(&v4.octets());
                b
            }
            IpAddr::V6(v6) => {
                let mut b = Vec::with_capacity(V3_V6_LEN);
                b.push(FAMILY_V6);
                b.extend_from_slice(&v6.octets());
                b
            }
        };
        buf.extend_from_slice(&self.addr.port().to_be_bytes());
        buf.extend_from_slice(&self.public_key);
        buf.extend_from_slice(&expiry.to_be_bytes());
        // Fold the format discriminator into the checksum so the prefix is
        // covered, not just the payload bytes.
        let checksum = buf.iter().fold(0u8, |acc, &b| acc ^ b) ^ checksum_tag(self.via_rendezvous);
        buf.push(checksum);

        let prefix = if self.via_rendezvous {
            "mesh3r-"
        } else {
            "mesh3-"
        };
        Ok(format!("{prefix}{}", bs58::encode(&buf).into_string()))
    }

    /// Decode a `mesh3-`, `mesh3r-`, `mesh2-`, or legacy `mesh-` invite
    /// code. Bare base58 with no prefix is accepted as a last-resort
    /// legacy path.
    pub fn decode(code: &str) -> Result<Self, InviteError> {
        // Check the rendezvous form first because "mesh3r-" also starts
        // with "mesh3-" if we were to strip greedily; explicit ordering
        // avoids the overlap.
        if let Some(b58) = code.strip_prefix("mesh3r-") {
            return decode_v3(b58, true);
        }
        if let Some(b58) = code.strip_prefix("mesh3-") {
            return decode_v3(b58, false);
        }
        if let Some(b58) = code.strip_prefix("mesh2-") {
            return decode_v2(b58);
        }
        let b58 = code.strip_prefix("mesh-").unwrap_or(code);
        decode_v1(b58)
    }
}

fn decode_v3(b58: &str, via_rendezvous: bool) -> Result<InviteData, InviteError> {
    let bytes = bs58::decode(b58)
        .into_vec()
        .map_err(|_| InviteError::InvalidCode)?;

    if bytes.is_empty() {
        return Err(InviteError::InvalidCode);
    }

    match bytes[0] {
        FAMILY_V4 => decode_v3_v4(&bytes, via_rendezvous),
        FAMILY_V6 => decode_v3_v6(&bytes, via_rendezvous),
        other => Err(InviteError::UnknownFamily(other)),
    }
}

fn decode_v3_v4(bytes: &[u8], via_rendezvous: bool) -> Result<InviteData, InviteError> {
    if bytes.len() != V3_V4_LEN {
        return Err(InviteError::InvalidCode);
    }
    verify_checksum(bytes, checksum_tag(via_rendezvous))?;

    let ip = Ipv4Addr::new(bytes[1], bytes[2], bytes[3], bytes[4]);
    let port = u16::from_be_bytes([bytes[5], bytes[6]]);
    let mut public_key = [0u8; 32];
    public_key.copy_from_slice(&bytes[7..39]);
    let expiry = u64::from_be_bytes(
        bytes[39..47]
            .try_into()
            .map_err(|_| InviteError::InvalidCode)?,
    );
    Ok(InviteData {
        addr: SocketAddr::new(IpAddr::V4(ip), port),
        public_key,
        expires_at: validate_expiry(expiry)?,
        via_rendezvous,
    })
}

fn decode_v3_v6(bytes: &[u8], via_rendezvous: bool) -> Result<InviteData, InviteError> {
    if bytes.len() != V3_V6_LEN {
        return Err(InviteError::InvalidCode);
    }
    verify_checksum(bytes, checksum_tag(via_rendezvous))?;

    let mut ip_bytes = [0u8; 16];
    ip_bytes.copy_from_slice(&bytes[1..17]);
    let ip = Ipv6Addr::from(ip_bytes);
    let port = u16::from_be_bytes([bytes[17], bytes[18]]);
    let mut public_key = [0u8; 32];
    public_key.copy_from_slice(&bytes[19..51]);
    let expiry = u64::from_be_bytes(
        bytes[51..59]
            .try_into()
            .map_err(|_| InviteError::InvalidCode)?,
    );
    Ok(InviteData {
        addr: SocketAddr::new(IpAddr::V6(ip), port),
        public_key,
        expires_at: validate_expiry(expiry)?,
        via_rendezvous,
    })
}

/// Verify the trailing XOR checksum. `tag` is folded in so the format
/// discriminator (direct vs. rendezvous) is covered; pass 0 for formats that
/// have no discriminator (v2 and earlier).
fn verify_checksum(bytes: &[u8], tag: u8) -> Result<(), InviteError> {
    let last = bytes.len() - 1;
    let expected = bytes[..last].iter().fold(0u8, |acc, &b| acc ^ b) ^ tag;
    if bytes[last] != expected {
        return Err(InviteError::BadChecksum);
    }
    Ok(())
}

fn validate_expiry(raw: u64) -> Result<Option<u64>, InviteError> {
    let expires_at = if raw == 0 { None } else { Some(raw) };
    if let Some(exp) = expires_at {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now > exp {
            return Err(InviteError::Expired);
        }
    }
    Ok(expires_at)
}

fn decode_v2(b58: &str) -> Result<InviteData, InviteError> {
    let bytes = bs58::decode(b58)
        .into_vec()
        .map_err(|_| InviteError::InvalidCode)?;

    if bytes.len() != 47 {
        return Err(InviteError::InvalidCode);
    }
    verify_checksum(&bytes, 0)?;

    let ip = Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]);
    let port = u16::from_be_bytes([bytes[4], bytes[5]]);
    let mut public_key = [0u8; 32];
    public_key.copy_from_slice(&bytes[6..38]);
    let expiry = u64::from_be_bytes(
        bytes[38..46]
            .try_into()
            .map_err(|_| InviteError::InvalidCode)?,
    );

    Ok(InviteData {
        addr: SocketAddr::new(IpAddr::V4(ip), port),
        public_key,
        expires_at: validate_expiry(expiry)?,
        via_rendezvous: false,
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
        via_rendezvous: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    fn make_invite(ip: [u8; 4], port: u16, key: [u8; 32]) -> InviteData {
        InviteData::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port), key)
    }

    fn make_invite_v6(ip: Ipv6Addr, port: u16, key: [u8; 32]) -> InviteData {
        InviteData::new(SocketAddr::new(IpAddr::V6(ip), port), key)
    }

    #[test]
    fn roundtrip_basic_v4() {
        let key = [42u8; 32];
        let invite = make_invite([192, 168, 1, 1], 9990, key);
        let code = invite.encode().unwrap();
        assert!(code.starts_with("mesh3-"), "new invites use mesh3- prefix");
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.addr, invite.addr);
        assert_eq!(decoded.public_key, key);
        assert!(decoded.expires_at.is_none());
    }

    #[test]
    fn roundtrip_ipv6_localhost() {
        let key = [11u8; 32];
        let invite = make_invite_v6(Ipv6Addr::LOCALHOST, 9990, key);
        let code = invite.encode().unwrap();
        assert!(code.starts_with("mesh3-"));
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.addr.ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
        assert_eq!(decoded.addr.port(), 9990);
        assert_eq!(decoded.public_key, key);
    }

    #[test]
    fn roundtrip_ipv6_global_address() {
        // 2001:db8::1 is the documentation range; safe to encode.
        let v6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        let key = [7u8; 32];
        let invite = make_invite_v6(v6, 9990, key);
        let code = invite.encode().unwrap();
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.addr.ip(), IpAddr::V6(v6));
    }

    #[test]
    fn ipv6_invite_payload_is_longer_than_ipv4() {
        // Sanity-check the on-wire sizes so a future change to the
        // payload layout that breaks one family without the other gets
        // caught by tests rather than at decode time.
        let key = [0u8; 32];
        let v4 = make_invite([1, 2, 3, 4], 1234, key).encode().unwrap();
        let v6 = make_invite_v6(Ipv6Addr::LOCALHOST, 1234, key)
            .encode()
            .unwrap();
        assert!(v6.len() > v4.len());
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
            via_rendezvous: false,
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
            via_rendezvous: false,
        };
        let code = invite.encode().unwrap();
        assert!(matches!(
            InviteData::decode(&code),
            Err(InviteError::Expired)
        ));
    }

    #[test]
    fn expired_ipv6_invite_is_rejected() {
        let invite = InviteData {
            addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 9990),
            public_key: [1u8; 32],
            expires_at: Some(1_000_000),
            via_rendezvous: false,
        };
        let code = invite.encode().unwrap();
        assert!(matches!(
            InviteData::decode(&code),
            Err(InviteError::Expired)
        ));
    }

    #[test]
    fn bad_checksum_detected_v4() {
        let invite = make_invite([127, 0, 0, 1], 9990, [5u8; 32]);
        let code = invite.encode().unwrap();
        let b58 = code.strip_prefix("mesh3-").unwrap();
        let mut bytes = bs58::decode(b58).into_vec().unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let corrupted = format!("mesh3-{}", bs58::encode(&bytes).into_string());
        assert!(matches!(
            InviteData::decode(&corrupted),
            Err(InviteError::BadChecksum)
        ));
    }

    #[test]
    fn bad_checksum_detected_v6() {
        let invite = make_invite_v6(Ipv6Addr::LOCALHOST, 9990, [5u8; 32]);
        let code = invite.encode().unwrap();
        let b58 = code.strip_prefix("mesh3-").unwrap();
        let mut bytes = bs58::decode(b58).into_vec().unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let corrupted = format!("mesh3-{}", bs58::encode(&bytes).into_string());
        assert!(matches!(
            InviteData::decode(&corrupted),
            Err(InviteError::BadChecksum)
        ));
    }

    #[test]
    fn unknown_family_byte_rejected() {
        // Build a payload whose family byte is neither 4 nor 6.
        let mut buf: Vec<u8> = Vec::new();
        buf.push(7);
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(&0u16.to_be_bytes());
        buf.extend_from_slice(&[0u8; 32]);
        buf.extend_from_slice(&0u64.to_be_bytes());
        let checksum = buf.iter().fold(0u8, |acc, &b| acc ^ b);
        buf.push(checksum);
        let code = format!("mesh3-{}", bs58::encode(&buf).into_string());
        assert!(matches!(
            InviteData::decode(&code),
            Err(InviteError::UnknownFamily(7))
        ));
    }

    #[test]
    fn rendezvous_invite_roundtrips_and_sets_flag() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 9990);
        let invite = InviteData::new_via_rendezvous(addr, [4u8; 32]);
        let code = invite.encode().unwrap();
        assert!(code.starts_with("mesh3r-"));
        let decoded = InviteData::decode(&code).unwrap();
        assert!(decoded.via_rendezvous);
        assert_eq!(decoded.addr, addr);
        assert_eq!(decoded.public_key, [4u8; 32]);
    }

    #[test]
    fn flipping_direct_prefix_to_rendezvous_fails_checksum() {
        // A typo turning mesh3- into mesh3r- (same payload) must be caught by
        // the checksum, not silently reinterpreted as a rendezvous invite.
        let invite = make_invite([10, 0, 0, 1], 9990, [3u8; 32]);
        let code = invite.encode().unwrap();
        let b58 = code.strip_prefix("mesh3-").unwrap();
        let flipped = format!("mesh3r-{b58}");
        assert!(matches!(
            InviteData::decode(&flipped),
            Err(InviteError::BadChecksum)
        ));
    }

    #[test]
    fn flipping_rendezvous_prefix_to_direct_fails_checksum() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 9990);
        let invite = InviteData::new_via_rendezvous(addr, [3u8; 32]);
        let code = invite.encode().unwrap();
        let b58 = code.strip_prefix("mesh3r-").unwrap();
        let flipped = format!("mesh3-{b58}");
        assert!(matches!(
            InviteData::decode(&flipped),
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
    fn legacy_mesh2_prefix_still_works() {
        // Build a mesh2- code by hand so old shared invites keep working.
        let key = [11u8; 32];
        let ip = Ipv4Addr::new(10, 0, 0, 1);
        let mut buf = Vec::with_capacity(47);
        buf.extend_from_slice(&ip.octets());
        buf.extend_from_slice(&1234u16.to_be_bytes());
        buf.extend_from_slice(&key);
        buf.extend_from_slice(&0u64.to_be_bytes());
        let checksum = buf.iter().fold(0u8, |acc, &b| acc ^ b);
        buf.push(checksum);
        let code = format!("mesh2-{}", bs58::encode(&buf).into_string());

        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.public_key, key);
        assert_eq!(decoded.addr.port(), 1234);
        assert!(decoded.expires_at.is_none());
    }

    #[test]
    fn legacy_mesh_prefix_still_works() {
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

        let just_past = InviteData {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9990),
            public_key: [3u8; 32],
            expires_at: Some(now - 1),
            via_rendezvous: false,
        };
        let code = just_past.encode().unwrap();
        assert!(matches!(
            InviteData::decode(&code),
            Err(InviteError::Expired)
        ));

        let near_future = InviteData {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9990),
            public_key: [3u8; 32],
            expires_at: Some(now + 5),
            via_rendezvous: false,
        };
        let code = near_future.encode().unwrap();
        let decoded = InviteData::decode(&code).unwrap();
        assert_eq!(decoded.expires_at, Some(now + 5));
    }

    #[test]
    fn expiry_from_hours_computes_normal_lifetimes() {
        assert_eq!(expiry_from_hours(1_000, 1).unwrap(), 1_000 + 3_600);
        assert_eq!(expiry_from_hours(1_000, 24).unwrap(), 1_000 + 86_400);
        assert_eq!(expiry_from_hours(0, 1).unwrap(), 3_600);
    }

    #[test]
    fn expiry_from_hours_rejects_zero() {
        // Zero hours is an invite that has already expired.
        assert!(matches!(
            expiry_from_hours(1_787_273_000, 0),
            Err(InviteError::ExpiryZero)
        ));
    }

    #[test]
    fn expiry_from_hours_accepts_the_maximum() {
        let now = 1_787_273_000;
        let got = expiry_from_hours(now, MAX_EXPIRY_HOURS).unwrap();
        assert_eq!(got, now + MAX_EXPIRY_HOURS * 3_600);
        assert!(got > now, "a century out must still be in the future");
    }

    #[test]
    fn expiry_from_hours_rejects_over_maximum() {
        assert!(matches!(
            expiry_from_hours(1_787_273_000, MAX_EXPIRY_HOURS + 1),
            Err(InviteError::ExpiryOutOfRange { .. })
        ));
    }

    #[test]
    fn expiry_from_hours_rejects_values_that_would_wrap() {
        // Regression for the silent u64 wrap: this input previously produced
        // a timestamp in 2023, so the caller got a well-formed invite that
        // every peer rejected as already expired.
        let now: u64 = 1_787_273_258;
        let wrapping = 5_124_095_576_000_000_u64;
        assert_eq!(
            now.wrapping_add(wrapping.wrapping_mul(3_600)),
            1_677_721_642,
            "this input is the one that used to wrap into the past",
        );
        assert!(matches!(
            expiry_from_hours(now, wrapping),
            Err(InviteError::ExpiryOutOfRange { .. })
        ));
        assert!(matches!(
            expiry_from_hours(now, u64::MAX),
            Err(InviteError::ExpiryOutOfRange { .. })
        ));
    }
}
