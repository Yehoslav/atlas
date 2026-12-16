import { assertCompatible as checkCompatibility } from "./compatibility.js";
import { AtlasError } from "./errors.js";
import { readJson, sendPublicRequest, sendRequest } from "./http.js";
import {
  buildSrcset as buildMediaSrcset,
  mediaUrl as buildMediaUrl,
  originalUrl as buildMediaOriginalUrl,
  posterUrl as buildMediaPosterUrl,
} from "./media.js";
import { isBrowserMainThread } from "./runtime.js";

const COLLECTIONS = Object.freeze({
  image: "images",
  document: "documents",
  animation: "animations",
});

/**
 * Tell whether an async upload returned an accepted job handle rather than an
 * immediately available asset (for example, because Atlas deduplicated it).
 * @param {import("./types.js").Asset | import("./types.js").UploadAccepted} value
 * @returns {value is import("./types.js").UploadAccepted}
 */
export function isUploadAccepted(value) {
  return typeof value === "object" && value !== null && "job_id" in value;
}

/**
 * Authenticated client for one Atlas instance.
 *
 * Do not create this client in browser code: its bearer token belongs only in a
 * trusted server process or CLI. Use the standalone `./media` entrypoint in
 * browser code. Refusing an ordinary browser window is a guardrail, not a
 * security boundary.
 */
export class AtlasClient {
  /**
   * @param {import("./types.js").AtlasClientOptions} options
   */
  constructor(options) {
    if (isBrowserMainThread()) {
      throw new Error(
        "AtlasClient is server-only; use @atlas-media/client/media in browser code.",
      );
    }
    const base = new URL(options.baseUrl);
    if (!["http:", "https:"].includes(base.protocol)) {
      throw new TypeError("Atlas baseUrl must use HTTP or HTTPS.");
    }
    base.search = "";
    base.hash = "";
    this.baseUrl = base;
    // Omit this option to use the API base, including any path prefix. An
    // explicit empty string deliberately means root-relative /media URLs.
    const defaultMediaBase =
      `${base.origin}${base.pathname.replace(/\/+$/, "")}`;
    this.mediaBaseUrl = options.mediaBaseUrl ?? defaultMediaBase;
    this.token = options.token;
    this.fetch = options.fetch ?? globalThis.fetch;
    if (typeof this.fetch !== "function") {
      throw new TypeError("A Fetch API implementation is required.");
    }
    this.api = options.api;
    this.minAtlasVersion = options.minAtlasVersion;
  }

  /**
   * Read `/healthz` without authentication. It touches no database.
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").HealthResponse>}
   */
  async healthz({ signal } = {}) {
    const response = await this.#send("/healthz", {
      authenticated: false,
      signal,
    });
    return readJson(response);
  }

  /**
   * Read `/readyz` without authentication. A 503 is a valid readiness answer.
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").ReadyResponse>}
   */
  async ready({ signal } = {}) {
    const response = await this.#send("/readyz", {
      authenticated: false,
      allowStatuses: [503],
      signal,
    });
    return readJson(response);
  }

  /**
   * Check compatibility against this client's defaults or configured contract.
   * @param {import("./types.js").ReadyResponse} readyResponse
   * @returns {true}
   */
  assertCompatible(readyResponse) {
    return checkCompatibility(readyResponse, {
      ...(this.api === undefined ? {} : { api: this.api }),
      ...(this.minAtlasVersion === undefined
        ? {}
        : { minAtlasVersion: this.minAtlasVersion }),
    });
  }

  /** @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").SummaryResponse>} */
  async summary({ signal } = {}) {
    return /** @type {Promise<import("./types.js").SummaryResponse>} */ (
      this.#getJson("/api/v1/summary", signal)
    );
  }

  /** @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").FormatsResponse>} */
  async formats({ signal } = {}) {
    return /** @type {Promise<import("./types.js").FormatsResponse>} */ (
      this.#getJson("/api/v1/formats", signal)
    );
  }

  /**
   * Read the served OpenAPI 3.1 document without authentication.
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").OpenApiDocument>}
   */
  async openapi({ signal } = {}) {
    const response = await this.#send("/api/v1/openapi.json", {
      authenticated: false,
      signal,
    });
    return readJson(response);
  }

  /**
   * List upload, re-render, and prune jobs.
   * @param {import("./types.js").JobListOptions & {signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").JobListResponse>}
   */
  async listJobs(options = {}) {
    const query = new URLSearchParams();
    for (const key of ["kind", "state", "limit", "offset"]) {
      const value = /** @type {Record<string, unknown>} */ (options)[key];
      if (value !== undefined) query.set(key, String(value));
    }
    const suffix = query.size ? `?${query}` : "";
    return /** @type {Promise<import("./types.js").JobListResponse>} */ (
      this.#getJson(`/api/v1/jobs${suffix}`, options.signal)
    );
  }

  /**
   * Read the unified summary for any async job family.
   * @param {string} jobId
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").JobSummary>}
   */
  async job(jobId, { signal } = {}) {
    return this.#getJson(`/api/v1/jobs/${encodePathPart(jobId)}`, signal);
  }

  /**
   * Cancel a queued or running job. Already-cancelled jobs are idempotent.
   * @param {string} jobId
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").JobSummary>}
   */
  async cancelJob(jobId, { signal } = {}) {
    const response = await this.#send(
      `/api/v1/jobs/${encodePathPart(jobId)}/cancel`,
      { method: "POST", signal },
    );
    return readJson(response);
  }

  /**
   * @param {import("./types.js").AssetKind} kind
   * @param {import("./types.js").ListOptions & {signal?: AbortSignal}} [options]
   */
  async list(kind, options = {}) {
    const query = new URLSearchParams();
    const names = {
      state: "state",
      q: "q",
      mime: "mime",
      createdAfter: "created_after",
      createdBefore: "created_before",
      bytesMin: "bytes_min",
      bytesMax: "bytes_max",
      widthMin: "width_min",
      heightMin: "height_min",
      sort: "sort",
      order: "order",
      limit: "limit",
      offset: "offset",
    };
    for (const [key, wireName] of Object.entries(names)) {
      const value = /** @type {Record<string, unknown>} */ (options)[key];
      if (value !== undefined) query.set(wireName, String(value));
    }
    const suffix = query.size ? `?${query}` : "";
    return /** @type {Promise<import("./types.js").ListResponse>} */ (this.#getJson(
      `/api/v1/${collectionFor(kind)}${suffix}`,
      options.signal,
    ));
  }

  /**
   * @param {import("./types.js").AssetKind} kind
   * @param {string} id
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").Asset>}
   */
  async get(kind, id, { signal } = {}) {
    return this.#getJson(`${assetPath(kind, id)}`, signal);
  }

  /**
   * Return null only when Atlas reports `asset_not_found`.
   * @param {import("./types.js").AssetKind} kind
   * @param {string} id
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").Asset | null>}
   */
  async find(kind, id, { signal } = {}) {
    try {
      return await this.get(kind, id, { signal });
    } catch (error) {
      if (error instanceof AtlasError && error.code === "asset_not_found") {
        return null;
      }
      throw error;
    }
  }

  /**
   * Upload the raw file body. Atlas validates content type and bytes.
   * @param {import("./types.js").AssetKind} kind
   * @param {import("./types.js").AtlasBody} body
   * @param {{filename?: string, contentType?: string, signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").Asset>}
   */
  async upload(kind, body, options = {}) {
    return /** @type {Promise<import("./types.js").Asset>} */ (
      this.#upload(kind, body, false, options)
    );
  }

  /**
   * Upload an image or animation with detached conversion. A deduplicated
   * response may be an asset immediately; otherwise the caller receives a job
   * handle.
   * @param {import("./types.js").ConvertibleKind} kind
   * @param {import("./types.js").AtlasBody} body
   * @param {{filename?: string, contentType?: string, signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").Asset | import("./types.js").UploadAccepted>}
   */
  async uploadAsync(kind, body, options = {}) {
    return this.#upload(kind, body, true, options);
  }

  /**
   * @param {import("./types.js").AssetKind} kind
   * @param {import("./types.js").AtlasBody} body
   * @param {boolean} asynchronous
   * @param {{filename?: string, contentType?: string, signal?: AbortSignal}} options
   * @returns {Promise<import("./types.js").Asset | import("./types.js").UploadAccepted>}
   */
  async #upload(kind, body, asynchronous, options) {
    const collection = collectionFor(kind);
    const contentType =
      options.contentType ||
      (typeof Blob !== "undefined" && body instanceof Blob ? body.type : "");
    if (!contentType) {
      throw new TypeError("Set contentType when the upload body has no Blob type.");
    }
    const headers = new Headers({ "Content-Type": contentType });
    if (options.filename) {
      headers.set("X-Original-Filename", encodeFilename(options.filename));
    }
    const query = asynchronous ? "?async=true" : "";
    const response = await this.#send(`/api/v1/${collection}${query}`, {
      method: "POST",
      headers,
      body,
      signal: options.signal,
    });
    return readJson(response);
  }

  /** @param {string} jobId @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").UploadJob>} */
  async uploadJob(jobId, { signal } = {}) {
    return this.#getJson(`/api/v1/uploads/${encodePathPart(jobId)}`, signal);
  }

  /**
   * Add missing profiles, or re-encode into a new generation.
   * @param {string} id
   * @param {{kind?: import("./types.js").ConvertibleKind, reEncode?: boolean, signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").RenditionRefresh>}
   */
  async renditions(id, { kind = "image", reEncode = false, signal } = {}) {
    const response = await this.#send(
      `/api/v1/${convertibleCollectionFor(kind)}/${encodePathPart(id)}/renditions`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(reEncode ? { re_encode: true } : {}),
        signal,
      },
    );
    return readJson(response);
  }

  /**
   * Re-render a page or explicit selection synchronously.
   * @param {import("./types.js").ReRenderOptions & {signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").ReRenderResult>}
   */
  async reRender(options = {}) {
    return /** @type {Promise<import("./types.js").ReRenderResult>} */ (
      this.#reRenderRequest(options, false)
    );
  }

  /**
   * Start a detached re-render job. For a whole-collection walk, `next` is the
   * cursor for the following job when more than 1000 images remain.
   * @param {import("./types.js").ReRenderOptions & {signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").ReRenderStarted>}
   */
  async reRenderAsync(options = {}) {
    return /** @type {Promise<import("./types.js").ReRenderStarted>} */ (
      this.#reRenderRequest(options, true)
    );
  }

  /**
   * @param {import("./types.js").ReRenderOptions & {signal?: AbortSignal}} options
   * @param {boolean} asynchronous
   * @returns {Promise<import("./types.js").ReRenderResult | import("./types.js").ReRenderStarted>}
   */
  async #reRenderRequest(options, asynchronous) {
    const { kind = "image" } = options;
    /** @type {Record<string, unknown>} */
    const body = {};
    if (options.ids !== undefined) {
      body.ids = options.ids.map((item) => ({
        id: item.id,
        ...(item.expectGeneration === undefined
          ? {}
          : { expect_generation: item.expectGeneration }),
      }));
    }
    if (options.limit !== undefined) body.limit = options.limit;
    if (options.after !== undefined) body.after = options.after;
    if (asynchronous) body.async = true;
    const response = await this.#send(
      `/api/v1/${convertibleCollectionFor(kind)}/re-render`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
        signal: options.signal,
      },
    );
    return readJson(response);
  }

  /** @param {string} jobId @param {{kind?: import("./types.js").ConvertibleKind, signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").ReRenderJob>} */
  async reRenderJob(jobId, { kind = "image", signal } = {}) {
    return this.#getJson(
      `/api/v1/${convertibleCollectionFor(kind)}/re-render/${encodePathPart(jobId)}`,
      signal,
    );
  }

  /**
   * Report what pruning would remove, without changing anything.
   * @param {import("./types.js").PruneOptions & {signal?: AbortSignal}} options
   * @returns {Promise<import("./types.js").PruneDryRun>}
   */
  async pruneRenditionsDryRun(options) {
    return /** @type {Promise<import("./types.js").PruneDryRun>} */ (
      this.#pruneRequest(options, true)
    );
  }

  /**
   * Start a detached job that deletes what `pruneRenditionsDryRun()` reports.
   * @param {import("./types.js").PruneOptions & {signal?: AbortSignal}} options
   * @returns {Promise<import("./types.js").PruneStarted>}
   */
  async pruneRenditions(options) {
    return /** @type {Promise<import("./types.js").PruneStarted>} */ (
      this.#pruneRequest(options, false)
    );
  }

  /**
   * @param {import("./types.js").PruneOptions & {signal?: AbortSignal}} options
   * @param {boolean} dryRun
   * @returns {Promise<import("./types.js").PruneDryRun | import("./types.js").PruneStarted>}
   */
  async #pruneRequest(options, dryRun) {
    const { kind = "image" } = options;
    /** @type {Record<string, unknown>} */
    const body = { dry_run: dryRun };
    if (options.ids !== undefined) body.ids = options.ids;
    if (options.after !== undefined) body.after = options.after;
    if (options.limit !== undefined) body.limit = options.limit;
    if (options.generations !== undefined) body.generations = options.generations;
    if (options.pruneUnconfiguredFormats !== undefined) {
      body.prune_unconfigured_formats = options.pruneUnconfiguredFormats;
    }
    const response = await this.#send(
      `/api/v1/${convertibleCollectionFor(kind)}/prune-renditions`,
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
        signal: options.signal,
      },
    );
    return readJson(response);
  }

  /** @param {string} jobId @param {{kind?: import("./types.js").ConvertibleKind, signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").PruneJob>} */
  async pruneRenditionsJob(jobId, { kind = "image", signal } = {}) {
    return this.#getJson(
      `/api/v1/${convertibleCollectionFor(kind)}/prune-renditions/${encodePathPart(jobId)}`,
      signal,
    );
  }

  /** @param {string[]} ids @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").StateResponse>} */
  async states(ids, { signal } = {}) {
    return /** @type {Promise<import("./types.js").StateResponse>} */ (
      this.#postJson("/api/v1/assets/state", { ids }, signal)
    );
  }

  /** @param {string[]} hashes @param {{kind?: import("./types.js").AssetKind, signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").ByHashResponse>} */
  async byHash(hashes, { kind, signal } = {}) {
    return /** @type {Promise<import("./types.js").ByHashResponse>} */ (this.#postJson(
      "/api/v1/assets/by-hash",
      { hashes, ...(kind === undefined ? {} : { kind }) },
      signal,
    ));
  }

  /**
   * @param {import("./types.js").AssetKind} kind
   * @param {import("./types.js").BulkAction} action
   * @param {string[]} ids
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").ActionsResponse>}
   */
  async actions(kind, action, ids, { signal } = {}) {
    return /** @type {Promise<import("./types.js").ActionsResponse>} */ (this.#postJson(
      `/api/v1/${collectionFor(kind)}/actions`,
      { action, ids },
      signal,
    ));
  }

  /** @param {import("./types.js").AssetKind} kind @param {string} id @param {{signal?: AbortSignal}} [options] */
  async delete(kind, id, { signal } = {}) {
    await this.#send(assetPath(kind, id), { method: "DELETE", signal });
  }

  /** @param {import("./types.js").AssetKind} kind @param {string} id @param {{signal?: AbortSignal}} [options] */
  async restore(kind, id, { signal } = {}) {
    await this.#send(`${assetPath(kind, id)}/restore`, {
      method: "POST",
      signal,
    });
  }

  /** @param {import("./types.js").AssetKind} kind @param {string} id @param {boolean} pinned @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").Asset>} */
  async pin(kind, id, pinned, { signal } = {}) {
    return this.#putJson(`${assetPath(kind, id)}/pin`, { pinned }, signal);
  }

  /** @param {import("./types.js").AssetKind} kind @param {string} id @param {string | null} filename @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").Asset>} */
  async rename(kind, id, filename, { signal } = {}) {
    return this.#putJson(`${assetPath(kind, id)}/filename`, { filename }, signal);
  }

  /** @param {import("./types.js").AssetKind} kind @param {string} id @param {string | null} data @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").Asset>} */
  async setData(kind, id, data, { signal } = {}) {
    return this.#putJson(`${assetPath(kind, id)}/data`, { data }, signal);
  }

  /** @param {{limit?: number, offset?: number, signal?: AbortSignal}} [options] @returns {Promise<import("./types.js").TrashResponse>} */
  async trash({ limit, offset, signal } = {}) {
    const query = new URLSearchParams();
    if (limit !== undefined) query.set("limit", String(limit));
    if (offset !== undefined) query.set("offset", String(offset));
    const suffix = query.size ? `?${query}` : "";
    return /** @type {Promise<import("./types.js").TrashResponse>} */ (
      this.#getJson(`/api/v1/trash${suffix}`, signal)
    );
  }

  /**
   * Read the effective deployment settings and the fields the API manages.
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").SettingsResponse>}
   */
  async settings({ signal } = {}) {
    return /** @type {Promise<import("./types.js").SettingsResponse>} */ (
      this.#getJson("/api/v1/settings", signal)
    );
  }

  /**
   * Apply a partial settings update. Startup-only fields are not accepted.
   * @param {import("./types.js").SettingsPatch} patch
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").SettingsResponse>}
   */
  async updateSettings(patch, { signal } = {}) {
    return /** @type {Promise<import("./types.js").SettingsResponse>} */ (
      this.#patchJson("/api/v1/settings", patch, signal)
    );
  }

  /**
   * Drop API-managed settings so the operator file and environment win again.
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").SettingsResponse>}
   */
  async deleteSettings({ signal } = {}) {
    return /** @type {Promise<import("./types.js").SettingsResponse>} */ (
      this.#deleteJson("/api/v1/settings", signal)
    );
  }

  /**
   * Create a replacement token. The secret is returned once and cannot be read
   * again; create the replacement before revoking the old id.
   * @param {import("./types.js").CreateTokenOptions & {signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").CreatedToken>}
   */
  async createToken(options = {}) {
    const { name, expiresInDays, signal } = options;
    return /** @type {Promise<import("./types.js").CreatedToken>} */ (
      this.#postJson(
        "/api/v1/tokens",
        {
          ...(name === undefined ? {} : { name }),
          ...(expiresInDays === undefined
            ? {}
            : { expires_in_days: expiresInDays }),
        },
        signal,
      )
    );
  }

  /**
   * List token metadata, including revoked and expired tokens. Secrets and
   * hashes are never returned.
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").TokenListResponse>}
   */
  async listTokens({ signal } = {}) {
    return /** @type {Promise<import("./types.js").TokenListResponse>} */ (
      this.#getJson("/api/v1/tokens", signal)
    );
  }

  /**
   * Revoke one token by its public id.
   * @param {string} id
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<void>}
   */
  async revokeToken(id, { signal } = {}) {
    await this.#send(`/api/v1/tokens/${encodePathPart(id)}`, {
      method: "DELETE",
      signal,
    });
  }

  /**
   * Create a consistent tar backup bundle. A shallow bundle keeps only the
   * database snapshot and originals, omitting renditions.
   * @param {import("./types.js").CreateBackupOptions & {signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").CreatedBackup>}
   */
  async createBackup({ shallow = false, signal } = {}) {
    const query = shallow ? "?shallow=true" : "";
    const response = await this.#send(`/api/v1/backups${query}`, {
      method: "POST",
      signal,
    });
    return readJson(response);
  }

  /**
   * List stored backup bundles, newest first.
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").BackupsResponse>}
   */
  async listBackups({ signal } = {}) {
    return this.#getJson("/api/v1/backups", signal);
  }

  /**
   * Stream one stored backup archive. Returns the raw Response so large
   * bundles can be piped without buffering in memory; pass `headers` for
   * conditional or byte-range requests.
   * @param {string} id
   * @param {{headers?: import("./types.js").AtlasHeaders, signal?: AbortSignal}} [options]
   * @returns {Promise<Response>}
   */
  async downloadBackup(id, { headers, signal } = {}) {
    return this.#send(`/api/v1/backups/${encodePathPart(id)}/archive`, {
      headers,
      allowStatuses: [304],
      signal,
    });
  }

  /**
   * Remove one stored backup bundle.
   * @param {string} id
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<void>}
   */
  async deleteBackup(id, { signal } = {}) {
    await this.#send(`/api/v1/backups/${encodePathPart(id)}`, {
      method: "DELETE",
      signal,
    });
  }

  /**
   * Upload a backup archive for validation. Nothing live is changed; the
   * report carries the `upload_id` to pass to `applyRestore()`.
   * @param {import("./types.js").AtlasBody} body
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").RestoreReport>}
   */
  async uploadRestore(body, { signal } = {}) {
    const response = await this.#send("/api/v1/backups/restore", {
      method: "POST",
      headers: { "Content-Type": "application/x-tar" },
      body,
      signal,
    });
    return readJson(response);
  }

  /**
   * Replace the live database and media with a previously validated restore
   * upload. The caller must have uploaded the bundle with `uploadRestore()`.
   * @param {string} uploadId
   * @param {{signal?: AbortSignal}} [options]
   * @returns {Promise<import("./types.js").AppliedRestore>}
   */
  async applyRestore(uploadId, { signal } = {}) {
    const response = await this.#send(
      `/api/v1/backups/restore/${encodePathPart(uploadId)}/apply`,
      { method: "POST", signal },
    );
    return readJson(response);
  }

  /**
   * Public original URL for one asset, using this client's media base.
   * @param {string} id
   * @returns {string}
   */
  originalUrl(id) {
    return buildMediaOriginalUrl({ id, mediaBaseUrl: this.mediaBaseUrl });
  }

  /**
   * Public rendition URL for one asset, using this client's media base.
   * @param {{id: string, width: number, generation?: number, format?: import("./types.js").RenditionFormat}} options
   * @returns {string}
   */
  mediaUrl(options) {
    return buildMediaUrl({ ...options, mediaBaseUrl: this.mediaBaseUrl });
  }

  /**
   * Public poster URL for one animation, using this client's media base.
   * @param {{id: string, width: number, generation?: number, format?: import("./types.js").RenditionFormat}} options
   * @returns {string}
   */
  posterUrl(options) {
    return buildMediaPosterUrl({ ...options, mediaBaseUrl: this.mediaBaseUrl });
  }

  /**
   * Build a srcset from an asset's renditions, using this client's media base.
   * @param {import("./types.js").SrcsetEntry[]} entries
   * @returns {string}
   */
  buildSrcset(entries) {
    return buildMediaSrcset(entries, { mediaBaseUrl: this.mediaBaseUrl });
  }

  /**
   * Fetch a public original as a raw Response without sending the API token.
   * Accepts headers for conditional and byte-range requests. Redirects are
   * not followed; configure `mediaBaseUrl` at the final endpoint.
   * @param {string} id
   * @param {{headers?: import("./types.js").AtlasHeaders, signal?: AbortSignal}} [options]
   * @returns {Promise<Response>}
   */
  async fetchOriginal(id, { headers, signal } = {}) {
    return this.#fetchMediaUrl(
      buildMediaOriginalUrl({ id, mediaBaseUrl: this.mediaBaseUrl }),
      { headers, signal },
    );
  }

  /**
   * Fetch a public rendition as a raw Response without sending the API token.
   * Accepts headers for conditional and byte-range requests. Redirects are
   * not followed; configure `mediaBaseUrl` at the final endpoint.
   * @param {{id: string, width: number, generation?: number, format?: import("./types.js").RenditionFormat, headers?: import("./types.js").AtlasHeaders, signal?: AbortSignal}} options
   * @returns {Promise<Response>}
   */
  async fetchMedia({ id, width, generation, format, headers, signal }) {
    return this.#fetchMediaUrl(
      buildMediaUrl({
        id,
        width,
        generation,
        format,
        mediaBaseUrl: this.mediaBaseUrl,
      }),
      { headers, signal },
    );
  }

  /**
   * Fetch a public animation poster as a raw Response without sending the API
   * token. Accepts headers for conditional and byte-range requests. Redirects
   * are not followed; configure `mediaBaseUrl` at the final endpoint.
   * @param {{id: string, width: number, generation?: number, format?: import("./types.js").RenditionFormat, headers?: import("./types.js").AtlasHeaders, signal?: AbortSignal}} options
   * @returns {Promise<Response>}
   */
  async fetchPoster({ id, width, generation, format, headers, signal }) {
    return this.#fetchMediaUrl(
      buildMediaPosterUrl({
        id,
        width,
        generation,
        format,
        mediaBaseUrl: this.mediaBaseUrl,
      }),
      { headers, signal },
    );
  }

  /**
   * Low-level escape hatch. The request path must remain relative to this
   * Atlas base URL; authenticated requests receive the configured bearer token.
   * @param {string} path
   * @param {import("./types.js").RequestOptions} [options]
   * @returns {Promise<Response>}
   */
  request(path, options) {
    return this.#send(path, options);
  }

  /**
   * @param {string} path
   * @param {import("./types.js").RequestOptions} [options]
   */
  #send(path, options) {
    return sendRequest(this.baseUrl, this.token, this.fetch, path, options);
  }

  /**
   * @param {string} url
   * @param {{headers?: import("./types.js").AtlasHeaders, signal?: AbortSignal}} options
   * @returns {Promise<Response>}
   */
  #fetchMediaUrl(url, { headers, signal }) {
    return sendPublicRequest(new URL(url, this.baseUrl.origin), this.fetch, {
      headers,
      signal,
    });
  }

  /** @param {string} path @param {AbortSignal | undefined} signal */
  async #getJson(path, signal) {
    return readJson(await this.#send(path, { signal }));
  }

  /** @param {string} path @param {unknown} value @param {AbortSignal | undefined} signal */
  async #postJson(path, value, signal) {
    return readJson(
      await this.#send(path, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(value),
        signal,
      }),
    );
  }

  /** @param {string} path @param {unknown} value @param {AbortSignal | undefined} signal */
  async #putJson(path, value, signal) {
    return readJson(
      await this.#send(path, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(value),
        signal,
      }),
    );
  }

  /** @param {string} path @param {unknown} value @param {AbortSignal | undefined} signal */
  async #patchJson(path, value, signal) {
    return readJson(
      await this.#send(path, {
        method: "PATCH",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(value),
        signal,
      }),
    );
  }

  /** @param {string} path @param {AbortSignal | undefined} signal */
  async #deleteJson(path, signal) {
    return readJson(await this.#send(path, { method: "DELETE", signal }));
  }
}

/**
 * @param {import("./types.js").AssetKind} kind
 */
function collectionFor(kind) {
  if (!Object.hasOwn(COLLECTIONS, kind)) {
    throw new TypeError('kind must be "image", "document" or "animation".');
  }
  return COLLECTIONS[kind];
}

/**
 * @param {import("./types.js").ConvertibleKind} kind
 */
function convertibleCollectionFor(kind) {
  if (kind !== "image" && kind !== "animation") {
    throw new TypeError('kind must be "image" or "animation".');
  }
  return COLLECTIONS[kind];
}

/**
 * @param {import("./types.js").AssetKind} kind
 * @param {string} id
 */
function assetPath(kind, id) {
  return `/api/v1/${collectionFor(kind)}/${encodePathPart(id)}`;
}

/**
 * @param {string} value
 */
function encodePathPart(value) {
  if (typeof value !== "string" || value.length === 0) {
    throw new TypeError("Atlas path identifiers must be non-empty strings.");
  }
  return encodeURIComponent(value);
}

/**
 * Percent-encode UTF-8 filename bytes for the upload metadata header. Keep the
 * RFC 8187 attr-char set literal; encode %, whitespace, non-ASCII and controls.
 * @param {string} filename
 */
function encodeFilename(filename) {
  const bytes = new TextEncoder().encode(filename);
  let encoded = "";
  for (const byte of bytes) {
    if (
      (byte >= 0x41 && byte <= 0x5a) ||
      (byte >= 0x61 && byte <= 0x7a) ||
      (byte >= 0x30 && byte <= 0x39) ||
      "!#$&+-.^_`|~".includes(String.fromCharCode(byte))
    ) {
      encoded += String.fromCharCode(byte);
    } else {
      encoded += `%${byte.toString(16).toUpperCase().padStart(2, "0")}`;
    }
  }
  return encoded;
}
