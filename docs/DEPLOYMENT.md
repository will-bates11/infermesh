# InferMesh Deployment Guide

How to run InferMesh across three (or more) machines that are not on the
same LAN. The fastest path is to run WireGuard between the nodes and
advertise the WireGuard addresses in InferMesh invites. This gives you a flat IPv4
network on top of whatever real-world routing exists, makes invite codes
behave the same way they do on a LAN, and avoids opening the mesh port
on any public-facing router.

The running example below uses three nodes: `workstation`, `laptop`, and
`server`. They could be anywhere (three rooms, three cities) as long as
the server has a publicly reachable address (or a stable hostname that
resolves to one).

---

## Why WireGuard

InferMesh's QUIC transport is already authenticated and encrypted by mTLS
with Ed25519 keys, so WireGuard is **not** providing the cryptographic
guarantees here. It's solving three operational problems:

1. **NAT traversal.** Home routers usually let outbound UDP through but
   not inbound. A WireGuard tunnel established outbound to a public host
   stays open and lets the rest of the mesh reach you over the tunnel.
2. **Stable addressing.** WireGuard gives each peer a fixed private IP
   (e.g. `10.42.0.1`, `10.42.0.2`, `10.42.0.3`) regardless of what their
   ISP-assigned WAN address happens to be today. Your `peers.json` does
   not break when your home IP changes.
3. **No public exposure.** InferMesh itself listens for mesh traffic on
   all interfaces, so this comes from the firewall rule in Step 5: with
   it, UDP/9990 is reachable only through the tunnel and nothing on the
   public internet sees an InferMesh port.

InferMesh also ships a built-in rendezvous / hole-punch path that connects
peers through common (cone) NATs without port forwarding or WireGuard
(see [Hole punching for two-NAT connections](#hole-punching-for-two-nat-connections)
below). WireGuard remains the recommended option when you need to
traverse symmetric NAT, want stable addressing across changing
ISP-assigned IPs, or want the mesh port kept off the public internet
entirely, none of which the hole-punch path provides.

---

## Topology

For three nodes, hub-and-spoke is the simplest setup. The publicly
reachable machine (the server, in this example) is the hub. Both
desktops dial it. Each desktop then holds one InferMesh connection, to
the server. A desktop reaches the other desktop's models through the
server, which forwards the request (requests are forwarded at most two
hops).

```mermaid
flowchart TD
    ws["workstation<br/>wg: 10.42.0.2<br/>infermesh :9990"]
    lt["laptop<br/>wg: 10.42.0.3<br/>infermesh :9990"]
    srv["server (public IP)<br/>wg: 10.42.0.1<br/>wg listen: udp/51820<br/>infermesh :9990"]
    ws -->|"WireGuard tunnel"| srv
    lt -->|"WireGuard tunnel"| srv
```

If the server is reachable from both clients, hub-and-spoke is enough:
the WireGuard config tells each client to route the entire `10.42.0.0/24`
network through the tunnel, and the kernel routes packets between clients
via the server.

If you want clients to talk to each other without the server in the
middle (lower latency), use a full-mesh WireGuard config (the same setup
with extra `[Peer]` blocks) and also exchange InferMesh invites between
the clients. A full-mesh tunnel alone does not create direct InferMesh
connections; nodes only connect to peers they were given an invite for. The rest of this guide uses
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
- `privatekey`: keep secret, never share
- `publickey`: share with the other peers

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
fix that before adding InferMesh.

---

## Step 4: Run InferMesh on the WireGuard addresses

On every machine, initialize InferMesh once:

```bash
infermesh init --name "<machine name>"
```

### On the server

Start the daemon. It binds to `0.0.0.0:9990` by default, which is fine:
WireGuard is the only network the server should be accepting QUIC on,
but we leave the OS firewall responsible for that (covered below):

```bash
infermesh start --mesh-port 9990
```

In a second terminal, generate an invite that advertises the
**WireGuard** address, not the public one:

```bash
infermesh invite create --addr 10.42.0.1:9990 --expires-hours 1
```

An invite is not tracked or used up by the node that issued it: it only
carries the address to dial, the key to expect, and an expiry. Any number
of nodes can redeem the same code until it expires, so one code serves
both clients. Keep the expiry short, and switch to `--no-tofu` (below)
once everyone has joined, because until then the server admits any node
that reaches its mesh port, with or without an invite.

### On each client

```bash
infermesh start --connect "mesh3-..."   # the invite issued for this client
```

After the first successful connect, the peer is saved in
`~/.infermesh/peers.json` with its WireGuard address. Future restarts
reconnect automatically.

### Verify

```bash
infermesh status
```

On the server this shows both clients as connected peers. On a client it
shows one peer, the server. `local_models` is from the local Ollama on
this node; `mesh_models` lists everything reachable through the mesh,
including the other client's models, attributed to the server that
forwards to them.

---

## Step 5: Lock down

### Firewall the mesh port to WireGuard only

The InferMesh port (`udp/9990`) should not be reachable on any public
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
`infermesh status`, restart each daemon with `--no-tofu`:

```bash
infermesh start --no-tofu
```

After that, no unknown node can connect inbound. To add a node later
without dropping `--no-tofu`, have the new node issue an invite and run
`infermesh peers add <invite>` on the locked-down node: a connection the
node makes itself is trusted. This eliminates the only remaining window in
which a network attacker who reaches the mesh port could try to join.

### Per-peer authorization (trust.toml)

`--no-tofu` controls *who can connect*. The trust policy controls *what
a connected peer can do*. By default any connected peer can invoke any
model on you. For mesh-with-strangers (or just to scope what your
brother's workstation can call on the server), edit `~/.infermesh/trust.toml`
or use the `infermesh trust` subcommand:

```bash
# Peers are named the way `peers list` shows them: by fingerprint or node name.
infermesh peers list
#   ctsuGZShfHz -- workstation (192.168.1.50:9990)

# Grant that peer access to llama* models, capped at 60 requests/min:
infermesh trust add ctsuGZShfHz --model 'llama*' --rate 60

# Multiple model patterns, with a 30-day expiry and a note. A node name works
# too, as long as only one saved peer has it:
infermesh trust add workstation --model qwen3:8b --model 'mistral*' \
  --expires-hours 720 --note "workstation"

# Also let that peer make this node download the models it is granted
# (`infermesh models pull`). Never implied by anything else:
infermesh trust add workstation --model 'qwen*' --allow-pull

# Switch to deny-by-default (only listed peers may invoke anything):
infermesh trust default --deny

# Inspect what's loaded:
infermesh trust list
infermesh trust show     # full TOML

# Revoke a peer (rewrites their entry to deny-all, which overrides the default):
infermesh trust revoke ctsuGZShfHz

# Delete a peer's entry, returning it to the default (undoes add and revoke):
infermesh trust remove ctsuGZShfHz
```

`revoke` and `remove` are not the same. A revoked peer keeps an entry that
denies it every model even when `default_allow = true`; a removed peer has no
entry and is allowed or denied by the default like any other ungranted peer.

Deleting `trust.toml` under a running node does not reset the policy: the
daemon keeps enforcing what it last loaded until the file reappears or the node
restarts. `trust show` and `trust list` read the file, so they warn when it is
missing and a daemon is recorded in the same data directory.

A peer can also be given as its full 64-hex public key, which is what
`trust.toml` stores and what `peers list --json` prints as `public_key`. Use
that form to grant a peer before it has ever connected, since a fingerprint or
name can only be resolved for a peer this node has saved.

A running daemon picks up policy changes within a few seconds; no restart is
needed. The file format is:

```toml
default_allow = false

[[grants]]
peer = "<64-hex public key>"
models = ["llama*", "qwen3:8b"]
rate_per_minute = 60
expires_at = 1900000000
note = "workstation"
allow_pull = true
```

`allow_pull` lets that peer ask this node to download a model that `models`
covers. It is optional and absent means no. A pull writes to this node's
disk, so nothing else grants it: not `default_allow = true`, and not a grant
that only lists models. The peer may be connected directly or be reaching this
node through another one; either way the grant names the node the pull
started from, never the node that carried it. `trust add` writes the whole
entry, so re-adding a peer without `--allow-pull` takes the permission away.

Glob patterns: `"*"` matches anything, `"prefix*"` and `"*suffix"` match
affixes, anything else is exact. An empty `models = []` is the "explicit
revoke" shape produced by `trust revoke`; `trust remove` deletes the
entry instead.

The rate limiter is per-peer (one token bucket per pubkey, shared
across concurrent streams). State is snapshotted to
`~/.infermesh/rate_limiter.json` every ~10 seconds when buckets change,
so a daemon restart preserves consumed-token state instead of giving
attackers a free reset. Buckets idle for more than 24 hours are
discarded on reload (they'd be fully refilled anyway).

When a peer is denied, the QUIC stream is reset with a typed code
(1 = denied, 2 = rate-limited). The originator's proxy decodes that
and returns a clean HTTP status:

- `403 Forbidden` with `error.type = "permission_denied"` when the
  responder's trust policy refused the request.
- `429 Too Many Requests` with `error.type = "rate_limit_exceeded"`
  when the per-peer bucket was empty.
- `502 Bad Gateway` only for unrelated relay failures (connection
  reset, malformed response, etc.).

For SSE streaming endpoints (`/v1/chat/completions` and `/v1/completions`
with `stream: true`), a denial arrives as the same `403` / `429` JSON
response a non-streaming request gets, because the proxy waits for the
peer's first chunk before it opens the stream. Only a failure after
output has started is reported in-band, as an `error` SSE event.

---

## Operational notes

- **Restarting WireGuard is recoverable.** A tunnel hiccup of a few
  seconds goes unnoticed. An outage longer than the mesh idle timeout
  (10 seconds by default) drops the connection and fails requests in
  flight; the nodes redial each other on their own, within about 30
  seconds of the tunnel returning.
- **Persistent keep-alive** (`PersistentKeepalive = 25`) on the dialing
  side is important. Without it, NAT mappings on home routers time out
  in a few minutes and the tunnel goes one-way until either side sends
  fresh traffic.
- **The server doesn't need a GPU.** It only needs to be reachable. You
  can still run InferMesh on it and it'll act as the relay between the
  clients: it advertises each client's models to the other and forwards
  their requests. If you don't want it to ever serve inference itself,
  leave Ollama off; the daemon reports zero local models and still
  forwards.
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
others register with it. This is the built-in rendezvous mechanism.

### Topology

```mermaid
flowchart TD
    ws["workstation<br/>(no public IP)"]
    lt["laptop<br/>(no public IP)"]
    srv["server<br/>public IP<br/>--enable-directory"]
    ws -->|"register / lookup"| srv
    lt -->|"register / lookup"| srv
    ws -->|"QUIC mesh connection"| srv
```

Each node still talks QUIC directly to every other node it has a
connection with; the directory only answers "where is peer X right
now?" The redeeming node verifies the target's pinned public key on
the second hop's mTLS handshake, so a malicious directory can only
deny service, not impersonate the target.

### Setup

1. Start the directory node:

    ```bash
    infermesh start --enable-directory --mesh-port 9990
    ```

   This is a normal `infermesh start` plus directory acceptance. The
   directory node can also serve inference normally.

2. From the directory node, hand each other peer a direct invite to
   the directory:

    ```bash
    infermesh invite create --addr <server-public-ip>:9990
    # workstation gets one, laptop gets one
    ```

3. Each peer that should be findable starts with `--rendezvous` and
   its direct invite to the directory:

    ```bash
    infermesh start --rendezvous "mesh3-..."
    ```

   This connects it to the directory, puts each in the other's trust
   set, and registers the peer's current address.

4. Registration is kept fresh automatically: the peer re-registers in
   the background for as long as it runs. This is flag-only; there is no
   config-file equivalent. A peer that will only redeem rendezvous
   invites, and never be the target of one, can use `--connect` in
   step 3 instead.

5. To grant a third peer access to one of the others via the directory,
   the target generates a rendezvous invite:

    ```bash
    # on workstation, running with --rendezvous as in step 3:
    infermesh invite create --addr <server-public-ip>:9990 --via-rendezvous
    ```

   The resulting `mesh3r-...` invite tells the redeemer "ask the
   rendezvous at this address for me." The redeemer must already have
   an open connection to the rendezvous (step 3) for the lookup to go
   through.

### Hole punching for two-NAT connections

The directory protocol includes a `RequestConnect` op that drives
QUIC simultaneous-open hole punching:

1. The redeemer issues `RequestConnect(target_public_key)` over its
   already-open connection to the rendezvous.
2. The rendezvous looks the target up and pushes a `PunchHint` to it
   over the target's existing registered connection. The hint carries
   the redeemer's authenticated public key (taken from the redeemer's
   mTLS cert) and the redeemer's observed external address.
3. On receipt, the target pre-trusts the redeemer's key and immediately
   calls `connect_with` toward the redeemer's address. This packet
   leaves the target's NAT, creating an outbound mapping.
4. The rendezvous returns the target's observed IP address, with the
   mesh port the target declared when it registered, to the redeemer.
   After a short delay (so the target's outbound has time to leave its
   NAT), the redeemer calls `connect_with` toward the target.
5. Both peers' QUIC Initials cross in flight. Each NAT now has a
   matching outbound mapping for the other's source 5-tuple, so the
   inbound packets are forwarded. The handshake completes; one
   direction wins the dedup-by-pubkey insert.

The mTLS pin on both sides is the target's / redeemer's identity, not
the rendezvous's, so a hostile rendezvous can only deny service;
it cannot impersonate either party or insert itself in the middle.

### When hole punching works

The redeemer dials the target's observed IP on the mesh port the target
declared, not on a port the rendezvous observed. A punch therefore also
depends on the target's NAT keeping the mesh port number on the outside
(most home routers do when the port is free). The table below has not
been measured against real NAT hardware; treat it as the expected
behaviour rather than a tested matrix.

| NAT type | Result |
|----------|--------|
| Full-cone | Works |
| Restricted-cone | Works |
| Port-restricted-cone | Works |
| Symmetric (carrier-grade NAT, some corporate) | Does not work; the address the rendezvous observed uses the rendezvous as destination, but the target's NAT will use a different external port for traffic to the redeemer. Use WireGuard. |

Most consumer home routers are one of the first three. Symmetric NAT
is mainly carrier-grade NAT on some mobile carriers and a few enterprise
firewalls. There is no protocol fix for symmetric NAT without a TURN-
style relay; that is out of scope today.

You can test which kind of NAT you're behind with any STUN tool;
projects like `stun` (Debian/Ubuntu) or `pystun3` print the mapping
behavior.

## When to pick which

| Situation | Recommended |
|-----------|-------------|
| All nodes on one LAN | Neither; plain `infermesh start` works |
| Mix of LAN and one public node | Directory mode on the public node |
| All nodes behind NAT, no public node | WireGuard |
| You want everything encrypted at the network layer too | WireGuard |
| You want to avoid running a tunnel daemon | Directory mode |

WireGuard is the boring, well-understood option and remains the
recommendation when no node has a public address. The directory is a
lighter-weight alternative that removes the tunnel when even one node
is reachable.
