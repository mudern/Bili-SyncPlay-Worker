import { spawnSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";

const build = spawnSync("worker-build", ["--release", "--no-opt"], {
  stdio: "inherit",
  env: { ...process.env, CARGO_BUILD_JOBS: process.env.CARGO_BUILD_JOBS ?? "2" },
});
if (build.status !== 0) process.exit(build.status ?? 1);

const entry = new URL("../build/index.js", import.meta.url);
const original = readFileSync(entry, "utf8");
// worker-build emits a source-phase import. The Vite Cloudflare plugin
// packages WASM as a Worker module when imported using its module query.
const code = original.replace(
  /import\s+source\s+(\w+)\s+from\s*["']\.\/index_bg\.wasm["']/,
  'import $1 from "./index_bg.wasm?module"',
);
if (code === original) throw Error("Unexpected worker-build Wasm import");
writeFileSync(entry, code);
