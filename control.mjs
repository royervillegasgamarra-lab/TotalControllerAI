#!/usr/bin/env node
/**
 * TotalControllerAI CLI Proxy (`control.mjs`)
 * Thin zero-overhead launcher -> `./bin/totalcontrollerai.exe` (<15 ms native Rust).
 */

import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT_DIR = dirname(fileURLToPath(import.meta.url));
const NATIVE_BIN = resolve(
  ROOT_DIR,
  "bin",
  process.platform === "win32" ? "totalcontrollerai.exe" : "totalcontrollerai"
);

if (!existsSync(NATIVE_BIN)) {
  process.stderr.write(
    JSON.stringify({
      ok: false,
      error: `Native binary not found at ${NATIVE_BIN}. Build it first with: cd rust-exoskeleton && cargo build --release -p exo-mcp`,
    }) + "\n"
  );
  process.exit(1);
}

const res = spawnSync(NATIVE_BIN, process.argv.slice(2), {
  stdio: "inherit",
  windowsHide: true,
});

if (res.error) {
  process.stderr.write(JSON.stringify({ ok: false, error: res.error.message }) + "\n");
  process.exit(1);
}
process.exit(res.status ?? 0);
