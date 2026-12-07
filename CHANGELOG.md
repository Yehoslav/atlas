# Changelog

Notable changes to Atlas are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Atlas uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). The JavaScript
client under `clients/js/` has its own version and release history. Releases
before this file was added are described by their git tags.

## [0.1.0-alpha.5] - 2026-12-06

### Added

- Rotating API credentials stored in SQLite. `POST /api/v1/tokens` creates a
  token, `GET /api/v1/tokens` lists metadata, and `DELETE
  /api/v1/tokens/{id}` revokes one. A secret is shown once and kept only as a
  SHA-256 hash.
- `ATLAS_API_EXPOSED` to acknowledge an API reachable from another host. A
  local-only instance refuses API requests from outside loopback; a container
  also accepts its private bridge subnet.
- Live deployment settings over `GET`, `PATCH`, and `DELETE
  /api/v1/settings`. Supported mutable fields are validated, written to a
  private `settings.toml`, and applied without a restart; startup-only fields
  and environment overrides are left alone.
- `ATLAS_RENDITION_FORMATS` to generate only the encodings a site serves, from
  `jpeg`, `png`, `webp`, `avif`, and `jxl`.
- An official zero-dependency JavaScript client in `clients/js/`, version
  0.2.0, targeting compatibility marker 2 and wrapping live settings and token
  management.

### Changed

- The single environment-only bearer token is replaced by stored token rows.
  A fresh database requires `ATLAS_API_TOKEN` on its first start; the value
  seeds the first hashed token, and later starts may omit it. Upgrading from
  `0.1.0-alpha.4` starts with an empty token table, so that first start needs
  the variable once.
- Token lifecycle rules: an expiring token needs an active non-expiring
  anchor, the last active token cannot be revoked, and environment seeding
  cannot revive a revoked or expired secret.
- **Breaking:** the API compatibility marker is now `2`. Rendition
  negotiation honours `Accept` exclusions and returns `406` when no stored
  format is acceptable, and `/readyz` reports the configured generation
  formats.
- `POST /api/v1/images/{id}/renditions` adds missing configured formats without
  rewriting existing representations.
- Live settings changes preserve startup-only shape and leave existing assets
  untouched.
- A backup restore keeps the running instance's token rows instead of the
  snapshot's.

### Fixed

- The active-token limit is enforced in the same transaction as the insert.
- Environment examples keep the `ATLAS_API_TOKEN` placeholder commented out,
  so copying one unchanged cannot seed a public credential.
- The JavaScript client refuses redirects, keeps media URLs on the configured
  base, and reports unparsable responses through the Atlas error type.

[0.1.0-alpha.5]: https://github.com/yehoslav/atlas/releases/tag/0.1.0-alpha.5
