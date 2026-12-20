# Security Policy

## Supported Versions

InferMesh is in early development (v0.x) and no release has been published yet. Security fixes land on the `main` branch, which is the only supported version. Once releases exist, only the latest will be supported.

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues.**

To report a vulnerability, use GitHub's private vulnerability reporting: open the repository's **Security** tab and choose **Report a vulnerability** (direct link: <https://github.com/will-bates11/infermesh/security/advisories/new>). The report is visible only to the maintainer. Include:

- A description of the vulnerability and its potential impact.
- Steps to reproduce, or a proof-of-concept if available.
- Any suggested mitigations.

You will receive an acknowledgment within 72 hours. If you do not hear back within that time, follow up by opening a GitHub issue mentioning that you sent a security report (without disclosing the details).

## Disclosure Policy

- Confirmed vulnerabilities will be fixed on `main` as soon as possible, and in a patch release once releases are being published.
- We will coordinate disclosure timing with you. The default is 90 days from initial report, or earlier if a fix is available.
- Credit will be given in the changelog unless you prefer to remain anonymous.

## Scope

Please review [docs/THREAT_MODEL.md](docs/THREAT_MODEL.md) for a description of what is and is not in scope for InferMesh's security model before reporting.
