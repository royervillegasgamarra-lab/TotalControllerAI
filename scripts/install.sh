#!/usr/bin/env bash
# TotalControllerAI v3.0 — 1-Command Installer & MCP Auto-Configurator (Linux x64)
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/scripts/install.sh | bash
#   bash scripts/install.sh [--dry-run] [--build-from-source] [--skip-clients]

set -euo pipefail

REPO_URL="https://github.com/royervillegasgamarra-lab/TotalControllerAI"
RELEASE_BIN_URL="${REPO_URL}/releases/latest/download/totalcontrollerai-linux-x64"
INSTALL_ROOT="${TOTALCONTROLLER_ROOT:-${XDG_DATA_HOME:-$HOME/.local/share}/totalcontrollerai}"
BIN_DIR="$HOME/.local/bin"
BIN_PATH="$BIN_DIR/totalcontrollerai"

DRY_RUN=0
BUILD_FROM_SOURCE=0
SKIP_CLIENTS=0

for arg in "$@"; do
  case "$arg" in
    --dry-run) DRY_RUN=1 ;;
    --build-from-source) BUILD_FROM_SOURCE=1 ;;
    --skip-clients) SKIP_CLIENTS=1 ;;
  esac
done

echo "=== TotalControllerAI v3.0 Linux Setup ==="
echo "Data Root: $INSTALL_ROOT | Bin: $BIN_PATH | DryRun: $DRY_RUN"

SCRIPT_DIR=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "[DRY-RUN] Would install binary -> $BIN_PATH (and symlink 'tca')"
  echo "[DRY-RUN] Would auto-register detected MCP clients (Claude Code, Codex CLI, Antigravity, Gemini CLI, Cursor)"
  exit 0
fi

mkdir -p "$BIN_DIR" "$INSTALL_ROOT"

# 1. Obtain native Linux binary (prebuilt Release -> local Cargo source build fallback)
DOWNLOADED=0
if [[ "$BUILD_FROM_SOURCE" -eq 0 ]]; then
  echo "Downloading prebuilt totalcontrollerai-linux-x64 from GitHub Releases..."
  if curl -fsSL "$RELEASE_BIN_URL" -o "${BIN_PATH}.download" && [[ -s "${BIN_PATH}.download" ]]; then
    chmod +x "${BIN_PATH}.download"
    mv -f "${BIN_PATH}.download" "$BIN_PATH"
    DOWNLOADED=1
    echo "[OK] Installed prebuilt binary -> $BIN_PATH"
  else
    rm -f "${BIN_PATH}.download"
    echo "[INFO] Prebuilt Linux release binary unavailable; falling back to Cargo source build..."
  fi
fi

if [[ "$DOWNLOADED" -eq 0 ]]; then
  SRC_ROOT=""
  if [[ -n "$SCRIPT_DIR" && -f "$SCRIPT_DIR/../rust-exoskeleton/Cargo.toml" ]]; then
    SRC_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
  else
    SRC_ROOT="$INSTALL_ROOT/src"
    if [[ ! -d "$SRC_ROOT/rust-exoskeleton" ]]; then
      git clone "${REPO_URL}.git" "$SRC_ROOT"
    fi
  fi
  (cd "$SRC_ROOT/rust-exoskeleton" && cargo build --release -p exo-mcp)
  cp -f "$SRC_ROOT/rust-exoskeleton/target/release/totalcontrollerai" "$BIN_PATH"
  chmod +x "$BIN_PATH"
  echo "[OK] Compiled native binary -> $BIN_PATH"
fi

ln -sf "$BIN_PATH" "$BIN_DIR/tca"
"$BIN_PATH" status >/dev/null
echo "[OK] Smoke check passed ($("$BIN_PATH" status | grep -o '"engine":[^,]*' || echo 'ready'))"

# 2. Auto-register detected MCP clients safely (creating .tca.bak backups first)
register_json_mcp() {
  local name="$1"
  local cfg="$2"
  local parent
  parent="$(dirname "$cfg")"
  [[ -d "$parent" ]] || return 0
  if [[ -f "$cfg" ]]; then
    cp -f "$cfg" "${cfg}.tca.bak"
  fi
  if command -v node >/dev/null 2>&1; then
    node -e '
      const fs = require("fs");
      const [p, bin, root] = process.argv.slice(1);
      let o = {};
      if (fs.existsSync(p)) {
        const raw = fs.readFileSync(p, "utf8").trim();
        if (raw) o = JSON.parse(raw);
      }
      if (!o.mcpServers || typeof o.mcpServers !== "object") o.mcpServers = {};
      o.mcpServers.totalcontrollerai = { command: bin, args: ["mcp"], env: { TOTALCONTROLLER_ROOT: root } };
      fs.writeFileSync(p, JSON.stringify(o, null, 2) + "\n", "utf8");
    ' "$cfg" "$BIN_PATH" "$INSTALL_ROOT"
    echo "[OK] Registered in $name ($cfg)"
  elif command -v python3 >/dev/null 2>&1; then
    python3 - "$cfg" "$BIN_PATH" "$INSTALL_ROOT" <<'PY'
import json, os, sys
p, bin_path, root = sys.argv[1:4]
data = {}
if os.path.exists(p):
    with open(p, "r", encoding="utf-8") as f:
        raw = f.read().strip()
        if raw:
            data = json.loads(raw)
data.setdefault("mcpServers", {})["totalcontrollerai"] = {
    "command": bin_path,
    "args": ["mcp"],
    "env": {"TOTALCONTROLLER_ROOT": root},
}
with open(p, "w", encoding="utf-8") as f:
    json.dump(data, f, indent=2)
    f.write("\n")
PY
    echo "[OK] Registered in $name ($cfg)"
  fi
}

if [[ "$SKIP_CLIENTS" -eq 0 ]]; then
  register_json_mcp "Antigravity" "$HOME/.gemini/config/mcp_config.json"
  register_json_mcp "Gemini CLI" "$HOME/.gemini/settings.json"
  register_json_mcp "Claude Code" "$HOME/.claude.json"
  register_json_mcp "Cursor" "$HOME/.cursor/mcp.json"

  CODEX_CFG="$HOME/.codex/config.toml"
  if [[ -d "$(dirname "$CODEX_CFG")" ]]; then
    if [[ ! -f "$CODEX_CFG" ]] || ! grep -q '\[mcp_servers\.totalcontrollerai\]' "$CODEX_CFG"; then
      [[ -f "$CODEX_CFG" ]] && cp -f "$CODEX_CFG" "${CODEX_CFG}.tca.bak"
      cat >> "$CODEX_CFG" <<EOF

[mcp_servers.totalcontrollerai]
command = "$BIN_PATH"
args = ["mcp"]

[mcp_servers.totalcontrollerai.env]
TOTALCONTROLLER_ROOT = "$INSTALL_ROOT"
EOF
      echo "[OK] Registered in Codex CLI ($CODEX_CFG)"
    fi
  fi
fi

echo ""
echo "TotalControllerAI v3.0 setup complete! Ensure $BIN_DIR is in your PATH, then run: tca orient"
