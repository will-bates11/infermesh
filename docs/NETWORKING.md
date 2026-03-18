# MeshGPU Networking Guide

This guide covers the practical details of connecting MeshGPU nodes across different network configurations.

---

## Network Requirements

Each MeshGPU node needs two ports:

| Port | Protocol | Default | Purpose |
|------|----------|---------|---------|
| HTTP | TCP | 8080 | OpenAI-compatible API (clients connect here) |
| Mesh | UDP | 9990 | QUIC peer-to-peer communication |

QUIC runs over UDP, so make sure your firewall allows UDP traffic on the mesh port.

---

## Same Machine (Testing)

Run two nodes on different ports:

```bash
# Terminal 1 — Node A
meshgpu init
meshgpu start --port 8080 --mesh-port 9990

# Terminal 2 — Node B
meshgpu --data-dir ~/.meshgpu-b init
meshgpu --data-dir ~/.meshgpu-b start --port 8081 --mesh-port 9991

# Create invite from Node A and connect from Node B
INVITE=$(meshgpu invite create)
meshgpu --data-dir ~/.meshgpu-b start --port 8081 --mesh-port 9991 --connect "$INVITE"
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
meshgpu start --port 8080 --mesh-port 9990
meshgpu invite create --addr 192.168.1.100:9990
```

### Step 3: Connect from Machine B

```bash
# Machine B
meshgpu start --port 8080 --mesh-port 9990 --connect "mesh-..."
```

### Firewall

Make sure UDP port 9990 is open:

```bash
# Linux (ufw)
sudo ufw allow 9990/udp

# Linux (firewalld)
sudo firewall-cmd --add-port=9990/udp --permanent
sudo firewall-cmd --reload

# Windows
netsh advfirewall firewall add rule name="MeshGPU" dir=in action=allow protocol=UDP localport=9990
```

---

## Multiple Peers

MeshGPU supports connecting to multiple peers. Each node can connect to any number of other nodes.

```bash
# Node A starts
meshgpu start --port 8080 --mesh-port 9990

# Node B connects to A
INVITE_A=$(meshgpu invite create --addr 192.168.1.100:9990)
meshgpu --data-dir ~/.meshgpu-b start --port 8081 --mesh-port 9991 --connect "$INVITE_A"

# Node C connects to A (or B, or both)
meshgpu --data-dir ~/.meshgpu-c start --port 8082 --mesh-port 9992 --connect "$INVITE_A"
```

> **Note:** Currently, peers are connected point-to-point. If Node B connects to Node A, Node B can access Node A's models, and Node A can access Node B's models. But Node C connecting to Node A does not automatically get access to Node B's models — Node C would need to connect to Node B separately.

---

## Auto-Reconnect

Once two nodes have connected, their addresses are saved to `peers.json`. On restart, each node automatically attempts to reconnect to its saved peers.

```bash
# First run — connect via invite
meshgpu start --connect "mesh-..."

# Subsequent runs — auto-reconnects (no --connect needed)
meshgpu start
```

If a saved peer is unreachable at startup (e.g., the other machine is off), the node will log a warning and continue starting. The peer can be reconnected later by restarting.

---

## Connection Keep-Alive

QUIC connections are kept alive with:
- **Ping interval:** Every 10 seconds
- **Idle timeout:** 5 minutes

If a peer becomes unreachable, the connection will be detected as closed within ~30 seconds by the health monitor and removed from the peer list.

---

## Invite Code Format

Invite codes encode a peer's address and public key:

```
mesh-<base58(4-byte IPv4 + 2-byte port + 32-byte Ed25519 pubkey)>
```

Example: `mesh-Kne5ccS5LdR5FTsGDUhgzokt2dKZK2vM8WQ1sx17tq3HvnP4BRaK`

The public key in the invite is used to verify the peer's identity during the QUIC handshake. If someone intercepts the invite and tries to impersonate the peer, the connection will be rejected.

> **Limitation:** Invite codes currently only support IPv4 addresses.

---

## Troubleshooting

### "Connection timed out" on startup

If you see a delay on startup with a warning about reconnecting to a saved peer, the peer is unreachable. The node will still start after the timeout (~10-30 seconds). To skip reconnection, delete `~/.meshgpu/peers.json`.

### Peer shows 0 models

The peer connected but advertised no models. This usually means Ollama wasn't reachable on the peer's machine when it started. Restart the peer after ensuring Ollama is running.

### Peer disconnects after ~30 seconds

This was a known issue fixed in Phase 4. If you see this, make sure you're running the latest build with QUIC keep-alive enabled.

### "Address in use" error

The port is still held by a previous process. Wait a few seconds for the OS to release it, or use different ports with `--port` and `--mesh-port`.

### Models not routing through mesh

MeshGPU tries local Ollama first. If the model exists locally, it will always be served locally. Mesh routing only activates when the local Ollama doesn't have the requested model (or is unreachable).
