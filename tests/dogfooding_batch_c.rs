//! Defects of the report that runs on `semver`, `smallvec`, `walkdir`, `http` and
//! `rust-url` brought to light: findings that share an id, thresholds an unsigned type does
//! not have, survivors that are followed in silence, and numbers that were not in the
//! report (where code ends, how long the phases took).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::{OutputWithinLimit, fixture_command};
use serde_json::Value;

/// A package on its own.
fn package(name: &str, lib: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("batch-c-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"subject\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n[workspace]\n",
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), lib).unwrap();
    dir
}

fn tmt(dir: &Path, args: &[&str]) -> Output {
    fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
        .arg(dir)
        .args(args)
        .output_within_limit()
        .unwrap()
}

fn stderr(run: &Output) -> String {
    String::from_utf8_lossy(&run.stderr).into_owned()
}

fn json(run: &Output) -> Value {
    serde_json::from_slice(&run.stdout).unwrap_or_else(|_| panic!("{}", stderr(run)))
}

fn findings(report: &Value) -> &Vec<Value> {
    report["findings"].as_array().unwrap()
}

fn ids(report: &Value) -> Vec<&str> {
    findings(report)
        .iter()
        .map(|f| f["id"].as_str().unwrap())
        .collect()
}

/// An id without what sets the findings of one place apart, as all of them had it before.
fn shared(id: &str) -> &str {
    let (head, last) = id.rsplit_once('|').unwrap();
    let nth = last.split('~').next().unwrap();
    &id[..head.len() + 1 + nth.len()]
}

/// Tests that look at next to nothing, over code whose findings used to share ids.
const ALIKE: &str = r#"
pub struct Drain {
    pub left: usize,
}

impl Drain {
    pub fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.left;
        (left, Some(left))
    }

    pub fn next_back(&mut self) -> Option<usize> {
        let left = self.left;
        self.left = left.wrapping_sub(1);
        Some(left)
    }
}

pub fn a_function_with_a_long_enough_name_to_be_cut(x: u32) -> u32 {
    x
}

pub fn total(x: u32) -> u32 {
    a_function_with_a_long_enough_name_to_be_cut(x) + a_function_with_a_long_enough_name_to_be_cut(x) + 1 + x
}

pub fn within(x: i32) -> i32 {
    x.clamp(-1000, 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn they_run() {
        let mut drain = Drain { left: 3 };
        let _ = drain.size_hint();
        let _ = drain.next_back();
        let _ = total(5);
        assert_eq!(within(7), 7);
    }
}
"#;

#[test]
fn every_finding_has_an_id_of_its_own() {
    let dir = package("ids", ALIKE);
    let run = tmt(&dir, &["--json", "--no-effects"]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(2), "{}", stderr(&run));
    let all = ids(&report);
    let distinct: BTreeSet<&str> = all.iter().copied().collect();
    assert_eq!(distinct.len(), all.len(), "{all:#?}");

    // They would share ids in each of the ways that the reports name.
    let mut places: BTreeMap<&str, usize> = BTreeMap::new();
    for id in &all {
        *places.entry(shared(id)).or_default() += 1;
    }
    for place in [
        // The values a body is replaced by, and with them the result of the function.
        "|Drain::size_hint|",
        "|Drain::next_back|",
        // Expressions that start together and are cut to the same code.
        "|total|a_function_with_a_long_enough_name_to_be_cut(x) + ",
        "|within|x.clamp(-1000, 1000)|",
    ] {
        let alike = places
            .iter()
            .any(|(id, count)| id.contains(place) && *count > 1);
        assert!(alike, "{place}: {all:#?}");
    }

    // An id names one finding.
    let saved = dir.join("report.json");
    fs::write(&saved, &run.stdout).unwrap();
    let explain = |query: &str| {
        fixture_command(env!("CARGO_BIN_EXE_cargo-tmt"))
            .args(["explain", query, "--format", "json", "--from"])
            .arg(&saved)
            .output_within_limit()
            .unwrap()
    };
    let bodies: Vec<&Value> = findings(&report)
        .iter()
        .filter(|f| f["item"] == "Drain::size_hint" && f["code"].as_str().unwrap().contains("fn "))
        .collect();
    assert!(bodies.len() > 1);
    for finding in &bodies {
        let explained = json(&explain(finding["id"].as_str().unwrap()));
        assert_eq!(findings(&explained).len(), 1, "{explained:#}");
        assert_eq!(findings(&explained)[0]["survivors"], finding["survivors"]);
    }
    // Their place still names them all.
    let first = bodies[0];
    let site = format!("src/lib.rs:{}:{}", first["line"], first["column"]);
    assert_eq!(findings(&json(&explain(&site))).len(), bodies.len());
}

/// A baseline of 0.29.0 has one entry for the findings that shared an id. It still accepts
/// them, and once written again there is an entry for each, with the same reason.
#[test]
fn a_baseline_with_shared_ids_accepts_what_it_did() {
    let dir = package("baseline", ALIKE);
    let new = dir.join("new.json");
    let run = tmt(
        &dir,
        &["--no-effects", "--write-baseline", new.to_str().unwrap()],
    );
    assert!(run.status.code() == Some(0) || run.status.code() == Some(2));
    let mut baseline: Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    let entries = baseline["findings"].as_array().unwrap().clone();
    let mut old: BTreeMap<String, Value> = BTreeMap::new();
    for entry in &entries {
        let id = shared(entry["id"].as_str().unwrap()).to_string();
        let kept = old.entry(id.clone()).or_insert_with(|| {
            let mut entry = entry.clone();
            entry["id"] = id.into();
            entry["reason"] = "reviewed".into();
            entry["survivors"] = serde_json::json!([]);
            entry
        });
        let survivors = entry["survivors"].as_array().unwrap().iter().cloned();
        kept["survivors"].as_array_mut().unwrap().extend(survivors);
    }
    assert!(old.len() < entries.len(), "{entries:#?}");
    baseline["findings"] = old.into_values().collect();
    // Which says that an entry is not for all of them, and was not there either.
    let alone = baseline.as_object_mut().unwrap().remove("finding_variants");
    assert!(
        alone.unwrap()["subject"].to_string().contains("|total|"),
        "{entries:#?}"
    );
    let path = dir.join("old.json");
    let path = path.to_str().unwrap();
    fs::write(path, baseline.to_string()).unwrap();

    let run = tmt(&dir, &["--no-effects", "--json", "--baseline", path]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(0), "{report:#}");
    assert_eq!(report["suppressed"], entries.len(), "{report:#}");

    tmt(&dir, &["--no-effects", "--write-baseline", path]);
    let written: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let written = written["findings"].as_array().unwrap();
    assert_eq!(written.len(), entries.len());
    assert!(
        written.iter().all(|entry| entry["reason"] == "reviewed"),
        "{written:#?}"
    );
}

const UNSIGNED: &str = r#"
pub fn has_minor(minor: u64) -> bool {
    minor > 0
}

pub fn has_tail(tail_len: usize) -> bool {
    0 < tail_len
}

pub fn is_first(bound: usize) -> bool {
    if bound < 1 {
        return true;
    }
    false
}

pub fn is_warm(degrees: i64) -> bool {
    degrees > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn far_from_the_threshold() {
        assert!(has_minor(9));
        assert!(has_tail(9));
        assert!(!is_first(9));
        assert!(is_warm(9));
        assert!(!is_warm(-9));
        // The other side is run, and not looked at.
        let _ = (has_minor(0), has_tail(0), is_first(0));
    }
}
"#;

#[test]
fn no_threshold_is_shown_that_an_unsigned_type_does_not_have() {
    let dir = package("unsigned", UNSIGNED);
    let run = tmt(&dir, &["--json"]);
    let report = json(&run);
    assert_eq!(run.status.code(), Some(2), "{}", stderr(&run));
    let mut constants = BTreeSet::new();
    for finding in findings(&report) {
        let item = finding["item"].as_str().unwrap();
        let shown: Vec<&str> = finding["survivors"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();
        let distinct: BTreeSet<&&str> = shown.iter().collect();
        assert_eq!(distinct.len(), shown.len(), "{item}: {shown:?}");
        if item == "is_warm" {
            continue;
        }
        for text in &shown {
            assert!(
                !text.contains("-1") && !text.contains("< 0") && !text.contains("0 >"),
                "{item}: {shown:?}"
            );
            if finding["code"].as_str().unwrap().contains(['<', '>'])
                && ["`true`", "`false`"].contains(text)
            {
                constants.insert(item);
            }
        }
    }
    // The mutants are there, as the constants they are.
    assert_eq!(
        constants.into_iter().collect::<Vec<_>>(),
        ["has_minor", "has_tail", "is_first"],
        "{report:#}"
    );
    // A signed type has the number.
    let warm = findings(&report).iter().find(|f| f["item"] == "is_warm");
    let warm = warm.unwrap()["survivors"].to_string();
    assert!(warm.contains("degrees > -1"), "{warm}");
}

/// What was accepted as `minor > -1` is the mutant that is now shown as `true`: baselines
/// and comments that name it as before still do, and other survivors are still new.
#[test]
fn what_was_accepted_under_the_earlier_wording_stays_accepted() {
    let has_minor = |report: &Value| -> Vec<Value> {
        (findings(report).iter())
            .filter(|f| f["item"] == "has_minor" && f["code"] == "minor > 0")
            .cloned()
            .collect()
    };
    let dir = package("wording", UNSIGNED);
    let path = dir.join("baseline.json");
    let path = path.to_str().unwrap();
    let run = tmt(&dir, &["--no-effects", "--write-baseline", path]);
    assert_ne!(run.status.code(), Some(1), "{}", stderr(&run));
    let current: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let with = |change: &dyn Fn(&str) -> String| {
        let mut file = current.clone();
        for entry in file["findings"].as_array_mut().unwrap() {
            if entry["code"] == "minor > 0" {
                for survivor in entry["survivors"].as_array_mut().unwrap() {
                    *survivor = change(survivor.as_str().unwrap()).into();
                }
            }
        }
        fs::write(path, file.to_string()).unwrap();
    };
    let entries = || -> Vec<Value> {
        let file: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        (file["findings"].as_array().unwrap().iter())
            .filter(|entry| entry["code"] == "minor > 0")
            .cloned()
            .collect()
    };
    let now = entries();
    assert!(
        !now.is_empty()
            && now
                .iter()
                .any(|e| e["survivors"].to_string().contains("`true`"))
    );

    let earlier = |text: &str| text.replace("`true`", "`minor > -1`");
    with(&earlier);
    assert_ne!(entries(), now);
    let report = json(&tmt(&dir, &["--no-effects", "--json", "--baseline", path]));
    assert_eq!(has_minor(&report), Vec::<Value>::new());
    // Another threshold is another mutant.
    with(&|text| text.replace("`true`", "`minor > -2`"));
    let report = json(&tmt(&dir, &["--no-effects", "--json", "--baseline", path]));
    assert!(!has_minor(&report).is_empty(), "{report:#}");
    // Written again, also for a part of the file, the entry has the wording of today once.
    with(&earlier);
    let part = [
        "--no-effects",
        "--lines",
        "src/lib.rs:3",
        "--write-baseline",
        path,
    ];
    tmt(&dir, &part);
    assert_eq!(entries(), now);

    // A comment that names the mutant.
    let source = UNSIGNED.replacen(
        "    minor > 0\n",
        "    // tmt:ignore[@5:minor > -1] zero is not used\n    minor > 0\n",
        1,
    );
    fs::write(dir.join("src/lib.rs"), source).unwrap();
    let before = has_minor(&json(&tmt(
        &package("wording-plain", UNSIGNED),
        &["--no-effects", "--json"],
    )));
    let after = json(&tmt(&dir, &["--no-effects", "--json"]));
    let kinds = |found: &[Value]| -> Vec<String> {
        (found
            .iter()
            .map(|f| f["kind"].as_str().unwrap().to_string()))
        .collect()
    };
    assert_eq!(kinds(&before), ["input_gap", "assertion_gap"]);
    // The gap lets other thresholds through, which the comment does not name.
    assert_eq!(kinds(&has_minor(&after)), ["input_gap"]);
}

/// The second bound of a `clamp` keeps its id when the first is tested: what is accepted
/// or commented on by id stays so.
#[test]
fn an_id_does_not_change_when_the_finding_before_it_is_closed() {
    let upper = |name: &str, tests: &str| -> Value {
        let source = format!(
            "pub fn within(x: i32) -> i32 {{\n    x.clamp(-10, 10)\n}}\n\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn it_runs() {{\n        assert_eq!(super::within(7), 7);\n{tests}    }}\n}}\n"
        );
        let report = json(&tmt(&package(name, &source), &["--no-effects", "--json"]));
        let gaps: Vec<&Value> = (findings(&report).iter())
            .filter(|f| f["code"] == "x.clamp(-10, 10)")
            .collect();
        assert_eq!(
            gaps.len(),
            if tests.is_empty() { 2 } else { 1 },
            "{report:#}"
        );
        gaps.last().unwrap()["id"].clone()
    };
    let both = upper("clamp-both", "");
    assert!(both.as_str().unwrap().contains('~'), "{both}");
    let lower_tested = "        assert_eq!(super::within(-70), -10);\n";
    assert_eq!(upper("clamp-upper", lower_tested), both);
}

/// Mutants that are built one by one, in two expressions that are cut to the same code: the
/// assertion that is proposed for a finding is one that finds its own mutant out.
#[test]
fn an_assertion_is_proposed_for_the_finding_whose_mutant_it_finds_out() {
    let long = "a_name_that_is_long_enough_".repeat(4);
    // 10 + 1 + 2: with the first `+` changed it is 11, and with the second 9.
    let source = format!(
        "use std::cell::Cell;\n\nfn next(n: &Cell<i32>) -> i32 {{\n    n.set(n.get() + 1);\n    n.get()\n}}\n\npub fn f({long}: i32) -> i32 {{\n    let n = Cell::new(0);\n    {long} + next(&n) + next(&n)\n}}\n\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn it_is_not_zero() {{\n        assert_ne!(super::f(10), 0);\n    }}\n}}\n"
    );
    let dir = package("cut-witness", &source);
    let report = json(&tmt(&dir, &["--json", "--rebuild"]));
    let cut: Vec<&Value> = (findings(&report).iter())
        .filter(|f| f["code"].as_str().unwrap().starts_with(&long[..90]))
        .collect();
    assert_eq!(cut.len(), 2, "{report:#}");
    assert_eq!(cut[0]["survivors"], cut[1]["survivors"], "cut alike");
    let told: Vec<(&Value, &Value)> = (cut.iter())
        .map(|f| (&f["witness"]["original"], &f["witness"]["mutant"]))
        .collect();
    assert_eq!(
        told,
        [(&"13".into(), &"9".into()), (&"13".into(), &"11".into())],
        "{cut:#?}"
    );
}

/// A change since a revision that no test notices ends where its lines do.
#[test]
fn an_undone_change_ends_with_its_lines() {
    let source = |two: &str| {
        format!(
            "pub fn next(x: u32) -> u32 {{\n    x\n        .wrapping_add({two})\n        .max(1)\n}}\n\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn it_runs() {{\n        let _ = super::next(5);\n    }}\n}}\n"
        )
    };
    let dir = package("since", &source("1"));
    fs::write(dir.join(".gitignore"), "target/\nCargo.lock\n").unwrap();
    let git = |args: &[&str]| -> String {
        let run = fixture_command("git")
            .current_dir(&dir)
            .args(args)
            .output_within_limit()
            .unwrap();
        assert!(run.status.success(), "{}", stderr(&run));
        String::from_utf8(run.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    let base = git(&["write-tree"]);
    fs::write(dir.join("src/lib.rs"), source("2")).unwrap();
    let args = [
        "--rebuild",
        "--no-effects",
        "--since",
        &base,
        "--format",
        "sarif",
    ];
    let run = tmt(&dir, &args);
    let sarif = json(&run);
    let results = sarif["runs"][0]["results"].as_array().unwrap();
    let undone: Vec<&Value> = (results.iter())
        .filter(|r| r["properties"]["changeSince"].is_string())
        .map(|r| &r["locations"][0]["physicalLocation"]["region"])
        .collect();
    assert_eq!(
        undone,
        [&serde_json::json!({"startLine": 3, "startColumn": 1, "endLine": 3, "endColumn": 25})],
        "{sarif:#}"
    );
}

/// A test that is only different while a mutant is recorded, by `$HOW`.
fn followed_in_vain(name: &str, how: &str) -> PathBuf {
    package(
        name,
        &format!(
            r#"
pub fn next(x: u32) -> u32 {{
    x + 1
}}

#[cfg(test)]
mod tests {{
    #[test]
    fn it_runs() {{
        let _ = super::next(5);
        if let (Ok(_), Ok(trace)) = (std::env::var("TMT_MUTANT"), std::env::var("TMT_TRACE")) {{
            let _ = &trace;
            {how}
        }}
    }}
}}
"#
        ),
    )
}

#[test]
fn a_survivor_that_could_not_be_followed_says_why() {
    std::thread::scope(|scope| {
        for (name, how, args, reason, words) in [
            (
                "fails",
                "panic!(\"only while recorded\")",
                &[][..],
                "test_failed",
                "a test failed while it was recorded",
            ),
            (
                "slow",
                "std::thread::sleep(std::time::Duration::from_secs(120))",
                &["--timeout", "3"],
                "timeout",
                "timed out while they were recorded",
            ),
        ] {
            scope.spawn(move || {
                let dir = followed_in_vain(name, how);
                let saved = dir.join("report.json");
                let mut all = vec!["--json-out", saved.to_str().unwrap()];
                all.extend(args);
                let run = tmt(&dir, &all);
                assert_eq!(run.status.code(), Some(2), "{}", stderr(&run));
                let report: Value = serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
                let gaps: Vec<&Value> = findings(&report)
                    .iter()
                    .filter(|f| f["kind"] == "assertion_gap")
                    .collect();
                assert!(!gaps.is_empty(), "{report:#}");
                for gap in &gaps {
                    assert_eq!(gap["effects_missing"], reason, "{report:#}");
                    assert_eq!(gap["effects"], serde_json::json!([]), "{report:#}");
                }
                let text = String::from_utf8_lossy(&run.stdout);
                assert!(text.contains("what the mutant changes is not known"), "{text}");
                assert!(text.contains(words), "{text}");
                let count = gaps.len();
                let line = format!(
                    "tmt: tracing survivors: {count}/{count} completed ({count} without a usable trace)"
                );
                assert!(stderr(&run).contains(&line), "{line}\n{}", stderr(&run));
            });
        }
    });
}

#[test]
fn a_run_says_how_far_it_is_how_long_it_took_and_where_code_ends() {
    let dir = package("numbers", ALIKE);
    let json_out = dir.join("report.json");
    let run = tmt(
        &dir,
        &[
            "--format",
            "sarif",
            "--json-out",
            json_out.to_str().unwrap(),
        ],
    );
    let sarif = json(&run);
    let report: Value = serde_json::from_slice(&fs::read(&json_out).unwrap()).unwrap();

    let said = stderr(&run);
    let traced = findings(&report)
        .iter()
        .filter(|f| f["kind"] == "assertion_gap")
        .count();
    let line = format!("tmt: tracing survivors: {traced}/{traced} completed (0 without");
    assert!(traced > 0 && said.contains(&line), "{line}\n{said}");
    assert!(
        findings(&report)
            .iter()
            .all(|f| f.get("effects_missing").is_none()),
        "{report:#}"
    );

    let timings = report["timings"].as_object().unwrap();
    let seconds = |name: &str| timings[name].as_f64().unwrap();
    for ran in ["build", "baseline", "mutants", "effects", "total"] {
        assert!(
            seconds(&format!("{ran}_seconds")) > 0.0,
            "{ran}: {timings:?}"
        );
    }
    assert_eq!(seconds("audit_seconds"), 0.0, "{timings:?}");
    if let Some(detail) = timings.get("mutants_detail") {
        for (name, value) in detail.as_object().unwrap() {
            assert!(value.as_f64().is_some_and(|v| v >= 0.0), "{name}: {value}");
        }
    }
    let sum: f64 = timings
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "total_seconds" | "mutants_detail"))
        .map(|(_, time)| time.as_f64().unwrap())
        .sum();
    assert!(
        (sum - seconds("total_seconds")).abs() < 0.001,
        "{timings:?}"
    );

    let sarif_run = &sarif["runs"][0];
    assert_eq!(
        sarif_run["tool"]["driver"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    let results = sarif_run["results"].as_array().unwrap();
    assert_eq!(results.len(), findings(&report).len());
    let lines: Vec<&str> = ALIKE.lines().collect();
    let mut checked = 0;
    for (result, finding) in results.iter().zip(findings(&report)) {
        let region = &result["locations"][0]["physicalLocation"]["region"];
        let at = |name: &str| region[name].as_u64().unwrap() as usize;
        assert!(
            (at("startLine"), at("startColumn")) < (at("endLine"), at("endColumn")),
            "{region}"
        );
        // Whole expressions on one line: the region is the code.
        let code = finding["code"].as_str().unwrap();
        if at("startLine") == at("endLine") && !code.ends_with("...") {
            let line = lines[at("startLine") - 1];
            let within = &line[at("startColumn") - 1..at("endColumn") - 1];
            assert_eq!(within, code, "{region}");
            checked += 1;
        }
        // A service that knew a result by its id still does.
        let prints = &result["partialFingerprints"];
        assert_eq!(
            prints["tmtFindingId/v2"],
            shared(finding["id"].as_str().unwrap())
        );
        assert_eq!(result["properties"]["findingId"], finding["id"]);
    }
    assert!(checked > 3, "{results:#?}");
}

#[test]
fn a_listing_has_no_timings() {
    let dir = package("listing", ALIKE);
    let report = json(&tmt(&dir, &["--list", "--json"]));
    assert!(report["mutants"].as_array().is_some(), "{report:#}");
    assert!(report.get("timings").is_none(), "{report:#}");
}
