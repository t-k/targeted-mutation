//! `--since REV` never passes over a change in silence: whatever git is configured or told
//! by the environment, a changed file is analysed, known to be of the tests only, or named
//! as not evaluated (formal/pict/since_changes.pict, formal/tla/SinceDiff.tla).

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn tmt_with(dir: &Path, args: &[&str], env: &[(&str, &Path)]) -> Run {
    let mut command = fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"));
    command.arg(dir).args(args);
    for (name, value) in env {
        command.env(name, value);
    }
    let output = command.output_within_limit().unwrap();
    Run {
        code: output.status.code().unwrap(),
        stdout: String::from_utf8(output.stdout).unwrap(),
        stderr: String::from_utf8(output.stderr).unwrap(),
    }
}

fn tmt(dir: &Path, args: &[&str]) -> Run {
    tmt_with(dir, args, &[])
}

fn report(run: &Run) -> Value {
    serde_json::from_str(&run.stdout)
        .unwrap_or_else(|err| panic!("not JSON ({err}):\n{}\n{}", run.stdout, run.stderr))
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = common::git_command(dir)
        .args(args)
        .output_within_limit()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn repository(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

fn package(dir: &Path, name: &str, lib_rs: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n*.secret\n").unwrap();
    fs::write(dir.join("src/lib.rs"), lib_rs).unwrap();
}

/// A git submodule of `repo` at `path`, from a repository of its own beside it that has
/// `files` committed.
fn add_submodule(repo: &Path, origin: &Path, path: &str, files: &[(&str, &str)]) {
    repository(origin);
    for (name, text) in files {
        fs::write(origin.join(name), text).unwrap();
    }
    commit_all(origin, "submodule base");
    git(
        repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            origin.to_str().unwrap(),
            path,
        ],
    );
}

const UNCHANGED: &str = "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\npub fn other(n: u32) -> bool {\n    n > 7\n}\n";
/// Line 2 changed.
const CHANGED: &str = "pub fn limit(n: u32) -> bool {\n    n > 4\n}\n\npub fn other(n: u32) -> bool {\n    n > 7\n}\n";
/// Line 6 changed: the file a copy is made of.
const ORIGIN_CHANGED: &str = "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\npub fn other(n: u32) -> bool {\n    n > 8\n}\n";

/// The lines of `file` that `--list` proposes mutants on, and the files it names as changes
/// that were not evaluated.
fn listed(report: &Value, file: &str) -> (BTreeSet<u64>, Vec<String>) {
    let lines = report["mutants"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|mutant| mutant["edits"].as_array().unwrap())
        .filter(|edit| edit["file"] == file)
        .map(|edit| edit["line"].as_u64().unwrap())
        .collect();
    let not_evaluated = report["skipped"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|entry| entry["reason"] == "change_not_evaluated")
                .map(|entry| entry["file"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default();
    (lines, not_evaluated)
}

#[test]
fn a_changed_file_is_listed_known_as_tests_or_named_whatever_git_is_told() {
    let table = include_str!("data/since_changes.pict.tsv");
    let root = scratch("since-changes-table");
    let mut rows = 0;
    for (index, row) in table.lines().skip(1).enumerate() {
        let fields: Vec<&str> = row.split('\t').collect();
        let [location, kind, change, git_env, diff_config] = fields.as_slice() else {
            panic!("invalid PICT row: {row}");
        };
        let case = root.join(format!("case-{index}"));
        let repo = case.join("repo");
        let in_submodule = *location == "submodule";
        let attr = if *kind == "test_only" {
            "#[cfg(test)]\n"
        } else {
            ""
        };
        let declaration = match *location {
            "plain" => format!("{attr}mod changed;\n"),
            "macro_cfg_if" => format!(
                "cfg_if::cfg_if! {{ if #[cfg({})] {{ mod changed; }} else {{ mod fallback; }} }}\n",
                if *kind == "test_only" { "test" } else { "unix" }
            ),
            "macro_items" => format!("items! {{ {attr}pub mod changed; }}\n"),
            "macro_rules_expansion" => {
                "macro_rules! declare { () => { mod changed; }; }\ndeclare!();\n".to_string()
            }
            "include" => format!("{attr}include!(\"changed.rs\");\n"),
            "include_manifest_dir" => format!(
                "{attr}include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/changed.rs\"));\n"
            ),
            "submodule" => format!("{attr}#[path = \"sub/changed.rs\"]\nmod changed;\n"),
            "unreferenced" => String::new(),
            _ => panic!("{row}"),
        };
        let origin = if in_submodule {
            "#[path = \"sub/origin.rs\"]\nmod origin;\n"
        } else {
            "mod origin;\n"
        };
        repository(&repo);
        package(
            &repo,
            "since-table",
            &format!("{declaration}{origin}pub fn top() -> bool {{ true }}\n"),
        );
        // The directory the changed file is in, and the repository that has it.
        let (source_dir, owner, file) = if in_submodule {
            (
                repo.join("src/sub"),
                repo.join("src/sub"),
                "src/sub/changed.rs",
            )
        } else {
            (repo.join("src"), repo.clone(), "src/changed.rs")
        };
        let mut base_files = vec![("origin.rs", UNCHANGED)];
        if *change == "modified" {
            base_files.push(("changed.rs", UNCHANGED));
        }
        if in_submodule {
            add_submodule(&repo, &case.join("subrepo"), "src/sub", &base_files);
        } else {
            for (name, text) in &base_files {
                fs::write(source_dir.join(name), text).unwrap();
            }
        }
        commit_all(&repo, "base");

        fs::write(source_dir.join("changed.rs"), CHANGED).unwrap();
        if *change == "copied" {
            fs::write(source_dir.join("origin.rs"), ORIGIN_CHANGED).unwrap();
            git(&owner, &["add", "-A"]);
        }
        let (key, value) = match *diff_config {
            "default" => ("diff.renames", "true"),
            "renames_copies" => ("diff.renames", "copies"),
            "noprefix" => ("diff.noprefix", "true"),
            "submodule_diff" => ("diff.submodule", "diff"),
            "ignore_submodules" => ("diff.ignoreSubmodules", "all"),
            _ => panic!("{row}"),
        };
        git(&repo, &["config", key, value]);
        if in_submodule {
            git(&owner, &["config", key, value]);
        }
        let elsewhere = case.join("elsewhere");
        let no_index = case.join("no-such-index");
        let (other_git_dir, flag, context) =
            (elsewhere.join(".git"), Path::new("1"), Path::new("-u9"));
        let env: Vec<(&str, &Path)> = match *git_env {
            "clean" => vec![],
            "literal_pathspecs" => vec![("GIT_LITERAL_PATHSPECS", flag)],
            "glob_pathspecs" => vec![("GIT_GLOB_PATHSPECS", flag)],
            "icase_pathspecs" => vec![("GIT_ICASE_PATHSPECS", flag)],
            "git_dir" => {
                repository(&elsewhere);
                vec![("GIT_DIR", &other_git_dir), ("GIT_WORK_TREE", &elsewhere)]
            }
            "git_index_file" => vec![("GIT_INDEX_FILE", &no_index)],
            "diff_opts" => vec![("GIT_DIFF_OPTS", context)],
            _ => panic!("{row}"),
        };

        let run = tmt_with(
            &repo,
            &["--list", "--json", "--quiet", "--since", "HEAD"],
            &env,
        );
        assert_eq!(run.code, 0, "{row}\n{}", run.stderr);
        let (lines, not_evaluated) = listed(&report(&run), file);
        let followed = !matches!(*location, "macro_rules_expansion" | "unreferenced");
        if !followed {
            // Nothing that can be followed leads to the file: it is named, not dropped.
            assert_eq!(not_evaluated, [file], "{row}");
            assert!(lines.is_empty(), "{row}: {lines:?}");
        } else if *kind == "test_only" {
            assert!(not_evaluated.is_empty(), "{row}: {not_evaluated:?}");
            assert!(lines.is_empty(), "{row}: {lines:?}");
        } else {
            assert!(not_evaluated.is_empty(), "{row}: {not_evaluated:?}");
            assert!(lines.contains(&2), "{row}: {lines:?}");
            if *change == "modified" {
                // Only the function that changed: no context lines, no other hunks.
                assert!(lines.iter().all(|line| *line <= 3), "{row}: {lines:?}");
            } else {
                // A new file is new in all of its lines, copied from another or not.
                assert!(lines.contains(&6), "{row}: {lines:?}");
            }
        }
        // The changed line of the file a copy was made of is seen like any other.
        if *change == "copied" {
            let origin_file = file.replace("changed.rs", "origin.rs");
            let (origin_lines, _) = listed(&report(&run), &origin_file);
            assert!(origin_lines.contains(&6), "{row}: {origin_lines:?}");
            assert!(!origin_lines.contains(&2), "{row}: {origin_lines:?}");
        }
        rows += 1;
    }
    assert_eq!(rows, 67);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_module_declared_through_a_macro_is_analysed_and_a_file_nothing_leads_to_is_named() {
    let dir = scratch("since-macro-module");
    repository(&dir);
    package(
        &dir,
        "since-macro-module",
        "macro_rules! items { ($($i:item)*) => { $($i)* }; }\n\
         items! {\n    #[cfg(unix)]\n    mod unix;\n    #[cfg(windows)]\n    mod windows;\n}\n\
         pub fn top(n: u32) -> bool {\n    unix::limit(n)\n}\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::top(9));\n        assert!(!super::top(1));\n    }\n}\n",
    );
    let limit = "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n";
    for name in ["unix", "windows", "stray"] {
        fs::write(dir.join(format!("src/{name}.rs")), limit).unwrap();
    }
    // Files of the package directory that are accounted for without being analysed: an
    // example (another target), an integration test, a crate of its own.
    fs::create_dir_all(dir.join("examples")).unwrap();
    fs::create_dir_all(dir.join("tests")).unwrap();
    fs::create_dir_all(dir.join("nested/src")).unwrap();
    fs::write(dir.join("examples/demo.rs"), "fn main() {}\n").unwrap();
    fs::write(dir.join("tests/it.rs"), "#[test]\nfn it() {}\n").unwrap();
    fs::write(
        dir.join("nested/Cargo.toml"),
        "[package]\nname = \"nested\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(dir.join("nested/src/lib.rs"), limit).unwrap();
    commit_all(&dir, "base");
    fs::write(
        dir.join("examples/demo.rs"),
        "fn main() {\n    let _ = 1;\n}\n",
    )
    .unwrap();
    fs::write(
        dir.join("tests/it.rs"),
        "#[test]\nfn it() {\n    assert!(true);\n}\n",
    )
    .unwrap();
    fs::write(dir.join("nested/src/lib.rs"), limit.replace("> 3", "> 5")).unwrap();

    // Only a file that nothing leads to changed: the run says nothing of the change, and
    // says so. It is not a clean run.
    fs::write(dir.join("src/stray.rs"), limit.replace("> 3", "> 4")).unwrap();
    let run = tmt(&dir, &["--json", "--since", "HEAD"]);
    let only_stray = report(&run);
    assert_eq!(run.code, 3, "{only_stray:#}");
    assert_eq!(only_stray["evaluation"], "no_mutants_executed");
    assert_eq!(only_stray["skipped"].as_array().unwrap().len(), 1);
    assert_eq!(only_stray["skipped"][0]["file"], "src/stray.rs");
    assert_eq!(only_stray["skipped"][0]["reason"], "change_not_evaluated");
    // Counted, too, though the run ends before any mutant.
    assert_eq!(only_stray["mutants_not_evaluated"], 1, "{only_stray:#}");
    assert!(
        run.stderr.contains("not evaluated: src/stray.rs"),
        "{}",
        run.stderr
    );
    // Asked not to look at it, the user is not told about it.
    let run = tmt(
        &dir,
        &[
            "--json",
            "--quiet",
            "--since",
            "HEAD",
            "--exclude-file",
            "src/stray.rs",
        ],
    );
    let excluded = report(&run);
    assert_eq!(run.code, 0, "{excluded:#}");
    assert!(excluded["skipped"].as_array().is_none_or(|s| s.is_empty()));

    // The modules the macro declares changed too. The one this build compiles has its
    // change tried undone; the other is not built and breaks nothing.
    for name in ["unix", "windows"] {
        fs::write(
            dir.join(format!("src/{name}.rs")),
            limit.replace("> 3", "> 4"),
        )
        .unwrap();
    }
    let run = tmt(&dir, &["--json", "--quiet", "--rebuild", "--since", "HEAD"]);
    let rebuilt = report(&run);
    // `src/stray.rs` is still a change that nothing evaluated: the gaps are reported,
    // and the run cannot pass.
    assert_eq!(run.code, 3, "{rebuilt:#}\n{}", run.stderr);
    assert_eq!(
        rebuilt["gate"]["reason"], "unevaluated_changes",
        "{rebuilt:#}"
    );
    let undone: Vec<&Value> = rebuilt["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| !finding["change_since"].is_null())
        .collect();
    assert_eq!(undone.len(), 1, "{rebuilt:#}");
    assert_eq!(undone[0]["file"], "src/unix.rs");
    assert_eq!(undone[0]["line"], 2);
    assert!(
        rebuilt["findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|finding| finding["file"] != "src/windows.rs"),
        "{rebuilt:#}"
    );
    // Like a module under a `cfg` outside of a macro: this build does not compile it, which
    // says nothing of the tests.
    assert!(
        rebuilt["unreached_files"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "{rebuilt:#}"
    );
    let skipped = rebuilt["skipped"].as_array().unwrap();
    assert!(
        skipped
            .iter()
            .any(|entry| entry["file"] == "src/windows.rs"
                && entry["reason"] == "source_not_built"),
        "{rebuilt:#}"
    );
    assert!(
        skipped
            .iter()
            .any(|entry| entry["file"] == "src/stray.rs"
                && entry["reason"] == "change_not_evaluated"),
        "{rebuilt:#}"
    );
    assert_eq!(rebuilt["evaluation"], "partial", "{rebuilt:#}");
    assert!(rebuilt["mutants_not_evaluated"].as_u64().unwrap() >= 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_file_included_from_the_manifest_directory_is_mutated_and_its_change_tried_undone() {
    let dir = scratch("since-include-manifest-dir");
    repository(&dir);
    package(
        &dir,
        "since-include-manifest-dir",
        "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/rules.rs\"));\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::limit(9));\n        assert!(!super::limit(1));\n    }\n}\n",
    );
    fs::write(dir.join("src/rules.rs"), UNCHANGED).unwrap();
    commit_all(&dir, "base");
    fs::write(dir.join("src/rules.rs"), CHANGED).unwrap();

    // The mutants of the changed line are run in the included file.
    let run = tmt(&dir, &["--json", "--quiet", "--since", "HEAD"]);
    let probed = report(&run);
    assert!(
        probed["mutants_run"].as_u64().unwrap() > 0,
        "{probed:#}\n{}",
        run.stderr
    );
    assert!(probed["skipped"].as_array().is_none_or(|s| s.is_empty()));

    // The change itself is tried undone, and the tests do not tell it.
    let run = tmt(&dir, &["--json", "--quiet", "--rebuild", "--since", "HEAD"]);
    let rebuilt = report(&run);
    assert_eq!(run.code, 2, "{rebuilt:#}\n{}", run.stderr);
    let undone: Vec<&Value> = rebuilt["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| !finding["change_since"].is_null())
        .collect();
    assert_eq!(undone.len(), 1, "{rebuilt:#}");
    assert_eq!(undone[0]["file"], "src/rules.rs");
    assert_eq!(undone[0]["line"], 2);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_commit_made_while_the_run_goes_on_does_not_change_what_is_undone() {
    let dir = scratch("since-commit-meanwhile");
    repository(&dir);
    // One of the tests commits everything in the user's repository: `HEAD` moves to a
    // commit that has the change, as when the user commits while waiting for the run.
    package(
        &dir,
        "since-commit-meanwhile",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn checks() {\n        assert!(super::limit(9));\n        assert!(!super::limit(1));\n    }\n\
         \x20   #[test]\n    fn commits_meanwhile() {\n        if let Some(repo) = std::env::var_os(\"SINCE_MEANWHILE_REPO\") {\n            let _ = std::process::Command::new(\"git\")\n                .arg(\"-C\")\n                .arg(repo)\n                .args([\"-c\", \"commit.gpgsign=false\", \"commit\", \"-q\", \"-a\", \"-m\", \"meanwhile\"])\n                .output();\n        }\n    }\n}\n",
    );
    commit_all(&dir, "base");
    let base = git(&dir, &["rev-parse", "HEAD"]);
    let lib = fs::read_to_string(dir.join("src/lib.rs")).unwrap();
    fs::write(dir.join("src/lib.rs"), lib.replace("n > 3", "n > 4")).unwrap();

    let run = tmt_with(
        &dir,
        &["--json", "--quiet", "--rebuild", "--since", "HEAD"],
        &[("SINCE_MEANWHILE_REPO", &dir)],
    );
    let report = report(&run);
    // The commit was made, and `HEAD` is now the tree with the change in it.
    assert_ne!(git(&dir, &["rev-parse", "HEAD"]), base, "{}", run.stderr);
    assert_eq!(git(&dir, &["status", "--porcelain", "src"]), "");
    // The change is still the one since the `HEAD` of the start.
    let undone: Vec<&Value> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| !finding["change_since"].is_null())
        .collect();
    assert_eq!(undone.len(), 1, "{report:#}\n{}", run.stderr);
    assert_eq!(undone[0]["file"], "src/lib.rs");
    assert_eq!(undone[0]["code"], "n > 4");
    assert_eq!(undone[0]["change_since"], "HEAD");
    assert_eq!(run.code, 2, "{report:#}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_revision_that_is_not_one_commit_is_refused_and_never_an_option_to_git() {
    let dir = scratch("since-refused");
    repository(&dir);
    package(
        &dir,
        "since-refused",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n",
    );
    commit_all(&dir, "base");
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn limit(n: u32) -> bool {\n    n > 4\n}\n",
    )
    .unwrap();
    commit_all(&dir, "second");
    let manifest = fs::read_to_string(dir.join("Cargo.toml")).unwrap();

    for refused in [
        // `git diff --output=FILE` writes (and truncates) a file.
        "--output=Cargo.toml",
        "--no-index",
        // Ranges and exclusions: `git diff` reads them as something else than "since".
        "HEAD~1..HEAD",
        "HEAD~1...HEAD",
        "HEAD...",
        "^HEAD",
        // A file, not a state of the files.
        "HEAD:Cargo.toml",
        "no-such-revision",
        "",
    ] {
        for list in [&["--list"][..], &[]] {
            let since = format!("--since={refused}");
            let mut args = vec!["--json", "--quiet", since.as_str()];
            args.extend(list);
            let run = tmt(&dir, &args);
            assert_eq!(run.code, 1, "{refused}: {}\n{}", run.stdout, run.stderr);
            assert!(
                run.stderr.contains("does not name one commit"),
                "{refused}: {}",
                run.stderr
            );
        }
        assert_eq!(
            fs::read_to_string(dir.join("Cargo.toml")).unwrap(),
            manifest,
            "{refused}"
        );
    }

    // One revision by any name is taken: a commit, a tag of one, a tree.
    git(&dir, &["tag", "-a", "-m", "tagged", "v1", "HEAD~1"]);
    let tree = git(&dir, &["rev-parse", "HEAD~1^{tree}"]);
    for accepted in ["HEAD~1", "v1", tree.as_str(), "HEAD@{0}~1"] {
        let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", accepted]);
        assert_eq!(run.code, 0, "{accepted}: {}", run.stderr);
        let (lines, _) = listed(&report(&run), "src/lib.rs");
        assert!(lines.contains(&2), "{accepted}: {lines:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inherited_git_variables_do_not_put_ignored_files_into_the_copy() {
    let root = scratch("since-inherited-git-dir");
    let dir = root.join("repo");
    repository(&dir);
    package(
        &dir,
        "since-inherited",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n",
    );
    commit_all(&dir, "base");
    fs::write(dir.join("local.secret"), "ignored").unwrap();
    // As inside a hook of another repository, or a linked work tree.
    let elsewhere = root.join("elsewhere");
    repository(&elsewhere);
    let work = root.join("work");
    let run = tmt_with(
        &dir,
        &[
            "--list",
            "--json",
            "--quiet",
            "--work-dir",
            work.to_str().unwrap(),
        ],
        &[
            ("GIT_DIR", &elsewhere.join(".git")),
            ("GIT_WORK_TREE", &elsewhere),
            ("GIT_INDEX_FILE", &root.join("no-such-index")),
        ],
    );
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(work.join("src/src/lib.rs").is_file());
    assert!(!work.join("src/local.secret").exists());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_change_in_a_submodule_is_tried_undone_or_named_when_it_cannot_be_read() {
    let root = scratch("since-submodule");
    let dir = root.join("repo");
    repository(&dir);
    package(
        &dir,
        "since-submodule",
        "#[path = \"sub/changed.rs\"]\nmod changed;\n\
         pub fn top(n: u32) -> bool {\n    changed::limit(n) || changed::other(n)\n}\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::top(9));\n        assert!(!super::top(1));\n    }\n}\n",
    );
    add_submodule(
        &dir,
        &root.join("subrepo"),
        "src/sub",
        &[("changed.rs", UNCHANGED)],
    );
    commit_all(&dir, "base");
    let sub = dir.join("src/sub");

    // Nothing changed, in the submodule or outside of it.
    let run = tmt(&dir, &["--json", "--quiet", "--since", "HEAD"]);
    let clean = report(&run);
    assert_eq!(run.code, 0, "{clean:#}\n{}", run.stderr);
    assert_eq!(clean["sites"], 0, "{clean:#}");

    // A change committed in the submodule, and not yet recorded by the outer repository:
    // it is a change since the commit the outer `HEAD` records.
    git(&sub, &["config", "user.name", "Test"]);
    git(&sub, &["config", "user.email", "test@example.com"]);
    fs::write(sub.join("changed.rs"), CHANGED).unwrap();
    commit_all(&sub, "change");
    let run = tmt(&dir, &["--json", "--quiet", "--rebuild", "--since", "HEAD"]);
    let rebuilt = report(&run);
    assert_eq!(run.code, 2, "{rebuilt:#}\n{}", run.stderr);
    let undone: Vec<&Value> = rebuilt["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| !finding["change_since"].is_null())
        .collect();
    assert_eq!(undone.len(), 1, "{rebuilt:#}");
    assert_eq!(undone[0]["file"], "src/sub/changed.rs");
    assert_eq!(undone[0]["line"], 2);

    // The commit the outer repository records is not in the submodule (never fetched, or
    // pruned): what changed since cannot be told, and the report says that.
    let orphan = git(&sub, &["commit-tree", "-m", "unrelated", "HEAD^{tree}"]);
    git(&sub, &["update-ref", "HEAD", &orphan]);
    git(&sub, &["remote", "remove", "origin"]);
    git(&sub, &["reflog", "expire", "--expire=now", "--all"]);
    git(&sub, &["gc", "-q", "--prune=now"]);
    let run = tmt(&dir, &["--list", "--json", "--since", "HEAD"]);
    let (_, not_evaluated) = listed(&report(&run), "src/sub/changed.rs");
    assert_eq!(not_evaluated, ["src/sub"], "{}", run.stderr);
    assert!(
        run.stderr.contains("not evaluated: src/sub"),
        "{}",
        run.stderr
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_change_of_the_tests_alone_inside_a_submodule_is_one_of_the_tests() {
    let root = scratch("since-submodule-tests-only");
    let dir = root.join("repo");
    repository(&dir);
    package(
        &dir,
        "since-submodule-tests-only",
        "#[path = \"sub/checks.rs\"]\nmod checks;\npub use checks::check_limit;\n",
    );
    let broken = "pub fn check_limit(x: i32) -> bool {\n    x >= 10\n}\n\n\
                  #[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn t() {\n        assert!(check_limit(20));\n        assert!(!check_limit(5));\n        assert!(check_limit(0), \"broken at the revision\");\n    }\n}\n";
    add_submodule(
        &dir,
        &root.join("subrepo"),
        "src/sub",
        &[("checks.rs", broken)],
    );
    commit_all(&dir, "base");
    // Only the test is mended, in a commit of the submodule.
    let sub = dir.join("src/sub");
    git(&sub, &["config", "user.name", "Test"]);
    git(&sub, &["config", "user.email", "test@example.com"]);
    fs::write(
        sub.join("checks.rs"),
        broken.replace(
            "        assert!(check_limit(0), \"broken at the revision\");\n",
            "",
        ),
    )
    .unwrap();
    commit_all(&sub, "mend the test");

    // The earlier tests fail against code that did not change: what they would have said
    // of the mutants is not known, and the run is not complete.
    let run = tmt(
        &dir,
        &["--json", "--quiet", "--no-effects", "--since", "HEAD"],
    );
    let json = report(&run);
    assert_eq!(
        json["weakened_checks"]["skipped_reason"], "previous_tests_failed",
        "{json:#}\n{}",
        run.stderr
    );
    assert_eq!(run.code, 3, "{json:#}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_packages_of_a_workspace_share_one_diff_and_a_file_edited_after_it_is_named() {
    let dir = scratch("since-workspace-once");
    repository(&dir);
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"ws-a\", \"ws-b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    // The tests of the first package edit the second one while the run goes on, as the
    // user would.
    package(
        &dir.join("ws-a"),
        "ws-a",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::limit(9));\n        assert!(!super::limit(1));\n    }\n\
         \x20   #[test]\n    fn edits_meanwhile() {\n        if let Some(b) = std::env::var_os(\"SINCE_EDIT_B\") {\n            let b = std::path::Path::new(&b);\n            let lib = std::fs::read_to_string(b.join(\"src/lib.rs\")).unwrap();\n            if !lib.starts_with(\"// edited\") {\n                std::fs::write(b.join(\"src/lib.rs\"), format!(\"// edited\\n{lib}\")).unwrap();\n            }\n            let other = std::fs::read_to_string(b.join(\"src/other.rs\")).unwrap();\n            std::fs::write(b.join(\"src/other.rs\"), other.replace(\"n > 7\", \"n > 8\")).unwrap();\n            std::fs::write(b.join(\"src/extra.rs\"), \"pub fn extra() {}\\n\").unwrap();\n            std::fs::write(b.join(\"src/stray.rs\"), \"pub fn stray() -> u32 {\\n    2\\n}\\n\").unwrap();\n            std::fs::write(b.join(\"src/created.rs\"), \"pub fn created() {}\\n\").unwrap();\n            let _ = std::fs::remove_file(b.join(\"src/optional.rs\"));\n            let spec = b.join(\"../shared/spec.rs\");\n            let text = std::fs::read_to_string(&spec).unwrap();\n            std::fs::write(&spec, text.replace(\"limit(9)\", \"limit(8)\")).unwrap();\n        }\n    }\n}\n",
    );
    let guarded = "pub mod other;\npub mod extra;\n\
                   pub fn limit(n: u32) -> bool {\n    if n == 100 {\n        return false;\n    }\n    n > 3\n}\n\
                   #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::limit(9));\n        assert!(!super::limit(1));\n        assert!(super::other::other(9));\n    }\n}\n";
    package(&dir.join("ws-b"), "ws-b", guarded);
    fs::write(
        dir.join("ws-b/src/other.rs"),
        "pub fn other(n: u32) -> bool {\n    n > 7\n}\n",
    )
    .unwrap();
    fs::write(dir.join("ws-b/src/extra.rs"), "").unwrap();
    fs::write(dir.join("ws-b/src/optional.rs"), "pub fn optional() {}\n").unwrap();
    // A test of the second package in a directory of the workspace that is no package's.
    fs::create_dir_all(dir.join("shared")).unwrap();
    fs::write(
        dir.join("shared/spec.rs"),
        "#[test]\nfn spec() {\n    assert!(ws_b::limit(9));\n}\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("ws-b/tests")).unwrap();
    fs::write(
        dir.join("ws-b/tests/it.rs"),
        "#[path = \"../../shared/spec.rs\"]\nmod spec;\n",
    )
    .unwrap();
    commit_all(&dir, "base");
    // At the start: a changed line in the first package; a guard removed in the second
    // (a hunk with no new lines).
    let a = fs::read_to_string(dir.join("ws-a/src/lib.rs")).unwrap();
    fs::write(dir.join("ws-a/src/lib.rs"), a.replace("n > 3", "n > 4")).unwrap();
    fs::write(
        dir.join("ws-b/src/lib.rs"),
        guarded.replace("    if n == 100 {\n        return false;\n    }\n", ""),
    )
    .unwrap();
    // A changed file that the run of the first package deletes.
    fs::write(
        dir.join("ws-b/src/optional.rs"),
        "pub fn optional() -> u32 {\n    1\n}\n",
    )
    .unwrap();
    // A new file nothing leads to, not yet known to git.
    fs::write(
        dir.join("ws-b/src/stray.rs"),
        "pub fn stray() -> u32 {\n    1\n}\n",
    )
    .unwrap();

    let b = dir.join("ws-b");
    let run = tmt_with(
        &dir,
        &[
            "--workspace",
            "--json",
            "--quiet",
            "--rebuild",
            "--since",
            "HEAD",
            "--exclude-file",
            "src/extra.rs",
        ],
        &[("SINCE_EDIT_B", &b)],
    );
    let json = report(&run);
    assert!(
        fs::read_to_string(b.join("src/lib.rs"))
            .unwrap()
            .starts_with("// edited"),
        "{}",
        run.stderr
    );
    let packages = json["packages"].as_array().unwrap();
    let of = |name: &str| {
        packages
            .iter()
            .find(|report| report["package"] == name)
            .unwrap_or_else(|| panic!("{name}: {json:#}"))
    };
    // The first package: its change, tried undone.
    let first = of("ws-a");
    assert!(
        first["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["change_since"] == "HEAD" && finding["code"] == "n > 4"),
        "{first:#}"
    );
    // The second: its files are not the text the diff of the start was taken of. The
    // guard is not put back above the line put in, and the line of the file that had
    // not changed is not taken for a change; both are named (and the file the user
    // excluded is not). So are a new file edited since and one made since; the new file
    // that nothing leads to is named once. So are a changed file deleted since, and a
    // test outside the package edited since.
    let second = of("ws-b");
    assert!(
        second["findings"]
            .as_array()
            .is_none_or(|findings| findings.iter().all(|f| f["change_since"].is_null())),
        "{second:#}"
    );
    let mut named: Vec<&str> = second["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["reason"] == "change_not_evaluated")
        .map(|entry| entry["file"].as_str().unwrap())
        .collect();
    named.sort_unstable();
    assert_eq!(
        named,
        [
            "../shared/spec.rs",
            "src/created.rs",
            "src/lib.rs",
            "src/optional.rs",
            "src/other.rs",
            "src/stray.rs"
        ],
        "{second:#}"
    );
    assert_eq!(second["sites"], 0, "{second:#}");
    assert_eq!(second["mutants_not_evaluated"], 6, "{second:#}");
    assert_eq!(run.code, 3, "{json:#}");
    // A workspace report has a gate for each package.
    assert_eq!(
        second["gate"]["reason"], "unevaluated_changes",
        "{second:#}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_test_module_edited_after_the_diff_is_not_put_back_as_the_earlier_tests() {
    let dir = scratch("since-workspace-spec");
    repository(&dir);
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"ws-a\", \"ws-b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    package(
        &dir.join("ws-a"),
        "ws-a",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::limit(9));\n        assert!(!super::limit(3));\n    }\n\
         \x20   #[test]\n    fn edits_meanwhile() {\n        if let Some(b) = std::env::var_os(\"SINCE_EDIT_B\") {\n            let spec = std::path::Path::new(&b).join(\"src/spec.rs\");\n            let text = std::fs::read_to_string(&spec).unwrap();\n            if !text.ends_with(\"// edited\\n\") {\n                std::fs::write(&spec, format!(\"{text}// edited\\n\")).unwrap();\n            }\n        }\n    }\n}\n",
    );
    package(
        &dir.join("ws-b"),
        "ws-b",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n#[cfg(test)]\nmod spec;\n",
    );
    let spec =
        "use super::*;\n\n#[test]\nfn t() {\n    assert!(limit(9));\n    assert!(!limit(3));\n}\n";
    fs::write(dir.join("ws-b/src/spec.rs"), spec).unwrap();
    commit_all(&dir, "base");
    // A change to the first package, so that its tests run; the tests of the second
    // weakened: they no longer tell `n > 3` from `n >= 3`.
    let a = fs::read_to_string(dir.join("ws-a/src/lib.rs")).unwrap();
    fs::write(dir.join("ws-a/src/lib.rs"), a.replace("n > 3", "n > 4")).unwrap();
    fs::write(
        dir.join("ws-b/src/spec.rs"),
        spec.replace("    assert!(!limit(3));\n", ""),
    )
    .unwrap();

    let b = dir.join("ws-b");
    let run = tmt_with(
        &dir,
        &["--workspace", "--json", "--quiet", "--since", "HEAD"],
        &[("SINCE_EDIT_B", &b)],
    );
    let json = report(&run);
    let second = json["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|report| report["package"] == "ws-b")
        .unwrap_or_else(|| panic!("{json:#}\n{}", run.stderr));
    assert!(
        second["skipped"].as_array().unwrap().iter().any(|entry| {
            entry["file"] == "src/spec.rs" && entry["reason"] == "change_not_evaluated"
        }),
        "{second:#}"
    );
    // The tests as they were are not made of a text the changes are not of.
    assert_eq!(
        second["weakened_checks"]["evaluated"].as_u64().unwrap_or(0),
        0,
        "{second:#}"
    );
    assert_ne!(run.code, 0, "{json:#}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn packages_that_share_a_root_include_from_their_own_manifest_directory() {
    let dir = scratch("since-shared-root");
    repository(&dir);
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    fs::create_dir_all(dir.join("shared")).unwrap();
    fs::write(
        dir.join("shared/lib.rs"),
        "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/rules.rs\"));\n",
    )
    .unwrap();
    for name in ["a", "b"] {
        fs::create_dir_all(dir.join(name).join("src")).unwrap();
        fs::write(
            dir.join(name).join("Cargo.toml"),
            format!(
                "[package]\nname = \"shared-{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [lib]\npath = \"../shared/lib.rs\"\n"
            ),
        )
        .unwrap();
        fs::write(dir.join(name).join("src/rules.rs"), UNCHANGED).unwrap();
    }
    commit_all(&dir, "base");
    // The second package's own rules change: cargo includes them only into its library.
    fs::write(dir.join("b/src/rules.rs"), CHANGED).unwrap();

    let run = tmt(
        &dir,
        &[
            "-p", "shared-b", "--list", "--json", "--quiet", "--since", "HEAD",
        ],
    );
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (lines, not_evaluated) = listed(&report(&run), "src/rules.rs");
    assert!(not_evaluated.is_empty(), "{not_evaluated:?}");
    // The function that changed, and nothing else.
    assert!(lines.contains(&2), "{lines:?}");
    assert!(lines.iter().all(|line| *line <= 3), "{lines:?}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_file_the_code_may_include_by_a_name_a_build_script_sets_is_not_excused_by_the_tests() {
    let dir = scratch("since-unresolved-include");
    repository(&dir);
    package(
        &dir,
        "since-unresolved-include",
        "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), env!(\"RULES\")));\n",
    );
    fs::write(
        dir.join("build.rs"),
        "fn main() {\n    println!(\"cargo:rustc-env=RULES=/src/rules.rs\");\n}\n",
    )
    .unwrap();
    fs::write(dir.join("src/rules.rs"), UNCHANGED).unwrap();
    fs::create_dir_all(dir.join("tests")).unwrap();
    fs::write(
        dir.join("tests/it.rs"),
        "#[path = \"../src/rules.rs\"]\nmod rules;\n#[test]\nfn t() {\n    assert!(rules::limit(9));\n}\n",
    )
    .unwrap();
    commit_all(&dir, "base");
    fs::write(dir.join("src/rules.rs"), CHANGED).unwrap();

    // The tests compile the file too, but that does not say the library does not: what
    // the library includes cannot be told, and the change is named.
    let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (lines, not_evaluated) = listed(&report(&run), "src/rules.rs");
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(not_evaluated, ["src/rules.rs"], "{}", run.stdout);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_submodule_that_cannot_be_read_is_named_by_a_package_that_reaches_into_it() {
    let root = scratch("since-submodule-reached");
    let dir = root.join("repo");
    repository(&dir);
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"pkg\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    // The package is beside the submodule, and reaches into it by a path.
    package(
        &dir.join("pkg"),
        "since-submodule-reached",
        "#[path = \"../../vendor/changed.rs\"]\nmod changed;\npub use changed::limit;\n",
    );
    add_submodule(
        &dir,
        &root.join("subrepo"),
        "vendor",
        &[("changed.rs", UNCHANGED)],
    );
    commit_all(&dir, "base");
    // The commit the outer repository records is not in the submodule.
    let sub = dir.join("vendor");
    git(&sub, &["config", "user.name", "Test"]);
    git(&sub, &["config", "user.email", "test@example.com"]);
    let orphan = git(&sub, &["commit-tree", "-m", "unrelated", "HEAD^{tree}"]);
    git(&sub, &["update-ref", "HEAD", &orphan]);
    git(&sub, &["remote", "remove", "origin"]);
    git(&sub, &["reflog", "expire", "--expire=now", "--all"]);
    git(&sub, &["gc", "-q", "--prune=now"]);

    let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (_, not_evaluated) = listed(&report(&run), "../vendor/changed.rs");
    assert_eq!(not_evaluated, ["../vendor"], "{}", run.stdout);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_file_included_by_the_full_path_of_the_macro_is_analysed() {
    let dir = scratch("since-std-include");
    repository(&dir);
    package(
        &dir,
        "since-std-include",
        "std::include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/rules.rs\"));\n",
    );
    fs::write(dir.join("src/rules.rs"), UNCHANGED).unwrap();
    fs::create_dir_all(dir.join("tests")).unwrap();
    fs::write(
        dir.join("tests/it.rs"),
        "#[path = \"../src/rules.rs\"]\nmod rules;\n#[test]\nfn t() {\n    assert!(rules::limit(9));\n}\n",
    )
    .unwrap();
    commit_all(&dir, "base");
    fs::write(dir.join("src/rules.rs"), CHANGED).unwrap();

    let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (lines, not_evaluated) = listed(&report(&run), "src/rules.rs");
    assert!(not_evaluated.is_empty(), "{not_evaluated:?}");
    assert!(lines.contains(&2), "{}", run.stdout);
    fs::remove_dir_all(dir).unwrap();
}

/// A package whose library includes a file named by a variable its build script sets.
fn package_with_an_unresolved_include(dir: &Path, name: &str, rules: &str) {
    package(
        dir,
        name,
        "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), env!(\"RULES\")));\n",
    );
    fs::write(
        dir.join("build.rs"),
        format!("fn main() {{\n    println!(\"cargo:rustc-env=RULES={rules}\");\n}}\n"),
    )
    .unwrap();
}

#[test]
fn every_change_outside_the_analysed_code_is_named_when_an_include_cannot_be_followed() {
    let dir = scratch("since-unresolved-include-tests");
    repository(&dir);
    // The library includes the tests' common module, by a name the build script sets.
    package_with_an_unresolved_include(
        &dir,
        "since-unresolved-include-tests",
        "/tests/common/mod.rs",
    );
    fs::create_dir_all(dir.join("tests/common")).unwrap();
    fs::write(
        dir.join("tests/common/mod.rs"),
        "pub fn nine() -> u32 {\n    9\n}\n",
    )
    .unwrap();
    let test = |n: u32| {
        format!("mod common;\n#[test]\nfn t() {{\n    assert_eq!(common::nine(), {n});\n}}\n")
    };
    fs::write(dir.join("tests/it.rs"), test(9)).unwrap();
    commit_all(&dir, "base");
    // A test root and the module it declares change. What the library includes cannot be
    // told, and the tests reaching a file say nothing of that: both are named.
    fs::write(dir.join("tests/it.rs"), test(9) + "// more\n").unwrap();
    fs::write(
        dir.join("tests/common/mod.rs"),
        "pub fn nine() -> u32 {\n    4 + 5\n}\n",
    )
    .unwrap();

    let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (_, mut not_evaluated) = listed(&report(&run), "tests/common/mod.rs");
    not_evaluated.sort();
    assert_eq!(
        not_evaluated,
        ["tests/common/mod.rs", "tests/it.rs"],
        "{}",
        run.stdout
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_shared_file_an_unresolved_include_may_reach_is_named_outside_the_package_too() {
    let dir = scratch("since-unresolved-include-shared");
    repository(&dir);
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"pkg\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    let pkg = dir.join("pkg");
    package_with_an_unresolved_include(
        &pkg,
        "since-unresolved-include-shared",
        "/../shared/rules.rs",
    );
    fs::create_dir_all(dir.join("shared")).unwrap();
    fs::write(dir.join("shared/rules.rs"), UNCHANGED).unwrap();
    fs::create_dir_all(pkg.join("tests")).unwrap();
    fs::write(
        pkg.join("tests/it.rs"),
        "#[path = \"../../shared/rules.rs\"]\nmod rules;\n#[test]\nfn t() {\n    assert!(rules::limit(9));\n}\n",
    )
    .unwrap();
    commit_all(&dir, "base");
    fs::write(dir.join("shared/rules.rs"), CHANGED).unwrap();

    let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (_, not_evaluated) = listed(&report(&run), "../shared/rules.rs");
    assert_eq!(not_evaluated, ["../shared/rules.rs"], "{}", run.stdout);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_linked_directory_of_sources_does_not_stop_the_run() {
    let dir = scratch("since-linked-directory");
    repository(&dir);
    package(
        &dir,
        "since-linked-directory",
        "#[path = \"alias/leaf.rs\"]\nmod leaf;\npub use leaf::limit;\n",
    );
    fs::create_dir_all(dir.join("src/real")).unwrap();
    fs::write(dir.join("src/real/leaf.rs"), UNCHANGED).unwrap();
    std::os::unix::fs::symlink("real", dir.join("src/alias")).unwrap();
    commit_all(&dir, "base");

    let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (_, not_evaluated) = listed(&report(&run), "src/alias/leaf.rs");
    assert!(not_evaluated.is_empty(), "{}", run.stdout);
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_change_to_what_a_linked_module_leads_to_is_never_dropped() {
    let dir = scratch("since-linked-module");
    repository(&dir);
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"pkg\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    let pkg = dir.join("pkg");
    package(
        &pkg,
        "since-linked-module",
        "mod foo;\npub use foo::limit;\n",
    );
    fs::create_dir_all(dir.join("shared")).unwrap();
    fs::write(dir.join("shared/foo.rs"), UNCHANGED).unwrap();
    std::os::unix::fs::symlink("../../shared/foo.rs", pkg.join("src/foo.rs")).unwrap();
    commit_all(&dir, "base");
    // Git names the change where the file is; the package compiles it by its link.
    fs::write(dir.join("shared/foo.rs"), CHANGED).unwrap();

    let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    // Named: the package compiles it by another path than the one its change is at.
    let (_, not_evaluated) = listed(&report(&run), "src/foo.rs");
    assert_eq!(not_evaluated, ["../shared/foo.rs"], "{}", run.stdout);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_earlier_tests_of_a_shared_root_are_those_of_the_package_run() {
    let dir = scratch("since-shared-root-history");
    repository(&dir);
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    fs::create_dir_all(dir.join("shared")).unwrap();
    fs::write(
        dir.join("shared/lib.rs"),
        "pub fn check_limit(x: i32) -> bool {\n    x >= 10\n}\n\n\
         #[cfg(test)]\nmod spec {\n    use super::*;\n    include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/spec.rs\"));\n}\n",
    )
    .unwrap();
    let spec =
        "#[test]\nfn t() {\n    assert!(check_limit(20));\n    assert!(!check_limit(5));\n}\n";
    let broken = spec.replace(
        "    assert!(!check_limit(5));\n",
        "    assert!(!check_limit(5));\n    assert!(check_limit(0), \"broken at the revision\");\n",
    );
    for (name, text) in [("a", spec), ("b", broken.as_str())] {
        fs::create_dir_all(dir.join(name).join("src")).unwrap();
        fs::write(
            dir.join(name).join("Cargo.toml"),
            format!(
                "[package]\nname = \"shared-{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [lib]\npath = \"../shared/lib.rs\"\n"
            ),
        )
        .unwrap();
        fs::write(dir.join(name).join("src/spec.rs"), text).unwrap();
    }
    commit_all(&dir, "base");
    // Only the second package's test is mended.
    fs::write(dir.join("b/src/spec.rs"), spec).unwrap();

    // Its earlier tests fail against code that did not change: what they would have said
    // of the mutants is not known, and the run is not complete.
    let run = tmt(
        &dir,
        &[
            "-p",
            "shared-b",
            "--json",
            "--quiet",
            "--no-effects",
            "--since",
            "HEAD",
        ],
    );
    let json = report(&run);
    assert_eq!(
        json["weakened_checks"]["skipped_reason"], "previous_tests_failed",
        "{json:#}\n{}",
        run.stderr
    );
    assert_eq!(run.code, 3, "{json:#}");
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn a_link_that_leads_elsewhere_since_is_named() {
    let dir = scratch("since-retargeted-link");
    repository(&dir);
    package(
        &dir,
        "since-retargeted-link",
        "#[path = \"current/rules.rs\"]\nmod rules;\npub use rules::limit;\n",
    );
    for (version, text) in [("v1", UNCHANGED), ("v2", ORIGIN_CHANGED)] {
        fs::create_dir_all(dir.join("src").join(version)).unwrap();
        fs::write(dir.join("src").join(version).join("rules.rs"), text).unwrap();
    }
    std::os::unix::fs::symlink("v1", dir.join("src/current")).unwrap();
    commit_all(&dir, "base");
    // Both texts are as they were; the link now leads to the other one.
    fs::remove_file(dir.join("src/current")).unwrap();
    std::os::unix::fs::symlink("v2", dir.join("src/current")).unwrap();

    let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (_, not_evaluated) = listed(&report(&run), "src/current/rules.rs");
    assert_eq!(not_evaluated, ["src/current"], "{}", run.stdout);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_changed_shared_file_deleted_during_the_run_is_named() {
    let dir = scratch("since-shared-deleted");
    repository(&dir);
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"ws-a\", \"ws-b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    // The tests of the first package delete a file of the second while the run goes on.
    package(
        &dir.join("ws-a"),
        "ws-a",
        "pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::limit(9));\n        assert!(!super::limit(1));\n        if let Some(file) = std::env::var_os(\"SINCE_DELETE\") {\n            let _ = std::fs::remove_file(file);\n        }\n    }\n}\n",
    );
    package(
        &dir.join("ws-b"),
        "ws-b",
        "#[cfg(feature = \"optional\")]\n#[path = \"../../shared/optional.rs\"]\nmod optional;\n\
         pub fn limit(n: u32) -> bool {\n    n > 3\n}\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        assert!(super::limit(9));\n        assert!(!super::limit(1));\n    }\n}\n",
    );
    fs::write(
        dir.join("ws-b/Cargo.toml"),
        "[package]\nname = \"ws-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\noptional = []\n",
    )
    .unwrap();
    fs::create_dir_all(dir.join("shared")).unwrap();
    fs::write(dir.join("shared/optional.rs"), UNCHANGED).unwrap();
    commit_all(&dir, "base");
    fs::write(dir.join("shared/optional.rs"), CHANGED).unwrap();
    // A change of the first package, so that its tests run.
    let a = fs::read_to_string(dir.join("ws-a/src/lib.rs")).unwrap();
    fs::write(dir.join("ws-a/src/lib.rs"), a.replacen("n > 3", "n > 2", 1)).unwrap();

    let gone = dir.join("shared/optional.rs");
    let run = tmt_with(
        &dir,
        &[
            "--workspace",
            "--json",
            "--quiet",
            "--no-effects",
            "--since",
            "HEAD",
        ],
        &[("SINCE_DELETE", &gone)],
    );
    let json = report(&run);
    assert!(!gone.exists(), "{}", run.stderr);
    let second = json["packages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|report| report["package"] == "ws-b")
        .unwrap_or_else(|| panic!("{json:#}"));
    let not_evaluated: Vec<&str> = second["skipped"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["reason"] == "change_not_evaluated")
        .map(|entry| entry["file"].as_str().unwrap())
        .collect();
    assert_eq!(not_evaluated, ["../shared/optional.rs"], "{second:#}");
    assert_eq!(run.code, 3, "{json:#}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_submodule_that_cannot_be_read_is_named_by_a_package_whose_tests_reach_into_it() {
    let root = scratch("since-submodule-tests-reach");
    let dir = root.join("repo");
    repository(&dir);
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"pkg\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    package(&dir.join("pkg"), "since-submodule-tests-reach", UNCHANGED);
    fs::create_dir_all(dir.join("pkg/tests")).unwrap();
    fs::write(
        dir.join("pkg/tests/it.rs"),
        "#[path = \"../../vendor/spec.rs\"]\nmod spec;\n",
    )
    .unwrap();
    add_submodule(
        &dir,
        &root.join("subrepo"),
        "vendor",
        &[("spec.rs", "#[test]\nfn spec() {}\n")],
    );
    commit_all(&dir, "base");
    let sub = dir.join("vendor");
    git(&sub, &["config", "user.name", "Test"]);
    git(&sub, &["config", "user.email", "test@example.com"]);
    let orphan = git(&sub, &["commit-tree", "-m", "unrelated", "HEAD^{tree}"]);
    git(&sub, &["update-ref", "HEAD", &orphan]);
    git(&sub, &["remote", "remove", "origin"]);
    git(&sub, &["reflog", "expire", "--expire=now", "--all"]);
    git(&sub, &["gc", "-q", "--prune=now"]);

    let run = tmt(&dir, &["--list", "--json", "--quiet", "--since", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let (_, not_evaluated) = listed(&report(&run), "../vendor/spec.rs");
    assert_eq!(not_evaluated, ["../vendor"], "{}", run.stdout);
    fs::remove_dir_all(root).unwrap();
}
