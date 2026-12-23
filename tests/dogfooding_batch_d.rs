//! What was left of the runs on `rust-smallvec`, `walkdir`, `semver`, `http` and
//! `rust-url`: code that a `cfg` leaves out taken for unreached, builds for packages
//! without any test, input gaps reached by `?`, and associated types that no value of the
//! right type was found for.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::{OutputWithinLimit, fixture_command, git_command};
use serde_json::Value;

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// An empty directory with `files` in it.
fn fresh(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("batch-d-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    write(&dir, files);
    dir
}

/// The manifest of the package `subject`, with `extra` at its end.
fn manifest(extra: &str) -> String {
    format!(
        "[package]\nname = \"subject\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n{extra}"
    )
}

/// The same for a package that is no member of a workspace, with a feature that is off.
fn alone(extra: &str) -> String {
    manifest(&format!("[workspace]\n\n[features]\nextra = []\n\n{extra}"))
}

fn without_flags(mut command: std::process::Command) -> std::process::Command {
    for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUST_TEST_THREADS"] {
        command.env_remove(name);
    }
    command
}

fn tmt(dir: &Path, args: &[&str]) -> Output {
    without_flags(fixture_command(env!("CARGO_BIN_EXE_cargo-tmt")))
        .arg(dir)
        .args(args)
        .output_within_limit()
        .unwrap()
}

fn stdout(run: &Output) -> String {
    String::from_utf8_lossy(&run.stdout).into_owned()
}

fn stderr(run: &Output) -> String {
    String::from_utf8_lossy(&run.stderr).into_owned()
}

fn json(run: &Output) -> Value {
    serde_json::from_slice(&run.stdout).unwrap_or_else(|_| panic!("{}", stderr(run)))
}

fn entries<'a>(report: &'a Value, list: &str) -> &'a [Value] {
    report[list].as_array().map_or(&[], Vec::as_slice)
}

/// `reason` of every skipped entry whose code has `code` in it.
fn reasons<'a>(report: &'a Value, code: &str) -> Vec<&'a str> {
    entries(report, "skipped")
        .iter()
        .filter(|entry| entry["code"].as_str().unwrap().contains(code))
        .map(|entry| entry["reason"].as_str().unwrap())
        .collect()
}

fn table(text: &str) -> Vec<Vec<&str>> {
    text.lines()
        .skip(1)
        .map(|row| row.trim_end().split('\t').collect())
        .collect()
}

/// A function that a test calls at its limit: something to run in every package.
const REACHED: &str = "pub fn reached(n: u32) -> bool {\n    n > 7\n}\n";
const REACHES: &str = "#[test]\nfn at_the_limit() {\n    assert!(!subject::reached(7));\n    assert!(subject::reached(8));\n}\n";

/// Code that no test runs is unreached if the build has it. If a `cfg` leaves it out it is
/// `source_not_built`, and no other list and no advice mentions it.
#[test]
fn code_that_a_cfg_leaves_out_is_told_apart_from_unreached_code() {
    let rows = table(include_str!("data/cfg_left_out.pict.tsv"));
    std::thread::scope(|scope| {
        for mode in ["probes", "rebuild"] {
            let rows: Vec<(usize, &Vec<&str>)> = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row[3] == mode)
                .collect();
            scope.spawn(move || cfg_rows(mode, &rows));
        }
    });
}

fn cfg_rows(mode: &str, rows: &[(usize, &Vec<&str>)]) {
    let mut lib = REACHED.to_string();
    let mut files = vec![];
    for (index, row) in rows {
        let condition = match row[0] {
            "feature" => "feature = \"extra\"",
            "target" => "target_os = \"none\"",
            "assertions" => "not(debug_assertions)",
            "custom" => "tmt_custom",
            "on" => "debug_assertions",
            other => panic!("{other}"),
        };
        let is_const = if row[2] == "constant" { "const " } else { "" };
        let function = |name: &str| {
            format!(
                "pub {is_const}fn {name}(n: u32) -> bool {{\n    n > {}\n}}\n",
                1000 + index
            )
        };
        let name = format!("row_{index}");
        lib += &match row[1] {
            "file" => {
                files.push((format!("src/{name}.rs"), function("limit")));
                format!("#[cfg({condition})]\npub mod {name};\n")
            }
            "module" => format!(
                "#[cfg({condition})]\npub mod {name} {{\n{}}}\n",
                function("limit")
            ),
            "function" => format!("#[cfg({condition})]\n{}", function(&name)),
            "statement" => format!(
                "pub {is_const}fn {name}(n: u32) -> bool {{\n    #[cfg({condition})]\n    {{\n        if n > {} {{\n            return true;\n        }}\n    }}\n    n == 0\n}}\n",
                1000 + index
            ),
            other => panic!("{other}"),
        };
    }
    let dir = fresh(
        &format!("cfg-{mode}"),
        &[
            ("Cargo.toml", &alone("")),
            ("src/lib.rs", &lib),
            ("tests/t.rs", REACHES),
        ],
    );
    for (name, text) in &files {
        write(&dir, &[(name, text)]);
    }
    let rebuild = mode == "rebuild";
    let mut args = vec!["--json", "--quiet"];
    args.extend(rebuild.then_some("--rebuild"));
    let run = tmt(&dir, &args);
    let report = json(&run);
    assert!(report["mutants_killed"].as_u64().unwrap() > 0, "{report:#}");
    let names = |list: &str, code: &str| {
        entries(&report, list)
            .iter()
            .any(|entry| entry["code"].as_str().is_some_and(|c| c.contains(code)))
    };
    let unreached_files = report["unreached_files"].to_string();
    for (index, row) in rows {
        let [setting, place, kind, _] = row[..] else {
            panic!("bad PICT row: {row:?}");
        };
        let code = format!("n > {}", 1000 + index);
        let told = format!("{row:?} {code}\n{report:#}");
        let left_out = match setting {
            "on" => false,
            // Cargo does not say it, but the file is not among those the compiler read.
            "custom" => place == "file",
            _ => true,
        };
        let expected: &[&str] = match (left_out, kind, rebuild) {
            (true, ..) => &["source_not_built"],
            (false, "constant", false) => &["requires_source_rebuild"],
            (false, ..) => &[],
        };
        assert_eq!(reasons(&report, &code), expected, "{told}");
        let unreached = !left_out && kind == "probed";
        assert_eq!(names("unreached", &code), unreached, "{told}");
        assert!(!left_out || !names("findings", &code), "{told}");
        if place == "file" {
            let named = unreached_files.contains(&format!("src/row_{index}.rs"));
            assert_eq!(named, unreached, "{told}");
        }
    }
}

const OFF: &str = "#[cfg(windows)]\nmod off;\n#[cfg(feature = \"extra\")]\nmod serde;\n#[cfg(not(debug_assertions))]\npub const fn quick(n: u32) -> bool {\n    n > 90\n}\n";
const CONSTANT: &str = "pub const fn far(n: u32) -> bool {\n    n > 80\n}\n";
const PROBED: &str = "pub fn near(n: u32) -> bool {\n    n > 70\n}\n";

/// The text and the counts: `--rebuild` and `--exclude-file` are not recommended for code
/// that no option but another `cfg` brings back.
#[cfg(not(windows))]
#[test]
fn no_advice_is_given_for_code_that_the_build_leaves_out() {
    let lib = format!("{REACHED}{OFF}");
    let off = format!("{CONSTANT}{PROBED}");
    let dir = fresh(
        "advice",
        &[
            ("Cargo.toml", &alone("")),
            // Programs that cargo builds too, and that have no part in the files.
            ("build.rs", "fn main() {}\n"),
            ("examples/demo.rs", "fn main() {}\n"),
            ("src/main.rs", "fn main() {}\n"),
            ("src/lib.rs", &lib),
            ("src/off.rs", &off),
            ("src/serde.rs", PROBED),
            ("tests/t.rs", REACHES),
        ],
    );
    let report = json(&tmt(&dir, &["--json", "--quiet"]));
    assert_eq!(report["unreached"], serde_json::json!([]), "{report:#}");
    assert!(report["unreached_files"].is_null(), "{report:#}");
    // Mutants of a build of their own, which `--rebuild` counts the same way.
    assert_eq!(report["mutants_not_built"], 0, "{report:#}");
    let left_out = report["mutants_not_compiled"].as_u64().unwrap();
    assert!(left_out > 0, "{report:#}");
    assert_eq!(report["mutants_not_evaluated"], left_out, "{report:#}");
    assert_eq!(report["evaluation"], "partial", "{report:#}");

    let run = tmt(&dir, &["--quiet"]);
    let text = stdout(&run);
    assert_eq!(run.status.code(), Some(0), "{text}");
    for absent in ["--exclude-file", "--rebuild", "--show-unreached"] {
        assert!(!text.contains(absent), "{absent}: {text}");
    }
    assert!(text.contains(" 0 sites unreached"), "{text}");
    for present in [
        "sites are not part of this build",
        "src/off.rs (",
        "src/serde.rs (",
        "src/lib.rs (",
    ] {
        assert!(text.contains(present), "{present}: {text}");
    }
    let markdown = stdout(&tmt(&dir, &["--quiet", "--format", "markdown"]));
    assert!(
        markdown.contains("sites are not part of this build"),
        "{markdown}"
    );
    assert!(!markdown.contains("## Unreached Files"), "{markdown}");

    // With the feature the same file is one that no test reaches.
    let report = json(&tmt(&dir, &["--json", "--quiet", "--features", "extra"]));
    assert_eq!(
        report["unreached_files"],
        serde_json::json!(["src/serde.rs"]),
        "{report:#}"
    );
}

/// Code with probes that is left out changes nothing else of a run: it is as complete as
/// before, and a comment that suppresses nothing is still named.
#[test]
fn a_run_is_as_complete_with_code_that_is_left_out() {
    let lib = format!(
        "{}#[cfg(feature = \"extra\")]\nmod serde;\n",
        REACHED.replace("n > 7\n", "n > 7 // tmt:ignore\n")
    );
    let dir = fresh(
        "complete",
        &[
            ("Cargo.toml", &alone("")),
            ("src/lib.rs", &lib),
            ("src/serde.rs", PROBED),
            ("tests/t.rs", REACHES),
        ],
    );
    let run = tmt(&dir, &["--json"]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(0), "{report:#}");
    assert!(report["evaluation"].is_null(), "{report:#}");
    assert_eq!(report["mutants_not_evaluated"], 0, "{report:#}");
    assert!(stderr(&run).contains("tmt:ignore"), "{}", stderr(&run));
    // Asked for alone there is nothing to run, and no hint at subprocesses.
    let run = tmt(&dir, &["--quiet", "--lines", "src/serde.rs"]);
    assert_eq!(run.status.code(), Some(3), "{}", stdout(&run));
    assert!(!stdout(&run).contains("--source-only"), "{}", stdout(&run));
    // Nor do mutants that the build cannot have keep the comment from being named.
    write(&dir, &[("src/serde.rs", CONSTANT)]);
    let run = tmt(&dir, &["--json"]);
    assert!(json(&run)["mutants_not_compiled"].as_u64().unwrap() > 0);
    assert!(stderr(&run).contains("tmt:ignore"), "{}", stderr(&run));
}

/// Not to be compiled is not always the work of a `cfg`. The code of a binary that was not
/// selected is unreached as before.
#[test]
fn a_target_that_is_not_built_is_not_taken_for_one_under_a_cfg() {
    let tested = format!(
        "fn main() {{}}\n\n{}\n#[test]\nfn limit() {{\n    assert!(!reached(7) && reached(8));\n}}\n",
        REACHED.replace("pub ", "")
    );
    let dir = fresh(
        "unbuilt-bin",
        &[
            ("Cargo.toml", &alone("")),
            ("src/bin/first.rs", &tested),
            ("src/bin/second.rs", &tested),
        ],
    );
    let run = tmt(&dir, &["--json", "--quiet", "--test-target", "second"]);
    let report = json(&run);
    let unreached: Vec<&str> = entries(&report, "unreached")
        .iter()
        .map(|entry| entry["code"].as_str().unwrap())
        .collect();
    assert!(unreached.contains(&"n > 7"), "{report:#}\n{}", stderr(&run));
}

/// A file that the library leaves out, but that a test takes in by its path, is compiled.
#[test]
fn a_file_that_only_a_test_compiles_is_part_of_the_build() {
    let dir = fresh(
        "by-path",
        &[
            ("Cargo.toml", &alone("")),
            (
                "src/lib.rs",
                &format!("{REACHED}#[cfg(feature = \"extra\")]\nmod shared;\n"),
            ),
            (
                "src/shared.rs",
                "pub const fn edge(n: u32) -> bool {\n    n > 3\n}\n",
            ),
            (
                "tests/t.rs",
                &format!(
                    "{REACHES}\n#[path = \"../src/shared.rs\"]\nmod shared;\n\n#[test]\nfn edge() {{\n    assert!(!shared::edge(3) && shared::edge(4));\n}}\n"
                ),
            ),
        ],
    );
    let report = json(&tmt(&dir, &["--json", "--quiet"]));
    assert_eq!(report["mutants_not_compiled"], 0, "{report:#}");
    assert!(report["mutants_not_built"].as_u64().unwrap() > 0);
    assert_eq!(reasons(&report, "n > 3"), ["requires_source_rebuild"]);
    // And what that is told to run is run, and killed.
    let report = json(&tmt(&dir, &["--json", "--quiet", "--rebuild"]));
    assert_eq!(report["mutants_not_evaluated"], 0, "{report:#}");
    assert_eq!(report["findings"], serde_json::json!([]), "{report:#}");
}

/// A change of code that is left out is none that `--rebuild` would undo.
#[test]
fn a_change_of_code_that_is_left_out_does_not_ask_for_a_rebuild() {
    let lib = |limit: u32, quick: u32| {
        format!(
            "{}#[cfg(feature = \"extra\")]\npub fn quick(n: u32) -> bool {{\n    n > {quick}\n}}\n#[cfg(feature = \"extra\")]\nmod part;\n",
            REACHED.replace("n > 7", &format!("n > {limit}"))
        )
    };
    let part = "pub static LIMIT: &[&str] = &[NAME];\npub static NAME: &str = \"a\";\n";
    let dir = fresh(
        "since",
        &[
            ("Cargo.toml", &alone("")),
            (".gitignore", "target/\nCargo.lock\n"),
            ("src/lib.rs", &lib(6, 1)),
            ("src/part.rs", part),
            ("tests/t.rs", REACHES),
        ],
    );
    let git = |args: &[&str]| {
        let run = git_command(&dir).args(args).output_within_limit().unwrap();
        assert!(run.status.success(), "{}", stderr(&run));
        stdout(&run).trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    let base = git(&["write-tree"]);
    let not_built = |lib: String, part: &str| {
        write(&dir, &[("src/lib.rs", &lib), ("src/part.rs", part)]);
        let report = json(&tmt(&dir, &["--json", "--quiet", "--since", &base]));
        let count = |name: &str| report[name].as_u64().unwrap();
        assert_eq!(
            count("mutants_not_evaluated"),
            count("mutants_not_compiled"),
            "{report:#}"
        );
        (count("mutants_not_built"), count("mutants_not_compiled"))
    };
    let changed_part = part.replace("\"a\"", "\"b\"");
    assert_eq!(not_built(lib(7, 1), part), (1, 0));
    assert_eq!(not_built(lib(7, 2), part), (1, 1));
    // In a file with nothing else to mutate, too.
    assert_eq!(not_built(lib(7, 2), &changed_part), (1, 2));

    // Either of two changes leaves the statement out: undone together they put it back,
    // which `--rebuild` tries.
    let twice = |feature: &str| {
        let of = format!("#[cfg({feature})]");
        format!(
            "{REACHED}pub fn early() -> u8 {{\n    {of}\n    #[allow(unreachable_code)]\n    {of}\n    return 1;\n    2\n}}\n"
        )
    };
    write(&dir, &[("src/lib.rs", &twice("not(feature = \"extra\")"))]);
    git(&["add", "-A"]);
    let base = git(&["write-tree"]);
    write(&dir, &[("src/lib.rs", &twice("feature = \"extra\""))]);
    let report = json(&tmt(&dir, &["--json", "--quiet", "--since", &base]));
    assert_eq!(report["mutants_not_built"], 2, "{report:#}");
    assert_eq!(report["mutants_not_compiled"], 0, "{report:#}");
}

/// Whether a build has test binaries, by cargo itself.
fn cargo_builds_tests(dir: &Path, packages: &[&str], lib: bool) -> bool {
    let run = without_flags(fixture_command("cargo"))
        .args(["test", "--no-run", "--offline", "--message-format=json"])
        .args(packages.iter().flat_map(|name| ["-p", name]))
        .args(lib.then_some("--lib"))
        .current_dir(dir)
        .output_within_limit()
        .unwrap();
    assert!(run.status.success(), "{}", stderr(&run));
    stdout(&run)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|message| message["profile"]["test"] == true && !message["executable"].is_null())
}

#[test]
fn nothing_is_built_for_packages_without_tests() {
    let rows = table(include_str!("data/no_test_binaries.pict.tsv"));
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(row) = rows.get(index) else { break };
                    no_tests_row(index, row);
                }
            });
        }
    });
}

fn no_tests_row(index: usize, row: &[&str]) {
    let [lib, other, ask, target] = row else {
        panic!("bad PICT row: {row:?}");
    };
    let mut extra = String::from("[features]\nextra = []\n\n");
    if *lib == "untested" {
        extra += "[lib]\ntest = false\n\n";
    }
    let mut files = vec![];
    match *other {
        "none" => {}
        "test" => files.push(("subject/tests/t.rs", REACHES)),
        "gated_test" => {
            extra += "[[test]]\nname = \"t\"\nrequired-features = [\"extra\"]\n";
            files.push(("subject/tests/t.rs", REACHES));
        }
        "untested_bin" => {
            extra += "[[bin]]\nname = \"tool\"\npath = \"src/main.rs\"\ntest = false\n";
            files.push(("subject/src/main.rs", "fn main() {}\n"));
        }
        other => panic!("{other}"),
    }
    let source = format!(
        "/// ```\n/// assert!(!subject::reached(7) && subject::reached(8));\n/// ```\n{REACHED}\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn limit() {{\n        assert!(!super::reached(7) && super::reached(8));\n    }}\n}}\n"
    );
    let subject = manifest(&extra);
    let user = manifest("[dependencies]\nsubject = { path = \"../subject\" }\n")
        .replace("name = \"subject\"", "name = \"user\"");
    files.extend([
        (
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"subject\", \"user\"]\n",
        ),
        ("subject/Cargo.toml", &subject),
        ("subject/src/lib.rs", &source),
        ("user/Cargo.toml", &user),
        ("user/src/lib.rs", ""),
        ("user/tests/t.rs", REACHES),
    ]);
    let dir = fresh(&format!("no-tests-{index}"), &files);

    let mut packages = vec!["subject"];
    let mut args = vec!["-p", "subject"];
    match *ask {
        "nothing" => {}
        "doc" => args.push("--doc"),
        "dependents" => args.push("--dependents"),
        "also_test" => args.extend(["--also-test", "user"]),
        "test_workspace" => args.push("--test-workspace"),
        other => panic!("{other}"),
    }
    if !["nothing", "doc"].contains(ask) {
        packages.push("user");
    }
    if *target == "lib" {
        args.push("--lib");
    }
    let has_tests = cargo_builds_tests(&dir, &packages, *target == "lib");
    let run = tmt(&dir, &args);
    let said = stderr(&run);
    let told = format!("{row:?} {has_tests}\n{said}");
    let nothing = !has_tests && *ask != "doc";
    assert_eq!(said.contains("has no test binaries"), nothing, "{told}");
    if nothing {
        assert_eq!(run.status.code(), Some(1), "{told}");
        for way in ["pass `--doc`", "pass `--dependents`"] {
            assert!(said.contains(way), "{told}");
        }
    } else {
        assert_ne!(run.status.code(), Some(1), "{told}");
    }
    // Whether a feature that a test needs is on is left to cargo.
    let built = said.contains("building the instrumented crate");
    assert_eq!(built, !nothing || *other == "gated_test", "{told}");
}

/// Nothing is built for a list, so no test is needed either.
#[test]
fn a_list_of_a_package_without_tests_needs_none() {
    let dir = fresh(
        "list-no-tests",
        &[
            ("Cargo.toml", &alone("[lib]\ntest = false\n")),
            ("src/lib.rs", REACHED),
        ],
    );
    let run = tmt(&dir, &["--list", "--quiet"]);
    assert_eq!(run.status.code(), Some(0), "{}", stderr(&run));
    assert!(stdout(&run).contains("> -> >="), "{}", stdout(&run));
}

#[test]
fn an_input_gap_names_the_program_that_reached_it() {
    let source = "pub fn own(n: u32) -> bool {\n    n > 10\n}\npub fn apart(n: u32) -> bool {\n    n > 20\n}\npub fn both(n: u32) -> bool {\n    n > 30\n}\n";
    // Its cases run on threads that carry their names, which are no names of tests.
    let harness = r#"
fn main() {
    let case = || assert!(!subject::own(1) && subject::own(90));
    case();
    std::thread::Builder::new().name("case".into()).spawn(case).unwrap().join().unwrap();
}
"#;
    let tests = r#"
#[test]
fn on_a_thread() {
    std::thread::spawn(|| assert!(!subject::apart(1) && subject::apart(90))).join().unwrap();
}

#[test]
fn on_both() {
    assert!(!subject::both(1) && subject::both(90));
    std::thread::spawn(|| assert!(!subject::both(2) && subject::both(80))).join().unwrap();
}
"#;
    let dir = fresh(
        "reached-by",
        &[
            (
                "Cargo.toml",
                &alone("[[test]]\nname = \"wpt\"\nharness = false\n"),
            ),
            ("src/lib.rs", source),
            ("tests/wpt.rs", harness),
            ("tests/t.rs", tests),
        ],
    );
    let run = tmt(&dir, &["--json", "--quiet"]);
    let report = json(&run);
    for (code, expected) in [
        ("n > 10", "all tests of `wpt`"),
        ("n > 20", "all tests of `t`"),
        ("n > 30", "on_both"),
    ] {
        let gap = entries(&report, "findings")
            .iter()
            .find(|f| f["kind"] == "input_gap" && f["code"] == code)
            .unwrap_or_else(|| panic!("{code}: {report:#}"));
        assert_eq!(gap["tests"], serde_json::json!([expected]), "{report:#}");
    }
    let text = stdout(&tmt(&dir, &["--quiet"]));
    assert!(text.contains("reached by: all tests of `wpt`\n"), "{text}");
    assert!(!text.contains("reached by: ?"), "{text}");
}

/// `semver`: `deref` was replaced by `Default::default()` alone, which does not compile.
#[test]
fn a_body_that_returns_an_associated_type_is_evaluated() {
    let source = r#"
use std::ops::Deref;

pub struct Text(pub Vec<u8>);

impl Deref for Text {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        std::str::from_utf8(&self.0).unwrap()
    }
}

pub struct Halves(pub u32);

impl Iterator for Halves {
    type Item = u32;
    fn next(&mut self) -> Option<Self::Item> {
        self.0 /= 2;
        Some(self.0).filter(|n| *n != 0)
    }
}
"#;
    let tests = "#[test]\nfn is_there() {\n    assert!(!subject::Text(b\"abc\".to_vec()).is_empty());\n}\n\n#[test]\nfn halves() {\n    assert_eq!(subject::Halves(9).take(9).collect::<Vec<_>>(), [4, 2, 1]);\n}\n";
    let dir = fresh(
        "associated",
        &[
            ("Cargo.toml", &alone("")),
            ("src/lib.rs", source),
            ("tests/t.rs", tests),
        ],
    );
    let report = json(&tmt(&dir, &["--json", "--quiet"]));
    assert_eq!(report["unviable_mutants"], 0, "{report:#}");
    // The test only asks for some text: `""` is found out, `"xyzzy"` is not.
    let survivors: Vec<String> = entries(&report, "findings")
        .iter()
        .filter(|f| f["code"].as_str().unwrap().contains("fn deref"))
        .map(|f| f["survivors"].to_string())
        .collect();
    assert_eq!(survivors.len(), 1, "{report:#}");
    assert!(survivors[0].contains("xyzzy"), "{report:#}");
    assert!(
        entries(&report, "findings")
            .iter()
            .all(|f| !f["code"].as_str().unwrap().contains("fn next")),
        "{report:#}"
    );
}
