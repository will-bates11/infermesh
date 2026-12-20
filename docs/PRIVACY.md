# Privacy

InferMesh is software you run on your own machines. There is no InferMesh
service, account, or server operated by the project, and the software sends
nothing to the project or to any analytics provider. It has no telemetry.

This document describes what an InferMesh node sends, to whom, and what it
keeps. It describes version 0.1.0 and later.

## What leaves a node

**To the inference backend you configure.** Requests are passed to the backend
set with `--ollama-url` or the OpenAI-compatible backend settings. If that
backend is a hosted service, its own privacy terms apply to what it receives.
With the backend kind set to `auto`, the node probes three well-known ports on
`localhost` and uses the first that answers.

**To peers you have joined to your mesh.** A node only talks to nodes it has
been connected to with an invite, nodes found through LAN discovery or a
rendezvous if you turned either on, and nodes that connected to it. Mesh traffic is
QUIC with mutual TLS, so the network path cannot read it. Between peers, a
node shares:

- its node name and public key;
- the names of the models it offers and, for each, its size class,
  quantization, family, capabilities and context length;
- which models are loaded, how large they are, and how much of each is on an
  accelerator;
- whether it is accepting requests, its mesh port, and its protocol version;
- the names of the models it can reach through other nodes;
- the names and public keys of the nodes it is directly connected to, unless
  the receiving peer is one your trust policy shuts out;
- the inference requests it routes to that peer, and the responses. A
  request that is forwarded onward carries the public key of the node it
  started from and of the nodes it has passed through.

A peer that runs or forwards a request sees its full content, including the
prompt and the response. There is no end-to-end encryption above the
transport. Only join nodes whose operators you trust with that content. See
[THREAT_MODEL.md](THREAT_MODEL.md) for the details.

**To a rendezvous node, if you use one.** The optional rendezvous path
(`--rendezvous`) registers a node's public key, the address the rendezvous
sees it at, and its mesh port with a rendezvous node so peers can find each
other. When another node asks to reach it, the rendezvous learns who asked for
whom, and passes the asker's public key and address to the target. The
rendezvous is also an ordinary peer, so it receives what any peer receives. A
rendezvous node is one that someone in your mesh runs; the project does not
operate one.

**To the local network, if you turn on LAN discovery.** `--lan-discovery` (off
by default) announces the node's name, public key and mesh port over mDNS to
every device on the local network, and connects to other InferMesh nodes it
finds there.

**To GitHub, when you run `infermesh self-update`.** That command asks
GitHub's API for the latest release and downloads the binary with its checksum
and signature. GitHub sees the request as it would any download. Nothing is checked or downloaded in the
background: a node never contacts GitHub unless you run the command.

## What a node keeps

Everything is stored locally, under the data directory (`~/.infermesh` by
default):

- the node's identity key, and the previous one after a key rotation;
- the node's display name;
- saved peers (name, address, public key);
- the trust policy, and per-peer rate-limit counters;
- a record of the running daemon (process id, listening address, backend URL),
  removed when it stops;
- configuration, including any API keys you set for the HTTP API or for the
  inference backend.

Request and response content is not written to disk by InferMesh. Log output
goes to the terminal or wherever you direct it, and records events such as
model names, peer names, status codes and errors, not prompt or response text.
The recent routing decisions shown in `/v1/status` and the dashboard are held
in memory and record which peer served which model, not the content.

The web console keeps its data in the browser you use it from, not on the
node. Conversations are in the browser's local storage and stay there until
you delete them: titles, messages, instructions, and for each reply the model,
token counts, elapsed time and where it ran, which can include a peer's name.
A display preference for the conversation list is kept there too. An API key
you enter in the console is in session storage and is gone when the tab
closes.

## Who can see what through the HTTP API

When API keys are configured, an inference-scoped key can list models and send
requests. It cannot see peers, addresses, or any other topology; those are
shown to admin keys only.

## Questions

Open an issue at <https://github.com/will-bates11/infermesh/issues>, or use
the contact in [SECURITY.md](../SECURITY.md) for anything sensitive.
