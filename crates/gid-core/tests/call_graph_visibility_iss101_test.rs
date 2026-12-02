//! ISS-101: the call graph must not be silent about what it cannot see.
//!
//! 1. A call at module scope has the module (its file node) as caller; it
//!    used to be dropped, so a function only called at import time showed
//!    0 callers (scraparr's `config_file = load_yaml_config(...)`).
//! 2. A call whose target cannot be named from the AST is recorded on the
//!    calling node as an unresolved call, instead of leaving no trace.
//! 3. Impact over a path that contains unresolved calls cannot claim
//!    Low/Medium: it is Unknown and names the sites.

use std::fs;

use gid_core::code_graph::types::EdgeRelation;
use gid_core::{analyze_impact_with_filters, CodeGraph, RiskLevel};

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    for (rel, text) in files {
        let p = tmp.path().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }
    tmp
}

fn calls(g: &CodeGraph) -> Vec<(String, String)> {
    let mut v: Vec<_> = g
        .edges
        .iter()
        .filter(|e| e.relation == EdgeRelation::Calls)
        .map(|e| (e.from.clone(), e.to.clone()))
        .collect();
    v.sort();
    v
}

fn unresolved(g: &CodeGraph, node_suffix: &str) -> Vec<String> {
    g.nodes
        .iter()
        .filter(|n| n.id.ends_with(node_suffix))
        .flat_map(|n| n.unresolved_calls.iter().map(|u| u.expr.clone()))
        .collect()
}

#[test]
fn a_module_level_call_has_the_module_as_caller() {
    let tmp = project(&[
        ("pkg/loader.py", "def load(path):\n    return {}\n"),
        ("pkg/app.py", "from pkg.loader import load\n\nconfig = load('x.yaml')\n\ndef main():\n    return config\n"),
    ]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    let c = calls(&g);
    assert!(
        c.iter().any(|(f, t)| f == "file:pkg/app.py" && t == "func:pkg/loader.py:load"),
        "module-level call must be an edge from the file: {c:?}"
    );
}

#[test]
fn a_call_through_a_subscript_is_recorded_as_unresolved() {
    let tmp = project(&[(
        "m.py",
        "HANDLERS = {}\n\ndef dispatch(kind, arg):\n    return HANDLERS[kind](arg)\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    let u = unresolved(&g, ":dispatch");
    assert_eq!(u, vec!["HANDLERS[kind]".to_string()], "{u:?}");
    assert!(calls(&g).iter().all(|(f, _)| !f.ends_with(":dispatch")), "no edge invented");
}

#[test]
fn an_unknown_project_name_is_unresolved_but_an_external_import_is_not() {
    let tmp = project(&[(
        "m.py",
        "import requests\nfrom os import path\n\ndef work():\n    requests.get('u')\n    path.join('a')\n    mystery_helper(1)\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    let u = unresolved(&g, ":work");
    assert_eq!(u, vec!["mystery_helper".to_string()], "{u:?}");
}

fn graph_of(files: &[(&str, &str)]) -> (tempfile::TempDir, gid_core::Graph) {
    let tmp = project(files);
    let cg = CodeGraph::extract_from_dir(tmp.path());
    let (nodes, edges) = gid_core::unify::codegraph_to_graph_nodes(&cg, tmp.path());
    let mut g = gid_core::Graph::default();
    g.nodes = nodes;
    g.edges = edges;
    (tmp, g)
}

/// `compute` escapes as a value into REG, and REG[k](1) is a call the graph
/// cannot resolve: it may call `compute`, so impact cannot claim Low.
#[test]
fn a_function_that_escapes_as_a_value_with_an_unresolved_call_is_unknown() {
    let (_t, g) = graph_of(&[
        ("core.py", "def compute(x):\n    return x\n"),
        ("use.py", "from core import compute\nREG = {\"a\": compute}\n\ndef run(k):\n    return REG[k](1)\n"),
    ]);
    let a = analyze_impact_with_filters(&["core.py".to_string()], &g, None, None);
    assert_eq!(a.risk_level, RiskLevel::Unknown, "{}", a.summary);
    assert!(a.summary.contains("REG[k]") && a.summary.contains("use.py:5"), "unresolved site named: {}", a.summary);
    assert!(a.summary.contains("use.py:2"), "where it escapes named: {}", a.summary);
}

/// The unresolved site exists, but `compute` is only ever called by name, so
/// it cannot be what REG[k] calls.
#[test]
fn an_unresolved_call_elsewhere_does_not_taint_a_function_only_called_by_name() {
    let (_t, g) = graph_of(&[
        ("core.py", "def compute(x):\n    return x\n"),
        ("use.py", "from core import compute\nREG = {}\n\ndef run(k):\n    REG[k](1)\n    return compute(2)\n"),
    ]);
    let a = analyze_impact_with_filters(&["core.py".to_string()], &g, None, None);
    assert_eq!(a.risk_level, RiskLevel::Low, "{}", a.summary);
}

#[test]
fn a_function_used_as_a_value_with_no_unresolved_call_anywhere_is_unchanged() {
    let (_t, g) = graph_of(&[
        ("core.py", "def compute(x):\n    return x\n"),
        ("use.py", "from core import compute\nCB = compute\n\ndef run():\n    return compute(2)\n"),
    ]);
    let a = analyze_impact_with_filters(&["core.py".to_string()], &g, None, None);
    assert_eq!(a.risk_level, RiskLevel::Low, "{}", a.summary);
}

/// Unresolved calls survive the graph.db round trip (they are node metadata).
#[test]
fn unresolved_calls_round_trip_through_the_graph() {
    let tmp = project(&[("m.py", "T = {}\n\ndef f(k):\n    T[k]()\n")]);
    let cg = CodeGraph::extract_from_dir(tmp.path());
    let (nodes, edges) = gid_core::unify::codegraph_to_graph_nodes(&cg, tmp.path());
    let mut g = gid_core::Graph::default();
    g.nodes = nodes;
    g.edges = edges;
    let back = gid_core::unify::graph_to_codegraph(&g);
    assert_eq!(unresolved(&back, ":f"), vec!["T[k]".to_string()]);
}

// ── acceptance round 1 on scraparr: 10 of 11 recorded sites were false ──

/// Every false positive from scraparr, and the one real case, in one file.
#[test]
fn only_truly_unresolvable_calls_are_recorded() {
    let tmp = project(&[(
        "m.py",
        "import logging\nimport requests\n\n\
class Fmt(logging.Formatter):\n    def format(self, record):\n        return super().format(record)\n\n\
class Thing:\n    def get(self, k):\n        return k\n\n\
def make():\n    f = Fmt('x')\n    s = requests.Session()\n    s.get('u')\n    return f\n\n\
def outer(xs):\n    def helper(x):\n        return x\n    return [helper(x) for x in xs]\n\n\
def app(environ, start_response):\n    start_response('200 OK', [])\n    return []\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    let all: Vec<(String, String)> = g
        .nodes
        .iter()
        .flat_map(|n| n.unresolved_calls.iter().map(move |u| (n.id.clone(), u.expr.clone())))
        .collect();
    assert_eq!(
        all,
        vec![("func:m.py:app".to_string(), "start_response".to_string())],
        "super(), a class without __init__, a library method, and a nested function are not unresolved; calling a parameter is"
    );
}

/// A project class that inherits its constructor is still called.
#[test]
fn constructing_a_class_without_its_own_init_is_a_call_to_the_class() {
    let tmp = project(&[(
        "m.py",
        "import logging\n\nclass Fmt(logging.Formatter):\n    pass\n\ndef make():\n    return Fmt('x')\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    assert!(
        calls(&g).iter().any(|(f, t)| f == "func:m.py:make" && t == "class:m.py:Fmt"),
        "{:?}",
        calls(&g)
    );
}

// ── acceptance round 2 on scraparr: 26 of 26 value refs were not escapes ──

/// A class named as a base, in an `except`, or as the qualifier of
/// `Base.method(...)` is not a callable value that can flow to an unresolved
/// call site. Neither is a type annotation or an isinstance check. Only
/// storing, passing, or assigning the bare name is.
#[test]
fn naming_a_class_is_not_using_it_as_a_value() {
    let tmp = project(&[(
        "m.py",
        "class Base:\n    def __init__(self, x):\n        self.x = x\n\n\
class E(Exception):\n    pass\n\n\
class Sub(Base):\n    def __init__(self, x):\n        Base.__init__(self, x)\n\n\
def f(o: Base) -> Base:\n    if isinstance(o, Base):\n        pass\n    try:\n        return o\n    except E as exc:\n        raise\n\n\
def real():\n    factory = Base\n    return [Sub, Base]\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    let refs: Vec<(String, usize, String)> = g
        .nodes
        .iter()
        .flat_map(|n| n.value_refs.iter().map(move |r| (n.id.clone(), r.line, r.name.clone())))
        .collect();
    let mut got: Vec<_> = refs.iter().map(|(_, l, n)| (*l, n.clone())).collect();
    got.sort();
    assert_eq!(
        got,
        vec![(21, "Base".to_string()), (22, "Base".to_string()), (22, "Sub".to_string())],
        "only `factory = Base` and `[Sub, Base]` escape: {refs:?}"
    );
}

// ── acceptance round 3 on translate-toolkit (untuned): names must be
//    resolved against what they are bound to in scope ──

#[test]
fn names_bound_to_imports_or_external_aliases_are_not_unresolved() {
    let tmp = project(&[(
        "m.py",
        "import os\nfrom mistletoe.markdown_renderer import (\n    Fragment,\n    MarkdownRenderer,\n)\n\n\
join = os.path.join\nstartswith = str.startswith\n\n\
def render(x, callback):\n    a = Fragment(x)\n    b = join('a', 'b')\n    c = startswith(x, '#')\n    local = os.path.basename\n    d = local(x)\n    callback(a)\n    return a, b, c, d\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    assert_eq!(
        unresolved(&g, ":render"),
        vec!["callback".to_string()],
        "multi-line import, module and local aliases of external callables are resolved away; calling a parameter is not"
    );
}

#[test]
fn a_parameter_or_local_named_like_a_project_function_is_not_a_value_ref() {
    let tmp = project(&[(
        "m.py",
        "def source():\n    return 1\n\ndef options():\n    return 2\n\n\
def use(source, flag):\n    options = {}\n    keep = [source, options]\n    for options in []:\n        pass\n    return keep\n\n\
REG = {\"s\": source}\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    let refs: Vec<(usize, String)> = g
        .nodes
        .iter()
        .flat_map(|n| n.value_refs.iter().map(|r| (r.line, r.name.clone())))
        .collect();
    assert_eq!(refs, vec![(14, "source".to_string())], "only the module-level REG entry refers to the project `source`: {refs:?}");
}

#[test]
fn an_imported_project_function_used_as_a_value_is_a_value_ref() {
    let tmp = project(&[
        ("core.py", "def compute(x):\n    return x\n"),
        ("use.py", "from core import (\n    compute,\n)\n\nREG = {\"a\": compute}\n"),
    ]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    let refs: Vec<String> = g.nodes.iter().flat_map(|n| n.value_refs.iter().map(|r| r.name.clone())).collect();
    assert_eq!(refs, vec!["compute".to_string()]);
}

/// translate-toolkit, after binding: `string_xpath = etree.XPath("string()")`
/// at module level is the result of calling an external factory; calling it
/// is not a project call the graph failed to resolve.
#[test]
fn a_value_built_by_an_external_call_is_not_unresolved() {
    let tmp = project(&[(
        "m.py",
        "from lxml import etree\nimport re\n\nstring_xpath = etree.XPath('string()')\nmatcher = re.compile('x').match\n\n\
def get(node):\n    a = string_xpath(node)\n    b = matcher(node)\n    return a, b\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    assert!(unresolved(&g, ":get").is_empty(), "{:?}", unresolved(&g, ":get"));
}

/// pyparsing's `Keyword("X")("name")`: calling the result of an external
/// call is not a project call the graph failed to resolve.
#[test]
fn calling_the_result_of_an_external_call_is_not_unresolved() {
    let tmp = project(&[(
        "m.py",
        "from pyparsing import Keyword, ZeroOrMore\n\n\
def grammar():\n    a = Keyword('X')('block_type')\n    b = (Keyword('A') | Keyword('B'))('t')\n    c = ZeroOrMore(a)('items')\n    return a, b, c\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    assert!(unresolved(&g, ":grammar").is_empty(), "{:?}", unresolved(&g, ":grammar"));
}

/// …but calling the result of a PROJECT call stays unresolved: its target is
/// whatever that function returns (`get_converter(a, b)(x)`).
#[test]
fn calling_the_result_of_a_project_call_is_unresolved() {
    let tmp = project(&[(
        "m.py",
        "def get_converter(kind):\n    return None\n\ndef run(kind, x):\n    return get_converter(kind)(x)\n",
    )]);
    let g = CodeGraph::extract_from_dir(tmp.path());
    assert_eq!(unresolved(&g, ":run"), vec!["get_converter(kind)".to_string()]);
}
