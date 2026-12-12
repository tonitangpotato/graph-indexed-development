//! Rust value flow on the tree-sitter AST (ISS-102).
//!
//! Same steps and accuracy rules as the Python analysis (`python.rs`):
//! changed values → flow → use points → requirements; guessed paths are
//! candidates, unfollowed places are lost. Rust-specific parts:
//! - names are resolved by scope (`resolve`): a read belongs to a `let`,
//!   parameter, closure parameter, `for` / `match` / `if let` binding,
//!   with shadowing, so def-use is exact inside a function;
//! - a function's value is its tail expression as well as `return`;
//! - calls resolve without guessing: a unique free function, `Type::f`
//!   for a project type, `self.m(…)` in the impl; `x.m(…)` with x of unknown
//!   type follows project methods named m as candidates, and is a library
//!   call when the project defines no method m;
//! - macro arguments are token trees: `format!`-like macros are format uses,
//!   `assert!`-like ones comparisons, `vec!` a container; others are lost.
//!
//! Rules were tuned on one Rust sample only (rustledger #269); see
//! `research/bdiff-external/PLAN.md` criteria v2.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

use tree_sitter::{Parser, Tree};

use super::node::N;
use super::{added_lines, base_sources, group_uses, input_path, requirement, UseDetail, UseKind, UsePoint, ValueFlowReport};

/// Method calls that hand the receiver's value on unchanged in kind.
const PASS_METHODS: &[&str] = &[
    "clone", "to_owned", "as_ref", "as_mut", "borrow", "borrow_mut", "unwrap", "expect", "unwrap_or_default",
    "copied", "cloned", "iter", "into_iter", "iter_mut", "values", "values_mut", "as_str", "as_slice", "deref",
    "to_vec", "or_default", "or_insert", "or_insert_with", "into", "as_deref",
];
/// Methods that take an element out of a container, keyed by their first argument.
const ELEM_METHODS: &[&str] = &["get", "get_mut", "entry", "remove", "first", "last", "pop", "pop_front", "pop_back"];
/// Methods that store their (last) argument in the receiver.
const CONTAINER_WRITES: &[&str] = &["push", "push_back", "push_front", "insert", "extend", "append", "or_insert"];
/// Library methods that round or convert a number: conversion uses.
const CONVERSIONS: &[&str] = &[
    "round", "round_dp", "round_dp_with_strategy", "round_sf", "trunc", "floor", "ceil", "rescale", "normalize",
    "parse", "to_i32", "to_i64", "to_u32", "to_u64", "to_usize", "to_f32", "to_f64", "try_into", "try_from",
];
/// Iterator / Option adapters whose closure receives the receiver's elements.
const CLOSURE_METHODS: &[&str] = &[
    "map", "filter", "filter_map", "for_each", "any", "all", "find", "find_map", "flat_map", "take_while",
    "skip_while", "inspect", "position", "map_while", "and_then", "is_some_and", "max_by_key", "min_by_key",
];
/// Adapters whose result is built from their closure's result.
const RESULT_ADAPTERS: &[&str] = &[
    "map", "and_then", "filter_map", "find_map", "flat_map", "map_or", "map_or_else", "unwrap_or_else", "or_else",
    "map_while", "then", "then_some",
];
const WRAPPERS: &[&str] = &["Some", "Ok", "Err"];
const WRAP_PATHS: &[&str] = &["Box::new", "Rc::new", "Arc::new", "Cell::new", "RefCell::new", "Cow::Owned"];
const FORMAT_MACROS: &[&str] = &[
    "format", "print", "println", "eprint", "eprintln", "write", "writeln", "panic", "format_args", "debug", "info",
    "warn", "error", "trace", "unreachable", "todo", "unimplemented", "bail", "anyhow",
];
const ASSERT_MACROS: &[&str] = &["assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "debug_assert_ne", "ensure"];
const COMPARISONS: &[&str] = &["==", "!=", "<", ">", "<=", ">="];
/// Deepest key path followed (`x.a.b.c…`); deeper is reported as lost.
const MAX_KEYS: usize = 4;
/// Tracked values per run; beyond it the run stops and says so.
const MAX_VALUES: usize = 20_000;
const STATEMENTS: &[&str] = &["let_declaration", "expression_statement", "empty_statement", "line_comment", "block_comment", "attribute_item"];

struct RsFile {
    rel: String,
    src: String,
    tree: Tree,
}

#[derive(Clone)]
struct FnRef<'t> {
    qual: String,
    node: N<'t>,
    impl_ty: Option<String>,
    has_self: bool,
}

struct Index<'t> {
    files: &'t [RsFile],
    fns: HashMap<String, Vec<FnRef<'t>>>,
    /// struct / enum / trait / type alias names
    types: HashSet<String>,
    /// enum variant names
    variants: HashSet<String>,
    /// field name → structs declaring it
    field_decl: HashMap<String, Vec<String>>,
    /// (struct, field) → declared type text
    field_types: HashMap<(String, String), String>,
    /// field reads (`x.f`, not a method call, not written) by field name
    field_loads: HashMap<String, Vec<(N<'t>, usize)>>,
    /// call sites by callee name (`f(…)`, `a::f(…)`, `x.f(…)`)
    calls: HashMap<String, Vec<N<'t>>>,
    /// crate names (underscored) and module names of the project
    crates: HashSet<String>,
    modules: HashSet<String>,
}

fn load_files(root: &Path) -> (Vec<RsFile>, HashSet<String>) {
    let mut paths = Vec::new();
    let mut crates = HashSet::new();
    let skip = |n: &str| matches!(n, ".git" | "target" | "tests" | "benches" | "examples" | "node_modules") || n.starts_with('.');
    for e in walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !(e.file_type().is_dir() && skip(e.file_name().to_str().unwrap_or(""))))
        .filter_map(|e| e.ok())
    {
        let name = e.file_name().to_str().unwrap_or("");
        if !e.file_type().is_file() {
            continue;
        }
        if name.ends_with(".rs") {
            paths.push(e.into_path());
        } else if name == "Cargo.toml" {
            if let Ok(t) = std::fs::read_to_string(e.path()) {
                let mut in_pkg = false;
                for line in t.lines() {
                    let l = line.trim();
                    if l.starts_with('[') {
                        in_pkg = l == "[package]" || l == "[lib]";
                    } else if in_pkg && l.starts_with("name") {
                        if let Some(v) = l.split('=').nth(1) {
                            crates.insert(v.trim().trim_matches('"').replace('-', "_"));
                        }
                    }
                }
            }
        }
    }
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_rust::LANGUAGE.into()).is_err() {
        return (Vec::new(), crates);
    }
    let mut out = Vec::new();
    for p in paths {
        let Ok(src) = std::fs::read_to_string(&p) else { continue };
        let Some(tree) = parser.parse(&src, None) else { continue };
        let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
        out.push(RsFile { rel, src, tree });
    }
    (out, crates)
}

// ── small node helpers ─────────────────────────────────────────────────────

fn is_comment(k: &str) -> bool {
    matches!(k, "line_comment" | "block_comment" | "comment" | "attribute_item" | "inner_attribute_item")
}

/// The expression a block evaluates to (its last expression without `;`).
fn tail_of<'t>(block: N<'t>) -> Option<N<'t>> {
    let last = block.kids().into_iter().rev().find(|c| !is_comment(c.kind()))?;
    (!STATEMENTS.contains(&last.kind()) && !last.kind().ends_with("_item")).then_some(last)
}

/// `a.m(…)` / `a.m::<T>(…)`: (receiver, method name node) of a method call.
fn method_call<'t>(call: N<'t>) -> Option<(N<'t>, N<'t>)> {
    if !call.is("call_expression") {
        return None;
    }
    let mut f = call.field("function")?;
    if f.is("generic_function") {
        f = f.field("function")?;
    }
    if !f.is("field_expression") {
        return None;
    }
    Some((f.field("value")?, f.field("field")?))
}

/// The call whose method is the field expression `fe`, if any.
fn call_of_method<'t>(fe: N<'t>) -> Option<N<'t>> {
    let mut p = fe.parent()?;
    if p.is("generic_function") {
        p = p.parent()?;
    }
    (p.is("call_expression") && method_call(p).is_some_and(|(r, _)| fe.field("value") == Some(r))).then_some(p)
}

fn call_args<'t>(call: N<'t>) -> Vec<N<'t>> {
    call.field("arguments").map(|a| a.kids().into_iter().filter(|c| !is_comment(c.kind())).collect()).unwrap_or_default()
}

fn unary_op(n: N<'_>) -> &'static str {
    n.n.child(0).map(|c| c.kind()).unwrap_or("")
}

fn binary_op(n: N<'_>) -> &'static str {
    n.n.child_by_field_name("operator").map(|c| c.kind()).unwrap_or("")
}

/// Wrappers that pass a value through unchanged in kind.
fn is_transparent(p: N<'_>) -> bool {
    match p.kind() {
        "reference_expression" | "try_expression" | "await_expression" => true,
        "unary_expression" => matches!(unary_op(p), "*" | "-"),
        _ => false,
    }
}

fn first_upper(s: &str) -> bool {
    s.starts_with(|c: char| c.is_uppercase())
}

// ── index ───────────────────────────────────────────────────────────────────

impl<'t> Index<'t> {
    fn new(files: &'t [RsFile], crates: HashSet<String>) -> Self {
        let mut idx = Index {
            files,
            fns: HashMap::new(),
            types: HashSet::new(),
            variants: HashSet::new(),
            field_decl: HashMap::new(),
            field_types: HashMap::new(),
            field_loads: HashMap::new(),
            calls: HashMap::new(),
            crates,
            modules: HashSet::new(),
        };
        for f in files {
            for seg in f.rel.trim_end_matches(".rs").split('/') {
                if !matches!(seg, "src" | "lib" | "main" | "mod" | "crates") {
                    idx.modules.insert(seg.replace('-', "_"));
                }
            }
        }
        for (fi, file) in files.iter().enumerate() {
            let root = N { f: fi, n: file.tree.root_node() };
            for (seq, n) in root.preorder().into_iter().enumerate() {
                match n.kind() {
                    "function_item" | "function_signature_item" => {
                        let Some(name) = n.field("name").map(|x| idx.text(x).to_string()) else { continue };
                        if n.is("function_signature_item") {
                            continue;
                        }
                        let impl_ty = idx.impl_type_of(n);
                        let has_self = n.field("parameters").is_some_and(|ps| ps.kids().iter().any(|p| p.is("self_parameter")));
                        let qual = match &impl_ty {
                            Some(t) => format!("{t}::{name}"),
                            None => name.clone(),
                        };
                        idx.fns.entry(name).or_default().push(FnRef { qual, node: n, impl_ty, has_self });
                    }
                    "struct_item" | "enum_item" | "trait_item" | "type_item" | "union_item" => {
                        if let Some(name) = n.field("name") {
                            let name = idx.text(name).to_string();
                            if n.is("struct_item") || n.is("union_item") {
                                if let Some(body) = n.field("body").filter(|b| b.is("field_declaration_list")) {
                                    for fd in body.kids().into_iter().filter(|k| k.is("field_declaration")) {
                                        if let Some(fname) = fd.field("name") {
                                            let fname = idx.text(fname).to_string();
                                            if let Some(ft) = fd.field("type") {
                                                idx.field_types.insert((name.clone(), fname.clone()), idx.text(ft).to_string());
                                            }
                                            idx.field_decl.entry(fname).or_default().push(name.clone());
                                        }
                                    }
                                }
                            }
                            idx.types.insert(name);
                        }
                    }
                    "enum_variant" => {
                        if let Some(vn) = n.field("name") {
                            let vname = idx.text(vn).to_string();
                            if let Some(body) = n.field("body").filter(|b| b.is("field_declaration_list")) {
                                for fd in body.kids().into_iter().filter(|k| k.is("field_declaration")) {
                                    if let Some(fname) = fd.field("name") {
                                        idx.field_decl.entry(idx.text(fname).to_string()).or_default().push(vname.clone());
                                    }
                                }
                            }
                            idx.variants.insert(vname);
                        }
                    }
                    "field_expression" => {
                        let Some(fld) = n.field("field") else { continue };
                        if call_of_method(n).is_some() || idx.is_write_target(n) {
                            continue;
                        }
                        idx.field_loads.entry(idx.text(fld).to_string()).or_default().push((n, seq));
                    }
                    "call_expression" => {
                        if let Some(name) = idx.callee_name(n) {
                            idx.calls.entry(name).or_default().push(n);
                        }
                    }
                    _ => {}
                }
            }
        }
        idx
    }

    fn text(&self, n: N<'t>) -> &'t str {
        n.n.utf8_text(self.files[n.f].src.as_bytes()).unwrap_or("")
    }

    fn rel(&self, n: N<'t>) -> &'t str {
        &self.files[n.f].rel
    }

    fn short(&self, n: N<'t>, max: usize) -> String {
        let s = self.text(n).split_whitespace().collect::<Vec<_>>().join(" ");
        if s.chars().count() <= max {
            s
        } else {
            let mut t: String = s.chars().take(max - 1).collect();
            t.push('…');
            t
        }
    }

    /// The type an `impl` (or trait) block containing `n` is for.
    fn impl_type_of(&self, n: N<'t>) -> Option<String> {
        let mut p = n.n.parent();
        while let Some(x) = p {
            match x.kind() {
                "impl_item" => {
                    let ty = n.wrap(x).field("type")?;
                    let base = if ty.is("generic_type") { ty.field("type")? } else { ty };
                    let t = self.text(base);
                    return Some(t.rsplit("::").next().unwrap_or(t).to_string());
                }
                "trait_item" => return n.wrap(x).field("name").map(|t| self.text(t).to_string()),
                "function_item" => return None,
                _ => {}
            }
            p = x.parent();
        }
        None
    }

    /// The callee's last name: `f(…)` → f, `a::f(…)` → f, `x.f(…)` → f.
    fn callee_name(&self, call: N<'t>) -> Option<String> {
        let mut f = call.field("function")?;
        if f.is("generic_function") {
            f = f.field("function")?;
        }
        match f.kind() {
            "identifier" => Some(self.text(f).to_string()),
            "scoped_identifier" => f.field("name").map(|x| self.text(x).to_string()),
            "field_expression" => f.field("field").map(|x| self.text(x).to_string()),
            _ => None,
        }
    }

    /// Is `n` (an identifier / field / index expression) the place being
    /// written by an assignment (climbing through `*`, `[…]` and fields)?
    fn is_write_target(&self, n: N<'t>) -> bool {
        let mut c = n;
        loop {
            let Some(p) = c.parent() else { return false };
            match p.kind() {
                "assignment_expression" | "compound_assignment_expr" => return p.field("left") == Some(c),
                "index_expression" if p.kids().first() == Some(&c) => c = p,
                "field_expression" if p.field("value") == Some(c) && call_of_method(p).is_none() => c = p,
                "unary_expression" if unary_op(p) == "*" => c = p,
                _ => return false,
            }
        }
    }

    /// A constant key (`"k"`, `0`) or `*`.
    fn key_of(&self, k: Option<N<'t>>) -> String {
        let Some(mut k) = k else { return "*".into() };
        while k.is("reference_expression") {
            match k.field("value") {
                Some(v) => k = v,
                None => break,
            }
        }
        match k.kind() {
            "string_literal" => k.kids().into_iter().find(|c| c.is("string_content")).map(|c| self.text(c).to_string()).unwrap_or_default(),
            "integer_literal" => self.text(k).to_string(),
            _ => "*".into(),
        }
    }
}

// ── name resolution (def-use inside a function) ────────────────────────────

const PATTERN_KINDS: &[&str] = &[
    "tuple_pattern", "tuple_struct_pattern", "struct_pattern", "field_pattern", "ref_pattern", "mut_pattern",
    "reference_pattern", "slice_pattern", "or_pattern", "captured_pattern", "match_pattern", "remaining_field_pattern",
];

impl<'t> Index<'t> {
    /// The binding identifiers a pattern introduces (`x`, `(a, b)`,
    /// `Some(&s)`, `S { f, g: h }`, `x @ 1..`). Capitalised names are
    /// variants / constants, not bindings.
    fn pattern_bindings(&self, pat: N<'t>, out: &mut Vec<N<'t>>) {
        match pat.kind() {
            "identifier" => {
                if !first_upper(self.text(pat)) {
                    out.push(pat);
                }
            }
            "shorthand_field_identifier" => out.push(pat),
            "scoped_identifier" | "_" | "self" => {}
            "tuple_struct_pattern" | "struct_pattern" => {
                let ty = pat.field("type");
                for k in pat.kids() {
                    if Some(k) != ty {
                        self.pattern_bindings(k, out);
                    }
                }
            }
            "field_pattern" => match pat.field("pattern") {
                Some(p) => self.pattern_bindings(p, out),
                None => {
                    if let Some(nm) = pat.field("name") {
                        out.push(nm);
                    }
                }
            },
            k if PATTERN_KINDS.contains(&k) => {
                for c in pat.kids() {
                    self.pattern_bindings(c, out);
                }
            }
            _ => {}
        }
    }

    fn binds(&self, pat: Option<N<'t>>, name: &str) -> Option<N<'t>> {
        let mut out = Vec::new();
        self.pattern_bindings(pat?, &mut out);
        out.into_iter().rev().find(|b| self.text(*b) == name)
    }

    /// Is this identifier in a binding position (a pattern), not a read?
    fn in_pattern(&self, n: N<'t>) -> bool {
        let mut c = n;
        loop {
            let Some(p) = c.parent() else { return false };
            match p.kind() {
                "let_declaration" | "for_expression" | "let_condition" => return p.field("pattern") == Some(c),
                "parameter" => return p.field("pattern") == Some(c),
                "closure_parameters" => return true,
                "match_arm" => return p.field("pattern") == Some(c),
                "field_pattern" if p.field("name") == Some(c) => return true,
                k if PATTERN_KINDS.contains(&k) => c = p,
                _ => return false,
            }
        }
    }

    /// An identifier (or `self`) that reads a variable.
    fn is_var_read(&self, n: N<'t>) -> bool {
        if n.is("self") {
            return true;
        }
        if !n.is("identifier") {
            return false;
        }
        let Some(p) = n.parent() else { return false };
        let is_field = |f: &str| p.n.child_by_field_name(f).map(|x| x.id()) == Some(n.n.id());
        match p.kind() {
            "scoped_identifier" | "scoped_type_identifier" | "use_declaration" | "use_list" | "use_as_clause"
            | "scoped_use_list" | "macro_rule" | "attribute" | "meta_item" | "lifetime" | "label" => false,
            "macro_invocation" if is_field("macro") => false,
            "function_item" | "struct_item" | "enum_item" | "mod_item" | "const_item" | "static_item" | "type_item"
            | "enum_variant" | "trait_item" | "function_signature_item" => !is_field("name"),
            _ => !self.in_pattern(n) && !(p.is("call_expression") && is_field("function") && first_upper(self.text(n))),
        }
    }

    /// The binding a read identifier refers to: a `let`, parameter, closure
    /// parameter, `for` / `match` / `if let` / `while let` binding, honouring
    /// shadowing. `self` resolves to the method's self parameter. None =
    /// not a local (a static, a function, or unresolvable).
    fn resolve(&self, id: N<'t>) -> Option<N<'t>> {
        let name = self.text(id);
        let mut cur = id;
        while let Some(p) = cur.parent() {
            match p.kind() {
                "block" => {
                    let kids = p.kids();
                    let pos = kids.iter().position(|k| *k == cur).unwrap_or(kids.len());
                    for st in kids[..pos].iter().rev() {
                        if st.is("let_declaration") {
                            if let Some(b) = self.binds(st.field("pattern"), name) {
                                return Some(b);
                            }
                        }
                    }
                }
                "function_item" | "closure_expression" => {
                    let ps = p.field("parameters")?;
                    for prm in ps.kids() {
                        if prm.is("self_parameter") && name == "self" {
                            return Some(prm);
                        }
                        let pat = if prm.is("parameter") { prm.field("pattern") } else { Some(prm) };
                        if let Some(b) = self.binds(pat, name) {
                            return Some(b);
                        }
                    }
                    if p.is("function_item") {
                        return None;
                    }
                }
                "for_expression" if p.field("body") == Some(cur) => {
                    if let Some(b) = self.binds(p.field("pattern"), name) {
                        return Some(b);
                    }
                }
                "match_arm" if p.field("pattern") != Some(cur) => {
                    if let Some(b) = self.binds(p.field("pattern"), name) {
                        return Some(b);
                    }
                }
                "if_expression" | "while_expression" if p.field("condition") != Some(cur) => {
                    if let Some(b) = self.cond_binds(p.field("condition"), name) {
                        return Some(b);
                    }
                }
                "let_chain" => {
                    let kids = p.kids();
                    let pos = kids.iter().position(|k| *k == cur).unwrap_or(0);
                    for c in kids[..pos].iter().rev() {
                        if let Some(b) = self.cond_binds(Some(*c), name) {
                            return Some(b);
                        }
                    }
                }
                "source_file" | "mod_item" | "impl_item" | "trait_item" => return None,
                _ => {}
            }
            cur = p;
        }
        None
    }

    fn cond_binds(&self, cond: Option<N<'t>>, name: &str) -> Option<N<'t>> {
        let cond = cond?;
        match cond.kind() {
            "let_condition" => self.binds(cond.field("pattern"), name),
            "let_chain" => cond.kids().into_iter().rev().find_map(|c| self.cond_binds(Some(c), name)),
            _ => None,
        }
    }

    /// The function (or closure-free scope) a binding lives in.
    fn scope_fn(&self, n: N<'t>) -> N<'t> {
        let mut p = n.n.parent();
        while let Some(x) = p {
            if x.kind() == "function_item" {
                return n.wrap(x);
            }
            p = x.parent();
        }
        let mut root = n.n;
        while let Some(x) = root.parent() {
            root = x;
        }
        n.wrap(root)
    }
}

// ── types (only where the source says them) ────────────────────────────────

/// `&mut a::Vec<b::T>` → `Vec<b::T>` with paths dropped from the head.
fn strip_ref(t: &str) -> &str {
    let mut t = t.trim();
    loop {
        if let Some(r) = t.strip_prefix('&') {
            t = r.trim_start();
            if t.starts_with('\'') {
                t = t.split_once(' ').map(|x| x.1).unwrap_or(t).trim_start();
            }
        } else if let Some(r) = t.strip_prefix("mut ") {
            t = r.trim_start();
        } else {
            return t;
        }
    }
}

/// The head type name: `&Vec<T>` → `Vec`, `a::B` → `B`, `[T]` → `[]`.
fn base_type(t: &str) -> String {
    let t = strip_ref(t);
    if t.starts_with('[') {
        return "[]".into();
    }
    let head = t.split('<').next().unwrap_or(t).trim();
    head.rsplit("::").next().unwrap_or(head).to_string()
}

/// Top-level comma-separated parts of `A<x, y>` → [x, y] or `(x, y)` → [x, y].
fn type_args(t: &str) -> Vec<String> {
    let t = strip_ref(t);
    let inner = if let Some(r) = t.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        r
    } else {
        match (t.find('<'), t.rfind('>')) {
            (Some(a), Some(b)) if a < b => &t[a + 1..b],
            _ => return Vec::new(),
        }
    };
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                out.push(inner[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = inner[start..].trim();
    if !last.is_empty() {
        out.push(last.to_string());
    }
    out
}

/// The element type of a container / wrapper: `Vec<T>`, `[T]`, `[T; N]`,
/// `Option<T>`, `Box<T>` … → `T`.
fn elem_type(t: &str) -> Option<String> {
    let t = strip_ref(t);
    if let Some(inner) = t.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        return Some(inner.split(';').next().unwrap_or(inner).trim().to_string());
    }
    let b = base_type(t);
    if matches!(b.as_str(), "HashMap" | "BTreeMap" | "IndexMap" | "FxHashMap" | "AHashMap") {
        let args = type_args(t);
        if args.len() == 2 {
            return Some(format!("({}, {})", args[0], args[1]));
        }
        return None;
    }
    if !matches!(b.as_str(), "Vec" | "VecDeque" | "Option" | "Box" | "Rc" | "Arc" | "RefCell" | "Cell" | "SmallVec" | "BTreeSet" | "HashSet") {
        return None;
    }
    let open = t.find('<')?;
    let inner = &t[open + 1..t.rfind('>')?];
    // first top-level argument
    let mut depth = 0;
    for (i, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => return Some(inner[..i].trim().to_string()),
            _ => {}
        }
    }
    Some(inner.trim().to_string())
}

impl<'t> Index<'t> {
    /// The declared type text of a binding, when the source states it: a
    /// typed parameter, `self` (the impl type), `let x: T`, or `let x = e`
    /// with e's type known (see `type_of_expr`). No inference beyond that.
    fn type_of_binding(&self, b: N<'t>) -> Option<String> {
        if b.is("self_parameter") {
            return self.impl_type_of(b);
        }
        let mut c = b;
        // positions inside tuple patterns, outermost last: `(a, (b, c))`
        let mut path: Vec<usize> = Vec::new();
        let pick = |mut t: String, path: &[usize]| -> Option<String> {
            for &i in path.iter().rev() {
                t = type_args(&t).get(i)?.clone();
            }
            Some(t)
        };
        while let Some(p) = c.parent() {
            if p.is("tuple_pattern") {
                path.push(p.kids().iter().position(|k| *k == c)?);
                c = p;
                continue;
            }
            match p.kind() {
                "parameter" => {
                    return (p.field("pattern") == Some(c)).then(|| p.field("type").map(|t| self.text(t).to_string())).flatten().and_then(|t| pick(t, &path))
                }
                "let_declaration" => {
                    if p.field("pattern") != Some(c) {
                        return None;
                    }
                    if let Some(t) = p.field("type") {
                        return pick(self.text(t).to_string(), &path);
                    }
                    return p.field("value").and_then(|v| self.type_of_expr(v)).and_then(|t| pick(t, &path));
                }
                // `for x in &v` / `for x in v.iter()`: the element type of v
                "for_expression" => {
                    if p.field("pattern") != Some(c) {
                        return None;
                    }
                    let mut it = p.field("value")?;
                    while let Some((recv, m)) = method_call(it).filter(|(_, m)| matches!(self.text(*m), "iter" | "iter_mut" | "into_iter")) {
                        let _ = m;
                        it = recv;
                    }
                    return pick(elem_type(&self.type_of_expr(it)?)?, &path);
                }
                "mut_pattern" | "ref_pattern" | "reference_pattern" => c = p,
                _ => return None,
            }
        }
        None
    }

    /// The declared type of `Struct.field`.
    fn field_type(&self, owner: &str, field: &str) -> Option<String> {
        let t = self.field_types.get(&(owner.to_string(), field.to_string()))?;
        Some(t.clone())
    }

    /// The type text of an expression, from declarations only.
    fn type_of_expr(&self, e: N<'t>) -> Option<String> {
        match e.kind() {
            "self" => self.impl_type_of(e),
            "identifier" => self.resolve(e).and_then(|b| self.type_of_binding(b)),
            "reference_expression" | "parenthesized_expression" => self.type_of_expr(e.field("value").or_else(|| e.kids().into_iter().next())?),
            "unary_expression" if unary_op(e) == "*" => self.type_of_expr(e.kids().into_iter().next()?),
            "try_expression" => elem_type(&self.type_of_expr(e.kids().into_iter().next()?)?),
            "struct_expression" => {
                let t = self.text(e.field("name")?);
                let t = t.rsplit("::").next().unwrap_or(t);
                if t == "Self" {
                    self.impl_type_of(e)
                } else {
                    Some(t.to_string())
                }
            }
            "field_expression" => {
                if call_of_method(e).is_some() {
                    return None;
                }
                let owner = base_type(&self.type_of_expr(e.field("value")?)?);
                self.field_type(&owner, self.text(e.field("field")?))
            }
            "index_expression" => elem_type(&self.type_of_expr(e.kids().into_iter().next()?)?),
            "call_expression" => {
                if let Some((recv, m)) = method_call(e) {
                    let m = self.text(m);
                    let rt = self.type_of_expr(recv);
                    return match m {
                        "clone" | "to_owned" | "as_ref" | "as_mut" | "borrow" | "borrow_mut" => rt,
                        "unwrap" | "expect" | "unwrap_or_default" => elem_type(&rt?),
                        _ => {
                            let ty = base_type(&rt?);
                            let f = self.fns.get(m)?.iter().find(|r| r.impl_ty.as_deref() == Some(ty.as_str()))?.clone();
                            self.return_type(&f, &ty)
                        }
                    };
                }
                let f = e.field("function")?;
                if let Callees::Exact(fs) = self.callees(e) {
                    if let [fr] = fs.as_slice() {
                        if fr.impl_ty.is_none() {
                            return self.return_type(fr, "");
                        }
                    }
                }
                if !f.is("scoped_identifier") {
                    return None;
                }
                let path = self.text(f.field("path")?);
                let ty = path.rsplit("::").next().unwrap_or(path);
                let ty = if ty == "Self" { self.impl_type_of(e)? } else { ty.to_string() };
                let name = self.text(f.field("name")?);
                let fr = self.fns.get(name)?.iter().find(|r| r.impl_ty.as_deref() == Some(ty.as_str()))?.clone();
                self.return_type(&fr, &ty)
            }
            _ => None,
        }
    }

    /// A function's declared return type, `Self` replaced by its impl type.
    fn return_type(&self, f: &FnRef<'t>, impl_ty: &str) -> Option<String> {
        let rt = self.text(f.node.field("return_type")?);
        Some(if base_type(rt) == "Self" { impl_ty.to_string() } else { rt.to_string() })
    }

    /// The project type name of a receiver, or None.
    fn type_of_receiver(&self, r: N<'t>) -> Option<String> {
        let t = base_type(&self.type_of_expr(r)?);
        self.is_project_type(&t).then_some(t)
    }

    fn is_project_type(&self, t: &str) -> bool {
        self.types.contains(t)
    }
}

// ── calls ───────────────────────────────────────────────────────────────────

/// How a call's target was found.
enum Callees<'t> {
    /// named without guessing
    Exact(Vec<FnRef<'t>>),
    /// decided at run time (or receiver type unknown): every project
    /// function of that name
    Candidates(Vec<FnRef<'t>>),
    /// outside the project (std or another crate)
    External,
    /// `Some(x)`, `Box::new(x)`, a tuple struct / variant: wraps the value
    Wrap,
    /// a closure or function value held in a variable
    Dynamic,
}

impl<'t> Index<'t> {
    fn fns_named(&self, name: &str, pred: impl Fn(&FnRef<'t>) -> bool) -> Vec<FnRef<'t>> {
        self.fns.get(name).into_iter().flatten().filter(|f| pred(f)).cloned().collect()
    }

    fn callees(&self, call: N<'t>) -> Callees<'t> {
        let Some(mut f) = call.field("function") else { return Callees::Dynamic };
        if f.is("generic_function") {
            match f.field("function") {
                Some(x) => f = x,
                None => return Callees::Dynamic,
            }
        }
        match f.kind() {
            "identifier" => {
                let name = self.text(f);
                if WRAPPERS.contains(&name) || self.variants.contains(name) || (first_upper(name) && self.types.contains(name)) {
                    return Callees::Wrap;
                }
                if self.resolve(f).is_some() {
                    return Callees::Dynamic;
                }
                let free = self.fns_named(name, |r| r.impl_ty.is_none());
                match free.len() {
                    0 => Callees::External,
                    1 => Callees::Exact(free),
                    _ => Callees::Candidates(free),
                }
            }
            "scoped_identifier" => {
                let name = f.field("name").map(|n| self.text(n)).unwrap_or("");
                let path = f.field("path").map(|p| self.text(p)).unwrap_or("");
                let full = format!("{path}::{name}");
                if WRAP_PATHS.contains(&full.as_str()) || self.variants.contains(name) {
                    return Callees::Wrap;
                }
                let first = path.split("::").next().unwrap_or("");
                let last = path.rsplit("::").next().unwrap_or("");
                let ty = if last == "Self" { self.impl_type_of(call) } else { Some(last.to_string()) };
                if let Some(ty) = ty.filter(|t| self.is_project_type(t)) {
                    let m = self.fns_named(name, |r| r.impl_ty.as_deref() == Some(ty.as_str()));
                    return if m.is_empty() { Callees::External } else { Callees::Exact(m) };
                }
                let project_path = matches!(first, "crate" | "self" | "super") || self.crates.contains(first) || self.modules.contains(first);
                if !project_path {
                    return Callees::External;
                }
                let free = self.fns_named(name, |r| r.impl_ty.is_none());
                match free.len() {
                    0 => Callees::External,
                    1 => Callees::Exact(free),
                    _ => Callees::Candidates(free),
                }
            }
            "field_expression" => {
                let name = f.field("field").map(|n| self.text(n)).unwrap_or("");
                let recv = f.field("value");
                if let Some(ty) = recv.and_then(|r| self.type_of_receiver(r)) {
                    let m = self.fns_named(name, |r| r.has_self && r.impl_ty.as_deref() == Some(ty.as_str()));
                    if !m.is_empty() {
                        return Callees::Exact(m);
                    }
                }
                let m = self.fns_named(name, |r| r.has_self);
                if m.is_empty() {
                    Callees::External
                } else if m.len() <= 20 {
                    Callees::Candidates(m)
                } else {
                    Callees::Dynamic
                }
            }
            _ => Callees::Dynamic,
        }
    }

    /// The binding (parameter pattern identifier, or the self parameter) of
    /// `fun` that receives argument `arg` of `call`.
    fn param_for(&self, fun: &FnRef<'t>, call: N<'t>, arg: N<'t>) -> Option<N<'t>> {
        let ps: Vec<N<'t>> = fun.node.field("parameters")?.kids().into_iter().filter(|p| !is_comment(p.kind())).collect();
        let self_p = ps.iter().copied().find(|p| p.is("self_parameter"));
        let others: Vec<N<'t>> = ps.into_iter().filter(|p| !p.is("self_parameter")).collect();
        let args = call_args(call);
        let i = args.iter().position(|a| *a == arg)?;
        let is_method_syntax = method_call(call).is_some();
        let idx = if fun.has_self && !is_method_syntax {
            if i == 0 {
                return self_p;
            }
            i - 1
        } else {
            i
        };
        let p = others.get(idx)?;
        let mut out = Vec::new();
        self.pattern_bindings(p.field("pattern").unwrap_or(*p), &mut out);
        out.into_iter().next()
    }
}

// ── values ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum VKind {
    /// a variable binding (let, parameter, pattern), from a line on
    Local,
    /// a struct field, by owner type (when known) and name
    Field,
    /// a function's result, at its call sites
    Return,
    /// an element / derived expression, classified in place
    Expr,
}

impl VKind {
    fn label(self) -> &'static str {
        match self {
            VKind::Local => "local",
            VKind::Field => "field",
            VKind::Return => "return",
            VKind::Expr => "expr",
        }
    }
}

#[derive(Clone)]
struct Value<'t> {
    kind: VKind,
    name: String,
    /// Local: the binding identifier (or self parameter)
    bind: Option<N<'t>>,
    /// Field: the struct that declares it, when known
    owner: Option<String>,
    /// Return: the function
    fun: Option<N<'t>>,
    /// Local: reads before this line are of an earlier value
    from_line: usize,
    rel: String,
    line: usize,
    via: Vec<String>,
    keys: Vec<String>,
    /// the calls through which the value entered the functions it is in,
    /// innermost last: a return goes back to that call only
    ctx: Vec<N<'t>>,
}

type VKey = (VKind, String, Option<(usize, usize)>, Option<String>, Option<(usize, usize)>, usize, Vec<String>, bool, Vec<(usize, usize)>);

impl<'t> Value<'t> {
    fn new(kind: VKind, name: impl Into<String>, rel: &str, line: usize, via: Vec<String>) -> Self {
        Value { kind, name: name.into(), bind: None, owner: None, fun: None, from_line: 0, rel: rel.into(), line, via, keys: Vec::new(), ctx: Vec::new() }
    }
    fn with_keys(mut self, keys: Vec<String>) -> Self {
        self.keys = keys;
        self
    }
    fn key(&self) -> VKey {
        let id = |n: &Option<N<'t>>| n.map(|n| (n.f, n.n.id()));
        (self.kind, self.name.clone(), id(&self.bind), self.owner.clone(), id(&self.fun), self.from_line, self.keys.clone(), self.candidate(), ctx_ids(&self.ctx))
    }
    fn candidate(&self) -> bool {
        self.via.iter().any(|s| s.contains("[candidate]"))
    }
    /// The value as a callee's parameter, entered from `call` while `from`
    /// was being followed.
    fn entered(mut self, from: &Value<'t>, call: N<'t>) -> Self {
        self.ctx = push_ctx(&from.ctx, call);
        self
    }
}

/// Calls remembered per value; past this the outermost is forgotten and a
/// return from that depth goes back to every caller (sound, less precise).
const MAX_CTX: usize = 3;

fn push_ctx<'t>(ctx: &[N<'t>], call: N<'t>) -> Vec<N<'t>> {
    let mut c = ctx.to_vec();
    c.push(call);
    if c.len() > MAX_CTX {
        c.remove(0);
    }
    c
}

fn ctx_ids(ctx: &[N<'_>]) -> Vec<(usize, usize)> {
    ctx.iter().map(|c| (c.f, c.n.id())).collect()
}

enum R<'t> {
    Use(UseKind, UseDetail, Option<Value<'t>>),
    Flow(Value<'t>),
    Lost(String),
    /// an element taken out of the value at this node, by this key
    Elem(N<'t>, Value<'t>, String),
}

fn detail(at: &str, expr: String) -> UseDetail {
    UseDetail { at: at.to_string(), expr, ..Default::default() }
}

impl<'t> Index<'t> {
    fn local(&self, b: N<'t>, from: N<'t>, via: Vec<String>) -> Value<'t> {
        let mut v = Value::new(VKind::Local, self.text(b), self.rel(b), from.line(), via);
        v.bind = Some(b);
        v.from_line = from.line();
        v
    }

    fn field_value(&self, owner: Option<String>, name: &str, at: N<'t>, via: Vec<String>) -> Value<'t> {
        let owner = owner.or_else(|| self.field_decl.get(name).filter(|d| d.len() == 1).map(|d| d[0].clone()));
        let mut v = Value::new(VKind::Field, name, self.rel(at), at.line(), via);
        v.owner = owner;
        v
    }

    fn return_value(&self, fun: N<'t>, at: N<'t>, via: Vec<String>) -> Value<'t> {
        let name = fun.field("name").map(|n| self.text(n)).unwrap_or("");
        let mut v = Value::new(VKind::Return, name, self.rel(at), at.line(), via);
        v.fun = Some(fun);
        v
    }

    /// The values written by storing into place `t` (an assignment's left
    /// side, a container written through a method): a local from here on,
    /// a field, or a container (`m[k]`, `*m.entry(k).or_default()`) as an
    /// element `*` of its root variable.
    fn place_values(&self, t: N<'t>, at: N<'t>, via: &[String]) -> Vec<Value<'t>> {
        match t.kind() {
            "identifier" | "self" => match self.resolve(t) {
                Some(b) => vec![self.local(b, at, via.to_vec())],
                None => Vec::new(),
            },
            "field_expression" if call_of_method(t).is_none() => {
                let name = t.field("field").map(|f| self.text(f)).unwrap_or("");
                let owner = t.field("value").and_then(|r| self.type_of_receiver(r));
                vec![self.field_value(owner, name, at, via.to_vec())]
            }
            "unary_expression" | "reference_expression" | "index_expression" | "call_expression" | "field_expression" => {
                // into a container: the root variable's elements
                let mut r = t;
                loop {
                    let next = match r.kind() {
                        "unary_expression" | "reference_expression" | "parenthesized_expression" => r.kids().into_iter().next(),
                        "index_expression" => r.kids().into_iter().next(),
                        "call_expression" => method_call(r).map(|(recv, _)| recv),
                        "field_expression" => r.field("value"),
                        _ => None,
                    };
                    match next {
                        Some(n) => r = n,
                        None => break,
                    }
                }
                if r == t {
                    return Vec::new();
                }
                self.place_values(r, at, via).into_iter().map(|v| v.with_keys(vec!["*".into()])).collect()
            }
            _ => Vec::new(),
        }
    }

    fn where_of(&self, v: &Value<'t>) -> String {
        format!("{}:{}", v.rel, v.line)
    }
}

// ── 1. changed values ──────────────────────────────────────────────────────

impl<'t> Index<'t> {
    /// The function whose result `e` is, when `e` is in tail position
    /// (through `if` / `else` / `match` arms and nested blocks).
    fn result_of(&self, e: N<'t>) -> Option<N<'t>> {
        let mut c = e;
        loop {
            let p = c.parent()?;
            match p.kind() {
                "block" if tail_of(p) == Some(c) => c = p,
                "function_item" if p.field("body") == Some(c) => return Some(p),
                "if_expression" if p.field("condition") != Some(c) => c = p,
                "else_clause" => c = p,
                "match_arm" if p.field("value") == Some(c) => c = p,
                "match_block" => c = p,
                "match_expression" if p.field("body") == Some(c) => c = p,
                "unsafe_block" | "expression_statement" if p.is("unsafe_block") => c = p,
                "return_expression" => return Some(self.scope_fn(p)).filter(|f| f.is("function_item")),
                _ => return None,
            }
        }
    }

    fn changed_values(&self, diff: &str) -> Vec<Value<'t>> {
        let mut vals = Vec::new();
        for (dp, lines) in added_lines(diff) {
            let Some(f) = (0..self.files.len())
                .filter(|&f| dp == self.files[f].rel || dp.ends_with(&format!("/{}", self.files[f].rel)))
                .max_by_key(|&f| self.files[f].rel.len())
            else {
                continue;
            };
            let root = N { f, n: self.files[f].tree.root_node() };
            for n in root.preorder() {
                if !lines.contains(&n.line()) || self.in_test(n) {
                    continue;
                }
                let via = || vec![format!("changed: {}", self.short(n, 70))];
                match n.kind() {
                    "let_declaration" => {
                        let mut bs = Vec::new();
                        if let Some(p) = n.field("pattern") {
                            self.pattern_bindings(p, &mut bs);
                        }
                        for b in bs {
                            vals.push(self.local(b, n, via()));
                        }
                    }
                    "assignment_expression" | "compound_assignment_expr" => {
                        if let Some(l) = n.field("left") {
                            vals.extend(self.place_values(l, n, &via()));
                        }
                    }
                    "return_expression" => {
                        let fun = self.scope_fn(n);
                        if fun.is("function_item") && !n.kids().is_empty() {
                            vals.push(self.return_value(fun, n, via()));
                        }
                    }
                    "call_expression" => {
                        if let Some((recv, m)) = method_call(n) {
                            if CONTAINER_WRITES.contains(&self.text(m)) {
                                vals.extend(self.place_values(recv, n, &via()).into_iter().map(|v| {
                                    let mut k = vec!["*".to_string()];
                                    k.extend(v.keys.iter().cloned());
                                    v.with_keys(k)
                                }));
                            }
                        }
                    }
                    _ => {}
                }
                // an expression whose value is the function's result
                let tail_start = !STATEMENTS.contains(&n.kind())
                    && !n.kind().ends_with("_item")
                    && n.parent().is_some_and(|p| p.is("block") && tail_of(p) == Some(n));
                if tail_start {
                    if let Some(fun) = self.result_of(n) {
                        vals.push(self.return_value(fun, n, via()));
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        vals.into_iter().filter(|v| seen.insert(v.key())).collect()
    }

    /// Inside `#[cfg(test)]` / `#[test]` code: not the program's behaviour.
    fn in_test(&self, n: N<'t>) -> bool {
        let mut p = n.n.parent();
        while let Some(x) = p {
            if matches!(x.kind(), "mod_item" | "function_item") {
                let mut prev = x.prev_named_sibling();
                while let Some(a) = prev.filter(|a| a.kind() == "attribute_item" || is_comment(a.kind())) {
                    if a.kind() == "attribute_item" {
                        let t = a.utf8_text(self.files[n.f].src.as_bytes()).unwrap_or("");
                        if t.contains("cfg(test)") || t == "#[test]" || t.contains("tokio::test") {
                            return true;
                        }
                    }
                    prev = a.prev_named_sibling();
                }
            }
            p = x.parent();
        }
        false
    }
}

// ── 2. reads ────────────────────────────────────────────────────────────────

impl<'t> Index<'t> {
    /// Nodes that read `v`, each with "approximate" (a guess about which
    /// object / function).
    fn reads_of(&self, v: &Value<'t>) -> Vec<(N<'t>, bool)> {
        let mut out = Vec::new();
        match v.kind {
            VKind::Local => {
                let Some(b) = v.bind else { return out };
                for n in self.scope_fn(b).preorder() {
                    if n.line() < v.from_line || !(n.is("identifier") || n.is("self")) || self.text(n) != v.name {
                        continue;
                    }
                    if self.is_var_read(n) && !self.is_write_target(n) && self.resolve(n) == Some(b) {
                        out.push((n, false));
                    }
                }
            }
            VKind::Field => {
                for (n, _) in self.field_loads.get(&v.name).into_iter().flatten() {
                    if self.in_test(*n) {
                        continue;
                    }
                    let rt = n.field("value").and_then(|r| self.type_of_receiver(r));
                    match (&v.owner, rt) {
                        (Some(o), Some(t)) if *o == t => out.push((*n, false)),
                        (Some(_), Some(_)) => {}
                        (Some(o), None) => {
                            let unique = self.field_decl.get(&v.name).is_some_and(|d| d.len() == 1 && d[0] == *o);
                            out.push((*n, !unique));
                        }
                        (None, _) => out.push((*n, true)),
                    }
                }
            }
            VKind::Return => {
                let Some(fun) = v.fun else { return out };
                let mut cs = self.calls.get(&v.name).cloned().unwrap_or_default();
                cs.sort_by_key(|c| (c.f, c.n.start_byte()));
                // entered through a known call: it returns there only
                if let Some(top) = v.ctx.last() {
                    let calls_fun = match self.callees(*top) {
                        Callees::Exact(fs) | Callees::Candidates(fs) => fs.iter().any(|f| f.node == fun),
                        _ => false,
                    };
                    if calls_fun {
                        cs = vec![*top];
                    }
                }
                for c in cs {
                    if self.in_test(c) {
                        continue;
                    }
                    match self.callees(c) {
                        Callees::Exact(fs) if fs.iter().any(|f| f.node == fun) => out.push((c, false)),
                        Callees::Candidates(fs) if fs.iter().any(|f| f.node == fun) => out.push((c, true)),
                        _ => {}
                    }
                }
            }
            VKind::Expr => {}
        }
        out
    }

    /// Walk up `[k]`, `.get(k)` that match the key path.
    fn consume_keys(&self, node: N<'t>, keys: &[String]) -> Option<(N<'t>, Vec<String>)> {
        let mut keys: VecDeque<String> = keys.iter().cloned().collect();
        let mut node = node;
        while let Some(k0) = keys.front().cloned() {
            let Some(p) = node.parent() else { break };
            let (kv, next) = if p.is("index_expression") && p.kids().first() == Some(&node) {
                (self.key_of(p.kids().get(1).copied()), p)
            } else if p.is("field_expression") && p.field("value") == Some(node) {
                match call_of_method(p) {
                    Some(call) if ELEM_METHODS.contains(&p.field("field").map(|f| self.text(f)).unwrap_or("")) => {
                        (self.key_of(call_args(call).first().copied()), call)
                    }
                    _ => break,
                }
            } else {
                break;
            };
            if k0 != "*" && kv != "*" && kv != k0 {
                return None;
            }
            keys.pop_front();
            node = next;
        }
        Some((node, keys.into_iter().collect()))
    }
}

// ── 3. what happens at a read ──────────────────────────────────────────────

impl<'t> Index<'t> {
    /// A branch whose arms put things into different collections or emit
    /// them at different points: the output order is decided here.
    fn partitions(&self, stmt: N<'t>) -> bool {
        if !stmt.is("if_expression") {
            return false;
        }
        let arms: Vec<N<'t>> = stmt.field("consequence").into_iter().chain(stmt.field("alternative")).collect();
        arms.iter().any(|b| {
            b.walk().into_iter().any(|n| {
                (n.is("call_expression")
                    && method_call(n).is_some_and(|(_, m)| {
                        matches!(self.text(m), "push" | "push_back" | "push_front" | "extend" | "insert" | "write" | "write_all" | "append")
                    }))
                    || (n.is("macro_invocation")
                        && n.field("macro").is_some_and(|m| matches!(self.text(m), "write" | "writeln" | "print" | "println")))
            })
        })
    }

    fn test_use(&self, test: N<'t>, at: &str) -> Vec<R<'t>> {
        let mut stmt = test;
        while let Some(p) = stmt.parent() {
            let climb = (p.is("binary_expression") && matches!(binary_op(p), "&&" | "||"))
                || (p.is("unary_expression") && unary_op(p) == "!")
                || p.is("let_chain");
            if !climb {
                break;
            }
            stmt = p;
        }
        let owner = stmt.parent().filter(|p| matches!(p.kind(), "if_expression" | "while_expression") && p.field("condition") == Some(stmt));
        let kind = if owner.is_some_and(|o| self.partitions(o)) { UseKind::Partition } else { UseKind::Branch };
        let mut d = detail(at, self.short(stmt, 70));
        d.test = Some(self.short(stmt, 70));
        vec![R::Use(kind, d, None)]
    }

    fn bindings_of(&self, pat: Option<N<'t>>, at: N<'t>, via: &[String], keys: &[String]) -> Vec<R<'t>> {
        let mut bs = Vec::new();
        if let Some(p) = pat {
            self.pattern_bindings(p, &mut bs);
        }
        bs.into_iter()
            .map(|b| {
                // `Some(Complete(x))` binds x two wrapper levels down
                let mut levels = 0;
                let mut c = b;
                while let Some(p) = c.parent() {
                    if Some(p) == pat.and_then(|x| x.parent()) {
                        break;
                    }
                    if matches!(p.kind(), "tuple_struct_pattern" | "tuple_pattern" | "slice_pattern") {
                        levels += 1;
                    }
                    if p.is("field_pattern") {
                        levels += 1;
                    }
                    c = p;
                }
                let k: Vec<String> = keys.iter().skip(levels.min(keys.len())).cloned().collect();
                R::Flow(self.local(b, at, via.to_vec()).with_keys(k))
            })
            .collect()
    }

    fn classify(&self, node: N<'t>, v: &Value<'t>, keys: &[String]) -> Vec<R<'t>> {
        let Some(p) = node.parent() else { return Vec::new() };
        let rel = self.rel(node).to_string();
        let ln = node.line();
        let at = format!("{rel}:{ln}");
        let mut via = v.via.clone();
        via.push(format!("{at} {}", self.short(p, 60)));
        let use_ = |k: UseKind, op: N<'t>, e: N<'t>| {
            let mut d = detail(&at, self.short(e, 70));
            d.op = Some(self.short(op, 70));
            vec![R::Use(k, d, None)]
        };
        let tail_keys = || keys.get(1..).map(|k| k.to_vec()).unwrap_or_default();

        if p.is("parenthesized_expression") || is_transparent(p) {
            return self.classify(p, v, keys);
        }
        if p.is("unary_expression") && unary_op(p) == "!" {
            return self.classify(p, v, keys);
        }
        if p.is("binary_expression") {
            let op = binary_op(p);
            if COMPARISONS.contains(&op) {
                let other = if p.field("left") == Some(node) { p.field("right") } else { p.field("left") };
                let mut d = detail(&at, self.short(p, 70));
                d.op = Some(self.short(node, 70));
                d.other = other.map(|o| self.short(o, 70));
                return vec![R::Use(UseKind::Comparison, d, None)];
            }
            if matches!(op, "&&" | "||") {
                return self.test_use(node, &at);
            }
            let other = if p.field("left") == Some(node) { p.field("right") } else { p.field("left") };
            let mut d = detail(&at, self.short(p, 70));
            d.op = Some(self.short(node, 70));
            d.other = other.map(|o| self.short(o, 70));
            return vec![R::Use(UseKind::Arithmetic, d, None)];
        }
        if p.is("compound_assignment_expr") && p.field("right") == Some(node) {
            // a use, and the accumulator now carries the value
            let mut d = detail(&at, self.short(p, 70));
            d.op = Some(self.short(node, 70));
            d.other = p.field("left").map(|o| self.short(o, 70));
            let mut out = vec![R::Use(UseKind::Arithmetic, d, None)];
            if let Some(l) = p.field("left") {
                out.extend(self.place_values(l, p, &via).into_iter().map(R::Flow));
            }
            return out;
        }
        if matches!(p.kind(), "if_expression" | "while_expression") && p.field("condition") == Some(node) {
            return self.test_use(node, &at);
        }
        if p.is("let_condition") && p.field("value") == Some(node) {
            let mut out = self.test_use(p, &at);
            out.extend(self.bindings_of(p.field("pattern"), p, &via, keys));
            return out;
        }
        if p.is("match_expression") && p.field("value") == Some(node) {
            let mut d = detail(&at, format!("match {}", self.short(node, 60)));
            d.test = Some(format!("match {}", self.short(node, 60)));
            let mut out = vec![R::Use(UseKind::Branch, d, None)];
            if let Some(body) = p.field("body") {
                for arm in body.kids().into_iter().filter(|a| a.is("match_arm")) {
                    out.extend(self.bindings_of(arm.field("pattern"), arm, &via, keys));
                }
            }
            return out;
        }
        if p.is("for_expression") && p.field("value") == Some(node) {
            let mut ev = via.clone();
            ev.push("(as element)".into());
            return self.bindings_of(p.field("pattern"), p, &ev, &tail_keys());
        }
        if p.is("let_declaration") && p.field("value") == Some(node) {
            return self.bindings_of(p.field("pattern"), p, &via, keys);
        }
        if p.is("assignment_expression") && p.field("right") == Some(node) {
            return p
                .field("left")
                .map(|l| self.place_values(l, p, &via))
                .unwrap_or_default()
                .into_iter()
                .map(|mut nv| {
                    let mut k = keys.to_vec();
                    k.append(&mut nv.keys);
                    nv.keys = k;
                    R::Flow(nv)
                })
                .collect();
        }
        if p.is("type_cast_expression") {
            let mut d = detail(&at, self.short(p, 70));
            d.op = Some(self.short(node, 70));
            d.callee = Some("as".into());
            return vec![R::Use(UseKind::Conversion, d, None)];
        }
        // the value's own fields and methods
        if p.is("field_expression") && p.field("value") == Some(node) {
            let m = p.field("field").map(|f| self.text(f)).unwrap_or("");
            let Some(call) = call_of_method(p) else {
                let mut ev = via.clone();
                ev.push(format!("element [{m}]"));
                let el = Value::new(VKind::Expr, format!("{}.{m}", self.short(node, 20)), &rel, ln, ev);
                return vec![R::Elem(p, el, m.to_string())];
            };
            if ELEM_METHODS.contains(&m) {
                let kv = self.key_of(call_args(call).first().copied());
                let mut ev = via.clone();
                ev.push(format!("element [{kv}]"));
                let el = Value::new(VKind::Expr, format!("{}[{kv}]", self.short(node, 20)), &rel, ln, ev);
                return vec![R::Elem(call, el, kv)];
            }
            if PASS_METHODS.contains(&m) {
                return self.classify(call, v, keys);
            }
            if CONTAINER_WRITES.contains(&m) {
                return Vec::new();
            }
            if CLOSURE_METHODS.contains(&m) {
                let mut out = Vec::new();
                for a in call_args(call).into_iter().filter(|a| a.is("closure_expression")) {
                    let first = a.field("parameters").and_then(|ps| ps.kids().into_iter().next());
                    let mut ev = via.clone();
                    ev.push("(as element)".into());
                    out.extend(self.bindings_of(first.map(|f| f.field("pattern").unwrap_or(f)), a, &ev, &tail_keys()));
                }
                if out.is_empty() {
                    out.push(R::Lost(format!("{at} `.{m}(…)`: the function it applies is not a closure literal")));
                }
                return out;
            }
            if CONVERSIONS.contains(&m) {
                let mut d = detail(&at, self.short(call, 70));
                d.op = Some(self.short(node, 70));
                d.callee = Some(format!(".{m}()"));
                let mut dv = via.clone();
                dv.push(format!("derived by .{m}()"));
                let derived = Value::new(VKind::Expr, format!("{}.{m}()", self.short(node, 20)), &rel, ln, dv);
                let mut out = vec![R::Use(UseKind::Conversion, d, None)];
                out.extend(self.classify(call, &derived, &[]).into_iter().filter(|r| !matches!(r, R::Lost(_))));
                return out;
            }
            let project = self.fns_named(m, |r| r.has_self);
            // the receiver's declared type is a library type (`Decimal`):
            // its methods are library methods, whatever the project defines
            let lib_recv = self.type_of_expr(node).map(|t| base_type(&t)).is_some_and(|t| !t.is_empty() && !self.is_project_type(&t));
            if project.is_empty() || lib_recv {
                // a library method on the value: a use, and its result is derived
                let mut d = detail(&at, self.short(call, 70));
                d.op = Some(self.short(node, 70));
                d.callee = Some(format!(".{m}()"));
                let mut dv = via.clone();
                dv.push(format!("derived by .{m}()"));
                let derived = Value::new(VKind::Expr, format!("{}.{m}()", self.short(node, 20)), &rel, ln, dv);
                let mut out = vec![R::Use(UseKind::ExternalCall, d, None)];
                out.extend(self.classify(call, &derived, &[]).into_iter().filter(|r| !matches!(r, R::Lost(_))));
                return out;
            }
            if let Some(ty) = self.type_of_receiver(node) {
                if let Some(f) = project.iter().find(|f| f.impl_ty.as_deref() == Some(ty.as_str())) {
                    let sp = f.node.field("parameters").and_then(|ps| ps.kids().into_iter().find(|k| k.is("self_parameter")));
                    if let Some(sp) = sp {
                        let mut pv = via.clone();
                        pv.push(format!("→ {}(self)", f.qual));
                        return vec![R::Flow(self.local(sp, f.node, pv).with_keys(keys.to_vec()))];
                    }
                }
            }
            return vec![R::Lost(format!("{at} method `.{m}()` called on the value (receiver type unknown)"))];
        }
        if p.is("index_expression") && p.kids().first() == Some(&node) {
            let kv = self.key_of(p.kids().get(1).copied());
            let mut ev = via.clone();
            ev.push(format!("element [{kv}]"));
            let el = Value::new(VKind::Expr, format!("{}[{kv}]", self.short(node, 20)), &rel, ln, ev);
            return vec![R::Elem(p, el, kv)];
        }
        if p.is("index_expression") {
            return Vec::new(); // the value selects, it is not consumed
        }
        if p.is("arguments") {
            if let Some(call) = p.parent().filter(|c| c.is("call_expression")) {
                return self.classify_arg(node, call, v, keys, &via, &at);
            }
        }
        if p.is("token_tree") {
            let mut m = p;
            while m.is("token_tree") {
                match m.parent() {
                    Some(x) => m = x,
                    None => break,
                }
            }
            let name = m.field("macro").map(|x| self.text(x).rsplit("::").next().unwrap_or("").to_string()).unwrap_or_default();
            if m.is("macro_invocation") {
                if FORMAT_MACROS.contains(&name.as_str()) {
                    return use_(UseKind::Format, node, m);
                }
                if ASSERT_MACROS.contains(&name.as_str()) {
                    let mut d = detail(&at, self.short(m, 70));
                    d.op = Some(self.short(node, 70));
                    d.other = Some(self.short(m, 70));
                    return vec![R::Use(UseKind::Comparison, d, None)];
                }
                if name == "vec" {
                    let mut k = vec!["*".to_string()];
                    k.extend(keys.iter().cloned());
                    return self.classify(m, v, &k);
                }
            }
            return vec![R::Lost(format!("{at} inside macro `{name}!` (its arguments are not parsed)"))];
        }
        if p.is("return_expression") || (p.is("block") && tail_of(p) == Some(node)) || matches!(p.kind(), "else_clause" | "match_arm") {
            if let Some(fun) = self.result_of(node) {
                let mut rv = self.return_value(fun, node, via);
                rv.keys = keys.to_vec();
                return vec![R::Flow(rv)];
            }
            if p.is("block") || p.is("match_arm") || p.is("else_clause") {
                // the block's value goes wherever the block goes
                let mut b = p;
                while matches!(b.kind(), "block" | "match_arm" | "match_block" | "else_clause" | "if_expression" | "match_expression") {
                    let Some(up) = b.parent() else { break };
                    let carries = match up.kind() {
                        "block" => tail_of(up) == Some(b),
                        "match_arm" => up.field("value") == Some(b),
                        "if_expression" => up.field("condition") != Some(b),
                        "match_block" | "else_clause" => true,
                        "match_expression" => up.field("body") == Some(b),
                        _ => false,
                    };
                    if !carries {
                        break;
                    }
                    b = up;
                }
                if b != p && matches!(b.kind(), "if_expression" | "match_expression" | "block") {
                    return self.classify(b, v, keys);
                }
                return Vec::new();
            }
        }
        if p.is("field_initializer") && p.field("value") == Some(node) || p.is("shorthand_field_initializer") {
            let fname = if p.is("shorthand_field_initializer") { self.text(node).to_string() } else { p.field("field").map(|f| self.text(f).to_string()).unwrap_or_default() };
            let se = p.parent().and_then(|l| l.parent()).filter(|s| s.is("struct_expression"));
            let owner = se.and_then(|s| self.type_of_expr(s));
            let mut fv = self.field_value(owner, &fname, node, via);
            fv.keys = keys.to_vec();
            let mut out = vec![R::Flow(fv)];
            // and the struct value carries it under that field name
            if let Some(se) = se {
                let mut k = vec![fname];
                k.extend(keys.iter().cloned());
                out.extend(self.classify(se, v, &k));
            }
            return out;
        }
        if matches!(p.kind(), "tuple_expression" | "array_expression") {
            let mut k = vec!["*".to_string()];
            k.extend(keys.iter().cloned());
            return self.classify(p, v, &k);
        }
        if p.is("closure_expression") && p.field("body") == Some(node) {
            // `.map(|x| …)`, `.and_then(|x| …)`: the closure's result is the
            // adapter's result
            let adapter = p
                .parent()
                .filter(|a| a.is("arguments"))
                .and_then(|a| a.parent())
                .filter(|c| method_call(*c).is_some_and(|(_, m)| RESULT_ADAPTERS.contains(&self.text(m))));
            if let Some(call) = adapter {
                let mut k = vec!["*".to_string()];
                k.extend(keys.iter().cloned());
                return self.classify(call, v, &k);
            }
            return vec![R::Lost(format!("{at} returned from a closure (where the closure's result goes is not followed)"))];
        }
        if matches!(p.kind(), "compound_assignment_expr" | "assignment_expression") && p.field("left") == Some(node) {
            return Vec::new(); // inside the written place (a key): selects, not consumed
        }
        if p.is("expression_statement") || p.is("range_expression") {
            return Vec::new();
        }
        vec![R::Lost(format!("{at} unhandled context {}: {}", p.kind(), self.short(p, 50)))]
    }

    fn classify_arg(&self, node: N<'t>, call: N<'t>, v: &Value<'t>, keys: &[String], via: &[String], at: &str) -> Vec<R<'t>> {
        let f = call.field("function");
        let fshort = f.map(|f| self.short(f, 40)).unwrap_or_default();
        match self.callees(call) {
            Callees::Wrap => {
                let mut k = vec!["*".to_string()];
                k.extend(keys.iter().cloned());
                self.classify(call, v, &k)
            }
            Callees::External => {
                // a library call: the value is used there (a conversion when
                // the callee converts), and the call's result is derived from
                // it (`to_big(x)` = `BigDecimal::from_str(&x.to_string())`)
                let name = self.callee_name(call).unwrap_or_default();
                let conv = CONVERSIONS.contains(&name.as_str()) || matches!(name.as_str(), "from" | "from_str" | "try_from");
                let mut d = detail(at, self.short(call, 70));
                d.op = Some(self.short(node, 70));
                d.callee = Some(fshort.clone());
                let mut out = vec![R::Use(if conv { UseKind::Conversion } else { UseKind::ExternalCall }, d, None)];
                let mut dv = via.to_vec();
                dv.push(format!("derived by {fshort}(…)"));
                let derived = Value::new(VKind::Expr, format!("{fshort}(…)"), self.rel(call), call.line(), dv);
                out.extend(self.classify(call, &derived, &[]).into_iter().filter(|r| !matches!(r, R::Lost(_))));
                out
            }
            Callees::Dynamic => vec![R::Lost(format!("{at} argument to `{fshort}`: a function value (target not known)"))],
            Callees::Exact(fs) => {
                let mut out = Vec::new();
                for fr in fs {
                    match self.param_for(&fr, call, node) {
                        Some(b) => {
                            let mut pv = via.to_vec();
                            pv.push(format!("→ {}({})", fr.qual, self.text(b)));
                            out.push(R::Flow(self.local(b, fr.node, pv).with_keys(keys.to_vec()).entered(v, call)));
                        }
                        None => out.push(R::Lost(format!("{at} argument to {}: parameter not matched", fr.qual))),
                    }
                }
                out
            }
            Callees::Candidates(fs) => {
                let mut out = vec![R::Lost(format!(
                    "{at} `{fshort}`: target decided at run time; following {} candidate(s) named `{}`",
                    fs.len(),
                    self.callee_name(call).unwrap_or_default()
                ))];
                for fr in fs {
                    if let Some(b) = self.param_for(&fr, call, node) {
                        let mut pv = via.to_vec();
                        pv.push(format!("→? {}({}) [candidate]", fr.qual, self.text(b)));
                        out.push(R::Flow(self.local(b, fr.node, pv).with_keys(keys.to_vec()).entered(v, call)));
                    }
                }
                out
            }
        }
    }

    /// An element taken out of the value: tracked only when its key matches
    /// the key path; a use found on it is reported with the element's path.
    fn expand_elems(&self, res: Vec<R<'t>>, rest: &[String], hops: usize) -> Vec<R<'t>> {
        let mut out = Vec::new();
        for r in res {
            let R::Elem(node, elem, k) = r else {
                out.push(r);
                continue;
            };
            let nxt: Vec<String> = match rest.first() {
                Some(r0) if r0 != "*" && *r0 != k && k != "*" => continue,
                Some(_) => rest[1..].to_vec(),
                None => Vec::new(),
            };
            if hops >= 6 {
                continue;
            }
            let sub = self.classify(node, &elem, &nxt);
            for r2 in self.expand_elems(sub, &nxt, hops + 1) {
                match r2 {
                    R::Use(k, d, None) => out.push(R::Use(k, d, Some(elem.clone()))),
                    other => out.push(other),
                }
            }
        }
        out
    }
}

// ── 4. driver ───────────────────────────────────────────────────────────────

impl<'t> Index<'t> {
    fn use_point(&self, kind: UseKind, d: UseDetail, src: &Value<'t>) -> UsePoint {
        UsePoint {
            kind,
            requirement: requirement(kind, &d, &src.via),
            detail: d,
            value: src.name.clone(),
            keys: src.keys.clone(),
            path: src.via.clone(),
            input: input_path(&src.via),
            approx: src.candidate(),
        }
    }

    fn run_from(&self, start: Vec<Value<'t>>, pre_uses: Vec<UsePoint>, depth: usize) -> ValueFlowReport {
        let mut uses = pre_uses;
        let mut lost: BTreeSet<String> = BTreeSet::new();
        let mut seen: HashSet<VKey> = HashSet::new();
        // exact paths are explored before candidate ones, and a value seen
        // on a candidate path is explored again when an exact path reaches it
        let mut work: VecDeque<(Value<'t>, usize)> = start.iter().cloned().map(|v| (v, 0)).collect();
        let mut cand_work: VecDeque<(Value<'t>, usize)> = VecDeque::new();
        while let Some((v, d)) = work.pop_front().or_else(|| cand_work.pop_front()) {
            if !seen.insert(v.key()) {
                continue;
            }
            if v.keys.len() > MAX_KEYS {
                lost.insert(format!("{} key path deeper than {MAX_KEYS} for `{}`", self.where_of(&v), v.name));
                continue;
            }
            if seen.len() > MAX_VALUES {
                lost.insert(format!("budget of {MAX_VALUES} tracked values reached; the rest of the flow is not followed"));
                break;
            }
            if d > depth {
                lost.insert(format!("{} depth limit ({depth}) reached for `{}`", self.where_of(&v), v.name));
                continue;
            }
            for (node, approx) in self.reads_of(&v) {
                let Some((n2, rest)) = self.consume_keys(node, &v.keys) else { continue };
                let mut rv = v.clone();
                if approx {
                    rv.via.push(format!("{}:{} `{}` read by name [candidate]", self.rel(node), node.line(), v.name));
                }
                if v.kind == VKind::Return && v.ctx.last() == Some(&node) {
                    // back at the call it entered through
                    rv.ctx.pop();
                }
                let res = self.classify(n2, &rv, &rest);
                for r in self.expand_elems(res, &rest, 0) {
                    match r {
                        R::Use(k, det, src) => {
                            let src = src.unwrap_or_else(|| rv.clone());
                            uses.push(self.use_point(k, det, &src));
                        }
                        R::Flow(mut nv) => {
                            inherit_ctx(&mut nv, &rv);
                            // depth counts crossings (into a parameter, out
                            // through a return, through a field); def-use
                            // inside one function is exact and free
                            let inside = nv.kind == VKind::Local && nv.bind.is_some_and(|b| self.scope_fn(b) == self.scope_fn(node));
                            let nd = if inside { d } else { d + 1 };
                            if nv.candidate() {
                                cand_work.push_back((nv, nd));
                            } else {
                                work.push_back((nv, nd));
                            }
                        }
                        R::Lost(s) => {
                            lost.insert(s);
                        }
                        R::Elem(..) => {}
                    }
                }
            }
        }
        // one use per (site, kind); an exact path beats a candidate one
        let exact_sites: HashSet<(String, UseKind)> = uses.iter().filter(|u| !u.approx).map(|u| (u.detail.at.clone(), u.kind)).collect();
        let mut seen_u = HashSet::new();
        let uses: Vec<UsePoint> = uses
            .into_iter()
            .filter(|u| !(u.approx && exact_sites.contains(&(u.detail.at.clone(), u.kind))))
            .filter(|u| seen_u.insert((u.detail.at.clone(), u.kind)))
            .collect();
        let changed = start
            .iter()
            .map(|v| {
                let keys = if v.keys.is_empty() { String::new() } else { format!(" [{}]", v.keys.join(".")) };
                format!("{} {} `{}`{keys}", self.where_of(v), v.kind.label(), v.name)
            })
            .collect();
        let groups = group_uses(&uses);
        ValueFlowReport { changed, uses, groups, lost: lost.into_iter().collect() }
    }
}

/// A value derived while following `from` is in the same calls, unless it
/// entered a callee (it carries its own) or went into a field (any code can
/// read it, so its returns are not tied to a call).
fn inherit_ctx<'t>(nv: &mut Value<'t>, from: &Value<'t>) {
    if nv.ctx.is_empty() && nv.kind != VKind::Field {
        nv.ctx = from.ctx.clone();
    }
}

/// Value flow for a Rust project (same report as `analyze_python`). `root`
/// is the workspace or crate directory; `tests/`, `benches/`, `examples/`
/// and `#[cfg(test)]` code are not the program's behaviour and are skipped.
pub fn analyze_rust(root: &Path, diff: &str, depth: usize) -> ValueFlowReport {
    let (files, crates) = load_files(root);
    let idx = Index::new(&files, crates);
    let mut start = idx.changed_values(diff);
    // v3: values whose declared type the diff changed
    let (typed, conv) = idx.changed_type_values(diff);
    start.extend(typed);
    idx.run_from(start, conv, depth)
}

// ── v3: changed types ───────────────────────────────────────────────────────

impl<'t> Index<'t> {
    /// Declarations whose type text differs between base and pr, by name:
    /// `type X = …` (keyed `X`), struct fields (keyed `S.f`). Function
    /// signatures are covered by their parameters / returns being values.
    fn type_decls(&self, src: &str) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let mut parser = Parser::new();
        if parser.set_language(&tree_sitter_rust::LANGUAGE.into()).is_err() {
            return out;
        }
        let Some(tree) = parser.parse(src, None) else { return out };
        let txt = |n: tree_sitter::Node| n.utf8_text(src.as_bytes()).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
        let mut st = vec![tree.root_node()];
        while let Some(n) = st.pop() {
            match n.kind() {
                "type_item" => {
                    if let (Some(name), Some(ty)) = (n.child_by_field_name("name"), n.child_by_field_name("type")) {
                        out.insert(txt(name), txt(ty));
                    }
                }
                "struct_item" => {
                    if let (Some(name), Some(body)) = (n.child_by_field_name("name"), n.child_by_field_name("body")) {
                        for i in 0..body.named_child_count() {
                            let Some(fd) = body.named_child(i).filter(|f| f.kind() == "field_declaration") else { continue };
                            if let (Some(fname), Some(ft)) = (fd.child_by_field_name("name"), fd.child_by_field_name("type")) {
                                out.insert(format!("{}.{}", txt(name), txt(fname)), txt(ft));
                            }
                        }
                    }
                }
                _ => {}
            }
            for i in 0..n.child_count() {
                if let Some(c) = n.child(i) {
                    st.push(c);
                }
            }
        }
        out
    }

    /// PLAN criteria v3, changed types: every `type X` / field whose type
    /// text differs between base and pr. A changed field is a changed value
    /// (v2 field tracking). A changed alias X: each `let v: …X… = call(…)`
    /// in the pr is a conversion use (the value becomes the new type there),
    /// and v is a changed value from then on.
    fn changed_type_values(&self, diff: &str) -> (Vec<Value<'t>>, Vec<UsePoint>) {
        let bases = base_sources(diff, |p| {
            let f = self.files.iter().find(|f| p == f.rel || p.ends_with(&format!("/{}", f.rel)))?;
            Some(f.src.clone())
        });
        let mut aliases: Vec<(String, String, String)> = Vec::new(); // (name, old, new)
        let mut fields: Vec<(String, String, String, String)> = Vec::new(); // (struct, field, old, new)
        for (old_path, base) in &bases {
            if !old_path.ends_with(".rs") {
                continue;
            }
            let Some(base) = base else { continue };
            let Some(pr) = self.files.iter().find(|f| *old_path == f.rel || old_path.ends_with(&format!("/{}", f.rel))) else { continue };
            let before = self.type_decls(base);
            let after = self.type_decls(&pr.src);
            let mut keys: Vec<&String> = after.keys().collect();
            keys.sort();
            for k in keys {
                let new = &after[k];
                let Some(old) = before.get(k) else { continue };
                if old == new {
                    continue;
                }
                match k.split_once('.') {
                    Some((st, f)) => fields.push((st.into(), f.into(), old.clone(), new.clone())),
                    None => aliases.push((k.clone(), old.clone(), new.clone())),
                }
            }
        }
        let mut vals = Vec::new();
        let mut uses = Vec::new();
        for (st, f, old, new) in &fields {
            let via = vec![format!("changed: type of `{st}.{f}`: `{old}` → `{new}`")];
            let mut v = Value::new(VKind::Field, f.as_str(), "", 0, via);
            v.owner = Some(st.clone());
            vals.push(v);
        }
        if aliases.is_empty() {
            return (vals, uses);
        }
        let mentions = |ty: &str, x: &str| {
            ty.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|w| w == x)
        };
        for (fi, file) in self.files.iter().enumerate() {
            let root = N { f: fi, n: file.tree.root_node() };
            for n in root.preorder() {
                if !n.is("let_declaration") || self.in_test(n) {
                    continue;
                }
                let (Some(ty), Some(val)) = (n.field("type"), n.field("value")) else { continue };
                let ty_text = self.text(ty);
                let Some((x, old, new)) = aliases.iter().find(|(x, _, _)| mentions(ty_text, x)) else { continue };
                // the value is produced by a call that is generic in its
                // result (`parse_opt_header(req, …)?`): the new type decides it
                let mut call = val;
                while matches!(call.kind(), "try_expression" | "await_expression" | "reference_expression") {
                    match call.kids().into_iter().next() {
                        Some(c) => call = c,
                        None => break,
                    }
                }
                if !call.is("call_expression") {
                    continue;
                }
                let at = format!("{}:{}", self.rel(n), n.line());
                let via = vec![
                    format!("changed: type `{x}`: `{old}` → `{new}`"),
                    format!("{at} {}", self.short(n, 60)),
                ];
                let mut d = detail(&at, self.short(n, 70));
                d.op = Some(self.short(val, 70));
                d.callee = Some(format!("{x} (= {new}, was {old})"));
                uses.push(UsePoint {
                    kind: UseKind::Conversion,
                    requirement: format!(
                        "the value itself (from `type {x} = {new}`, was `{old}`): every input form the old type `{old}` accepted (special values, sentinels, empty) reaching `{}`",
                        self.short(val, 50)
                    ),
                    detail: d,
                    value: x.clone(),
                    keys: Vec::new(),
                    input: String::new(),
                    path: via.clone(),
                    approx: false,
                });
                let mut bs = Vec::new();
                if let Some(p) = n.field("pattern") {
                    self.pattern_bindings(p, &mut bs);
                }
                for b in bs {
                    vals.push(self.local(b, n, via.clone()));
                }
            }
        }
        (vals, uses)
    }
}
