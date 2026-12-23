//! Test targets that bring a harness of their own (`harness = false`).
//!
//! `cargo test` starts such a program without arguments. What it makes of the arguments of
//! libtest is its own affair: one that takes `--test-threads=4` for the name of a test runs
//! nothing and ends well, and every mutant "survives".

use std::collections::BTreeSet;
use std::path::Path;

use serde::Deserialize;

/// The part of a manifest that says which targets use libtest. `cargo metadata` does not.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Harnesses {
    lib: Option<Entry>,
    #[serde(default)]
    bin: Vec<Entry>,
    #[serde(default)]
    test: Vec<Entry>,
    #[serde(default)]
    example: Vec<Entry>,
    #[serde(default)]
    bench: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
struct Entry {
    name: Option<String>,
    harness: Option<bool>,
}

impl Harnesses {
    /// Of the manifest at `path`. One that cannot be read says nothing: cargo has built the
    /// package, so every target is taken for what it is by default.
    pub(super) fn of_manifest(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    fn parse(text: &str) -> Self {
        toml_edit::de::from_str(text).unwrap_or_default()
    }

    /// Whether the target sets `harness = false`.
    pub(super) fn is_custom(&self, name: &str, kind: &[String]) -> bool {
        let entries = match kind.first().map(String::as_str) {
            Some("bin") => &self.bin,
            Some("test") => &self.test,
            Some("example") => &self.example,
            Some("bench") => &self.bench,
            // A package has one library, whatever it is called.
            _ => {
                return self
                    .lib
                    .as_ref()
                    .is_some_and(|lib| lib.harness == Some(false));
            }
        };
        entries
            .iter()
            .any(|entry| entry.name.as_deref() == Some(name) && entry.harness == Some(false))
    }
}

/// The tests in what a program answered to `--list --format terse`, if the answer is
/// libtest's: nothing else than tests and benchmarks.
fn listed_tests(stdout: &str) -> Option<BTreeSet<&str>> {
    let mut tests = BTreeSet::new();
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        if let Some(test) = line.strip_suffix(": test") {
            tests.insert(test);
        } else if !line.ends_with(": benchmark") {
            return None;
        }
    }
    Some(tests)
}

/// How a test target is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Plan {
    /// By libtest's arguments, or those of a harness that takes them like libtest.
    Libtest,
    /// Whole and without arguments, as `cargo test` runs it.
    Whole,
    /// Not at all: the selection names tests, and this harness has no names to match.
    LeftOut,
}

const LIST: [&str; 3] = ["--list", "--format", "terse"];
/// No test has this name: a harness that lists one for it does not go by names.
const NO_SUCH_TEST: &str = "tmt::no_such_test";

/// `ask` runs the program with arguments, and gives what it printed if it succeeded. The
/// first question may cost a whole run: a harness that ignores its arguments answers it by
/// running everything. The others are put only to one that answered with a list.
pub(super) fn plan<E>(
    custom: bool,
    selection: &super::TestSelection,
    mut ask: impl FnMut(&[&str]) -> Result<Option<String>, E>,
) -> Result<Plan, E> {
    if !custom {
        return Ok(Plan::Libtest);
    }
    let listing = ask(&LIST)?;
    let tests = listing.as_deref().and_then(listed_tests);
    if let Some(tests) = tests.filter(|tests| !tests.is_empty())
        && takes_names(&tests, selection.picks_tests(), ask)?
    {
        return Ok(Plan::Libtest);
    }
    // `--exclude-test` names a test of another binary. Leaving this one out for it would
    // hide what it checks.
    let named = !selection.include.is_empty() || !selection.filter.is_empty();
    Ok(if named { Plan::LeftOut } else { Plan::Whole })
}

/// Whether a harness that lists its tests also takes the arguments a mutant is run with:
/// a number of threads and names, several of them unless each test is run by itself
/// (`one_by_one`, where tests are selected one by one). One that takes `--test-threads=4`
/// for a name runs nothing, and every mutant survives; one that allows a single name fails
/// for several, and every mutant is found out. Asked by what it lists for them, which runs
/// no test.
fn takes_names<E>(
    tests: &BTreeSet<&str>,
    one_by_one: bool,
    mut ask: impl FnMut(&[&str]) -> Result<Option<String>, E>,
) -> Result<bool, E> {
    let (flags, at_once): (&[&str], usize) = if one_by_one {
        (&["--exact", "--test-threads=1"], 1)
    } else {
        (&["--test-threads=2", "--exact"], 2)
    };
    let some: Vec<&str> = tests.iter().take(at_once).copied().collect();
    for names in [some.as_slice(), &[NO_SUCH_TEST]] {
        let answer = ask(&[&LIST[..], flags, names].concat())?;
        if answer.as_deref().and_then(listed_tests) != Some(names_listed(tests, names)) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What libtest lists for these names.
fn names_listed<'a>(tests: &BTreeSet<&'a str>, names: &[&str]) -> BTreeSet<&'a str> {
    tests
        .iter()
        .filter(|test| names.contains(test))
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(kind: &str) -> Vec<String> {
        vec![kind.to_string()]
    }

    #[test]
    fn only_a_target_that_says_so_has_a_harness_of_its_own() {
        let manifest = Harnesses::parse(
            r#"
[package]
name = "p"
[lib]
harness = false
[[test]]
name = "wpt"
harness = false
[[test]]
name = "plain"
[[test]]
name = "explicit"
harness = true
[[bin]]
name = "wpt"
[[bench]]
name = "speed"
harness = false
[[example]]
name = "shown"
harness = false
"#,
        );
        for (name, of, custom) in [
            ("wpt", "test", true),
            ("plain", "test", false),
            ("explicit", "test", false),
            ("found_by_cargo", "test", false),
            // The same name as another kind of target.
            ("wpt", "bin", false),
            ("speed", "bench", true),
            ("shown", "example", true),
            ("p", "lib", true),
            ("p", "proc-macro", true),
            ("speed", "test", false),
            ("shown", "test", false),
            ("speed", "example", false),
            ("shown", "bench", false),
            ("plain", "bench", false),
        ] {
            assert_eq!(manifest.is_custom(name, &kind(of)), custom, "{of} {name}");
        }
        for text in [
            "",
            "[package]\nname = \"p\"\n",
            "[lib]\nname = \"p\"\n",
            "not toml",
        ] {
            assert!(
                !Harnesses::parse(text).is_custom("p", &kind("lib")),
                "{text}"
            );
            assert!(
                !Harnesses::parse(text).is_custom("p", &kind("test")),
                "{text}"
            );
        }
        let missing = Harnesses::of_manifest(Path::new("/nonexistent/Cargo.toml"));
        assert!(!missing.is_custom("p", &kind("test")));
    }

    /// Rows generated by `pict formal/pict/test_harness.pict /o:3 /e:formal/pict/test_harness.seed.tsv`.
    #[test]
    fn a_harness_is_given_the_arguments_of_libtest_only_if_it_is_one() {
        let mut rows = 0;
        for row in include_str!("../../tests/data/test_harness.pict.tsv")
            .lines()
            .skip(1)
        {
            let fields: Vec<&str> = row.trim_end().split('\t').collect();
            let [manifest, answer, target, name, ignored] = fields.as_slice() else {
                panic!("bad PICT row: {row}");
            };
            let mut selection = super::super::TestSelection {
                include_ignored: *ignored == "yes",
                ..Default::default()
            };
            match *target {
                "none" => {}
                "test" => selection.integration_tests.push("t".into()),
                "isolate" => selection.isolate = true,
                other => panic!("unknown target: {other}"),
            }
            match *name {
                "none" => {}
                "include" => selection.include.push("a".into()),
                "filter" => selection.filter.push("a".into()),
                "exclude" => selection.exclude.push("a".into()),
                other => panic!("unknown name: {other}"),
            }
            let all: &[&str] = match *answer {
                "one_test" => &["a"],
                _ => &["a", "b"],
            };
            let list = |names: &[&str]| -> String {
                names.iter().map(|name| format!("{name}: test\n")).collect()
            };
            // What the harness prints, or `None` where it fails.
            let answered = |args: &[&str]| -> Option<String> {
                match *answer {
                    "benchmarks" => return Some("b: benchmark\n".into()),
                    "nothing" => return Some(String::new()),
                    "own_text" => return Some("running everything\na: test\n".into()),
                    "fails" => return None,
                    _ => {}
                }
                assert_eq!(args[..3], LIST);
                let choice = args.get(3..).unwrap_or_default();
                if choice.is_empty() {
                    let benchmark = "\nc: benchmark\n";
                    let more = if *answer == "tests_and_benchmarks" {
                        benchmark
                    } else {
                        ""
                    };
                    return Some(list(all) + more);
                }
                // As a mutant is run: one test by one, or several and on more threads.
                let by_itself = *target == "isolate" || *name != "none" || *ignored == "yes";
                let expected = if by_itself {
                    ["--exact", "--test-threads=1"]
                } else {
                    ["--test-threads=2", "--exact"]
                };
                assert_eq!(choice[..2], expected);
                let names = &choice[2..];
                assert!(names.len() == 1 || !by_itself, "{names:?}");
                match *answer {
                    "ignores_names" => Some(list(all)),
                    // As `libtest-mimic`.
                    "single_name" if names.len() > 1 => None,
                    "first_name" => Some(list(
                        &all.iter()
                            .filter(|test| **test == names[0])
                            .copied()
                            .collect::<Vec<_>>(),
                    )),
                    _ => Some(list(
                        &all.iter()
                            .filter(|test| names.contains(test))
                            .copied()
                            .collect::<Vec<_>>(),
                    )),
                }
            };
            let asked = std::cell::Cell::new(0);
            let got = plan(*manifest == "own", &selection, |args| {
                asked.set(asked.get() + 1);
                Ok::<_, ()>(answered(args))
            })
            .unwrap();

            // `--test` chooses the program, not what it runs.
            let selected = *target == "isolate" || *name != "none" || *ignored == "yes";
            let takes_names = matches!(*answer, "tests" | "one_test" | "tests_and_benchmarks");
            // Enough where each test is run by itself.
            let takes_a_name = takes_names || matches!(*answer, "single_name" | "first_name");
            let lists = takes_a_name || *answer == "ignores_names";
            let expected = match *manifest {
                "libtest" => Plan::Libtest,
                _ if takes_names || (takes_a_name && selected) => Plan::Libtest,
                _ if matches!(*name, "include" | "filter") => Plan::LeftOut,
                _ => Plan::Whole,
            };
            assert_eq!(got, expected, "{row}");
            // Each question starts the program, and the first may run every test it has.
            let questions = match *manifest {
                "libtest" => 0..=0,
                _ if lists => 2..=3,
                _ => 1..=1,
            };
            assert!(questions.contains(&asked.get()), "{row}: {}", asked.get());
            rows += 1;
        }
        assert!(rows >= 30, "{rows}");
    }

    #[test]
    fn a_listing_is_told_from_other_text_by_the_end_of_its_lines() {
        for (text, tests) in [
            ("a: test\n  \n\t\nb: test\n", Some(&["a", "b"][..])),
            ("a: test\nb: benchmark\n", Some(&["a"])),
            ("a: test of time\n", None),
            ("a: test\nb: benchmarked in 3 s\n", None),
            ("b: benchmark\n", Some(&[])),
            ("", Some(&[])),
        ] {
            let tests = tests.map(|tests| tests.iter().copied().collect());
            assert_eq!(listed_tests(text), tests, "{text:?}");
        }
    }
}
