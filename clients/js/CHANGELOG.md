# Changelog

Notable changes to `@atlas-media/client` are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the client uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). The client is
versioned independently of the Atlas service and its releases are tagged
`js-v<version>`.

## [0.3.0] - 2026-12-16

### Added

- `pruneRenditionsDryRun()`, `pruneRenditions()`, and `pruneRenditionsJob()`
  for `POST /api/v1/images/prune-renditions` and its job status route.
- `listJobs()`, `job(jobId)`, and `cancelJob(jobId)` for the unified async
  job listing, status, and cancellation routes.
- `PruneOptions`, `PruneResult`, `PruneDryRun`, `PruneStarted`,
  `PruneJob`, `JobKind`, `JobState`, `JobSummary`, `JobStateCounts`,
  `JobListOptions`, `JobListResponse`, and `ReRenderStarted` types, the
  optional `details` of `ErrorDetail`, and the `generation_pruned`,
  `rendition_pruned`, `invalid_target`, `invalid_limit`,
  `conflicting_prune_modes`, `current_generation`, `job_not_cancellable`,
  `job_queue_full`, `image_too_large`, `processing_timeout`, and
  `upload_processing_paused` error codes.
- `UploadPauseReason` and `UploadPaused` types; `summary().jobs.upload_paused`
  is either `null` or names why async upload processing was paused.
- `reRenderAsync()` resolves to `{ job_id, next }`; `next` continues a
  whole-collection walk when more than 1000 images remain.
- Support for the `animations` collection across the client: `"animation"` is
  an `AssetKind`, generic methods (`list`, `get`, `find`, `upload`,
  `uploadAsync`, lifecycle, actions, state and hash lookups) address
  `/api/v1/animations`, and `renditions()`, `reRender()`, `reRenderAsync()`,
  `reRenderJob()`, `pruneRenditionsDryRun()`, `pruneRenditions()`, and
  `pruneRenditionsJob()` accept a `kind` option of `"image"` or `"animation"`.
- `Asset.animation`, `RenditionRefresh.animation`, the `Animation` type,
  `FormatsResponse.animations`, `SummaryResponse.animations`, and the
  `max_animation_frames`, `max_animation_pixels`, and
  `animation_processing_timeout_secs` settings fields.
- The `animation_limit_exceeded`, `not_animated`, and `poster_not_found` error
  codes and the `ConvertibleKind` type.
- `posterUrl()` in the browser-safe media entrypoint and the authenticated
  client, for `/media/{id}/poster/w{width}` URLs.
- First-class backup and restore wrappers: `createBackup({ shallow })`,
  `listBackups()`, `downloadBackup(id, { headers, signal })`,
  `deleteBackup(id)`, `uploadRestore(body)`, and `applyRestore(uploadId)`.
  `downloadBackup()` returns the raw `Response` so archives can be streamed.
- `BackupCounts`, `InstanceFacts`, `BackupManifest`, `BackupInfo`,
  `BackupsResponse`, `CreatedBackup`, `RestoreReport`, `AppliedRestore`, and
  `CreateBackupOptions` types, plus the `restore_dropped_upload` error code.
- `healthz()` for `/healthz` and `openapi()` for `/api/v1/openapi.json`, both
  unauthenticated, with the `HealthResponse`, `OpenApiInfo`, and
  `OpenApiDocument` types.
- `fetchOriginal()`, `fetchMedia()`, and `fetchPoster()` for the public media
  routes, returning raw streamed `Response` objects without the bearer token
  and supporting conditional and byte-range headers.
- The remaining alpha.6 known error codes: `api_not_exposed`,
  `environment_override`, `invalid_settings`, the token lifecycle codes, and
  `unreadable_asset`.

### Changed

- Target Atlas API compatibility marker `5` (`ATLAS_API = 5`).
- Async job states are now `queued`, `running`, `completed`, `failed`, or
  `cancelled` across upload, re-render, and prune jobs; job-level errors are
  structured `ErrorDetail` objects. `summary()` reports every job family
  under `jobs`.
- Upload conversion failures use `413 image_too_large` for decoded image
  limits and `503 processing_timeout` with `Retry-After` for timeouts; a
  process-wide failure pauses async uploads with `503
  upload_processing_paused`.
- `buildSrcset()` takes an asset's `renditions` directly and keeps one
  candidate per actual width. `SrcsetEntry` is now just `{ width, url }`.

### Breaking

- Raise `MIN_ATLAS_VERSION` to `0.1.0-alpha.6`, the first Atlas release with
  the `animations` collection. `assertCompatible()` now rejects older servers;
  consumers that must stay on an older Atlas release should remain on the
  previous client line.
- `srcset(id)` and the `Srcset` type are removed, along with `srcset` on
  `RenditionRefresh`, because Atlas no longer has the srcset route. Build the
  string with `buildSrcset(asset.renditions)`.
- Upload job polling no longer uses `converting`/`ready`; check for
  `completed` (and `cancelled`) instead. `SummaryResponse.upload_jobs` is
  replaced by `jobs` with per-family state counts.

## [0.2.1] - 2026-12-07

### Changed

- Declare the MIT license in `jsr.json` instead of relying on the schema
  default.
- Publish from GitHub Actions with an OIDC token, so this and later versions
  carry a provenance statement. There are no API or runtime changes.

## [0.2.0] - 2026-12-07

### Added

- `settings()`, `updateSettings(patch)`, and `deleteSettings()` for the live
  deployment settings API (`GET`, `PATCH`, and `DELETE /api/v1/settings`).
- `createToken({ name, expiresInDays })`, `listTokens()`, and `revokeToken(id)`
  for rotating API tokens (`/api/v1/tokens`). The secret is returned only by
  `createToken()`; listing never includes secrets or hashes.
- `SettingsValues`, `SettingsResponse`, `SettingsPatch`, `CreatedToken`,
  `TokenInfo`, and `TokenListResponse` types, exported from the package
  entrypoint alongside generated declarations.

### Changed

- Target Atlas API compatibility marker `2` (`ATLAS_API = 2`).
- Raise `MIN_ATLAS_VERSION` to `0.1.0-alpha.5`, the first Atlas release that
  reports marker `2`.
- Type `rendition_formats` in settings patches as `RenditionFormat[]` rather
  than a bare string array.

### Breaking

- The client now requires Atlas `api: 2`. Consumers still on `api: 1` must stay
  on the `0.1.x` client line.

## [0.1.1] - 2026-11-29

### Changed

- Publish the package on JSR and document installation with `deno add` and
  `npx jsr add`, including the direct `jsr:@atlas-media/client@0.1` specifiers.

## [0.1.0] - 2026-11-29

### Added

- Initial release of the zero-runtime-dependency `AtlasClient` for trusted
  Node.js and CLI processes, covering reads, uploads, async upload jobs,
  renditions, re-render, state and hash lookups, bulk actions, and the trash.
- Browser-safe `@atlas-media/client/media` entrypoint for building media URLs
  and `srcset` without exposing an API token.
- Typed Atlas error envelope, caller-supplied abort signals, generated
  TypeScript declarations, and readiness compatibility checks.

[0.3.0]: https://github.com/yehoslav/atlas/releases/tag/js-v0.3.0
[0.2.1]: https://github.com/yehoslav/atlas/releases/tag/js-v0.2.1
[0.2.0]: https://github.com/yehoslav/atlas/releases/tag/js-v0.2.0
[0.1.1]: https://github.com/yehoslav/atlas/releases/tag/js-v0.1.1
[0.1.0]: https://github.com/yehoslav/atlas/releases/tag/js-v0.1.0
