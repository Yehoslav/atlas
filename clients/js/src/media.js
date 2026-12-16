/* @ts-self-types="./media.d.ts" */

const FORMATS = new Set(["jxl", "avif", "webp", "jpeg", "png"]);

/**
 * Types exported by the standalone media entrypoint.
 * @typedef {import("./types.js").RenditionFormat} RenditionFormat
 * @typedef {import("./types.js").SrcsetEntry} SrcsetEntry
 */

/**
 * Build a public original media URL.
 *
 * @param {{id: string, mediaBaseUrl?: string | URL}} options
 * @returns {string}
 */
export function originalUrl({ id, mediaBaseUrl = "" }) {
  assertId(id);
  return withBase(mediaBaseUrl, `/media/${encodeURIComponent(id)}/original`);
}

/**
 * Build a public rendition URL. Generation and format parameters are optional;
 * generation pins immutable rendition bytes, while format overrides negotiation.
 *
 * @param {{id: string, width: number, generation?: number, format?: import("./types.js").RenditionFormat, mediaBaseUrl?: string | URL}} options
 * @returns {string}
 */
export function mediaUrl({
  id,
  width,
  generation,
  format,
  mediaBaseUrl = "",
}) {
  return mediaPath({ id, width, generation, format, mediaBaseUrl, poster: false });
}

/**
 * Build a public poster URL for an animation. The poster is the still first
 * frame, a separate object from the animation's animated renditions.
 *
 * @param {{id: string, width: number, generation?: number, format?: import("./types.js").RenditionFormat, mediaBaseUrl?: string | URL}} options
 * @returns {string}
 */
export function posterUrl({
  id,
  width,
  generation,
  format,
  mediaBaseUrl = "",
}) {
  return mediaPath({ id, width, generation, format, mediaBaseUrl, poster: true });
}

/**
 * @param {{id: string, width: number, generation?: number, format?: import("./types.js").RenditionFormat, mediaBaseUrl: string | URL, poster: boolean}} options
 * @returns {string}
 */
function mediaPath({
  id,
  width,
  generation,
  format,
  mediaBaseUrl,
  poster,
}) {
  assertId(id);
  assertPositiveInteger(width, "width");
  if (generation !== undefined) assertPositiveInteger(generation, "generation");
  if (format !== undefined && !FORMATS.has(format)) {
    throw new TypeError(`Unsupported rendition format: ${format}`);
  }
  const query = new URLSearchParams();
  if (generation !== undefined) query.set("g", String(generation));
  if (format !== undefined) query.set("format", format);
  const suffix = query.size ? `?${query}` : "";
  const kind = poster ? "poster/" : "";
  return withBase(
    mediaBaseUrl,
    `/media/${encodeURIComponent(id)}/${kind}w${width}${suffix}`,
  );
}

/**
 * Build `srcset` from an asset's renditions. The descriptor is the actual
 * output width, not the requested profile width, and profiles that resolve to
 * the same width share one candidate.
 *
 * @param {import("./types.js").SrcsetEntry[]} entries
 * @param {{mediaBaseUrl?: string | URL}} [options]
 * @returns {string}
 */
export function buildSrcset(entries, { mediaBaseUrl = "" } = {}) {
  if (!Array.isArray(entries)) {
    throw new TypeError("srcset entries must be an array.");
  }
  const seen = new Set();
  const candidates = [];
  for (const entry of entries) {
    assertPositiveInteger(entry.width, "entry width");
    if (typeof entry.url !== "string" || !entry.url.startsWith("/media/")) {
      throw new TypeError("Each srcset entry must have an Atlas media URL.");
    }
    if (seen.has(entry.width)) continue;
    seen.add(entry.width);
    candidates.push(`${withBase(mediaBaseUrl, entry.url)} ${entry.width}w`);
  }
  return candidates.join(", ");
}

/**
 * @param {string} id
 */
function assertId(id) {
  if (typeof id !== "string" || id.length === 0) {
    throw new TypeError("Asset id must be a non-empty string.");
  }
}

/**
 * @param {number} value
 * @param {string} name
 */
function assertPositiveInteger(value, name) {
  if (!Number.isSafeInteger(value) || value <= 0) {
    throw new TypeError(`${name} must be a positive safe integer.`);
  }
}

/**
 * @param {string | URL} base
 * @param {string} path
 */
function withBase(base, path) {
  const value = String(base);
  if (!value) return path;
  return `${value.replace(/\/+$/, "")}${path}`;
}
