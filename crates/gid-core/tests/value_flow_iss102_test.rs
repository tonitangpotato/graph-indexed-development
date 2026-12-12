//! ISS-102: value flow from a diff to its use points (Python).
//!
//! Each test builds a tiny project, writes a diff that adds the changed
//! lines, and checks one rule. The rules are the ones the two tuning
//! samples (scraparr #154, translate #5788) needed; each test fails if its
//! rule is removed.

use gid_core::code_graph::value_flow::{analyze_python, UseKind, ValueFlowReport};
use std::fs;
use std::path::Path;

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    for (p, src) in files {
        let path = d.path().join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, src).unwrap();
    }
    d
}

/// A diff that adds the given 1-based lines of `file` (content is not read,
/// only the line numbers matter).
fn diff_adding(file: &str, lines: &[usize]) -> String {
    let mut s = format!("--- a/{file}\n+++ b/{file}\n");
    for &l in lines {
        s.push_str(&format!("@@ -{l},0 +{l},1 @@\n+x\n"));
    }
    s
}

fn run(root: &Path, diff: &str) -> ValueFlowReport {
    analyze_python(root, diff, 6)
}

fn uses_at<'a>(r: &'a ValueFlowReport, at: &str) -> Vec<&'a gid_core::code_graph::value_flow::UsePoint> {
    r.uses.iter().filter(|u| u.detail.at == at).collect()
}

#[test]
fn config_value_reaches_arithmetic_through_a_dict_key_and_a_call() {
    // scraparr shape: a loaded config, an element by key, passed to a function
    let d = project(&[(
        "app.py",
        "import yaml\n\
         def load(p):\n    return yaml.safe_load(open(p))\n\
         def schedule(now, cfg):\n    return now + cfg['interval']\n\
         def main():\n    cfg = load('c.yaml')\n    schedule(0, cfg['radarr'])\n",
    )]);
    let r = run(d.path(), &diff_adding("app.py", &[3]));
    let u = uses_at(&r, "app.py:5");
    assert_eq!(u.len(), 1, "{:#?}", r.uses);
    assert_eq!(u[0].kind, UseKind::Arithmetic);
    assert_eq!(u[0].input, "radarr.interval");
    assert!(!u[0].approx);
}

#[test]
fn partition_is_found_on_a_new_attribute_read_by_name() {
    // translate shape: `unit.deprecated = …` added; getattr read decides
    // which list a unit goes to → partition, exact (the attribute is new)
    let d = project(&[(
        "store.py",
        "class Unit:\n    pass\n\
         class File:\n    def parse(self, units):\n        for u in units:\n            u.deprecated = True\n\
         \n    def build(self, units):\n        a, b = [], []\n        for u in units:\n            if getattr(u, 'deprecated', False):\n                a.append(u)\n            else:\n                b.append(u)\n        return a + b\n",
    )]);
    let r = run(d.path(), &diff_adding("store.py", &[6]));
    let u = uses_at(&r, "store.py:11");
    assert_eq!(u.len(), 1, "{:#?}", r.uses);
    assert_eq!(u[0].kind, UseKind::Partition);
    assert!(!u[0].approx, "a new attribute read by name is the changed value: {:?}", u[0].path);
}

#[test]
fn a_write_into_a_library_object_is_a_sink_not_a_tracked_attribute() {
    // `root.find('x').text = v` with root from lxml: one external use; the
    // project's own `.text` reads must not be pulled in
    let d = project(&[
        (
            "ser.py",
            "from copy import deepcopy\nfrom lxml import etree\n\
             class S:\n    def __init__(self):\n        self.root = None\n\
             \n    def save(self, content):\n        if self.root is None:\n            self.root = etree.XML('<a/>')\n        r = deepcopy(self.root)\n        r.find('c').text = content\n",
        ),
        ("other.py", "class Node:\n    def __init__(self):\n        self.text = ''\n    def show(self):\n        return self.text + '!'\n"),
    ]);
    let r = run(d.path(), &diff_adding("ser.py", &[11]));
    assert!(r.uses.iter().all(|u| !u.detail.at.starts_with("other.py")), "{:#?}", r.uses);
    let u = uses_at(&r, "ser.py:11");
    assert_eq!(u.len(), 1, "{:#?}", r.uses);
    assert_eq!(u[0].kind, UseKind::ExternalCall);
}

#[test]
fn str_methods_are_format_uses_and_their_result_is_followed() {
    let d = project(&[("m.py", "def f(c):\n    s = c\n    t = s.strip()\n    if t == '#start':\n        return 1\n")]);
    let r = run(d.path(), &diff_adding("m.py", &[2]));
    assert_eq!(uses_at(&r, "m.py:3")[0].kind, UseKind::Format, "{:#?}", r.uses);
    assert_eq!(uses_at(&r, "m.py:4")[0].kind, UseKind::Comparison, "{:#?}", r.uses);
}

#[test]
fn a_project_method_named_like_a_str_method_is_not_assumed_external() {
    let d = project(&[(
        "m.py",
        "class Tree:\n    def find(self, x):\n        return x\n\
         def f(c):\n    s = c\n    return s.find('a')\n",
    )]);
    let r = run(d.path(), &diff_adding("m.py", &[5]));
    assert!(uses_at(&r, "m.py:6").is_empty(), "{:#?}", r.uses);
    assert!(r.lost.iter().any(|l| l.contains("m.py:6 method `.find()`")), "{:#?}", r.lost);
}

#[test]
fn reads_by_name_on_unknown_objects_mark_everything_derived_as_candidate() {
    // `x` written by two classes: `o.x` elsewhere is a guess, and so is
    // every use reached from it
    let d = project(&[(
        "m.py",
        "class A:\n    def __init__(self):\n        self.x = 1\n\
         class B:\n    def __init__(self):\n        self.x = 2\n\
         def g(o):\n    y = o.x\n    return y + 1\n",
    )]);
    let r = run(d.path(), &diff_adding("m.py", &[3]));
    let u = uses_at(&r, "m.py:9");
    assert_eq!(u.len(), 1, "{:#?}", r.uses);
    assert!(u[0].approx, "derived from a read by name: {:?}", u[0].path);
}

#[test]
fn run_time_dispatch_is_followed_as_a_candidate_and_reported() {
    let d = project(&[(
        "m.py",
        "class P:\n    def handle(self, v):\n        return v * 2\n\
         def f(obj, n):\n    k = n\n    obj.handle(k)\n",
    )]);
    let r = run(d.path(), &diff_adding("m.py", &[5]));
    let u = uses_at(&r, "m.py:3");
    assert_eq!(u.len(), 1, "{:#?}", r.uses);
    assert!(u[0].approx);
    assert!(r.lost.iter().any(|l| l.contains("target decided at run time")), "{:#?}", r.lost);
}

#[test]
fn library_calls_are_external_uses() {
    let d = project(&[("m.py", "import concurrent.futures\ndef f(n):\n    w = n\n    concurrent.futures.ThreadPoolExecutor(max_workers=w)\n")]);
    let r = run(d.path(), &diff_adding("m.py", &[3]));
    let u = uses_at(&r, "m.py:4");
    assert_eq!(u.len(), 1, "{:#?}", r.uses);
    assert_eq!(u[0].kind, UseKind::ExternalCall);
}

#[test]
fn unfollowable_places_are_reported_as_lost_not_dropped() {
    let d = project(&[("m.py", "def f(n):\n    v = n\n    return [x for x in v]\n")]);
    let r = run(d.path(), &diff_adding("m.py", &[2]));
    assert!(r.lost.iter().any(|l| l.contains("m.py:3") && l.contains("comprehension")), "{:#?}", r.lost);
}

#[test]
fn two_assignments_to_one_name_are_two_values() {
    // `c = a.get(1)` and later `c = b(2)`: both definitions are followed,
    // whatever order the walk meets them in
    let d = project(&[(
        "m.py",
        "def f(a, b):\n    c = a + 0\n    if c:\n        pass\n    c = b + 0\n    return int(c)\n",
    )]);
    // both lines added: two changed values with the same name
    let r = run(d.path(), &diff_adding("m.py", &[2, 5]));
    assert_eq!(r.changed.len(), 2, "{:#?}", r.changed);
    assert_eq!(uses_at(&r, "m.py:3").len(), 1, "{:#?}", r.uses);
    assert_eq!(uses_at(&r, "m.py:6").len(), 1, "{:#?}", r.uses);
}

#[test]
fn groups_are_ranked_by_kind_then_exactness() {
    // a format use found first, an arithmetic use found later: rule E puts
    // the arithmetic first
    let d = project(&[("m.py", "def f(n):\n    v = n\n    print(f'{v}')\n    return v + 1\n")]);
    let r = run(d.path(), &diff_adding("m.py", &[2]));
    let kinds: Vec<UseKind> = r.groups.iter().map(|g| g.kind).collect();
    let a = kinds.iter().position(|k| *k == UseKind::Arithmetic).expect("arithmetic group");
    let f = kinds.iter().position(|k| *k == UseKind::Format).expect("format group");
    assert!(a < f, "{kinds:?}");
}

// ── Rust ────────────────────────────────────────────────────────────────────

use gid_core::code_graph::value_flow::analyze_rust;

fn run_rs(root: &Path, diff: &str) -> ValueFlowReport {
    analyze_rust(root, diff, 6)
}

#[test]
fn rust_rounded_value_reaches_a_comparison_through_a_field_and_a_loop() {
    // rustledger shape: a rounded amount stored in a posting field, summed
    // in another function, compared against a tolerance
    let d = project(&[(
        "src/lib.rs",
        "pub struct Amount { pub number: i64 }\n\
         pub struct Posting { pub units: Option<Amount> }\n\
         pub struct Txn { pub postings: Vec<Posting> }\n\
         pub fn fill(t: &mut Txn, r: i64) {\n    let v = r / 10 * 10;\n    t.postings[0].units = Some(Amount { number: v });\n}\n\
         pub fn residual(t: &Txn) -> i64 {\n    let mut s = 0;\n    for p in &t.postings {\n        if let Some(u) = &p.units {\n            s += u.number;\n        }\n    }\n    s\n}\n\
         pub fn check(t: &Txn, tol: i64) -> bool {\n    let r = residual(t);\n    r.abs() > tol\n}\n",
    )]);
    let r = run_rs(d.path(), &diff_adding("src/lib.rs", &[5]));
    let u = uses_at(&r, "src/lib.rs:19");
    assert!(u.iter().any(|u| u.kind == UseKind::Comparison && !u.approx), "{:#?}\n{:#?}", r.uses, r.lost);
}

#[test]
fn rust_tail_expression_is_a_return() {
    let d = project(&[("src/lib.rs", "pub fn f(x: i64) -> i64 {\n    x * 2\n}\npub fn g() -> bool {\n    f(3) > 4\n}\n")]);
    let r = run_rs(d.path(), &diff_adding("src/lib.rs", &[2]));
    assert_eq!(uses_at(&r, "src/lib.rs:5").first().map(|u| u.kind), Some(UseKind::Comparison), "{:#?}", r);
}

#[test]
fn rust_shadowing_starts_a_new_value() {
    // the second `let x` is not the changed value
    let d = project(&[("src/lib.rs", "pub fn f(a: i64) -> bool {\n    let x = a + 1;\n    let y = x * 2;\n    let x = 0;\n    x > 5\n}\n")]);
    let r = run_rs(d.path(), &diff_adding("src/lib.rs", &[2]));
    assert!(!uses_at(&r, "src/lib.rs:3").is_empty(), "{:#?}", r.uses);
    assert!(uses_at(&r, "src/lib.rs:5").is_empty(), "shadowed: {:#?}", r.uses);
}

#[test]
fn rust_field_read_on_unknown_receiver_is_a_candidate() {
    let d = project(&[(
        "src/lib.rs",
        "pub struct A { pub n: i64 }\npub struct B { pub n: i64 }\n\
         pub fn set(a: &mut A, v: i64) {\n    a.n = v;\n}\n\
         pub fn known(a: &A) -> i64 {\n    a.n + 1\n}\n\
         pub fn unknown<T: Get>(x: T) -> i64 {\n    x.get().n - 1\n}\npub trait Get { fn get(&self) -> &A; }\n",
    )]);
    let r = run_rs(d.path(), &diff_adding("src/lib.rs", &[4]));
    assert!(uses_at(&r, "src/lib.rs:7").iter().any(|u| !u.approx), "{:#?}", r.uses);
    assert!(uses_at(&r, "src/lib.rs:10").iter().all(|u| u.approx), "{:#?}", r.uses);
}

#[test]
fn rust_macro_arguments_are_format_or_lost() {
    let d = project(&[(
        "src/lib.rs",
        "pub fn f(a: i64) {\n    let v = a;\n    println!(\"{}\", v);\n    my_macro!(v);\n}\n",
    )]);
    let r = run_rs(d.path(), &diff_adding("src/lib.rs", &[2]));
    assert_eq!(uses_at(&r, "src/lib.rs:3").first().map(|u| u.kind), Some(UseKind::Format), "{:#?}", r.uses);
    assert!(r.lost.iter().any(|l| l.contains("src/lib.rs:4") && l.contains("macro")), "{:#?}", r.lost);
}

#[test]
fn rust_test_code_is_not_followed() {
    let d = project(&[(
        "src/lib.rs",
        "pub fn f(a: i64) -> i64 {\n    a + 1\n}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::f(1) > 0);\n    }\n}\n",
    )]);
    let r = run_rs(d.path(), &diff_adding("src/lib.rs", &[2]));
    assert!(r.uses.iter().all(|u| !u.detail.at.starts_with("src/lib.rs:8")), "{:#?}", r.uses);
}

#[test]
fn rust_return_goes_back_to_the_call_it_entered_through() {
    // `id` is called from two places; the changed value enters at line 6 and
    // must come back there only, not at the other call (line 10)
    let d = project(&[(
        "src/lib.rs",
        "pub fn id(x: i64) -> i64 {\n    x\n}\n\
         pub fn a(v: i64) -> i64 {\n    let w = v;\n    let r = id(w);\n    r + 1\n}\n\
         pub fn b() -> i64 {\n    let k = id(5);\n    k * 2\n}\n",
    )]);
    let r = run_rs(d.path(), &diff_adding("src/lib.rs", &[5]));
    assert!(!uses_at(&r, "src/lib.rs:7").is_empty(), "{:#?}", r.uses);
    assert!(uses_at(&r, "src/lib.rs:11").is_empty(), "returned to another caller: {:#?}", r.uses);
    // a change inside the callee has no entry call: every caller sees it
    let r = run_rs(d.path(), &diff_adding("src/lib.rs", &[2]));
    assert!(!uses_at(&r, "src/lib.rs:7").is_empty(), "{:#?}", r.uses);
    assert!(!uses_at(&r, "src/lib.rs:11").is_empty(), "{:#?}", r.uses);
}

#[test]
fn python_return_goes_back_to_the_call_it_entered_through() {
    let d = project(&[(
        "app.py",
        "def ident(x):\n    return x\n\
         def a(v):\n    w = v\n    r = ident(w)\n    return r + 1\n\
         def b():\n    k = ident(5)\n    return k * 2\n",
    )]);
    let r = run(d.path(), &diff_adding("app.py", &[4]));
    assert!(!uses_at(&r, "app.py:6").is_empty(), "{:#?}", r.uses);
    assert!(uses_at(&r, "app.py:9").is_empty(), "returned to another caller: {:#?}", r.uses);
    let r = run(d.path(), &diff_adding("app.py", &[2]));
    assert!(!uses_at(&r, "app.py:6").is_empty(), "{:#?}", r.uses);
    assert!(!uses_at(&r, "app.py:9").is_empty(), "{:#?}", r.uses);
}

// ── criteria v3: removed producers, changed types ──────────────────────────

/// A real unified diff from a base and pr text of one file.
fn diff_of(path: &str, base: &str, pr: &str) -> String {
    // whole-file hunk: every base line removed, every pr line added, except a
    // common prefix / suffix kept as context
    let b: Vec<&str> = base.lines().collect();
    let p: Vec<&str> = pr.lines().collect();
    let mut pre = 0;
    while pre < b.len() && pre < p.len() && b[pre] == p[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < b.len() - pre && suf < p.len() - pre && b[b.len() - 1 - suf] == p[p.len() - 1 - suf] {
        suf += 1;
    }
    let mut s = format!("--- a/{path}\n+++ b/{path}\n@@ -1,{} +1,{} @@\n", b.len(), p.len());
    for l in &b[..pre] {
        s.push_str(&format!(" {l}\n"));
    }
    for l in &b[pre..b.len() - suf] {
        s.push_str(&format!("-{l}\n"));
    }
    for l in &p[pre..p.len() - suf] {
        s.push_str(&format!("+{l}\n"));
    }
    for l in &b[b.len() - suf..] {
        s.push_str(&format!(" {l}\n"));
    }
    s
}

#[test]
fn v3_removed_method_is_reported_where_its_class_is_still_named() {
    // policyengine shape: a formula removed from a variable class; a reader
    // looks the variable up by its name as a string
    let base = "class zip3(Variable):\n    label = 'z'\n\n    def formula(h, p):\n        z = h('zip_code', p)\n        return z // 100\n";
    let pr = "class zip3(Variable):\n    label = 'z'\n";
    let d = project(&[("vars/zip3.py", pr), ("vars/rating.py", "def rating(h, p):\n    z = h('zip3', p)\n    return z == ''\n")]);
    let r = run(d.path(), &diff_of("vars/zip3.py", base, pr));
    let u = uses_at(&r, "vars/rating.py:2");
    assert!(u.iter().any(|u| u.kind == UseKind::RemovedProducer), "{:#?}", r.uses);
    assert!(u[0].requirement.contains("\"zip_code\""), "{}", u[0].requirement);
}

#[test]
fn v3_rewritten_function_is_not_a_removed_producer() {
    let base = "def f(x):\n    return x + 1\n";
    let pr = "def f(x):\n    y = x\n    return y + 2\n";
    let d = project(&[("m.py", pr), ("n.py", "from m import f\nprint(f(1))\n")]);
    let r = run(d.path(), &diff_of("m.py", base, pr));
    assert!(r.uses.iter().all(|u| u.kind != UseKind::RemovedProducer), "{:#?}", r.uses);
}

#[test]
fn v3_changed_alias_makes_generic_results_a_conversion_and_follows_them() {
    // s3s shape: `type IfNoneMatch = String` → `= ETag`; a generic parser
    // now produces the new type
    let base = "pub struct ETag(String);\npub type IfNoneMatch = String;\n";
    let pr = "pub struct ETag(String);\npub type IfNoneMatch = ETag;\n";
    let d = project(&[
        ("src/dto.rs", pr),
        ("src/ops.rs", "pub fn op(h: &str) -> bool {\n    let m: Option<IfNoneMatch> = parse(h);\n    m.is_some()\n}\n"),
    ]);
    let r = run_rs(d.path(), &diff_of("src/dto.rs", base, pr));
    let u = uses_at(&r, "src/ops.rs:2");
    assert!(u.iter().any(|u| u.kind == UseKind::Conversion && u.requirement.contains("`String`")), "{:#?}", r.uses);
    assert!(!uses_at(&r, "src/ops.rs:3").is_empty(), "the value is followed: {:#?}", r.uses);
}
