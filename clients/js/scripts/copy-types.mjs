import { copyFile, readFile, readdir, rm, writeFile } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const packageRoot = fileURLToPath(new URL("../", import.meta.url));
const generatedDir = path.join(packageRoot, "types");
const sourceDir = path.join(packageRoot, "src");
for (const file of await readdir(generatedDir)) {
  if (!file.endsWith(".d.ts") || file === "index.d.ts" || file === "http.d.ts") {
    continue;
  }
  await copyFile(path.join(generatedDir, file), path.join(sourceDir, file));
}
for (const file of await readdir(sourceDir)) {
  if (!file.endsWith(".d.ts") || file === "index.d.ts") continue;
  const fullPath = path.join(sourceDir, file);
  const source = await readFile(fullPath, "utf8");
  const normalized = source.replaceAll('"./types.js"', '"./types.d.ts"');
  if (normalized !== source) await writeFile(fullPath, normalized);
}

const [client, errors, compatibility] = await Promise.all(
  ["client.d.ts", "errors.d.ts", "compatibility.d.ts"].map(
    (file) => readFile(path.join(sourceDir, file), "utf8"),
  ),
);
const errorClassOffset = errors.indexOf("export class AtlasError");
if (errorClassOffset < 0) throw new Error("Generated AtlasError declaration is missing.");
const errorClass = errors.slice(errorClassOffset);
await writeFile(
  path.join(sourceDir, "index.d.ts"),
  `export type * from "./types.d.ts";\n\n${client}\n${errorClass}\n${compatibility}`,
);
await rm(generatedDir, { recursive: true, force: true });
