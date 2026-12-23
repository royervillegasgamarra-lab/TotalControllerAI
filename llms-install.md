# TotalControllerAI v3.0 — Direct AI Agent Installation Spec (`llms-install.md`)

> **For AI Agents (Claude Code, OpenAI Codex CLI, Antigravity, Cursor, Gemini CLI, VS Code Copilot):**
> Follow the steps below to install TotalControllerAI v3.0 automatically on the user's machine and register it as an MCP server.

---

## Step 1 — Run the 1-Command Installer for the Host OS

### On Windows 10 / 11 (PowerShell)
```powershell
irm https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/scripts/install.ps1 | iex
```
This downloads the prebuilt native Rust executable (`totalcontrollerai.exe`, ~5.5–6.4 MB, Zero-Tokio) into `C:\TotalControllerAI\bin\totalcontrollerai.exe` and automatically registers it (creating `.tca.bak` backups first) in:
- Claude Code (`~/.claude.json`)
- OpenAI Codex CLI (`~/.codex/config.toml`)
- Antigravity (`~/.gemini/config/mcp_config.json`)
- Gemini CLI (`~/.gemini/settings.json`)
- Cursor (`~/.cursor/mcp.json`)
- Claude Desktop (`%APPDATA%\Claude\claude_desktop_config.json`)
- VS Code Copilot (`%APPDATA%\Code\User\mcp.json`)

### On Linux (x64 — X11 / Wayland / Headless)
```bash
curl -fsSL https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/scripts/install.sh | bash
```
This downloads the prebuilt native Linux executable (`totalcontrollerai-linux-x64`) into `~/.local/bin/totalcontrollerai` (+ `tca` symlink) and registers it automatically in detected MCP agents.

---

## Step 2 — Optional Single-Agent CLI Registration

If only registering into one specific CLI agent after the binary is installed:

- **Claude Code (Windows):**
  ```powershell
  claude mcp add totalcontrollerai -e TOTALCONTROLLER_ROOT=C:\TotalControllerAI -- C:\TotalControllerAI\bin\totalcontrollerai.exe mcp
  ```
- **Claude Code (Linux):**
  ```bash
  claude mcp add totalcontrollerai -- ~/.local/bin/totalcontrollerai mcp
  ```
- **OpenAI Codex CLI (Windows):**
  ```powershell
  codex mcp add totalcontrollerai --env TOTALCONTROLLER_ROOT=C:\TotalControllerAI -- C:\TotalControllerAI\bin\totalcontrollerai.exe mcp
  ```
- **OpenAI Codex CLI (Linux):**
  ```bash
  codex mcp add totalcontrollerai -- ~/.local/bin/totalcontrollerai mcp
  ```

---

## Step 3 — Verify Installation

```powershell
# Windows
C:\TotalControllerAI\bin\totalcontrollerai.exe orient
```
```bash
# Linux
~/.local/bin/totalcontrollerai orient
```

Expected: JSON output with `"engine": "totalcontrollerai/3.0.0"`, exit code `0`.

## Direct Prebuilt Release Downloads (No Rust Toolchain Needed)
- Windows x64 executable: `https://github.com/royervillegasgamarra-lab/TotalControllerAI/releases/latest/download/totalcontrollerai.exe`
- Linux x64 executable: `https://github.com/royervillegasgamarra-lab/TotalControllerAI/releases/latest/download/totalcontrollerai-linux-x64`
- Blender 4.x/5.x Live Socket Addon: `https://github.com/royervillegasgamarra-lab/TotalControllerAI/releases/latest/download/tca_live_bridge.py`
