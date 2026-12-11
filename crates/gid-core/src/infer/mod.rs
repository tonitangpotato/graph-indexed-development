//! Inference modules — automatic graph enrichment via algorithms + optional LLM.
//!
//! - `clustering`: Infomap-based code→component mapping
//! - `labeling`: LLM-powered semantic labeling for components and features
//! - `integration`: Merging infer results into a graph, output formatting
//!
//! The top-level [`run()`] function orchestrates the full pipeline:
//! clustering → labeling → [`InferResult`].

use std::path::PathBuf;

use anyhow::Result;

use crate::graph::Graph;

#[cfg(feature = "infomap")]
pub mod clustering;

#[cfg(feature = "infomap")]
pub mod labeling;

#[cfg(feature = "infomap")]
pub mod integration;

#[cfg(feature = "cli-llm")]
mod llm;
#[cfg(feature = "cli-llm")]
pub use llm::CliLlm;

#[cfg(feature = "infomap")]
pub use clustering::{
    auto_config, auto_config_with_network, auto_name, auto_name_hierarchical,
    add_co_citation_edges, add_dir_colocation_edges, add_symbol_similarity_edges,
    build_network, cluster, map_to_components, relation_weight, run_clustering,
    identify_hubs, exclude_hubs_from_network,
    ClusterConfig, ClusterMetrics, ClusterResult, RawCluster,
    WEIGHT_CALLS, WEIGHT_CO_CITATION, WEIGHT_DEPENDS_ON, WEIGHT_DIR_COLOCATION, WEIGHT_IMPORTS,
    WEIGHT_STRUCTURAL, WEIGHT_SYMBOL_SIMILARITY, WEIGHT_TYPE_REF,
    CO_CITATION_MIN_SHARED,
    SYMBOL_MIN_SHARED_TOKENS, SYMBOL_MIN_JACCARD,
};

#[cfg(feature = "infomap")]
pub use integration::{merge_into_graph, rollback_infer_batch, format_output, InferResult, MergeStats, OutputFormat};

#[cfg(feature = "infomap")]
pub use labeling::{LabelingConfig, LabelingResult, SimpleLlm};

// ── InferLevel ─────────────────────────────────────────────────────────────

/// Inference depth level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[derive(Default)]
pub enum InferLevel {
    /// Only Infomap clustering → component layer.
    Component,
    /// Clustering + LLM → component + feature layers.
    Feature,
    /// Same as Feature (alias for completeness).
    #[default]
    All,
}


// ── InferConfig ────────────────────────────────────────────────────────────

/// Top-level configuration for the infer pipeline.
#[cfg(feature = "infomap")]
#[derive(Debug, Clone)]
pub struct InferConfig {
    /// Clustering configuration.
    pub clustering: ClusterConfig,
    /// Labeling configuration (None means --no-llm).
    pub labeling: Option<LabelingConfig>,
    /// Inference level.
    pub level: InferLevel,
    /// Output format.
    pub format: OutputFormat,
    /// Dry-run mode (don't write to graph).
    pub dry_run: bool,
    /// Source directory (for auto-extract trigger).
    pub source_dir: Option<PathBuf>,
}

#[cfg(feature = "infomap")]
impl Default for InferConfig {
    fn default() -> Self {
        Self {
            clustering: ClusterConfig::default(),
            labeling: Some(LabelingConfig::default()),
            level: InferLevel::All,
            format: OutputFormat::Summary,
            dry_run: false,
            source_dir: None,
        }
    }
}

// ── run() ──────────────────────────────────────────────────────────────────

/// Run the full infer pipeline: clustering → labeling → result.
///
/// Does NOT modify the input graph. Returns [`InferResult`] for the caller to merge.
/// - CLI calls this, then `merge_into_graph()`.
/// - GidHub calls this directly with its own merge strategy.
///
/// # Auto-extract (GOAL-5.5)
/// If the graph has no code nodes AND `config.source_dir` is `Some`, runs
/// `CodeGraph::extract_from_dir()` on a temporary clone. The caller's graph
/// is never mutated.
///
/// # Level behavior (GOAL-4.3)
/// - `Component`: clustering only, LLM skipped entirely.
/// - `Feature` / `All`: clustering + LLM labeling (if `llm` is provided).
///
/// # No-LLM mode (GUARD-3)
/// If `llm` is `None`, labeling is skipped. Component nodes retain their
/// auto-generated names from clustering.
#[cfg(feature = "infomap")]
pub async fn run(
    graph: &Graph,
    config: &InferConfig,
    llm: Option<&dyn SimpleLlm>,
) -> Result<InferResult> {
    // Step 0: Auto-extract if needed (GOAL-5.5)
    // If graph has no code nodes and source_dir is provided, extract into a working copy.
    #[allow(unused_assignments)]
    let auto_extracted: Option<Graph>;
    let effective_graph = if graph.code_nodes().is_empty() {
        if let Some(source_dir) = &config.source_dir {
            use crate::unify::codegraph_to_graph_nodes;

            tracing::info!(
                source_dir = ?source_dir,
                "No code nodes found, auto-extracting"
            );
            let code_graph = crate::unify::extract_code_graph(source_dir);
            let (code_nodes, code_edges) = codegraph_to_graph_nodes(&code_graph, source_dir);

            let mut wg = graph.clone();
            for node in code_nodes {
                wg.add_node(node);
            }
            for edge in code_edges {
                wg.add_edge_dedup(edge);
            }
            auto_extracted = Some(wg);
            auto_extracted.as_ref().unwrap()
        } else {
            return Err(anyhow::anyhow!(
                "No code layer in graph. Run `gid extract` first or pass --source <dir>."
            ));
        }
    } else {
        auto_extracted = None; // keep `auto_extracted` alive for the borrow in the `if` branch
        _ = &auto_extracted;
        graph
    };

    // Step 1: Clustering (always runs)
    let cluster_result = phase_clustering(effective_graph, config)?;

    if cluster_result.nodes.is_empty() {
        return Ok(InferResult::empty("No communities detected"));
    }

    // Step 2: Labeling (conditional on level + LLM availability)
    let labeling_config = config.labeling.clone().unwrap_or_default();
    let labeling_result = match config.level {
        InferLevel::Component => LabelingResult::empty(),
        InferLevel::Feature | InferLevel::All => {
            labeling::label(effective_graph, &cluster_result, llm, labeling_config).await?
        }
    };

    // Step 3: Build InferResult from both phases
    tracing::debug!(
        labels = labeling_result.component_labels.len(),
        features = labeling_result.features.len(),
        feature_edges = labeling_result.feature_edges.len(),
        "Labeling result"
    );
    let result = InferResult::from_phases(&cluster_result, &labeling_result);
    tracing::debug!(
        components = result.component_nodes.len(),
        features = result.feature_nodes.len(),
        edges = result.edges.len(),
        "InferResult"
    );
    Ok(result)
}

/// Phase 1 alone (`gid infer --phase clustering`): auto-tuned clustering.
#[cfg(feature = "infomap")]
pub fn phase_clustering(graph: &Graph, config: &InferConfig) -> Result<ClusterResult> {
    // Auto-tune config if using defaults
    let effective_clustering_config = {
        let file_count = graph
            .nodes
            .iter()
            .filter(|n| {
                n.node_type.as_deref() == Some("file")
                    || (n.node_type.as_deref() == Some("code")
                        && n.node_kind.as_deref() == Some("File"))
            })
            .count();
        // If user specified default min_community_size, auto-tune based on graph properties
        if config.clustering.min_community_size == ClusterConfig::default().min_community_size {
            // Build network early to compute density-aware config
            let (net, _) = clustering::build_network(graph, &config.clustering);
            let mut auto = clustering::auto_config_with_network(file_count, &net);
            // Preserve user-specified overrides that auto_config doesn't know about.
            // auto_config_with_network only sets min_community_size, hierarchical,
            // and teleportation_rate — every other field the user tuned on the CLI
            // would otherwise be silently reset to ClusterConfig::default(). (ISS-068)
            let defaults = ClusterConfig::default();
            if config.clustering.max_cluster_size.is_some() {
                auto.max_cluster_size = config.clustering.max_cluster_size;
            }
            if config.clustering.hierarchical {
                auto.hierarchical = true;
            }
            // Hub-exclusion / teleportation overrides: carry through whenever the
            // user changed them from the default. hub_percentile is the ISS-068
            // distribution-aware lever and must survive auto-tune.
            if config.clustering.hub_percentile.is_some() {
                auto.hub_percentile = config.clustering.hub_percentile;
            }
            if config.clustering.hub_exclusion_threshold != defaults.hub_exclusion_threshold {
                auto.hub_exclusion_threshold = config.clustering.hub_exclusion_threshold;
            }
            if config.clustering.hub_min_degree != defaults.hub_min_degree {
                auto.hub_min_degree = config.clustering.hub_min_degree;
            }
            if config.clustering.teleportation_rate != defaults.teleportation_rate {
                auto.teleportation_rate = config.clustering.teleportation_rate;
            }
            auto
        } else {
            config.clustering.clone()
        }
    };
    clustering::cluster(graph, &effective_clustering_config)
}

/// Phase 2 alone: labeling over a cached clustering.
#[cfg(feature = "infomap")]
pub async fn phase_labeling(graph: &Graph, cluster_result: &ClusterResult, config: &InferConfig, llm: Option<&dyn SimpleLlm>) -> Result<InferResult> {
    let labeling_result = match config.level {
        InferLevel::Component => LabelingResult::empty(),
        InferLevel::Feature | InferLevel::All => {
            labeling::label(graph, cluster_result, llm, config.labeling.clone().unwrap_or_default()).await?
        }
    };
    Ok(InferResult::from_phases(cluster_result, &labeling_result))
}

/// Intermediate results between `--phase` runs (design §3.5): JSON under
/// `<gid_dir>/cache/`, not committed (sidecar, excluded by `gid git-setup`).
/// Each entry records the graph's code-layer fingerprint; a cache from
/// another code layer is refused instead of silently applied.
#[cfg(feature = "infomap")]
pub mod phase_cache {
    use std::path::{Path, PathBuf};
    use anyhow::{bail, Context, Result};
    use serde::{de::DeserializeOwned, Deserialize, Serialize};
    use crate::graph::Graph;

    #[derive(Serialize, Deserialize)]
    struct Entry<T> { code_layer: String, value: T }

    fn path(gid_dir: &Path, name: &str) -> PathBuf { gid_dir.join("cache").join(format!("{name}.json")) }

    /// Count + hash of code node ids: changes when the code layer does.
    pub fn code_layer_key(g: &Graph) -> String {
        use std::hash::{Hash, Hasher};
        let mut ids: Vec<&str> = g.nodes.iter().filter(|n| n.node_type.as_deref() == Some("code")).map(|n| n.id.as_str()).collect();
        ids.sort_unstable();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        ids.hash(&mut h);
        format!("{}:{:016x}", ids.len(), h.finish())
    }

    pub fn write<T: Serialize>(gid_dir: &Path, name: &str, g: &Graph, value: &T) -> Result<PathBuf> {
        let p = path(gid_dir, name);
        std::fs::create_dir_all(p.parent().unwrap())?;
        std::fs::write(&p, serde_json::to_vec(&Entry { code_layer: code_layer_key(g), value })?)?;
        Ok(p)
    }

    pub fn read<T: DeserializeOwned>(gid_dir: &Path, name: &str, g: &Graph, made_by: &str) -> Result<T> {
        let p = path(gid_dir, name);
        let raw = std::fs::read(&p).with_context(|| format!("no cached {name} at {} — run `gid infer --phase {made_by}` first", p.display()))?;
        let e: Entry<T> = serde_json::from_slice(&raw).with_context(|| format!("cached {name} at {} is unreadable", p.display()))?;
        if e.code_layer != code_layer_key(g) {
            bail!("cached {name} was made from a different code layer (the code was re-extracted since) — run `gid infer --phase {made_by}` again");
        }
        Ok(e.value)
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// --phase cache: round-trips, and refuses a cache from another code layer.
    #[cfg(feature = "infomap")]
    #[test]
    fn phase_cache_roundtrip_and_code_layer_guard() {
        let d = tempfile::tempdir().unwrap();
        let mut g = Graph::default();
        let mut n = crate::graph::Node::new("func:a.rs:f", "f");
        n.node_type = Some("code".into());
        g.add_node(n);
        phase_cache::write(d.path(), "x", &g, &vec![1u32, 2, 3]).unwrap();
        let back: Vec<u32> = phase_cache::read(d.path(), "x", &g, "clustering").unwrap();
        assert_eq!(back, vec![1, 2, 3]);
        let mut n2 = crate::graph::Node::new("func:b.rs:g", "g");
        n2.node_type = Some("code".into());
        g.add_node(n2);
        let err = phase_cache::read::<Vec<u32>>(d.path(), "x", &g, "clustering").unwrap_err();
        assert!(err.to_string().contains("different code layer"), "{err}");
        assert!(phase_cache::read::<Vec<u32>>(d.path(), "missing", &g, "clustering").is_err());
    }

    #[test]
    fn test_infer_level_default() {
        assert_eq!(InferLevel::default(), InferLevel::All);
    }

    #[cfg(feature = "infomap")]
    #[test]
    fn test_infer_config_default() {
        let config = InferConfig::default();
        assert_eq!(config.level, InferLevel::All);
        assert!(!config.dry_run);
        assert!(config.source_dir.is_none());
        assert!(config.labeling.is_some());
        assert_eq!(config.format, OutputFormat::Summary);
    }

    #[cfg(feature = "infomap")]
    #[tokio::test]
    async fn test_auto_extract_trigger() {
        use std::path::PathBuf;

        // An empty graph (no code nodes) + a real source_dir should trigger auto-extract.
        // A small fixture, not this crate's own src: extract refines with LSP,
        // and indexing 69k lines is minutes of rust-analyzer for a test about
        // the trigger.
        let tmp = tempfile::tempdir().unwrap();
        let src: PathBuf = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(src.join("lib.rs"), "pub mod a;\npub mod b;\npub fn top() { a::f(); b::g(); }\n").unwrap();
        std::fs::write(src.join("a.rs"), "pub fn f() { crate::b::g(); }\n").unwrap();
        std::fs::write(src.join("b.rs"), "pub fn g() {}\n").unwrap();
        let graph = crate::graph::Graph::new();
        let config = InferConfig {
            source_dir: Some(src.clone()),
            level: InferLevel::Component,
            labeling: None,
            ..InferConfig::default()
        };

        // run() should succeed (auto-extract finds .rs files, clusters them).
        let result = run(&graph, &config, None).await;
        assert!(
            result.is_ok(),
            "run() with empty graph + source_dir should auto-extract: {:?}",
            result.err(),
        );

        let infer_result = result.unwrap();
        // After auto-extract, clustering should find at least some components
        // (or return an empty result if <2 files — both are acceptable, not an error).
        // The key assertion: it did NOT return the "No code layer" error.
        assert!(
            infer_result.component_nodes.is_empty()
                || infer_result.component_nodes.iter().all(|n| n.source.as_deref() == Some("infer")),
            "All component nodes should have source=infer",
        );
    }

    #[cfg(feature = "infomap")]
    #[tokio::test]
    async fn test_auto_extract_no_source() {
        // An empty graph with NO source_dir should error.
        let graph = crate::graph::Graph::new();
        let config = InferConfig {
            source_dir: None,
            ..InferConfig::default()
        };

        let result = run(&graph, &config, None).await;
        assert!(result.is_err(), "run() with empty graph + no source_dir should error");

        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("No code layer"),
            "Error should mention 'No code layer', got: {}",
            err_msg,
        );
    }
}
