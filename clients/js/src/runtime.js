/**
 * Detect an ordinary browser main thread.
 *
 * This is a guardrail against accidentally constructing the token-bearing
 * client in page code. It is not a security boundary: workers, custom runtimes
 * and bundlers can expose different globals, so the token must still stay out
 * of everything the browser receives.
 *
 * @param {any} [globals]
 * @returns {boolean}
 */
export function isBrowserMainThread(globals = globalThis) {
  return (
    typeof globals.window !== "undefined" &&
    typeof globals.document !== "undefined"
  );
}
