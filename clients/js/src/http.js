import { AtlasError, errorFromResponse, networkError } from "./errors.js";

/**
 * Run one HTTP request against the configured Atlas root.
 *
 * @param {string | URL} baseUrl
 * @param {string | (() => string | Promise<string>) | undefined} tokenSource
 * @param {typeof fetch} fetchImpl
 * @param {string} path
 * @param {import("./types.js").RequestOptions} [options]
 * @returns {Promise<Response>}
 */
export async function sendRequest(
  baseUrl,
  tokenSource,
  fetchImpl,
  path,
  options = {},
) {
  const {
    method = "GET",
    headers,
    body,
    signal,
    authenticated = true,
    allowStatuses = [],
  } = options;
  const url = buildApiUrl(baseUrl, path);
  const requestHeaders = new Headers(headers);

  if (authenticated) {
    const token =
      typeof tokenSource === "function" ? await tokenSource() : tokenSource;
    if (typeof token !== "string" || token.length === 0) {
      throw new AtlasError("An Atlas bearer token is required for this request.", {
        status: null,
        code: "missing_token",
        method,
        url: url.href,
      });
    }
    requestHeaders.set("Authorization", `Bearer ${token}`);
  }

  /** @type {RequestInit & {duplex?: "half"}} */
  const init = {
    method,
    headers: requestHeaders,
    signal,
    // A redirect could move an authenticated request to a host the caller did
    // not configure. Atlas API routes do not redirect, and the caller must set
    // the final base URL when a proxy would otherwise redirect.
    redirect: "error",
  };
  if (body !== undefined) init.body = body;
  if (isReadableBody(body)) init.duplex = "half";

  return performRequest(url.href, fetchImpl, init, method, signal, allowStatuses);
}

/**
 * Run one unauthenticated public GET (such as a media read). The bearer token
 * is never attached, redirects are refused, and a 304 conditional response is
 * returned as-is.
 *
 * @param {URL | string} url
 * @param {typeof fetch} fetchImpl
 * @param {{headers?: import("./types.js").AtlasHeaders, signal?: AbortSignal}} [options]
 * @returns {Promise<Response>}
 */
export async function sendPublicRequest(url, fetchImpl, options = {}) {
  const { headers, signal } = options;
  const requestUrl = String(url);
  const requestHeaders = new Headers(headers);
  /** @type {RequestInit} */
  const init = {
    method: "GET",
    headers: requestHeaders,
    signal,
    redirect: "error",
  };
  return performRequest(
    requestUrl,
    fetchImpl,
    init,
    "GET",
    signal,
    [304],
  );
}

/**
 * @param {string} url
 * @param {typeof fetch} fetchImpl
 * @param {RequestInit} init
 * @param {string} method
 * @param {AbortSignal | undefined} signal
 * @param {number[]} allowStatuses
 * @returns {Promise<Response>}
 */
async function performRequest(
  url,
  fetchImpl,
  init,
  method,
  signal,
  allowStatuses,
) {
  let response;
  try {
    response = await fetchImpl(url, init);
  } catch (cause) {
    throw networkError(cause, method, url, signal);
  }
  if (!response.ok && !allowStatuses.includes(response.status)) {
    throw await errorFromResponse(response, method, url);
  }
  return response;
}

/**
 * Construct an API URL and keep it on the configured origin. Routes must be
 * relative to the Atlas base URL; absolute and protocol-relative URLs are
 * rejected so credentials cannot be redirected to another host.
 *
 * @param {string | URL} baseUrl
 * @param {string} path
 */
export function buildApiUrl(baseUrl, path) {
  if (
    typeof path !== "string" ||
    !path.startsWith("/") ||
    path.startsWith("//") ||
    path.includes("\\") ||
    /(^|\/)\.\.?($|\/)/.test(path)
  ) {
    throw new TypeError("Atlas request paths must be absolute API paths.");
  }
  const base = new URL(baseUrl);
  const prefix = base.pathname.replace(/\/+$/, "");
  const route = path.replace(/^\/+/, "");
  const url = new URL(`${prefix}/${route}`, base.origin);
  if (url.origin !== base.origin || !url.pathname.startsWith(`${prefix}/`)) {
    throw new TypeError("Atlas request path escaped the configured base URL.");
  }
  return url;
}

/**
 * @param {unknown} body
 * @returns {boolean}
 */
function isReadableBody(body) {
  const ReadableStreamCtor = /** @type {any} */ (globalThis).ReadableStream;
  return (
    typeof ReadableStreamCtor === "function" &&
    body instanceof ReadableStreamCtor
  );
}

/**
 * @template T
 * @param {Response} response
 * @returns {Promise<T>}
 */
export async function readJson(response) {
  const text = await response.text();
  if (text.length === 0) return /** @type {T} */ (null);
  try {
    return /** @type {T} */ (JSON.parse(text));
  } catch (cause) {
    throw new AtlasError("Atlas returned a non-JSON response.", {
      status: response.status,
      code: "invalid_response",
      body: text,
      url: response.url,
      cause,
    });
  }
}
