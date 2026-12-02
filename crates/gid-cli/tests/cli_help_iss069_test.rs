//! `gid loop` and `gid validate` each carry their own help text. The `Loop`
//! variant was once inserted between `Validate`'s doc comment and `Validate`,
//! so `gid loop --help` described validation and `gid validate` had none.

use std::process::Command;

fn help(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_gid")).args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn loop_and_validate_describe_themselves() {
    let top = help(&["--help"]);
    let line = |name: &str| {
        top.lines()
            .find(|l| l.trim_start().starts_with(&format!("{name} ")))
            .unwrap_or_else(|| panic!("no `{name}` in top-level help:\n{top}"))
            .to_string()
    };
    assert!(line("loop").contains("loop-engine"), "{}", line("loop"));
    assert!(line("validate").contains("Validate the graph"), "{}", line("validate"));

    let l = help(&["loop", "--help"]);
    assert!(l.contains("recursion stack") && !l.contains("check-drift"), "{l}");
    let v = help(&["validate", "--help"]);
    assert!(v.contains("Validate the graph") && v.contains("check-drift"), "{v}");
}
