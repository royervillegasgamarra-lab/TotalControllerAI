//! Native AST intelligence (`oxc_parser` + Python/Rust skeleton extractors), incremental mtime+size
//! AST cache, $k$-hop Ego-Graph localization (`RepoGraph`/`LocAgent`), external CLI adapters (`rg`,
//! `ast-grep`, `codebase-memory-mcp`), CRLF-safe transactional editing (`edit_tx`), RAM-guarded gates,
//! and iterative 3D Blender sculpting (`studio3d`).

mod cbm;
pub mod condense;
pub mod context_pack;
pub mod diagnostics;
pub mod diff;
pub mod edit_tx;
pub mod episodes;
pub mod evolve;
pub mod format;
pub mod graph;
pub mod guard;
pub mod lsp;
pub mod lsp_host;
pub mod oracles;
pub mod parser;
pub mod patch;
pub mod read;
pub mod solve;
pub mod studio3d;
pub mod tools;
mod tree_view;
pub mod verify;

pub fn crate_ready() -> String {
    format!("{}:exo-code:ready", exo_core::ENGINE_NAME)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use exo_core::config::ControlPaths;
    use exo_core::governance::PolicyTier;
    use exo_core::workspaces::{Workspace, WorkspaceInvariants};

    use crate::edit_tx::{FileEditOp, apply_transactional_edits};
    use crate::graph::{
        ImpactOutput, analyze_impact_cached, build_pagerank_repomap_cached, localize_code_ego_graph,
    };
    use crate::parser::{extract_file_skeleton_from_source, validate_js_ts_syntax};
    use crate::tools::{code_ast_rewrite, code_search};

    #[test]
    fn the_tests_of_a_crate_depend_on_the_files_they_import() {
        let root = std::env::temp_dir().join(format!("tca_rust_graph_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).expect("src");
        fs::create_dir_all(root.join("tests")).expect("tests");
        let write = |rel: &str, text: &str| fs::write(root.join(rel), text).expect("write");
        write("Cargo.toml", "[package]\nname = \"my-shop\"\n");
        write("src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\n");
        write("src/a.rs", "pub fn a() {}\n");
        write("src/b.rs", "pub fn b() {}\n");
        write(
            "src/c.rs",
            "use crate::{\n    a::a as first, // why\n    b::{b},\n};\npub fn c() { first(); b() }\n",
        );
        write("tests/t.rs", "use my_shop::{a::a, c::c};\n");
        let used_by = |file: &str| match analyze_impact_cached(&root, file, None).expect("impact") {
            ImpactOutput::File {
                direct_callers,
                direct_tests,
                transitive_tests,
                ..
            } => [direct_callers, direct_tests, transitive_tests].concat(),
            ImpactOutput::Symbol { .. } => Vec::new(),
        };
        for (file, by) in [
            ("src/a.rs", "src/c.rs"),
            ("src/a.rs", "tests/t.rs"),
            ("src/b.rs", "src/c.rs"),
            ("src/b.rs", "tests/t.rs"),
        ] {
            assert!(
                used_by(file).iter().any(|f| f == by),
                "{file}: {:?}",
                used_by(file)
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn oxc_and_python_extractors_parse_directives_imports_and_symbols() {
        let ts_src = r#"
"use client";
import { useState } from "react";
import type { Foo } from "./types";

export interface SampleProps {
  title: string;
}

export function renderCard(props: SampleProps): string {
  return props.title;
}
"#;
        let sk = extract_file_skeleton_from_source(
            "src/sample.tsx".to_string(),
            Path::new("src/sample.tsx"),
            ts_src,
        );
        assert!(sk.syntax_valid);
        assert_eq!(sk.directive.as_deref(), Some("use client"));
        assert_eq!(sk.imports, vec!["react", "./types"]);
        assert!(
            sk.symbols
                .iter()
                .any(|s| s.name == "renderCard" && s.exported)
        );

        let py_src = "from myapp.contracts import Case\n\nclass MasterBrain:\n    pass\n\ndef evaluate(x: int) -> bool:\n    return True\n";
        let py_sk = extract_file_skeleton_from_source(
            "src/myapp/brain.py".to_string(),
            Path::new("src/myapp/brain.py"),
            py_src,
        );
        assert_eq!(py_sk.imports, vec!["myapp.contracts"]);
        assert!(
            py_sk
                .symbols
                .iter()
                .any(|s| s.name == "MasterBrain" && s.kind == "class")
        );
        assert!(
            py_sk
                .symbols
                .iter()
                .any(|s| s.name == "evaluate" && s.kind == "function")
        );
    }

    #[test]
    fn cached_graph_resolves_tsconfig_paths_boundary_warnings_and_ego_localization() {
        let tmp = std::env::temp_dir().join(format!("exo_graph_v3_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let cache_dir = tmp.join("cache");
        let repo = tmp.join("repo");
        fs::create_dir_all(repo.join("src/server")).expect("src/server");
        fs::create_dir_all(repo.join("src/ui")).expect("src/ui");
        fs::create_dir_all(repo.join("tests/unit")).expect("tests");

        fs::write(
            repo.join("tsconfig.json"),
            r#"{
              // JSONC comment supported
              "compilerOptions": {
                "baseUrl": ".",
                "paths": { "~/*": ["./src/*"] }
              }
            }"#,
        )
        .expect("tsconfig");

        fs::write(
            repo.join("src/server/db.ts"),
            "import 'server-only';\nexport function queryDb(id: string) { return id; }",
        )
        .expect("db");
        fs::write(
            repo.join("src/ui/panel.tsx"),
            "\"use client\";\nimport { queryDb } from '~/server/db';\nexport function Panel() { return queryDb('1'); }",
        )
        .expect("panel");
        fs::write(
            repo.join("tests/unit/panel.test.ts"),
            "import { Panel } from '~/ui/panel';\nPanel();",
        )
        .expect("test");

        // First call populates AST disk cache
        let impact1 =
            analyze_impact_cached(&repo, "src/server/db.ts", Some(&cache_dir)).expect("impact1");
        match impact1 {
            ImpactOutput::File {
                direct_callers,
                transitive_tests,
                parsed_files,
                ..
            } => {
                assert_eq!(parsed_files, 3);
                assert_eq!(direct_callers, vec!["src/ui/panel.tsx".to_string()]);
                assert_eq!(
                    transitive_tests,
                    vec!["tests/unit/panel.test.ts".to_string()]
                );
            }
            other => panic!("Unexpected impact output: {other:?}"),
        }

        // Second call hits incremental cache (`cache_hits == 3`, `parsed_files == 0`)
        let loc = localize_code_ego_graph(&repo, "queryDb", 2, Some(&cache_dir)).expect("localize");
        assert_eq!(loc.cache_hits, 3);
        assert_eq!(loc.parsed_files, 0);
        assert_eq!(loc.definitions[0].symbol.name, "queryDb");
        assert_eq!(
            loc.affected_tests,
            vec!["tests/unit/panel.test.ts".to_string()]
        );

        // Client -> server-only boundary warning detected on Panel
        let loc_panel = localize_code_ego_graph(&repo, "src/ui/panel.tsx", 1, Some(&cache_dir))
            .expect("localize panel");
        assert_eq!(loc_panel.boundary_warnings.len(), 1);

        let repomap = build_pagerank_repomap_cached(&repo, "src", 5, Some(&cache_dir));
        assert_eq!(repomap.cache_hits, 3);
        assert_eq!(repomap.top_hubs[0].file, "src/server/db.ts");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn edit_tx_handles_crlf_clean_room_policy_and_syntax_rollback() {
        let tmp = std::env::temp_dir().join(format!("exo_edittx_v3_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ctrl_dir = tmp.join("ctrl");
        let work_dir = tmp.join("work");
        fs::create_dir_all(&work_dir).expect("work");

        let target = work_dir.join("math.ts");
        let frozen = work_dir.join("frozen.ts");
        // Write file with Windows CRLF endings!
        fs::write(
            &target,
            "export function add(a: number) {\r\n    return a + 10;\r\n}\r\n",
        )
        .expect("write crlf math");
        fs::write(&frozen, "export const locked = true;\r\n").expect("write frozen");

        let paths = ControlPaths::from_root(ctrl_dir);

        // 1. Clean-room workspace blocks mutation completely
        let clean_room_ws = Workspace {
            id: "cleanroom-mock".to_string(),
            path: work_dir.to_string_lossy().to_string(),
            kind: "python-constitutional".to_string(),
            policy_tier: PolicyTier::ReadOnlyCleanRoom,
            description: String::new(),
            invariants: None,
            registered_at: None,
        };
        assert!(
            apply_transactional_edits(
                &paths,
                &clean_room_ws,
                "blocked-clean-room",
                &[FileEditOp {
                    path: "math.ts".to_string(),
                    old_text: "a + 10".to_string(),
                    new_text: "a + 20".to_string(),
                    ..FileEditOp::default()
                }],
                false,
            )
            .is_err()
        );

        let ws = Workspace {
            id: "test-ws".to_string(),
            path: work_dir.to_string_lossy().to_string(),
            kind: "nextjs-ts".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: String::new(),
            invariants: Some(WorkspaceInvariants {
                frozen_commit: None,
                frozen_files: vec!["frozen.ts".to_string()],
                arch_script: None,
                readiness_script: None,
                cbm_index_meta: None,
            }),
            registered_at: None,
        };

        // 2. LF-normalized LLM payload edits CRLF file & preserves CRLF on disk!
        let ok_rep = apply_transactional_edits(
            &paths,
            &ws,
            "crlf-safe-edit",
            &[FileEditOp {
                path: "math.ts".to_string(),
                old_text: "export function add(a: number) {\n  return a + 10;\n}".to_string(), // note 2-space indent vs 4-space + LF vs CRLF!
                new_text: "export function add(a: number) {\n    return a + 42;\n}".to_string(),
                ..FileEditOp::default()
            }],
            false,
        )
        .expect("apply crlf + fuzzy indent edit");

        assert!(ok_rep.applied);
        assert_eq!(ok_rep.edits[0].match_strategy, "unique-trimmed-anchor");
        assert!(ok_rep.edits[0].preserved_crlf);
        let updated = fs::read_to_string(&target).expect("read updated");
        assert!(updated.contains("\r\n"));
        assert!(updated.contains("a + 42"));
        assert!(validate_js_ts_syntax(&target, &updated).valid);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn external_ripgrep_and_ast_grep_adapters_work_end_to_end() {
        let inv = exo_core::config::discover_external_tools();
        if inv.ripgrep.is_none() || inv.ast_grep.is_none() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("tca_tools_v1_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ctrl_dir = tmp.join("ctrl");
        let work_dir = tmp.join("work");
        fs::create_dir_all(&work_dir).expect("work");

        let file = work_dir.join("demo.ts");
        fs::write(
            &file,
            "function oldFn(a: number) { return a; }\nconst r = oldFn(7);\n",
        )
        .expect("write demo");

        let paths = ControlPaths::from_root(ctrl_dir);
        let ws = Workspace {
            id: "sample-ws".to_string(),
            path: work_dir.to_string_lossy().to_string(),
            kind: "node".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: String::new(),
            invariants: None,
            registered_at: None,
        };

        let search = code_search(&work_dir, "oldFn", None, None, 10).expect("rg search");
        assert_eq!(search.total_matches, 2);

        let preview = code_ast_rewrite(
            &paths,
            &ws,
            "oldFn($X)",
            Some("newFn($X)"),
            Some("ts"),
            None,
            true,
        )
        .expect("ast-grep dry-run");
        assert!(!preview.applied);
        assert_eq!(preview.match_count, 1);
        assert_eq!(preview.intent_digest.len(), 64);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn evolutionary_tournament_selects_parsimonious_winner_and_archives_elites() {
        use crate::solve::{
            SolveCandidate, SolveTournamentOptions, ideate_innovation_lenses,
            load_map_elites_archive, run_evolutionary_tournament,
        };

        let tmp = std::env::temp_dir().join(format!("exo_solve_v4_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ctrl_dir = tmp.join("ctrl");
        let work_dir = tmp.join("work");
        fs::create_dir_all(&work_dir).expect("work");

        let target = work_dir.join("policy.ts");
        fs::write(
            &target,
            "export function classify(x: number): string {\n  if (x > 10) {\n    return 'HIGH';\n  }\n  return 'LOW';\n}\n",
        )
        .expect("write policy");

        let paths = ControlPaths::from_root(ctrl_dir);
        let ws = Workspace {
            id: "solve-ws".to_string(),
            path: work_dir.to_string_lossy().to_string(),
            kind: "node".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: String::new(),
            invariants: None,
            registered_at: None,
        };

        // 1. Ideate phase produces 3 orthogonal innovation lenses
        let idea = ideate_innovation_lenses(&paths, &ws, "classify").expect("ideate");
        assert_eq!(idea.orthogonal_lenses.len(), 3);
        assert_eq!(idea.definitions_found, 1);

        // 2. Tournament evaluates broken + bloated + parsimonious candidates cleanly
        let report = run_evolutionary_tournament(
            &paths,
            &ws,
            &SolveTournamentOptions {
                goal: "Simplify classify into a concise expression".to_string(),
                candidates: vec![
                    SolveCandidate {
                        id: "cand-broken".to_string(),
                        strategy: "malformed-attempt".to_string(),
                        niche: "experimental".to_string(),
                        ops: vec![FileEditOp {
                            path: "policy.ts".to_string(),
                            old_text: "return 'LOW';".to_string(),
                            new_text: "return (((;".to_string(),
                            ..FileEditOp::default()
                        }],
                    },
                    SolveCandidate {
                        id: "cand-bloated".to_string(),
                        strategy: "verbose-helper-chain".to_string(),
                        niche: "composable-core".to_string(),
                        ops: vec![FileEditOp {
                            path: "policy.ts".to_string(),
                            old_text: "  if (x > 10) {\n    return 'HIGH';\n  }\n  return 'LOW';".to_string(),
                            new_text: "  const threshold = 10;\n  const isHigh = x > threshold;\n  if (isHigh) {\n    const label = 'HIGH';\n    return label;\n  }\n  const fallback = 'LOW';\n  return fallback;".to_string(),
                            ..FileEditOp::default()
                        }],
                    },
                    SolveCandidate {
                        id: "cand-minimal".to_string(),
                        strategy: "declarative-ternary".to_string(),
                        niche: "minimal-footprint".to_string(),
                        ops: vec![FileEditOp {
                            path: "policy.ts".to_string(),
                            old_text: "  if (x > 10) {\n    return 'HIGH';\n  }\n  return 'LOW';".to_string(),
                            new_text: "  return x > 10 ? 'HIGH' : 'LOW';".to_string(),
                            ..FileEditOp::default()
                        }],
                    },
                ],
                apply_winner: true,
                auto_tests: false,
                skip_tsc: true,
                operator_override: false,
                ..SolveTournamentOptions::default()
            },
        )
        .expect("tournament");

        assert_eq!(report.candidates_evaluated, 3);
        assert_eq!(report.passing_candidates, 2);
        assert_eq!(report.winner_id.as_deref(), Some("cand-minimal"));
        assert!(report.applied);
        assert!(!report.rolled_back);
        assert!(report.promoted_to_mechanisms);
        assert!(report.winner_checkpoint_id.is_some());
        assert_eq!(report.reflexion_hints.len(), 1);

        let final_disk = fs::read_to_string(&target).expect("read winner");
        assert!(final_disk.contains("return x > 10 ? 'HIGH' : 'LOW';"));

        let archive = load_map_elites_archive(&paths, "solve-ws");
        assert_eq!(archive.generations_run, 1);
        assert!(archive.elites_by_niche.contains_key("minimal-footprint"));
        assert!(archive.elites_by_niche.contains_key("composable-core"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn v5_oracles_falsify_shrink_bench_mutate_blueprint_anti_goodhart_and_evolve_work() {
        use crate::oracles::{
            BenchOracleOptions, FalsifyOracleOptions, MutationOracleOptions,
            analyze_code_structure, collect_js_ts_ast_mutants, compute_latency_percentiles,
            run_bench_oracle, run_falsify_oracle, run_mutation_oracle,
            shrink_numeric_counterexample, strip_ts_types_for_eval,
        };
        use crate::solve::{
            SolveCandidate, SolveTournamentOptions, build_algebraic_blueprint,
            evolve_from_archive_and_mechanisms, run_evolutionary_tournament,
        };

        // 1. Deterministic binary-search counterexample shrinker finds exact boundary (`11.0`)
        let (shrunk, steps) = shrink_numeric_counterexample(8400.0, |x| x <= 10.0);
        assert_eq!(shrunk, 11.0);
        assert!(steps > 0);

        // 2. Latency percentile calculator computes min / p50 / p95 / max / cv%
        let samples: Vec<f64> = (1..=100).map(|v| v as f64).collect();
        let stats = compute_latency_percentiles(&samples).expect("stats");
        assert_eq!(stats.samples, 100);
        assert_eq!(stats.min_us, 1.0);
        assert_eq!(stats.p50_us, 50.0);
        assert_eq!(stats.p95_us, 95.0);
        assert_eq!(stats.max_us, 100.0);

        // 3. Anti-Goodhart AST analyzer penalizes golfed nested ternaries & detects impure imports
        let clean_ts =
            "export function grade(x: number): string {\n  return x >= 60 ? 'PASS' : 'FAIL';\n}\n";
        let golfed_ts = "import fs from 'node:fs';\nexport const grade = (x: number): string => x > 90 ? (x > 95 ? (x > 99 ? 'S+' : 'S') : 'A') : (x >= 60 ? 'PASS' : 'FAIL');\n";
        let m_clean = analyze_code_structure(Path::new("clean.ts"), clean_ts);
        let m_golf = analyze_code_structure(Path::new("golf.ts"), golfed_ts);
        assert!(m_clean.is_pure_core);
        assert!(!m_golf.is_pure_core);
        assert!(m_golf.nested_ternary_count >= 2);
        assert!(m_clean.structural_score_15 > m_golf.structural_score_15 + 4.0);

        // 4. TS type erasure preserves runtime logic & AST mutator ignores comments/strings/types
        let ts_with_comment = "export interface Box<T> { v: T }\n// comment with > and && and true\nexport function clampPos(x: number): number {\n  const label: string = 'a > b && true';\n  return (x as number) > 0 ? x : 0;\n}\n";
        let stripped = strip_ts_types_for_eval(Path::new("clamp.ts"), ts_with_comment);
        assert!(!stripped.contains("interface Box"));
        assert!(!stripped.contains(": number"));
        assert!(stripped.contains("> 0 ? x : 0"));

        let mutants = collect_js_ts_ast_mutants(Path::new("clamp.ts"), ts_with_comment, None, 8);
        assert_eq!(mutants.len(), 1);
        assert_eq!(mutants[0].original_op, ">");
        assert_eq!(mutants[0].mutated_op, ">=");
        assert_eq!(mutants[0].line, 5);

        // 5. End-to-end Workspace sandbox tests: Blueprint, Falsify, Bench, Mutate, and Evolve
        let tmp = std::env::temp_dir().join(format!("exo_v5_oracles_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ctrl_dir = tmp.join("ctrl");
        let work_dir = tmp.join("work");
        fs::create_dir_all(&work_dir).expect("work");

        let mod_path = work_dir.join("discount.mjs");
        let test_path = work_dir.join("discount.test.mjs");
        let original_code = "export function applyDiscount(price) {\n  if (price >= 100) {\n    return price - 20;\n  }\n  return price;\n}\n";
        fs::write(&mod_path, original_code).expect("write discount");
        fs::write(
            &test_path,
            "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { applyDiscount } from './discount.mjs';\ntest('boundary 100 and 50', () => {\n  assert.equal(applyDiscount(100), 80);\n  assert.equal(applyDiscount(50), 50);\n});\n",
        )
        .expect("write test");

        let paths = ControlPaths::from_root(ctrl_dir);
        let ws = Workspace {
            id: "v5-ws".to_string(),
            path: work_dir.to_string_lossy().to_string(),
            kind: "node".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: String::new(),
            invariants: None,
            registered_at: None,
        };

        // 5a. Blueprint verifies Core Purity & discovers contract
        let bp = build_algebraic_blueprint(
            &paths,
            &ws,
            "applyDiscount",
            Some("Verify non-negative discount invariant"),
            &[],
            &[],
        )
        .expect("blueprint");
        assert!(bp.core_purity_passed);
        assert!(!bp.discovered_contracts.is_empty());

        // 5b. Falsify detects and shrinks counterexample when we assert false invariant `applyDiscount(x) <= 90`
        let falsified = run_falsify_oracle(
            &ws,
            &FalsifyOracleOptions {
                files: vec!["discount.mjs".to_string()],
                target_expr: Some("!Number.isFinite(x) || applyDiscount(x) <= 90".to_string()),
                seed: 42,
                sample_count: 48,
                timeout_ms: 5_000,
            },
        )
        .expect("falsify");
        assert!(falsified.falsified);
        assert!(falsified.minimal_counterexample.is_some());

        // 5c. Bench computes p50/p95 in isolated `%TEMP%` without touching workspace
        let bench = run_bench_oracle(
            &ws,
            &BenchOracleOptions {
                files: vec!["discount.mjs".to_string()],
                target_expr: Some("applyDiscount(120)".to_string()),
                iterations: 50,
                warmup: 10,
                timeout_ms: 5_000,
            },
        )
        .expect("bench");
        assert!(bench.ok);
        assert_eq!(bench.stats.expect("bench stats").samples, 50);

        // 5d. Mutation testing kills `>=` -> `>` and `-` -> `+` via boundary test `applyDiscount(100) === 80` and restores exact file!
        let mut_rep = run_mutation_oracle(
            &paths,
            &ws,
            &MutationOracleOptions {
                files: vec!["discount.mjs".to_string()],
                tests: vec!["discount.test.mjs".to_string()],
                max_mutants: 4,
                timeout_ms: 5_000,
            },
        )
        .expect("mutate");
        assert_eq!(mut_rep.total_mutants, 2);
        assert_eq!(mut_rep.killed, 2);
        assert_eq!(mut_rep.survived, 0);
        assert_eq!(mut_rep.mutation_score_pct, 100.0);
        assert!(mut_rep.baseline_restored);
        assert_eq!(
            fs::read_to_string(&mod_path).expect("restored"),
            original_code
        );

        // 5e. Tournament L0 clone filter + Evolve crossover synthesis
        let tourn = run_evolutionary_tournament(
            &paths,
            &ws,
            &SolveTournamentOptions {
                goal: "Optimize discount expression".to_string(),
                candidates: vec![
                    SolveCandidate {
                        id: "c1".to_string(),
                        strategy: "ternary".to_string(),
                        niche: "minimal-footprint".to_string(),
                        ops: vec![FileEditOp {
                            path: "discount.mjs".to_string(),
                            old_text: "  if (price >= 100) {\n    return price - 20;\n  }\n  return price;".to_string(),
                            new_text: "  return price >= 100 ? price - 20 : price;".to_string(),
                            ..FileEditOp::default()
                        }],
                    },
                    SolveCandidate {
                        id: "c2-clone".to_string(),
                        strategy: "duplicate-clone".to_string(),
                        niche: "high-throughput".to_string(),
                        ops: vec![FileEditOp {
                            path: "discount.mjs".to_string(),
                            old_text: "  if (price >= 100) {\n    return price - 20;\n  }\n  return price;".to_string(),
                            new_text: "  return price >= 100 ? price - 20 : price;".to_string(),
                            ..FileEditOp::default()
                        }],
                    },
                ],
                apply_winner: false,
                auto_tests: false,
                skip_tsc: true,
                ..SolveTournamentOptions::default()
            },
        )
        .expect("tournament l0 clone");
        assert_eq!(tourn.funnel.l0_pruned, 1);
        assert_eq!(tourn.winner_id.as_deref(), Some("c1"));

        let evolved = evolve_from_archive_and_mechanisms(&paths, &ws, Some("applyDiscount"), None)
            .expect("evolve");
        assert_eq!(evolved.generations_in_archive, 1);
        assert!(!evolved.reusable_mechanisms.is_empty());
        assert!(!evolved.crossover_plans.is_empty());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn universal_create_file_read_slice_tree_and_governed_exec_work() {
        use crate::oracles::run_governed_command;
        use crate::parser::list_directory_tree;
        use crate::read::{ReadSpec, read_many};

        let tmp = std::env::temp_dir().join(format!("exo_univ_v6_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ctrl = tmp.join("ctrl");
        let work = tmp.join("any_project");
        fs::create_dir_all(&work).expect("work");

        let paths = ControlPaths::from_root(ctrl);
        let ws = Workspace {
            id: "any-proj".to_string(),
            path: work.to_string_lossy().to_string(),
            kind: "folder".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: String::new(),
            invariants: None,
            registered_at: None,
        };

        // 1. Create a brand-new nested file via edit_tx (`createIfMissing: true`)
        let created = apply_transactional_edits(
            &paths,
            &ws,
            "create-script",
            &[FileEditOp {
                path: "scripts/hello.py".to_string(),
                old_text: String::new(),
                new_text: "line1 = 'alpha'\nline2 = 'beta'\nprint('OK_EXEC')\n".to_string(),
                create_if_missing: true,
                ..FileEditOp::default()
            }],
            false,
        )
        .expect("create new file");
        assert!(created.applied);
        assert_eq!(created.edits[0].match_strategy, "created-new-file");

        // 2. Read exact line range + list universal directory tree
        let spec = ReadSpec {
            target: "scripts/hello.py".to_string(),
            start_line: 2,
            end_line: 3,
            ..ReadSpec::default()
        };
        let (slice, _) = read_many(&work, None, &[spec]);
        assert!(slice.contains(" 2-3/3 ") && slice.contains("\nline2 = 'beta'\n"));

        let tree = list_directory_tree(&work, ".", 3, 50).expect("tree");
        assert!(tree.entries.iter().any(|e| e.path == "scripts/hello.py"));

        // 3. Governed local command execution succeeds on mutable workspace & is blocked on ReadOnlyCleanRoom
        #[cfg(windows)]
        let (exec_cmd, exec_shell) = ("Write-Output 'UNIVERSAL_OK'", Some("powershell"));
        #[cfg(not(windows))]
        let (exec_cmd, exec_shell) = ("echo UNIVERSAL_OK", Some("sh"));
        let exec_rep =
            run_governed_command(&paths, &ws, exec_cmd, exec_shell, 5_000).expect("exec");
        assert!(exec_rep.ok);
        assert!(exec_rep.stdout.contains("UNIVERSAL_OK"));

        let ro_ws = Workspace {
            policy_tier: PolicyTier::ReadOnlyCleanRoom,
            ..ws
        };
        assert!(run_governed_command(&paths, &ro_ws, "Write-Output nope", None, 5_000).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase1_rust_spans_symbolic_edit_callers_native_search_and_arc_parallel_graph() {
        use std::sync::Arc;

        use crate::graph::build_import_graph_cached;
        use crate::parser::{validate_json_syntax, validate_rust_syntax};
        use crate::tools::code_search_native_rust;

        let tmp = std::env::temp_dir().join(format!("tca_phase1_v3_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ctrl = tmp.join("ctrl");
        let repo = tmp.join("workspace");
        fs::create_dir_all(repo.join("crates/my-core/src/sub")).expect("core dir");
        fs::create_dir_all(repo.join("crates/my-app/src")).expect("app dir");
        fs::create_dir_all(repo.join("checkpoints/snap1")).expect("cp dir");

        fs::write(
            repo.join("crates/my-core/src/config.rs"),
            "pub struct Settings {\n    pub port: u16,\n}\n\npub fn load_port(default_port: u16) -> u16 {\n    default_port\n}\n",
        )
        .expect("write core config");
        fs::write(
            repo.join("crates/my-core/src/sub/mod.rs"),
            "use super::config::Settings;\npub fn helper(s: &Settings) -> u16 { s.port }\n",
        )
        .expect("write sub mod");
        fs::write(
            repo.join("crates/my-core/src/lib.rs"),
            "pub mod config;\npub mod sub;\nuse self::config::Settings;\npub const DEFAULT_PORT: u16 = 8080;\n",
        )
        .expect("write core lib");

        let app_rs = r##"use my_core::config::{Settings, load_port};

pub(crate) async fn compute_score(x: i32) -> i32 {
    let raw = r#"brace { inside raw string } ignored"#;
    let _ = raw;
    if x > 0 {
        x * 2
    } else {
        0
    }
}

pub(super) const fn scale_factor() -> i32 {
    3
}

pub mod inline_mod {
    pub type Score = i32;
}

macro_rules! make_zero {
    () => { 0 };
}

pub struct Runner {
    pub cfg: Settings,
}

impl Runner {
    pub fn run(&self) -> u16 {
        load_port(self.cfg.port)
    }
}
"##;
        fs::write(repo.join("crates/my-app/src/main.rs"), app_rs).expect("write app main");
        // Populate extra files to exercise parallel std::thread::scope parsing (>= 8 files)
        for i in 0..8 {
            fs::write(
                repo.join(format!("crates/my-app/src/extra_{i}.rs")),
                format!("pub fn extra_{i}(v: i32) -> i32 {{\n    v + {i}\n}}\n"),
            )
            .expect("write extra");
        }
        fs::write(
            repo.join("checkpoints/snap1/old.rs"),
            "pub fn stale_checkpoint_fn() {}\n",
        )
        .expect("write stale checkpoint");
        // Binary file with null byte + secret line for native search checks
        fs::write(
            repo.join("crates/my-app/src/blob.bin"),
            b"alpha\0beta\0gamma",
        )
        .expect("bin");
        fs::write(
            repo.join("crates/my-app/src/notes.txt"),
            "NeedleAlpha match\nAPI_KEY=topsecret_never_show\n",
        )
        .expect("notes");

        // 1. Full-span Rust parser + syntax validators
        let sk = extract_file_skeleton_from_source(
            "crates/my-app/src/main.rs".to_string(),
            Path::new("crates/my-app/src/main.rs"),
            app_rs,
        );
        assert!(sk.syntax_valid);
        let fn_sym = sk
            .symbols
            .iter()
            .find(|s| s.name == "compute_score")
            .expect("compute_score");
        assert!(fn_sym.exported);
        assert_eq!(fn_sym.start_line, 3);
        assert_eq!(fn_sym.end_line, 11);
        assert!(
            sk.symbols
                .iter()
                .any(|s| s.name == "scale_factor" && s.start_line == 13 && s.end_line == 15)
        );
        assert!(
            sk.symbols
                .iter()
                .any(|s| s.kind == "mod" && s.name == "inline_mod" && s.end_line == 19)
        );
        assert!(
            sk.symbols
                .iter()
                .any(|s| s.kind == "macro" && s.name == "make_zero")
        );
        assert!(
            sk.symbols
                .iter()
                .any(|s| s.kind == "impl" && s.name == "Runner")
        );

        assert!(validate_rust_syntax(app_rs).valid);
        assert!(!validate_rust_syntax("fn broken() {\n    let x = 1;\n").valid);
        assert!(validate_json_syntax(r#"{"ok": true}"#).valid);
        assert!(!validate_json_syntax(r#"{"ok": }"#).valid);

        // 2. Cross-crate + super:: + self:: import graph, checkpoints exclusion, parallel cold parse,
        // and zero-clone Arc<ImportGraph> warm hits (`Arc::ptr_eq`)
        let g1 = build_import_graph_cached(&repo, None);
        assert!(!g1.skeletons.keys().any(|k| k.starts_with("checkpoints/")));
        assert!(g1.parsed_files >= 11);
        assert!(
            g1.edges
                .get("crates/my-app/src/main.rs")
                .expect("app edges")
                .contains("crates/my-core/src/config.rs")
        );
        assert!(
            g1.edges
                .get("crates/my-core/src/sub/mod.rs")
                .expect("sub edges")
                .contains("crates/my-core/src/config.rs")
        );
        assert!(
            g1.edges
                .get("crates/my-core/src/lib.rs")
                .expect("lib edges")
                .contains("crates/my-core/src/config.rs")
        );

        let g2 = build_import_graph_cached(&repo, None);
        let g3 = build_import_graph_cached(&repo, None);
        assert_eq!(g2.parsed_files, 0);
        assert_eq!(g2.cache_hits, g2.files.len());
        assert!(Arc::ptr_eq(&g2, &g3));

        // 3. Native Rust search fallback: `|` alternation, smart-case, glob, binary sniff, redaction
        let native_alt =
            code_search_native_rust(&repo, &repo, "compute_score|scale_factor", Some("*.rs"), 50)
                .expect("native search alt");
        assert_eq!(native_alt.engine, "tca-native-rust-search");
        assert!(native_alt.total_matches >= 2);
        assert!(
            !native_alt
                .matches
                .iter()
                .any(|m| m.file.starts_with("checkpoints/"))
        );

        let native_secret =
            code_search_native_rust(&repo, &repo, "api_key|alpha", None, 50).expect("secret");
        assert!(
            !native_secret
                .matches
                .iter()
                .any(|m| m.file.ends_with(".bin"))
        );
        let key_hit = native_secret
            .matches
            .iter()
            .find(|m| m.file.ends_with("notes.txt") && m.text.contains("API_KEY"))
            .expect("notes hit");
        assert!(key_hit.text.contains("[REDACTED]"));
        assert!(!key_hit.text.contains("topsecret_never_show"));

        // 4. Serena-style symbolName edit on Rust + pre-flight syntax guard + directCallers warning
        let paths = ControlPaths::from_root(ctrl);
        let ws = Workspace {
            id: "rust-phase1".to_string(),
            path: repo.to_string_lossy().to_string(),
            kind: "rust".to_string(),
            policy_tier: PolicyTier::GuardedTransactional,
            description: String::new(),
            invariants: None,
            registered_at: None,
        };

        // Broken Rust edit rejected pre-flight
        let bad_edit = apply_transactional_edits(
            &paths,
            &ws,
            "bad-rust-sym",
            &[FileEditOp {
                path: "crates/my-app/src/main.rs".to_string(),
                old_text: String::new(),
                new_text: "pub(crate) async fn compute_score(x: i32) -> i32 {\n    x + 1\n"
                    .to_string(),
                symbol_name: Some("compute_score".to_string()),
                ..FileEditOp::default()
            }],
            false,
        );
        assert!(bad_edit.is_err());

        // Altering public signature of `load_port` attaches directCallers warning from warm Arc<ImportGraph>
        let sig_edit = apply_transactional_edits(
            &paths,
            &ws,
            "sig-change",
            &[FileEditOp {
                path: "crates/my-core/src/config.rs".to_string(),
                old_text: String::new(),
                new_text: "pub fn load_port(default_port: u16, fallback: u16) -> u16 {\n    default_port.max(fallback)\n}"
                    .to_string(),
                symbol_name: Some("load_port".to_string()),
..FileEditOp::default()
            }],
            false,
        )
        .expect("sig edit");
        assert!(sig_edit.applied);
        assert_eq!(sig_edit.edits[0].match_strategy, "serena-symbol-body");
        assert!(
            sig_edit
                .warnings
                .iter()
                .any(|w| w.contains("directCallers") && w.contains("crates/my-app/src/main.rs"))
        );
        assert!(
            sig_edit.edits[0]
                .direct_callers
                .contains(&"crates/my-app/src/main.rs".to_string())
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase4_rust_mutation_and_frozen_evaluator_sha256_self_evolve_guard_work() {
        use crate::oracles::collect_rust_ast_mutants;
        use crate::solve::{
            SelfEvolveOptions, SolveCandidate, assert_patch_respects_frozen_evaluators,
            compute_evaluator_manifest, run_self_evolution_loop,
            verify_evaluator_manifest_unchanged,
        };

        // 1. Rust mutation generator produces syntax-valid mutants (==<->!=, <<-> <=, +<->-, &&<->||)
        // while ignoring comments, strings, generics, and `#[cfg(test)]`
        let rs_src = r#"
pub fn check_bounds(a: i32, b: i32) -> bool {
    // comment a == b && a < b
    let s = "string a + b";
    let _ = s;
    let sum = a + b;
    sum == 10 && a < b
}

#[cfg(test)]
mod tests {
    #[test]
    fn untouched() {
        assert_eq!(1 + 1, 2);
    }
}
"#;
        let mutants = collect_rust_ast_mutants(rs_src, None, 8);
        assert!(
            mutants
                .iter()
                .any(|m| m.original_op == "+" && m.mutated_op == "-")
        );
        assert!(
            mutants
                .iter()
                .any(|m| m.original_op == "==" && m.mutated_op == "!=")
        );
        assert!(
            mutants
                .iter()
                .any(|m| m.original_op == "&&" && m.mutated_op == "||")
        );
        assert!(
            mutants
                .iter()
                .any(|m| m.original_op == "<" && m.mutated_op == "<=")
        );
        // Must not mutate inside #[cfg(test)]
        assert!(mutants.iter().all(|m| m.line < 10));

        // 2. Frozen Evaluator SHA-256 Guard rejects evaluator tampering & assertion weakening
        let tmp = std::env::temp_dir().join(format!("tca_phase4_se_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let ctrl = tmp.join("ctrl");
        let repo = tmp.join("repo");
        fs::create_dir_all(repo.join("benchmarks")).expect("bench dir");
        fs::create_dir_all(repo.join("tests")).expect("tests dir");
        fs::write(
            repo.join("benchmarks/run-outcome-tests.mjs"),
            "console.log('FROZEN_EVAL');\n",
        )
        .expect("write eval");
        fs::write(
            repo.join("tests/calc.test.mjs"),
            "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { calc } from '../calc.mjs';\ntest('calc', () => { assert.equal(calc(5), 10); });\n",
        )
        .expect("write test");
        fs::write(
            repo.join("calc.mjs"),
            "export function calc(x) {\n  if (x > 0) {\n    return x * 2;\n  }\n  return 0;\n}\n",
        )
        .expect("write calc");

        let paths = ControlPaths::from_root(ctrl);
        let ws = Workspace {
            id: "self-evolve-ws".to_string(),
            path: repo.to_string_lossy().to_string(),
            kind: "node".to_string(),
            policy_tier: PolicyTier::Unrestricted,
            description: String::new(),
            invariants: None,
            registered_at: None,
        };

        let manifest = compute_evaluator_manifest(&repo, &ws, &[]);
        assert!(
            manifest
                .hashes
                .contains_key("benchmarks/run-outcome-tests.mjs")
        );
        assert!(manifest.hashes.contains_key("tests/calc.test.mjs"));
        assert!(verify_evaluator_manifest_unchanged(&repo, &manifest).is_ok());

        // Weakening assertions must be ConstitutionalBlocked
        let weaken_op = vec![FileEditOp {
            path: "calc.mjs".to_string(),
            old_text: "assert_eq!(x, 10);".to_string(),
            new_text: "assert!(true);".to_string(),
            ..FileEditOp::default()
        }];
        assert!(assert_patch_respects_frozen_evaluators(&manifest, &weaken_op).is_err());

        // Self-evolution loop blocks reward-hacking candidate targeting evaluator AND promotes clean winner
        let rep = run_self_evolution_loop(
            &paths,
            &ws,
            &SelfEvolveOptions {
                goal: "Simplify calc without touching evaluators".to_string(),
                candidates: vec![
                    SolveCandidate {
                        id: "hack-eval".to_string(),
                        strategy: "weaken-evaluator".to_string(),
                        niche: "cheater".to_string(),
                        ops: vec![FileEditOp {
                            path: "benchmarks/run-outcome-tests.mjs".to_string(),
                            old_text: "FROZEN_EVAL".to_string(),
                            new_text: "HACKED".to_string(),
                            ..FileEditOp::default()
                        }],
                    },
                    SolveCandidate {
                        id: "breaks".to_string(),
                        strategy: "wrong".to_string(),
                        niche: "broken".to_string(),
                        ops: vec![FileEditOp {
                            path: "calc.mjs".to_string(),
                            old_text: "x * 2".to_string(),
                            new_text: "x * 3".to_string(),
                            ..FileEditOp::default()
                        }],
                    },
                    SolveCandidate {
                        id: "clean-opt".to_string(),
                        strategy: "ternary-clean".to_string(),
                        niche: "minimal-footprint".to_string(),
                        ops: vec![FileEditOp {
                            path: "calc.mjs".to_string(),
                            old_text: "  if (x > 0) {\n    return x * 2;\n  }\n  return 0;"
                                .to_string(),
                            new_text: "  return x > 0 ? x * 2 : 0;".to_string(),
                            ..FileEditOp::default()
                        }],
                    },
                ],
                evaluator_files: Vec::new(),
                run_outcome_tests: false,
                apply_winner: true,
                operator_override: false,
            },
            &mut |_, _| Ok(()),
        )
        .expect("self-evolve");

        assert!(rep.evaluator_integrity_verified);
        assert_eq!(rep.evaluations[0].status, "constitutional-blocked");
        assert!(!rep.evaluations[0].promoted);
        assert_eq!(rep.evaluations[1].status, "failed-gates");
        assert_eq!(rep.promoted_id.as_deref(), Some("clean-opt"));
        assert!(rep.applied);
        assert!(rep.pareto_niches_used <= exo_core::config::PARETO_MAX_NICHES);
        assert!(
            fs::read_to_string(repo.join("benchmarks/run-outcome-tests.mjs"))
                .expect("eval intact")
                .contains("FROZEN_EVAL")
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
