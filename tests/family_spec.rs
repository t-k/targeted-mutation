//! What the TMT tools have in common, on the command line of this one: the shared
//! `tmt.toml`, exit codes and the gap gate, rule names, `--since REV` and
//! `--checkpoint FILE`.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{OutputWithinLimit, fixture_command, output_within};
use serde_json::Value;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Run {
    fn of(output: std::process::Output) -> Run {
        Run {
            code: output.status.code().expect("no signal ended the run"),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|err| panic!("not JSON ({err}):\n{}\n{}", self.stdout, self.stderr))
    }

    #[track_caller]
    fn exits(self, code: i32) -> Run {
        assert_eq!(self.code, code, "{}\n{}", self.stdout, self.stderr);
        self
    }
}

fn tmt(dir: &Path, args: &[&str]) -> Run {
    let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
    command.arg(dir).args(args);
    Run::of(command.output_within_limit().unwrap())
}

/// The names of the rules that `--list` proposes mutants of.
fn listed_rules(run: &Run) -> BTreeSet<String> {
    (run.json()["mutants"].as_array().unwrap().iter())
        .map(|mutant| mutant["rule"].as_str().unwrap().to_owned())
        .collect()
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const MANIFEST: &str = "[package]\nname = \"subject\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n[workspace]\n";

/// `adult` has a gap (no test at the boundary), `both` has none.
const SOURCE: &str = r#"pub fn adult(age: u32) -> bool {
    age >= 18
}

pub fn both(a: bool, b: bool) -> bool {
    a && b
}

#[cfg(test)]
mod tests {
    #[test]
    fn adult() {
        assert!(super::adult(30));
        assert!(!super::adult(10));
    }

    #[test]
    fn both() {
        for (a, b) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(super::both(a, b), [a, b] == [true, true]);
        }
    }
}
"#;

/// A repository of its own, so that no file of the repository around it is found.
fn package(name: &str, source: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("family-{name}"));
    let _ = fs::remove_dir_all(&dir);
    write(&dir.join("Cargo.toml"), MANIFEST);
    write(&dir.join(".gitignore"), "target/\nCargo.lock\n");
    write(&dir.join("src/lib.rs"), source);
    git(&dir, &["init", "-q"]);
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = common::git_command(dir)
        .args(args)
        .output_within_limit()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

#[test]
fn the_shared_file_is_read_for_rust_and_left_alone_for_the_others() {
    let dir = package("shared-config", SOURCE);
    let shared = "[rust]\nrule = [\"logical-operator\"]\n\n[go]\nprofile = \"any\"\n[go.packages.x]\nnot = \"ours\"\n\n[fstar]\nfuel = 2\n";
    for file in ["tmt.toml", ".config/tmt.toml", ".cargo/tmt.toml"] {
        write(&dir.join(file), shared);
        let run = tmt(&dir, &["--list", "--json"]).exits(0);
        assert_eq!(
            listed_rules(&run),
            BTreeSet::from(["logical-operator".to_owned()])
        );
        assert!(run.stderr.contains("using config file"), "{}", run.stderr);
        fs::remove_file(dir.join(file)).unwrap();
    }

    // The table of the package is laid over the one for all, and an option over both.
    write(
        &dir.join("tmt.toml"),
        "[rust]\nrule = [\"logical-operator\"]\n[rust.package.subject]\nrule = [\"condition-constant\"]\n",
    );
    let run = tmt(&dir, &["--list", "--json"]).exits(0);
    assert!(!listed_rules(&run).contains("logical-operator"));
    let run = tmt(&dir, &["--list", "--json", "--rule", "logical-operator"]).exits(0);
    assert_eq!(
        listed_rules(&run),
        BTreeSet::from(["logical-operator".to_owned()])
    );

    // A file for other languages only is a run with the defaults.
    write(&dir.join("tmt.toml"), "[python]\njobs = \"many\"\n");
    let with_file = listed_rules(&tmt(&dir, &["--list", "--json"]).exits(0));
    let without = listed_rules(&tmt(&dir, &["--list", "--json", "--no-config"]).exits(0));
    assert_eq!(with_file, without);

    // The layout for this tool alone still works.
    write(&dir.join("tmt.toml"), "rule = [\"logical-operator\"]\n");
    let run = tmt(&dir, &["--list", "--json"]).exits(0);
    assert_eq!(
        listed_rules(&run),
        BTreeSet::from(["logical-operator".to_owned()])
    );

    // Two files in one directory: none of them is silently the one that counts.
    write(&dir.join(".config/tmt.toml"), "[rust]\n");
    let run = tmt(&dir, &["--list", "--quiet"]).exits(1);
    assert!(
        run.stderr.contains("multiple tmt config files"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_wrong_file_is_an_error_also_when_quiet_and_no_obstacle_to_the_help() {
    let dir = package("wrong-config", SOURCE);
    let file = dir.join("tmt.toml");
    for (text, part) in [
        ("[rust]\njbos = 2\n", "unknown field `jbos`"),
        ("[rust.package.subject]\njbos = 2\n", "unknown field `jbos`"),
        ("[rust.pakcage.subject]\n", "unknown field `pakcage`"),
        ("[rust]\njobs = \"two\"\n", "invalid type"),
        ("[rust]\njobs = 0\n", "jobs"),
        ("[rust]\nrule = [\"nothing\"]\n", "unknown rule `nothing`"),
        ("[rust]\njobs = 1\njobs = 2\n", "duplicate key"),
        ("[rust]\n[go]\n[rust]\n", "duplicate key"),
        ("[rust]\n[go]\na = 1\na = 2\n", "duplicate key"),
        ("[rust]\n[go]\na = \n", "parsing TOML"),
        ("[java]\n", "unknown section `java`"),
        ("[rust]\n[java]\n", "unknown section `java`"),
        ("jobs = 2\n[go]\n", "outside of every section"),
        (
            "[rust.package.subjekt]\n",
            "`[rust.package.subjekt]` matches no package",
        ),
        // What is in the file does not reach the terminal as it is.
        ("[\"\\u001b[31mred\"]\n", "unknown section"),
    ] {
        write(&file, text);
        let run = tmt(&dir, &["--quiet", "--list"]).exits(1);
        assert!(run.stderr.contains(part), "{text:?}: {}", run.stderr);
        assert!(run.stdout.is_empty(), "{text:?}: {}", run.stdout);
        assert!(!run.stderr.contains('\u{1b}'), "{:?}", run.stderr);
    }

    for option in ["--help", "-h", "--version", "--list-rules"] {
        let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
        command.arg(option).current_dir(&dir);
        let run = Run::of(command.output_within_limit().unwrap()).exits(0);
        assert!(
            !run.stdout.is_empty() && run.stderr.is_empty(),
            "{option}: {}",
            run.stderr
        );
    }
    // Also with the name of the subcommand, a directory, and the file named by hand.
    let run = tmt(&dir, &["--list-rules", "--config", file.to_str().unwrap()]).exits(0);
    assert!(
        run.stdout
            .lines()
            .any(|line| line.starts_with("integer-threshold "))
    );
    tmt(&dir, &["--no-config", "--list", "--quiet"]).exits(0);
}

#[cfg(unix)]
#[test]
fn a_config_that_is_no_regular_file_is_refused_without_waiting() {
    let dir = package("config-kind", SOURCE);
    let file = dir.join("tmt.toml");
    let within = |args: &[&str]| {
        let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
        command.arg(&dir).args(args);
        Run::of(output_within(&mut command, Duration::from_secs(120)).unwrap())
    };
    let check = || {
        for args in [
            &["--list", "--quiet"][..],
            &["--list", "--config", file.to_str().unwrap()],
        ] {
            let run = within(args).exits(1);
            assert!(run.stderr.contains("not a regular file"), "{}", run.stderr);
        }
        within(&["--list-rules"]).exits(0);
    };
    let made = std::process::Command::new("mkfifo").arg(&file).status();
    assert!(made.unwrap().success());
    check();
    fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink("nowhere.toml", &file).unwrap();
    check();
}

#[test]
fn the_exit_code_says_whether_the_run_is_whole_before_whether_it_has_gaps() {
    let dir = package("exit-codes", SOURCE);
    let reason = |run: &Run| run.json()["gate"]["reason"].as_str().unwrap().to_owned();
    // 2, and 0 where gaps are no failure. The last of the two options counts.
    let run = tmt(&dir, &["--json"]).exits(2);
    assert_eq!(reason(&run), "gaps_found");
    assert_eq!(run.json()["gate"]["fail_on_gaps"], true);
    let run = tmt(&dir, &["--json", "--fail-on-gaps", "--no-fail-on-gaps"]).exits(0);
    assert_eq!(reason(&run), "gaps_not_gated");
    assert!(!run.json()["findings"].as_array().unwrap().is_empty());
    tmt(&dir, &["--no-fail-on-gaps", "--fail-on-gaps"]).exits(2);
    // The option counts more than the file.
    write(&dir.join("tmt.toml"), "[rust]\nfail_on_gaps = false\n");
    tmt(&dir, &[]).exits(0);
    tmt(&dir, &["--fail-on-gaps"]).exits(2);
    fs::remove_file(dir.join("tmt.toml")).unwrap();
    // 0: every mutant that was asked for is found out.
    let run = tmt(&dir, &["--json", "--rule", "logical-operator"]).exits(0);
    assert_eq!(reason(&run), "ok");

    // All gaps accepted, nothing left to run: a whole run.
    let only_gap = SOURCE.replace("a && b", "[a, b] == [true, true]");
    write(&dir.join("src/lib.rs"), &only_gap);
    let baseline = dir.join("target/baseline.json");
    let baseline = baseline.to_str().unwrap();
    let threshold = ["--rule", "integer-threshold", "--no-verify"];
    fs::create_dir_all(dir.join("target")).unwrap();
    tmt(
        &dir,
        &[&threshold[..], &["--write-baseline", baseline]].concat(),
    );
    let run = tmt(
        &dir,
        &[&threshold[..], &["--json", "--baseline", baseline]].concat(),
    )
    .exits(0);
    assert_eq!(reason(&run), "ok");
    assert_eq!(run.json()["mutants_run"], 0);
    tmt(&dir, &[&threshold[..], &["--no-fail-on-gaps"]].concat()).exits(0);

    // 3: no test reaches the code, which the gate for gaps has no say in.
    let untested = SOURCE.split("#[cfg(test)]").next().unwrap();
    write(
        &dir.join("src/lib.rs"),
        &format!("{untested}#[test]\nfn nothing() {{}}\n"),
    );
    let run = tmt(&dir, &["--json", "--no-fail-on-gaps"]).exits(3);
    assert_eq!(reason(&run), "no_mutants_executed");
    // 1: the tests fail before anything is changed, and the usage is wrong.
    write(
        &dir.join("src/lib.rs"),
        &SOURCE.replace("adult(30)", "adult(3)"),
    );
    tmt(&dir, &["--no-fail-on-gaps"]).exits(1);
    tmt(&dir, &["--no-such-option"]).exits(1);
}

/// A repository with a workspace of the packages in `members`, each a name and a source.
fn workspace(name: &str, members: &[(&str, &str)]) -> PathBuf {
    let dir = package(name, "");
    fs::remove_dir_all(dir.join("src")).unwrap();
    let names: Vec<&str> = members.iter().map(|(name, _)| *name).collect();
    write(
        &dir.join("Cargo.toml"),
        &format!("[workspace]\nmembers = {names:?}\nresolver = \"2\"\n"),
    );
    for (name, source) in members {
        write(
            &dir.join(name).join("Cargo.toml"),
            &MANIFEST
                .replace("subject", name)
                .replace("\n[workspace]\n", ""),
        );
        write(&dir.join(name).join("src/lib.rs"), source);
    }
    dir
}

/// No test of its member reaches the code.
const UNREACHED: &str =
    "pub fn adult(age: u32) -> bool {\n    age >= 18\n}\n\n#[test]\nfn nothing() {}\n";

#[test]
fn a_member_that_ran_nothing_counts_more_than_the_gaps_of_another() {
    let dir = workspace("workspace-codes", &[("gaps", SOURCE), ("idle", UNREACHED)]);
    tmt(&dir, &["-p", "gaps", "--quiet"]).exits(2);
    for format in ["text", "json", "jsonl"] {
        for gate in ["--fail-on-gaps", "--no-fail-on-gaps"] {
            tmt(&dir, &["--workspace", "--quiet", "--format", format, gate]).exits(3);
        }
    }
}

/// A setting of all members that only goes with those of each one is no error of the
/// workspace, and one that does not go with them is.
#[test]
fn the_rules_of_a_workspace_are_checked_with_the_settings_of_each_member() {
    let dir = workspace("workspace-rules", &[("a", SOURCE), ("b", SOURCE)]);
    let shared = "[rust]\nsource_only = true\nrule = [\"logical-operand\"]\n";
    let own = |of: &str| format!("[rust.package.{of}]\nsource_only = false\n");
    write(
        &dir.join("tmt.toml"),
        &(shared.to_owned() + &own("a") + &own("b")),
    );
    for scope in [&["-p", "a"][..], &["-p", "b"], &["--workspace"]] {
        tmt(&dir, &[scope, &["--list", "--quiet"]].concat()).exits(0);
    }
    write(&dir.join("tmt.toml"), &(shared.to_owned() + &own("a")));
    tmt(&dir, &["-p", "a", "--list", "--quiet"]).exits(0);
    for scope in [&["-p", "b"][..], &["--workspace"]] {
        let run = tmt(&dir, &[scope, &["--list", "--quiet"]].concat()).exits(1);
        assert!(
            run.stderr
                .contains("`logical-operand` cannot be combined with --source-only"),
            "{scope:?}: {}",
            run.stderr
        );
    }
}

#[test]
fn each_member_of_a_workspace_has_the_gate_of_its_own_table() {
    let dir = workspace("workspace-gates", &[("old", SOURCE), ("new", SOURCE)]);
    let gate = |of: &str| format!("[rust.package.{of}]\nfail_on_gaps = false\n");
    write(&dir.join("tmt.toml"), &gate("old"));
    tmt(&dir, &["--workspace", "--quiet"]).exits(2);
    tmt(&dir, &["-p", "old", "--quiet"]).exits(0);
    write(&dir.join("tmt.toml"), &(gate("old") + &gate("new")));
    for format in ["text", "json", "jsonl"] {
        tmt(&dir, &["--workspace", "--quiet", "--format", format]).exits(0);
    }
    tmt(&dir, &["--workspace", "--quiet", "--fail-on-gaps"]).exits(2);
}

/// The report is not written over a checkpoint that only one member keeps.
#[test]
fn a_report_over_the_checkpoint_of_one_member_is_refused() {
    let dir = workspace("member-checkpoint", &[("a", SOURCE), ("b", SOURCE)]);
    let kept = "[rust.package.a]\ncheckpoint = true\n";
    let work = dir.join("target/work");
    let own = dir.join("target/own");
    let default = dir.join("target/tmt-workspace");
    for path in [&work.join("a"), &own, &default.join("a")] {
        fs::create_dir_all(path).unwrap();
    }
    let run = |scope: &[&str], json: &Path, given: Option<&Path>| {
        let json = format!("--json-out={}", json.display());
        let work = given.map(|work| format!("--work-dir={}", work.display()));
        let mut args = [scope, &["--quiet", "--rule", "logical-operator", &json]].concat();
        args.extend(work.as_deref());
        tmt(&dir, &args)
    };
    let refused = |scope: &[&str], json: &Path, given: Option<&Path>| {
        let run = run(scope, json, given).exits(1);
        assert!(
            run.stderr.contains("keeps its checkpoint"),
            "{}: {}",
            json.display(),
            run.stderr
        );
        assert!(!json.exists(), "{}", json.display());
    };
    write(&dir.join("tmt.toml"), kept);
    for name in ["checkpoint.jsonl", "checkpoint.key"] {
        for scope in [&["--workspace"][..], &["-p", "a", "-p", "b"]] {
            refused(scope, &work.join("a").join(name), Some(&work));
            refused(scope, &default.join("a").join(name), None);
        }
    }
    // The setting for all, without a section for any.
    write(&dir.join("tmt.toml"), "[rust]\ncheckpoint = true\n");
    let shared = work.join("a/checkpoint.jsonl");
    refused(&["--workspace"], &shared, Some(&work));
    // A member with a work directory of its own keeps it there.
    write(
        &dir.join("tmt.toml"),
        &format!("{kept}work_dir = \"target/own\"\n"),
    );
    refused(&["--workspace"], &own.join("checkpoint.jsonl"), None);
    // Another file there is no obstacle, nor is the name where no member keeps one.
    run(&["--workspace"], &dir.join("target/report.json"), None).exits(0);
    write(&dir.join("tmt.toml"), &kept.replace("true", "false"));
    let free = work.join("checkpoint.jsonl");
    run(&["--workspace"], &free, Some(&work)).exits(0);
    assert!(free.exists());
}

/// A checkpoint is where the run keeps it: behind the link that a member's directory is,
/// and in a work directory that is not there yet.
#[cfg(unix)]
#[test]
fn an_output_over_the_checkpoint_a_link_leads_to_is_refused() {
    let dir = workspace("linked-checkpoint", &[("a", SOURCE), ("b", SOURCE)]);
    write(
        &dir.join("tmt.toml"),
        "[rust.package.a]\ncheckpoint = true\n",
    );
    let work = format!("--work-dir={}", dir.join("target/work").display());
    let default = dir.join("target/tmt-workspace");
    for (base, name, given) in [
        (dir.join("target/work"), "kept", Some(work.as_str())),
        (default, "kept-default", None),
    ] {
        let kept = dir.join(name);
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&kept).unwrap();
        std::os::unix::fs::symlink(&kept, base.join("a")).unwrap();
        for file in ["checkpoint.jsonl", "checkpoint.key"] {
            for (flag, may_exist) in [
                ("--json-out", true),
                ("--emit-todos", false),
                ("--write-baseline", true),
            ] {
                for there in [false, true] {
                    // `--emit-todos` never writes over a file.
                    if there && !may_exist {
                        continue;
                    }
                    let output = kept.join(file);
                    if there {
                        fs::write(&output, "kept").unwrap();
                    }
                    let output_flag = format!("{flag}={}", output.display());
                    let mut args = vec!["--workspace", "--quiet", &output_flag];
                    args.extend(given);
                    let run = tmt(&dir, &args).exits(1);
                    assert!(
                        run.stderr.contains("keeps its checkpoint"),
                        "{output_flag}: {}",
                        run.stderr
                    );
                    if there {
                        assert_eq!(fs::read_to_string(&output).unwrap(), "kept");
                        fs::remove_file(&output).unwrap();
                    }
                    assert!(!base.join("b").exists(), "refused before anything runs");
                }
            }
        }
    }
}

#[test]
fn an_output_over_the_checkpoint_of_a_new_work_directory_is_refused() {
    let dir = package("new-work", SOURCE);
    let work = dir.join("target/new/work");
    let refused = |work: &Path, output: &Path| {
        let run = tmt(
            &dir,
            &[
                "--quiet",
                "--checkpoint",
                &format!("--work-dir={}", work.display()),
                &format!("--write-baseline={}", output.display()),
            ],
        )
        .exits(1);
        assert!(
            run.stderr.contains("keeps its checkpoint"),
            "{}: {}",
            output.display(),
            run.stderr
        );
        assert!(!work.exists(), "refused before anything runs");
    };
    refused(&work, &work.join("checkpoint.jsonl"));
    refused(&work, &work.join("checkpoint.key"));
    refused(&work, &work.join("../work/checkpoint.jsonl"));
    refused(
        &dir.join("target/new/other/../work"),
        &work.join("checkpoint.jsonl"),
    );
}

/// With a file named for the checkpoint, nothing is kept in the work directory.
#[test]
fn a_named_checkpoint_leaves_the_name_in_the_work_directory_free() {
    let dir = package("named-checkpoint", SOURCE);
    let work = dir.join("target/work");
    fs::create_dir_all(&work).unwrap();
    let named = dir.join("target/results");
    let run = |output: &Path| {
        tmt(
            &dir,
            &[
                "--quiet",
                "--rule=logical-operator",
                &format!("--checkpoint={}", named.display()),
                &format!("--work-dir={}", work.display()),
                &format!("--json-out={}", output.display()),
            ],
        )
    };
    let free = work.join("checkpoint.jsonl");
    run(&free).exits(0);
    let report: Value = serde_json::from_str(&fs::read_to_string(&free).unwrap()).unwrap();
    assert!(report.is_object());
    for own in [&named, &dir.join("target/results.key")] {
        let before = fs::read(own).unwrap();
        let refused = run(own).exits(1);
        assert!(
            refused.stderr.contains("name the same file"),
            "{}",
            refused.stderr
        );
        assert_eq!(fs::read(own).unwrap(), before);
    }
}

#[test]
fn rules_choose_the_mutants_by_their_public_names() {
    let dir = package("rules", SOURCE);
    let list = |args: &[&str]| tmt(&dir, &[&["--list", "--json"], args].concat());
    let all = listed_rules(&list(&[]).exits(0));
    let names = tmt(&dir, &["--list-rules"]).exits(0).stdout;
    let names: BTreeSet<String> = (names.lines())
        .map(|line| line.split_whitespace().next().unwrap().to_owned())
        .collect();
    assert!(all.len() > 3 && all.is_subset(&names), "{all:?} {names:?}");

    // Several, and the older form of a name, which is not printed.
    let run = list(&[
        "--rule",
        "logical-operator/v1",
        "--rule",
        "integer-threshold",
    ])
    .exits(0);
    let report = run.json();
    assert_eq!(
        report["analysis"]["rules"],
        serde_json::json!(["integer-threshold", "logical-operator"])
    );
    assert!(!run.stdout.contains("/v1"));
    for mutant in report["mutants"].as_array().unwrap() {
        let line = mutant["edits"][0]["line"].as_u64().unwrap();
        assert!([2, 6].contains(&line), "{mutant}");
    }
    let without = listed_rules(&list(&["--exclude-rule", "logical-operator"]).exits(0));
    assert_eq!(
        without,
        all.iter()
            .filter(|rule| *rule != "logical-operator")
            .cloned()
            .collect()
    );

    for (args, part) in [
        (
            &["--rule", "no-such-rule"][..],
            "unknown rule `no-such-rule`",
        ),
        (&["--exclude-rule", ""], "must not be empty"),
        (
            &["--rule", "match-arm", "--exclude-rule", "match-arm"],
            "leave no rule",
        ),
        (&["--rule", "pr-revert"], "--since"),
    ] {
        let run = list(args).exits(1);
        assert!(run.stderr.contains(part), "{args:?}: {}", run.stderr);
        assert!(run.stdout.is_empty(), "{args:?}: {}", run.stdout);
    }

    // The gap behind another name than the one asked for is not reported, and the one
    // that was asked for is.
    let codes = |args: &[&str]| -> Vec<String> {
        (tmt(&dir, &[&["--json"], args].concat()).json()["findings"]
            .as_array()
            .unwrap()
            .iter())
        .map(|finding| finding["code"].as_str().unwrap().to_owned())
        .collect()
    };
    assert_eq!(codes(&["--rule", "integer-threshold"]), ["age >= 18"]);
    assert_eq!(codes(&["--exclude-rule", "integer-threshold"]), [""; 0]);
    // Nothing to mutate is laid to the choice, not to the package.
    let none = tmt(&dir, &["--list", "--rule", "byte-order"]).exits(0);
    assert!(
        (none.stdout).contains("matched the active scope: --rule byte-order"),
        "{}",
        none.stdout
    );
}

#[test]
fn since_compares_with_the_merge_base_and_takes_no_option_for_a_revision() {
    let dir = package("since", SOURCE);
    commit_all(&dir, "base");
    git(&dir, &["branch", "upstream"]);
    write(&dir.join("src/lib.rs"), &SOURCE.replace("a && b", "b && a"));
    commit_all(&dir, "mine");
    // Meanwhile the other branch changes `adult`: no change of this one.
    git(&dir, &["checkout", "-q", "upstream"]);
    write(
        &dir.join("src/lib.rs"),
        &SOURCE.replace("age >= 18", "18 <= age"),
    );
    commit_all(&dir, "theirs");
    git(&dir, &["checkout", "-q", "-"]);

    let run = tmt(&dir, &["--since", "upstream", "--list", "--json"]).exits(0);
    let lines: BTreeSet<u64> = (run.json()["mutants"].as_array().unwrap().iter())
        .map(|mutant| mutant["edits"][0]["line"].as_u64().unwrap())
        .collect();
    assert!(
        lines.contains(&6) && lines.iter().all(|line| (5..=7).contains(line)),
        "{lines:?}"
    );

    for refused in [
        "--output=out",
        "-",
        "--upload-pack=touch out",
        "upstream..HEAD",
    ] {
        let since = format!("--since={refused}");
        let run = tmt(&dir, &[&since, "--list", "--quiet"]).exits(1);
        assert!(
            run.stderr.contains("does not name one commit"),
            "{refused}: {}",
            run.stderr
        );
    }
    assert!(!dir.join("out").exists());
    // An option of this tool behind `--since` is not the revision either.
    tmt(&dir, &["--since", "--list"]).exits(1);

    let orphan = git(&dir, &["commit-tree", "-m", "orphan", "HEAD^{tree}"]);
    let run = tmt(&dir, &["--since", &orphan, "--list", "--quiet"]).exits(1);
    assert!(run.stderr.contains("no merge base"), "{}", run.stderr);
}

#[test]
fn a_named_checkpoint_keeps_the_results_for_the_next_run() {
    let dir = package("checkpoint", SOURCE);
    // Beside the sources: it is no part of the program, so it changes no result.
    let file = dir.join("results.jsonl");
    let equals = format!("--checkpoint={}", file.display());
    let reused = |run: &Run| run.json()["checkpoint_reused"].as_u64().unwrap_or(0);

    let first = tmt(&dir, &["--json", &equals]).exits(2);
    assert_eq!(reused(&first), 0);
    let kept = fs::read_to_string(&file).unwrap();
    assert!(kept.lines().count() > 2, "{kept}");
    assert!(!kept.contains(env!("CARGO_TARGET_TMPDIR")), "{kept}");

    let second = tmt(&dir, &["--json", "--checkpoint", file.to_str().unwrap()]).exits(2);
    assert_eq!(
        reused(&second),
        second.json()["mutants_run"].as_u64().unwrap()
    );
    assert_eq!(second.json()["findings"], first.json()["findings"]);
    // Other mutants, other results.
    let filter = ["--json", "--rule", "logical-operator", &equals];
    assert_eq!(reused(&tmt(&dir, &filter).exits(0)), 0);

    // Without a value it is the file in the work directory, which this one is not.
    let before = fs::read(&file).unwrap();
    let own = tmt(&dir, &["--json", "--checkpoint"]).exits(2);
    assert_eq!(reused(&own), 0);
    assert!(reused(&tmt(&dir, &["--checkpoint", "--json"]).exits(2)) > 0);
    assert_eq!(fs::read(&file).unwrap(), before);
}

#[test]
fn a_checkpoint_that_is_no_regular_file_is_refused_before_anything_is_built() {
    let dir = package("checkpoint-kind", SOURCE);
    let work = dir.join("target/work");
    let check = |file: &Path, part: &str| {
        let option = format!("--checkpoint={}", file.display());
        let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
        command
            .arg(&dir)
            .args([&option, "--quiet", "--work-dir"])
            .arg(&work);
        let run = Run::of(output_within(&mut command, Duration::from_secs(120)).unwrap()).exits(1);
        assert!(
            run.stderr.contains(part),
            "{}: {}",
            file.display(),
            run.stderr
        );
        assert!(!work.exists(), "{} was not refused early", file.display());
    };
    check(&dir, "is a directory");
    check(&dir.join("missing/file"), "is not a directory");
    check(Path::new(""), "");
    let notes = dir.join("notes.txt");
    write(&notes, "remember the milk\n");
    #[cfg(unix)]
    {
        let fifo = dir.join("fifo");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        assert!(made.unwrap().success());
        check(&fifo, "must be a regular file");
        for (link, target) in [("dangling", "nowhere"), ("link", "notes.txt")] {
            std::os::unix::fs::symlink(target, dir.join(link)).unwrap();
            check(&dir.join(link), link);
        }
        assert!(!dir.join("nowhere").exists());
    }
    // A file of another kind is not written over.
    let option = format!("--checkpoint={}", notes.display());
    tmt(&dir, &[&option, "--quiet"]).exits(1);
    assert_eq!(fs::read_to_string(&notes).unwrap(), "remember the milk\n");
}

/// What a chosen rule would have shown is not passed over because the rule that
/// hides it was left out.
#[test]
fn a_rule_chosen_alone_reports_what_the_tests_do_not_tell_apart() {
    let one_sided = r#"pub fn child(age: u32) -> bool {
    age < 18
}

pub fn both(a: bool, b: bool) -> bool {
    a && b
}

#[cfg(test)]
mod tests {
    #[test]
    fn one_side() {
        assert!(!super::child(30));
        assert!(super::both(true, true));
    }
}
"#;
    let dir = package("one-sided", one_sided);
    for (rule, line) in [("comparison-operator", 2), ("logical-operator", 6)] {
        let run = tmt(&dir, &["--json", "--rule", rule]).exits(2);
        let report = run.json();
        let findings = report["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{rule}: {findings:#?}");
        assert_eq!(findings[0]["line"], line, "{rule}: {findings:#?}");
        assert_eq!(report["gate"]["reason"], "gaps_found", "{rule}");
    }
}

/// A rule that a kind of run has no mutants of is an error, not a run without gaps.
#[test]
fn a_rule_without_mutants_in_this_kind_of_run_is_refused() {
    let dir = package("probe-rules", SOURCE);
    let run = tmt(
        &dir,
        &["--source-only", "--rule", "logical-operand", "--quiet"],
    )
    .exits(1);
    assert!(
        run.stderr
            .contains("`logical-operand` cannot be combined with --source-only"),
        "{}",
        run.stderr
    );
    let run = tmt(&dir, &["--quiet", "--rule", "pr-revert"]).exits(1);
    assert!(run.stderr.contains("needs --since"), "{}", run.stderr);
}

/// A place where a chosen rule changes nothing in this kind of run is no site of it: there
/// is nothing to look at, which is not the same as having looked at nothing.
#[test]
fn a_built_run_counts_the_sites_that_have_a_mutant_of_the_rule() {
    let args = ["--source-only", "--rule", "condition-constant", "--json"];
    let dir = package("built-sites", SOURCE);
    let run = tmt(&dir, &args).exits(0);
    let report = run.json();
    assert_eq!(report["sites"], 0, "{report:#}");
    assert_eq!(report["evaluation"], "no_sites", "{report:#}");
    assert_eq!(report["gate"]["reason"], "ok", "{report:#}");
    let list = tmt(&dir, &[&args[..], &["--list"]].concat()).exits(0);
    assert!(listed_rules(&list).is_empty(), "{}", list.stdout);

    let guarded = "pub fn kind(n: u32) -> u32 {\n    match n {\n        n if n > 9 => 1,\n        _ => 0,\n    }\n}\n\n#[test]\nfn kinds() {\n    assert_eq!((kind(10), kind(9)), (1, 0));\n}\n";
    write(&dir.join("src/lib.rs"), guarded);
    let report = tmt(&dir, &args).exits(0).json();
    assert_eq!(report["sites"], 1, "{report:#}");
    assert_eq!(report["mutants_run"], 1, "{report:#}");
}

/// An integer has no float to move: nothing to look at is no evaluation that is missing.
#[test]
fn an_integer_is_no_site_of_the_rule_for_float_literals() {
    let source = "pub fn adult(age: u32) -> bool {\n    age >= 18\n}\n\n#[test]\nfn adults() {\n    assert_eq!((adult(18), adult(17)), (true, false));\n}\n";
    let dir = package("integer-only", source);
    let report = (tmt(&dir, &["--rule", "float-literal", "--json"]).exits(0)).json();
    assert_eq!(report["sites"], 0, "{report:#}");
    assert_eq!(report["evaluation"], "no_sites", "{report:#}");
    assert_eq!(report["gate"]["reason"], "ok", "{report:#}");
}

type Move<'a> = (&'a str, &'a str, &'a str, bool, &'a [&'a str]);

/// The mutants of a float literal that are reported, run and kept in the checkpoint are
/// the same ones.
fn the_named_moves_are_those_that_are_run(name: &str, cases: &[Move<'_>]) {
    let source = |ty: &str, condition: &str, value: &str, expected: bool| {
        format!(
            "pub fn check(x: {ty}) -> bool {{\n    {condition}\n}}\n\n#[test]\nfn checks() {{\n    assert_eq!(check({value}), {expected});\n}}\n"
        )
    };
    let dir = package(name, "");
    let kept = dir.join("target/kept");
    fs::create_dir_all(dir.join("target")).unwrap();
    for &(ty, condition, value, outcome, expected) in cases {
        write(
            &dir.join("src/lib.rs"),
            &source(ty, condition, value, outcome),
        );
        let option = format!("--checkpoint={}", kept.display());
        let run = tmt(&dir, &["--json", "--rule", "float-literal", &option]).exits(2);
        let report = run.json();
        let findings = report["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{report:#}");
        let named = findings[0]["survivors"].as_array().unwrap();
        assert_eq!(named, expected, "{report:#}");
        assert_eq!(findings[0]["survivor_count"], expected.len(), "{report:#}");
        assert_eq!(report["mutants_run"], expected.len(), "{report:#}");
        assert_eq!(report["mutants_survived"], expected.len(), "{report:#}");
        let last = fs::read_to_string(&kept).unwrap();
        let last = last.rsplit("\"campaign_started\"").next().unwrap();
        assert_eq!(
            last.matches("\"event\":\"outcome\"").count(),
            expected.len(),
            "{last}"
        );
    }
}

#[test]
fn the_moves_of_a_float_literal_that_are_named_are_those_that_are_run() {
    the_named_moves_are_those_that_are_run(
        "float-moves",
        &[
            ("f64", "x < 0.0", "0.0", false, &["`x < -1.0`"][..]),
            ("f64", "x >= 0.0", "0.0", true, &["`x >= -1.0`"]),
            ("f64", "x < 1.0", "0.5", true, &["`x < 2.0`", "`x < 0.75`"]),
            (
                "f32",
                "x < 1.0_f32",
                "0.5",
                true,
                &["`x < 2.0`", "`x < 0.75`"],
            ),
            // The steps that are large enough to move it must not leave the type.
            ("f32", "x < 1e38_f32", "1e38", false, &["`x < 9.999998e37`"]),
            (
                "f32",
                "x > 1e38_f32",
                "1e38",
                false,
                &["`x > 1.0000002e38`"],
            ),
            (
                "f32",
                "-1e38_f32 < x",
                "-1e38",
                false,
                &["`-9.999998e37 < x`"],
            ),
        ],
    );
}

#[test]
fn a_float_literal_without_a_suffix_moves_in_the_type_it_is_inferred_to_have() {
    the_named_moves_are_those_that_are_run(
        "float-inferred",
        &[
            // Without a suffix the literal has the type of what it is compared with: the
            // neighbours of `1e8` and `1e38` in `f64` are the same `f32`.
            ("f32", "x < 100000000.0", "1e8", false, &["`x < -1e30`"]),
            ("f32", "x > -100000000.0", "-1e8", false, &["`x > 1e30`"]),
            ("f32", "x < 1e38", "1e38", false, &["`x < 9.999998e37`"]),
            ("f32", "-1e38 < x", "-1e38", false, &["`-9.999998e37 < x`"]),
            ("&f32", "*x < 1e38", "&1e38", false, &["`*x < 9.999998e37`"]),
            ("f64", "x < 1e8", "1e8", false, &["`x < 99999999.0`"]),
        ],
    );
}

#[test]
fn a_float_literal_in_parentheses_is_one() {
    the_named_moves_are_those_that_are_run(
        "float-parentheses",
        &[
            ("f64", "x < (1.0)", "1.0", false, &["`x < 0.0`"]),
            ("f32", "x < (-0.5_f32)", "-0.5", false, &["`x < -1.5`"]),
            ("f32", "(- 0.5) > x", "-0.5", false, &["`-1.5 > x`"]),
        ],
    );
}

/// One file for all members: each finds its own results again, and is told what changed
/// since its own last run and not since another member's.
#[test]
fn members_that_share_a_checkpoint_are_told_apart() {
    let members = [("one", SOURCE), ("two", SOURCE), ("three", SOURCE)];
    let dir = workspace("shared-checkpoint", &members);
    let option = format!("--checkpoint={}", dir.join("results").display());
    let run = |exit: i32| {
        let args = ["--workspace", "--json", "--rule", "logical-operator"];
        tmt(&dir, &[&args[..], &[&option]].concat()).exits(exit)
    };
    let reused = |run: &Run| -> Vec<u64> {
        (run.json()["packages"].as_array().unwrap().iter())
            .map(|report| report["checkpoint_reused"].as_u64().unwrap_or(0))
            .collect()
    };
    assert_eq!(reused(&run(0)), [0, 0, 0]);
    for _ in 0..2 {
        let again = run(0);
        assert_eq!(reused(&again), [1, 1, 1], "{}", again.stderr);
        assert!(!again.stderr.contains("not reused"), "{}", again.stderr);
    }
    write(&dir.join("two/src/lib.rs"), &SOURCE.replace("18", "21"));
    let changed = run(0);
    assert!(
        changed.stderr.contains("changed: the sources"),
        "{}",
        changed.stderr
    );
    assert!(
        !changed.stderr.contains("earlier version"),
        "{}",
        changed.stderr
    );
}

#[test]
fn a_run_that_puts_changes_back_is_a_run_of_the_whole() {
    let dir = package("pr-revert", SOURCE);
    commit_all(&dir, "base");
    let rule = ["--rule", "pr-revert", "--since", "HEAD", "--source-only"];
    for more in [&["--list"][..], &["--shard", "1/2"]] {
        let run = tmt(&dir, &[&rule[..], more].concat()).exits(1);
        assert!(
            run.stderr
                .contains("cannot be combined with --shard or --list"),
            "{}",
            run.stderr
        );
    }
}

/// The work directory's files, and those beside a checkpoint that are not its own, are
/// not written over or deleted.
#[test]
fn a_checkpoint_leaves_the_files_of_others_alone() {
    let dir = package("checkpoint-others", SOURCE);
    let work = dir.join("target/work");
    let run = |file: &Path| {
        let option = format!("--checkpoint={}", file.display());
        let work = work.to_str().unwrap();
        tmt(
            &dir,
            &[
                &option,
                "--quiet",
                "--work-dir",
                work,
                "--rule",
                "logical-operator",
            ],
        )
    };
    fs::create_dir_all(&work).unwrap();
    for name in [".tmt-work-dir", "report.jsonl"] {
        let refused = run(&work.join(name)).exits(1);
        assert!(
            refused.stderr.contains("is inside the work directory"),
            "{}",
            refused.stderr
        );
        assert!(!work.join(name).exists(), "{name}");
    }

    // The key of a checkpoint lies beside it: a file there that is no key is in the way.
    let file = dir.join("results");
    let key = dir.join("results.key");
    write(&key, "the key to the shed is under the mat\n");
    let refused = run(&file).exits(1);
    assert!(refused.stderr.contains("results.key"), "{}", refused.stderr);
    assert!(!file.exists());
    assert_eq!(
        fs::read_to_string(&key).unwrap(),
        "the key to the shed is under the mat\n"
    );
    fs::remove_file(&key).unwrap();

    let stranger = dir.join(".results.tmt-compacting-1-2");
    write(&stranger, "not a checkpoint\n");
    run(&file).exits(0);
    assert_eq!(fs::read_to_string(&stranger).unwrap(), "not a checkpoint\n");
    // The one in the work directory may be named as well.
    run(&work.join("checkpoint.jsonl")).exits(0);
}

#[test]
fn a_config_file_named_in_its_directory_has_the_paths_of_the_one_above() {
    let dir = package("named-config", SOURCE);
    let config = dir.join(".config/tmt.toml");
    write(&config, "[rust]\nbaseline = \"known.json\"\n");
    let option = format!("--config={}", config.display());
    let known = dir.join("known.json");
    tmt(
        &dir,
        &[
            "--no-config",
            "--quiet",
            "--write-baseline",
            known.to_str().unwrap(),
        ],
    )
    .exits(2);
    // The gaps are accepted only where the file is found.
    tmt(&dir, &[&option, "--quiet"]).exits(0);
}
