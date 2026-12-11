# Security Policy

## Supported Versions

| Version | Supported |
|---------|-----------|
| 1.0.x   | Yes       |

## Reporting a Vulnerability

Please do not report security vulnerabilities through public GitHub issues.

Instead, email **security@momidala.com** with:

- A description of the vulnerability and its potential impact
- Steps to reproduce or a proof-of-concept
- Any suggested mitigations if known

You should receive an acknowledgement within 2 business days. We will keep you informed as we investigate and address the issue.

## Scope

This policy covers:

- The `graydr` compiler (`graydr` crate)
- The `graydr-registry` server (`graydr-registry` crate)
- The graydr VSCode extension

## Registry Deployment Notes

`graydr-registry` ships with a deliberately minimal trust model, documented in
[`graydr-registry/README.md`](graydr-registry/README.md). Two points matter
before you expose it:

- **`GRAYDR_REGISTRY_TOKEN` is off by default.** With no token set, publishing
  and lifecycle changes — including the terminal `retired` transition — are open
  to anyone who can reach the port. Set a token, or keep the port private.
- **No TLS, no rate limiting, reads never authenticated.** Front the server with
  a reverse proxy for anything beyond a trusted private network.

A registry left open on a reachable network is a deployment issue, not a
vulnerability in the software — please configure it per that README rather than
filing a report.

## Out of Scope

- Vulnerabilities in third-party dependencies should be reported upstream
- Issues in generated IaC output (CloudFormation, Bicep, Terraform) are the responsibility of the consuming cloud provider
