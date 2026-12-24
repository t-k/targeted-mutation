//! The public names of the mutations, for `--rule`, `--exclude-rule` and `--list-rules`.
//!
//! The names are shared by the TMT tools: two tools that make the same change use the same
//! name. A mutant can have two names here. `x < 5` turned into `x <= 5` adds equality
//! (`comparison-boundary`), and it is also the bound moved by one (`integer-threshold`):
//! the two are one program. Selecting either name selects it, and leaving out either one
//! leaves it out.

use std::collections::BTreeSet;

use anyhow::{Result, bail};

use crate::instrument::{ArithOp, LiteralSide, Site, SiteKind, SourceMutant};
use crate::plan::{CmpOp, Mutation};

/// The rule that undoes one change of those since `--since`.
pub const PR_REVERT: &str = "pr-revert";

/// The rules that a `--source-only` run has no mutants of.
const PROBES_ONLY: &[&str] = &["comparison-margin", "float-literal", "logical-operand"];

/// Every rule with what it does, in the order of `--list-rules`.
pub const RULES: &[(&str, &str)] = &[
    (
        "comparison-boundary",
        "add or remove equality in an ordering comparison (`a < b` -> `a <= b`)",
    ),
    (
        "comparison-negation",
        "negate a comparison (`a < b` -> `a >= b`)",
    ),
    (
        "comparison-operator",
        "exchange `<` or `>` with each other or with `==`",
    ),
    (
        "integer-threshold",
        "move an integer literal that a value is compared with (`age >= 18` -> `age >= 17`)",
    ),
    (
        "comparison-margin",
        "move a bound that is not a literal (`i < n` -> `i < n - 1`)",
    ),
    (
        "float-literal",
        "move a floating-point literal that a value is compared with",
    ),
    ("logical-operator", "exchange `&&` and `||`"),
    (
        "logical-operand",
        "drop one side of `&&` or `||` (`a && b` -> `a`)",
    ),
    (
        "condition-constant",
        "replace a comparison or a match guard by `true` or `false`",
    ),
    (
        "arithmetic-operator",
        "exchange an arithmetic operator (`a + b` -> `a - b`)",
    ),
    (
        "bitwise-operator",
        "exchange a bitwise operator or a shift (`a & b` -> `a | b`)",
    ),
    (
        "compound-assignment",
        "exchange the operator of an assignment (`a += b` -> `a -= b`)",
    ),
    ("unary-operator", "remove `!` or `-` (`!ready` -> `ready`)"),
    ("absolute-value", "drop `.abs()`"),
    ("extreme-swap", "exchange `.max(..)` and `.min(..)`"),
    ("clamp-bound", "drop one bound of `.clamp(low, high)`"),
    (
        "rounding-mode",
        "exchange `floor`, `ceil`, `round` and `trunc`",
    ),
    (
        "overflow-mode",
        "exchange `saturating_*` and `wrapping_*` arithmetic",
    ),
    (
        "byte-order",
        "exchange big-endian and little-endian conversions",
    ),
    (
        "bit-count",
        "exchange `leading_*` and `trailing_*` bit counts",
    ),
    (
        "division-order",
        "divide before multiplying in place of after it",
    ),
    ("sequence-end", "exchange `first()` and `last()`"),
    ("range-end", "exchange `a..b` and `a..=b`"),
    ("iterator-limit", "take or skip without the limit"),
    ("quantifier-swap", "exchange `.all(..)` and `.any(..)`"),
    (
        "position-swap",
        "exchange `.position(..)` and `.rposition(..)`",
    ),
    ("set-member", "drop one element of `[..].contains(..)`"),
    (
        "string-affix",
        "relax `starts_with` or `ends_with` to `contains`",
    ),
    (
        "string-replace-count",
        "replace the first match in place of all, or all in place of the first",
    ),
    ("string-trim", "trim another end of a string"),
    ("string-case", "compare without ignoring case"),
    (
        "string-length",
        "count the characters of a string in place of its bytes, or the bytes in place of the characters",
    ),
    ("bit-mask", "test a bit mask in another way"),
    (
        "argument-swap",
        "use another parameter or field of the same type",
    ),
    ("key-part", "leave one part out of a key"),
    (
        "return-value",
        "return another value of the same type (`n` -> `0`)",
    ),
    (
        "optional-empty",
        "return `None` in place of an optional value",
    ),
    ("match-arm", "remove an arm of a `match`"),
    (
        "struct-field",
        "leave a field out of a struct with a base (`..base`)",
    ),
    ("statement-remove", "remove a statement"),
    ("loop-control", "exchange `break` and `continue`"),
    (
        PR_REVERT,
        "put one change since `--since` back (needs `--rebuild` or `--source-only`)",
    ),
];

/// The rule that `name` is about. The older form with `/v1` at the end is accepted.
pub fn canonical(name: &str) -> Result<&'static str> {
    if name.is_empty() {
        bail!("a rule name must not be empty (see `--list-rules`)");
    }
    let bare = name.strip_suffix("/v1").unwrap_or(name);
    match RULES.iter().find(|(rule, _)| *rule == bare) {
        Some((rule, _)) => Ok(rule),
        None => {
            let shown = crate::report::quoted(name);
            bail!("unknown rule {shown} (see `--list-rules` for the names)")
        }
    }
}

/// The text of `--list-rules`: each line starts with a name, and what it does follows.
pub fn list() -> String {
    let width = RULES.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    RULES
        .iter()
        .map(|(name, what)| format!("{name:width$}  {what}\n"))
        .collect()
}

/// Which mutants a run is about: those of the rules in `include` (all where it is empty)
/// without those of a rule in `exclude`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuleFilter {
    include: BTreeSet<&'static str>,
    exclude: BTreeSet<&'static str>,
}

impl RuleFilter {
    /// Fails for a name that is no rule, and for a selection that leaves no rule: that run
    /// would look at nothing and succeed.
    pub fn new(include: &[String], exclude: &[String]) -> Result<RuleFilter> {
        let named = |names: &[String]| -> Result<BTreeSet<&'static str>> {
            names.iter().map(|name| canonical(name)).collect()
        };
        let filter = RuleFilter {
            include: named(include)?,
            exclude: named(exclude)?,
        };
        if !RULES.iter().any(|(rule, _)| filter.allows(&[rule])) {
            bail!("`--rule` and `--exclude-rule` together leave no rule");
        }
        Ok(filter)
    }

    pub fn is_active(&self) -> bool {
        !self.include.is_empty() || !self.exclude.is_empty()
    }

    /// Whether a rule was asked for by its name, and not left out again.
    pub fn names(&self, rule: &str) -> bool {
        self.include.contains(rule) && !self.exclude.contains(rule)
    }

    /// A rule asked for by its name whose mutants no change of the source makes: they are
    /// moves of a value by what the tests gave, or one side of a condition.
    pub fn first_that_needs_probes(&self) -> Option<&'static str> {
        (PROBES_ONLY.iter().copied()).find(|rule| self.names(rule))
    }

    pub fn included(&self) -> Vec<String> {
        self.include.iter().map(|rule| rule.to_string()).collect()
    }

    pub fn excluded(&self) -> Vec<String> {
        self.exclude.iter().map(|rule| rule.to_string()).collect()
    }

    /// Whether a mutant with these names is selected.
    pub fn allows(&self, rules: &[&str]) -> bool {
        (self.include.is_empty() || rules.iter().any(|rule| self.include.contains(rule)))
            && !rules.iter().any(|rule| self.exclude.contains(rule))
    }

    /// Whether the run looks at this mutant.
    pub(crate) fn selects(&self, site: &Site, mutation: Mutation) -> bool {
        !self.is_active() || self.allows(&rules_of(site, mutation))
    }

    /// Whether some mutant of the site can be one that the run looks at.
    pub(crate) fn may_select(&self, site: &Site) -> bool {
        !self.is_active()
            || possible(site)
                .into_iter()
                .any(|mutation| self.allows(&rules_of(site, mutation)))
    }

    /// The same for a site that is only looked at by building changes of its source, which
    /// are fewer than its probes: none puts `true` in place of a comparison.
    pub(crate) fn may_select_built(&self, site: &Site) -> bool {
        !self.is_active()
            || (crate::instrument::source_mutants(site).iter())
                .chain(&crate::instrument::source_boundary_mutant(site))
                .any(|mutant| self.allows(&rules_of_source(site, mutant)))
    }
}

/// The names of a mutant, the one that fits the way it is written first.
pub(crate) fn rules_of(site: &Site, mutation: Mutation) -> Vec<&'static str> {
    let one = match &site.kind {
        SiteKind::Cmp {
            op,
            lhs,
            rhs,
            literal,
            ..
        } => return comparison_rules(*op, lhs, rhs, *literal, mutation),
        SiteKind::Logic { .. } => match mutation {
            Mutation::LogicSwap => "logical-operator",
            _ => "logical-operand",
        },
        SiteKind::Arith { assign: true, .. } => "compound-assignment",
        SiteKind::Arith { op, .. } => match op {
            ArithOp::BitAnd | ArithOp::BitOr | ArithOp::BitXor | ArithOp::Shl | ArithOp::Shr => {
                "bitwise-operator"
            }
            ArithOp::Add | ArithOp::Sub | ArithOp::Mul | ArithOp::Div | ArithOp::Rem => {
                "arithmetic-operator"
            }
        },
        SiteKind::Not { .. } | SiteKind::Neg { .. } => "unary-operator",
        SiteKind::Return {
            option: Some(_), ..
        } => "optional-empty",
        SiteKind::Return { option: None, .. } => "return-value",
        SiteKind::MinMax { .. } => "extreme-swap",
        SiteKind::SliceEnd { .. } => "sequence-end",
        SiteKind::StrAffix { .. } => "string-affix",
        SiteKind::StrReplace { .. } => "string-replace-count",
        SiteKind::Clamp { .. } => "clamp-bound",
        SiteKind::Rounding { .. } => "rounding-mode",
        SiteKind::Quantifier { .. } => "quantifier-swap",
        SiteKind::Position { .. } => "position-swap",
        SiteKind::SaturatingArith { .. } => "overflow-mode",
        SiteKind::StrTrim { .. } => "string-trim",
        SiteKind::StrCaseEq { .. } => "string-case",
        SiteKind::Abs { .. } => "absolute-value",
        SiteKind::IterLimit { .. } => "iterator-limit",
        SiteKind::EndianSwap { .. } => "byte-order",
        SiteKind::BitCount { .. } => "bit-count",
        SiteKind::LoopCtrl { .. } => "loop-control",
        SiteKind::LiteralSet { .. } => "set-member",
        SiteKind::RangeContains { .. } | SiteKind::Range { .. } => "range-end",
        SiteKind::Arm { .. } => "match-arm",
        SiteKind::Guard { .. } => "condition-constant",
        SiteKind::Field { .. } => "struct-field",
        SiteKind::Stmt => "statement-remove",
        SiteKind::Body { value, .. } => match value.as_str() {
            "None" => "optional-empty",
            "()" => "statement-remove",
            _ => "return-value",
        },
    };
    vec![one]
}

fn comparison_rules(
    op: CmpOp,
    lhs: &str,
    rhs: &str,
    literal: LiteralSide,
    mutation: Mutation,
) -> Vec<&'static str> {
    let is_float = |text: &str| crate::report::float_literal(text).is_some();
    let has_float = is_float(lhs) || is_float(rhs);
    // To the parser `18_f32` is an integer with a suffix.
    let has_integer = !has_float && !matches!(literal, LiteralSide::None);
    // One name for a place: next to a literal no other kind of move is a mutant.
    let moved = if has_float {
        "float-literal"
    } else if has_integer {
        "integer-threshold"
    } else {
        "comparison-margin"
    };
    // `<` as `<=`: what it is on a literal too, where it also is the next number.
    let boundary = || {
        let mut names = vec!["comparison-boundary"];
        names.extend(has_integer.then_some(moved));
        names
    };
    match mutation {
        Mutation::Const(_) => vec!["condition-constant"],
        Mutation::Op(other) if Some(other) == op.flip_eq() => boundary(),
        Mutation::Op(other) if other != op.negated() => vec!["comparison-operator"],
        Mutation::Shift(by) if Some(by) == op.boundary_shift() => boundary(),
        Mutation::Shift(_) | Mutation::ShiftF(_) => vec![moved],
        _ => vec!["comparison-negation"],
    }
}

/// A mutation for each set of names that the mutants of the site can have.
fn possible(site: &Site) -> Vec<Mutation> {
    match &site.kind {
        SiteKind::Cmp { op, .. } => {
            let mut all = vec![Mutation::Const(true), Mutation::Negate];
            all.extend(op.mistaken_for().iter().copied().map(Mutation::Op));
            if let Some(flipped) = op.flip_eq() {
                all.extend([
                    Mutation::Op(flipped),
                    Mutation::Shift(1),
                    Mutation::Shift(-1),
                    Mutation::ShiftF(0.5),
                ]);
            }
            all
        }
        SiteKind::Logic { .. } => vec![Mutation::LogicSwap, Mutation::LogicDropRhs],
        // One name, whatever the mutant.
        _ => vec![Mutation::Delete],
    }
}

/// The names of a mutant that is a change of the source text.
pub(crate) fn rules_of_source(site: &Site, mutant: &SourceMutant) -> Vec<&'static str> {
    let mutation = match &site.kind {
        SiteKind::Cmp { .. } => CmpOp::ALL
            .into_iter()
            .find(|op| op.symbol() == mutant.into)
            .map_or(Mutation::Negate, Mutation::Op),
        SiteKind::Logic { .. } => Mutation::LogicSwap,
        _ => Mutation::Delete,
    };
    rules_of(site, mutation)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn names_are_distinct_and_written_alike() {
        let mut seen = BTreeSet::new();
        for (name, what) in RULES {
            assert!(seen.insert(name), "{name} is listed twice");
            assert!(
                name.split('-')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase())),
                "{name}"
            );
            assert!(!what.is_empty() && !what.contains('\n'), "{name}");
        }
    }

    #[test]
    fn the_list_starts_each_line_with_a_name() {
        let list = list();
        let names: Vec<&str> = list
            .lines()
            .map(|line| line.split_whitespace().next().unwrap())
            .collect();
        let expected: Vec<&str> = RULES.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, expected);
        assert!(!list.contains("/v1") && list.ends_with('\n'));
    }

    #[test]
    fn a_name_is_a_rule_or_an_error() {
        assert_eq!(canonical("match-arm").unwrap(), "match-arm");
        assert_eq!(canonical("match-arm/v1").unwrap(), "match-arm");
        for wrong in [
            "",
            "/v1",
            "match-arm/v2",
            "match-arm/v1/v1",
            "Match-Arm",
            "match_arm",
            " match-arm",
            "match-arm,set-member",
            "*",
        ] {
            assert!(canonical(wrong).is_err(), "{wrong:?}");
        }
        let message = canonical("a\u{1b}[31m`\n").unwrap_err().to_string();
        assert!(!message.contains(['\u{1b}', '\n']), "{message:?}");
    }

    #[test]
    fn a_filter_includes_then_excludes() {
        let all = RuleFilter::new(&[], &[]).unwrap();
        assert!(!all.is_active() && all.allows(&["match-arm"]) && !all.names("match-arm"));

        let one = RuleFilter::new(&strings(&["match-arm/v1", "match-arm"]), &[]).unwrap();
        assert!(one.is_active() && one.names("match-arm"));
        assert_eq!(one.included(), ["match-arm"]);
        assert!(one.allows(&["match-arm"]) && !one.allows(&["set-member"]));

        let but = RuleFilter::new(&[], &strings(&["match-arm"])).unwrap();
        assert!(but.is_active() && !but.names("set-member"));
        assert_eq!(but.excluded(), ["match-arm"]);
        assert!(!but.allows(&["match-arm"]) && but.allows(&["set-member"]));

        // A mutant with two names is selected by either one, and left out by either one.
        let two = ["comparison-boundary", "integer-threshold"];
        for name in two {
            assert!(
                RuleFilter::new(&strings(&[name]), &[])
                    .unwrap()
                    .allows(&two)
            );
            assert!(
                !RuleFilter::new(&[], &strings(&[name]))
                    .unwrap()
                    .allows(&two)
            );
        }

        // Excluding wins, and a selection of nothing is an error.
        let names = strings(&["match-arm"]);
        assert!(RuleFilter::new(&names, &names).is_err());
        let every: Vec<String> = RULES.iter().map(|(name, _)| name.to_string()).collect();
        assert!(RuleFilter::new(&[], &every).is_err());
        assert!(RuleFilter::new(&strings(&["nothing"]), &[]).is_err());
        assert!(RuleFilter::new(&[], &strings(&["nothing"])).is_err());
    }

    fn sites(source: &str) -> Vec<Site> {
        let found = crate::instrument::discover(source, 0).expect("the source parses");
        found.sites.into_iter().chain(found.rebuild_sites).collect()
    }

    fn comparison(source: &str) -> Site {
        sites(source)
            .into_iter()
            .find(|site| matches!(site.kind, SiteKind::Cmp { .. }))
            .expect("a comparison")
    }

    /// What is refused with `--source-only` has no mutant there, and every other rule for
    /// a comparison or a condition has one.
    #[test]
    fn a_rule_only_for_probes_has_no_mutant_in_the_source() {
        let mut built = BTreeSet::new();
        for source in [
            "fn f(a: u32) -> bool { a >= 18 && a < 90 }",
            "fn f(a: u32, n: u32) -> bool { a < n || a == 3 }",
            "fn f(a: f64) -> bool { a < 0.5 }",
        ] {
            for site in sites(source) {
                for mutant in crate::instrument::source_mutants(&site) {
                    built.extend(rules_of_source(&site, &mutant));
                }
            }
        }
        for rule in [
            "comparison-boundary",
            "comparison-negation",
            "comparison-operator",
            "integer-threshold",
            "logical-operator",
        ] {
            assert!(built.contains(rule), "{rule}: {built:?}");
        }
        for rule in PROBES_ONLY {
            assert!(!built.contains(rule), "{rule}");
            let filter = RuleFilter::new(&strings(&["match-arm", rule]), &[]).unwrap();
            assert_eq!(filter.first_that_needs_probes(), Some(*rule));
        }
        let asked = strings(&["match-arm", "float-literal"]);
        let others = RuleFilter::new(&asked, &strings(PROBES_ONLY)).unwrap();
        assert_eq!(others.first_that_needs_probes(), None);
    }

    /// What is built of a site decides whether it is looked at where nothing else is done.
    #[test]
    fn a_built_site_is_selected_for_the_changes_of_its_source_alone() {
        let selected = |site: &Site, rule: &str| {
            let filter = RuleFilter::new(&strings(&[rule]), &[]).unwrap();
            (filter.may_select(site), filter.may_select_built(site))
        };
        for op in ["<", "<=", ">", ">=", "==", "!="] {
            let site = comparison(&format!("fn f(a: u32) -> bool {{ a {op} 18 }}"));
            assert_eq!(selected(&site, "condition-constant"), (true, false), "{op}");
            // `<` as `>=` is a probe only.
            let negated = selected(&site, "comparison-negation");
            assert_eq!(negated, (true, !matches!(op, "<" | ">")), "{op}");
            assert_eq!(selected(&site, "match-arm"), (false, false), "{op}");
            // `<=` as `<` is built too.
            let ordering = !matches!(op, "==" | "!=");
            let boundary = selected(&site, "comparison-boundary");
            assert_eq!(boundary, (ordering, ordering), "{op}");
            assert!(RuleFilter::default().may_select_built(&site));
        }
        let guard = sites("fn f(a: u32) -> u32 { match a { n if n > 1 => 1, _ => 2 } }")
            .into_iter()
            .find(|site| matches!(site.kind, SiteKind::Guard { .. }))
            .expect("a guard");
        assert_eq!(selected(&guard, "condition-constant"), (true, true));
    }

    #[test]
    fn only_a_float_literal_is_a_site_of_its_rule() {
        let selected = |source: &str, rule: &str| {
            let filter = RuleFilter::new(&strings(&[rule]), &[]).unwrap();
            filter.may_select(&comparison(source))
        };
        for (source, float) in [
            ("fn f(a: u32) -> bool { a >= 18 }", false),
            ("fn f(a: i32) -> bool { a > -18 }", false),
            ("fn f(a: u32) -> bool { 18 <= a }", false),
            ("fn f(a: u32) -> bool { a >= 18u32 }", false),
            ("fn f(a: f64) -> bool { a >= 18.0 }", true),
            ("fn f(a: f64) -> bool { a > -18e0 }", true),
            ("fn f(a: f32) -> bool { 18_f32 <= a }", true),
            ("fn f(a: f64) -> bool { a < (0.5) }", true),
            ("fn f(a: f32) -> bool { a < (-0.5_f32) }", true),
            ("fn f(a: f64) -> bool { a < - 0.5 }", true),
            ("fn f(a: f64) -> bool { a < -((5e-1)) }", true),
            ("fn f(a: f64) -> bool { (18_f64) <= a }", true),
            ("fn f(a: i32) -> bool { a < (- 18) }", false),
        ] {
            assert_eq!(selected(source, "float-literal"), float, "{source}");
            assert_eq!(selected(source, "integer-threshold"), !float, "{source}");
            // Either literal has a rule of its own.
            assert!(!selected(source, "comparison-margin"), "{source}");
        }
    }

    /// The names that the mutants of `source` have.
    fn names_in(source: &str) -> BTreeSet<&'static str> {
        let mut names = BTreeSet::new();
        for site in sites(source) {
            let all = RuleFilter::default();
            assert!(all.may_select(&site));
            let of_site: BTreeSet<&str> = (possible(&site).into_iter())
                .flat_map(|mutation| rules_of(&site, mutation))
                .collect();
            for mutant in crate::instrument::source_mutants(&site) {
                let of_mutant = rules_of_source(&site, &mutant);
                for name in &of_mutant {
                    // A file without a possible mutant is not looked at, so what is
                    // possible has to have every name.
                    assert!(of_site.contains(name), "{name} in {source}");
                }
                let filter = RuleFilter::new(&strings(&of_mutant[..1]), &[]).unwrap();
                assert!(filter.may_select(&site), "{source}");
                let without = RuleFilter::new(&[], &strings(&of_mutant)).unwrap();
                assert!(!without.may_select(&site) || of_site.len() > of_mutant.len());
                let other = RuleFilter::new(&strings(&[PR_REVERT]), &[]).unwrap();
                assert!(!other.may_select(&site), "{source}");
            }
            names.extend(of_site);
        }
        for name in &names {
            assert_eq!(canonical(name).unwrap(), *name);
        }
        names
    }

    #[test]
    fn code_has_the_rules_that_the_list_promises() {
        for (body, expected) in [
            (
                "fn f(a: u32) -> bool { a >= 18 }",
                &[
                    "comparison-boundary",
                    "comparison-negation",
                    "condition-constant",
                    "integer-threshold",
                ][..],
            ),
            ("fn f(a: u32) -> bool { a < 18 }", &["comparison-operator"]),
            (
                "fn f(a: u32, n: u32) -> bool { a < n }",
                &["comparison-boundary", "comparison-margin"],
            ),
            ("fn f(a: f64) -> bool { a < 0.5 }", &["float-literal"]),
            ("fn f(a: f64) -> bool { 0.5 < a }", &["float-literal"]),
            (
                "fn f(a: u8) -> Option<u8> { let b = a; g(b) }",
                &["optional-empty"],
            ),
            ("fn f(a: u8) { g(a); }", &["statement-remove"]),
            (
                "fn f(a: bool, b: bool) -> bool { a && b }",
                &["logical-operand", "logical-operator"],
            ),
            (
                "fn f(a: u32, b: u32) -> u32 { a + b }",
                &["arithmetic-operator"],
            ),
            (
                "fn f(a: u32, b: u32) -> u32 { a & b }",
                &["bitwise-operator"],
            ),
            ("fn f(a: u32) -> u32 { a << 2 }", &["bitwise-operator"]),
            ("fn f(a: &mut u32) { *a += 2; }", &["compound-assignment"]),
            ("fn f(a: &mut u32) { *a |= 2; }", &["compound-assignment"]),
            ("fn f(a: bool) -> bool { !a }", &["unary-operator"]),
            ("fn f(a: i32) -> i32 { -a }", &["unary-operator"]),
            ("fn f(a: i32) -> i32 { a.abs() }", &["absolute-value"]),
            (
                "fn f(a: i32, b: i32) -> i32 { a.max(b) }",
                &["extreme-swap"],
            ),
            ("fn f(a: i32) -> i32 { a.clamp(1, 9) }", &["clamp-bound"]),
            ("fn f(a: f64) -> f64 { a.floor() }", &["rounding-mode"]),
            (
                "fn f(a: u8, b: u8) -> u8 { a.saturating_add(b) }",
                &["overflow-mode"],
            ),
            (
                "fn f(a: u32) -> [u8; 4] { a.to_be_bytes() }",
                &["byte-order"],
            ),
            ("fn f(a: u32) -> u32 { a.leading_zeros() }", &["bit-count"]),
            (
                "fn f(a: &[u8]) -> Option<&u8> { a.first() }",
                &["sequence-end"],
            ),
            (
                "fn f(a: &[u8]) -> bool { a.iter().all(|x| *x > 3) }",
                &["quantifier-swap"],
            ),
            (
                "fn f(a: u8) -> bool { [1, 2, 3].contains(&a) }",
                &["set-member"],
            ),
            (
                "fn f(a: &str) -> bool { a.starts_with(\"x\") }",
                &["string-affix"],
            ),
            (
                "fn f(a: u8) -> u8 { match a { 1 => 2, 3 => 4, _ => 5 } }",
                &["match-arm"],
            ),
            (
                "fn f(a: u8) -> u8 { match a { n if n > 3 => 2, _ => 5 } }",
                &["condition-constant"],
            ),
            (
                "fn f() { for i in 0..9u8 { if i > 3 { break; } g(i); } }",
                &["loop-control"],
            ),
        ] {
            let names = names_in(body);
            for name in expected {
                assert!(names.contains(name), "{name} not in {names:?} for {body}");
            }
        }
    }

    #[test]
    fn a_comparison_mutant_has_the_name_of_what_it_changes() {
        use Mutation::{Const, Negate, Op, Shift, ShiftF};
        let literal = comparison("fn f(a: u32) -> bool { a < 18 }");
        let variable = comparison("fn f(a: u32, n: u32) -> bool { a < n }");
        let float = comparison("fn f(a: f64) -> bool { a < 0.5 }");
        let suffixed = comparison("fn f(a: f32) -> bool { a < 18_f32 }");
        for (site, mutation, names) in [
            // `a < 19` and `a <= 18` are one program.
            (
                &literal,
                Shift(1),
                &["comparison-boundary", "integer-threshold"][..],
            ),
            (
                &literal,
                Op(CmpOp::Le),
                &["comparison-boundary", "integer-threshold"],
            ),
            (&literal, Shift(-1), &["integer-threshold"]),
            (&literal, Shift(7), &["integer-threshold"]),
            (&variable, Shift(1), &["comparison-boundary"]),
            (&variable, Op(CmpOp::Le), &["comparison-boundary"]),
            (&variable, Shift(-1), &["comparison-margin"]),
            (&variable, Negate, &["comparison-negation"]),
            (&variable, Op(CmpOp::Ge), &["comparison-negation"]),
            (&variable, Op(CmpOp::Eq), &["comparison-operator"]),
            (&variable, Op(CmpOp::Gt), &["comparison-operator"]),
            (&variable, Const(true), &["condition-constant"]),
            (&float, ShiftF(0.25), &["float-literal"]),
            (&suffixed, ShiftF(0.25), &["float-literal"]),
            // For floats the bound moved by one is another program.
            (&float, Op(CmpOp::Le), &["comparison-boundary"]),
            (&suffixed, Op(CmpOp::Le), &["comparison-boundary"]),
        ] {
            assert_eq!(rules_of(site, mutation), names, "{mutation:?}");
        }
    }
}
