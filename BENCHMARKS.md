# Empirical Benchmarks & Outcome Evaluation — TotalControllerAI v3.0.0

All measurements below were collected on a real **Windows 11 x64 laptop (8 GB RAM)** running the compiled release binary `totalcontrollerai.exe` (`5.46 MB`, Rust Edition 2024, Zero-Tokio, ThinLTO, **18 unified tools**) and **Blender 5.3.1**.

Reproduce every number locally:
```powershell
node benchmarks/run-benchmarks.mjs
node benchmarks/run-outcome-tests.mjs
node scripts/privacy-audit.mjs
```

---

## 1. RAM & O(1) Persistent Disk Compliance

| Resource | Measured (v3.0.0) | Design Target | Status |
|---|---:|---:|---|
| Closed / Idle between sessions | **`0.00 MB`** | `0 MB` | PASS |
| Active MCP Server RSS (`engineRssMb`, A/B & benchmark suite) | **`7.07–7.75 MB`** (`6.45 MB` in P7) | `≤ 15 MB` typical (`≤ 500 MB` hard cap) | PASS |
| Persistent Disk Footprint (`memory/` + `checkpoints/` + `captures/`) | **`8.34 MB`** (`25` checkpoints, `10` captures) | `≤ 25 MB` strictly O(1) bounded | PASS |
| Neural Orb v3.1 3D Frame Render Time (`144×144×4`, 0 heap allocs) | **`356.0 µs/frame`** (**`2,809 FPS`** capacity) | Smooth 60 FPS active / 30 FPS idle | PASS |

---

## 2. Head-to-Head A/B Benchmark: v2.0.0 vs v3.0.0

Measured back-to-back on the exact same machine and synthetic repository (`bin/totalcontrollerai.exe.prev.bak` vs `bin/totalcontrollerai.exe`):

| Operation / Metric | v2.0.0 | **v3.0.0** | Delta |
|---|---:|---:|---|
| Active Daemon RAM (`rssMb`) | `24.84 MB` | **`7.07 MB`** | **3.5× less RAM** |
| `tca_screen_observe (windows)` p50 | `34.39 ms` | **`1.01 ms`** | **34.0× faster** (`MsgWaitForMultipleObjects`) |
| `tca_code_localize (RAM warm)` p50 | `3.36 ms` | **`0.25 ms`** | **13.4× faster** (`Arc<ImportGraph>` zero-clone) |
| `tca_code_impact (repomap)` p50 | `2.76 ms` | **`0.24 ms`** | **11.5× faster** |
| `tca_solve (ideate)` p50 | `2.74 ms` | **`0.42 ms`** | **6.5× faster** |
| `tca_code_impact (impact)` p50 | `2.33 ms` | **`0.48 ms`** | **4.9× faster** |
| `tca_code_edit_tx (dry-run)` p50 | `2.63 ms` | **`0.58 ms`** | **4.5× faster** |
| `tca_code_map (skeleton / read)` p50 | `1.87 / 1.99 ms` | **`0.42 / 0.45 ms`** | **4.4× faster** |
| `tca_code_lsp (symbols)` p50 | `1.28 ms` | **`0.31 ms`** | **4.1× faster** |
| `tca_code_localize (cold)` p50 | `3.81 ms` | **`0.95 ms`** | **4.0× faster** (parallel `std::thread::scope`) |
| `tca_orient` p50 | `13.36 ms` | **`8.41 ms`** | **1.6× faster** |
| `tca_sys_and_memory (graph-query)` p50 | `0.81 ms` | **`0.55 ms`** | **1.5× faster** |
| `tca_screen_observe (capture PNG)` p50 | `97.74 ms` | **`80.68 ms`** | **1.2× faster** |
| `tca_code_search` (no `rg` installed) | Failed (`Not found`) | **PASS (`10.55 ms`)** | Built-in Rust `ignore::WalkBuilder` fallback |

---

## 3. Empirical Outcome Suite: `10/10 PASS` (`P1–P8 + 3D-1/3D-2`)

| Test | Scenario | Result | Measured Evidence |
|---|---|---|---|
| **P1** | **5-Bug Detection** (weak test, boundary leak, edge-case bug, CRLF, syntax) | **PASS** | `mutate`: `2` survivors; `falsify`: minimal counterexample `91`; `localize`: `1` client→`server-only` boundary warning; CRLF preserved + broken syntax rejected. |
| **P2** | **Algorithmic Optimization** (`O(n^2)` → `O(n)`) | **PASS** | `bench`: `141 µs` → `8 µs` (**`17.63×` faster**); `falsify`: `0` counterexamples. |
| **P3** | **Anti-Goodhart Tournament** (`tca_solve`) | **PASS** | `L0` pruned `2` (broken + clone); `winnerId = "clean"`. |
| **P4** | **250-File Scale Context & RAM Graph Cache** | **PASS** | Cold: `23.07 ms` → **Warm RAM: `0.49 ms`** (**`47.1×` speedup**, `8` affected tests). |
| **P5** | **Universal Unregistered Project + `exo_*` Alias** | **PASS** | `createIfMissing`, `read`, `tree`, `exec` (`EXEC_OK_42`), and `exo_sys_and_memory` alias all `PASS`. |
| **P6** | **Serena Symbolic Edit + `tca_code_lsp` + BM25 Knowledge Graph** | **PASS** | `matchStrategy = "serena-symbol-body"`, `lspMs = 0`, BM25 graph entities + edges verified. |
| **P7** | **Triple-Layer Windows OCR + CDP Browser + RAM Cap** | **PASS** | Windows Native OCR read `64` lines (`571 ms`); background CDP clicked DOM button without moving cursor; **`engineRssMb = 6.45 MB`**. |
| **P8** | **O(1) Trajectory Self-Improvement, Rust Symbolic Edit, Rollback & Frozen Evaluator SHA-256** | **PASS** | Broken Rust + `createIfMissing` rolled back with `0` dangling files; Rust `symbolName` edit succeeded (`serena-symbol-body`); zero-LLM `MicroReflector` surfaced `recovered_by` hints in `tca_orient`; `trajectories.jsonl` O(1) bounded; `tca_solve(mode="self-evolve")` blocked evaluator tampering (`constitutional-blocked`, `evaluatorIntegrityVerified: true`). |
| **3D-1** | **Marble-Block 3-Pass Sculpting + Silhouette IoU + GLB Export** (*Blender 5.3.1*) | **PASS** | `meshHealthScore: 100`, `silhouetteIoU: 0.6543`, `aspectErrorPct: 3.83%`, valid `114,700 B` `.glb`. |
| **3D-2** | **3D Defect Detection & `.blend` Rollback** (*Blender 5.3.1*) | **PASS** | Floating island detected (`disconnectedFloatingObjects: 1`); `bpy` exception rolled back byte-for-byte. |

---

## 4. Quality & Privacy Gates

- `cargo fmt --all -- --check`: **0 diffs**
- `cargo clippy --workspace --all-targets -- -D warnings`: **0 warnings**
- `cargo test --workspace -j 2`: **`42/42` PASS**
- `benchmarks/run-outcome-tests.mjs`: **`10/10` PASS** (`P1–P8 + 3D-1/3D-2`)
- `scripts/install.ps1 -DryRun`: **PASS**
- `node scripts/privacy-audit.mjs`: **`0` leaks across all tracked files**
