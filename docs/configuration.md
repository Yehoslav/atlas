# Configuration

Every setting Atlas reads: where the values come from, the `atlas.toml`
file, and the environment variables that override it. For how to run a
deployed instance, see [`deployment.md`](deployment.md).

## Configuration

Atlas reads its settings from five places. In increasing order of precedence:

1. built-in defaults
2. an optional TOML file, named by `ATLAS_CONFIG`
3. the API-managed `settings.toml` inside the data directory
4. a local `.env` file
5. environment variables

A `.env` file is a convenience for development: copy `.env.example` to
`.env` and the settings stop having to be exported by hand. Its values only
fill in what the environment does not already provide, so a real environment
variable always wins over the file. Atlas looks for `.env` in the working
directory, or at the path in `ATLAS_ENV_FILE`; a missing file is not an error
and a malformed one is reported rather than half-read.

Non-secret deployment shape belongs in the TOML file, which is safe to commit
and share across sites. Secrets belong in the environment or in a `.env`
file, both of which are gitignored — never in the TOML, which is why
`ATLAS_API_TOKEN` is not a file setting and a config file that tries to set it
will be refused.

The API token is stored hashed in SQLite, not read from the environment on
every request. `ATLAS_API_TOKEN` is a *bootstrap* credential: on startup it
seeds a normal token row when no token is active, and a deployment can instead
start with no token at all and create the first one with `POST
/api/v1/tokens/bootstrap` from loopback or the container's private network.
After that, rotate credentials through the token API; changing the environment
variable has no effect while a stored token is active. The same environment
secret is stored only once: if it was later revoked or expired, restarting with
that value does not reactivate it. Recovery is a new environment value, not a
restart of the old one. This makes a bare container or a fresh data directory
deployable without an environment file.

Until the first token has ever been stored, bootstrap is unauthenticated from
loopback and, in a container, from its private network. The first caller
receives an operator-equivalent token. The local-only guard is best-effort: a
published
Docker port or userland proxy can make an outside caller appear as the bridge
gateway on that subnet. Do not publish the API port until a token exists. Set
`ATLAS_API_TOKEN` first, or let the intended consumer container bootstrap
before publishing anything. Atlas logs the token id and source address when
bootstrap succeeds.

The default posture is `ATLAS_API_EXPOSED=false`: API requests from a public
peer are refused, and a host install accepts only loopback. A container also
treats its own private container subnet as local, because a sibling consumer
container arrives from that network rather than from loopback. Set
`ATLAS_API_EXPOSED=true` when another host must reach the API; startup then
requires `ATLAS_API_TOKEN` of at least 32 characters and disables unauthenticated
bootstrap. That flag is an explicit acknowledgement of the larger trust
boundary, not an authentication mechanism by itself.

`PATCH /api/v1/settings` manages the mutable subset of that shape without
touching the operator's file. It writes the private, atomically replaced
`settings.toml` under the data directory and applies the result immediately;
the file is loaded on the next start as well. `GET /api/v1/settings` reports
the effective values, the fields the API owns, and any field the environment
overrides. A PATCH naming an environment-overridden field is refused with
`409 environment_override`, because the environment would keep winning.
`DELETE /api/v1/settings` removes the managed file and attempts to apply the
operator configuration; if that fails, the file is restored and the live
settings stay unchanged.
`listen_addr`, `data_dir`, `api_exposed`, `id_length`, `magick_bin`, the API
token, and the configuration paths remain startup-only and are not accepted by
the managed file. They are also preserved from the running process during a
settings reload, so editing them in `atlas.toml` takes effect only after a
restart.

The settings API is an operator-equivalent capability: the bearer token may
lower the disk-space floor, decompression guards, byte limits, timeouts, and
conversion concurrency. Treat it like filesystem access to the configuration.
A corrupt `settings.toml` makes startup fail and `GET`/`PATCH /api/v1/settings`
return `500`; `DELETE /api/v1/settings` or removing that file restores the
operator configuration.

API tokens are managed at `/api/v1/tokens`. A token secret is returned once and
only its SHA-256 hash is stored. `POST /api/v1/tokens` creates a replacement
while the current token keeps working; after the consumer is updated,
`DELETE /api/v1/tokens/{id}` revokes the old one. A token can have a name and an
optional lifetime in days; its `last_used_at` is recorded at five-minute
resolution.

The first token is created without an expiry and acts as the permanent anchor.
An expiring token is created only while a non-expiring active token remains,
and the last non-expiring token cannot be revoked while every other active
token expires. To rotate the anchor, create another token without
`expires_in_days` first and revoke the old one after the consumer switches.
This keeps the active set from silently reaching zero. Bootstrap also works
only before the first token has ever been stored, so an expiry does not reopen
it. A backup restore deliberately preserves the running instance's
token rows instead of the bundle's, so a restore cannot resurrect a credential
that was revoked after the backup was written.

Changing `conversion_concurrency` replaces the semaphore. Conversions already
in flight finish under the old limit, so total concurrency can briefly exceed
the new value.

```toml
# atlas.toml
listen_addr = "127.0.0.1:3000"
data_dir = "/var/lib/atlas"
# Only when another host must reach the API; it also requires ATLAS_API_TOKEN.
api_exposed = false

id_length = 18
variant_widths = [320, 640, 960, 1280]
rendition_formats = ["jpeg", "png", "webp", "avif", "jxl"]

max_image_bytes = 20971520
max_document_bytes = 52428800
max_video_bytes = 536870912
max_consumer_data_bytes = 65536
backup_upload_max_bytes = 4294967296
min_free_bytes = 1073741824
max_image_pixels = 40000000
max_image_dimension = 12000

magick_bin = "magick"
magick_timeout_secs = 45
image_processing_timeout_secs = 120
conversion_concurrency = 1

trash_retention_days = 30
```

Unknown keys are rejected so typos surface immediately.

Environment variables override the file, which is useful for per-host values:

| Variable | Default | Purpose |
| --- | --- | --- |
| `ATLAS_CONFIG` | unset | Path to a TOML configuration file |
| `ATLAS_ENV_FILE` | unset | Path to a `.env` file; defaults to `.env` in the working directory |
| `ATLAS_API_TOKEN` | unset | Bootstrap bearer token; seeds a stored token when none is active, and required when `ATLAS_API_EXPOSED=true` |
| `ATLAS_API_EXPOSED` | `false` | Accept API requests from another host; requires `ATLAS_API_TOKEN` and disables bootstrap |
| `ATLAS_LISTEN_ADDR` | `127.0.0.1:3000` | Bind address |
| `ATLAS_DATA_DIR` | `./data` | Private persistent state directory; keep it outside the public web root |
| `ATLAS_ID_LENGTH` | `18` | Asset ID length, 12–24 characters |
| `ATLAS_MAX_IMAGE_BYTES` | 20 MiB | Streaming image-upload limit |
| `ATLAS_MAX_DOCUMENT_BYTES` | 50 MiB | Streaming document-upload limit |
| `ATLAS_MAX_VIDEO_BYTES` | 512 MiB | Streaming limit for `video/mp4` and `video/webm`; stored untouched |
| `ATLAS_MAX_CONSUMER_DATA_BYTES` | 64 KiB | Cap on a consumer's opaque `data` |
| `ATLAS_BACKUP_UPLOAD_MAX_BYTES` | 4 GiB | Streaming limit for a restore bundle; must exceed the source instance's data size |
| `ATLAS_MIN_FREE_BYTES` | 1 GiB | Free space the data volume must keep before uploads are refused; `0` disables the check |
| `ATLAS_MAX_IMAGE_PIXELS` | 40,000,000 | Decoded image pixel limit |
| `ATLAS_MAX_IMAGE_DIMENSION` | 12,000 | Maximum image width or height |
| `ATLAS_VARIANT_WIDTHS` | `320,640,960,1280` | Fixed maximum-width profiles |
| `ATLAS_RENDITION_FORMATS` | `jpeg,png,webp,avif,jxl` | Subset of `jpeg`, `png`, `webp`, `avif`, `jxl` to generate; an empty list is an error |
| `ATLAS_MAGICK_BIN` | `magick` | ImageMagick executable |
| `ATLAS_MAGICK_TIMEOUT_SECS` | 45 | Per ImageMagick invocation limit |
| `ATLAS_IMAGE_PROCESSING_TIMEOUT_SECS` | 120 | Total processing limit per image |
| `ATLAS_CONVERSION_CONCURRENCY` | `1` | Concurrent image conversions (1–8) |
| `ATLAS_TRASH_RETENTION_DAYS` | 30 | Days a trashed asset and a finished re-render job are kept before purge |

Uploads are streamed to staging files; at most two uploads and the configured
number of conversions run concurrently. ImageMagick receives explicit
input/output formats and resource limits. Failed requests do not publish
partial assets. Before the body is read, an upload checks the data volume's
free space and is refused with `507 insufficient_storage` when it is below
`ATLAS_MIN_FREE_BYTES`; a re-render checks the same floor before converting,
since it also writes new files. The floor is fail-fast rather than a
reservation, so a disk that fills between the check and the write still
produces a clean error.
The check is a live `statvfs` reading, not a cached figure, and `GET
/api/v1/summary` reports the same numbers as `data_dir_free_bytes` and
`data_dir_total_bytes`, with the floor as `min_free_bytes` so a consumer can
show headroom. Startup warns below the floor but still starts, so a
restart onto a full disk can serve reads and be purged. On startup,
Atlas applies any pending schema migrations, runs `PRAGMA integrity_check` and
`PRAGMA foreign_key_check` (refusing to start if either reports a problem),
removes incomplete staging data, and returns any interrupted delete or restore
to the state its row records.

`ATLAS_RENDITION_FORMATS` selects the formats each upload and re-render
generates. The default is every format Atlas can write, so an existing
deployment is unchanged. Names are case-insensitive and duplicates collapse.
An empty list or an unknown name is a startup error. Startup also refuses a
configured format its ImageMagick cannot write, but it only requires *read*
support for the other accepted image upload formats: a WebP-only instance may
accept a JPEG XL or HEIC source without having their writers. A transparent
upload cannot be written as JPEG, so the configured set must include at least
one of `png`, `webp`, `avif` or `jxl`; a JPEG-only instance refuses a
transparent source with a clear error rather than flattening it. Narrowing the
set does not delete existing renditions: `POST /api/v1/images/{id}/renditions`
adds the configured formats an asset is missing, and a re-render writes the
configured set as a new generation.

Schema changes live in `migrations/` and run through `sqlx::migrate!`. See
[`migrations/README.md`](../migrations/README.md) for the SQLite `ALTER TABLE`
limits, the `ON DELETE CASCADE` hazard when rebuilding a table, and the
additive-migration policy Atlas follows.
