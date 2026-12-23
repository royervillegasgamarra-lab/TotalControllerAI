# Security Policy & Governance Model — TotalControllerAI v3.1

TotalControllerAI gives LLMs deterministic, low-latency access to local codebases, cross-platform multi-monitor UI automation (clipboard, window management, OCR, CDP), persistent TTL LSP intelligence, governed command execution, self-evolution, and live Blender 3D sculpting. Security is enforced **in compiled Rust** rather than by prompt instructions alone.

## Three Non-Negotiable Safety Invariants (Never Bypassed)

1. **Frozen Evaluator SHA-256 Integrity (`exo-code/src/solve.rs`)**
   - Before and after every `tca_solve(mode="self-evolve")` evaluation cycle, evaluator assets (`benchmarks/run-outcome-tests.mjs` and workspace unit test suites) are SHA-256 hashed.
   - Any candidate patch attempting to modify evaluator files or weaken assertions is rejected immediately with `ConstitutionalBlocked`.

2. **Atomic Transactional Rollback (`exo-code/src/edit_tx.rs`, `exo-core/src/checkpoint.rs`)**
   - Every multi-file edit, symbolic replacement, AST rewrite, or self-evolution patch runs pre-flight and post-write syntax validation (JS/TS via `oxc_parser`, Rust via lexical validator, JSON).
   - Any write or validation failure atomically restores modified files from SHA-256 checkpoints **and** deletes newly created files (`created_files`).

3. **Physical Kill-Switch & Zero-Leak Privacy Guard (`exo-desktop/src/killswitch.rs`, `exo-core/src/privacy.rs`)**
   - **`Esc×2`** (`< 800 ms`) or **human mouse opposition (`> 45 px`)** aborts desktop actuation immediately, releases held inputs, and flashes Neural Orb v3.3 crimson (`OrbState::Alert`).
   - Hard-blocks reading, editing, searching, or checkpointing `.env`, `.env.local`, `.env.production`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `credentials.json`, `mcp_oauth_tokens.json`, `~/.ssh/*`, and `~/.aws/credentials` (safe templates like `.env.example` remain readable).
   - Redacts inline secret tokens (`Bearer `, `sk-`, `sk-proj-`, `sk-ant-`, `ghp_`, `github_pat_`, `AIza`, `AKIA`, `xoxb-`, `xoxp-`) with UTF-8 char-boundary safety before returning output or persisting logs.

## Constitutional Policy Tiers (`exo-core/src/governance.rs`)

- `read-only-clean-room`: Blocks all file writes, AST rewrites, `exec` commands, 3D exports, and checkpoint restores (configure via `memory/workspaces.json` or `TOTALCONTROLLER_READONLY_PATHS`).
- `guarded-transactional` (default): Enforces frozen-file protection, pre/post syntax checks, SHA-256 checkpoints, and automatic rollback.
- `autonomous-sandbox`: Rapid iteration for disposable scratch directories.
- `unrestricted` (opt-in per workspace or via `TOTALCONTROLLER_POLICY=unrestricted`): Full-autonomy execution without friction while keeping all three non-negotiable invariants active (never downgrades `read-only-clean-room`).

## Additional Defense & Resource Layers

- **Safe-By-Default Web HTTP Bridge (`integrations/mcp-http-server.mjs`)**: Binds strictly to `127.0.0.1`, uses constant-time token comparison (`crypto.timingSafeEqual`), and defaults to `--read-only` (an allowlist of read calls, checked on the canonical tool name so `exo_*` aliases cannot bypass it, and enforced a second time inside the engine through `TOTALCONTROLLER_READONLY=1`; `tca_code_verify` and `tca_3d_studio(inspect)` are blocked too because they run project code or write files) unless explicitly launched with `--allow-write` (or `-FullPower` in `scripts/start-web-bridge.ps1`).
- **Framing & Subprocess Containment (`exo-mcp/src/mcp_server.rs`, `exo-code/src/oracles.rs`)**: Enforces a `16 MiB` upper bound on `Content-Length` JSON-RPC frames and terminates full descendant process trees (`taskkill /T /F` on Windows, `pkill -KILL -P` on Unix) whenever a verification step or `exec` command times out.
- **Capture-Isolated Overlay (`exo-desktop/src/overlay.rs`)**: Applies `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` on Windows so Neural Orb v3.3 and `flash_guide_halo` remain visible to the user without leaking into DXGI/`xcap` screenshots or OCR reads.
- **Zero-Friction Local Power + O(1) Disk & Idle Cleanup (`exo-core`, `exo-system`, `exo-code/src/lsp.rs`)**: Admits full local execution by default (`RamAdmissionMode::AdmitFull`) with **no artificial RAM blocks** on builds, tests, mutation testing, `tca_solve`, or LSP daemons (strict RAM throttling is opt-in via `TOTALCONTROLLER_RAM_GUARD=1`). Keeps idle footprint minimal via O(1) disk caps (`2 MB` trajectories, `25` checkpoints / `15 MB`, `10` captures / 24h, `256` graph nodes / `512` edges, `10` Pareto niches), a **90 s idle-TTL LSP reaper** (up to 4 LRU warm daemons, cleaned up on EOF), and kernel-serialized builds via `HeavyTaskLock` (`share_mode(0)` on Windows, `flock` on Unix).
- **Local-Only Blender Live Socket (`integrations/blender-addon/tca_live_bridge.py` v3.2)**: Binds strictly to loopback `127.0.0.1:9876` for zero-friction local viewport sculpting without exposing any external network interface.

## Reporting a Vulnerability

Please do not open public GitHub issues for security vulnerabilities. Report them privately via GitHub Security Advisories on this repository.
