import assert from "node:assert/strict";
import test from "node:test";

import {
  ATLAS_API,
  AtlasClient,
  AtlasError,
  MIN_ATLAS_VERSION,
  assertCompatible,
  isUploadAccepted,
} from "../../src/index.js";
import { buildApiUrl } from "../../src/http.js";
import { isBrowserMainThread } from "../../src/runtime.js";

const asset = {
  id: "abc123",
  kind: "image",
  state: "active",
  created_at: 1,
  deleted_at: null,
  purged_at: null,
  pinned: false,
  generation: 1,
  original: {
    url: "/media/abc123/original",
    filename: null,
    content_type: "image/jpeg",
    bytes: 1,
    sha256: "a".repeat(64),
    width: 1,
    height: 1,
  },
  renditions: [],
};

/**
 * @param {(url: URL, init: RequestInit) => Response | Promise<Response>} handler
 */
function client(handler) {
  return new AtlasClient({
    baseUrl: "http://atlas.test",
    token: "secret",
    fetch: /** @type {typeof fetch} */ (
      (input, init) =>
        Promise.resolve(
          handler(new URL(input.toString()), init ?? {}),
        )
    ),
  });
}

test("ready is unauthenticated and returns a 503 compatibility body", async () => {
  /** @type {Headers | undefined} */
  let requestHeaders;
  const atlas = client((_url, init) => {
    requestHeaders = new Headers(init.headers);
    return new Response(
      JSON.stringify({
        ok: false,
        version: MIN_ATLAS_VERSION,
        api: ATLAS_API,
        reason: "metadata_database_unreachable",
      }),
      { status: 503, headers: { "Content-Type": "application/json" } },
    );
  });
  const result = await atlas.ready();
  assert.equal(result.ok, false);
  assert.ok(requestHeaders);
  assert.equal(requestHeaders.get("authorization"), null);
});

test("healthz and openapi are unauthenticated", async () => {
  /** @type {Headers[]} */
  const requestHeaders = [];
  const atlas = client((url, init) => {
    requestHeaders.push(new Headers(init.headers));
    if (url.pathname === "/healthz") {
      return Response.json({ status: "ok" });
    }
    return Response.json({ openapi: "3.1.0", paths: {} });
  });
  assert.deepEqual(await atlas.healthz(), { status: "ok" });
  const document = await atlas.openapi();
  assert.equal(document.openapi, "3.1.0");
  assert.equal(requestHeaders[0]?.get("authorization"), null);
  assert.equal(requestHeaders[1]?.get("authorization"), null);
});

test("list maps camelCase filter options to Atlas query names", async () => {
  /** @type {URL | undefined} */
  let requested;
  const atlas = client((url) => {
    requested = url;
    return Response.json({ assets: [], total: 0, limit: 50, offset: 0 });
  });
  await atlas.list("image", {
    createdAfter: 12,
    widthMin: 320,
    mime: "image/jpeg",
    q: "family photo",
  });
  assert.ok(requested);
  assert.equal(requested.pathname, "/api/v1/images");
  assert.equal(requested.searchParams.get("created_after"), "12");
  assert.equal(requested.searchParams.get("width_min"), "320");
  assert.equal(requested.searchParams.get("mime"), "image/jpeg");
  assert.equal(requested.searchParams.get("q"), "family photo");
});

test("find returns null only for Atlas asset_not_found", async () => {
  const missing = client(() =>
    Response.json(
      { error: { code: "asset_not_found", message: "No such asset." } },
      { status: 404 },
    ),
  );
  assert.equal(await missing.find("image", "missing-id"), null);

  const other404 = client(() =>
    Response.json(
      { error: { code: "job_not_found", message: "No such job." } },
      { status: 404 },
    ),
  );
  await assert.rejects(other404.find("image", "missing-id"), (error) => {
    assert.ok(error instanceof AtlasError);
    assert.equal(error.code, "job_not_found");
    return true;
  });
});

test("uploads raw bytes with encoded filename and reports async accepted response", async () => {
  /** @type {{url: URL, init: RequestInit, headers: Headers} | undefined} */
  let request;
  const atlas = client((url, init) => {
    request = { url, init, headers: new Headers(init.headers) };
    return Response.json({ id: "asset-id", job_id: "job-id" }, { status: 202 });
  });
  const result = await atlas.uploadAsync(
    "image",
    new Blob(["raw-data"], { type: "image/jpeg" }),
    { filename: "100% photo ü.jpg" },
  );
  assert.ok(isUploadAccepted(result));
  assert.equal(result.job_id, "job-id");
  assert.ok(request);
  assert.equal(request.url.pathname, "/api/v1/images");
  assert.equal(request.url.searchParams.get("async"), "true");
  assert.equal(request.headers.get("content-type"), "image/jpeg");
  assert.equal(
    request.headers.get("x-original-filename"),
    "100%25%20photo%20%C3%BC.jpg",
  );
  assert.equal(request.headers.get("authorization"), "Bearer secret");
});

test("animation kind maps to the animations collection", async () => {
  /** @type {string[]} */
  const requests = [];
  const atlas = client((url, init) => {
    requests.push(`${init.method ?? "GET"} ${url.pathname}${url.search}`);
    if (url.pathname === "/api/v1/summary") {
      return Response.json({ animations: { count: 1, bytes: 2 } });
    }
    if (url.pathname === "/api/v1/formats") {
      return Response.json({ animations: { formats: ["image/gif"] } });
    }
    if (url.pathname === "/api/v1/animations" && init.method === "POST") {
      return url.searchParams.get("async") === "true"
        ? Response.json({ id: "asset-id", job_id: "job-id" }, { status: 202 })
        : Response.json({ ...asset, kind: "animation" }, { status: 201 });
    }
    if (url.pathname === "/api/v1/animations" && !init.method) {
      return Response.json({ assets: [], total: 0, limit: 50, offset: 0 });
    }
    if (url.pathname === "/api/v1/animations/actions") {
      return Response.json({ results: [] });
    }
    if (url.pathname === "/api/v1/animations/asset-id" && init.method === "DELETE") {
      return new Response(null, { status: 204 });
    }
    return Response.json({ ...asset, kind: "animation" });
  });

  const accepted = await atlas.uploadAsync(
    "animation",
    new Blob(["gif"], { type: "image/gif" }),
  );
  assert.ok(isUploadAccepted(accepted));
  await atlas.upload(
    "animation",
    new Blob(["gif"], { type: "image/gif" }),
  );
  await atlas.list("animation");
  await atlas.get("animation", "asset-id");
  const found = await atlas.find("animation", "asset-id");
  assert.equal(found?.kind, "animation");
  await atlas.actions("animation", "pin", ["asset-id"]);
  await atlas.delete("animation", "asset-id");
  await atlas.summary();
  await atlas.formats();

  assert.deepEqual(requests, [
    "POST /api/v1/animations?async=true",
    "POST /api/v1/animations",
    "GET /api/v1/animations",
    "GET /api/v1/animations/asset-id",
    "GET /api/v1/animations/asset-id",
    "POST /api/v1/animations/actions",
    "DELETE /api/v1/animations/asset-id",
    "GET /api/v1/summary",
    "GET /api/v1/formats",
  ]);
});

test("collection helpers reject inherited property names", async () => {
  const atlas = client(() => Response.json({ assets: [] }));
  for (const kind of ["constructor", "toString", "__proto__"]) {
    await assert.rejects(
      atlas.list(/** @type {any} */ (kind)),
      /kind must be "image", "document" or "animation"/,
    );
  }
});

test("collection-specific wrappers select images or animations", async () => {
  /** @type {{method: string, path: string, body: unknown}[]} */
  const requests = [];
  const atlas = client((url, init) => {
    requests.push({
      method: init.method ?? "GET",
      path: url.pathname,
      body: init.body ? JSON.parse(String(init.body)) : undefined,
    });
    if (url.pathname.endsWith("/renditions")) {
      return Response.json({ id: "asset-id", animation: { posters: [] } });
    }
    if (url.pathname.endsWith("/re-render") || url.pathname.endsWith("/prune-renditions")) {
      return Response.json({ job_id: "job-id", next: null }, { status: 202 });
    }
    return Response.json({ job_id: "job-id", state: "completed" });
  });

  await atlas.renditions("asset-id", { kind: "animation", reEncode: true });
  await atlas.renditions("asset-id");
  await atlas.reRender({ kind: "animation", ids: [{ id: "asset-id" }] });
  await atlas.reRenderAsync({ kind: "animation", after: "cursor" });
  await atlas.reRenderJob("job-id", { kind: "animation" });
  await atlas.pruneRenditionsDryRun({
    kind: "animation",
    ids: ["asset-id"],
    generations: [1],
  });
  await atlas.pruneRenditions({ kind: "animation", after: "cursor" });
  await atlas.pruneRenditionsJob("job-id", { kind: "animation" });
  await atlas.reRenderJob("job-id");
  await atlas.pruneRenditionsJob("job-id");

  assert.deepEqual(requests, [
    {
      method: "POST",
      path: "/api/v1/animations/asset-id/renditions",
      body: { re_encode: true },
    },
    {
      method: "POST",
      path: "/api/v1/images/asset-id/renditions",
      body: {},
    },
    {
      method: "POST",
      path: "/api/v1/animations/re-render",
      body: { ids: [{ id: "asset-id" }] },
    },
    {
      method: "POST",
      path: "/api/v1/animations/re-render",
      body: { after: "cursor", async: true },
    },
    { method: "GET", path: "/api/v1/animations/re-render/job-id", body: undefined },
    {
      method: "POST",
      path: "/api/v1/animations/prune-renditions",
      body: { dry_run: true, ids: ["asset-id"], generations: [1] },
    },
    {
      method: "POST",
      path: "/api/v1/animations/prune-renditions",
      body: { dry_run: false, after: "cursor" },
    },
    { method: "GET", path: "/api/v1/animations/prune-renditions/job-id", body: undefined },
    { method: "GET", path: "/api/v1/images/re-render/job-id", body: undefined },
    { method: "GET", path: "/api/v1/images/prune-renditions/job-id", body: undefined },
  ]);

  await assert.rejects(
    atlas.renditions("asset-id", /** @type {any} */ ({ kind: "document" })),
    /kind must be "image" or "animation"/,
  );
});

test("unified job wrappers map listing, status, and cancellation routes", async () => {
  /** @type {{url: URL, init: RequestInit, headers: Headers}[]} */
  const requests = [];
  const atlas = client((url, init) => {
    requests.push({ url, init, headers: new Headers(init.headers) });
    if (url.pathname === "/api/v1/jobs") {
      return Response.json({ jobs: [], total: 0, limit: 10, offset: 0 });
    }
    return Response.json({
      job_id: "job-id",
      kind: "upload",
      state: "cancelled",
      created_at: 1,
      updated_at: 2,
      error: null,
    });
  });
  await atlas.listJobs({ kind: "upload", state: "running", limit: 10, offset: 5 });
  await atlas.job("job-id");
  await atlas.cancelJob("job-id");

  assert.equal(requests[0]?.url.pathname, "/api/v1/jobs");
  assert.equal(requests[0]?.url.searchParams.get("kind"), "upload");
  assert.equal(requests[0]?.url.searchParams.get("state"), "running");
  assert.equal(requests[0]?.url.searchParams.get("limit"), "10");
  assert.equal(requests[0]?.url.searchParams.get("offset"), "5");
  assert.equal(requests[1]?.url.pathname, "/api/v1/jobs/job-id");
  assert.equal(requests[2]?.url.pathname, "/api/v1/jobs/job-id/cancel");
  assert.equal(requests[2]?.init.method, "POST");
  assert.equal(requests[2]?.headers.get("authorization"), "Bearer secret");
});

test("camelCase re-render options map to the wire contract", async () => {
  let body;
  const atlas = client((_url, init) => {
    body = JSON.parse(String(init.body));
    return Response.json({ job_id: "job-id", next: null }, { status: 202 });
  });
  const started = await atlas.reRenderAsync({
    ids: [{ id: "asset-id", expectGeneration: 3 }],
    after: "cursor",
  });
  assert.deepEqual(body, {
    ids: [{ id: "asset-id", expect_generation: 3 }],
    after: "cursor",
    async: true,
  });
  assert.deepEqual(started, { job_id: "job-id", next: null });
});

test("camelCase prune options map to the wire contract", async () => {
  /** @type {unknown[]} */
  const bodies = [];
  const atlas = client((_url, init) => {
    bodies.push(JSON.parse(String(init.body)));
    return Response.json({ job_id: "job-id", next: null }, { status: 202 });
  });
  await atlas.pruneRenditionsDryRun({ ids: ["asset-id"], generations: [1, 2] });
  await atlas.pruneRenditions({
    after: "cursor",
    limit: 10,
    pruneUnconfiguredFormats: true,
  });
  assert.deepEqual(bodies, [
    { dry_run: true, ids: ["asset-id"], generations: [1, 2] },
    { dry_run: false, after: "cursor", limit: 10, prune_unconfigured_formats: true },
  ]);
});

test("Atlas errors preserve structured code, status and response body", async () => {
  const atlas = client(() =>
    Response.json(
      { error: { code: "invalid_mime", message: "Unsupported filter." } },
      { status: 400 },
    ),
  );
  await assert.rejects(atlas.summary(), (error) => {
    assert.ok(error instanceof AtlasError);
    assert.equal(error.status, 400);
    assert.equal(error.code, "invalid_mime");
    assert.equal(error.message, "Unsupported filter.");
    assert.deepEqual(error.body, {
      error: { code: "invalid_mime", message: "Unsupported filter." },
    });
    return true;
  });
});

test("transport errors are not retried and abort cancellation is preserved", async () => {
  let requests = 0;
  const cause = new TypeError("socket closed");
  const atlas = client(() => {
    requests += 1;
    throw cause;
  });
  await assert.rejects(atlas.summary(), (error) => {
    assert.ok(error instanceof AtlasError);
    assert.equal(error.code, "network_error");
    assert.equal(error.status, null);
    assert.equal(error.cause, cause);
    return true;
  });
  assert.equal(requests, 1);

  const aborted = new DOMException("cancelled", "AbortError");
  const cancelled = client(() => {
    throw aborted;
  });
  await assert.rejects(cancelled.summary(), (error) => error === aborted);
});

test("custom abort reasons are preserved instead of becoming network errors", async () => {
  const reason = new Error("stop");
  const controller = new AbortController();
  controller.abort(reason);
  const atlas = client(() => Promise.reject(controller.signal.reason));
  await assert.rejects(
    atlas.summary({ signal: controller.signal }),
    (error) => error === reason,
  );

  const textController = new AbortController();
  textController.abort("stop");
  const textAtlas = client(() => Promise.reject(textController.signal.reason));
  await assert.rejects(
    textAtlas.summary({ signal: textController.signal }),
    (error) => error === "stop",
  );
});

test("ready turns a non-JSON 503 into an AtlasError", async () => {
  const atlas = client(
    () =>
      new Response("<html>upstream is restarting</html>", {
        status: 503,
        headers: { "Content-Type": "text/html" },
      }),
  );
  await assert.rejects(atlas.ready(), (error) => {
    assert.ok(error instanceof AtlasError);
    assert.equal(error.status, 503);
    assert.equal(error.code, "invalid_response");
    assert.match(String(error.body), /upstream is restarting/);
    return true;
  });
});

test("browser guard detects pages but not workers or server runtimes", () => {
  assert.equal(isBrowserMainThread({ window: {}, document: {} }), true);
  assert.equal(isBrowserMainThread({ window: {} }), false);

  class WorkerGlobalScope {}
  const worker = Object.create(WorkerGlobalScope.prototype);
  worker.WorkerGlobalScope = WorkerGlobalScope;
  worker.self = worker;
  assert.equal(isBrowserMainThread(worker), false);
  assert.equal(
    isBrowserMainThread({
      self: {},
      navigator: { userAgent: "Deno/2.9.7" },
      WorkerGlobalScope,
    }),
    false,
  );
  assert.equal(
    isBrowserMainThread({ navigator: { userAgent: "Node.js/22" } }),
    false,
  );
});

test("AtlasClient refuses a browser main thread", () => {
  const windowDescriptor = Object.getOwnPropertyDescriptor(globalThis, "window");
  const documentDescriptor = Object.getOwnPropertyDescriptor(
    globalThis,
    "document",
  );
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: {},
  });
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: {},
  });
  try {
    assert.throws(
      () =>
        new AtlasClient({
          baseUrl: "http://127.0.0.1:3000",
          token: "secret",
        }),
      /server-only/,
    );
  } finally {
    if (windowDescriptor) {
      Object.defineProperty(globalThis, "window", windowDescriptor);
    } else {
      Reflect.deleteProperty(globalThis, "window");
    }
    if (documentDescriptor) {
      Object.defineProperty(globalThis, "document", documentDescriptor);
    } else {
      Reflect.deleteProperty(globalThis, "document");
    }
  }
});

test("requests refuse redirects instead of relying on fetch defaults", async () => {
  /** @type {RequestRedirect | undefined} */
  let redirect;
  const atlas = client((_url, init) => {
    redirect = init.redirect;
    return Response.json({ assets: [], total: 0, limit: 50, offset: 0 });
  });
  await atlas.list("image");
  assert.equal(redirect, "error");
});

test("backup wrappers map creation, listing, download, restore, and apply", async () => {
  /** @type {{method: string, url: URL, headers: Headers, body: unknown}[]} */
  const requests = [];
  const manifest = {
    format_version: 1,
    created_at: 10,
    schema_version: 17,
    counts: { assets: 1, renditions: 2, superseded_renditions: 0 },
    database_sha256: "a".repeat(64),
    instance: {
      id_length: 18,
      rendition_widths: [320],
      accepted_formats: ["image/png"],
    },
    shallow: false,
  };
  const atlas = client((url, init) => {
    requests.push({
      method: init.method ?? "GET",
      url,
      headers: new Headers(init.headers),
      body: init.body,
    });
    if (url.pathname === "/api/v1/backups" && init.method === "POST") {
      return Response.json(
        { id: "backup-id", bytes: 3, created_at: 10, manifest },
        { status: 201 },
      );
    }
    if (url.pathname === "/api/v1/backups") {
      return Response.json({
        backups: [{ id: "backup-id", bytes: 3, created_at: 10 }],
      });
    }
    if (url.pathname === "/api/v1/backups/backup-id/archive") {
      return new Response(new Uint8Array([1, 2, 3]), {
        status: 200,
        headers: { "Content-Type": "application/x-tar" },
      });
    }
    if (url.pathname === "/api/v1/backups/backup-id") {
      return new Response(null, { status: 204 });
    }
    if (url.pathname === "/api/v1/backups/restore") {
      return Response.json({
        upload_id: "upload-id",
        created_at: 10,
        schema_version: 17,
        counts: manifest.counts,
        database_sha256: manifest.database_sha256,
        manifest,
        configuration_differences: [],
        warnings: [],
      });
    }
    return Response.json({
      upload_id: "upload-id",
      counts: manifest.counts,
      warnings: [],
    });
  });

  const created = await atlas.createBackup();
  assert.equal(created.id, "backup-id");
  await atlas.createBackup({ shallow: true });
  const listed = await atlas.listBackups();
  assert.equal(listed.backups[0]?.id, "backup-id");
  const archive = await atlas.downloadBackup("backup-id", {
    headers: { Range: "bytes=0-1" },
  });
  assert.equal(archive.headers.get("content-type"), "application/x-tar");
  assert.equal((await archive.arrayBuffer()).byteLength, 3);
  await atlas.deleteBackup("backup-id");
  const report = await atlas.uploadRestore(new Uint8Array([1, 2, 3]));
  assert.equal(report.upload_id, "upload-id");
  const applied = await atlas.applyRestore(report.upload_id);
  assert.equal(applied.upload_id, "upload-id");

  assert.deepEqual(
    requests.map((request) => [
      request.method,
      request.url.pathname,
      request.url.search,
    ]),
    [
      ["POST", "/api/v1/backups", ""],
      ["POST", "/api/v1/backups", "?shallow=true"],
      ["GET", "/api/v1/backups", ""],
      ["GET", "/api/v1/backups/backup-id/archive", ""],
      ["DELETE", "/api/v1/backups/backup-id", ""],
      ["POST", "/api/v1/backups/restore", ""],
      ["POST", "/api/v1/backups/restore/upload-id/apply", ""],
    ],
  );
  assert.equal(
    requests[3]?.headers.get("authorization"),
    "Bearer secret",
  );
  assert.equal(requests[3]?.headers.get("range"), "bytes=0-1");
  assert.equal(requests[5]?.headers.get("content-type"), "application/x-tar");
  assert.equal(requests[5]?.headers.get("authorization"), "Bearer secret");
  assert.equal(requests[6]?.headers.get("authorization"), "Bearer secret");
});

test("client media helpers use the configured, default or relative media base", () => {
  const defaults = new AtlasClient({
    baseUrl: "https://atlas.example/atlas",
    token: "secret",
  });
  assert.equal(
    defaults.originalUrl("asset-id"),
    "https://atlas.example/atlas/media/asset-id/original",
  );
  assert.equal(
    defaults.mediaUrl({
      id: "asset-id",
      width: 640,
      generation: 2,
      format: "webp",
    }),
    "https://atlas.example/atlas/media/asset-id/w640?g=2&format=webp",
  );
  assert.equal(
    defaults.posterUrl({ id: "asset-id", width: 640, generation: 2 }),
    "https://atlas.example/atlas/media/asset-id/poster/w640?g=2",
  );
  assert.equal(
    defaults.buildSrcset([{ width: 500, url: "/media/asset-id/w640?g=2" }]),
    "https://atlas.example/atlas/media/asset-id/w640?g=2 500w",
  );

  const relative = new AtlasClient({
    baseUrl: "https://atlas.example/atlas",
    mediaBaseUrl: "",
    token: "secret",
  });
  assert.equal(relative.originalUrl("asset-id"), "/media/asset-id/original");

  const cdn = new AtlasClient({
    baseUrl: "https://atlas.example",
    mediaBaseUrl: "https://cdn.example/",
    token: "secret",
  });
  assert.equal(
    cdn.originalUrl("asset-id"),
    "https://cdn.example/media/asset-id/original",
  );
});

test("public media fetches stream without sending the bearer token", async () => {
  /** @type {{url: URL, headers: Headers}[]} */
  const requests = [];
  const atlas = client((url, init) => {
    const headers = new Headers(init.headers);
    requests.push({ url, headers });
    if (url.pathname.endsWith("/original") && url.pathname.includes("missing")) {
      return Response.json(
        { error: { code: "asset_not_found", message: "No such asset." } },
        { status: 404 },
      );
    }
    if (headers.get("if-none-match") === '"etag"') {
      return new Response(null, { status: 304 });
    }
    return new Response(new Uint8Array([1, 2]), {
      status: 200,
      headers: {
        "Content-Type": url.pathname.includes("/poster/") ? "image/png" : "image/jpeg",
      },
    });
  });

  const original = await atlas.fetchOriginal("asset-id", {
    headers: { Range: "bytes=0-1" },
  });
  assert.equal(original.status, 200);
  assert.equal((await original.arrayBuffer()).byteLength, 2);
  const media = await atlas.fetchMedia({
    id: "asset-id",
    width: 640,
    generation: 2,
    format: "webp",
    headers: { "If-None-Match": '"etag"' },
  });
  assert.equal(media.status, 304);
  const poster = await atlas.fetchPoster({
    id: "animation-id",
    width: 320,
    generation: 1,
  });
  assert.equal(poster.headers.get("content-type"), "image/png");

  assert.deepEqual(
    requests.map((request) => [
      request.url.pathname,
      request.url.search,
      request.headers.get("authorization"),
      request.headers.get("range"),
    ]),
    [
      ["/media/asset-id/original", "", null, "bytes=0-1"],
      ["/media/asset-id/w640", "?g=2&format=webp", null, null],
      ["/media/animation-id/poster/w320", "?g=1", null, null],
    ],
  );
  await assert.rejects(
    atlas.fetchOriginal("missing"),
    (error) => {
      assert.ok(error instanceof AtlasError);
      assert.equal(error.code, "asset_not_found");
      return true;
    },
  );
});

test("low-level requests reject paths that could escape the configured origin", async () => {
  assert.equal(
    buildApiUrl("https://atlas.example/root", "/api/v1/summary").href,
    "https://atlas.example/root/api/v1/summary",
  );
  assert.throws(
    () => buildApiUrl("https://atlas.example", "//evil.example/api"),
    /absolute API paths/,
  );
  assert.throws(
    () => buildApiUrl("https://atlas.example", "/../other"),
    /absolute API paths/,
  );
});

test("settings wrappers use GET, PATCH and DELETE on the settings route", async () => {
  /** @type {{url: URL, init: RequestInit, headers: Headers}[]} */
  const requests = [];
  const body = {
    settings: { rendition_formats: ["webp"] },
    managed: [],
    environment_overrides: [],
  };
  const atlas = client((url, init) => {
    requests.push({ url, init, headers: new Headers(init.headers) });
    return Response.json(body);
  });

  await atlas.settings();
  await atlas.updateSettings({ rendition_formats: ["webp"] });
  await atlas.deleteSettings();

  assert.deepEqual(
    requests.map((request) => [
      request.init.method ?? "GET",
      request.url.pathname,
    ]),
    [
      ["GET", "/api/v1/settings"],
      ["PATCH", "/api/v1/settings"],
      ["DELETE", "/api/v1/settings"],
    ],
  );
  assert.equal(
    requests[1]?.init.body,
    JSON.stringify({ rendition_formats: ["webp"] }),
  );
  assert.equal(requests[1]?.headers.get("content-type"), "application/json");
  assert.equal(requests[1]?.headers.get("authorization"), "Bearer secret");
});

test("token wrappers map creation options and revoke by public id", async () => {
  /** @type {{url: URL, init: RequestInit, headers: Headers}[]} */
  const requests = [];
  const atlas = client((url, init) => {
    requests.push({ url, init, headers: new Headers(init.headers) });
    if (init.method === "POST") {
      return Response.json(
        {
          id: "token-id",
          token: "new-secret",
          name: "deploy",
          created_at: 1,
          expires_at: null,
        },
        { status: 201 },
      );
    }
    if (init.method === "DELETE") return new Response(null, { status: 204 });
    return Response.json({ tokens: [] });
  });

  const created = await atlas.createToken({
    name: "deploy",
    expiresInDays: 30,
  });
  assert.equal(created.token, "new-secret");
  assert.deepEqual(await atlas.listTokens(), { tokens: [] });
  await atlas.revokeToken("token-id");

  assert.deepEqual(
    requests.map((request) => [
      request.init.method ?? "GET",
      request.url.pathname,
    ]),
    [
      ["POST", "/api/v1/tokens"],
      ["GET", "/api/v1/tokens"],
      ["DELETE", "/api/v1/tokens/token-id"],
    ],
  );
  assert.equal(
    requests[0]?.init.body,
    JSON.stringify({ name: "deploy", expires_in_days: 30 }),
  );
  assert.equal(requests[2]?.headers.get("authorization"), "Bearer secret");
});

test("assertCompatible requires API 5 and an alpha.6-or-later server", () => {
  assert.equal(MIN_ATLAS_VERSION, "0.1.0-alpha.6");
  assert.equal(assertCompatible({ api: 5, version: "0.1.0-alpha.6" }), true);
  assert.equal(
    assertCompatible({ api: 5, version: "0.1.0-alpha.10" }),
    true,
  );
  assert.throws(
    () => assertCompatible({ api: 4, version: "0.1.0-alpha.6" }),
    /expected api 5/,
  );
  assert.throws(
    () => assertCompatible({ api: 5, version: "0.1.0-alpha.5" }),
    /older than the minimum/,
  );
});
