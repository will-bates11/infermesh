//! Opt-in LAN peer discovery over mDNS / DNS-SD.
//!
//! When enabled, a node advertises its mesh endpoint on the local network as a
//! `_infermesh._udp.local.` service whose TXT record carries the node's Ed25519
//! public key, and browses for other nodes doing the same. Each discovered
//! peer is dialed like any invite: the connection pins the advertised public
//! key over mTLS, and the peer is admitted through the *same* trust model as
//! an invite (trust-on-first-use unless `--no-tofu` is set). Discovery only
//! surfaces candidates and triggers a dial; it grants no trust of its own.
//!
//! Security note: mDNS TXT records are unauthenticated, so a host on the LAN
//! can advertise an arbitrary key at its own address. Because we pin whatever
//! key we dial, we can't be transparently MITM'd, but under TOFU an attacker
//! on the LAN who advertises `_infermesh` will be auto-connected and admitted,
//! exactly as if an invite to them had been auto-redeemed. This is why the
//! feature is opt-in and LAN-scoped; harden a stabilized mesh with `--no-tofu`.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use infermesh_core::trust::{hex_decode_32, hex_encode_32};
use infermesh_crypto::invite::InviteData;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::mesh::Mesh;

/// DNS-SD service type. QUIC mesh transport runs over UDP.
const SERVICE_TYPE: &str = "_infermesh._udp.local.";
/// TXT key carrying the node's 64-hex Ed25519 public key.
const TXT_PUBKEY: &str = "pk";
/// TXT key carrying the human-facing node name (advisory only).
const TXT_NAME: &str = "name";

/// A peer surfaced by mDNS: enough to dial it and pin its identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPeer {
    pub addr: SocketAddr,
    pub public_key: [u8; 32],
}

/// Handle that keeps the mDNS daemon (and thus the advertisement and the
/// browse task) alive. Dropping it shuts discovery down.
pub struct LanDiscovery {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Drop for LanDiscovery {
    fn drop(&mut self) {
        // Best-effort: unregister our advertisement and stop the daemon so we
        // don't linger in peers' caches after shutdown.
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

/// The TXT properties this node advertises.
fn advertise_properties(public_key: &[u8; 32], node_name: &str) -> HashMap<String, String> {
    let mut props = HashMap::new();
    props.insert(TXT_PUBKEY.to_string(), hex_encode_32(public_key));
    props.insert(TXT_NAME.to_string(), node_name.to_string());
    props
}

/// Decide whether a resolved service is a dial-able peer.
///
/// Returns `None` when the TXT record has no valid `pk`, the key is our own
/// (we resolve our own advertisement too), or no routable address is present
/// (a loopback-only record can't reach another host).
fn discovered_from(
    our_key: &[u8; 32],
    pk: Option<&str>,
    addrs: impl IntoIterator<Item = IpAddr>,
    port: u16,
) -> Option<DiscoveredPeer> {
    let public_key = hex_decode_32(pk?)?;
    if &public_key == our_key {
        return None;
    }
    let addr = addrs.into_iter().find(|ip| !ip.is_loopback())?;
    Some(DiscoveredPeer {
        addr: SocketAddr::new(addr, port),
        public_key,
    })
}

/// Short fingerprint for logs, matching the `peers`/invite display style.
fn short_fingerprint(public_key: &[u8; 32]) -> String {
    bs58::encode(&public_key[..8]).into_string()
}

/// Start advertising this node and browsing for LAN peers. Discovered peers
/// are dialed in the background. The returned handle must be kept alive for
/// discovery to keep running.
pub fn start(
    mesh: Arc<Mesh>,
    listen_port: u16,
    node_name: &str,
) -> Result<LanDiscovery, mdns_sd::Error> {
    let daemon = ServiceDaemon::new()?;
    let our_key = mesh.identity().public_key_bytes();

    let instance = format!("infermesh-{}", short_fingerprint(&our_key));
    let host = format!("{instance}.local.");
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        &instance,
        &host,
        "",
        listen_port,
        advertise_properties(&our_key, node_name),
    )?
    .enable_addr_auto();
    let fullname = info.get_fullname().to_string();
    daemon.register(info)?;

    let receiver = daemon.browse(SERVICE_TYPE)?;
    tokio::spawn(async move {
        while let Ok(event) = receiver.recv_async().await {
            let ServiceEvent::ServiceResolved(svc) = event else {
                continue;
            };
            let addrs = svc.get_addresses().iter().map(|s| s.to_ip_addr());
            let Some(peer) = discovered_from(
                &our_key,
                svc.get_property_val_str(TXT_PUBKEY),
                addrs,
                svc.get_port(),
            ) else {
                continue;
            };
            if mesh.is_peer_connected(&peer.public_key).await {
                continue;
            }
            let fp = short_fingerprint(&peer.public_key);
            tracing::info!(addr = %peer.addr, fingerprint = %fp, "LAN discovery: dialing peer");
            let invite = InviteData::new(peer.addr, peer.public_key);
            if let Err(e) = mesh.connect_to_peer(&invite).await {
                tracing::warn!(addr = %peer.addr, fingerprint = %fp, error = %e, "LAN discovery: dial failed");
            }
        }
    });

    Ok(LanDiscovery { daemon, fullname })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn key(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    #[test]
    fn advertise_properties_carries_pubkey_and_name() {
        let props = advertise_properties(&key(0xab), "node-a");
        assert_eq!(props.get(TXT_PUBKEY).unwrap(), &hex_encode_32(&key(0xab)));
        assert_eq!(props.get(TXT_NAME).unwrap(), "node-a");
    }

    #[test]
    fn discovered_peer_parsed_from_valid_record() {
        let their = key(0x11);
        let peer = discovered_from(
            &key(0x22),
            Some(&hex_encode_32(&their)),
            [IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50))],
            9990,
        )
        .expect("valid record yields a peer");
        assert_eq!(peer.public_key, their);
        assert_eq!(peer.addr, "192.168.1.50:9990".parse().unwrap());
    }

    #[test]
    fn own_advertisement_is_skipped() {
        let me = key(0x33);
        assert!(
            discovered_from(
                &me,
                Some(&hex_encode_32(&me)),
                [IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))],
                9990,
            )
            .is_none(),
            "resolving our own service must not dial ourselves"
        );
    }

    #[test]
    fn missing_or_invalid_pubkey_is_skipped() {
        let addrs = [IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))];
        assert!(discovered_from(&key(0x44), None, addrs, 9990).is_none());
        assert!(discovered_from(&key(0x44), Some("not-hex"), addrs, 9990).is_none());
    }

    #[test]
    fn loopback_only_record_is_skipped() {
        // A record advertising only loopback can't reach another host.
        assert!(
            discovered_from(
                &key(0x55),
                Some(&hex_encode_32(&key(0x66))),
                [
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    IpAddr::V6(Ipv6Addr::LOCALHOST),
                ],
                9990,
            )
            .is_none()
        );
    }

    #[test]
    fn routable_address_preferred_over_loopback() {
        let peer = discovered_from(
            &key(0x77),
            Some(&hex_encode_32(&key(0x88))),
            [
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::new(192, 168, 0, 9)),
            ],
            9990,
        )
        .expect("a routable address is present");
        assert_eq!(peer.addr.ip(), IpAddr::V4(Ipv4Addr::new(192, 168, 0, 9)));
    }
}
