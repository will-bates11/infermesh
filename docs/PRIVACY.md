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

**To peers you have joined to your mesh.** A node only talks to nodes it has
been connected to with an invite, or that connected to it. Mesh traffic is
QUIC with mutual TLS, so the network path cannot read it. Between peers, a
node shares:

- its node name and public key;
- the names of the models it offers, and which are loaded;
- whether it reports an accelerator, and whether it is accepting requests;
- the names and public keys of the nodes it is directly connected to, unless
  the receiving peer is one your trust policy shuts out;
- the inference requests it routes to that peer, and the responses.

A peer that runs or forwards a request sees its full content, including the
prompt and the response. There is no end-to-end encryption above the
transport. Only join nodes whose operators you trust with that content. See
[THREAT_MODEL.md](THREAT_MODEL.md) for the details.

**To a rendezvous node, if you use one.** The optional rendezvous path
(`--rendezvous`) registers a node's public key and network address with a
rendezvous node so peers can find each other. A rendezvous node is one that
someone in your mesh runs; the project does not operate one.

**To GitHub, when you run `infermesh self-update`.** That command asks
GitHub's API for the latest release and downloads the binary. GitHub sees the
request as it would any download. Nothing is checked or downloaded in the
background: a node never contacts GitHub unless you run the command.

## What a node keeps

Everything is stored locally, under the data directory (`~/.infermesh` by
default):

- the node's identity key;
- saved peers (name, address, public key);
- the trust policy;
- configuration, including any API keys you set for the HTTP API.

Request and response content is not written to disk by InferMesh. Log output
goes to the terminal or wherever you direct it, and records events such as
model names, peer names, status codes and errors, not prompt or response text.
The recent routing decisions shown in `/v1/status` and the dashboard are held
in memory and record which peer served which model, not the content.

Conversations in the web console's chat are kept in your browser's local
storage on the machine you use it from.

## Who can see what through the HTTP API

When API keys are configured, an inference-scoped key can list models and send
requests. It cannot see peers, addresses, or any other topology; those are
shown to admin keys only.

## Questions

Open an issue at <https://github.com/will-bates11/infermesh/issues>, or use
the contact in [SECURITY.md](../SECURITY.md) for anything sensitive.
