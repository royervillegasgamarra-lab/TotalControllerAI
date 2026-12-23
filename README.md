# TotalControllerAI v3.1

> **I built TotalControllerAI because I wanted every AI coding agent I use — Claude Code, Codex, Antigravity, Cursor, Gemini CLI, or even Web AIs — to have a single ultra-light native Rust System-2 engine (`~7.7 MB` RAM, `≤ 25 MB` O(1) disk, `0.30–0.49 ms` warm code localization, `145 ms` in-process WinRT OCR, `51–63 ms` fast JPEG vision, Windows + Linux) with real AST verification, live multi-angle desktop & Blender inspection, browser CDP, self-evolution, and an auto-hiding 3D holographic neural orb with kinetic energy-wave hands.**

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024%20Edition%20%7C%20Zero--Tokio-orange.svg)](rust-exoskeleton/Cargo.toml)
[![Platforms](https://img.shields.io/badge/OS-Windows%2010%2F11%20%2B%20Linux-blueviolet.svg)](.github/workflows/ci-release.yml)
[![MCP](https://img.shields.io/badge/MCP-2025--06--18%20%7C%20stdio%20%2B%20HTTP-green.svg)](docs/INSTALL.md)
[![RAM](https://img.shields.io/badge/Active%20RAM-~7.7%20MB%20RSS-brightgreen.svg)](BENCHMARKS.md)

---

## Why I Built This

When I used LLM coding agents on an 8 GB RAM laptop, I kept running into the same frustrations:
- Agents burned tokens reading entire files instead of querying a real import/call graph.
- Multi-file edits silently broke syntax, mangled CRLF line endings, or left dangling files behind.
- Heavy Node/Python/Electron MCP servers ate hundreds of megabytes of RAM just sitting idle, and long sessions bloated logs and checkpoints endlessly on disk.
- Automating the browser hijacked my mouse, desktop automation was blind to canvas/Electron apps, and 3D work in Blender had no visual or geometric verification loop.

So I built **TotalControllerAI v3.1** as a single compiled native Rust binary (`~5.57 MB`, Rust Edition 2024, Zero-Tokio, ThinLTO) that plugs straight into **any host AI** over MCP. Your AI keeps 100% of the reasoning — TotalControllerAI gives it deterministic System-2 eyes, hands, memory, and verification.

---

## Direct Agent Install (Paste 1 Link Into Any AI Agent)

Just paste this single prompt into **Claude Code, Codex CLI, Antigravity, Cursor, or Gemini CLI**:

```text
Install TotalControllerAI v3.1 following https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/llms-install.md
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
After installing on Windows, press **`Ctrl + Alt + W`** (or run `tca-web` / `Start-Web-Bridge-ReadOnly.cmd`). It opens the local Streamable HTTP MCP bridge + Cloudflare HTTPS tunnel and copies your `/mcp/<TOKEN>` connector URL directly to your clipboard. See [docs/INSTALL.md](docs/INSTALL.md) for full details and the localhost-only Chrome MV3 extension.

---

## What's Inside v3.1 (18 Unified `tca_*` Tools)

| Pillar | Tools | What It Does |
|---|---|---|
| **1. Zero-Clone Code Graph & Native Search** | `tca_code_localize`, `tca_code_map`, `tca_code_impact`, `tca_code_search`, `tca_code_lsp`, `tca_code_cbm_query` | Parallel `std::thread::scope` AST parsing (`oxc_parser` for JS/TS, Python, and full-span Rust parser with cross-crate `super::`/`self::` graph); warm `Arc<ImportGraph>` RAM LRU hits in **`0.30–0.49 ms`**; built-in pure-Rust `ignore::WalkBuilder` search fallback when `rg` isn't installed; on-demand external LSP. |
| **2. Atomic Transactional Editing & Oracles** | `tca_code_edit_tx`, `tca_code_ast_rewrite`, `tca_code_verify`, `tca_batch`, `tca_solve` | Serena-style `symbolName` body replacement across TS/JS, Python & Rust; pre/post syntax validation (JS/TS, Rust, JSON); SHA-256 atomic rollback of modified **and newly created** files; SplitMix64 property falsification (`falsify`), JS/TS & Rust AST mutation testing (`mutate`), micro-benchmarks (`bench`), and MAP-Elites tournament (`tca_solve`). |
| **3. Trace-Driven Self-Improvement & O(1) Governor** | `tca_solve(mode="self-evolve")`, `tca_orient`, `tca_sys_and_memory`, `tca_checkpoint` | Records every MCP call in an O(1) 2 MB ring buffer (`trajectories.jsonl` → 75% distilled into `tool-stats.json`); zero-LLM `MicroReflector` learns `recovered_by` edges into the BM25 Knowledge Graph and compiles repeated 3–6 step workflows into macros; `self-evolve` evaluates patches under a **Frozen Evaluator SHA-256 guard** (`ConstitutionalBlocked` on tampering); auto-prunes checkpoints (`≤ 25` / `≤ 15 MB`), captures (`≤ 10` `.png`/`.jpg` / 24h), and graph memory (`≤ 256` nodes / `≤ 512` edges). |
| **4. Auto-Hiding 3D Neural Orb v3.2 + Kinetic Wave-Hands** | Automatic on MCP + `tca orb-preview` | Pure-Rust 32-bit per-pixel alpha (`UpdateLayeredWindow` on Windows; Wayland/X11 dynamic backend + headless no-op on Linux) rendering a clean floating 144×144 3D golden neural-filament sphere (outer RAM ring removed). **Stays completely hidden (`SW_HIDE`, `0.000%` CPU)** when idle and smoothly manifests only while working — stretching luminous braided energy-wave "hands" in sync with code edits, clicks, drags, and 3D sculpts at **`280–307 µs/frame` (`> 3,250 FPS` capacity)**. Disable anytime with `TOTALCONTROLLER_ORB=0` / `TOTALCONTROLLER_SOUND=0`. |
| **5. Live Fluid Desktop Vision, WinRT OCR & Browser CDP** | `tca_screen_observe`, `tca_screen_act`, `tca_browser` + `fast-vision-loop.mjs` | Pure in-process Rust **`Windows.Media.Ocr`** (**`145 ms`**, zero PowerShell, zero temp files — **5× faster** than v3.0); fast 768px Q78 JPEG capture (`format="jpeg"`, **`51–63 ms`**, ~41 KB); **1-turn multi-angle viewport orbit macro `sweep-capture`** (4 live angles stitched into a 2×2 JPEG sheet with middle-mouse drag support); sliding 1-frame live vision worker (`integrations/fast-vision-loop.mjs`); zero-cursor-hijack CDP browser control (`scripts/start-cdp-brave.ps1` + `tca_browser`); protected by **`Esc×2` + human mouse-opposition (`> 45 px`) instant Kill-Switch**. |
| **6. Live Blender 3D Studio & 2×2 Orbit Sheet** | `tca_3d_studio` + `tca_live_bridge.py` v3.1 | 4-stage organic sculpting DSL (`metaball`, `skin_skeleton`, `curve_loft`, `voxel_union`, `sculpt_brush`, `lattice_deform`, `pbr_material`), `< 400 ms` live Blender socket mode with built-in **`tca_live_orbit_sheet`** (4-angle 2×2 studio Workbench sheet + floating-island & manifold `MeshOracle` returned inline directly from open Blender), quantitative **Silhouette IoU**, and byte-exact `.blend` rollback. |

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
| Neural Orb render time & idle CPU | GDI 1-bit jagged | `356 µs/frame` (always visible) | **`280–307 µs/frame`** (**auto-hide `0%` CPU idle**) | **3,255–3,569 FPS cap** + kinetic wave-hands |
| Test & audit suites | 31 unit / 9 outcome | 42 unit / 10 outcome | **`43/43` unit · `10/10` outcome (`P1–P8 + 3D`) · `0` leaks** | 100% reproducible |

---

## Safety Invariants (Compiled in Rust, Never Bypassed)

Even when opting into full autonomy (`TOTALCONTROLLER_POLICY=unrestricted`), three deterministic invariants stay enforced in compiled Rust:
1. **Frozen Evaluator SHA-256 Integrity** — any self-evolution patch touching evaluator scripts or weakening assertions is rejected immediately (`ConstitutionalBlocked`).
2. **Atomic Transactional Rollback** — any failed write or syntax check restores modified files from SHA-256 checkpoints and deletes newly created files.
3. **Physical Kill-Switch & Privacy Guard** — `Esc×2` or human mouse opposition (`> 45 px`) immediately aborts desktop actuation (and flashes the orb crimson), while `.env`, private keys, and inline tokens (`Bearer `, `sk-`, `ghp_`, `AIza`, `AKIA`, `xoxb-`) are hard-blocked or redacted.

---

## Documentation

- **[docs/INSTALL.md](docs/INSTALL.md)** — Full Windows + Linux setup, all MCP agents, Web AI connectors, Chrome MV3 extension, Blender Live Socket, and environment variables.
- **[BENCHMARKS.md](BENCHMARKS.md)** — Full 18-tool latency table, A/B comparison vs v2.0, and empirical P1–P8 + 3D outcome tests.
- **[SECURITY.md](SECURITY.md)** — Privacy guard, PolicyTiers (`read-only-clean-room`, `guarded-transactional`, `autonomous-sandbox`, `unrestricted`), and governance architecture.

---

## License

MIT — see [LICENSE](LICENSE).
