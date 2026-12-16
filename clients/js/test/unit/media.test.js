import assert from "node:assert/strict";
import test from "node:test";

import { buildSrcset, mediaUrl, originalUrl, posterUrl } from "../../src/media.js";

test("rendition URLs encode generation and explicit format", () => {
  assert.equal(
    mediaUrl({
      id: "asset-id",
      width: 640,
      generation: 3,
      format: "webp",
    }),
    "/media/asset-id/w640?g=3&format=webp",
  );
});

test("poster URLs address an animation's still first frame", () => {
  assert.equal(
    posterUrl({
      id: "asset-id",
      width: 640,
      generation: 2,
      format: "png",
    }),
    "/media/asset-id/poster/w640?g=2&format=png",
  );
  assert.equal(
    posterUrl({
      id: "asset-id",
      width: 320,
      mediaBaseUrl: "https://cdn.example/",
    }),
    "https://cdn.example/media/asset-id/poster/w320",
  );
  assert.throws(
    () => posterUrl({ id: "x", width: 10, format: /** @type {any} */ ("gif") }),
    /Unsupported rendition format/,
  );
});

test("media URL helpers can add a separate public base", () => {
  assert.equal(
    originalUrl({ id: "asset-id", mediaBaseUrl: "https://cdn.example/" }),
    "https://cdn.example/media/asset-id/original",
  );
  assert.equal(
    mediaUrl({
      id: "asset-id",
      width: 320,
      mediaBaseUrl: "https://cdn.example",
    }),
    "https://cdn.example/media/asset-id/w320",
  );
});

test("srcset descriptors use actual rendition width rather than profile width", () => {
  assert.equal(
    buildSrcset([{ width: 500, url: "/media/asset-id/w640?g=2" }]),
    "/media/asset-id/w640?g=2 500w",
  );
});

test("srcset keeps one candidate per actual width", () => {
  assert.equal(
    buildSrcset([
      { width: 320, url: "/media/asset-id/w320?g=1" },
      { width: 500, url: "/media/asset-id/w640?g=1" },
      { width: 500, url: "/media/asset-id/w960?g=1" },
    ]),
    "/media/asset-id/w320?g=1 320w, /media/asset-id/w640?g=1 500w",
  );
});

test("media helpers reject invalid widths, generations and formats", () => {
  assert.throws(() => mediaUrl({ id: "x", width: 0 }), /width must/);
  assert.throws(
    () => mediaUrl({ id: "x", width: 10, generation: -1 }),
    /generation must/,
  );
  assert.throws(
    () =>
      mediaUrl({
        id: "x",
        width: 10,
        format: /** @type {import("../../src/types.js").RenditionFormat} */ (
          /** @type {unknown} */ ("gif")
        ),
      }),
    /Unsupported rendition format/,
  );
});
