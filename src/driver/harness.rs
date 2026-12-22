//! Test targets that bring a harness of their own (`harness = false`).
//!
//! `cargo test` starts such a program without arguments. What it makes of the arguments of
//! libtest is its own affair: one that takes `--test-threads=4` for the name of a test runs
//! nothing and ends well, and every mutant "survives".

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

/// Whether what a program answered to `--list --format terse` is libtest's list of tests:
/// at least one test, and nothing else than tests and benchmarks.
pub(super) fn is_libtest_listing(stdout: &str) -> bool {
    let mut tests = 0;
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        if line.ends_with(": test") {
            tests += 1;
        } else if !line.ends_with(": benchmark") {
            return false;
        }
    }
    tests > 0
}

/// How a test target is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Plan {
    /// By libtest's arguments, or those of a harness that lists its tests like libtest.
    Libtest,
    /// Whole and without arguments, as `cargo test` runs it.
    Whole,
    /// Not at all: the selection names tests, and this harness has no names to match.
    LeftOut,
}

/// `lists_like_libtest` is asked only where the tests are selected one by one: a harness
/// that ignores its arguments answers by running everything.
pub(super) fn plan<E>(
    custom: bool,
    selection: &super::TestSelection,
    lists_like_libtest: impl FnOnce() -> Result<bool, E>,
) -> Result<Plan, E> {
    Ok(if !custom {
        Plan::Libtest
    } else if !selection.picks_tests() {
        Plan::Whole
    } else if lists_like_libtest()? {
        Plan::Libtest
    } else if selection.include.is_empty() && selection.filter.is_empty() {
        // `--exclude-test` names a test of another binary. Leaving this one out for it
        // would hide what it checks.
        Plan::Whole
    } else {
        Plan::LeftOut
    })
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
            let listing = match *answer {
                "tests" => "a: test\nb: test\n",
                "tests_and_benchmarks" => "a: test\n\nb: benchmark\n",
                "benchmarks" => "b: benchmark\n",
                "nothing" => "",
                "own_text" => "running everything\na: test\n",
                other => panic!("unknown answer: {other}"),
            };
            let asked = std::cell::Cell::new(false);
            let got = plan(*manifest == "own", &selection, || {
                asked.set(true);
                Ok::<_, ()>(is_libtest_listing(listing))
            })
            .unwrap();

            // `--test` chooses the program, not what it runs.
            let selected = *target == "isolate" || *name != "none" || *ignored == "yes";
            let like_libtest = matches!(*answer, "tests" | "tests_and_benchmarks");
            let expected = match (*manifest, selected) {
                ("libtest", _) => Plan::Libtest,
                (_, false) => Plan::Whole,
                _ if like_libtest => Plan::Libtest,
                _ if matches!(*name, "include" | "filter") => Plan::LeftOut,
                _ => Plan::Whole,
            };
            assert_eq!(got, expected, "{row}");
            // Asking may run every test the harness has.
            assert_eq!(asked.get(), *manifest == "own" && selected, "{row}");
            rows += 1;
        }
        assert!(rows >= 30, "{rows}");
    }

    #[test]
    fn a_listing_is_told_from_other_text_by_the_end_of_its_lines() {
        for (text, listing) in [
            ("a: test\n  \n\t\nb: test\n", true),
            ("a: test\nb: benchmark\n", true),
            ("a: test of time\n", false),
            ("a: test\nb: benchmarked in 3 s\n", false),
            ("b: benchmark\n", false),
        ] {
            assert_eq!(is_libtest_listing(text), listing, "{text:?}");
        }
    }
}
