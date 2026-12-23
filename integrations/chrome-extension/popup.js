const portEl = document.getElementById("port");
const wsEl = document.getElementById("ws");
const tokenEl = document.getElementById("token");
const statusEl = document.getElementById("status");
const saveBtn = document.getElementById("saveBtn");

chrome.storage.local.get({ port: 3847, workspace: "engine", token: "" }, (cfg) => {
  portEl.value = cfg.port;
  wsEl.value = cfg.workspace;
  tokenEl.value = cfg.token;
});

saveBtn.addEventListener("click", async () => {
  const port = Number(portEl.value) || 3847;
  const workspace = wsEl.value.trim() || "engine";
  const token = tokenEl.value.trim();
  await chrome.storage.local.set({ port, workspace, token });
  statusEl.textContent = "Testing connection...";

  chrome.runtime.sendMessage({ type: "TCA_HEALTH" }, (resp) => {
    if (!resp || !resp.ok) {
      statusEl.textContent = `Offline on 127.0.0.1:${port}\n${resp?.error || ""}`;
      return;
    }
    const h = resp.health;
    statusEl.textContent =
      `Engine: ${h.engine}\n` +
      `Mode: ${h.mode}\n` +
      `Tools: ${h.toolsCount}/${h.totalCatalogTools}\n` +
      `Valid token: ${resp.authOk ? "YES" : "NO (check token)"}`;
  });
});
