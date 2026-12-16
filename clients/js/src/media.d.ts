/**
 * Types exported by the standalone media entrypoint.
 * @typedef {import("./types.d.ts").RenditionFormat} RenditionFormat
 * @typedef {import("./types.d.ts").SrcsetEntry} SrcsetEntry
 */
/**
 * Build a public original media URL.
 *
 * @param {{id: string, mediaBaseUrl?: string | URL}} options
 * @returns {string}
 */
export function originalUrl({ id, mediaBaseUrl }: {
    id: string;
    mediaBaseUrl?: string | URL;
}): string;
/**
 * Build a public rendition URL. Generation and format parameters are optional;
 * generation pins immutable rendition bytes, while format overrides negotiation.
 *
 * @param {{id: string, width: number, generation?: number, format?: import("./types.d.ts").RenditionFormat, mediaBaseUrl?: string | URL}} options
 * @returns {string}
 */
export function mediaUrl({ id, width, generation, format, mediaBaseUrl, }: {
    id: string;
    width: number;
    generation?: number;
    format?: import("./types.d.ts").RenditionFormat;
    mediaBaseUrl?: string | URL;
}): string;
/**
 * Build a public poster URL for an animation. The poster is the still first
 * frame, a separate object from the animation's animated renditions.
 *
 * @param {{id: string, width: number, generation?: number, format?: import("./types.d.ts").RenditionFormat, mediaBaseUrl?: string | URL}} options
 * @returns {string}
 */
export function posterUrl({ id, width, generation, format, mediaBaseUrl, }: {
    id: string;
    width: number;
    generation?: number;
    format?: import("./types.d.ts").RenditionFormat;
    mediaBaseUrl?: string | URL;
}): string;
/**
 * Build `srcset` from an asset's renditions. The descriptor is the actual
 * output width, not the requested profile width, and profiles that resolve to
 * the same width share one candidate.
 *
 * @param {import("./types.d.ts").SrcsetEntry[]} entries
 * @param {{mediaBaseUrl?: string | URL}} [options]
 * @returns {string}
 */
export function buildSrcset(entries: import("./types.d.ts").SrcsetEntry[], { mediaBaseUrl }?: {
    mediaBaseUrl?: string | URL;
}): string;
/**
 * Types exported by the standalone media entrypoint.
 */
export type RenditionFormat = import("./types.d.ts").RenditionFormat;
/**
 * Types exported by the standalone media entrypoint.
 */
export type SrcsetEntry = import("./types.d.ts").SrcsetEntry;
