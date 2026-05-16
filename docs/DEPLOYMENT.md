# MeshGPU Deployment Guide

How to run MeshGPU across three (or more) machines that are not on the
same LAN. The fastest path is to run WireGuard between the nodes and
bind MeshGPU to the WireGuard addresses. This gives you a flat IPv4
network on top of whatever real-world routing exists, makes invite codes
behave the same way they do on a LAN, and avoids opening the mesh port
on any public-facing router.

The running example below uses three nodes: `workstation`, `laptop`, and
`server`. They could be anywhere — three rooms, three cities — as long as
the server has a publicly reachable address (or a stable hostname that
resolves to one).

---

## Why WireGuard

MeshGPU's QUIC transport is already authenticated and encrypted by mTLS
with Ed25519 keys, so WireGuard is **not** providing the cryptographic
guarantees here. It's solving three operational problems:

1. **NAT traversal.** Home routers usually let outbound UDP through but
   not inbound. A WireGuard tunnel established outbound to a public host
   stays open and lets the rest of the mesh reach you over the tunnel.
2. **Stable addressing.** WireGuard gives each peer a fixed private IP
   (e.g. `10.42.0.1`, `10.42.0.2`, `10.42.0.3`) regardless of what their
   ISP-assigned WAN address happens to be today. Your `peers.json` does
   not break when your home IP changes.
3. **No public exposure.** UDP/9990 only listens inside the tunnel.
   Nothing on the public internet sees a MeshGPU port.

WireGuard is the recommended option for now. NAT traversal directly in
MeshGPU is on the roadmap (Phase A2) but isn't shipped yet.

---

## Topology

For three nodes, hub-and-spoke is the simplest setup. The publicly
reachable machine (the server, in this example) is the hub. Both
desktops dial it. Once all three are up, the mesh is full: A talks to B,
A talks to C, B talks to C.

```
  ┌───────────────┐                         ┌───────────────┐
  │ workstation   │                         │ laptop        │
  │ wg: 10.42.0.2 │                         │ wg: 10.42.0.3 │
  │ meshgpu :9990 │                         │ meshgpu :9990 │
  └───────┬───────┘                         └───────┬───────┘
          │  WireGuard tunnel                       │
          │                                         │
          ▼                                         ▼
                  ┌─────────────────────────┐
                  │ server (public IP)      │
                  │ wg: 10.42.0.1           │
                  │ wg listen: udp/51820    │
                  │ meshgpu :9990           │
                  └─────────────────────────┘
```

If the server is reachable from both clients, hub-and-spoke is enough:
the WireGuard config tells each client to route the entire `10.42.0.0/24`
network through the tunnel, and the kernel routes packets between clients
via the server.

If you want clients to talk to each other without the server in the
middle (lower latency), use a full-mesh WireGuard config. The setup is
the same just with extra `[Peer]` blocks. The rest of this guide uses
hub-and-spoke for clarity.

---

## Step 1: Install WireGuard

Linux: `sudo apt install wireguard` (Debian/Ubuntu) or use your distro's
equivalent.

macOS: install WireGuard from the App Store or `brew install wireguard-tools`.

Windows: install the official client from <https://www.wireguard.com/install/>.

---

## Step 2: Generate keys on every machine

```bash
umask 077
wg genkey | tee privatekey | wg pubkey > publickey
```

Each machine ends up with two files:
- `privatekey` — keep secret, never share
- `publickey` — share with the other peers

You will paste these into config files in the next step.

---

## Step 3: Configure WireGuard

### On the server (the hub)

`/etc/wireguard/wg0.conf`:

```ini
[Interface]
Address    = 10.42.0.1/24
ListenPort = 51820
PrivateKey = <server's privatekey>

[Peer]
# workstation
PublicKey  = <workstation's publickey>
AllowedIPs = 10.42.0.2/32

[Peer]
# laptop
PublicKey  = <laptop's publickey>
AllowedIPs = 10.42.0.3/32
```

Open UDP/51820 on the server's firewall and bring up the tunnel:

```bash
sudo wg-quick up wg0
sudo systemctl enable wg-quick@wg0   # optional: start on boot
```

### On each client (workstation, laptop, ...)

`/etc/wireguard/wg0.conf`:

```ini
[Interface]
Address    = 10.42.0.2/24    # use .3 on the second client, .4 on the third, etc.
PrivateKey = <this client's privatekey>

[Peer]
PublicKey  = <server's publickey>
Endpoint   = <server's-public-ip-or-hostname>:51820
AllowedIPs = 10.42.0.0/24
# Keep the tunnel alive through NAT idle timeouts.
PersistentKeepalive = 25
```

`AllowedIPs = 10.42.0.0/24` is what makes hub-and-spoke routing work:
all traffic to any 10.42.0.x address goes through the tunnel.

```bash
sudo wg-quick up wg0
```

### Verify

From any node:

```bash
ping 10.42.0.1   # the server
ping 10.42.0.2   # workstation
ping 10.42.0.3   # laptop
```

All three should respond. If a ping fails, the WireGuard side is wrong;
fix that before adding MeshGPU.

---

## Step 4: Run MeshGPU on the WireGuard addresses

On every machine, initialize MeshGPU once:

```bash
meshgpu init --name "<machine name>"
```

### On the server

Start the daemon. It binds to `0.0.0.0:9990` by default, which is fine —
WireGuard is the only network the server should be accepting QUIC on,
but we leave the OS firewall responsible for that (covered below):

```bash
meshgpu start --mesh-port 9990
```

In a second terminal, generate one invite per client. Each invite is
single-use-in-practice (one peer redeems it during the TOFU window) so
issue one fresh code per client and advertise the **WireGuard** address,
not the public one:

```bash
# one per client
meshgpu invite create --addr 10.42.0.1:9990 --expires-hours 1
meshgpu invite create --addr 10.42.0.1:9990 --expires-hours 1
```

### On each client

```bash
meshgpu start --connect "mesh3-..."   # the invite issued for this client
```

After the first successful connect, the peer is saved in
`~/.meshgpu/peers.json` with its WireGuard address. Future restarts
reconnect automatically.

### Verify

```bash
meshgpu status
```

Should show all the other nodes as connected peers. `local_models` is
from the local Ollama on this node; `mesh_models` shows everything the
other peers have.

---

## Step 5: Lock down

### Firewall the mesh port to WireGuard only

The MeshGPU port (`udp/9990`) should not be reachable on any public
interface. Concretely, on the server:

```bash
# Linux + ufw
sudo ufw allow in on wg0 to any port 9990 proto udp
sudo ufw deny  in        to any port 9990 proto udp

# Linux + nftables, equivalent:
nft add rule inet filter input iifname "wg0" udp dport 9990 accept
nft add rule inet filter input udp dport 9990 drop
```

Open `udp/51820` (or whatever WireGuard port you picked) only on the
public interface, since the desktops dial in to it.

### Disable trust-on-first-use

Once all three nodes have exchanged invites and you can see them in
`meshgpu status`, restart each daemon with `--no-tofu`:

```bash
meshgpu start --no-tofu
```

After that, no new node can join without you removing `--no-tofu` and
issuing a fresh invite. This eliminates the only remaining window in
which a network attacker who reaches the mesh port could try to join.

---

## Operational notes

- **Restarting WireGuard does not break MeshGPU.** Sessions are over
  QUIC, which has connection migration; brief tunnel hiccups are
  transparent.
- **Persistent keep-alive** (`PersistentKeepalive = 25`) on the dialing
  side is important. Without it, NAT mappings on home routers time out
  in a few minutes and the tunnel goes one-way until either side sends
  fresh traffic.
- **The server doesn't need a GPU.** It only needs to be reachable. You
  can still run MeshGPU on it (it'll show zero local models) and it'll
  act as the hub for the clients to discover each other. If you don't
  want it to ever serve inference, leave Ollama off and the daemon will
  report zero local models; routing will skip it.
- **WireGuard MTU** defaults to 1420 on Linux, which is fine for QUIC.
  If you see fragmentation or stalls, bring it down (`MTU = 1380` in
  the `[Interface]` block on both ends).
- **Multiple WireGuard networks.** Pick a non-overlapping `/24` for the
  mesh (the `10.42.0.0/24` above is just an example). If you already use
  WireGuard for something else, route this on a separate interface
  (`wg1` etc).

---

## Rendezvous-based discovery (no WireGuard required)

For deployments where at least one node has a stable, reachable address
(public IP, port-forwarded home connection, or a small cloud instance),
the simpler path is to run *that* node as a **directory** and have the
others register with it. This is the built-in rendezvous mechanism
shipped in Phase A2.

### Topology

```
  ┌───────────────┐                    ┌───────────────┐
  │ workstation   │                    │ laptop        │
  │ (no public IP)│                    │ (no public IP)│
  └───┬───────┬───┘                    └───────┬───────┘
      │       │ register / lookup              │
      │       └───────┐         ┌──────────────┘
      │               ▼         ▼
      │           ┌──────────────────┐
      └──────────►│ server           │
                  │ public IP        │
                  │ --enable-directory
                  └──────────────────┘
```

Each node still talks QUIC directly to every other node it has a
connection with; the directory only answers "where is peer X right
now?" The redeeming node verifies the target's pinned public key on
the second hop's mTLS handshake, so a malicious directory can only
deny service, not impersonate the target.

### Setup

1. Start the directory node:

    ```bash
    meshgpu start --enable-directory --mesh-port 9990
    ```

   This is a normal `meshgpu start` plus directory acceptance. The
   directory node can also serve inference normally.

2. From the directory node, hand each other peer a direct invite to
   the directory:

    ```bash
    meshgpu invite create --addr <server-public-ip>:9990
    # workstation gets one, laptop gets one
    ```

3. Each peer starts and connects to the directory using its direct
   invite:

    ```bash
    meshgpu start --connect "mesh3-..."
    ```

   This puts them in the trust set on both sides.

4. **(Coming soon: automatic periodic registration.)** For now, each
   peer can register manually after connecting via the directory
   protocol. A future revision will register automatically based on a
   `[rendezvous]` config block.

5. To grant a third peer access to one of the others via the directory,
   the target generates a rendezvous invite:

    ```bash
    # on workstation, after it has registered with the server:
    meshgpu invite create --addr <server-public-ip>:9990 --via-rendezvous
    ```

   The resulting `mesh3r-...` invite tells the redeemer "ask the
   rendezvous at this address for me." The redeemer must already have
   an open connection to the rendezvous (step 3) for the lookup to go
   through.

### Limitations

The directory solves **address discovery** but does not yet solve
**bidirectional NAT**. The looked-up address has to be reachable from
the redeemer — either because the target is on a public IP or because
it has a port forward. Two nodes both behind symmetric NAT still cannot
reach each other without WireGuard or a future hole-punching extension.

For the common topology of "two clients behind home NATs and one
public server," the directory is exactly enough: the server reaches
both, and either client reaches the other *through* the server's
inference relay. Direct client-to-client requires either WireGuard
(this section) or port forwarding on at least one side.

## When to pick which

| Situation | Recommended |
|-----------|-------------|
| All nodes on one LAN | Neither; plain `meshgpu start` works |
| Mix of LAN and one public node | Directory mode on the public node |
| All nodes behind NAT, no public node | WireGuard |
| You want everything encrypted at the network layer too | WireGuard |
| You want to avoid running a tunnel daemon | Directory mode |

WireGuard is the boring, well-understood option and remains the
recommendation when no node has a public address. The directory is a
lighter-weight alternative that removes the tunnel when even one node
is reachable.
