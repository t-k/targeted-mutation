//! Scoping, prioritization, and mutant-count capping for `--since` weakened-test checks.

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use clap::ValueEnum;
use serde::{Deserialize, Deserializer, Serialize, de};
use syn::spanned::Spanned;

use crate::instrument;
use crate::progress;
use crate::scope::{self, Hunk};
use crate::trace;

/// Default mutant cap applied in `auto` mode when unchanged-line weakened-test checks
/// dwarf scoped source mutants or exceed a reasonable runtime budget.
pub(crate) const DEFAULT_MAX_WEAKENED_MUTANTS: usize = 200;

/// Minimum unchanged-line mutant count before `auto` mode triggers large-run protection
/// (a warning and, when over budget, prioritization and capping).
pub(crate) const AUTO_LARGE_MIN_MUTANTS: usize = 100;

/// Ratio of unchanged-line mutants to scoped mutants that triggers `auto` large-run
/// protection (when `all_beyond_mutants >= AUTO_LARGE_MIN_MUTANTS`).
pub(crate) const AUTO_LARGE_RATIO: usize = 10;

/// Estimated duration of unchanged-line checks that triggers `auto` large-run protection
/// (when `all_beyond_mutants >= AUTO_LARGE_MIN_MUTANTS`).
pub(crate) const AUTO_LARGE_EST: Duration = Duration::from_secs(300);

/// Strategy for unchanged-line weakened-test checks under `--since`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
#[value(rename_all = "kebab-case")]
pub enum WeakenedTestsMode {
    /// Check all unchanged-line mutants up to `--max-weakened-mutants` (default 200).
    /// When capping, prioritize predicted gaps and sites reached by changed test functions.
    #[default]
    Auto,
    /// Only check unchanged-line sites reached by the changed `#[test]` functions (falls back
    /// to all unchanged-line sites when test edits touch shared helpers or attributes).
    ChangedFns,
    /// Check every unchanged-line site without automatic narrowing or default capping.
    All,
    /// Skip unchanged-line weakened-test checks (same as `--no-weakened-tests`).
    Off,
}

impl WeakenedTestsMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ChangedFns => "changed-fns",
            Self::All => "all",
            Self::Off => "off",
        }
    }

    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

impl<'de> Deserialize<'de> for WeakenedTestsMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = WeakenedTestsMode;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a boolean or one of \"auto\", \"changed-fns\", \"all\", \"off\"")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(if v {
                    WeakenedTestsMode::Auto
                } else {
                    WeakenedTestsMode::Off
                })
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                match v {
                    "auto" => Ok(WeakenedTestsMode::Auto),
                    "changed-fns" => Ok(WeakenedTestsMode::ChangedFns),
                    "all" => Ok(WeakenedTestsMode::All),
                    "off" => Ok(WeakenedTestsMode::Off),
                    other => Err(E::unknown_variant(
                        other,
                        &["auto", "changed-fns", "all", "off"],
                    )),
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Whether `attrs` marks a Rust test function (`#[test]`, `#[tokio::test]`, `#[rstest]`, etc.).
fn is_test_fn_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().segments.last().is_some_and(|seg| {
            let ident = &seg.ident;
            ident == "test" || ident == "rstest" || ident == "test_case"
        })
    })
}

fn token_stream_contains_ident(stream: proc_macro2::TokenStream, target: &str) -> bool {
    stream.into_iter().any(|tree| match tree {
        proc_macro2::TokenTree::Ident(ident) => ident == target,
        proc_macro2::TokenTree::Group(group) => token_stream_contains_ident(group.stream(), target),
        _ => false,
    })
}

fn contains_macro_export(block: &syn::Block) -> bool {
    struct Visitor(bool);
    impl<'ast> syn::visit::Visit<'ast> for Visitor {
        fn visit_attribute(&mut self, attr: &'ast syn::Attribute) {
            if attr.path().is_ident("macro_export")
                || (attr.path().is_ident("cfg_attr")
                    && matches!(&attr.meta, syn::Meta::List(list) if token_stream_contains_ident(list.tokens.clone(), "macro_export")))
            {
                self.0 = true;
            }
        }
    }
    let mut v = Visitor(false);
    syn::visit::visit_block(&mut v, block);
    v.0
}

struct TestFnBody {
    /// Strict interior of the function body `{ ... }` (`open_brace_end..close_brace_start`).
    body_start: usize,
    body_end: usize,
    /// Module-qualified suffix within the file (e.g. `tests::my_test` or `my_test`).
    suffix: String,
    /// Whether the body defines an exported macro (`#[macro_export]`), which can affect other tests.
    has_macro_export: bool,
}

fn collect_test_fn_bodies(
    items: &[syn::Item],
    prefix: &mut Vec<String>,
    out: &mut Vec<TestFnBody>,
) {
    for item in items {
        match item {
            syn::Item::Fn(item_fn) if is_test_fn_attr(&item_fn.attrs) => {
                let body = item_fn.block.span().byte_range();
                // Strict interior inside `{` and `}` so edits to attributes (`#[ignore]`),
                // signatures, or renaming the function are treated as outside the body.
                if body.end > body.start + 1 {
                    let mut suffix = String::new();
                    for seg in prefix.iter() {
                        suffix.push_str(seg);
                        suffix.push_str("::");
                    }
                    suffix.push_str(&item_fn.sig.ident.to_string());
                    out.push(TestFnBody {
                        body_start: body.start + 1,
                        body_end: body.end - 1,
                        suffix,
                        has_macro_export: contains_macro_export(&item_fn.block),
                    });
                }
            }
            syn::Item::Mod(item_mod) => {
                if let Some((_, content)) = &item_mod.content {
                    prefix.push(item_mod.ident.to_string());
                    collect_test_fn_bodies(content, prefix, out);
                    prefix.pop();
                }
            }
            _ => {}
        }
    }
}

fn find_enclosing_test_fn<'a>(
    text: &str,
    from: usize,
    to: usize,
    test_fns: &'a [TestFnBody],
) -> Option<&'a TestFnBody> {
    if from == to {
        return test_fns
            .iter()
            .find(|tf| tf.body_start <= from && from <= tf.body_end);
    }
    let slice = text.get(from..to)?;
    let leading = slice.len() - slice.trim_start().len();
    let trailing = slice.trim_end().len();
    if leading >= trailing {
        test_fns
            .iter()
            .find(|tf| tf.body_start <= from && to <= tf.body_end)
    } else {
        let trim_from = from + leading;
        let trim_to = from + trailing;
        test_fns
            .iter()
            .find(|tf| tf.body_start <= trim_from && trim_to <= tf.body_end)
    }
}

/// Extracts the module-qualified suffixes of changed test functions in `current` if and only if
/// every token-changing hunk in `hunks` lies strictly inside the same test function body `{ ... }`
/// in both the current and undone versions (without touching `#[macro_export]` definitions).
///
/// Returns `None` when the file cannot be parsed or any token-changing hunk touches code outside
/// test function bodies (e.g. shared helpers, constants, attributes like `#[ignore]`, test
/// function renames/deletions, or module declarations), so callers fall back safely to full
/// unchanged-line checking.
pub(crate) fn changed_test_fn_suffixes(current: &str, hunks: &[Hunk]) -> Option<BTreeSet<String>> {
    let parsed = instrument::parse_source(current).ok()?;
    let mut test_fns = Vec::new();
    let mut prefix = Vec::new();
    collect_test_fn_bodies(&parsed.items, &mut prefix, &mut test_fns);

    let mut matched = BTreeSet::new();
    for hunk in hunks {
        let undone = scope::undo(current, &[hunk])?;
        if instrument::same_tokens(current, &undone) == Some(true) {
            continue;
        }
        let (from, to) = scope::range_of(current, hunk);
        let owner_now = find_enclosing_test_fn(current, from, to, &test_fns)?;
        if owner_now.has_macro_export {
            return None;
        }

        // Also verify the old lines in `undone` lie strictly inside the same test function body,
        // preventing a replacement hunk from swallowing a sibling helper or test function.
        let undone_parsed = instrument::parse_source(&undone).ok()?;
        let mut undone_fns = Vec::new();
        let mut undone_prefix = Vec::new();
        collect_test_fn_bodies(&undone_parsed.items, &mut undone_prefix, &mut undone_fns);
        let old_to = from + hunk.old.len();
        let owner_old = find_enclosing_test_fn(&undone, from, old_to, &undone_fns)?;
        if owner_old.suffix != owner_now.suffix || owner_old.has_macro_export {
            return None;
        }

        matched.insert(owner_now.suffix.clone());
    }
    Some(matched)
}

/// Returns true if `trace_test` (a libtest test name or `trace::UNKNOWN_TEST`) matches any
/// changed test function suffix by `::`-delimited path segments.
///
/// `UNKNOWN_TEST` (`"?"`) always matches conservatively because the observing thread could not
/// be attributed to a specific test function.
pub(crate) fn test_name_matches_changed(
    trace_test: &str,
    changed_suffixes: &BTreeSet<String>,
) -> bool {
    if trace_test == trace::UNKNOWN_TEST {
        return true;
    }
    let trace_segs: Vec<&str> = trace_test.split("::").collect();
    changed_suffixes.iter().any(|suffix| {
        let suffix_segs: Vec<&str> = suffix.split("::").collect();
        !suffix_segs.is_empty()
            && trace_segs
                .windows(suffix_segs.len())
                .any(|window| window == suffix_segs.as_slice())
    })
}

/// Inputs to [`decide_weakened_plan`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct WeakenedPlanInput {
    pub mode: WeakenedTestsMode,
    pub explicit_cap: Option<usize>,
    pub scoped_mutants: usize,
    pub all_beyond_mutants: usize,
    /// Count of unchanged-line mutants after narrowing to changed test functions, or `None`
    /// when test edits touched code outside test function bodies.
    pub narrowed_beyond_mutants: Option<usize>,
    /// Initial wall-clock estimate for running all unchanged-line mutants.
    pub all_beyond_est: Duration,
}

/// Decision returned by [`decide_weakened_plan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WeakenedPlanDecision {
    pub narrow_to_changed_fns: bool,
    pub prioritize_changed_fns: bool,
    /// Mutant cap to apply after narrowing or prioritization (if any).
    pub cap: Option<usize>,
    /// Pre-run warning/notice to emit to stderr, if any.
    pub warning: Option<String>,
}

/// Decides whether to narrow unchanged-line weakened-test checks to changed test functions,
/// whether to cap the scheduled mutant count, and what pre-run warning to emit.
pub(crate) fn decide_weakened_plan(input: WeakenedPlanInput) -> WeakenedPlanDecision {
    if !input.mode.is_enabled() || input.all_beyond_mutants == 0 {
        return WeakenedPlanDecision {
            narrow_to_changed_fns: false,
            prioritize_changed_fns: false,
            cap: None,
            warning: None,
        };
    }

    let auto_cap = input.explicit_cap.unwrap_or(DEFAULT_MAX_WEAKENED_MUTANTS);
    let ratio_exceeded =
        input.all_beyond_mutants >= input.scoped_mutants.max(1).saturating_mul(AUTO_LARGE_RATIO);
    let is_large = input.all_beyond_mutants >= AUTO_LARGE_MIN_MUTANTS
        && (ratio_exceeded
            || input.all_beyond_mutants > auto_cap
            || input.all_beyond_est >= AUTO_LARGE_EST);

    match input.mode {
        WeakenedTestsMode::Off => unreachable!(),
        WeakenedTestsMode::All => {
            let cap = input.explicit_cap.filter(|&c| input.all_beyond_mutants > c);
            let warning = if let Some(c) = cap {
                Some(format!(
                    "warning: {} unchanged-line mutants planned for weakened-test checks (scoped: {}, est. ~{}); capping at {c} (--max-weakened-mutants={c})",
                    input.all_beyond_mutants,
                    input.scoped_mutants,
                    progress::format_approx_duration(input.all_beyond_est),
                ))
            } else if is_large {
                Some(format!(
                    "warning: {} unchanged-line mutants planned for weakened-test checks (scoped: {}, est. ~{}); pass --weakened-tests=changed-fns, --max-weakened-mutants=N, or --no-weakened-tests to bound runtime",
                    input.all_beyond_mutants,
                    input.scoped_mutants,
                    progress::format_approx_duration(input.all_beyond_est),
                ))
            } else {
                None
            };
            WeakenedPlanDecision {
                narrow_to_changed_fns: false,
                prioritize_changed_fns: false,
                cap,
                warning,
            }
        }
        WeakenedTestsMode::ChangedFns => {
            if let Some(narrowed) = input.narrowed_beyond_mutants {
                let cap = input.explicit_cap.filter(|&c| narrowed > c);
                let warning = cap.map(|c| {
                    format!(
                        "warning: {narrowed} unchanged-line mutants reached by changed test functions; capping at {c} (--max-weakened-mutants={c})",
                    )
                });
                WeakenedPlanDecision {
                    narrow_to_changed_fns: true,
                    prioritize_changed_fns: false,
                    cap,
                    warning,
                }
            } else {
                let cap = input.explicit_cap.filter(|&c| input.all_beyond_mutants > c);
                let cap_note = cap
                    .map(|c| format!("; capping at {c} (--max-weakened-mutants={c})"))
                    .unwrap_or_default();
                WeakenedPlanDecision {
                    narrow_to_changed_fns: false,
                    prioritize_changed_fns: false,
                    cap,
                    warning: Some(format!(
                        "warning: --weakened-tests=changed-fns could not narrow because test changes touched code outside test function bodies; checking {} unchanged-line mutants{cap_note}",
                        input.all_beyond_mutants,
                    )),
                }
            }
        }
        WeakenedTestsMode::Auto => {
            let cap = if is_large || input.explicit_cap.is_some() {
                (input.all_beyond_mutants > auto_cap).then_some(auto_cap)
            } else {
                None
            };
            // Keep the checkpoint key order unchanged when all jobs fit.
            let prioritize_changed_fns = cap.is_some() && input.narrowed_beyond_mutants.is_some();
            let warning = (is_large || cap.is_some()).then(|| {
                let plan = format!(
                    "warning: {} unchanged-line mutants planned for weakened-test checks (scoped: {}, est. ~{})",
                    input.all_beyond_mutants,
                    input.scoped_mutants,
                    progress::format_approx_duration(input.all_beyond_est),
                );
                if let Some(c) = cap {
                    let priority = if prioritize_changed_fns {
                        ", prioritizing predicted gaps and sites reached by changed test functions before remaining unchanged-line mutants"
                    } else {
                        ""
                    };
                    let all = if input.explicit_cap.is_none() {
                        "--weakened-tests=all to check all, "
                    } else {
                        ""
                    };
                    format!("{plan}; capping at {c}{priority} (pass {all}--max-weakened-mutants=N to adjust, or --no-weakened-tests to skip)")
                } else {
                    format!("{plan}; all unchanged-line mutants will run (pass --max-weakened-mutants=N or --no-weakened-tests to bound runtime)")
                }
            });
            WeakenedPlanDecision {
                narrow_to_changed_fns: false,
                prioritize_changed_fns,
                cap,
                warning,
            }
        }
    }
}

/// Keep a confirmation at index 0 for the early compatibility check, and round-robin
/// all three priority groups (changed-test confirmations, other confirmations, and
/// changed-test normal runs) so no single group crowds out the others under a cap.
pub(crate) fn prioritize_beyond_order(
    beyond_order: &[usize],
    confirm_jobs: &HashSet<usize>,
    redundant_jobs: &HashSet<usize>,
    matches_changed: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let mut ordered = Vec::with_capacity(beyond_order.len());
    let mut changed_confirms = Vec::new();
    let mut other_confirms = Vec::new();
    let mut changed_runs = Vec::new();
    let mut other_runs = Vec::new();
    let mut redundant = Vec::new();
    for &j in beyond_order {
        if redundant_jobs.contains(&j) {
            redundant.push(j);
        } else {
            match (confirm_jobs.contains(&j), matches_changed(j)) {
                (true, true) => changed_confirms.push(j),
                (true, false) => other_confirms.push(j),
                (false, true) => changed_runs.push(j),
                (false, false) => other_runs.push(j),
            }
        }
    }
    let mut changed_confirms = changed_confirms.into_iter();
    let mut other_confirms = other_confirms.into_iter();
    let mut changed_runs = changed_runs.into_iter();
    loop {
        let a = changed_confirms.next();
        let b = other_confirms.next();
        let c = changed_runs.next();
        if a.is_none() && b.is_none() && c.is_none() {
            break;
        }
        ordered.extend(a);
        ordered.extend(b);
        ordered.extend(c);
    }
    ordered.extend(other_runs);
    ordered.extend(redundant);
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hunk_at(start: usize, count: usize, old: &str, new: &str) -> Hunk {
        Hunk {
            file: "src/lib.rs".into(),
            start,
            count,
            old: old.into(),
            new: new.into(),
        }
    }

    #[test]
    fn extracts_changed_test_fn_inside_body_only() {
        let src = "\
#[cfg(test)]
mod tests {
    #[test]
    fn alpha() {
        assert_eq!(1 + 1, 2);
    }

    #[tokio::test]
    async fn beta() {
        assert!(true);
    }
}
";
        let h = hunk_at(
            5,
            1,
            "        assert_eq!(1 + 1, 3);\n",
            "        assert_eq!(1 + 1, 2);\n",
        );
        let fns = changed_test_fn_suffixes(src, &[h]).expect("inside test fn body");
        assert_eq!(fns, BTreeSet::from(["tests::alpha".to_string()]));

        let h2 = hunk_at(
            10,
            1,
            "        assert!(false);\n",
            "        assert!(true);\n",
        );
        let fns2 = changed_test_fn_suffixes(src, &[h2]).expect("inside async test fn body");
        assert_eq!(fns2, BTreeSet::from(["tests::beta".to_string()]));
    }

    #[test]
    fn returns_none_when_helper_or_attribute_changes() {
        let src = "\
#[cfg(test)]
mod tests {
    fn helper() -> i32 { 42 }

    #[test]
    #[ignore]
    fn alpha() {
        assert_eq!(helper(), 42);
    }
}
";
        // Shared helper changed -> cannot narrow safely.
        let helper_hunk = hunk_at(
            3,
            1,
            "    fn helper() -> i32 { 1 }\n",
            "    fn helper() -> i32 { 42 }\n",
        );
        assert_eq!(changed_test_fn_suffixes(src, &[helper_hunk]), None);

        // Attribute `#[ignore]` added -> cannot narrow safely.
        let attr_hunk = hunk_at(6, 1, "", "    #[ignore]\n");
        assert_eq!(changed_test_fn_suffixes(src, &[attr_hunk]), None);
    }

    #[test]
    fn deletion_inside_body_matches_but_outside_body_returns_none() {
        let src = "\
#[cfg(test)]
mod tests {
    #[test]
    fn alpha() {
        let x = 1;
    }
}
";
        // Pure deletion inside body (after line 5) -> matches tests::alpha.
        let inner_del = hunk_at(5, 0, "        assert_eq!(x, 1);\n", "");
        assert_eq!(
            changed_test_fn_suffixes(src, &[inner_del]),
            Some(BTreeSet::from(["tests::alpha".to_string()]))
        );

        // Pure deletion at module level (after line 6) -> deleted another test fn -> None.
        let outer_del = hunk_at(6, 0, "    #[test] fn deleted() {}\n", "");
        assert_eq!(changed_test_fn_suffixes(src, &[outer_del]), None);
    }

    #[test]
    fn ignores_comment_only_hunks_outside_test_fns() {
        let src = "\
// top comment
#[cfg(test)]
mod tests {
    #[test]
    fn alpha() {
        assert!(true);
    }
}
";
        let comment = hunk_at(1, 1, "// old comment\n", "// top comment\n");
        let body = hunk_at(
            6,
            1,
            "        assert!(false);\n",
            "        assert!(true);\n",
        );
        assert_eq!(
            changed_test_fn_suffixes(src, &[comment, body]),
            Some(BTreeSet::from(["tests::alpha".to_string()]))
        );
    }

    #[test]
    fn trace_name_matching_handles_modules_params_unknown_and_avoids_false_substring() {
        let changed = BTreeSet::from(["tests::alpha".to_string(), "beta".to_string()]);
        assert!(test_name_matches_changed("tests::alpha", &changed));
        assert!(test_name_matches_changed("service::tests::alpha", &changed));
        assert!(test_name_matches_changed(
            "service::tests::alpha::case_1",
            &changed
        ));
        assert!(test_name_matches_changed("beta", &changed));
        assert!(test_name_matches_changed("beta::case_2", &changed));
        assert!(test_name_matches_changed("mod_a::beta", &changed));
        assert!(test_name_matches_changed(trace::UNKNOWN_TEST, &changed));

        // Must NOT match partial identifier substrings.
        assert!(!test_name_matches_changed("tests::alpha_two", &changed));
        assert!(!test_name_matches_changed(
            "my_tests::alpha_extra",
            &changed
        ));
        assert!(!test_name_matches_changed("other_beta", &changed));
        assert!(!test_name_matches_changed("beta_two", &changed));
    }

    #[test]
    fn pict_weakened_scope_cap_decision_matrix() {
        let table = include_str!("../tests/data/weakened_scope_cap.pict.tsv");
        let mut lines = table.lines().filter(|l| !l.trim().is_empty());
        let header: Vec<&str> = lines.next().expect("header").split('\t').collect();
        assert_eq!(header, ["Mode", "Scale", "Narrowing", "ExplicitCap"]);

        let mut rows = 0usize;
        for line in lines {
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            let (mode_s, scale_s, narrow_s, cap_s) = (cols[0], cols[1], cols[2], cols[3]);

            let mode = match mode_s {
                "auto" => WeakenedTestsMode::Auto,
                "changed_fns" => WeakenedTestsMode::ChangedFns,
                "all" => WeakenedTestsMode::All,
                "off" => WeakenedTestsMode::Off,
                other => panic!("unknown mode: {other}"),
            };
            let (scoped, all_beyond, est) = match scale_s {
                "small" => (20, 40, Duration::from_secs(10)),
                "large_within_cap" => (10, 150, Duration::from_secs(30)),
                "large_ratio" => (25, 350, Duration::from_secs(30)),
                "large_count" => (100, 500, Duration::from_secs(60)),
                "large_est" => (50, 350, Duration::from_secs(600)),
                other => panic!("unknown scale: {other}"),
            };
            let narrowed = match narrow_s {
                "available_zero" => Some(0),
                "available_small" => Some(25),
                "available_still_over_cap" => Some(300),
                "unavailable" => None,
                other => panic!("unknown narrowing: {other}"),
            };
            let explicit_cap = match cap_s {
                "none" => None,
                "below_count" => Some(10),
                "above_count" => Some(1000),
                other => panic!("unknown cap: {other}"),
            };

            let d = decide_weakened_plan(WeakenedPlanInput {
                mode,
                explicit_cap,
                scoped_mutants: scoped,
                all_beyond_mutants: all_beyond,
                narrowed_beyond_mutants: narrowed,
                all_beyond_est: est,
            });

            assert_eq!(
                d.prioritize_changed_fns,
                mode == WeakenedTestsMode::Auto && d.cap.is_some() && narrowed.is_some(),
                "row {rows}: {line}"
            );
            match mode {
                WeakenedTestsMode::Off => {
                    assert!(!d.narrow_to_changed_fns);
                    assert_eq!(d.cap, None);
                    assert_eq!(d.warning, None);
                }
                WeakenedTestsMode::All => {
                    assert!(!d.narrow_to_changed_fns);
                    assert_eq!(d.cap, explicit_cap.filter(|&c| all_beyond > c));
                    let large = all_beyond >= 100
                        && (all_beyond >= 10 * scoped
                            || all_beyond > explicit_cap.unwrap_or(200)
                            || est >= AUTO_LARGE_EST);
                    assert_eq!(d.warning.is_some(), large || d.cap.is_some(), "{line}");
                }
                WeakenedTestsMode::ChangedFns => {
                    assert_eq!(d.narrow_to_changed_fns, narrowed.is_some());
                    let eff = narrowed.unwrap_or(all_beyond);
                    assert_eq!(d.cap, explicit_cap.filter(|&c| eff > c));
                    if narrowed.is_none() || d.cap.is_some() {
                        assert!(d.warning.is_some(), "row {rows}: expected warning");
                    }
                }
                WeakenedTestsMode::Auto => {
                    assert!(!d.narrow_to_changed_fns, "{line}");
                    let limit = explicit_cap.unwrap_or(DEFAULT_MAX_WEAKENED_MUTANTS);
                    assert_eq!(d.cap, (all_beyond > limit).then_some(limit), "{line}");
                    if let Some(c) = d.cap {
                        let warning = d.warning.unwrap();
                        assert!(warning.contains(&format!("capping at {c}")), "{line}");
                        assert_eq!(warning.contains("predicted gaps"), narrowed.is_some());
                        assert_eq!(
                            warning.contains("--weakened-tests=all"),
                            explicit_cap.is_none()
                        );
                        assert!(warning.contains("--max-weakened-mutants=N"));
                    } else if scale_s != "small" {
                        let warning = d.warning.unwrap();
                        assert!(warning.contains("all unchanged-line mutants"), "{line}");
                        assert!(!warning.contains("narrowed") && !warning.contains("skipped"));
                    } else {
                        assert!(d.warning.is_none());
                    }
                }
            }
        }
        assert!(rows >= 26);
    }

    #[test]
    fn priority_preserves_each_group_and_puts_redundant_jobs_last() {
        let order = [9, 7, 8, 6, 5, 4, 3, 2, 1, 0];
        let result = prioritize_beyond_order(
            &order,
            &HashSet::from([8, 6, 5, 2]),
            &HashSet::from([9, 3]),
            |j| matches!(j, 9 | 7 | 6 | 4 | 2),
        );
        assert_eq!(result, [6, 8, 7, 2, 5, 4, 1, 0, 9, 3]);
    }

    #[test]
    fn priority_shares_the_cap_between_confirmations_and_changed_runs() {
        for (confirms, runs) in [(201, 1), (1, 201), (201, 201), (0, 201), (201, 0), (0, 0)] {
            let order: Vec<_> = (0..confirms + runs).collect();
            let confirm_jobs = (0..confirms).collect();
            let mut result =
                prioritize_beyond_order(&order, &confirm_jobs, &HashSet::new(), |j| j >= confirms);
            let scheduled = &result[..result.len().min(DEFAULT_MAX_WEAKENED_MUTANTS)];
            if confirms > 0 {
                assert_eq!(scheduled[0], 0);
            }
            if runs > 0 {
                assert!(scheduled.contains(&confirms));
            }
            if confirms > 200 && runs > 200 {
                assert!(
                    scheduled
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .enumerate()
                        .all(|(i, pair)| *pair == [i, confirms + i])
                );
            }
            result.sort_unstable();
            assert_eq!(result, order);
        }

        // Even when changed-test confirmations and/or other confirmations exceed the default cap,
        // all three priority groups (changed_confirms, other_confirms, changed_runs) share the cap.
        for (cc, oc, cr) in [
            (201usize, 1usize, 0usize),
            (100, 100, 50),
            (200, 1, 1),
            (201, 0, 1),
            (201, 201, 201),
        ] {
            let order: Vec<usize> = (0..cc + oc + cr).collect();
            let confirm_jobs: HashSet<usize> = (0..cc + oc).collect();
            let mut result = prioritize_beyond_order(&order, &confirm_jobs, &HashSet::new(), |j| {
                j < cc || j >= cc + oc
            });
            let scheduled = &result[..result.len().min(DEFAULT_MAX_WEAKENED_MUTANTS)];
            if cc + oc > 0 {
                assert!(confirm_jobs.contains(&scheduled[0]));
            }
            if cc > 0 {
                assert!(
                    scheduled.contains(&0),
                    "({cc},{oc},{cr}) missing changed_confirm"
                );
            }
            if oc > 0 {
                assert!(
                    scheduled.contains(&cc),
                    "({cc},{oc},{cr}) missing other_confirm"
                );
            }
            if cr > 0 {
                assert!(
                    scheduled.contains(&(cc + oc)),
                    "({cc},{oc},{cr}) missing changed_run"
                );
            }
            if (cc, oc, cr) == (201, 201, 201) {
                let cc_n = scheduled.iter().filter(|&&j| j < cc).count();
                let oc_n = scheduled
                    .iter()
                    .filter(|&&j| j >= cc && j < cc + oc)
                    .count();
                let cr_n = scheduled.iter().filter(|&&j| j >= cc + oc).count();
                assert_eq!((cc_n, oc_n, cr_n), (67, 67, 66));
            }
            result.sort_unstable();
            assert_eq!(result, order);
        }
    }

    #[test]
    fn boundary_values_and_nested_mods_for_weakened_scope() {
        // Nested modules, rstest/test_case attributes, empty test body, and whitespace-only hunk.
        let src = "\
#[test]
fn empty() {}

#[rstest]
fn with_rstest() {
    assert!(true);
}

#[test_case(1)]
fn with_case(x: i32) {
    assert_eq!(x, 1);
}

mod outer {
    mod inner {
        #[test]
        fn deep() {
            let v = 1;
            assert_eq!(v, 1);
        }
    }
}
";
        let h_rs = hunk_at(6, 1, "    assert!(false);\n", "    assert!(true);\n");
        assert_eq!(
            changed_test_fn_suffixes(src, &[h_rs]),
            Some(BTreeSet::from(["with_rstest".to_string()]))
        );
        let h_tc = hunk_at(11, 1, "    assert_eq!(x, 2);\n", "    assert_eq!(x, 1);\n");
        assert_eq!(
            changed_test_fn_suffixes(src, &[h_tc]),
            Some(BTreeSet::from(["with_case".to_string()]))
        );
        let h_deep = hunk_at(
            18,
            1,
            "            let v = 2;\n",
            "            let v = 1;\n",
        );
        assert_eq!(
            changed_test_fn_suffixes(src, &[h_deep]),
            Some(BTreeSet::from(["outer::inner::deep".to_string()]))
        );
        // Replacing a body line with blank lines inside a test fn body.
        let ws_src = "\
#[test]
fn ws_test() {
    
    assert!(true);
}
";
        let h_ws = hunk_at(3, 1, "    assert!(false);\n", "    \n");
        assert_eq!(
            changed_test_fn_suffixes(ws_src, &[h_ws]),
            Some(BTreeSet::from(["ws_test".to_string()]))
        );

        // `test_name_matches_changed`: parameterized inner match with `::suffix::` and non-match.
        let s = BTreeSet::from(["fn_a".to_string()]);
        assert!(test_name_matches_changed("m::fn_a::case_0", &s));
        assert!(!test_name_matches_changed("x_fn_a::case_0", &s));
        assert!(!test_name_matches_changed("m::fn_a_x::case_0", &s));

        // Zero beyond mutants always produces no-op decision.
        let zero = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::Auto,
            explicit_cap: Some(1),
            scoped_mutants: 0,
            all_beyond_mutants: 0,
            narrowed_beyond_mutants: Some(0),
            all_beyond_est: Duration::from_secs(600),
        });
        assert_eq!(
            zero,
            WeakenedPlanDecision {
                narrow_to_changed_fns: false,
                prioritize_changed_fns: false,
                cap: None,
                warning: None,
            }
        );

        // Threshold boundaries for `AUTO_LARGE_MIN_MUTANTS` (99 vs 100),
        // `AUTO_LARGE_RATIO` (10x), and `AUTO_LARGE_EST` (299s vs 300s).
        let below_min = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::Auto,
            explicit_cap: None,
            scoped_mutants: 1,
            all_beyond_mutants: AUTO_LARGE_MIN_MUTANTS - 1,
            narrowed_beyond_mutants: Some(10),
            all_beyond_est: AUTO_LARGE_EST,
        });
        assert!(!below_min.narrow_to_changed_fns);
        assert_eq!(below_min.cap, None);

        let at_ratio = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::Auto,
            explicit_cap: None,
            scoped_mutants: 10,
            all_beyond_mutants: 100,
            narrowed_beyond_mutants: Some(10),
            all_beyond_est: Duration::from_secs(10),
        });
        assert!(!at_ratio.narrow_to_changed_fns && at_ratio.warning.is_some());

        let below_ratio = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::Auto,
            explicit_cap: None,
            scoped_mutants: 11,
            all_beyond_mutants: 100,
            narrowed_beyond_mutants: Some(10),
            all_beyond_est: AUTO_LARGE_EST - Duration::from_secs(1),
        });
        assert!(!below_ratio.narrow_to_changed_fns && below_ratio.warning.is_none());

        let at_est = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::Auto,
            explicit_cap: None,
            scoped_mutants: 50,
            all_beyond_mutants: 100,
            narrowed_beyond_mutants: Some(10),
            all_beyond_est: AUTO_LARGE_EST,
        });
        assert!(!at_est.narrow_to_changed_fns && at_est.warning.is_some());

        // Exact cap equality (`== cap` does not cap; `cap + 1` caps) across all modes.
        for mode in [
            WeakenedTestsMode::All,
            WeakenedTestsMode::ChangedFns,
            WeakenedTestsMode::Auto,
        ] {
            let eq_cap = decide_weakened_plan(WeakenedPlanInput {
                mode,
                explicit_cap: Some(50),
                scoped_mutants: 20,
                all_beyond_mutants: 50,
                narrowed_beyond_mutants: Some(50),
                all_beyond_est: Duration::from_secs(10),
            });
            assert_eq!(eq_cap.cap, None, "mode={mode:?} at exact cap");

            let over_cap = decide_weakened_plan(WeakenedPlanInput {
                mode,
                explicit_cap: Some(50),
                scoped_mutants: 20,
                all_beyond_mutants: 51,
                narrowed_beyond_mutants: Some(51),
                all_beyond_est: Duration::from_secs(10),
            });
            assert_eq!(over_cap.cap, Some(50), "mode={mode:?} at cap + 1");
        }

        // ChangedFns unavailable with exact cap vs over cap.
        let cf_eq = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::ChangedFns,
            explicit_cap: Some(50),
            scoped_mutants: 20,
            all_beyond_mutants: 50,
            narrowed_beyond_mutants: None,
            all_beyond_est: Duration::from_secs(10),
        });
        assert_eq!(cf_eq.cap, None);
        let cf_over = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::ChangedFns,
            explicit_cap: Some(50),
            scoped_mutants: 20,
            all_beyond_mutants: 51,
            narrowed_beyond_mutants: None,
            all_beyond_est: Duration::from_secs(10),
        });
        assert_eq!(cf_over.cap, Some(50));

        // Auto large with narrowed == auto_cap vs auto_cap + 1, and unavailable == auto_cap vs auto_cap + 1.
        let auto_n_eq = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::Auto,
            explicit_cap: None,
            scoped_mutants: 5,
            all_beyond_mutants: 300,
            narrowed_beyond_mutants: Some(DEFAULT_MAX_WEAKENED_MUTANTS),
            all_beyond_est: Duration::from_secs(10),
        });
        assert!(auto_n_eq.prioritize_changed_fns);
        assert_eq!(auto_n_eq.cap, Some(DEFAULT_MAX_WEAKENED_MUTANTS));

        let auto_n_over = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::Auto,
            explicit_cap: None,
            scoped_mutants: 5,
            all_beyond_mutants: 300,
            narrowed_beyond_mutants: Some(DEFAULT_MAX_WEAKENED_MUTANTS + 1),
            all_beyond_est: Duration::from_secs(10),
        });
        assert!(auto_n_over.prioritize_changed_fns);
        assert_eq!(auto_n_over.cap, Some(DEFAULT_MAX_WEAKENED_MUTANTS));

        let auto_u_eq = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::Auto,
            explicit_cap: None,
            scoped_mutants: 5,
            all_beyond_mutants: DEFAULT_MAX_WEAKENED_MUTANTS,
            narrowed_beyond_mutants: None,
            all_beyond_est: Duration::from_secs(10),
        });
        assert_eq!(auto_u_eq.cap, None);

        let auto_u_over = decide_weakened_plan(WeakenedPlanInput {
            mode: WeakenedTestsMode::Auto,
            explicit_cap: None,
            scoped_mutants: 5,
            all_beyond_mutants: DEFAULT_MAX_WEAKENED_MUTANTS + 1,
            narrowed_beyond_mutants: None,
            all_beyond_est: Duration::from_secs(10),
        });
        assert_eq!(auto_u_over.cap, Some(DEFAULT_MAX_WEAKENED_MUTANTS));
    }

    #[test]
    fn regression_unicode_name_deleted_helper_and_macro_export() {
        // Unicode test names must never panic when matching.
        let unicode = BTreeSet::from(["é".to_string()]);
        assert!(!test_name_matches_changed("tests::éclair", &unicode));
        assert!(test_name_matches_changed("tests::é", &unicode));
        assert!(test_name_matches_changed("tests::é::case_1", &unicode));

        // Replacing the closing brace of `alpha` + a sibling `helper` must NOT qualify as inside `alpha`.
        let after_swallow = "\
#[cfg(test)]
mod tests {
    #[test]
    fn alpha() {
        assert!(true);
    }
}
";
        let old_with_helper =
            "        assert!(true);\n    }\n    fn helper() -> i32 {\n        1\n";
        let swallow_hunk = hunk_at(5, 1, old_with_helper, "        assert!(true);\n");
        assert_eq!(
            changed_test_fn_suffixes(after_swallow, &[swallow_hunk]),
            None
        );

        // `#[macro_export]` inside a test fn body can affect other tests -> must return None.
        let macro_src = "\
#[cfg(test)]
mod tests {
    #[test]
    fn alpha() {
        #[macro_export]
        macro_rules! shared_check {
            ($x:expr) => { assert!($x >= 1); };
        }
        shared_check!(1);
    }
}
";
        let macro_hunk = hunk_at(
            7,
            1,
            "            ($x:expr) => { assert!($x >= 2); };\n",
            "            ($x:expr) => { assert!($x >= 1); };\n",
        );
        assert_eq!(changed_test_fn_suffixes(macro_src, &[macro_hunk]), None);

        // `#[cfg_attr(..., macro_export)]` inside a test fn body must also return None.
        let cfg_macro_src = "\
#[cfg(test)]
mod tests {
    #[test]
    fn alpha() {
        #[cfg_attr(test, macro_export)]
        macro_rules! shared_check {
            ($x:expr) => { assert!($x >= 1); };
        }
        shared_check!(1);
    }
}
";
        let cfg_macro_hunk = hunk_at(
            7,
            1,
            "            ($x:expr) => { assert!($x >= 2); };\n",
            "            ($x:expr) => { assert!($x >= 1); };\n",
        );
        assert_eq!(
            changed_test_fn_suffixes(cfg_macro_src, &[cfg_macro_hunk]),
            None
        );
    }
}
