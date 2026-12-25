# Security Policy & Governance Model — TotalControllerAI v5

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
   - On Linux, X11 reports the key. Wayland does not: there `Esc×2` works everywhere only for members of the group `input`, and otherwise `tca_screen_act` says in `emergencyStop` that it is limited. The engine looks only for Escape and keeps no key, but that group lets every program of the user read the keyboard, so joining it is left to the user.
   - Hard-blocks reading, editing, searching, or checkpointing `.env`, `.env.local`, `.env.production`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `credentials.json`, `mcp_oauth_tokens.json`, `~/.ssh/*`, and `~/.aws/credentials` (safe templates like `.env.example` remain readable).
   - Redacts inline secret tokens (`Bearer `, `sk-`, `sk-proj-`, `sk-ant-`, `ghp_`, `github_pat_`, `AIza`, `AKIA`, `xoxb-`, `xoxp-`) with UTF-8 char-boundary safety before returning output or persisting logs.

## Constitutional Policy Tiers (`exo-core/src/governance.rs`)

- `read-only-clean-room`: Blocks all file writes, AST rewrites, `exec` commands, 3D exports, and checkpoint restores (configure via `memory/workspaces.json` or `TOTALCONTROLLER_READONLY_PATHS`).
- `guarded-transactional` (default): Enforces frozen-file protection, pre/post syntax checks, SHA-256 checkpoints, and automatic rollback.
- `autonomous-sandbox`: Rapid iteration for disposable scratch directories.
- `unrestricted` (opt-in per workspace or via `TOTALCONTROLLER_POLICY=unrestricted`): Full-autonomy execution without friction while keeping all three non-negotiable invariants active (never downgrades `read-only-clean-room`).

## Asking You First (`exo-core/src/risk.rs`, `exo-mcp/src/gate.rs`, `exo-desktop/src/confirm.rs`)

Every call has a reach: observe, reversible change, run something, leave this computer, or cannot be undone. The last two (`git push`, publishing, sending a form, paying, deleting for good, stopping a program) open a window on your screen with what is going to be done.

- The answer is No unless you press Yes, and also after 50 seconds. Keys and clicks made by programs are ignored, the engine touches nothing on the screen while it asks, and the Orb shows that it is waiting.
- Once text from outside was read (a page, the screen, a mail window), commands that the engine does not recognise ask too: that text could be giving orders. You can allow them for the session.
- `TOTALCONTROLLER_POLICY=unrestricted`, set by you, skips the questions. `TOTALCONTROLLER_CONFIRM=deny` refuses instead of asking.
- What is done is written in `audit/actions.jsonl`, each line chained to the one before by its hash, with who allowed it and how to undo it. `tca_sys_and_memory(domain="audit")` reads it and says if a line was changed. Moves, copies and deletions made through the engine can be undone; deletions go to the Recycle Bin.

**What this is not.** Reading a command to judge it is a net, not a sandbox: a script can hide what it does, and other tools of your assistant do not go through here. A program that already runs as you could answer the window or rewrite the whole log. Remote-control software that injects input cannot press the window.

## Other limits

- **Web pages** (`exo-system/src/web.rs`): only public addresses, checked after resolving the name and on every redirect, so a page cannot reach your network through the engine.
- **Jobs** (`exo-system/src/jobs.rs`): background programs end with the session, with everything they started.
- **Self-improvement** (`exo-code/src/evolve.rs`): candidates run on a copy of the project, but as normal programs: they are not isolated from the rest of the computer. Evaluators come from the original, and the winner needs your permission.
- **Memory of errors** (`exo-code/src/episodes.rs`): `memory/episodes.json` keeps short differences of your code, without recognised secrets, and only shows them in the same project. So do lessons, the knowledge graph and `tca_checkpoint(list)`; `allProjects: true` asks for everything.

## Additional Defense & Resource Layers

- **Safe-By-Default Web HTTP Bridge (`integrations/mcp-http-server.mjs`)**: Binds strictly to `127.0.0.1`, uses constant-time token comparison (`crypto.timingSafeEqual`), and defaults to `--read-only` (an allowlist of read calls, checked on the canonical tool name so `exo_*` aliases cannot bypass it, and enforced a second time inside the engine through `TOTALCONTROLLER_READONLY=1`; `tca_code_verify` and `tca_3d_studio(inspect)` are blocked too because they run project code or write files) unless explicitly launched with `--allow-write` (or `-FullPower` in `scripts/start-web-bridge.ps1`).
- **Framing & Subprocess Containment (`exo-mcp/src/mcp_server.rs`, `exo-code/src/oracles.rs`)**: Enforces a `16 MiB` upper bound on `Content-Length` JSON-RPC frames and terminates full descendant process trees (`taskkill /T /F` on Windows, `pkill -KILL -P` on Unix) whenever a verification step or `exec` command times out.
- **Capture-Isolated Overlay (`exo-desktop/src/overlay.rs`)**: Applies `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` on Windows so Neural Orb v3.3 and `flash_guide_halo` remain visible to the user without leaking into DXGI/`xcap` screenshots or OCR reads.
- **Zero-Friction Local Power + O(1) Disk & Idle Cleanup (`exo-core`, `exo-system`, `exo-code/src/lsp.rs`)**: Admits full local execution by default (`RamAdmissionMode::AdmitFull`) and never refuses work for lack of memory (refusing is opt-in via `TOTALCONTROLLER_RAM_GUARD=1`). With less than 1500 MB free (`ramQueueBelowMb`), builds and tests of all the sessions wait for each other instead. Keeps idle footprint minimal via O(1) disk caps (`2 MB` trajectories, `25` checkpoints / `15 MB`, `10` captures / 24h, `256` graph nodes / `512` edges, `10` Pareto niches), a **90 s idle-TTL LSP reaper** (up to 4 LRU warm daemons, cleaned up on EOF), and file locks that the system releases when a process ends (`exo-core/src/admission.rs`).
- **Local-Only Blender Live Socket (`integrations/blender-addon/tca_live_bridge.py` v3.3)**: Binds strictly to loopback `127.0.0.1:9877` and refuses to share the port. Every request needs the random token the addon writes to `~/.totalcontrollerai/` each time it starts (this stops web pages and other users, not programs already running as you). A script runs at most once: after it has been sent it is never repeated headless, and one that could not start in time is cancelled. Unsaved work is copied to `~/.totalcontrollerai/blender-backups/` before a request touches the scene.
- **Deadlines (`exo-core/src/proc.rs`, `exo-code/src/lsp.rs`)**: A language server gets 8 s per answer (`TOTALCONTROLLER_LSP_TIMEOUT_MS`) and one that fails is skipped for 10 minutes; browser operations get 45 s (`TOTALCONTROLLER_BROWSER_TIMEOUT_MS`).
- **Exact Desktop Targets (`exo-desktop/src/uia.rs`)**: An action runs only on the very control that was observed. If it is gone, was relabelled or cannot be told apart from another, nothing is done. `Esc×2` aborts in `background` as well as `drive`, and `background` may not take the focus.
- **Secret Redaction (`exo-core/src/privacy.rs`)**: Applied to every text of every reply, errors included. An edit that would write `[REDACTED]` over the real secret is refused.
- **Stored Outputs (`exo-core/src/results.rs`)**: Long or failed command output is saved in `results/` (git-ignored) with recognised secrets removed, for at most 64 files or 32 MB; files older than 24 hours go the next time something is saved. Above 8 MB only both ends are kept. It is plain text on disk: a secret in a format the filter does not know would be stored too. Ids are validated, so nothing outside that folder can be read.

## Reporting a Vulnerability

Please do not open public GitHub issues for security vulnerabilities. Report them privately via GitHub Security Advisories on this repository.
