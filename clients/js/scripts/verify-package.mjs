import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const packageRoot = fileURLToPath(new URL("../", import.meta.url));

/**
 * @param {string} command
 * @param {string[]} args
 * @param {{cwd?: string, encoding?: BufferEncoding}} [options]
 */
function run(command, args, options = {}) {
  const result = spawnSync(command, args, {
    cwd: options.cwd ?? packageRoot,
    encoding: options.encoding ?? "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(
      `${command} ${args.join(" ")} failed (${result.status}):\n${result.stdout}${result.stderr}`,
    );
  }
  return result.stdout;
}

const scratch = await mkdtemp(path.join(os.tmpdir(), "atlas-client-package-"));
try {
  const packed = JSON.parse(
    run("npm", ["pack", "--json", "--pack-destination", scratch]),
  )[0];
  assert.ok(packed, "npm pack must produce a tarball");
  const archive = path.join(scratch, packed.filename);
  const names = run("tar", ["-tzf", archive])
    .trim()
    .split("\n")
    .filter(Boolean);
  assert.ok(names.includes("package/LICENSE"), "MIT license is in the tarball");
  assert.ok(names.includes("package/src/index.js"));
  assert.ok(names.includes("package/src/media.js"));
  assert.ok(names.includes("package/src/index.d.ts"));
  assert.ok(names.includes("package/src/media.d.ts"));
  assert.ok(
    names.every((name) => name.startsWith("package/")),
    "the archive contains package-local files only",
  );
  const packageJson = JSON.parse(
    await readFile(path.join(packageRoot, "package.json"), "utf8"),
  );
  assert.equal(packageJson.license, "MIT");
  const jsrJson = JSON.parse(
    await readFile(path.join(packageRoot, "jsr.json"), "utf8"),
  );
  const packageLock = JSON.parse(
    await readFile(path.join(packageRoot, "package-lock.json"), "utf8"),
  );
  assert.equal(jsrJson.name, packageJson.name, "package names must match");
  assert.equal(
    jsrJson.version,
    packageJson.version,
    "package versions must match",
  );
  assert.equal(
    packageLock.packages[""].version,
    packageJson.version,
    "package-lock version must match",
  );
  assert.deepEqual(
    jsrJson.exports,
    {
      ".": packageJson.exports["."].import,
      "./media": packageJson.exports["./media"].import,
    },
    "JSR and npm entrypoints must match",
  );
  assert.equal(packageJson.exports["."].types, "./src/index.d.ts");
  assert.equal(packageJson.exports["./media"].types, "./src/media.d.ts");

  const consumer = path.join(scratch, "consumer");
  await mkdir(consumer, { recursive: true });
  run(
    "npm",
    [
      "install",
      "--ignore-scripts",
      "--no-audit",
      "--no-fund",
      archive,
    ],
    { cwd: consumer },
  );
  await writeFile(
    path.join(consumer, "consumer.js"),
    `import { AtlasClient, ATLAS_API, MIN_ATLAS_VERSION } from "@atlas-media/client";
import { mediaUrl, posterUrl, buildSrcset } from "@atlas-media/client/media";
if (ATLAS_API !== 5 || MIN_ATLAS_VERSION !== "0.1.0-alpha.6") process.exit(1);
if (typeof AtlasClient !== "function" || typeof buildSrcset !== "function") process.exit(1);
if (typeof AtlasClient.prototype.settings !== "function" || typeof AtlasClient.prototype.createToken !== "function") process.exit(1);
if (typeof AtlasClient.prototype.createBackup !== "function" || typeof AtlasClient.prototype.uploadRestore !== "function") process.exit(1);
if (mediaUrl({ id: "asset", width: 320 }) !== "/media/asset/w320") process.exit(1);
if (posterUrl({ id: "asset", width: 320 }) !== "/media/asset/poster/w320") process.exit(1);
`,
  );
  run(process.execPath, ["consumer.js"], { cwd: consumer });

  await writeFile(
    path.join(consumer, "consumer.ts"),
    `import { AtlasClient, type Animation, type Asset, type AppliedRestore, type AtlasErrorCode, type BackupsResponse, type ConvertibleKind, type CreatedBackup, type HealthResponse, type KnownAtlasErrorCode, type OpenApiDocument, type RestoreReport, isUploadAccepted } from "@atlas-media/client";
import { mediaUrl, posterUrl, type SrcsetEntry } from "@atlas-media/client/media";
declare const asset: Asset;
declare const animation: Animation;
declare const kind: ConvertibleKind;
declare const backups: BackupsResponse;
declare const createdBackup: CreatedBackup;
declare const restoreReport: RestoreReport;
declare const appliedRestore: AppliedRestore;
declare const health: HealthResponse;
declare const openapi: OpenApiDocument;
const settingsCode: KnownAtlasErrorCode = "environment_override";
const accessCode: KnownAtlasErrorCode = "api_not_exposed";
declare const entry: SrcsetEntry;
const futureCode: AtlasErrorCode = "future_server_code";
const atlas = new AtlasClient({ baseUrl: "http://127.0.0.1:3000", token: "secret" });
void atlas.get("image", asset.id);
void atlas.settings();
void atlas.updateSettings({ rendition_formats: ["webp"] });
void atlas.uploadAsync("animation", new Blob([], { type: "image/gif" }));
void atlas.renditions(asset.id, { kind: "animation", reEncode: true });
void atlas.reRender({ kind: "animation" });
void atlas.pruneRenditionsDryRun({ kind: "animation", ids: [asset.id] });
void atlas.healthz();
void atlas.ready();
void atlas.openapi();
void atlas.posterUrl({ id: asset.id, width: entry.width });
void atlas.fetchOriginal(asset.id);
void atlas.fetchMedia({ id: asset.id, width: entry.width, format: "webp" });
void atlas.fetchPoster({ id: asset.id, width: entry.width });
void atlas.createBackup({ shallow: true });
void atlas.listBackups();
void atlas.downloadBackup(createdBackup.id);
void atlas.deleteBackup(createdBackup.id);
void atlas.uploadRestore(new Uint8Array());
void atlas.applyRestore(restoreReport.upload_id);
void atlas.createToken({ name: "deploy", expiresInDays: 30 });
void atlas.listTokens();
void isUploadAccepted(asset);
void animation.posters;
void kind;
void health.status;
void openapi.info.title;
void openapi.paths;
void settingsCode;
void accessCode;
void backups.backups;
void appliedRestore.counts;
void futureCode;
mediaUrl({ id: asset.id, width: entry.width, format: "webp" });
posterUrl({ id: asset.id, width: entry.width });
`,
  );
  const tscArgs = [
    "--noEmit",
    "--strict",
    "--target",
    "ES2022",
    "--module",
    "NodeNext",
    "--moduleResolution",
    "NodeNext",
    "--lib",
    "ES2022",
    "--types",
    "node",
    "--typeRoots",
    path.join(packageRoot, "node_modules/@types"),
  ];
  run("tsc", [...tscArgs, "consumer.ts"], { cwd: consumer });

  await writeFile(
    path.join(consumer, "invalid-consumer.ts"),
    `import { AtlasClient } from "@atlas-media/client";
const atlas = new AtlasClient({ baseUrl: "http://127.0.0.1:3000" });
// @ts-expect-error a number is not an upload body
void atlas.upload("image", 12345);
`,
  );
  run("tsc", [...tscArgs, "invalid-consumer.ts"], { cwd: consumer });

  await writeFile(
    path.join(consumer, "consumer-deno.ts"),
      `import { AtlasClient, ATLAS_API } from "./node_modules/@atlas-media/client/src/index.js";
import { mediaUrl } from "./node_modules/@atlas-media/client/src/media.js";
const client = new AtlasClient({ baseUrl: "http://127.0.0.1:3000" });
void client.ready();
void ATLAS_API;
mediaUrl({ id: "asset", width: 320 });
`,
  );
  run(
    "deno",
    ["check", "--node-modules-dir=auto", "consumer-deno.ts"],
    { cwd: consumer },
  );
  console.log(
    `Verified ${packed.filename}: Node import, TypeScript declarations, Deno types and MIT package contents.`,
  );
} finally {
  await rm(scratch, { recursive: true, force: true });
}
