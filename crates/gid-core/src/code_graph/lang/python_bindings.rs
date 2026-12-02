//! Python name binding per scope (ISS-101).
//!
//! What does a bare name refer to at a given point? A parameter, a local, an
//! import, a nested def, a module-level assignment, or nothing in this file
//! (then: a project definition found by name, a builtin, or unknown).
//!
//! The call graph used to match a bare name against every project definition
//! with that name, ignoring scope. On translate-toolkit that made 94% of the
//! recorded unresolved calls and 61% of the value references false: `join =
//! os.path.join`, a parameter called `source`, a multi-line import. This
//! module is the scope-aware answer, and the first step of def-use analysis
//! (value flow).
//!
//! Scopes are function bodies (and lambdas); a class body is not a scope for
//! names used inside its methods (Python's rule), so methods see the module
//! scope after their own. Comprehensions bind their targets locally.

use std::collections::HashMap;

/// What a name is bound to at a given point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Binding {
    /// A function parameter: its value comes from the caller.
    Parameter,
    /// `import x` / `from m import x` (any form): refers to that module's x.
    Import { module: String },
    /// Assigned from an expression rooted at an import or a builtin
    /// (`join = os.path.join`, `startswith = str.startswith`): an alias of
    /// something outside the project.
    ExternalAlias,
    /// Assigned from anything else (a call result, a subscript, a literal, a
    /// project name): its value is not statically a project definition.
    Assigned,
    /// A `def` / `class` in this scope.
    Definition,
}

#[derive(Debug, Default)]
struct Scope {
    start: usize,
    end: usize,
    names: HashMap<String, Binding>,
}

/// Per-file binding tables. Built once per file from the tree-sitter AST.
#[derive(Debug, Default)]
pub(crate) struct Bindings {
    module: HashMap<String, Binding>,
    /// Function scopes (1-based inclusive line ranges), innermost last when
    /// sorted by start.
    scopes: Vec<Scope>,
}

impl Bindings {
    /// The binding a name has at `line`, searching the enclosing function
    /// scopes innermost-first, then the module scope. `None` = not bound in
    /// this file.
    pub(crate) fn lookup(&self, name: &str, line: usize) -> Option<&Binding> {
        let mut enclosing: Vec<&Scope> = self
            .scopes
            .iter()
            .filter(|s| line >= s.start && line <= s.end)
            .collect();
        enclosing.sort_by_key(|s| std::cmp::Reverse(s.start));
        enclosing
            .iter()
            .find_map(|s| s.names.get(name))
            .or_else(|| self.module.get(name))
    }

    pub(crate) fn build(root: tree_sitter::Node, source: &[u8], is_builtin: impl Fn(&str) -> bool) -> Self {
        let mut b = Bindings::default();
        // module scope: direct statements, plus those nested in if/try/with
        // blocks at top level (guarded imports), but not inside defs/classes.
        let empty = HashMap::new();
        collect_block(root, source, &mut b.module, &empty, &is_builtin);
        // function scopes
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            if matches!(n.kind(), "function_definition" | "lambda") {
                let mut names = HashMap::new();
                if let Some(params) = n.child_by_field_name("parameters") {
                    for name in parameter_names(params, source) {
                        names.insert(name, Binding::Parameter);
                    }
                }
                if let Some(body) = n.child_by_field_name("body") {
                    // aliases inside a function are classified against the
                    // module's imports too (`local = os.path.basename`)
                    collect_block(body, source, &mut names, &b.module, &is_builtin);
                }
                b.scopes.push(Scope {
                    start: n.start_position().row + 1,
                    end: n.end_position().row + 1,
                    names,
                });
            }
            for i in 0..n.child_count() {
                if let Some(c) = n.child(i) {
                    stack.push(c);
                }
            }
        }
        b
    }
}

fn text<'a>(n: tree_sitter::Node, source: &'a [u8]) -> &'a str {
    n.utf8_text(source).unwrap_or("")
}

fn parameter_names(params: tree_sitter::Node, source: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    for i in 0..params.named_child_count() {
        let Some(p) = params.named_child(i) else { continue };
        let name_node = match p.kind() {
            "identifier" => Some(p),
            // `x=1`, `x: T`, `x: T = 1`, `*args`, `**kw`
            "default_parameter" | "typed_default_parameter" => p.child_by_field_name("name"),
            "typed_parameter" | "list_splat_pattern" | "dictionary_splat_pattern" => {
                (0..p.named_child_count()).filter_map(|j| p.named_child(j)).find(|c| c.kind() == "identifier")
            }
            _ => None,
        };
        if let Some(n) = name_node {
            if n.kind() == "identifier" {
                out.push(text(n, source).to_string());
            }
        }
    }
    out
}

/// Identifiers a target pattern binds (`a`, `a, b`, `(a, [b, c])`, `*rest`).
/// Attributes and subscripts (`self.x = …`, `d[k] = …`) bind nothing.
fn target_names(t: tree_sitter::Node, source: &[u8], out: &mut Vec<String>) {
    match t.kind() {
        "identifier" => out.push(text(t, source).to_string()),
        "attribute" | "subscript" => {}
        _ => {
            for i in 0..t.named_child_count() {
                if let Some(c) = t.named_child(i) {
                    target_names(c, source, out);
                }
            }
        }
    }
}

/// The leftmost name of an expression, through attributes, calls and
/// subscripts: `os.path.join` → `os`, `etree.XPath("x")` → `etree`,
/// `re.compile("x").match` → `re`, `str.startswith` → `str`. A value built
/// entirely from an import or a builtin is not a project definition.
fn root_name<'a>(e: tree_sitter::Node, source: &'a [u8]) -> Option<&'a str> {
    match e.kind() {
        "identifier" => Some(text(e, source)),
        "attribute" => e.child_by_field_name("object").and_then(|o| root_name(o, source)),
        "call" => e.child_by_field_name("function").and_then(|f| root_name(f, source)),
        "subscript" => e.child_by_field_name("value").and_then(|v| root_name(v, source)),
        "parenthesized_expression" => e.named_child(0).and_then(|i| root_name(i, source)),
        _ => None,
    }
}

/// Collect bindings made directly in `block`, descending into compound
/// statements (if/for/while/try/with/match) but not into nested function or
/// class bodies — those are separate scopes. Assignment right sides are
/// classified against what is already known in this same table (imports and
/// aliases defined earlier), plus builtins.
fn collect_block(
    block: tree_sitter::Node,
    source: &[u8],
    names: &mut HashMap<String, Binding>,
    outer: &HashMap<String, Binding>,
    is_builtin: &impl Fn(&str) -> bool,
) {
    let mut stack = vec![block];
    // pre-order, left to right, so earlier imports classify later aliases
    let mut order = Vec::new();
    while let Some(n) = stack.pop() {
        order.push(n);
        let kids: Vec<_> = (0..n.child_count()).filter_map(|i| n.child(i)).collect();
        for c in kids.into_iter().rev() {
            if n.id() != block.id() && matches!(n.kind(), "function_definition" | "class_definition" | "lambda") {
                continue;
            }
            stack.push(c);
        }
    }
    for n in order {
        match n.kind() {
            "function_definition" | "class_definition" if n.id() != block.id() => {
                if let Some(name) = n.child_by_field_name("name") {
                    names.insert(text(name, source).to_string(), Binding::Definition);
                }
            }
            "import_statement" => {
                for i in 0..n.named_child_count() {
                    let Some(c) = n.named_child(i) else { continue };
                    let (bound, module) = match c.kind() {
                        "dotted_name" => {
                            let t = text(c, source);
                            (t.split('.').next().unwrap_or(t).to_string(), t.to_string())
                        }
                        "aliased_import" => (
                            c.child_by_field_name("alias").map(|a| text(a, source)).unwrap_or("").to_string(),
                            c.child_by_field_name("name").map(|a| text(a, source)).unwrap_or("").to_string(),
                        ),
                        _ => continue,
                    };
                    if !bound.is_empty() {
                        names.insert(bound, Binding::Import { module });
                    }
                }
            }
            "import_from_statement" => {
                let module = n
                    .child_by_field_name("module_name")
                    .map(|m| text(m, source).to_string())
                    .unwrap_or_default();
                // every imported name, however the list is written
                // (parenthesised, multi-line, trailing comma)
                let mut cursor = n.walk();
                for c in n.children_by_field_name("name", &mut cursor) {
                    let bound = match c.kind() {
                        "dotted_name" => text(c, source).to_string(),
                        "aliased_import" => c.child_by_field_name("alias").map(|a| text(a, source)).unwrap_or("").to_string(),
                        _ => continue,
                    };
                    if !bound.is_empty() {
                        names.insert(bound, Binding::Import { module: module.clone() });
                    }
                }
            }
            "assignment" | "augmented_assignment" => {
                let Some(left) = n.child_by_field_name("left") else { continue };
                let right = n.child_by_field_name("right");
                let external = right
                    .and_then(|r| root_name(r, source))
                    .map(|root| {
                        is_builtin(root)
                            || matches!(
                                names.get(root).or_else(|| outer.get(root)),
                                Some(Binding::Import { .. }) | Some(Binding::ExternalAlias)
                            )
                    })
                    .unwrap_or(false);
                let mut bound = Vec::new();
                target_names(left, source, &mut bound);
                for name in bound {
                    names.insert(name, if external { Binding::ExternalAlias } else { Binding::Assigned });
                }
            }
            "for_statement" | "for_in_clause" => {
                if let Some(left) = n.child_by_field_name("left") {
                    let mut bound = Vec::new();
                    target_names(left, source, &mut bound);
                    for name in bound {
                        names.insert(name, Binding::Assigned);
                    }
                }
            }
            "as_pattern" | "with_item" => {
                if let Some(alias) = n.child_by_field_name("alias") {
                    let mut bound = Vec::new();
                    target_names(alias, source, &mut bound);
                    for name in bound {
                        names.insert(name, Binding::Assigned);
                    }
                }
            }
            "except_clause" => {
                // `except E as e:` — the identifier after `as`
                let kids: Vec<_> = (0..n.child_count()).filter_map(|i| n.child(i)).collect();
                if let Some(pos) = kids.iter().position(|c| c.kind() == "as") {
                    if let Some(after) = kids.get(pos + 1).filter(|a| a.kind() == "identifier") {
                        names.insert(text(*after, source).to_string(), Binding::Assigned);
                    }
                }
            }
            "named_expression" => {
                if let Some(name) = n.child_by_field_name("name") {
                    names.insert(text(name, source).to_string(), Binding::Assigned);
                }
            }
            "global_statement" | "nonlocal_statement" => {
                // the name lives in the outer scope: do not bind it here
                for i in 0..n.named_child_count() {
                    if let Some(c) = n.named_child(i) {
                        names.remove(text(c, source));
                    }
                }
            }
            _ => {}
        }
    }
}
