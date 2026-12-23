#!/usr/bin/env node
/**
 * TotalControllerAI · Reproducible baseline (`benchmarks/baseline-report.mjs`)
 *
 * Runs the same fixed calls on the same synthetic project several times, in a throwaway control
 * root, and reports what each call costs the model as recorded by the engine itself. Sizes,
 * truncations, phases and error signatures must repeat between rounds; latency is shown apart.
 *
 *   node benchmarks/baseline-report.mjs [--bin <exe>] [--rounds 3] [--json <file>]
 */
import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { ExoskeletonMcpClient } from "../integrations/llm-agent-bridge.mjs";

const flag = (name, fallback) => {
  const at = process.argv.indexOf(`--${name}`);
  return at > 0 && process.argv[at + 1] ? process.argv[at + 1] : fallback;
};
const rounds = Math.max(2, Number(flag("rounds", 3)) || 3);
// Timings inside a reply change its size by a few digits; anything beyond this is a real change.
const BYTES_TOLERANCE = 24;

function writeProject(dir) {
  mkdirSync(join(dir, "src"), { recursive: true });
  mkdirSync(join(dir, "tests"), { recursive: true });
  writeFileSync(join(dir, "package.json"), JSON.stringify({ name: "baseline", type: "module" }));
  for (let i = 0; i < 40; i++) {
    const next = (i + 1) % 40;
    writeFileSync(
      join(dir, "src", `mod${i}.ts`),
      `import { fn${next} } from "./mod${next}";\n` +
        `export function fn${i}(n: number): number {\n  return n <= 0 ? ${i} : fn${next}(n - 1);\n}\n`,
    );
  }
  const crate = join(dir, "crate");
  mkdirSync(join(crate, "src"), { recursive: true });
  writeFileSync(
    join(crate, "Cargo.toml"),
    `[package]\nname = "baseline"\nversion = "0.1.0"\nedition = "2021"\n\n[workspace]\n`,
  );
  const tests = Array.from({ length: 60 }, (_, i) => `#[test]\nfn passing_case_number_${i}() {}\n`);
  writeFileSync(join(crate, "src", "lib.rs"), `fn never_used() {}\n${tests.join("")}`);
  writeFileSync(join(dir, "src", "price.mjs"), "export const total = (a, b) => a + b;\n");
  writeFileSync(
    join(dir, "tests", "price.test.mjs"),
    `import test from "node:test";\nimport assert from "node:assert/strict";\n` +
      `import { total } from "../src/price.mjs";\ntest("total", () => assert.equal(total(1, 1), 3));\n`,
  );
}

const CALLS = [
  ["orient", "tca_orient", {}],
  ["map", "tca_code_map", { target: "src" }],
  ["read", "tca_code_map", { target: "src/mod1.ts", mode: "read" }],
  ["localize", "tca_code_localize", { query: "fn7", hops: 2 }],
  ["search", "tca_code_search", { pattern: "fn7" }],
  ["lsp-symbols", "tca_code_lsp", { op: "symbols", file: "src/mod1.ts", preferExternalLsp: false }],
  ["missing-file", "tca_code_map", { target: "src/none.ts", mode: "read" }],
  ["edit-dry", "tca_code_edit_tx", { ops: [{ path: "src/price.mjs", oldText: "a + b", newText: "a - b" }] }],
  ["edit-mismatch", "tca_code_edit_tx", { ops: [{ path: "src/price.mjs", oldText: "zzz", newText: "y" }] }],
  ["exec-long", "tca_sys_and_memory", { domain: "exec", command: `node -e "for(let i=0;i<4000;i++)console.log('line',i)"` }],
  ["exec-fail", "tca_sys_and_memory", { domain: "exec", command: `node -e "process.exit(3)"` }],
  ["exec-tests-pass", "tca_sys_and_memory", { domain: "exec", timeoutMs: 60000, command: "cargo test --offline --manifest-path crate/Cargo.toml" }],
];

async function runRound() {
  const base = mkdtempSync(join(tmpdir(), "tca-baseline-"));
  const repo = join(base, "project");
  writeProject(repo);
  const client = new ExoskeletonMcpClient(flag("bin", undefined), {
    TOTALCONTROLLER_ROOT: join(base, "root"),
    TOTALCONTROLLER_ORB: "0",
    TOTALCONTROLLER_SOUND: "0",
  });
  try {
    await client.connect();
    for (const [, tool, args] of CALLS) await client.callTool(tool, { ws: repo, ...args });
    return readFileSync(join(base, "root", "memory", "trajectories.jsonl"), "utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
  } finally {
    client.close();
    // The engine may need a moment to let go of its files.
    rmSync(base, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
  }
}

const all = [];
for (let i = 0; i < rounds; i++) all.push(await runRound());

const median = (list) => [...list].sort((a, b) => a - b)[Math.floor(list.length / 2)];
const calls = CALLS.map(([label], i) => {
  const seen = all.map((round) => round[i]);
  const bytes = seen.map((r) => r.bytesOut);
  const shape = (r) => JSON.stringify([r.tool, r.ok, r.truncated, r.phase, r.errorSig]);
  return {
    call: label,
    phase: seen[0].phase,
    ok: seen[0].ok,
    bytesIn: median(seen.map((r) => r.bytesIn)),
    rawBytes: median(seen.map((r) => r.rawBytes)),
    bytesOut: median(bytes),
    truncated: seen[0].truncated,
    ...(seen[0].errorSig ? { errorSig: seen[0].errorSig } : {}),
    latencyMs: median(seen.map((r) => r.latencyMs)),
    reproducible:
      seen.every((r) => shape(r) === shape(seen[0])) &&
      Math.max(...bytes) - Math.min(...bytes) <= BYTES_TOLERANCE,
  };
});
const report = {
  engine: all[0][0].engine,
  rounds,
  totalRawBytes: calls.reduce((sum, c) => sum + c.rawBytes, 0),
  totalBytesOut: calls.reduce((sum, c) => sum + c.bytesOut, 0),
  truncations: calls.filter((c) => c.truncated).length,
  reproducible: calls.every((c) => c.reproducible),
  calls,
};
const text = JSON.stringify(report, null, 2);
if (flag("json")) writeFileSync(flag("json"), `${text}\n`);
console.log(text);
process.exitCode = report.reproducible ? 0 : 1;
