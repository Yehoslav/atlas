import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

import {
  AtlasClient,
  isUploadAccepted,
} from "../../src/index.js";

const root = fileURLToPath(new URL("../../../../", import.meta.url));
const token = "atlas-js-contract-secret";
const imageFixture = path.join(root, "tests/fixtures/reference.jpg");
const pngFixture = path.join(root, "assets/placeholder.png");
// Two-frame 4x4 GIFs, one per upload path so deduplication cannot turn the
// async upload into an immediate asset response.
const animationFixture = Buffer.from(
  "R0lGODlhBAAEAPAAAP8AAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQAAAAAACwAAAAABAAEAAACBISPCQUAIfkEAAAAAAAsAAAAAAQABACAAAD/AAAAAgSEjwkFADs=",
  "base64",
);
const animationFixture2 = Buffer.from(
  "R0lGODlhBgAEAPAAAACAAAAAACH/C05FVFNDQVBFMi4wAwEAAAAh+QQAAAAAACwAAAAABgAEAAACBISPqVcAIfkEAAAAAAAsAAAAAAYABACA//8AAAAAAgSEj6lXADs=",
  "base64",
);

/**
 * @returns {Promise<number>}
 */
async function freePort() {
  const server = net.createServer();
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("No TCP port assigned.");
  await new Promise((resolve, reject) =>
    server.close((error) => (error ? reject(error) : resolve(undefined))),
  );
  return address.port;
}

/**
 * Start an isolated local Atlas server and return its client.
 * @param {import("node:test").TestContext} context
 */
async function startAtlas(context) {
  const baseUrl = process.env.ATLAS_CLIENT_URL;
  if (baseUrl) {
    return new AtlasClient({
      baseUrl,
      token: process.env.ATLAS_CLIENT_TOKEN ?? token,
    });
  }

  const binary =
    process.env.ATLAS_CLIENT_BINARY ??
    path.join(root, "target/debug/atlas");
  const dataDir = await mkdtemp(path.join(os.tmpdir(), "atlas-js-contract-"));
  const port = await freePort();
  const child = spawn(binary, [], {
    cwd: root,
    env: {
      ...process.env,
      ATLAS_API_TOKEN: token,
      ATLAS_DATA_DIR: dataDir,
      ATLAS_LISTEN_ADDR: `127.0.0.1:${port}`,
      ATLAS_ENV_FILE: path.join(dataDir, "missing.env"),
    },
    stdio: ["ignore", "ignore", "pipe"],
  });
  let stderr = "";
  child.stderr.setEncoding("utf8").on("data", (chunk) => {
    stderr = `${stderr}${chunk}`.slice(-8000);
  });

  context.after(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      child.kill("SIGTERM");
      /** @type {NodeJS.Timeout | undefined} */
      let timeout;
      await Promise.race([
        once(child, "exit"),
        new Promise((resolve) => {
          timeout = setTimeout(resolve, 5000);
        }),
      ]);
      if (timeout) clearTimeout(timeout);
      if (child.exitCode === null && child.signalCode === null) {
        child.kill("SIGKILL");
        await once(child, "exit");
      }
    }
    await rm(dataDir, { recursive: true, force: true });
  });

  const origin = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`Atlas exited with ${child.exitCode}:\n${stderr}`);
    }
    try {
      const response = await fetch(`${origin}/healthz`);
      if (response.ok) {
        return new AtlasClient({ baseUrl: origin, token });
      }
    } catch {
      // The listener is not ready yet.
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`Atlas did not become healthy:\n${stderr}`);
}

/**
 * @param {AtlasClient} atlas
 * @param {string} jobId
 */
async function waitForUpload(atlas, jobId) {
  const deadline = Date.now() + 90_000;
  while (Date.now() < deadline) {
    const job = await atlas.uploadJob(jobId);
    if (job.state === "completed") return job;
    if (job.state === "failed") {
      throw new Error(`Async upload failed: ${JSON.stringify(job.error)}`);
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error("Timed out waiting for an async upload.");
}

/**
 * @param {AtlasClient} atlas
 * @param {string} jobId
 * @param {import("../../src/types.js").ConvertibleKind} [kind]
 */
async function waitForReRender(atlas, jobId, kind = "image") {
  const deadline = Date.now() + 90_000;
  while (Date.now() < deadline) {
    const job = await atlas.reRenderJob(jobId, { kind });
    if (job.state === "completed") return job;
    if (job.state === "failed") {
      throw new Error(`Re-render job failed: ${job.error}`);
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error("Timed out waiting for a re-render job.");
}

/**
 * @param {AtlasClient} atlas
 * @param {string} jobId
 * @param {import("../../src/types.js").ConvertibleKind} [kind]
 */
async function waitForPrune(atlas, jobId, kind = "image") {
  const deadline = Date.now() + 90_000;
  while (Date.now() < deadline) {
    const job = await atlas.pruneRenditionsJob(jobId, { kind });
    if (job.state === "completed") return job;
    if (job.state === "failed") throw new Error(`Prune job failed: ${job.error}`);
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error("Timed out waiting for a prune job.");
}

test("the JavaScript client matches the live Atlas HTTP contract", async (context) => {
  const atlas = await startAtlas(context);

  const health = await atlas.healthz();
  assert.equal(health.status, "ok");
  const ready = await atlas.ready();
  assert.equal(ready.ok, true);
  assert.equal(atlas.assertCompatible(ready), true);
  const formats = await atlas.formats();
  assert.ok(formats.images.formats.includes("image/jpeg"));
  assert.ok(Array.isArray(formats.animations.formats));
  const initialSummary = await atlas.summary();
  assert.ok(initialSummary.rendition_widths.length > 0);
  assert.equal(initialSummary.animations.count, 0);

  const jpeg = new Uint8Array(await readFile(imageFixture));
  const image = await atlas.upload(
    "image",
    new Blob([jpeg], { type: "image/jpeg" }),
    { filename: "contract image.jpg" },
  );
  assert.equal(image.kind, "image");
  assert.equal(image.deduplicated, undefined);

  const duplicate = await atlas.upload(
    "image",
    new Blob([jpeg], { type: "image/jpeg" }),
  );
  assert.equal(duplicate.id, image.id);
  assert.equal(duplicate.deduplicated, true);
  assert.equal((await atlas.get("image", image.id)).id, image.id);
  assert.equal(await atlas.find("image", "a".repeat(18)), null);
  assert.equal((await atlas.list("image", { limit: 10 })).total, 1);

  assert.ok(atlas.buildSrcset(image.renditions).includes(`/media/${image.id}/w`));
  const originalResponse = await atlas.fetchOriginal(image.id);
  assert.equal(originalResponse.status, 200);
  assert.equal(originalResponse.headers.get("content-type"), "image/jpeg");
  await originalResponse.arrayBuffer();
  const renditionResponse = await atlas.fetchMedia({
    id: image.id,
    width: 320,
    generation: image.generation,
  });
  assert.equal(renditionResponse.status, 200);
  await renditionResponse.arrayBuffer();
  const added = await atlas.renditions(image.id);
  assert.equal(added.id, image.id);
  assert.ok(added.renditions.length > 0);

  const states = await atlas.states([image.id, "a".repeat(18)]);
  assert.equal(states.assets.find((entry) => entry.id === image.id)?.state, "active");
  assert.equal(
    states.assets.find((entry) => entry.id === "a".repeat(18))?.state,
    "missing",
  );
  const hashes = await atlas.byHash([image.original.sha256]);
  assert.equal(hashes.hashes[0]?.matches[0]?.id, image.id);

  const animation = await atlas.upload(
    "animation",
    new Blob([animationFixture], { type: "image/gif" }),
    { filename: "contract animation.gif" },
  );
  assert.equal(animation.kind, "animation");
  assert.ok(animation.renditions.length > 0);
  assert.ok(animation.animation);
  assert.ok(animation.animation.posters.length > 0);
  assert.ok(
    atlas
      .buildSrcset(animation.animation.posters)
      .includes(`/media/${animation.id}/poster/w`),
  );
  assert.ok(
    atlas
      .posterUrl({
        id: animation.id,
        width: 320,
        generation: animation.generation,
      })
      .endsWith(
        `/media/${animation.id}/poster/w320?g=${animation.generation}`,
      ),
  );
  assert.equal((await atlas.get("animation", animation.id)).kind, "animation");
  assert.equal(
    (await atlas.list("animation", { limit: 10 })).assets[0]?.id,
    animation.id,
  );
  const posterResponse = await atlas.fetchPoster({
    id: animation.id,
    width: 320,
    generation: animation.generation,
  });
  assert.equal(posterResponse.status, 200);
  assert.match(posterResponse.headers.get("content-type") ?? "", /image\//);
  await posterResponse.arrayBuffer();
  const animationRefresh = await atlas.renditions(animation.id, {
    kind: "animation",
  });
  assert.equal(animationRefresh.id, animation.id);
  assert.ok(animationRefresh.animation);
  const hashesForAnimation = await atlas.byHash(
    [animation.original.sha256],
    { kind: "animation" },
  );
  assert.equal(hashesForAnimation.hashes[0]?.matches[0]?.id, animation.id);

  const acceptedAnimation = await atlas.uploadAsync(
    "animation",
    new Blob([animationFixture2], { type: "image/gif" }),
    { filename: "async-animation.gif" },
  );
  assert.equal(isUploadAccepted(acceptedAnimation), true);
  if (!isUploadAccepted(acceptedAnimation)) {
    throw new Error("Expected an async animation upload handle.");
  }
  const animationUploadJob = await waitForUpload(
    atlas,
    acceptedAnimation.job_id,
  );
  assert.equal(animationUploadJob.state, "completed");
  assert.equal(animationUploadJob.asset?.kind, "animation");
  assert.ok(animationUploadJob.asset?.animation?.posters.length);

  const animationNextGeneration = animation.generation + 1;
  const animationRendered = await atlas.reRender({
    kind: "animation",
    ids: [{ id: animation.id, expectGeneration: animationNextGeneration }],
  });
  assert.equal(animationRendered.re_encoded[0]?.id, animation.id);
  assert.equal(
    animationRendered.re_encoded[0]?.generation,
    animationNextGeneration,
  );
  const asyncAnimationRender = await atlas.reRenderAsync({
    kind: "animation",
    ids: [{ id: animation.id, expectGeneration: animationNextGeneration + 1 }],
  });
  assert.equal(asyncAnimationRender.next, null);
  const animationRenderJob = await waitForReRender(
    atlas,
    asyncAnimationRender.job_id,
    "animation",
  );
  assert.equal(animationRenderJob.progress.re_encoded, 1);

  /** @type {import("../../src/types.js").PruneOptions} */
  const animationPrune = {
    kind: "animation",
    ids: [animation.id],
    generations: [animation.generation],
  };
  const animationDryRun = await atlas.pruneRenditionsDryRun(animationPrune);
  assert.equal(animationDryRun.results[0]?.outcome, "would_prune");
  const animationPruneStarted = await atlas.pruneRenditions(animationPrune);
  const animationPruneJob = await waitForPrune(
    atlas,
    animationPruneStarted.job_id,
    "animation",
  );
  assert.equal(animationPruneJob.results[0]?.outcome, "pruned");

  const renamed = await atlas.rename("image", image.id, "renamed.jpg");
  assert.equal(renamed.original.filename, "renamed.jpg");
  const annotated = await atlas.setData("image", image.id, "opaque consumer data");
  assert.equal(annotated.data, "opaque consumer data");
  const pinned = await atlas.pin("image", image.id, true);
  assert.equal(pinned.pinned, true);
  assert.equal((await atlas.actions("image", "unpin", [image.id])).results[0]?.status, "unpinned");

  const png = new Uint8Array(await readFile(pngFixture));
  const accepted = await atlas.uploadAsync(
    "image",
    new Blob([png], { type: "image/png" }),
    { filename: "async.png" },
  );
  assert.equal(isUploadAccepted(accepted), true);
  if (!isUploadAccepted(accepted)) throw new Error("Expected an async job handle.");
  const uploadJob = await waitForUpload(atlas, accepted.job_id);
  assert.equal(uploadJob.state, "completed");
  assert.equal(uploadJob.kind, "upload");
  assert.equal(uploadJob.asset?.kind, "image");
  const jobSummary = await atlas.job(uploadJob.job_id);
  assert.equal(jobSummary.kind, "upload");
  assert.equal(jobSummary.state, "completed");
  const listedJobs = await atlas.listJobs({ kind: "upload", limit: 10 });
  assert.ok(listedJobs.jobs.some((entry) => entry.job_id === uploadJob.job_id));

  const newGeneration = image.generation + 1;
  const rendered = await atlas.reRender({
    ids: [{ id: image.id, expectGeneration: newGeneration }],
  });
  assert.equal(rendered.re_encoded[0]?.id, image.id);
  assert.equal(rendered.re_encoded[0]?.generation, newGeneration);

  const asyncRender = await atlas.reRenderAsync({
    ids: [{ id: image.id, expectGeneration: newGeneration + 1 }],
  });
  assert.equal(asyncRender.next, null);
  const renderJob = await waitForReRender(atlas, asyncRender.job_id);
  assert.equal(renderJob.progress.re_encoded, 1);

  const prune = { ids: [image.id], generations: [image.generation] };
  const dryRun = await atlas.pruneRenditionsDryRun(prune);
  assert.equal(dryRun.results[0]?.outcome, "would_prune");
  const pruneStarted = await atlas.pruneRenditions(prune);
  const pruneJob = await waitForPrune(atlas, pruneStarted.job_id);
  assert.equal(pruneJob.results[0]?.outcome, "pruned");
  assert.equal(pruneJob.results[0]?.files, dryRun.results[0]?.files);
  const pruned = await fetch(
    atlas.mediaUrl({ id: image.id, width: 320, generation: image.generation }),
  );
  assert.equal(pruned.status, 410);
  const gone = await pruned.json();
  assert.equal(gone.error.code, "generation_pruned");
  assert.equal(gone.error.details.current_generation, newGeneration + 1);

  const document = await atlas.upload(
    "document",
    new Blob([png], { type: "image/png" }),
    { filename: "stored untouched.png" },
  );
  assert.equal(document.kind, "document");
  assert.equal((await atlas.actions("document", "pin", [document.id])).results[0]?.status, "pinned");
  assert.equal((await atlas.actions("animation", "pin", [animation.id])).results[0]?.status, "pinned");
  await atlas.delete("image", image.id);
  assert.ok((await atlas.trash()).assets.some((entry) => entry.id === image.id && entry.kind === "image"));
  await atlas.restore("image", image.id);
  assert.equal((await atlas.get("image", image.id)).state, "active");
  await atlas.delete("document", document.id);
  await atlas.restore("document", document.id);
  await atlas.delete("animation", animation.id);
  assert.ok((await atlas.trash()).assets.some((entry) => entry.id === animation.id && entry.kind === "animation"));
  await atlas.restore("animation", animation.id);
  assert.equal((await atlas.get("animation", animation.id)).state, "active");

  const settings = await atlas.settings();
  assert.ok(Array.isArray(settings.settings.variant_widths));
  assert.equal(typeof settings.settings.max_animation_frames, "number");
  assert.equal(typeof settings.settings.max_animation_pixels, "number");
  assert.equal(
    typeof settings.settings.animation_processing_timeout_secs,
    "number",
  );
  assert.deepEqual((await atlas.updateSettings({})).settings, settings.settings);
  assert.ok(Array.isArray((await atlas.deleteSettings()).managed));

  const createdToken = await atlas.createToken({
    name: "contract",
    expiresInDays: 1,
  });
  assert.ok(createdToken.token.length > 0);
  assert.ok(createdToken.expires_at !== null);
  const tokens = await atlas.listTokens();
  assert.ok(
    tokens.tokens.some(
      (entry) => entry.id === createdToken.id && entry.active,
    ),
  );
  await atlas.revokeToken(createdToken.id);
  const revoked = await atlas.listTokens();
  assert.equal(
    revoked.tokens.find((entry) => entry.id === createdToken.id)?.active,
    false,
  );

  const contract = await atlas.openapi();
  const paths = /** @type {Record<string, Record<string, unknown>>} */ (
    contract.paths
  );
  for (const [route, method] of [
    ["/healthz", "get"],
    ["/api/v1/openapi.json", "get"],
    ["/readyz", "get"],
    ["/api/v1/summary", "get"],
    ["/api/v1/formats", "get"],
    ["/api/v1/images", "get"],
    ["/api/v1/documents", "get"],
    ["/api/v1/animations", "get"],
    ["/api/v1/{kind}/{id}", "get"],
    ["/api/v1/{kind}/{id}", "delete"],
    ["/api/v1/images", "post"],
    ["/api/v1/documents", "post"],
    ["/api/v1/animations", "post"],
    ["/api/v1/uploads/{job_id}", "get"],
    ["/api/v1/jobs", "get"],
    ["/api/v1/jobs/{job_id}", "get"],
    ["/api/v1/jobs/{job_id}/cancel", "post"],
    ["/api/v1/images/{id}/renditions", "post"],
    ["/api/v1/animations/{id}/renditions", "post"],
    ["/api/v1/images/re-render", "post"],
    ["/api/v1/images/re-render/{job_id}", "get"],
    ["/api/v1/animations/re-render", "post"],
    ["/api/v1/animations/re-render/{job_id}", "get"],
    ["/api/v1/images/prune-renditions", "post"],
    ["/api/v1/images/prune-renditions/{job_id}", "get"],
    ["/api/v1/animations/prune-renditions", "post"],
    ["/api/v1/animations/prune-renditions/{job_id}", "get"],
    ["/media/{id}/original", "get"],
    ["/media/{id}/{rendition}", "get"],
    ["/media/{id}/poster/{rendition}", "get"],
    ["/api/v1/assets/state", "post"],
    ["/api/v1/assets/by-hash", "post"],
    ["/api/v1/{kind}/actions", "post"],
    ["/api/v1/{kind}/{id}/restore", "post"],
    ["/api/v1/{kind}/{id}/pin", "put"],
    ["/api/v1/{kind}/{id}/filename", "put"],
    ["/api/v1/{kind}/{id}/data", "put"],
    ["/api/v1/trash", "get"],
    ["/api/v1/backups", "post"],
    ["/api/v1/backups", "get"],
    ["/api/v1/backups/{id}/archive", "get"],
    ["/api/v1/backups/{id}", "delete"],
    ["/api/v1/backups/restore", "post"],
    ["/api/v1/backups/restore/{upload_id}/apply", "post"],
    ["/api/v1/settings", "get"],
    ["/api/v1/settings", "patch"],
    ["/api/v1/settings", "delete"],
    ["/api/v1/tokens", "post"],
    ["/api/v1/tokens", "get"],
    ["/api/v1/tokens/{id}", "delete"],
  ]) {
    assert.ok(paths[route]?.[method], `OpenAPI is missing ${method.toUpperCase()} ${route}`);
  }

  const backup = await atlas.createBackup();
  assert.equal(backup.manifest.format_version, 1);
  assert.equal(backup.manifest.shallow, false);
  assert.ok(backup.bytes > 0);
  const shallowBackup = await atlas.createBackup({ shallow: true });
  assert.equal(shallowBackup.manifest.shallow, true);
  assert.equal(shallowBackup.manifest.counts.renditions, 0);
  const listedBackups = await atlas.listBackups();
  assert.ok(
    listedBackups.backups.some(
      (entry) => entry.id === backup.id && entry.bytes === backup.bytes,
    ),
  );
  assert.ok(
    listedBackups.backups.some((entry) => entry.id === shallowBackup.id),
  );
  await atlas.deleteBackup(shallowBackup.id);
  const archiveResponse = await atlas.downloadBackup(backup.id);
  assert.equal(archiveResponse.status, 200);
  assert.match(
    archiveResponse.headers.get("content-type") ?? "",
    /application\/x-tar/,
  );
  const archiveBytes = new Uint8Array(await archiveResponse.arrayBuffer());
  assert.equal(archiveBytes.byteLength, backup.bytes);
  const restoreReport = await atlas.uploadRestore(archiveBytes);
  assert.ok(restoreReport.upload_id.length > 0);
  assert.deepEqual(restoreReport.counts, backup.manifest.counts);
  assert.equal(
    restoreReport.database_sha256,
    backup.manifest.database_sha256,
  );
  const appliedRestore = await atlas.applyRestore(restoreReport.upload_id);
  assert.equal(appliedRestore.upload_id, restoreReport.upload_id);
  assert.deepEqual(appliedRestore.counts, restoreReport.counts);
  await atlas.deleteBackup(backup.id);
});
