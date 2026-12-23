// Floating non-intrusive System-2 pill for Gemini Web, AI Studio, ChatGPT, Claude Web, DeepSeek, Qwen Web.
// Never auto-sends messages: injects context or tool outputs into the chat box (or copies to clipboard).

(() => {
  if (document.getElementById("tca-web-bridge-bar")) return;

  const bar = document.createElement("div");
  bar.id = "tca-web-bridge-bar";
  Object.assign(bar.style, {
    position: "fixed",
    bottom: "16px",
    right: "16px",
    zIndex: "2147483647",
    display: "flex",
    alignItems: "center",
    gap: "6px",
    padding: "6px 10px",
    borderRadius: "999px",
    background: "rgba(15, 23, 42, 0.92)",
    color: "#e2e8f0",
    fontFamily: "system-ui, -apple-system, Segoe UI, sans-serif",
    fontSize: "12px",
    boxShadow: "0 6px 20px rgba(0,0,0,0.35)",
    border: "1px solid rgba(56, 189, 248, 0.35)",
    backdropFilter: "blur(8px)",
  });

  function makeBtn(label, bg, onClick) {
    const b = document.createElement("button");
    b.textContent = label;
    Object.assign(b.style, {
      border: "none",
      borderRadius: "999px",
      padding: "5px 10px",
      cursor: "pointer",
      fontSize: "12px",
      fontWeight: "600",
      color: "#0f172a",
      background: bg,
    });
    b.addEventListener("click", onClick);
    return b;
  }

  const statusEl = document.createElement("span");
  statusEl.textContent = "TCA v1";
  statusEl.style.color = "#38bdf8";
  statusEl.style.fontWeight = "700";

  function setStatus(text, isErr = false) {
    statusEl.textContent = text;
    statusEl.style.color = isErr ? "#f87171" : "#34d399";
    setTimeout(() => {
      statusEl.textContent = "TCA v1";
      statusEl.style.color = "#38bdf8";
    }, 3500);
  }

  function insertIntoChatInput(text) {
    const selectors = [
      'div.ql-editor[contenteditable="true"]',
      'rich-textarea [contenteditable="true"]',
      "textarea#prompt-textarea",
      'div#prompt-textarea[contenteditable="true"]',
      'div.ProseMirror[contenteditable="true"]',
      "textarea",
    ];
    for (const sel of selectors) {
      const el = document.querySelector(sel);
      if (!el) continue;
      el.focus();
      if (el.tagName === "TEXTAREA") {
        el.value = text;
        el.dispatchEvent(new Event("input", { bubbles: true }));
        return true;
      }
      if (el.isContentEditable) {
        document.execCommand("selectAll", false, null);
        document.execCommand("insertText", false, text);
        el.dispatchEvent(new Event("input", { bubbles: true }));
        return true;
      }
    }
    return false;
  }

  function findLatestToolCall() {
    const codeBlocks = Array.from(document.querySelectorAll("pre code, code"));
    for (let i = codeBlocks.length - 1; i >= 0; i--) {
      const raw = (codeBlocks[i].innerText || codeBlocks[i].textContent || "").trim();
      if (!raw.startsWith("{") || !raw.includes('"tool"')) continue;
      try {
        const parsed = JSON.parse(raw);
        if (
          typeof parsed.tool === "string" &&
          (parsed.tool.startsWith("tca_") || parsed.tool.startsWith("exo_"))
        ) {
          return parsed;
        }
      } catch {
        // Not a JSON tool-call block
      }
    }
    return null;
  }

  const injectBtn = makeBtn("⚡ Inject Orient", "#38bdf8", () => {
    setStatus("Loading...");
    chrome.runtime.sendMessage({ type: "TCA_GET_PROMPT" }, async (resp) => {
      if (!resp || !resp.ok) {
        setStatus(resp?.error || "Offline", true);
        return;
      }
      const prompt = resp.data.prompt;
      const inserted = insertIntoChatInput(prompt);
      if (inserted) {
        setStatus(`Injected (${resp.data.ws})`);
      } else {
        await navigator.clipboard.writeText(prompt).catch(() => {});
        setStatus("Copied to clipboard");
      }
    });
  });

  const runBtn = makeBtn("▶ Run tca-call", "#4ade80", () => {
    const call = findLatestToolCall();
    if (!call) {
      setStatus("No tca-call block", true);
      return;
    }
    setStatus(`Running ${call.tool}...`);
    chrome.runtime.sendMessage(
      { type: "TCA_TOOL_CALL", tool: call.tool, args: call.args || {} },
      async (resp) => {
        if (!resp) {
          setStatus("Bridge error", true);
          return;
        }
        const wrapped = `[TCA_RESULT tool="${call.tool}" ok=${!resp.isError}]\n\`\`\`json\n${resp.text}\n\`\`\``;
        const inserted = insertIntoChatInput(wrapped);
        if (inserted) {
          setStatus(`${call.tool} ready`);
        } else {
          await navigator.clipboard.writeText(wrapped).catch(() => {});
          setStatus("Result copied");
        }
      }
    );
  });

  bar.appendChild(statusEl);
  bar.appendChild(injectBtn);
  bar.appendChild(runBtn);
  document.body.appendChild(bar);
})();
