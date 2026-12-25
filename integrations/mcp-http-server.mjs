#!/usr/bin/env node
/**
 * `TotalControllerAI` v5 · Streamable HTTP MCP Server & Web AI Bridge
 * (`integrations/mcp-http-server.mjs`)
 *
 * Exposes `bin/totalcontrollerai.exe mcp` over Streamable HTTP JSON-RPC 2.0:
 *   - Claude Web / ChatGPT Web Connectors: via `POST /mcp/<TOKEN>` or `POST /mcp` + `Authorization: Bearer <TOKEN>`
 *   - Gemini Web / AI Studio / DeepSeek / Qwen: via the local Chrome Extension talking to `http://127.0.0.1:<port>/mcp`
 *
 * Security defaults:
 *   - Binds strictly to `127.0.0.1`
 *   - Requires random session token (`Authorization: Bearer <TOKEN>` OR path `/mcp/<TOKEN>`)
 *   - Runs in `--read-only` mode by default (pass `--allow-write` explicitly to enable mutating tools)
 *   - Zero external npm dependencies, zero idle RAM when stopped
 *
 * Usage:
 *   node integrations/mcp-http-server.mjs --port 3847
 *   node integrations/mcp-http-server.mjs --port 3847 --allow-write
 *   node integrations/mcp-http-server.mjs --port 3847 --token my-secret-token
 */

import { createServer } from "node:http";
import { randomBytes, timingSafeEqual } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { CONTROL_ROOT, ExoskeletonMcpClient } from "./llm-agent-bridge.mjs";

const args = process.argv.slice(2);
const getFlag = (name) => {
  const idx = args.indexOf(name);
  return idx >= 0 ? args[idx + 1] : undefined;
};

const PORT = Number(getFlag("--port") || process.env.TCA_HTTP_PORT || 3847);
const HOST = "127.0.0.1";
const ALLOW_WRITE = args.includes("--allow-write");
const ROTATE_TOKEN = args.includes("--rotate-token");
// The state folder of the engine (`state_root` in exo-core).
const STATE_ROOT = process.env.TOTALCONTROLLER_STATE_DIR?.trim() || CONTROL_ROOT;
const TOKEN_FILE = join(STATE_ROOT, "memory", ".mcp-http-token");

function loadOrCreateToken() {
  const explicit = getFlag("--token") || process.env.TCA_HTTP_TOKEN;
  if (explicit) return explicit.trim();
  if (!ROTATE_TOKEN && existsSync(TOKEN_FILE)) {
    const saved = readFileSync(TOKEN_FILE, "utf8").trim();
    if (saved.length >= 24) return saved;
  }
  const fresh = randomBytes(24).toString("hex");
  try {
    mkdirSync(join(STATE_ROOT, "memory"), { recursive: true });
    writeFileSync(TOKEN_FILE, fresh + "\n", "utf8");
  } catch {
    // Fallback to ephemeral in-memory token if memory dir is read-only
  }
  return fresh;
}

const SESSION_TOKEN = loadOrCreateToken();

const ALLOWED_ORIGINS = new Set([
  "https://gemini.google.com",
  "https://aistudio.google.com",
  "https://claude.ai",
  "https://chatgpt.com",
  "https://chat.openai.com",
  "https://chat.deepseek.com",
  "https://chat.qwen.ai",
]);

// Read-only allowlist, mirroring `exo-core/src/policy.rs`. The engine enforces it as well (it is
// started with TOTALCONTROLLER_READONLY=1); this copy keeps the bridge safe with an older binary.
// `true` allows every call; otherwise [argument, default, allowed values]. Anything absent is blocked.
const READ_ONLY_CALLS = {
  tca_orient: true,
  tca_code_localize: true,
  tca_context_pack: true,
  tca_code_map: true,
  tca_code_impact: true,
  tca_code_search: true,
  tca_code_cbm_query: true,
  tca_code_lsp: ["apply", "false", ["false"]],
  tca_screen_observe: true,
  tca_loop: ["action", "next", ["next", "status"]],
  tca_solve: ["mode", "tournament", ["ideate", "blueprint"]],
  tca_checkpoint: ["action", "list", ["list"]],
  tca_screen_act: ["mode", "dry-run", ["dry-run", "guide"]],
  tca_3d_studio: ["mode", "sculpt", ["guide"]],
  tca_browser: ["op", "tabs", ["tabs", "dom-map", "text", "read", "wait", "console", "network", "screenshot"]],
  tca_sys_and_memory: [
    "domain",
    "health",
    [
      "health",
      "ports",
      "processes",
      "telemetry",
      "workspaces",
      "scan-projects",
      "memory-list",
                "episodes",
      "memory-search",
      "graph-query",
      "result",
      "job-list",
      "job-read",
      "file-list",
      "audit",
      "help",
    ],
  ],
};

function readOnlyRule(toolName) {
  const canonical = String(toolName ?? "").replace(/^exo_/, "tca_");
  return Object.hasOwn(READ_ONLY_CALLS, canonical) ? READ_ONLY_CALLS[canonical] : undefined;
}

function isBlockedInReadOnly(toolName, toolArgs) {
  if (ALLOW_WRITE) return false;
  const rule = readOnlyRule(toolName);
  if (rule === undefined) return true;
  if (rule === true) return false;
  const [key, fallback, allowed] = rule;
  const raw = toolArgs?.[key];
  // The engine ignores non-string values and applies the default, so do the same here.
  return !allowed.includes((typeof raw === "string" ? raw : fallback).toLowerCase());
}

const isToolVisible = (tool) => ALLOW_WRITE || readOnlyRule(tool.name) !== undefined;

function safeTokenEquals(a, b) {
  if (typeof a !== "string" || typeof b !== "string") return false;
  const ba = Buffer.from(a, "utf8");
  const bb = Buffer.from(b, "utf8");
  if (ba.length !== bb.length) return false;
  return timingSafeEqual(ba, bb);
}

function isAuthorized(req, pathname) {
  const auth = req.headers.authorization || "";
  if (auth.startsWith("Bearer ") && safeTokenEquals(auth.slice(7).trim(), SESSION_TOKEN)) {
    return true;
  }
  const headerToken = req.headers["x-tca-token"];
  if (typeof headerToken === "string" && safeTokenEquals(headerToken.trim(), SESSION_TOKEN)) {
    return true;
  }
  if (pathname.startsWith("/mcp/")) {
    const pathToken = decodeURIComponent(pathname.slice("/mcp/".length).split("/")[0] || "");
    if (safeTokenEquals(pathToken, SESSION_TOKEN)) {
      return true;
    }
  }
  return false;
}

function setCorsHeaders(req, res) {
  const origin = req.headers.origin;
  if (origin && (ALLOWED_ORIGINS.has(origin) || origin.startsWith("chrome-extension://"))) {
    res.setHeader("Access-Control-Allow-Origin", origin);
    res.setHeader("Vary", "Origin");
  }
  res.setHeader("Access-Control-Allow-Methods", "GET, POST, DELETE, OPTIONS");
  res.setHeader(
    "Access-Control-Allow-Headers",
    "Content-Type, Authorization, X-TCA-Token, Mcp-Session-Id, MCP-Protocol-Version"
  );
  res.setHeader("Access-Control-Expose-Headers", "Mcp-Session-Id");
}

function readJsonBody(req, maxBytes = 2 * 1024 * 1024) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let total = 0;
    req.on("data", (chunk) => {
      total += chunk.length;
      if (total > maxBytes) {
        reject(new Error("Request body exceeds 2 MB limit"));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on("end", () => {
      const raw = Buffer.concat(chunks).toString("utf8").trim();
      if (!raw) {
        resolve({});
        return;
      }
      try {
        resolve(JSON.parse(raw));
      } catch {
        reject(new Error("Invalid JSON body"));
      }
    });
    req.on("error", reject);
  });
}

function sendJson(res, status, payload, extraHeaders = {}) {
  const body = JSON.stringify(payload);
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    "Content-Length": Buffer.byteLength(body),
    ...extraHeaders,
  });
  res.end(body);
}

const exoClient = new ExoskeletonMcpClient(undefined, {
  TOTALCONTROLLER_READONLY: ALLOW_WRITE ? "0" : "1",
});
const initInfo = await exoClient.connect();
const allTools = await exoClient.listTools();

// The engine orders the calls itself (`lanes.rs`). Kept here only to be able to stop them: by the
// id the client used, or because its connection closed.
const running = new Map();

async function handleJsonRpc(msg, res) {
  if (!msg || typeof msg !== "object" || msg.jsonrpc !== "2.0") {
    return {
      jsonrpc: "2.0",
      id: msg?.id ?? null,
      error: { code: -32600, message: "Invalid JSON-RPC 2.0 request" },
    };
  }

  const { id, method, params = {} } = msg;

  // Notifications have no id -> return null (HTTP 202 Accepted)
  if (id === undefined || id === null) {
    if (method === "notifications/cancelled") {
      running.get(params.requestId)?.();
    } else if (method && method.startsWith("notifications/")) {
      exoClient.notify(method, params);
    }
    return null;
  }

  if (method === "initialize") {
    const clientProto = params?.protocolVersion;
    const supported = new Set(["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"]);
    const negotiated =
      typeof clientProto === "string" && supported.has(clientProto)
        ? clientProto
        : initInfo?.protocolVersion || "2025-03-26";
    return {
      jsonrpc: "2.0",
      id,
      result: { ...initInfo, protocolVersion: negotiated },
    };
  }

  if (method === "ping") {
    return { jsonrpc: "2.0", id, result: {} };
  }

  if (method === "tools/list") {
    const tools = allTools.filter(isToolVisible);
    return { jsonrpc: "2.0", id, result: { tools } };
  }

  if (method === "tools/call") {
    const toolName = params?.name;
    const toolArgs = params?.arguments || {};
    if (isBlockedInReadOnly(toolName, toolArgs)) {
      return {
        jsonrpc: "2.0",
        id,
        result: {
          isError: true,
          content: [
            {
              type: "text",
              text: JSON.stringify({
                ok: false,
                blockedBy: "mcp-http-read-only-guard",
                tool: toolName,
                message:
                  "This HTTP bridge is running in --read-only mode. Restart mcp-http-server.mjs with --allow-write to permit mutating or desktop-drive tools.",
              }),
            },
          ],
        },
      };
    }
  }

  const { reply, cancel } = exoClient.start(method, params);
  const onClose = () => {
    if (!res.writableFinished) cancel("the client closed the connection");
  };
  running.set(id, cancel);
  res.once("close", onClose);
  try {
    return { jsonrpc: "2.0", id, result: await reply };
  } catch (err) {
    return {
      jsonrpc: "2.0",
      id,
      error: { code: -32000, message: err.message || String(err) },
    };
  } finally {
    res.off("close", onClose);
    if (running.get(id) === cancel) running.delete(id);
  }
}

async function buildWebInjectionPrompt(ws) {
  const orient = await exoClient.callTool("tca_orient", { ws });
  const visibleTools = allTools.filter(isToolVisible);
  const toolNames = visibleTools.map((t) => `- ${t.name}: ${t.description.slice(0, 110)}`).join("\n");

  return [
    `[TOTALCONTROLLERAI v${initInfo?.serverInfo?.version || "3.1.0"} · SYSTEM-2 BRIDGE (${ALLOW_WRITE ? "FULL" : "READ-ONLY"})]`,
    `Active workspace: ${ws}`,
    `You are coupled to my local Rust System-2 engine (TotalControllerAI).`,
    `When you need to inspect code, search, localize, verify, or observe my PC, emit a fenced block with language \`tca-call\` containing strictly valid JSON:`,
    "```tca-call\n{\"tool\":\"tca_code_localize\",\"args\":{\"ws\":\"" + ws + "\",\"query\":\"<symbol_or_file>\"}}\n```",
    `Available tools (${visibleTools.length}):\n${toolNames}`,
    `Live tca_orient(${ws}) snapshot:\n${orient.rawText}`,
  ].join("\n\n");
}

const sessionId = randomBytes(16).toString("hex");

function maskPath(pathname) {
  return pathname.includes(SESSION_TOKEN)
    ? pathname.replaceAll(SESSION_TOKEN, "***")
    : pathname;
}

function logReq(req, pathname, status, extra = "") {
  const ua = String(req.headers["user-agent"] || "-").slice(0, 48);
  const accept = String(req.headers.accept || "-").slice(0, 48);
  process.stderr.write(
    `[TCA-HTTP] ${req.method} ${maskPath(pathname)} -> ${status} (accept=${accept}; ua=${ua})${extra ? " " + extra : ""}\n`
  );
}

function sendRpcPayload(req, res, payload, extraHeaders = {}) {
  const accept = String(req.headers.accept || "");
  const wantsSseOnly =
    accept.includes("text/event-stream") &&
    !accept.includes("application/json") &&
    !accept.includes("*/*");
  if (wantsSseOnly) {
    const sseBody = `event: message\ndata: ${JSON.stringify(payload)}\n\n`;
    res.writeHead(200, {
      "Content-Type": "text/event-stream; charset=utf-8",
      "Cache-Control": "no-cache",
      ...extraHeaders,
    });
    res.end(sseBody);
    return;
  }
  sendJson(res, 200, payload, extraHeaders);
}

const server = createServer(async (req, res) => {
  setCorsHeaders(req, res);

  const url = new URL(req.url || "/", `http://${HOST}:${PORT}`);
  const pathname = url.pathname;

  if (req.method === "OPTIONS") {
    logReq(req, pathname, 204);
    res.writeHead(204);
    res.end();
    return;
  }

  if (req.method === "GET" && pathname === "/health") {
    logReq(req, pathname, 200);
    sendJson(res, 200, {
      ok: true,
      engine: `${initInfo?.serverInfo?.name}/${initInfo?.serverInfo?.version}`,
      protocolVersion: initInfo?.protocolVersion,
      mode: ALLOW_WRITE ? "allow-write" : "read-only",
      toolsCount: allTools.filter(isToolVisible).length,
      totalCatalogTools: allTools.length,
    });
    return;
  }

  const isMcpPath = pathname === "/mcp" || pathname.startsWith("/mcp/");
  const isPromptPath = pathname === "/api/prompt";

  if (!isMcpPath && !isPromptPath) {
    logReq(req, pathname, 404);
    sendJson(res, 404, { ok: false, error: "Not found. Use /mcp, /mcp/<token>, /api/prompt, or /health" });
    return;
  }

  if (!isAuthorized(req, pathname)) {
    logReq(req, pathname, 401, "unauthorized");
    sendJson(res, 401, {
      ok: false,
      error: "Unauthorized. Provide Authorization: Bearer <token> or use /mcp/<token>.",
    });
    return;
  }

  if (isMcpPath && req.method === "HEAD") {
    logReq(req, pathname, 200);
    res.writeHead(200, { "Mcp-Session-Id": sessionId });
    res.end();
    return;
  }

  if (isPromptPath && req.method === "GET") {
    try {
      const ws = url.searchParams.get("ws") || "engine";
      const prompt = await buildWebInjectionPrompt(ws);
      logReq(req, pathname, 200, `ws=${ws}`);
      sendJson(res, 200, { ok: true, ws, mode: ALLOW_WRITE ? "allow-write" : "read-only", prompt });
    } catch (err) {
      logReq(req, pathname, 500, err.message);
      sendJson(res, 500, { ok: false, error: err.message });
    }
    return;
  }

  if (isMcpPath && req.method === "DELETE") {
    logReq(req, pathname, 204);
    res.writeHead(204);
    res.end();
    return;
  }

  if (isMcpPath && req.method === "GET") {
    logReq(req, pathname, 200, "sse-stream");
    res.writeHead(200, {
      "Content-Type": "text/event-stream; charset=utf-8",
      "Cache-Control": "no-cache, no-transform",
      Connection: "keep-alive",
      "Mcp-Session-Id": sessionId,
    });
    res.write(": connected to TotalControllerAI streamable-http\n\n");
    const timer = setInterval(() => {
      if (!res.writableEnded) res.write(": ping\n\n");
    }, 25000);
    req.on("close", () => clearInterval(timer));
    return;
  }

  if (isMcpPath && req.method === "POST") {
    try {
      const body = await readJsonBody(req);
      if (Array.isArray(body)) {
        const responses = [];
        for (const item of body) {
          const r = await handleJsonRpc(item, res);
          if (r !== null) responses.push(r);
        }
        if (responses.length === 0) {
          logReq(req, pathname, 202, "batch-notify");
          res.writeHead(202, { "Mcp-Session-Id": sessionId });
          res.end();
        } else {
          logReq(req, pathname, 200, `batch=${responses.length}`);
          sendRpcPayload(req, res, responses, { "Mcp-Session-Id": sessionId });
        }
        return;
      }

      const rpcMethod = body?.method || "unknown";
      const reply = await handleJsonRpc(body, res);
      if (reply === null) {
        logReq(req, pathname, 202, `rpc=${rpcMethod}`);
        res.writeHead(202, { "Mcp-Session-Id": sessionId });
        res.end();
      } else {
        logReq(req, pathname, 200, `rpc=${rpcMethod}`);
        sendRpcPayload(req, res, reply, { "Mcp-Session-Id": sessionId });
      }
    } catch (err) {
      logReq(req, pathname, 400, err.message);
      sendJson(res, 400, {
        jsonrpc: "2.0",
        id: null,
        error: { code: -32700, message: err.message || "Parse error" },
      });
    }
    return;
  }

  logReq(req, pathname, 405);
  sendJson(res, 405, { ok: false, error: "Method not allowed" });
});

server.listen(PORT, HOST, () => {
  process.stdout.write(
    JSON.stringify(
      {
        ok: true,
        service: "TotalControllerAI-http-mcp",
        mode: ALLOW_WRITE
          ? `allow-write (all ${allTools.length} tools)`
          : "read-only (safe default; add --allow-write for full local power)",
        listen: `http://${HOST}:${PORT}`,
        mcpUrlBearer: `http://${HOST}:${PORT}/mcp`,
        mcpUrlSecretPath: `http://${HOST}:${PORT}/mcp/${SESSION_TOKEN}`,
        token: SESSION_TOKEN,
        webTunnelCmd: `cloudflared tunnel --url http://${HOST}:${PORT}`,
        claudeWebNote: `Append /mcp/${SESSION_TOKEN} to the trycloudflare.com URL in Claude Web -> Settings -> Connectors`,
      },
      null,
      2
    ) + "\n"
  );
});

function shutdown() {
  server.close(() => {
    exoClient.close();
    process.exit(0);
  });
}
process.on("SIGINT", shutdown);
process.on("SIGTERM", shutdown);
