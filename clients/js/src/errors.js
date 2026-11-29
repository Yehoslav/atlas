/**
 * A transport or API error returned by Atlas.
 */
export class AtlasError extends Error {
  /**
   * @param {string} message
   * @param {{status: number | null, code: import("./types.js").AtlasErrorCode, body?: unknown, method?: string, url?: string, cause?: unknown}} details
   */
  constructor(message, details) {
    super(message, details.cause === undefined ? undefined : { cause: details.cause });
    this.name = "AtlasError";
    this.status = details.status;
    this.code = details.code;
    this.body = details.body;
    this.method = details.method;
    this.url = details.url;
  }
}

/**
 * Extract Atlas's JSON error contract, while retaining unexpected response
 * bodies for diagnostics.
 *
 * @param {Response} response
 * @param {string} method
 * @param {string} url
 * @returns {Promise<AtlasError>}
 */
export async function errorFromResponse(response, method, url) {
  const text = await response.text().catch(() => "");
  let body;
  try {
    body = text ? JSON.parse(text) : undefined;
  } catch {
    body = text || undefined;
  }
  const envelope =
    body && typeof body === "object" && "error" in body
      ? /** @type {{error?: {code?: unknown, message?: unknown}}} */ (body).error
      : undefined;
  const code =
    envelope && typeof envelope.code === "string"
      ? envelope.code
      : `http_${response.status}`;
  const message =
    envelope && typeof envelope.message === "string"
      ? envelope.message
      : `Atlas returned HTTP ${response.status}`;
  return new AtlasError(message, {
    status: response.status,
    code,
    body,
    method,
    url,
  });
}

/**
 * Wrap a network failure without swallowing AbortSignal cancellation.
 *
 * @param {unknown} cause
 * @param {string} method
 * @param {string} url
 * @param {AbortSignal | undefined} signal
 * @returns {AtlasError}
 */
export function networkError(cause, method, url, signal) {
  if (signal?.aborted) {
    throw signal.reason ?? cause;
  }
  if (
    cause instanceof Error &&
    (cause.name === "AbortError" || cause.name === "TimeoutError")
  ) {
    throw cause;
  }
  return new AtlasError("Could not reach the Atlas server.", {
    status: null,
    code: "network_error",
    method,
    url,
    cause,
  });
}
