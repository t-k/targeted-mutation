//! Defects that runs on `rust-url`, `semver`, `http` and `walkdir` brought to light: test
//! programs with a harness of their own, workspace members there is nothing to run for,
//! replacements that a `no_std` crate or an `Ordering` refuses, equal operands under a
//! guard that rules them out, code that a `cfg` leaves out, and endless loops under quick
//! tests.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

fn fresh(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("batch-b-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A package on its own, with `extra` at the end of its manifest.
fn package(name: &str, extra: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = fresh(name);
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"subject\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n[workspace]\n\n{extra}"
        ),
    )
    .unwrap();
    write(&dir, files);
    dir
}

fn tmt(dir: &Path, args: &[&str]) -> Output {
    tmt_with(dir, args, &[])
}

fn tmt_with(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
    for name in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUST_TEST_THREADS"] {
        command.env_remove(name);
    }
    command
        .arg(dir)
        .args(args)
        .envs(env.iter().copied())
        .output_within_limit()
        .unwrap()
}

/// A run beside others of the same package: its work directory is its own, and outside the
/// package, whose files the others copy meanwhile.
fn tmt_apart(dir: &Path, args: &[&str]) -> Output {
    let name = dir.file_name().unwrap().to_str().unwrap();
    let work = dir.with_file_name(format!("{name}-work{}", args.concat()));
    let _ = fs::remove_dir_all(&work);
    let mut args = args.to_vec();
    args.extend(["--work-dir", work.to_str().unwrap()]);
    tmt(dir, &args)
}

fn stderr(run: &Output) -> String {
    String::from_utf8_lossy(&run.stderr).into_owned()
}

fn json(run: &Output) -> Value {
    serde_json::from_slice(&run.stdout).unwrap_or_else(|_| panic!("{}", stderr(run)))
}

/// `line: kind: mutants` of every finding.
fn findings(report: &Value) -> Vec<String> {
    let mut found: Vec<String> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| format!("{}: {}: {}", f["line"], f["kind"], f["survivors"]))
        .collect();
    found.sort();
    found
}

/// Takes every argument for the name of a case, as the harness of `url_wpt` does: with one
/// it does not know it runs nothing and reports success.
const OWN_HARNESS: &str = r#"
fn main() {
    let wanted: Vec<String> = std::env::args().skip(1).collect();
    if wanted.iter().any(|w| w == "--list") {
        println!("below: test\nedge: test");
        return;
    }
    let mut ran = 0;
    for (name, age, expected) in [("below", 17, false), ("edge", 18, true)] {
        if wanted.is_empty() || wanted.iter().any(|w| w == name) {
            assert_eq!(subject::is_adult(age), expected, "{name}");
            ran += 1;
        }
    }
    println!("{ran} cases passed");
}
"#;

const ADULT: &str = "pub fn is_adult(age: u32) -> bool {\n    age >= 18\n}\n";

#[test]
fn a_test_program_with_a_harness_of_its_own_finds_mutants() {
    let dir = package(
        "own-harness",
        "[[test]]\nname = \"own\"\nharness = false\n",
        &[("src/lib.rs", ADULT), ("tests/own.rs", OWN_HARNESS)],
    );
    std::thread::scope(|scope| {
        for args in [
            &["--json"][..],
            &["--json", "--source-only"],
            // The program is selected, not its tests.
            &["--json", "--test", "own"],
        ] {
            let dir = &dir;
            scope.spawn(move || {
                let run = tmt_apart(dir, args);
                let report = json(&run);
                assert_eq!(run.status.code(), Some(0), "{report:#}\n{}", stderr(&run));
                assert_eq!(findings(&report), [""; 0], "{report:#}");
                assert!(report["mutants_killed"].as_u64().unwrap() > 0, "{report:#}");
                let named = report["analysis"]["custom_harnesses"].as_array().unwrap();
                assert_eq!(named.len(), 1, "{report:#}");
                assert!(named[0].as_str().unwrap().contains("own"), "{named:?}");
                let said = stderr(&run);
                assert!(
                    said.contains("has a harness of its own (`harness = false`)"),
                    "{said}"
                );
            });
        }
    });
}

/// What each start of a test program was given, one line for each: `mutant` or `other`,
/// then the arguments.
fn arguments_given(log: &Path) -> Vec<(bool, Vec<String>)> {
    fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| {
            let mut words = line.split('\t').map(str::to_string);
            (words.next().unwrap() == "mutant", words.collect())
        })
        .collect()
}

/// The start of a harness that writes down its arguments.
fn logging(log: &Path) -> String {
    format!(
        r#"
fn log(args: &[String]) {{
    use std::io::Write;
    let who = if std::env::var_os("TMT_MUTANT").is_some() {{ "mutant" }} else {{ "other" }};
    let line = std::iter::once(who.to_string()).chain(args.iter().cloned()).collect::<Vec<_>>();
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open({log:?}).unwrap();
    file.write_all((line.join("\t") + "\n").as_bytes()).unwrap();
}}
"#
    )
}

/// `idna` runs its 12,818 cases through `tester::test_main`, which takes the arguments of
/// libtest: a mutant is run against the tests that reach it, not against all of them.
#[test]
fn a_harness_that_takes_the_arguments_of_libtest_runs_only_the_tests_that_reach_a_mutant() {
    let harness = r#"
fn below() { assert!(!subject::is_adult(17)); }
fn edge() { assert!(subject::is_adult(18)); }
fn other() { assert_eq!(subject::twice(4), 8); }

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    log(&args);
    let names: Vec<&String> = args.iter().filter(|arg| !arg.starts_with("--") && *arg != "terse").collect();
    let exact = args.iter().any(|arg| arg == "--exact");
    let all: [(&str, fn()); 3] = [("below", below), ("edge", edge), ("other", other)];
    let mut failed = false;
    for (name, test) in all {
        let wanted = |arg: &&String| if exact { *arg == name } else { name.contains(arg.as_str()) };
        if !names.is_empty() && !names.iter().any(wanted) { continue; }
        if args.iter().any(|arg| arg == "--list") {
            if !args.iter().any(|arg| arg == "--ignored") { println!("{name}: test"); }
            continue;
        }
        // As libtest does: a test runs on a thread of its name.
        let run = std::thread::Builder::new().name(name.into()).spawn(test).unwrap().join();
        println!("test {name} ... {}", if run.is_ok() { "ok" } else { "FAILED" });
        failed |= run.is_err();
    }
    if failed { std::process::exit(101); }
}
"#;
    let source = format!("{ADULT}\npub fn twice(n: u32) -> u32 {{\n    n * 2\n}}\n");
    let log = fresh("like-libtest-log").join("arguments");
    let dir = package(
        "like-libtest",
        "[[test]]\nname = \"own\"\nharness = false\n",
        &[
            ("src/lib.rs", &source),
            ("tests/own.rs", &(logging(&log) + harness)),
        ],
    );
    let run = tmt(&dir, &["--json"]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(0), "{report:#}\n{}", stderr(&run));
    assert_eq!(findings(&report), [""; 0], "{report:#}");
    assert!(report["mutants_killed"].as_u64().unwrap() > 0, "{report:#}");
    // Not one that is run whole.
    assert!(
        report["analysis"]["custom_harnesses"].is_null(),
        "{report:#}"
    );
    let given = arguments_given(&log);
    let mutants: Vec<&Vec<String>> = given.iter().filter(|(m, _)| *m).map(|(_, a)| a).collect();
    assert!(!mutants.is_empty(), "{given:?}");
    for args in mutants {
        assert!(args[0].starts_with("--test-threads="), "{args:?}");
        assert_eq!(args[1], "--exact", "{args:?}");
        assert!(args.len() < 5, "all tests: {args:?}");
    }
}

/// `url_wpt` takes whatever it is given for a filter and has no list to give. It is asked
/// once, and otherwise started as `cargo test` starts it.
#[test]
fn a_harness_without_a_list_of_tests_is_asked_once_and_run_without_arguments() {
    let harness = r#"
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    log(&args);
    for (name, age, expected) in [("below", 17, false), ("edge", 18, true)] {
        if args.is_empty() || args.iter().any(|arg| arg == name) {
            assert_eq!(subject::is_adult(age), expected, "{name}");
        }
    }
    println!("all passed");
}
"#;
    let log = fresh("no-list-log").join("arguments");
    let dir = package(
        "no-list",
        "[[test]]\nname = \"own\"\nharness = false\n",
        &[
            ("src/lib.rs", ADULT),
            ("tests/own.rs", &(logging(&log) + harness)),
        ],
    );
    let run = tmt(&dir, &["--json"]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(0), "{report:#}\n{}", stderr(&run));
    assert_eq!(findings(&report), [""; 0], "{report:#}");
    assert!(report["mutants_killed"].as_u64().unwrap() > 0, "{report:#}");
    assert_eq!(
        report["analysis"]["custom_harnesses"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{report:#}"
    );
    let given = arguments_given(&log);
    let with_arguments: Vec<_> = given.iter().filter(|(_, args)| !args.is_empty()).collect();
    assert_eq!(
        with_arguments,
        [&(
            false,
            ["--list", "--format", "terse"].map(String::from).to_vec()
        )],
        "{given:?}"
    );
    assert!(given.iter().any(|(mutant, _)| *mutant), "{given:?}");
}

/// A harness that ignores its arguments and does not end is stopped, not waited for: the
/// baseline says what is wrong with it.
#[test]
fn a_harness_that_never_ends_is_left_to_the_limit_of_the_baseline() {
    let dir = package(
        "no-end",
        "[[test]]\nname = \"own\"\nharness = false\n",
        &[
            ("src/lib.rs", ADULT),
            (
                "tests/own.rs",
                "fn main() {\n    loop {\n        std::thread::sleep(std::time::Duration::from_secs(1));\n    }\n}\n",
            ),
        ],
    );
    let run = tmt(&dir, &["--json", "--baseline-timeout", "1"]);
    assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
    assert!(
        stderr(&run).contains("baseline timeout"),
        "{}",
        stderr(&run)
    );
}

/// Lists its tests as libtest does, whatever it is asked, and takes its first argument for
/// the name of the one to run: given `--exact`, it runs nothing and reports success. Also
/// where tests are selected, a list alone does not make it a libtest program.
#[test]
fn a_harness_that_only_lists_like_libtest_is_not_given_names_for_a_selection() {
    let harness = r#"
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--list") {
        if !args.iter().any(|arg| arg == "--ignored") { println!("below: test\nedge: test"); }
        return;
    }
    for (name, age, expected) in [("below", 17, false), ("edge", 18, true)] {
        if args.first().is_none_or(|wanted| wanted == name) {
            assert_eq!(subject::is_adult(age), expected, "{name}");
        }
    }
}
"#;
    let dir = package(
        "lists-only",
        "[[test]]\nname = \"own\"\nharness = false\n",
        &[("src/lib.rs", ADULT), ("tests/own.rs", harness)],
    );
    std::thread::scope(|scope| {
        for args in [
            &["--json", "--isolate-tests"][..],
            // Of another program: this one is run all the same.
            &["--json", "--exclude-test", "elsewhere"],
            &["--json", "--include-ignored"],
        ] {
            let dir = &dir;
            scope.spawn(move || {
                let run = tmt_apart(dir, args);
                let report = json(&run);
                assert_eq!(run.status.code(), Some(0), "{report:#}\n{}", stderr(&run));
                assert_eq!(findings(&report), [""; 0], "{args:?}: {report:#}");
                assert!(report["mutants_killed"].as_u64().unwrap() > 0, "{report:#}");
                let whole = report["analysis"]["custom_harnesses"].as_array().unwrap();
                assert_eq!(whole.len(), 1, "{args:?}: {report:#}");
            });
        }
        // It cannot run the one that is asked for.
        for args in [
            &["--json", "--include-test", "edge"],
            &["--json", "--test-filter", "edge"],
        ] {
            let dir = &dir;
            scope.spawn(move || {
                let run = tmt_apart(dir, args);
                assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
                assert!(stderr(&run).contains("it is not run"), "{}", stderr(&run));
            });
        }
    });
}

/// A harness can answer to one list and hang on the other: listing its tests has the limit
/// of the baseline, whether tests are selected or not.
#[test]
fn a_list_of_ignored_tests_that_never_ends_is_stopped() {
    let harness = r#"
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--ignored") {
        std::thread::sleep(std::time::Duration::from_secs(600));
    }
    let names: Vec<&String> = args.iter().filter(|arg| !arg.starts_with("--") && *arg != "terse").collect();
    for (name, age, expected) in [("below", 17, false), ("edge", 18, true)] {
        if !names.is_empty() && !names.iter().any(|wanted| *wanted == name) { continue; }
        if args.iter().any(|arg| arg == "--list") { println!("{name}: test"); continue; }
        assert_eq!(subject::is_adult(age), expected, "{name}");
    }
}
"#;
    let dir = package(
        "ignored-list-hangs",
        "[[test]]\nname = \"own\"\nharness = false\n",
        &[("src/lib.rs", ADULT), ("tests/own.rs", harness)],
    );
    std::thread::scope(|scope| {
        for args in [
            &["--json", "--baseline-timeout", "3"][..],
            &["--json", "--baseline-timeout", "3", "--isolate-tests"],
        ] {
            let dir = &dir;
            scope.spawn(move || {
                let run = tmt_apart(dir, args);
                let said = stderr(&run) + &String::from_utf8_lossy(&run.stdout);
                assert_eq!(run.status.code(), Some(1), "{said}");
                assert!(said.contains("did not end within 3s"), "{said}");
            });
        }
    });
}

/// One test waits for the other: it passes only where libtest runs both at once.
#[test]
fn a_libtest_program_beside_it_keeps_its_threads() {
    let together = r#"
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

static ARRIVED: AtomicUsize = AtomicUsize::new(0);

fn meet() {
    ARRIVED.fetch_add(1, SeqCst);
    let start = Instant::now();
    while ARRIVED.load(SeqCst) < 2 {
        assert!(start.elapsed() < Duration::from_secs(20), "alone");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn below() {
    meet();
    assert!(!subject::is_adult(17));
}

#[test]
fn edge() {
    meet();
    assert!(subject::is_adult(18));
}
"#;
    let dir = package(
        "own-harness-beside",
        "[[test]]\nname = \"own\"\nharness = false\n",
        &[
            ("src/lib.rs", ADULT),
            ("tests/own.rs", OWN_HARNESS),
            ("tests/together.rs", together),
        ],
    );
    // libtest would take one thread from the environment: what it is given on the command
    // line comes first.
    let run = tmt_with(&dir, &["--json"], &[("RUST_TEST_THREADS", "1")]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(0), "{report:#}\n{}", stderr(&run));
    assert_eq!(findings(&report), [""; 0], "{report:#}");
}

const TESTED: &str = r#"
#[test]
fn edge() {
    assert!(!subject::is_adult(17));
    assert!(subject::is_adult(18));
}
"#;

/// A workspace of the named members.
fn workspace(name: &str, members: &[&str]) -> PathBuf {
    let dir = fresh(name);
    fs::write(
        dir.join("Cargo.toml"),
        format!("[workspace]\nresolver = \"2\"\nmembers = {members:?}\n"),
    )
    .unwrap();
    for member in members {
        let manifest = |extra: &str| {
            format!(
                "[package]\nname = \"{member}\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n{extra}"
            )
        };
        let own = dir.join(member);
        let test = |body: &str| TESTED.replace("subject", &member.replace('-', "_")) + body;
        match *member {
            // Only an integration test, as `url_debug_tests`.
            "no-target" => write(
                &own,
                &[
                    ("Cargo.toml", &manifest("")),
                    ("tests/alone.rs", "#[test]\nfn alone() {}\n"),
                ],
            ),
            // Only documentation tests, as `percent-encoding`.
            "doc-only" => write(
                &own,
                &[
                    ("Cargo.toml", &manifest("[lib]\ntest = false\n")),
                    (
                        "src/lib.rs",
                        "/// ```\n/// assert!(doc_only::small(3));\n/// assert!(!doc_only::small(4));\n/// ```\npub fn small(n: u32) -> bool {\n    n < 4\n}\n",
                    ),
                ],
            ),
            "tested" => write(
                &own,
                &[
                    ("Cargo.toml", &manifest("")),
                    ("src/lib.rs", ADULT),
                    ("tests/t.rs", &test("")),
                ],
            ),
            "gap" => write(
                &own,
                &[
                    ("Cargo.toml", &manifest("")),
                    ("src/lib.rs", ADULT),
                    (
                        "tests/t.rs",
                        "#[test]\nfn far() {\n    assert!(gap::is_adult(40));\n}\n",
                    ),
                ],
            ),
            "failing" => write(
                &own,
                &[
                    ("Cargo.toml", &manifest("")),
                    ("src/lib.rs", ADULT),
                    (
                        "tests/t.rs",
                        &test("#[test]\nfn broken() {\n    panic!();\n}\n"),
                    ),
                ],
            ),
            "user" => write(
                &own,
                &[
                    (
                        "Cargo.toml",
                        &manifest("[dependencies]\ndoc-only = { path = \"../doc-only\" }\n"),
                    ),
                    (
                        "src/lib.rs",
                        "#[test]\nfn uses() {\n    assert!(doc_only::small(3));\n    assert!(!doc_only::small(4));\n}\n",
                    ),
                ],
            ),
            other => panic!("no such member: {other}"),
        }
    }
    dir
}

/// The skipped members a run names, as `package reason`, and the packages that failed.
fn left_out_and_failed(format: &str, run: &Output) -> (Vec<String>, Vec<String>) {
    let text = String::from_utf8_lossy(&run.stdout).into_owned();
    let name = |value: &Value| value["package"].as_str().unwrap().to_string();
    let mut left_out = vec![];
    let mut failed = vec![];
    match format {
        "json" => {
            let document = json(run);
            for member in document["skipped_members"].as_array().into_iter().flatten() {
                assert!(member["message"].as_str().is_some_and(|m| !m.is_empty()));
                left_out.push(format!(
                    "{} {}",
                    name(member),
                    member["reason"].as_str().unwrap()
                ));
            }
            failed.extend(document["errors"].as_array().unwrap().iter().map(name));
        }
        "jsonl" => {
            for line in text.lines() {
                let record: Value = serde_json::from_str(line).unwrap();
                if let Some(member) = record.get("skipped_member") {
                    assert!(member["message"].as_str().is_some_and(|m| !m.is_empty()));
                    left_out.push(format!(
                        "{} {}",
                        name(&record),
                        member["reason"].as_str().unwrap()
                    ));
                } else if record.get("error").is_some() {
                    failed.push(name(&record));
                }
            }
        }
        "sarif" => {
            for run in json(run)["runs"].as_array().unwrap() {
                let note = &run["invocations"][0]["toolExecutionNotifications"][0];
                let text = note["message"]["text"].as_str().unwrap_or_default();
                match note["level"].as_str() {
                    Some("note") => {
                        left_out.push(format!("{} {}", name(&run["properties"]), why(text)))
                    }
                    Some("error") => failed.push(name(&run["properties"])),
                    _ => {}
                }
            }
        }
        "markdown" => {
            let mut section = "";
            for line in text.lines() {
                if let Some(title) = line.strip_prefix("## ") {
                    section = title;
                }
                let Some((package, message)) = line
                    .strip_prefix("- `")
                    .and_then(|line| line.split_once("`: "))
                else {
                    continue;
                };
                match section {
                    "Skipped Packages" => left_out.push(format!("{package} {}", why(message))),
                    "Package Errors" => failed.push(package.to_string()),
                    _ => {}
                }
            }
        }
        // The text report has only the members analysed; the rest is on stderr.
        "text" => {
            for line in stderr(run).lines() {
                let Some((package, message)) = line
                    .strip_prefix("tmt: ")
                    .and_then(|line| line.split_once(": "))
                else {
                    continue;
                };
                if let Some(message) = message.strip_prefix("skipped: ") {
                    left_out.push(format!("{package} {}", why(message)));
                } else if ["no-target", "doc-only", "failing"].contains(&package) {
                    failed.push(package.to_string());
                }
            }
        }
        other => panic!("no such format: {other}"),
    }
    left_out.sort();
    failed.sort();
    failed.dedup();
    (left_out, failed)
}

fn why(message: &str) -> &'static str {
    if message.contains("no lib or bin target") {
        "no_lib_or_bin"
    } else if message.contains("no test binaries") {
        "no_test_binaries"
    } else {
        panic!("no reason in: {message}")
    }
}

#[test]
fn members_with_nothing_to_run_do_not_hide_what_the_others_found() {
    let rows: Vec<Vec<&str>> = include_str!("data/workspace_members.pict.tsv")
        .lines()
        .skip(1)
        .map(|row| row.trim_end().split('\t').collect())
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(row) = rows.get(index) else { break };
                    workspace_row(index, row);
                }
            });
        }
    });
}

fn workspace_row(index: usize, row: &[&str]) {
    let [format, others, left_out, selection] = row else {
        panic!("bad PICT row: {row:?}");
    };
    let mut members: Vec<&str> = match *others {
        "none" => vec![],
        "tested" => vec!["tested"],
        "gap" => vec!["gap", "tested"],
        "failing" => vec!["failing", "gap"],
        other => panic!("{other}"),
    };
    let without: &[(&str, &str)] = match *left_out {
        "none" => &[],
        "no_target" => &[("no-target", "no-target no_lib_or_bin")],
        "no_tests" => &[("doc-only", "doc-only no_test_binaries")],
        "both" => &[
            ("doc-only", "doc-only no_test_binaries"),
            ("no-target", "no-target no_lib_or_bin"),
        ],
        other => panic!("{other}"),
    };
    members.extend(without.iter().map(|(member, _)| *member));
    let dir = workspace(&format!("members-{index}"), &members);
    let mut args = vec!["--format", format];
    let whole = *selection == "workspace";
    if whole || members.len() == 1 {
        args.push("--workspace");
    } else {
        args.extend(members.iter().flat_map(|member| ["-p", member]));
    }
    let run = tmt(&dir, &args);
    let told = format!("{row:?}\n{}", stderr(&run));
    let (skipped, failed) = left_out_and_failed(format, &run);
    let mut wrong: Vec<&str> = members
        .iter()
        .copied()
        .filter(|m| *m == "failing")
        .collect();
    if whole {
        let expected: Vec<&str> = without.iter().map(|(_, skip)| *skip).collect();
        assert_eq!(skipped, expected, "{told}");
        for (member, _) in without {
            assert!(
                stderr(&run).contains(&format!("tmt: {member}: skipped: ")),
                "{told}"
            );
        }
    } else {
        assert_eq!(skipped, [""; 0], "{told}");
        wrong.extend(without.iter().map(|(member, _)| *member));
        wrong.sort();
    }
    assert_eq!(failed, wrong, "{told}");
    let nothing = *others == "none";
    let expected = if !wrong.is_empty() || nothing {
        1
    } else if *others == "gap" {
        2
    } else {
        0
    };
    assert_eq!(run.status.code(), Some(expected), "{told}");
    assert_eq!(
        stderr(&run).contains("every member of the workspace was skipped"),
        nothing && whole,
        "{told}"
    );
}

/// A member without any test is no reason to doubt the name of a test of another.
#[test]
fn a_test_named_for_one_member_does_not_fail_one_without_tests() {
    let dir = workspace("named-test", &["doc-only", "gap", "no-target"]);
    let run = tmt(&dir, &["--workspace", "--test", "t", "--json"]);
    assert_eq!(run.status.code(), Some(2), "{}", stderr(&run));
    assert_eq!(
        left_out_and_failed("json", &run),
        (
            vec![
                "doc-only no_test_binaries".to_string(),
                "no-target no_lib_or_bin".to_string()
            ],
            vec![]
        )
    );
    // In a package with tests it is a slip.
    let run = tmt(&dir, &["-p", "gap", "--test", "tt"]);
    assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
    assert!(
        stderr(&run).contains("`--test tt` matched no integration test"),
        "{}",
        stderr(&run)
    );
}

#[test]
fn a_package_without_test_binaries_is_told_what_would_run_tests() {
    let dir = workspace("no-tests-alone", &["doc-only", "user", "tested"]);
    let run = tmt(&dir, &["-p", "doc-only"]);
    let said = stderr(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    assert!(said.contains("`doc-only` has no test binaries"), "{said}");
    assert!(said.contains("pass `--doc`"), "{said}");
    assert!(said.contains("pass `--dependents`"), "{said}");
    assert!(said.contains("depend on it (user)"), "{said}");
    // Both ways do what the message says.
    for way in ["--doc", "--dependents"] {
        let run = tmt(&dir, &["-p", "doc-only", way]);
        assert_eq!(run.status.code(), Some(0), "{way}: {}", stderr(&run));
    }
}

#[test]
fn the_root_of_a_workspace_names_its_members() {
    let dir = workspace("root", &["tested", "gap"]);
    let run = tmt(&dir, &[]);
    let said = stderr(&run);
    assert_eq!(run.status.code(), Some(1), "{said}");
    for part in ["`--package <name>`", "`--workspace`", "gap", "tested"] {
        assert!(said.contains(part), "{part}: {said}");
    }
}

#[test]
fn a_misspelt_package_is_told_the_nearest_names() {
    let dir = workspace("misspelt", &["doc-only", "tested", "gap"]);
    for (args, hint) in [
        (&["-p", "doc_only"][..], "did you mean `doc-only`?"),
        (&["-p", "testde"], "did you mean `tested`?"),
        (&["-p", "tested@9.9.9"], "did you mean `tested@0.0.0`?"),
        (&["-p", "doc_only", "-p", "gap"], "did you mean `doc-only`?"),
        (
            &["-p", "gap", "--also-test", "Tested"],
            "did you mean `tested`?",
        ),
        (&["-p", "elsewhere"], "the packages of the workspace: "),
    ] {
        let run = tmt(&dir, args);
        let said = stderr(&run);
        assert_eq!(run.status.code(), Some(1), "{args:?}: {said}");
        assert!(said.contains(hint), "{args:?}: {said}");
    }
}

const NO_STD: &str = r#"#![no_std]
extern crate alloc;

use core::cmp::Ordering;

pub fn list(n: u8) -> alloc::vec::Vec<u8> {
    alloc::vec![n, 1]
}

pub fn boxed(n: u8) -> alloc::boxed::Box<u8> {
    alloc::boxed::Box::new(n)
}

pub fn cow(bytes: &[u8]) -> alloc::borrow::Cow<'_, [u8]> {
    alloc::borrow::Cow::Borrowed(bytes)
}

pub fn slice(bytes: &[u8]) -> &[u8] {
    &bytes[1..]
}

pub fn text(n: u8) -> alloc::string::String {
    alloc::format!("{n}!")
}

pub fn order(a: u8, b: u8) -> Ordering {
    b.cmp(&a)
}
"#;

const NO_STD_TESTS: &str = r#"
use subject::*;

#[test]
fn values() {
    assert_eq!(list(3), [3, 1]);
    assert_eq!(*boxed(7), 7);
    assert_eq!(&*cow(&[4, 5]), &[4, 5]);
    assert_eq!(slice(&[4, 5]), &[5]);
    assert_eq!(text(2), "2!");
}

#[test]
fn orders() {
    use std::cmp::Ordering::*;
    assert_eq!([order(1, 2), order(2, 2), order(2, 1)], [Greater, Equal, Less]);
}
"#;

#[test]
fn bodies_of_a_no_std_crate_are_replaced_by_values_that_compile() {
    let dir = package(
        "no-std",
        "",
        &[("src/lib.rs", NO_STD), ("tests/values.rs", NO_STD_TESTS)],
    );
    let listed = json(&tmt(&dir, &["--json", "--list"]));
    let bodies: Vec<&Value> = listed["mutants"].as_array().unwrap().iter().collect();
    let of_order: Vec<String> = bodies
        .iter()
        .map(|m| m.to_string())
        .filter(|m| m.contains("::core::cmp::Ordering::"))
        .collect();
    assert_eq!(of_order.len(), 3, "{listed:#}");
    std::thread::scope(|scope| {
        for args in [&["--json"][..], &["--json", "--source-only"]] {
            let dir = &dir;
            scope.spawn(move || {
                let run = tmt_apart(dir, args);
                let report = json(&run);
                assert_eq!(run.status.code(), Some(0), "{report:#}\n{}", stderr(&run));
                assert_eq!(findings(&report), [""; 0], "{report:#}");
                for count in [
                    "unviable_mutants",
                    "mutants_not_built",
                    "mutants_not_evaluated",
                ] {
                    assert_eq!(
                        report[count].as_u64().unwrap_or(0),
                        0,
                        "{count}: {report:#}"
                    );
                }
            });
        }
    });
}

const GUARDED: &str = r#"
#[derive(Clone, Copy)]
pub struct Version {
    pub major: u64,
    pub ratio: f64,
    pub label: Label,
}

/// Unequal to itself, and yet neither less nor greater.
#[derive(Clone, Copy, Debug)]
pub struct Label(pub u8);

impl PartialEq for Label {
    fn eq(&self, _: &Label) -> bool {
        false
    }
}

impl PartialOrd for Label {
    fn partial_cmp(&self, other: &Label) -> Option<std::cmp::Ordering> {
        self.0.partial_cmp(&other.0)
    }
}

pub fn newer(ver: &Version, cmp: &Version) -> bool {
    if ver.major != cmp.major {
        return ver.major > cmp.major; // fields
    }
    false
}

pub fn wider(ver: &Version, cmp: &Version) -> bool {
    if ver.ratio != cmp.ratio {
        return ver.ratio > cmp.ratio; // floats
    }
    false
}

pub fn beyond(limit: Option<u64>, n: u64) -> bool {
    if let Some(m) = limit {
        if n != m {
            return n > m; // bound by a pattern
        }
    }
    false
}

pub fn generic<T: PartialOrd>(ver: T, cmp: T) -> bool {
    if ver != cmp {
        return ver > cmp; // any type
    }
    false
}

pub fn labelled(ver: &Version, cmp: &Version) -> bool {
    if ver.label != cmp.label {
        return ver.label > cmp.label; // own order
    }
    false
}
"#;

#[test]
fn a_guard_rules_equal_fields_out_only_where_they_are_numbers() {
    let tests = r#"
use subject::*;

fn version(n: u8) -> Version {
    Version { major: n.into(), ratio: n.into(), label: Label(n) }
}

#[test]
fn both_ways_and_equal() {
    for (a, b, greater) in [(1, 2, false), (2, 1, true), (2, 2, false)] {
        if a != b {
            assert_eq!(labelled(&version(a), &version(b)), greater);
        }
        assert_eq!(generic(a, b), greater);
        assert_eq!(newer(&version(a), &version(b)), greater);
        assert_eq!(wider(&version(a), &version(b)), greater);
        assert_eq!(beyond(Some(b.into()), a.into()), greater);
    }
    assert!(!beyond(None, 1));
}
"#;
    let dir = package(
        "guard",
        "",
        &[("src/lib.rs", GUARDED), ("tests/orders.rs", tests)],
    );
    let run = tmt(&dir, &["--json"]);
    let report = json(&run);
    let line = |mark: &str| GUARDED.lines().position(|l| l.contains(mark)).unwrap() as u64 + 1;
    let at = |mark: &str| -> Vec<&Value> {
        let line = line(mark);
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["line"].as_u64() == Some(line))
            .collect()
    };
    let equal = |mark: &str, equal: &str| {
        at(mark)
            .iter()
            .any(|f| f["survivors"].to_string().contains(equal))
    };
    for (mark, shifted) in [
        ("// fields", "ver.major >= cmp.major"),
        ("// floats", "ver.ratio >= cmp.ratio"),
        ("// bound by a pattern", "n >= m"),
    ] {
        assert!(!equal(mark, shifted), "{mark}: {report:#}");
    }
    // The tests call it with numbers only; another type may order as labels do.
    assert!(equal("// any type", "ver >= cmp"), "{report:#}");
    // Equal labels get past the guard, and no test has any.
    assert!(
        equal("// own order", "ver.label >= cmp.label"),
        "{report:#}"
    );
}

#[test]
fn code_that_a_cfg_leaves_out_does_not_survive() {
    let source = r#"
pub fn limit(n: u32) -> bool {
    #[cfg(debug_assertions)]
    {
        n > 10
    }
    #[cfg(not(debug_assertions))]
    {
        n > 20 // left out
    }
}

#[cfg(all(unix, windows))]
pub fn nowhere(n: u32) -> bool {
    n > 30
}

#[cfg(unix)]
pub fn here(n: u32) -> bool {
    n > 40
}

#[cfg(windows)]
pub fn here(n: u32) -> bool {
    n > 40
}

// A `const fn` has no probe: its mutants are built from the source.
#[cfg(windows)]
pub const fn fixed(n: u32) -> bool {
    n > 50
}

#[cfg_attr(unix, cfg(windows))]
pub const fn by_attribute(n: u32) -> bool {
    n > 60
}
"#;
    let tests = "use subject::*;\n\n#[test]\nfn edges() {\n    assert!(!limit(10));\n    assert!(limit(11));\n    assert!(!here(40));\n    assert!(here(41));\n}\n";
    let run_with = |name: &str, manifest: &str, args: &[&str]| {
        let dir = package(
            name,
            manifest,
            &[("src/lib.rs", source), ("tests/t.rs", tests)],
        );
        let run = tmt(&dir, args);
        (json(&run), run)
    };
    std::thread::scope(|scope| {
        for (name, flag) in [
            ("cfg-source-only", "--source-only"),
            ("cfg-rebuild", "--rebuild"),
        ] {
            scope.spawn(move || {
                let (report, run) = run_with(name, "", &["--json", flag]);
                let told = format!("{name}: {report:#}\n{}", stderr(&run));
                assert_eq!(findings(&report), [""; 0], "{told}");
                assert!(report["mutants_killed"].as_u64().unwrap() > 0, "{told}");
                assert!(
                    report["mutants_not_evaluated"].as_u64().unwrap() > 0,
                    "{told}"
                );
                assert!(
                    told.contains("under a `cfg` that is off in this build"),
                    "{told}"
                );
            });
        }
        // Without debug assertions the other branch is the one that is built, and the
        // first is left out: the profile decides, not the attribute.
        scope.spawn(move || {
            let tests = tests
                .replace("limit(10)", "limit(20)")
                .replace("limit(11)", "limit(21)");
            let dir = package(
                "cfg-no-assertions",
                "[profile.dev]\ndebug-assertions = false\n",
                &[("src/lib.rs", source), ("tests/t.rs", &tests)],
            );
            let run = tmt(&dir, &["--json", "--source-only"]);
            let report = json(&run);
            assert_eq!(findings(&report), [""; 0], "{report:#}\n{}", stderr(&run));
            assert!(report["mutants_killed"].as_u64().unwrap() > 0, "{report:#}");
        });
    });
}

/// The compiler is told of a setting that `rustc --print cfg` does not show.
#[test]
fn code_under_a_target_setting_added_by_flags_is_built_and_can_survive() {
    let source =
        "#[cfg(target_os = \"tmt_extra\")]\npub fn limit(n: u32) -> bool {\n    n > 10\n}\n";
    let tests = "#[test]\nfn far() {\n    assert!(subject::limit(90));\n}\n";
    let dir = package(
        "cfg-flags",
        "",
        &[("src/lib.rs", source), ("tests/t.rs", tests)],
    );
    let flags = "-Aexplicit_builtin_cfgs_in_flags --cfg target_os=\"tmt_extra\"";
    let run = tmt_with(&dir, &["--json", "--source-only"], &[("RUSTFLAGS", flags)]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(2), "{report:#}\n{}", stderr(&run));
    assert_eq!(report["mutants_not_evaluated"], 0, "{report:#}");
}

/// Undoing the step makes the loop endless; the test itself takes no time.
#[test]
fn endless_loops_under_quick_tests_come_to_the_same_verdicts_side_by_side() {
    let source = r#"
pub fn count(to: u32) -> u32 {
    let mut n = 0;
    while n < to {
        n += 1;
    }
    n
}

pub fn halve(mut n: u32) -> u32 {
    let mut steps = 0;
    while n > 1 {
        n /= 2;
        steps += 1;
    }
    steps
}
"#;
    let tests = "#[test]\nfn counts() {\n    assert_eq!(subject::count(3), 3);\n    assert_eq!(subject::count(0), 0);\n}\n\n#[test]\nfn halves() {\n    assert_eq!(subject::halve(8), 3);\n    assert_eq!(subject::halve(1), 0);\n}\n";
    let run_with = |jobs: &str| {
        let dir = package(
            &format!("endless-{jobs}"),
            "",
            &[("src/lib.rs", source), ("tests/t.rs", tests)],
        );
        let run = tmt(&dir, &["--json", "-j", jobs]);
        let report = json(&run);
        let timed_out = report["mutants_timed_out"].as_u64().unwrap();
        assert!(timed_out > 0, "{report:#}");
        // Beside others no timeout is final before the mutant was run again.
        let rechecks = &report["timeout_rechecks"];
        if jobs == "1" {
            assert!(rechecks.is_null(), "{report:#}");
        } else {
            assert_eq!(rechecks["confirmed"], timed_out, "{report:#}");
        }
        assert_eq!(
            report["timeout_rechecks"]["unconfirmed"]
                .as_u64()
                .unwrap_or(0),
            0
        );
        let verdicts = (
            run.status.code(),
            findings(&report),
            report["mutants_killed"].clone(),
            report["mutants_timed_out"].clone(),
        );
        let seconds = report["timings"]["mutants_seconds"].as_f64().unwrap();
        (verdicts, seconds, stderr(&run))
    };
    let ((alone, one_by_one, _), (side_by_side, in_pairs, said)) = std::thread::scope(|scope| {
        let alone = scope.spawn(|| run_with("1"));
        let side_by_side = scope.spawn(|| run_with("4"));
        (alone.join().unwrap(), side_by_side.join().unwrap())
    });
    assert_eq!(alone, side_by_side);
    assert_eq!(alone.1, [""; 0]);
    // The timeouts are most of the time. On a machine that has no processor left for them,
    // they are confirmed one by one again.
    if said.contains("2 at a time") && !said.contains("run alone") {
        assert!(in_pairs < one_by_one, "{in_pairs} {one_by_one}\n{said}");
    }
}

/// The mutant that waits is slow, not endless: where the short limit stops it, the run by
/// itself lets it end. It passes, so it is a survivor.
#[test]
fn a_mutant_slower_than_the_first_limit_is_not_taken_for_killed() {
    let source = "pub fn delay() -> u64 {\n    0\n}\n\npub fn other() -> u64 {\n    0\n}\n";
    let tests = "#[test]\nfn waits() {\n    if subject::delay() + subject::other() == 1 {\n        std::thread::sleep(std::time::Duration::from_secs(2));\n    }\n}\n";
    let dir = package("slow", "", &[("src/lib.rs", source), ("tests/t.rs", tests)]);
    let run = tmt(&dir, &["--json", "-j", "2"]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(2), "{report:#}");
    assert_eq!(report["mutants_survived"], 2, "{report:#}");
    assert_eq!(report["mutants_timed_out"], 0, "{report:#}");
    // How many the first run stopped depends on the load: the short limit is for a
    // baseline measured below 0.2 s.
    let rechecks = &report["timeout_rechecks"];
    if !rechecks.is_null() {
        assert_eq!(rechecks["recovered"], rechecks["first_pass"], "{report:#}");
    }
}

/// Code under a `cfg` that is off has no mutant to run: `--source-only` ends as it does
/// for the rest of the code, like `--rebuild`.
#[test]
fn code_that_the_build_leaves_out_does_not_decide_how_a_source_only_run_ends() {
    let source = "pub fn limit() -> u32 {\n    7\n}\n\n#[cfg(debug_assertions)]\npub fn over(n: u32) -> bool {\n    n > limit()\n}\n\n#[cfg(not(debug_assertions))]\npub fn over(n: u32) -> bool {\n    n >= limit() + 1\n}\n";
    let exact = "#[test]\nfn edge() {\n    assert_eq!(subject::limit(), 7);\n    assert!(!subject::over(6));\n    assert!(!subject::over(7));\n    assert!(subject::over(8));\n}\n";
    let far = "#[test]\nfn far() {\n    assert_eq!(subject::limit(), 7);\n    assert!(!subject::over(0));\n    assert!(subject::over(90));\n}\n";
    std::thread::scope(|scope| {
        for (name, tests, lines, code, reason) in [
            ("cfg-exact", exact, "src/lib.rs", 0, "ok"),
            ("cfg-far", far, "src/lib.rs", 2, "gaps_found"),
            // Nothing else is there: nothing was run.
            (
                "cfg-only",
                exact,
                "src/lib.rs:11-13",
                3,
                "no_mutants_executed",
            ),
        ] {
            scope.spawn(move || {
                let dir = package(name, "", &[("src/lib.rs", source), ("tests/t.rs", tests)]);
                for mode in ["--source-only", "--rebuild"] {
                    let run = tmt(&dir, &["--json", mode, "--lines", lines]);
                    let (report, said) = (json(&run), stderr(&run));
                    if mode == "--source-only" || code != 3 {
                        assert_eq!(run.status.code(), Some(code), "{mode}\n{report:#}\n{said}");
                        assert_eq!(report["gate"]["reason"], reason, "{mode}\n{report:#}");
                    }
                    if mode == "--rebuild" {
                        continue;
                    }
                    // Still said, and still no complete evaluation.
                    let left_out = report["mutants_not_compiled"].as_u64().unwrap();
                    assert!(left_out > 0, "{report:#}");
                    assert_eq!(report["mutants_not_evaluated"], left_out, "{report:#}");
                    let evaluation = if code == 3 {
                        "no_mutants_executed"
                    } else {
                        "partial"
                    };
                    assert_eq!(report["evaluation"], evaluation, "{report:#}");
                    // The progress counts what is run, as the estimate before it.
                    let count = |before: &str, after: &str| -> Option<String> {
                        let line = said.lines().rfind(|line| line.starts_with(before))?;
                        Some(line[before.len()..].split_once(after)?.0.to_string())
                    };
                    let evaluated = count("tmt: evaluating ", " source mutant(s)");
                    let done = count("tmt: source mutants: ", " completed");
                    let expected = evaluated.as_ref().map(|n| format!("{n}/{n}"));
                    assert_eq!(done, expected, "{said}");
                    assert_eq!(evaluated.is_some(), code != 3, "{said}");
                }
            });
        }
    });
}
