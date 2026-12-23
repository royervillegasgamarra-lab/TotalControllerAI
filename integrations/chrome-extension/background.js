// Background service worker: proxies requests to local `mcp-http-server.mjs` (`127.0.0.1`)
// avoiding page CORS / mixed-content restrictions.

async function getConfig() {
  return chrome.storage.local.get({
    port: 3847,
    token: "",
    workspace: "engine",
  });
}

async function callLocalBridge(path, method = "GET", body = null) {
  const cfg = await getConfig();
  if (!cfg.token) {
    throw new Error("Configure your session token in the TotalControllerAI extension popup first.");
  }
  const url = `http://127.0.0.1:${cfg.port}${path}`;
  const headers = { Authorization: `Bearer ${cfg.token}` };
  if (body !== null) {
    headers["Content-Type"] = "application/json";
  }
  const resp = await fetch(url, {
    method,
    headers,
    body: body !== null ? JSON.stringify(body) : undefined,
  });
  const text = await resp.text();
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch {
    parsed = { raw: text };
  }
  if (!resp.ok) {
    throw new Error(parsed?.error?.message || parsed?.error || `HTTP ${resp.status}`);
  }
  return parsed;
}

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  (async () => {
    if (msg.type === "TCA_HEALTH") {
      const cfg = await getConfig();
      const r = await fetch(`http://127.0.0.1:${cfg.port}/health`);
      const health = await r.json();
      let authOk = false;
      if (cfg.token) {
        try {
          await callLocalBridge("/mcp", "POST", { jsonrpc: "2.0", id: 1, method: "ping" });
          authOk = true;
        } catch {
          authOk = false;
        }
      }
      sendResponse({ ok: true, health, authOk });
      return;
    }

    if (msg.type === "TCA_GET_PROMPT") {
      const cfg = await getConfig();
      const ws = msg.ws || cfg.workspace || "engine";
      const data = await callLocalBridge(`/api/prompt?ws=${encodeURIComponent(ws)}`, "GET");
      sendResponse({ ok: true, data });
      return;
    }

    if (msg.type === "TCA_TOOL_CALL") {
      const rpc = await callLocalBridge("/mcp", "POST", {
        jsonrpc: "2.0",
        id: Date.now(),
        method: "tools/call",
        params: {
          name: msg.tool,
          arguments: msg.args || {},
        },
      });
      const text = rpc?.result?.content?.[0]?.text || JSON.stringify(rpc, null, 2);
      sendResponse({
        ok: !rpc?.error && !rpc?.result?.isError,
        isError: Boolean(rpc?.error || rpc?.result?.isError),
        text,
      });
      return;
    }

    sendResponse({ ok: false, error: "Unknown message type" });
  })().catch((err) => {
    sendResponse({ ok: false, error: err.message || String(err) });
  });
  return true;
});
