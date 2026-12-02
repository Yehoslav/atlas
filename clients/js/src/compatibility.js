export const ATLAS_API = 2;
export const MIN_ATLAS_VERSION = "0.1.0-alpha.4";

/**
 * Check the API marker and minimum server version reported by `/readyz`.
 * Readiness itself is intentionally left to the caller.
 *
 * @param {{api?: number, version?: string}} ready
 * @param {{api?: number, minAtlasVersion?: string}} [options]
 * @returns {true}
 */
export function assertCompatible(
  ready,
  { api = ATLAS_API, minAtlasVersion = MIN_ATLAS_VERSION } = {},
) {
  if (!ready || typeof ready !== "object") {
    throw new TypeError("A /readyz response is required.");
  }
  if (ready.api !== api) {
    throw new Error(
      `Incompatible Atlas API: expected api ${api}, received ${String(ready.api)}.`,
    );
  }
  if (typeof ready.version !== "string") {
    throw new Error("The /readyz response has no Atlas version.");
  }
  if (compareVersions(ready.version, minAtlasVersion) < 0) {
    throw new Error(
      `Atlas ${ready.version} is older than the minimum supported version ${minAtlasVersion}.`,
    );
  }
  return true;
}

/**
 * Compare numeric SemVer core components and prerelease identifiers.
 *
 * Atlas's current release versions follow SemVer. Build metadata is ignored.
 * @param {string} left
 * @param {string} right
 * @returns {number}
 */
function compareVersions(left, right) {
  const a = parseVersion(left);
  const b = parseVersion(right);
  for (let i = 0; i < 3; i += 1) {
    if (a.core[i] !== b.core[i]) return a.core[i] < b.core[i] ? -1 : 1;
  }
  if (a.prerelease.length === 0 || b.prerelease.length === 0) {
    if (a.prerelease.length === b.prerelease.length) return 0;
    return a.prerelease.length === 0 ? 1 : -1;
  }
  const length = Math.max(a.prerelease.length, b.prerelease.length);
  for (let i = 0; i < length; i += 1) {
    const x = a.prerelease[i];
    const y = b.prerelease[i];
    if (x === undefined || y === undefined) {
      return x === y ? 0 : x === undefined ? -1 : 1;
    }
    if (x === y) continue;
    const xn = /^\d+$/.test(x);
    const yn = /^\d+$/.test(y);
    if (xn && yn) {
      const nx = BigInt(x);
      const ny = BigInt(y);
      return nx < ny ? -1 : 1;
    }
    if (xn !== yn) return xn ? -1 : 1;
    return x < y ? -1 : 1;
  }
  return 0;
}

/**
 * @param {string} version
 */
function parseVersion(version) {
  const match =
    /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$/.exec(
      version,
    );
  if (!match) throw new TypeError(`Invalid semantic version: ${version}`);
  return {
    core: [Number(match[1]), Number(match[2]), Number(match[3])],
    prerelease: match[4] ? match[4].split(".") : [],
  };
}
