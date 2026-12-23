//! What was left of the runs on `walkdir`, `semver` and `http`: mutants that are equivalent
//! at sight and not marked as such, and slow tests that were recorded for every survivor.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;

/// A package of its own with `files` in it.
fn package(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("batch-e-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let manifest = "[package]\nname = \"subject\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n[workspace]\n";
    for (file, text) in [("Cargo.toml", manifest)].iter().chain(files) {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

fn tmt(dir: &Path, args: &[&str]) -> Output {
    let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
    for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUST_TEST_THREADS"] {
        command.env_remove(name);
    }
    command.arg(dir).args(args).output_within_limit().unwrap()
}

fn stderr(run: &Output) -> String {
    String::from_utf8_lossy(&run.stderr).into_owned()
}

fn json(run: &Output) -> Value {
    serde_json::from_slice(&run.stdout).unwrap_or_else(|_| panic!("{}", stderr(run)))
}

/// The findings of one kind at this code.
fn at<'a>(report: &'a Value, kind: &str, code: &str) -> Vec<&'a Value> {
    (report["findings"].as_array().unwrap().iter())
        .filter(|f| f["kind"] == kind && f["code"] == code)
        .collect()
}

const CONSTANTS: &str = r#"
pub mod flags {
    pub const APPEND: u32 = 0b1000;
}
pub const READ: u32 = 0b01;
pub const WRITE: u32 = 0b10;
pub const BOTH: u32 = 0b11;

pub fn apart() -> u32 {
    READ | WRITE
}

pub fn elsewhere() -> u32 {
    WRITE ^ flags::APPEND
}

pub fn shared() -> u32 {
    BOTH | WRITE
}

pub fn joined(a: u32, b: u32) -> u32 {
    a | b
}

pub fn narrow() -> bool {
    core::mem::size_of::<usize>() < 2
}

pub fn no_bytes(tail: [u8; 0]) -> bool {
    tail == [1; 0]
}

pub mod other;
use other::*;
use other::STATE as MASK;

pub fn own_size() -> bool {
    size_of::<u8>() < 8
}

pub fn state() -> u32 {
    unsafe { STATE | 4 }
}

pub fn renamed() -> u32 {
    unsafe { MASK | 4 }
}

pub fn alike(a: &[u8], b: &[u8]) -> bool {
    a == b
}

pub fn alike_arrays<const N: usize>(left: [u8; N], right: [u8; N]) -> bool {
    left == right
}

#[derive(Default)]
pub struct Built {
    pub size: u32,
}

impl Built {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn other() -> Built {
        Built::default()
    }

    pub fn sized() -> Built {
        Built { size: 0 }
    }
}
"#;

/// What looks like a constant and a function of the standard library where it is used.
const OTHER: &str = r#"
pub static mut STATE: u32 = 1;

pub fn size_of<T>() -> usize {
    4
}
"#;

const CONSTANTS_TEST: &str = r#"
use subject::*;

#[test]
fn values() {
    assert_eq!(apart(), 3);
    assert_eq!(elsewhere(), 10);
    let _ = shared();
    assert_eq!(joined(4, 8), 12);
    assert!(!narrow());
    assert!(own_size());
    assert_eq!(state(), 5);
    assert_eq!(renamed(), 5);
    assert!(no_bytes([]));
    assert!(alike(&[], &[]));
    assert!(alike_arrays([], []));
    assert_eq!(Built::new().size, 0);
    assert_eq!(Built::other().size, 0);
    assert_eq!(Built::sized().size, 0);
}
"#;

/// `walkdir` has `O_WRONLY | O_APPEND`, `semver` `size_of::<usize>() < 8` and `[u8; 0]`,
/// and `http` functions that only call `default()`.
#[test]
fn mutants_that_no_input_tells_apart_are_marked_and_others_are_not() {
    let dir = package(
        "constants",
        &[
            ("src/lib.rs", CONSTANTS),
            ("src/other.rs", OTHER),
            ("tests/values.rs", CONSTANTS_TEST),
        ],
    );
    let run = tmt(&dir, &["--format", "json"]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(2), "{report:#}");

    for (code, survivor, reason, suffix) in [
        ("READ | WRITE", "^", "without a common bit", ":^]"),
        ("WRITE ^ flags::APPEND", "|", "without a common bit", ":|]"),
        (
            "core::mem::size_of::<usize>() < 2",
            "false",
            "constants of the build target",
            "]",
        ),
        ("tail == [1; 0]", "true", "arrays without elements", "]"),
    ] {
        let found = at(&report, "input_gap", code);
        assert_eq!(found.len(), 1, "{code}: {report:#}");
        let found = found[0];
        let survivors = found["survivors"].as_array().unwrap();
        assert_eq!(survivors.len(), 1, "{found:#}");
        assert!(
            survivors[0].as_str().unwrap().contains(survivor),
            "{found:#}"
        );
        let marked = &found["likely_equivalent"];
        assert!(
            marked["reason"].as_str().unwrap().contains(reason),
            "{found:#}"
        );
        // There is no input to add.
        assert_eq!(found["add_tests"], serde_json::json!([]), "{found:#}");
        let comment = marked["ignore_comment"].as_str().unwrap();
        let start = format!("// tmt:ignore[input_gap@{}{suffix} ", found["column"]);
        assert!(comment.starts_with(&start), "{comment}");
    }

    // What an input, another length or another array tells apart is asked for as before.
    for code in [
        "a | b",
        "a == b",
        "left == right",
        "size_of::<u8>() < 8",
        "STATE | 4",
        "MASK | 4",
    ] {
        let found = at(&report, "input_gap", code);
        assert_eq!(found.len(), 1, "{code}: {report:#}");
        assert_eq!(found[0].get("likely_equivalent"), None, "{report:#}");
        assert_ne!(found[0]["add_tests"], serde_json::json!([]), "{report:#}");
    }
    // So it is where only one file is looked at.
    let run = tmt(&dir, &["--format", "json", "--lines", "src/lib.rs:1-200"]);
    let narrowed = json(&run);
    for (code, marked) in [("READ | WRITE", true), ("STATE | 4", false)] {
        let found = at(&narrowed, "input_gap", code);
        assert_eq!(found.len(), 1, "{code}: {narrowed:#}");
        let is_marked = found[0].get("likely_equivalent").is_some();
        assert_eq!(is_marked, marked, "{code}: {narrowed:#}");
    }

    // `^` gives another value here, which the test does not look at.
    let found = at(&report, "assertion_gap", "BOTH | WRITE");
    assert_eq!(found.len(), 1, "{report:#}");
    assert!(
        found[0]["survivors"].to_string().contains('^'),
        "{report:#}"
    );
    assert_eq!(found[0].get("likely_equivalent"), None, "{report:#}");

    // `default()` in the place of `default()`; only `sized` is written out.
    let defaults: Vec<&str> = (report["findings"].as_array().unwrap().iter())
        .filter(|f| f["survivors"].to_string().contains("Default::default()"))
        .map(|f| f["code"].as_str().unwrap())
        .collect();
    assert_eq!(defaults.len(), 1, "{defaults:?}");
    assert!(defaults[0].contains("sized"), "{defaults:?}");
}

/// With `--ignore-likely-equivalent` such findings do not fail a run, and the comment that
/// a report suggests removes them.
#[test]
fn marked_mutants_can_be_left_out_of_the_gate_or_suppressed() {
    let source = "pub const READ: u32 = 1;\npub const WRITE: u32 = 2;\n\npub fn apart() -> u32 {\n    READ | WRITE\n}\n\npub fn width(x: u32) -> u32 {\n    if size_of::<usize>() < 2 { x } else { x + 1 }\n}\n";
    let test = "#[test]\nfn values() {\n    assert_eq!(subject::apart(), 3);\n    assert_eq!(subject::width(4), 5);\n}\n";
    let dir = package("gate", &[("src/lib.rs", source), ("tests/values.rs", test)]);
    let args = ["--format", "json", "--ignore-likely-equivalent"];
    let run = tmt(&dir, &args);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(0), "{report:#}");
    assert_eq!(report["gate"]["reason"], "only_ignored_likely_equivalent");
    assert_eq!(report["gate"]["ignored_likely_equivalent"], 2, "{report:#}");

    let comment = |code: &str| {
        at(&report, "input_gap", code)[0]["likely_equivalent"]["ignore_comment"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let mut suppressed = source.to_string();
    for (code, line) in [
        ("READ | WRITE", "    READ | WRITE"),
        ("size_of::<usize>() < 2", "    if size_of"),
    ] {
        let with_comment = format!("    {}\n{line}", comment(code));
        suppressed = suppressed.replace(line, &with_comment);
    }
    fs::write(dir.join("src/lib.rs"), &suppressed).unwrap();
    let run = tmt(&dir, &["--format", "json"]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(0), "{suppressed}\n{report:#}");
    assert_eq!(report["findings"], serde_json::json!([]), "{report:#}");
}

/// Something that is computed on the way: what a mutant changes there is an effect.
const FOLLOWED: &str = r#"
pub fn next(x: u32) -> u32 {
    let y = x + 1;
    if y > 3 {
        big(y);
    }
    y
}

pub fn big(x: u32) -> bool {
    x > 100
}

pub fn ready() -> bool {
    true
}
"#;

/// Finds out every mutant of `big`, and does not reach `next`.
const BIG_TEST: &str =
    "#[test]\nfn big() {\n    assert!(subject::big(101));\n    assert!(!subject::big(100));\n}\n";

/// A test of `next` that does not look at its result. It notes that it runs while a mutant
/// is recorded. It also calls `ready`: a run that records nothing at all, as when `next`
/// returns at once, is one whose trace may be lost, and would lead on to the other tests.
fn followed_test(name: &str, argument: u32, slow: bool, log: &Path) -> String {
    let body = if slow {
        "std::thread::sleep(std::time::Duration::from_millis(1500));"
    } else {
        ""
    };
    format!(
        r##"
#[test]
fn {name}() {{
    if std::env::var_os("TMT_MUTANT").is_some() && std::env::var_os("TMT_TRACE").is_some() {{
        use std::io::Write;
        let log = std::fs::OpenOptions::new().create(true).append(true).open(r#"{}"#);
        log.unwrap().write_all(b"{name}\n").unwrap();
    }}
    {body}
    assert!(subject::ready());
    let _ = subject::next({argument});
}}
"##,
        log.display()
    )
}

/// `http` has a test that takes a minute while it is recorded. It was recorded for every
/// survivor that it reaches, also where a quick test shows what the mutant changes.
#[test]
fn slow_tests_are_recorded_only_where_quick_ones_show_nothing() {
    std::thread::scope(|scope| {
        for (name, two_binaries, quick_argument, args) in [
            ("one-binary", false, 3, &[][..]),
            ("two-binaries", true, 3, &[]),
            ("isolated", false, 3, &["--isolate-tests"]),
            ("one-binary-fallback", false, 10, &[]),
            ("two-binaries-fallback", true, 10, &[]),
        ] {
            scope.spawn(move || {
                let logs = Path::new(env!("CARGO_TARGET_TMPDIR")).join("batch-e-logs");
                fs::create_dir_all(&logs).unwrap();
                let log = logs.join(name);
                let _ = fs::remove_file(&log);
                // The slow one comes first by name, and in the build.
                let slow = followed_test("a_long_one", 3, true, &log);
                let quick = followed_test("quick", quick_argument, false, &log);
                let dir = if two_binaries {
                    let tests = [
                        ("tests/a.rs", &*slow),
                        ("tests/b.rs", &*quick),
                        ("tests/big.rs", BIG_TEST),
                    ];
                    package(name, &[&[("src/lib.rs", FOLLOWED)][..], &tests].concat())
                } else {
                    let tests = ("tests/both.rs", &*format!("{slow}{quick}{BIG_TEST}"));
                    package(name, &[("src/lib.rs", FOLLOWED), tests])
                };
                let mut all = vec!["--format", "json", "--jobs", "4"];
                all.extend(args);
                let run = tmt(&dir, &all);
                let report = json(&run);
                assert_eq!(run.status.code(), Some(2), "{report:#}");
                let recorded = fs::read_to_string(&log).unwrap();
                let recorded: BTreeSet<&str> = recorded.lines().collect();

                let found = at(&report, "assertion_gap", "x + 1");
                assert_eq!(found.len(), 1, "{name}: {report:#}");
                let found = found[0];
                assert_eq!(found.get("effects_missing"), None, "{name}: {found:#}");
                let effects = found["effects"].to_string();
                assert!(effects.contains("with the mutant, "), "{name}: {found:#}");
                assert!(!effects.contains("same outcomes"), "{name}: {found:#}");
                if quick_argument == 3 {
                    // `next(3)` no longer calls `big`, and the quick test shows it.
                    assert!(effects.contains("`quick`"), "{name}: {found:#}");
                    assert_eq!(recorded, BTreeSet::from(["quick"]), "{name}: {report:#}");
                } else {
                    // Only the slow test gives `next` a number at the limit.
                    assert!(effects.contains("`a_long_one`"), "{name}: {found:#}");
                    let both = BTreeSet::from(["quick", "a_long_one"]);
                    assert_eq!(recorded, both, "{name}: {report:#}");
                }
                // The tests that the finding names are those that let the mutant pass.
                assert_eq!(found["tests"].as_array().unwrap().len(), 2, "{found:#}");
            });
        }
    });
}
