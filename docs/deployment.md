# Deploying Atlas

How to run Atlas on a real host: the systemd and container paths, the reverse
proxy, upgrades, and backing up the two halves that are useless separately.

## Deploying Atlas

Production targets ordinary Linux hosts, not specifically NixOS. Atlas is one
process next to the site it serves, behind that site's reverse proxy, with a
private directory of its own.

There are two ways to deploy it: a systemd unit on a host, or a container
image. Both need the same three things — the binary, an ImageMagick with the
codecs, and a private data directory. The token is no longer required before
the first start: it is hashed in SQLite and can be created through the API.
An environment file is still the right place for a bootstrap token and for the
explicit exposure decision when another host reaches the API.

### What a host needs

- **The binary.** `cargo build --release` produces `target/release/atlas`. It
  links SQLite statically, so there is no SQLite library to install.
- **ImageMagick with the codecs.** Atlas reads and writes JPEG, PNG, WebP,
  AVIF, JPEG XL and HEIC, and converts colour profiles through LCMS. It
  refuses to start without them, which is the right refusal: a build without
  them fails on somebody's first upload, or on a phone photograph, long
  after the cause. Check a host before installing:

  ```sh
  bash scripts/check-magick-codecs.sh
  ```

  This is the check the development shell makes as it opens, and the one the
  container image makes as it builds. It names the codec that is missing
  instead of leaving it to be discovered later.

  Getting those codecs is the awkward part of a host install, and it is worth
  saying plainly: **Debian and Ubuntu do not ship an ImageMagick that can
  write JPEG XL.** Debian bookworm's is 6.9.11 from 2021 with no JPEG XL
  coder at all, and Debian trixie's 7.1.1 has AVIF and HEIC as read-only. A
  host install therefore means either building ImageMagick from source with
  `--with-jxl` and `--with-heic`, or taking the ImageMagick from Nixpkgs,
  which is the same build the development environment and the container image
  use. The container image is the easier of the two on a small host.
- **A private data directory**, mode `0700`, owned by the service account.
  Atlas refuses to start against a non-empty directory that group or other
  users can reach.

### The environment file

The environment file is optional on a local deployment. Put the bootstrap token
in a file rather than in a unit file or on a command line where it would show
up in `ps`; `contrib/atlas.env.example` is a starting point:

```sh
useradd --system --user-group --home-dir /var/lib/atlas \
    --no-create-home --shell /usr/sbin/nologin atlas
install -d -o atlas -g atlas -m 0750 /etc/atlas
install -o atlas -g atlas -m 0600 contrib/atlas.env.example /etc/atlas/atlas.env
$EDITOR /etc/atlas/atlas.env
```

```ini
ATLAS_API_TOKEN=the-long-random-string-openssl-rand-hex-32-gives
ATLAS_LISTEN_ADDR=127.0.0.1:3000
ATLAS_DATA_DIR=/var/lib/atlas
ATLAS_VARIANT_WIDTHS=320,640,960,1280
```

`ATLAS_API_TOKEN` is a bootstrap credential. On first start it seeds a normal
hashed token; the token then lives in SQLite and is managed at
`/api/v1/tokens`. Changing the variable later does not add a permanent shadow
credential while another token is active. The same secret is only seeded once:
if it was revoked or expired, restarting does not revive it; recover with a new
environment value. To start with no token at all on a
host install or a host-networked container, omit the variable and create the
first one from loopback:

```sh
curl -sS -X POST http://127.0.0.1:3000/api/v1/tokens/bootstrap
```

The secret in the response is shown once. Store it in the consumer's own
environment, then rotate it through the API when needed. The token authorises
every write and every metadata read, and it never reaches a browser: the
consuming application keeps it on its own server.

> **Bootstrap is an unauthenticated window.** Until the first token has ever
> been stored, the first caller that reaches `/api/v1/tokens/bootstrap`
> receives an operator-equivalent token: it can create more tokens, upload,
> delete, download backups and change settings. The intended consumer then
> fails, which is a useful alarm but not a prevention.
>
> The local-only guard is best-effort, not a boundary. Bootstrap is allowed
> from loopback and, inside a container, from the container's own subnet. A
> published Docker port or a userland proxy can make an outside caller appear
> as the bridge gateway on that subnet. **Do not publish the API port, even to
> a loopback-looking host interface, until a token exists.** Set
> `ATLAS_API_TOKEN` first, or let the intended consumer container bootstrap at
> `http://atlas:3000` on the private Docker network before publishing anything.
> Atlas logs the new token id and source address when bootstrap succeeds, so an
> unexpected creation is visible in the service log.

`ATLAS_API_EXPOSED` defaults to `false`. In that mode a host install accepts API
requests only from loopback, and a container also accepts its private container
network so a port published on the same host works. If the API is reachable
from another machine, set `ATLAS_API_EXPOSED=true` and a token of at least 32
characters. Startup refuses the flag without a token, and unauthenticated
bootstrap is disabled. The flag documents a larger trust boundary; it does not
replace TLS, a firewall or a token.

The widths belong in this file *before the first upload* — an asset keeps the
widths it was uploaded with, and
`POST /api/v1/images/{id}/renditions` adds the ones that are missing, so a
wrong setting is repairable but not free.

The other settings are described under [Configuration](configuration.md). A
TOML file is the better place for the non-secret shape of a deployment; the
environment file is the better place for the bootstrap token and the exposure
decision.

### The systemd unit

`contrib/atlas.service` runs the service as its own account, in the
foreground, with the environment file and the data directory handled:

```sh
install -m 0755 target/release/atlas /usr/local/bin/atlas
install -m 0644 contrib/atlas.service /etc/systemd/system/atlas.service
systemctl daemon-reload
systemctl enable --now atlas
```

The unit's `StateDirectory=atlas` creates `/var/lib/atlas` as the service
account owns it, with mode `0700`, before the first start. Nothing else has to
create it and nothing else has to remember to make it private — which is the
detail that is easy to get wrong and that Atlas refuses to start without.

### The container image

The `Dockerfile` builds the service and an ImageMagick that has the codecs.
Build it where there are cores and memory — a CI runner, a laptop, anything
bigger than the server it is going to run on.

The repository's Actions workflow builds and smoke-tests the image on every
change. After the PR that updates `Cargo.toml` is merged, tag that merged
commit to publish it to GitHub Container Registry. Use the SemVer version
from `Cargo.toml` verbatim, including its pre-release label; the workflow
checks that the tag matches. For the current `0.1.0-alpha.4` crate version:

```sh
jj git fetch --remote origin
jj tag set 0.1.0-alpha.4 -r master@origin
jj git push --tag 0.1.0-alpha.4
```

The server pulls the versioned image rather than compiling the Rust tree:

```sh
docker pull ghcr.io/yehoslav/atlas:0.1.0-alpha.4
```

The floating `latest` image tag is updated only by stable SemVer tags; an
alpha release never becomes `latest`.

The first published GHCR package may be private by default. To let the server
pull without credentials, open the package's **Package settings** on GitHub and
change its visibility to public. Otherwise, configure a read-only GitHub
token with `read:packages` and log in to `ghcr.io` on the server.

Pull a *version*, never a floating tag: a floating tag changes the bytes under
a running service, which is the same mistake as a mutable URL. A server with
no registry to talk to can carry the image as a file instead:

```sh
docker save ghcr.io/yehoslav/atlas:0.1.0-alpha.4 | gzip > atlas-0.1.0-alpha.4.tar.gz
# on the server
gunzip -c atlas-0.1.0-alpha.4.tar.gz | docker load
```

A fresh container needs no environment file. Start it **without publishing the
API port**, so bootstrap cannot be reached from outside its network:

```sh
sudo docker run --detach --name atlas \
    --volume atlas-data:/var/lib/atlas \
    ghcr.io/yehoslav/atlas:0.1.0-alpha.4
```

When Atlas and the consumer share a user-defined Docker network, add
`--network <network>` to the run command; the consumer can then create the
first token at the container name:

```sh
curl -sS -X POST http://atlas:3000/api/v1/tokens/bootstrap
```

Otherwise run the request inside the container, where the source is true
loopback:

```sh
docker exec atlas wget -qO- --post-data='{}' \
  http://127.0.0.1:3000/api/v1/tokens/bootstrap
```

After the token exists, recreate the container with the port published to host
loopback (`--publish 127.0.0.1:3000:3000`), or leave the API unpublished and
point a proxy container at `atlas:3000`. The data volume carries the token
across the recreate.

Keep the returned secret in the consumer. If you prefer to supply a bootstrap
token instead, copy `contrib/atlas.container.env.example` to
`/etc/atlas/atlas.container.env`, set the token, make the file readable only by
root, and add `--env-file /etc/atlas/atlas.container.env` to the run command.
The same file is where `ATLAS_API_EXPOSED=true` belongs when another host must
reach the API; the container's own private subnet is otherwise treated as local,
which is how a sibling consumer container reaches Atlas.

Two details worth knowing. A **named volume** inherits its ownership from the
image, so the service account can write to it; a **bind mount** takes the host
directory's ownership instead, and the service account is uid 100 and gid 101,
so the host directory has to be given to it (`chown 100:101`) or every upload
fails with a permission error. And the port is published to the host's
loopback on purpose: the media is meant to be public, but through the site's
own proxy, not through a port the whole internet can reach. Publishing it on
`0.0.0.0` without `ATLAS_API_EXPOSED=true` is refused for API requests from a
public peer, but the proxy still must not expose `/api/v1/`.

### The reverse proxy

Atlas expects the site's HTTPS proxy in front of it. The proxy routes
`/media/` publicly; the consuming application's backend calls the API on the
host's loopback directly, so the API and token never reach the browser:

```nginx
location /media/ {
    proxy_pass http://127.0.0.1:3000;
    proxy_set_header Host $host;
}

```

Proxy path matching must be case-preserving: asset IDs are lowercase, and a
proxy that folds case turns a valid ID into a `404`.

The proxy routes `/media/` and nothing else. `/api/v1/…`, `/healthz` and
`/readyz` stay on the host's loopback, where the consuming backend and the
deploy gate reach them directly; a catch-all `location /` that forwards
everything to Atlas would publish them along with the media. Atlas's local-only
guard refuses a public peer, but a proxy on the same host arrives from
loopback, so the guard cannot tell that `/api/v1/` was proxied. The proxy rule
is the boundary there; `ATLAS_API_EXPOSED=true` is for a deployment that
deliberately accepts another machine's connection, and it still needs the token.

### If Atlas runs on another host

Atlas cannot see the host's firewall, the proxy's route table, or whether a
container port is published beyond loopback. Its local-only guard is a
best-effort default, not a substitute for the deployment's own boundary. When
the consumer and Atlas are on different machines:

- Set `ATLAS_API_EXPOSED=true` and keep `ATLAS_API_TOKEN` (at least 32
  characters; `openssl rand -hex 32` is the shape) in a private environment
  file. Startup refuses the flag without it, and bootstrap is disabled.
- Terminate TLS at a proxy with a valid certificate and do not send the token
  over plain HTTP, even on a private network. Prefer a firewall allowlist for
  the consumer's address, and mTLS or a private overlay network if the two
  hosts do not share a trusted switch.
- If the proxy can reach `/api/v1/`, it must also enforce the allowlist and a
  request-rate/size limit there. A proxy on the same host connects from
  loopback, so Atlas cannot distinguish it from the local consumer; the proxy
  route is the boundary.
- Keep the token only in the consumer's server-side secret store. Rotate on a
  schedule with `POST /api/v1/tokens`, switch the consumer, then revoke the old
  id. When replacing the first permanent token, create the replacement without
  `expires_in_days` first; after that new anchor is active, shorter-lived
  credentials are allowed. The first token is permanent by design, and an
  expiring token requires a non-expiring active token to remain, so the
  instance cannot age itself into zero active credentials. Watch
  `last_used_at` for an old token that is still in use.
- Monitor repeated `401` and `403` responses, and keep the data directory and
  backup archives private. The archive holds token hashes and usage metadata
  even though a secret cannot be recovered from it.
- Set `ATLAS_API_EXPOSED=false` again if the remote consumer is retired; the
  setting is the record that the larger boundary was deliberate.

Atlas implements token hashing, revocation, expiry and the local-only guard,
but not TLS, rate limiting, account lockout or network policy. Those belong to
the reverse proxy and the host.

### The health check

`GET /healthz` answers `{"status":"ok"}` once the service is up. It is worth
more than a liveness ping, because the service only starts serving after it
has applied the schema migrations and run `PRAGMA integrity_check` and
`PRAGMA foreign_key_check` — a database that fails either of those stops the
service from starting at all, with the reason in the log. A `200` from
`/healthz` therefore means the database was sound at startup, not merely that a
process answers.

A deploy gate should read `GET /readyz` instead. It answers `503` when the
database stops answering after startup, and its body carries `version`, the
`api` compatibility number, the rendition widths and formats, and whether the
volume has room for writes. `/healthz` stays a pure liveness answer so a
locked database does not become a restart loop; `/readyz` is what a consumer
should refuse to roll forward on.

`/readyz` is unauthenticated on purpose: a deploy gate should not need the API
token, and the payload is contract data — version, `api`, the configured
widths and formats, free space — not content. It is still not public, and
Atlas ships no proxy rule that enforces that; keeping it on the loopback is
the operator's job. If the gate runs on another host, add one deliberate route
to it, restricted to that host, rather than publishing the port:

```nginx
location = /readyz {
    allow 10.0.0.0/8;
    deny all;
    proxy_pass http://127.0.0.1:3000;
}
```

### Upgrading

The schema migrations run at startup, so stop the old process before replacing
the binary or image.

For a container deployment, bump the version in `Cargo.toml`, push that exact
SemVer tag (for example, `0.1.0-alpha.4`), then pull and
replace the container. Removing the container does not remove its named data
volume:

```sh
sudo docker pull ghcr.io/yehoslav/atlas:X.Y.Z-alpha.N
sudo docker stop atlas
sudo docker rm atlas
sudo docker run --detach --name atlas \
    --publish 127.0.0.1:3000:3000 \
    --volume atlas-data:/var/lib/atlas \
    ghcr.io/yehoslav/atlas:X.Y.Z-alpha.N
sudo docker logs atlas
```

Add `--env-file /etc/atlas/atlas.container.env` only if that file holds the
bootstrap token or `ATLAS_API_EXPOSED=true` for this deployment.

For a systemd deployment:

```sh
systemctl stop atlas
install -m 0755 target/release/atlas /usr/local/bin/atlas
systemctl start atlas
journalctl -u atlas
```

For either deployment, finish with `curl -s localhost:3000/healthz`, which
should answer `{"status":"ok"}`.

The migrations are additive and guarded, so the failure mode is that the
service does not start and the log says why. A failed migration rolls back
that migration; earlier successfully applied migrations remain recorded. The
service refuses to serve rather than serving from a half-migrated database.
Fix the cause in the log and start the new version again. Nothing else is
needed around a successful upgrade: the files are unchanged, the URLs that were
handed out keep working, and the assets are the same assets.

The upgrade that introduces [generations](api.md#generations) changes what a
consumer is given, though not what it already has. Every asset reads as
generation 1 and its existing URLs keep their bytes, but the rendition URLs in
responses now carry `?g=1`, and the bare `/media/{id}/w{width}` is cached for
an hour instead of a year. A consumer should re-read its srcsets after the
upgrade and store the `?g=` URLs. Until it does, there is one trap: a browser
or CDN that cached a bare URL before the upgrade holds it under the old
year-long `immutable` policy, so after a re-encode it keeps serving the bad
encoding until that copy expires — the very thing the re-encode exists to fix.
Switch the consumer to the URLs the re-encode answers with, or purge those
bare URLs from the CDN.

The upgrade that introduces the free-space floor changes what a write does on a
filling volume. `ATLAS_MIN_FREE_BYTES` defaults to 1 GiB, so an upload — and a
re-render, which writes new rendition files — is refused with `507
insufficient_storage` before anything is written when the data volume has less
free space than that. Reads, deletes, restores and purges keep working below
the floor, and the service still starts, logging a warning, so a restart onto a
full disk can be diagnosed and cleaned up. Lower `ATLAS_MIN_FREE_BYTES`, or set
it to `0` to disable the check, and restart. `GET /api/v1/summary` reports the
live free and total bytes and the floor itself, so the number the check uses is
visible before an upload is refused.

## Backup and restore

Metadata and files are useless separately: a restore that pairs a database with
a different set of `assets/` directories makes every asset undeliverable. Back
both up, and drill the restore.

### Through the API

The API is the primary path. It writes the same two halves into one bundle and
verifies the pair before answering, so an operator interface does not need host
shell access:

```sh
TOKEN=...                       # ATLAS_API_TOKEN
ATLAS=http://127.0.0.1:3000

# Create a bundle; the response carries its id, size and manifest.
curl -sS -X POST -H "Authorization: Bearer $TOKEN" \
  "$ATLAS/api/v1/backups" | tee /tmp/backup.json

ID=$(python3 -c 'import json,sys; print(json.load(open("/tmp/backup.json"))["id"])')

# Download it off the host. The archive is token-gated.
curl -sS -H "Authorization: Bearer $TOKEN" \
  "$ATLAS/api/v1/backups/$ID/archive" \
  -o "atlas-backup-$(date -u +%Y%m%dT%H%M%SZ).tar"

# List and, eventually, delete old bundles; there is no automatic retention.
curl -sS -H "Authorization: Bearer $TOKEN" "$ATLAS/api/v1/backups"
curl -sS -X DELETE -H "Authorization: Bearer $TOKEN" "$ATLAS/api/v1/backups/$ID"
```

To restore, upload the archive, read the validation report, and apply it:

```sh
curl -sS -X POST -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/x-tar' \
  --data-binary @atlas-backup-20260101T000000Z.tar \
  "$ATLAS/api/v1/backups/restore" | tee /tmp/restore.json

UPLOAD=$(python3 -c 'import json; print(json.load(open("/tmp/restore.json"))["upload_id"])')

# This replaces the database and both media directories. Read the report first.
curl -sS -X POST -H "Authorization: Bearer $TOKEN" \
  "$ATLAS/api/v1/backups/restore/$UPLOAD/apply"
```

Credentials are instance-local: the apply preserves the running instance's
token rows instead of the bundle's, so restoring an old snapshot cannot
resurrect a token that was revoked after the backup was written. Treat the
archive itself as sensitive anyway; it contains token hashes, names and usage
timestamps even though it does not contain usable secrets.

`ATLAS_BACKUP_UPLOAD_MAX_BYTES` must exceed the source instance's data
directory; raise it before uploading a large bundle. Validation refuses an
archive with an unexpected member, a link or device, a path traversal, a
truncated body, a database that fails its integrity checks, a newer schema, or
a database naming asset directories the archive lacks.

**API restore drill.** The drill is the same idea as the manual one, without
stopping the service:

1. Create a bundle and download it.
2. Upload it to `POST /api/v1/backups/restore`; confirm the report counts and
   read the warning about newer data.
3. Apply it and confirm `GET /healthz` stays `ok`.
4. `GET /api/v1/images/{id}` for a known asset returns its metadata.
5. `GET /media/{id}/original` returns `200` with the expected length, not a
   placeholder.

### The manual runbook

This is the last resort, for the case where the API will not start — which is
exactly when a restore is needed. It assumes host shell access and the same
discipline as the API path: snapshot the database first, verify it, then copy
the files.

**Snapshot the database with `VACUUM INTO`, never `cp`.** Atlas runs SQLite in
WAL mode, where committed transactions may still live in `atlas.sqlite3-wal`.
Copying `atlas.sqlite3` on its own captures neither the WAL nor a consistent
cut, and the result may be a database that opens fine and is missing rows.
`VACUUM INTO` takes a read lock, writes a single consistent file, and compacts
it as a side effect:

```sh
sqlite3 "$ATLAS_DATA_DIR/atlas.sqlite3" \
  "VACUUM INTO '/backup/atlas-$(date -u +%Y%m%dT%H%M%SZ).sqlite3'"
```

**SQLite does not `fsync` the `VACUUM INTO` output.** A crash or a full disk
during the write can leave a short file that still opens. A backup job that
assumes success is a backup that does not exist, so verify each snapshot:

```sh
sqlite3 /backup/atlas-20260101T000000Z.sqlite3 'PRAGMA integrity_check;'
sqlite3 /backup/atlas-20260101T000000Z.sqlite3 \
  'SELECT COUNT(*) FROM assets; SELECT COUNT(*) FROM renditions;
   SELECT COUNT(*) FROM superseded_renditions;'
```

`PRAGMA quick_check` is enough to catch a truncated file; `integrity_check` is
the stricter version. Keep the output, and compare the counts with the live
database (`SELECT COUNT(*) FROM assets`) at a quiet moment.

**Then copy the files.** A file copy only has to be internally consistent, so
`snapshot`, `rsync -a`, or `tar` are all fine:

```sh
rsync -a --delete "$ATLAS_DATA_DIR/assets/" /backup/assets/
rsync -a --delete "$ATLAS_DATA_DIR/trash/"  /backup/trash/
```

Snapshot the database *first*: the file copy taken afterwards may contain an
asset the database does not know about (harmless — startup recovery removes
unindexed directories) rather than missing one (broken delivery until the next
upload). Note that files copied while Atlas is running can be mid-upload; the
staging directory is never published, so ignore it and let startup recovery
clear it. The `uploads` directory holds the originals of async uploads still
waiting to convert; back it up with the database if those uploads should
survive a restore, since a restored job without its original fails instead
of converting.

**Restore drill.** Stop Atlas, restore both halves, start it, and check:

1. `GET /healthz` returns `ok` — this already proves the migrations applied and
   both `PRAGMA` checks passed.
2. `GET /api/v1/images/{id}` for a known asset returns its metadata.
3. `GET /media/{id}/original` returns `200` with the expected length, not a
   placeholder.

A restore drill that has not fetched an actual file has not tested the thing
that matters.
