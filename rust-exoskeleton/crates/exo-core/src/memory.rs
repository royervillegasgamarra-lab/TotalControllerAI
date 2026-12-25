//! Institutional Episodic Memory + BM25 Search + O(1)-Bounded Knowledge Graph (`memory.rs`).
//!
//! Features:
//! - Backwards-compatible `lessons.json` with BM25 tokenized relevance ranking.
//! - Typed entity-relation knowledge graph (`memory/knowledge-graph.json`) for 1-hop / 2-hop
//!   cross-session recall using `< 18 MB` RAM and zero external databases.
//! - Utility-decay compaction (`utility_score * exp(-age_days / 30.0)`) with near-duplicate
//!   title merging and automatic O(1) bounds (`MAX_GRAPH_ENTITIES = 256`, `MAX_GRAPH_EDGES = 512`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{ControlPaths, MAX_GRAPH_EDGES, MAX_GRAPH_ENTITIES};
use crate::{ExoError, Result, shelf};

fn default_utility_score() -> f64 {
    1.0
}

fn default_now_rfc3339() -> String {
    Utc::now().to_rfc3339()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lesson {
    pub id: String,
    pub scope: String,
    pub category: String,
    pub rule: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default = "default_utility_score")]
    pub utility_score: f64,
    #[serde(default = "default_now_rfc3339")]
    pub last_used_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEntity {
    pub id: String,
    pub kind: String,
    pub summary: String,
    /// The project that it is about. Without it, it is for all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default = "default_utility_score")]
    pub utility_score: f64,
    #[serde(default = "default_now_rfc3339")]
    pub last_used_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEdge {
    pub from: String,
    pub relation: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeGraph {
    pub entities: Vec<GraphEntity>,
    pub edges: Vec<GraphEdge>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphQueryReport {
    pub query: String,
    pub matched_entities: Vec<GraphEntity>,
    pub related_edges: Vec<GraphEdge>,
    pub ranked_lessons: Vec<Lesson>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCompactReport {
    pub lessons_before: usize,
    pub lessons_after: usize,
    pub entities_before: usize,
    pub entities_after: usize,
    pub edges_before: usize,
    pub edges_after: usize,
}

fn graph_file_path(paths: &ControlPaths) -> PathBuf {
    paths.memory_dir.join("knowledge-graph.json")
}

fn default_lessons() -> Vec<Lesson> {
    let now = Utc::now().to_rfc3339();
    vec![
        Lesson {
            id: "ram-admission-budget".to_string(),
            scope: "global".to_string(),
            category: "hardware".to_string(),
            rule: "Keep TotalControllerAI ultra-lightweight (~5-8 MB RSS, Zero-Tokio, O(1) disk, idle LSP TTL cleanup) with zero artificial RAM blocking; serialize heavy builds cleanly under HeavyTaskLock.".to_string(),
            source: "TotalControllerAI Defaults".to_string(),
            updated_at: None,
            utility_score: 5.0,
            last_used_at: now.clone(),
        },
        Lesson {
            id: "screen-triple-layer".to_string(),
            scope: "global".to_string(),
            category: "desktop".to_string(),
            rule: "Prefer Triple-Layer precision: CDP browser (tca_browser) or UIA/AT-SPI2 patterns first, then Native OCR click-text/wait-text, batching multi-step flows with sequence.".to_string(),
            source: "UFO2 + Skydive Pattern".to_string(),
            updated_at: None,
            utility_score: 4.5,
            last_used_at: now.clone(),
        },
        Lesson {
            id: "serena-symbolic-edit".to_string(),
            scope: "global".to_string(),
            category: "coding".to_string(),
            rule: "Use tca_code_lsp and tca_code_edit_tx(symbolName=...) for compiler-grade symbolic navigation and atomic body replacement before reading entire files.".to_string(),
            source: "Serena MCP Pattern".to_string(),
            updated_at: None,
            utility_score: 4.5,
            last_used_at: now.clone(),
        },
        Lesson {
            id: "marble-3d-sculpt-loop".to_string(),
            scope: "global".to_string(),
            category: "3d-modeling".to_string(),
            rule: "Use tca_3d_studio in 4 progressive stages (blockout -> sculpt -> detail -> polish), preferring mode='live' (<150ms) when Blender is open and referenceImage Silhouette IoU before exporting.".to_string(),
            source: "3D Studio Protocol".to_string(),
            updated_at: None,
            utility_score: 4.0,
            last_used_at: now,
        },
    ]
}

fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() >= 2)
        .collect()
}

fn normalized_title_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Computes time-decayed utility score: `utility_score * exp(-age_days / 30.0)`.
pub fn decayed_utility_score(utility_score: f64, last_used_at: &str, now: DateTime<Utc>) -> f64 {
    let age_days = DateTime::parse_from_rfc3339(last_used_at)
        .map(|dt| {
            let secs = now
                .signed_duration_since(dt.with_timezone(&Utc))
                .num_seconds();
            (secs.max(0) as f64) / 86_400.0
        })
        .unwrap_or(0.0);
    utility_score.max(0.01) * (-age_days / 30.0).exp()
}

fn bm25_rank<T, F>(items: &[T], query: &str, text_fn: F) -> Vec<(usize, f64)>
where
    F: Fn(&T) -> String,
{
    let q_tokens: Vec<String> = tokenize(query);
    if q_tokens.is_empty() || items.is_empty() {
        return Vec::new();
    }
    let docs: Vec<Vec<String>> = items.iter().map(|it| tokenize(&text_fn(it))).collect();
    let n = docs.len() as f64;
    let avgdl = (docs.iter().map(Vec::len).sum::<usize>() as f64 / n).max(1.0);

    let mut df: HashMap<&str, usize> = HashMap::new();
    for qt in &q_tokens {
        let count = docs
            .iter()
            .filter(|d| d.iter().any(|tok| tok == qt || tok.contains(qt.as_str())))
            .count();
        df.insert(qt.as_str(), count);
    }

    let k1 = 1.5;
    let b = 0.75;
    let mut scored: Vec<(usize, f64)> = Vec::new();
    for (idx, doc) in docs.iter().enumerate() {
        let dl = doc.len() as f64;
        let mut score = 0.0;
        for qt in &q_tokens {
            let tf = doc
                .iter()
                .filter(|tok| *tok == qt || tok.contains(qt.as_str()))
                .count() as f64;
            if tf <= 0.0 {
                continue;
            }
            let df_val = *df.get(qt.as_str()).unwrap_or(&0) as f64;
            let idf = ((n - df_val + 0.5) / (df_val + 0.5) + 1.0).ln();
            score += idf * ((tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * dl / avgdl)));
        }
        if score > 0.0 {
            scored.push((idx, score));
        }
    }
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored
}

fn load_store(paths: &ControlPaths) -> Result<Vec<Lesson>> {
    fs::create_dir_all(&paths.memory_dir)?;
    if !paths.lessons_file.exists() {
        let defaults = default_lessons();
        save_store(paths, &defaults)?;
        return Ok(defaults);
    }
    Ok(shelf::read(&paths.lessons_file)?.unwrap_or_else(default_lessons))
}

fn save_store(paths: &ControlPaths, items: &[Lesson]) -> Result<()> {
    shelf::write(&paths.lessons_file, items)
}

pub fn load_graph(paths: &ControlPaths) -> Result<KnowledgeGraph> {
    Ok(shelf::read(&graph_file_path(paths))?.unwrap_or_default())
}

fn save_graph(paths: &ControlPaths, graph: &KnowledgeGraph) -> Result<()> {
    shelf::write(&graph_file_path(paths), graph)
}

pub fn list_lessons(paths: &ControlPaths, scope: Option<&str>) -> Result<Vec<Lesson>> {
    let all = load_store(paths)?;
    let Some(filter) = scope.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(all);
    };
    Ok(all
        .into_iter()
        .filter(|l| l.scope.eq_ignore_ascii_case(filter) || l.scope.eq_ignore_ascii_case("global"))
        .collect())
}

/// BM25-ranked semantic/lexical lesson retrieval (falls back to substring match for 1-char queries).
/// With `scope`, those of that project and the ones for all.
pub fn search_lessons(
    paths: &ControlPaths,
    scope: Option<&str>,
    query: &str,
) -> Result<Vec<Lesson>> {
    let q = query.trim();
    let all = list_lessons(paths, scope)?;
    if q.is_empty() {
        return Ok(all);
    }
    let ranked = bm25_rank(&all, q, |l| {
        format!(
            "{} {} {} {} {}",
            l.id, l.scope, l.category, l.rule, l.source
        )
    });
    if !ranked.is_empty() {
        return Ok(ranked.into_iter().map(|(i, _)| all[i].clone()).collect());
    }
    let ql = q.to_ascii_lowercase();
    Ok(all
        .into_iter()
        .filter(|l| {
            l.id.to_ascii_lowercase().contains(&ql)
                || l.scope.to_ascii_lowercase().contains(&ql)
                || l.category.to_ascii_lowercase().contains(&ql)
                || l.rule.to_ascii_lowercase().contains(&ql)
                || l.source.to_ascii_lowercase().contains(&ql)
        })
        .collect())
}

pub fn add_lesson(
    paths: &ControlPaths,
    id: &str,
    scope: &str,
    category: &str,
    rule: &str,
    source: &str,
) -> Result<Lesson> {
    let id_c = id.trim();
    let rule_c = rule.trim();
    if id_c.is_empty() || rule_c.is_empty() {
        return Err(ExoError::InvalidInput(
            "add_lesson requires non-empty id and rule".to_string(),
        ));
    }
    let _own = shelf::hold(&paths.memory_dir)?;
    let mut all = load_store(paths)?;
    let prior_utility = all
        .iter()
        .find(|l| l.id.eq_ignore_ascii_case(id_c))
        .map(|l| l.utility_score)
        .unwrap_or(1.0);
    all.retain(|l| !l.id.eq_ignore_ascii_case(id_c));
    let now = Utc::now().to_rfc3339();
    let entry = Lesson {
        id: id_c.to_string(),
        scope: if scope.trim().is_empty() {
            "global".to_string()
        } else {
            scope.trim().to_string()
        },
        category: if category.trim().is_empty() {
            "lesson".to_string()
        } else {
            category.trim().to_string()
        },
        rule: rule_c.to_string(),
        source: if source.trim().is_empty() {
            "session".to_string()
        } else {
            source.trim().to_string()
        },
        updated_at: Some(now.clone()),
        utility_score: (prior_utility + 0.5).min(100.0),
        last_used_at: now,
    };
    all.push(entry.clone());
    save_store(paths, &all)?;
    Ok(entry)
}

/// What a project may see: its own and what is for all. Without `asks`, everything.
pub fn is_for(project: Option<&str>, asks: Option<&str>) -> bool {
    match (project, asks) {
        (Some(own), Some(asks)) => own.eq_ignore_ascii_case(asks),
        _ => true,
    }
}

fn same_owner(a: Option<&str>, b: Option<&str>) -> bool {
    a.map(str::to_ascii_lowercase) == b.map(str::to_ascii_lowercase)
}

/// Upserts an entity and optional directed relation edge in the local LightRAG-style Knowledge Graph.
/// Automatically triggers utility-decay `compact_memory` whenever `entities > MAX_GRAPH_ENTITIES`
/// or `edges > MAX_GRAPH_EDGES` to maintain strict O(1) disk & RAM bounds.
/// The same name in two projects is two entities.
pub fn upsert_graph_knowledge(
    paths: &ControlPaths,
    project: Option<&str>,
    entity_id: &str,
    kind: &str,
    summary: &str,
    tags: &[String],
    relation: Option<(&str, &str, Option<&str>)>,
) -> Result<KnowledgeGraph> {
    let id_c = entity_id.trim();
    if id_c.is_empty() {
        return Err(ExoError::InvalidInput(
            "graph-upsert requires a non-empty entity id".to_string(),
        ));
    }
    let _own = shelf::hold(&paths.memory_dir)?;
    let mut graph = load_graph(paths)?;
    let now = Utc::now().to_rfc3339();
    let prior_utility = graph
        .entities
        .iter()
        .find(|e| e.id.eq_ignore_ascii_case(id_c) && same_owner(e.project.as_deref(), project))
        .map(|e| e.utility_score)
        .unwrap_or(1.0);
    graph.entities.retain(|e| {
        !(e.id.eq_ignore_ascii_case(id_c) && same_owner(e.project.as_deref(), project))
    });
    graph.entities.push(GraphEntity {
        id: id_c.to_string(),
        kind: if kind.trim().is_empty() {
            "concept".to_string()
        } else {
            kind.trim().to_string()
        },
        summary: summary.trim().to_string(),
        project: project.map(str::to_string),
        tags: tags.to_vec(),
        updated_at: Some(now.clone()),
        utility_score: (prior_utility + 0.5).min(100.0),
        last_used_at: now.clone(),
    });

    if let Some((rel, to, note)) = relation {
        let rel_c = rel.trim();
        let to_c = to.trim();
        if !rel_c.is_empty() && !to_c.is_empty() {
            graph.edges.retain(|e| {
                !(e.from.eq_ignore_ascii_case(id_c)
                    && e.relation.eq_ignore_ascii_case(rel_c)
                    && e.to.eq_ignore_ascii_case(to_c)
                    && same_owner(e.project.as_deref(), project))
            });
            graph.edges.push(GraphEdge {
                from: id_c.to_string(),
                relation: rel_c.to_string(),
                to: to_c.to_string(),
                project: project.map(str::to_string),
                note: note.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
                updated_at: Some(now),
            });
        }
    }

    save_graph(paths, &graph)?;

    if graph.entities.len() > MAX_GRAPH_ENTITIES || graph.edges.len() > MAX_GRAPH_EDGES {
        let _ = compact_held(paths, MAX_GRAPH_ENTITIES);
        return load_graph(paths);
    }

    Ok(graph)
}

/// Performs dual-level LightRAG-style retrieval: BM25 over entities + 1-hop connected edges + BM25 lessons.
/// With `asks`, only what that project may see; `scope` is how its lessons call it.
pub fn query_knowledge_graph(
    paths: &ControlPaths,
    asks: Option<(&str, &str)>,
    query: &str,
    limit: usize,
) -> Result<GraphQueryReport> {
    let q = query.trim();
    let cap = limit.clamp(1, 30);
    let mut graph = load_graph(paths)?;
    let project = asks.map(|(project, _)| project);
    graph
        .entities
        .retain(|e| is_for(e.project.as_deref(), project));
    graph
        .edges
        .retain(|e| is_for(e.project.as_deref(), project));

    let ranked_ent = bm25_rank(&graph.entities, q, |e| {
        format!("{} {} {} {}", e.id, e.kind, e.summary, e.tags.join(" "))
    });
    let matched_entities: Vec<GraphEntity> = ranked_ent
        .into_iter()
        .take(cap)
        .map(|(i, _)| graph.entities[i].clone())
        .collect();

    let mut active_ids: HashSet<String> = matched_entities
        .iter()
        .map(|e| e.id.to_ascii_lowercase())
        .collect();
    if !q.is_empty() {
        active_ids.insert(q.to_ascii_lowercase());
    }

    let related_edges: Vec<GraphEdge> = graph
        .edges
        .into_iter()
        .filter(|edge| {
            active_ids.contains(&edge.from.to_ascii_lowercase())
                || active_ids.contains(&edge.to.to_ascii_lowercase())
                || (!q.is_empty()
                    && edge
                        .relation
                        .to_ascii_lowercase()
                        .contains(&q.to_ascii_lowercase()))
        })
        .take(cap * 2)
        .collect();

    let ranked_lessons: Vec<Lesson> = search_lessons(paths, asks.map(|(_, scope)| scope), q)?
        .into_iter()
        .take(cap)
        .collect();

    Ok(GraphQueryReport {
        query: q.to_string(),
        matched_entities,
        related_edges,
        ranked_lessons,
    })
}

/// Utility-decay memory compaction:
/// - Ranks lessons and entities by `utility_score * exp(-age_days / 30.0)`.
/// - Merges near-duplicate titles (case/punctuation-insensitive normalized key), preserving max utility
///   and unioning tags.
/// - Evicts the lowest tail strictly within `max_entities <= MAX_GRAPH_ENTITIES` and `MAX_GRAPH_EDGES`.
pub fn compact_memory(paths: &ControlPaths, max_items: usize) -> Result<MemoryCompactReport> {
    let _own = shelf::hold(&paths.memory_dir)?;
    compact_held(paths, max_items)
}

fn compact_held(paths: &ControlPaths, max_items: usize) -> Result<MemoryCompactReport> {
    let now = Utc::now();
    let entity_cap = max_items.clamp(10, MAX_GRAPH_ENTITIES);
    let edge_cap = (entity_cap * 2).min(MAX_GRAPH_EDGES);
    let lesson_cap = max_items.clamp(10, MAX_GRAPH_ENTITIES);

    // 1. Compact & rank lessons by decayed utility
    let lessons = load_store(paths)?;
    let lessons_before = lessons.len();
    let mut merged_lessons: HashMap<String, Lesson> = HashMap::new();
    for l in lessons {
        let key = normalized_title_key(&l.id);
        let dedup_key = if key.is_empty() {
            l.id.to_ascii_lowercase()
        } else {
            key
        };
        // The same title in two projects is two rules.
        let dedup_key = format!("{}|{dedup_key}", l.scope.to_ascii_lowercase());
        match merged_lessons.get_mut(&dedup_key) {
            Some(existing) => {
                existing.utility_score = existing.utility_score.max(l.utility_score) + 0.25;
                if l.last_used_at > existing.last_used_at {
                    existing.last_used_at = l.last_used_at;
                    existing.rule = l.rule;
                    existing.updated_at = l.updated_at;
                }
            }
            None => {
                merged_lessons.insert(dedup_key, l);
            }
        }
    }
    let mut clean_l: Vec<Lesson> = merged_lessons.into_values().collect();
    clean_l.sort_by(|a, b| {
        let sa = decayed_utility_score(a.utility_score, &a.last_used_at, now);
        let sb = decayed_utility_score(b.utility_score, &b.last_used_at, now);
        sb.total_cmp(&sa)
            .then_with(|| b.last_used_at.cmp(&a.last_used_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    clean_l.truncate(lesson_cap);
    let lessons_after = clean_l.len();
    save_store(paths, &clean_l)?;

    // 2. Compact & merge near-duplicate graph entities, ranking by decayed utility
    let graph = load_graph(paths)?;
    let entities_before = graph.entities.len();
    let edges_before = graph.edges.len();

    let mut merged_entities: HashMap<String, GraphEntity> = HashMap::new();
    for e in graph.entities {
        let key = normalized_title_key(&e.id);
        let dedup_key = if key.is_empty() {
            e.id.to_ascii_lowercase()
        } else {
            key
        };
        let owner = e.project.as_deref().unwrap_or("").to_ascii_lowercase();
        let dedup_key = format!("{owner}|{dedup_key}");
        match merged_entities.get_mut(&dedup_key) {
            Some(existing) => {
                existing.utility_score = (existing.utility_score + e.utility_score).min(100.0);
                for tag in e.tags {
                    if !existing.tags.iter().any(|t| t.eq_ignore_ascii_case(&tag)) {
                        existing.tags.push(tag);
                    }
                }
                if e.last_used_at > existing.last_used_at {
                    existing.last_used_at = e.last_used_at;
                    if !e.summary.is_empty() {
                        existing.summary = e.summary;
                    }
                    existing.updated_at = e.updated_at;
                }
            }
            None => {
                merged_entities.insert(dedup_key, e);
            }
        }
    }

    let mut clean_e: Vec<GraphEntity> = merged_entities.into_values().collect();
    clean_e.sort_by(|a, b| {
        let sa = decayed_utility_score(a.utility_score, &a.last_used_at, now);
        let sb = decayed_utility_score(b.utility_score, &b.last_used_at, now);
        sb.total_cmp(&sa)
            .then_with(|| b.last_used_at.cmp(&a.last_used_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    clean_e.truncate(entity_cap);

    let entity_scores: HashMap<String, f64> = clean_e
        .iter()
        .map(|e| {
            (
                e.id.to_ascii_lowercase(),
                decayed_utility_score(e.utility_score, &e.last_used_at, now),
            )
        })
        .collect();

    // Deduplicate edges and rank by endpoint decayed utility + recency
    let mut seen_ed: HashMap<String, GraphEdge> = HashMap::new();
    for ed in graph.edges {
        let k = format!(
            "{}|{}:{}:{}",
            ed.project.as_deref().unwrap_or("").to_ascii_lowercase(),
            ed.from.to_ascii_lowercase(),
            ed.relation.to_ascii_lowercase(),
            ed.to.to_ascii_lowercase()
        );
        seen_ed.insert(k, ed);
    }
    let mut clean_ed: Vec<GraphEdge> = seen_ed.into_values().collect();
    clean_ed.sort_by(|a, b| {
        let sa = entity_scores
            .get(&a.from.to_ascii_lowercase())
            .copied()
            .unwrap_or(0.0)
            + entity_scores
                .get(&a.to.to_ascii_lowercase())
                .copied()
                .unwrap_or(0.0);
        let sb = entity_scores
            .get(&b.from.to_ascii_lowercase())
            .copied()
            .unwrap_or(0.0)
            + entity_scores
                .get(&b.to.to_ascii_lowercase())
                .copied()
                .unwrap_or(0.0);
        sb.total_cmp(&sa)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
    clean_ed.truncate(edge_cap);

    let entities_after = clean_e.len();
    let edges_after = clean_ed.len();
    save_graph(
        paths,
        &KnowledgeGraph {
            entities: clean_e,
            edges: clean_ed,
        },
    )?;

    Ok(MemoryCompactReport {
        lessons_before,
        lessons_after,
        entities_before,
        entities_after,
        edges_before,
        edges_after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_sees_its_own_memory_and_the_common_one() {
        let root = std::env::temp_dir().join(format!("tca_mem_ws_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = ControlPaths::from_root(root.clone());
        for (project, said) in [
            (Some("c:/a"), "alpha way"),
            (Some("c:/b"), "beta way"),
            (None, "common way"),
        ] {
            let edge = Some(("recovered_by", said, None));
            upsert_graph_knowledge(&paths, project, "fail:build", "recovery", said, &[], edge)
                .expect("upsert");
        }
        for scope in ["a", "b", "global"] {
            add_lesson(
                &paths,
                &format!("rule-{scope}"),
                scope,
                "lesson",
                "one way to build",
                "t",
            )
            .expect("lesson");
        }
        let see = |asks| {
            let found = query_knowledge_graph(&paths, asks, "way", 30).expect("query");
            let mut said: Vec<String> = found
                .matched_entities
                .into_iter()
                .map(|e| e.summary)
                .collect();
            said.extend(found.related_edges.into_iter().map(|e| e.to));
            said.extend(found.ranked_lessons.into_iter().map(|l| l.id));
            said.join(" ")
        };
        for step in ["written", "compacted"] {
            let a = see(Some(("C:/A", "a")));
            assert!(
                a.contains("alpha") && a.contains("common") && a.contains("rule-a"),
                "{step} {a}"
            );
            assert!(!a.contains("beta") && !a.contains("rule-b"), "{step} {a}");
            let all = see(None);
            assert!(
                all.contains("alpha") && all.contains("beta"),
                "{step} {all}"
            );
            compact_memory(&paths, 100).expect("compact");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn memory_bm25_and_knowledge_graph_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("tca_mem_v2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let paths = ControlPaths::from_root(tmp.clone());

        let added = add_lesson(
            &paths,
            "rust-gnu-linker",
            "engine",
            "build",
            "Use pure Rust crates for zero-dependency native builds",
            "phase0",
        )
        .expect("add");
        assert_eq!(added.id, "rust-gnu-linker");
        assert!(added.utility_score >= 1.0);
        assert!(!added.last_used_at.is_empty());

        let found = search_lessons(&paths, None, "zero-dependency native").expect("bm25 search");
        assert_eq!(found[0].id, "rust-gnu-linker");

        upsert_graph_knowledge(
            &paths,
            None,
            "blender-glb-export",
            "bug",
            "Windows UNC verbatim prefix broke glTF exporter",
            &["blender".to_string(), "windows".to_string()],
            Some(("fixed_by", "strip_win_verbatim", Some("studio3d.rs"))),
        )
        .expect("graph upsert");

        let q =
            query_knowledge_graph(&paths, None, "blender gltf windows", 10).expect("graph query");
        assert!(!q.matched_entities.is_empty());
        assert_eq!(q.related_edges.len(), 1);
        assert_eq!(q.related_edges[0].to, "strip_win_verbatim");

        let cmp = compact_memory(&paths, 50).expect("compact");
        assert!(cmp.entities_after >= 1);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn memory_auto_compacts_at_max_graph_bounds_and_merges_near_duplicates() {
        let tmp = std::env::temp_dir().join(format!("tca_mem_o1_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let paths = ControlPaths::from_root(tmp.clone());

        // Seed 265 entities directly + 1 extra via upsert to trigger automatic compaction
        let old_ts = "2020-01-01T00:00:00Z".to_string();
        let fresh_ts = Utc::now().to_rfc3339();
        let mut entities = Vec::new();
        let mut edges = Vec::new();
        for i in 0..265 {
            entities.push(GraphEntity {
                project: None,
                id: format!("node_{i}"),
                kind: "concept".to_string(),
                summary: format!("Item {i}"),
                tags: Vec::new(),
                updated_at: Some(old_ts.clone()),
                utility_score: 0.5,
                last_used_at: old_ts.clone(),
            });
            edges.push(GraphEdge {
                project: None,
                from: format!("node_{i}"),
                relation: "links".to_string(),
                to: format!("node_{}", (i + 1) % 265),
                note: None,
                updated_at: Some(old_ts.clone()),
            });
            edges.push(GraphEdge {
                project: None,
                from: format!("node_{i}"),
                relation: "ref".to_string(),
                to: format!("node_{}", (i + 2) % 265),
                note: None,
                updated_at: Some(old_ts.clone()),
            });
        }
        // Add near-duplicate pair with high utility
        entities.push(GraphEntity {
            project: None,
            id: "Hot-Anchor".to_string(),
            kind: "rule".to_string(),
            summary: "High utility anchor".to_string(),
            tags: vec!["tagA".to_string()],
            updated_at: Some(fresh_ts.clone()),
            utility_score: 9.0,
            last_used_at: fresh_ts.clone(),
        });
        entities.push(GraphEntity {
            project: None,
            id: "hot_anchor".to_string(),
            kind: "rule".to_string(),
            summary: "High utility anchor updated".to_string(),
            tags: vec!["tagB".to_string()],
            updated_at: Some(fresh_ts.clone()),
            utility_score: 5.0,
            last_used_at: fresh_ts,
        });
        save_graph(&paths, &KnowledgeGraph { entities, edges }).expect("seed");

        let after = upsert_graph_knowledge(
            &paths,
            None,
            "newest-trigger",
            "event",
            "Triggers auto-compaction",
            &[],
            None,
        )
        .expect("upsert trigger");

        assert!(after.entities.len() <= MAX_GRAPH_ENTITIES);
        assert!(after.edges.len() <= MAX_GRAPH_EDGES);
        // High-utility near-duplicate merged into 1 entity with both tags
        let merged: Vec<_> = after
            .entities
            .iter()
            .filter(|e| normalized_title_key(&e.id) == "hotanchor")
            .collect();
        assert_eq!(merged.len(), 1);
        assert!(merged[0].tags.len() == 2);

        let _ = fs::remove_dir_all(&tmp);
    }
}
