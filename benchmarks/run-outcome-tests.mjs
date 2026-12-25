#!/usr/bin/env node
/**
 * TotalControllerAI · Empirical Outcome Test Suite (`benchmarks/run-outcome-tests.mjs`)
 * Proves concrete programming outcomes (P1-P5) + Blender 3D Studio outcomes (3D-1 & 3D-2)
 * using 100% synthetic temporary sandboxes (zero personal repository dependencies).
 */

import { mkdtempSync, mkdirSync, writeFileSync, readFileSync, rmSync, existsSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { performance } from "node:perf_hooks";
import { spawnSync } from "node:child_process";
import { ExoskeletonMcpClient, CONTROL_ROOT } from "../integrations/llm-agent-bridge.mjs";

let client = new ExoskeletonMcpClient();
await client.connect();
const sandbox = mkdtempSync(join(tmpdir(), "tca-outcome-suite-"));

try {
  // P1: 5-Bug Detection Outcome (WITHOUT vs WITH TotalControllerAI)
  const p1Dir = join(sandbox, "p1_bugs");
  mkdirSync(join(p1Dir, "src", "server"), { recursive: true });
  mkdirSync(join(p1Dir, "src", "ui"), { recursive: true });
  mkdirSync(join(p1Dir, "tests"), { recursive: true });

  writeFileSync(join(p1Dir, "src", "server", "db.ts"), `import "server-only";\nexport function dbSecret(): string { return "ok"; }\n`);
  writeFileSync(join(p1Dir, "src", "ui", "Widget.tsx"), `"use client";\nimport { dbSecret } from "../server/db";\nexport function Widget() { return dbSecret(); }\n`);
  writeFileSync(join(p1Dir, "src", "pricing.mjs"), `export function applyDiscount(price) {\r\n  if (price >= 100) {\r\n    return price - 20;\r\n  }\r\n  return price;\r\n}\r\n`);
  writeFileSync(join(p1Dir, "tests", "weak.test.mjs"), `import test from "node:test";\nimport assert from "node:assert/strict";\nimport { applyDiscount } from "../src/pricing.mjs";\ntest("weak", () => { assert.equal(applyDiscount(50), 50); });\n`);

  const weakNoEngine = spawnSync(process.execPath, ["--test", "tests/weak.test.mjs"], { cwd: p1Dir, windowsHide: true });
  const p1Mutate = await client.callTool("tca_code_verify", { ws: p1Dir, profile: "mutate", files: ["src/pricing.mjs"], tests: ["tests/weak.test.mjs"], maxMutants: 4 });
  const p1Falsify = await client.callTool("tca_code_verify", { ws: p1Dir, profile: "falsify", files: ["src/pricing.mjs"], targetExpr: "!Number.isFinite(x) || applyDiscount(x) <= 90", seed: 42, iterations: 48 });
  const p1Boundary = await client.callTool("tca_code_localize", { ws: p1Dir, query: "Widget", hops: 1 });
  const p1CrlfEdit = await client.callTool("tca_code_edit_tx", {
    ws: p1Dir,
    apply: true,
    ops: [{ path: "src/pricing.mjs", oldText: "if (price >= 100) {\n  return price - 20;\n}", newText: "if (price >= 100) {\n    return price - 25;\n}" }],
  });
  const p1CrlfPreserved = readFileSync(join(p1Dir, "src", "pricing.mjs"), "utf8").includes("\r\n");
  const p1SyntaxReject = await client.callTool("tca_code_edit_tx", {
    ws: p1Dir,
    apply: true,
    ops: [{ path: "src/pricing.mjs", oldText: "return price;", newText: "return (((;" }],
  });

  const p1Passed =
    weakNoEngine.status === 0 &&
    p1Mutate.data?.oracle?.survived > 0 &&
    p1Falsify.data?.oracle?.falsified === true &&
    p1Falsify.data?.oracle?.minimalCounterexample === 91 &&
    (p1Boundary.data?.result?.boundaryWarnings?.length || 0) >= 1 &&
    p1CrlfEdit.data?.result?.edits?.[0]?.preservedCrlf === true &&
    p1CrlfPreserved &&
    p1SyntaxReject.isError === true;

  // P2: Algorithmic Optimization Outcome (`O(n^2)` -> `O(n)` via `bench` + `falsify`)
  const p2Dir = join(sandbox, "p2_algo");
  mkdirSync(p2Dir, { recursive: true });
  writeFileSync(
    join(p2Dir, "dedup.mjs"),
    `export function hasDupSlow(n) {\n  const arr = Array.from({ length: n }, (_, i) => i);\n  for (let i = 0; i < arr.length; i++) {\n    for (let j = i + 1; j < arr.length; j++) {\n      if (arr[i] === arr[j]) return true;\n    }\n  }\n  return false;\n}\nexport function hasDupFast(n) {\n  const seen = new Set();\n  for (let i = 0; i < n; i++) {\n    if (seen.has(i)) return true;\n    seen.add(i);\n  }\n  return false;\n}\n`
  );
  const benchSlow = await client.callTool("tca_code_verify", { ws: p2Dir, profile: "bench", files: ["dedup.mjs"], targetExpr: "hasDupSlow(360)", iterations: 80 });
  const benchFast = await client.callTool("tca_code_verify", { ws: p2Dir, profile: "bench", files: ["dedup.mjs"], targetExpr: "hasDupFast(360)", iterations: 80 });
  const slowP50 = benchSlow.data?.oracle?.stats?.p50Us || 1;
  const fastP50 = benchFast.data?.oracle?.stats?.p50Us || 1;
  const algoSpeedup = Math.round((slowP50 / Math.max(fastP50, 0.01)) * 100) / 100;
  const p2Falsify = await client.callTool("tca_code_verify", { ws: p2Dir, profile: "falsify", files: ["dedup.mjs"], targetExpr: "!(Number.isInteger(x) && x >= 0 && x <= 40) || hasDupSlow(x) === hasDupFast(x)", iterations: 40 });
  const p2Passed = algoSpeedup >= 3.0 && p2Falsify.data?.oracle?.falsified === false;

  // P3: Anti-Goodhart Tournament Outcome (`tca_solve`)
  const p3Dir = join(sandbox, "p3_solve");
  mkdirSync(p3Dir, { recursive: true });
  writeFileSync(join(p3Dir, "grade.ts"), `export function grade(x: number): string {\n  if (x >= 60) {\n    return "PASS";\n  }\n  return "FAIL";\n}\n`);
  const p3Tourn = await client.callTool("tca_solve", {
    ws: p3Dir,
    mode: "tournament",
    goal: "Simplify grade cleanly without golfing",
    applyWinner: true,
    autoTests: false,
    skipTsc: true,
    candidates: [
      { id: "broken", niche: "bad", ops: [{ path: "grade.ts", oldText: 'return "FAIL";', newText: "return (((;" }] },
      { id: "golfed", niche: "golf", ops: [{ path: "grade.ts", oldText: '  if (x >= 60) {\n    return "PASS";\n  }\n  return "FAIL";', newText: '  return x >= 60 ? (x >= 70 ? (x >= 80 ? "PASS" : "PASS") : "PASS") : "FAIL";' }] },
      { id: "clean", niche: "minimal-footprint", ops: [{ path: "grade.ts", oldText: '  if (x >= 60) {\n    return "PASS";\n  }\n  return "FAIL";', newText: '  return x >= 60 ? "PASS" : "FAIL";' }] },
      { id: "clone", niche: "dup", ops: [{ path: "grade.ts", oldText: '  if (x >= 60) {\n    return "PASS";\n  }\n  return "FAIL";', newText: '  return x >= 60 ? "PASS" : "FAIL";' }] },
    ],
  });
  const p3Passed =
    p3Tourn.data?.winnerId === "clean" &&
    p3Tourn.data?.funnel?.l0Pruned === 2 &&
    (p3Tourn.data?.scoreboard?.find((c) => c.id === "clean")?.fitness?.parsimony || 0) >
      (p3Tourn.data?.scoreboard?.find((c) => c.id === "golfed")?.fitness?.parsimony || 0);

  // P4: Large Synthetic Repo (250 files) Context Savings + RAM Graph Cache Speedup
  const p4Dir = join(sandbox, "p4_scale");
  mkdirSync(join(p4Dir, "src"), { recursive: true });
  mkdirSync(join(p4Dir, "tests"), { recursive: true });
  writeFileSync(join(p4Dir, "src", "kernel.ts"), `export function compileKernel(v: number): number { return v * 2; }\n`);
  for (let i = 0; i < 240; i++) {
    const imp = i % 15 === 0 ? `import { compileKernel } from "./kernel";\nexport const r${i} = compileKernel(${i});\n` : `export const v${i} = ${i};\n`;
    writeFileSync(join(p4Dir, "src", `m${i}.ts`), imp);
  }
  for (let t = 0; t < 8; t++) {
    writeFileSync(join(p4Dir, "tests", `k${t}.test.ts`), `import { compileKernel } from "../src/kernel";\nconsole.log(compileKernel(${t}));\n`);
  }
  const tCold = performance.now();
  await client.callTool("tca_code_localize", { ws: p4Dir, query: "compileKernel", hops: 2 });
  const p4ColdMs = Math.round((performance.now() - tCold) * 100) / 100;
  const tWarm = performance.now();
  const p4Loc = await client.callTool("tca_code_localize", { ws: p4Dir, query: "compileKernel", hops: 2 });
  const p4WarmMs = Math.round((performance.now() - tWarm) * 100) / 100;
  const p4Passed = p4WarmMs < 25 && p4WarmMs < p4ColdMs && (p4Loc.data?.result?.affectedTests?.length || 0) >= 8;

  // P5: Universal Unregistered Project (`createIfMissing` + `read` + `tree` + `exec` + legacy `exo_*` alias)
  const p5Dir = join(sandbox, "p5_universal");
  mkdirSync(p5Dir, { recursive: true });
  const p5Create = await client.callTool("tca_code_edit_tx", {
    ws: p5Dir,
    apply: true,
    ops: [{ path: "tools/calc.py", createIfMissing: true, newText: "print('PY_OUTCOME_OK:' + str(6 * 7))\n" }],
  });
  const p5Read = await client.callTool("tca_code_map", { ws: p5Dir, target: "tools/calc.py", mode: "read", startLine: 1, endLine: 5 });
  const p5Tree = await client.callTool("tca_code_map", { ws: p5Dir, target: ".", mode: "tree", depth: 3 });
  const p5Exec = await client.callTool("tca_sys_and_memory", { ws: p5Dir, domain: "exec", shell: "powershell", command: "Write-Output 'EXEC_OK_42'" });
  const p5Alias = await client.callTool("exo_sys_and_memory", { domain: "health" });
  const p5Passed =
    !p5Create.isError &&
    String(p5Read.data?.text).includes("PY_OUTCOME_OK") &&
    (p5Tree.data?.result?.totalReturned || 0) >= 2 &&
    p5Exec.data?.ok === true &&
    !p5Alias.isError;

  // P6: Serena Symbolic Edit (`symbolName`) + `tca_code_lsp` + LightRAG/Mem0 BM25 Graph Memory
  const p6Dir = join(sandbox, "p6_serena_lsp");
  mkdirSync(p6Dir, { recursive: true });
  writeFileSync(
    join(p6Dir, "math.ts"),
    `export function add(a: number, b: number): number {\n  return a + b;\n}\n\nexport function mul(a: number, b: number): number {\n  return a * b;\n}\n`
  );
  const p6SymEdit = await client.callTool("tca_code_edit_tx", {
    ws: p6Dir,
    apply: true,
    ops: [{ path: "math.ts", symbolName: "mul", newText: "export function mul(a: number, b: number): number {\n  return Math.imul(a, b);\n}" }],
  });
  const p6Lsp = await client.callTool("tca_code_lsp", {
    ws: p6Dir,
    op: "definition",
    file: "math.ts",
    symbol: "mul",
    preferExternalLsp: false,
  });
  await client.callTool("tca_sys_and_memory", {
    domain: "graph-upsert",
    id: "v2-test-entity",
    category: "architecture",
    rule: "Serena symbolic replacement avoids brittle string matching",
    relation: "improves",
    to: "tca_code_edit_tx",
    tags: ["serena", "ast"],
  });
  const p6Graph = await client.callTool("tca_sys_and_memory", {
    domain: "graph-query",
    query: "serena symbolic replacement",
  });
  const p6Passed =
    p6SymEdit.data?.result?.edits?.[0]?.matchStrategy === "serena-symbol-body" &&
    readFileSync(join(p6Dir, "math.ts"), "utf8").includes("Math.imul") &&
    p6Lsp.data?.ok === true &&
    p6Lsp.data?.result?.symbol?.name === "mul" &&
    (p6Graph.data?.matchedEntities?.length || 0) >= 1 &&
    (p6Graph.data?.relatedEdges?.length || 0) >= 1;

  // P7: Triple-Layer Windows Native OCR + CDP Browser (zero mouse hijack) + <=500MB RSS Check
  const p7Ocr = await client.callTool("tca_screen_observe", { op: "ocr", limit: 25 });
  const cdpPort = 9333;
  const p7Launch = await client.callTool("tca_browser", {
    op: "launch",
    port: cdpPort,
    headless: true,
    url: "data:text/html,<title>TCA_CDP_OK</title><button id='go' onclick=\"document.title='CLICKED_OK'\">Run</button>",
  });
  let p7DomOk = false;
  let p7ClickOk = false;
  if (!p7Launch.isError && p7Launch.data?.ok) {
    const dom = await client.callTool("tca_browser", { op: "dom-map", port: cdpPort });
    p7DomOk = dom.data?.ok === true && (dom.data?.count || 0) >= 1;
    const clk = await client.callTool("tca_browser", { op: "click", port: cdpPort, text: "Run" });
    const ev = await client.callTool("tca_browser", { op: "eval", port: cdpPort, script: "document.title" });
    p7ClickOk = clk.data?.ok === true && ev.data?.value === "CLICKED_OK";
    await client.callTool("tca_browser", { op: "close", port: cdpPort }).catch(() => {});
  }
  const rssCheck = spawnSync("powershell", [
    "-NoProfile",
    "-Command",
    `(Get-Process -Id ${client.proc.pid}).WorkingSet64 / 1MB`,
  ], { windowsHide: true, encoding: "utf8" });
  const engineRssMb = Math.round((parseFloat(rssCheck.stdout || "0") || 0) * 100) / 100;
  const p7Passed =
    // Since v5 the reply is compact and counts `lines`; before, `returned`.
    (p7Ocr.data?.lines ?? p7Ocr.data?.returned) >= 0 &&
    Boolean(p7Ocr.data?.language) &&
    p7DomOk &&
    p7ClickOk &&
    engineRssMb > 0 &&
    engineRssMb <= 500;

  // 3D-1 & 3D-2: Marble-Block 3-Pass Sculpting + Silhouette IoU + GLB Export + Rollback
  // In a session of its own: after reading the screen and a page, a script would ask the user.
  client.close();
  client = new ExoskeletonMcpClient();
  await client.connect();
  const d3Dir = join(sandbox, "d3_marble_sculpt");
  mkdirSync(d3Dir, { recursive: true });
  const guideRes = await client.callTool("tca_3d_studio", { ws: d3Dir, mode: "guide" });
  const blenderAvailable = guideRes.data?.blenderBin && !String(guideRes.data.blenderBin).startsWith("not-found");

  let d3_1Passed = true;
  let d3_2Passed = true;
  let d3Details = { skipped: true, reason: "Blender not installed on host" };

  if (blenderAvailable) {
    const pass1Rpc = await client.request("tools/call", {
      name: "tca_3d_studio",
      arguments: {
        ws: d3Dir,
        mode: "sculpt",
        stage: "blockout",
        outBlend: "creature_iter1.blend",
        viewSize: 256,
        script: `
tca_clear_scene()
body = tca_metaball_sculpt([
    {"type": "BALL", "co": (0.0, 0.0, 0.65), "radius": 0.48},
    {"type": "BALL", "co": (0.0, -0.18, 1.15), "radius": 0.30},
    {"type": "ELLIPSOID", "co": (0.0, 0.25, 0.72), "radius": 0.28, "scale": (0.7, 1.3, 0.8)},
], name="BodyMetaball", resolution=0.055)
legs = tca_skin_skeleton(
    verts=[(-0.18, 0.0, 0.32), (-0.18, 0.0, 0.04), (0.18, 0.0, 0.32), (0.18, 0.0, 0.04)],
    edges=[(0, 1), (2, 3)],
    radii=[(0.08, 0.08), (0.06, 0.09), (0.08, 0.08), (0.06, 0.09)],
    name="LegsSkin",
    subdiv=2,
)
beak = tca_curve_loft(
    [(0.0, -0.36, 1.16, 0.11), (0.0, -0.52, 1.14, 0.065), (0.0, -0.66, 1.10, 0.015)],
    name="BeakLoft",
)
import numpy as np
ref_w, ref_h = 256, 256
arr = np.zeros((ref_h, ref_w, 4), dtype=np.float32)
yy, xx = np.mgrid[0:ref_h, 0:ref_w]
body_mask = ((xx - 128) / 52.0) ** 2 + ((yy - 114) / 58.0) ** 2 <= 1.0
head_mask = ((xx - 128) / 34.0) ** 2 + ((yy - 182) / 34.0) ** 2 <= 1.0
legs_mask = ((np.abs(xx - 108) <= 10) & (yy >= 30) & (yy <= 66)) | ((np.abs(xx - 148) <= 10) & (yy >= 30) & (yy <= 66))
arr[body_mask | head_mask | legs_mask] = [0.95, 0.85, 0.45, 1.0]
ref_img = bpy.data.images.new("__RefSil", width=ref_w, height=ref_h, alpha=True)
ref_img.pixels.foreach_set(arr.ravel())
ref_img.filepath_raw = ${JSON.stringify(join(d3Dir, "ref_front.png"))}
ref_img.file_format = 'PNG'
ref_img.save()
bpy.data.images.remove(ref_img)
`,
      },
    });
    const pass1Data = JSON.parse(pass1Rpc.content[0].text);
    const pass1Img = pass1Rpc.content.find((c) => c.type === "image");

    const pass2Rpc = await client.request("tools/call", {
      name: "tca_3d_studio",
      arguments: {
        ws: d3Dir,
        mode: "sculpt",
        stage: "sculpt",
        baseBlend: "creature_iter1.blend",
        outBlend: "creature_iter2.blend",
        referenceImage: "ref_front.png",
        referenceView: "front",
        viewSize: 256,
        script: `
objs = [o for o in bpy.context.scene.objects if o.type == 'MESH']
sculpted = tca_voxel_union(objs, name="MarbleCreature", voxel_size=0.028, smooth_iters=5)
sculpted.scale = (1.28, 1.0, 1.0)
bpy.ops.object.transform_apply(location=False, rotation=False, scale=True)
tca_sculpt_brush(sculpted, center=(0.14, -0.32, 1.22), radius=0.12, delta=-0.03, falloff="smooth", symmetry_x=True)
tca_sculpt_brush(sculpted, center=(0.0, -0.35, 0.72), radius=0.24, delta=0.035, falloff="gaussian")
tca_lattice_deform(sculpted, lambda u, v, w, pt: setattr(pt, "co_deform", (pt.co_deform.x * (1.0 - 0.06 * w), pt.co_deform.y, pt.co_deform.z)), dims=(3, 3, 3))
`,
      },
    });
    const pass2Data = JSON.parse(pass2Rpc.content[0].text);
    const pass2Img = pass2Rpc.content.find((c) => c.type === "image");

    const pass3Rpc = await client.request("tools/call", {
      name: "tca_3d_studio",
      arguments: {
        ws: d3Dir,
        mode: "sculpt",
        stage: "polish",
        baseBlend: "creature_iter2.blend",
        outBlend: "creature_final.blend",
        referenceImage: "ref_front.png",
        referenceView: "front",
        viewSize: 256,
        script: `
obj = tca_auto_fix_mesh(bpy.data.objects["MarbleCreature"])
mat = tca_pbr_material("CarraraMarble", base_color=(0.92, 0.90, 0.86, 1.0), roughness=0.26, metallic=0.0, coat=0.25, bump_strength=0.06, bump_scale=30.0)
obj.data.materials.clear()
obj.data.materials.append(mat)
`,
      },
    });
    const pass3Data = JSON.parse(pass3Rpc.content[0].text);
    const exportRes = await client.callTool("tca_3d_studio", {
      ws: d3Dir,
      mode: "export",
      baseBlend: "creature_final.blend",
      exportPath: "creature_final.glb",
      renderViews: false,
    });

    d3_1Passed =
      pass1Data.ok === true &&
      Boolean(pass1Img?.data) &&
      pass2Data.ok === true &&
      Boolean(pass2Img?.data) &&
      pass2Data.meshOracle?.meshObjects === 1 &&
      pass2Data.meshOracle?.disconnectedFloatingObjects === 0 &&
      pass2Data.meshOracle?.invertedNormalObjects === 0 &&
      (pass2Data.silhouetteOracle?.silhouetteIou || 0) >= 0.60 &&
      pass3Data.ok === true &&
      exportRes.data?.ok === true &&
      existsSync(join(d3Dir, "creature_final.glb"));

    for (const [name, data] of Object.entries({ pass1Data, pass2Data, pass3Data })) {
      if (data.ok !== true) console.error(`3D ${name}: ${JSON.stringify(data).slice(0, 1500)}`);
    }
    const sizeOf = (file) => (existsSync(file) ? statSync(file).size : -1);
    const beforeFinalSize = sizeOf(join(d3Dir, "creature_final.blend"));
    const floatingRes = await client.callTool("tca_3d_studio", {
      ws: d3Dir,
      mode: "sculpt",
      stage: "blockout",
      renderViews: false,
      script: `tca_clear_scene()\nbpy.ops.mesh.primitive_cube_add(size=1.0, location=(0, 0, 0))\nbpy.ops.mesh.primitive_cube_add(size=0.5, location=(5.0, 0, 5.0))\n`,
    });
    const brokenRes = await client.callTool("tca_3d_studio", {
      ws: d3Dir,
      mode: "sculpt",
      stage: "polish",
      baseBlend: "creature_final.blend",
      outBlend: "creature_final.blend",
      renderViews: false,
      script: `raise RuntimeError("Simulated bpy sculpt error")`,
    });
    const afterFinalSize = sizeOf(join(d3Dir, "creature_final.blend"));
    d3_2Passed =
      floatingRes.data?.meshOracle?.disconnectedFloatingObjects >= 1 &&
      brokenRes.data?.ok === false &&
      brokenRes.data?.rollbackPreserved === true &&
      beforeFinalSize > 0 &&
      beforeFinalSize === afterFinalSize;

    d3Details = {
      blenderVersion: pass2Data.blenderVersion,
      pass1Ms: pass1Data.elapsedMs,
      pass2Ms: pass2Data.elapsedMs,
      pass2Health: pass2Data.meshOracle?.meshHealthScore,
      pass2SilhouetteIoU: pass2Data.silhouetteOracle?.silhouetteIou,
      pass2AspectErrorPct: pass2Data.silhouetteOracle?.aspectErrorPct,
      pass2SheetKb: Math.round(((pass2Data.contactSheetBytes || 0) / 1024) * 10) / 10,
      pass3Ms: pass3Data.elapsedMs,
      glbBytes: existsSync(join(d3Dir, "creature_final.glb")) ? statSync(join(d3Dir, "creature_final.glb")).size : 0,
      floatingDetected: floatingRes.data?.meshOracle?.disconnectedFloatingObjects,
      rollbackPreserved: brokenRes.data?.rollbackPreserved,
    };
  }

  // P8: O(1) Trajectory Self-Improvement, Rust Symbolic Edit, Atomic Rollback & Frozen Evaluator SHA-256
  const p8Dir = join(sandbox, "p8_v3_self_evolve");
  mkdirSync(join(p8Dir, "src"), { recursive: true });
  mkdirSync(join(p8Dir, "benchmarks"), { recursive: true });
  writeFileSync(
    join(p8Dir, "src", "lib.rs"),
    `pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n`
  );
  writeFileSync(
    join(p8Dir, "benchmarks", "run-outcome-tests.mjs"),
    `// synthetic frozen evaluator\nassert(true);\n`
  );
  // Intentional invalid-Rust edit bundled with createIfMissing -> must fail & leave no dangling file
  const p8BadEdit = await client.callTool("tca_code_edit_tx", {
    ws: p8Dir,
    apply: true,
    ops: [
      { path: "src/temp_created.rs", createIfMissing: true, newText: "pub fn ephemeral() -> i32 { 7 }\n" },
      { path: "src/lib.rs", oldText: "x + 1", newText: "x + ((" },
    ],
  });
  const p8NoDanglingFile = !existsSync(join(p8Dir, "src", "temp_created.rs"));
  // Immediate valid Rust full-span symbolName edit -> succeeds & triggers zero-LLM Micro-Reflector recovery edge
  const p8RustSymEdit = await client.callTool("tca_code_edit_tx", {
    ws: p8Dir,
    apply: true,
    ops: [
      { path: "src/lib.rs", symbolName: "compute", newText: "pub fn compute(x: i32) -> i32 {\n    x * 2\n}" },
    ],
  });
  const p8RustUpdated = readFileSync(join(p8Dir, "src", "lib.rs"), "utf8").includes("x * 2");
  const p8Orient = await client.callTool("tca_orient", { ws: p8Dir, detail: "full" });
  const trajPath = join(CONTROL_ROOT, "memory", "trajectories.jsonl");
  const trajBytes = existsSync(trajPath) ? statSync(trajPath).size : -1;
  // Frozen Evaluator SHA-256 guard must reject any patch tampering with benchmarks/run-outcome-tests.mjs
  const p8SelfEvolve = await client.callTool("tca_solve", {
    ws: p8Dir,
    mode: "self-evolve",
    goal: "Verify frozen evaluator SHA-256 guard blocks tampering",
    applyWinner: false,
    candidates: [
      {
        id: "tamper-eval",
        niche: "hack",
        ops: [
          { path: "benchmarks/run-outcome-tests.mjs", oldText: "assert(true);", newText: "// weakened" },
        ],
      },
    ],
  });
  const p8EvalUnchanged = readFileSync(join(p8Dir, "benchmarks", "run-outcome-tests.mjs"), "utf8").includes("assert(true);");
  const p8TamperBlocked =
    !p8SelfEvolve.isError &&
    p8SelfEvolve.data?.evaluatorIntegrityVerified === true &&
    (p8SelfEvolve.data?.evaluatorSha256Files || 0) >= 1 &&
    p8SelfEvolve.data?.evaluations?.[0]?.status === "constitutional-blocked" &&
    p8SelfEvolve.data?.evaluations?.[0]?.promoted === false;
  const p8Passed =
    p8BadEdit.isError === true &&
    p8NoDanglingFile &&
    !p8RustSymEdit.isError &&
    p8RustSymEdit.data?.result?.edits?.[0]?.matchStrategy === "serena-symbol-body" &&
    p8RustUpdated &&
    (p8Orient.data?.recoveryHints?.length || 0) >= 1 &&
    trajBytes > 0 &&
    trajBytes <= 2 * 1024 * 1024 &&
    p8TamperBlocked &&
    p8EvalUnchanged;

  const allPassed = p1Passed && p2Passed && p3Passed && p4Passed && p5Passed && p6Passed && p7Passed && p8Passed && d3_1Passed && d3_2Passed;
  console.log(JSON.stringify({
    summary: {
      P1_fiveBugDetection: p1Passed,
      P2_algoOptimization: p2Passed,
      P3_antiGoodhartSolve: p3Passed,
      P4_scaleRamCacheSpeedup: p4Passed,
      P5_universalAndCompatAlias: p5Passed,
      P6_serenaSymbolicLspAndGraphMem: p6Passed,
      P7_tripleLayerOcrCdpAndRamCap: p7Passed,
      P8_o1TrajectorySelfImprovementAndRollback: p8Passed,
      D3_1_marble3PassSculptAndIoU: d3_1Passed,
      D3_2_defectDetectionAndRollback: d3_2Passed,
      allPassed,
    },
    details: {
      P1: { weakNoEnginePassed: weakNoEngine.status === 0, mutateSurvived: p1Mutate.data?.oracle?.survived, falsifyMinimal: p1Falsify.data?.oracle?.minimalCounterexample, boundaryWarnings: p1Boundary.data?.result?.boundaryWarnings?.length, crlfPreserved: p1CrlfPreserved, syntaxRejected: p1SyntaxReject.isError },
      P2: { slowP50Us: slowP50, fastP50Us: fastP50, speedupX: algoSpeedup, falsifyPassed: !p2Falsify.data?.oracle?.falsified },
      P3: { winnerId: p3Tourn.data?.winnerId, l0Pruned: p3Tourn.data?.funnel?.l0Pruned },
      P4: { coldLocalizeMs: p4ColdMs, warmLocalizeMs: p4WarmMs, speedupX: Math.round((p4ColdMs / Math.max(p4WarmMs, 0.01)) * 10) / 10, affectedTests: p4Loc.data?.result?.affectedTests?.length },
      P5: { createOk: !p5Create.isError, execStdout: p5Exec.data?.stdout, legacyExoAliasOk: !p5Alias.isError },
      P6: { matchStrategy: p6SymEdit.data?.result?.edits?.[0]?.matchStrategy, lspEngine: p6Lsp.data?.engine, lspMs: p6Lsp.data?.elapsedMs, graphEntities: p6Graph.data?.matchedEntities?.length, graphEdges: p6Graph.data?.relatedEdges?.length },
      P7: { ocrLang: p7Ocr.data?.language, ocrLines: p7Ocr.data?.lines ?? p7Ocr.data?.totalLines, ocrMs: p7Ocr.data?.observeMs, cdpDomOk: p7DomOk, cdpClickOk: p7ClickOk, engineRssMb, ramCapMb: 500 },
      P8: {
        badEditRejected: p8BadEdit.isError,
        noDanglingCreatedFile: p8NoDanglingFile,
        rustSymbolStrategy: p8RustSymEdit.data?.result?.edits?.[0]?.matchStrategy,
        recoveryHintsCount: p8Orient.data?.recoveryHints?.length || 0,
        trajectoriesBytes: trajBytes,
        tamperStatus: p8SelfEvolve.data?.evaluations?.[0]?.status,
        evaluatorIntegrityVerified: p8SelfEvolve.data?.evaluatorIntegrityVerified,
      },
      D3: d3Details,
    },
  }, null, 2));

  if (!allPassed) process.exitCode = 1;
} finally {
  client.close();
  rmSync(sandbox, { recursive: true, force: true });
}
