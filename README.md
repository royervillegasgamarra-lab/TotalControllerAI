# TotalControllerAI v5.0

> **I built TotalControllerAI because I wanted every AI coding agent I use — Claude Code, Codex, Antigravity, Cursor, Gemini CLI, or even Web AIs — to have a single ultra-light native Rust System-2 engine (`~7.7 MB` RAM, `≤ 25 MB` O(1) disk, zero artificial RAM blocks, `0.30–0.49 ms` warm code localization, persistent 90s-TTL LSP pool, `145 ms` in-process WinRT OCR, `51–63 ms` fast JPEG vision, multi-monitor + clipboard + window mastery, Windows + Linux) with real AST verification, Blender Live sculpting + Silhouette IoU, browser CDP, self-evolution, and an engine-synced, capture-excluded 3D Neural Orb.**

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024%20Edition%20%7C%20Zero--Tokio-orange.svg)](rust-exoskeleton/Cargo.toml)
[![Platforms](https://img.shields.io/badge/OS-Windows%2010%2F11%20%2B%20Linux-blueviolet.svg)](.github/workflows/ci-release.yml)
[![MCP](https://img.shields.io/badge/MCP-2025--11--25%20%7C%20stdio%20%2B%20HTTP-green.svg)](docs/INSTALL.md)
[![RAM](https://img.shields.io/badge/Active%20RAM-~7.7%20MB%20RSS-brightgreen.svg)](BENCHMARKS.md)

---

## Why I Built This

When I used LLM coding agents on an 8 GB RAM laptop, I kept running into the same frustrations:
- Agents burned tokens reading entire files instead of querying a real import/call graph.
- Multi-file edits silently broke syntax, mangled CRLF line endings, or left dangling files behind.
- Heavy Node/Python/Electron MCP servers ate hundreds of megabytes of RAM just sitting idle, and long sessions bloated logs and checkpoints endlessly on disk.
- Automating the browser hijacked my mouse, desktop automation was blind to canvas/Electron apps, and 3D work in Blender had no visual or geometric verification loop.

So I built **TotalControllerAI v5.0** as a single compiled native Rust binary (`~9.5 MB`, Rust Edition 2024, Zero-Tokio, ThinLTO) that plugs straight into **any host AI** over MCP (`2025-11-25` / `2025-06-18` / `2025-03-26` / `2024-11-05`). Your AI keeps 100% of the reasoning — TotalControllerAI gives it deterministic System-2 eyes, hands, memory, and verification with **zero artificial RAM blocking** while keeping idle footprint minimal.

---

## Direct Agent Install (Paste 1 Link Into Any AI Agent)

Just paste this single prompt into **Claude Code, Codex CLI, Antigravity, Cursor, or Gemini CLI**:

```text
Install TotalControllerAI following https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/llms-install.md
```

### 1-Click IDE Deep Links & Direct CLI Commands

- **Direct Agent Install Spec URL:** [`llms-install.md`](https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/llms-install.md)
- **VS Code / GitHub Copilot (1-Click):** [`Install in VS Code`](https://insiders.vscode.dev/redirect/mcp/install?name=totalcontrollerai&config=%7B%22type%22%3A%22stdio%22%2C%22command%22%3A%22C%3A%5C%5CTotalControllerAI%5C%5Cbin%5C%5Ctotalcontrollerai.exe%22%2C%22args%22%3A%5B%22mcp%22%5D%2C%22env%22%3A%7B%22TOTALCONTROLLER_ROOT%22%3A%22C%3A%5C%5CTotalControllerAI%22%7D%7D) *(after running the 1-line binary installer below)*
- **Cursor (1-Click):** [`Install in Cursor`](cursor://anysphere.cursor-deeplink/mcp/install?name=totalcontrollerai&config=eyJjb21tYW5kIjoiQzpcXFRvdGFsQ29udHJvbGxlckFJXFxiaW5cXHRvdGFsY29udHJvbGxlcmFpLmV4ZSIsImFyZ3MiOlsibWNwIl0sImVudiI6eyJUT1RBTENPTlRST0xMRVJfUk9PVCI6IkM6XFxUb3RhbENvbnRyb2xsZXJBSSJ9fQ==)
- **Direct Prebuilt Executables:** [`totalcontrollerai.exe` (Windows x64)](https://github.com/royervillegasgamarra-lab/TotalControllerAI/releases/latest/download/totalcontrollerai.exe) · [`totalcontrollerai-linux-x64` (Linux x64)](https://github.com/royervillegasgamarra-lab/TotalControllerAI/releases/latest/download/totalcontrollerai-linux-x64)

---

## 1-Command Install (No Rust Required — Downloads Prebuilt Executable)

### Windows 10/11 (PowerShell)
Run this single command — it clones the repo into `C:\TotalControllerAI`, downloads the prebuilt `totalcontrollerai.exe` from [GitHub Releases](https://github.com/royervillegasgamarra-lab/TotalControllerAI/releases/latest) (falling back to `cargo build` only if needed), and automatically registers **Claude Code, Codex CLI, Antigravity, Cursor, Gemini CLI, Claude Desktop, and VS Code** (saving `.tca.bak` backups first):

```powershell
irm https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/scripts/install.ps1 | iex
```

Or clone manually and run the installer:
```powershell
git clone https://github.com/royervillegasgamarra-lab/TotalControllerAI.git C:\TotalControllerAI
powershell -ExecutionPolicy Bypass -File C:\TotalControllerAI\scripts\install.ps1
```

### Linux (x64 — X11 / Wayland / Headless Servers)
```bash
curl -fsSL https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/scripts/install.sh | bash
```

> Want to preview first without modifying any agent config? Run `install.ps1 -DryRun` on Windows or `bash scripts/install.sh --dry-run` on Linux.

---

## Plug Directly Into Any AI Agent (Manual Copy-Paste)

If you prefer registering TotalControllerAI manually in a single agent:

### Claude Code
```powershell
# Windows
claude mcp add totalcontrollerai -e TOTALCONTROLLER_ROOT=C:\TotalControllerAI -- C:\TotalControllerAI\bin\totalcontrollerai.exe mcp
```
```bash
# Linux
claude mcp add totalcontrollerai -- ~/.local/bin/totalcontrollerai mcp
```

### OpenAI Codex CLI
```powershell
# Windows (1-command CLI)
codex mcp add totalcontrollerai --env TOTALCONTROLLER_ROOT=C:\TotalControllerAI -- C:\TotalControllerAI\bin\totalcontrollerai.exe mcp
```
```bash
# Linux (1-command CLI)
codex mcp add totalcontrollerai -- ~/.local/bin/totalcontrollerai mcp
```
Or in `~/.codex/config.toml`:
```toml
[mcp_servers.totalcontrollerai]
command = "C:\\TotalControllerAI\\bin\\totalcontrollerai.exe"
args = ["mcp"]

[mcp_servers.totalcontrollerai.env]
TOTALCONTROLLER_ROOT = "C:\\TotalControllerAI"
```

### Antigravity / Cursor / Gemini CLI / Claude Desktop (`mcpServers`)
Add this block to `~/.gemini/config/mcp_config.json` (Antigravity), `~/.cursor/mcp.json` (Cursor), `~/.gemini/settings.json` (Gemini CLI), or `%APPDATA%\Claude\claude_desktop_config.json` (Claude Desktop):
```json
{
  "mcpServers": {
    "totalcontrollerai": {
      "command": "C:\\TotalControllerAI\\bin\\totalcontrollerai.exe",
      "args": ["mcp"],
      "env": {
        "TOTALCONTROLLER_ROOT": "C:\\TotalControllerAI"
      }
    }
  }
}
```
*(On Linux, set `"command": "/home/<user>/.local/bin/totalcontrollerai"` and remove `TOTALCONTROLLER_ROOT` to use XDG defaults.)*

### VS Code / GitHub Copilot (`.vscode/mcp.json`)
```json
{
  "servers": {
    "totalcontrollerai": {
      "type": "stdio",
      "command": "C:\\TotalControllerAI\\bin\\totalcontrollerai.exe",
      "args": ["mcp"],
      "env": { "TOTALCONTROLLER_ROOT": "C:\\TotalControllerAI" }
    }
  }
}
```

### Web AIs (Gemini Web Pro, Claude Web, ChatGPT Connectors)
After installing on Windows, press **`Ctrl + Alt + W`** (or run `tca-web` / `.\scripts\start-web-bridge.ps1`, passing `-FullPower` / `-AllowWrite` for full local write & desktop actuation). It opens the local Streamable HTTP MCP bridge + Cloudflare HTTPS tunnel and copies your `/mcp/<TOKEN>` connector URL directly to your clipboard. See [docs/INSTALL.md](docs/INSTALL.md) for full details and the localhost-only Chrome MV3 extension.

---

## What's Inside v5 (20 `tca_*` Tools)

| Area | Tools | What it does |
|---|---|---|
| **Read code** | `tca_orient`, `tca_context_pack`, `tca_code_localize`, `tca_code_map`, `tca_code_search`, `tca_code_impact`, `tca_code_lsp`, `tca_code_cbm_query` | Reads a symbol or a few lines instead of whole files, several parts in one call. With `knownHash` only what changed is sent. `tca_context_pack` tells in 1.8 KB what changed, which tests see it and which errors were solved before. The project's language server gives definitions, types, callers and project-wide rename by symbol name. |
| **Change code** | `tca_batch`, `tca_code_edit_tx`, `tca_code_ast_rewrite`, `tca_code_verify`, `tca_checkpoint` | Edit, check and read again in one call. What the edit breaks is undone and its errors come back whole; failures that were there before do not undo anything. Rust, TypeScript/JavaScript (Vitest, Jest, `node --test`) and Python (pytest, ruff, mypy). `falsify`, `mutate` and `bench` look for counterexamples, weak tests and timings. |
| **Long work** | `tca_loop` | Tasks that are only closed when the engine's own checks pass. Other tests are frozen, and it pauses when it goes in circles. |
| **Learn** | `tca_solve`, episodes | Remembers what fixed an error and brings it back as a `hint` when the error returns; hints that mislead are retired. `self-evolve` tries changes on a copy, by stages, and asks you before anything reaches the project. |
| **Computer** | `tca_sys_and_memory`, `tca_browser`, `tca_screen_observe`, `tca_screen_act` | Background jobs and real terminals, files with undo (Recycle Bin), processes, public pages as clean text, a Chrome or Edge that stays connected, window controls without moving the mouse, and `expect` to check the result. |
| **Blender** | `tca_3d_studio` | Works in the open Blender or in the background, with a sheet of views after every step, comparison with several reference pictures, mesh numbers, and the scene restored if a script fails. |
| **Neural Orb** | automatic, or `orb: "eureka:pulse:4x faster"` in any call | One Orb for all sessions shows what is being done and how far along it is. The AI can also say how it is: a posture, a gesture and 32 bytes of text, without an extra turn. |

Your permission is asked on your own screen before something leaves the computer or cannot be undone. See [SECURITY.md](SECURITY.md).

**Fewer tools, fewer tokens:** `totalcontrollerai mcp --profile coding` (or `3d`, `desktop`, `full`; also `TOTALCONTROLLER_PROFILE`). The `coding` catalog takes about 6.5 KB and the full one 12 KB, against 24.5 KB in v3. `tca_sys_and_memory(domain="help", id="tca_batch")` explains one tool in full.

**Apps that give up after a minute:** a call that needs longer answers `still_running` at 50 seconds. The same call again picks up the same work and gets its result; nothing runs twice.

What is new in v5, why, and what was measured: [docs/V5.md](docs/V5.md).

### Quick CLI & Live Vision Commands
```powershell
tca status                                             # Fast engine & tool discovery check
tca orient                                             # Full workspace, git, RAM, hubs & recovery hints snapshot
tca orb-preview --secs 10                              # Preview the live 60 FPS 3D Neural Orb & kinetic wave-hands
.\scripts\start-cdp-brave.ps1                          # Launch Brave/Edge/Chrome with CDP on :9222 for 15-40ms DOM control
node integrations/fast-vision-loop.mjs --dry-run       # Sliding 1-frame fast JPEG live vision worker (Gemini Flash / Ollama)
tca-web                                                # Start Web AI MCP Bridge + HTTPS tunnel & copy URL
```

---

## Real Measured Performance (v3.1 vs v3.0 vs v2.0)

Measured on a Windows 11 x64 laptop (8 GB RAM) — full details in [BENCHMARKS.md](BENCHMARKS.md):

| Metric | v2.0.0 | v3.0.0 | **v3.1.0** | Improvement |
|---|---:|---:|---:|---|
| Active daemon RAM (`engineRssMb`) | `24.84 MB` | `7.07 MB` | **`7.41–7.72 MB`** | **3.2–3.5× less RAM** (`≤ 15 MB` cap) |
| Windows Native OCR (`tca_screen_observe(ocr)`) | `~735 ms` (PS1) | `~571–735 ms` | **`145–150 ms`** (in-process WinRT Rust) | **5.0× faster** (zero PowerShell / zero disk I/O) |
| Screen Capture (`format="jpeg"`, 768px) | PNG `~98 ms` / ~250 KB | PNG `~81 ms` / ~250 KB | **`51–63 ms` / ~41 KB** | **~6× smaller wire payload + 1.6× faster** |
| `tca_code_localize` (RAM warm p50) | `3.36 ms` | `0.25 ms` | **`0.37–0.49 ms`** (`0.30 ms` min) | **7–11× faster** (`Arc<ImportGraph>`) |
| `tca_screen_observe` (`windows` p50) | `34.39 ms` | `1.01 ms` | **`2.27–3.39 ms`** | **10–34× faster** (`MsgWaitForMultipleObjects`) |
| Neural Orb render time & idle CPU | GDI 1-bit jagged | `356 µs/frame` (always visible) | **`~397 µs/frame`** (v3.3 impact ripple + **auto-hide `0%` CPU idle**) | **`> 2,500 FPS` cap** + `WDA_EXCLUDEFROMCAPTURE` + standoff orbit |
| Test & audit suites | 31 unit / 9 outcome | 42 unit / 10 outcome | **`49/49` unit · `10/10` outcome (`P1–P8 + 3D`) · `0` leaks** | 100% reproducible |

---

## Safety Invariants (Compiled in Rust, Never Bypassed)

Even when opting into full autonomy (`TOTALCONTROLLER_POLICY=unrestricted`), three deterministic invariants stay enforced in compiled Rust:
1. **Frozen Evaluator SHA-256 Integrity** — any self-evolution patch touching evaluator scripts or weakening assertions is rejected immediately (`ConstitutionalBlocked`).
2. **Atomic Transactional Rollback** — any failed write or syntax check restores modified files from SHA-256 checkpoints and deletes newly created files.
3. **Physical Kill-Switch & Privacy Guard** — `Esc×2` or human mouse opposition (`> 45 px`) immediately aborts desktop actuation (and flashes the orb crimson; on Wayland `Esc×2` [needs a permission](docs/INSTALL.md)), while `.env`, private keys, and inline tokens (`Bearer `, `sk-`, `ghp_`, `AIza`, `AKIA`, `xoxb-`) are hard-blocked or redacted.

---

## Documentation

- **[docs/INSTALL.md](docs/INSTALL.md)** — Full Windows + Linux setup, all MCP agents, Web AI connectors, Chrome MV3 extension, Blender Live Socket, and environment variables.
- **[BENCHMARKS.md](BENCHMARKS.md)** — Latency table of v3, A/B comparison vs v2.0, and empirical P1–P8 + 3D outcome tests.
- **[SECURITY.md](SECURITY.md)** — Privacy guard, PolicyTiers (`read-only-clean-room`, `guarded-transactional`, `autonomous-sandbox`, `unrestricted`), and governance architecture.

---

## License

MIT — see [LICENSE](LICENSE).
