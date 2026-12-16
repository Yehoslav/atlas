# @atlas-media/client

The official, zero-runtime-dependency JavaScript client for the Atlas HTTP API.
It is published on JSR as
[`@atlas-media/client`](https://jsr.io/@atlas-media/client). It is an ESM package
with JSDoc-typed JavaScript source: JavaScript projects do not need TypeScript,
and TypeScript projects receive generated declarations.

## Install

Deno:

```sh
deno add jsr:@atlas-media/client
```

Node.js:

```sh
npx jsr add @atlas-media/client
```

Both commands make the bare `@atlas-media/client` and
`@atlas-media/client/media` specifiers available. Without adding it to a
project, import directly from `jsr:@atlas-media/client@0.2` and
`jsr:@atlas-media/client@0.2/media`.

## Authenticated API client

Use `AtlasClient` only in a trusted Node.js process or CLI. The permanent Atlas
bearer token must never be included in browser code. The client refuses an
ordinary browser window as a guardrail, but environment detection is not a
security boundary: workers and custom runtimes may not be detected, so the
token must remain server-side.

```js
import {
  AtlasClient,
  isUploadAccepted,
} from "@atlas-media/client";

const atlas = new AtlasClient({
  baseUrl: process.env.ATLAS_API_URL ?? "http://127.0.0.1:3000",
  token: () => process.env.ATLAS_API_TOKEN,
  mediaBaseUrl: process.env.ATLAS_MEDIA_URL,
});

const ready = await atlas.ready();
atlas.assertCompatible(ready);

const result = await atlas.uploadAsync("image", file, {
  filename: file.name,
  contentType: file.type,
});
let asset;
if (isUploadAccepted(result)) {
  const job = await atlas.uploadJob(result.job_id);
  if (job.state !== "completed" || !job.asset) {
    throw new Error(`Image upload ${job.state}`);
  }
  asset = job.asset;
} else {
  // An existing asset may have been returned immediately.
  asset = result;
}

const srcset = atlas.buildSrcset(asset.renditions);
```

`baseUrl` is the Atlas API root. `mediaBaseUrl` is the public base used by the
client's media URL helpers. Omit it to use the API base, including any path
prefix. Pass `""` for root-relative `/media/...` URLs, or another origin/prefix
when media is served separately. The `token` may be a string or a function
returning a string or promise; it is resolved for each authenticated request.
`healthz()`, `ready()`, and `openapi()` do not require a token. `ready()`
returns the `/readyz` body for both `200` and `503`; it does not throw merely
because Atlas is not ready. `openapi()` returns the served OpenAPI 3.1
document.

Every request accepts an `AbortSignal` through its options, for example
`atlas.list("image", { limit: 20, signal })`. Requests are not retried
automatically, and redirects are not followed; configure the final API and media
base URLs. Aborting rejects with the signal's reason unchanged, and a non-JSON
response becomes an `AtlasError` with `code: "invalid_response"`. `AtlasError`
exposes `status`, `code`, `message`, `body`, `method`, `url`, and (for transport
errors) `cause`. `find(kind, id)` returns `null` only for `asset_not_found`;
other errors are preserved.
`AtlasErrorCode` includes known server and transport codes while remaining
open to codes added by a compatible Atlas release.

`upload()` uploads a raw body to the chosen collection: `"image"`,
`"document"`, or `"animation"`. The content type is required unless the body is
a `Blob` with a type. A filename is sent as `X-Original-Filename`,
percent-encoded so non-ASCII and literal percent signs survive HTTP header
handling. `uploadAsync()` uses the same raw upload endpoint with `?async=true`
for `"image"` and `"animation"`; it can return an asset immediately or an
`UploadAccepted` job handle. An animation asset also carries
`animation.frame_count`, `animation.duration_ms`, and `animation.posters`; its
`renditions` list the animated representations, and its posters are still
images at the same widths. Use `posterUrl()` or `buildSrcset()` with
`asset.animation.posters` for the still first frame.

`renditions(id, { kind })` adds missing profiles or re-encodes into a new
generation; `kind` is `"image"` (the default) or `"animation"`. `reRender()` and
`reRenderAsync()` are separate methods for the synchronous page and
detached-job forms, and accept the same `kind` option. `reRenderAsync()`
resolves to `{ job_id, next }`; when a walk covers more than 1000 assets, pass
`next` as `after` to start the following job. `reRenderJob(jobId, { kind })`
polls the matching collection's status route.

`pruneRenditionsDryRun({ kind, ids, generations, pruneUnconfiguredFormats })`
reports per asset what would be removed and changes nothing.
`pruneRenditions()` takes the same options and starts the job that deletes;
poll it with `pruneRenditionsJob(jobId, { kind })`. A URL that names a pruned
generation or format answers `410` with `error.details`.

`listJobs({ kind, state, limit, offset })`, `job(jobId)`, and
`cancelJob(jobId)` cover the unified async job routes. All job families share
`queued`, `running`, `completed`, `failed`, and `cancelled` states and return
structured job errors. If a process-wide failure has paused upload processing,
`uploadAsync()` and polling an active upload job throw an `AtlasError` with
status `503` and code `upload_processing_paused` (with no `Retry-After`, since
the pause clears only on restart); `summary().jobs.upload_paused` reports the
reason (`storage_full`, `store_unavailable`, `processor_unavailable`, or
`conversion_io`).

Live deployment settings are available through `settings()`,
`updateSettings(patch)`, and `deleteSettings()`. They require an
operator-equivalent token: a caller can lower safety limits and change
`variant_widths` or `rendition_formats` while the instance runs. Startup-only
fields are rejected, and a field an environment variable overrides is refused
with `environment_override`.

Token rotation is available through `createToken()`, `listTokens()`, and
`revokeToken(id)`. `createToken({ name, expiresInDays })` returns the secret
once as `created.token`; create the replacement, switch the consumer, then
revoke the old id. Listing never includes secrets or hashes, and the last
active token cannot be revoked.

The wrappers cover the current API contract. `request(path, options)` is
available for an endpoint not wrapped yet; its path must be relative to this
Atlas base URL, and authenticated requests use the configured token.

## Browser-safe media helpers

The `./media` entrypoint has no dependency on the authenticated client and is
safe to use in browser code:

```js
import {
  buildSrcset,
  mediaUrl,
  originalUrl,
  posterUrl,
} from "@atlas-media/client/media";

const src = mediaUrl({
  id: "asset-id",
  width: 640,
  generation: 3,
  format: "webp",
  mediaBaseUrl: "https://media.example",
});

const original = originalUrl({ id: "asset-id" });
const poster = posterUrl({
  id: "animation-id",
  width: 640,
  generation: 1,
});
const srcset = buildSrcset(asset.renditions, {
  mediaBaseUrl: "https://media.example",
});
```

`posterUrl()` builds the `/media/{id}/poster/w{width}` URL for an animation's
still first frame, with the same optional `generation` and `format` parameters
as `mediaUrl()`. `buildSrcset()` takes an asset's `renditions` (or an
animation's `animation.posters`) and describes each entry with `width`, the
actual output width Atlas produced, rather than `max_width`, the requested
profile. Profiles that resolve to the same width share one candidate. The
authenticated client also exposes `originalUrl()`, `mediaUrl()`, `posterUrl()`,
and `buildSrcset()` bound to its `mediaBaseUrl`.

`fetchOriginal(id)`, `fetchMedia({ id, width, generation, format })`, and
`fetchPoster({ id, width, generation, format })` fetch the public media routes
as raw `Response` objects for streaming, conditional requests, or byte ranges.
They resolve against `mediaBaseUrl` and never attach the API bearer token. A
conditional `304` response is returned as-is; other error statuses become
`AtlasError`. Like authenticated requests, these fetches refuse redirects, so
configure `mediaBaseUrl` at the final CDN or origin endpoint that answers
directly.

## Backups and restores

Backup wrappers cover the operator API while keeping the archive streamed:

```js
const created = await atlas.createBackup({ shallow: false });
const { backups } = await atlas.listBackups();

const archive = await atlas.downloadBackup(created.id);
// archive is a raw Response; stream archive.body or read it in memory.
const bytes = new Uint8Array(await archive.arrayBuffer());

const report = await atlas.uploadRestore(bytes);
const applied = await atlas.applyRestore(report.upload_id);
await atlas.deleteBackup(created.id);
```

`createBackup({ shallow })` writes a consistent tar bundle of the database
snapshot and media; `shallow: true` keeps originals only and leaves restored
images and animations without renditions until their re-render routes run.
`listBackups()` lists stored bundles newest first. `downloadBackup(id,
{ headers, signal })` returns the raw `Response` so large bundles do not have
to be buffered and callers can send conditional or byte-range headers.
`deleteBackup(id)` removes a stored bundle.

`uploadRestore(body)` streams an `application/x-tar` archive for validation
and changes nothing live; the returned `RestoreReport` carries `upload_id`,
counts, configuration differences, and warnings. `applyRestore(uploadId)` then
replaces the live database and media with the validated upload, returning the
applied counts and warnings. Backup and restore ids are opaque strings. The
client sets the bearer token and tar content type for every wrapper.

## Compatibility and versioning

| Client | Atlas `api` | Minimum Atlas |
| --- | ---: | --- |
| next (unreleased) | `5` | `0.1.0-alpha.6` |
| `0.2.x` | `2` | `0.1.0-alpha.5` |
| `0.1.x` | `1` | `0.1.0-alpha.4` |

The client exports `ATLAS_API`, `MIN_ATLAS_VERSION`, and `assertCompatible()`.
The compatibility check reads the `api` marker and minimum server version from
`/readyz`; readiness itself remains the caller's decision. Client versioning is
independent of the Atlas crate:

- Patch: implementation or bug fix.
- Minor: additive client methods or wrapped routes.
- Major: breaking client API changes or a new Atlas API compatibility marker.

An added Atlas route does not by itself require a client release. See
[CHANGELOG.md](./CHANGELOG.md) for the release history.

## Releasing

The package is linked to the Atlas repository in its JSR settings, so a release
is a tag. Bump `version` in both `package.json` and `jsr.json`, update
[CHANGELOG.md](./CHANGELOG.md), and tag the merged commit with that version,
for example `js-v0.2.1`:

```sh
jj git fetch --remote origin
jj tag set js-v0.2.1 -r master@origin
jj git push --tag js-v0.2.1
```

The `JSR` workflow publishes with `deno publish` using the workflow's GitHub
OIDC token. No publish secret is stored, and JSR records a provenance statement
for the version. Manual `deno publish` from a workstation still works, but it
authenticates through the browser and does not produce provenance.

## Package targets and license

The package supports Node.js 22 or newer and JSR-compatible runtimes, including
Deno. It has no runtime dependencies. Type declarations are generated from the
JSDoc source and published to JSR with the JavaScript entrypoints. npm registry
publication is not yet available; Node.js projects can use JSR's npm
compatibility through `npx jsr add`.

The files under `clients/js/` are MIT licensed. The rest of Atlas remains
GPL-3.0-only.
