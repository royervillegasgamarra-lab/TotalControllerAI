use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    pub read_only_hint: bool,
    pub destructive_hint: bool,
    pub idempotent_hint: bool,
}

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub annotations: ToolAnnotations,
    pub input_schema: Value,
}

pub fn build_tool_catalog() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "tca_orient",
            description: "Single-turn System-2 startup snapshot (<35ms, <=6KB): returns RAM/CPU pressure, HeavyLock state, active workspace PolicyTier, 1-shot git status, institutional rules, and cached top-5 PageRank hubs.",
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "ws": { "type": "string", "description": "Workspace ID (e.g. 'engine', 'home') or ANY absolute project directory path." }
                }
            }),
        },
        ToolSpec {
            name: "tca_code_localize",
            description: "RepoGraph + LocAgent k-hop Ego-Graph localization (<15ms warm): locates symbol/file definitions with exact start..end lines, upstream imports, downstream callers, client/server boundary warnings, and affected tests.",
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "description": "Symbol name, function/type identifier, or relative file path." },
                    "hops": { "type": "integer", "minimum": 1, "maximum": 3, "default": 2 },
                    "ws": { "type": "string", "description": "Optional workspace ID or path." }
                }
            }),
        },
        ToolSpec {
            name: "tca_code_map",
            description: "Universal code & filesystem inspector for ANY path/project on the PC: mode='skeleton' extracts pure-Rust AST skeletons (TS/TSX/JS/Python/Rust); mode='read' reads exact line ranges (startLine..endLine) of ANY text file with secret redaction; mode='tree' lists ANY directory tree up to depth 4.",
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "required": ["target"],
                "properties": {
                    "target": { "type": "string", "description": "Relative path inside workspace OR any absolute file/directory path on the PC." },
                    "mode": { "type": "string", "enum": ["skeleton", "read", "tree"], "default": "skeleton" },
                    "startLine": { "type": "integer", "minimum": 1, "default": 1, "description": "1-indexed start line for mode='read'." },
                    "endLine": { "type": "integer", "minimum": 1, "description": "1-indexed inclusive end line for mode='read' (max 350 lines/call)." },
                    "depth": { "type": "integer", "minimum": 1, "maximum": 4, "default": 2, "description": "Max directory depth for mode='tree'." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 100, "description": "Max entries for mode='tree'." },
                    "ws": { "type": "string", "description": "Workspace ID or ANY absolute project directory path." }
                }
            }),
        },
        ToolSpec {
            name: "tca_code_impact",
            description: "Computes cached import graph impact (direct callers, direct/transitive test suites, boundary warnings) or PageRank repository hubs (when mode='repomap').",
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "File path or symbol name (for mode='impact') or scope folder (for mode='repomap')." },
                    "mode": { "type": "string", "enum": ["impact", "repomap"], "default": "impact" },
                    "topN": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 },
                    "ws": { "type": "string" }
                }
            }),
        },
        ToolSpec {
            name: "tca_code_search",
            description: "Ultra-fast lexical/regex code search via ripgrep (rg --json) with automatic .env/secret exclusion, inline token redaction, and context budget guard.",
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "required": ["pattern"],
                "properties": {
                    "pattern": { "type": "string", "description": "Regex or literal pattern to search." },
                    "subPath": { "type": "string", "description": "Optional subdirectory or file filter." },
                    "glob": { "type": "string", "description": "Optional file glob (e.g. '*.ts', '*.py')." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 40 },
                    "ws": { "type": "string" }
                }
            }),
        },
        ToolSpec {
            name: "tca_code_cbm_query",
            description: "Read-only constitutional bridge to Codebase Memory MCP enforcing INDEX_FRESHNESS_LAW (HEAD SHA vs indexed SHA) and HeavyTaskLock.",
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "required": ["tool"],
                "properties": {
                    "tool": {
                        "type": "string",
                        "enum": ["list_projects", "index_status", "check_index_coverage", "get_architecture", "get_graph_schema", "search_graph", "search_code", "query_graph", "trace_path", "get_code_snippet"]
                    },
                    "args": { "type": "object", "description": "Arguments forwarded to the read-only CBM tool." },
                    "ws": { "type": "string", "description": "Workspace ID or project path." }
                }
            }),
        },
        ToolSpec {
            name: "tca_code_edit_tx",
            description: "Transactional multi-file surgical editor & file creator for ANY workspace/path: supports creating new files (createIfMissing=true), CRLF/LF-preserving + unique fuzzy-indent anchor edits, PolicyTier & frozen-file enforcement, pre-flight oxc_parser AST check (<5ms), SHA-256 checkpoint, and automatic rollback.",
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
            },
            input_schema: json!({
                "type": "object",
                "required": ["ops"],
                "properties": {
                    "ops": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["path", "newText"],
                            "properties": {
                                "path": { "type": "string" },
                                "oldText": { "type": "string", "default": "", "description": "Text to replace (may be empty when createIfMissing=true)." },
                                "newText": { "type": "string" },
                                "expectedReplacements": { "type": "integer", "minimum": 1, "default": 1 },
                                "createIfMissing": { "type": "boolean", "default": false, "description": "Create file (and parent dirs) if missing, or replace full content if oldText is empty." },
                                "symbolName": { "type": "string", "description": "Serena-style atomic symbolic replacement: locates symbol by AST start..end lines and replaces its body cleanly without needing oldText." }
                            }
                        }
                    },
                    "label": { "type": "string", "default": "edit-tx" },
                    "apply": { "type": "boolean", "default": false, "description": "false = dry-run AST validation + mints intentDigest; true = writes atomically with SHA-256 checkpoint." },
                    "intentDigest": { "type": "string", "description": "Optional SHA-256 intentDigest from prior dry-run." },
                    "ws": { "type": "string", "description": "Workspace ID or ANY absolute directory path." }
                }
            }),
        },
        ToolSpec {
            name: "tca_code_ast_rewrite",
            description: "Structural AST pattern search and rewrite via ast-grep with dry-run preview by default, PolicyTier/frozen guards, SHA-256 checkpoint, and post-rewrite syntax rollback.",
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
            },
            input_schema: json!({
                "type": "object",
                "required": ["pattern"],
                "properties": {
                    "pattern": { "type": "string" },
                    "rewrite": { "type": "string" },
                    "lang": { "type": "string", "description": "Language hint (ts, tsx, py, rs, js)." },
                    "subPath": { "type": "string" },
                    "apply": { "type": "boolean", "default": false },
                    "ws": { "type": "string" }
                }
            }),
        },
        ToolSpec {
            name: "tca_code_verify",
            description: "Polymorphic verification & deep oracle pipeline (Next.js/TS, Python Constitutional, Rust Workspace) serialized cleanly under HeavyTaskLock without artificial RAM blocks. Supports profile='standard' (compiler/lint/arch/impact tests), 'falsify' (SplitMix64 adversarial property testing + counterexample shrinking in %TEMP%), 'mutate' (diff-scoped oxc_ast mutation testing <=8 mutants with SHA-256 rollback), and 'bench' (warmup + p50/p95 micro-benchmark).",
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "profile": { "type": "string", "enum": ["standard", "falsify", "mutate", "bench"], "default": "standard" },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "tests": { "type": "array", "items": { "type": "string" } },
                    "targetExpr": { "type": "string", "description": "Optional invariant predicate (falsify), benchmark expression (bench), or Rust test filter." },
                    "seed": { "type": "integer", "description": "Deterministic SplitMix64 seed for profile='falsify'." },
                    "iterations": { "type": "integer", "minimum": 8, "maximum": 5000, "description": "Sample count for falsify (default 64) or timed iterations for bench (default 200)." },
                    "maxMutants": { "type": "integer", "minimum": 1, "maximum": 8, "default": 8, "description": "Max diff-scoped AST mutants for profile='mutate'." },
                    "autoTests": { "type": "boolean", "default": true },
                    "fix": { "type": "boolean", "default": false },
                    "readiness": { "type": "boolean", "default": false },
                    "skipFormat": { "type": "boolean", "default": false },
                    "skipLint": { "type": "boolean", "default": false },
                    "skipArch": { "type": "boolean", "default": false },
                    "skipTsc": { "type": "boolean", "default": false },
                    "ws": { "type": "string" }
                }
            }),
        },
        ToolSpec {
            name: "tca_batch",
            description: "Trae-Agent + Qwen CodeMode 1-turn closed loop: applies transactional edits (edit_tx), runs targeted verification (verify + inferred impact tests), and automatically rolls back the SHA-256 checkpoint if verification fails.",
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
            },
            input_schema: json!({
                "type": "object",
                "required": ["ops"],
                "properties": {
                    "ops": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "required": ["path", "oldText", "newText"],
                            "properties": {
                                "path": { "type": "string" },
                                "oldText": { "type": "string" },
                                "newText": { "type": "string" },
                                "expectedReplacements": { "type": "integer", "minimum": 1, "default": 1 }
                            }
                        }
                    },
                    "label": { "type": "string", "default": "batch-tx" },
                    "autoTests": { "type": "boolean", "default": true },
                    "skipTsc": { "type": "boolean", "default": false },
                    "rollbackOnVerifyFail": { "type": "boolean", "default": true },
                    "ws": { "type": "string" }
                }
            }),
        },
        ToolSpec {
            name: "tca_solve",
            description: "OpenEvolve + MAP-Elites + Reflexion v5 Evolutionary Innovation Engine: mode='ideate' emits 3 orthogonal lenses; mode='blueprint' synthesizes algebraic state/invariant contracts and audits oxc_ast Core Purity; mode='tournament' runs the L0->L1->L2 cascade funnel across up to 16 candidates with 100-pt Anti-Goodhart AST fitness and promotes winners to memory/mechanisms/; mode='evolve' recombines niche elites + mechanisms; mode='self-evolve' runs trace-driven self-evolution guarded by Frozen Evaluator SHA-256 and Pareto Archive (<=10 niches).",
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["ideate", "blueprint", "tournament", "evolve", "self-evolve"], "default": "tournament" },
                    "evaluatorFiles": { "type": "array", "items": { "type": "string" }, "description": "Optional extra evaluator paths hashed by the Frozen Evaluator SHA-256 Guard in mode='self-evolve'." },
                    "runOutcomeTests": { "type": "boolean", "default": false, "description": "Run benchmarks/run-outcome-tests.mjs during mode='self-evolve'." },
                    "query": { "type": "string", "description": "Target symbol or file path (required for 'ideate'/'blueprint'; optional for 'evolve')." },
                    "goal": { "type": "string", "description": "Engineering objective for blueprint, tournament, or evolve." },
                    "states": { "type": "array", "items": { "type": "string" }, "description": "Optional algebraic state variants for mode='blueprint'." },
                    "invariants": { "type": "array", "items": { "type": "string" }, "description": "Optional domain invariants for mode='blueprint'." },
                    "candidates": {
                        "type": "array",
                        "maxItems": 16,
                        "items": {
                            "type": "object",
                            "required": ["id", "ops"],
                            "properties": {
                                "id": { "type": "string" },
                                "strategy": { "type": "string" },
                                "niche": { "type": "string", "description": "Behavioral niche tag (e.g. 'minimal-footprint', 'high-throughput', 'composable-core')." },
                                "ops": {
                                    "type": "array",
                                    "items": {
                                        "type": "object",
                                        "required": ["path", "oldText", "newText"],
                                        "properties": {
                                            "path": { "type": "string" },
                                            "oldText": { "type": "string" },
                                            "newText": { "type": "string" },
                                            "expectedReplacements": { "type": "integer", "minimum": 1, "default": 1 }
                                        }
                                    }
                                }
                            }
                        }
                    },
                    "falsifyExpr": { "type": "string", "description": "Optional L1 property-falsification expression during mode='tournament'." },
                    "benchExpr": { "type": "string", "description": "Optional L2 micro-benchmark expression during mode='tournament'." },
                    "mutateWinner": { "type": "boolean", "default": false, "description": "Run L2 diff-scoped AST mutation audit on top tournament survivor." },
                    "applyWinner": { "type": "boolean", "default": true },
                    "autoTests": { "type": "boolean", "default": true },
                    "skipTsc": { "type": "boolean", "default": false },
                    "ws": { "type": "string" }
                }
            }),
        },
        ToolSpec {
            name: "tca_checkpoint",
            description: "Creates, lists, or restores cryptographically verified SHA-256 workspace checkpoints (automatically skipping .env/secret files).",
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
            },
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["create", "list", "restore"] },
                    "label": { "type": "string" },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "id": { "type": "string", "description": "Checkpoint ID for restore." },
                    "ws": { "type": "string" }
                }
            }),
        },
        ToolSpec {
            name: "tca_screen_observe",
            description: "Triple-Layer DPI-v2 Windows observation: enumerates windows, inspects COM UIA elements (#e1..#eN persisted 60s), runs Windows Native OCR (#o1..#oN zero-download text grounding for Blender/Canvas/Electron/PDFs), or captures GPU DXGI screenshots with ROI crop, Set-of-Mark boxes, dHash Hamming delta, and native MCP inline image vision.",
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "op": { "type": "string", "enum": ["uia", "ocr", "windows", "monitors", "capture"], "default": "uia" },
                    "title": { "type": "string", "description": "Optional window title substring." },
                    "monitor": { "type": "integer", "minimum": 0, "description": "Optional 0-based monitor index for capture (defaults to primary monitor)." },
                    "limit": { "type": "integer", "minimum": 5, "maximum": 200, "default": 45 },
                    "roi": { "type": "string", "description": "Optional ROI crop 'x,y,w,h' for capture." },
                    "annotateSom": { "type": "boolean", "default": false, "description": "Overlay #1..#N Set-of-Mark bounding boxes from last UIA snapshot." },
                    "prevHash": { "type": "string", "description": "Previous 16-char dHash hex to check perceptual change and skip redundant image bytes." },
                    "inlineImage": { "type": "boolean", "default": true, "description": "Embed resized PNG/JPEG as native MCP image block so cloud/web LLMs see the screen directly." },
                    "format": { "type": "string", "enum": ["png", "jpeg"], "default": "png", "description": "Capture encoding: 'jpeg' uses fast 768px Q78 encoding (~15-25ms, ~35KB) for Freefall-fluid live vision loops." },
                    "maxWidth": { "type": "integer", "minimum": 320, "maximum": 1920, "default": 1024 }
                }
            }),
        },
        ToolSpec {
            name: "tca_screen_act",
            description: "Skydive/Freefall-fluid 4-Mode Windows/Linux actuation (dry-run, background, drive, guide with live Win32 click-through visual halo). Supports single actions, 25-step macro sequences, OCR click-text/wait-text, click-ref (#e1 UIA or #o1 OCR), highlight, smooth drag, scroll, DXGI dHash wait-change, auto-focused sweep-capture, instant native clipboard (clipboard-read/write/paste-text), native window management (move/resize/bounds/maximize/minimize/restore/snap-left/right/top/bottom/center), and Escx2 + Human-Mouse-Opposition instant abort.",
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: true,
                idempotent_hint: false,
            },
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "mode": { "type": "string", "enum": ["dry-run", "background", "drive", "guide"], "default": "dry-run" },
                    "action": { "type": "string", "enum": ["uia-pattern", "click-text", "wait-text", "click-ref", "highlight", "focus", "open", "click", "double-click", "scroll", "drag", "type", "hotkey", "wait", "wait-change", "sequence", "sweep-capture", "clipboard-read", "clipboard-write", "paste-text", "window-manage"] },
                    "windowOp": { "type": "string", "enum": ["move", "resize", "bounds", "maximize", "minimize", "restore", "snap-left", "snap-right", "snap-top", "snap-bottom", "center"], "description": "Window operation for action='window-manage'." },
                    "steps": {
                        "type": "array",
                        "maxItems": 25,
                        "description": "Ordered list of action objects when action='sequence' (executes all steps in 1 MCP turn with live kill-switch).",
                        "items": { "type": "object" }
                    },
                    "targetRef": { "type": "string", "description": "Element reference ID from tca_screen_observe UIA ('e1') or OCR ('o1')." },
                    "uiaOp": { "type": "string", "enum": ["invoke", "set-value", "toggle", "select", "expand", "collapse", "focus"], "default": "invoke" },
                    "value": { "type": "string", "description": "Text value for click-text, wait-text, set-value, type, open, or focus title." },
                    "title": { "type": "string", "description": "Optional target window title substring for click-text / wait-text / focus." },
                    "doubleClick": { "type": "boolean", "default": false },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "w": { "type": "integer", "default": 64 },
                    "h": { "type": "integer", "default": 64 },
                    "fromX": { "type": "integer" },
                    "fromY": { "type": "integer" },
                    "toX": { "type": "integer" },
                    "toY": { "type": "integer" },
                    "dx": { "type": "integer", "description": "Horizontal scroll wheel notches." },
                    "dy": { "type": "integer", "description": "Vertical scroll wheel notches (+up, -down)." },
                    "durationMs": { "type": "integer", "default": 240, "description": "Smooth drag duration in ms." },
                    "waitMs": { "type": "integer", "description": "Duration for wait/wait-change (max 10000 ms)." },
                    "settleMs": { "type": "integer", "default": 120, "description": "Visual stability window for wait-change." },
                    "normalized": { "type": "boolean", "default": false, "description": "If true, coordinates are UI-TARS 0..1000 normalized." },
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                    "sweepDx": { "type": "integer", "default": 160, "description": "Horizontal drag delta per angle for action='sweep-capture' (e.g. MMB viewport orbit)." },
                    "sweepDy": { "type": "integer", "default": 0, "description": "Vertical drag delta per angle for action='sweep-capture'." },
                    "views": { "type": "integer", "minimum": 2, "maximum": 4, "default": 4, "description": "Number of viewport angles captured into the 2x2 JPEG sheet for action='sweep-capture'." },
                    "maxWidth": { "type": "integer", "minimum": 512, "maximum": 1024, "default": 768, "description": "Total width of the 2x2 stitched JPEG contact sheet for action='sweep-capture'." },
                    "format": { "type": "string", "enum": ["png", "jpeg"], "default": "png", "description": "Image format when observeAfter='capture' ('jpeg' for fast 768px Q78)." },
                    "keys": { "type": "string", "description": "Hotkey combo (e.g. 'ctrl+shift+p')." },
                    "intentDigest": { "type": "string", "description": "Optional SHA-256 intentDigest from prior dry-run." },
                    "measureResponse": { "type": "boolean", "default": false },
                    "observeAfter": { "type": "string", "enum": ["none", "uia", "capture"], "default": "none", "description": "Automatically capture updated UIA tree or inline screenshot after executing in the same MCP turn." }
                }
            }),
        },
        ToolSpec {
            name: "tca_sys_and_memory",
            description: "Unified OS telemetry (RAM/disks/processes/TCP ports/Six Clocks), project auto-discovery across drives (scan-projects), governed local command execution (exec: PowerShell/cmd/Python/Blender/git with timeout & secret redaction), and episodic institutional memory.",
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "domain": {
                        "type": "string",
                        "enum": ["health", "ports", "processes", "telemetry", "memory-list", "memory-search", "memory-add", "memory-compact", "graph-upsert", "graph-query", "workspaces", "scan-projects", "exec"],
                        "default": "health"
                    },
                    "command": { "type": "string", "description": "Command/script to run when domain='exec' (e.g. 'blender --background --python model.py' or 'git log -n 5')." },
                    "shell": { "type": "string", "enum": ["powershell", "cmd"], "default": "powershell" },
                    "timeoutMs": { "type": "integer", "minimum": 1000, "maximum": 60000, "default": 15000 },
                    "ws": { "type": "string", "description": "Working directory path or workspace ID for domain='exec'." },
                    "query": { "type": "string" },
                    "id": { "type": "string" },
                    "scope": { "type": "string" },
                    "category": { "type": "string" },
                    "rule": { "type": "string" },
                    "relation": { "type": "string", "description": "Directed edge relation for domain='graph-upsert' (e.g. 'fixed_by', 'depends_on', 'prefers')." },
                    "to": { "type": "string", "description": "Target entity ID for domain='graph-upsert' edge." },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "Optional tags for domain='graph-upsert'." },
                    "limit": { "type": "integer", "default": 15 }
                }
            }),
        },
        ToolSpec {
            name: "tca_3d_studio",
            description: "Iterative 'Marble-Block' 3D Sculpting, Organic DSL & Quantitative Silhouette IoU Oracle Engine for Blender 4.x/5.x: pre-injects 10 Blender-safe sculpting helpers (tca_metaball_sculpt, tca_skin_skeleton, tca_curve_loft, tca_sculpt_brush with X-symmetry, tca_lattice_deform, tca_voxel_union, tca_smooth_bevel, tca_auto_fix_mesh, tca_pbr_material), versions .blend files with rollback on error, audits bmesh topology (Mesh Oracle), computes mathematical Silhouette IoU + Red/Green carving diff against a 2D referenceImage, and returns an orthographic+hero contact sheet as an inline MCP image (call mode='guide' for full DSL cheat sheet).",
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["sculpt", "live", "inspect", "export", "guide", "image_to_3d"], "default": "sculpt" },
                    "stage": { "type": "string", "enum": ["blockout", "sculpt", "detail", "polish"], "default": "blockout" },
                    "script": { "type": "string", "description": "Python bpy sculpting script (for mode='sculpt'). Pre-injected DSL: tca_clear_scene, tca_metaball_sculpt, tca_skin_skeleton, tca_curve_loft, tca_sculpt_brush, tca_lattice_deform, tca_voxel_union, tca_smooth_bevel, tca_auto_fix_mesh, tca_pbr_material." },
                    "baseBlend": { "type": "string", "description": "Optional .blend file from prior pass to refine iteratively (or file to inspect/export)." },
                    "outBlend": { "type": "string", "description": "Output .blend path (versioned with automatic backup rollback on script error)." },
                    "exportPath": { "type": "string", "description": "Output export file (.glb, .obj, .stl, .fbx) when mode='export'." },
                    "referenceImage": { "type": "string", "description": "Optional 2D target reference image (.png/.jpg) to compute quantitative Silhouette IoU, directional quadrant carving hints, and a 3x2 sheet with visual Red/Green diff overlay." },
                    "referenceView": { "type": "string", "enum": ["front", "side", "hero", "top"], "default": "front", "description": "Camera angle matching referenceImage for Silhouette IoU comparison." },
                    "renderViews": { "type": "boolean", "default": true, "description": "Render and return 2x2 (or 3x2 with referenceImage) orthographic+hero studio contact sheet as inline MCP image." },
                    "viewSize": { "type": "integer", "minimum": 256, "maximum": 512, "default": 384 },
                    "timeoutMs": { "type": "integer", "minimum": 5000, "maximum": 120000, "default": 45000 },
                    "ws": { "type": "string", "description": "Workspace ID or ANY absolute project directory path." }
                }
            }),
        },
        ToolSpec {
            name: "tca_browser",
            description: "Zero-cursor-hijack Chrome/Edge browser automation via Chrome DevTools Protocol (CDP, inspired by ByteDance Agent TARS & UFO²): launch isolated CDP browser, list tabs, navigate, extract compact interactive DOM map (#b1..#bN), click/type/eval in background without moving the user's mouse, and capture inline PNG tab screenshots.",
            annotations: ToolAnnotations {
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
            },
            input_schema: json!({
                "type": "object",
                "required": ["op"],
                "properties": {
                    "op": { "type": "string", "enum": ["launch", "tabs", "navigate", "dom-map", "click", "type", "eval", "screenshot", "close"] },
                    "port": { "type": "integer", "default": 9222 },
                    "tabId": { "type": "string", "description": "Optional tab ID, URL fragment, or title substring." },
                    "url": { "type": "string" },
                    "targetRef": { "type": "string", "description": "DOM ref from dom-map (e.g. 'b3')." },
                    "selector": { "type": "string", "description": "Optional CSS selector for click/type." },
                    "text": { "type": "string", "description": "Optional visible text substring for click." },
                    "value": { "type": "string", "description": "Text to type when op='type'." },
                    "script": { "type": "string", "description": "Safe JS expression when op='eval' (cookie/storage reads blocked)." },
                    "headless": { "type": "boolean", "default": false },
                    "submit": { "type": "boolean", "default": false },
                    "limit": { "type": "integer", "minimum": 5, "maximum": 120, "default": 50 },
                    "waitMs": { "type": "integer", "default": 650 }
                }
            }),
        },
        ToolSpec {
            name: "tca_code_lsp",
            description: "Serena-style compiler-grade symbolic code intelligence (symbols, definition, references, hover, diagnostics) via persistent warm LSP servers (typescript-language-server, rust-analyzer, pyright) with 90s idle TTL cleanup and instant zero-dependency pure-Rust AST + Ego-Graph fallback.",
            annotations: ToolAnnotations {
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
            },
            input_schema: json!({
                "type": "object",
                "properties": {
                    "op": { "type": "string", "enum": ["symbols", "definition", "references", "hover", "diagnostics"], "default": "symbols" },
                    "file": { "type": "string", "description": "Target file path relative to workspace (or absolute)." },
                    "symbol": { "type": "string", "description": "Symbol name to locate across file or entire workspace." },
                    "line": { "type": "integer", "minimum": 1, "description": "1-indexed line for definition/references/hover." },
                    "character": { "type": "integer", "minimum": 0, "default": 0 },
                    "preferExternalLsp": { "type": "boolean", "default": true },
                    "ws": { "type": "string" }
                }
            }),
        },
    ]
}

/// Exports the 16 TotalControllerAI tools in MCP, OpenAI/DeepSeek/Qwen, Gemini, or Anthropic format
/// so ANY external or custom LLM agent harness can bind System-2 deterministic prosthetics.
pub fn export_agent_schemas(format: &str) -> Value {
    let specs = build_tool_catalog();
    match format.trim().to_ascii_lowercase().as_str() {
        "openai" | "deepseek" | "qwen" => {
            let tools: Vec<Value> = specs
                .into_iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect();
            json!({ "format": "openai-tools", "count": tools.len(), "tools": tools })
        }
        "gemini" => {
            let decls: Vec<Value> = specs
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    })
                })
                .collect();
            json!({
                "format": "gemini-function-declarations",
                "count": decls.len(),
                "tools": [{ "functionDeclarations": decls }]
            })
        }
        "anthropic" | "claude" => {
            let tools: Vec<Value> = specs
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.input_schema,
                    })
                })
                .collect();
            json!({ "format": "anthropic-tools", "count": tools.len(), "tools": tools })
        }
        _ => {
            let tools: Vec<Value> = specs
                .into_iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.input_schema,
                        "annotations": t.annotations,
                    })
                })
                .collect();
            json!({ "format": "mcp", "count": tools.len(), "tools": tools })
        }
    }
}

pub fn system2_cognitive_prompt() -> &'static str {
    "You are coupled to TotalControllerAI v3.0 (a cross-platform, O(1)-bounded, self-improving native Rust System-2 coding, evolutionary, desktop & Blender 3D Studio motor with 18 unified tools). \
Follow these laws to eliminate LLM bottlenecks:\n\
1. ORIENT FIRST: Start every session with `tca_orient` (1 call gives RAM health, PolicyTier, git state, rules, learned recovery hints, and PageRank hubs).\n\
2. LOCALIZE BEFORE READING: Use `tca_code_localize` (k-hop Ego-Graph) or `tca_code_map` instead of reading whole files.\n\
3. TRANSACTIONAL & ORACLE-VERIFIED ENGINEERING: Use `tca_batch` or `tca_code_edit_tx` for CRLF-safe AST-checked edits, and `tca_code_verify(profile='falsify'|'mutate'|'bench')` + `tca_solve(mode='blueprint'|'ideate'|'tournament'|'evolve'|'self-evolve')` for complex mechanisms.\n\
4. UIA / AT-SPI2 BACKGROUND FIRST: Use `tca_screen_observe(op='uia')` (60s persisted #e1..#eN snapshot) and `tca_screen_act(mode='background', action='uia-pattern', targetRef='e1')` before taking screenshots or hijacking the mouse cursor."
}
