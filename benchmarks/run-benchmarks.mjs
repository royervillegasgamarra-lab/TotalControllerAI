#!/usr/bin/env node
/**
 * TotalControllerAI · Full 16-Tool Latency & Efficiency Benchmark (`benchmarks/run-benchmarks.mjs`)
 * Runs strictly on a synthetic temporary repository in OS temp dir (zero personal workspace data).
 */

import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { performance } from "node:perf_hooks";
import { spawnSync } from "node:child_process";
import { ExoskeletonMcpClient } from "../integrations/llm-agent-bridge.mjs";

function measureProcessRssMb(pid) {
  if (!pid) return 0;
  if (process.platform === "win32") {
    const res = spawnSync(
      "powershell",
      ["-NoProfile", "-Command", `(Get-Process -Id ${pid}).WorkingSet64 / 1MB`],
      { windowsHide: true, encoding: "utf8" }
    );
    return Math.round((parseFloat(res.stdout || "0") || 0) * 100) / 100;
  }
  try {
    const status = readFileSync(`/proc/${pid}/status`, "utf8");
    const m = status.match(/^VmRSS:\s+(\d+)\s+kB/m);
    return m ? Math.round((Number(m[1]) / 1024) * 100) / 100 : 0;
  } catch {
    return 0;
  }
}

function stats(arr) {
  const s = [...arr].sort((a, b) => a - b);
  const mean = s.reduce((a, b) => a + b, 0) / Math.max(1, s.length);
  const p50 = s[Math.floor(s.length * 0.5)] ?? 0;
  const p95 = s[Math.min(s.length - 1, Math.floor(s.length * 0.95))] ?? 0;
  return {
    runs: s.length,
    minMs: Math.round(s[0] * 100) / 100,
    p50Ms: Math.round(p50 * 100) / 100,
    p95Ms: Math.round(p95 * 100) / 100,
    meanMs: Math.round(mean * 100) / 100,
  };
}

async function measure(client, label, toolName, args, runs = 5) {
  const times = [];
  let bytes = 0;
  let ok = true;
  let lastErr = null;
  for (let i = 0; i < runs; i++) {
    const t0 = performance.now();
    const res = await client.callTool(toolName, args);
    const dt = performance.now() - t0;
    times.push(dt);
    bytes = Buffer.byteLength(res.text || JSON.stringify(res.data ?? ""), "utf8");
    if (res.isError) {
      ok = false;
      lastErr = (res.text || JSON.stringify(res.data ?? "")).slice(0, 140);
    }
  }
  return { label, tool: toolName, ok, payloadBytes: bytes, ...stats(times), ...(lastErr ? { note: lastErr } : {}) };
}

const sandbox = mkdtempSync(join(tmpdir(), "tca-bench-repo-"));
mkdirSync(join(sandbox, "src", "core"), { recursive: true });
mkdirSync(join(sandbox, "src", "ui"), { recursive: true });
mkdirSync(join(sandbox, "tests"), { recursive: true });

// Build a clean 40-file synthetic TypeScript project for realistic AST/Graph benchmarks
for (let i = 0; i < 36; i++) {
  const prev = i > 0 ? `import { fn${i - 1} } from "./mod${i - 1}";\n` : "";
  writeFileSync(
    join(sandbox, "src", "core", `mod${i}.ts`),
    `${prev}export function fn${i}(x: number): number {\n  return ${i > 0 ? `fn${i - 1}(x) + 1` : "x + 1"};\n}\n`
  );
}
writeFileSync(
  join(sandbox, "src", "core", "pricing.mjs"),
  `export function discount(p) {\n  return p >= 100 ? p - 20 : p;\n}\n`
);
writeFileSync(
  join(sandbox, "tests", "pricing.test.mjs"),
  `import test from "node:test";\nimport assert from "node:assert/strict";\nimport { discount } from "../src/core/pricing.mjs";\ntest("discount", () => { assert.equal(discount(120), 100); assert.equal(discount(50), 50); });\n`
);

const client = new ExoskeletonMcpClient();
await client.connect();

try {
  const tools = await client.listTools();
  const rows = [];

  rows.push(await measure(client, "tca_orient", "tca_orient", { ws: sandbox }, 3));
  // Cold then warm RAM graph cache
  rows.push(await measure(client, "tca_code_localize (cold)", "tca_code_localize", { ws: sandbox, query: "fn18", hops: 2 }, 1));
  rows.push(await measure(client, "tca_code_localize (RAM warm)", "tca_code_localize", { ws: sandbox, query: "fn18", hops: 2 }, 5));
  rows.push(await measure(client, "tca_code_map (skeleton)", "tca_code_map", { ws: sandbox, target: "src/core/mod18.ts", mode: "skeleton" }, 5));
  rows.push(await measure(client, "tca_code_map (read)", "tca_code_map", { ws: sandbox, target: "src/core/mod18.ts", mode: "read", startLine: 1, endLine: 20 }, 5));
  rows.push(await measure(client, "tca_code_map (tree)", "tca_code_map", { ws: sandbox, target: ".", mode: "tree", depth: 3 }, 5));
  rows.push(await measure(client, "tca_code_impact (impact)", "tca_code_impact", { ws: sandbox, query: "src/core/mod10.ts", mode: "impact" }, 5));
  rows.push(await measure(client, "tca_code_impact (repomap)", "tca_code_impact", { ws: sandbox, mode: "repomap", topN: 10 }, 5));
  rows.push(await measure(client, "tca_code_search (rg)", "tca_code_search", { ws: sandbox, pattern: "fn18" }, 3));
  rows.push(await measure(client, "tca_code_edit_tx (dry-run)", "tca_code_edit_tx", { ws: sandbox, apply: false, ops: [{ path: "src/core/mod0.ts", oldText: "x + 1", newText: "x + 2" }] }, 5));
  rows.push(await measure(client, "tca_code_ast_rewrite (dry-run)", "tca_code_ast_rewrite", { ws: sandbox, pattern: "fn0($X)", apply: false }, 3));
  rows.push(await measure(client, "tca_code_verify (falsify)", "tca_code_verify", { ws: sandbox, profile: "falsify", files: ["src/core/pricing.mjs"], targetExpr: "!Number.isFinite(x) || discount(x) <= x", iterations: 48 }, 2));
  rows.push(await measure(client, "tca_code_verify (mutate)", "tca_code_verify", { ws: sandbox, profile: "mutate", files: ["src/core/pricing.mjs"], tests: ["tests/pricing.test.mjs"], maxMutants: 4 }, 1));
  rows.push(await measure(client, "tca_code_verify (bench)", "tca_code_verify", { ws: sandbox, profile: "bench", files: ["src/core/pricing.mjs"], targetExpr: "discount(150)", iterations: 120 }, 2));
  rows.push(await measure(client, "tca_batch (1-turn edit+verify)", "tca_batch", { ws: sandbox, autoTests: false, skipTsc: true, ops: [{ path: "src/core/mod0.ts", oldText: "x + 1", newText: "x + 1" }] }, 2));
  rows.push(await measure(client, "tca_solve (ideate)", "tca_solve", { ws: sandbox, mode: "ideate", query: "fn18", goal: "Optimize call chain" }, 3));
  rows.push(await measure(client, "tca_checkpoint (list)", "tca_checkpoint", { action: "list" }, 5));
  rows.push(await measure(client, "tca_screen_observe (windows)", "tca_screen_observe", { op: "windows" }, 3));
  rows.push(await measure(client, "tca_screen_observe (Windows Native OCR)", "tca_screen_observe", { op: "ocr", limit: 30 }, 2));
  rows.push(await measure(client, "tca_screen_observe (capture PNG 1024px)", "tca_screen_observe", { op: "capture", inlineImage: true, format: "png", maxWidth: 1024 }, 2));
  rows.push(await measure(client, "tca_screen_observe (capture JPEG 768px)", "tca_screen_observe", { op: "capture", inlineImage: true, format: "jpeg", maxWidth: 768 }, 3));
  rows.push(await measure(client, "tca_screen_act (sweep-capture dry-run)", "tca_screen_act", { mode: "dry-run", action: "sweep-capture", views: 4, sweepDx: 160 }, 5));
  rows.push(await measure(client, "tca_screen_act (sequence dry-run)", "tca_screen_act", { mode: "dry-run", action: "sequence", steps: [{ action: "click", x: 100, y: 100 }, { action: "highlight", x: 100, y: 100, w: 60, h: 30 }, { action: "hotkey", keys: "ctrl+s" }] }, 5));
  rows.push(await measure(client, "tca_code_lsp (symbols native/LSP)", "tca_code_lsp", { ws: sandbox, op: "symbols", file: "src/core/mod18.ts", preferExternalLsp: false }, 5));
  rows.push(await measure(client, "tca_sys_and_memory (health)", "tca_sys_and_memory", { domain: "health" }, 5));
  rows.push(await measure(client, "tca_sys_and_memory (graph-query BM25)", "tca_sys_and_memory", { domain: "graph-query", query: "ram desktop" }, 5));
  rows.push(await measure(client, "tca_sys_and_memory (exec)", "tca_sys_and_memory", { ws: sandbox, domain: "exec", shell: "powershell", command: "Write-Output 'OK'" }, 2));
  rows.push(await measure(client, "tca_3d_studio (guide)", "tca_3d_studio", { ws: sandbox, mode: "guide" }, 3));

  const engineRssMb = measureProcessRssMb(client.proc?.pid);

  const out = {
    engine: "TotalControllerAI v3.1.0",
    generatedAt: new Date().toISOString(),
    registeredToolsCount: tools.length,
    engineRssMb,
    benchmarks: rows,
  };
  const outPath = resolve("benchmarks", "results.json");
  writeFileSync(outPath, JSON.stringify(out, null, 2) + "\n", "utf8");
  console.log(JSON.stringify(out, null, 2));
} finally {
  client.close();
  rmSync(sandbox, { recursive: true, force: true });
}
