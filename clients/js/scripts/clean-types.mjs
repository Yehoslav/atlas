import { rm } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const sourceDir = fileURLToPath(new URL("../src/", import.meta.url));
for (const file of [
  "client.d.ts",
  "compatibility.d.ts",
  "errors.d.ts",
  "http.d.ts",
  "index.d.ts",
  "media.d.ts",
  "types.d.ts",
]) {
  await rm(path.join(sourceDir, file), { force: true });
}
