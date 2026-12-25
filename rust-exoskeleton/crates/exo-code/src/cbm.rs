//! The questions for `codebase-memory-mcp`, answered by the engine when it is not there: from the
//! files as they are now, with the same analysis of `localize` and `impact`.

use std::path::Path;

use exo_core::workspaces::Workspace;
use exo_core::{ExoError, Result};
use serde_json::{Value, json};

use crate::graph::{
    analyze_impact_cached, build_import_graph_cached, build_pagerank_repomap_cached,
    localize_code_ego_graph,
};
use crate::read::{ReadSpec, read_many};
use crate::tools::{CbmQueryReport, code_search};

/// Names under which that program takes what is looked for.
const SUBJECTS: &[&str] = &[
    "qualified_name",
    "function_name",
    "name",
    "symbol",
    "name_pattern",
    "query",
    "pattern",
    "from",
    "start",
    "file_path",
    "file",
];

/// What a question is about: `.*OrderHandler.*`, `shop.src.cart.total` or a Cypher sentence all
/// have one name inside.
fn subject(args: &Value) -> Option<String> {
    let raw = SUBJECTS
        .iter()
        .find_map(|k| args[*k].as_str().map(str::trim).filter(|s| !s.is_empty()))?;
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    // In a sentence, the name is what is between quotes.
    let quoted = ['\'', '"'].iter().find_map(|q| {
        let from = raw.find(*q)? + 1;
        let to = raw[from..].find(*q)? + from;
        Some(&raw[from..to])
    });
    let name = quoted.unwrap_or(raw);
    if name.contains('/') {
        return Some(name.to_string());
    }
    name.split(|c| !is_word(c))
        .rfind(|w| w.len() > 1)
        .map(str::to_string)
}

pub fn answer(
    ws: &Workspace,
    cache: Option<&Path>,
    tool: &str,
    args: Option<&Value>,
    why: &str,
) -> Result<CbmQueryReport> {
    let repo = Path::new(&ws.path);
    let args = args.unwrap_or(&Value::Null);
    let number = |keys: &[&str], or: u64| keys.iter().find_map(|k| args[*k].as_u64()).unwrap_or(or);
    let about = || {
        subject(args).ok_or_else(|| {
            ExoError::InvalidInput(format!(
                "'{tool}' needs args with a name, as in {{\"name\": \"total\"}}"
            ))
        })
    };
    let place = |name: &str, hops: usize| -> Result<Value> {
        let found = localize_code_ego_graph(repo, name, hops, cache)?;
        Ok(found.compact(name))
    };
    let data = match tool {
        "list_projects" => json!({ "projects": [{ "name": ws.id, "root_path": ws.path }] }),
        "get_graph_schema" => json!({
            "nodes": ["File", "Symbol", "Test"],
            "edges": ["IMPORTS", "CALLS", "TESTS"],
            "ask": "search_graph or trace_path with {name}",
        }),
        "index_status" | "check_index_coverage" => {
            let graph = build_import_graph_cached(repo, cache);
            json!({
                "status": "ready",
                "files": graph.files.len(),
                "symbols": graph.skeletons.values().map(|s| s.symbols.len()).sum::<usize>(),
                "imports": graph.edges.values().map(|e| e.len()).sum::<usize>(),
            })
        }
        "get_architecture" => {
            serde_json::to_value(build_pagerank_repomap_cached(repo, "", 20, cache))?
        }
        "search_code" => {
            let pattern = ["pattern", "query"]
                .iter()
                .find_map(|k| args[*k].as_str())
                .ok_or_else(|| ExoError::InvalidInput("'search_code' needs 'pattern'".into()))?;
            let limit = number(&["limit"], 40).min(200) as usize;
            // Text, unless it is said that it is an expression.
            let pattern = match args["regex"].as_bool() {
                Some(true) => pattern.to_string(),
                _ => regex_syntax::escape(pattern),
            };
            serde_json::to_value(code_search(repo, &pattern, None, None, limit)?)?
        }
        "get_code_snippet" => {
            let name = about()?;
            let found = localize_code_ego_graph(repo, &name, 1, cache)?;
            let def = found.definitions.first().ok_or_else(|| {
                ExoError::NotFound(format!("No definition of '{name}' in {}", ws.id))
            })?;
            let spec = ReadSpec {
                target: def.file.clone(),
                start_line: def.symbol.start_line,
                end_line: def.symbol.end_line,
                ..ReadSpec::default()
            };
            json!({ "file": def.file, "code": read_many(repo, None, &[spec]).0 })
        }
        // search_graph, trace_path and query_graph.
        _ => {
            let name = about()?;
            let hops = number(&["depth", "max_depth", "hops"], 2).clamp(1, 3) as usize;
            json!({
                "where": place(&name, hops)?,
                "impact": analyze_impact_cached(repo, &name, cache)?,
            })
        }
    };
    Ok(CbmQueryReport {
        engine: "totalcontrollerai".to_string(),
        workspace: ws.id.clone(),
        tool: tool.to_string(),
        index_freshness: "LIVE_FILES",
        instead: Some(why.to_string()),
        head_sha: None,
        indexed_sha: None,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use exo_core::config::ControlPaths;
    use exo_core::workspaces::resolve_workspace;
    use std::fs;

    #[test]
    fn without_the_program_every_question_still_has_an_answer() {
        let root = std::env::temp_dir().join(format!("tca_cbm_{}", std::process::id()));
        let repo = root.join("shop");
        fs::create_dir_all(repo.join("src")).expect("src");
        fs::create_dir_all(repo.join("tests")).expect("tests");
        let put = |f: &str, t: &str| fs::write(repo.join(f), t).expect("write");
        put(
            "src/cart.ts",
            "export function total(n: number) {\n  return n * 2;\n}\n",
        );
        put(
            "src/pay.ts",
            "import { total } from './cart';\nexport const pay = () => total(1);\n",
        );
        put(
            "tests/cart.test.ts",
            "import { total } from '../src/cart';\ntotal(1);\n",
        );
        let paths = ControlPaths::from_root(root.join("ctrl"));
        let ws = resolve_workspace(&paths, Some(&repo.to_string_lossy())).expect("ws");
        let ask = |tool: &str, args: Value| {
            let out = answer(&ws, None, tool, Some(&args), "not installed").expect(tool);
            assert_eq!(out.instead.as_deref(), Some("not installed"));
            out.data.to_string()
        };
        for tool in [
            "list_projects",
            "index_status",
            "check_index_coverage",
            "get_architecture",
            "get_graph_schema",
        ] {
            assert!(ask(tool, Value::Null).len() > 20, "{tool}");
        }
        for (tool, args) in [
            (
                "search_graph",
                json!({ "name_pattern": ".*total.*", "label": "Function" }),
            ),
            (
                "trace_path",
                json!({ "function_name": "total", "depth": 3 }),
            ),
            (
                "query_graph",
                json!({ "query": "MATCH (a)-[:CALLS]->(f {name: 'total'}) RETURN a.name" }),
            ),
        ] {
            let text = ask(tool, args);
            for file in ["src/cart.ts", "src/pay.ts", "tests/cart.test.ts"] {
                assert!(text.contains(file), "{tool}: {text}");
            }
        }
        assert!(
            ask(
                "get_code_snippet",
                json!({ "qualified_name": "shop.src.cart.total" })
            )
            .contains("n * 2")
        );
        assert!(ask("search_code", json!({ "pattern": "total(1)" })).contains("pay.ts"));
        assert!(answer(&ws, None, "trace_path", None, "x").is_err());
        let _ = fs::remove_dir_all(root);
    }
}
