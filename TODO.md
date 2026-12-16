# TODO

## Example consumer: Family Album

A small Flask application that consumes Atlas the way a real site would: it owns
its own content database (descriptions, alt text, tags, folders) and delegates
every media byte and every image transformation to Atlas. It exists to prove the
integration contract from the consumer side, so it is a *reference
implementation* - readable source, `requirements.txt`, and a README, with no
Nix integration and no production ambitions.

Placed at `examples/family-album/`.

### Prerequisites in Atlas

- [x] **Adopt sqlx migrations.** Enable the `migrate` feature and move the
      `CREATE TABLE IF NOT EXISTS` blocks in `Store::connect` into a
      `migrations/` directory applied with `sqlx::migrate!().run(...)` at
      startup. No new dependencies; `_sqlx_migrations` tracks checksums, so an
      edited migration is caught instead of silently ignored. Note that the
      macro does not rebuild when only `.sql` files change - add
      `sqlx migrate build-script` or use `RUSTFLAGS='--cfg sqlx_macros_unstable'`.
      Done, plus a `build.rs` that embeds the migration file list into
      `OUT_DIR`: `include_str!` already covers edits to existing files, and the
      generated list covers a *new* file appearing, which neither
      `sqlx migrate build-script` nor `sqlx_macros_unstable` guarantees on
      stable Rust.
- [x] **Know the `ALTER TABLE` limits.** SQLite supports only rename table,
      rename column, add column, and drop column directly. Changing a column
      type or a constraint requires the 12-step rebuild. Document this before
      anyone reaches for `ALTER TABLE ... ALTER COLUMN`.
- [x] **Guard table rebuilds against CASCADE.** `DROP TABLE` fires
      `ON DELETE CASCADE`, so rebuilding `assets` would silently delete every
      `renditions` row - and the database would look self-consistent afterward.
      Any rebuild must set `PRAGMA foreign_keys = OFF` *outside* the transaction
      (it is a no-op inside one), run the rebuild, then `PRAGMA foreign_key_check`
      and roll back on violations.
      Two tests pin this down: the guarded rebuild keeps `renditions`, and the
      same rebuild without the guard is shown to delete them with no error and
      no foreign key violation left behind.
- [x] **Prefer additive migrations.** Add nullable columns, backfill, deploy the
      code, then drop the old ones in a later release. Never rename-and-rebuild
      in a single step.
- [x] **Trash instead of hard delete.** Add `deleted_at` and `pinned` columns.
      `DELETE /api/v1/assets/{id}` moves `assets/<id>` to `trash/<id>` and stamps
      `deleted_at`. Add `POST /api/v1/assets/{id}/restore` and `GET /api/v1/trash`
      (authenticated). Public delivery stops serving the real bytes immediately,
      so a blog never shows a half-deleted asset.
- [x] **Tombstones.** On purge, keep the metadata row with `purged_at` so Atlas
      can tell "deleted" from "never existed". Unknown IDs stay `404`; known but
      deleted IDs serve the placeholder.
- [x] **Purge.** Remove `trash/<id>` and mark the row purged once past
      `trash_retention_days` (default 30, configurable). Run at startup and
      opportunistically on upload, throttled. No scheduler, no job queue.
      Startup recovery must leave `trash/` alone.
- [x] **Placeholder delivery.** Embed a small placeholder image in the binary;
      serve it for trashed/purged IDs with `Cache-Control: public, max-age=60`.
      Deliberately *not* immutable - an immutable placeholder could outlive a
      restore by a year.
- [x] **Usage registration.** Let a consumer mark an asset in use so purge skips
      it. Pins are Atlas's only hint about consumer content, so keep this minimal
      and unopinionated.
- [x] **Report state.** `GET /api/v1/assets/{id}` should expose deleted/pinned
      state so consumers can distinguish a missing asset from a deleted one.

### Database safety

- [x] **Startup integrity checks.** Run `PRAGMA integrity_check` and
      `PRAGMA foreign_key_check` after migrations, and log loudly on violations.
- [x] **Backup/restore runbook.** Document `VACUUM INTO` for a consistent
      snapshot of the live database (it also compacts, unlike `.backup`), never
      `cp` a live SQLite file, and note that SQLite does not `fsync` the
      `VACUUM INTO` output - so a restore drill must verify the copy rather than
      assume it worked.
- [x] **Backup and restore over the HTTP API.** Create, list, download and
      delete tar bundles that pair the snapshot with `assets/` and `trash/`;
      upload and validate a bundle, then apply it as an all-or-nothing
      replacement. Creation holds purges and delete/restore-from-trash moves,
      and verifies every live and trashed directory the snapshot names. Restore uploads are streamed under
      `ATLAS_BACKUP_UPLOAD_MAX_BYTES`, extracted with an allowlist and path
      checks, and checked for integrity, foreign keys, a newer schema, and
      missing asset directories. Scheduling stays outside Atlas. Bundles may
      be shallow: the snapshot and originals only, with renditions regenerated
      after restore.

### Video as documents

- [x] **Accept MP4 and WebM as untouched documents.** Two more format values,
      not a video collection and not a transcoder. MP4 is recognised by an
      `ftyp` video brand and WebM by EBML magic plus a `webm` `DocType`; a
      renamed container is refused. Video has its own
      `ATLAS_MAX_VIDEO_BYTES` cap, is served inline with byte ranges, and keeps
      the normal lifecycle. No duration, resolution, codec, poster frame or
      thumbnail work is attempted.

### The example app

- [x] **Scaffold.** `examples/family-album/` with Flask, `requirements.txt`, a
      README, and its own `.gitignore`.
- [x] **Its own schema.** SQLite tables for photos (Atlas asset id, description,
      alt text, tags, folder) and folders. This database is the point: Atlas owns
      bytes, the app owns meaning.
- [x] **Atlas client.** Server-side HTTP client for `ATLAS_API_TOKEN`. The token
      never reaches the browser; browsers only ever talk to Flask.
- [x] **Upload, single and bulk.** One file at a time, sequentially - Atlas
      allows two concurrent uploads and one conversion, so a burst risks `503`.
      Bulk upload reports partial success per file.
- [x] **Metadata editing.** Description, alt text, tags, and folder assignment;
      changing these touches only the app's own database.
- [x] **Delete with a referential guard.** Before deleting, the app checks its
      own database for published posts referencing the asset and blocks or warns.
      This is the safety net Atlas cannot provide on the app's behalf.
- [x] **Use the renditions properly.** `w320` for folder thumbnails, `w640` and
      `w960` for grid images via `srcset`/`sizes`, `w1280` or the original for the
      full-size view. Store the rendition list returned by the upload response.
- [x] **Degrade gracefully.** If an asset `404`s or returns the placeholder, show
      a sensible empty state rather than a broken image.
- [x] **README.** Two-process setup (Atlas plus Flask), where the token lives, and
      which URLs are public.

### Explicitly out of scope

- Atlas-side listing, search, or tags - the consumer's own database covers that,
  and the separation is the point.
- Authentication or multi-user support in the example app.
- Anything that would push Atlas toward knowing about consumer content.

## Open threads

### For the first real consumer

- [x] **Name a rendition format in its public URL.** A crawler fetching an
      image for a marketplace cannot use `Accept` to choose a format, because
      the crawler's header describes what the crawler can fetch, not what the
      marketplace accepts. `/media/{id}/w800?format=webp` selects an already
      generated representation, overrides `Accept`, and omits `Vary: Accept`.
      Unknown formats are `400`; formats the asset does not have are `404`.
- [x] **Keep JPEG XL faithful to its source.** ImageMagick's JXL coder turns
      `-quality` into a libjxl distance, where higher means more loss. The
      quality needed by AVIF leaked into the JXL write and degraded product
      photos. Write JXL before setting any quality, and test a per-format PSNR
      floor against a checked-in reference image so a future encoder change
      cannot silently degrade every rendition.
- [x] **Make rendition configuration discoverable and repairable.** Report
      configured widths in the summary, make `srcset` default to those widths,
      and add an authenticated operation that adds missing rendition profiles
      without changing the asset ID or replacing bytes behind an existing URL.
      Profiles that resolve to the same actual width share the stored file;
      the additional profile rows point at it rather than re-encoding over it.
- [x] **Correct a bad encoding without a new asset id.** Rendition URLs
      carry a generation (`?g=2`); `{"re_encode": true}` on the renditions
      operation writes the next generation from the original beside the old
      files, and `POST /api/v1/images/re-render` does it for every live image
      a page at a time. A generation URL is immutable; the bare URL follows
      the current generation with a one-hour cache. The re-encode is held to
      the upload's fidelity floors.
- [x] **Ship a deployment path.** Include a systemd unit, an ImageMagick
      container image, and a deployment runbook covering the environment file,
      persistent storage, proxy, health check and upgrade order. Build the
      image in CI and publish tagged images to GHCR; a one-core, one-gigabyte
      service host should pull an image rather than compile the Rust tree.

### Needs a real file, not a test

- [x] **Verify wide-gamut renditions.** The flag only tagged. ImageMagick
      reports a Display P3 photo as sRGB already, so `-colorspace sRGB` left
      its numbers alone and `-strip` threw away the profile that gave them
      their meaning: WebKit's Display P3 sample photos came out pixel for
      pixel identical to their P3 values, 11–16% less saturated than an ICC
      conversion. Renditions now go through `-profile` with a compact sRGB
      profile embedded in the binary, and startup refuses an ImageMagick
      without LCMS, where `-profile` is only a warning nobody reads. A test
      uploads a pixel tagged with `tests/fixtures/DisplayP3-v4.icc`.

### For the CMS admin dashboard example

- [x] **`kind` in the trash listing.** `GET /api/v1/trash` now names the
      collection each entry is in, so a consumer listing the whole trash can
      address a per-entry restore. The CMS Admin example exercises it with an
      image stored as a document, where the content type alone would point at
      the wrong collection.

### HEIC image sequences

- [x] **Refuse the HEVC sequence brands.** Decided with the whole multi-frame
      question rather than on its own: every temporal multi-frame input —
      animated WebP, APNG, animated AVIF, HEIC sequences — is refused with
      `422 multi_frame_unsupported`, detected from the containers without
      decoding, with ImageMagick's per-frame report as the authoritative
      check. The four `hev*` brands stay in the byte check, where format
      identity belongs — an `avis` or `hevc` file really is AVIF/HEIC-family —
      and what they carry is refused by the frame rule every other format
      follows. Already-stored originals keep their bytes; a fix is a re-upload
      as a new asset. README, plan and `docs/api.md` say so.

### Animations

- [x] **Asynchronous animation uploads.** `POST /api/v1/animations?async=true`
      accepts an animation upload and converts it detached, using animation
      limits and timeouts. Done in #58.
- [x] **Animations in the bulk re-render walk.** `POST
      /api/v1/animations/re-render` re-encodes explicit animation batches and
      walks live animations, with matching status routes and async jobs. Done
      in #58.
- [x] **The JavaScript client.** Support the `animations` collection across
      generic and collection-specific methods, expose animation metadata and
      posters, settings, and `posterUrl()`, and raise the minimum Atlas version
      to `0.1.0-alpha.6`. Done in #62.

### Rendition generations

- [ ] **Record which encoder produced a generation.** Re-render batches can
      now be retried safely when the caller supplies expected generations, but
      Atlas still cannot tell whether the current encoder produced an asset's
      generation. An encoder stamp (ImageMagick/libjxl versions or a build
      stamp) could make a walk automatically skip assets already rendered by
      the current encoder. This needs a migration and remains a separate
      decision.
- [ ] **Push re-render job progress over SSE.** Jobs are polled today; an SSE
      endpoint on the same lifecycle would give a consumer live progress
      without changing job state. The issue deferred this deliberately — add
      it when polling proves insufficient, not before.

### Rendition format narrowing

- [x] **Prune renditions for formats no longer configured.** Narrowing
      `rendition_formats` stops new generation but leaves existing files and
      rows in place, and the media URLs for them keep working. Done in issue
      #55: `POST /api/v1/images/prune-renditions` removes unconfigured formats
      and named superseded generations when the consumer asks, after a dry
      run, and the pruned URLs answer `410` instead of breaking silently.
- [x] **Prune animations.** `POST /api/v1/animations/prune-renditions` does the
      same for live animations. Done in #58: JPEG/PNG poster rows stay out of
      unconfigured-format pruning, while whole-generation pruning removes them
      with their generation.

### Async jobs

- [x] **List and cancel async jobs, and report all job families in summary.**
      Done in #60: unified `GET /api/v1/jobs` listing, `GET /api/v1/jobs/{id}`,
      `POST /api/v1/jobs/{id}/cancel`, and per-family state counts in summary.
- [x] **Unify async job states, errors, and polling headers.** Done in #63:
      shared `queued`/`running`/`completed`/`failed`/`cancelled` lifecycle,
      structured job errors, `Location`/`Retry-After`/`Cache-Control: no-store`,
      and `upload_capacity` / `job_queue_full` busy codes.
- [x] **Return a continuation cursor for async re-render walks over 1000
      images.** Done in #61: each async walk job snapshots up to 1000 live
      images and returns a `next` cursor for the following job.
- [x] **Snapshot conversion configuration per operation/job.** Done in #59:
      each conversion item captures one paired configuration and processor
      snapshot, and prune jobs persist the configured formats they were
      created with.

## Things that got through, and why

Worth keeping because each shipped green and each was found by hand:

- **A fake is shaped like what you hope, not like the server.** `FakeAtlas`
  answered `kind` as `"images"` where the server says `"image"`, so every real
  delete, pin and restore would have 404'd while 40 tests passed. Point the real
  client at the real binary (`scripts/smoke.py`) when the contract changes.
- **A code path with no test is a code path with a bug.** The index's folder and
  tag filters were broken for the life of the feature: adding the deleted-photo
  clause produced two `WHERE` clauses, and no test had ever filtered the index.
  When a query or a branch is added, test it *with* its filters.
- **A helper with two callers needs two answers, not one default.**
  `references_for_photo` filtered to published posts by default, which the
  delete guard wanted and the "Used by" panel did not. The template even carried
  a draft badge for a case it could never receive.
- **Check the sibling queries.** The folder count in the sidebar kept counting
  soft-deleted photos, one clause below the query that had just been changed.

## JavaScript API client

- [x] **Publishable ESM package.** Add `clients/js/` with zero runtime
      dependencies, JavaScript/JSDoc source, generated declarations, npm and JSR
      entrypoints, and a standalone browser-safe media helper entrypoint.
- [x] **Wrap the API contract.** Cover `/readyz` compatibility, asset reads and
      writes, sync/async uploads, re-render jobs, lifecycle, bulk state/hash
      lookups, and media URLs. Preserve structured errors, signals and the
      low-level request escape hatch; do not add implicit retries or env reads.
- [x] **Verify against the actual service.** Typecheck source and tests, test
      helpers without a server, run a contract suite against an isolated Atlas
      process, check route coverage against served OpenAPI, and verify the
      packed package in Node, TypeScript and Deno.
- [x] **Keep packaging and licenses separate.** The package is MIT licensed;
      Atlas remains GPL-3.0-only. Node.js and Deno are development-only and
      excluded from the service image and runtime.
- [x] **Automate publication.** Publish the client to JSR from a
      `js-v<version>` tag with GitHub OIDC, which records provenance without a
      stored token, and publish the server image from a SemVer tag. npm
      registry publication is not available yet.
- [x] **Wrap backups and restores.** Add first-class backup creation, listing,
      streamed archive download, deletion, restore validation, and apply
      wrappers with response types and contract coverage.
- [x] **Finish the alpha.6 surface.** Wrap `healthz()` and `openapi()`, add
      unauthenticated streaming media fetch helpers, and complete the known
      alpha.6 error-code union.
