#!/usr/bin/env node
// Short coding tasks (`benchmarks/tasks/*.json`) done through the engine.
//   node benchmarks/run-tasks.mjs                      the installed engine
//   node benchmarks/run-tasks.mjs --a old --b new      both, in turns: what is compared is fair
// The last line is JSON: {a: {passed, failed, bytes, ms: [per round]}, b: …}.
// Of a held-out task only its number is said, so that nobody can fit a change to it.

import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, readdirSync, rmSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { performance } from "node:perf_hooks";
import { ExoskeletonMcpClient, EXOSKELETON_BIN } from "../integrations/llm-agent-bridge.mjs";

const option = (name, fallback) => {
  const at = process.argv.indexOf(name);
  return at > 0 ? process.argv[at + 1] : fallback;
};
const dir = join(dirname(fileURLToPath(import.meta.url)), "tasks");
const tasks = readdirSync(dir).filter((f) => f.endsWith(".json")).sort()
  .flatMap((f) => JSON.parse(readFileSync(join(dir, f), "utf8")));
const rounds = Number(option("--rounds", "3"));
const box = mkdtempSync(join(tmpdir(), "tca-tasks-"));

const at = (value, path) => path.split(".").reduce((v, key) => v?.[key], value);

async function attempt(client, task, where) {
  for (const [name, text] of Object.entries(task.files ?? {})) {
    mkdirSync(dirname(join(where, name)), { recursive: true });
    writeFileSync(join(where, name), text);
  }
  const results = [];
  let bytes = 0;
  let ms = 0;
  for (const call of task.calls) {
    const started = performance.now();
    const res = await client.request("tools/call", { name: call.tool, arguments: { ws: where, ...call.args } });
    ms += performance.now() - started;
    const texts = (res.content ?? []).filter((c) => c.type === "text").map((c) => c.text);
    bytes += texts.reduce((n, t) => n + Buffer.byteLength(t), 0);
    let data = null;
    try { data = JSON.parse(texts[0]); } catch { /* plain text */ }
    results.push({ data, text: texts.join("\n") });
  }
  const ok = task.expect.every((e) => {
    if (e.file) {
      const text = existsSync(join(where, e.file)) ? readFileSync(join(where, e.file), "utf8") : "";
      return e.lacks ? !text.includes(e.lacks) : text.includes(e.contains);
    }
    const result = results[e.call ?? results.length - 1];
    if (e.path) return JSON.stringify(at(result.data, e.path)) === JSON.stringify(e.equals);
    return e.lacks ? !result.text.includes(e.lacks) : result.text.includes(e.contains);
  });
  return { ok, bytes, ms };
}

const sides = [["a", option("--a", EXOSKELETON_BIN)]];
if (option("--b")) sides.push(["b", option("--b")]);
const report = {};
const clients = {};
try {
  for (const [side, bin] of sides) {
    clients[side] = new ExoskeletonMcpClient(bin, {
      TOTALCONTROLLER_ROOT: join(box, `home-${side}`),
      TOTALCONTROLLER_ORB: "0",
      TOTALCONTROLLER_CONFIRM: "deny",
    });
    await clients[side].connect();
    report[side] = { passed: 0, failed: [], bytes: 0, ms: [] };
  }
  // The first round warms both up and is not counted in the times.
  for (let round = 0; round <= rounds; round++) {
    for (const [side] of round % 2 ? sides : [...sides].reverse()) {
      let ms = 0;
      for (const [n, task] of tasks.entries()) {
        const where = join(box, `${side}-${round}-${n}`);
        mkdirSync(where, { recursive: true });
        const done = await attempt(clients[side], task, where);
        const name = task.heldOut ? `held-out ${n + 1}` : task.id;
        ms += done.ms;
        if (round === 0) report[side].bytes += done.bytes;
        if (!done.ok && !report[side].failed.includes(name)) report[side].failed.push(name);
      }
      if (round > 0) report[side].ms.push(Math.round(ms));
    }
  }
  for (const [side] of sides) report[side].passed = tasks.length - report[side].failed.length;
} finally {
  for (const client of Object.values(clients)) client.close();
  rmSync(box, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
console.log(JSON.stringify(report));
process.exitCode = Object.values(report).some((r) => r.failed.length) && sides.length === 1 ? 1 : 0;
