#!/usr/bin/env node
/**
 * TotalControllerAI v3.1 · Fast Live Vision Worker (`integrations/fast-vision-loop.mjs`)
 *
 * Freefall/Skydive-style low-latency closed visual control loop:
 *  - Persistent `totalcontrollerai mcp` stdio connection (zero per-step spawn)
 *  - Fast 768px Q78 JPEG capture (~20 ms, ~35 KB) + dHash change gate (skips idle frames)
 *  - Sliding 1-frame VLM context (no bloated chat history -> ~350-700 ms/step with Flash/local VLM)
 *  - Supports multi-angle `sweep-capture` (4 viewport angles in 1 turn for Blender/CAD inspection)
 *  - Native Escx2 + Human-Mouse-Opposition Kill-Switch on every step
 *
 * Zero external npm dependencies.
 *
 * Examples:
 *   node integrations/fast-vision-loop.mjs --goal "Inspect the active 3D viewport and report issues" --dry-run
 *   GEMINI_API_KEY=... node integrations/fast-vision-loop.mjs --goal "Orbit Blender viewport and check back side" --mode drive --sweep-first
 *   TCA_VLM_BASE_URL=http://127.0.0.1:11434/v1 TCA_VLM_MODEL=qwen2.5vl:7b node integrations/fast-vision-loop.mjs --goal "Click Save" --mode drive
 */

import { performance } from "node:perf_hooks";
import { ExoskeletonMcpClient } from "./llm-agent-bridge.mjs";

const SYSTEM_PROMPT = `You are a fast real-time computer-use vision operator driving TotalControllerAI.
You receive ONE current 768px JPEG screenshot (or 2x2 multi-angle sheet) plus a concise action history.
Respond with ONLY a single compact JSON object (no markdown fences) describing the next atomic action:
- {"action":"click","x":500,"y":500,"normalized":true,"button":"left","reason":"..."}
- {"action":"double-click","x":500,"y":500,"normalized":true,"reason":"..."}
- {"action":"drag","fromX":500,"fromY":500,"toX":660,"toY":500,"button":"middle","normalized":true,"durationMs":140,"reason":"..."}
- {"action":"sweep-capture","button":"middle","sweepDx":160,"sweepDy":0,"views":4,"reason":"orbit 3D viewport 4 angles"}
- {"action":"click-text","value":"Save","reason":"..."}
- {"action":"type","value":"hello","reason":"..."}
- {"action":"hotkey","keys":"ctrl+s","reason":"..."}
- {"action":"scroll","dy":-3,"reason":"..."}
- {"action":"wait-change","waitMs":1200,"reason":"..."}
- {"action":"done","summary":"Task completed or defects found: ..."}
Always prefer UI-TARS 0..1000 normalized coordinates ("normalized":true) when clicking/dragging visually.`;

function parseArgs(argv) {
  const out = {
    goal: "",
    window: "",
    mode: "dry-run",
    maxSteps: 12,
    maxWidth: 768,
    sweepFirst: false,
    dryRun: false,
    help: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--help" || a === "-h") out.help = true;
    else if (a === "--dry-run") { out.dryRun = true; out.mode = "dry-run"; }
    else if (a === "--sweep-first") out.sweepFirst = true;
    else if (a === "--goal" && argv[i + 1]) out.goal = argv[++i];
    else if (a === "--window" && argv[i + 1]) out.window = argv[++i];
    else if (a === "--mode" && argv[i + 1]) out.mode = argv[++i];
    else if (a === "--max-steps" && argv[i + 1]) out.maxSteps = Math.max(1, Math.min(40, Number(argv[++i]) || 12));
    else if (a === "--max-width" && argv[i + 1]) out.maxWidth = Math.max(384, Math.min(1280, Number(argv[++i]) || 768));
  }
  return out;
}

async function callMcpWithImage(client, name, args) {
  const res = await client.request("tools/call", { name, arguments: args });
  const textBlock = (res?.content ?? []).find((c) => c.type === "text");
  const imgBlock = (res?.content ?? []).find((c) => c.type === "image");
  let data = {};
  try {
    data = JSON.parse(textBlock?.text ?? "{}");
  } catch {
    data = { rawText: textBlock?.text ?? "" };
  }
  return {
    isError: Boolean(res?.isError),
    data,
    imageBase64: imgBlock?.data ?? null,
    imageMime: imgBlock?.mimeType ?? "image/jpeg",
  };
}

function extractJsonObject(raw) {
  const trimmed = String(raw || "").trim().replace(/^```(?:json)?\s*/i, "").replace(/\s*```$/i, "");
  const start = trimmed.indexOf("{");
  const end = trimmed.lastIndexOf("}");
  if (start === -1 || end <= start) {
    throw new Error(`VLM returned non-JSON response: ${trimmed.slice(0, 160)}`);
  }
  return JSON.parse(trimmed.slice(start, end + 1));
}

async function queryFastVlm({ goal, history, imageBase64, imageMime, step }) {
  const geminiKey = process.env.GEMINI_API_KEY || process.env.GOOGLE_API_KEY || "";
  const baseUrl = (process.env.TCA_VLM_BASE_URL || "").replace(/\/+$/, "");
  const apiKey = process.env.TCA_VLM_API_KEY || process.env.OPENAI_API_KEY || "";
  const model = process.env.TCA_VLM_MODEL || (baseUrl ? "gpt-4o-mini" : "gemini-2.5-flash");

  const userText = [
    `GOAL: ${goal}`,
    `STEP: ${step}`,
    history.length ? `RECENT STEPS:\n${history.slice(-4).join("\n")}` : "RECENT STEPS: (none)",
    "Return ONLY the next compact JSON action object.",
  ].join("\n\n");

  if (!baseUrl && geminiKey) {
    const endpoint = `https://generativelanguage.googleapis.com/v1beta/models/${encodeURIComponent(model)}:generateContent?key=${encodeURIComponent(geminiKey)}`;
    const body = {
      systemInstruction: { parts: [{ text: SYSTEM_PROMPT }] },
      generationConfig: { temperature: 0.1, maxOutputTokens: 256, responseMimeType: "application/json" },
      contents: [
        {
          role: "user",
          parts: [
            { text: userText },
            { inlineData: { mimeType: imageMime, data: imageBase64 } },
          ],
        },
      ],
    };
    const resp = await fetch(endpoint, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    if (!resp.ok) {
      throw new Error(`Gemini VLM HTTP ${resp.status}: ${(await resp.text()).slice(0, 200)}`);
    }
    const json = await resp.json();
    const out = json?.candidates?.[0]?.content?.parts?.[0]?.text ?? "";
    return extractJsonObject(out);
  }

  if (baseUrl) {
    const headers = { "Content-Type": "application/json" };
    if (apiKey) headers.Authorization = `Bearer ${apiKey}`;
    const body = {
      model,
      temperature: 0.1,
      max_tokens: 256,
      messages: [
        { role: "system", content: SYSTEM_PROMPT },
        {
          role: "user",
          content: [
            { type: "text", text: userText },
            { type: "image_url", image_url: { url: `data:${imageMime};base64,${imageBase64}` } },
          ],
        },
      ],
    };
    const resp = await fetch(`${baseUrl}/chat/completions`, {
      method: "POST",
      headers,
      body: JSON.stringify(body),
    });
    if (!resp.ok) {
      throw new Error(`OpenAI-compatible VLM HTTP ${resp.status}: ${(await resp.text()).slice(0, 200)}`);
    }
    const json = await resp.json();
    const out = json?.choices?.[0]?.message?.content ?? "";
    return extractJsonObject(out);
  }

  throw new Error(
    "No VLM configured. Set GEMINI_API_KEY (for Gemini Flash) OR TCA_VLM_BASE_URL + TCA_VLM_MODEL (for Ollama/vLLM/OpenAI-compatible), or run with --dry-run to test fast JPEG capture."
  );
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.help) {
    console.log(
      "Usage: node integrations/fast-vision-loop.mjs --goal <text> [--window <title>] [--mode dry-run|drive|guide] [--max-steps 12] [--max-width 768] [--sweep-first] [--dry-run]"
    );
    process.exit(0);
  }
  if (!opts.goal) {
    opts.goal = "Observe active screen cleanly and verify fast JPEG capture pipeline";
  }

  const client = new ExoskeletonMcpClient();
  await client.connect();

  const history = [];
  let prevHash = "";
  let cachedImg = null;
  let cachedMime = "image/jpeg";
  let lastImgB64 = null;
  let lastImgMime = "image/jpeg";
  let consecutiveUnchanged = 0;

  try {
    if (opts.sweepFirst) {
      const t0 = performance.now();
      const sweep = await callMcpWithImage(client, "tca_screen_act", {
        mode: opts.mode,
        action: "sweep-capture",
        button: "middle",
        sweepDx: 160,
        sweepDy: 0,
        views: 4,
        maxWidth: opts.maxWidth,
        ...(opts.window ? { title: opts.window } : {}),
      });
      const dt = Math.round(performance.now() - t0);
      console.log(JSON.stringify({ phase: "sweep-capture", ms: dt, ok: !sweep.isError, output: sweep.data?.output, bytes: sweep.data?.inlineBytes }));
      if (sweep.imageBase64) {
        cachedImg = sweep.imageBase64;
        cachedMime = sweep.imageMime;
      }
      history.push(`sweep-capture(${opts.mode}): ${sweep.data?.output ?? "simulated"}`);
    }

    for (let step = 1; step <= opts.maxSteps; step++) {
      const tCap = performance.now();
      let imgB64 = cachedImg;
      let imgMime = cachedMime;
      let capMs = 0;

      if (!imgB64) {
        const cap = await callMcpWithImage(client, "tca_screen_observe", {
          op: "capture",
          format: "jpeg",
          maxWidth: opts.maxWidth,
          inlineImage: true,
          ...(prevHash ? { prevHash } : {}),
          ...(opts.window ? { title: opts.window } : {}),
        });
        capMs = Math.round(performance.now() - tCap);
        if (cap.isError) {
          throw new Error(`Capture failed: ${JSON.stringify(cap.data)}`);
        }
        prevHash = cap.data?.dhashHex ?? prevHash;
        if (cap.data?.changedFromPrev === false && step > 1) {
          consecutiveUnchanged++;
          history.push(
            `step#${step} OBSERVE: screen did not visually change after prior action (unchanged #${consecutiveUnchanged}); adjust target coords, focus window, or try an alternative action/hotkey.`
          );
          console.log(
            JSON.stringify({
              step,
              unchangedNotifiedVlm: true,
              consecutiveUnchanged,
              capMs,
              dhash: prevHash,
            })
          );
          if (lastImgB64) {
            imgB64 = lastImgB64;
            imgMime = lastImgMime;
            await new Promise((r) => setTimeout(r, 120));
          } else {
            await new Promise((r) => setTimeout(r, 120));
            continue;
          }
        } else {
          consecutiveUnchanged = 0;
          imgB64 = cap.imageBase64;
          imgMime = cap.imageMime;
          if (imgB64) {
            lastImgB64 = imgB64;
            lastImgMime = imgMime;
          }
          console.log(
            JSON.stringify({
              step,
              phase: "capture",
              format: imgMime,
              capMs,
              inlineBytes: cap.data?.inlineBytes ?? 0,
              dhash: prevHash,
            })
          );
        }
      }
      cachedImg = null;

      if (opts.dryRun && !process.env.GEMINI_API_KEY && !process.env.TCA_VLM_BASE_URL) {
        console.log(
          JSON.stringify({
            step,
            dryRunOk: true,
            note: "Fast JPEG 768px capture loop verified. Set GEMINI_API_KEY or TCA_VLM_BASE_URL to enable live VLM decisions.",
          })
        );
        break;
      }

      const tVlm = performance.now();
      const decision = await queryFastVlm({
        goal: opts.goal,
        history,
        imageBase64: imgB64,
        imageMime: imgMime,
        step,
      });
      const vlmMs = Math.round(performance.now() - tVlm);

      if (decision.action === "done") {
        console.log(JSON.stringify({ step, done: true, vlmMs, summary: decision.summary ?? "completed" }));
        break;
      }

      const tAct = performance.now();
      const actArgs = { ...decision, mode: opts.mode };
      delete actArgs.reason;
      const actRes = await callMcpWithImage(client, "tca_screen_act", actArgs);
      const actMs = Math.round(performance.now() - tAct);

      if (actRes.imageBase64) {
        cachedImg = actRes.imageBase64;
        cachedMime = actRes.imageMime;
      }

      const line = `step#${step} ${decision.action} (${decision.reason || ""}) -> ${actRes.isError ? "ERR" : actRes.data?.output || "ok"}`;
      history.push(line);
      console.log(JSON.stringify({ step, action: decision.action, capMs, vlmMs, actMs, ok: !actRes.isError, output: actRes.data?.output }));

      if (actRes.isError && String(actRes.data?.error || "").toLowerCase().includes("kill switch")) {
        console.log(JSON.stringify({ step, abortedByKillSwitch: true }));
        break;
      }
    }
  } finally {
    client.close();
  }
}

main().catch((err) => {
  console.error(JSON.stringify({ ok: false, error: err?.message ?? String(err) }));
  process.exit(1);
});
