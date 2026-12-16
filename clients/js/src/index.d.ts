export type * from "./types.d.ts";

/**
 * Tell whether an async upload returned an accepted job handle rather than an
 * immediately available asset (for example, because Atlas deduplicated it).
 * @param {import("./types.d.ts").Asset | import("./types.d.ts").UploadAccepted} value
 * @returns {value is import("./types.d.ts").UploadAccepted}
 */
export function isUploadAccepted(value: import("./types.d.ts").Asset | import("./types.d.ts").UploadAccepted): value is import("./types.d.ts").UploadAccepted;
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
     * @param {import("./types.d.ts").AtlasClientOptions} options
     */
    constructor(options: import("./types.d.ts").AtlasClientOptions);
    baseUrl: URL;
    mediaBaseUrl: string | URL;
    token: string | (() => string | Promise<string>) | undefined;
    fetch: typeof fetch;
    api: number | undefined;
    minAtlasVersion: string | undefined;
    /**
     * Read `/healthz` without authentication. It touches no database.
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").HealthResponse>}
     */
    healthz({ signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").HealthResponse>;
    /**
     * Read `/readyz` without authentication. A 503 is a valid readiness answer.
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").ReadyResponse>}
     */
    ready({ signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").ReadyResponse>;
    /**
     * Check compatibility against this client's defaults or configured contract.
     * @param {import("./types.d.ts").ReadyResponse} readyResponse
     * @returns {true}
     */
    assertCompatible(readyResponse: import("./types.d.ts").ReadyResponse): true;
    /** @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").SummaryResponse>} */
    summary({ signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").SummaryResponse>;
    /** @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").FormatsResponse>} */
    formats({ signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").FormatsResponse>;
    /**
     * Read the served OpenAPI 3.1 document without authentication.
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").OpenApiDocument>}
     */
    openapi({ signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").OpenApiDocument>;
    /**
     * List upload, re-render, and prune jobs.
     * @param {import("./types.d.ts").JobListOptions & {signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").JobListResponse>}
     */
    listJobs(options?: import("./types.d.ts").JobListOptions & {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").JobListResponse>;
    /**
     * Read the unified summary for any async job family.
     * @param {string} jobId
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").JobSummary>}
     */
    job(jobId: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").JobSummary>;
    /**
     * Cancel a queued or running job. Already-cancelled jobs are idempotent.
     * @param {string} jobId
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").JobSummary>}
     */
    cancelJob(jobId: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").JobSummary>;
    /**
     * @param {import("./types.d.ts").AssetKind} kind
     * @param {import("./types.d.ts").ListOptions & {signal?: AbortSignal}} [options]
     */
    list(kind: import("./types.d.ts").AssetKind, options?: import("./types.d.ts").ListOptions & {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").ListResponse>;
    /**
     * @param {import("./types.d.ts").AssetKind} kind
     * @param {string} id
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").Asset>}
     */
    get(kind: import("./types.d.ts").AssetKind, id: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").Asset>;
    /**
     * Return null only when Atlas reports `asset_not_found`.
     * @param {import("./types.d.ts").AssetKind} kind
     * @param {string} id
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").Asset | null>}
     */
    find(kind: import("./types.d.ts").AssetKind, id: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").Asset | null>;
    /**
     * Upload the raw file body. Atlas validates content type and bytes.
     * @param {import("./types.d.ts").AssetKind} kind
     * @param {import("./types.d.ts").AtlasBody} body
     * @param {{filename?: string, contentType?: string, signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").Asset>}
     */
    upload(kind: import("./types.d.ts").AssetKind, body: import("./types.d.ts").AtlasBody, options?: {
        filename?: string;
        contentType?: string;
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").Asset>;
    /**
     * Upload an image or animation with detached conversion. A deduplicated
     * response may be an asset immediately; otherwise the caller receives a job
     * handle.
     * @param {import("./types.d.ts").ConvertibleKind} kind
     * @param {import("./types.d.ts").AtlasBody} body
     * @param {{filename?: string, contentType?: string, signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").Asset | import("./types.d.ts").UploadAccepted>}
     */
    uploadAsync(kind: import("./types.d.ts").ConvertibleKind, body: import("./types.d.ts").AtlasBody, options?: {
        filename?: string;
        contentType?: string;
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").Asset | import("./types.d.ts").UploadAccepted>;
    /** @param {string} jobId @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").UploadJob>} */
    uploadJob(jobId: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").UploadJob>;
    /**
     * Add missing profiles, or re-encode into a new generation.
     * @param {string} id
     * @param {{kind?: import("./types.d.ts").ConvertibleKind, reEncode?: boolean, signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").RenditionRefresh>}
     */
    renditions(id: string, { kind, reEncode, signal }?: {
        kind?: import("./types.d.ts").ConvertibleKind;
        reEncode?: boolean;
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").RenditionRefresh>;
    /**
     * Re-render a page or explicit selection synchronously.
     * @param {import("./types.d.ts").ReRenderOptions & {signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").ReRenderResult>}
     */
    reRender(options?: import("./types.d.ts").ReRenderOptions & {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").ReRenderResult>;
    /**
     * Start a detached re-render job. For a whole-collection walk, `next` is the
     * cursor for the following job when more than 1000 images remain.
     * @param {import("./types.d.ts").ReRenderOptions & {signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").ReRenderStarted>}
     */
    reRenderAsync(options?: import("./types.d.ts").ReRenderOptions & {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").ReRenderStarted>;
    /** @param {string} jobId @param {{kind?: import("./types.d.ts").ConvertibleKind, signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").ReRenderJob>} */
    reRenderJob(jobId: string, { kind, signal }?: {
        kind?: import("./types.d.ts").ConvertibleKind;
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").ReRenderJob>;
    /**
     * Report what pruning would remove, without changing anything.
     * @param {import("./types.d.ts").PruneOptions & {signal?: AbortSignal}} options
     * @returns {Promise<import("./types.d.ts").PruneDryRun>}
     */
    pruneRenditionsDryRun(options: import("./types.d.ts").PruneOptions & {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").PruneDryRun>;
    /**
     * Start a detached job that deletes what `pruneRenditionsDryRun()` reports.
     * @param {import("./types.d.ts").PruneOptions & {signal?: AbortSignal}} options
     * @returns {Promise<import("./types.d.ts").PruneStarted>}
     */
    pruneRenditions(options: import("./types.d.ts").PruneOptions & {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").PruneStarted>;
    /** @param {string} jobId @param {{kind?: import("./types.d.ts").ConvertibleKind, signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").PruneJob>} */
    pruneRenditionsJob(jobId: string, { kind, signal }?: {
        kind?: import("./types.d.ts").ConvertibleKind;
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").PruneJob>;
    /** @param {string[]} ids @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").StateResponse>} */
    states(ids: string[], { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").StateResponse>;
    /** @param {string[]} hashes @param {{kind?: import("./types.d.ts").AssetKind, signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").ByHashResponse>} */
    byHash(hashes: string[], { kind, signal }?: {
        kind?: import("./types.d.ts").AssetKind;
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").ByHashResponse>;
    /**
     * @param {import("./types.d.ts").AssetKind} kind
     * @param {import("./types.d.ts").BulkAction} action
     * @param {string[]} ids
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").ActionsResponse>}
     */
    actions(kind: import("./types.d.ts").AssetKind, action: import("./types.d.ts").BulkAction, ids: string[], { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").ActionsResponse>;
    /** @param {import("./types.d.ts").AssetKind} kind @param {string} id @param {{signal?: AbortSignal}} [options] */
    delete(kind: import("./types.d.ts").AssetKind, id: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<void>;
    /** @param {import("./types.d.ts").AssetKind} kind @param {string} id @param {{signal?: AbortSignal}} [options] */
    restore(kind: import("./types.d.ts").AssetKind, id: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<void>;
    /** @param {import("./types.d.ts").AssetKind} kind @param {string} id @param {boolean} pinned @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").Asset>} */
    pin(kind: import("./types.d.ts").AssetKind, id: string, pinned: boolean, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").Asset>;
    /** @param {import("./types.d.ts").AssetKind} kind @param {string} id @param {string | null} filename @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").Asset>} */
    rename(kind: import("./types.d.ts").AssetKind, id: string, filename: string | null, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").Asset>;
    /** @param {import("./types.d.ts").AssetKind} kind @param {string} id @param {string | null} data @param {{signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").Asset>} */
    setData(kind: import("./types.d.ts").AssetKind, id: string, data: string | null, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").Asset>;
    /** @param {{limit?: number, offset?: number, signal?: AbortSignal}} [options] @returns {Promise<import("./types.d.ts").TrashResponse>} */
    trash({ limit, offset, signal }?: {
        limit?: number;
        offset?: number;
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").TrashResponse>;
    /**
     * Read the effective deployment settings and the fields the API manages.
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").SettingsResponse>}
     */
    settings({ signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").SettingsResponse>;
    /**
     * Apply a partial settings update. Startup-only fields are not accepted.
     * @param {import("./types.d.ts").SettingsPatch} patch
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").SettingsResponse>}
     */
    updateSettings(patch: import("./types.d.ts").SettingsPatch, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").SettingsResponse>;
    /**
     * Drop API-managed settings so the operator file and environment win again.
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").SettingsResponse>}
     */
    deleteSettings({ signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").SettingsResponse>;
    /**
     * Create a replacement token. The secret is returned once and cannot be read
     * again; create the replacement before revoking the old id.
     * @param {import("./types.d.ts").CreateTokenOptions & {signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").CreatedToken>}
     */
    createToken(options?: import("./types.d.ts").CreateTokenOptions & {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").CreatedToken>;
    /**
     * List token metadata, including revoked and expired tokens. Secrets and
     * hashes are never returned.
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").TokenListResponse>}
     */
    listTokens({ signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").TokenListResponse>;
    /**
     * Revoke one token by its public id.
     * @param {string} id
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<void>}
     */
    revokeToken(id: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<void>;
    /**
     * Create a consistent tar backup bundle. A shallow bundle keeps only the
     * database snapshot and originals, omitting renditions.
     * @param {import("./types.d.ts").CreateBackupOptions & {signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").CreatedBackup>}
     */
    createBackup({ shallow, signal }?: import("./types.d.ts").CreateBackupOptions & {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").CreatedBackup>;
    /**
     * List stored backup bundles, newest first.
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").BackupsResponse>}
     */
    listBackups({ signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").BackupsResponse>;
    /**
     * Stream one stored backup archive. Returns the raw Response so large
     * bundles can be piped without buffering in memory; pass `headers` for
     * conditional or byte-range requests.
     * @param {string} id
     * @param {{headers?: import("./types.d.ts").AtlasHeaders, signal?: AbortSignal}} [options]
     * @returns {Promise<Response>}
     */
    downloadBackup(id: string, { headers, signal }?: {
        headers?: import("./types.d.ts").AtlasHeaders;
        signal?: AbortSignal;
    }): Promise<Response>;
    /**
     * Remove one stored backup bundle.
     * @param {string} id
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<void>}
     */
    deleteBackup(id: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<void>;
    /**
     * Upload a backup archive for validation. Nothing live is changed; the
     * report carries the `upload_id` to pass to `applyRestore()`.
     * @param {import("./types.d.ts").AtlasBody} body
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").RestoreReport>}
     */
    uploadRestore(body: import("./types.d.ts").AtlasBody, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").RestoreReport>;
    /**
     * Replace the live database and media with a previously validated restore
     * upload. The caller must have uploaded the bundle with `uploadRestore()`.
     * @param {string} uploadId
     * @param {{signal?: AbortSignal}} [options]
     * @returns {Promise<import("./types.d.ts").AppliedRestore>}
     */
    applyRestore(uploadId: string, { signal }?: {
        signal?: AbortSignal;
    }): Promise<import("./types.d.ts").AppliedRestore>;
    /**
     * Public original URL for one asset, using this client's media base.
     * @param {string} id
     * @returns {string}
     */
    originalUrl(id: string): string;
    /**
     * Public rendition URL for one asset, using this client's media base.
     * @param {{id: string, width: number, generation?: number, format?: import("./types.d.ts").RenditionFormat}} options
     * @returns {string}
     */
    mediaUrl(options: {
        id: string;
        width: number;
        generation?: number;
        format?: import("./types.d.ts").RenditionFormat;
    }): string;
    /**
     * Public poster URL for one animation, using this client's media base.
     * @param {{id: string, width: number, generation?: number, format?: import("./types.d.ts").RenditionFormat}} options
     * @returns {string}
     */
    posterUrl(options: {
        id: string;
        width: number;
        generation?: number;
        format?: import("./types.d.ts").RenditionFormat;
    }): string;
    /**
     * Build a srcset from an asset's renditions, using this client's media base.
     * @param {import("./types.d.ts").SrcsetEntry[]} entries
     * @returns {string}
     */
    buildSrcset(entries: import("./types.d.ts").SrcsetEntry[]): string;
    /**
     * Fetch a public original as a raw Response without sending the API token.
     * Accepts headers for conditional and byte-range requests. Redirects are
     * not followed; configure `mediaBaseUrl` at the final endpoint.
     * @param {string} id
     * @param {{headers?: import("./types.d.ts").AtlasHeaders, signal?: AbortSignal}} [options]
     * @returns {Promise<Response>}
     */
    fetchOriginal(id: string, { headers, signal }?: {
        headers?: import("./types.d.ts").AtlasHeaders;
        signal?: AbortSignal;
    }): Promise<Response>;
    /**
     * Fetch a public rendition as a raw Response without sending the API token.
     * Accepts headers for conditional and byte-range requests. Redirects are
     * not followed; configure `mediaBaseUrl` at the final endpoint.
     * @param {{id: string, width: number, generation?: number, format?: import("./types.d.ts").RenditionFormat, headers?: import("./types.d.ts").AtlasHeaders, signal?: AbortSignal}} options
     * @returns {Promise<Response>}
     */
    fetchMedia({ id, width, generation, format, headers, signal }: {
        id: string;
        width: number;
        generation?: number;
        format?: import("./types.d.ts").RenditionFormat;
        headers?: import("./types.d.ts").AtlasHeaders;
        signal?: AbortSignal;
    }): Promise<Response>;
    /**
     * Fetch a public animation poster as a raw Response without sending the API
     * token. Accepts headers for conditional and byte-range requests. Redirects
     * are not followed; configure `mediaBaseUrl` at the final endpoint.
     * @param {{id: string, width: number, generation?: number, format?: import("./types.d.ts").RenditionFormat, headers?: import("./types.d.ts").AtlasHeaders, signal?: AbortSignal}} options
     * @returns {Promise<Response>}
     */
    fetchPoster({ id, width, generation, format, headers, signal }: {
        id: string;
        width: number;
        generation?: number;
        format?: import("./types.d.ts").RenditionFormat;
        headers?: import("./types.d.ts").AtlasHeaders;
        signal?: AbortSignal;
    }): Promise<Response>;
    /**
     * Low-level escape hatch. The request path must remain relative to this
     * Atlas base URL; authenticated requests receive the configured bearer token.
     * @param {string} path
     * @param {import("./types.d.ts").RequestOptions} [options]
     * @returns {Promise<Response>}
     */
    request(path: string, options?: import("./types.d.ts").RequestOptions): Promise<Response>;
    #private;
}

export class AtlasError extends Error {
    /**
     * @param {string} message
     * @param {{status: number | null, code: import("./types.d.ts").AtlasErrorCode, body?: unknown, method?: string, url?: string, cause?: unknown}} details
     */
    constructor(message: string, details: {
        status: number | null;
        code: import("./types.d.ts").AtlasErrorCode;
        body?: unknown;
        method?: string;
        url?: string;
        cause?: unknown;
    });
    status: number | null;
    code: import("./types.d.ts").AtlasErrorCode;
    body: unknown;
    method: string | undefined;
    url: string | undefined;
}

/**
 * Check the API marker and minimum server version reported by `/readyz`.
 * Readiness itself is intentionally left to the caller.
 *
 * @param {{api?: number, version?: string}} ready
 * @param {{api?: number, minAtlasVersion?: string}} [options]
 * @returns {true}
 */
export function assertCompatible(ready: {
    api?: number;
    version?: string;
}, { api, minAtlasVersion }?: {
    api?: number;
    minAtlasVersion?: string;
}): true;
export const ATLAS_API: 5;
export const MIN_ATLAS_VERSION: "0.1.0-alpha.6";
