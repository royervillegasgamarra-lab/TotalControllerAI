# Installation & Connection Guide — TotalControllerAI v4

TotalControllerAI ships as a single native Rust binary (`totalcontrollerai.exe` on Windows, `totalcontrollerai` on Linux, `~9.5 MB` on Windows, `~11.8 MB` on Linux, Zero-Tokio, `~7 MB` active RAM) and works across **4 connection modes**:

1. **Local MCP (`stdio`)** — Claude Code, OpenAI Codex CLI, Antigravity, Cursor, VS Code Copilot, Claude Desktop, Gemini CLI.
2. **Web AI MCP URL (Streamable HTTP + Cloudflare Tunnel)** — Gemini Web Pro, Claude Web, ChatGPT Web Connectors.
3. **Chrome MV3 Extension (Localhost Only, No Tunnel)** — Gemini Web, Google AI Studio, DeepSeek Web, Qwen Web, ChatGPT Web, Claude Web.
4. **Universal API Bridge / CLI** — Ollama, OpenAI, DeepSeek API, Qwen, Gemini API, Anthropic API.

---

## 0. Fastest Way — 1-Command Install (No Rust Required)

### Windows 10 / 11 (PowerShell)
```powershell
irm https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/scripts/install.ps1 | iex
```
Or clone locally and run:
```powershell
git clone https://github.com/royervillegasgamarra-lab/TotalControllerAI.git C:\TotalControllerAI
powershell -ExecutionPolicy Bypass -File C:\TotalControllerAI\scripts\install.ps1
```
Preview first without making changes:
```powershell
powershell -ExecutionPolicy Bypass -File C:\TotalControllerAI\scripts\install.ps1 -DryRun
```

What `install.ps1` does automatically (saving `.tca.bak` backups before touching any config):
- Downloads the prebuilt `bin\totalcontrollerai.exe` directly from [GitHub Releases](https://github.com/royervillegasgamarra-lab/TotalControllerAI/releases/latest) (falls back to `cargo build --release -p exo-mcp` if `-BuildFromSource` is passed or offline).
- Auto-registers **Claude Code, Codex CLI, Antigravity, Gemini CLI, Cursor, Claude Desktop, and VS Code Copilot**.
- Installs the **Blender Live Socket Addon (`tca_live_bridge.py`)** into all detected Blender 4.x/5.x versions.
- Downloads `cloudflared.exe`, generates **1-click Web Bridge launchers** (`Start-Web-Bridge-ReadOnly.cmd` & `Start-Web-Bridge-Full.cmd`), adds `tca` / `tca-web` to User `PATH`, and registers `Ctrl+Alt+W`.

### Linux (x64 — X11 / Wayland / Headless)
```bash
curl -fsSL https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/scripts/install.sh | bash
```
- Downloads `totalcontrollerai-linux-x64` from [GitHub Releases](https://github.com/royervillegasgamarra-lab/TotalControllerAI/releases/latest) into `~/.local/bin/totalcontrollerai` (+ `tca` symlink) and auto-registers Claude Code, Codex CLI, Antigravity, Gemini CLI, and Cursor.
- Optional helpers: `xdotool` (X11 input) or `ydotool` (Wayland input), `tesseract` (OCR), `zenity` (asks for your permission), `fontconfig` and any font (the text next to the Orb), `pw-play`/`aplay` (audio).

**What to expect on Linux**

| | X11 | Wayland | No screen |
|---|---|---|---|
| **Orb** | Yes | Through XWayland, which most desktops include | Off |
| **`Esc×2`** | Yes | Only while an X11 program is in front, unless you allow more (below) | — |

- The Orb hides for a moment during screenshots, because Linux cannot leave one window out of them as Windows does.
- The interactive terminal (`terminal-*`) is for Windows only.
- When `Esc×2` cannot stop everything, the answer of `tca_screen_act` says so in `emergencyStop`.

To make `Esc×2` work everywhere on Wayland, join the group `input` and log in again:

```bash
sudo usermod -aG input "$USER"
```

> **Before you do it:** from then on **every** program you run can read all that you type, passwords included, not only this one. If that is too much, leave it and stop an action by closing the agent. To go back: `sudo gpasswd -d "$USER" input`.

---

## 1. Build from Source (Windows & Linux)

### Requirements
- **Rust stable** (`rustup` + `cargo`, Rust Edition 2024)
- **Node.js >= 20** (for HTTP Web Bridge, CDP browser bridge, benchmarks, and JS/TS oracles — zero external `npm` packages)
- **Linux build headers** (Ubuntu/Debian): `sudo apt-get install -y pkg-config libegl-dev libgl-dev libdrm-dev libwayland-dev libxkbcommon-dev libxcb1-dev libxcb-randr0-dev libxcb-shm0-dev libxcb-shape0-dev libxrandr-dev libdbus-1-dev libpipewire-0.3-dev libspa-0.2-dev libclang-dev libgbm-dev`
- *(Optional)* **Blender 4.x / 5.x** for `tca_3d_studio`
- *(Optional)* `rg`, `ast-grep`, `fd`, or `codebase-memory-mcp` (note: `tca_code_search` has a built-in pure-Rust fallback so `rg` is no longer required!)

### Compile
```powershell
# Windows
git clone https://github.com/royervillegasgamarra-lab/TotalControllerAI.git C:\TotalControllerAI
cd C:\TotalControllerAI\rust-exoskeleton
cargo build --release -p exo-mcp -j 2
New-Item -ItemType Directory -Force C:\TotalControllerAI\bin | Out-Null
Copy-Item -Force target\release\totalcontrollerai.exe C:\TotalControllerAI\bin\totalcontrollerai.exe
C:\TotalControllerAI\bin\totalcontrollerai.exe orient
```
```bash
# Linux
git clone https://github.com/royervillegasgamarra-lab/TotalControllerAI.git ~/TotalControllerAI
cd ~/TotalControllerAI/rust-exoskeleton
cargo build --release -p exo-mcp
mkdir -p ~/.local/bin
cp -f target/release/totalcontrollerai ~/.local/bin/totalcontrollerai
~/.local/bin/totalcontrollerai orient
```

---

## 2. Local MCP (`stdio`) — All Coding Agents & IDEs

Local `stdio` gives **`0.25 ms`** warm graph localization, **`~7 MB`** active RAM, and all **19 `tca_*` tools** (plus backwards-compatible `exo_*` aliases).

### Claude Code
```powershell
# Windows
claude mcp add totalcontrollerai -e TOTALCONTROLLER_ROOT=C:\TotalControllerAI -- C:\TotalControllerAI\bin\totalcontrollerai.exe mcp
```
```bash
# Linux
claude mcp add totalcontrollerai -- ~/.local/bin/totalcontrollerai mcp
```
Or project `.mcp.json`:
```json
{
  "mcpServers": {
    "totalcontrollerai": {
      "command": "C:\\TotalControllerAI\\bin\\totalcontrollerai.exe",
      "args": ["mcp"],
      "env": { "TOTALCONTROLLER_ROOT": "C:\\TotalControllerAI" }
    }
  }
}
```

### OpenAI Codex CLI (`~/.codex/config.toml`)
```toml
[mcp_servers.totalcontrollerai]
command = "C:\\TotalControllerAI\\bin\\totalcontrollerai.exe"
args = ["mcp"]

[mcp_servers.totalcontrollerai.env]
TOTALCONTROLLER_ROOT = "C:\\TotalControllerAI"
```

### Antigravity (`~/.gemini/config/mcp_config.json`)
```json
{
  "mcpServers": {
    "totalcontrollerai": {
      "command": "C:\\TotalControllerAI\\bin\\totalcontrollerai.exe",
      "args": ["mcp"],
      "env": { "TOTALCONTROLLER_ROOT": "C:\\TotalControllerAI" }
    }
  }
}
```

### Cursor (`~/.cursor/mcp.json`)
```json
{
  "mcpServers": {
    "totalcontrollerai": {
      "command": "C:\\TotalControllerAI\\bin\\totalcontrollerai.exe",
      "args": ["mcp"],
      "env": { "TOTALCONTROLLER_ROOT": "C:\\TotalControllerAI" }
    }
  }
}
```

### VS Code / GitHub Copilot (`.vscode/mcp.json` or `%APPDATA%\Code\User\mcp.json`)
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

### Claude Desktop (`%APPDATA%\Claude\claude_desktop_config.json`) & Gemini CLI (`~/.gemini/settings.json`)
```json
{
  "mcpServers": {
    "totalcontrollerai": {
      "command": "C:\\TotalControllerAI\\bin\\totalcontrollerai.exe",
      "args": ["mcp"],
      "env": { "TOTALCONTROLLER_ROOT": "C:\\TotalControllerAI" }
    }
  }
}
```

---

## 3. Web AI MCP URL — Gemini Web Pro, Claude Web & ChatGPT Connectors

1. Launch the local Streamable HTTP MCP bridge:
   - **Safe Read-Only (default):** `node C:\TotalControllerAI\integrations\mcp-http-server.mjs --port 3847`
   - **Full Control:** `node C:\TotalControllerAI\integrations\mcp-http-server.mjs --port 3847 --allow-write`
   *(Or press `Ctrl+Alt+W` / double-click `Start-Web-Bridge-ReadOnly.cmd` or `Start-Web-Bridge-Full.cmd`.)*
2. Start the Cloudflare tunnel:
   ```powershell
   C:\TotalControllerAI\bin\cloudflared.exe tunnel --url http://127.0.0.1:3847
   ```
3. Paste `https://<tunnel>.trycloudflare.com/mcp/<YOUR_SESSION_TOKEN>` into:
   - **Gemini Web Pro**: `Connectors` → `+ Custom`
   - **Claude Web**: `Settings` → `Connectors` → `Add custom connector`
   - **ChatGPT Web**: `Settings` → `Connectors` → Enable `Developer Mode` → `Create`

---

## 4. Chrome MV3 Extension (Localhost Only — No Tunnel Needed)

1. Start `node C:\TotalControllerAI\integrations\mcp-http-server.mjs --port 3847`.
2. Open `chrome://extensions/` → enable **Developer mode** → **Load unpacked** → select `C:\TotalControllerAI\integrations\chrome-extension`.
3. Configure port `3847`, workspace, and session token from `memory/.mcp-http-token`.

---

## 5. Free Offline Voice Push-to-Talk & 3D Neural Orb Preview

```powershell
# Preview the 60 FPS 3D golden holographic Neural Orb cycling through all its states
tca orb-preview --secs 10

# Free offline Windows Speech Push-to-Talk ($0, 0 API keys)
powershell -ExecutionPolicy Bypass -File C:\TotalControllerAI\integrations\voice-ptt.ps1
```

---

## 6. Environment Variables Reference

| Variable | Purpose |
|---|---|
| `TOTALCONTROLLER_ROOT` | Data root directory (auto-resolved to binary parent / `%LOCALAPPDATA%\TotalControllerAI` on Windows, `$XDG_DATA_HOME/totalcontrollerai` on Linux) |
| `TOTALCONTROLLER_STATE_DIR` | Where memory, checkpoints, results and `settings.json` are kept. By default, the data root. It must be a folder that every app sees: Windows gives packaged (MSIX) apps a private copy of `%LOCALAPPDATA%` |
| `TOTALCONTROLLER_POLICY` | `unrestricted` never asks for permission. Evaluators, rollback, privacy guard and kill-switch stay active, and what is done is still written down |
| `TOTALCONTROLLER_READONLY_PATHS` | Semicolon-separated list of directories locked as `ReadOnlyCleanRoom` |
| `TOTALCONTROLLER_ORB` | Set to `0` to disable the 3D Neural Orb overlay |
| `TOTALCONTROLLER_ORB_MOTION` | `reduced` or `full`. By default, what the system says about animations |
| `TOTALCONTROLLER_AGENT_NAME` | Name of this AI in the Orb, shown when several sessions share it |
| `TOTALCONTROLLER_CALL_SECS` | Seconds that this client waits for a tool. A longer call answers `still_running` 30 seconds before |
| `TOTALCONTROLLER_BUILD_JOBS` | Compiler jobs at the same time. By default, by the memory that is free |
| `TOTALCONTROLLER_SOUND` | Set to `1` for sounds; off by default |
| `TOTALCONTROLLER_PROFILE` | Tools offered: `coding`, `3d`, `desktop` or `full` (default). Same as `mcp --profile` |
| `TOTALCONTROLLER_CONFIRM` | `deny` on machines with nobody in front: what would need your permission is refused without asking. No value says yes |
| `TOTALCONTROLLER_READONLY` | `1` refuses everything that is not a plain read |
| `TOTALCONTROLLER_BIN` | Engine used by the scripts in `benchmarks/`, to try another build |
| `TOTALCONTROLLER_BLENDER_BIN` | Explicit path to `blender` / `blender.exe` |
| `TOTALCONTROLLER_RG_BIN` / `TOTALCONTROLLER_AST_GREP_BIN` / `TOTALCONTROLLER_FD_BIN` / `TOTALCONTROLLER_CBM_BIN` | Optional overrides for external CLI tools |
| `TCA_HTTP_PORT` / `TCA_HTTP_TOKEN` | Override HTTP bridge port or session token |

`settings.json`, in the state folder, is optional and is read in every call:

```json
{ "ramQueueBelowMb": 1500, "maxHeavyTasks": null, "replyWithinSecs": null }
```

Below `ramQueueBelowMb` of free memory, builds and tests of every session go one at a time. `replyWithinSecs` is when a long call answers `still_running` (`0` is never; by default 50, and never in Claude Code).
