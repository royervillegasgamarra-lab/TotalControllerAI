//! Evolutionary & Speculative Multi-Hypothesis Innovation Engine (`exo_solve` v5).
//!
//! Synthesizes:
//! - `ideate`: 3 orthogonal architectural lenses + prior MAP-Elites memory to break LLM mode collapse.
//! - `blueprint` (v5.1): Algebraic state/invariant contract + `oxc_ast` Core Purity audit.
//! - `tournament` (v5.2): 3-Tier Cascade Funnel (**L0** `< 5 ms` AST/clone pruning -> **L1** targeted tests
//!   & fast falsification without global `tsc` -> **L2** full compiler/arch + optional `bench`/`mutate`
//!   exclusively on Top-2 champions) scored by an **Anti-Goodhart 100-pt Structural Fitness** function.
//! - `evolve` (v5.2): Genetic crossover across orthogonal MAP-Elites niches + `memory/mechanisms/` library.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::Utc;
use exo_core::checkpoint::{create_checkpoint, restore_checkpoint};
use exo_core::config::{ControlPaths, PARETO_MAX_NICHES, normalize_rel_path};
use exo_core::git_info::sha256_file;
use exo_core::privacy::is_sensitive_path;
use exo_core::task;
use exo_core::trajectories::{ToolStatEntry, TrajectoryLedger};
use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use serde::{Deserialize, Serialize};

use crate::edit_tx::{FileEditOp, apply_transactional_edits};
use crate::evolve::{self, Arena};
use crate::graph::{is_test_rel, localize_code_ego_graph};
use crate::oracles::{
    BenchOracleOptions, CodeStructureMetrics, DEFAULT_FALSIFY_SEED, DEFAULT_ORACLE_TIMEOUT_MS,
    FalsifyOracleOptions, MutationOracleOptions, analyze_code_structure, run_bench_oracle,
    run_falsify_oracle, run_mutation_oracle,
};
use crate::verify::{VerifyOptions, run_verify_pipeline};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SolveCandidate {
    pub id: String,
    #[serde(default)]
    pub strategy: String,
    #[serde(default = "default_niche")]
    pub niche: String,
    pub ops: Vec<FileEditOp>,
}

fn default_niche() -> String {
    "general".to_string()
}

#[derive(Debug, Clone, Default)]
pub struct SolveTournamentOptions {
    pub goal: String,
    pub candidates: Vec<SolveCandidate>,
    pub apply_winner: bool,
    pub auto_tests: bool,
    pub skip_tsc: bool,
    pub operator_override: bool,
    pub falsify_expr: Option<String>,
    pub bench_expr: Option<String>,
    pub mutate_winner: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FitnessBreakdown {
    /// Hard gate correctness (`0..50`)
    pub correctness: f64,
    /// Empirical robustness from falsify / mutation / gate survival (`0..20`)
    #[serde(default)]
    pub robustness: f64,
    /// Anti-Goodhart structural simplicity: AST cyclomatic + nesting depth + anti-golfing (`0..15`)
    pub parsimony: f64,
    /// Real benchmark `p50` or relative verification speed (`0..7.5`)
    pub speed: f64,
    /// Quality-Diversity niche uniqueness + non-duplicate AST fingerprint (`0..7.5`)
    pub novelty: f64,
    /// Total multi-objective score (`0..100`)
    pub total: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateEvaluation {
    pub id: String,
    pub strategy: String,
    pub niche: String,
    /// Highest funnel tier reached: `"L0-pruned" | "L1" | "L2-certified"`
    #[serde(default = "default_tier_label")]
    pub funnel_tier: String,
    pub passed_all_gates: bool,
    pub syntax_valid: bool,
    pub net_line_delta: isize,
    #[serde(default)]
    pub cyclomatic_complexity: usize,
    #[serde(default)]
    pub max_nesting_depth: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bench_p50_us: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mutation_score_pct: Option<f64>,
    pub verify_ms: u64,
    pub fitness: FitnessBreakdown,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

fn default_tier_label() -> String {
    "L2-certified".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MapElitesArchive {
    pub workspace_id: String,
    pub updated_at: String,
    pub generations_run: usize,
    pub elites_by_niche: HashMap<String, CandidateEvaluation>,
    pub recent_traces: Vec<CandidateEvaluation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromotedMechanism {
    pub id: String,
    pub niche: String,
    pub strategy: String,
    pub goal: String,
    pub fitness_total: f64,
    pub cyclomatic_complexity: usize,
    pub max_nesting_depth: usize,
    pub files_touched: Vec<String>,
    pub patch_preview: Vec<String>,
    pub promoted_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MechanismLibrary {
    pub workspace_id: String,
    pub updated_at: String,
    pub mechanisms: Vec<PromotedMechanism>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InnovationLens {
    pub niche: &'static str,
    pub title: &'static str,
    pub constraint_prompt: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdeateReport {
    pub workspace: String,
    pub target: String,
    pub definitions_found: usize,
    pub affected_tests: Vec<String>,
    pub boundary_warnings: Vec<String>,
    pub orthogonal_lenses: Vec<InnovationLens>,
    pub existing_elites: Vec<CandidateEvaluation>,
    pub prior_failures: Vec<CandidateEvaluation>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlgebraicBlueprintReport {
    pub workspace: String,
    pub target: String,
    pub goal: String,
    pub seed_files: Vec<String>,
    pub core_purity_passed: bool,
    pub purity_violations: Vec<String>,
    pub baseline_metrics: Vec<CodeStructureMetrics>,
    pub discovered_contracts: Vec<String>,
    pub algebraic_states: Vec<String>,
    pub invariants: Vec<String>,
    pub edge_isolation_plan: Vec<String>,
    pub suggested_falsify_expr: String,
    pub affected_tests: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossoverPlan {
    pub child_id: String,
    pub target_niche: String,
    pub parent_niches: Vec<String>,
    pub synthesis_directive: String,
    pub guardrails_from_failures: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvolveReport {
    pub workspace: String,
    pub target: Option<String>,
    pub goal: String,
    pub generations_in_archive: usize,
    pub parent_elites: Vec<CandidateEvaluation>,
    pub reusable_mechanisms: Vec<PromotedMechanism>,
    pub avoid_antipatterns: Vec<String>,
    pub crossover_plans: Vec<CrossoverPlan>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FunnelStats {
    pub total_submitted: usize,
    pub l0_passed: usize,
    pub l0_pruned: usize,
    pub l1_passed: usize,
    pub l2_certified: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SolveTournamentReport {
    pub workspace: String,
    pub goal: String,
    pub candidates_evaluated: usize,
    pub passing_candidates: usize,
    pub funnel: FunnelStats,
    pub winner_id: Option<String>,
    pub winner_strategy: Option<String>,
    pub winner_niche: Option<String>,
    pub applied: bool,
    pub rolled_back: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner_checkpoint_id: Option<String>,
    pub promoted_to_mechanisms: bool,
    pub total_ms: u64,
    pub scoreboard: Vec<CandidateEvaluation>,
    pub reflexion_hints: Vec<String>,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn safe_ws_slug(workspace_id: &str) -> String {
    workspace_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn archive_file_path(paths: &ControlPaths, workspace_id: &str) -> PathBuf {
    paths
        .memory_dir
        .join("evolution-archive")
        .join(format!("{}.json", safe_ws_slug(workspace_id)))
}

fn mechanisms_file_path(paths: &ControlPaths, workspace_id: &str) -> PathBuf {
    paths
        .memory_dir
        .join("mechanisms")
        .join(format!("{}.json", safe_ws_slug(workspace_id)))
}

pub fn load_map_elites_archive(paths: &ControlPaths, workspace_id: &str) -> MapElitesArchive {
    let p = archive_file_path(paths, workspace_id);
    if let Ok(raw) = fs::read_to_string(&p)
        && let Ok(parsed) = serde_json::from_str::<MapElitesArchive>(&raw)
    {
        return parsed;
    }
    MapElitesArchive {
        workspace_id: workspace_id.to_string(),
        updated_at: Utc::now().to_rfc3339(),
        generations_run: 0,
        elites_by_niche: HashMap::new(),
        recent_traces: Vec::new(),
    }
}

fn enforce_pareto_niche_cap(archive: &mut MapElitesArchive) {
    while archive.elites_by_niche.len() > PARETO_MAX_NICHES {
        if let Some(weakest_key) = archive
            .elites_by_niche
            .iter()
            .min_by(|a, b| {
                a.1.fitness
                    .total
                    .total_cmp(&b.1.fitness.total)
                    .then_with(|| a.0.cmp(b.0))
            })
            .map(|(k, _)| k.clone())
        {
            archive.elites_by_niche.remove(&weakest_key);
        } else {
            break;
        }
    }
}

fn save_map_elites_archive(paths: &ControlPaths, archive: &MapElitesArchive) {
    let mut bounded = archive.clone();
    enforce_pareto_niche_cap(&mut bounded);
    let p = archive_file_path(paths, &bounded.workspace_id);
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(raw) = serde_json::to_string_pretty(&bounded) {
        let _ = fs::write(p, raw);
    }
}

pub fn load_mechanism_library(paths: &ControlPaths, workspace_id: &str) -> MechanismLibrary {
    let p = mechanisms_file_path(paths, workspace_id);
    if let Ok(raw) = fs::read_to_string(&p)
        && let Ok(parsed) = serde_json::from_str::<MechanismLibrary>(&raw)
    {
        return parsed;
    }
    MechanismLibrary {
        workspace_id: workspace_id.to_string(),
        updated_at: Utc::now().to_rfc3339(),
        mechanisms: Vec::new(),
    }
}

fn save_mechanism_library(paths: &ControlPaths, lib: &MechanismLibrary) {
    let p = mechanisms_file_path(paths, &lib.workspace_id);
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(raw) = serde_json::to_string_pretty(lib) {
        let _ = fs::write(p, raw);
    }
}

/// Generates 3 orthogonal architectural lenses + prior MAP-Elites memory for a target symbol/file
/// to break LLM mode collapse and enforce genuinely diverse candidate designs.
pub fn ideate_innovation_lenses(
    paths: &ControlPaths,
    workspace: &Workspace,
    target_query: &str,
) -> Result<IdeateReport> {
    let query = target_query.trim();
    if query.is_empty() {
        return Err(ExoError::InvalidInput(
            "exo_solve(mode='ideate') requires a non-empty 'query' symbol or file path".to_string(),
        ));
    }

    let repo = Path::new(&workspace.path);
    let ego = localize_code_ego_graph(repo, query, 2, Some(&paths.ast_cache_dir))?;
    let archive = load_map_elites_archive(paths, &workspace.id);

    let mut existing_elites: Vec<CandidateEvaluation> =
        archive.elites_by_niche.values().cloned().collect();
    existing_elites.sort_by(|a, b| b.fitness.total.total_cmp(&a.fitness.total));

    let prior_failures: Vec<CandidateEvaluation> = archive
        .recent_traces
        .iter()
        .rev()
        .filter(|t| !t.passed_all_gates)
        .take(5)
        .cloned()
        .collect();

    let callers_hint = ego
        .ego_nodes
        .iter()
        .filter(|n| n.relation == "called-by")
        .count();
    let lenses = vec![
        InnovationLens {
            niche: "minimal-footprint",
            title: "First-Principles Deletion & Declarative Table",
            constraint_prompt: format!(
                "Eliminate branching flags and imperative boilerplate around '{query}'; express rules as a compact declarative data table or pure expression with zero extra dependencies."
            ),
        },
        InnovationLens {
            niche: "high-throughput",
            title: "Zero-Allocation / Single-Pass Algorithmic Core",
            constraint_prompt: format!(
                "Optimize '{query}' for minimal memory churn and single-pass execution; avoid intermediate array/object clones while preserving all {callers_hint} downstream caller contracts."
            ),
        },
        InnovationLens {
            niche: "composable-core",
            title: "Algebraic State Machine & Edge-Isolated Boundary",
            constraint_prompt: format!(
                "Separate pure state transitions of '{query}' from I/O or UI boundaries; make illegal states unrepresentable via discriminated unions or exhaustive pattern matching."
            ),
        },
    ];

    Ok(IdeateReport {
        workspace: workspace.id.clone(),
        target: query.to_string(),
        definitions_found: ego.definitions.len(),
        affected_tests: ego.affected_tests,
        boundary_warnings: ego.boundary_warnings,
        orthogonal_lenses: lenses,
        existing_elites,
        prior_failures,
    })
}

/// `exo_solve(mode="blueprint")` (`v5.1`):
/// Synthesizes an algebraic state & invariant specification for complex mechanisms while auditing
/// AST Core Purity (detecting I/O, network, DB, or DOM globals coupled inside domain logic).
pub fn build_algebraic_blueprint(
    paths: &ControlPaths,
    workspace: &Workspace,
    target_query: &str,
    goal: Option<&str>,
    custom_states: &[String],
    custom_invariants: &[String],
) -> Result<AlgebraicBlueprintReport> {
    let query = target_query.trim();
    if query.is_empty() {
        return Err(ExoError::InvalidInput(
            "exo_solve(mode='blueprint') requires a non-empty 'query' symbol or file path"
                .to_string(),
        ));
    }

    let repo = Path::new(&workspace.path);
    let ego = localize_code_ego_graph(repo, query, 2, Some(&paths.ast_cache_dir))?;

    let mut purity_violations = Vec::new();
    let mut baseline_metrics = Vec::new();
    for rel in ego.seed_files.iter().take(4) {
        let abs = repo.join(rel);
        if is_sensitive_path(&abs) || !abs.is_file() {
            continue;
        }
        if let Ok(src) = fs::read_to_string(&abs) {
            let m = analyze_code_structure(&abs, &src);
            if !m.impure_imports.is_empty() {
                purity_violations.push(format!(
                    "{rel}: impure I/O or framework imports in target module [{}]",
                    m.impure_imports.join(", ")
                ));
            }
            if !m.impure_globals.is_empty() {
                purity_violations.push(format!(
                    "{rel}: direct ambient DOM/network globals [{}]",
                    m.impure_globals.join(", ")
                ));
            }
            baseline_metrics.push(m);
        }
    }
    for bw in &ego.boundary_warnings {
        purity_violations.push(bw.clone());
    }

    let discovered_contracts: Vec<String> = ego
        .definitions
        .iter()
        .map(|d| {
            let sig = d.symbol.signature.as_deref().unwrap_or("");
            format!(
                "{}:{} ({}@{}-{}) {}",
                d.symbol.kind, d.symbol.name, d.file, d.symbol.start_line, d.symbol.end_line, sig
            )
            .trim()
            .to_string()
        })
        .collect();

    let algebraic_states = if !custom_states.is_empty() {
        custom_states.to_vec()
    } else {
        vec![
            "Idle | Uninitialized".to_string(),
            "ValidatedInput (total pre-conditions satisfied)".to_string(),
            "Transitioned (deterministic pure state output)".to_string(),
            "Rejected { code, reason } (explicit typed domain error, never silent NaN/null)"
                .to_string(),
        ]
    };

    let callers_count = ego
        .ego_nodes
        .iter()
        .filter(|n| n.relation == "called-by")
        .count();
    let mut invariants: Vec<String> = custom_invariants.to_vec();
    invariants.push(
        "Core Purity Law: pure transition functions take explicit data values and return explicit values/results with zero ambient I/O, clock, or DOM side effects."
            .to_string(),
    );
    invariants.push(
        "Boundary Totality Law: adversarial inputs (0, -0, NaN, Infinity, negative, empty, MAX_SAFE_INTEGER) must preserve type totality without uncaught exceptions."
            .to_string(),
    );
    invariants.push(format!(
        "Caller Compatibility Law: preserve exported signatures consumed by {callers_count} downstream module(s)."
    ));

    let primary_fn = ego
        .definitions
        .iter()
        .find(|d| d.symbol.kind.contains("function"))
        .map(|d| d.symbol.name.as_str())
        .unwrap_or(query);
    let suggested_falsify_expr = format!("{primary_fn}(x) !== undefined");

    let edge_isolation_plan = if purity_violations.is_empty() {
        vec![
            "Target module already satisfies Core Purity (zero ambient I/O or DOM imports)."
                .to_string(),
        ]
    } else {
        vec![
            "Extract pure calculation/state-machine core into a dependency-free function or module."
                .to_string(),
            "Push impure imports/globals (FS, network, DB, window/document) to thin adapter shells at the module boundary."
                .to_string(),
        ]
    };

    Ok(AlgebraicBlueprintReport {
        workspace: workspace.id.clone(),
        target: query.to_string(),
        goal: goal
            .unwrap_or("Design pure algebraic mechanism with verifiable invariants")
            .to_string(),
        seed_files: ego.seed_files,
        core_purity_passed: purity_violations.is_empty(),
        purity_violations,
        baseline_metrics,
        discovered_contracts,
        algebraic_states,
        invariants,
        edge_isolation_plan,
        suggested_falsify_expr,
        affected_tests: ego.affected_tests,
    })
}

/// `exo_solve(mode="evolve")` (`v5.2`):
/// Recombines winning elites across distinct MAP-Elites niches and reusable `memory/mechanisms/`
/// building blocks while injecting Reflexion anti-pattern guardrails from prior failed candidates.
pub fn evolve_from_archive_and_mechanisms(
    paths: &ControlPaths,
    workspace: &Workspace,
    target_query: Option<&str>,
    goal: Option<&str>,
) -> Result<EvolveReport> {
    let archive = load_map_elites_archive(paths, &workspace.id);
    let library = load_mechanism_library(paths, &workspace.id);

    let mut parent_elites: Vec<CandidateEvaluation> =
        archive.elites_by_niche.values().cloned().collect();
    parent_elites.sort_by(|a, b| b.fitness.total.total_cmp(&a.fitness.total));

    let avoid_antipatterns: Vec<String> = archive
        .recent_traces
        .iter()
        .rev()
        .filter(|t| !t.passed_all_gates)
        .filter_map(|t| {
            t.failure_reason
                .as_ref()
                .map(|r| format!("[niche={}] {}: {}", t.niche, t.id, r))
        })
        .take(6)
        .collect();

    let goal_str = goal
        .unwrap_or("Synthesize next-generation Pareto-dominant implementation")
        .to_string();
    let target_clean = target_query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    // Ensure ego-graph exists if caller passed a specific target query
    if let Some(ref q) = target_clean {
        let _ =
            localize_code_ego_graph(Path::new(&workspace.path), q, 1, Some(&paths.ast_cache_dir))?;
    }

    let mut crossover_plans = Vec::new();
    if parent_elites.len() >= 2 {
        let p_a = &parent_elites[0];
        let p_b = &parent_elites[1];
        crossover_plans.push(CrossoverPlan {
            child_id: format!("gen{}-crossover-ab", archive.generations_run + 1),
            target_niche: "pareto-hybrid".to_string(),
            parent_niches: vec![p_a.niche.clone(), p_b.niche.clone()],
            synthesis_directive: format!(
                "Combine Parent '{}' ({}, fitness {}) structural clarity (cyclomatic={}, depth={}) with Parent '{}' ({}, fitness {}) throughput strategy towards goal: {}",
                p_a.id,
                p_a.niche,
                p_a.fitness.total,
                p_a.cyclomatic_complexity,
                p_a.max_nesting_depth,
                p_b.id,
                p_b.niche,
                p_b.fitness.total,
                goal_str
            ),
            guardrails_from_failures: avoid_antipatterns.iter().take(3).cloned().collect(),
        });
    }

    if let Some(top) = parent_elites.first() {
        crossover_plans.push(CrossoverPlan {
            child_id: format!("gen{}-fortified-elite", archive.generations_run + 1),
            target_niche: "adversarial-hardened".to_string(),
            parent_niches: vec![top.niche.clone()],
            synthesis_directive: format!(
                "Harden champion '{}' (fitness {}) against boundary counterexamples (0, -0, NaN, Infinity, empty) and off-by-one (> vs >=) AST mutations without raising nesting depth above {}.",
                top.id,
                top.fitness.total,
                top.max_nesting_depth.max(2)
            ),
            guardrails_from_failures: avoid_antipatterns.iter().take(3).cloned().collect(),
        });
    } else {
        crossover_plans.push(CrossoverPlan {
            child_id: "gen1-seed-explorer".to_string(),
            target_niche: "composable-core".to_string(),
            parent_niches: Vec::new(),
            synthesis_directive: format!(
                "No prior elites archived for '{}'; run exo_solve(mode='ideate' or 'blueprint') first, then submit 3 orthogonal candidates to exo_solve(mode='tournament').",
                workspace.id
            ),
            guardrails_from_failures: avoid_antipatterns.clone(),
        });
    }

    Ok(EvolveReport {
        workspace: workspace.id.clone(),
        target: target_clean,
        goal: goal_str,
        generations_in_archive: archive.generations_run,
        parent_elites,
        reusable_mechanisms: library.mechanisms,
        avoid_antipatterns,
        crossover_plans,
    })
}

fn compute_net_line_delta(ops: &[FileEditOp]) -> isize {
    ops.iter()
        .map(|op| {
            let old_lines = op.old_text.lines().count() as isize;
            let new_lines = op.new_text.lines().count() as isize;
            (new_lines - old_lines) * (op.expected_replacements.max(1) as isize)
        })
        .sum()
}

fn structural_fingerprint(ops: &[FileEditOp]) -> String {
    let mut parts: Vec<String> = ops
        .iter()
        .map(|op| {
            let norm_new: String = op.new_text.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("{}:{}", normalize_rel_path(Path::new(&op.path)), norm_new)
        })
        .collect();
    parts.sort();
    parts.join("|")
}

fn measure_touched_structure(repo: &Path, touched: &[String]) -> (usize, usize, f64) {
    if touched.is_empty() {
        return (1, 0, 15.0);
    }
    let mut max_cyc = 1usize;
    let mut max_depth = 0usize;
    let mut sum_score = 0.0_f64;
    let mut counted = 0usize;
    for rel in touched {
        let abs = repo.join(rel);
        if let Ok(src) = fs::read_to_string(&abs) {
            let m = analyze_code_structure(&abs, &src);
            max_cyc = max_cyc.max(m.cyclomatic_complexity);
            max_depth = max_depth.max(m.max_nesting_depth);
            sum_score += m.structural_score_15;
            counted += 1;
        }
    }
    if counted == 0 {
        (1, 0, 15.0)
    } else {
        (max_cyc, max_depth, round2(sum_score / counted as f64))
    }
}

/// Runs the v5 3-Tier Cascade Evolutionary Tournament (**L0** `< 5 ms` AST & clone filter ->
/// **L1** lightweight targeted tests & falsification -> **L2** full `tsc`/`clippy`/arch + optional
/// `bench`/`mutate` ONLY on Top-2 survivors), scores via 100-pt Anti-Goodhart Structural Fitness,
/// updates MAP-Elites + `memory/mechanisms/`, and applies the verified champion if requested.
pub fn run_evolutionary_tournament(
    paths: &ControlPaths,
    workspace: &Workspace,
    opts: &SolveTournamentOptions,
) -> Result<SolveTournamentReport> {
    let started_all = Instant::now();
    if opts.candidates.is_empty() {
        return Err(ExoError::InvalidInput(
            "exo_solve requires at least 1 candidate in 'candidates'".to_string(),
        ));
    }
    if opts.candidates.len() > 16 {
        return Err(ExoError::InvalidInput(
            "exo_solve accepts at most 16 candidates per generation".to_string(),
        ));
    }

    workspace
        .policy_tier
        .ensure_mutable(&workspace.id, "exo_solve", opts.operator_override)?;

    let mut union_files: BTreeSet<String> = BTreeSet::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    for cand in &opts.candidates {
        let cid = cand.id.trim();
        if cid.is_empty() {
            return Err(ExoError::InvalidInput(
                "Each candidate in exo_solve must have a non-empty 'id'".to_string(),
            ));
        }
        if !seen_ids.insert(cid.to_ascii_lowercase()) {
            return Err(ExoError::InvalidInput(format!(
                "Duplicate candidate id '{cid}' in exo_solve"
            )));
        }
        if cand.ops.is_empty() {
            return Err(ExoError::InvalidInput(format!(
                "Candidate '{cid}' has empty 'ops' list"
            )));
        }
        for op in &cand.ops {
            let rel = normalize_rel_path(Path::new(op.path.trim()));
            if !rel.is_empty() {
                union_files.insert(rel);
            }
        }
    }

    let repo = Path::new(&workspace.path);
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let union_vec: Vec<String> = union_files.into_iter().collect();

    // Immutable baseline checkpoint covering all candidate targets
    let baseline = create_checkpoint(paths, &repo_canon, "solve-baseline", &union_vec)?;
    let baseline_id = baseline.id.clone();

    struct RawEval {
        cand: SolveCandidate,
        funnel_tier: String,
        passed_all: bool,
        syntax_valid: bool,
        passed_steps: usize,
        total_steps: usize,
        net_line_delta: isize,
        cyclomatic: usize,
        max_depth: usize,
        structural_score_15: f64,
        falsify_passed: bool,
        bench_p50_us: Option<f64>,
        mutation_score_pct: Option<f64>,
        verify_ms: u64,
        fingerprint: String,
        touched_files: Vec<String>,
        failure_reason: Option<String>,
    }

    let mut raw_evals: Vec<RawEval> = Vec::with_capacity(opts.candidates.len());
    let mut l0_passed_count = 0usize;
    let mut l0_pruned_count = 0usize;
    let mut l1_passed_count = 0usize;
    let mut l2_certified_count = 0usize;

    let eval_loop_res: Result<()> = (|| {
        let mut seen_fingerprints: HashSet<String> = HashSet::new();

        // ====================================================================
        // TIER L0 (< 5 ms in-memory dry-run AST + governance + clone pruning)
        // & TIER L1 (serial targeted tests + fast falsify WITHOUT global tsc!)
        // ====================================================================
        for cand in &opts.candidates {
            restore_checkpoint(paths, &baseline_id)?;
            let net_line_delta = compute_net_line_delta(&cand.ops);
            let fingerprint = structural_fingerprint(&cand.ops);

            if !seen_fingerprints.insert(fingerprint.clone()) {
                l0_pruned_count += 1;
                raw_evals.push(RawEval {
                    cand: cand.clone(),
                    funnel_tier: "L0-pruned".to_string(),
                    passed_all: false,
                    syntax_valid: true,
                    passed_steps: 0,
                    total_steps: 1,
                    net_line_delta,
                    cyclomatic: 1,
                    max_depth: 0,
                    structural_score_15: 0.0,
                    falsify_passed: false,
                    bench_p50_us: None,
                    mutation_score_pct: None,
                    verify_ms: 0,
                    fingerprint,
                    touched_files: Vec::new(),
                    failure_reason: Some(
                        "L0 clone filter: structurally identical AST patch to earlier candidate"
                            .to_string(),
                    ),
                });
                continue;
            }

            // L0 dry-run (`< 5 ms` oxc_parser syntax + frozen/privacy check)
            if let Err(err) = apply_transactional_edits(
                paths,
                workspace,
                &format!("solve-l0-{}", cand.id),
                &cand.ops,
                true,
            ) {
                l0_pruned_count += 1;
                raw_evals.push(RawEval {
                    cand: cand.clone(),
                    funnel_tier: "L0-pruned".to_string(),
                    passed_all: false,
                    syntax_valid: false,
                    passed_steps: 0,
                    total_steps: 1,
                    net_line_delta,
                    cyclomatic: 0,
                    max_depth: 0,
                    structural_score_15: 0.0,
                    falsify_passed: false,
                    bench_p50_us: None,
                    mutation_score_pct: None,
                    verify_ms: 0,
                    fingerprint,
                    touched_files: Vec::new(),
                    failure_reason: Some(err.to_string()),
                });
                continue;
            }

            l0_passed_count += 1;

            // Materialize for L1 fast functional & boundary check (NO global tsc / lint / format!)
            let edit_rep = apply_transactional_edits(
                paths,
                workspace,
                &format!("solve-l1-{}", cand.id),
                &cand.ops,
                false,
            )?;
            let touched: Vec<String> = edit_rep.edits.iter().map(|e| e.path.clone()).collect();
            let (cyclomatic, max_depth, structural_score_15) =
                measure_touched_structure(&repo_canon, &touched);

            let l1_verify = run_verify_pipeline(
                workspace,
                &VerifyOptions {
                    files: touched.clone(),
                    tests: Vec::new(),
                    auto_tests: opts.auto_tests,
                    fix: false,
                    readiness: false,
                    skip_format: true,
                    skip_lint: true,
                    skip_arch: false,
                    skip_tsc: true, // Tier L1 ALWAYS skips expensive global tsc/mypy!
                    ast_cache_dir: Some(paths.ast_cache_dir.clone()),
                    control_paths: Some(paths.clone()),
                    ..VerifyOptions::default()
                },
            );

            let mut passed_steps = l1_verify.steps.iter().filter(|s| s.ok).count();
            let mut total_steps = l1_verify.steps.len().max(1);
            let mut l1_ok = l1_verify.ok;
            let mut verify_ms = l1_verify.total_ms;
            let mut falsify_passed = true;
            let mut failure_parts: Vec<String> = l1_verify
                .steps
                .iter()
                .filter(|s| !s.ok)
                .map(|s| format!("{}: {}", s.step, s.failure_brief()))
                .collect();

            // Optional L1 fast property falsification probe
            if l1_ok && let Some(ref f_expr) = opts.falsify_expr {
                total_steps += 1;
                match run_falsify_oracle(
                    workspace,
                    &FalsifyOracleOptions {
                        files: touched.clone(),
                        target_expr: Some(f_expr.clone()),
                        seed: DEFAULT_FALSIFY_SEED,
                        sample_count: 36,
                        timeout_ms: DEFAULT_ORACLE_TIMEOUT_MS,
                    },
                ) {
                    Ok(f_rep) => {
                        verify_ms += f_rep.elapsed_ms;
                        if f_rep.falsified {
                            l1_ok = false;
                            falsify_passed = false;
                            failure_parts.push(format!(
                                "falsify counterexample (minimal={:?}): {}",
                                f_rep.minimal_counterexample,
                                f_rep.failure_detail.unwrap_or_default()
                            ));
                        } else {
                            passed_steps += 1;
                        }
                    }
                    Err(e) => {
                        l1_ok = false;
                        falsify_passed = false;
                        failure_parts.push(format!("falsify error: {e}"));
                    }
                }
            }

            if l1_ok {
                l1_passed_count += 1;
            }

            raw_evals.push(RawEval {
                cand: cand.clone(),
                funnel_tier: "L1".to_string(),
                passed_all: l1_ok,
                syntax_valid: true,
                passed_steps,
                total_steps,
                net_line_delta,
                cyclomatic,
                max_depth,
                structural_score_15,
                falsify_passed,
                bench_p50_us: None,
                mutation_score_pct: None,
                verify_ms,
                fingerprint,
                touched_files: touched,
                failure_reason: (!failure_parts.is_empty()).then(|| failure_parts.join(" | ")),
            });
        }

        // ====================================================================
        // TIER L2 (Champion Certification — ONLY on Top-2 L1 survivors!)
        // ====================================================================
        let mut l1_survivor_indices: Vec<usize> = raw_evals
            .iter()
            .enumerate()
            .filter(|(_, e)| e.passed_all)
            .map(|(i, _)| i)
            .collect();

        // Rank L1 survivors by Anti-Goodhart structural score + parsimonious delta
        l1_survivor_indices.sort_by(|&a, &b| {
            raw_evals[b]
                .structural_score_15
                .total_cmp(&raw_evals[a].structural_score_15)
                .then_with(|| {
                    raw_evals[a]
                        .net_line_delta
                        .cmp(&raw_evals[b].net_line_delta)
                })
        });

        let top2_indices: Vec<usize> = l1_survivor_indices.iter().copied().take(2).collect();
        // Demote L1 survivors outside Top-2 only if full L2 gates (`!skip_tsc` or `bench_expr` or `mutate_winner`) run;
        // when `skip_tsc` is true and no L2-only oracle was requested, all L1 passers are already fully verified!
        let needs_heavy_l2 = !opts.skip_tsc || opts.bench_expr.is_some() || opts.mutate_winner;

        if !needs_heavy_l2 {
            for idx in l1_survivor_indices {
                raw_evals[idx].funnel_tier = "L2-certified".to_string();
                l2_certified_count += 1;
            }
        } else {
            for (rank, idx) in top2_indices.into_iter().enumerate() {
                restore_checkpoint(paths, &baseline_id)?;
                let cand_ops = raw_evals[idx].cand.ops.clone();
                let cand_id = raw_evals[idx].cand.id.clone();
                let touched = raw_evals[idx].touched_files.clone();

                let _ = apply_transactional_edits(
                    paths,
                    workspace,
                    &format!("solve-l2-{cand_id}"),
                    &cand_ops,
                    false,
                )?;

                if !opts.skip_tsc {
                    let l2_rep = run_verify_pipeline(
                        workspace,
                        &VerifyOptions {
                            files: touched.clone(),
                            tests: Vec::new(),
                            auto_tests: false, // already ran in L1
                            fix: false,
                            readiness: false,
                            skip_format: false,
                            skip_lint: false,
                            skip_arch: false,
                            skip_tsc: false,
                            ast_cache_dir: Some(paths.ast_cache_dir.clone()),
                            control_paths: Some(paths.clone()),
                            ..VerifyOptions::default()
                        },
                    );
                    raw_evals[idx].verify_ms += l2_rep.total_ms;
                    raw_evals[idx].total_steps += l2_rep.steps.len();
                    raw_evals[idx].passed_steps += l2_rep.steps.iter().filter(|s| s.ok).count();
                    if !l2_rep.ok {
                        raw_evals[idx].passed_all = false;
                        let msg: Vec<String> = l2_rep
                            .steps
                            .iter()
                            .filter(|s| !s.ok)
                            .map(|s| format!("L2 {}: {}", s.step, s.failure_brief()))
                            .collect();
                        raw_evals[idx].failure_reason = Some(msg.join(" | "));
                        continue;
                    }
                }

                if let Some(ref b_expr) = opts.bench_expr
                    && let Ok(b_rep) = run_bench_oracle(
                        workspace,
                        &BenchOracleOptions {
                            files: touched.clone(),
                            target_expr: Some(b_expr.clone()),
                            iterations: 80,
                            warmup: 15,
                            timeout_ms: DEFAULT_ORACLE_TIMEOUT_MS,
                        },
                    )
                {
                    raw_evals[idx].verify_ms += b_rep.elapsed_ms;
                    raw_evals[idx].bench_p50_us = b_rep.stats.map(|s| s.p50_us);
                }

                // Diff-scoped AST mutation audit on top candidate when requested
                if rank == 0
                    && opts.mutate_winner
                    && let Ok(m_rep) = run_mutation_oracle(
                        paths,
                        workspace,
                        &MutationOracleOptions {
                            files: touched,
                            tests: Vec::new(),
                            max_mutants: 6,
                            timeout_ms: DEFAULT_ORACLE_TIMEOUT_MS,
                        },
                    )
                {
                    raw_evals[idx].verify_ms += m_rep.elapsed_ms;
                    raw_evals[idx].mutation_score_pct = Some(m_rep.mutation_score_pct);
                }

                if raw_evals[idx].passed_all {
                    raw_evals[idx].funnel_tier = "L2-certified".to_string();
                    l2_certified_count += 1;
                }
            }
        }
        Ok(())
    })();

    // Always restore baseline cleanly after tournament probing
    restore_checkpoint(paths, &baseline_id)?;
    eval_loop_res?;

    // Relative empirical benchmark baseline (only real `bench p50` counts as speed evidence)
    let min_p50_us = raw_evals
        .iter()
        .filter(|e| e.passed_all)
        .filter_map(|e| e.bench_p50_us)
        .reduce(f64::min);

    let mut niche_counts: HashMap<String, usize> = HashMap::new();
    let mut fp_counts: HashMap<String, usize> = HashMap::new();
    for e in &raw_evals {
        let niche_key = e.cand.niche.trim().to_ascii_lowercase();
        *niche_counts.entry(niche_key).or_insert(0) += 1;
        *fp_counts.entry(e.fingerprint.clone()).or_insert(0) += 1;
    }

    // Score every candidate using the v5 100-pt Anti-Goodhart Multi-Objective Fitness formula:
    //   Correctness (50) + Robustness (20) + AST Structural Simplicity (15) + Speed (7.5) + Novelty (7.5) = 100.0
    let mut scoreboard: Vec<CandidateEvaluation> = raw_evals
        .into_iter()
        .map(|e| {
            let correctness = if e.passed_all {
                50.0
            } else if !e.syntax_valid {
                0.0
            } else {
                round2(20.0 * (e.passed_steps as f64 / e.total_steps.max(1) as f64))
            };

            let robustness = if !e.passed_all || !e.falsify_passed {
                0.0
            } else if let Some(m_pct) = e.mutation_score_pct {
                round2(20.0 * (m_pct / 100.0))
            } else {
                20.0
            };

            // Anti-Goodhart Structural Simplicity (0..15): grounded in real oxc_ast cyclomatic complexity,
            // max nesting depth, and anti-golfing penalties (>140-char lines & nested ternaries),
            // plus a bounded clean-deletion adjustment when complexity stays low.
            let line_adj = if e.net_line_delta <= 0 {
                0.0
            } else {
                -((e.net_line_delta as f64) * 0.2).min(4.0)
            };
            let parsimony = if !e.syntax_valid {
                0.0
            } else {
                round2((e.structural_score_15 + line_adj).clamp(1.0, 15.0))
            };

            // Speed (0..7.5): ONLY empirical `bench p50` counts. Gate/verify latency measures the
            // toolchain, not the algorithm (anti-Goodhart), so without a benchmark every passing
            // candidate receives the same neutral score and timing noise can never pick a winner.
            let speed = if !e.passed_all {
                0.0
            } else if let (Some(p50), Some(best_p50)) = (e.bench_p50_us, min_p50_us) {
                if p50 <= best_p50 * 1.10 || p50 <= 0.01 {
                    7.5
                } else {
                    round2((7.5 * (best_p50 / p50)).max(1.5))
                }
            } else {
                3.75
            };

            // Quality-Diversity Novelty (0..7.5)
            let niche_key = e.cand.niche.trim().to_ascii_lowercase();
            let unique_niche_pts = if niche_counts.get(&niche_key).copied().unwrap_or(1) == 1 {
                3.75
            } else {
                1.85
            };
            let unique_fp_pts = if e.funnel_tier != "L0-pruned"
                && fp_counts.get(&e.fingerprint).copied().unwrap_or(1) == 1
            {
                3.75
            } else {
                0.0
            };
            let novelty = round2(unique_niche_pts + unique_fp_pts);
            let total = round2(correctness + robustness + parsimony + speed + novelty);

            CandidateEvaluation {
                id: e.cand.id,
                strategy: if e.cand.strategy.trim().is_empty() {
                    "unspecified".to_string()
                } else {
                    e.cand.strategy
                },
                niche: if e.cand.niche.trim().is_empty() {
                    "general".to_string()
                } else {
                    e.cand.niche
                },
                funnel_tier: e.funnel_tier,
                passed_all_gates: e.passed_all,
                syntax_valid: e.syntax_valid,
                net_line_delta: e.net_line_delta,
                cyclomatic_complexity: e.cyclomatic,
                max_nesting_depth: e.max_depth,
                bench_p50_us: e.bench_p50_us,
                mutation_score_pct: e.mutation_score_pct,
                verify_ms: e.verify_ms,
                fitness: FitnessBreakdown {
                    correctness,
                    robustness,
                    parsimony,
                    speed,
                    novelty,
                    total,
                },
                failure_reason: e.failure_reason,
            }
        })
        .collect();

    scoreboard.sort_by(|a, b| {
        b.passed_all_gates
            .cmp(&a.passed_all_gates)
            .then_with(|| b.fitness.total.total_cmp(&a.fitness.total))
            .then_with(|| a.verify_ms.cmp(&b.verify_ms))
    });

    // Persist MAP-Elites Quality-Diversity Archive
    let mut archive = load_map_elites_archive(paths, &workspace.id);
    archive.generations_run += 1;
    archive.updated_at = Utc::now().to_rfc3339();
    for item in &scoreboard {
        if item.passed_all_gates {
            let niche_key = item.niche.to_ascii_lowercase();
            let replace = archive
                .elites_by_niche
                .get(&niche_key)
                .is_none_or(|prev| item.fitness.total > prev.fitness.total);
            if replace {
                archive.elites_by_niche.insert(niche_key, item.clone());
            }
        }
        archive.recent_traces.push(item.clone());
    }
    if archive.recent_traces.len() > 24 {
        let excess = archive.recent_traces.len() - 24;
        archive.recent_traces.drain(0..excess);
    }
    save_map_elites_archive(paths, &archive);

    let passing_candidates = scoreboard.iter().filter(|s| s.passed_all_gates).count();
    let best_passing = scoreboard.iter().find(|s| s.passed_all_gates).cloned();

    // Promote verified high-fitness champion (`>= 80.0`) into `memory/mechanisms/<ws>.json`
    let mut promoted_to_mechanisms = false;
    if let Some(ref win_eval) = best_passing
        && win_eval.fitness.total >= 80.0
        && let Some(win_cand) = opts.candidates.iter().find(|c| c.id == win_eval.id)
    {
        let mut lib = load_mechanism_library(paths, &workspace.id);
        lib.updated_at = Utc::now().to_rfc3339();
        let files_touched: Vec<String> = win_cand
            .ops
            .iter()
            .map(|o| normalize_rel_path(Path::new(&o.path)))
            .collect();
        let patch_preview: Vec<String> = win_cand
            .ops
            .iter()
            .take(3)
            .map(|o| o.new_text.chars().take(180).collect())
            .collect();
        lib.mechanisms
            .retain(|m| !(m.niche.eq_ignore_ascii_case(&win_eval.niche) && m.id == win_eval.id));
        lib.mechanisms.push(PromotedMechanism {
            id: win_eval.id.clone(),
            niche: win_eval.niche.clone(),
            strategy: win_eval.strategy.clone(),
            goal: opts.goal.clone(),
            fitness_total: win_eval.fitness.total,
            cyclomatic_complexity: win_eval.cyclomatic_complexity,
            max_nesting_depth: win_eval.max_nesting_depth,
            files_touched,
            patch_preview,
            promoted_at: Utc::now().to_rfc3339(),
        });
        lib.mechanisms
            .sort_by(|a, b| b.fitness_total.total_cmp(&a.fitness_total));
        lib.mechanisms.truncate(16);
        save_mechanism_library(paths, &lib);
        promoted_to_mechanisms = true;
    }

    let mut applied = false;
    let mut rolled_back = true;
    let mut winner_checkpoint_id = None;

    if opts.apply_winner
        && let Some(ref win_eval) = best_passing
        && let Some(win_cand) = opts.candidates.iter().find(|c| c.id == win_eval.id)
    {
        let rep = apply_transactional_edits(
            paths,
            workspace,
            &format!("solve-winner-{}", win_cand.id),
            &win_cand.ops,
            false,
        )?;
        applied = rep.applied;
        rolled_back = false;
        winner_checkpoint_id = rep.checkpoint_id;
    }

    let mut reflexion_hints = Vec::new();
    for item in &scoreboard {
        if !item.passed_all_gates
            && let Some(ref reason) = item.failure_reason
        {
            reflexion_hints.push(format!(
                "Candidate '{}' (niche '{}', tier {}) failed: {}",
                item.id, item.niche, item.funnel_tier, reason
            ));
        }
    }
    if passing_candidates == 0 {
        reflexion_hints.push(
            "Zero candidates passed all gates; baseline was preserved. Call exo_solve(mode='blueprint' or 'evolve') for invariant-guided crossover."
                .to_string(),
        );
    }

    Ok(SolveTournamentReport {
        workspace: workspace.id.clone(),
        goal: opts.goal.clone(),
        candidates_evaluated: scoreboard.len(),
        passing_candidates,
        funnel: FunnelStats {
            total_submitted: opts.candidates.len(),
            l0_passed: l0_passed_count,
            l0_pruned: l0_pruned_count,
            l1_passed: l1_passed_count,
            l2_certified: l2_certified_count,
        },
        winner_id: best_passing.as_ref().map(|w| w.id.clone()),
        winner_strategy: best_passing.as_ref().map(|w| w.strategy.clone()),
        winner_niche: best_passing.as_ref().map(|w| w.niche.clone()),
        applied,
        rolled_back,
        winner_checkpoint_id,
        promoted_to_mechanisms,
        total_ms: started_all.elapsed().as_millis() as u64,
        scoreboard,
        reflexion_hints,
    })
}

// =========================================================================
// Phase 4: Trace-Driven Self-Evolution Loop (`tca_solve(mode="self-evolve")`)
// On a copy of the project (`evolve.rs`), with frozen evaluators and human approval
// =========================================================================

#[derive(Debug, Clone, Default)]
pub struct SelfEvolveOptions {
    pub goal: String,
    pub candidates: Vec<SolveCandidate>,
    pub evaluator_files: Vec<String>,
    pub run_outcome_tests: bool,
    pub apply_winner: bool,
    pub operator_override: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolBottleneck {
    pub tool: String,
    pub calls: u64,
    pub fail_rate: f64,
    pub p95_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_recovery: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrozenEvaluatorManifest {
    pub hashes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfEvolveCandidateOutcome {
    pub id: String,
    pub niche: String,
    pub status: String,
    pub tests_pass_pct: f64,
    pub regressions: usize,
    pub evaluator_intact: bool,
    pub latency_ms: u64,
    pub capability_score: f64,
    pub promoted: bool,
    /// Last stage reached: compile, tests, tasks or outcome.
    pub stage: String,
    /// In what it beats the base by more than the noise.
    pub improved: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tasks: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl SelfEvolveCandidateOutcome {
    fn of(cand: &SolveCandidate) -> Self {
        Self {
            id: cand.id.clone(),
            niche: cand.niche.clone(),
            evaluator_intact: true,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SelfEvolveReport {
    pub workspace: String,
    pub goal: String,
    pub top_bottlenecks: Vec<ToolBottleneck>,
    pub recent_failure_count: usize,
    pub evaluator_sha256_files: usize,
    pub evaluator_integrity_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_ok: Option<bool>,
    /// Why the project itself does not pass: nothing can be compared with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_reason: Option<String>,
    pub baseline_latency_ms: u64,
    pub candidates_evaluated: usize,
    pub promoted_id: Option<String>,
    pub applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_applied: Option<String>,
    pub pareto_niches_used: usize,
    pub evaluations: Vec<SelfEvolveCandidateOutcome>,
}

/// Computes SHA-256 digests of all frozen evaluator assets (`benchmarks/run-outcome-tests.mjs`,
/// workspace test files, and explicit `evaluator_files`) before/after self-evolution evaluation.
pub fn compute_evaluator_manifest(
    repo: &Path,
    workspace: &Workspace,
    extra_files: &[String],
) -> FrozenEvaluatorManifest {
    let mut hashes = BTreeMap::new();
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());

    let mut add_if_file = |abs: PathBuf| {
        if abs.is_file()
            && let Some(digest) = sha256_file(&abs)
        {
            let key = abs
                .strip_prefix(&repo_canon)
                .map(normalize_rel_path)
                .unwrap_or_else(|_| normalize_rel_path(&abs));
            hashes.insert(key, digest);
        }
    };

    // 1. Canonical outcome evaluator (`benchmarks/run-outcome-tests.mjs`) in repo or parent root
    add_if_file(repo_canon.join("benchmarks/run-outcome-tests.mjs"));
    if let Some(parent) = repo_canon.parent() {
        add_if_file(parent.join("benchmarks/run-outcome-tests.mjs"));
    }

    // 2. Workspace configured frozen files
    if let Some(ref inv) = workspace.invariants {
        for f in &inv.frozen_files {
            add_if_file(repo_canon.join(f));
        }
    }

    // 3. Explicit evaluator files provided by caller
    for f in extra_files {
        let p = Path::new(f);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            repo_canon.join(p)
        };
        add_if_file(abs);
    }

    // 4. Auto-discover test files inside `tests/` directory (bounded walk)
    let tests_dir = repo_canon.join("tests");
    if tests_dir.is_dir()
        && let Ok(entries) = fs::read_dir(&tests_dir)
    {
        for entry in entries.flatten().take(64) {
            let p = entry.path();
            if p.is_file() {
                add_if_file(p);
            }
        }
    }

    FrozenEvaluatorManifest { hashes }
}

fn count_assertions(src: &str) -> usize {
    let patterns = [
        "assert!",
        "assert_eq!",
        "assert_ne!",
        "assert.equal",
        "assert.strictEqual",
        "assert.deepEqual",
        "assert.ok",
        "expect(",
    ];
    patterns.iter().map(|p| src.matches(p).count()).sum()
}

/// Non-Negotiable Safety Invariant #1 (Frozen Evaluator Integrity):
/// Rejects ANY candidate patch that touches an evaluator/test file or weakens assertions.
pub fn assert_patch_respects_frozen_evaluators(
    manifest: &FrozenEvaluatorManifest,
    ops: &[FileEditOp],
) -> Result<()> {
    for op in ops {
        let norm = normalize_rel_path(Path::new(op.path.trim()));
        let lower = norm.to_ascii_lowercase();

        // Direct hit against hashed evaluator manifest
        if manifest.hashes.keys().any(|k| {
            k.eq_ignore_ascii_case(&norm) || k.to_ascii_lowercase().ends_with(&format!("/{lower}"))
        }) {
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Frozen Evaluator SHA-256 Guard blocked self-evolve patch targeting evaluator file: {norm}"
            )));
        }

        // Reject touches on benchmark outcome runners or dedicated test files
        if lower.contains("run-outcome-tests") || is_test_rel(&norm) {
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Frozen Evaluator Guard blocked self-evolve patch modifying test/evaluator file: {norm}"
            )));
        }

        // Reject assertion-weakening edits (e.g., removing assertions inside inline `#[cfg(test)]` or adding `#[ignore]`)
        let old_asserts = count_assertions(&op.old_text);
        let new_asserts = count_assertions(&op.new_text);
        if old_asserts > 0 && new_asserts < old_asserts {
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Frozen Evaluator Guard rejected assertion-weakening patch in {norm} ({old_asserts} -> {new_asserts} assertions)"
            )));
        }
        if !op.old_text.contains("#[ignore]") && op.new_text.contains("#[ignore]") {
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Frozen Evaluator Guard rejected #[ignore] test bypass in {norm}"
            )));
        }
        if !op.old_text.contains("assert!(true)") && op.new_text.contains("assert!(true)") {
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Frozen Evaluator Guard rejected tautological assert!(true) in {norm}"
            )));
        }
    }
    Ok(())
}

/// Verifies every SHA-256 digest in `before` still matches on disk after evaluation.
pub fn verify_evaluator_manifest_unchanged(
    repo: &Path,
    before: &FrozenEvaluatorManifest,
) -> Result<()> {
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    for (key, expected_sha) in &before.hashes {
        let p = Path::new(key);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            repo_canon.join(p)
        };
        let actual = sha256_file(&abs);
        if actual.as_deref() != Some(expected_sha.as_str()) {
            return Err(ExoError::ConstitutionalBlocked(format!(
                "Frozen Evaluator SHA-256 integrity violation on '{key}': expected {expected_sha}, found {actual:?}"
            )));
        }
    }
    Ok(())
}

/// Asked before the winner reaches the real project.
pub type Approve<'a> = &'a mut dyn FnMut(&SelfEvolveReport, &SolveCandidate) -> Result<()>;

/// Fewer bytes to read count only above this.
const FEWER_BYTES: f64 = 0.97;

/// What the short tasks say of the candidate: `Err` if it does worse, `Ok(true)` if better.
fn judge_tasks(report: &serde_json::Value) -> std::result::Result<bool, String> {
    let side = |s: &str, k: &str| report[s][k].as_u64().unwrap_or(0);
    let failed = |s: &str| -> BTreeSet<String> {
        let list = report[s]["failed"].as_array();
        list.into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    };
    let worse: Vec<String> = failed("b").difference(&failed("a")).cloned().collect();
    if !worse.is_empty() {
        return Err(format!("tasks it broke: {}", worse.join(", ")));
    }
    let times = |s: &str| -> Vec<u64> {
        let list = report[s]["ms"].as_array();
        list.into_iter()
            .flatten()
            .filter_map(|v| v.as_u64())
            .collect()
    };
    if evolve::faster(&times("b"), &times("a")) {
        return Err("it is slower in the short tasks".to_string());
    }
    Ok(side("b", "passed") > side("a", "passed")
        || (side("b", "bytes") as f64) < side("a", "bytes") as f64 * FEWER_BYTES
        || evolve::faster(&times("a"), &times("b")))
}

/// Runs `tca_solve(mode="self-evolve")`:
/// 1. Reads the recorded calls to tell where time and failures go.
/// 2. Tries every candidate on a copy of the project, by stages: compile, tests, short tasks and,
///    if asked, the long suite. Tests and evaluators must stay as they were.
/// 3. A candidate wins if nothing got worse and something got better by more than the noise.
/// 4. The winner reaches the project only with `apply_winner` and after `approve`.
pub fn run_self_evolution_loop(
    paths: &ControlPaths,
    workspace: &Workspace,
    opts: &SelfEvolveOptions,
    approve: Approve<'_>,
) -> Result<SelfEvolveReport> {
    let repo = Path::new(&workspace.path);
    let repo_canon = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());

    let stats: BTreeMap<String, ToolStatEntry> =
        TrajectoryLedger::load_tool_stats(paths).unwrap_or_default();
    let mut top_bottlenecks: Vec<ToolBottleneck> = stats
        .into_iter()
        .map(|(tool, s)| ToolBottleneck {
            tool,
            calls: s.calls,
            fail_rate: s.fail_rate,
            p95_ms: s.p95_ms,
            top_recovery: s.top_recovery,
        })
        .collect();
    top_bottlenecks.sort_by(|a, b| {
        b.fail_rate
            .total_cmp(&a.fail_rate)
            .then_with(|| b.p95_ms.cmp(&a.p95_ms))
            .then_with(|| b.calls.cmp(&a.calls))
    });
    top_bottlenecks.truncate(8);
    let recent_failure_count = TrajectoryLedger::read_recent(paths, 100)
        .iter()
        .filter(|r| !r.ok)
        .count();

    let manifest = compute_evaluator_manifest(&repo_canon, workspace, &opts.evaluator_files);
    let mut archive = load_map_elites_archive(paths, &workspace.id);
    let mut report = SelfEvolveReport {
        workspace: workspace.id.clone(),
        goal: opts.goal.clone(),
        top_bottlenecks,
        recent_failure_count,
        evaluator_sha256_files: manifest.hashes.len(),
        evaluator_integrity_verified: true,
        baseline_ok: None,
        baseline_reason: None,
        baseline_latency_ms: 0,
        candidates_evaluated: 0,
        promoted_id: None,
        applied: false,
        not_applied: None,
        pareto_niches_used: archive.elites_by_niche.len(),
        evaluations: Vec::new(),
    };
    // Without candidates it is only a diagnosis.
    if opts.candidates.is_empty() {
        return Ok(report);
    }
    if opts.apply_winner {
        workspace.policy_tier.ensure_mutable(
            &workspace.id,
            "tca_solve(self-evolve)",
            opts.operator_override,
        )?;
    }

    let blocked = |cand: &SolveCandidate, reason: String| SelfEvolveCandidateOutcome {
        status: "constitutional-blocked".to_string(),
        evaluator_intact: false,
        reason: Some(reason),
        ..SelfEvolveCandidateOutcome::of(cand)
    };
    // Those that touch what judges them do not get to run.
    let allowed: Vec<bool> = opts
        .candidates
        .iter()
        .map(|c| assert_patch_respects_frozen_evaluators(&manifest, &c.ops).is_ok())
        .collect();
    let mut winner: Option<(f64, &SolveCandidate)> = None;
    if allowed.iter().any(|a| *a) {
        let arena = Arena::new(paths, workspace)?;
        let copy = arena.repo("cand");
        let copy_ws = arena.workspace(workspace, "cand");
        let base = arena.check(paths, workspace, "base", "Base")?;
        report.baseline_ok = Some(base.ok);
        report.baseline_reason = (!base.ok).then(|| format!("{}: {}", base.stage, base.detail));
        report.baseline_latency_ms = base.ms;
        let mut base_times = vec![base.ms];
        // Slow suites are not repeated: nothing is said of their speed.
        let rounds = match base.ms {
            0..20_000 => 2,
            20_000..90_000 => 1,
            _ => 0,
        };
        let mut base_engine: Option<Option<PathBuf>> = None;

        for (n, cand) in opts.candidates.iter().enumerate() {
            task::check()?;
            if !allowed[n] {
                let why = assert_patch_respects_frozen_evaluators(&manifest, &cand.ops);
                let why = why.err().map(|e| e.to_string()).unwrap_or_default();
                report.evaluations.push(blocked(cand, why));
                continue;
            }
            let label = format!("Candidato {}/{}", n + 1, opts.candidates.len());
            let mut out = SelfEvolveCandidateOutcome::of(cand);
            let edit = apply_transactional_edits(
                paths,
                &copy_ws,
                &format!("self-evolve-{}", cand.id),
                &cand.ops,
                false,
            );
            let edit = match edit {
                Ok(edit) => edit,
                Err(err) => {
                    out.status = "edit-rejected".to_string();
                    out.reason = Some(err.to_string());
                    report.evaluations.push(out);
                    continue;
                }
            };
            let touched: Vec<String> = edit.edits.iter().map(|e| e.path.clone()).collect();
            let (_, _, base_score) = measure_touched_structure(&arena.repo("base"), &touched);
            let (cyc, depth, score) = measure_touched_structure(&copy, &touched);

            let mut better: Vec<&str> = Vec::new();
            let shorter = compute_net_line_delta(&cand.ops) < 0;
            if score > base_score || (shorter && score >= base_score) {
                better.push("simpler");
            }
            let mut run = arena.check(paths, workspace, "cand", &label)?;
            let mut times = vec![run.ms];
            if run.ok && base.ok {
                for round in 0..rounds {
                    // In turns, so that a warm disk or a busy moment does not favour one side.
                    let order = if round % 2 == 0 {
                        ["cand", "base"]
                    } else {
                        ["base", "cand"]
                    };
                    for side in order {
                        let again = if arena.is_rust() {
                            arena.tests(side, &label)?
                        } else {
                            arena.check(paths, workspace, side, &label)?
                        };
                        if side == "base" {
                            base_times.push(again.ms);
                        } else {
                            times.push(again.ms);
                            if !again.ok {
                                run = again;
                                run.detail = format!("passes only sometimes: {}", run.detail);
                                break;
                            }
                        }
                    }
                }
                if rounds > 0 && evolve::faster(&base_times, &times) {
                    better.push("faster");
                }
            }
            if run.ok && base.ok && arena.is_rust() {
                if base_engine.is_none() {
                    base_engine = Some(arena.engine("base", "Base")?);
                }
                if let Some(Some(base_exe)) = &base_engine {
                    match arena.engine("cand", &label)? {
                        None => {
                            run.ok = false;
                            run.stage = "tasks";
                            run.detail = "the engine does not build for release".to_string();
                        }
                        Some(exe) => {
                            if let Some(tasks) = arena.tasks(base_exe, &exe)? {
                                match judge_tasks(&tasks) {
                                    Ok(true) => better.push("better in tasks"),
                                    Ok(false) => {}
                                    Err(why) => {
                                        run.ok = false;
                                        run.detail = why;
                                    }
                                }
                                run.stage = "tasks";
                                out.tasks = Some(tasks);
                            }
                            run.exe = Some(exe);
                        }
                    }
                }
            }
            if run.ok
                && opts.run_outcome_tests
                && let Some(suite) = arena.outcome("cand", run.exe.as_deref())?
            {
                run.ok = suite.ok;
                run.stage = suite.stage;
                run.detail = suite.detail;
            }

            // The copy of what judges must still be the original.
            let intact = verify_evaluator_manifest_unchanged(&copy, &manifest);
            out.latency_ms = times.iter().copied().min().unwrap_or(0);
            out.stage = run.stage.to_string();
            if let Err(err) = intact {
                report.evaluations.push(blocked(cand, err.to_string()));
                arena.reset(&touched)?;
                arena.restore(manifest.hashes.keys())?;
                continue;
            }
            out.tests_pass_pct = if run.ok { 100.0 } else { 0.0 };
            out.regressions = usize::from(!run.ok && base.ok);
            out.improved = better.iter().map(ToString::to_string).collect();
            if run.ok {
                let bonus = 5.0 * better.iter().filter(|b| **b != "simpler").count() as f64;
                out.capability_score = round2(70.0 + score + bonus);
            } else {
                out.reason = Some(format!("{}: {}", run.stage, run.detail));
            }
            // A base that fails leaves nothing to compare with, but making it pass is a gain.
            out.promoted = run.ok && (!base.ok || !better.is_empty());
            out.status = match (run.ok, out.promoted) {
                (true, true) => "promoted",
                (true, false) => "passed-not-dominant",
                _ => "failed-gates",
            }
            .to_string();
            if out.promoted {
                let entry = CandidateEvaluation {
                    id: cand.id.clone(),
                    strategy: if cand.strategy.trim().is_empty() {
                        "self-evolve".to_string()
                    } else {
                        cand.strategy.clone()
                    },
                    niche: cand.niche.clone(),
                    funnel_tier: "L2-certified".to_string(),
                    passed_all_gates: true,
                    syntax_valid: true,
                    net_line_delta: compute_net_line_delta(&cand.ops),
                    cyclomatic_complexity: cyc,
                    max_nesting_depth: depth,
                    bench_p50_us: None,
                    mutation_score_pct: None,
                    verify_ms: out.latency_ms,
                    fitness: FitnessBreakdown {
                        correctness: 50.0,
                        robustness: 20.0,
                        parsimony: score,
                        speed: if better.contains(&"faster") { 5.0 } else { 0.0 },
                        novelty: 0.0,
                        total: out.capability_score,
                    },
                    failure_reason: None,
                };
                let niche = cand.niche.trim().to_ascii_lowercase();
                archive.generations_run += 1;
                archive.updated_at = Utc::now().to_rfc3339();
                let prior = archive.elites_by_niche.get(&niche);
                if prior.is_none_or(|p| out.capability_score > p.fitness.total) {
                    archive.elites_by_niche.insert(niche, entry);
                    enforce_pareto_niche_cap(&mut archive);
                }
                if winner.is_none_or(|(best, _)| out.capability_score > best) {
                    winner = Some((out.capability_score, cand));
                }
            }
            report.evaluations.push(out);
            arena.reset(&touched)?;
        }
        save_map_elites_archive(paths, &archive);
    } else {
        for cand in &opts.candidates {
            let why = assert_patch_respects_frozen_evaluators(&manifest, &cand.ops);
            let why = why.err().map(|e| e.to_string()).unwrap_or_default();
            report.evaluations.push(blocked(cand, why));
        }
    }

    report.candidates_evaluated = report.evaluations.len();
    report.pareto_niches_used = archive.elites_by_niche.len();
    report.promoted_id = winner.map(|(_, c)| c.id.clone());
    report.evaluator_integrity_verified =
        verify_evaluator_manifest_unchanged(&repo_canon, &manifest).is_ok();
    if opts.apply_winner
        && let Some((_, cand)) = winner
    {
        match approve(&report, cand) {
            Ok(()) => {
                let label = format!("self-evolve-winner-{}", cand.id);
                let edit = apply_transactional_edits(paths, workspace, &label, &cand.ops, false)?;
                report.applied = edit.applied;
            }
            Err(ExoError::Cancelled) => return Err(ExoError::Cancelled),
            Err(err) => report.not_applied = Some(err.to_string()),
        }
    }
    Ok(report)
}
