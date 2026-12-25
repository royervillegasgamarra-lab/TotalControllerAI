#!/usr/bin/env node
/**
 * TotalControllerAI · Chrome DevTools Protocol bridge (`integrations/cdp-bridge.mjs`)
 *
 * Controls Edge/Chrome/Chromium/Brave in the background with what Node.js already has (`fetch` and
 * `WebSocket`), without touching the user's mouse or focus. Starts an isolated browser when none
 * answers on the port.
 *
 * `--serve` keeps running: one JSON request per line in, one JSON answer per line out. The
 * connection to each tab stays open, so console and network are recorded between requests.
 * With a JSON argument it answers that single request and ends.
 */

import { spawn } from "node:child_process";
import { existsSync, mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, join } from "node:path";
import { createInterface } from "node:readline";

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

const base = (port) => `http://127.0.0.1:${port}`;

async function listTabs(port) {
  const r = await fetch(`${base(port)}/json/list`, { signal: AbortSignal.timeout(2500) });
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

const shown = (tabs) => tabs.map(({ wsUrl, ...rest }) => rest);

async function launchIsolatedBrowser(port, startUrl = "about:blank", headless = false) {
  const exe = findBrowserExe();
  if (!exe) {
    throw new Error(
      "No Chromium/Chrome/Edge/Brave executable found. Install chromium/chrome/edge or set TOTALCONTROLLER_BROWSER_BIN."
    );
  }
  const profileDir = join(tmpdir(), `tca-cdp-profile-${port}`);
  mkdirSync(profileDir, { recursive: true });
  const launchArgs = [
    `--remote-debugging-port=${port}`,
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
  for (let i = 0; i < 60; i++) {
    await sleep(80);
    try {
      tabs = await listTabs(port);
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

async function listTabsWithAutoLaunch(req, fallbackUrl = "about:blank") {
  try {
    return { tabs: await listTabs(req.port), autoLaunched: false, running: true };
  } catch (err) {
    if (!isUnreachableError(err)) throw err;
    // Whoever calls decides (`may_launch` in browser.rs); without a clear yes, nothing is opened.
    if (req.autoLaunch !== true) return { tabs: [], autoLaunched: false, running: false };
    const headless =
      typeof req.headless === "boolean"
        ? req.headless
        : process.platform !== "win32" && !process.env.DISPLAY && !process.env.WAYLAND_DISPLAY;
    const { tabs } = await launchIsolatedBrowser(req.port, fallbackUrl, headless);
    return { tabs: tabs.length > 0 ? tabs : await listTabs(req.port), autoLaunched: true, running: true };
  }
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const MAX_EVENTS = 200;
const remember = (list, item) => {
  list.push(item);
  if (list.length > MAX_EVENTS) list.shift();
};

/** An address without the values of its query, where keys and tokens travel. */
function plainUrl(raw) {
  try {
    const url = new URL(raw);
    if (url.protocol === "data:") return "data:";
    const keys = [...url.searchParams.keys()];
    const query = keys.length > 0 ? `?${keys.map((k) => `${k}=…`).join("&")}` : "";
    return `${url.origin}${url.pathname}${query}`.slice(0, 240);
  } catch {
    return String(raw).slice(0, 80);
  }
}

/** An open connection to one tab, with what happened in it since it was opened. */
class Page {
  constructor(wsUrl) {
    this.nextId = 1;
    this.pending = new Map();
    this.console = [];
    this.network = [];
    this.requests = new Map();
    this.loads = 0;
    this.lastTraffic = Date.now();
    this.ws = new WebSocket(wsUrl);
    this.open = new Promise((res, rej) => {
      const timer = setTimeout(() => rej(new Error("CDP WebSocket connect timeout")), 4000);
      this.ws.addEventListener("open", () => {
        clearTimeout(timer);
        res();
      });
      this.ws.addEventListener("error", () => {
        clearTimeout(timer);
        rej(new Error("CDP WebSocket connection failed"));
      });
    });
    this.ws.addEventListener("message", (ev) => this.receive(JSON.parse(String(ev.data))));
    this.ws.addEventListener("close", () => {
      this.closed = true;
      for (const { rej } of this.pending.values()) rej(new Error("The tab was closed"));
      this.pending.clear();
    });
  }

  receive({ id, method, params, result, error }) {
    if (id) {
      const waiting = this.pending.get(id);
      this.pending.delete(id);
      if (error) waiting?.rej(new Error(`CDP ${error.code}: ${error.message}`));
      else waiting?.res(result);
      return;
    }
    switch (method) {
      case "Page.loadEventFired":
        this.loads++;
        break;
      case "Runtime.consoleAPICalled":
        remember(this.console, {
          level: params.type,
          text: params.args
            .map((a) => a.value ?? a.description ?? a.type)
            .join(" ")
            .slice(0, 600),
        });
        break;
      case "Runtime.exceptionThrown": {
        const d = params.exceptionDetails;
        remember(this.console, {
          level: "exception",
          text: String(d.exception?.description || d.text).slice(0, 1200),
          at: d.url ? `${plainUrl(d.url)}:${d.lineNumber + 1}` : undefined,
        });
        break;
      }
      case "Log.entryAdded":
        remember(this.console, {
          level: params.entry.level,
          text: String(params.entry.text).slice(0, 600),
          at: params.entry.url ? plainUrl(params.entry.url) : undefined,
        });
        break;
      case "Network.requestWillBeSent": {
        const entry = {
          method: params.request.method,
          url: plainUrl(params.request.url),
          type: params.type,
          started: params.timestamp,
        };
        this.requests.set(params.requestId, entry);
        this.lastTraffic = Date.now();
        remember(this.network, entry);
        break;
      }
      case "Network.responseReceived": {
        const entry = this.requests.get(params.requestId);
        if (entry) entry.status = params.response.status;
        break;
      }
      case "Network.loadingFinished":
      case "Network.loadingFailed": {
        const entry = this.requests.get(params.requestId);
        this.requests.delete(params.requestId);
        this.lastTraffic = Date.now();
        if (!entry) break;
        entry.ms = Math.round((params.timestamp - entry.started) * 1000);
        if (params.errorText) entry.failed = params.errorText;
        break;
      }
    }
  }

  send(method, params = {}, timeout = 8000) {
    const id = this.nextId++;
    return new Promise((res, rej) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        rej(new Error(`CDP timeout calling ${method}`));
      }, timeout);
      const done = (fn) => (v) => {
        clearTimeout(timer);
        fn(v);
      };
      this.pending.set(id, { res: done(res), rej: done(rej) });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async run(expression, awaitPromise = false) {
    const ev = await this.send(
      "Runtime.evaluate",
      { expression, returnByValue: true, awaitPromise },
      30_000
    );
    if (ev.exceptionDetails) {
      const d = ev.exceptionDetails;
      throw new Error(String(d.exception?.description || d.text || "JS exception").slice(0, 800));
    }
    return ev.result?.value;
  }
}

const pages = new Map();

async function pageOf(tab) {
  const known = pages.get(tab.id);
  if (known && !known.closed) return known;
  const page = new Page(tab.wsUrl);
  await page.open;
  await Promise.all(["Page", "Runtime", "Log", "Network"].map((d) => page.send(`${d}.enable`)));
  pages.set(tab.id, page);
  return page;
}

async function resolveTab(req, fallbackUrl = "about:blank") {
  const { tabs, running } = await listTabsWithAutoLaunch(req, fallbackUrl);
  if (!running) {
    throw new Error(
      `No browser is open on port ${req.port}. Open one with op='launch', or repeat with autoLaunch: true.`
    );
  }
  if (tabs.length === 0) {
    throw new Error(`No open CDP page tabs found on port ${req.port}. Run op='launch' first.`);
  }
  if (!req.tabId) return tabs[0];
  const found = tabs.find(
    (t) =>
      t.id === req.tabId ||
      t.url.includes(req.tabId) ||
      t.title.toLowerCase().includes(req.tabId.toLowerCase())
  );
  // Acting on another tab than the one asked for would be worse than failing.
  if (!found) throw new Error(`No open tab matches '${req.tabId}'; op='tabs' lists them`);
  return found;
}

/** Waits until `test` gives something, checking often and giving up at the deadline. */
async function until(ms, test) {
  const end = Date.now() + ms;
  for (;;) {
    const value = await test();
    if (value || Date.now() >= end) return value;
    await sleep(60);
  }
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

/** Finds the element of a request; runs inside the page. */
const FIND = `(ref, sel, txt) => {
  let el = null;
  if (ref) {
    el = document.querySelector('[data-tca-ref="' + ref + '"]');
    // The page changed since it was read: another element must not take its place.
    if (!el) return null;
  }
  if (!el && sel) el = document.querySelector(sel);
  if (!el && txt) {
    const all = Array.from(document.querySelectorAll('a,button,input,textarea,[role="button"],[role="link"],[role="tab"]'));
    const say = (e) => (e.innerText || e.value || e.getAttribute('aria-label') || '').trim().toLowerCase();
    el = all.find((e) => say(e) === txt) || all.find((e) => say(e).includes(txt));
  }
  return el;
}`;

const target = (req) =>
  [
    String(req.targetRef || "").trim().replace(/^#/, ""),
    String(req.selector || "").trim(),
    String(req.text || "").trim().toLowerCase(),
  ]
    .map((v) => JSON.stringify(v))
    .join(", ");

const LABEL = `(el) => (el.innerText || el.value || el.getAttribute('aria-label') || el.title || '').trim().replace(/\\s+/g, ' ').slice(0, 80)`;

const OPS = {
  async launch(req) {
    const existing = await listTabs(req.port).catch(() => []);
    if (existing.length > 0) {
      return { alreadyRunning: true, port: req.port, tabs: shown(existing) };
    }
    const { exe, tabs } = await launchIsolatedBrowser(req.port, req.url, Boolean(req.headless));
    if (tabs.length === 0) throw new Error(`${exe} started but did not answer`);
    return { browser: exe, port: req.port, headless: Boolean(req.headless), tabs: shown(tabs) };
  },

  async tabs(req) {
    const { tabs, autoLaunched, running } = await listTabsWithAutoLaunch(req);
    return { port: req.port, running, autoLaunched, count: tabs.length, tabs: shown(tabs) };
  },

  async navigate(req, page) {
    const url = String(req.url || "").trim();
    if (!url) throw new Error("op='navigate' requires url");
    const loads = page.loads;
    const nav = await page.send("Page.navigate", { url }, 30_000);
    if (nav.errorText) throw new Error(`${url}: ${nav.errorText}`);
    // `loaderId` is missing when only the fragment changed: nothing is going to load.
    const loaded = !nav.loaderId || (await until(req.waitMs ?? 10_000, () => page.loads > loads));
    const info = await page.run("({ title: document.title, url: location.href })");
    return { ...info, loaded: Boolean(loaded) };
  },

  "dom-map": (req, page) =>
    page.run(buildDomMapExpr(Math.max(5, Math.min(120, Number(req.limit || 50))))),

  /** What the page shows as text, once its scripts have run. */
  async text(req, page) {
    const text = await page.run(
      `(() => { const el = ${req.selector ? `document.querySelector(${JSON.stringify(req.selector)})` : "document.body"}; return el && el.innerText; })()`
    );
    if (text == null) throw new Error("CDP target element not found");
    const info = await page.run("({ title: document.title, url: location.href })");
    return { ...info, pageText: text.replace(/\n{3,}/g, "\n\n") };
  },

  async click(req, page) {
    const out = await page.run(`(() => {
      const el = (${FIND})(${target(req)});
      if (!el) return null;
      const label = (${LABEL})(el);
      const form = el.type === 'submit' || (el.tagName === 'BUTTON' && el.type !== 'button' && el.form);
      const sends = Boolean(form && el.form && el.form.method === 'post');
      if (!${Boolean(req.confirmed)}) return { ask: { label, sends } };
      el.scrollIntoView({ block: 'center', inline: 'center' });
      el.click();
      return { tag: el.tagName.toLowerCase(), text: label };
    })()`);
    if (!out) throw new Error("CDP target element not found; op='dom-map' reads the page again");
    return out;
  },

  async type(req, page) {
    const value = String(req.value ?? "");
    const out = await page.run(`(() => {
      const el = (${FIND})(${target({ ...req, text: "" })}) || (${Boolean(req.targetRef || req.selector)} ? null : document.activeElement);
      if (!el) return null;
      const sends = Boolean(${Boolean(req.submit)} && el.form && el.form.method === 'post');
      if (sends && !${Boolean(req.confirmed)}) return { ask: { label: document.title, sends } };
      el.focus();
      if ('value' in el) {
        // Through the setter of the browser: libraries such as React replace the one of the element.
        const own = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), 'value');
        if (own && own.set) own.set.call(el, ${JSON.stringify(value)});
        else el.value = ${JSON.stringify(value)};
        el.dispatchEvent(new Event('input', { bubbles: true }));
        el.dispatchEvent(new Event('change', { bubbles: true }));
      } else if (el.isContentEditable) {
        el.textContent = ${JSON.stringify(value)};
        el.dispatchEvent(new Event('input', { bubbles: true }));
      } else {
        return null;
      }
      if (${Boolean(req.submit)} && el.form) el.form.requestSubmit();
      return { tag: el.tagName.toLowerCase(), length: ${value.length} };
    })()`);
    if (!out) throw new Error("CDP input target not found; op='dom-map' reads the page again");
    return out;
  },

  /** Until something appears, disappears, the address changes or the network rests. */
  async wait(req, page) {
    const ms = req.waitMs ?? 10_000;
    const started = Date.now();
    const what = [req.selector && `selector ${req.selector}`, req.text && `text '${req.text}'`, req.url && `address with '${req.url}'`].filter(Boolean);
    const met = await until(ms, async () => {
      if (what.length === 0) return page.requests.size === 0 && Date.now() - page.lastTraffic > 500;
      const here = await page
        .run(`(() => {
          const sel = ${JSON.stringify(req.selector || "")}, txt = ${JSON.stringify(req.text || "")}, url = ${JSON.stringify(req.url || "")};
          const seen = (e) => e && e.getClientRects().length > 0;
          return (!sel || seen(document.querySelector(sel)))
            && (!txt || (document.body && document.body.innerText.includes(txt)))
            && (!url || location.href.includes(url));
        })()`)
        // The page is changing under our feet.
        .catch(() => undefined);
      return here !== undefined && Boolean(here) !== Boolean(req.gone);
    });
    if (!met) {
      const name = what.join(" and ") || "a quiet network";
      throw new Error(`${name} ${req.gone ? "was still there" : "did not appear"} after ${ms} ms`);
    }
    return { waitedMs: Date.now() - started };
  },

  console(req, page) {
    const wanted = String(req.text || "").toLowerCase();
    const all = page.console.filter((m) => `${m.level} ${m.text}`.toLowerCase().includes(wanted));
    return { total: all.length, messages: all.slice(-(req.limit || 50)) };
  },

  network(req, page) {
    const wanted = String(req.text || "").toLowerCase();
    const all = page.network.filter((r) =>
      `${r.method} ${r.url} ${r.status ?? r.failed ?? "pending"} ${r.type}`.toLowerCase().includes(wanted)
    );
    return {
      total: all.length,
      requests: all
        .slice(-(req.limit || 50))
        .map((r) => `${r.method} ${r.url} → ${r.failed ?? r.status ?? "pending"} (${r.type}${r.ms == null ? "" : `, ${r.ms} ms`})`),
    };
  },

  async eval(req, page) {
    const script = String(req.script || "").trim();
    if (!script) throw new Error("op='eval' requires script");
    if (/\bdocument\.cookie\b|\blocalStorage\b|\bsessionStorage\b|\bindexedDB\b/i.test(script)) {
      throw new Error("Privacy guard blocked cookie/storage extraction via tca_browser eval");
    }
    return { value: await page.run(script, true) };
  },

  async close(_req, page) {
    await page.send("Browser.close").catch(() => {});
    pages.clear();
    return { closed: true };
  },

  async screenshot(_req, page) {
    const { data } = await page.send("Page.captureScreenshot", { format: "png" }, 20_000);
    return { pngBase64: data, bytes: Math.round((data.length * 3) / 4) };
  },
};

async function answer(raw) {
  const req = { ...raw, port: Number(raw.port || 9222), op: String(raw.op || "tabs").toLowerCase() };
  for (const key of Object.keys(req)) if (req[key] === null) delete req[key];
  try {
    if (!Object.hasOwn(OPS, req.op)) throw new Error(`Unsupported CDP op '${req.op}'`);
    if (req.op === "launch" || req.op === "tabs") {
      return { ok: true, op: req.op, ...(await OPS[req.op](req)) };
    }
    const tab = await resolveTab(req);
    const page = await pageOf(tab);
    return { ok: true, op: req.op, tabId: tab.id, ...(await OPS[req.op](req, page)) };
  } catch (err) {
    return { ok: false, op: req.op, error: err instanceof Error ? err.message : String(err) };
  }
}

if (process.argv[2] === "--serve") {
  const lines = createInterface({ input: process.stdin });
  lines.on("line", async (line) => {
    const { id, ...req } = JSON.parse(line);
    process.stdout.write(`${JSON.stringify({ id, ...(await answer(req)) })}\n`);
  });
  lines.on("close", () => process.exit(0));
} else if (process.argv[2]) {
  // The single request already comes from whoever decides.
  const out = await answer({ confirmed: true, ...JSON.parse(process.argv[2]) });
  process.stdout.write(`${JSON.stringify(out)}\n`, () => process.exit(out.ok ? 0 : 1));
} else {
  console.log(JSON.stringify({ ok: false, error: "Missing JSON request argument" }));
  process.exit(1);
}
