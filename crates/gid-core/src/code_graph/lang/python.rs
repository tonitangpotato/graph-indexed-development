//! Python code extraction using tree-sitter AST parsing

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use tree_sitter::Parser;

use crate::code_graph::types::*;

// ─── Extraction Context (ISS-046) ───
//
// Mirrors the design used in `rust_lang.rs`: split the long extractor
// argument lists into immutable/mutable contexts.
//
// `PyExtractCtx` is the per-file immutable input shared by the
// `extract_class_node` / `extract_method_node` / `extract_function_node`
// helpers. `PyCallCtx` is the per-file immutable lookup state shared by
// `extract_calls_from_tree` / `resolve_and_add_call_edge` /
// `resolve_self_method_call`. `edges` stays as a separate `&mut`
// parameter so the ctx can stay shared while edges are appended.

pub(crate) struct PyExtractCtx<'a> {
    pub source: &'a [u8],
    pub source_str: &'a str,
    pub path: &'a str,
}

pub(crate) struct PyCallCtx<'a> {
    pub source: &'a [u8],
    pub rel_path: &'a str,
    pub package_dir: &'a str,
    pub func_name_map: &'a HashMap<String, Vec<String>>,
    pub method_to_class: &'a HashMap<String, String>,
    pub class_parents: &'a HashMap<String, Vec<String>>,
    pub file_func_ids: &'a HashSet<String>,
    pub file_imported_names: &'a HashMap<String, HashSet<String>>,
    pub class_init_map: &'a HashMap<String, Vec<(String, String)>>,
    pub node_pkg_map: &'a HashMap<String, String>,
    /// Every project class name, with or without its own `__init__`
    /// (`class_init_map` only holds the ones that define it).
    pub class_names: &'a HashSet<String>,
    /// Dotted module names of the project's own files (`pkg.sub.mod`), to
    /// tell a project import from an external one (ISS-101).
    pub project_modules: &'a HashSet<String>,
}

/// Module-level cache for the import-statement regex.
///
/// Compiled exactly once per process. Previously this was constructed via
/// `Regex::new(...)` inside the AST-walk loop, recompiling on every
/// top-level statement (ISS-044). On a 5k-file Python codebase that
/// translated to ~5–25s of wasted CPU during extraction.
fn import_statement_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"import\s+([\w.]+)").expect("static regex must compile"))
}

/// Determine Python visibility by naming convention.
fn extract_python_visibility(name: &str) -> String {
    if name.starts_with("__") && !name.ends_with("__") {
        "private".to_string()
    } else if name.starts_with("_") {
        "protected".to_string()
    } else {
        "public".to_string()
    }
}

/// Compute body hash for change detection.
fn compute_python_body_hash(node: tree_sitter::Node, source: &[u8]) -> Option<String> {
    let body = node.child_by_field_name("body")?;
    let text = body.utf8_text(source).ok()?;
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    Some(format!("{:016x}", hasher.finish()))
}

pub(crate) fn collect_decorators(node: tree_sitter::Node, source: &[u8]) -> Vec<String> {
    let mut decorators = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "decorator" {
            let dec_text = child.utf8_text(source).unwrap_or("").trim().to_string();
            let name = dec_text.trim_start_matches('@');
            let name = name.split('(').next().unwrap_or(name).trim();
            if !name.is_empty() {
                decorators.push(name.to_string());
            }
        }
    }
    decorators
}

pub(crate) fn extract_docstring(node: tree_sitter::Node, source: &str) -> Option<String> {
    let body = node.child_by_field_name("body")?;
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        if child.kind() == "comment" {
            continue;
        }
        if child.kind() == "expression_statement" {
            if let Some(str_node) = child.child(0) {
                if (str_node.kind() == "string" || str_node.kind() == "concatenated_string")
                    && str_node.start_byte() < source.len() && str_node.end_byte() <= source.len() {
                        let doc_text = &source[str_node.start_byte()..str_node.end_byte()];
                        let doc_clean = doc_text
                            .trim_start_matches("\"\"\"")
                            .trim_end_matches("\"\"\"")
                            .trim_start_matches("'''")
                            .trim_end_matches("'''")
                            .trim_start_matches('"')
                            .trim_end_matches('"')
                            .trim_start_matches('\'')
                            .trim_end_matches('\'')
                            .trim();
                        let first_line = doc_clean.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
                        if first_line.is_empty() {
                            return None;
                        }
                        let truncated = if first_line.len() > 100 {
                            let mut end = 100;
                            while end > 0 && !first_line.is_char_boundary(end) {
                                end -= 1;
                            }
                            &first_line[..end]
                        } else {
                            first_line
                        };
                        return Some(truncated.to_string());
                    }
            }
        }
        break;
    }
    None
}

pub(crate) fn is_in_error_path(node: &tree_sitter::Node, source: &[u8]) -> bool {
    let source_str = std::str::from_utf8(source).unwrap_or("");
    let mut current = node.parent();
    let mut levels = 0;
    while let Some(parent) = current {
        levels += 1;
        if levels > 10 {
            break;
        }
        match parent.kind() {
            "except_clause" | "raise_statement" => return true,
            "try_statement" => return true,
            "if_statement" => {
                if let Some(cond) = parent.child_by_field_name("condition") {
                    if cond.start_byte() < source_str.len() && cond.end_byte() <= source_str.len() {
                        let cond_text = &source_str[cond.start_byte()..cond.end_byte()];
                        let lower = cond_text.to_lowercase();
                        if lower.contains("error")
                            || lower.contains("exception")
                            || lower.contains("err")
                            || lower.contains("fail")
                            || lower.contains("none")
                        {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
        current = parent.parent();
    }
    false
}

/// Extract Python code using tree-sitter AST parsing
pub(crate) fn extract_python_tree_sitter(
    path: &str,
    content: &str,
    parser: &mut Parser,
    class_id_map: &mut HashMap<String, String>,
) -> (Vec<CodeNode>, Vec<CodeEdge>, HashSet<String>) {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut imports = HashSet::new();

    let tree = match parser.parse(content, None) {
        Some(t) => t,
        None => return (nodes, edges, imports),
    };

    let file_id = format!("file:{}", path);
    let source = content.as_bytes();
    let root = tree.root_node();

    let ctx = PyExtractCtx {
        source,
        source_str: content,
        path,
    };

    let text = |node: tree_sitter::Node| -> String {
        node.utf8_text(source).unwrap_or("").to_string()
    };

    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        match child.kind() {
            "class_definition" => {
                extract_class_node(
                    child,
                    &ctx,
                    &file_id,
                    &[],
                    &mut nodes,
                    &mut edges,
                    class_id_map,
                );
            }
            "function_definition" => {
                extract_function_node(child, &ctx, &file_id, &[], &mut nodes, &mut edges);
            }
            "decorated_definition" => {
                let decorators = collect_decorators(child, source);
                let mut inner_cursor = child.walk();
                for inner in child.children(&mut inner_cursor) {
                    match inner.kind() {
                        "class_definition" => {
                            extract_class_node(
                                inner,
                                &ctx,
                                &file_id,
                                &decorators,
                                &mut nodes,
                                &mut edges,
                                class_id_map,
                            );
                        }
                        "function_definition" => {
                            extract_function_node(
                                inner, &ctx, &file_id, &decorators, &mut nodes, &mut edges,
                            );
                        }
                        _ => {}
                    }
                }
            }
            "import_statement" => {
                let import_text = text(child);
                if let Some(cap) = import_statement_re().captures(&import_text) {
                    let module = cap[1].to_string();
                    if !is_stdlib(&module) {
                        edges.push(CodeEdge {
                            from: file_id.clone(),
                            to: format!("module_ref:{}", module),
                            relation: EdgeRelation::Imports,
                            weight: 0.5,
                            call_count: 1,
                            in_error_path: false,
                            confidence: 1.0,
                            call_site_line: None,
                            call_site_column: None,
                        });
                    }
                }
            }
            "import_from_statement" => {
                let mut mod_cursor = child.walk();
                for mod_child in child.children(&mut mod_cursor) {
                    if mod_child.kind() == "dotted_name" {
                        let module = text(mod_child);
                        if !is_stdlib(&module) {
                            edges.push(CodeEdge {
                                from: file_id.clone(),
                                to: format!("module_ref:{}", module),
                                relation: EdgeRelation::Imports,
                                weight: 0.5,
                                call_count: 1,
                                in_error_path: false,
                                confidence: 1.0,
                                call_site_line: None,
                                call_site_column: None,
                            });
                        }
                        break;
                    }
                    if mod_child.kind() == "relative_import" {
                        let rel_import_text = text(mod_child);
                        let trimmed = rel_import_text.trim_start_matches('.');
                        if !trimmed.is_empty() && !is_stdlib(trimmed) {
                            edges.push(CodeEdge {
                                from: file_id.clone(),
                                to: format!("module_ref:{}", trimmed),
                                relation: EdgeRelation::Imports,
                                weight: 0.5,
                                call_count: 1,
                                in_error_path: false,
                                confidence: 1.0,
                                call_site_line: None,
                                call_site_column: None,
                            });
                        }
                        break;
                    }
                }

                // Extract imported names
                let import_text = child.utf8_text(source).unwrap_or("");
                if let Some(after_import) = import_text.split(" import ").nth(1) {
                    for name in after_import.split(',') {
                        let clean = name.trim().split(" as ").next().unwrap_or("").trim();
                        if !clean.is_empty() && clean != "*" && clean != "(" && clean != ")" {
                            imports.insert(clean.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    (nodes, edges, imports)
}

pub(crate) fn extract_class_node(
    node: tree_sitter::Node,
    ctx: &PyExtractCtx<'_>,
    file_id: &str,
    decorators: &[String],
    nodes: &mut Vec<CodeNode>,
    edges: &mut Vec<CodeEdge>,
    class_id_map: &mut HashMap<String, String>,
) {
    let source = ctx.source;
    let source_str = ctx.source_str;
    let path = ctx.path;
    let class_name = node
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(source).ok())
        .unwrap_or("")
        .to_string();

    if class_name.is_empty() {
        return;
    }

    let line_num = node.start_position().row + 1;
    let class_id = format!("class:{}:{}", path, class_name);

    let class_sig = {
        let sig_text = &source_str[node.start_byte()..];
        let sig_end = sig_text
            .find(":\n")
            .or_else(|| sig_text.find(":\r"))
            .unwrap_or(sig_text.len().min(200));
        Some(sig_text[..sig_end].trim().to_string())
    };

    let class_docstring = extract_docstring(node, source_str);
    let class_line_count = node.end_position().row - node.start_position().row + 1;
    let class_is_test =
        path.contains("/tests/") || path.contains("/test_") || class_name.starts_with("Test");

    nodes.push(CodeNode {
        id: class_id.clone(),
        kind: NodeKind::Class,
        name: class_name.clone(),
        file_path: path.to_string(),
        line: Some(line_num),
        decorators: decorators.to_vec(),
        signature: class_sig,
        docstring: class_docstring,
        line_count: class_line_count,
        is_test: class_is_test,
        visibility: Some(extract_python_visibility(&class_name)),
        lang: Some("python".to_string()),
        body_hash: compute_python_body_hash(node, source),
        end_line: Some(node.end_position().row + 1),
        complexity: None,
        unresolved_calls: Vec::new(),
        value_refs: Vec::new(),
    });

    edges.push(CodeEdge {
        from: class_id.clone(),
        to: file_id.to_string(),
        relation: EdgeRelation::DefinedIn,
        weight: 0.5,
        call_count: 1,
        in_error_path: false,
        confidence: 1.0,
        call_site_line: None,
        call_site_column: None,
    });

    class_id_map.insert(class_name.clone(), class_id.clone());

    // Inheritance
    if let Some(superclasses) = node.child_by_field_name("superclasses") {
        let mut sc_cursor = superclasses.walk();
        for sc_child in superclasses.children(&mut sc_cursor) {
            let kind = sc_child.kind();
            if kind == "identifier" || kind == "attribute" {
                let parent_text = sc_child.utf8_text(source).unwrap_or("");
                let parent_name = parent_text.split('.').next_back().unwrap_or("").trim();
                if !parent_name.is_empty() && parent_name != "object" {
                    edges.push(CodeEdge {
                        from: class_id.clone(),
                        to: format!("class_ref:{}", parent_name),
                        relation: EdgeRelation::Inherits,
                        weight: 0.5,
                        call_count: 1,
                        in_error_path: false,
                        confidence: 1.0,
                        call_site_line: None,
                        call_site_column: None,
                    });
                }
            }
        }
    }

    // Extract methods
    if let Some(body) = node.child_by_field_name("body") {
        let mut body_cursor = body.walk();
        for body_child in body.children(&mut body_cursor) {
            match body_child.kind() {
                "function_definition" => {
                    extract_method_node(body_child, ctx, &class_id, &[], nodes, edges);
                }
                "decorated_definition" => {
                    let method_decorators = collect_decorators(body_child, source);
                    let mut inner_cursor = body_child.walk();
                    for inner in body_child.children(&mut inner_cursor) {
                        if inner.kind() == "function_definition" {
                            extract_method_node(
                                inner,
                                ctx,
                                &class_id,
                                &method_decorators,
                                nodes,
                                edges,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

pub(crate) fn extract_method_node(
    node: tree_sitter::Node,
    ctx: &PyExtractCtx<'_>,
    class_id: &str,
    decorators: &[String],
    nodes: &mut Vec<CodeNode>,
    edges: &mut Vec<CodeEdge>,
) {
    let source = ctx.source;
    let source_str = ctx.source_str;
    let path = ctx.path;
    let func_name = node
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(source).ok())
        .unwrap_or("")
        .to_string();

    if func_name.is_empty() {
        return;
    }

    let line_num = node.start_position().row + 1;
    // Include parent class name in method ID to avoid collisions
    let parent_name = class_id.rsplit(':').next().unwrap_or("");
    let method_id = if parent_name.is_empty() {
        format!("method:{}:{}", path, func_name)
    } else {
        format!("method:{}:{}.{}", path, parent_name, func_name)
    };

    let signature = {
        let sig_text = &source_str[node.start_byte()..];
        let sig_end = sig_text
            .find(":\n")
            .or_else(|| sig_text.find(":\r"))
            .unwrap_or(sig_text.len().min(200));
        Some(sig_text[..sig_end].trim().to_string())
    };
    let docstring = extract_docstring(node, source_str);
    let line_count = node.end_position().row - node.start_position().row + 1;
    let is_test = path.contains("/tests/")
        || path.contains("/test_")
        || func_name.starts_with("test_")
        || func_name.starts_with("Test");

    nodes.push(CodeNode {
        id: method_id.clone(),
        kind: NodeKind::Function,
        name: func_name.clone(),
        file_path: path.to_string(),
        line: Some(line_num),
        decorators: decorators.to_vec(),
        signature,
        docstring,
        line_count,
        is_test,
        visibility: Some(extract_python_visibility(&func_name)),
        lang: Some("python".to_string()),
        body_hash: compute_python_body_hash(node, source),
        end_line: Some(node.end_position().row + 1),
        complexity: None,
        unresolved_calls: Vec::new(),
        value_refs: Vec::new(),
    });

    edges.push(CodeEdge {
        from: method_id,
        to: class_id.to_string(),
        relation: EdgeRelation::DefinedIn,
        weight: 0.5,
        call_count: 1,
        in_error_path: false,
        confidence: 1.0,
        call_site_line: None,
        call_site_column: None,
    });
}

pub(crate) fn extract_function_node(
    node: tree_sitter::Node,
    ctx: &PyExtractCtx<'_>,
    file_id: &str,
    decorators: &[String],
    nodes: &mut Vec<CodeNode>,
    edges: &mut Vec<CodeEdge>,
) {
    let source = ctx.source;
    let source_str = ctx.source_str;
    let path = ctx.path;
    let func_name = node
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(source).ok())
        .unwrap_or("")
        .to_string();

    if func_name.is_empty() {
        return;
    }

    let line_num = node.start_position().row + 1;
    let func_id = format!("func:{}:{}", path, func_name);

    let signature = {
        let sig_text = &source_str[node.start_byte()..];
        let sig_end = sig_text
            .find(":\n")
            .or_else(|| sig_text.find(":\r"))
            .unwrap_or(sig_text.len().min(200));
        Some(sig_text[..sig_end].trim().to_string())
    };
    let docstring = extract_docstring(node, source_str);
    let line_count = node.end_position().row - node.start_position().row + 1;
    let is_test = path.contains("/tests/")
        || path.contains("/test_")
        || func_name.starts_with("test_")
        || func_name.starts_with("Test");

    nodes.push(CodeNode {
        id: func_id.clone(),
        kind: NodeKind::Function,
        name: func_name.clone(),
        file_path: path.to_string(),
        line: Some(line_num),
        decorators: decorators.to_vec(),
        signature,
        docstring,
        line_count,
        is_test,
        visibility: Some(extract_python_visibility(&func_name)),
        lang: Some("python".to_string()),
        body_hash: compute_python_body_hash(node, source),
        end_line: Some(node.end_position().row + 1),
        complexity: None,
        unresolved_calls: Vec::new(),
        value_refs: Vec::new(),
    });

    edges.push(CodeEdge {
        from: func_id,
        to: file_id.to_string(),
        relation: EdgeRelation::DefinedIn,
        weight: 0.5,
        call_count: 1,
        in_error_path: false,
        confidence: 1.0,
        call_site_line: None,
        call_site_column: None,
    });
}

/// Extract call edges from tree-sitter AST
/// What a file's call pass could not turn into edges (ISS-101), keyed by the
/// id of the enclosing node (function, method, or `file:` for module scope).
#[derive(Debug, Default)]
pub(crate) struct PyVisibility {
    pub unresolved: HashMap<String, Vec<crate::code_graph::types::UnresolvedCall>>,
    pub value_refs: HashMap<String, Vec<crate::code_graph::types::ValueRef>>,
}

/// Is `name` something the extractor would resolve or deliberately skip,
/// rather than an unknown project-local name? Imported names (bound by an
/// import in this file) and builtins are not unresolved.
fn is_known_non_project(name: &str, ctx: &PyCallCtx<'_>) -> bool {
    is_python_builtin(name)
        || ctx
            .file_imported_names
            .get(ctx.rel_path)
            .map(|n| n.contains(name))
            .unwrap_or(false)
}

/// The leftmost identifier of a callee expression: `f(x)` → `f`,
/// `(a | b)` → `a`, `m.f(x)` → `m`.
fn leftmost_name<'a>(n: tree_sitter::Node, source: &'a [u8]) -> Option<&'a str> {
    match n.kind() {
        "identifier" => n.utf8_text(source).ok(),
        "call" => n.child_by_field_name("function").and_then(|f| leftmost_name(f, source)),
        "attribute" => n.child_by_field_name("object").and_then(|o| leftmost_name(o, source)),
        "subscript" => n.child_by_field_name("value").and_then(|v| leftmost_name(v, source)),
        "parenthesized_expression" | "binary_operator" => n.named_child(0).and_then(|c| leftmost_name(c, source)),
        _ => None,
    }
}

/// Callee expression text for an unresolved call, truncated.
fn callee_text(node: tree_sitter::Node, source: &[u8]) -> String {
    let t = node.utf8_text(source).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    t.chars().take(80).collect()
}

/// Is this identifier a project name escaping as a VALUE, i.e. something
/// that can later be called through a reference the graph cannot follow?
///
/// An allowlist of positions where a name is stored, passed, returned, or
/// assigned. Everything else (a base class, an `except` clause, the
/// qualifier of `Base.method(...)`, an annotation, `isinstance`'s argument,
/// a definition's name, an import) names the symbol without handing it on.
/// A denylist defaulting to "escapes" made every unlisted syntax an escape:
/// 26 of 26 on scraparr were bases and qualifiers (ISS-101).
fn is_value_use(node: tree_sitter::Node, source: &[u8]) -> bool {
    let Some(parent) = node.parent() else { return false };
    let is = |field: &str| parent.child_by_field_name(field).map(|f| f.id()) == Some(node.id());
    match parent.kind() {
        // `x = f` / `x: T = f` (right side only)
        "assignment" => is("right"),
        // `return f`, `yield f`, `lambda: f`
        "return_statement" | "yield" => true,
        "lambda" => is("body"),
        // `{k: f}`, `[f]`, `(f,)`, `{f}`
        "pair" => is("value"),
        "list" | "tuple" | "set" => true,
        // `g(f)`, `g(cb=f)`, except `isinstance(o, T)` / `issubclass(...)` / `type(...)`
        "argument_list" => {
            // `class Sub(Base):` puts the bases in an argument_list too
            if parent.parent().map(|g| g.kind()) == Some("class_definition") {
                return false;
            }
            let callee = parent
                .parent()
                .and_then(|call| call.child_by_field_name("function"))
                .and_then(|f| f.utf8_text(source).ok())
                .unwrap_or("");
            !matches!(callee, "isinstance" | "issubclass" | "type" | "super" | "print" | "repr" | "str" | "len")
        }
        "keyword_argument" => is("value"),
        // `x if c else f`
        "conditional_expression" => true,
        _ => false,
    }
}

pub(crate) fn extract_calls_from_tree(
    root: tree_sitter::Node,
    ctx: &PyCallCtx<'_>,
    edges: &mut Vec<CodeEdge>,
) -> PyVisibility {
    let source = ctx.source;
    let rel_path = ctx.rel_path;
    let mut vis = PyVisibility::default();
    // Module scope is the file node: top-level statements run when the
    // module is loaded, so their calls are the module's calls (ISS-101).
    let module_id = format!("file:{}", rel_path);
    // What each bare name is bound to, per scope (ISS-101): a parameter,
    // an import, an alias of something external, a local, a nested def.
    let bindings = super::python_bindings::Bindings::build(root, source, is_python_builtin);

    // Build scope map
    let mut scope_map: Vec<(usize, usize, String, Option<String>)> = Vec::new();
    build_scope_map(root, source, rel_path, &mut scope_map);

    // Walk tree looking for calls
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "string"
            || node.kind() == "comment"
            || node.kind() == "string_content"
            || node.kind() == "concatenated_string"
        {
            continue;
        }

        if node.kind() == "identifier" && is_value_use(node, source) {
            use super::python_bindings::Binding;
            let name = node.utf8_text(source).unwrap_or("");
            let line = node.start_position().row + 1;
            let names_project_symbol = ctx.func_name_map.contains_key(name)
                || ctx.class_init_map.contains_key(name)
                || ctx.class_names.contains(name);
            // The name refers to a project definition only if nothing in scope
            // rebinds it to something else: not a parameter or local named
            // like a project function (`source`, `options`), and not an import
            // from outside the project that happens to share a project name.
            let refers_to_project = match bindings.lookup(name, line) {
                None | Some(Binding::Definition) => true,
                Some(Binding::Import { module }) => ctx.project_modules.iter().any(|m| {
                    let m = m.as_str();
                    let module = module.trim_start_matches('.');
                    module.is_empty() || m == module || m.ends_with(&format!(".{module}")) || module.starts_with(&format!("{m}."))
                }),
                Some(Binding::Parameter) | Some(Binding::Assigned) | Some(Binding::ExternalAlias) => false,
            };
            if !name.is_empty() && names_project_symbol && refers_to_project {
                let owner = scope_map
                    .iter()
                    .filter(|(start, end, _, _)| line >= *start && line <= *end)
                    .max_by_key(|(start, _, _, _)| *start)
                    .map(|(_, _, id, _)| id.clone())
                    .unwrap_or_else(|| module_id.clone());
                vis.value_refs.entry(owner).or_default().push(crate::code_graph::types::ValueRef {
                    line,
                    col: node.start_position().column,
                    name: name.to_string(),
                });
            }
        }

        if node.kind() == "call" {
            let call_line = node.start_position().row + 1;
            let error_path = is_in_error_path(&node, source);

            let scope = scope_map
                .iter()
                .filter(|(start, end, _, _)| call_line >= *start && call_line <= *end)
                .max_by_key(|(start, _, _, _)| *start)
                .map(|(s, e, id, cls)| (*s, *e, id.clone(), cls.clone()))
                .or_else(|| Some((0, 0, module_id.clone(), None)));

            if let Some((_start, _end, caller_id, caller_class)) = scope {
                let caller_id = caller_id.as_str();
                if let Some(function_node) = node.child_by_field_name("function") {
                    let edges_before = edges.len();
                    let callee_pos_node; // Track the callee name node for position
                    match function_node.kind() {
                        "identifier" => {
                            callee_pos_node = Some(function_node);
                            let callee_name = function_node.utf8_text(source).unwrap_or("");
                            if !callee_name.is_empty() && !is_python_builtin(callee_name) {
                                resolve_and_add_call_edge(
                                    caller_id,
                                    callee_name,
                                    ctx,
                                    false,
                                    edges,
                                );
                            }
                        }
                        "attribute" => {
                            let obj_node = function_node.child_by_field_name("object");
                            let attr_node = function_node.child_by_field_name("attribute");
                            callee_pos_node = attr_node.or(Some(function_node));

                            if let (Some(obj), Some(attr)) = (obj_node, attr_node) {
                                let obj_text = obj.utf8_text(source).unwrap_or("");
                                let method_name = attr.utf8_text(source).unwrap_or("");

                                if (obj_text == "self" || obj_text == "cls") && !method_name.is_empty() {
                                    resolve_self_method_call(
                                        caller_id,
                                        method_name,
                                        caller_class.as_deref(),
                                        ctx,
                                        edges,
                                    );
                                } else if !method_name.is_empty() && !is_python_builtin(method_name) {
                                    resolve_and_add_call_edge(
                                        caller_id,
                                        method_name,
                                        ctx,
                                        true,
                                        edges,
                                    );
                                }
                            }
                        }
                        _ => {
                            callee_pos_node = Some(function_node);
                        }
                    }
                    // Record what could not be turned into an edge (ISS-101).
                    if edges.len() == edges_before {
                        let unresolved = match function_node.kind() {
                            "identifier" => {
                                use super::python_bindings::Binding;
                                let name = function_node.utf8_text(source).unwrap_or("");
                                let line = function_node.start_position().row + 1;
                                let unbound_unknown = !is_known_non_project(name, ctx)
                                    && !ctx.class_init_map.contains_key(name)
                                    && !ctx.func_name_map.contains_key(name)
                                    && !ctx.class_names.contains(name);
                                !name.is_empty()
                                    && match bindings.lookup(name, line) {
                                        // the value comes from outside: its target is unknowable here
                                        Some(Binding::Parameter) | Some(Binding::Assigned) => true,
                                        // an import, an alias of an import or builtin, a nested def
                                        Some(Binding::Import { .. })
                                        | Some(Binding::ExternalAlias)
                                        | Some(Binding::Definition) => false,
                                        // not bound in this file
                                        None => unbound_unknown,
                                    }
                            }
                            // `obj.m()`: the target is decided by obj's type,
                            // which the AST does not have. Recording on a name
                            // match would be a guess; LSP refinement and value
                            // flow own this case. Not recorded.
                            "attribute" => false,
                            // `f(...)(...)`: the target is whatever `f` returns.
                            // Only a project `f` can return a project callable we
                            // failed to follow; `super()` resolves through the
                            // bases, and the result of an external or builtin
                            // call (`Keyword("X")(...)`) is external.
                            // `(a | b)(...)` is decided by its leftmost name.
                            "call" | "parenthesized_expression" | "binary_operator" => {
                                let root = leftmost_name(function_node, source);
                                match root {
                                    Some("super") | Some("type") | Some("object") => false,
                                    Some(r) => {
                                        use super::python_bindings::Binding;
                                        let line = function_node.start_position().row + 1;
                                        match bindings.lookup(r, line) {
                                            Some(Binding::Import { module }) => ctx.project_modules.iter().any(|m| {
                                                let module = module.trim_start_matches('.');
                                                module.is_empty() || m == module || m.ends_with(&format!(".{module}"))
                                            }),
                                            Some(Binding::ExternalAlias) => false,
                                            None => !is_known_non_project(r, ctx),
                                            _ => true,
                                        }
                                    }
                                    None => true,
                                }
                            }
                            // subscript, lambda, ...
                            _ => true,
                        };
                        if unresolved {
                            let p = function_node.start_position();
                            vis.unresolved.entry(caller_id.to_string()).or_default().push(
                                crate::code_graph::types::UnresolvedCall {
                                    line: p.row + 1,
                                    col: p.column,
                                    expr: callee_text(function_node, source),
                                },
                            );
                        }
                    }

                    // Patch call site position on newly added edges
                    let pos_node = callee_pos_node.unwrap_or(function_node);
                    let call_pos = pos_node.start_position();
                    for e in &mut edges[edges_before..] {
                        if e.call_site_line.is_none() {
                            e.call_site_line = Some(call_pos.row as u32);
                            e.call_site_column = Some(call_pos.column as u32);
                        }
                    }
                    if error_path {
                        for edge in edges[edges_before..].iter_mut() {
                            edge.in_error_path = true;
                        }
                    }
                }
            }
        }

        let child_count = node.child_count();
        for i in (0..child_count).rev() {
            if let Some(child) = node.child(i) {
                stack.push(child);
            }
        }
    }
    vis
}

pub(crate) fn build_scope_map(
    node: tree_sitter::Node,
    source: &[u8],
    rel_path: &str,
    scope_map: &mut Vec<(usize, usize, String, Option<String>)>,
) {
    let mut stack: Vec<(tree_sitter::Node, Option<String>)> = vec![(node, None)];

    while let Some((current, class_ctx)) = stack.pop() {
        match current.kind() {
            "class_definition" => {
                let class_name = current
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                    .unwrap_or("");
                let class_id = if !class_name.is_empty() {
                    Some(format!("class:{}:{}", rel_path, class_name))
                } else {
                    class_ctx.clone()
                };

                let child_count = current.child_count();
                for i in (0..child_count).rev() {
                    if let Some(child) = current.child(i) {
                        stack.push((child, class_id.clone()));
                    }
                }
            }
            "function_definition" => {
                let func_name = current
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(source).ok())
                    .unwrap_or("");

                if !func_name.is_empty() {
                    let start_line = current.start_position().row + 1;
                    let end_line = current.end_position().row + 1;

                    let func_id = if let Some(ref cls) = class_ctx {
                        let cls_name = cls.rsplit(':').next().unwrap_or("");
                        if cls_name.is_empty() {
                            format!("method:{}:{}", rel_path, func_name)
                        } else {
                            format!("method:{}:{}.{}", rel_path, cls_name, func_name)
                        }
                    } else {
                        format!("func:{}:{}", rel_path, func_name)
                    };

                    scope_map.push((start_line, end_line, func_id, class_ctx.clone()));
                }

                let child_count = current.child_count();
                for i in (0..child_count).rev() {
                    if let Some(child) = current.child(i) {
                        stack.push((child, class_ctx.clone()));
                    }
                }
            }
            "decorated_definition" => {
                let child_count = current.child_count();
                for i in (0..child_count).rev() {
                    if let Some(child) = current.child(i) {
                        stack.push((child, class_ctx.clone()));
                    }
                }
            }
            _ => {
                let child_count = current.child_count();
                for i in (0..child_count).rev() {
                    if let Some(child) = current.child(i) {
                        stack.push((child, class_ctx.clone()));
                    }
                }
            }
        }
    }
}

pub(crate) fn is_common_dunder(name: &str) -> bool {
    matches!(
        name,
        "__init__"
            | "__str__"
            | "__repr__"
            | "__eq__"
            | "__ne__"
            | "__hash__"
            | "__len__"
            | "__iter__"
            | "__next__"
            | "__getitem__"
            | "__setitem__"
            | "__delitem__"
            | "__contains__"
            | "__call__"
            | "__enter__"
            | "__exit__"
            | "__get__"
            | "__set__"
            | "__delete__"
            | "__getattr__"
            | "__setattr__"
            | "__bool__"
            | "__lt__"
            | "__le__"
            | "__gt__"
            | "__ge__"
            | "__add__"
            | "__sub__"
            | "__mul__"
            | "__new__"
            | "__del__"
            | "__format__"
            | "get"
            | "set"
            | "update"
            | "delete"
            | "save"
            | "clean"
            | "run"
            | "setup"
            | "teardown"
    )
}

pub(crate) fn resolve_and_add_call_edge(
    caller_id: &str,
    callee_name: &str,
    ctx: &PyCallCtx<'_>,
    is_attribute_call: bool,
    edges: &mut Vec<CodeEdge>,
) {
    let func_name_map = ctx.func_name_map;
    let file_func_ids = ctx.file_func_ids;
    let file_imported_names = ctx.file_imported_names;
    let rel_path = ctx.rel_path;
    let package_dir = ctx.package_dir;
    let class_init_map = ctx.class_init_map;
    let node_pkg_map = ctx.node_pkg_map;

    if let Some(callee_ids) = func_name_map.get(callee_name) {
        let same_file: Vec<&String> = callee_ids
            .iter()
            .filter(|id| file_func_ids.contains(*id))
            .collect();
        let imported: Vec<&String> = callee_ids
            .iter()
            .filter(|_id| {
                file_imported_names
                    .get(rel_path)
                    .map(|names| names.contains(callee_name))
                    .unwrap_or(false)
            })
            .collect();
        let same_pkg: Vec<&String> = callee_ids
            .iter()
            .filter(|id| {
                node_pkg_map
                    .get(id.as_str())
                    .map(|pkg| pkg == package_dir)
                    .unwrap_or(false)
            })
            .collect();

        let global_limit = if is_attribute_call && !is_common_dunder(callee_name) {
            20
        } else {
            3
        };

        // Confidence ladder for resolved-target calls (graduated by scope):
        //   same_file = 0.8  >  imported = 0.75  >  same_pkg = 0.7
        // Mirrors the Rust extractor's ladder (rust_lang.rs:1855 — 0.9/0.8/0.7)
        // for consistent cross-language semantics. ISS-043 fix: previously
        // `imported` was 0.8 (same as same_file — typo), collapsing the top
        // two tiers; restored to a strict descent with imported=0.75.
        // The trailing `attribute = 0.3` and `unknown = 0.5` rungs are
        // *unresolved*-target heuristics and intentionally not part of the
        // resolved-scope ladder above (attribute calls signal a strong
        // wrong-target risk, hence ranked below generic unknown names).
        let confidence = if !same_file.is_empty() {
            0.8_f32
        } else if !imported.is_empty() {
            0.75
        } else if !same_pkg.is_empty() {
            0.7
        } else if is_attribute_call {
            0.3
        } else {
            0.5
        };

        let weight = if !same_file.is_empty() || !imported.is_empty() || !same_pkg.is_empty() {
            0.5
        } else if is_attribute_call {
            0.8
        } else {
            0.5
        };

        let targets = if !same_file.is_empty() {
            same_file
        } else if !imported.is_empty() {
            imported
        } else if !same_pkg.is_empty() {
            same_pkg
        } else if callee_ids.len() <= global_limit {
            callee_ids.iter().collect()
        } else {
            vec![]
        };

        for callee_id in targets {
            if callee_id != caller_id {
                edges.push(CodeEdge {
                    from: caller_id.to_string(),
                    to: callee_id.clone(),
                    relation: EdgeRelation::Calls,
                    weight,
                    call_count: 1,
                    in_error_path: false,
                    confidence,
                    call_site_line: None,
                    call_site_column: None,
                });
            }
        }
    } else if callee_name
        .chars()
        .next()
        .map(|c| c.is_uppercase())
        .unwrap_or(false)
    {
        // Constructor call
        if let Some(init_entries) = class_init_map.get(callee_name) {
            let same_file: Vec<&str> = init_entries
                .iter()
                .filter(|(fp, _)| fp == rel_path)
                .map(|(_, id)| id.as_str())
                .collect();
            let is_imported = file_imported_names
                .get(rel_path)
                .map(|names| names.contains(callee_name))
                .unwrap_or(false);
            let imported: Vec<&str> = if is_imported {
                init_entries.iter().map(|(_, id)| id.as_str()).collect()
            } else {
                vec![]
            };
            let same_pkg: Vec<&str> = init_entries
                .iter()
                .filter(|(fp, _)| fp.rsplit_once('/').map(|x| x.0).unwrap_or("") == package_dir)
                .map(|(_, id)| id.as_str())
                .collect();

            let (targets, confidence): (Vec<&str>, f32) = if !same_file.is_empty() {
                (same_file, 0.8)
            } else if !imported.is_empty() {
                (imported, 0.7)
            } else if !same_pkg.is_empty() {
                (same_pkg, 0.6)
            } else if init_entries.len() <= 3 {
                (init_entries.iter().map(|(_, id)| id.as_str()).collect(), 0.5)
            } else {
                (vec![], 0.0)
            };

            for init_id in targets {
                if init_id != caller_id {
                    edges.push(CodeEdge {
                        from: caller_id.to_string(),
                        to: init_id.to_string(),
                        relation: EdgeRelation::Calls,
                        weight: 0.5,
                        call_count: 1,
                        in_error_path: false,
                        confidence,
                        call_site_line: None,
                        call_site_column: None,
                    });
                }
            }
        } else if ctx.class_names.contains(callee_name) {
            // A project class with no `__init__` of its own (it inherits one,
            // often from a library base): constructing it still calls it.
            // The edge goes to the class itself (ISS-101). `class_ref:` is
            // resolved by name, same-file first, like any class reference.
            edges.push(CodeEdge {
                from: caller_id.to_string(),
                to: format!("class_ref:{}", callee_name),
                relation: EdgeRelation::Calls,
                weight: 0.5,
                call_count: 1,
                in_error_path: false,
                confidence: 0.7,
                call_site_line: None,
                call_site_column: None,
            });
        }
    }
}

pub(crate) fn resolve_self_method_call(
    caller_id: &str,
    method_name: &str,
    caller_class: Option<&str>,
    ctx: &PyCallCtx<'_>,
    edges: &mut Vec<CodeEdge>,
) {
    let func_name_map = ctx.func_name_map;
    let method_to_class = ctx.method_to_class;
    let class_parents = ctx.class_parents;
    let file_func_ids = ctx.file_func_ids;

    if let Some(callee_ids) = func_name_map.get(method_name) {
        if let Some(class_id) = caller_class {
            let mut valid_classes = vec![class_id.to_string()];
            if let Some(parents) = class_parents.get(class_id) {
                valid_classes.extend(parents.iter().cloned());
            }

            let scoped: Vec<&String> = callee_ids
                .iter()
                .filter(|id| {
                    method_to_class
                        .get(*id)
                        .map(|cls| valid_classes.contains(cls))
                        .unwrap_or(false)
                })
                .collect();

            let targets = if !scoped.is_empty() {
                scoped
            } else if callee_ids.len() <= 3 {
                callee_ids.iter().collect()
            } else {
                callee_ids
                    .iter()
                    .filter(|id| file_func_ids.contains(*id))
                    .collect()
            };

            for callee_id in targets {
                if callee_id != caller_id {
                    edges.push(CodeEdge {
                        from: caller_id.to_string(),
                        to: callee_id.clone(),
                        relation: EdgeRelation::Calls,
                        weight: 0.5,
                        call_count: 1,
                        in_error_path: false,
                        confidence: 0.9,
                        call_site_line: None,
                        call_site_column: None,
                    });
                }
            }
        } else {
            for callee_id in callee_ids {
                if callee_id != caller_id && file_func_ids.contains(callee_id) {
                    edges.push(CodeEdge {
                        from: caller_id.to_string(),
                        to: callee_id.clone(),
                        relation: EdgeRelation::Calls,
                        weight: 0.5,
                        call_count: 1,
                        in_error_path: false,
                        confidence: 0.6,
                        call_site_line: None,
                        call_site_column: None,
                    });
                }
            }
        }
    }
}

pub(crate) fn add_override_edges(nodes: &[CodeNode], edges: &mut Vec<CodeEdge>) {
    let mut class_methods: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for edge in edges.iter() {
        if edge.relation == EdgeRelation::DefinedIn && edge.to.starts_with("class:") {
            if let Some(method) = nodes.iter().find(|n| n.id == edge.from && n.kind == NodeKind::Function) {
                class_methods
                    .entry(edge.to.clone())
                    .or_default()
                    .push((method.name.clone(), method.id.clone()));
            }
        }
    }

    let inherits_pairs: Vec<(String, String)> = edges
        .iter()
        .filter(|e| e.relation == EdgeRelation::Inherits)
        .map(|e| (e.from.clone(), e.to.clone()))
        .collect();

    let mut new_edges = Vec::new();
    for (sub_class_id, base_class_id) in &inherits_pairs {
        let sub_methods = match class_methods.get(sub_class_id) {
            Some(m) => m,
            None => continue,
        };
        let base_methods = match class_methods.get(base_class_id) {
            Some(m) => m,
            None => continue,
        };

        for (sub_name, sub_id) in sub_methods {
            for (base_name, base_id) in base_methods {
                if sub_name == base_name && sub_id != base_id {
                    new_edges.push(CodeEdge {
                        from: base_id.clone(),
                        to: sub_id.clone(),
                        relation: EdgeRelation::Overrides,
                        weight: 0.4,
                        call_count: 1,
                        in_error_path: false,
                        confidence: 0.6,
                        call_site_line: None,
                        call_site_column: None,
                    });
                }
            }
        }
    }

    edges.extend(new_edges);
}


pub(crate) fn is_python_builtin(name: &str) -> bool {
    matches!(
        name,
        "if" | "for"
            | "while"
            | "return"
            | "print"
            | "len"
            | "range"
            | "str"
            | "int"
            | "float"
            | "list"
            | "dict"
            | "set"
            | "tuple"
            | "type"
            | "isinstance"
            | "issubclass"
            | "super"
            | "hasattr"
            | "getattr"
            | "setattr"
            | "property"
            | "staticmethod"
            | "classmethod"
            | "enumerate"
            | "zip"
            | "map"
            | "filter"
            | "sorted"
            | "reversed"
            | "any"
            | "all"
            | "min"
            | "max"
            | "sum"
            | "abs"
            | "bool"
            | "repr"
            | "hash"
            | "id"
            | "open"
            | "format"
            | "not"
            | "and"
            | "or"
            | "bytes"
            | "bytearray"
            | "memoryview"
            | "object"
            | "complex"
            | "frozenset"
            | "iter"
            | "next"
            | "callable"
            | "delattr"
            | "dir"
            | "divmod"
            | "eval"
            | "exec"
            | "globals"
            | "hex"
            | "input"
            | "locals"
            | "oct"
            | "ord"
            | "pow"
            | "round"
            | "slice"
            | "vars"
            | "chr"
            | "bin"
            | "breakpoint"
            | "compile"
            | "__import__"
            | "ValueError"
            | "TypeError"
            | "KeyError"
            | "IndexError"
            | "AttributeError"
            | "RuntimeError"
            | "Exception"
            | "NotImplementedError"
            | "StopIteration"
            | "OSError"
            | "IOError"
            | "FileNotFoundError"
            | "ImportError"
            | "AssertionError"
            | "NameError"
            | "OverflowError"
            | "ZeroDivisionError"
            | "UnicodeError"
            | "SyntaxError"
    )
}

pub(crate) fn is_stdlib(module: &str) -> bool {
    let stdlib_prefixes = [
        "os", "sys", "re", "json", "math", "io", "abc", "collections", "typing", "unittest",
        "pytest", "copy", "functools", "itertools", "pathlib", "shutil", "tempfile", "logging",
        "warnings", "inspect", "textwrap", "string", "datetime", "time", "hashlib", "base64",
        "pickle", "csv", "xml", "html", "http", "urllib", "socket", "threading",
        "multiprocessing", "subprocess", "contextlib", "enum", "dataclasses", "struct", "array",
        "queue", "heapq", "bisect", "decimal", "fractions", "random", "statistics", "operator",
        "pdb", "traceback", "dis", "ast", "token", "importlib", "pkgutil", "site", "zipimport",
        "numpy", "scipy", "matplotlib", "pandas", "setuptools", "pip", "wheel", "pkg_resources",
        "distutils",
    ];

    let first_part = module.split('.').next().unwrap_or(module);
    stdlib_prefixes.contains(&first_part)
}

#[cfg(test)]
mod tests {
    //! Tests for the Python call-resolution confidence ladder.
    //!
    //! Regression tests for ISS-043: prior to the fix, the `imported` branch in
    //! `resolve_and_add_call_edge` returned the same 0.8 confidence as `same_file`,
    //! collapsing the top two tiers of the resolution ladder. These tests assert
    //! strict ordering — `same_file > imported > same_pkg` — by driving the
    //! resolver through scenarios where exactly one tier should win, and inspecting
    //! the confidence on the produced `Calls` edge.
    use super::*;

    /// Drive `resolve_and_add_call_edge` for a single callee that lives in
    /// `defining_file` (with optional package), called from `caller_file`, and
    /// optionally imported into `caller_file`. Returns the confidence written
    /// onto the produced edge.
    fn confidence_for(
        caller_file: &str,
        caller_pkg: &str,
        defining_file: &str,
        defining_pkg: &str,
        imported_in_caller: bool,
    ) -> f32 {
        let callee_name = "do_thing";
        let caller_id = format!("func:{}:caller", caller_file);
        let callee_id = format!("func:{}:{}", defining_file, callee_name);

        let mut func_name_map: HashMap<String, Vec<String>> = HashMap::new();
        func_name_map.insert(callee_name.to_string(), vec![callee_id.clone()]);

        // file_func_ids is the set of function ids defined in the *caller's* file.
        // Same-file resolution wins iff the callee_id is also in this set.
        let mut file_func_ids: HashSet<String> = HashSet::new();
        if caller_file == defining_file {
            file_func_ids.insert(callee_id.clone());
        }

        let mut file_imported_names: HashMap<String, HashSet<String>> = HashMap::new();
        if imported_in_caller {
            let mut names = HashSet::new();
            names.insert(callee_name.to_string());
            file_imported_names.insert(caller_file.to_string(), names);
        }

        let class_init_map: HashMap<String, Vec<(String, String)>> = HashMap::new();
        let mut node_pkg_map: HashMap<String, String> = HashMap::new();
        node_pkg_map.insert(callee_id.clone(), defining_pkg.to_string());

        let mut edges: Vec<CodeEdge> = Vec::new();

        let empty_method_to_class: HashMap<String, String> = HashMap::new();
        let empty_class_parents: HashMap<String, Vec<String>> = HashMap::new();

        let py_call_ctx = PyCallCtx {
            source: b"",
            rel_path: caller_file,
            package_dir: caller_pkg,
            func_name_map: &func_name_map,
            method_to_class: &empty_method_to_class,
            class_parents: &empty_class_parents,
            file_func_ids: &file_func_ids,
            file_imported_names: &file_imported_names,
            class_init_map: &class_init_map,
            node_pkg_map: &node_pkg_map,
            class_names: &HashSet::new(),
            project_modules: &HashSet::new(),
        };

        resolve_and_add_call_edge(
            &caller_id,
            callee_name,
            &py_call_ctx,
            /* is_attribute_call = */ false,
            &mut edges,
        );

        let edge = edges
            .iter()
            .find(|e| e.relation == EdgeRelation::Calls && e.to == callee_id)
            .expect("expected a Calls edge to the resolved callee");
        edge.confidence
    }

    /// ISS-043 regression: same_file resolution must outrank imported, which
    /// must in turn outrank same_pkg. Prior to the fix, same_file and imported
    /// both produced 0.8, collapsing the ladder.
    #[test]
    fn iss_043_call_confidence_ladder_is_strictly_ordered() {
        // same_file: callee defined in the very file the caller lives in.
        let same_file = confidence_for(
            "pkg/mod.py", "pkg", "pkg/mod.py", "pkg", /* imported = */ false,
        );

        // imported: callee defined in a *different* file, but imported into
        // the caller's file. To isolate this from same_pkg, put the definer
        // in a different package directory.
        let imported = confidence_for(
            "pkg/mod.py", "pkg", "other/lib.py", "other", /* imported = */ true,
        );

        // same_pkg: callee in a sibling file in the same package directory,
        // not imported.
        let same_pkg = confidence_for(
            "pkg/mod.py", "pkg", "pkg/sibling.py", "pkg", /* imported = */ false,
        );

        assert!(
            same_file > imported,
            "same_file ({}) must be strictly greater than imported ({}) — \
             ISS-043 regression: ladder has collapsed",
            same_file,
            imported,
        );
        assert!(
            imported > same_pkg,
            "imported ({}) must be strictly greater than same_pkg ({}) — \
             ISS-043 regression: ladder has collapsed",
            imported,
            same_pkg,
        );

        // Pin the exact ladder values so accidental future edits to the
        // numerics surface immediately.
        assert_eq!(same_file, 0.8_f32, "same_file confidence drifted from 0.8");
        assert_eq!(imported, 0.75_f32, "imported confidence drifted from 0.75");
        assert_eq!(same_pkg, 0.7_f32, "same_pkg confidence drifted from 0.7");
    }
}

