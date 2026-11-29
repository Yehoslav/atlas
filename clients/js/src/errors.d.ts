/**
 * Extract Atlas's JSON error contract, while retaining unexpected response
 * bodies for diagnostics.
 *
 * @param {Response} response
 * @param {string} method
 * @param {string} url
 * @returns {Promise<AtlasError>}
 */
export function errorFromResponse(response: Response, method: string, url: string): Promise<AtlasError>;
/**
 * Wrap a network failure without swallowing AbortSignal cancellation.
 *
 * @param {unknown} cause
 * @param {string} method
 * @param {string} url
 * @param {AbortSignal | undefined} signal
 * @returns {AtlasError}
 */
export function networkError(cause: unknown, method: string, url: string, signal: AbortSignal | undefined): AtlasError;
/**
 * A transport or API error returned by Atlas.
 */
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
