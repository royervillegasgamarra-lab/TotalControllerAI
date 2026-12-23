#!/usr/bin/env node
/**
 * TotalControllerAI · Cross-Platform Zero-Dependency Chrome DevTools Protocol (CDP) Bridge
 * (`integrations/cdp-bridge.mjs`)
 *
 * Uses Node.js built-in `fetch` + `WebSocket` (zero npm packages) to control Edge/Chrome/Chromium/Brave
 * across Windows and Linux in the background without stealing focus or moving the user's mouse cursor.
 * Auto-launches an isolated CDP instance and retries once if 127.0.0.1:<port> is unreachable.
 */

import { spawn } from "node:child_process";
import { existsSync, mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, join } from "node:path";

const rawArg = process.argv[2];
if (!rawArg) {
  console.log(JSON.stringify({ ok: false, error: "Missing JSON request argument" }));
  process.exit(1);
}

const req = JSON.parse(rawArg);
const PORT = Number(req.port || 9222);
const BASE = `http://127.0.0.1:${PORT}`;
const OP = String(req.op || "tabs").toLowerCase();

function findOnPath(names) {
  const dirs = String(process.env.PATH || "")
    .split(delimiter)
    .filter(Boolean);
  for (const dir of dirs) {
    for (const name of names) {
      const full = join(dir, name);
      if (existsSync(full)) return full;
    }
  }
  return null;
}

function findBrowserExe() {
  if (process.env.TOTALCONTROLLER_BROWSER_BIN && existsSync(process.env.TOTALCONTROLLER_BROWSER_BIN)) {
    return process.env.TOTALCONTROLLER_BROWSER_BIN;
  }

  if (process.platform === "win32") {
    const localApp = process.env.LOCALAPPDATA || "";
    const candidates = [
      "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
      "C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe",
      "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
      "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
      "C:\\Program Files\\BraveSoftware\\Brave-Browser\\Application\\brave.exe",
      localApp ? join(localApp, "Google", "Chrome", "Application", "chrome.exe") : "",
      localApp ? join(localApp, "BraveSoftware", "Brave-Browser", "Application", "brave.exe") : "",
      localApp ? join(localApp, "Chromium", "Application", "chrome.exe") : "",
    ].filter(Boolean);
    for (const c of candidates) {
      if (existsSync(c)) return c;
    }
    return findOnPath(["msedge.exe", "chrome.exe", "brave.exe", "chromium.exe"]);
  }

  // Linux & POSIX browser detection
  const unixCandidates = [
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/brave-browser",
    "/usr/bin/microsoft-edge",
    "/snap/bin/chromium",
    "/snap/bin/brave",
    "/usr/local/bin/chromium",
    "/usr/local/bin/google-chrome",
  ];
  for (const c of unixCandidates) {
    if (existsSync(c)) return c;
  }
  return findOnPath([
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
    "brave-browser",
    "microsoft-edge",
  ]);
}

async function listTabs() {
  const r = await fetch(`${BASE}/json/list`, { signal: AbortSignal.timeout(2500) });
  if (!r.ok) throw new Error(`CDP HTTP ${r.status}`);
  const all = await r.json();
  return all
    .filter((t) => t.type === "page" && t.webSocketDebuggerUrl)
    .map((t) => ({
      id: t.id,
      title: String(t.title || "").slice(0, 120),
      url: String(t.url || "").slice(0, 240),
      wsUrl: t.webSocketDebuggerUrl,
    }));
}

async function launchIsolatedBrowser(startUrl = "about:blank", headless = false) {
  const exe = findBrowserExe();
  if (!exe) {
    throw new Error(
      "No Chromium/Chrome/Edge/Brave executable found. Install chromium/chrome/edge or set TOTALCONTROLLER_BROWSER_BIN."
    );
  }
  const profileDir = join(tmpdir(), `tca-cdp-profile-${PORT}`);
  mkdirSync(profileDir, { recursive: true });
  const launchArgs = [
    `--remote-debugging-port=${PORT}`,
    `--user-data-dir=${profileDir}`,
    "--no-first-run",
    "--no-default-browser-check",
  ];
  if (headless) {
    launchArgs.push("--headless=new");
    if (process.platform !== "win32") {
      launchArgs.push("--disable-gpu");
    }
  }
  launchArgs.push(startUrl || "about:blank");

  const child = spawn(exe, launchArgs, {
    detached: true,
    stdio: "ignore",
    windowsHide: Boolean(headless),
  });
  child.unref();

  let tabs = [];
  for (let i = 0; i < 25; i++) {
    await new Promise((r) => setTimeout(r, 200));
    try {
      tabs = await listTabs();
      if (tabs.length > 0) break;
    } catch {
      // retry until CDP port accepts HTTP
    }
  }
  return { exe, tabs };
}

function isUnreachableError(err) {
  const msg = String(err instanceof Error ? err.message : err || "").toLowerCase();
  return (
    msg.includes("fetch failed") ||
    msg.includes("econnrefused") ||
    msg.includes("econnreset") ||
    msg.includes("timed out") ||
    msg.includes("abort")
  );
}

async function listTabsWithAutoLaunch(fallbackUrl = "about:blank") {
  try {
    return { tabs: await listTabs(), autoLaunched: false };
  } catch (err) {
    if (!isUnreachableError(err)) throw err;
    const headlessDefault =
      typeof req.headless === "boolean"
        ? req.headless
        : process.platform !== "win32" && !process.env.DISPLAY && !process.env.WAYLAND_DISPLAY;
    const { tabs } = await launchIsolatedBrowser(fallbackUrl, headlessDefault);
    if (tabs.length > 0) {
      return { tabs, autoLaunched: true };
    }
    // Retry once explicitly before returning an error
    const retryTabs = await listTabs();
    return { tabs: retryTabs, autoLaunched: true };
  }
}

async function withCdp(wsUrl, fn) {
  const ws = new WebSocket(wsUrl);
  let nextId = 1;
  const pending = new Map();

  await new Promise((res, rej) => {
    const timer = setTimeout(() => rej(new Error("CDP WebSocket connect timeout")), 4000);
    ws.addEventListener("open", () => {
      clearTimeout(timer);
      res();
    });
    ws.addEventListener("error", () => {
      clearTimeout(timer);
      rej(new Error("CDP WebSocket connection failed"));
    });
  });

  ws.addEventListener("message", (ev) => {
    try {
      const msg = JSON.parse(String(ev.data));
      if (msg.id && pending.has(msg.id)) {
        const { res, rej } = pending.get(msg.id);
        pending.delete(msg.id);
        if (msg.error) rej(new Error(`CDP ${msg.error.code}: ${msg.error.message}`));
        else res(msg.result);
      }
    } catch {
      // ignore event frames
    }
  });

  function send(method, params = {}) {
    const id = nextId++;
    return new Promise((res, rej) => {
      const timer = setTimeout(() => {
        pending.delete(id);
        rej(new Error(`CDP timeout calling ${method}`));
      }, 8000);
      pending.set(id, {
        res: (v) => {
          clearTimeout(timer);
          res(v);
        },
        rej: (e) => {
          clearTimeout(timer);
          rej(e);
        },
      });
      ws.send(JSON.stringify({ id, method, params }));
    });
  }

  try {
    return await fn(send);
  } finally {
    try {
      ws.close();
    } catch {
      // ignore
    }
  }
}

async function resolveTab(tabId, allowAutoLaunch = true, fallbackUrl = "about:blank") {
  const { tabs } = allowAutoLaunch
    ? await listTabsWithAutoLaunch(fallbackUrl)
    : { tabs: await listTabs() };
  if (tabs.length === 0) {
    throw new Error(`No open CDP page tabs found on port ${PORT}. Run op='launch' first.`);
  }
  if (tabId) {
    const found = tabs.find(
      (t) =>
        t.id === tabId ||
        t.url.includes(tabId) ||
        t.title.toLowerCase().includes(tabId.toLowerCase())
    );
    if (found) return found;
  }
  return tabs[0];
}

function buildDomMapExpr(limit) {
  return `(() => {
    const sel = 'a,button,input,textarea,select,[role="button"],[role="link"],[role="tab"],[contenteditable="true"]';
    const nodes = Array.from(document.querySelectorAll(sel));
    const items = [];
    let idx = 0;
    for (const el of nodes) {
      const r = el.getBoundingClientRect();
      if (r.width < 4 || r.height < 4) continue;
      if (r.bottom < 0 || r.top > window.innerHeight + 600) continue;
      idx++;
      const ref = 'b' + idx;
      el.setAttribute('data-tca-ref', ref);
      const text = (el.innerText || el.value || el.getAttribute('aria-label') || el.getAttribute('placeholder') || el.getAttribute('title') || '').trim().replace(/\\s+/g, ' ').slice(0, 90);
      items.push({
        ref,
        tag: el.tagName.toLowerCase(),
        role: el.getAttribute('role') || el.type || '',
        text,
        x: Math.round(r.left + r.width / 2),
        y: Math.round(r.top + r.height / 2),
        w: Math.round(r.width),
        h: Math.round(r.height)
      });
      if (items.length >= ${limit}) break;
    }
    return { title: document.title, url: location.href, count: items.length, elements: items };
  })()`;
}

try {
  if (OP === "launch") {
    try {
      const existing = await listTabs();
      if (existing.length > 0) {
        console.log(
          JSON.stringify({
            ok: true,
            op: "launch",
            alreadyRunning: true,
            port: PORT,
            tabs: existing.map(({ wsUrl, ...rest }) => rest),
          })
        );
        process.exit(0);
      }
    } catch {
      // not running yet
    }
    const { exe, tabs } = await launchIsolatedBrowser(req.url || "about:blank", Boolean(req.headless));
    console.log(
      JSON.stringify({
        ok: tabs.length > 0,
        op: "launch",
        browser: exe,
        port: PORT,
        headless: Boolean(req.headless),
        tabs: tabs.map(({ wsUrl, ...rest }) => rest),
      })
    );
    process.exit(tabs.length > 0 ? 0 : 1);
  }

  if (OP === "tabs") {
    const { tabs, autoLaunched } = await listTabsWithAutoLaunch("about:blank");
    console.log(
      JSON.stringify({
        ok: true,
        op: "tabs",
        port: PORT,
        autoLaunched,
        count: tabs.length,
        tabs: tabs.map(({ wsUrl, ...rest }) => rest),
      })
    );
    process.exit(0);
  }

  const tab = await resolveTab(req.tabId, OP !== "close", OP === "navigate" ? req.url || "about:blank" : "about:blank");

  if (OP === "navigate") {
    const url = String(req.url || "").trim();
    if (!url) throw new Error("op='navigate' requires url");
    const out = await withCdp(tab.wsUrl, async (send) => {
      await send("Page.enable");
      const nav = await send("Page.navigate", { url });
      await new Promise((r) => setTimeout(r, Number(req.waitMs || 650)));
      const info = await send("Runtime.evaluate", {
        expression: "({ title: document.title, url: location.href })",
        returnByValue: true,
      });
      return { frameId: nav.frameId, ...(info?.result?.value || {}) };
    });
    console.log(JSON.stringify({ ok: true, op: "navigate", tabId: tab.id, ...out }));
    process.exit(0);
  }

  if (OP === "dom-map") {
    const limit = Math.max(5, Math.min(120, Number(req.limit || 50)));
    const out = await withCdp(tab.wsUrl, async (send) => {
      const ev = await send("Runtime.evaluate", {
        expression: buildDomMapExpr(limit),
        returnByValue: true,
      });
      return ev?.result?.value || {};
    });
    console.log(JSON.stringify({ ok: true, op: "dom-map", tabId: tab.id, ...out }));
    process.exit(0);
  }

  if (OP === "click") {
    const ref = String(req.targetRef || "").trim().replace(/^#/, "");
    const selector = String(req.selector || "").trim();
    const text = String(req.text || "").trim();
    const out = await withCdp(tab.wsUrl, async (send) => {
      const expr = `(() => {
        let el = null;
        const ref = ${JSON.stringify(ref)};
        const sel = ${JSON.stringify(selector)};
        const txt = ${JSON.stringify(text.toLowerCase())};
        if (ref) el = document.querySelector('[data-tca-ref="' + ref + '"]');
        if (!el && sel) el = document.querySelector(sel);
        if (!el && txt) {
          const all = Array.from(document.querySelectorAll('a,button,input,textarea,[role="button"],[role="link"],[role="tab"]'));
          el = all.find(e => (e.innerText || e.value || e.getAttribute('aria-label') || '').toLowerCase().includes(txt));
        }
        if (!el) return { found: false };
        el.scrollIntoView({ block: 'center', inline: 'center' });
        el.click();
        return { found: true, tag: el.tagName.toLowerCase(), text: (el.innerText || el.value || '').trim().slice(0, 80) };
      })()`;
      const ev = await send("Runtime.evaluate", { expression: expr, returnByValue: true });
      return ev?.result?.value || { found: false };
    });
    if (!out.found) throw new Error("CDP target element not found");
    console.log(JSON.stringify({ ok: true, op: "click", tabId: tab.id, ...out }));
    process.exit(0);
  }

  if (OP === "type") {
    const ref = String(req.targetRef || "").trim().replace(/^#/, "");
    const selector = String(req.selector || "").trim();
    const value = String(req.value ?? "");
    const submit = Boolean(req.submit);
    const out = await withCdp(tab.wsUrl, async (send) => {
      const expr = `(() => {
        let el = null;
        const ref = ${JSON.stringify(ref)};
        const sel = ${JSON.stringify(selector)};
        if (ref) el = document.querySelector('[data-tca-ref="' + ref + '"]');
        if (!el && sel) el = document.querySelector(sel);
        if (!el) el = document.activeElement;
        if (!el) return { found: false };
        el.focus();
        if ('value' in el) {
          el.value = ${JSON.stringify(value)};
          el.dispatchEvent(new Event('input', { bubbles: true }));
          el.dispatchEvent(new Event('change', { bubbles: true }));
        } else if (el.isContentEditable) {
          el.textContent = ${JSON.stringify(value)};
          el.dispatchEvent(new Event('input', { bubbles: true }));
        }
        if (${submit} && el.form) el.form.requestSubmit();
        return { found: true, tag: el.tagName.toLowerCase(), length: ${value.length} };
      })()`;
      const ev = await send("Runtime.evaluate", { expression: expr, returnByValue: true });
      return ev?.result?.value || { found: false };
    });
    if (!out.found) throw new Error("CDP input target not found");
    console.log(JSON.stringify({ ok: true, op: "type", tabId: tab.id, ...out }));
    process.exit(0);
  }

  if (OP === "eval") {
    const script = String(req.script || "").trim();
    if (!script) throw new Error("op='eval' requires script");
    if (/\bdocument\.cookie\b|\blocalStorage\b|\bsessionStorage\b/i.test(script)) {
      throw new Error("Privacy guard blocked cookie/storage extraction via tca_browser eval");
    }
    const out = await withCdp(tab.wsUrl, async (send) => {
      const ev = await send("Runtime.evaluate", {
        expression: script,
        returnByValue: true,
        awaitPromise: true,
      });
      if (ev?.exceptionDetails) {
        throw new Error(ev.exceptionDetails.text || "JS evaluation exception");
      }
      return ev?.result?.value;
    });
    console.log(JSON.stringify({ ok: true, op: "eval", tabId: tab.id, value: out }));
    process.exit(0);
  }

  if (OP === "close") {
    const out = await withCdp(tab.wsUrl, async (send) => {
      await send("Browser.close").catch(() => {});
      return { closed: true };
    });
    console.log(JSON.stringify({ ok: true, op: "close", ...out }));
    process.exit(0);
  }

  if (OP === "screenshot") {
    const out = await withCdp(tab.wsUrl, async (send) => {
      const shot = await send("Page.captureScreenshot", { format: "png" });
      return shot?.data || "";
    });
    console.log(
      JSON.stringify({
        ok: Boolean(out),
        op: "screenshot",
        tabId: tab.id,
        pngBase64: out,
        bytes: Math.round((out.length * 3) / 4),
      })
    );
    process.exit(0);
  }

  throw new Error(`Unsupported CDP op '${OP}'`);
} catch (err) {
  console.log(
    JSON.stringify({ ok: false, op: OP, error: err instanceof Error ? err.message : String(err) })
  );
  process.exit(1);
}
