# InferMesh Security Model

This document describes the security architecture of InferMesh: what is protected, how, and what is explicitly out of scope.

---

## Design Goals

InferMesh is designed for **trusted groups of users who want to share GPU resources** over a local network or the internet without a central server. The security model is built around:

1. **Peer identity verification** - You connect only to the specific peer you invited.
2. **Encrypted transit** - All mesh traffic is encrypted in transit.
3. **Explicit allowlisting** - With `--no-tofu`, no peer can join your mesh without your explicit action. The default trust-on-first-use mode is open to any node that can reach the mesh port; see [Peer Allowlist](#peer-allowlist).
4. **Optional API authentication** - The HTTP API can require a Bearer token.

---

## Transport Security: mTLS over QUIC

All peer-to-peer communication uses **QUIC with mutual TLS (mTLS)**:

- Each node generates an **Ed25519 keypair** at `infermesh init`. The private key is stored in `~/.infermesh/identity.key` (mode 0o600 on Unix, an owner-only ACL on Windows).
- For each QUIC connection, both sides present a **self-signed TLS certificate** backed by their Ed25519 key.
- The certificate is verified by checking the embedded public key against the expected peer key, not by a certificate authority. This is sometimes called **key-pinning**.
- **Both sides authenticate each other** (mTLS). An unauthenticated client cannot open a QUIC stream to a InferMesh node.

The ALPN protocol identifier is `infermesh/1`. Connections using a different ALPN are rejected.

Every QUIC stream's first JSON line carries an explicit `kind` discriminator (`"relay"`, `"capability"`, `"directory"`, or `"punch_hint"`) so the receiver dispatches on the declared type rather than guessing from the field set. Legacy peers that predate the discriminator are still accepted via structural detection; unknown `kind` values are rejected outright so a future protocol change cannot be silently downgraded.

---

## Peer Identity: Ed25519

Every node has a permanent Ed25519 identity:

- `infermesh init` generates a fresh 32-byte Ed25519 signing key.
- The public key (32 bytes) is the node's identity. Its fingerprint (first 8 bytes, base58-encoded) is displayed by `infermesh init` and in the startup output of `infermesh start`.
- The public key is embedded in invite codes so connecting nodes know exactly who they are connecting to.
- If the connecting node's certificate does not match the expected public key, the connection is dropped before any data is exchanged.

**Key rotation** is manual. `infermesh init --rotate --yes` replaces the identity in place and keeps the previous key as `identity.key.bak`. There is no rotation protocol: the new key is a new identity, so every peer has to re-add the node, and any trust grants naming the old key no longer apply.

---

## Peer Allowlist

InferMesh enforces an **explicit peer allowlist**:

- When a node starts, its allowlist is empty.
- A peer is added to the allowlist when you connect to it (`infermesh start --connect <invite>`, `infermesh peers add <invite>`, `POST /v1/peers`, `--lan-discovery`, or a rendezvous invite), or, in the default TOFU mode described below, when it connects to you. `infermesh invite accept <invite>` only tests an invite and saves nothing.
- On restart, the peers saved in `~/.infermesh/peers.json` are trusted again. A saved peer stays in that file while it is offline; it leaves only when you remove it (`infermesh peers remove`).
- By default the node runs in **trust-on-first-use (TOFU) mode**: any peer presenting a valid Ed25519 cert is admitted whenever its key is not already trusted. This window exists so a fresh node can accept inbound connections from invited peers. The invite is not a credential the issuer checks: it only tells the redeemer where to dial and which key to expect, so in this mode any node that can reach the mesh port can join, invited or not. Each TOFU admission is logged at WARN with the peer's fingerprint.
- Pass `--no-tofu` to `infermesh start` to lock the node down. With TOFU disabled, only keys already in `peers.json` (or added by an outbound connection this node makes, such as `--connect` or `peers add`) are accepted; new invites cannot be redeemed by an inbound connection until you restart without `--no-tofu`. One exception: a node started with `--rendezvous` admits a key that its rendezvous introduces for a hole punch, for a 30-second window, even under `--no-tofu`. The rendezvous is therefore trusted to introduce peers.

> **Recommended posture:** Start fresh without `--no-tofu` to bootstrap, exchange invites with all intended peers, then restart with `--no-tofu` once the mesh is stable.

**Revocation:** Removing a peer from the local allowlist (`infermesh peers remove <fingerprint>`) only takes effect on this node. There is no mesh-wide revocation. If a peer's identity key is compromised, every node in the mesh must independently remove it.

**A damaged allowlist stops the node.** `peers.json` is the allowlist, so a file that exists but cannot be read or parsed aborts startup rather than being treated as an empty one. Starting anyway would drop every explicitly trusted key and, because trust-on-first-use is the default, leave the node admitting whoever dialed it, all without the operator being told. An absent file is still fine: that is a fresh node.

---

## Rendering Peer Content

The web console's chat view formats model output as HTML. That output came
from whichever node served the request, so it is peer-controlled input being
turned into markup, and a mistake there would be the most valuable bug in the
project: `/dashboard` and `/v1/*` share an origin, and the console keeps the
API key in `sessionStorage`. Script running on that page could read the key
and drive the admin API, which is the one thing the trust policy is meant to
deny a peer. Multi-hop forwarding widens the set of authors further, since a
response can come from a node two hops out that was never invited here.

Two independent layers, either of which is sufficient:

**The renderer refuses to produce markup from input.** Control characters are
stripped first, which is what makes its internal placeholders unforgeable.
Fenced and inline code are lifted out before anything else, so their contents
are never reinterpreted. Everything remaining is HTML-escaped *before* any
markdown rule runs, so every rule operates on inert text and only ever adds
tags of its own. Link targets are checked against an allowlist of schemes and
anything else renders as plain text. The syntax highlighter tokenizes raw
source but escapes each token as it emits it.

**The page cannot execute injected script even if the renderer fails.** The
console's stylesheet and script are served from their own routes rather than
inlined, so the response carries `script-src 'self'` with no `unsafe-inline`.
An injected `<script>` or `onerror=` handler is refused by the browser.
`connect-src 'self'` means script that did somehow run could not send anything
to another origin, and `default-src 'none'` refuses anything not named.
`style-src 'self'` discards injected inline styles, `form-action 'none'` stops
a form from posting anywhere, and `frame-ancestors 'none'` stops another site
from framing the console.

Conversations are kept in the browser's `localStorage`, including each reply's
model, token counts, timing and where it ran. Unlike the API key they outlive
the tab, and any script on the console's origin can read them. They are
treated as untrusted input when read back: malformed entries are dropped, and
every stored field is escaped or type-checked before it is painted.

`scripts/test-dashboard-md.js` covers the renderer against a set of hostile
payloads, asserting that every tag and attribute in the output comes from the
renderer's own allowlist. Both layers are verified in a real browser against a
backend that answers with those payloads.

---

## Trust Policy Propagation

`trust.toml` is re-read by a running node every few seconds, so an edit made
with `infermesh trust` or by hand takes effect without a restart. This matters
most for revocation: the window between deciding to cut a peer off and that
decision being enforced is exactly the window in which the operator believes
they are protected and are not.

Two failures deliberately leave the policy already in effect alone rather than
adopting a new one:

- **A file that does not parse.** Someone is probably mid-edit. Falling back to
  the allow-all default on a syntax error would silently widen access, which is
  the same thing the startup loader refuses to do.
- **A file that has disappeared.** Absent means "default policy" to a starting
  node, but for a running one it is far more likely to be an accident, and
  re-opening the node because a file vanished is not a useful behaviour.

Both are logged at ERROR/WARN, and the reload is retried on the next tick, so a
file saved in a broken state is picked up as soon as it parses.

### What a peer is told

The policy decides what a peer is told as well as what it is served. A node's
advertisement to a peer lists only the models the policy lets that peer use,
and the same filter applies to the models it reports as reachable through it
and to the list of models it currently holds in memory. A peer the policy
allows nothing is told nothing: no models, no residency or accelerator
information, and that the node is not accepting requests. This holds for the
first exchange on a new connection as well as for every later refresh.

Before this, a node that had locked a peer out still sent it the whole
catalogue, with each model's size, quantization and context length, which of
them were loaded and whether an accelerator was in use. The peer listed them
as available, re-advertised them to its own neighbours as reachable, and
routed requests that could only be refused.

What this does and does not give you:

- **Request-time enforcement is still the control.** The advertisement is
  what a well-behaved peer acts on; a peer can ask for any model name it
  likes, and the answer for one it may not use is a refusal. Filtering the
  advertisement removes the disclosure and the wasted attempts, not the need
  for the check.
- **A denied peer cannot tell a denial from an empty node.** That is
  intended. It does mean such a peer gets "model not found" from its own
  node, not "permission denied", for a model it was never told about.
- **A change takes effect at the next advertisement.** An edit through the
  API re-advertises at once; an edit to `trust.toml` does so when the file is
  re-read, within a few seconds; an expiring grant is noticed at the next
  capability refresh (`capability_refresh_secs`, 30 by default). In that
  window the peer holds an advertisement older than the policy, and a request
  it sends is refused at request time.
- **It hides the catalogue, not the node.** A denied peer that is connected
  still knows this node exists, its name and its address. Keeping a peer from
  connecting at all is the allowlist's job (`--no-tofu`).
- **Admitted peers are told who else is connected.** A node's advertisement
  also lists its directly connected peers, by public key and node name, so
  that a request addressed to a machine (a model pull) can be sent through
  it. Every peer the policy lets use at least one model receives that list;
  a peer the policy allows nothing receives none. If the membership of your
  mesh is itself sensitive, do not connect peers you would not show it to.
  The list a node receives is the sender's claim and is not verified: a
  false entry can make a pull fail, and cannot make any node act, because
  the node named decides from the originator's signature.
- **Models reachable through this node are filtered by this node's policy
  only.** A model two hops away is also subject to the policy of the node
  that serves it, which judges the request against its signed originator
  (the node the request started from), not against the node in between. See
  [Relay Provenance](#relay-provenance).

---

## Relay Provenance

mTLS authenticates the peer on the connection. While every relay was a single
hop that was also the request's author, so evaluating the trust policy against
the connection was correct.

Multi-hop forwarding separates the two. If B forwards C's request to A, the
connection A sees belongs to B. Judging the request as B's would let a peer A
has explicitly revoked launder work through any node A still trusts, inverting
A's policy without A ever seeing it.

So the originator signs, and the responder evaluates the signature:

- The originator signs a domain-separated payload binding its own public key,
  a Unix timestamp, the relay method, and the SHA-256 of the request body. The
  body hash is what stops a forwarder from detaching a captured signature and
  attaching it to a different request.
- The responder verifies that signature and applies its trust policy and rate
  limit to the **verified originator**, not to the peer on the connection.
- A forwarder cannot forge the signature. If it substitutes its own identity
  instead, the request is judged as its own, which is the correct outcome.
- A malformed or non-matching signature is a hard refusal: the stream is reset
  as a bad request, which the caller's node reports as `502`.
  It is never silently downgraded to "judge this as the carrier", because that
  downgrade would be exactly the laundering path.
- Timestamps must be within `MAX_CLOCK_SKEW_SECS` (300 s) of the responder's
  clock, in either direction. A captured signature stays replayable for that
  window; replaying an inference request costs the responder compute rather
  than granting new authority, so a window measured in minutes is the right
  trade against clock skew between nodes.

**Limits.** Provenance authenticates *who asked*, not *who is allowed to carry*.
An intermediate node still sees the plaintext request and response of anything
it forwards, so forwarding is only appropriate among nodes you already trust
with the content. A node that does not want to carry traffic for others can
refuse at its own trust policy, which is evaluated on every forwarded request
just as it is on a direct one.

**Requests without provenance** (a peer running a build that predates it) are
accepted and judged against the connection, exactly as before, but are never
forwarded onward, so the unsigned path cannot be used to reach a third node.

### Model pulls

A pull asks a node to download a model. It writes to that node's disk and
uses its bandwidth, which is a stronger capability than running a model that
is already there, so it has its own rule:

- **A pull needs an explicit grant.** The target acts only if its policy has
  an unexpired entry for the originator's key with `allow_pull = true` and a
  `models` pattern matching the model. `default_allow = true` never permits
  a pull, and neither does a grant without the flag. The rule is the same
  whether the originator is connected to the target or reaching it through
  another node.
- **The permission belongs to the originator, not the carrier.** The target
  evaluates the verified originator from the provenance signature. A
  forwarding node that holds the permission itself cannot lend it, and one
  that substitutes its own identity is judged as itself.
- **A pull is addressed, and the address is signed.** The request body names
  the target node's public key alongside the model, and the provenance
  signature covers the body. A forwarder cannot swap the model or point the
  pull at a different node. A node that receives a pull addressed elsewhere
  only passes it on to exactly that node, if directly connected, and never
  runs it. A pull that arrives through another node without naming a target
  is refused.
- **Each node in between applies its own policy** to the originator before
  carrying the request, and the hop limit and loop guard of forwarded
  inference apply. `--anywhere` picks a connected peer and never reaches
  past one.
- **Replay is bounded, not excluded.** Within the 300 s freshness window a
  node that carried a pull can deliver it again. The effect is a repeat of
  the pull the originator asked that target for: the same model on the same
  node, which the backend treats as already present. It cannot be turned
  into a different model or a different node. Pulls are also limited to 10
  per minute per originator on each node.
- **What a grant holder can do** is make the node download any model its
  `models` patterns match, as often as the rate limit allows. Scope the
  patterns accordingly; `"*"` with `allow_pull` lets that peer fill the disk.

---

## Invite Codes

Invite codes are short-lived, self-describing codes (replayable until they expire, not single-use, see Limitations below) that encode:

- The inviting node's IP address (IPv4 or IPv6) and mesh port.
- The inviting node's 32-byte Ed25519 public key.
- An expiry timestamp (default: **1 hour** from creation; configurable with `--expires-hours`).
- An XOR checksum byte for typo detection.

Format: `mesh3-<base58(1-byte address family + 4- or 16-byte IP + 2-byte port + 32-byte pubkey + 8-byte expiry + 1-byte checksum)>` (rendezvous-brokered invites use the `mesh3r-` prefix; the checksum covers the prefix so a flipped one is rejected). Legacy `mesh2-` codes are still accepted on decode, as are `mesh-` and unprefixed codes from the earliest builds, which carry no expiry or checksum.

**Security properties:**
- An invite code that has expired is rejected on decode.
- An intercepted code can be used to connect to the inviting node (the network location is public information). The connecting node passes the mTLS handshake on the strength of a freshly generated Ed25519 keypair, so an interceptor can join the mesh while TOFU is open and the invite is unexpired.
- An invite code does not let an attacker impersonate the inviter; only join as a new peer.

**Limitations:**
- Invite codes are not single-use. Any party who reads the code can join the mesh as long as the inviter is in TOFU mode and the code has not expired. Mitigations: short `--expires-hours`, transmit invites only over confidential channels, and switch to `--no-tofu` after the intended peer joins.
- The expiry default is 1 hour to limit exposure. Longer windows are accepted for batch onboarding but are explicitly riskier.

---

## API Authentication

The HTTP API (`/v1/*`) can require a Bearer token:

```toml
[auth]
api_key = "your-secret-key"
```

When set:
- All `/v1/*` requests must include `Authorization: Bearer <key>`.
- Requests without a valid key receive `401 Unauthorized` with an OpenAI-format error body.
- `/health` is always unauthenticated. It carries nothing and is what a load balancer polls.
- `/metrics` follows `[auth]` by default: it requires a Bearer token with the admin scope once any key is configured. See **Metrics exposure** below.

**Multiple named keys.** For a node shared by several callers, define named keys instead of (or alongside) the single `api_key`:

```toml
[[auth.keys]]
name = "alice"
key = "sk-alice-secret"
rate_per_minute = 60   # optional per-key request quota

[[auth.keys]]
name = "bob"
key = "sk-bob-secret"
```

Each key identifies a distinct caller, so one person can be revoked without rotating everyone's key, usage is attributed per key (request counts and prompt/completion token totals on `/v1/status` `auth_keys`, plus the `infermesh_http_requests_by_key_total` and `infermesh_http_tokens_by_key_total` metrics), and a key with `rate_per_minute` set is throttled by a per-key token-bucket limiter that returns `429 Too Many Requests` when the quota is exceeded. All configured keys are compared in constant time on every request, so timing does not reveal which key (if any) matched. The single `api_key` form is still accepted and behaves as a key named `default`.

**Key scopes.** Being able to run a completion and being able to change the mesh are different privileges, and a key carries one of two scopes accordingly:

- `inference` may call `/v1/chat/completions`, `/v1/completions`, `/v1/embeddings` and `GET /v1/models`, and reads a reduced `/v1/status`.
- `admin` may additionally use the management routes: mint invites (`POST /v1/invite`), add and remove peers (`POST /v1/peers`, `DELETE /v1/peers/{fingerprint}`), read and rewrite the trust policy (`/v1/trust`), make a peer pull a model (`POST /v1/models/pull`), read the full `/v1/status`, and scrape `/metrics`.

A `[[auth.keys]]` entry is `inference` unless it sets `scope = "admin"`. The single `api_key` is always `admin`. A valid key without the scope is refused with `403`.

The default is the restrictive one because of what the management routes are worth to someone who should not have them. Under trust-on-first-use, an invite admits whoever redeems it as a trusted peer; the trust policy is the only thing limiting what a peer may ask for; removing peers takes the mesh away from every other user of the node. A key given to a colleague so they can use a model should not be able to do any of that, and before scopes existed it could.

What an inference key can still learn: this node's name, whether the mesh is up, and the names of the models reachable from here, including ones served by peers. It is not told which peer serves a model, how many peers there are, their names, addresses or fingerprints, the routing log, or the names, quotas and usage of other keys. Those are withheld from `/v1/status` for such a key, `/v1/models` lists a mesh model's provider as `mesh` without naming the node, and `/metrics`, which carries the same facts as labels, is refused outright.

Limits of the scope split:

- It separates inference from administration. It does not separate one administrator from another: every `admin` key can do everything, including read every key's usage.
- It governs the HTTP API only. Anyone who can read `infermesh.toml` has every key, and anyone who can write `trust.toml` or `peers.json` in the data directory administers the node without the API.
- A node with no keys configured has no scopes. Every caller that can reach the port is an administrator.
- The web console keeps the key it is given in `sessionStorage`, so script running on the console's origin acts with that key's scope. Use an inference key in the console unless you are there to administer the node. See **Rendering Peer Content**.

**Without an API key configured**, anyone who can reach the HTTP port can call the API. By default, InferMesh binds to `127.0.0.1`, so only local processes can reach it. If you bind to `0.0.0.0`, set an API key.

**Metrics exposure.** `/metrics` is not just throughput numbers. It labels counters with the configured API-key *names*, each key's admitted-request and `429` totals, the names of every connected peer, and the current routing scores. That enumerates who has access to a shared node and how much each of them uses it, and it maps the surrounding fleet including which peers are degraded. None of it is reachable through the authenticated API without credentials.

So `/metrics` requires an admin-scoped key whenever one is configured. Scraping unauthenticated is a normal deployment when the endpoint sits on a private interface, so it stays configurable:

```toml
[metrics]
require_auth = false   # keep an existing scraper working on a trusted network
```

Unset means "follow `[auth]`". Setting `require_auth = true` with no key configured is rejected at startup rather than accepted: with no keys the auth layer admits every caller, so the setting would read as protection and provide none. When it is explicitly turned off on a node that does authenticate its API, startup says so and names what the endpoint discloses.

An authenticated scrape goes through the same middleware as any other request, so it is attributed to the presenting key and counts against that key's `rate_per_minute`. Give a scraper its own key with no quota, or a quota above the scrape interval; pointing Prometheus at a tightly quota'd key will return `429` and break the scrape.

InferMesh serves everything from one listener, so before this setting existed an operator could not close the gap at all. There is still no separate metrics bind address; if you need `/metrics` on a different interface from the API, firewall the port.

**Constant-time comparison:** The Bearer token check uses `subtle::ConstantTimeEq` so the comparison time does not leak the secret's content through timing side channels. Key length is not hidden: keys of different lengths are rejected without a constant-time pass. Keys are held and compared as configured, not hashed.

**Request body limit:** The HTTP server caps request bodies at 32 MiB (the same as the relay stream cap). Larger requests receive `413 Payload Too Large`.

---

## What Is In Scope

- **Peer impersonation:** A node without the correct private key cannot impersonate a trusted peer.
- **Man-in-the-middle on mesh traffic:** All mesh traffic is encrypted with QUIC/TLS. A passive observer cannot read request or response content.
- **Unauthorized peer joining:** With `--no-tofu`, a node whose key is not already trusted cannot join. In the default TOFU mode this is *not* protected: any node that can reach the mesh port is admitted, and the invite is not a credential. What such a node may then use is still bounded by the trust policy.
- **Prompt content privacy:** Inference requests relayed over the mesh are encrypted in transit. The node that runs the inference sees the plaintext, as does any node that forwards the request, but the network path does not.
- **Trust laundering across a forward:** A peer you have revoked or restricted cannot regain access by routing its request through a node you still trust. Trust decisions are made against the request's signed originator, not against whoever delivered it.

## What Is Out of Scope

- **Compromised peer node:** If a peer node is compromised, it can observe all inference requests it handles, including ones it merely forwards. InferMesh does not provide end-to-end encryption at the application layer beyond the transport.
- **Denial of service:** Per-peer trust policy and token-bucket rate limiting (`trust.toml`, `infermesh trust`) bound what a peer may ask for and how often, on forwarded requests as well as direct ones. They do not bound the cost of an individual permitted request, so a peer within its quota can still occupy your GPU with expensive work.
- **Invite code confidentiality:** Treat invite codes like passwords. Anyone who has the code can connect to your node during its validity window. Do not share invite codes in public channels.
- **Key storage security:** The private key at `~/.infermesh/identity.key` is protected by filesystem permissions (0o600 on Unix, an owner-only ACL on Windows). If an attacker has read access to your filesystem, they can steal the key. Full-disk encryption is recommended for production deployments.
- **API key strength:** InferMesh does not enforce a minimum API key length or complexity. Use a strong random key (e.g., `openssl rand -hex 32`).
- **Replay attacks on API requests:** The HTTP API does not use request signing or nonces. A captured API request can be replayed if the API key is still valid.

---

## Reporting Security Issues

See [SECURITY.md](../SECURITY.md) for the vulnerability disclosure process.
