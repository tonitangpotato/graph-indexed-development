//! Unified graph building and LSP refinement.
//!
//! Combines code nodes with task structure for planning, and refines
//! call edges using LSP servers for compiler-level precision.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::types::*;
use super::lang::{find_call_position, find_project_root};
use crate::lsp_client::LspLocation;
use crate::lsp_daemon;

/// Unified LSP provider: either a direct LspClient or a DaemonLspClient.
/// Both support the same operations but with different lifecycles.
enum LspProvider {
    Direct(crate::lsp_client::LspClient),
    Daemon(lsp_daemon::DaemonLspClient),
}

/// What refinement needs from a language server. Implemented by the real
/// providers and by [`crate::lsp_client::ScriptedDefinitions`] for tests.
pub trait DefinitionSource {
    fn open_file(&mut self, rel_path: &str, content: &str, language_id: &str) -> anyhow::Result<()>;
    fn get_definition(&mut self, rel_path: &str, line: u32, character: u32) -> anyhow::Result<Option<LspLocation>>;
    fn get_references(&mut self, rel_path: &str, line: u32, character: u32, include_declaration: bool) -> anyhow::Result<Vec<LspLocation>>;
    fn get_implementations(&mut self, rel_path: &str, line: u32, character: u32) -> anyhow::Result<Vec<LspLocation>>;
    /// Called once all files are opened, before the first query.
    fn after_open(&mut self) {}
}

impl DefinitionSource for LspProvider {
    fn open_file(&mut self, rel_path: &str, content: &str, language_id: &str) -> anyhow::Result<()> {
        LspProvider::open_file(self, rel_path, content, language_id)
    }
    fn get_definition(&mut self, rel_path: &str, line: u32, character: u32) -> anyhow::Result<Option<LspLocation>> {
        LspProvider::get_definition(self, rel_path, line, character)
    }
    fn get_references(&mut self, rel_path: &str, line: u32, character: u32, include_declaration: bool) -> anyhow::Result<Vec<LspLocation>> {
        LspProvider::get_references(self, rel_path, line, character, include_declaration)
    }
    fn get_implementations(&mut self, rel_path: &str, line: u32, character: u32) -> anyhow::Result<Vec<LspLocation>> {
        LspProvider::get_implementations(self, rel_path, line, character)
    }
    /// Wait for the server to finish indexing. Direct clients need time;
    /// daemon clients are already ready.
    fn after_open(&mut self) {
        let wait_start = std::time::Instant::now();
        if let Err(e) = self.wait_until_ready() {
            tracing::warn!("[LSP] wait_until_ready: {e}");
        }
        tracing::debug!(
            "[LSP] ready after {:.1}s, progress tokens: {}",
            wait_start.elapsed().as_secs_f64(),
            self.progress_token_summary()
        );
    }
}

impl DefinitionSource for crate::lsp_client::ScriptedDefinitions {
    fn open_file(&mut self, _: &str, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn get_definition(&mut self, rel_path: &str, line: u32, character: u32) -> anyhow::Result<Option<LspLocation>> {
        Ok((self.definitions)(rel_path, line, character))
    }
    fn get_references(&mut self, _: &str, _: u32, _: u32, _: bool) -> anyhow::Result<Vec<LspLocation>> {
        Ok(Vec::new())
    }
    fn get_implementations(&mut self, _: &str, _: u32, _: u32) -> anyhow::Result<Vec<LspLocation>> {
        Ok(Vec::new())
    }
}

impl LspProvider {
    fn open_file(&mut self, rel_path: &str, content: &str, language_id: &str) -> anyhow::Result<()> {
        match self {
            Self::Direct(c) => c.open_file(rel_path, content, language_id),
            Self::Daemon(c) => c.open_file(rel_path, content),
        }
    }

    fn get_definition(&mut self, rel_path: &str, line: u32, character: u32) -> anyhow::Result<Option<LspLocation>> {
        match self {
            Self::Direct(c) => c.get_definition(rel_path, line, character),
            Self::Daemon(c) => c.get_definition(rel_path, line, character),
        }
    }

    fn get_references(&mut self, rel_path: &str, line: u32, character: u32, include_declaration: bool) -> anyhow::Result<Vec<LspLocation>> {
        match self {
            Self::Direct(c) => c.get_references(rel_path, line, character, include_declaration),
            Self::Daemon(c) => c.get_references(rel_path, line, character, include_declaration),
        }
    }

    fn get_implementations(&mut self, rel_path: &str, line: u32, character: u32) -> anyhow::Result<Vec<LspLocation>> {
        match self {
            Self::Direct(c) => c.get_implementations(rel_path, line, character),
            Self::Daemon(c) => c.get_implementations(rel_path, line, character),
        }
    }

    fn wait_until_ready(&mut self) -> anyhow::Result<()> {
        match self {
            Self::Direct(c) => c.wait_until_ready(std::time::Duration::from_secs(600)),
            Self::Daemon(_) => Ok(()), // Daemon handles readiness internally
        }
    }

    fn shutdown(self) -> anyhow::Result<()> {
        match self {
            Self::Direct(c) => c.shutdown(),
            Self::Daemon(_) => Ok(()), // Don't shut down daemon - it persists
        }
    }

    fn progress_token_summary(&self) -> String {
        match self {
            Self::Direct(c) => c.progress_token_summary(),
            Self::Daemon(_) => "daemon-managed".to_string(),
        }
    }
}

impl CodeGraph {
    /// Build a unified graph combining code nodes with task structure.
    /// Returns a simplified representation suitable for task planning.
    pub fn build_unified_graph(
        &self,
        relevant_nodes: &[&CodeNode],
        snippets: &HashMap<String, String>,
        issue_id: &str,
        issue_description: &str,
    ) -> UnifiedGraphResult {
        let relevant_ids: HashSet<&str> = relevant_nodes.iter()
            .map(|n| n.id.as_str())
            .collect();

        // Build nodes
        let mut nodes: Vec<UnifiedNode> = Vec::new();
        for code_node in relevant_nodes {
            let node_id = code_node.name.replace(|c: char| !c.is_alphanumeric() && c != '_', "_");
            
            let (node_type, layer) = match code_node.kind {
                NodeKind::File => ("File".to_string(), "infrastructure"),
                NodeKind::Class | NodeKind::Interface | NodeKind::Enum | NodeKind::TypeAlias | NodeKind::Trait => ("Component".to_string(), "domain"),
                NodeKind::Function | NodeKind::Constant | NodeKind::Module => ("Component".to_string(), "application"),
            };
            
            let snippet = snippets.get(&code_node.id).cloned();
            
            nodes.push(UnifiedNode {
                id: node_id,
                node_type,
                layer: layer.to_string(),
                description: format!("{} in {}", code_node.name, code_node.file_path),
                path: Some(code_node.file_path.clone()),
                line: code_node.line,
                code: snippet,
            });
        }

        // Build edges using adjacency indexes
        let mut edges: Vec<UnifiedEdge> = Vec::new();
        let mut seen_keys: HashSet<(String, String, String)> = HashSet::new();
        
        for rel_id in &relevant_ids {
            for edge in self.outgoing_edges(rel_id) {
                if let (Some(from), Some(to)) = (self.node_by_id(&edge.from), self.node_by_id(&edge.to)) {
                    let from_id = from.name.replace(|c: char| !c.is_alphanumeric() && c != '_', "_");
                    let to_id = to.name.replace(|c: char| !c.is_alphanumeric() && c != '_', "_");
                    let rel = edge.relation.to_string();
                    let key = (from_id.clone(), to_id.clone(), rel.clone());
                    
                    if nodes.iter().any(|n| n.id == from_id) 
                        && nodes.iter().any(|n| n.id == to_id)
                        && seen_keys.insert(key)
                    {
                        edges.push(UnifiedEdge {
                            from: from_id,
                            to: to_id,
                            relation: rel,
                        });
                    }
                }
            }
        }

        let description = if issue_description.len() > 100 {
            let mut end = 100;
            while end > 0 && !issue_description.is_char_boundary(end) { end -= 1; }
            format!("{}...", &issue_description[..end])
        } else {
            issue_description.to_string()
        };

        UnifiedGraphResult {
            issue_id: issue_id.to_string(),
            description,
            nodes,
            edges,
        }
    }

    /// Refine call edges using LSP servers for precise definition resolution.
    ///
    /// For each call edge with confidence < 1.0, queries the language server's
    /// `textDocument/definition` to resolve the exact target. This replaces
    /// name-matching heuristics with compiler-level precision.
    ///
    /// Requires language servers to be installed (tsserver, rust-analyzer, pyright).
    /// Falls back gracefully: if no LSP is available for a language, keeps the
    /// tree-sitter edges with their original confidence.
    /// Refine call edges against a supplied definition source instead of a
    /// language server found on the system: every Rust call edge is treated
    /// as `lang_id = "rust"`. For tests of how refinement handles what a
    /// server returns (ISS-094); `refine_with_lsp` is the real entry point.
    pub fn refine_with_lsp_client<C: DefinitionSource>(
        &mut self,
        _root_dir: &Path,
        client: &mut C,
    ) -> anyhow::Result<crate::lsp_client::LspRefinementStats> {
        let mut stats = crate::lsp_client::LspRefinementStats::default();
        self.provenance = CallGraphProvenance::default();
        let rust_edges: Vec<usize> = self
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.relation == EdgeRelation::Calls)
            .filter(|(_, e)| {
                self.node_by_id(&e.from)
                    .is_some_and(|n| n.file_path.ends_with(".rs"))
            })
            .map(|(i, _)| i)
            .collect();
        stats.total_call_edges = rust_edges.len();
        let def_index = crate::lsp_client::build_definition_target_index(&self.nodes);
        let ident = |p: &str| p.to_string();
        self.refine_language(client, "rust", &rust_edges, &HashMap::new(), &def_index, &ident, &ident, &mut stats);
        self.finish_provenance("not refined");
        self.build_indexes();
        Ok(stats)
    }

    pub fn refine_with_lsp(
        &mut self,
        root_dir: &Path,
    ) -> anyhow::Result<crate::lsp_client::LspRefinementStats> {
        use crate::lsp_client::*;

        let mut stats = LspRefinementStats::default();
        // This run decides the provenance; never inherit a previous run's.
        self.provenance = CallGraphProvenance::default();

        // Find the actual project root by looking for config files
        let project_root = find_project_root(root_dir);
        let extract_dir = root_dir.canonicalize().unwrap_or_else(|_| root_dir.to_path_buf());
        let project_root_canon = project_root.canonicalize().unwrap_or_else(|_| project_root.clone());

        // Compute prefix: if extract_dir is a subdirectory of project_root, this is the relative path
        let dir_prefix = extract_dir
            .strip_prefix(&project_root_canon)
            .ok()
            .and_then(|p| {
                let s = p.to_string_lossy().to_string();
                if s.is_empty() { None } else { Some(s) }
            });

        // Detect available language servers
        let configs = LspServerConfig::detect_available();

        // Detect languages present in the project for coverage check
        let mut langs_in_project: HashMap<String, (usize, usize)> = HashMap::new();
        for node in &self.nodes {
            if node.kind == NodeKind::File {
                let ext = node.file_path.rsplit('.').next().unwrap_or("");
                let lang_id = extension_to_language_id(ext).to_string();
                if lang_id != "plaintext" {
                    langs_in_project.entry(lang_id).or_insert((0, 0)).0 += 1;
                }
            }
        }
        // Count call edges per language
        for edge in &self.edges {
            if edge.relation == EdgeRelation::Calls {
                if let Some(caller) = self.node_by_id(&edge.from) {
                    let ext = caller.file_path.rsplit('.').next().unwrap_or("");
                    let lang_id = extension_to_language_id(ext).to_string();
                    if lang_id != "plaintext" {
                        langs_in_project.entry(lang_id).or_insert((0, 0)).1 += 1;
                    }
                }
            }
        }

        // Check coverage — warn about missing LSP servers
        let missing = LspServerConfig::check_coverage(&configs, &langs_in_project);
        if !missing.is_empty() {
            for m in &missing {
                tracing::warn!(
                    "[LSP] No language server for {} ({} files, {} call edges unrefined). Install: {}",
                    m.language_id, m.file_count, m.edge_count, m.install_command
                );
                eprintln!(
                    "⚠️  No LSP server for {} — {} files, {} call edges will use tree-sitter heuristics only",
                    m.language_id, m.file_count, m.edge_count
                );
                eprintln!("   Install: {}", m.install_command);
                self.provenance.languages.insert(
                    m.language_id.clone(),
                    CallResolution::TreeSitter {
                        reason: format!("no {} language server found (install: {})", m.language_id, m.install_command),
                    },
                );
            }
            stats.missing_servers = missing;
        }

        if configs.is_empty() {
            stats.skipped = self
                .edges
                .iter()
                .filter(|e| e.relation == EdgeRelation::Calls)
                .count();
            stats.total_call_edges = stats.skipped;
            self.finish_provenance("no language server found");
            return Ok(stats);
        }

        // Build definition target index: (file_path, line) → node_id
        let def_index = build_definition_target_index(&self.nodes);

        // Collect file contents by language
        let to_lsp_path = |graph_path: &str| -> String {
            match &dir_prefix {
                Some(prefix) => format!("{}/{}", prefix, graph_path),
                None => graph_path.to_string(),
            }
        };
        let from_lsp_path = |lsp_path: &str| -> String {
            match &dir_prefix {
                Some(prefix) => {
                    let prefix_slash = format!("{}/", prefix);
                    lsp_path.strip_prefix(&prefix_slash).unwrap_or(lsp_path).to_string()
                }
                None => lsp_path.to_string(),
            }
        };

        let mut files_by_lang: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for node in &self.nodes {
            if node.kind == NodeKind::File {
                let ext = node
                    .file_path
                    .rsplit('.')
                    .next()
                    .unwrap_or("");
                let lang_id = extension_to_language_id(ext).to_string();

                if !files_by_lang.contains_key(&lang_id) || lang_id != "plaintext" {
                    let full_path = root_dir.join(&node.file_path);
                    if let Ok(content) = std::fs::read_to_string(&full_path) {
                        files_by_lang
                            .entry(lang_id)
                            .or_default()
                            .push((node.file_path.clone(), content));
                    }
                }
            }
        }

        // Group call edges by source language for batch processing
        let call_edge_indices: Vec<usize> = self
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.relation == EdgeRelation::Calls)
            .map(|(i, _)| i)
            .collect();

        stats.total_call_edges = call_edge_indices.len();

        // Process each language that has a server config
        for config in &configs {
            let lang_id = &config.language_id;

            let lang_edge_indices: Vec<usize> = call_edge_indices
                .iter()
                .filter(|&&idx| {
                    // Guard: edges may have been removed/added in a previous language iteration,
                    // invalidating indices collected before the loop.
                    if idx >= self.edges.len() {
                        return false;
                    }
                    let edge = &self.edges[idx];
                    let caller_file = self
                        .node_by_id(&edge.from)
                        .map(|n| &n.file_path)
                        .unwrap_or(&String::new())
                        .clone();
                    let ext = caller_file.rsplit('.').next().unwrap_or("");
                    let edge_lang = extension_to_language_id(ext);
                    (edge_lang == lang_id.as_str())
                        || (lang_id == "typescript"
                            && (edge_lang == "javascript" || edge_lang == "typescript"))
                })
                .copied()
                .collect();

            if lang_edge_indices.is_empty() {
                continue;
            }

            // Try to connect to a persistent LSP daemon first (instant if already running).
            // Fall back to spawning a fresh LSP process (slow cold start for large projects).
            let mut client: LspProvider = if lsp_daemon::is_daemon_running(&project_root) {
                match lsp_daemon::DaemonLspClient::connect(&project_root, lang_id) {
                    Ok(c) => {
                        eprintln!("[LSP] Connected to daemon for {} (instant)", lang_id);
                        LspProvider::Daemon(c)
                    }
                    Err(e) => {
                        eprintln!("[LSP] Daemon connect failed ({}), falling back to direct", e);
                        match LspClient::start(config, &project_root) {
                            Ok(c) => LspProvider::Direct(c),
                            Err(e2) => {
                                tracing::warn!("[LSP] Failed to start {} server: {}", lang_id, e2);
                                stats.failed += lang_edge_indices.len();
                                self.provenance.languages.insert(lang_id.clone(), CallResolution::TreeSitter {
                                    reason: format!("{lang_id} language server failed to start: {e2}"),
                                });
                                continue;
                            }
                        }
                    }
                }
            } else {
                // No daemon running — start LSP directly and also start daemon for next time
                eprintln!("[LSP] No daemon running, starting {} directly...", lang_id);
                let _ = lsp_daemon::ensure_daemon(&project_root);
                match LspClient::start(config, &project_root) {
                    Ok(c) => LspProvider::Direct(c),
                    Err(e) => {
                        tracing::warn!("[LSP] Failed to start {} server: {}", lang_id, e);
                        stats.failed += lang_edge_indices.len();
                        self.provenance.languages.insert(lang_id.clone(), CallResolution::TreeSitter {
                            reason: format!("{lang_id} language server failed to start: {e}"),
                        });
                        continue;
                    }
                }
            };

            stats.languages_used.push(lang_id.clone());
            self.refine_language(
                &mut client,
                lang_id,
                &lang_edge_indices,
                &files_by_lang,
                &def_index,
                &to_lsp_path,
                &from_lsp_path,
                &mut stats,
            );

            // Shutdown: direct clients are killed, daemon clients persist for reuse
            if let Err(e) = client.shutdown() {
                tracing::debug!("LSP shutdown error: {}", e);
            }
        }

        // Count skipped (languages with no LSP)
        let handled_langs: std::collections::HashSet<&str> =
            configs.iter().flat_map(|c| c.extensions.iter().map(|e| e.as_str())).collect();
        stats.skipped = call_edge_indices
            .iter()
            .filter(|&&idx| {
                if idx >= self.edges.len() {
                    return false;
                }
                let edge = &self.edges[idx];
                let caller_file = self
                    .node_by_id(&edge.from)
                    .map(|n| &n.file_path)
                    .unwrap_or(&String::new())
                    .clone();
                let ext = caller_file.rsplit('.').next().unwrap_or("");
                !handled_langs.contains(ext)
            })
            .count();

        self.finish_provenance("not refined");

        // Rebuild adjacency indexes
        self.build_indexes();

        Ok(stats)
    }

    /// Passes 1–3 of [`refine_with_lsp`] for one language, against any
    /// definition source. Separated so the handling of what a server returns
    /// can be tested without one (ISS-094).
    #[allow(clippy::too_many_arguments)]
    fn refine_language<C: DefinitionSource + ?Sized>(
        &mut self,
        client: &mut C,
        lang_id: &str,
        lang_edge_indices: &[usize],
        files_by_lang: &HashMap<String, Vec<(String, String)>>,
        def_index: &HashMap<String, HashMap<u32, String>>,
        to_lsp_path: &dyn Fn(&str) -> String,
        from_lsp_path: &dyn Fn(&str) -> String,
        stats: &mut crate::lsp_client::LspRefinementStats,
    ) {
        use crate::lsp_client::*;
        let lang_id = &lang_id.to_string();

        // Open all files for this language
        if let Some(files) = files_by_lang.get(lang_id) {
            for (path, content) in files {
                let lsp_path = to_lsp_path(path);
                let ext = path.rsplit('.').next().unwrap_or("");
                let file_lang = extension_to_language_id(ext);
                if let Err(e) = client.open_file(&lsp_path, content, file_lang) {
                    tracing::warn!("[LSP] Failed to open {}: {}", lsp_path, e);
                }
            }
        }
        // Also open JS files if we're using tsserver
        if lang_id == "typescript" {
            if let Some(files) = files_by_lang.get("javascript") {
                for (path, content) in files {
                    let lsp_path = to_lsp_path(path);
                    if let Err(e) = client.open_file(&lsp_path, content, "javascript") {
                        tracing::warn!("[LSP] Failed to open {}: {}", lsp_path, e);
                    }
                }
            }
        }

        client.after_open();

        // Build source content map for finding call sites
        let mut source_map: HashMap<String, String> = HashMap::new();
        if let Some(files) = files_by_lang.get(lang_id) {
            for (path, content) in files {
                source_map.insert(path.clone(), content.clone());
            }
        }
        if lang_id == "typescript" {
            if let Some(files) = files_by_lang.get("javascript") {
                for (path, content) in files {
                    source_map.insert(path.clone(), content.clone());
                }
            }
        }

        // Process each call edge
        let mut edges_to_update: Vec<(usize, Option<String>, f32)> = Vec::new();
        let mut edges_to_remove: Vec<usize> = Vec::new();
        // Definition queries the server answered, and answers that landed
        // on a node we index. Both zero on a broken server.
        let mut answered = 0usize;
        let mut resolved = 0usize;

        for &idx in lang_edge_indices {
            let edge = &self.edges[idx];

            // Skip already high-confidence edges
            if edge.confidence >= 0.95 {
                continue;
            }

            // Find call site position
            let (file_path, call_line, call_col) =
                if let (Some(line), Some(col)) = (edge.call_site_line, edge.call_site_column) {
                    let caller = self.node_by_id(&edge.from);
                    let fp = caller.map(|n| n.file_path.clone()).unwrap_or_default();
                    (fp, line, col)
                } else {
                    let caller = match self.node_by_id(&edge.from) {
                        Some(n) => n,
                        None => {
                            stats.failed += 1;
                            continue;
                        }
                    };
                    let source = match source_map.get(&caller.file_path) {
                        Some(s) => s,
                        None => {
                            stats.failed += 1;
                            continue;
                        }
                    };

                    let raw_callee = edge
                        .to
                        .rsplit(':')
                        .next()
                        .unwrap_or(&edge.to);
                    
                    let callee_name = if raw_callee.contains('.') {
                        raw_callee.rsplit('.').next().unwrap_or(raw_callee)
                    } else {
                        raw_callee
                    };

                    let caller_start = caller.line.unwrap_or(0);
                    let caller_end = caller_start + caller.line_count;

                    let mut found_pos = None;
                    for (line_idx, line_text) in source.lines().enumerate() {
                        let line_num = line_idx;
                        if line_num >= caller_start && line_num <= caller_end {
                            if let Some(col_pos) = find_call_position(line_text, callee_name) {
                                found_pos = Some((line_num as u32, col_pos as u32));
                                break;
                            }
                        }
                    }

                    match found_pos {
                        Some((line, col)) => (caller.file_path.clone(), line, col),
                        None => {
                            if stats.failed < 10 {
                                eprintln!("[DEBUG] CALL_SITE_NOT_FOUND: edge {} → {}, callee='{}', caller={}:{}-{}", edge.from, edge.to, callee_name, caller.file_path, caller_start, caller_end);
                            }
                            stats.failed += 1;
                            continue;
                        }
                    }
                };

            // Query LSP for definition
            let lsp_file_path = to_lsp_path(&file_path);
            match client.get_definition(&lsp_file_path, call_line, call_col) {
                Ok(Some(location)) => {
                    answered += 1;
                    let graph_file_path = from_lsp_path(&location.file_path);
                    if stats.refined < 5 {
                        eprintln!("[DEBUG] REFINED: {} → {} (lsp_path={}, loc={}:{})", edge.from, edge.to, lsp_file_path, location.file_path, location.line);
                    }
                    if let Some(file_index) = def_index.get(&graph_file_path) {
                        if let Some(target_id) =
                            find_closest_node(file_index, location.line + 1, 5)
                        {
                            resolved += 1;
                            if target_id == edge.from && edge.to != edge.from {
                                // The server resolved the identifier at the call
                                // site to something defined inside the caller (a
                                // parameter, a local) — i.e. the position was not
                                // the callee. Keep the tree-sitter edge (ISS-094).
                                stats.self_loops_rejected += 1;
                            } else {
                                edges_to_update.push((idx, Some(target_id), 1.0));
                                stats.refined += 1;
                            }
                        } else {
                            // ISS-016: LSP found the definition file but no
                            // node matches the line (window too narrow, or
                            // the def is at a position we don't index).
                            // Don't produce a dangling `target=None` update
                            // — leave the edge at its tree-sitter state so
                            // a later pass (or baseline) can handle it.
                            stats.refinement_skipped += 1;
                        }
                    } else {
                        // ISS-016: LSP resolved to a file we have no index
                        // for (external crate, generated code, etc.).
                        // Skip refinement — don't pollute the graph with
                        // a fabricated target.
                        stats.refinement_skipped += 1;
                    }
                }
                Ok(None) => {
                    edges_to_remove.push(idx);
                }
                Err(e) => {
                    tracing::debug!("[LSP] definition failed for {}:{},{}: {}", file_path, call_line, call_col, e);
                    stats.failed += 1;
                }
            }
        }

        // Removal trusts the server's "no definition here". A server none of
        // whose answers landed on a definition we index has not shown it can
        // find anything — wrong root, a workspace that does not load, still
        // indexing — and acting on it deleted 15,322 of 15,452 edges once
        // (ISS-094). Keep the tree-sitter graph and say so.
        let queried = answered + edges_to_remove.len();
        if queried > 0 && resolved == 0 {
            let why = format!(
                "{lang_id}: {queried} definition queries, {answered} answered, none resolved to an indexed definition — refinement skipped, tree-sitter edges kept"
            );
            self.provenance
                .languages
                .insert(lang_id.clone(), CallResolution::TreeSitter { reason: why.clone() });
            stats.unavailable = Some(why);
            return;
        }
        stats.removed += edges_to_remove.len();

        // Apply updates
        for (idx, new_target, new_confidence) in edges_to_update {
            if let Some(target) = new_target {
                self.edges[idx].to = target;
            }
            self.edges[idx].confidence = new_confidence;
        }

        // Remove external/false-positive edges (reverse order to maintain indices)
        edges_to_remove.sort_unstable();
        edges_to_remove.dedup();
        for &idx in edges_to_remove.iter().rev() {
            self.edges.remove(idx);
        }

        // One call site, one edge (ISS-100). Name matching gave a call site an
        // edge to every same-named candidate; once the server resolves them,
        // they all point at the same definition and are duplicates of each
        // other. Keyed on the call site, so separate calls to the same target
        // stay separate; edges without a recorded site are left alone.
        {
            let mut seen: HashSet<(String, String, u32, u32)> = HashSet::new();
            let before = self.edges.len();
            self.edges.retain(|e| {
                if e.relation != EdgeRelation::Calls {
                    return true;
                }
                match (e.call_site_line, e.call_site_column) {
                    (Some(l), Some(c)) => seen.insert((e.from.clone(), e.to.clone(), l, c)),
                    _ => true,
                }
            });
            stats.duplicates_merged += before - self.edges.len();
        }

        // ── Pass 2: References enrichment ──────────────────────────
        // For each function/method node, query LSP for references to discover
        // call edges that tree-sitter missed (indirect calls, macro-generated, etc.)
        {
            // Collect existing edge set for dedup
            let existing_edges: HashSet<(String, String)> = self.edges
                .iter()
                .filter(|e| e.relation == EdgeRelation::Calls)
                .map(|e| (e.from.clone(), e.to.clone()))
                .collect();

            // Rebuild def_index after removals above
            let def_index = build_definition_target_index(&self.nodes);

            // Collect function/method nodes for this language
            let func_nodes: Vec<(String, String, u32)> = self.nodes
                .iter()
                .filter(|n| n.kind == NodeKind::Function)
                .filter(|n| {
                    let ext = n.file_path.rsplit('.').next().unwrap_or("");
                    let node_lang = extension_to_language_id(ext);
                    (node_lang == lang_id.as_str())
                        || (lang_id == "typescript"
                            && (node_lang == "javascript" || node_lang == "typescript"))
                })
                .filter_map(|n| {
                    n.line.map(|l| (n.id.clone(), n.file_path.clone(), l.saturating_sub(1) as u32))
                })
                .collect();

            let mut new_call_edges: Vec<CodeEdge> = Vec::new();

            for (node_id, file_path, def_line) in &func_nodes {
                let lsp_path = to_lsp_path(file_path);
                stats.references_queried += 1;

                match client.get_references(&lsp_path, *def_line, 0, false) {
                    Ok(locations) => {
                        for loc in locations {
                            let graph_path = from_lsp_path(&loc.file_path);
                            // Find which function/method node contains this reference
                            if let Some(file_index) = def_index.get(&graph_path) {
                                if let Some(caller_id) = find_closest_node(file_index, loc.line + 1, 5) {
                                    // Skip self-references
                                    if &caller_id == node_id {
                                        continue;
                                    }
                                    // Only add if the caller is a function/method
                                    let caller_is_func = self.node_by_id(&caller_id)
                                        .map(|n| n.kind == NodeKind::Function)
                                        .unwrap_or(false);
                                    if !caller_is_func {
                                        continue;
                                    }
                                    // Dedup: check existing + already-queued new edges
                                    let key = (caller_id.clone(), node_id.clone());
                                    if !existing_edges.contains(&key)
                                        && !new_call_edges.iter().any(|e| e.from == key.0 && e.to == key.1)
                                    {
                                        let mut edge = CodeEdge::calls(&caller_id, node_id);
                                        edge.confidence = 0.95;
                                        new_call_edges.push(edge);
                                        stats.references_edges_added += 1;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!("[LSP] references failed for {}:{}: {}", file_path, def_line, e);
                    }
                }
            }

            self.edges.extend(new_call_edges);
        }

        // ── Pass 3: Implementation enrichment ──────────────────────
        // For trait/interface methods, query LSP to discover concrete implementations
        // and add Implements edges.
        {
            // Rebuild def_index after pass 2 modifications
            let def_index = build_definition_target_index(&self.nodes);

            // Build set of class node IDs that are traits/interfaces
            let trait_class_ids: HashSet<String> = self.nodes
                .iter()
                .filter(|n| n.kind == NodeKind::Class)
                .filter(|n| {
                    // Detect trait (Rust) or interface (TS) by signature
                    n.signature.as_deref().is_some_and(|sig| {
                        sig.contains("trait ") || sig.contains("interface ")
                    })
                })
                .map(|n| n.id.clone())
                .collect();

            // Find methods that are DefinedIn a trait/interface
            let trait_methods: Vec<(String, String, u32)> = self.nodes
                .iter()
                .filter(|n| n.kind == NodeKind::Function)
                .filter(|n| {
                    let ext = n.file_path.rsplit('.').next().unwrap_or("");
                    let node_lang = extension_to_language_id(ext);
                    (node_lang == lang_id.as_str())
                        || (lang_id == "typescript"
                            && (node_lang == "javascript" || node_lang == "typescript"))
                })
                .filter(|n| {
                    // Check if this method is DefinedIn a trait/interface class node
                    self.edges.iter().any(|e| {
                        e.from == n.id
                            && e.relation == EdgeRelation::DefinedIn
                            && trait_class_ids.contains(&e.to)
                    })
                })
                .filter_map(|n| {
                    n.line.map(|l| (n.id.clone(), n.file_path.clone(), l.saturating_sub(1) as u32))
                })
                .collect();

            // Collect existing Implements edges for dedup
            let existing_impl_edges: HashSet<(String, String)> = self.edges
                .iter()
                .filter(|e| e.relation == EdgeRelation::Implements)
                .map(|e| (e.from.clone(), e.to.clone()))
                .collect();

            let mut new_impl_edges: Vec<CodeEdge> = Vec::new();

            for (trait_method_id, file_path, def_line) in &trait_methods {
                let lsp_path = to_lsp_path(file_path);
                stats.implementations_queried += 1;

                match client.get_implementations(&lsp_path, *def_line, 0) {
                    Ok(locations) => {
                        for loc in locations {
                            let graph_path = from_lsp_path(&loc.file_path);
                            if let Some(file_index) = def_index.get(&graph_path) {
                                if let Some(impl_id) = find_closest_node(file_index, loc.line + 1, 5) {
                                    // Skip self-references
                                    if &impl_id == trait_method_id {
                                        continue;
                                    }
                                    // Edge: concrete impl → trait method
                                    let key = (impl_id.clone(), trait_method_id.clone());
                                    if !existing_impl_edges.contains(&key)
                                        && !new_impl_edges.iter().any(|e| e.from == key.0 && e.to == key.1)
                                    {
                                        let mut edge = CodeEdge::new(
                                            &impl_id,
                                            trait_method_id,
                                            EdgeRelation::Implements,
                                        );
                                        edge.confidence = 1.0;
                                        new_impl_edges.push(edge);
                                        stats.implementation_edges_added += 1;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!("[LSP] implementations failed for {}:{}: {}", file_path, def_line, e);
                    }
                }
            }

            self.edges.extend(new_impl_edges);
        }
        self.provenance.languages.insert(lang_id.clone(), CallResolution::Lsp);
    }

    /// Any language with call edges that refinement did not record is
    /// tree-sitter only — never leave it looking exact by omission.
    fn finish_provenance(&mut self, reason: &str) {
        for lang in self.call_edge_languages() {
            self.provenance
                .languages
                .entry(lang)
                .or_insert_with(|| CallResolution::TreeSitter { reason: reason.to_string() });
        }
    }
}
