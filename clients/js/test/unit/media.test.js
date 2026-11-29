import assert from "node:assert/strict";
import test from "node:test";

import { buildSrcset, mediaUrl, originalUrl } from "../../src/media.js";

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
    buildSrcset([
      {
        max_width: 640,
        width: 500,
        height: 300,
        url: "/media/asset-id/w640?g=2",
        bytes: { webp: 100 },
      },
    ]),
    "/media/asset-id/w640?g=2 500w",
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
