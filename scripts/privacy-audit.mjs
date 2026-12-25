#!/usr/bin/env node
/**
 * Forensic Privacy & Clean-Repo Audit (`scripts/privacy-audit.mjs`)
 * Scans every tracked/source file in TotalControllerAI for hardcoded user paths,
 * leaked API tokens, private keys, or optional user-supplied blocklist patterns
 * via `TCA_PRIVACY_EXTRA_REGEX` (never committed to git).
 * Exits with code 1 if ANY match is found.
 */

import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative, extname } from "node:path";

const ROOT = process.cwd();

const SKIP_DIRS = new Set([".git", "target", "node_modules", "memory", "captures", "checkpoints", "bin",
  // Also in .gitignore: what the engine writes while it works.
  "results", "audit", "loops", "evolve", "versions", "locks", "lsp"]);
const SKIP_FILES = new Set(["Cargo.lock", "config.toml", "privacy-audit.mjs"]);
const BINARY_EXTS = new Set([".exe", ".dll", ".png", ".jpg", ".jpeg", ".glb", ".blend", ".ico", ".zip"]);

const FORBIDDEN_PATTERNS = [
  { label: "Hardcoded real Windows user path", re: /C:\\Users\\(?!alice|user|your-user|<user>|%USERNAME%)[A-Za-z0-9_ .-]{3,}/i },
  { label: "Hardcoded real Linux home path", re: /\/home\/(?!alice|user|your-user|<user>|\$USER)[A-Za-z0-9_.-]{3,}/i },
  { label: "OpenAI/Anthropic secret key", re: /\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}\b/ },
  { label: "GitHub personal access token", re: /\b(?:ghp|gho)_[A-Za-z0-9]{20,}\b|\bgithub_pat_[A-Za-z0-9_]{20,}\b/ },
  { label: "Google API key", re: /\bAIza[A-Za-z0-9_-]{20,}\b/ },
  { label: "AWS access key ID", re: /\bAKIA[0-9A-Z]{16}\b/ },
  { label: "Slack token", re: /\bxox[bp]-[A-Za-z0-9-]{16,}\b/ },
  { label: "Private key PEM block", re: /-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----/ },
];

if (process.env.TCA_PRIVACY_EXTRA_REGEX) {
  try {
    FORBIDDEN_PATTERNS.push({
      label: "Custom local privacy blocklist",
      re: new RegExp(process.env.TCA_PRIVACY_EXTRA_REGEX, "i"),
    });
  } catch {
    // Ignore invalid optional user regex
  }
}

const findings = [];
let scanned = 0;

function walk(dir) {
  for (const entry of readdirSync(dir)) {
    if (SKIP_DIRS.has(entry)) continue;
    const full = join(dir, entry);
    const st = statSync(full);
    if (st.isDirectory()) {
      walk(full);
      continue;
    }
    if (SKIP_FILES.has(entry)) continue;
    if (BINARY_EXTS.has(extname(entry).toLowerCase())) continue;

    scanned++;
    const rel = relative(ROOT, full).replace(/\\/g, "/");
    const content = readFileSync(full, "utf8");
    const lines = content.split(/\r?\n/);
    lines.forEach((line, idx) => {
      for (const rule of FORBIDDEN_PATTERNS) {
        if (rule.re.test(line)) {
          findings.push({ file: rel, line: idx + 1, rule: rule.label, snippet: line.trim().slice(0, 140) });
        }
      }
    });
  }
}

walk(ROOT);

const report = {
  ok: findings.length === 0,
  scannedFiles: scanned,
  leaksFound: findings.length,
  findings,
};
console.log(JSON.stringify(report, null, 2));
if (findings.length > 0) process.exit(1);
