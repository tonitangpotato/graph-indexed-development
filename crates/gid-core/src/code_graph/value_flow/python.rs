//! Python value flow on the tree-sitter AST (ISS-102).
//!
//! Index: every project `.py` file under the root (tests excluded), its
//! functions and classes by name, and per-name indexes of attribute reads,
//! `getattr(obj, "x")` reads and call sites, so a value is followed without
//! re-walking the project for every hop.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

use tree_sitter::{Parser, Tree};

use super::node::{unparen, N};

use super::{added_lines, base_sources, group_uses, input_path, removed_lines, requirement, UseDetail, UseKind, UsePoint, ValueFlowReport};

const CONVERSIONS: &[&str] = &["int", "float", "round", "str", "bool", "abs", "len", "Decimal"];
const STR_METHODS: &[&str] = &[
    "strip", "lstrip", "rstrip", "split", "rsplit", "splitlines", "join", "startswith", "endswith", "lower",
    "upper", "casefold", "title", "find", "rfind", "index", "rindex", "replace", "count", "partition",
    "rpartition", "isdigit", "isspace", "isalpha", "isalnum", "zfill", "ljust", "rjust", "center",
    "removeprefix", "removesuffix", "expandtabs", "encode", "decode",
];
/// Return an object of the argument's type.
const COPIES: &[&str] = &["deepcopy", "copy"];
const MUTATORS_SILENT: &[&str] = &["append", "extend", "insert", "update", "add", "remove", "discard", "clear", "sort", "copy"];
/// Containers a value can sit in as an element.
const CONTAINERS: &[&str] = &["list", "tuple", "set", "expression_list", "dictionary"];
/// Shapes a target pattern is built from (`a, (b, *c) = …`).
const PATTERNS: &[&str] = &["pattern_list", "tuple_pattern", "list_pattern", "tuple", "list", "list_splat_pattern", "expression_list"];

// ── files and nodes ─────────────────────────────────────────────────────────

struct PyFile {
    rel: String,
    src: String,
    tree: Tree,
}

/// Positional call arguments (Python's `call.args`, starred ones included;
/// a bare generator argument `f(x for x in y)` is the one argument).
fn positional_args<'t>(call: N<'t>) -> Vec<N<'t>> {
    match call.field("arguments") {
        Some(a) if a.is("argument_list") => {
            a.kids().into_iter().filter(|c| !matches!(c.kind(), "keyword_argument" | "dictionary_splat")).collect()
        }
        Some(g) if g.is("generator_expression") => vec![g],
        _ => Vec::new(),
    }
}

/// The parent as Python's AST has it: parentheses, argument lists and
/// dictionary pairs are not nodes there.
fn sparent<'t>(n: N<'t>) -> Option<N<'t>> {
    let mut p = n.parent()?;
    while matches!(p.kind(), "argument_list" | "pair") {
        p = p.parent()?;
    }
    Some(p)
}

/// The value an assignment stores (`a = b = v` → `v` for both targets).
fn assign_value<'t>(a: N<'t>) -> Option<N<'t>> {
    let mut v = a.field("right")?;
    while v.is("assignment") {
        v = v.field("right")?;
    }
    Some(v)
}

/// The targets an assignment's value lands in, outer chained ones included.
fn assign_targets<'t>(a: N<'t>) -> Vec<N<'t>> {
    let mut out: Vec<N<'t>> = a.field("left").into_iter().collect();
    let mut cur = a;
    while let Some(p) = cur.parent() {
        if p.is("assignment") && p.field("right") == Some(cur) {
            out.extend(p.field("left"));
            cur = p;
        } else {
            break;
        }
    }
    out
}

/// A constant subscript / `.get()` key as Python's `Constant.value` prints;
/// anything else is `*`.
fn const_key(k: Option<N<'_>>, src: &str) -> String {
    let Some(k) = k else { return "*".into() };
    match k.kind() {
        "string" => {
            let kids: Vec<_> = (0..k.n.named_child_count()).filter_map(|i| k.n.named_child(i)).collect();
            let start = kids.first().map(|c| c.utf8_text(src.as_bytes()).unwrap_or("")).unwrap_or("");
            if start.contains(['f', 'F', 'b', 'B']) || kids.iter().any(|c| c.kind() == "interpolation") {
                return "*".into();
            }
            kids.iter()
                .find(|c| c.kind() == "string_content")
                .map(|c| c.utf8_text(src.as_bytes()).unwrap_or("").to_string())
                .unwrap_or_default()
        }
        "integer" | "float" => k.n.utf8_text(src.as_bytes()).unwrap_or("*").to_string(),
        "true" => "True".into(),
        "false" => "False".into(),
        "none" => "None".into(),
        _ => "*".into(),
    }
}

#[derive(PartialEq)]
enum Ctx {
    Load,
    Store,
    Del,
    /// `except E as e`: binds a plain name, not an expression target
    Other,
}

/// Python's expression context of an identifier / attribute / subscript:
/// a binding target (Store), a `del` target (Del) or a read (Load).
/// Climbs through target patterns (`a, (b, c) = …`).
fn ctx_of(n: N<'_>) -> Ctx {
    let mut c = n;
    loop {
        let Some(p) = c.parent() else { return Ctx::Load };
        match p.kind() {
            "assignment" | "augmented_assignment" | "for_statement" | "for_in_clause" => {
                return if p.field("left") == Some(c) { Ctx::Store } else { Ctx::Load }
            }
            "named_expression" => return if p.field("name") == Some(c) { Ctx::Store } else { Ctx::Load },
            "as_pattern_target" => {
                let in_except = p.parent().and_then(|a| a.parent()).is_some_and(|e| e.is("except_clause"));
                return if in_except { Ctx::Other } else { Ctx::Store };
            }
            "delete_statement" => return Ctx::Del,
            k if PATTERNS.contains(&k) => c = p,
            _ => return Ctx::Load,
        }
    }
}

fn is_target(n: N<'_>) -> bool {
    ctx_of(n) != Ctx::Load
}

/// An identifier that Python would parse as `Name(ctx=Load)`.
fn is_name_load(n: N<'_>) -> bool {
    if !n.is("identifier") {
        return false;
    }
    let Some(p) = n.parent() else { return false };
    let fld = |f: &str| p.n.child_by_field_name(f).map(|c| c.id()) == Some(n.n.id());
    match p.kind() {
        "attribute" if fld("attribute") => false,
        "keyword_argument" if fld("name") => false,
        "function_definition" | "class_definition" if fld("name") => false,
        "default_parameter" | "typed_default_parameter" if fld("name") => false,
        "parameters" | "lambda_parameters" | "typed_parameter" | "list_splat_pattern" | "dictionary_splat_pattern"
        | "dotted_name" | "aliased_import" | "import_statement" | "import_from_statement" | "relative_import"
        | "global_statement" | "nonlocal_statement" | "as_pattern_target" => false,
        _ => !is_target(n),
    }
}

fn is_self_name(n: Option<N<'_>>, src: &str) -> bool {
    n.is_some_and(|n| n.is("identifier") && matches!(n.n.utf8_text(src.as_bytes()).unwrap_or(""), "self" | "cls"))
}

// ── index ───────────────────────────────────────────────────────────────────

/// A function or method the project defines at module or class level.
#[derive(Clone)]
struct FuncRef<'t> {
    qual: String,
    node: N<'t>,
    cls: Option<N<'t>>,
}

/// An import at module level (`import a.b as c`, `from m import x as y`).
struct Import {
    /// `a.b` for `import a.b [as c]`; `m` for `from m import x`.
    module: String,
    /// `x` for `from m import x [as y]`; empty for `import …`.
    name: String,
    aliased: bool,
    from: bool,
}

struct Index<'t> {
    files: &'t [PyFile],
    funcs: HashMap<String, Vec<FuncRef<'t>>>,
    classes: HashMap<String, Vec<N<'t>>>,
    /// attribute reads (`obj.x`, Load) by attribute name
    attr_loads: HashMap<String, Vec<(N<'t>, usize)>>,
    /// attribute writes (`obj.x = …`, Store) by attribute name
    attr_stores: HashMap<String, Vec<N<'t>>>,
    /// `getattr(obj, "x"[, d])` calls by the constant name
    getattr_calls: HashMap<String, Vec<(N<'t>, usize)>>,
    /// call sites by callee name (`f(…)` → f, `o.m(…)` → m)
    calls: HashMap<String, Vec<N<'t>>>,
    /// module-level imports per file: bound name → import
    imports: Vec<HashMap<String, Import>>,
    /// all project bases of a class (by node), cached
    bases_cache: RefCell<HashMap<(usize, usize), Vec<N<'t>>>>,
}

fn load_files(root: &Path) -> Vec<PyFile> {
    let mut paths = Vec::new();
    let skip_dir = |n: &str| matches!(n, ".git" | "__pycache__" | "node_modules" | ".venv" | "venv") || n.starts_with("test");
    for e in walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !(e.file_type().is_dir() && skip_dir(e.file_name().to_str().unwrap_or(""))))
        .filter_map(|e| e.ok())
    {
        let name = e.file_name().to_str().unwrap_or("");
        if e.file_type().is_file() && name.ends_with(".py") && !name.starts_with("test_") {
            paths.push(e.into_path());
        }
    }
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_python::LANGUAGE.into()).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for p in paths {
        let Ok(src) = std::fs::read_to_string(&p) else { continue };
        let Some(tree) = parser.parse(&src, None) else { continue };
        let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
        out.push(PyFile { rel, src, tree });
    }
    out
}

/// `def`/`class` nodes directly in a block, decorators unwrapped.
fn defs_in<'t>(block: N<'t>) -> Vec<N<'t>> {
    let mut out = Vec::new();
    for c in block.kids() {
        let d = if c.is("decorated_definition") { c.field("definition") } else { Some(c) };
        if let Some(d) = d.filter(|d| matches!(d.kind(), "function_definition" | "class_definition")) {
            out.push(d);
        }
    }
    out
}

impl<'t> Index<'t> {
    fn new(files: &'t [PyFile]) -> Self {
        let mut idx = Index {
            files,
            funcs: HashMap::new(),
            classes: HashMap::new(),
            attr_loads: HashMap::new(),
            attr_stores: HashMap::new(),
            getattr_calls: HashMap::new(),
            calls: HashMap::new(),
            imports: Vec::new(),
            bases_cache: RefCell::new(HashMap::new()),
        };
        for (f, file) in files.iter().enumerate() {
            let root = N { f, n: file.tree.root_node() };
            idx.index_defs(root, None);
            let mut imps = HashMap::new();
            for st in root.kids() {
                idx.collect_import(st, &mut imps);
            }
            idx.imports.push(imps);
            for (seq, n) in root.walk().into_iter().enumerate() {
                match n.kind() {
                    "attribute" => {
                        let Some(a) = n.field("attribute") else { continue };
                        let name = idx.text(a).to_string();
                        match ctx_of(n) {
                            Ctx::Load => idx.attr_loads.entry(name).or_default().push((n, seq)),
                            Ctx::Store => idx.attr_stores.entry(name).or_default().push(n),
                            Ctx::Del | Ctx::Other => {}
                        }
                    }
                    "call" => {
                        let Some(fun) = n.field("function") else { continue };
                        if let Some(name) = idx.callee_name(fun) {
                            if name == "getattr" && fun.is("identifier") {
                                let args = positional_args(n);
                                if args.len() >= 2 && args[1].is("string") {
                                    let k = const_key(Some(args[1]), &file.src);
                                    if k != "*" {
                                        idx.getattr_calls.entry(k).or_default().push((n, seq));
                                    }
                                }
                            }
                            idx.calls.entry(name).or_default().push(n);
                        }
                    }
                    _ => {}
                }
            }
        }
        idx
    }

    fn index_defs(&mut self, block: N<'t>, cls: Option<N<'t>>) {
        for d in defs_in(block) {
            let Some(name) = d.field("name").map(|n| self.text(n).to_string()) else { continue };
            if d.is("function_definition") {
                let qual = match cls {
                    Some(c) => format!("{}.{}", self.def_name(c), name),
                    None => name.clone(),
                };
                self.funcs.entry(name).or_default().push(FuncRef { qual, node: d, cls });
            } else {
                self.classes.entry(name).or_default().push(d);
                if let Some(body) = d.field("body") {
                    self.index_defs(body, Some(d));
                }
            }
        }
    }

    fn collect_import(&self, st: N<'t>, out: &mut HashMap<String, Import>) {
        match st.kind() {
            "import_statement" => {
                for c in st.kids() {
                    let (bound, module, aliased) = match c.kind() {
                        "dotted_name" => {
                            let t = self.text(c).to_string();
                            (t.split('.').next().unwrap_or("").to_string(), t, false)
                        }
                        "aliased_import" => (
                            c.field("alias").map(|a| self.text(a).to_string()).unwrap_or_default(),
                            c.field("name").map(|a| self.text(a).to_string()).unwrap_or_default(),
                            true,
                        ),
                        _ => continue,
                    };
                    out.entry(bound).or_insert(Import { module, name: String::new(), aliased, from: false });
                }
            }
            "import_from_statement" => {
                let Some(m) = st.field("module_name") else { return };
                if !m.is("dotted_name") {
                    return; // relative import: a project module
                }
                let module = self.text(m).to_string();
                let mut cur = st.n.walk();
                let names: Vec<_> = st.n.children_by_field_name("name", &mut cur).map(|c| st.wrap(c)).collect();
                for c in names {
                    let (bound, name, aliased) = match c.kind() {
                        "dotted_name" => (self.text(c).to_string(), self.text(c).to_string(), false),
                        "aliased_import" => (
                            c.field("alias").map(|a| self.text(a).to_string()).unwrap_or_default(),
                            c.field("name").map(|a| self.text(a).to_string()).unwrap_or_default(),
                            true,
                        ),
                        _ => continue,
                    };
                    out.entry(bound).or_insert(Import { module: module.clone(), name, aliased, from: true });
                }
            }
            _ => {}
        }
    }

    fn text(&self, n: N<'t>) -> &'t str {
        n.n.utf8_text(self.files[n.f].src.as_bytes()).unwrap_or("")
    }

    fn rel(&self, n: N<'t>) -> &'t str {
        &self.files[n.f].rel
    }

    fn src(&self, n: N<'t>) -> &'t str {
        &self.files[n.f].src
    }

    /// Source text, whitespace collapsed, cut to `max` characters.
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

    fn def_name(&self, d: N<'t>) -> &'t str {
        d.field("name").map(|n| self.text(n)).unwrap_or("")
    }

    fn module(&self, f: usize) -> N<'t> {
        N { f, n: self.files[f].tree.root_node() }
    }

    /// `f(…)` → f, `o.m(…)` → m; anything else → None.
    fn callee_name(&self, fun: N<'t>) -> Option<String> {
        match fun.kind() {
            "identifier" => Some(self.text(fun).to_string()),
            "attribute" => fun.field("attribute").map(|a| self.text(a).to_string()),
            _ => None,
        }
    }

    fn ident_is(&self, n: Option<N<'t>>, name: &str) -> bool {
        n.is_some_and(|n| n.is("identifier") && self.text(n) == name)
    }

    fn is_self(&self, n: Option<N<'t>>) -> bool {
        is_self_name(n, self.src_of(n))
    }

    fn src_of(&self, n: Option<N<'t>>) -> &'t str {
        n.map(|n| self.src(n)).unwrap_or("")
    }
}

fn enclosing_func<'t>(n: N<'t>) -> N<'t> {
    let mut p = n.n.parent();
    while let Some(x) = p {
        if x.kind() == "function_definition" {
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

fn enclosing_class<'t>(n: N<'t>) -> Option<N<'t>> {
    let mut p = n.n.parent();
    while let Some(x) = p {
        if x.kind() == "class_definition" {
            return Some(n.wrap(x));
        }
        p = x.parent();
    }
    None
}

fn is_module(n: N<'_>) -> bool {
    n.is("module")
}

// ── classes, methods, parameters ───────────────────────────────────────────

impl<'t> Index<'t> {
    /// Direct project bases of a class (a base name defined exactly once).
    fn bases(&self, cls: N<'t>) -> Vec<N<'t>> {
        let mut out = Vec::new();
        let Some(sup) = cls.field("superclasses") else { return out };
        for b in sup.kids() {
            let name = match b.kind() {
                "identifier" => Some(self.text(b)),
                "attribute" => b.field("attribute").map(|a| self.text(a)),
                _ => None,
            };
            if let Some(cs) = name.and_then(|n| self.classes.get(n)) {
                if cs.len() == 1 {
                    out.push(cs[0]);
                }
            }
        }
        out
    }

    fn all_bases(&self, cls: N<'t>) -> Vec<N<'t>> {
        let key = (cls.f, cls.n.id());
        if let Some(v) = self.bases_cache.borrow().get(&key) {
            return v.clone();
        }
        let v = self.all_bases_depth(cls, 0);
        self.bases_cache.borrow_mut().insert(key, v.clone());
        v
    }

    fn all_bases_depth(&self, cls: N<'t>, depth: usize) -> Vec<N<'t>> {
        let mut out = Vec::new();
        for b in self.bases(cls) {
            out.push(b);
            if depth < 5 {
                out.extend(self.all_bases_depth(b, depth + 1));
            }
        }
        out
    }

    fn subclasses(&self, cls: N<'t>) -> Vec<N<'t>> {
        self.classes.values().flatten().copied().filter(|c| self.all_bases(*c).contains(&cls)).collect()
    }

    /// `cls.name` or the nearest base's.
    fn find_method(&self, cls: N<'t>, name: &str, depth: usize) -> Option<FuncRef<'t>> {
        if let Some(body) = cls.field("body") {
            for d in defs_in(body) {
                if d.is("function_definition") && self.def_name(d) == name {
                    return Some(FuncRef { qual: format!("{}.{}", self.def_name(cls), name), node: d, cls: Some(cls) });
                }
            }
        }
        if depth < 5 {
            for b in self.bases(cls) {
                if let Some(m) = self.find_method(b, name, depth + 1) {
                    return Some(m);
                }
            }
        }
        None
    }

    fn unique_class(&self, name: &str) -> Option<N<'t>> {
        self.classes.get(name).filter(|c| c.len() == 1).map(|c| c[0])
    }

    fn params(&self, func: N<'t>) -> Params {
        let mut p = Params::default();
        let Some(ps) = func.field("parameters") else { return p };
        let mut positional = true;
        for c in ps.kids() {
            let ident = |n: N<'t>| -> Option<String> {
                match n.kind() {
                    "identifier" => Some(self.text(n).to_string()),
                    "default_parameter" | "typed_default_parameter" => n.field("name").map(|x| self.text(x).to_string()),
                    "typed_parameter" => n.kids().into_iter().find(|k| k.is("identifier")).map(|x| self.text(x).to_string()),
                    _ => None,
                }
            };
            let splat = |n: N<'t>| n.kids().into_iter().find(|k| k.is("identifier")).map(|x| self.text(x).to_string());
            // `*args: T` is a typed_parameter around the splat
            let inner = if c.is("typed_parameter") {
                c.kids().into_iter().find(|k| matches!(k.kind(), "list_splat_pattern" | "dictionary_splat_pattern"))
            } else {
                None
            };
            let c = inner.unwrap_or(c);
            match c.kind() {
                "list_splat_pattern" => {
                    p.vararg = splat(c);
                    positional = false;
                }
                "dictionary_splat_pattern" => p.kwarg = splat(c),
                "keyword_separator" => positional = false,
                "positional_separator" => p.posonly = p.positional.len(),
                _ => {
                    if let Some(n) = ident(c) {
                        if positional {
                            p.positional.push(n);
                        } else {
                            p.kwonly.push(n);
                        }
                    }
                }
            }
        }
        p
    }

    fn is_staticmethod(&self, func: N<'t>) -> bool {
        let Some(dd) = func.parent().filter(|p| p.is("decorated_definition")) else { return false };
        dd.kids().into_iter().filter(|k| k.is("decorator")).any(|d| d.kids().first().is_some_and(|e| e.is("identifier") && self.text(*e) == "staticmethod"))
    }

    /// Which parameter of `func` receives `arg` at `call`. `self`/`cls` is
    /// implicit for `obj.m(…)`, `super().m(…)` and `C(…)` (→ `__init__`);
    /// it is explicit for `Base.m(self, …)`. `kw` = the keyword argument
    /// (`Some(None)` for `**kwargs`).
    fn param_for(&self, func: N<'t>, call: N<'t>, arg: N<'t>, kw: Option<Option<String>>) -> Option<String> {
        let ps = self.params(func);
        let mut params = ps.positional.clone();
        let has_self = params.first().is_some_and(|f| f == "self" || f == "cls") && !self.is_staticmethod(func);
        let f = call.field("function");
        let args = positional_args(call);
        let explicit_self = f.is_some_and(|f| {
            f.is("attribute")
                && f.field("object").is_some_and(|o| {
                    o.is("identifier") && !matches!(self.text(o), "self" | "cls") && self.text(o).starts_with(|c: char| c.is_uppercase())
                })
        }) && self.is_self(args.first().copied());
        if has_self && !explicit_self {
            params.remove(0);
        }
        if let Some(kw) = kw {
            let kw = kw?;
            let named: Vec<&String> = ps.positional[ps.posonly..].iter().chain(ps.kwonly.iter()).collect();
            return named.into_iter().find(|n| **n == kw).cloned();
        }
        let i = args.iter().position(|a| *a == arg)?;
        params.get(i).cloned().or(ps.vararg)
    }
}

#[derive(Default)]
struct Params {
    /// positional parameters (posonly included), in order
    positional: Vec<String>,
    /// how many of `positional` are positional-only (before `/`)
    posonly: usize,
    kwonly: Vec<String>,
    vararg: Option<String>,
    kwarg: Option<String>,
}

// ── project vs library ─────────────────────────────────────────────────────

impl<'t> Index<'t> {
    fn project_module(&self, dotted: &str) -> bool {
        let path = dotted.replace('.', "/");
        self.files.iter().any(|f| {
            f.rel == format!("{path}.py") || f.rel.starts_with(&format!("{path}/")) || f.rel.ends_with(&format!("/{path}.py"))
        })
    }

    fn module_by_dotted(&self, dotted: &str) -> Option<usize> {
        let path = dotted.replace('.', "/");
        self.files.iter().position(|f| {
            f.rel == format!("{path}.py") || f.rel.ends_with(&format!("/{path}.py")) || f.rel == format!("{path}/__init__.py")
        })
    }

    /// Is the callee / name rooted at something outside the project?
    ///  - a name imported from an external module (`os.environ.get`);
    ///  - a name imported from a project module where it is bound to an
    ///    external construction (`UP = Gauge(…)`, then `UP.labels(…)`),
    ///    followed through `import pkg.mod as m; m.X`;
    ///  - a module-level name in this file bound the same way.
    fn is_external_path(&self, fun: N<'t>) -> bool {
        self.is_external_depth(fun, 0)
    }

    fn is_external_depth(&self, fun: N<'t>, depth: usize) -> bool {
        let mut chain: Vec<&str> = Vec::new();
        let mut root = fun;
        while root.is("attribute") {
            if let Some(a) = root.field("attribute") {
                chain.insert(0, self.text(a));
            }
            match root.field("object") {
                Some(o) => root = o,
                None => return false,
            }
        }
        if !root.is("identifier") || depth > 3 {
            return false;
        }
        self.name_is_external(root.f, self.text(root), chain.first().copied(), depth)
    }

    fn name_is_external(&self, f: usize, name: &str, first_attr: Option<&str>, depth: usize) -> bool {
        if let Some(imp) = self.imports[f].get(name) {
            if !self.project_module(&imp.module) {
                return true;
            }
            // `from pkg.m import X` → X in pkg.m; `import pkg.m as m` → m.X
            // in pkg.m; plain `import pkg.m` binds `pkg`, not the module
            let target = if imp.from || imp.aliased { self.module_by_dotted(&imp.module) } else { None };
            let bound = if imp.from { Some(imp.name.as_str()) } else { first_attr };
            return match (target, bound) {
                (Some(t), Some(b)) => self.bound_externally(t, b, depth),
                _ => false,
            };
        }
        self.bound_externally(f, name, depth)
    }

    /// `name = <expression rooted at an external import>` at module level
    /// (the first such assignment decides, as in Python's module order).
    fn bound_externally(&self, f: usize, name: &str, depth: usize) -> bool {
        let m = self.module(f);
        for st in m.kids() {
            let Some(a) = st.kids().into_iter().next().filter(|a| st.is("expression_statement") && a.is("assignment")) else {
                continue;
            };
            if !assign_targets(a).iter().any(|t| t.is("identifier") && self.text(*t) == name) {
                continue;
            }
            let Some(mut v) = assign_value(a) else { continue };
            while matches!(v.kind(), "call" | "attribute" | "subscript") {
                let next = match v.kind() {
                    "call" => v.field("function"),
                    "attribute" => v.field("object"),
                    _ => v.field("value"),
                };
                match next {
                    Some(n) => v = n,
                    None => break,
                }
            }
            if v.is("identifier") && self.text(v) != name {
                return self.name_is_external(f, self.text(v), None, depth + 1);
            }
            return false;
        }
        false
    }

    /// Where the object `e` evaluates to comes from, when that can be shown
    /// without guessing: a description of the library call that built it,
    /// or None (a project object, or unknown).
    ///  - `lib(…)` rooted at an external import → a library object;
    ///    `copy.deepcopy(x)` / `copy(x)` → whatever x is;
    ///  - `obj.m(…)` on a library object → a library object;
    ///  - `x[k]`, `obj.attr` → follow the container / owner;
    ///  - a local name → every assignment to it must be a library object
    ///    (`x = None` only adds the None case); `self.y` → every
    ///    `self.y = …` in the class must be.
    fn library_origin(&self, e: N<'t>, depth: usize) -> Option<String> {
        if depth > 6 {
            return None;
        }
        match e.kind() {
            "call" => {
                let f = e.field("function")?;
                let name = self.callee_name(f);
                if self.is_external_path(f) {
                    if name.as_deref().is_some_and(|n| COPIES.contains(&n)) {
                        let a = positional_args(e).into_iter().next()?;
                        return self.library_origin(a, depth + 1);
                    }
                    return Some(self.short(f, 40));
                }
                if f.is("attribute") {
                    let o = self.library_origin(f.field("object")?, depth + 1)?;
                    return Some(format!("{o}.{}()", self.text(f.field("attribute")?)));
                }
                None
            }
            "subscript" => self.library_origin(e.field("value")?, depth + 1),
            "attribute" => {
                let obj = e.field("object")?;
                let attr = self.text(e.field("attribute")?);
                if self.is_self(Some(obj)) {
                    let cls = enclosing_class(e)?;
                    let mut srcs = Vec::new();
                    for a in cls.walk().into_iter().filter(|n| n.is("assignment")) {
                        let hit = assign_targets(a).into_iter().any(|t| {
                            t.is("attribute")
                                && t.field("attribute").is_some_and(|x| self.text(x) == attr)
                                && self.ident_is(t.field("object"), "self")
                        });
                        if hit {
                            srcs.extend(assign_value(a));
                        }
                    }
                    return self.all_library(&srcs, depth);
                }
                let o = self.library_origin(obj, depth + 1)?;
                Some(format!("{o}.{attr}"))
            }
            "identifier" => {
                let func = enclosing_func(e);
                let name = self.text(e);
                if self.is_external_path(e) {
                    return Some(name.to_string());
                }
                if is_module(func) || self.params(func).positional.iter().chain(self.params(func).kwonly.iter()).any(|p| p == name) {
                    return None;
                }
                // every `name = v` (each link of `a = b = v` has value v);
                // a for/augmented/annotated binding makes the type unknown
                let mut srcs = Vec::new();
                for n in func.walk() {
                    let named = |t: Option<N<'t>>| t.is_some_and(|t| t.is("identifier") && self.text(t) == name);
                    match n.kind() {
                        "assignment" if named(n.field("left")) => {
                            if n.field("type").is_some() {
                                return None;
                            }
                            srcs.extend(assign_value(n));
                        }
                        "for_statement" | "augmented_assignment" if named(n.field("left")) => return None,
                        _ => {}
                    }
                }
                self.all_library(&srcs, depth)
            }
            _ => None,
        }
    }

    fn all_library(&self, srcs: &[N<'t>], depth: usize) -> Option<String> {
        let srcs: Vec<N<'t>> = srcs.iter().copied().filter(|s| !s.is("none")).collect();
        if srcs.is_empty() {
            return None;
        }
        let outs: Vec<Option<String>> = srcs.iter().map(|s| self.library_origin(*s, depth + 1)).collect();
        if outs.iter().all(|o| o.is_some()) {
            outs.into_iter().next().flatten()
        } else {
            None
        }
    }
}

// ── values ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum VKind {
    Local,
    Attr,
    /// written into a library object: the value leaves the project here
    Sink,
    Return,
    Param,
    /// an element or derived expression (classified in place, not followed)
    Expr,
}

impl VKind {
    fn label(self) -> &'static str {
        match self {
            VKind::Local => "local",
            VKind::Attr => "attr",
            VKind::Sink => "sink",
            VKind::Return => "return",
            VKind::Param => "param",
            VKind::Expr => "expr",
        }
    }
}

/// A tracked value: where it lives and how it got there.
#[derive(Clone)]
struct Value<'t> {
    kind: VKind,
    name: String,
    /// the function (or module) it lives in
    func: N<'t>,
    rel: String,
    line: usize,
    /// how it got here, human-readable, starting with `changed: …`
    via: Vec<String>,
    /// key path below this value, if it is a container
    keys: Vec<String>,
    /// attr: written as `self.x` (vs `other.x`)
    self_write: bool,
    /// the calls through which the value entered the functions it is in,
    /// innermost last: a return goes back to that call only
    ctx: Vec<N<'t>>,
}

type VKey = (VKind, String, usize, usize, usize, Vec<String>, Vec<(usize, usize)>);

impl<'t> Value<'t> {
    fn new(kind: VKind, name: impl Into<String>, func: N<'t>, rel: &str, line: usize, via: Vec<String>) -> Self {
        Value { kind, name: name.into(), func, rel: rel.to_string(), line, via, keys: Vec::new(), self_write: true, ctx: Vec::new() }
    }
    fn with_keys(mut self, keys: Vec<String>) -> Self {
        self.keys = keys;
        self
    }
    /// Identity of a tracked value. A local is one definition: two
    /// assignments to the same name in one function are two values (their
    /// reads differ), so the line is part of the key. Other kinds are one
    /// value per name and owner.
    fn key(&self) -> VKey {
        let line = if self.kind == VKind::Local { self.line } else { 0 };
        (self.kind, self.name.clone(), self.func.f, self.func.n.id(), line, self.keys.clone(), self.ctx.iter().map(|c| (c.f, c.n.id())).collect())
    }
    fn candidate(&self) -> bool {
        self.via.iter().any(|s| s.contains("[candidate]"))
    }
    /// The value as a callee's parameter, entered from `call` while `from`
    /// was being followed.
    fn entered(mut self, from: &Value<'t>, call: N<'t>) -> Self {
        let mut c = from.ctx.clone();
        c.push(call);
        if c.len() > MAX_CTX {
            c.remove(0);
        }
        self.ctx = c;
        self
    }
}

/// Calls remembered per value; past this the outermost is forgotten and a
/// return from that depth goes back to every caller (sound, less precise).
const MAX_CTX: usize = 3;

/// A value derived while following `from` is in the same calls, unless it
/// entered a callee (it carries its own) or went into an attribute (any code
/// can read it, so its returns are not tied to a call).
fn inherit_ctx<'t>(nv: &mut Value<'t>, from: &Value<'t>) {
    if nv.ctx.is_empty() && nv.kind != VKind::Attr {
        nv.ctx = from.ctx.clone();
    }
}

/// What happens to a value at one read.
enum R<'t> {
    Use(UseKind, UseDetail, Option<Value<'t>>),
    Flow(Value<'t>),
    Lost(String),
    /// `for k in v`: k selects v's elements (`v[k]`)
    KeyOf(Value<'t>),
    /// an element taken out of the value at this node, by this key
    Elem(N<'t>, Value<'t>, String),
}

fn detail(at: &str, expr: String) -> UseDetail {
    UseDetail { at: at.to_string(), expr, ..Default::default() }
}

// ── 1. changed values ──────────────────────────────────────────────────────

impl<'t> Index<'t> {
    fn where_of(&self, v: &Value<'t>) -> String {
        let fname = if is_module(v.func) { "<module>" } else { self.def_name(v.func) };
        format!("{}:{} {}", v.rel, v.line, fname)
    }

    /// The values an assignment target pattern names.
    fn target_values(&self, t: N<'t>, func: N<'t>, rel: &str, ln: usize, via: &[String]) -> Vec<Value<'t>> {
        match t.kind() {
            "identifier" => vec![Value::new(VKind::Local, self.text(t), func, rel, ln, via.to_vec())],
            "attribute" => {
                let obj = t.field("object");
                let attr = t.field("attribute").map(|a| self.text(a)).unwrap_or("");
                let is_self = self.is_self(obj);
                let lib = if is_self { None } else { obj.and_then(|o| self.library_origin(o, 0)) };
                if let Some(lib) = lib {
                    // `newroot.find('content').text = v`: the receiver is a library
                    // object, so the value leaves the project here. Following
                    // `.text` by name would pull in every project `.text`.
                    let mut via = via.to_vec();
                    via.push(format!("{rel}:{ln} written into a library object ({lib})"));
                    vec![Value::new(VKind::Sink, attr, func, rel, ln, via)]
                } else {
                    let mut v = Value::new(VKind::Attr, attr, func, rel, ln, via.to_vec());
                    v.self_write = is_self;
                    vec![v]
                }
            }
            "subscript" => {
                let mut base = t;
                let mut keys = Vec::new();
                while base.is("subscript") {
                    keys.insert(0, self.slice_key(base));
                    match base.field("value") {
                        Some(b) => base = b,
                        None => return Vec::new(),
                    }
                }
                self.target_values(base, func, rel, ln, via).into_iter().map(|v| v.with_keys(keys.clone())).collect()
            }
            "list_splat_pattern" | "list_splat" => Vec::new(),
            k if PATTERNS.contains(&k) => t.kids().into_iter().flat_map(|e| self.target_values(e, func, rel, ln, via)).collect(),
            _ => Vec::new(),
        }
    }

    /// The constant key of `x[k]`, or `*`.
    fn slice_key(&self, sub: N<'t>) -> String {
        let mut cur = sub.n.walk();
        let ks: Vec<_> = sub.n.children_by_field_name("subscript", &mut cur).map(|c| unparen(sub.wrap(c))).collect();
        if ks.len() == 1 {
            const_key(Some(ks[0]), self.src(sub))
        } else {
            "*".into()
        }
    }

    fn changed_values(&self, diff: &str) -> Vec<Value<'t>> {
        let mut vals = Vec::new();
        for (dp, lines) in added_lines(diff) {
            // diff paths are repo-relative; the index may be rooted lower (src/)
            let Some(f) = (0..self.files.len())
                .filter(|&f| dp == self.files[f].rel || dp.ends_with(&format!("/{}", self.files[f].rel)))
                .max_by_key(|&f| self.files[f].rel.len())
            else {
                continue;
            };
            let rel = self.files[f].rel.as_str();
            for n in self.module(f).preorder() {
                let ln = n.line();
                if !lines.contains(&ln) {
                    continue;
                }
                let func = enclosing_func(n);
                let via = |n: N<'t>| vec![format!("changed: {}", self.short(n, 70))];
                match n.kind() {
                    "assignment" => {
                        if n.parent().is_some_and(|p| p.is("assignment") && p.field("right") == Some(n)) {
                            continue; // the inner link of `a = b = v`: handled with the outer one
                        }
                        let mut cur = Some(n);
                        while let Some(a) = cur {
                            if let Some(t) = a.field("left") {
                                vals.extend(self.target_values(t, func, rel, ln, &via(n)));
                            }
                            cur = a.field("right").filter(|r| r.is("assignment"));
                        }
                    }
                    "augmented_assignment" => {
                        if let Some(t) = n.field("left") {
                            vals.extend(self.target_values(t, func, rel, ln, &via(n)));
                        }
                    }
                    "return_statement" if !n.kids().is_empty() && !is_module(func) => {
                        vals.push(Value::new(VKind::Return, self.def_name(func), func, rel, ln, via(n)));
                    }
                    "call" => {
                        let Some(fun) = n.field("function").filter(|f| f.is("attribute")) else { continue };
                        let attr = fun.field("attribute").map(|a| self.text(a)).unwrap_or("");
                        if matches!(attr, "append" | "extend" | "insert" | "update" | "setdefault") {
                            if let Some(o) = fun.field("object") {
                                vals.extend(self.target_values(o, func, rel, ln, &via(n)));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut seen = HashSet::new();
        vals.into_iter().filter(|v| seen.insert(v.key())).collect()
    }
}

// ── 2. reads of a value ────────────────────────────────────────────────────

impl<'t> Index<'t> {
    fn locally_bound(&self, func: N<'t>, name: &str) -> bool {
        if is_module(func) {
            return false;
        }
        let ps = self.params(func);
        if ps.positional.iter().chain(ps.kwonly.iter()).chain(ps.vararg.iter()).chain(ps.kwarg.iter()).any(|p| p == name) {
            return true;
        }
        func.walk().into_iter().any(|n| n.is("identifier") && self.text(n) == name && ctx_of(n) == Ctx::Store)
    }

    /// Classes with a `.name = …` write inside them.
    fn attr_writers(&self, name: &str) -> HashSet<N<'t>> {
        self.attr_stores.get(name).into_iter().flatten().filter_map(|n| enclosing_class(*n)).collect()
    }

    /// The nodes that read value `v`, each with "read by name on an object
    /// of unknown class" (approx).
    fn reads_of(&self, v: &Value<'t>) -> Vec<(N<'t>, bool)> {
        let mut out = Vec::new();
        match v.kind {
            VKind::Local => {
                let scope = v.func;
                for n in scope.walk() {
                    if !is_name_load(n) || self.text(n) != v.name {
                        continue;
                    }
                    let ef = enclosing_func(n);
                    if (ef == scope || is_module(scope) && !self.locally_bound(ef, &v.name)) && (n.line() >= v.line || is_module(scope)) {
                        out.push((n, false));
                    }
                }
            }
            VKind::Attr => {
                // `self.x` written in class C: reads of `self.x` in C and its
                // subclasses are exact; `obj.x` elsewhere is read by name and
                // exact only when one class family writes x. The owner is the
                // class whose instances carry x: for `self.x = …` the enclosing
                // class; for `obj.x = …`, the only writer class if unique.
                let writers = self.attr_writers(&v.name);
                let mut owner = if !is_module(v.func) && v.self_write { enclosing_class(v.func) } else { None };
                if owner.is_none() {
                    let owners: Vec<N<'t>> = self.classes.values().flatten().copied().filter(|c| writers.contains(c)).collect();
                    owner = if owners.len() == 1 { Some(owners[0]) } else { None };
                }
                let family: HashSet<N<'t>> = match owner {
                    Some(o) => std::iter::once(o).chain(self.subclasses(o)).collect(),
                    None => HashSet::new(),
                };
                let in_family = owner.is_some() && writers.is_subset(&family);
                let mut hits: Vec<(N<'t>, usize, bool)> = Vec::new();
                for (n, seq) in self.getattr_calls.get(&v.name).into_iter().flatten() {
                    hits.push((*n, *seq, !in_family));
                }
                for (n, seq) in self.attr_loads.get(&v.name).into_iter().flatten() {
                    let rc = enclosing_class(*n);
                    let is_self = self.is_self(n.field("object"));
                    if is_self {
                        if let (Some(o), Some(rc)) = (owner, rc) {
                            if rc == o || self.all_bases(rc).contains(&o) {
                                hits.push((*n, *seq, false));
                                continue;
                            }
                        }
                        if owner.is_none() && rc.is_some_and(|rc| writers.contains(&rc)) {
                            hits.push((*n, *seq, true));
                        }
                    } else {
                        hits.push((*n, *seq, !in_family));
                    }
                }
                hits.sort_by_key(|(n, seq, _)| (n.f, *seq));
                out.extend(hits.into_iter().map(|(n, _, a)| (n, a)));
            }
            VKind::Return => {
                let mut cs: Vec<N<'t>> = self.calls.get(&v.name).cloned().unwrap_or_default();
                cs.sort_by_key(|c| (c.f, c.n.start_byte()));
                // entered through a known call: it returns there only
                if let Some(top) = v.ctx.last() {
                    if cs.contains(top) {
                        cs = vec![*top];
                    }
                }
                out.extend(cs.into_iter().map(|c| (c, false)));
            }
            VKind::Param => {
                for n in v.func.walk() {
                    if is_name_load(n) && self.text(n) == v.name {
                        out.push((n, false));
                    }
                }
            }
            VKind::Sink | VKind::Expr => {}
        }
        out
    }

    /// Walk up subscripts / `.get(k)` that match the key path. Returns the
    /// node after consuming and the remaining keys; None = another key.
    fn consume_keys(&self, node: N<'t>, keys: &[String]) -> Option<(N<'t>, Vec<String>)> {
        let mut keys: VecDeque<String> = keys.iter().cloned().collect();
        let mut node = node;
        while let Some(k0) = keys.front().cloned() {
            let Some(p) = node.parent() else { break };
            let kv = if p.is("subscript") && p.field("value") == Some(node) {
                let kv = self.slice_key(p);
                Some((kv, p))
            } else if p.is("attribute")
                && p.field("object") == Some(node)
                && p.field("attribute").is_some_and(|a| matches!(self.text(a), "get" | "setdefault"))
            {
                let call = p.parent().filter(|c| c.is("call") && c.field("function") == Some(p));
                match call {
                    Some(c) if !positional_args(c).is_empty() => Some((const_key(positional_args(c).first().copied(), self.src(c)), c)),
                    _ => None,
                }
            } else {
                None
            };
            let Some((kv, next)) = kv else { break };
            if k0 != "*" && kv != "*" && kv != k0 {
                return None;
            }
            keys.pop_front();
            node = next;
        }
        Some((node, keys.into_iter().collect()))
    }

    /// `v[k]` nodes in the loop variable's function where k is the loop variable.
    fn key_selections(&self, v: &Value<'t>, key_var: &Value<'t>) -> Vec<N<'t>> {
        key_var
            .func
            .walk()
            .into_iter()
            .filter(|n| {
                if !n.is("subscript") || self.slice_text(*n).as_deref() != Some(key_var.name.as_str()) {
                    return false;
                }
                let Some(base) = n.field("value") else { return false };
                (base.is("identifier") && self.text(base) == v.name)
                    || (base.is("attribute") && base.field("attribute").is_some_and(|a| self.text(a) == v.name))
            })
            .collect()
    }

    /// The slice of `x[k]` when it is a bare name.
    fn slice_text(&self, sub: N<'t>) -> Option<String> {
        let mut cur = sub.n.walk();
        let ks: Vec<_> = sub.n.children_by_field_name("subscript", &mut cur).map(|c| unparen(sub.wrap(c))).collect();
        (ks.len() == 1 && ks[0].is("identifier")).then(|| self.text(ks[0]).to_string())
    }
}

// ── 3. what happens at a read ──────────────────────────────────────────────

/// Python's AST class name for a tree-sitter node kind (for loss messages,
/// so they read the same whatever the parser).
fn py_name(n: N<'_>) -> &'static str {
    match n.kind() {
        "call" => "Call",
        "assignment" => {
            if n.field("type").is_some() {
                "AnnAssign"
            } else {
                "Assign"
            }
        }
        "named_expression" => "NamedExpr",
        "delete_statement" => "Delete",
        "conditional_expression" => "IfExp",
        "lambda" => "Lambda",
        "list_splat" => "Starred",
        "dictionary_splat" => "keyword",
        "yield" if n.n.child(1).is_some_and(|c| c.kind() == "from") => "YieldFrom",
        "yield" => "Yield",
        "await" => "Await",
        "unary_operator" => "UnaryOp",
        "keyword_argument" => "keyword",
        "if_clause" | "for_in_clause" => "comprehension",
        "assert_statement" => "Assert",
        "raise_statement" => "Raise",
        "slice" => "Slice",
        "with_item" | "with_clause" => "withitem",
        "for_statement" => "For",
        "while_statement" => "While",
        "if_statement" | "elif_clause" => "If",
        "return_statement" => "Return",
        "subscript" => "Subscript",
        "attribute" => "Attribute",
        "binary_operator" => "BinOp",
        "boolean_operator" => "BoolOp",
        "comparison_operator" => "Compare",
        "interpolation" => "FormattedValue",
        "string" => "JoinedStr",
        "dictionary" => "Dict",
        "list" => "List",
        "tuple" | "expression_list" => "Tuple",
        "set" => "Set",
        "list_comprehension" => "ListComp",
        "set_comprehension" => "SetComp",
        "dictionary_comprehension" => "DictComp",
        "generator_expression" => "GeneratorExp",
        "pair" => "Dict",
        "print_statement" => "Print",
        "global_statement" => "Global",
        "match_statement" => "Match",
        "case_clause" => "match_case",
        "decorator" => "FunctionDef",
        "default_parameter" | "typed_default_parameter" => "arguments",
        "augmented_assignment" => "AugAssign",
        "expression_statement" => "Expr",
        "type" => "AnnAssign",
        _ => "Other",
    }
}

fn is_container(n: N<'_>) -> bool {
    CONTAINERS.contains(&n.kind())
}

impl<'t> Index<'t> {
    /// A branch whose arms put the element into different collections or
    /// emit it at different points (append / yield / write): the output
    /// order is decided here.
    fn partitions(&self, stmt: N<'t>) -> bool {
        let (body, orelse): (Vec<N<'t>>, Vec<N<'t>>) = match stmt.kind() {
            "if_statement" => {
                let mut cur = stmt.n.walk();
                let alts = stmt.n.children_by_field_name("alternative", &mut cur).map(|c| stmt.wrap(c)).collect();
                (stmt.field("consequence").into_iter().collect(), alts)
            }
            "elif_clause" => {
                let Some(parent) = stmt.parent() else { return false };
                let mut cur = parent.n.walk();
                let alts: Vec<N<'t>> = parent.n.children_by_field_name("alternative", &mut cur).map(|c| parent.wrap(c)).collect();
                let after = alts.iter().position(|a| *a == stmt).map(|i| alts[i + 1..].to_vec()).unwrap_or_default();
                (stmt.field("consequence").into_iter().collect(), after)
            }
            _ => return false,
        };
        let emits = |blocks: &[N<'t>]| {
            blocks.iter().any(|b| {
                b.walk().into_iter().any(|n| {
                    n.is("yield")
                        || (n.is("call")
                            && n.field("function").is_some_and(|f| {
                                f.is("attribute")
                                    && f.field("attribute").is_some_and(|a| matches!(self.text(a), "append" | "extend" | "insert" | "write"))
                            }))
                })
            })
        };
        emits(&body) || emits(&orelse)
    }

    fn classify(&self, node: N<'t>, v: &Value<'t>, keys: &[String]) -> Vec<R<'t>> {
        let Some(p) = sparent(node) else { return Vec::new() };
        let raw = node.parent();
        let func = enclosing_func(node);
        let rel = self.rel(node).to_string();
        let ln = node.line();
        let at = format!("{rel}:{ln}");
        let mut via = v.via.clone();
        via.push(format!("{at} {}", self.short(p, 60)));
        let use_ = |k: UseKind, d: UseDetail| vec![R::Use(k, d, None)];

        // iteration: `for x in v` gives v's keys when v is a mapping and its
        // elements when it is a sequence; the AST cannot tell, so both. What
        // matters downstream of a key is `v[x]`, picked up by `key_selections`.
        if matches!(p.kind(), "for_statement" | "for_in_clause") && p.field("right") == Some(node) {
            let mut out = Vec::new();
            if let Some(t) = p.field("left") {
                for tv in self.target_values(t, func, &rel, ln, &via) {
                    let mut el_via = via.clone();
                    el_via.push("(as element)".into());
                    let el = Value::new(tv.kind, tv.name.clone(), tv.func, &tv.rel, tv.line, el_via)
                        .with_keys(keys.get(1..).map(|k| k.to_vec()).unwrap_or_default());
                    out.push(R::KeyOf(tv));
                    out.push(R::Flow(el));
                }
            }
            return out;
        }
        // `x[v]`: the value selects, it is not consumed
        if p.is("subscript") && p.field("value") != Some(node) {
            return Vec::new();
        }
        if p.is("binary_operator") {
            let is_mod = p.n.child_by_field_name("operator").is_some_and(|o| o.kind() == "%");
            if !is_mod {
                let other = if p.field("left") == Some(node) { p.field("right") } else { p.field("left") };
                let mut d = detail(&at, self.short(p, 70));
                d.op = Some(self.short(node, 70));
                d.other = other.map(|o| self.short(o, 70));
                return use_(UseKind::Arithmetic, d);
            }
        }
        if p.is("augmented_assignment") && p.field("right") == Some(node) {
            let mut d = detail(&at, self.short(p, 70));
            d.op = Some(self.short(node, 70));
            d.other = p.field("left").map(|o| self.short(o, 70));
            return use_(UseKind::Arithmetic, d);
        }
        if p.is("comparison_operator") {
            let others: Vec<String> = p.kids().into_iter().filter(|x| *x != node).map(|x| self.short(x, 70)).collect();
            let mut d = detail(&at, self.short(p, 70));
            d.op = Some(self.short(node, 70));
            d.other = Some(others.join(", "));
            return use_(UseKind::Comparison, d);
        }
        let test_of = |p: N<'t>| -> Option<N<'t>> {
            match p.kind() {
                "if_statement" | "while_statement" | "elif_clause" => p.field("condition"),
                "conditional_expression" => p.kids().get(1).copied(),
                _ => None,
            }
        };
        if test_of(p) == Some(node) || p.is("boolean_operator") {
            let test = if p.is("boolean_operator") { p } else { node };
            let mut stmt = p;
            while matches!(stmt.kind(), "boolean_operator" | "not_operator" | "unary_operator") {
                match stmt.parent() {
                    Some(s) => stmt = s,
                    None => break,
                }
            }
            let kind = if self.partitions(stmt) { UseKind::Partition } else { UseKind::Branch };
            let mut d = detail(&at, self.short(test, 70));
            d.test = Some(self.short(test, 70));
            return use_(kind, d);
        }
        if p.is("not_operator") {
            return self.classify(p, v, keys);
        }
        // methods on the value
        if p.is("attribute") && p.field("object") == Some(node) {
            let attr = p.field("attribute").map(|a| self.text(a)).unwrap_or("");
            let call = p.parent().filter(|c| c.is("call") && c.field("function") == Some(p));
            let Some(call) = call else {
                return vec![R::Lost(format!("{at} member `.{attr}` of the value (needs types)"))];
            };
            let args = positional_args(call);
            if matches!(attr, "get" | "pop" | "setdefault") && !args.is_empty() {
                let kv = const_key(args.first().copied(), self.src(call));
                let mut ev = via.clone();
                ev.push(format!("element [{kv}]"));
                let elem = Value::new(VKind::Expr, format!("{}[{kv}]", self.short(node, 20)), func, &rel, ln, ev);
                return vec![R::Elem(call, elem, kv)];
            }
            if matches!(attr, "items" | "values" | "keys") {
                let elem = Value::new(VKind::Expr, format!("{}.{attr}()", self.short(node, 20)), func, &rel, ln, via.clone());
                return vec![R::Elem(call, elem, "*".into())];
            }
            if MUTATORS_SILENT.contains(&attr) {
                return Vec::new();
            }
            // a str/bytes method the project never defines: whatever the
            // receiver is, the call lands in the library. A use (None or a
            // non-string breaks it), and its result is derived from the value.
            if STR_METHODS.contains(&attr) && !self.funcs.contains_key(attr) {
                let mut dv = via.clone();
                dv.push(format!("derived by .{attr}()"));
                let derived = Value::new(VKind::Expr, format!("{}.{attr}()", self.short(node, 20)), func, &rel, ln, dv);
                let mut d = detail(&at, self.short(call, 70));
                d.op = Some(self.short(node, 70));
                let mut out = use_(UseKind::Format, d);
                out.extend(self.classify(call, &derived, &[]).into_iter().filter(|r| !matches!(r, R::Lost(_))));
                return out;
            }
            return vec![R::Lost(format!("{at} method `.{attr}()` called on the value (receiver type unknown)"))];
        }
        if p.is("subscript") && p.field("value") == Some(node) {
            let kv = self.slice_key(p);
            let mut ev = via.clone();
            ev.push(format!("element [{kv}]"));
            let elem = Value::new(VKind::Expr, format!("{}[{kv}]", self.short(node, 20)), func, &rel, ln, ev);
            return vec![R::Elem(p, elem, kv)];
        }
        if matches!(p.kind(), "list_comprehension" | "set_comprehension" | "dictionary_comprehension" | "generator_expression") {
            return vec![R::Lost(format!("{at} rebuilt in a comprehension (element flow not followed)"))];
        }
        // call argument
        let as_arg: Option<(N<'t>, Option<Option<String>>)> = if p.is("call") && positional_args(p).contains(&node) {
            Some((p, None))
        } else if p.is("keyword_argument") && p.field("value") == Some(node) {
            p.parent().and_then(|al| al.parent()).map(|c| (c, Some(p.field("name").map(|n| self.text(n).to_string()))))
        } else if p.is("dictionary_splat") && p.parent().is_some_and(|a| a.is("argument_list")) {
            p.parent().and_then(|al| al.parent()).map(|c| (c, Some(None)))
        } else {
            None
        };
        if let Some((call, kw)) = as_arg {
            return self.classify_arg(node, call, kw, v, keys, &via, &at);
        }
        if p.is("interpolation") || (p.is("binary_operator") && p.n.child_by_field_name("operator").is_some_and(|o| o.kind() == "%")) {
            let mut d = detail(&at, self.short(p, 70));
            d.op = Some(self.short(node, 70));
            return use_(UseKind::Format, d);
        }
        if p.is("assignment") && p.field("right") == Some(node) {
            let mut out = Vec::new();
            for t in assign_targets(p) {
                for mut nv in self.target_values(t, func, &rel, ln, &via) {
                    let mut k = keys.to_vec();
                    k.append(&mut nv.keys);
                    nv.keys = k;
                    out.push(R::Flow(nv));
                }
            }
            return out;
        }
        if p.is("return_statement") && !is_module(func) {
            return vec![R::Flow(Value::new(VKind::Return, self.def_name(func), func, &rel, ln, via).with_keys(keys.to_vec()))];
        }
        if is_container(p) || (p.is("dictionary_splat") && p.parent().is_some_and(|d| d.is("dictionary"))) {
            let mut key = "*".to_string();
            if let Some(pair) = raw.filter(|r| r.is("pair") && r.field("value") == Some(node)) {
                if let Some(k) = pair.field("key") {
                    if matches!(k.kind(), "string" | "integer" | "float" | "true" | "false" | "none") {
                        key = const_key(Some(k), self.src(k));
                    }
                }
            }
            let cont = if p.is("dictionary_splat") { p.parent().unwrap_or(p) } else { p };
            let mut k = vec![key];
            k.extend(keys.iter().cloned());
            return self.classify_container(cont, v, &k, &via);
        }
        if p.is("expression_statement") {
            return Vec::new();
        }
        vec![R::Lost(format!("{at} unhandled context {}: {}", py_name(p), self.short(p, 50)))]
    }

    /// The value (or a container holding it) is an argument of `call`.
    #[allow(clippy::too_many_arguments)]
    fn classify_arg(&self, node: N<'t>, call: N<'t>, kw: Option<Option<String>>, v: &Value<'t>, keys: &[String], via: &[String], at: &str) -> Vec<R<'t>> {
        let Some(f) = call.field("function") else { return Vec::new() };
        let name = self.callee_name(f);
        let nm = name.as_deref().unwrap_or("");
        let first = positional_args(call).first().copied() == Some(node);
        let ext = |op: N<'t>| {
            let mut d = detail(at, self.short(call, 70));
            d.op = Some(self.short(op, 70));
            d.callee = Some(self.short(f, 40));
            vec![R::Use(UseKind::ExternalCall, d, None)]
        };
        if matches!(nm, "isinstance" | "issubclass" | "callable" | "hasattr") && first {
            let mut d = detail(at, self.short(call, 70));
            d.test = Some(self.short(call, 70));
            return vec![R::Use(UseKind::Branch, d, None)];
        }
        if CONVERSIONS.contains(&nm) {
            let mut d = detail(at, self.short(call, 70));
            d.op = Some(self.short(node, 70));
            d.callee = Some(nm.to_string());
            return vec![R::Use(UseKind::Conversion, d, None)];
        }
        let targets = self.project_callees(call, nm);
        if targets.is_none() && self.is_external_path(f) {
            // `ThreadPoolExecutor(…)`, `os.environ.get(…)`: a library call
            return ext(node);
        }
        let mut res = Vec::new();
        match targets {
            None => {
                // decided at run time: follow every project candidate, flagged
                let cands = self.candidate_callees(nm);
                if cands.is_empty() {
                    return vec![R::Lost(format!("{at} argument to `{}`: target needs the receiver's type", self.short(f, 40)))];
                }
                res.push(R::Lost(format!(
                    "{at} `{}`: target decided at run time; following {} candidate(s) named `{nm}`",
                    self.short(f, 40),
                    cands.len()
                )));
                for t in cands {
                    if let Some(pn) = self.param_for(t.node, call, node, kw.clone()) {
                        let mut pv = via.to_vec();
                        pv.push(format!("→? {}({pn}) [candidate]", t.qual));
                        res.push(R::Flow(Value::new(VKind::Param, pn, t.node, self.rel(t.node), t.node.line(), pv).with_keys(keys.to_vec()).entered(v, call)));
                    }
                }
            }
            Some(ts) if !ts.is_empty() => {
                for t in ts {
                    match self.param_for(t.node, call, node, kw.clone()) {
                        Some(pn) => {
                            let mut pv = via.to_vec();
                            pv.push(format!("→ {}({pn})", t.qual));
                            res.push(R::Flow(Value::new(VKind::Param, pn, t.node, self.rel(t.node), t.node.line(), pv).with_keys(keys.to_vec()).entered(v, call)));
                        }
                        None => res.push(R::Lost(format!("{at} argument to {}: parameter not matched (*args/**kwargs)", t.qual))),
                    }
                }
            }
            Some(_) => return ext(node),
        }
        res
    }

    /// A container literal holding the value: follow the container.
    fn classify_container(&self, cont: N<'t>, v: &Value<'t>, keys: &[String], via: &[String]) -> Vec<R<'t>> {
        let Some(p) = sparent(cont) else { return vec![R::Lost(format!("{}:{} container in ?", self.rel(cont), cont.line()))] };
        let func = enclosing_func(cont);
        let rel = self.rel(cont).to_string();
        let ln = cont.line();
        if p.is("assignment") && p.field("right") == Some(cont) {
            let mut out = Vec::new();
            for t in assign_targets(p) {
                for mut nv in self.target_values(t, func, &rel, ln, via) {
                    let mut k = keys.to_vec();
                    k.append(&mut nv.keys);
                    nv.keys = k;
                    out.push(R::Flow(nv));
                }
            }
            return out;
        }
        if p.is("return_statement") && !is_module(func) {
            return vec![R::Flow(Value::new(VKind::Return, self.def_name(func), func, &rel, ln, via.to_vec()).with_keys(keys.to_vec()))];
        }
        if is_container(p) {
            let mut k = vec!["*".to_string()];
            k.extend(keys.iter().cloned());
            return self.classify_container(p, v, &k, via);
        }
        // the container itself is an argument: classify it like any value
        if p.is("call") || p.is("keyword_argument") {
            return self.classify(cont, v, keys);
        }
        vec![R::Lost(format!("{rel}:{ln} container in {}", py_name(p)))]
    }

    /// Callees named without guessing (same rule as the ISS-101 call graph):
    ///  - `f(…)`: a unique module-level project function, or a unique project
    ///    class (its `__init__`, or the nearest base's);
    ///  - `self.m(…)` / `cls.m(…)` in class C: C.m or a base's;
    ///  - `super().m(…)` in C: the base's method (none = external base);
    ///  - `Base.m(…)`, `pkg.mod.f(…)`, and `x.m(…)` after `x = C(…)`.
    ///
    /// None = not resolvable without the receiver's type.
    fn project_callees(&self, call: N<'t>, name: &str) -> Option<Vec<FuncRef<'t>>> {
        if name.is_empty() {
            return Some(Vec::new());
        }
        let f = call.field("function")?;
        let encl = enclosing_class(call);
        if f.is("identifier") {
            let fns: Vec<FuncRef<'t>> = self.funcs.get(name).into_iter().flatten().filter(|t| t.cls.is_none()).cloned().collect();
            if fns.len() == 1 {
                return Some(fns);
            }
            if let Some(c) = self.unique_class(name) {
                return Some(self.find_method(c, "__init__", 0).into_iter().collect());
            }
            return if !fns.is_empty() || self.classes.contains_key(name) { None } else { Some(Vec::new()) };
        }
        if !f.is("attribute") {
            return None;
        }
        let recv = f.field("object")?;
        if self.is_self(Some(recv)) {
            let c = encl?;
            return self.find_method(c, name, 0).map(|m| vec![m]);
        }
        if recv.is("call") && self.ident_is(recv.field("function"), "super") {
            if let Some(c) = encl {
                for b in self.bases(c) {
                    if let Some(m) = self.find_method(b, name, 0) {
                        return Some(vec![m]);
                    }
                }
                return Some(Vec::new()); // the base is external (e.g. Exception)
            }
        }
        if recv.is("identifier") {
            if let Some(c) = self.unique_class(self.text(recv)) {
                return Some(self.find_method(c, name, 0).into_iter().collect());
            }
        }
        // `pkg.mod.name(…)`: a dotted module path that is a project module
        let dotted = self.text(recv);
        if !dotted.is_empty() && dotted.split('.').all(|p| !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || c == '_') && !p.starts_with(|c: char| c.is_ascii_digit())) {
            let path = dotted.replace('.', "/");
            for (fi, file) in self.files.iter().enumerate() {
                let r = &file.rel;
                if *r == format!("{path}.py") || r.ends_with(&format!("/{path}.py")) || *r == format!("{path}/__init__.py") {
                    let hits: Vec<FuncRef<'t>> = self.funcs.get(name).into_iter().flatten().filter(|t| t.node.f == fi && t.cls.is_none()).cloned().collect();
                    if !hits.is_empty() {
                        return Some(hits);
                    }
                    for c in self.classes.get(name).into_iter().flatten() {
                        if c.f == fi {
                            return Some(self.find_method(*c, "__init__", 0).into_iter().collect());
                        }
                    }
                }
            }
        }
        // `x = C(…)` once in the same scope: x is a C
        if recv.is("identifier") {
            if let Some(c) = self.constructed_class(recv) {
                return Some(self.find_method(c, name, 0).into_iter().collect());
            }
        }
        None
    }

    fn constructed_class(&self, name_node: N<'t>) -> Option<N<'t>> {
        let func = enclosing_func(name_node);
        let name = self.text(name_node);
        let assigned: Vec<N<'t>> = func
            .walk()
            .into_iter()
            .filter(|a| a.is("assignment"))
            .filter(|a| a.field("left").is_some_and(|t| t.is("identifier") && self.text(t) == name))
            .filter_map(assign_value)
            .collect();
        if assigned.len() != 1 || !assigned[0].is("call") {
            return None;
        }
        let cname = self.callee_name(assigned[0].field("function")?)?;
        self.unique_class(&cname)
    }

    /// Run-time dispatched `x.name(…)`: project classes called `name` (their
    /// `__init__`), else project methods called `name`. At most 20.
    fn candidate_callees(&self, name: &str) -> Vec<FuncRef<'t>> {
        let mut out: Vec<FuncRef<'t>> = self.classes.get(name).into_iter().flatten().filter_map(|c| self.find_method(*c, "__init__", 0)).collect();
        if out.is_empty() {
            out = self.funcs.get(name).into_iter().flatten().filter(|t| t.cls.is_some()).cloned().collect();
        }
        if out.len() <= 20 {
            out
        } else {
            Vec::new()
        }
    }

    /// An element taken out of the value: if the value carries a key path,
    /// the element is the tracked value only when the key matches; then
    /// classify where the element goes. A use on the element is reported
    /// with the element's path.
    fn expand_elems(&self, res: Vec<R<'t>>, rest: &[String], hops: usize) -> Vec<R<'t>> {
        let mut out = Vec::new();
        for r in res {
            let R::Elem(node, elem, k) = r else {
                out.push(r);
                continue;
            };
            let nxt: Vec<String> = if let Some(r0) = rest.first() {
                if r0 != "*" && *r0 != k && k != "*" {
                    continue; // another key: not our value
                }
                rest[1..].to_vec()
            } else {
                Vec::new()
            };
            let sub = self.classify(node, &elem, &nxt);
            if hops < 6 {
                for r2 in self.expand_elems(sub, &nxt, hops + 1) {
                    match r2 {
                        R::Use(k, d, None) => out.push(R::Use(k, d, Some(elem.clone()))),
                        other => out.push(other),
                    }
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

    fn run(&self, diff: &str, depth: usize) -> ValueFlowReport {
        let start = self.changed_values(diff);
        let mut uses: Vec<UsePoint> = Vec::new();
        let mut lost: BTreeSet<String> = BTreeSet::new();
        let mut seen: HashSet<VKey> = HashSet::new();
        let mut work: VecDeque<(Value<'t>, usize)> = start.iter().cloned().map(|v| (v, 0)).collect();
        // attributes that only this diff writes (a new attribute): a read by
        // name is the changed value or the getattr default, whatever object
        let added: HashSet<(String, usize)> = start.iter().map(|v| (v.rel.clone(), v.line)).collect();
        let mut new_attrs: HashSet<String> = HashSet::new();
        for v in start.iter().filter(|v| v.kind == VKind::Attr) {
            let sites: HashSet<(String, usize)> =
                self.attr_stores.get(&v.name).into_iter().flatten().map(|n| (self.rel(*n).to_string(), n.line())).collect();
            if !sites.is_empty() && sites.is_subset(&added) {
                new_attrs.insert(v.name.clone());
            }
        }
        while let Some((v, d)) = work.pop_front() {
            if !seen.insert(v.key()) {
                continue;
            }
            if v.kind == VKind::Sink {
                let last = v.via.last().cloned().unwrap_or_default();
                let callee = last.split_once("library object (").map(|(_, c)| c.strip_suffix(')').unwrap_or(c).to_string()).unwrap_or_default();
                let mut det = detail(&format!("{}:{}", v.rel, v.line), last.clone());
                det.op = Some(v.name.clone());
                det.callee = Some(callee.clone());
                let mut rd = det.clone();
                rd.op = Some(format!("`.{}`", v.name));
                let mut u = self.use_point(UseKind::ExternalCall, det, &v);
                u.requirement = requirement(UseKind::ExternalCall, &rd, &v.via);
                uses.push(u);
                continue;
            }
            if d > depth {
                lost.insert(format!("{} depth limit ({depth}) reached for `{}`", self.where_of(&v), v.name));
                continue;
            }
            for (node, approx) in self.reads_of(&v) {
                let Some((n2, rest)) = self.consume_keys(node, &v.keys) else { continue };
                let mut rv = v.clone();
                if approx {
                    let at = format!("{}:{}", self.rel(node), node.line());
                    rv.via.push(if v.kind == VKind::Attr && new_attrs.contains(&v.name) {
                        format!("{at} `.{}` read by name (every project write of it is in this diff)", v.name)
                    } else {
                        // read by name on an object of unknown class: every
                        // value derived from here inherits the approximation
                        format!("{at} `.{}` read by name [candidate]", v.name)
                    });
                }
                if v.kind == VKind::Return && v.ctx.last() == Some(&node) {
                    // back at the call it entered through
                    rv.ctx.pop();
                }
                let res = self.classify(n2, &rv, &rest);
                let res = self.expand_elems(res, &rest, 0);
                for r in res {
                    match r {
                        R::Use(k, det, src) => {
                            let src = src.unwrap_or_else(|| rv.clone());
                            uses.push(self.use_point(k, det, &src));
                        }
                        R::Flow(mut nv) => {
                            inherit_ctx(&mut nv, &rv);
                            work.push_back((nv, d + 1))
                        }
                        R::KeyOf(key_var) => {
                            for sub in self.key_selections(&v, &key_var) {
                                let mut ev = rv.via.clone();
                                ev.push(format!("{}:{} {} (element by loop key)", key_var.rel, sub.line(), self.short(sub, 70)));
                                let el = Value::new(VKind::Expr, format!("{}[{}]", v.name, key_var.name), key_var.func, &key_var.rel, sub.line(), ev)
                                    .with_keys(v.keys.get(1..).map(|k| k.to_vec()).unwrap_or_default());
                                let res2 = self.classify(sub, &el, &el.keys);
                                for r2 in self.expand_elems(res2, &el.keys.clone(), 0) {
                                    match r2 {
                                        R::Use(k, det, src) => {
                                            let src = src.unwrap_or_else(|| el.clone());
                                            uses.push(self.use_point(k, det, &src));
                                        }
                                        R::Flow(mut nv) => {
                                            inherit_ctx(&mut nv, &rv);
                                            work.push_back((nv, d + 1))
                                        }
                                        R::Lost(s) => {
                                            lost.insert(s);
                                        }
                                        _ => {}
                                    }
                                }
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
        // one use per (site, kind)
        let mut seen_u = HashSet::new();
        let uses: Vec<UsePoint> = uses.into_iter().filter(|u| seen_u.insert((u.detail.at.clone(), u.kind))).collect();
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

/// Value flow for a Python project: the values `diff` writes, followed to
/// their use points, with the input requirement of each. `root` is the
/// directory the project's modules are importable from (e.g. `src/`);
/// diff paths may be relative to a directory above it. `depth` bounds the
/// number of hops (losses beyond it are reported).
pub fn analyze_python(root: &Path, diff: &str, depth: usize) -> ValueFlowReport {
    let files = load_files(root);
    let idx = Index::new(&files);
    let mut r = idx.run(diff, depth);
    // v3: definitions the diff removed that the pr still reaches
    let removed = removed_producers(root, &files, &idx, diff);
    if !removed.is_empty() {
        r.changed.extend(removed.iter().map(|(c, _)| c.clone()));
        let mut seen: HashSet<(String, UseKind)> = r.uses.iter().map(|u| (u.detail.at.clone(), u.kind)).collect();
        for (_, uses) in removed {
            for u in uses {
                if seen.insert((u.detail.at.clone(), u.kind)) {
                    r.uses.push(u);
                }
            }
        }
        r.groups = group_uses(&r.uses);
    }
    r
}

// ── v3: removed producers ───────────────────────────────────────────────────

/// A `def` in a base file whose code is on removed lines and which no longer
/// exists in the pr at the same place (module function, or method of the
/// same class). Returns `(changed-value line, use points)` per removed def.
///
/// Readers in the pr (PLAN criteria v3):
/// - calls by its name;
/// - for a removed method of class C: places in the pr that name C — the
///   identifier C, or a string constant equal to C (≥ 4 characters), the
///   way registries and frameworks look a class up by name.
fn removed_producers<'t>(root: &Path, files: &'t [PyFile], idx: &Index<'t>, diff: &str) -> Vec<(String, Vec<UsePoint>)> {
    let removed = removed_lines(diff);
    let bases = base_sources(diff, |p| {
        let f = files.iter().find(|f| p == f.rel || p.ends_with(&format!("/{}", f.rel)))?;
        Some(f.src.clone())
    });
    let _ = root;
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_python::LANGUAGE.into()).is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (old_path, base) in bases {
        if !old_path.ends_with(".py") {
            continue;
        }
        let Some(base) = base else { continue };
        let Some(lines) = removed.get(&old_path) else { continue };
        let Some(tree) = parser.parse(&base, None) else { continue };
        let pr_file = files.iter().position(|f| old_path == f.rel || old_path.ends_with(&format!("/{}", f.rel)));
        let src = base.as_bytes();
        let txt = |n: tree_sitter::Node| n.utf8_text(src).unwrap_or("").to_string();
        // (class, def) pairs in the base, decorators unwrapped
        let mut defs: Vec<(Option<String>, tree_sitter::Node)> = Vec::new();
        let root_node = tree.root_node();
        let mut stack: Vec<(tree_sitter::Node, Option<String>)> = vec![(root_node, None)];
        while let Some((block, cls)) = stack.pop() {
            for i in 0..block.named_child_count() {
                let Some(c) = block.named_child(i) else { continue };
                let d = if c.kind() == "decorated_definition" { c.child_by_field_name("definition") } else { Some(c) };
                let Some(d) = d else { continue };
                match d.kind() {
                    "function_definition" => defs.push((cls.clone(), d)),
                    "class_definition" => {
                        if let (Some(name), Some(body)) = (d.child_by_field_name("name"), d.child_by_field_name("body")) {
                            stack.push((body, Some(txt(name))));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (cls, d) in defs {
            let start = d.start_position().row + 1;
            let end = d.end_position().row + 1;
            // the def line itself was removed, and most of its body with it
            let gone = (start..=end).filter(|l| lines.contains(l)).count();
            if !lines.contains(&start) || gone * 2 < end - start + 1 {
                continue;
            }
            let name = d.child_by_field_name("name").map(txt).unwrap_or_default();
            // still defined in the pr at the same place? then it was moved/rewritten, not removed
            let still = match &cls {
                Some(c) => idx.classes.get(c).into_iter().flatten().any(|cn| idx.find_method(*cn, &name, 0).is_some_and(|m| m.cls == Some(*cn))),
                None => idx.funcs.get(&name).into_iter().flatten().any(|f| f.cls.is_none() && Some(f.node.f) == pr_file),
            };
            if still {
                continue;
            }
            // what the removed code read: string constants and names it uses
            let mut reads: BTreeSet<String> = BTreeSet::new();
            let mut st = vec![d];
            while let Some(n) = st.pop() {
                if n.kind() == "string_content" {
                    let t = txt(n);
                    if !t.is_empty() && t.len() <= 40 {
                        reads.insert(format!("\"{t}\""));
                    }
                }
                for i in 0..n.child_count() {
                    if let Some(c) = n.child(i) {
                        st.push(c);
                    }
                }
            }
            let reads: Vec<String> = reads.into_iter().take(8).collect();
            let label = match &cls {
                Some(c) => format!("{c}.{name}"),
                None => name.clone(),
            };
            let changed = format!("{old_path}:{start} removed `{label}` (lines {start}-{end} deleted)");
            let via = vec![format!("changed: removed `{label}` ({old_path}:{start}-{end})")];
            let mut uses = Vec::new();
            let mut push = |at: N<'t>, expr: String| {
                let at_s = format!("{}:{}", idx.rel(at), at.line());
                let mut det = UseDetail { at: at_s.clone(), expr, ..Default::default() };
                det.op = Some(label.clone());
                det.other = Some(if reads.is_empty() { "none named in it".into() } else { reads.join(", ") });
                let mut v = via.clone();
                v.push(format!("{at_s} still reads it"));
                uses.push(UsePoint {
                    kind: UseKind::RemovedProducer,
                    requirement: requirement(UseKind::RemovedProducer, &det, &v),
                    detail: det,
                    value: label.clone(),
                    keys: Vec::new(),
                    input: input_path(&v),
                    path: v,
                    approx: false,
                });
            };
            // calls by name (a removed method: only when no other project def has the name)
            let others = idx.funcs.get(&name).map(|v| v.len()).unwrap_or(0);
            if others == 0 {
                let mut calls = idx.calls.get(&name).cloned().unwrap_or_default();
                calls.sort_by_key(|c| (c.f, c.n.start_byte()));
                for c in calls {
                    push(c, idx.short(c, 70));
                }
            }
            // a removed method of class C: places that name C
            if let Some(c) = &cls {
                if c.len() >= 4 {
                    for (fi, file) in files.iter().enumerate() {
                        let rootn = N { f: fi, n: file.tree.root_node() };
                        for n in rootn.preorder() {
                            let hit = match n.kind() {
                                "string" => {
                                    let s = const_key(Some(n), &file.src);
                                    s == *c
                                }
                                "identifier" => {
                                    idx.text(n) == c
                                        && !n.parent().is_some_and(|p| p.is("class_definition") && p.field("name") == Some(n))
                                        && is_name_load(n)
                                }
                                _ => false,
                            };
                            if hit {
                                let stmt = n.parent().filter(|p| !p.is("module")).unwrap_or(n);
                                push(n, idx.short(stmt, 70));
                            }
                        }
                    }
                }
            }
            out.push((changed, uses));
        }
    }
    out
}
