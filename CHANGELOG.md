# Changelog

Notable changes to Atlas are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Atlas uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). The JavaScript
client under `clients/js/` has its own version and release history. Releases
before this file was added are described by their git tags.

## [0.1.0-alpha.6] - 2026-12-16

### Added

- An `animations` collection for GIF, animated WebP and animated AVIF, and
  APNG where the running ImageMagick reads it: `POST|GET /api/v1/animations`
  and `POST /api/v1/animations/{id}/renditions`. Each width gets animated
  WebP and AVIF renditions and a first-frame poster in JPEG or PNG, served at
  `/media/{id}/poster/w{width}`. A bare animation URL whose `Accept` names no
  animated format serves the poster. Asset metadata and the renditions answer
  list the posters under `animation.posters`.
- A startup probe that round-trips each animated format through the running
  ImageMagick; `GET /api/v1/formats` reports what it proved.
- `ATLAS_MAX_ANIMATION_FRAMES` (300), `ATLAS_MAX_ANIMATION_PIXELS`
  (24,000,000) and `ATLAS_ANIMATION_PROCESSING_TIMEOUT_SECS` (120), also
  settable through `/api/v1/settings`.
- `frame_count` and `duration_ms` on rendition rows (migration 0013).
- `POST /api/v1/images/prune-renditions` removes superseded rendition
  generations the caller names and stored formats that are no longer
  configured. It is a dry run unless `"dry_run": false` is sent, which starts
  a job polled at `GET /api/v1/images/prune-renditions/{job_id}`. The
  original, the current generation's configured formats and the bare URL are
  never touched. A document has nothing to prune and fails with
  `asset_not_found`.
- A pruned generation answers `410 generation_pruned` and a pruned format
  `410 rendition_pruned`, with `Cache-Control: no-store`. An error body may
  now carry a `details` object; the field is additive and does not change the
  compatibility marker.
- Unified async job discovery and control: `GET /api/v1/jobs` lists upload,
  re-render, and prune jobs with `kind`/`state` filters and pagination;
  `GET /api/v1/jobs/{job_id}` gives a unified summary; and
  `POST /api/v1/jobs/{job_id}/cancel` cancels a queued or running job.
  Cancelling an upload removes its kept original; cancelling a re-render or
  prune stops remaining items, while an item already in flight records its
  result. Up to 200 re-render or prune jobs may be active
  per family, answering `503 job_queue_full` with `Retry-After`.
- Async `202` responses carry `Location`, `Retry-After`, and
  `Cache-Control: no-store`; job status/list/cancel responses are `no-store`;
  busy `503` responses carry `Retry-After` and upload-slot contention is
  `503 upload_capacity`.
- Async re-render walks return a `next` cursor in the `202` response when more
  live images remain, so collections larger than 1000 can be re-rendered as
  consecutive jobs. Each job snapshots up to 1000 images, and explicit `ids`
  batches keep the same cap.
- Animations work through the detached and bulk paths: `POST
  /api/v1/animations?async=true` accepts an animation upload job, `POST
  /api/v1/animations/re-render` re-encodes animation batches and walks (with
  matching status routes and async jobs), and `POST
  /api/v1/animations/prune-renditions` prunes animation generations and
  unconfigured formats (with matching status routes). Unconfigured-format
  pruning never touches JPEG/PNG poster rows, while whole-generation pruning
  removes them with their generation. Migration `0017` records the asset
  collection on upload, re-render, and prune job rows; existing jobs default
  to images.
- Async upload failures are classified for logging and orchestration. A
  job-local corrupt or over-limit input fails only its own job, while the first
  process-wide failure (storage full, unwritable store, three consecutive
  processor spawn failures, or a disk-full or read-only conversion I/O
  failure) logs once and pauses async upload processing: new `?async=true`
  intake and active upload polls answer
  `503 upload_processing_paused` (without `Retry-After`, since the pause clears
  only on restart), queued jobs keep their originals, and
  `summary.jobs.upload_paused` reports the reason category. A restart clears
  the pause and resumes active uploads.

### Changed

- `POST /api/v1/animations?async=true` now accepts the upload as a detached
  job, answering `202` with the reserved `id` and a `job_id`; it previously
  answered `400 async_not_supported`. Animation bulk re-render and prune
  routes are additive collection routes.
- A conversion item captures one paired configuration and processor snapshot
  when it starts, so a live settings change cannot mix widths, formats,
  timeouts, or limits within it. Each re-render image and each upload waiting
  for a permit is its own item, so a batch may span a settings change while
  each image stays consistent. Prune apply jobs snapshot the configured
  formats at creation alongside their selection, and dry runs use one snapshot
  for the request; migration `0016` adds `prune_jobs.rendition_formats`, and
  legacy jobs without a snapshot capture and persist one on first resume.
- `422 multi_frame_unsupported` now points to `/api/v1/animations`. GIF is
  accepted there alone; `images` and `documents` still answer `415`. All of
  this is additive.
- All async job families now share the lifecycle `queued`, `running`,
  `completed`, `failed`, and `cancelled`, return structured `{code, message}`
  job errors, and include `kind` in their status responses.
  `summary.jobs` replaces `summary.upload_jobs` and counts every job family
  by state plus stale active jobs.

### Removed

- **Breaking:** the API compatibility marker is now `5`. Async upload job
  states no longer use `converting`/`ready` (use `queued`/`running` and
  `completed`); `summary.upload_jobs` is replaced by `summary.jobs`;
  upload-slot contention reports `upload_capacity` instead of
  `processor_unavailable`; decoded image dimension/pixel limits answer `413
  image_too_large` instead of `413 upload_too_large`; conversion timeouts
  answer `503 processing_timeout` with `Retry-After` instead of `422
  invalid_media`; and animation uploads accept `?async=true` with `202`
  instead of `400 async_not_supported`.
- **Breaking:** `GET /api/v1/images/{id}/srcset` is removed, along with the
  `srcset` field of the `POST /api/v1/images/{id}/renditions` answer. It
  returned only relative URLs, so it could not serve a site on another
  domain, and every fact it carried is already in the asset's `renditions`:
  build the `srcset` from those.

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

[0.1.0-alpha.6]: https://github.com/yehoslav/atlas/releases/tag/0.1.0-alpha.6
[0.1.0-alpha.5]: https://github.com/yehoslav/atlas/releases/tag/0.1.0-alpha.5
