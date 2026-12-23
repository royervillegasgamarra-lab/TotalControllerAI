#!/usr/bin/env node
/**
 * Universal LLM Agent <-> `TotalControllerAI` v5 System-2 & Evolutionary Bridge
 * (`integrations/llm-agent-bridge.mjs`)
 *
 * Connects ANY LLM agent (OpenAI-compatible / DeepSeek / Qwen / Ollama / Gemini / Anthropic / custom JS)
 * to `bin/totalcontrollerai.exe` over persistent Zero-Tokio MCP `stdio` JSON-RPC 2.0.
 *
 * Zero external npm dependencies. Zero idle RAM when closed. Never reads `.env*` files.
 *
 * CLI usage:
 *   node integrations/llm-agent-bridge.mjs --handshake
 *   node integrations/llm-agent-bridge.mjs --schema openai|gemini|anthropic|mcp
 *   node integrations/llm-agent-bridge.mjs --call tca_orient '{"ws":"engine"}'
 *   node integrations/llm-agent-bridge.mjs --plan-evolve <symbol_or_file> [--ws id] [--goal text]
 *   node integrations/llm-agent-bridge.mjs --evolve <symbol_or_file> [--ws id] [--generations 2] [--base-url url] [--model name]
 *   node integrations/llm-agent-bridge.mjs --agent "Inspect top hubs in engine" --base-url http://127.0.0.1:11434/v1 --model qwen2.5-coder:7b
 */

import { spawn, spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { createInterface } from "node:readline";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const INTEGRATIONS_DIR = dirname(fileURLToPath(import.meta.url));
export const CONTROL_ROOT = resolve(INTEGRATIONS_DIR, "..");
/** `TOTALCONTROLLER_BIN` tries another build with the same tests. */
export const EXOSKELETON_BIN = process.env.TOTALCONTROLLER_BIN || resolve(
  CONTROL_ROOT,
  "bin",
  process.platform === "win32" ? "totalcontrollerai.exe" : "totalcontrollerai"
);

/**
 * Persistent MCP `stdio` JSON-RPC 2.0 client wrapping `totalcontrollerai.exe mcp`.
 * Executes System-2 deterministic tools in ~1-15 ms without respawning processes per turn.
 */
export class ExoskeletonMcpClient {
  constructor(binPath = EXOSKELETON_BIN, env = {}) {
    if (!existsSync(binPath)) {
      throw new Error(`Native exoskeleton binary not found at ${binPath}`);
    }
    this.binPath = binPath;
    this.env = env;
    this.proc = null;
    this.nextId = 1;
    this.pending = new Map();
    this.rl = null;
  }

  async connect() {
    if (this.proc) return this;
    this.proc = spawn(this.binPath, ["mcp"], {
      stdio: ["pipe", "pipe", "pipe"],
      windowsHide: true,
      env: { ...process.env, ...this.env },
    });

    this.rl = createInterface({ input: this.proc.stdout });
    this.rl.on("line", (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      try {
        const msg = JSON.parse(trimmed);
        if (msg.id !== undefined && this.pending.has(msg.id)) {
          const { resolve: res, reject: rej } = this.pending.get(msg.id);
          this.pending.delete(msg.id);
          if (msg.error) {
            rej(new Error(`MCP RPC Error (${msg.error.code}): ${msg.error.message}`));
          } else {
            res(msg.result);
          }
        }
      } catch {
        // Ignore non-JSON lines if any
      }
    });

    this.proc.on("exit", (code) => {
      for (const [, { reject: rej }] of this.pending) {
        rej(new Error(`TotalControllerAI MCP exited (code ${code})`));
      }
      this.pending.clear();
      this.proc = null;
    });

    const init = await this.request("initialize", {
      protocolVersion: "2025-03-26",
      capabilities: {},
      clientInfo: { name: "tca-llm-agent-bridge", version: "1.0.0" },
    });
    this.notify("notifications/initialized", {});
    return init;
  }

  request(method, params = {}) {
    return this.start(method, params).reply;
  }

  /** Like `request`, but the call can be stopped: `{ reply, cancel }`. */
  start(method, params = {}) {
    if (!this.proc) throw new Error("Client not connected; call connect() first.");
    const id = this.nextId++;
    const payload = JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n";
    const reply = new Promise((res, rej) => {
      this.pending.set(id, { resolve: res, reject: rej });
      this.proc.stdin.write(payload);
    });
    const cancel = (reason = "cancelled by the client") => {
      const waiting = this.pending.get(id);
      if (!waiting) return;
      // The engine never answers a cancelled request.
      this.pending.delete(id);
      this.notify("notifications/cancelled", { requestId: id, reason });
      waiting.reject(new Error(reason));
    };
    return { reply, cancel };
  }

  notify(method, params = {}) {
    if (!this.proc) return;
    this.proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", method, params }) + "\n");
  }

  async listTools() {
    const res = await this.request("tools/list");
    return res.tools ?? [];
  }

  async readResource(uri) {
    const res = await this.request("resources/read", { uri });
    const text = res?.contents?.[0]?.text;
    return text ? JSON.parse(text) : res;
  }

  async callTool(name, args = {}) {
    const res = await this.request("tools/call", { name, arguments: args });
    // Metadata first; source code comes in a text block of its own.
    const texts = (res?.content ?? []).filter((c) => c.type === "text").map((c) => c.text);
    const rawText = texts.length ? texts.join("\n") : "{}";
    let parsed;
    try {
      parsed = JSON.parse(texts[0] ?? "{}");
      if (texts.length > 1) parsed.text = texts.slice(1).join("\n");
    } catch {
      parsed = { rawText };
    }
    return { isError: Boolean(res?.isError), data: parsed, rawText };
  }

  close() {
    if (this.rl) {
      this.rl.close();
      this.rl = null;
    }
    if (this.proc) {
      this.proc.stdin.end();
      this.proc.kill();
      this.proc = null;
    }
  }
}

export function exportToolSchemas(format = "openai", binPath = EXOSKELETON_BIN) {
  const res = spawnSync(binPath, ["schema", "--format", format], {
    encoding: "utf8",
    windowsHide: true,
  });
  if (res.status !== 0) {
    throw new Error(`Schema export failed: ${res.stderr || res.stdout}`);
  }
  return JSON.parse(res.stdout);
}

function extractJsonArrayFromLlmText(text) {
  const raw = String(text || "").trim();
  const fenced = raw.match(/```(?:json)?\s*([\s\S]*?)```/i);
  const body = fenced ? fenced[1].trim() : raw;
  const start = body.indexOf("[");
  const end = body.lastIndexOf("]");
  if (start >= 0 && end > start) {
    return JSON.parse(body.slice(start, end + 1));
  }
  const parsed = JSON.parse(body);
  return Array.isArray(parsed) ? parsed : parsed.candidates || [];
}

/**
 * Zero-cost (`USD 0.00`) System-2 evolutionary pre-flight: gathers `tca_orient`,
 * `tca_solve(mode='blueprint')`, `tca_solve(mode='ideate')`, and `tca_solve(mode='evolve')`
 * over a single persistent Zero-Tokio MCP session.
 */
export async function buildEvolutionarySolvePlan({
  targetQuery,
  goal = "Design Pareto-optimal pure mechanism with verified edge invariants",
  workspace = "engine",
}) {
  const client = new ExoskeletonMcpClient();
  await client.connect();
  try {
    const orient = await client.callTool("tca_orient", { ws: workspace, detail: "full" });
    const blueprint = await client.callTool("tca_solve", {
      ws: workspace,
      mode: "blueprint",
      query: targetQuery,
      goal,
    });
    const ideate = await client.callTool("tca_solve", {
      ws: workspace,
      mode: "ideate",
      query: targetQuery,
    });
    const evolve = await client.callTool("tca_solve", {
      ws: workspace,
      mode: "evolve",
      query: targetQuery,
      goal,
    });
    return {
      ok: !orient.isError && !blueprint.isError && !ideate.isError && !evolve.isError,
      workspace,
      targetQuery,
      goal,
      policyTier: orient.data?.workspace?.policyTier,
      freeRamMb: orient.data?.system?.freeRamMb,
      blueprint: blueprint.data?.result ?? blueprint.data,
      ideate: ideate.data?.result ?? ideate.data,
      evolve: evolve.data?.result ?? evolve.data,
    };
  } finally {
    client.close();
  }
}

/**
 * Multi-generation System-1 (LLM or custom generator) <-> System-2 (Rust L0->L1->L2 Funnel)
 * evolutionary loop (`v5.2` Hito C):
 *   Gen 1: `blueprint` + `ideate` -> propose orthogonal candidates -> `tournament` (L0->L1->L2)
 *   Gen k: `evolve` (MAP-Elites crossover + `memory/mechanisms/` + Reflexion guardrails) -> `tournament`
 */
export async function runEvolutionarySolveLoop({
  targetQuery,
  goal = "Synthesize Pareto-dominant verified mechanism",
  workspace = "engine",
  generations = 2,
  applyWinner = false,
  skipTsc = false,
  falsifyExpr,
  benchExpr,
  mutateWinner = false,
  baseUrl = process.env.EXO_LLM_BASE_URL || "http://127.0.0.1:11434/v1",
  apiKey = process.env.EXO_LLM_API_KEY || "local",
  model = process.env.EXO_LLM_MODEL || "qwen2.5-coder:7b",
  candidateGenerator = null,
}) {
  const maxGens = Math.max(1, Math.min(5, Number(generations) || 2));
  const client = new ExoskeletonMcpClient();
  await client.connect();
  try {
    const orient = await client.callTool("tca_orient", { ws: workspace, detail: "full" });
    const blueprint = await client.callTool("tca_solve", {
      ws: workspace,
      mode: "blueprint",
      query: targetQuery,
      goal,
    });
    const ideate = await client.callTool("tca_solve", {
      ws: workspace,
      mode: "ideate",
      query: targetQuery,
    });

    const history = [];
    let bestOverall = null;

    for (let gen = 1; gen <= maxGens; gen++) {
      const evolve = await client.callTool("tca_solve", {
        ws: workspace,
        mode: "evolve",
        query: targetQuery,
        goal,
      });

      let candidates;
      if (typeof candidateGenerator === "function") {
        candidates = await candidateGenerator({
          gen,
          orient: orient.data,
          blueprint: blueprint.data?.result,
          ideate: ideate.data?.result,
          evolve: evolve.data?.result,
          priorHistory: history,
        });
      } else {
        const prompt = [
          `Target: ${targetQuery} (workspace=${workspace})`,
          `Goal: ${goal}`,
          `Generation: ${gen}/${maxGens}`,
          `Algebraic Blueprint:\n${JSON.stringify(blueprint.data?.result, null, 2)}`,
          `Orthogonal Lenses:\n${JSON.stringify(ideate.data?.result?.orthogonalLenses, null, 2)}`,
          `Evolutionary Crossover & Failure Guardrails:\n${JSON.stringify(evolve.data?.result, null, 2)}`,
          "Return ONLY a valid JSON array of 3 SolveCandidate objects: [{ \"id\": \"...\", \"strategy\": \"...\", \"niche\": \"minimal-footprint|high-throughput|composable-core\", \"ops\": [{ \"path\": \"...\", \"oldText\": \"...\", \"newText\": \"...\" }] }]. Avoid >140-char golfed lines or nested ternaries.",
        ].join("\n\n");

        const resp = await fetch(`${baseUrl.replace(/\/$/, "")}/chat/completions`, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${apiKey}`,
          },
          body: JSON.stringify({
            model,
            messages: [
              {
                role: "system",
                content:
                  "You are a System-1 candidate generator coupled to TotalControllerAI v5 System-2 Rust L0->L1->L2 evolutionary funnel. Emit strict JSON candidate arrays only.",
              },
              { role: "user", content: prompt },
            ],
            temperature: 0.4,
          }),
        });
        if (!resp.ok) {
          throw new Error(`LLM HTTP ${resp.status}: ${await resp.text()}`);
        }
        const completion = await resp.json();
        candidates = extractJsonArrayFromLlmText(completion.choices?.[0]?.message?.content);
      }

      const isFinalGen = gen === maxGens;
      const tournament = await client.callTool("tca_solve", {
        ws: workspace,
        mode: "tournament",
        goal,
        candidates,
        applyWinner: Boolean(applyWinner && isFinalGen),
        skipTsc,
        falsifyExpr,
        benchExpr,
        mutateWinner: Boolean(mutateWinner && isFinalGen),
      });

      const rep = tournament.data;
      history.push({ generation: gen, report: rep });
      const topPassing = rep?.scoreboard?.find((c) => c.passedAllGates);
      if (topPassing && (!bestOverall || topPassing.fitness.total > bestOverall.fitness.total)) {
        bestOverall = topPassing;
      }
    }

    return {
      ok: Boolean(bestOverall),
      workspace,
      targetQuery,
      goal,
      generationsRun: history.length,
      bestChampion: bestOverall,
      generations: history,
    };
  } finally {
    client.close();
  }
}

/**
 * Closed-loop System-1 (LLM) <-> System-2 (Rust Exoskeleton) ReAct executor for any
 * OpenAI-compatible chat completions endpoint (Ollama, vLLM, Qwen, DeepSeek, OpenAI).
 */
export async function runOpenAiCompatibleAgentLoop({
  userPrompt,
  workspace = "engine",
  baseUrl = process.env.EXO_LLM_BASE_URL || "http://127.0.0.1:11434/v1",
  apiKey = process.env.EXO_LLM_API_KEY || "local",
  model = process.env.EXO_LLM_MODEL || "qwen2.5-coder:7b",
  maxTurns = 8,
}) {
  const client = new ExoskeletonMcpClient();
  await client.connect();
  try {
    const orient = await client.callTool("tca_orient", { ws: workspace });
    const schemaBundle = exportToolSchemas("openai");
    const messages = [
      {
        role: "system",
        content:
          "You operate coupled to TotalControllerAI v5 (System-2 Rust motor, 15 unified tools). " +
          "Use tca_code_localize before reading files, tca_batch/tca_code_edit_tx for atomic AST-checked edits, " +
          "tca_code_verify(profile='falsify'|'mutate'|'bench') + tca_solve(mode='blueprint'|'ideate'|'tournament'|'evolve') for complex mechanisms, " +
          "and tca_screen_observe + tca_screen_act(mode='background') for Windows UIA tasks.\n" +
          `Pre-injected tca_orient(${workspace}):\n${orient.rawText}`,
      },
      { role: "user", content: userPrompt },
    ];

    for (let turn = 1; turn <= maxTurns; turn++) {
      const resp = await fetch(`${baseUrl.replace(/\/$/, "")}/chat/completions`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${apiKey}`,
        },
        body: JSON.stringify({
          model,
          messages,
          tools: schemaBundle.tools,
          tool_choice: "auto",
        }),
      });
      if (!resp.ok) {
        throw new Error(`LLM HTTP ${resp.status}: ${await resp.text()}`);
      }
      const completion = await resp.json();
      const msg = completion.choices?.[0]?.message;
      if (!msg) throw new Error("Empty choice from LLM endpoint");
      messages.push(msg);

      if (!msg.tool_calls || msg.tool_calls.length === 0) {
        return { ok: true, turns: turn, answer: msg.content, messagesCount: messages.length };
      }

      for (const tc of msg.tool_calls) {
        const fnName = tc.function?.name;
        let fnArgs = {};
        try {
          fnArgs = JSON.parse(tc.function?.arguments || "{}");
        } catch {
          fnArgs = {};
        }
        const result = await client.callTool(fnName, fnArgs);
        messages.push({
          role: "tool",
          tool_call_id: tc.id,
          content: result.rawText,
        });
      }
    }
    return { ok: false, error: `Reached maxTurns (${maxTurns}) without terminal reply` };
  } finally {
    client.close();
  }
}

// Direct CLI entrypoint
if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const args = process.argv.slice(2);
  const getFlag = (name) => {
    const idx = args.indexOf(name);
    return idx >= 0 ? args[idx + 1] : undefined;
  };

  (async () => {
    if (args.includes("--schema")) {
      const fmt = getFlag("--schema") || "openai";
      process.stdout.write(JSON.stringify(exportToolSchemas(fmt), null, 2) + "\n");
      return;
    }

    if (args.includes("--handshake")) {
      const client = new ExoskeletonMcpClient();
      const init = await client.connect();
      const tools = await client.listTools();
      const orient = await client.readResource("tca://orient/current");
      client.close();
      process.stdout.write(
        JSON.stringify(
          {
            ok: true,
            serverInfo: init.serverInfo,
            protocolVersion: init.protocolVersion,
            toolsCount: tools.length,
            orientWorkspace: orient?.workspace?.id,
            orientPolicyTier: orient?.workspace?.policyTier,
            orientObserveMs: orient?.observeMs,
          },
          null,
          2
        ) + "\n"
      );
      return;
    }

    if (args.includes("--call")) {
      const toolName = getFlag("--call");
      const rawJson = args[args.indexOf("--call") + 2] || "{}";
      const client = new ExoskeletonMcpClient();
      await client.connect();
      const res = await client.callTool(toolName, JSON.parse(rawJson));
      client.close();
      process.stdout.write(JSON.stringify(res, null, 2) + "\n");
      process.exit(res.isError ? 1 : 0);
    }

    if (args.includes("--plan-evolve")) {
      const targetQuery = getFlag("--plan-evolve");
      const plan = await buildEvolutionarySolvePlan({
        targetQuery,
        workspace: getFlag("--ws") || "engine",
        goal: getFlag("--goal"),
      });
      process.stdout.write(JSON.stringify(plan, null, 2) + "\n");
      process.exit(plan.ok ? 0 : 1);
    }

    if (args.includes("--evolve")) {
      const targetQuery = getFlag("--evolve");
      const res = await runEvolutionarySolveLoop({
        targetQuery,
        workspace: getFlag("--ws") || "engine",
        goal: getFlag("--goal"),
        generations: Number(getFlag("--generations") || 2),
        applyWinner: args.includes("--apply"),
        skipTsc: args.includes("--skip-tsc"),
        falsifyExpr: getFlag("--falsify-expr"),
        benchExpr: getFlag("--bench-expr"),
        mutateWinner: args.includes("--mutate-winner"),
        baseUrl: getFlag("--base-url"),
        model: getFlag("--model"),
      });
      process.stdout.write(JSON.stringify(res, null, 2) + "\n");
      process.exit(res.ok ? 0 : 1);
    }

    if (args.includes("--agent")) {
      const prompt = getFlag("--agent");
      const result = await runOpenAiCompatibleAgentLoop({
        userPrompt: prompt,
        workspace: getFlag("--ws") || "engine",
        baseUrl: getFlag("--base-url"),
        model: getFlag("--model"),
      });
      process.stdout.write(JSON.stringify(result, null, 2) + "\n");
      return;
    }

    process.stdout.write(
      JSON.stringify(
        {
          bridge: "tca-llm-agent-bridge/v5",
          binary: EXOSKELETON_BIN,
          binaryInstalled: existsSync(EXOSKELETON_BIN),
          commands: [
            "--handshake",
            "--schema <mcp|openai|gemini|anthropic>",
            "--call <tool_name> '<json_args>'",
            "--plan-evolve <symbol_or_file> [--ws id] [--goal text]",
            "--evolve <symbol_or_file> [--ws id] [--generations 2] [--base-url url] [--model name]",
            "--agent '<prompt>' [--ws id] [--base-url url] [--model name]",
          ],
        },
        null,
        2
      ) + "\n"
    );
  })().catch((err) => {
    process.stderr.write(JSON.stringify({ ok: false, error: err.message }) + "\n");
    process.exit(1);
  });
}
