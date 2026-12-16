# The HTTP API

This is the reference for Atlas's HTTP surface: every route, how a rendition
URL resolves, how uploads and lifecycle work, and what a consumer asks to
find out whether Atlas can still serve an asset. Atlas is a prototype, so
this contract is pre-1.0 and may change in ways that break a consumer; the
schema only ever moves forward, additively, but the routes and the responses
are not frozen. `GET /readyz` publishes the `api` number that marks a
breaking change, so a deploy gate can see one coming. For what Atlas is and
how to run it, see the [`README`](../README.md).

The official JavaScript client is documented in
[`clients/js/README.md`](../clients/js/README.md). It wraps this HTTP contract
without adding routes or changing the server's compatibility marker.

## Implemented prototype API

Every route below that reads, changes, or renders an asset is *typed*: the
collection is part of the path, `images`, `documents` or `animations`. A
mistake is a `404` rather than a silent no-op, and a reader can see which
collection a call acts on. Only the two mixed-set endpoints (`state` and
`trash`) are untyped, because they exist precisely to span collections.

An asset's **kind** is what it is used for — `images` and `animations` get
renditions, `documents` do not — while its **format** is its media type: a
JPEG, a PNG, a PDF, an MP4. The two are independent. `POST /api/v1/documents`
accepts any allowlisted format, images and video included, so a diagram, a
scan or a clip can be stored whole and served untouched instead of being
re-encoded.

- `GET /healthz` — local process health. Answers `{"status":"ok"}` and touches
  nothing, so Compose can restart on it without a locked database becoming a
  restart loop.
- `GET /readyz` — unauthenticated readiness and the compatibility contract a
  deploy gate reads: `version`, `api`, the rendition widths and formats, and
  whether the volume has room for writes. `200` when the metadata database
  answers, `503` when it does not. See [Readiness and the compatibility
  marker](#readiness-and-the-compatibility-marker).
- `GET /api/v1/openapi.json` — unauthenticated OpenAPI 3.1 document generated
  from the same handlers the router serves. Not a committed file, so it cannot
  drift. See [The machine-readable
  contract](#the-machine-readable-contract).
- `POST /api/v1/images` — authenticated image upload. The body is the file
  itself; `Content-Type` must be `image/jpeg`, `image/png`, `image/webp`,
  `image/avif`, `image/jxl` or `image/heic`, and
  the optional `X-Original-Filename` header names it. Streams to disk, generates
  the configured renditions, and returns an asset ID, original metadata, and
  rendition URLs. With `?async=true` the bytes are checked the same way but the
  conversion runs detached: the answer is `202` with the reserved `id` and a
  `job_id`. See [Uploading without waiting](#uploading-without-waiting).
  A HEIC photograph may also be declared as `image/heif`: freedesktop.org
  makes `image/heif` the canonical type for a `.heic` file and keeps
  `image/heic` as its alias, so a browser, a file manager and a command line
  disagree about which spelling to send. Either is accepted, the bytes decide
  what the file is, and the asset is stored and served as `image/heic`
  whichever spelling it arrived under. `image/heic-sequence` is not a picture
  and is not accepted. No multi-frame image is accepted either: animated WebP,
  APNG, animated AVIF and HEIC sequences are refused with
  `422 multi_frame_unsupported` instead of being silently flattened to their
  first frame, and the refusal names the evidence (`ANMF` chunk, `acTL` frame
  count, movie-track sample count, sequence brand) and points to
  `/api/v1/animations`. GIF is accepted by `animations` alone, and is a `415`
  here and in `documents`. An asset whose original is animated and which was stored
  before this rule fails re-encode with the same code rather than quietly
  regenerating flattened renditions.
- `POST /api/v1/documents` — the same upload for `documents`. `Content-Type` may
  be any allowlisted format, images and video included. The file is stored and
  served untouched, with no renditions. `video/mp4` and `video/webm` are
  checked by container signature only — an `ftyp` video brand for MP4, the EBML
  magic and a `webm` `DocType` for WebM — so a renamed container is refused and
  no decoder, duration check or transcoding is involved. MP4 must carry an ISO
  video brand (`isom`, `mp42`, `avc1`, …) and never the still-image `avif`,
  `avis` or `heic` brands; Matroska is refused because its `DocType` is not
  `webm`. Video is served inline with byte ranges, because `<video>` seeking
  needs them.
- `POST /api/v1/animations` — the same upload for `animations`. `Content-Type`
  may be `image/gif`, `image/webp` or `image/avif`, and `image/png` for APNG,
  each only when the startup probe proved this ImageMagick build round-trips
  it; `GET /api/v1/formats` lists the ones on offer, and any other is a `415`.
  `image/jxl` and `image/heic` are never accepted here. The bytes must hold
  at least two frames: a still is `422 not_animated`. The frame count, the
  canvas (grown to cover every frame the container places on it) and a
  decoded-pixel budget across every frame are checked from the container
  before anything decodes, and past a cap the answer is
  `422 animation_limit_exceeded`, naming which cap (see
  [Configuration](configuration.md)). Each width gets animated WebP and AVIF
  renditions and a still poster of the first frame, in JPEG when it is opaque
  and PNG when it is not. An animation that plays a fixed number of times is
  written only in formats that keep the number, which today means WebP. A
  WebP rendition may hold fewer frames than the original: the encoder folds
  a frame that repeats the one before into that frame's time, so the play
  lasts as long. The answer carries an `animation` object with `frame_count`,
  `duration_ms` and `posters`, listed like `renditions`. `?async=true`
  accepts the upload and converts it detached like an image upload; the
  completed job carries the animation asset with its renditions and posters.
- `GET /api/v1/{kind}` — authenticated listing of that collection, paged with
  `limit` (default 50, max 200) and `offset`, and returning `total`. Also
  accepts `state=active|deleted|purged|all` (default `active`), a `q` substring
  of the original filename, a `mime` filter, the ranges `created_after`,
  `created_before`, `bytes_min`, `bytes_max`, `width_min`, `height_min`, `sort`
  of `created_at`, `bytes`, `width` or `filename`, and `order=asc|desc`.
  `deleted` and `purged` are different answers: a deleted asset can still be
  restored, a purged one cannot. An unknown value is a `400 invalid_sort`/
  `invalid_state`/`invalid_mime` rather than a quietly ignored filter. This is
  a listing of assets the site uploaded; it says nothing about how the site
  uses them.

  `mime` takes an exact media type (`image/png`) or a whole group
  (`image/*`, `video/*`), and answers the question a collection cannot:
  `documents` holds PDFs, Word files, pictures and video stored whole, and
  `?mime=video/*` is what finds the clips. A value Atlas does not accept, and a
  value this collection could never hold, are both `400 invalid_mime`; `GET
  /api/v1/formats` says which types are on offer.
- `GET /api/v1/{kind}/{id}` — authenticated metadata lookup, including the
  asset's `kind`, `state` (`active`, `deleted`, or `purged`), `pinned` flag,
  and the rendition `generation` its URLs name. An animation also carries its
  `animation` object: `frame_count`, `duration_ms` and the `posters`.
- `POST /api/v1/{kind}/actions` — authenticated bulk action for ids the caller
  already has, such as `pin`, `unpin`, `delete`, or `restore`. Body
  `{"action": "pin", "ids": ["…"]}`, max 500 ids. Validation is all-or-nothing:
  one unknown id, a duplicate, or an action the current state does not allow
  rejects the whole batch with `400` and changes nothing.
- `GET /api/v1/summary` — authenticated counts and stored bytes for the whole
  instance, including the trash, the `rendition_widths` the instance
  generates, and the data volume's `data_dir_free_bytes`,
  `data_dir_total_bytes`, and `min_free_bytes`, the free-space floor below
  which uploads are refused. A cheap dashboard number, not a listing. The
  widths are there because the configuration is otherwise invisible: a
  consumer can only find them out by listing every asset and reading the
  renditions of each one, which is how a deployment with the wrong widths
  finds out that every one of its assets is missing a width its site needs.
  The free-space figures are a live reading; `min_free_bytes` is the configured
  floor, reported so a caller can show headroom without duplicating a
  deployment setting it cannot read. Both free-space fields are `null` if the
  filesystem cannot be read: the counts are still useful without them. The
  floor itself is described under [Configuration](configuration.md).
  `jobs` counts every async job family (`upload`, `re_render`, `prune`) by
  state (`queued`, `running`, `completed`, `failed`, `cancelled`), plus how
  many active jobs are `stale`: not updated for `stale_after_secs` (an hour).
  A stale count that does not fall is a job that will not finish before the
  next restart. `jobs.upload_paused` is `null` normally, or
  `{"reason": "storage_full"}` (equivalently `store_unavailable`,
  `processor_unavailable`, or `conversion_io`) while process-wide failures
  have paused async upload processing; a restart clears it.
- `GET /api/v1/formats` — authenticated list of what each collection accepts,
  the `mime` groups they answer to, and whether they get renditions. Derived
  from the same table the upload path validates against, so it cannot
  advertise something Atlas would then refuse. A consumer building an upload
  form should read this rather than hardcode a list that drifts.
  It answers two questions with two lists, because one list cannot answer both:
  `formats` holds one media type per format — the canonical spelling, the one
  the asset is stored and served as — so counting it counts formats, and
  `media_types` holds every spelling a caller may put in a `Content-Type`,
  which is more than one for a format with alternative names. A consumer
  offering a filter should offer one option per format, from `formats`; a
  consumer validating a type somebody else declared should read `media_types`.
  The `animations` entry reports what the startup probe proved, so it can
  differ between two builds of ImageMagick.
- `GET /api/v1/settings` — authenticated live settings: the values currently
  in force, the fields the API owns in the managed file, and the fields the
  environment overrides.
- `PATCH /api/v1/settings` — authenticated partial update of the mutable
  deployment settings. Fields absent from the body are left alone, changes are
  persisted to the private managed file and applied immediately, and a field
  an environment variable overrides is refused rather than silently ignored.
- `DELETE /api/v1/settings` — authenticated removal of the managed layer, so
  the operator file and environment are authoritative again. The file is
  removed and the operator configuration is applied; if applying it fails, the
  file is restored and the request fails.
- `POST /api/v1/tokens` — authenticated creation of a replacement token. Body
  `{"name": "consumer", "expires_in_days": 90}`; both fields are optional. The
  new token is active immediately, so a consumer can switch credentials before
  the old one is revoked. An expiring token is refused with `409
  permanent_token_required` when no active non-expiring token would remain.
  Returns the secret once, and `201` with its public `id`, `name`, `created_at`
  and `expires_at`.
- `GET /api/v1/tokens` — authenticated metadata for every stored token,
  including revoked and expired ones. Never returns a secret or a hash;
  `active` says whether the token would authenticate right now.
- `DELETE /api/v1/tokens/{id}` — authenticated revocation by public id.
  Returns `204`; `409 last_token` for the last active credential, or `409
  last_permanent_token` when revoking the last non-expiring token would leave
  only expiring credentials. Revoking an already revoked token is a `204`
  no-op.
- `POST /api/v1/assets/state` — authenticated batch state lookup for ids the
  caller already has, across every collection. Not a listing.
- `POST /api/v1/assets/by-hash` — authenticated batch lookup of up to 500
  SHA-256 hashes, answering which byte strings this instance already has.
  Body `{"hashes":["…"],"kind":"image"}`; `kind` is optional and narrows the
  question to one collection. Results are per hash and per collection,
  because dedup keys on `(sha256, kind)`: the same bytes can be present in one
  collection and absent in another. Each match carries `id`, `kind` and
  `state`; an empty `matches` list is the `missing` answer, and a `deleted`
  or `purged` match is not something an upload would deduplicate against.
  Hashes are 64 hexadecimal characters, compared case-insensitively and
  echoed in lowercase. A malformed hash is `400 invalid_sha256`, more than
  500 is `400 too_many_hashes`, and an unknown `kind` is `400 invalid_kind`.
  A hash whose matching row cannot be read comes back with `error` set and no
  matches; the rest of the batch is answered normally. An unreadable `kind`
  spoils every collection, while an unreadable `id` spoils only the collection
  the row names.
- `DELETE /api/v1/{kind}/{id}` — authenticated move to the trash. Returns `204`.
- `POST /api/v1/{kind}/{id}/restore` — authenticated restore from the trash.
  Returns `204`, or `409` if the asset was already purged.
- `PUT /api/v1/{kind}/{id}/pin` — authenticated usage registration. Body
  `{"pinned": true|false}`; purge skips pinned assets.
- `PUT /api/v1/{kind}/{id}/filename` — authenticated edit of the stored
  original filename. Body `{"filename": "..."}` runs the upload header's
  sanitizer (any path stripped, 255 characters, control characters refused),
  with one difference: the body is **not** percent-decoded, because JSON
  already carries text. `100%.pdf` and `a%20b.pdf` are stored exactly as sent,
  while the same text in `X-Original-Filename` may be an escape. `{"filename":
  null}` clears it back to the unnamed state. Only active assets can be
  renamed; a trashed one is `409 asset_retired`, a purged one `409
  asset_purged`. Public URLs are untouched, because the name was never part of
  one. The original is served with `Cache-Control: public, max-age=300` and an
  ETag that covers the name, so a rename reaches a cached copy within five
  minutes instead of a year.
- `PUT /api/v1/{kind}/{id}/data` — authenticated consumer-owned note. Body
  `{"data": "..."}`, or `{"data": null}` to clear. Atlas stores it, caps it at
  `ATLAS_MAX_CONSUMER_DATA_BYTES` (64 KiB) and hands it back untouched: it does
  not read the value, validate its shape, search it or log it. Returned by
  `GET /api/v1/{kind}/{id}` and deliberately absent from listings, so a page of
  assets cannot grow into a page of blobs.
- `GET /api/v1/trash` — authenticated listing of trashed and purged assets from
  every collection, paged with `limit` (default 200, max 500) and `offset`.
- `POST /api/v1/backups` — authenticated creation of a consistent backup
  bundle and the only route that writes one. The response is `201` with the
  backup `id`, its `bytes`, `created_at`, and the `manifest` written inside the
  archive. A second concurrent backup is `409 backup_in_progress`, and a
  volume that cannot hold another copy is `507 insufficient_storage`. The
  bundle is an uncompressed `application/x-tar` pairing a `VACUUM INTO`
  database snapshot with `assets/` and `trash/`. With `?shallow=true` it keeps
  the snapshot and every original, but omits rendition files and rendition
  rows, trading restore-time regeneration for a much smaller bundle. See
  [Backup and restore](#backup-and-restore).
- `GET /api/v1/backups` — authenticated listing of stored bundles with `id`,
  `bytes`, and `created_at`, newest first. There is no automatic retention: a
  bundle costs roughly the data directory, and deleting one is the operator's
  decision.
- `GET /api/v1/backups/{id}/archive` — authenticated streamed download,
  `Content-Disposition: attachment; filename="atlas-backup-<utc>.tar"`, with
  the same `ETag` and byte-range handling as media. Token-gated because the
  bundle contains the whole database and the trash.
- `DELETE /api/v1/backups/{id}` — authenticated removal of one stored bundle.
  Returns `204`, or `404 backup_not_found`.
- `POST /api/v1/backups/restore` — authenticated raw-body upload of a bundle,
  `Content-Type: application/x-tar`, streamed to staging under
  `ATLAS_BACKUP_UPLOAD_MAX_BYTES`. Free space is checked while a chunked body
  streams, so a missing `Content-Length` cannot fill the disk. It validates and
  extracts only; nothing live is touched. A valid bundle answers `200` with an
  `upload_id`, counts, configuration differences, and the warning that
  everything after the snapshot will be lost. A validated upload that is never
  applied expires after 24 hours; an hourly background sweep removes it even if
  no further upload arrives. Traversal, symlinks, devices, unexpected members,
  truncation, a wrong SHA-256, a database failing `integrity_check` or
  `foreign_key_check`, a newer schema, and a database naming missing live or
  trashed asset directories are refused before an upload id exists.
- `POST /api/v1/backups/restore/{upload_id}/apply` — authenticated swap of the
  validated upload. Requests are held while the database and directories are
  replaced by rename; the new database is opened, migrations and the startup
  recovery path run, and serving resumes. A failure restores the previous
  files. New requests answer `503 restore_in_progress` immediately while an
  apply is pending or swapping, rather than queueing behind it; `/healthz` and
  `/readyz` stay available. The apply waits at most 30 seconds for requests
  already in flight, then answers `503 restore_busy`; retry when they finish.
  A missing or already-applied upload is `404 restore_not_found`.
- `GET /media/{id}/original` — public original delivery.
- `GET /media/{id}/w{width}` — public width rendition. Atlas selects among the
  pre-generated configured formats using `Accept`, falling back to JPEG, then
  PNG, then the first configured format, and returns `Vary: Accept`. The
  optional `g` parameter names the generation, and the URLs
  the API hands out always carry it: `?g=2` is immutable and cached for a
  year, while the bare URL serves the current generation and is cached for an
  hour. An unknown generation is a `404 generation_not_found`; a `g` that is
  not a positive integer is a `400 invalid_generation`. The optional `format` parameter names the representation
  instead: `?format=webp` serves the WebP whatever the `Accept` header says,
  and the response carries no `Vary: Accept`, because the URL already says
  which representation it is. An unknown format name is a `400
  invalid_format`; a format the asset does not have at that width is a `404`.
  For an animation the URL serves its animated renditions; see
  [Animations and their poster](#animations-and-their-poster).
- `GET /media/{id}/poster/w{width}` — an animation's poster, resolved like a
  rendition URL (`g`, `format`, the same cache rules) among the poster's own
  files. Any other asset is a `404 poster_not_found`.

  Public file responses support `ETag`, conditional requests, and a single
  byte range. A request naming multiple ranges is ignored as a whole and gets
  the full `200` response; Atlas does not emit `multipart/byteranges`.
  `If-Range` is accepted only when it names the strong `ETag`; Atlas sends no
  `Last-Modified`, so a date validator is treated as a mismatch and the full
  representation is returned.
- `POST /api/v1/images/{id}/renditions` — authenticated generation of the
  renditions an asset is missing. The widths and formats an asset has are fixed
  when it is uploaded, so a deployment that configures the wrong widths or a
  new format leaves assets that can never gain what its site needs, and nothing
  about that is recoverable from the outside: uploads are content-addressed, so
  the same bytes return the same asset, and uploading again under a new id
  leaves every reference a consumer holds pointing at a tombstone. This is the
  repair. The original bytes do not change, so the asset id does not have to
  change either, and a consumer's references keep working. It answers with the
  configured widths, the profiles this call added a rendition for, and the
  asset's renditions as they are now. It never replaces a rendition that is
  already there: a public URL that changes its bytes is a lie to every cache
  that holds it.

  With the body `{"re_encode": true}` it instead re-encodes every rendition
  from the original as a new generation: every profile the asset has, plus
  any configured width it lacks. The old generation's files stay, so every
  URL that names it keeps its bytes; the asset id does not change; and the
  answer carries the new `generation` and the renditions, so a consumer that
  stores a srcset learns the new URLs in the same call. This is
  the way out of an encoding that turned out to be bad. A trashed image is a
  `409`, and an unknown option in the body is a `400`.
- `POST /api/v1/animations/{id}/renditions` — the same two operations for an
  animation; a missing poster width is repaired with the rendition width, and
  a re-encode writes the poster again in the new generation too. The answer
  also carries `animation.posters`, so the poster's new URLs come in the same
  call. The bulk animation route below re-encodes live animations through the
  same selection and job lifecycle.
- `POST /api/v1/images/re-render` — authenticated re-encode of selected images
  or a page of every live image. For a retry-safe targeted batch, send
  `{"ids":[{"id":"…","expect_generation":2}]}` (max 100 unique IDs).
  `expect_generation` is optional; when the current generation is already at
  least that value, the item is returned in `skipped` with its current
  generation. Otherwise Atlas re-encodes it once. To make a retry safe, set it
  to the listed generation plus one. Omit the expectation to always re-encode.
  Each item is independently reported in `re_encoded`,
  `skipped`, or `failures`; failure entries include an error code and message
  using the same media error mappings as uploads (`413 image_too_large`,
  `503 processing_timeout`, and so on).
  The batch response has `next: null` and `remaining: 0`.

  To walk the whole live collection, send `{"limit":10,"after":"…"}`;
  both fields are optional and `limit` is capped at 100. `next` is an opaque,
  versioned cursor token to pass back as `after`, and is `null` when the walk is
  done. Cursors are collection-specific: pass an images `next` only to the
  images route and an animations `next` only to the animations route; using
  one on the other collection is unsupported and may select nothing. The
  cursor advances past failures, so collect them as you go. Trashed images
  fail as individual items; restore one before retrying it. Use explicit IDs
  with expected generations when a lost response must be safely retried
  without re-encoding completed assets.

  With `"async": true` the same selection runs as a job instead of holding the
  request open: the answer is `202` with a `job_id` and `next`, returned as
  soon as the selection is validated and stored, and processing continues with
  no connection attached — a disconnect, timeout or reload cannot cancel it.
  Async accepts the same `ids` batch (up to 1000 items) or a whole-collection
  walk (with an optional `after`; `limit` remains synchronous-only). Each async
  walk job snapshots up to 1000 live images and returns a `next` cursor for the
  next job, or `null` when the walk is done; `next` is also `null` for explicit
  `ids`. The `202` carries `Location`,
  `Retry-After`, and `Cache-Control: no-store`. Poll
  `GET /api/v1/images/re-render/{job_id}` for `kind`, `state` (`queued`,
  `running`, `completed`, `failed`, or `cancelled`), `progress` (`total`,
  `processed`, `re_encoded`, `skipped`, `failed`) and `results`: one entry per
  selected asset with its `outcome`, its `generation` when known, and a
  structured `error` for failures. Job rows are SQLite state, so results
  survive an Atlas restart; a job interrupted mid-run is picked up at startup
  from its pending items; terminal jobs are pruned after
  `ATLAS_TRASH_RETENTION_DAYS` and then answer `404 job_not_found`. A
  job-level `error` is a `{code, message}` object set only in the `failed`
  state — per-image failures are results, not job failures. Up to 200
  re-render jobs may be active; past that the start call is
  `503 job_queue_full` with `Retry-After`.
- `GET /api/v1/images/re-render/{job_id}` — authenticated status of one
  image re-render job, as described above. An unknown or malformed id, or a
  job for another collection, is `404 job_not_found`.
- `POST /api/v1/animations/re-render` — authenticated re-encode of selected
  animations or a page of every live animation. It takes the same request
  body, batch and walk semantics, response shape, cursor format, and detached
  `async: true` job mode as `POST /api/v1/images/re-render`, applied to the
  animations collection. Each animation in the batch captures its own
  conversion snapshot and uses the animation limits and timeout; an image ID
  named here fails as `asset_not_found` without touching the image.
- `GET /api/v1/animations/re-render/{job_id}` — authenticated status of one
  animation re-render job. A job for another collection is `404
  job_not_found`.
- `POST /api/v1/images/prune-renditions` — authenticated removal of
  superseded generations and of formats no longer configured for live images.
  A dry run by default; `"dry_run": false` starts a job. See [Pruning old
  generations and formats](#pruning-old-generations-and-formats).
- `GET /api/v1/images/prune-renditions/{job_id}` — authenticated status of
  one image prune job. An unknown or malformed id, or a job for another
  collection, is `404 job_not_found`.
- `POST /api/v1/animations/prune-renditions` — authenticated removal of
  superseded generations and unconfigured formats for live animations, with
  the same request body, dry-run/apply behavior, response shape, and job
  lifecycle as the image route. Unconfigured-format pruning never selects an
  animation's JPEG or PNG poster rows; pruning a whole generation does remove
  that generation's poster rows too.
- `GET /api/v1/animations/prune-renditions/{job_id}` — authenticated status of
  one animation prune job. A job for another collection is `404
  job_not_found`.
- `GET /api/v1/uploads/{job_id}` — authenticated status of one async upload:
  `kind` (`upload`), `state` (`queued`, `running`, `completed`, `failed`, or
  `cancelled`), the reserved `id`, on `completed` the `asset` a synchronous
  upload would have answered with, and on `failed` the structured `error` it
  would have answered with. An unknown or malformed id is `404
  job_not_found`. An active job while async processing is paused answers
  `503 upload_processing_paused` with `Cache-Control: no-store` and no
  `Retry-After`, because the pause clears only on restart; terminal states
  still answer `200`.
- `GET /api/v1/jobs` — authenticated listing of all async jobs with `limit`
  (default 50, max 200), `offset`, `total`, and optional `kind` (`upload`,
  `re-render`, `prune`) and `state` filters. Newest first. Each entry has
  `job_id`, `kind`, `state`, `created_at`, `updated_at`, and `error`.
- `GET /api/v1/jobs/{job_id}` — authenticated unified summary for any job
  family, with the same fields as a listing entry. An active upload job while
  async processing is paused answers `503 upload_processing_paused` with
  `Cache-Control: no-store` and no `Retry-After`, like its upload status route.
- `POST /api/v1/jobs/{job_id}/cancel` — authenticated cancellation of a queued
  or running job; answers the updated summary with `state: "cancelled"`.
  Repeating cancellation on a cancelled job is a `200` no-op; cancelling a
  terminated job is `409 job_not_cancellable`. An in-flight item may finish
  and record its result, but remaining items are not started and the job never
  completes. An accepted upload's kept original is removed at once.

Async job ids are opaque and all three job families share the same lifecycle:
`queued`, `running`, `completed`, `failed`, or `cancelled`. Job-level errors
are `{code, message}` objects. All status, listing, and cancellation responses
carry `Cache-Control: no-store`; accepted `202` responses carry a `Location`
header pointing at the job's status route and a `Retry-After` poll hint. Busy
and retryable `503` responses (`upload_queue_full`, `upload_capacity`,
`job_queue_full`, `processing_timeout`, `processor_unavailable`) carry
`Retry-After`; `upload_processing_paused` does not, because it clears only on
restart. `Retry-After` is only a hint that a new request may succeed later: a
failed async job is terminal and never retried automatically, so the client
must resubmit it. Durable job rows are retained until
`ATLAS_TRASH_RETENTION_DAYS` after reaching a terminal state; queued and
running jobs are never pruned. A pruned job id answers `404 job_not_found`,
the same as an id Atlas never issued.

Uploads are content-addressed within their collection. If the exact bytes are
already live there, nothing is written or converted and the response is `200`
with the existing asset and `"deduplicated": true`. A duplicate is not an
error, and the alternative is paying for a conversion and storing the result
twice. Identical bytes uploaded at the same time converge too: one upload is
`201`, the others `200` with its asset. `POST /api/v1/assets/by-hash` asks the same question before the bytes
are sent.

The default rendition widths are 320, 640, 960, and 1280 pixels. They preserve
the original aspect ratio and are not upscaled. Configure a different fixed
set with `ATLAS_VARIANT_WIDTHS=320,640,1280`; arbitrary sizes are not generated
on public requests. The default rendition formats are `jpeg`, `png`, `webp`,
`avif` and `jxl`; `ATLAS_RENDITION_FORMATS` selects a subset, such as
`webp` only, so a deployment does not pay to store encodings its site never
requests. `GET /api/v1/summary` reports the widths the instance generates, and
`GET /readyz` reports both the widths and formats, so a consumer can check its
assets against the configuration in one request.
`POST /api/v1/images/{id}/renditions` generates the widths and formats an asset
is missing, which is how a deployment that changed either setting repairs its
assets without re-uploading them. Consuming sites build their own `srcset`
from an asset's `renditions` and set their own `sizes` value. Atlas does not
index media *content* — it filters on filenames, media types and lifecycle
state, and leaves meaning to the consumer — and it never converts or
re-encodes on a read.

Every rendition entry in asset metadata carries `formats` and a `bytes` map
keyed by those same names. The URL behind the entry negotiates its
representation from `Accept` (or `?format=`), so one number would describe a
file a given client may never receive; the map gives the stored size of each
representation instead. The values are recorded when the rendition is
generated, not read from the filesystem on demand: a row whose file is missing
is an internal error, never a plausible `0`.

## How a rendition URL resolves

`/media/{id}/w960` asks for an image **no wider than** 960 pixels, not for a
particular file. Atlas serves the rendition stored under the `960` profile when
there is one, and otherwise the widest stored rendition that is not wider than
the request.

That distinction matters for small photos. A 500-pixel photo asked for `w960`
has no 960-pixel rendition, because Atlas does not upscale, so it is answered
with its 500-pixel rendition rather than a blank response. Metadata reports the
two separately: `max_width` is the requested profile, `width` is what was
actually produced. Describe a stored rendition in `srcset` with `width` — the
real output width — while keeping the URL pointed at the profile. After a
configuration change two profiles can list the same `width`; keep one
candidate per width. Prefix each `url` with the public origin Atlas is served
from when the page lives on another domain:

```html
<!-- A 500-pixel photo stored under profiles 320, 640, 960 and 1280 -->
<img src="/media/4f2k9xq7m1b8w3z0pd/w960?g=1" srcset="/media/4f2k9xq7m1b8w3z0pd/w320?g=1 320w, /media/4f2k9xq7m1b8w3z0pd/w640?g=1 500w" sizes="640px" alt="…">
```

Asking for something narrower than anything stored is a `404` with
`rendition_not_found`, listing the widths that do exist. That is deliberately
different from `asset_not_found`, which means Atlas has never heard of the ID:

```sh
curl http://127.0.0.1:3000/media/4f2k9xq7m1b8w3z0pd/w64
{"error":{"code":"rendition_not_found","message":"The asset has no rendition at or below 64 pixels; stored widths are 320, 640, 960, 1280."}}
```

The format is negotiated from `Accept` among the formats this instance
generates. An explicitly named format wins by quality, so
`Accept: image/avif, image/webp;q=0.8` answers AVIF. A wildcard (`image/*` or
`*/*`), or no `Accept` header at all, answers the conventional fallback: JPEG
when configured, otherwise PNG, otherwise the first configured format that
exists at that width. A request that names only a format this instance does not
store — or gives every stored format `q=0` — has excluded everything it can be
given, and answers `406 not_acceptable`. A WebP-only instance therefore serves
WebP to `Accept: */*`, but refuses `Accept: image/avif` and
`Accept: image/webp;q=0`. Renderings stored before a configuration change are
still served when they are all the asset has at that width.

### Animations and their poster

An animation's `/media/{id}/w{width}` negotiates among its animated renditions
— WebP and AVIF — by the same rules, except that only a format named outright
counts. A client whose `Accept` names neither — no header, a wildcard such as
`image/*` or `*/*`, or `q=0` for both — gets the poster at that width instead
of a `406` or an animated format it may not play, with
`Vary: Accept`: an old browser or a crawler still gets a picture, and a page
never breaks on a client Atlas cannot classify. A named format is never
answered with the poster: `?format=jpeg` on an animation URL is a `404`,
because the poster is a separate object, not another representation of the
animation. It has its own URL:

```html
<picture>
  <source media="(prefers-reduced-motion: reduce)" srcset="/media/4f2k9xq7m1b8w3z0pd/poster/w640?g=1">
  <img src="/media/4f2k9xq7m1b8w3z0pd/w640?g=1" alt="…">
</picture>
```

### Asking for a format by name

The width says how wide; the format says which representation. By default the
format is negotiated from the `Accept` header, which is right for a browser
and wrong for a crawler that has to fetch an image for a marketplace:
Google's Merchant Center accepts JPEG, PNG, GIF, BMP, TIFF and WebP, and a
modern Googlebot sends

```
Accept: image/avif,image/webp,image/apng,image/*,*/*;q=0.8
```

so the negotiation answers AVIF — the one format the marketplace does not
accept. The `format` parameter names the representation instead:

```sh
curl -o thumb.webp 'http://127.0.0.1:3000/media/4f2k9xq7m1b8w3z0pd/w800?format=webp'
```

The parameter wins over the header, and the header is not consulted at all. The
response carries no `Vary: Accept`, because the URL already says which
representation it is and one copy per URL is enough. The names are the ones
Atlas uses in a response: `jxl`, `avif`, `webp`, `jpeg`, `png`.

An explicit `?format=` searches the asset's stored renditions, including a
format that was later removed from the instance's `rendition_formats`.
Automatic negotiation only considers the configured formats, so removing a
format makes it unreachable through `Accept` without breaking an explicit URL
that already names it. Existing files stay until a caller prunes them; see
[Pruning old generations and
formats](#pruning-old-generations-and-formats).

Nothing is created, upscaled or stored: every width was written in the
configured formats when it was generated, and the parameter only chooses among
them. A format the asset does not have at that width is a `404`, not a fallback
to the negotiation — a caller that names a format and gets a different one has
been handed a picture it cannot use, in a response that says it succeeded.

### Generations

A rendition's bytes are fixed when they are written, and an encoding that
turns out to be bad would otherwise be permanent. So the renditions carry a
**generation**, which starts at 1, and the URLs the API hands out name it:
`/media/{id}/w800?g=2`. Re-encoding an asset writes generation 3 beside it,
from the original, and moves the asset to it.

The promise is that a URL the API hands out is immutable: `?g=2` serves the
same bytes for as long as the asset lives, and is cached for a year. The one
generation URL that is not is a profile the current generation does not have
yet, which falls back to a narrower rendition until the profile is added; the
API never hands such a URL out, and it is served with the one-hour policy.
The bare `/media/{id}/w800` serves whichever generation is current and is
cached for an hour, so a page that still uses it picks up a re-encode soon
after it happens. The asset id never changes; a consumer that stores a srcset
refreshes it from the re-encode's answer or from `GET /api/v1/images/{id}`.

The original file is the other URL that is not immutable: its bytes never
change, but its download name can be edited, so `/media/{id}/original` is
cached for five minutes and its ETag covers the name. A cached copy therefore
picks up a rename on its next revalidation instead of keeping the old name for
a year.

```sh
curl -X POST -H "Authorization: Bearer $ATLAS_API_TOKEN" \
  -H 'Content-Type: application/json' -d '{"re_encode": true}' \
  http://127.0.0.1:3000/api/v1/images/4f2k9xq7m1b8w3z0pd/renditions
```

After an encoder change — a newer ImageMagick, a corrected flag — every image
and animation needs it. `POST /api/v1/images/re-render` walks live images a
page per call, and `POST /api/v1/animations/re-render` walks live animations
the same way; pass the opaque `next` token back as `after` until it is
`null`. The cursor moves past an asset that failed, so `null` means every live
asset of that collection was tried, not that every one was re-encoded. Keep
the `failures` of each page and retry failed IDs after fixing the cause.

An unconditional re-encode is not free or idempotent. Every one writes a new
copy of the asset's renditions and keeps every older copy until the asset is
purged or a caller prunes it, so the disk an image's renditions take grows by
one copy per re-encode, and the consumer's stored srcsets change each time. For retry safety, send
explicit IDs with `expect_generation` set to the desired next generation. If the
response is lost, retry that batch: assets already at or above that generation
are returned in `skipped` with their current generation instead of being
re-encoded again.

A page may re-encode several images concurrently, bounded by
`ATLAS_CONVERSION_CONCURRENCY` (default 1). Behind a proxy, keep `limit` small
enough that the page finishes inside the proxy's read timeout (nginx waits 60
seconds by default): a page may have re-encoded some images when the proxy
gives up. Use explicit IDs and expected generations to retry safely.

For a run too large for any proxy to wait through — a browser-driven
regeneration of a few hundred assets — start it as a job: send the same body
with `"async": true`, get `202` and a `job_id` in milliseconds, and poll
progress instead of holding a request open. The connection that asked for the
job has no further say over it; only `GET /api/v1/images/re-render/{job_id}`
or `GET /api/v1/animations/re-render/{job_id}` does.

### Pruning old generations and formats

Nothing above reclaims disk by itself: Atlas cannot know whether a consumer
still holds a `?g=1` URL or an explicit `?format=avif` URL, so pruning is
explicit, named by the caller, and never automatic.

```sh
curl -X POST -H "Authorization: Bearer $ATLAS_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"ids":["4f2k9xq7m1b8w3z0pd"],"generations":[1,2],"prune_unconfigured_formats":true}' \
  http://127.0.0.1:3000/api/v1/images/prune-renditions
```

- `generations` names superseded generations to remove whole. There is no
  "everything below the current one": the caller lists them. Naming an
  asset's current generation fails that asset with `current_generation`; a
  generation it never had, or one already pruned, is reported in
  `skipped_generations` with the reason `not_found` or `already_pruned`.
- `prune_unconfigured_formats` removes stored formats that are absent from
  the current `rendition_formats`, in the current generation and in every
  retained one. A configured format is never selected. The configured formats
  are captured when an apply job is created, alongside its selected assets, so
  a later settings change does not alter the job's target; a dry run uses the
  formats in force for that request. A format is kept at a
  width where it is the only stored rendition, because removing it would make
  that width's URL fall back to another width's bytes; those renditions are
  reported in `kept`. Only a format is pruned this way, never a width. For an
  animation, JPEG or PNG poster rows stay out of unconfigured-format pruning
  and do not count as configured coverage at their width; whole-generation
  pruning still removes a generation's poster rows with the rest of it.
- At least one of the two is required, or the answer is `400 invalid_target`.
- Select images with `ids` (at most 100 in a dry run, 1000 when applying), or
  walk every live image with `after` and `limit` (1 to 100, default 100),
  passing `next` back as `after` until it is `null`. Cursors are
  collection-specific: keep each `next` on the route that issued it. The
  animation route applies the same rules to the animations collection; an
  asset from another collection named in `ids` fails that item with
  `asset_not_found`, and its walk passes over other collections.

`dry_run` defaults to `true`. A dry run changes nothing and answers `200` with
one result per asset: its `outcome` (`would_prune`, `unchanged`, `skipped` or
`failed`), the `generations` and `formats` it would lose, `kept`,
`skipped_generations`, the number of `files` and the `bytes` that would be
freed, and an `error` for a skipped or failed asset. The page's `files` and
`bytes` are the totals.

`"dry_run": false` runs the same selection as a job: the answer is `202` with
the `job_id`, for a walk the `next` cursor, and `Location` / `Retry-After` /
`Cache-Control: no-store` headers. Poll
`GET /api/v1/images/prune-renditions/{job_id}` or
`GET /api/v1/animations/prune-renditions/{job_id}` for `kind`, `state`
(`queued`, `running`, `completed`, `failed`, or `cancelled`), `progress`
(`total`, `processed`, `pruned`, `unchanged`, `skipped`, `failed`, `files`,
`bytes`) and the same per-asset `results`, with `pruned` in place of
`would_prune`. Jobs share the re-render lifecycle: SQLite rows, resumed at
startup, deleted after `ATLAS_TRASH_RETENTION_DAYS` and then answering `404
job_not_found`. An asset whose prune finished just before a restart reports
`unchanged` when the job resumes. Up to 200 prune jobs may be active; past
that the start call is `503 job_queue_full` with `Retry-After`.

Pruning only deletes renditions. The original is never touched, and nothing is
re-encoded or created, so pruning is allowed below the free-space floor.
Trashed and purged assets are skipped; a pinned asset is pruned like any
other. The image route covers images and the animation route covers
animations; a document, or an asset from the other collection, fails with
`asset_not_found` when named in `ids`, and a walk passes over it. A document
has nothing to prune on either route. A pruned generation is gone for good: a
later re-encode writes a new, higher generation instead of reusing its number.
Restoring a backup taken before the prune brings the data back.

After a prune, a URL that names what was removed answers `410` instead of
`404`, with `Cache-Control: no-store` and machine-readable `details`:

```json
{"error":{"code":"generation_pruned","message":"Rendition generation 1 was pruned; the current generation is 3.","details":{"pruned_at":1765400000,"current_generation":3,"available_generations":[2,3],"current_url":"/media/4f2k9xq7m1b8w3z0pd/w960?g=3"}}}
```

`current_url` is a working URL, not a guess: the same profile and width in
the current generation, resolved by the rules that serve media. It carries
`&format=` only when that width of the current generation stores the
requested format, points at `/poster/` for a poster URL, and is `null` when
the current generation has no rendition at or below that width.

`?format=X` for a pruned format answers `410 rendition_pruned`, with
`pruned_at`, the `generation`, the `stored_formats` of that generation and
the `configured_formats`, but only where that URL resolved to a pruned
rendition: its own profile, or a profile that falls back to the pruned row's
actual width. A generation the image never had, or a format a width never
had, is still a `404`, and the bare URL and the current generation's
configured formats are unaffected.

## Asset IDs

Asset IDs are random lowercase base36 strings, 18 characters by default
(`4f2k9xq7m1b8w3z0pd`). They carry about 93 bits of entropy, drawn from the
operating system's random source. With that entropy the odds of a collision
remain negligible until roughly 10¹⁴ assets, far beyond one site's needs.

IDs are opaque and generated by the server. Do not parse them, derive meaning
from them, or treat them as a secret — public media is public by design.
Because they are lowercase, they survive mail clients and proxies that
normalize path case; only rely on standard, case-preserving path routing.

`ATLAS_ID_LENGTH` changes the length between 12 and 24 characters. Existing
assets keep their original IDs, so the setting can be changed without a
migration.

Use a width rendition for displayed images; the original URL always serves the
uploaded format. For example:

```html
<img
  src="/media/4f2k9xq7m1b8w3z0pd/w640"
  srcset="/media/4f2k9xq7m1b8w3z0pd/w320 320w, /media/4f2k9xq7m1b8w3z0pd/w640 640w"
  sizes="(max-width: 640px) 100vw, 640px"
  width="640"
  height="853"
  alt="Description owned by the consuming site"
/>
```

## Authentication and token rotation

Every authenticated route takes `Authorization: Bearer <token>`. Keep the token
in the consuming server or CLI, never in browser code. Public media reads do not
need a token.

Tokens live in SQLite as SHA-256 hashes. A fresh database has none, so the
first start requires `ATLAS_API_TOKEN`; it seeds the first stored token:

```sh
ATLAS_API_TOKEN='a-long-random-secret' atlas
```

After that, the database is the live credential set and later starts may omit
the environment value. There is no unauthenticated bootstrap route: every
token route, including creating the first replacement, requires a bearer
token. `ATLAS_API_EXPOSED=true` does not change the first-start requirement; it
only acknowledges that another host may reach the API.

Rotate without downtime by creating the replacement first, updating the
consumer, and then revoking the old id. When the token being replaced is the
permanent first token, the replacement must also be permanent; create an
expiring token only after a non-expiring anchor is in place:

```sh
# Create a non-expiring replacement for the first token.
curl -sS -X POST http://127.0.0.1:3000/api/v1/tokens \
  -H "Authorization: Bearer $ATLAS_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"name":"consumer-2026"}'

# List ids, names and last-use times; no secrets are returned.
curl -sS http://127.0.0.1:3000/api/v1/tokens \
  -H "Authorization: Bearer $ATLAS_API_TOKEN"

# After the consumer uses the new token, revoke the old id.
curl -sS -X DELETE http://127.0.0.1:3000/api/v1/tokens/$OLD_ID \
  -H "Authorization: Bearer $ATLAS_API_TOKEN"

# With the permanent replacement active, short-lived credentials are allowed.
curl -sS -X POST http://127.0.0.1:3000/api/v1/tokens \
  -H "Authorization: Bearer $NEW_PERMANENT_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"name":"deploy-script","expires_in_days":30}'
```

The token set always keeps at least one active credential. The first token has
no expiry, and the API refuses to create an expiring token when no active
non-expiring token would remain. The last active token is `409 last_token`, and
the last non-expiring token is `409 last_permanent_token` when other active
tokens all expire. A fresh database still requires `ATLAS_API_TOKEN` on its
first start. After a token is stored, the environment value may be removed; it
can seed a recovery row only when no token is active and that exact secret has
never been stored, so a restart cannot revive a revoked or expired environment
token. Recovery is a new environment value. An
optional `expires_in_days` is between 1 and 3650; expired tokens stop
authenticating but remain listed for audit. A backup restore preserves the
running instance's token rows rather than the bundle's, so an old snapshot does
not resurrect a revoked credential.

## Uploading a file

The body is the file. The collection in the path decides what happens to it,
`Content-Type` names the allowed format, and the optional
`X-Original-Filename` header names the file for downloads:

```sh
curl -X POST \
  -H "Authorization: Bearer $ATLAS_API_TOKEN" \
  -H 'Content-Type: application/pdf' \
  -H 'X-Original-Filename: menu-2026.pdf' \
  --data-binary @menu-2026.pdf \
  http://127.0.0.1:3000/api/v1/documents
```

A picture goes to `/api/v1/images`, which generates the configured renditions:

```sh
curl -X POST \
  -H "Authorization: Bearer $ATLAS_API_TOKEN" \
  -H 'Content-Type: image/png' \
  -H 'X-Original-Filename: diagram.png' \
  --data-binary @diagram.png \
  http://127.0.0.1:3000/api/v1/images
```

That same diagram to `/api/v1/documents` instead is stored exactly as uploaded,
generates no renditions, and is served as an attachment. A video belongs there
too: `video/mp4` and `video/webm` are preserved untouched and served inline
with ranges. Both are legitimate; choose the collection by whether the picture
needs to be *displayed* or *preserved*.

`201` means a new asset was created. `200` means an asset with the same bytes
already existed in that collection and this is that asset — identical content is
the same asset, because URLs are immutable and content is what identifies one. A
duplicate costs a hash rather than an image conversion, and a retry after a
timeout gets the same asset instead of a second copy.

When the data volume has less than `ATLAS_MIN_FREE_BYTES` (1 GiB by default)
free, an upload is refused with `507 insufficient_storage` before the body is
read, so a bulk import on a filling disk fails fast instead of streaming into
staging. A re-render writes new rendition files, so it is refused the same way
before it starts converting. The threshold is a guard, not a reservation: a
disk that fills during a write still produces a clean error. Reads, deletes and
restores keep working below the floor — an operator needs them to free space.
Set the floor to `0` to disable it.

Conversion failures keep distinct codes so a client can tell bad bytes from
its own limits and from a problem on the server. Going over the uploaded byte
limit is `413 upload_too_large`; an image whose decoded dimensions or pixel
count exceed `ATLAS_MAX_IMAGE_DIMENSION` or `ATLAS_MAX_IMAGE_PIXELS` is
`413 image_too_large`, whose message names those decoded limits rather than
the byte limit. Corrupt or unsupported media and an ImageMagick processing
failure of the bytes are `422 invalid_media`; multi-frame and animation-cap
refusals keep their own `422` codes. A conversion that exceeds its configured
time limit is `503 processing_timeout` with `Retry-After`, because load may
be the cause and retrying can succeed — not `422 invalid_media`. An unavailable
ImageMagick binary is `503 processor_unavailable` with `Retry-After`; a single
spawn failure is transient, and three consecutive async spawn failures pause
processing; any successful ImageMagick start resets the count. A conversion
I/O failure is the generic `500 internal_error`; only disk-full, quota, or
read-only conditions pause async processing, while other I/O errors fail only
the individual job. The internal cause is logged but never exposed in the
response. Synchronous
uploads, `/renditions`, and async upload job results all use these same
mappings. A timeout recorded on an async upload leaves a terminal `failed` job:
`Retry-After` says a new request may work later, not that Atlas queued a retry,
so the client must resubmit the upload. Internally each failure is also
classified as client input, transient, or a process-wide failure, which drives
log levels and the async upload pause below.

### Uploading without waiting

A synchronous image or animation upload holds the request for every rendition,
which for a gallery or a feed import is minutes per batch and a proxy timeout
away from sending the bytes again. Add `?async=true` and the request ends once
the bytes are known to be acceptable:

```sh
curl -X POST \
  -H "Authorization: Bearer $ATLAS_API_TOKEN" \
  -H 'Content-Type: image/jpeg' \
  --data-binary @harbour.jpg \
  'http://127.0.0.1:3000/api/v1/images?async=true'
# 202 {"id":"4f2k9xq7m1b8w3z0pd","job_id":"q81mz0c4x7a2w9k3ef"}
```

- **Refusal stays synchronous.** The byte limit, the signature check, the
  multi-frame refusal and the disk floor all run before the `202`, with the
  same statuses as a synchronous upload. A decoded-size limit is only known
  once ImageMagick reads the file, so that one fails the job with
  `413 image_too_large` instead.
- **Nothing partial is visible.** The `id` is reserved, not published: every
  metadata route and every `/media` URL answers `404` for it until the job is
  `completed`, and then the asset appears with all its renditions at once.
- **Poll the job.** `GET /api/v1/uploads/{job_id}` answers `queued` or
  `running`, then `completed` with `asset` — the same body a `201` carries —
  or `failed` with a structured `error` — the code and message a synchronous
  upload of the same bytes would have answered with. Cancellation ends in
  `cancelled` with no asset. Status responses carry `Cache-Control: no-store`
  and no `ETag`. While async processing is paused (below), polling an active
  upload job answers `503 upload_processing_paused` with `Cache-Control:
  no-store` and no `Retry-After` instead of a `200` that would imply progress;
  terminal states keep answering `200`. The unified
  `GET /api/v1/jobs/{job_id}` route does the same for an active upload job.
- **Process-wide failures pause the queue.** A corrupt, unsupported or
  over-limit image, or a single conversion timeout, fails only its own job and
  the next job runs normally. A failure that affects the whole process — the
  data volume full or below its floor, the metadata store unable to accept
  writes (`SQLITE_FULL`, `SQLITE_READONLY`, `SQLITE_IOERR`, `SQLITE_CORRUPT`,
  `SQLITE_NOTADB`, `SQLITE_NOMEM`), three consecutive ImageMagick spawn
  failures, or a disk-full, quota, or read-only conversion I/O failure — trips
  an in-memory pause on the first occurrence, logs that cause once with the
  affected job count, and stops queued upload jobs before they convert. New `?async=true` requests answer `503 upload_processing_paused`
  with the reason category (`storage_full`, `store_unavailable`,
  `processor_unavailable`, or `conversion_io`) and `Cache-Control: no-store`,
  but no `Retry-After`, before their body is read; `upload_queue_full` remains
  the separate response for a full queue. Queued jobs stay `queued` with their
  originals intact and can still be cancelled. The pause is not persisted and
  clears only on restart, which resumes active upload jobs; synchronous uploads
  and documents are unaffected while paused.
- **Duplicates.** Bytes already live in the collection answer `200` with that
  asset at once, as a synchronous upload does; there is nothing to convert.
  Identical bytes accepted twice before either converted are reconciled when
  they are published: the second one becomes `completed` with the first one's
  asset, marked `"deduplicated": true`, and its own reserved id stays unused.
  Use `asset.id` from the poll, not the `id` from the `202`, in your records.
- **A restart does not lose the upload.** The original is kept until the job
  finishes; a job interrupted mid-conversion converts again at startup and is
  published once, under the same id. Finished jobs are pruned after
  `ATLAS_TRASH_RETENTION_DAYS`, after which the job id answers `404
  job_not_found`.
- **The queue is bounded.** At most 200 accepted uploads, images and
  animations together, may wait to convert. Past that an async upload is `503
  upload_queue_full`, checked before the body is read; a synchronous upload is
  not affected. Conversions run under the same `ATLAS_CONVERSION_CONCURRENCY`
  permits and time limits as everything else, and the backlog does not queue
  ahead of them: a synchronous upload or a re-render waits behind at most one
  async conversion per permit, not the whole queue. Animation conversions
  take those same permits, so a heavy animation can hold one for up to its
  animation processing timeout and delay other conversions behind it; there is
  no separate animation queue or budget. The free-space floor is checked again
  right before a job writes its renditions; below it the job fails with
  `insufficient_storage`.
- **Documents cannot be detached.** A document is stored untouched, so there
  is nothing to detach: `POST /api/v1/documents?async=true` is `400
  async_not_supported`. `POST /api/v1/animations?async=true` takes the same
  path as an image upload, using the animation limits and timeout for its
  conversion.

The name is optional metadata and is never used as a path: the file on disk is
named after the asset ID and the detected format. In the upload header it
arrives as raw UTF-8 or percent-encoded, so `Отчет за 2026.pdf`,
`Jahresbericht (Ü).pdf` and `100% pure.pdf` all survive. Names are truncated at
255 characters, any path is stripped, and a name containing control characters
is refused with `400 invalid_filename`. Delivery sends it as `Content-Disposition:
inline; filename="…"; filename*=UTF-8''…`, falling back to `asset.pdf` when the
upload had no name. The name can be changed later with `PUT
/api/v1/{kind}/{id}/filename`; a JSON body is literal, so it is not
percent-decoded the way the header is. The URL does not change with it, so the
original is cached for five minutes rather than a year, and its ETag covers the
name: after that window a revalidation returns the new `Content-Disposition`
instead of a `304` carrying the old one. Consumers that want a separate display
name should still keep it in their own database.

## The machine-readable contract

`GET /api/v1/openapi.json` serves an OpenAPI 3.1 document. It is generated from
the same handlers the router serves — their paths, methods, request bodies and
the serde structs they return — so a route that is not annotated is not served,
and the document cannot describe a route that is not there. Nothing is
committed as a YAML file that could drift.

The document carries the pre-1.0 instability statement: routes and responses
may change, and `api` on `/readyz` is the number that marks a breaking change.
`docs/api.md` remains the prose reference; the served document is the one a
client generator or an editor plugin reads. The schemas are static and are
derived from the structs. The `/readyz` example carries this instance's own
rendition widths and formats as they were when the server started; the
endpoint itself is the live answer, including the disk figures.

The document is unauthenticated, like `/healthz` and `/readyz`; keep it on the
loopback with them.

## Live settings

The operator's TOML file is not rewritten. `PATCH /api/v1/settings` updates a
private `settings.toml` inside the data directory, atomically, and applies the
result to the running process. Only fields present in the request change; the
response lists the fields the API manages and any the environment overrides.

```sh
curl -X PATCH http://127.0.0.1:3000/api/v1/settings \
  -H "Authorization: Bearer $ATLAS_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"rendition_formats":["webp"],"variant_widths":[320,640]}'
```

The managed file overrides `atlas.toml` but is still below the environment:
`ATLAS_RENDITION_FORMATS` and the other variables win, and a PATCH naming a
field the environment overrides is refused with `409 environment_override`
instead of reporting a change that would not take effect. `DELETE
/api/v1/settings` removes the managed file and then tries to apply the operator
configuration. If that configuration cannot be applied, the file is restored
and the request fails, so the previous live settings stay in force. Startup-only
shape — `listen_addr`, `data_dir`, `api_exposed`, `id_length`, `magick_bin`, the
API token, and the configuration paths — is not part of this API and is
preserved across settings changes even if the operator edits it in
`atlas.toml`.

The settings API is an operator-level capability. A holder of
`ATLAS_API_TOKEN` can lower safety limits, including the free-space floor,
image pixel and dimension guards, upload byte limits, timeouts, and conversion
concurrency. Treat the token with the same trust as the operator's
configuration file. The API reports the effective values but does not impose
separate floors on them.

If `settings.toml` is corrupted, startup fails with a message naming the file,
and `GET`/`PATCH /api/v1/settings` return `500` until it is fixed. `DELETE
/api/v1/settings` removes the file and revalidates the operator configuration;
if that is also invalid, restore a valid file or remove `settings.toml` by
hand before restarting.

A change to widths or formats does not rewrite existing assets. Each
conversion captures one configuration and processor snapshot when it starts
and keeps those widths, formats, limits, and timeouts throughout. The unit is
each conversion item: an async upload still queued for a conversion permit,
and each image of a re-render job, captures its own snapshot when its
conversion starts, so a re-render batch can span a settings change while every
image stays internally consistent. A prune apply job snapshots its selected
assets and the configured formats at creation, so a settings change during a
long job does not change its target; a dry run uses one format snapshot for
the request. Use `POST /api/v1/images/{id}/renditions` for the formats or
widths an asset is missing, or a re-render for a new generation. The managed file is instance
configuration, not media: it is not included in backup bundles. A restore
reports configuration differences such as different rendition widths but does
not rewrite the target instance's live settings; assets from the bundle may
need `/renditions` afterward to gain the current widths.

## Readiness and the compatibility marker

`GET /readyz` is what a consumer's deploy gate should read. It is
unauthenticated and root-level; a reverse proxy should expose `/media/*` and
leave this on the loopback.

```json
{
  "ok": true,
  "version": "0.1.0-alpha.5",
  "api": 5,
  "rendition_widths": [320, 640, 960, 1280],
  "formats": ["jpeg", "png", "webp", "avif", "jxl"],
  "writable": true,
  "free_bytes": 4219387904
}
```

`ok` is narrow on purpose: the process is serving and the metadata database
answers a `SELECT 1`. The integrity checks are startup-only. Disk space is
data, not readiness — `writable` is false when the data volume is below
`ATLAS_MIN_FREE_BYTES`, and the consumer decides whether that is a reason to
hold a deploy. A volume that cannot be read at all is reported as zero free
and is never writable, whatever the floor says, and the log says why. A paused
async upload queue is likewise data, reported by `/api/v1/summary`; `/readyz`
does not perform a write probe to detect it.

`formats` is a set, not a list: it names the rendition formats this instance
generates, not every format it could write. A transparent source is written
only in the alpha-capable formats among them, so JPEG is absent for that
source. No order is promised. The answer is sent with
`Cache-Control: no-store`, because a cached readiness answer is worse than
none.

When the database does not answer, the status is `503` and the body keeps the
contract, so "down" and "too old" are distinguishable:

```json
{"ok":false,"version":"0.1.0-alpha.5","api":5,"reason":"metadata_database_unreachable"}
```

`api` is the compatibility marker. It starts at 1 and is incremented when a
route, a method, or a request/response field of a consumer-visible route
changes or disappears — never for an additive field or route. It is a promise
to be honest about breaking changes, not a promise that there are none.
`version` is the crate version, the same one the image is labelled with.

Current marker: **5**.

- `5` — decoded dimension/pixel limits answer `413 image_too_large` instead
  of `413 upload_too_large`, and conversion timeouts answer
  `503 processing_timeout` with `Retry-After` instead of `422 invalid_media`.
  Async upload processing can pause with `503 upload_processing_paused` until
  restart, and `summary.jobs.upload_paused` reports the reason. Animation
  uploads accept `?async=true` with `202` instead of `400
  async_not_supported`, and animation bulk re-render and prune routes exist.
- `4` — async job states are unified as `queued`, `running`, `completed`,
  `failed`, and `cancelled` (upload jobs no longer use `converting`/`ready`);
  job-level errors are `{code, message}` objects across all job families;
  `summary.jobs` replaces `summary.upload_jobs` and counts every family by
  state; job responses add `kind`; new `/api/v1/jobs` listing/status/cancel
  routes; upload-slot contention is `503 upload_capacity` rather than
  `processor_unavailable`.
- `3` — `GET /api/v1/images/{id}/srcset` and
  `GET /api/v1/animations/{id}/srcset` are removed, and so is the `srcset`
  field of the `POST .../renditions` answer. Build a `srcset` from the asset's
  `renditions` (and an animation's `animation.posters`) instead.
- `2` — `formats` on `/readyz` now names the configured rendition formats this
  instance generates, not every format the build is able to write. Rendition
  negotiation returns `406 not_acceptable` when `Accept` explicitly excludes
  every stored representation; a missing header or wildcard still uses the
  conventional fallback.
- `1` — initial public contract.

## Asking what Atlas can still serve

A consumer that owns its own database still has to ask Atlas whether the assets
it points at are still there, because Atlas forgets files without telling
anyone. Asking once per asset is what makes a gallery page expensive, so:

```sh
curl -X POST http://127.0.0.1:3000/api/v1/assets/state \
  -H "Authorization: Bearer $ATLAS_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"ids":["8odfjrxxjxzypa99j6","aaaaaaaaaaaaaaaaaaaa"]}'
```

```json
{"assets":[
  {"id":"8odfjrxxjxzypa99j6","state":"active","pinned":true},
  {"id":"aaaaaaaaaaaaaaaaaaaa","state":"missing","pinned":false}
]}
```

One call covers up to 500 ids. Ids Atlas has never heard of come back as
`missing` rather than being absent, because telling "never existed" apart from
"deleted" is the whole reason to ask. A malformed id is a `400`, not a silent
omission. This is not a listing: the caller supplies the ids, so Atlas learns
nothing about what they are used for and the result cannot be paged through.

A bulk import can ask the same question about *bytes* before sending them:

```sh
curl -X POST http://127.0.0.1:3000/api/v1/assets/by-hash \
  -H "Authorization: Bearer $ATLAS_API_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"hashes":["3b1f0c9a4d2e8f7b6a5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b7c6d5e4f3a",
                "0000000000000000000000000000000000000000000000000000000000000000"]}'
```

```json
{"hashes":[
  {"sha256":"3b1f0c9a4d2e8f7b6a5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b7c6d5e4f3a",
   "matches":[
     {"id":"8odfjrxxjxzypa99j6","kind":"image","state":"active"},
     {"id":"4f2k9xq7m1b8w3z0pd","kind":"document","state":"active"}
   ]},
  {"sha256":"0000000000000000000000000000000000000000000000000000000000000000",
   "matches":[]}
]}
```

Dedup keys on `(sha256, kind)`, so one hash can be present in more than
one collection or only one; the optional `kind` field narrows the lookup. An
empty `matches` list is the `missing` answer. Only an `active` match is what an
upload would deduplicate against: a `deleted` or `purged` match says the bytes
are here, but a re-upload would create a new asset. A malformed hash is a
`400 invalid_sha256`, and the same 500-entry ceiling applies.

`by-hash` is the one call that answers a question about bytes rather than ids,
and it assumes the single-consumer deployment Atlas is built for: the token is
deployment-wide, so anyone holding it can already list the whole library.
Learning that specific bytes are present therefore reveals nothing a listing
would not. A multi-consumer model would need a narrower answer — presence
without ids, or a permission scoped to a consumer's own assets — and this
endpoint will change with it.

A hash whose matching row cannot be read is neither present nor missing. That
entry carries an `error` object — code `unreadable_asset` — and no matches,
while the rest of the batch is answered normally; an entry that could be read
has no `error` field at all. It is deliberately not an empty `matches` list:
`missing` tells an importer to upload, and the record Atlas cannot read may be
the live asset that upload would duplicate.

How far the error reaches depends on what could be read. A record whose `kind`
is readable but whose `id` is not only spoils the collection it names: dedup
keys on `(sha256, kind)`, so the same bytes can still be answered for the other
one. A record whose `kind` itself cannot be read might belong to any
collection, so it is unreadable whatever `kind` was requested. The operator log
names the hash and what was wrong; the response does not, because the detail is
about the database rather than the caller.

## Trash, restore, and purge

Atlas never destroys an asset on request. `DELETE /api/v1/images/{id}` moves
`assets/<id>` to `trash/<id>` and stamps `deleted_at`. The soft delete is
recorded *before* the files move, so from the first moment of the delete the
public URLs stop serving the real bytes and answer with a small embedded
placeholder image (`assets/placeholder.png`, compiled into the binary) sent with
`Cache-Control: public, max-age=60`. That is deliberate: the placeholder is not
immutable, because a restore can bring the asset back, and an immutable
placeholder could outlive the restore by a year.

Once an asset has been in the trash for `ATLAS_TRASH_RETENTION_DAYS` (30 by
default) and no consumer has pinned it, purge discards the files and keeps the
row as a tombstone with `purged_at`. Atlas can then still tell "deleted" from
"never existed": an unknown ID is `404`, a tombstoned ID serves the placeholder,
and `GET /api/v1/images/{id}` reports `state: "purged"`. Rendition rows go with
the bytes, so a tombstone does not advertise URLs that would resolve to
nothing. Purge runs at startup and, at most once an hour, after an upload;
purge itself is not an async job and has no scheduler of its own.

Pins are the one hint Atlas has about consumer content. Register an asset that
a published post still uses and Atlas will never purge it.

Nothing here is a replacement for a consuming site's own referential checks —
Atlas cannot know which of its assets your posts mention.

## Backup and restore

Metadata and files are useless separately: a database restored beside a
different set of `assets/` directories makes every asset undeliverable. A
backup bundle therefore pairs both halves in one `application/x-tar`:

- `manifest.json` — `format_version`, `created_at`, row counts, the snapshot's
  `schema_version`, the SHA-256 of `atlas.sqlite3`, informational instance
  facts (ID length, rendition widths, accepted formats), and whether the bundle
  is shallow.
- `atlas.sqlite3` — a `VACUUM INTO` snapshot taken first. WAL mode means
  copying the live database file alone can miss committed rows; `VACUUM INTO`
  is the consistent cut, and it compacts.
- `assets/…` and `trash/…` — copied after the snapshot at their on-disk
  layout. `staging/` and the generated sRGB profile are excluded. A shallow
  bundle includes only the `original.…` file in each asset directory.
  The managed `settings.toml` is instance configuration, not media, and is not
  included; a restored instance keeps its own live settings.

Creation refuses when another backup is running or when the volume cannot hold
a second copy. Purges, deletes and restores from the trash are held for the
duration, because a sweep or a directory move between the snapshot and the copy
would ship a bundle whose database and files disagree. After the copy, every
directory the snapshot names is checked once — live rows in `assets/`, trashed
rows in `trash/`; a missing one fails the backup loudly instead of producing a
broken bundle. Entries that disappear during the walk, such as a file deleted
concurrently, are skipped. Both creation and validation cap an archive at
1,000,000 members, so a backup cannot be produced that restore would refuse.
Extra directories uploaded after the snapshot are harmless: startup recovery
sweeps them after a restore.

Restore is a replacement at a point in time, never a merge. Upload the archive
to validate it; the response report says what would change and warns that
assets and edits created after the snapshot will be lost. Async uploads that
were still converting are not in the bundle, so restore marks those jobs
failed and the file must be uploaded again. A shallow bundle is accepted, but
its images and animations have no renditions until they are generated again:
`POST /api/v1/images/re-render` walks the images and
`POST /api/v1/animations/re-render` walks the animations. Applying takes the
requests out of service while the staged directories and database are renamed
into place. The restored database is opened, migrations for an older snapshot
apply, and the startup recovery path runs before serving resumes. Asset IDs
are restored as-is, so public URLs do not change. A database from a newer
Atlas is refused rather than opened: downgrading a schema is not a restore.
The refusals are `422 invalid_backup`, except a newer schema, which is `409
backup_schema_too_new` with the version in the message. An interrupted swap is
undone by a journal at startup before the database is opened. Requests fail
fast with `503 restore_in_progress` while the swap runs; liveness and readiness
stay answerable.

Scheduling is deliberately outside Atlas. A systemd timer or cron job can call
`POST /api/v1/backups`, download the archive, and prune old bundles; Atlas
adds no scheduler or backup job for this. Encryption at rest, remote object
storage, and incremental bundles are out of scope.

### If a consumer and Atlas have drifted

Atlas cannot repair itself: it has no listing, and it is not told when the
media directory and the database come back from different backups. The repair
is on the consuming side, and it is bounded:

1. Collect the asset IDs your database references.
2. Ask `POST /api/v1/assets/state` for them in batches.
3. Every `missing` ID is an asset that no longer exists and cannot be
   recovered; re-upload the file and repoint your references to the new ID.
4. Every `deleted` or `purged` ID is recoverable only while the bytes are in the
   trash; `POST /api/v1/images/{id}/restore` brings them back.

A media directory restored on its own will report every asset as `missing`,
which is the signal to stop serving those URLs rather than a silent failure.
