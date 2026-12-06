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
export const ATLAS_API: 2;
export const MIN_ATLAS_VERSION: "0.1.0-alpha.5";
