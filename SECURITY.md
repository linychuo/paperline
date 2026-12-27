# Security Policy

## Supported versions

The latest release (v0.2.x) receives security fixes. Older releases may not be
patched.

## Reporting a vulnerability

Please do not open a public issue for security vulnerabilities. Report them
privately to the maintainer via GitHub (private vulnerability reporting / a
private security advisory) or by email to the maintainer listed in the
repository.

Include:

- the version/commit,
- a description of the issue,
- steps to reproduce,
- the affected configuration (redact printer addresses/credentials).

## Deployment notes

- By default paperline listens on `*:1631` with no authentication. Add an ACL
  (see `docs/configuration.md`) or Basic auth + TLS.
- The service runs as a dedicated `paperline` user with systemd hardening
  (`NoNewPrivileges`, `ProtectSystem=strict`, `PrivateTmp`, `ProtectHome`,
  etc.).
- Keep the service updated; releases are versioned and installable from the
  Release page.
- The Web UI shows the printer's `device_uri`; restrict access if that is
  sensitive on your network.
