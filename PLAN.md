# Atlas plan and prototype status

## Goal

Atlas is a small API-first media service for blog-like sites with little
user-generated content. Administrators upload media occasionally; Atlas stores
the original, generates a few fixed image renditions, and mostly delivers files
to visitors. Each site runs one Atlas instance on the same host as its
consuming application.

Consuming applications own their structured content and databases. Atlas owns
media files and media metadata only.

## Architecture and product decisions

- Rust with Axum; one service process per site.
- SQLite metadata and local persistent file storage on the same host.
- Nix flakes pin the development environment. Production hosts are ordinary
  Linux systems; NixOS is not required.
- Writes and metadata lookup require a Bearer API token used by a backend or
  CLI. Public original and rendition reads are unauthenticated. Tokens are
  stored as SHA-256 hashes in SQLite, returned in plaintext only when created,
  and rotated through the API by creating a replacement before revoking the
  old id. A fresh database requires `ATLAS_API_TOKEN` on the first start; it
  seeds the first hashed row and can be removed afterwards. Later starts use
  the stored token set and need no environment value.
- Local-only is the default: API requests from outside the local trust
  boundary are refused. A host install accepts only loopback; a container also
  accepts its own private bridge subnet, so a port published on the same host
  works. The explicit `ATLAS_API_EXPOSED=true` acknowledgement is required to
  accept another host's connection. No browser-facing Atlas UI or direct
  browser uploads in the prototype. A future UI must keep a token server-side
  and can use its backend to relay uploads or request short-lived upload
  grants.
- Preserve originals. Accept only web-ready image formats for processing; those
  are exactly the formats Atlas can produce, so a rendition can be uploaded
  again. An instance may generate only a configured subset of them, but every
  format it can generate remains accepted. Reject camera RAW and other
  unconfigured formats even if ImageMagick can read them. Accept PDF, legacy
  Word, DOCX, MP4 and WebM as unconverted originals. Video is container-checked
  only — no decoder, no duration or codec inspection, no transcoding — and
  served inline with byte ranges. `GET /api/v1/formats` reports the list from
  the same table the upload path validates against, so it cannot drift from it.
- Generate fixed maximum-width renditions, defaulting to 320, 640, 960, and
  1280 pixels. Preserve aspect ratio, never upscale, and report actual output
  dimensions. The consuming site decides the image's role and supplies its own
  `srcset`/`sizes` layout hints. Server-side crop/art-direction renditions are
  deferred.
- A `/w{max_width}` URL requests an image *no wider* than that width, not a
  specific file. Atlas serves the stored rendition for that profile when one
  exists, otherwise the widest stored rendition no wider than the request. A
  photo narrower than the largest profile therefore answers every profile with
  its own size instead of a blank response, nothing is ever upscaled, and a
  request narrower than anything stored is a distinct `rendition_not_found`,
  never a generic `asset_not_found`. Consumers should describe each stored
  rendition with its actual output width, which metadata reports separately
  from the requested profile.
- Each rendition records the name of the file that holds its bytes, because the
  file is named after the actual output width rather than the profile.
- At each width, generate the configured rendition formats. The default is
  JXL, WebP, AVIF, JPEG and PNG; a deployment may select a subset, and the
  instance reports the subset it actually generates. JXL is written first so
  no quality from a later encoder reaches libjxl. A transparent source is
  written only in the configured formats that can carry alpha; a JPEG-only
  configuration refuses it rather than flattening the image onto a colour.
  Width profiles larger than the source do not upscale; duplicate actual
  widths are generated only once, and the skipped profiles resolve to the
  stored rendition on read. Public rendition URLs negotiate among
  pre-generated representations from `Accept`; they do not perform image work
  on reads and send `Vary: Accept`. A configured instance always has an
  answer: a named format wins by quality, a wildcard or no header uses the
  conventional fallback (JPEG, then PNG, then the first configured format),
  while a header naming only unconfigured formats, or excluding every stored
  representation with `q=0`, is a `406`.
- The width says how wide, the format says which representation, and a caller
  may name the format in the URL: `/media/{id}/w800?format=webp`. The
  parameter wins over `Accept`, and the response then carries no `Vary:
  Accept`, because the URL already says which representation it is. The
  header is for a browser that cannot choose for itself; a crawler fetching an
  image for a marketplace needs a format the marketplace accepts, and that
  list does not always include the newest one Atlas has. Nothing is created,
  upscaled or stored: the parameter chooses among the representations that
  were already generated, including a format later removed from the configured
  set. Automatic negotiation only considers configured formats. A format the
  asset does not have is a `404` rather than a fallback to the negotiation,
  because a caller that names a format and gets a different one has been
  handed a picture it cannot use in a response that says it succeeded.
- The JPEG XL rendition is written before any quality setting is in force, so
  libjxl chooses the distance. ImageMagick's JPEG XL coder does not take a
  quality: it turns one into a libjxl *distance*, where a larger distance
  means more loss, and libjxl's own default is a distance of 1.0. A quality
  left over from an earlier write — the AVIF write needs one — therefore
  decides the distance without saying so, and the rendition comes out smaller
  and measurably worse. A `jxl:distance` define is not the answer either: it
  is honoured by some builds and ignored by others, and a build that ignores
  it lands further from the default than the default is. Omitting the quality
  is the only instruction both builds obey.
- The rendition widths and formats are properties of the instance, and the
  instance's configuration is supposed to be right before the first upload. It
  is otherwise invisible, and a deployment that gets it wrong produces assets
  that can never gain the widths or formats its site needs: uploads are
  content-addressed, so the same bytes return the same asset, and uploading
  again under a new id leaves every reference a consumer holds pointing at a
  tombstone. So the widths are reported (`GET /api/v1/summary`) and both are
  reported at `/readyz`, and an authenticated operation generates the widths
  and formats an asset is missing.
- That operation *adds* renditions and never replaces one. A public URL that
  changes its bytes is a lie to every cache that holds it, and the pages that
  reference it would keep the old copy for as long as their cache policy
  says. The bytes behind a URL the API hands out are therefore fixed, and a
  re-render that changed them would break the promise the rest of the design
  rests on. What the operation repairs is the mistake this exists for: a width
  the site needs that the asset does not have. An asset never lists a profile
  it is only falling back for, because adding it would change what that URL
  serves.
- An encoding that turned out to be bad is corrected with a new *generation*,
  not by re-encoding in place and not with a new asset id. The asset carries a
  generation that starts at 1, the rendition URLs the API hands out name it
  (`/media/{id}/w800?g=2`), and a re-encode writes every rendition again from
  the original as the next generation, beside the old files. The promise is
  made precise rather than weakened: a URL that names a generation is
  immutable, and the bare URL serves the current one with a one-hour cache
  policy. Re-encoding in place would hide the fix from every cache that holds
  the old copy; a new id would move the cost into the consumer's rows, feeds
  and published URLs. Content-addressed rendition URLs would say the same
  thing with a longer URL. The superseded rows are kept in their own table, so
  the change is additive and the current generation stays in `renditions`.
  The cost is disk: every generation's files are kept until the asset is
  purged, or until the consumer prunes them.
  A bulk re-render walks the live assets of a collection (images or
  animations) a page per request; each collection's endpoint also accepts
  explicit ID batches with an optional expected generation, and the same
  selection may be accepted as an asynchronous job. If an asset is already
  at or above that generation it is reported as skipped, making a repeated
  request safe after a lost response and returning the generation the consumer
  needs for its URLs. A generation still does not record which encoder produced
  it, so Atlas cannot automatically decide which assets need a new encoder; an
  encoder stamp remains a separate possible improvement in `TODO.md`. Walk
  cursors are opaque, versioned tokens scoped to the collection route that
  issued them. Conversion concurrency is configurable per instance (default
  one, bounded at eight), with per-asset serialization to keep staging and
  generation promotion safe. Images and animations share those conversion
  permits, so a heavy animation can hold a permit for up to its processing
  timeout.

  A job answers `202` with its id once the selection is validated and written
  to SQLite, then runs detached from the connection that asked for it: a
  disconnect or timeout cannot cancel accepted work. All three job families
  share one lifecycle — `queued`, `running`, `completed`, `failed`, and
  `cancelled` — and structured `{code, message}` job errors. A `202` carries
  `Location`, `Retry-After`, and `Cache-Control: no-store`; busy `503` answers
  carry `Retry-After`. Representation is polled by id and survives a restart;
  jobs can be listed across families at `GET /api/v1/jobs`, inspected at
  `GET /api/v1/jobs/{job_id}`, and cancelled while active at
  `POST /api/v1/jobs/{job_id}/cancel`. An in-flight item may finish and record
  its result, but remaining items are not started; cancelling an upload
  removes its kept original. `GET /api/v1/summary` counts every job family by
  state, reports stale active jobs, and exposes whether async upload processing
  is paused and why. Jobs interrupted mid-run are claimed again at startup and
  continue from their pending items, with `expect_generation` making an
  interrupted conversion harmless to redo. Terminal job rows are pruned on the
  trash retention window, the same bounded-metadata bargain. This is
  deliberately not a job queue in the scheduler sense: one process runs its own
  accepted work under the same conversion bounds as everything else, with no
  external queue and no multi-instance coordination — those remain deferred.

  Pruning (issue #55) reclaims that disk without changing the promise. Only
  the consumer knows whether it still holds an old generation's URLs or an
  explicit `?format=` URL for a format the instance no longer generates, so
  pruning is never automatic: the caller lists the superseded generations to
  remove, or asks for the unconfigured formats, sees a dry run, and applies
  it as a job with the re-render job's lifecycle. The current generation and
  the configured formats are never selected, and a format is not pruned at a
  width where it is the only rendition, because the width's URL would then
  fall back to another width's bytes. An apply job snapshots the configured
  formats with its selected assets, and a dry run snapshots them for the
  request, so a live settings change cannot alter what counts as
  unconfigured mid-operation. Removed widths are not pruned at all:
  a consumer that only needs small renditions uploads a small original, and
  Atlas stores no upscaled copies. A pruned rendition leaves a tombstone, so
  its URL answers `410` rather than `404`; the rows and tombstones commit in
  one transaction before the files are unlinked, and the tombstone names the
  file, so an interrupted unlink finishes at startup. A prune runs under the
  per-asset conversion lock and the backup lock, so it never races a
  re-encode or a backup's file copy.

  A first-time image upload may be detached the same way (issue #30), because
  a gallery or a feed import otherwise holds one request per image for every
  rendition. `POST /api/v1/images?async=true` runs the whole synchronous
  intake — streaming with limits, signature, frame count, hash and the dedup
  check against live assets — so refusal stays immediate, and only conversion
  and promotion detach. The answer is `202` with a reserved asset id and a job
  id. Publication stays atomic: the asset row, its renditions and the job's
  `completed` state are one transaction, so until then the id is a `404`
  everywhere, exactly as a still-converting synchronous upload is invisible.
  The original waits in `uploads/{job_id}/` rather than in staging, which
  startup empties, so a restart converts it again from the same bytes; the
  promotion refuses a job that is no longer active, so it publishes once.
  The hash is checked again inside that transaction, under an in-process lock,
  so identical async uploads accepted before either converted converge on the
  first one published; a synchronous upload racing them is the same best
  effort it always was. At most 200 accepted uploads may wait (`503`
  `upload_queue_full` beyond), the same overload posture as the two-upload
  intake bound, which still governs intake; re-render and prune jobs have the
  same 200-active cap per family (`503 job_queue_full`). Documents have nothing
  to convert and do not take the flag. The original is the one thing an async
  upload keeps on disk outside the asset directories, and only while its job
  is active.

  Conversion failures are classified as client input, transient, or global
  and keep distinct contracts: decoded dimension/pixel limits are
  `413 image_too_large`, timeouts are `503 processing_timeout` with
  `Retry-After`, processor unavailability is `503 processor_unavailable` with
  `Retry-After`, and conversion I/O keeps a generic `500 internal_error` with
  the cause only in logs. A job-local failure fails only that upload. A single
  processor spawn failure is transient and resets as soon as ImageMagick
  starts successfully; three consecutive async spawn failures count as a
  global failure. The first global failure — storage full or below its floor,
  a store write failure that cannot recover
  (`SQLITE_FULL`/`READONLY`/`IOERR`/`CORRUPT`/`NOTADB`/`NOMEM`), repeated
  ImageMagick spawn failures, or a disk-full, quota, or read-only conversion
  I/O failure — logs once with the affected-job count and
  sets an in-memory pause: new async intake and active upload polls answer
  `503 upload_processing_paused` without `Retry-After` (the pause clears only
  on restart), and jobs waiting on `upload_job_slots` stay queued with their
  originals instead of converting.
  A restart clears the pause and resumes active upload jobs; synchronous
  uploads and documents keep working while paused. Transient store busy/locked
  and pool-timeout failures stay within the existing bounded retry.
- Renditions are converted to sRGB through the source's embedded ICC profile
  before metadata is stripped, so a Display P3 phone photo keeps its colours
  instead of being relabelled. The target is a compact sRGB profile embedded in
  the binary and written to the data directory at startup; an untagged source
  is labelled with it and its pixels are left as they are. `-colorspace sRGB`
  alone does not do this, because ImageMagick already calls a P3 photo sRGB.
- Asset URLs are immutable. Replacing an original means uploading a new asset
  ID; re-encoding its renditions means a new generation of the same one.
- Identical bytes are the same asset. An upload whose original matches a live
  asset returns that asset with `200` instead of `201`, costs a hash rather than
  a conversion, and makes a retry after a timeout idempotent. Deduplication is
  best effort: enforcing it with a unique index would require deleting rows a
  live consumer may already reference.
- An optional `X-Original-Filename` header keeps the name the uploader gave the
  file, raw UTF-8 or percent-encoded. It is sanitized, truncated at 255
  characters, and used only in `Content-Disposition` — never as a path, and
  never to decide a stored format.
- Asset IDs are random lowercase base36 strings, 18 characters by default, from
  the OS random source. The ID is the only identifier: SQLite primary key,
  on-disk directory name, and public URL component. There is no separate
  internal or external identity, and no lookup column. ~93 bits of entropy puts
  50% collision odds around 10^14 assets; a lost race surfaces as a primary
  key violation and is retried with a fresh ID, bounded at five attempts.
  `ATLAS_ID_LENGTH` may change the length (12–24) without a migration, since
  existing rows keep the IDs they were issued.
- Files live in a private persistent data directory outside any public web
  root. The directory must be private to the Atlas service account.
- Deletion is a lifecycle, not an erasure. `DELETE` moves the bytes to a trash
  directory and stamps `deleted_at`; purge discards them after a retention
  window and leaves a tombstone. Public URLs keep working throughout and serve
  a short-cached placeholder while the asset is retired, so a page already
  referencing an asset never breaks. A consuming application can pin an asset
  it still uses, and that pin is the only hint Atlas ever gets about consumer
  content.
- Schema changes are additive SQL migrations applied at startup. Rebuilding a
  table is a last resort guarded against `ON DELETE CASCADE`, and startup
  refuses to serve from a database that fails `integrity_check` or
  `foreign_key_check`.

## What Atlas owns, and what it does not

Consumers share the logic of any API: errors, retries, transport. That is
expected. What Atlas absorbs is **common interaction logic for media
manipulation** — the capability every consumer would otherwise write from
scratch — while the burden of *interpreting meaning* stays with the consumer.
The working test: would every consumer write this, or only one?

Atlas owns: listing, filtering, sorting, paging and counts; bulk actions with
the trash lifecycle attached; rendition construction; deduplication signalling;
lifecycle state; the original filename; the pin. Consumers own: captions, alt
text, tags, folders, collections, ratings, post relationships, cover choice and
ordering — everything that gives media meaning within a site.

A pin is a boolean safety layer, not a usage graph. Atlas cannot know whether
media is in use without knowing the contents of the consumer, so a consumer
registers what it needs and interprets what `pinned` means for itself.

Folders and tags are Atlas's to store (above), deliberately *rudimentary*: flat,
opaque strings with no hierarchy, no colours and no ordering, so that every
project does not rebuild label CRUD, facet counts, filtering and rename/merge.
A consumer that wants nesting stores `2026/summer` as one label and does its
own splitting. The burden of interpreting every label stays with the consumer.
Hierarchy inside Atlas is refused on the record: it is how a media service
becomes a document management system.

### Kind is where the caller chose; format is what the bytes are

Collections such as `images` and `documents` in the API differ in what they
offer, not in how they are stored; `animations` joins them under the rule
below:

- **Kind** is the caller's choice, expressed in the URL path. It decides which
  *operations* exist, whether renditions are generated, and whether the file is
  served as an attachment. It is a property of the call site, so a client that
  asks for a rendition is asking for an image by construction, and the server
  *enforces* the classification instead of trusting a header.
- **Format** is the stored bytes. It decides byte limits, magic-byte
  validation, whether ImageMagick may decode the file at all, and whether it
  can be generated as a rendition.

The two are orthogonal: `documents` accepts `image/*` for the case where an
image should be stored and served untouched — no conversion, no renditions, an
attachment — which is the same reason a messenger offers to send a photo as a
document. Consequences that follow from keeping them apart: the format layer
still branches exactly where it does today; and deduplication must be keyed on
`(sha256, kind)`, because otherwise the first upload of some bytes would decide
every later one — a document first would answer a photo request with an asset
that has no renditions.

### One opaque field, and the rule that keeps it one

A consumer sometimes needs to record something about an asset that Atlas has no
business knowing: a provenance note, a licence, where a scan came from. So
`data` is a column Atlas stores, caps and hands back without looking inside.

The purity of the core lives in the behaviours rather than the schema, which is
the only place it can live and still be worth anything. The rule that follows:

> If Atlas ever needs to *act* on something a consumer tells it, add a narrow
> typed signal like `pin` — one fact, one meaning, machine-readable. Never a
> general field it then has to interpret.

`pin` is the worked example of the first half. `data` is the worked example of
the second: the escape hatch stays useful precisely while nothing is built on
top of it. A filter over it, a schema for it, or a listing that sorts by it
would each be the moment the core started interpreting what it owns nothing of.

### Typed where mistakes cost something, uniform where mixing is natural

Mutations and rendition requests are typed: `POST /api/v1/images`,
`GET|DELETE /api/v1/{kind}/{id}`, `POST /api/v1/{kind}/{id}/restore`,
`PUT /api/v1/{kind}/{id}/pin` and `POST /api/v1/{kind}/actions`.
Read-only queries a consumer makes over a mixed set stay uniform:
`POST /api/v1/assets/state` for batch drift repair, `GET /api/v1/trash`,
`GET /api/v1/summary`. Public media URLs are untyped: `/media/{id}/original`
is immutable, `/media/{id}/w{width}?g={generation}` and an animation's
`/media/{id}/poster/w{width}?g={generation}` are immutable, and the bare URLs
follow the current generation.

Handlers are shared behind one `Kind` value, so the split costs an enum and a
route rather than a second implementation of the lifecycle.

### If a third type arrives

A type that brings only different *storage* joins the existing collections as a
kind or format value. A type that brings new *operations* — transcoding status,
a poster frame, a re-encode — gets its own collection, because operations are
exactly what must be routed rather than guarded by a runtime check. Video and
audio are deferred, not refused.

`animations` is the third collection, and it arrived by that rule: frames
and a poster are operations. It takes GIF, animated WebP and animated AVIF,
and APNG where the running build reads it. GIF belongs to it alone: the other
collections do not accept it, and a multi-frame WebP, PNG or AVIF sent to
`images` is still refused with `422 multi_frame_unsupported`, now pointing
here. A still sent here is the mirror refusal, `422 not_animated`. The
rendition model is unchanged — one file per width and format, the container
carrying the frames — and the rows gain `frame_count` and `duration_ms`.

- **Renditions** are animated WebP and animated AVIF at the width profiles,
  under the same never-upscale, deduplication and generation rules. An
  animation that plays a fixed number of times is written only in the formats
  whose round trip kept that number: an AVIF sequence has no field for it,
  and a banner that plays three times must not become one that never stops.
- **The poster** is the first frame as a still, at the same widths, in JPEG
  when that frame is opaque and PNG when it is not, whatever the configured
  formats. It shares the renditions table — its formats never overlap the
  animated ones — and has its own URL, `/media/{id}/poster/w{width}`, with
  the same resolution and cache rules, so a named `?format=` on the animation
  URL keeps meaning another representation of the animation. The bare
  animation URL serves the poster to a client whose `Accept` names no animated
  format outright, rather than a `406`: a page must not break on a client
  Atlas cannot classify. A missing header or a wildcard names none, because
  an old browser that cannot play animated WebP sends `image/*`.
- **The probe.** Which formats are accepted is proven per build at startup:
  a two-frame fixture is written in each candidate format and read back, and
  the frame count, the delays and the loop count decide. The mode letter in
  `magick -list format` is not trusted. `GET /api/v1/formats` reports the
  result, so everything accepted is producible by the running build. JPEG XL
  and HEIC are never candidates, whatever they round-trip.
- **Bounds.** Frame counts and canvases are read from the containers — GIF
  image descriptors, WebP `ANMF` chunks, APNG `acTL`, AVIF sample tables —
  before anything decodes, and ImageMagick's coalesced report is the second
  check. The canvas is grown to cover every frame the container states: GIF
  image descriptors, WebP `ANMF` rectangles and their bitstream headers,
  APNG `fcTL` rectangles, and the `tkhd` and sample entries of every AVIF
  visual track, alpha included, so a small declared canvas carrying large
  frames is measured as the frames. Caps: 300 frames, a 24-megapixel decoded budget across all frames
  (the image pixel and dimension caps still apply per frame), and 120 seconds
  per animation, all configurable. The budget is sized to the ImageMagick
  resource limits, which stay as they are: coalescing holds two copies of
  the frames, and about 25 megapixels is what fits. Each generation run
  checks that it wrote exactly the paths it named, because ImageMagick
  writes a sequence to a still format as numbered files and still exits 0.
- Async animation uploads use the same detached upload job path and limits as
  still images, and each collection has its own bulk re-render and prune
  routes. Upload, re-render, and prune job rows record the asset collection
  they operate on (migration 0017), while documents have nothing to convert,
  re-encode, or prune.

## Configuration

Settings resolve in order: built-in defaults, then an optional TOML file named
by `ATLAS_CONFIG`, then environment variables. The TOML file holds non-secret
deployment shape and is safe to commit and share across sites; environment
variables override it for per-host differences. `ATLAS_API_TOKEN` is
deliberately excluded from the file schema so a committed config can never
carry a secret — unknown keys are rejected outright, which also surfaces typos.
A fresh token table requires `ATLAS_API_TOKEN` at startup; it seeds the first
hashed row, and from then on `/api/v1/tokens` is the credential lifecycle.
Later starts may omit the environment value. If no token is active, a new
environment value can seed a recovery row, but restarting never revives a
revoked or expired secret. `ATLAS_API_EXPOSED` is deployment shape but a
startup security decision: it is accepted in the TOML file and overridden by
the environment, and a token supplied with it must be at least 32 characters. The
rendition widths and formats are deployment shape: a site that only serves
WebP configures that in the file, and the instance reports what it generates.
A private `settings.toml` in the data directory is a managed layer between the
operator file and the environment. `GET`/`PATCH /api/v1/settings` expose the
mutable subset, write that file atomically, and apply the result immediately;
the operator's `atlas.toml` is never rewritten. Environment variables still
win, and a PATCH naming an overridden field is refused rather than silently
ignored. `listen_addr`, `data_dir`, `api_exposed`, `id_length`, `magick_bin`,
secrets, and configuration paths stay startup-only and are preserved from the
running process during a settings reload, even if the operator edits them in
`atlas.toml`. The settings API is an operator-equivalent capability: the same
token can lower the free-space floor, decompression guards, byte limits,
timeouts, and conversion concurrency. A corrupt managed file fails startup and
makes reads and patches return `500`; `DELETE` removes it and revalidates the
operator configuration.

## Implemented prototype API

Asset routes are typed by collection, `images`, `documents` or `animations`,
so a wrong collection is a `404` rather than a silent no-op. Only the two
mixed-set endpoints (`state` and `trash`) are untyped, because they exist to
span collections.

- `GET /healthz` — process health.
- `GET /readyz` — unauthenticated readiness and the compatibility contract:
  `version`, `api`, the configured rendition widths and formats, `writable` and
  `free_bytes` on `200`; `version`, `api` and a `reason` on `503` when the
  metadata database does not answer. `/healthz` stays liveness-only.
- `GET /api/v1/openapi.json` — unauthenticated OpenAPI 3.1 document, generated
  from the same handlers the router serves so a route cannot ship
  undocumented. `docs/api.md` stays the prose reference.
- `POST /api/v1/images` — authenticated raw-body image upload. `Content-Type`
  must be an allowlisted image type and `X-Original-Filename` optionally names
  the file; the request body is streamed to a staging file with limits. Returns
  `201` after creating an asset, or `200` with the existing asset and
  `deduplicated: true` when those bytes are already live in this collection.
- `POST /api/v1/documents` — the same upload for documents. `Content-Type` may
  be any allowlisted format, images and MP4/WebM video included; the file is
  stored and served untouched, with no renditions. Video is container-checked
  only and served inline with byte ranges.
- `GET /api/v1/{kind}` — authenticated listing of that collection with `limit`,
  `offset`, `total`, `state` (`active`, `deleted`, `purged` or `all`), a `q`
  filename substring, a `mime` filter taking an exact media type or a group
  such as `image/*`, the `created_after`/`created_before`, `bytes_min`/
  `bytes_max` and `width_min`/`height_min` ranges, `sort` by `created_at`,
  `bytes`, `width` or `filename`, and `order`. A `mime` value that Atlas does
  not accept, or that the collection could never hold, is `400 invalid_mime`
  rather than an empty page: a filter that quietly matches nothing is worse
  than one that says why.
- `GET /api/v1/{kind}/{id}` — authenticated asset metadata, including its `kind`,
  original facts, available width renditions with per-format byte sizes, and
  lifecycle state.
- `POST /api/v1/{kind}/actions` — authenticated bulk `pin`, `unpin`, `delete`,
  or `restore` for up to 500 caller-supplied ids, validated all-or-nothing.
- `GET /api/v1/summary` — authenticated counts and stored bytes, trash included,
  the rendition widths the instance generates, and the data volume's free and
  total bytes plus the upload floor.
- `GET /api/v1/formats` — authenticated accepted media types per collection,
  the `mime` groups they answer to, and whether renditions are generated.
  One media type per format in `formats`, every accepted spelling in
  `media_types`; the list does not depend on the configured rendition formats.
- `GET /api/v1/settings` / `PATCH /api/v1/settings` — authenticated live
  settings and partial updates. The managed file is private, atomically
  replaced, loaded at startup, and applied in the running process; environment
  overrides are reported and cannot be patched through the API. `DELETE`
  removes the file, attempts to apply the operator configuration, and restores
  the file if that configuration is invalid.
- `POST /api/v1/tokens` — authenticated creation of a replacement token with an
  optional name and lifetime, returning the secret once. The old token stays
  valid until revoked, which is what makes rotation an overlap rather than an
  outage. An expiring token requires an active non-expiring token to remain.
- `GET /api/v1/tokens` / `DELETE /api/v1/tokens/{id}` — authenticated token
  metadata and revocation. Secrets and hashes are never listed. The last active
  token cannot be revoked, nor the last non-expiring token while the others
  expire, so the active set cannot reach zero through the API.
- `POST /api/v1/assets/state` — authenticated batch state for up to 500 ids the
  caller supplies, across collections. Not a listing, and Atlas learns nothing
  from the ids.
- `POST /api/v1/assets/by-hash` — authenticated batch lookup for up to 500
  SHA-256 hashes, per collection, answering the best match and its state
  (`active`, `deleted`, `purged`) or an empty result. Dedup keys on
  `(sha256, kind)`, so the same bytes can answer in any collection. A hash
  whose row cannot be read is answered with a per-hash error, not as missing.
  This assumes the single-consumer deployment: the token can read the whole
  library, so presence is not a new disclosure. Multiple consumers will need a
  narrower answer.
- `DELETE /api/v1/{kind}/{id}` — authenticated move to the trash.
- `POST /api/v1/{kind}/{id}/restore` — authenticated restore from the trash.
- `PUT /api/v1/{kind}/{id}/pin` — authenticated usage registration.
- `PUT /api/v1/{kind}/{id}/filename` — authenticated edit of the stored
  original filename, through the upload header's sanitizer but without its
  percent-decoding: a JSON body is taken literally. `null` clears it; only
  active assets may be renamed, and a retired one is `409`. The URL does not
  change, so the original is cached for five minutes with a name-bearing ETag
  rather than immutably.
- `PUT /api/v1/{kind}/{id}/data` — authenticated consumer-owned opaque note.
  Atlas caps it, stores it and returns it verbatim; it never reads, validates,
  searches or logs the value, and listings omit it.
- `GET /api/v1/trash` — authenticated listing of trashed and purged assets from
  every collection, paged with `limit` (default 200, max 500) and `offset`, with
  a `total`.
- `POST /api/v1/backups` — authenticated creation of a consistent tar bundle:
  a `VACUUM INTO` database snapshot first, then `assets/` and `trash/`, a
  manifest, a per-live-directory check, and a `201` with id, size and manifest.
  A concurrent backup is `409`; a volume that cannot hold another copy is
  `507`. Purges and the delete/restore-from-trash directory moves are held for
  the duration.
- `GET /api/v1/backups` — authenticated listing of stored bundles with id, size
  and creation time. No automatic retention.
- `GET /api/v1/backups/{id}/archive` — authenticated streamed download as
  `application/x-tar` with a UTC `Content-Disposition` name and byte ranges.
- `DELETE /api/v1/backups/{id}` — authenticated removal of a stored bundle.
- `POST /api/v1/backups/restore` — authenticated raw-body upload of a bundle,
  streamed to staging under `ATLAS_BACKUP_UPLOAD_MAX_BYTES`. Members are
  allowlisted to `manifest.json`, `atlas.sqlite3`, `assets/…` and `trash/…`;
  traversal, links, devices, truncation, a bad SHA-256, a database failing
  `integrity_check`/`foreign_key_check`, a newer schema, or a snapshot naming
  missing live or trashed directories are refused. A valid bundle answers counts,
  configuration differences and the data-loss warning, and touches nothing
  live. Chunked uploads check free space while streaming, unapplied uploads
  expire after 24 hours and are swept hourly, and both creation and validation
  cap the archive at 1,000,000 members.
- `POST /api/v1/backups/restore/{upload_id}/apply` — authenticated all-or-
  nothing swap of the staged database and directories by rename, then
  migrations and the startup recovery path. A failed swap restores the
  previous files; a failure before that point leaves the instance untouched.
  New requests fail fast with `503 restore_in_progress` while an apply is
  pending or swapping; `/healthz` and `/readyz` stay available. The write gate
  waits at most 30 seconds for requests already in flight and answers
  `503 restore_busy` otherwise. Jobs from the replaced database stop, and jobs
  carried by the bundle resume.
- `POST /api/v1/images/{id}/renditions` — authenticated generation of the
  renditions an asset is missing, under the same asset id; with
  `{"re_encode": true}`, a re-encode of every rendition as a new generation.
- `POST /api/v1/images/re-render` and `POST /api/v1/animations/re-render` —
  authenticated explicit-ID batches with optional expected generations for
  retry-safe re-encoding, or a cursor walk of all live assets of that
  collection. Per-item outcomes report re-encoded, skipped and failed assets;
  walk cursors are opaque and versioned. With `async: true` the same selection
  is accepted as a job: `202` with a `job_id` and, for a walk, the `next`
  cursor for the following shard (up to 1000 assets per job), polled at the
  matching collection status route for state, progress and per-asset results,
  surviving restarts and resuming from pending items.
- `POST /api/v1/images/prune-renditions` and
  `POST /api/v1/animations/prune-renditions` — authenticated removal of named
  superseded generations and of unconfigured formats for that collection. A
  dry run by default; `"dry_run": false` answers `202` with a `job_id`, polled
  at the matching collection status route. Pruned URLs answer `410`
  `generation_pruned` or `rendition_pruned`. An asset from the other
  collection or a document is refused with `asset_not_found`. Poster rows are
  never selected by unconfigured-format pruning, because a poster is JPEG or
  PNG regardless of `rendition_formats`; whole-generation pruning removes a
  generation's poster rows with it.
- `POST /api/v1/images?async=true` and
  `POST /api/v1/animations?async=true` — the image or animation upload with
  conversion detached: intake and refusal stay synchronous, the answer is
  `202` with the reserved `id` and a `job_id`, and
  `GET /api/v1/uploads/{job_id}` reports `queued`/`running`, `completed` with
  the asset, `failed` with the structured error, or `cancelled`. A
  process-wide failure pauses async processing: intake and active upload polls
  answer `503 upload_processing_paused` without `Retry-After`,
  `summary.jobs.upload_paused` names the reason category, and a restart
  clears the pause and resumes queued work.
- `GET /api/v1/jobs` / `GET /api/v1/jobs/{job_id}` /
  `POST /api/v1/jobs/{job_id}/cancel` — authenticated unified async job
  listing, summary, and cancellation across upload, re-render, and prune jobs.
- `GET /media/{id}/original` — public, unmodified original.
- `GET /media/{id}/w{max_width}` — public rendition with format selected from
  `Accept`: an explicitly accepted configured format by quality, then the
  conventional fallback (JPEG, then PNG, then the first configured format). A
  `format` parameter names the representation instead, and then the header is
  not consulted. A `g` parameter names the generation; without one, the current
  generation is served.

Public files support `ETag`, conditional requests, single byte ranges, a
one-year immutable cache policy, and `X-Content-Type-Options: nosniff`. The one
exception is a rendition URL that names no generation, which follows the
current one and is cached for an hour. PDFs and MP4/WebM video are served
inline; Word files are served as attachments. Media paths use only opaque
lowercase base36 IDs and a configured width profile, never filesystem paths or
user-controlled names. Anything that fails ID validation resolves to `404`.

A retired asset — trashed or purged — is still a known ID, so its URLs resolve
to an embedded placeholder with `Cache-Control: public, max-age=60` rather than
`404`; an unknown ID stays `404`. The placeholder is deliberately not immutable,
because a restore can bring the asset back.

Atlas does not provide multipart uploads or arbitrary URL transformations.

## JavaScript API client

The official client lives in `clients/js/` and crosses the same HTTP boundary
as every consumer; it is not a Rust/service library and adds no server routes.
It is a zero-runtime-dependency ESM package with JavaScript/JSDoc source, a
server-only authenticated API entrypoint, and a separate browser-safe media
URL/`srcset` entrypoint. TypeScript declarations are generated from JSDoc and
published alongside the source for npm and JSR.

The client targets `api: 5` and Atlas `0.1.0-alpha.6` or newer within that API
marker. The `0.1.x` client line remains documented as targeting `api: 1`; the
`0.2.x` line moves to `api: 2` and wraps live settings and token management;
the unreleased line moves through `api: 3` (srcset routes removed), `api: 4`
(unified async job lifecycle, summary shape, and job list/status/cancel), and
`api: 5` (conversion failure mappings and the paused upload queue).
The client covers every alpha.6 route: the `images`, `documents`, and
`animations` collections, including poster URLs and the animation metadata,
render, re-render, and prune routes; `healthz()`, `ready()`, and `openapi()`;
the backup, restore-validation, apply, list, download, and delete routes; and
raw streaming fetch helpers for the public original, rendition, and poster
media routes. Downloads and media fetches return the raw `Response` without
attaching the bearer token. It preserves the API error envelope, supports
caller-supplied abort signals, and performs no implicit retries, env loading,
token persistence or caching. The client has independent
SemVer and is MIT licensed; service files retain the repository's
GPL-3.0-only license. Client contract tests use the built service and its
served OpenAPI document to catch drift.

Node.js 22 and Deno are development tools in the pinned Nix shell only. The
service image and runtime do not include JavaScript tooling. The `JSR` workflow
publishes the client from a `js-v<version>` tag with GitHub OIDC, so a release
carries provenance and needs no stored registry token; the `Image` workflow
publishes the server image from a SemVer tag. npm registry publication is not
available, so Node.js consumers use JSR's npm compatibility.

## Upload validation and processing limits

- Stream request bodies to disk; never buffer an entire upload in memory.
- Before the body is read, refuse an upload with `507 insufficient_storage`
  when the data volume has less than `ATLAS_MIN_FREE_BYTES` free (1 GiB by
  default; `0` disables). A re-render checks the same floor before converting,
  because it writes new rendition files too. The probe is a live `statvfs`, and
  the floor is fail-fast, not a reservation: a disk that fills mid-write still
  produces a clean error. Startup warns below the floor but still starts, so a
  restart onto a full disk can serve reads and be purged. `summary` reports the
  same free and total figures and the floor.
- Defaults: 20 MiB per image, 50 MiB per document, 512 MiB per video, 40
  megapixels, and 12,000 pixels maximum on either image edge. Configure
  byte/pixel limits with environment variables.
- Verify file signatures against the declared type. Signature mismatches,
  unsupported formats, empty files, byte overages, and decoded-dimension
  overages return clear errors.
- Invoke ImageMagick with argument lists, generated temporary paths, explicit
  formats, and per-process memory/map/disk/thread/time limits. Startup verifies
  read/write support for JPEG, PNG, WebP, AVIF, and JXL, and that LCMS is built
  in, then proves which animated formats round-trip (see the `animations`
  collection above).
- Bound uploads to two concurrent requests, image and animation conversions
  to the configured concurrency (default one, maximum eight), each ImageMagick
  invocation to 45 seconds, and all processing for one image to 120 seconds.
  Asynchronous re-render, prune and async upload jobs (images and animations
  alike) run under exactly those bounds — there is no separate pool and no
  persistent job queue beyond the accepted work's own SQLite rows. At most
  200 jobs per family may be active, and async image and animation uploads
  share the same 200-pending-upload queue.
- Originals and generated renditions are staged together, then atomically
  promoted before metadata is committed. Startup removes incomplete staging
  data and unindexed asset directories after a crash.
- Trashed assets are purged at startup and, at most once an hour, after an
  upload. Purge records the tombstone before deleting bytes, so a crash leaves
  files that startup recovery sweeps rather than a row claiming bytes that are
  gone. Startup recovery returns interrupted deletes and restores to the state
  their rows record, and leaves the trash otherwise untouched.

HTTP errors use a small JSON envelope. Relevant statuses include `401`
unauthorized, `406` when the `Accept` header excludes every stored
representation, `409` when a purged asset cannot be restored, `413` upload too
large, `415` unsupported/mismatched media type, `422` invalid or
unprocessable media, and `507 insufficient_storage` when the data volume is
below its configured free-space floor. A missing `Accept` header or a wildcard
still uses the conventional fallback. Two `404` codes separate "no such asset"
(`asset_not_found`) from "that asset holds no rendition this narrow"
(`rendition_not_found`, which lists the stored widths); a third
(`job_not_found`) covers an unknown or already-pruned re-render, prune or upload
job id, a fourth
(`poster_not_found`) a poster asked of an asset that is not an animation, and
`503 upload_queue_full`, `upload_capacity`, or `job_queue_full` refuses busy or
over-cap work, with `Retry-After`. Metadata that records a file that is not on
disk is a `500`, not a `404`: the request was valid and storage is damaged.

## Example consumers

`examples/family-album/` is a small Flask application that consumes Atlas the way
a real site would. It owns a SQLite database of folders, descriptions, alt text,
tags, posts, and references; it holds the API token server-side; it deletes only
after checking its own posts for published references; and it uses the stored
rendition widths in `srcset`. It exists to prove the integration contract from
the consumer side and is not part of the service.

`examples/cms-admin/` is a second, standalone Rust consumer. It has no
dependency on the Atlas crate; all media operations cross the HTTP API. It is a
stateless, password-protected operator dashboard, with a Catppuccin Mocha / HTMX
frontend and no Node build step. Together the examples exercise two different
consumers and two languages against the same API. The dashboard deliberately
does not claim to know what uses an asset: Atlas cannot know what its consumers
do with media, and only a consumer with its own content database can answer.


## Operations

- Development: run commands inside `nix develop`; lock the Nixpkgs revision in
  `flake.lock`.
- Production: bind Atlas to loopback behind the site's HTTPS reverse proxy;
  expose `/media/` publicly and keep token-authenticated API calls server-side.
  If another host must reach the API, set `ATLAS_API_EXPOSED=true` explicitly;
  the flag alone is not authentication.
- A deployment is a unit or an image. The first start requires
  `ATLAS_API_TOKEN`, which belongs in an environment file rather than on a
  command line; later starts may omit it once the token is stored. The unit
  creates the data directory with its owner and its mode, because Atlas
  refuses to start against a directory other users can reach, and a unit that
  does not create it privately is a unit that does not start.
- The container image is built where there are cores and memory, and the
  server pulls it. Building the Rust dependency tree and installing the
  ImageMagick runtime on a one-core service host is unnecessary deployment
  work; CI proves the image and publishes a versioned image for the server.
- The image is built with the codecs Atlas needs, and the build says so: the
  same codec check the development shell and the startup path make runs inside
  it, so an image that cannot write JPEG XL cannot be produced.
- Keep the SQLite database and media directory persistent and on local storage.
- Snapshot the database with `VACUUM INTO`, never `cp` — WAL mode means a copied
  database file can be missing committed rows. Verify each snapshot, then copy
  the media directories. Test restoring both together.

## Verification focus

- Streaming limits hold with or without `Content-Length`.
- RAW/mismatched signatures and excessive decoded dimensions are rejected
  before publication, including between the formats that share an `ftyp` box:
  an AVIF renamed `.heic` is refused, and a bare JPEG XL codestream and a
  container JPEG XL are both recognised.
- Every format the renditions are written in is also accepted on upload, so a
  rendition fetched from Atlas can be uploaded again, and every media type
  `GET /api/v1/formats` advertises is accepted by the endpoint that validates
  it — both the canonical one and every alternative spelling.
- Every configured rendition format is writable at startup, and every accepted
  source image format is readable, so a build missing a writer refuses to
  start rather than failing on somebody's first upload while a WebP-only
  instance does not need a JPEG XL writer. The codec listing is read the same
  way in both of the shapes ImageMagick prints it, with and without loadable
  modules.
- ImageMagick failures/timeouts and database failures do not publish partial
  assets; startup cleanup handles unindexed directories left by a crash.
  Conversion failures are classified for logging and orchestration: bad input
  warns, timeouts are transient `503 processing_timeout`, decoded pixel or
  dimension limits are `413 image_too_large`, and global host/dependency
  failures error and pause new async uploads.
- Auto-format negotiation honors `Accept` quality values, emits `Vary: Accept`,
  uses the conventional fallback for a missing header or an accepted wildcard,
  and answers `406` when the header excludes every stored representation,
  including an explicit `q=0`.
- Public resolution rejects non-base36 or wrong-length IDs with `404` and cannot
  traverse outside the media root; validators and byte ranges refer to the
  selected stored representation.
- Config precedence is defaults < TOML file < managed settings < environment; a
  config file containing a secret-like key is rejected; the token is never read
  from a file. A fresh database without `ATLAS_API_TOKEN` refuses to start, and
  an exposed instance rejects a supplied token shorter than 32 characters.
- Tokens are stored only as hashes and shown once; the first start requires an
  environment token; the first token cannot expire; an expiring token requires
  a non-expiring active anchor; the last active token, or the last
  non-expiring token beside expiring ones, cannot be revoked; a revoked,
  expired or replaced environment token cannot authenticate again and a
  restart cannot revive it; token names are capped and control characters
  refused. The active-token limit is enforced in one immediate transaction.
- A local-only instance refuses API requests from outside its trust boundary;
  a host install trusts loopback only and a container trusts its own private
  subnet. That guard is best-effort: a published Docker port or userland proxy
  can present an outside caller as the bridge gateway. A backup apply preserves
  the running token rows instead of the snapshot's.
- Live settings updates validate and verify the image processor before any
  swap, persist atomically, refuse fields an environment variable overrides,
  preserve startup-only process shape, and leave the running configuration
  unchanged when validation or the operator configuration fails. A corrupt
  managed file is recoverable by deleting it. Each conversion item captures one
  paired configuration and processor snapshot when it starts, so a settings
  change cannot mix widths, formats, timeouts, or limits within it; a
  re-render batch may span a change because each image is its own item. Prune
  jobs persist their configured formats with their selection.
- Deleting stops public delivery before the files move; a trashed asset serves
  the placeholder; restore returns the bytes to the same URLs; purge keeps a
  tombstone and skips pinned assets.
- An uploaded name survives non-ASCII, percent-encoding and path-like input,
  reaches only the `Content-Disposition` header, and cannot change the stored
  format or reach the filesystem.
- Identical bytes return the existing asset with `200`, write nothing, and
  leave no staged files behind.
- One state lookup covers a page, returns `missing` for unknown ids, refuses
  malformed ones, and is capped.
- Every filter on a listing is exercised, not just the unfiltered default. A
  clause that only applies under a filter can go wrong for as long as nobody
  uses that filter: the album's folder and tag views were broken for the life of
  the feature because nothing filtered the index, and a sibling query counting
  the same rows was missed with it.
- The trash listing is capped and pages without overlapping or skipping.
- A table rebuild guarded against `ON DELETE CASCADE` preserves child rows,
  and the same rebuild without the guard is caught by a test that proves the
  cascade would have deleted them silently.

## Deferred scope

- Browser upload grants
- Rich tagging and folder hierarchy beyond the flat opaque labels above
- PDF/office rendering, OCR, and document conversion
- Video transcoding, poster frames and thumbnail pipelines. Storing and
  delivering MP4/WebM untouched is implemented; anything that needs to decode
  or re-encode the video is still a different product.
- Remote object storage, multiple service instances, multi-tenancy, and
  distributed job queues. In-process re-render, async upload and prune jobs
  with SQLite state are implemented; a scheduler that coordinates across
  instances is not.
- Animated HEIC sequences and animated JPEG XL. The `animations` collection
  leaves them out by policy, whatever a build round-trips: ImageMagick loses
  HEIC sequence delays, and animated JPEG XL is outside the first version.
- Emitting the JPEG XL ISOBMFF container instead of the bare codestream
  ImageMagick writes. Progressive rendering does not depend on it — that is a
  codestream property — but the container carries Exif and XMP, and its `jxlp`
  boxes enable byte-range progressive delivery. Renditions are generated with
  `-strip` and so carry neither today. Worth researching whether ImageMagick's
  coder can be persuaded with a define, or whether that means a `cjxl`
  delegate.
- JPEG XL, AVIF and HEIC signatures are brand-checked rather than merely
  sniffed, because AVIF and HEIC are both ISO base media files starting with
  an `ftyp` box; the whole brand list is searched, since a file may declare
  `mif1` and list `heic` among its compatible brands.
- Multi-frame input is refused before anything decodes it. Frame counts are
  read straight out of the containers — WebP `ANMF` chunks, PNG `acTL` and
  `fcTL` chunks, the sample counts of an ISOBMFF movie track — the same
  pre-decode discipline as the brand checks, and ImageMagick's per-frame
  report is read to the end as the authoritative second check. The refusal is
  `422 multi_frame_unsupported`, distinct from `invalid_media`: the file is
  not broken, and flattening an animation would confirm the upload while
  delivering its first frame.
- A format may have more than one accepted media type. HEIF has two spellings
  and the desktop picks the one that goes on the wire: freedesktop.org makes
  `image/heif` the canonical type for a `.heic` file and keeps `image/heic` as
  its alias, so a browser and a file manager send what their MIME database
  says. Atlas accepts either and stores the canonical one. The bytes are what
  decide the format, so the second spelling widens what may be declared and
  not what may be decoded: an AV1-in-HEIF file is refused either way, and
  `image/heic-sequence` is not a picture and is refused too.
- A list of media types and a list of formats are different lists, and
  `GET /api/v1/formats` publishes both. `formats` holds one media type per
  format, so counting it counts formats; `media_types` holds every spelling
  that may be declared. One list cannot answer both questions: a consumer
  that counted spellings called six image formats seven, and a consumer that
  offered a filter per spelling offered two filters for one format that
  returned the same assets.
