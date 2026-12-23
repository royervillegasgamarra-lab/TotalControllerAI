# Security Policy & Governance Model — TotalControllerAI v3.0

TotalControllerAI gives LLMs deterministic, low-latency access to local codebases, cross-platform UI automation, governed command execution, self-evolution, and Blender 3D sculpting. Security is enforced **in compiled Rust** rather than by prompt instructions alone.

## Three Non-Negotiable Safety Invariants (Never Bypassed)

1. **Frozen Evaluator SHA-256 Integrity (`exo-code/src/solve.rs`)**
   - Before and after every `tca_solve(mode="self-evolve")` evaluation cycle, evaluator assets (`benchmarks/run-outcome-tests.mjs` and workspace unit test suites) are SHA-256 hashed.
   - Any candidate patch attempting to modify evaluator files or weaken assertions is rejected immediately with `ConstitutionalBlocked`.

2. **Atomic Transactional Rollback (`exo-code/src/edit_tx.rs`, `exo-core/src/checkpoint.rs`)**
   - Every multi-file edit, symbolic replacement, AST rewrite, or self-evolution patch runs pre-flight and post-write syntax validation (JS/TS via `oxc_parser`, Rust via lexical validator, JSON).
   - Any write or validation failure atomically restores modified files from SHA-256 checkpoints **and** deletes newly created files (`created_files`).

3. **Physical Kill-Switch & Zero-Leak Privacy Guard (`exo-desktop/src/killswitch.rs`, `exo-core/src/privacy.rs`)**
   - **`Esc×2`** (`< 800 ms`) or **human mouse opposition (`> 45 px`)** aborts desktop actuation immediately, releases held inputs, and flashes the Neural Orb crimson (`OrbState::Alert`).
   - Hard-blocks reading, editing, searching, or checkpointing `.env`, `.env.local`, `.env.production`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `credentials.json`, `mcp_oauth_tokens.json`, `~/.ssh/*`, and `~/.aws/credentials` (safe templates like `.env.example` remain readable).
   - Redacts inline secret tokens (`Bearer `, `sk-`, `sk-proj-`, `sk-ant-`, `ghp_`, `github_pat_`, `AIza`, `AKIA`, `xoxb-`, `xoxp-`) before returning output or persisting logs.

## Constitutional Policy Tiers (`exo-core/src/governance.rs`)

- `read-only-clean-room`: Blocks all file writes, AST rewrites, `exec` commands, 3D exports, and checkpoint restores (configure via `memory/workspaces.json` or `TOTALCONTROLLER_READONLY_PATHS`).
- `guarded-transactional` (default): Enforces frozen-file protection, pre/post syntax checks, SHA-256 checkpoints, and automatic rollback.
- `autonomous-sandbox`: Rapid iteration for disposable scratch directories.
- `unrestricted` (opt-in per workspace or via `TOTALCONTROLLER_POLICY=unrestricted`): Full-autonomy execution without friction while keeping all three non-negotiable invariants active (never downgrades `read-only-clean-room`).

## Additional Defense Layers

- **Safe-By-Default Web HTTP Bridge (`integrations/mcp-http-server.mjs`)**: Binds strictly to `127.0.0.1`, uses constant-time token comparison (`crypto.timingSafeEqual`), and defaults to `--read-only` unless explicitly launched with `--allow-write`.
- **O(1) Bounded Disk & RAM Admission (`exo-core`, `exo-system`)**: Enforces hard caps on trajectories (`2 MB`), checkpoints (`25` / `15 MB`), captures (`10` / 24h), knowledge graph (`256` nodes / `512` edges), Pareto niches (`10`), and serializes heavy builds with `HeavyTaskLock` (`share_mode(0)` on Windows, `flock` on Unix).

## Reporting a Vulnerability

Please do not open public GitHub issues for security vulnerabilities. Report them privately via GitHub Security Advisories on this repository.
