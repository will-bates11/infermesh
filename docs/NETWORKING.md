# InferMesh Networking Guide

This guide covers the practical details of connecting InferMesh nodes across different network configurations.

---

## Network Requirements

Each InferMesh node needs two ports:

| Port | Protocol | Default | Purpose |
|------|----------|---------|---------|
| HTTP | TCP | 8080 | OpenAI-compatible API (clients connect here) |
| Mesh | UDP | 9990 | QUIC peer-to-peer communication |

QUIC runs over UDP, so make sure your firewall allows UDP traffic on the mesh port.

---

## Same Machine (Testing)

Run two nodes on different ports:

```bash
# Terminal 1 - Node A
infermesh init
infermesh start --port 8080 --mesh-port 9990

# Terminal 2 - Node B
infermesh --data-dir ~/.infermesh-b init
infermesh --data-dir ~/.infermesh-b start --port 8081 --mesh-port 9991

# Create invite from Node A and connect from Node B
INVITE=$(infermesh invite create)
infermesh --data-dir ~/.infermesh-b start --port 8081 --mesh-port 9991 --connect "$INVITE"
```

---

## Local Network (LAN)

Machines on the same network (Wi-Fi, Ethernet, etc.).

### Step 1: Find your LAN IP

```bash
# Linux/macOS
ip addr show | grep "inet "
# or
hostname -I

# Windows
ipconfig
```

### Step 2: Start and create invite with LAN address

```bash
# Machine A (e.g., 192.168.1.100)
infermesh start --port 8080 --mesh-port 9990
infermesh invite create --addr 192.168.1.100:9990
```

### Step 3: Connect from Machine B

```bash
# Machine B
infermesh start --port 8080 --mesh-port 9990 --connect "mesh3-..."
```

### Zero-config: LAN auto-discovery (mDNS)

On a trusted local network you can skip the find-IP-and-copy-invite dance
entirely. Start each node with `--lan-discovery` and they advertise themselves
over mDNS and auto-connect to any peer they find:

```bash
# On every machine (no invite needed)
infermesh start --lan-discovery
```

Each node advertises a `_infermesh._udp.local.` service whose TXT record carries
its Ed25519 public key, browses for the same, and dials any peer it finds. A
discovered peer is admitted through the **normal trust model** (trust-on-first-use
unless `--no-tofu`), and the dial pins the advertised public key over mTLS, so
discovery cannot transparently redirect you to an impostor.

Because mDNS records are unauthenticated, any host on the LAN that advertises
`_infermesh` while you are in TOFU mode will be auto-connected and admitted, just
as if an invite to it had been auto-redeemed. Use `--lan-discovery` only on
networks you trust, and switch to `--no-tofu` once the intended mesh is
established. Discovery needs mDNS multicast (UDP 5353) reachable on the LAN in
addition to the mesh port.

### Firewall

Make sure UDP port 9990 is open:

```bash
# Linux (ufw)
sudo ufw allow 9990/udp

# Linux (firewalld)
sudo firewall-cmd --add-port=9990/udp --permanent
sudo firewall-cmd --reload

# Windows
netsh advfirewall firewall add rule name="InferMesh" dir=in action=allow protocol=UDP localport=9990
```

---

## NAT Traversal and Port Forwarding

InferMesh uses QUIC over UDP. QUIC is designed to work through many types of NAT, but depending on your network configuration you may need additional steps.

### When NAT traversal works without extra setup

- **Same LAN:** Two machines on the same subnet can always reach each other directly. No port forwarding is needed.
- **Endpoint-independent NAT (full-cone NAT):** Common on home routers. QUIC typically works through this automatically.

### When you need port forwarding

If one node is behind NAT and you want to accept incoming connections from nodes outside your LAN, you must forward the mesh UDP port to your machine.

**Router configuration (example):**

1. Assign a static local IP to your machine (e.g., 192.168.1.100).
2. In your router admin panel, add a UDP port forwarding rule:
   - External port: 9990 (or any port you choose)
   - Internal IP: 192.168.1.100
   - Internal port: 9990
3. Find your public IP (`curl ifconfig.me`) and use it when creating an invite:

```bash
infermesh invite create --addr <your-public-ip>:9990
```

> **Note:** Invite codes encode the address you specify with `--addr`. This is the address remote peers will attempt to connect to. Always use the address reachable from the other machine - LAN IP for local connections, public IP (with port forwarding) for remote connections.

### Built-in rendezvous and hole punching (no port forwarding)

As an alternative to port forwarding, InferMesh ships a rendezvous /
hole-punch path: run one publicly reachable node with `--enable-directory`,
register your other nodes against it with `--rendezvous`, and hand out
`mesh3r-` invites created with `invite create --via-rendezvous`. Peers
then look each other up by public key at the rendezvous and connect via
QUIC simultaneous-open hole punching, so neither side needs an inbound
port forwarded. This works through full-cone, restricted-cone, and
port-restricted-cone NATs. See
[docs/DEPLOYMENT.md](DEPLOYMENT.md#hole-punching-for-two-nat-connections)
for the full setup and the NAT-type support table.

### Symmetric NAT

Symmetric NAT (common on corporate networks and some mobile providers) can block direct QUIC connections, and the hole-punch path above cannot traverse it either (there is no STUN/ICE-free fix). In this case:

- Put both nodes on a VPN (WireGuard, Tailscale, etc.) and use VPN addresses in invites.
- Use a cloud VM as an intermediary node that both machines can reach.

### QUIC UDP considerations

QUIC uses UDP, which is stateless. Some firewalls and network appliances:

- **Block UDP by default:** Ensure UDP is explicitly allowed on the mesh port.
- **Apply short idle timeouts to UDP flows:** InferMesh sends QUIC keep-alive packets every 2 seconds to prevent this.
- **Throttle or QoS UDP traffic:** QUIC is resilient to packet loss and reordering, so throttling typically degrades performance rather than breaking connectivity.

If UDP is completely blocked on your network, InferMesh currently has no fallback. TCP-based transport is not supported.

---

## Multiple Peers

InferMesh supports connecting to multiple peers. Each node can connect to any number of other nodes.

```bash
# Node A starts
infermesh start --port 8080 --mesh-port 9990

# Node B connects to A
INVITE_A=$(infermesh invite create --addr 192.168.1.100:9990)
infermesh --data-dir ~/.infermesh-b start --port 8081 --mesh-port 9991 --connect "$INVITE_A"

# Node C connects to A (or B, or both)
infermesh --data-dir ~/.infermesh-c start --port 8082 --mesh-port 9992 --connect "$INVITE_A"
```

> **Note:** Currently, peers are connected point-to-point. If Node B connects to Node A, Node B can access Node A's models, and Node A can access Node B's models. But Node C connecting to Node A does not automatically get access to Node B's models - Node C would need to connect to Node B separately.

---

## Auto-Reconnect

Once two nodes have connected, their addresses are saved to `peers.json`. On restart, each node automatically attempts to reconnect to its saved peers.

```bash
# First run - connect via invite
infermesh start --connect "mesh2-..."

# Subsequent runs - auto-reconnects (no --connect needed)
infermesh start
```

If a saved peer is unreachable at startup (e.g., the other machine is off), the node will log a warning and continue starting. The peer can be reconnected later by restarting.

---

## Connection Keep-Alive

QUIC connections are kept alive with:
- **Ping interval:** Every 10 seconds
- **Idle timeout:** 5 minutes

If a peer becomes unreachable, its connection is torn down by the QUIC idle timeout within ~10 seconds and removed from the peer list. That bound is also what caps how long a request already routed to a peer that died without closing will wait before failing over to another peer.

---

## Invite Code Format

Invite codes encode a peer's address, public key, and expiry time. The
current `mesh3-` format carries either an IPv4 or IPv6 endpoint:

```
mesh3-<base58([1 family][ip bytes][2-byte port][32-byte Ed25519 pubkey][8-byte expiry][1-byte checksum])>
```

* family = 4 -> ip is 4 bytes  (IPv4)
* family = 6 -> ip is 16 bytes (IPv6)

Example (IPv4): `mesh3-...` (48-byte payload encoded as base58)
Example (IPv6): `mesh3-...` (60-byte payload encoded as base58)

`mesh2-` (IPv4 only) and the very first `mesh-` codes are still accepted
on decode so invites issued before the format change keep working.

- **Expiry:** By default, invite codes expire after **1 hour**. Use `--expires-hours` to lengthen if you need a wider redemption window, but treat each hour of validity as added exposure if the code leaks.
- **Checksum:** A single XOR byte at the end allows typo detection.
- **Identity pinning:** The Ed25519 public key in the invite is used to verify the peer's identity during the QUIC handshake. An intercepted invite cannot be used to impersonate the target peer.

Legacy `mesh-` prefixed codes (no expiry, no checksum) are still accepted for backward compatibility.

---

## Troubleshooting

### "Connection timed out" on startup

If you see a delay on startup with a warning about reconnecting to a saved peer, the peer is unreachable. The node will still start after the timeout (~10-30 seconds). To skip reconnection, delete `~/.infermesh/peers.json`.

### Peer shows 0 models

The peer connected but advertised no models. This usually means Ollama wasn't reachable on the peer's machine when it started. Restart the peer after ensuring Ollama is running.

### Peer disconnects after ~30 seconds

This used to happen on builds without QUIC keep-alive. Make sure both nodes
are running the current release; the QUIC transport now sends keep-alives
every 10 seconds and tolerates 5 minutes of idle time.

### "Address in use" error

The port is still held by a previous process. Wait a few seconds for the OS to release it, or use different ports with `--port` and `--mesh-port`.

### Models not routing through mesh

InferMesh tries local Ollama first. If the model exists locally, it will always be served locally. Mesh routing only activates when the local Ollama doesn't have the requested model (or is unreachable).

### Invite code rejected as expired

Invite codes expire after 1 hour by default. Generate a new one with `infermesh invite create`. To create a longer-lived invite, use `--expires-hours`:

```bash
infermesh invite create --addr 192.168.1.100:9990 --expires-hours 168
```

### Inbound peer rejected with "peer not in trusted set and TOFU bootstrap is disabled"

The node was started with `--no-tofu` and the connecting peer is not yet in
its trust set. Either remove `--no-tofu` to accept the new peer, or have the
node connect outbound to the new peer first via `--connect <invite>` so its
key is added before the inbound attempt.
