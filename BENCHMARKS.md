# Empirical Benchmarks & Outcome Evaluation — TotalControllerAI v3.1.0

All measurements below were collected on a real **Windows 11 x64 laptop (8 GB RAM)** running the compiled release binary `totalcontrollerai.exe` (`5.57 MB`, Rust Edition 2024, Zero-Tokio, ThinLTO, **18 unified tools**) and **Blender 5.3.1**.

Reproduce every number locally:
```powershell
node benchmarks/run-benchmarks.mjs
node benchmarks/run-outcome-tests.mjs
node scripts/privacy-audit.mjs
```

---

## 1. RAM, Disk & Live Fluidity Compliance (v3.1.0)

| Resource / Capability | Measured (v3.1.0) | Design Target | Status |
|---|---:|---:|---|
| Closed / Idle between sessions | **`0.00 MB`** | `0 MB` | PASS |
| Active MCP Server RSS (`engineRssMb`) | **`7.41–7.72 MB`** | `≤ 15 MB` typical (`≤ 500 MB` hard cap) | PASS |
| Persistent Disk Footprint (`memory/` + `checkpoints/` + `captures/`) | **O(1) bounded** (`≤ 25` checkpoints / `≤ 15 MB`, `≤ 10` `.png`/`.jpg` captures) | `≤ 25 MB` flat over 100k+ calls | PASS |
| Neural Orb v3.2 Render Time (`144×144×4`, auto-hide `0%` CPU idle, kinetic wave-hands) | **`280.2–307.2 µs/frame`** (**`3,255–3,569 FPS`** capacity) | Smooth 60 FPS active / `SW_HIDE` idle | PASS |
| Windows Native OCR (`Windows.Media.Ocr` in-process Rust) | **`145.42 ms`** warm (`150 ms` in P7, 60 lines) | Zero PowerShell / zero temp PNG | PASS (**5.0× faster** vs v3.0) |
| Fast JPEG Screen Capture (`format="jpeg"`, 768px Q78) | **`51.19 ms`** min / **`63.21 ms`** p50 (**~41 KB** inline) | Freefall-fluid live vision frame | PASS (**~6× smaller** vs PNG) |
| Multi-Angle Live Viewport Macro (`sweep-capture` dry-run) | **`0.22 ms`** p50 (4-angle 2×2 JPEG sheet in 1 turn) | Single-turn 3D viewport inspection | PASS |

---

## 2. Version Evolution: v2.0.0 → v3.0.0 → v3.1.0

| Operation / Metric | v2.0.0 | v3.0.0 | **v3.1.0** |
|---|---:|---:|---:|
| Active Daemon RAM (`engineRssMb`) | `24.84 MB` | `7.07 MB` | **`7.41–7.72 MB`** |
| Windows Native OCR (`tca_screen_observe(ocr)`) | `~735 ms` (PS1) | `571–735 ms` (PS1) | **`145–150 ms`** (in-process Rust WinRT) |
| Screen Capture (PNG vs Fast JPEG 768px) | `97.74 ms` (PNG) | `80.68 ms` (PNG) | **`63.21 ms` / ~41 KB** (JPEG 768px) |
| `tca_code_localize (RAM warm)` p50 | `3.36 ms` | `0.25 ms` | **`0.37–0.49 ms`** (`0.30 ms` min) |
| `tca_code_impact (impact / repomap)` p50 | `2.33 / 2.76 ms` | `0.48 / 0.24 ms` | **`0.26 / 0.33 ms`** |
| `tca_code_map (skeleton / read)` p50 | `1.87 / 1.99 ms` | `0.42 / 0.45 ms` | **`0.56 / 0.51 ms`** |
| `tca_code_edit_tx (dry-run)` p50 | `2.63 ms` | `0.58 ms` | **`0.41 ms`** |
| `tca_code_lsp (symbols native)` p50 | `1.28 ms` | `0.31 ms` | **`0.24 ms`** |
| `tca_screen_observe (windows)` p50 | `34.39 ms` | `1.01 ms` | **`2.27–3.39 ms`** |
| `tca_orient` p50 | `13.36 ms` | `8.41 ms` | **`9.33 ms`** (`7.69 ms` min) |
| Neural Orb frame time | GDI 1-bit jagged | `356.0 µs/frame` | **`280.2–307.2 µs/frame`** (auto-hide + wave-hands) |
| `tca_code_search` (no `rg` installed) | Failed (`Not found`) | PASS (`10.55 ms`) | **PASS (`10.12 ms` p50, Rust native)** |

---

## 3. Empirical Outcome Suite: `10/10 PASS` (`P1–P8 + 3D-1/3D-2`)

| Test | Scenario | Result | Measured Evidence (v3.1.0) |
|---|---|---|---|
| **P1** | **5-Bug Detection** (weak test, boundary leak, edge-case bug, CRLF, syntax) | **PASS** | `mutate`: `2` survivors; `falsify`: minimal counterexample `91`; `localize`: `1` client→`server-only` boundary warning; CRLF preserved + broken syntax rejected. |
| **P2** | **Algorithmic Optimization** (`O(n^2)` → `O(n)`) | **PASS** | `bench`: `140.7 µs` → `8.3 µs` (**`16.95×` faster**); `falsify`: `0` counterexamples. |
| **P3** | **Anti-Goodhart Tournament** (`tca_solve`) | **PASS** | `L0` pruned `2` (broken + clone); `winnerId = "clean"`. |
| **P4** | **250-File Scale Context & RAM Graph Cache** | **PASS** | Cold: `22.14 ms` → **Warm RAM: `0.37 ms`** (**`59.8×` speedup**, `8` affected tests). |
| **P5** | **Universal Unregistered Project + `exo_*` Alias** | **PASS** | `createIfMissing`, `read`, `tree`, `exec` (`EXEC_OK_42`), and `exo_sys_and_memory` alias all `PASS`. |
| **P6** | **Serena Symbolic Edit + `tca_code_lsp` + BM25 Knowledge Graph** | **PASS** | `matchStrategy = "serena-symbol-body"`, `lspMs = 0`, BM25 graph entities + edges verified. |
| **P7** | **Triple-Layer In-Process WinRT OCR + CDP Browser + RAM Cap** | **PASS** | Pure-Rust WinRT OCR read `60` lines in **`150 ms`** (zero PowerShell); background CDP clicked DOM button without moving cursor; **`engineRssMb = 7.41 MB`**. |
| **P8** | **O(1) Trajectory Self-Improvement, Rust Symbolic Edit, Rollback & Frozen Evaluator SHA-256** | **PASS** | Broken Rust + `createIfMissing` rolled back with `0` dangling files; Rust `symbolName` edit succeeded (`serena-symbol-body`); zero-LLM `MicroReflector` surfaced `recovered_by` hints in `tca_orient`; `trajectories.jsonl` O(1) bounded; `tca_solve(mode="self-evolve")` blocked evaluator tampering (`constitutional-blocked`, `evaluatorIntegrityVerified: true`). |
| **3D-1** | **Marble-Block 3-Pass Sculpting + Silhouette IoU + GLB Export** (*Blender 5.3.1*) | **PASS** | `meshHealthScore: 100`, `silhouetteIoU: 0.6543`, `aspectErrorPct: 3.83%`, valid `114,700 B` `.glb`. |
| **3D-2** | **3D Defect Detection & `.blend` Rollback** (*Blender 5.3.1*) | **PASS** | Floating island detected (`disconnectedFloatingObjects: 1`); `bpy` exception rolled back byte-for-byte. |

---

## 4. Quality & Privacy Gates

- `cargo fmt --all -- --check`: **0 diffs**
- `cargo clippy --workspace --all-targets -- -D warnings`: **0 warnings**
- `cargo test --workspace -j 2`: **`43/43` PASS**
- `benchmarks/run-outcome-tests.mjs`: **`10/10` PASS** (`P1–P8 + 3D-1/3D-2`)
- `scripts/install.ps1 -DryRun`: **PASS**
- `node scripts/privacy-audit.mjs`: **`0` leaks across all tracked files**
