//! Trace-driven mutation planning, job execution, timeout confirmation, and sharding.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::checkpoint::Phase;
use crate::instrument::{self, Fixed, LiteralSide, Site, SiteKind};
use crate::plan::{self, Mutation, Obs};
use crate::progress::{self, track_workers};
use crate::propagation::{self, Change};
use crate::report::{self, EffectsMissing, Finding};
use crate::trace::{Trace, TypeBounds};

use super::*;

pub(super) struct Session {
    /// The mutation rules that the run is about.
    pub(super) rules: crate::rules::RuleFilter,
    pub(super) progress: bool,
    pub(super) serial_timeout_rechecks: bool,
    pub(super) package_dir: PathBuf,
    pub(super) binaries: Vec<TestBinary>,
}

/// One mutant and the tests it has to face, per test binary.
pub(super) struct Job {
    pub(super) site: u32,
    pub(super) mutation: Mutation,
    /// `(index of the binary, tests to run or None for all of them)`.
    pub(super) tests: Vec<(usize, Option<Vec<String>>)>,
}

// Jobs are appended in the same order as the numbered probe sites.
pub(super) fn jobs_for_site(jobs: &[Job], site: u32) -> std::ops::Range<usize> {
    let first = jobs.partition_point(|job| job.site < site);
    let count = jobs[first..].partition_point(|job| job.site == site);
    first..first + count
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct JobResult {
    pub(super) first_pass_timeout: bool,
    pub(super) unconfirmed_timeout: bool,
    /// The tests the mutant passed, when it passed all of them.
    pub(super) survived: Option<Vec<String>>,
    pub(super) timed_out: bool,
    /// The mutant could not be run as what it is: neither found out nor passed.
    pub(super) unable: bool,
    /// Only an unresolved live job can have this reason. It is never checkpointed.
    #[serde(skip)]
    pub(super) external_kill: bool,
    /// The run that timed out is taken for one that computes for ever: see
    /// [`TestBinary::computed_all_along`]. Only of use until the timeout is confirmed.
    #[serde(skip)]
    pub(super) spent: bool,
}

/// How a mutant is run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Attempt {
    /// How many run at the same time.
    pub(super) sharing: usize,
    /// It is run again because it timed out: with the whole limit, whatever runs beside it.
    pub(super) confirming: bool,
}

impl Attempt {
    pub(super) fn first(sharing: usize) -> Self {
        Self {
            sharing,
            confirming: false,
        }
    }

    pub(super) fn confirming(sharing: usize) -> Self {
        Self {
            sharing,
            confirming: true,
        }
    }
}

/// What the re-runs say of a survivor the trace predicted.
#[derive(Debug, PartialEq)]
pub(super) enum Prediction {
    /// Every re-run passed all the tests.
    Confirmed,
    /// A re-run was found out by the tests: the trace did not see everything.
    Refuted,
    /// No re-run was found out, and one could not be run or was only stopped by a time
    /// limit that was not confirmed: neither a finding nor a contradiction.
    Unknown,
}

impl Prediction {
    pub(super) fn of<'a>(runs: impl Iterator<Item = &'a JobResult>) -> Prediction {
        let mut verdict = Prediction::Confirmed;
        for run in runs {
            if run.unable || run.unconfirmed_timeout {
                verdict = Prediction::Unknown;
            } else if run.survived.is_none() {
                return Prediction::Refuted;
            }
        }
        verdict
    }
}

impl report::TimeoutRechecks {
    pub(super) fn include(&mut self, result: &JobResult) {
        if result.first_pass_timeout {
            self.first_pass += 1;
            if result.unconfirmed_timeout || result.unable {
                self.unconfirmed += 1;
            } else if result.timed_out {
                self.confirmed += 1;
            } else {
                self.recovered += 1;
            }
        }
    }
}

impl JobResult {
    pub(super) fn not_evaluated() -> Self {
        Self {
            external_kill: false,
            first_pass_timeout: false,
            unconfirmed_timeout: false,
            survived: None,
            timed_out: false,
            unable: true,
            spent: false,
        }
    }

    pub(super) fn progress_outcome(&self) -> progress::Outcome {
        if self.unable {
            progress::Outcome::Unable
        } else if self.timed_out {
            progress::Outcome::TimedOut
        } else if self.survived.is_some() {
            progress::Outcome::Survived
        } else {
            progress::Outcome::Failed
        }
    }
}

/// The tests of one binary whose observations satisfy `pick`.
pub(super) fn tests_where<T>(
    per_test: Option<&BTreeMap<String, T>>,
    pick: impl Fn(&T) -> bool,
) -> BTreeSet<String> {
    per_test
        .into_iter()
        .flatten()
        .filter(|(_, obs)| pick(obs))
        .map(|(test, _)| test.clone())
        .collect()
}

pub(super) type InfectedTests<'a> = Box<dyn Fn(&TestBinary, Mutation) -> BTreeSet<String> + 'a>;
pub(super) type ReachingTests<'a> = Box<dyn Fn(&TestBinary) -> BTreeSet<String> + 'a>;

/// A predicted survivor.
pub(super) struct PlannedGap {
    pub(super) finding: Finding,
    /// Mutations to confirm the prediction with.
    pub(super) survivors: Vec<Mutation>,
    /// The gap says nothing more than "the expression in this byte range had one value in
    /// every test". If that expression is a site of its own that already says so, the
    /// gap is not reported a second time.
    pub(super) constant_expr: Option<(usize, usize)>,
}

/// The byte range of an operand without the parentheses and spaces around it.
pub(super) fn core_range(start: usize, text: &str) -> (usize, usize) {
    let (mut from, mut to) = (0, text.len());
    loop {
        let inner = &text[from..to];
        let trimmed = inner.trim();
        from += inner.len() - inner.trim_start().len();
        to = from + trimmed.len();
        let wrapped = trimmed.starts_with('(') && trimmed.ends_with(')') && {
            // The first parenthesis must be the one the last closes: `(a) && (b)` is not wrapped.
            let mut depth = 0usize;
            trimmed.char_indices().all(|(i, c)| {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                depth > 0 || i == trimmed.len() - 1
            })
        };
        if !wrapped {
            return (start + from, start + to);
        }
        from += 1;
        to -= 1;
    }
}

/// What the planner decided for one site.
pub(super) struct SitePlan<'a> {
    /// Predicted survivors: the finding to report and the mutations to confirm it with.
    pub(super) gaps: Vec<PlannedGap>,
    /// The comparison cannot have another outcome within its operand types. A function
    /// or condition built on it is constant for a reason no test can change.
    pub(super) cannot_differ: bool,
    /// The expression had a single value in every test.
    pub(super) constant: bool,
    /// For `&&` / `||`, every observed evaluation produced a boolean value where
    /// `a && b == a || b`: if `LogicSwap` survives, it is a redundant constant survivor
    /// rather than an assertion gap.
    pub(super) redundant_logic_swap: bool,
    /// Mutations some test observes differently.
    pub(super) run: Vec<Mutation>,
    /// Tests of a binary whose execution the mutation can change.
    pub(super) infected: InfectedTests<'a>,
    /// Tests of a binary that execute the site at all.
    pub(super) reaching: ReachingTests<'a>,
}

pub(super) enum Planned<'a> {
    Unreached,
    /// Reached, and its mutant cannot be run as a probe here: said, not passed over.
    NotEvaluated,
    /// Reached, but nothing to mutate (operands that are not numbers).
    Nothing,
    Plan(SitePlan<'a>),
}

/// A predicted survivor with the jobs that confirm it and the expression it calls constant.
pub(super) type ConfirmedGap = (Finding, Vec<usize>, Option<(usize, usize)>);

/// A site with its jobs: indices into the job list.
pub(super) struct SiteWork<'a> {
    pub(super) file: &'a str,
    pub(super) site: &'a Site,
    pub(super) gaps: Vec<ConfirmedGap>,
    pub(super) constant: bool,
    pub(super) cannot_differ: bool,
    pub(super) redundant_logic_swap: bool,
    pub(super) runs: Vec<(Mutation, usize)>,
}

/// The trace of a surviving mutant's traced run, if it can be compared with the baseline:
/// the run passed (otherwise it is not the run seen before), and its trace was read and
/// parses whole. A trace that is missing, cannot be read, is empty, has a malformed line
/// or a last line without its newline (cut short by a write that did not finish) has
/// lost observations, and comparing
/// it would report every site the baseline saw as no longer run. The baseline's own
/// trace is held to the same standard (`malformed_lines` fails it).
pub(super) fn mutated_effects(
    outcome: Outcome,
    read: std::io::Result<String>,
) -> std::result::Result<Trace, EffectsMissing> {
    match outcome {
        Outcome::Pass => {}
        Outcome::Fail => return Err(EffectsMissing::TestFailed),
        Outcome::Timeout => return Err(EffectsMissing::Timeout),
        Outcome::Unable | Outcome::ExternalKill => return Err(EffectsMissing::Unable),
    }
    // An empty trace is also what a run leaves that reached nothing but the mutated
    // site (whose probe does not record): not comparing it can only leave a change
    // unreported, where comparing a lost one would report changes that did not happen.
    // Every record ends with a newline: a last line without one was cut short, even
    // where what is left of it parses (`12` cut to `1`).
    let text = read
        .ok()
        .filter(|text| text.ends_with('\n') && !text.trim().is_empty())
        .ok_or(EffectsMissing::IncompleteTrace)?;
    let trace = Trace::parse(&text);
    if trace.malformed_lines > 0 {
        return Err(EffectsMissing::IncompleteTrace);
    }
    Ok(trace)
}

impl Session {
    pub(super) fn note(&self, text: &str) {
        if self.progress {
            eprintln!("tmt: {}", report::sanitize_inline(text));
        }
    }

    /// The types of the operands of a comparison, where every binary that recorded them
    /// agrees (a type can be another under `cfg(test)`).
    fn operand_types(&self, site: u32) -> Option<&TypeBounds> {
        let mut recorded = self
            .binaries
            .iter()
            .filter_map(|b| b.trace.bounds.get(&site));
        recorded
            .next()
            .filter(|first| recorded.all(|other| other == *first))
    }

    /// Why the operands of a site can only be what the tests gave it, if that is so.
    /// `known` is what its file says, which cannot tell a `static mut` or a `size_of` that
    /// another file defines (`not_constant`) from a constant or the standard library's.
    pub(super) fn fixed_operands(
        &self,
        site: &Site,
        known: Option<Fixed>,
        not_constant: &BTreeSet<String>,
    ) -> Option<Fixed> {
        match known {
            Some(Fixed::Bits | Fixed::Sizes) => {
                // `mem::size_of` is not one that a file imports with `*`, unless `mem` is.
                let text =
                    (site.text.replace("mem::size_of", "mem ")).replace("mem::align_of", "mem ");
                let changes = text
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .any(|name| not_constant.contains(name));
                known.filter(|_| !changes)
            }
            Some(Fixed::OpenTypes | Fixed::NoData) => None,
            None => {
                let mut reached = (self.binaries.iter())
                    .filter(|bin| bin.trace.cmp.contains_key(&site.id))
                    .peekable();
                (reached.peek().is_some()
                    && reached.all(|bin| bin.trace.no_data.contains(&site.id)))
                .then_some(Fixed::NoData)
            }
        }
    }

    /// The type of what is compared with a literal. A literal without a suffix has the
    /// type that the compiler inferred: only the tests' run says that it is an `f32`.
    fn compared_type(&self, site: &Site) -> Option<report::Compared> {
        let SiteKind::Cmp { literal, .. } = &site.kind else {
            return None;
        };
        // Two numbers that differ as `f32` differ as `f64` too: one binary is enough.
        if (self.binaries.iter()).any(|bin| bin.trace.single.contains(&site.id)) {
            return Some(report::Compared::Single);
        }
        let types = self.operand_types(site.id)?;
        match literal {
            LiteralSide::Rhs(_) => Some(report::Compared::Integer(types.lhs)),
            LiteralSide::Lhs(_) => Some(report::Compared::Integer(types.rhs)),
            LiteralSide::None => None,
        }
    }

    /// A mutant as findings show it: see [`report::describe_within`].
    pub(super) fn describe(&self, site: &Site, mutation: Mutation) -> String {
        report::describe_within(site, mutation, self.compared_type(site))
    }

    /// A mutant as findings show it, and as the source alone describes it.
    pub(super) fn names_of(&self, site: &Site, mutation: Mutation) -> (String, String) {
        (
            self.describe(site, mutation),
            report::describe(site, mutation),
        )
    }

    pub(super) fn merged<T: Default + Copy>(
        &self,
        select: impl Fn(&Trace) -> Option<&BTreeMap<String, T>>,
        merge: impl Fn(&mut T, &T),
    ) -> T {
        let mut all = T::default();
        for obs in self
            .binaries
            .iter()
            .filter_map(|b| select(&b.trace))
            .flat_map(|t| t.values())
        {
            merge(&mut all, obs);
        }
        all
    }

    /// Plans a site: what the run is to do there, for the rules it is about.
    ///
    /// `primitive` says of a byte range of the file whether it is an arithmetic
    /// operation that was run on primitive numbers.
    /// `cast_bounds` returns the runtime-observed `[min, max]` bounds of a cast source
    /// expression at `(start, end)` when every test binary agreed on its primitive type.
    pub(super) fn plan<'a>(
        &'a self,
        file: &str,
        site: &'a Site,
        verify: bool,
        primitive: &dyn Fn(usize, usize) -> bool,
        primitive_cmp: &dyn Fn(usize, usize) -> bool,
        cast_bounds: &dyn Fn(usize, usize) -> Option<(i128, i128)>,
    ) -> Planned<'a> {
        let mut plan =
            match self.plan_site(file, site, verify, primitive, primitive_cmp, cast_bounds) {
                Planned::Plan(plan) => plan,
                other => return other,
            };
        if self.rules.is_active() {
            let gaps = plan.gaps.len();
            plan.gaps.retain(|gap| {
                (gap.survivors.iter()).all(|mutation| self.rules.selects(site, *mutation))
            });
            plan.run
                .retain(|mutation| self.rules.selects(site, *mutation));
            // What says that the expression is constant is not reported: what else says
            // so must not be left out as a repetition of it.
            if plan.gaps.len() < gaps {
                plan.constant = false;
                // A swap that changed no value in the tests: what the operands' gaps
                // said for it, it has to say itself.
                if std::mem::take(&mut plan.redundant_logic_swap)
                    && plan.run.contains(&Mutation::LogicSwap)
                {
                    plan.run.retain(|mutation| *mutation != Mutation::LogicSwap);
                    plan.gaps
                        .extend(report::logic_swap_gap_finding(file, site, verify).map(
                            |finding| PlannedGap {
                                finding,
                                survivors: vec![Mutation::LogicSwap],
                                constant_expr: None,
                            },
                        ));
                }
            }
        }
        Planned::Plan(plan)
    }

    fn plan_site<'a>(
        &'a self,
        file: &str,
        site: &'a Site,
        verify: bool,
        primitive: &dyn Fn(usize, usize) -> bool,
        primitive_cmp: &dyn Fn(usize, usize) -> bool,
        cast_bounds: &dyn Fn(usize, usize) -> Option<(i128, i128)>,
    ) -> Planned<'a> {
        let id = site.id;
        let reach_plan = |mutation: Mutation| SitePlan {
            gaps: vec![],
            constant: false,
            cannot_differ: false,
            redundant_logic_swap: false,
            run: vec![mutation],
            infected: Box::new(move |bin, _| bin.trace.reach.get(&id).cloned().unwrap_or_default()),
            reaching: Box::new(move |bin| bin.trace.reach.get(&id).cloned().unwrap_or_default()),
        };
        let reached = || {
            self.binaries
                .iter()
                .any(|b| b.trace.reach.contains_key(&id))
        };
        Planned::Plan(match &site.kind {
            SiteKind::Stmt
            | SiteKind::Neg { .. }
            | SiteKind::Field { .. }
            | SiteKind::Body { .. }
                if reached() =>
            {
                reach_plan(Mutation::Delete)
            }
            SiteKind::Stmt
            | SiteKind::Neg { .. }
            | SiteKind::Field { .. }
            | SiteKind::Body { .. } => return Planned::Unreached,
            SiteKind::Guard { can_be_false } => {
                let can_be_false = *can_be_false;
                let allowed = move |m: &Mutation| can_be_false || *m != Mutation::Const(false);
                let merged = self.merged(|t| t.returns.get(&id), plan::ReturnObs::merge);
                let guard_plan = plan::plan_return(&merged);
                let any_reached = !guard_plan.unreached || reached();
                if !any_reached {
                    return Planned::Unreached;
                }
                // Any test that reached `guard_override` without reaching `guard_record`
                // exited early (e.g. `return`, `?`, panic) inside the guard expression:
                // replacing the guard with a constant changes that control flow.
                let has_early_exit = self.binaries.iter().any(|bin| {
                    let Some(reached_tests) = bin.trace.reach.get(&id) else {
                        return false;
                    };
                    let returned = bin.trace.returns.get(&id);
                    reached_tests.iter().any(|t| {
                        returned
                            .and_then(|m| m.get(t))
                            .is_none_or(|obs| !obs.reached())
                    })
                });
                let pure = !has_early_exit
                    && is_strictly_pure_guard(&site.text, primitive_cmp(site.start, site.end));
                if pure {
                    let gaps = guard_plan
                        .always
                        .filter(|always| allowed(&Mutation::Const(*always)))
                        .map(|always| PlannedGap {
                            finding: report::guard_gap_finding(file, site, always, verify),
                            survivors: vec![Mutation::Const(always)],
                            // The guard is the condition it consists of.
                            constant_expr: Some((site.start, site.end)),
                        })
                        .into_iter()
                        .collect();
                    SitePlan {
                        constant: false,
                        cannot_differ: false,
                        redundant_logic_swap: false,
                        gaps,
                        run: guard_plan.run.into_iter().filter(allowed).collect(),
                        infected: Box::new(move |bin, m| {
                            tests_where(bin.trace.returns.get(&id), |obs| match m {
                                Mutation::Const(value) => obs.infected_by_const(value),
                                _ => obs.reached(),
                            })
                        }),
                        reaching: Box::new(move |bin| guard_reaching_tests(bin, id)),
                    }
                } else {
                    // A guard that may have side effects, overloaded ops/methods, or early
                    // exits cannot be proved equivalent to a constant solely from its return
                    // value: run all reaching tests (including early-exit tests).
                    let run = [Mutation::Const(true), Mutation::Const(false)]
                        .into_iter()
                        .filter(allowed)
                        .collect();
                    SitePlan {
                        constant: false,
                        cannot_differ: false,
                        redundant_logic_swap: false,
                        gaps: vec![],
                        run,
                        infected: Box::new(move |bin, _| guard_reaching_tests(bin, id)),
                        reaching: Box::new(move |bin| guard_reaching_tests(bin, id)),
                    }
                }
            }
            SiteKind::Arm { .. } if reached() => reach_plan(Mutation::Delete),
            SiteKind::Arm { .. } => return Planned::Unreached,
            SiteKind::Quantifier { .. } if reached() => reach_plan(Mutation::QuantifierSwap),
            SiteKind::Position { .. } if reached() => reach_plan(Mutation::PositionSwap),
            SiteKind::LoopCtrl { .. } if reached() => reach_plan(Mutation::LoopCtrlSwap),
            SiteKind::LoopCtrl { .. } => return Planned::Unreached,
            SiteKind::RangeContains { .. } => {
                let merged = self.merged(|t| t.arith.get(&id), plan::ArithObs::merge);
                if merged.opaque {
                    return Planned::Nothing;
                }
                if !merged.same && !merged.differs {
                    return Planned::Unreached;
                }
                if !merged.differs {
                    let gaps = report::range_contains_gap_finding(file, site, verify)
                        .map(|finding| PlannedGap {
                            finding,
                            survivors: vec![Mutation::RangeEnd],
                            constant_expr: None,
                        })
                        .into_iter()
                        .collect();
                    SitePlan {
                        constant: false,
                        cannot_differ: false,
                        redundant_logic_swap: false,
                        gaps,
                        run: vec![],
                        infected: Box::new(|_, _| BTreeSet::new()),
                        reaching: Box::new(move |bin| {
                            tests_where(bin.trace.arith.get(&id), |obs| obs.same || obs.differs)
                        }),
                    }
                } else {
                    SitePlan {
                        constant: false,
                        cannot_differ: false,
                        redundant_logic_swap: false,
                        gaps: vec![],
                        run: vec![Mutation::RangeEnd],
                        infected: Box::new(move |bin, _| {
                            tests_where(bin.trace.arith.get(&id), |obs| obs.differs)
                        }),
                        reaching: Box::new(move |bin| {
                            tests_where(bin.trace.arith.get(&id), |obs| obs.same || obs.differs)
                        }),
                    }
                }
            }
            SiteKind::LiteralSet { elements, .. } => {
                let merged = self.merged(|t| t.lit_set.get(&id), plan::LitSetObs::merge);
                if merged.opaque {
                    return Planned::Nothing;
                }
                if !merged.reached {
                    return Planned::Unreached;
                }
                let mut gaps = vec![];
                let mut run = vec![];
                for i in 0..elements.len().min(8) {
                    let idx = i as u8;
                    let m = Mutation::DropLiteralElem(idx);
                    if merged.matched_elem(idx) {
                        run.push(m);
                    } else if let Some(finding) =
                        report::literal_set_gap_finding(file, site, idx, verify)
                    {
                        gaps.push(PlannedGap {
                            finding,
                            survivors: vec![m],
                            constant_expr: None,
                        });
                    }
                }
                SitePlan {
                    constant: false,
                    cannot_differ: false,
                    redundant_logic_swap: false,
                    gaps,
                    run,
                    infected: Box::new(move |bin, m| {
                        tests_where(bin.trace.lit_set.get(&id), |obs| match m {
                            Mutation::DropLiteralElem(idx) => obs.matched_elem(idx),
                            _ => obs.reached,
                        })
                    }),
                    reaching: Box::new(move |bin| {
                        tests_where(bin.trace.lit_set.get(&id), |obs| obs.reached)
                    }),
                }
            }
            SiteKind::Not { .. } if reached() => reach_plan(Mutation::DropNot),
            // `a..=b` with `b` the largest value of its type is no range the probe could
            // return in place of `a..b`: the mutant would run as the original and pass.
            SiteKind::Range { .. } if reached() => {
                if self
                    .binaries
                    .iter()
                    .any(|b| b.trace.ranges_at_top.contains(&id))
                {
                    return Planned::NotEvaluated;
                }
                reach_plan(Mutation::RangeEnd)
            }
            // `!` on an integer or a user type is not negation of a condition, a range of
            // something other than integers has no "one more", and `.all`/`.any` on a
            // non-`Iterator` type is opaque.
            SiteKind::Not { .. }
            | SiteKind::Range { .. }
            | SiteKind::Quantifier { .. }
            | SiteKind::Position { .. } => {
                if self
                    .merged(|t| t.arith.get(&id), plan::ArithObs::merge)
                    .opaque
                {
                    return Planned::Nothing;
                }
                return Planned::Unreached;
            }
            SiteKind::Cmp {
                op,
                literal,
                lhs,
                rhs,
                gap: operator,
                guarded_ne,
                guarded_ne_if_primitive,
            } => {
                let op = *op;
                let mut merged = Obs::default();
                for bin in &self.binaries {
                    merged.merge(&bin.trace.merged(id));
                }
                let bounds = self.operand_types(id);
                // Compared with a number, what cannot be every number has a gap only
                // where a value it can be lies between the values the tests gave it,
                // and another outcome only if a value it can be gives one.
                // Only for an operation of the language: one a type defines for itself
                // (`impl Mul<u32> for Eighths`) can give any number.
                let against = match literal {
                    LiteralSide::Rhs(number) => {
                        Some((lhs, (site.start, operator.0), *number, true))
                    }
                    LiteralSide::Lhs(number) => Some((rhs, (operator.1, site.end), *number, false)),
                    LiteralSide::None => None,
                }
                .and_then(|(expr, (from, to), number, is_rhs)| {
                    let (reach, shift) = instrument::reach(expr)?;
                    // A number past the values of the type it is compared with is
                    // another number there: nothing is read from how it is written.
                    let (low, high) = bounds.map(|b| if is_rhs { b.lhs } else { b.rhs })?;
                    if number < low || number > high {
                        return None;
                    }
                    // A shift by the width of its type or more is a shift by less when
                    // overflow is not checked: the type says by how much.
                    let reach = match shift {
                        Some(bits) => plan::Reach::of_shift(
                            bits,
                            bounds.map(|b| if is_rhs { b.lhs } else { b.rhs })?,
                        )?,
                        None => reach,
                    };
                    // A literal past the largest value of the type is another number
                    // there (`255i8` is -1 where that is allowed): nothing is read from it.
                    // Without the type nothing is read from it. A shift was checked
                    // against the width already (its stride need not be a value).
                    let fits = |value: i128| {
                        bounds.is_some_and(|b| value <= if is_rhs { b.lhs.1 } else { b.rhs.1 })
                    };
                    let (plan::Reach::Multiples(value)
                    | plan::Reach::Bits(value)
                    | plan::Reach::Below(value)) = reach;
                    ((shift.is_some() || fits(value)) && primitive(from, to))
                        .then_some((reach, number, is_rhs))
                });
                let mut domain = domain_of(*literal, bounds);
                // Between the least and the greatest value it can be: by what it is
                // (a mask, a remainder), or within its type (the multiples).
                let ends = against.and_then(|(reach, _, is_rhs)| {
                    reach.interval().or_else(|| {
                        let (low, high) = bounds.map(|b| if is_rhs { b.lhs } else { b.rhs })?;
                        reach.within(low, high)
                    })
                });
                if let Some((_, number, is_rhs)) = against
                    && let Some((low, high)) = ends
                    && let (Some(a), Some(b)) = if is_rhs {
                        (low.checked_sub(number), high.checked_sub(number))
                    } else {
                        (number.checked_sub(high), number.checked_sub(low))
                    }
                {
                    domain = Some(match domain {
                        Some((lo, hi)) => (lo.max(a), hi.min(b)),
                        None => (a, b),
                    });
                }
                let mut cmp_plan = plan::plan_cmp(op, &merged, domain);
                // Equal to a number it cannot be: there is no other outcome.
                let one_answer = matches!(op, plan::CmpOp::Eq | plan::CmpOp::Ne)
                    && matches!(cmp_plan.gap, Some(plan::InputGap::OneSided { .. }))
                    && against.is_some_and(|(reach, number, _)| !reach.holds(number));
                let selects = |mutation| self.rules.selects(site, mutation);
                if self.rules.is_active() && !one_answer {
                    cmp_plan = plan::uncover(cmp_plan, op, &merged, domain, &selects);
                }
                if *guarded_ne || (*guarded_ne_if_primitive && merged.primitive()) {
                    // An enclosing `if lhs != rhs` on operands of a primitive type: equal
                    // operands are no input to ask for, and `>` <-> `>=`, `<` <-> `<=`
                    // are no mutants.
                    cmp_plan.gap = cmp_plan
                        .gap
                        .take()
                        .and_then(|gap| plan::never_equal(gap, op, &merged));
                }
                if let Some((reach, number, is_rhs)) = against
                    && let Some(gap) = cmp_plan.gap.take()
                {
                    if one_answer {
                        cmp_plan.cannot_differ = true;
                    } else {
                        cmp_plan.gap = plan::within_reach(gap, op, &merged, reach, number, is_rhs);
                    }
                }
                if self.rules.is_active() {
                    cmp_plan = plan::select(cmp_plan, op, &selects);
                }
                plan::coalesce_unsigned(op, lhs, rhs, &mut cmp_plan.run);
                let mut gaps = vec![];
                let mut constant = false;
                match &cmp_plan.gap {
                    Some(plan::InputGap::Unreached) => return Planned::Unreached,
                    Some(gap) => {
                        constant = matches!(gap, plan::InputGap::OneSided { .. });
                        if let Some((finding, survivors)) = report::input_gap_and_survivors(
                            file,
                            site,
                            gap,
                            &merged,
                            verify,
                            self.compared_type(site),
                        ) {
                            gaps.push(PlannedGap {
                                finding,
                                survivors,
                                constant_expr: None,
                            });
                        }
                    }
                    None => {}
                }
                SitePlan {
                    gaps,
                    constant,
                    cannot_differ: cmp_plan.cannot_differ,
                    redundant_logic_swap: false,
                    run: cmp_plan.run,
                    infected: Box::new(move |bin, m| {
                        tests_where(bin.trace.cmp.get(&id), |obs| plan::infects(op, m, obs))
                    }),
                    reaching: Box::new(move |bin| {
                        tests_where(bin.trace.cmp.get(&id), Obs::reached)
                    }),
                }
            }
            SiteKind::Logic {
                and,
                lhs,
                rhs,
                gap: op_gap,
            } => {
                let and = *and;
                let lhs_range = core_range(site.start, lhs);
                let rhs_range = core_range(op_gap.1, rhs);
                let merged = self.merged(|t| t.logic.get(&id), plan::LogicObs::merge);
                let logic_plan = plan::plan_logic(and, &merged);
                if logic_plan.gaps.contains(&plan::LogicGap::Unreached) {
                    return Planned::Unreached;
                }
                let gaps: Vec<_> = logic_plan
                    .gaps
                    .iter()
                    .filter_map(|gap| {
                        // "The operand never decides" is the same statement as "the operand
                        // had one value whenever it was evaluated".
                        let (mutation, operand) = match gap {
                            plan::LogicGap::RhsNeverDecides => (Mutation::LogicDropRhs, rhs_range),
                            _ => (Mutation::LogicDropLhs, lhs_range),
                        };
                        Some(PlannedGap {
                            finding: report::logic_gap_finding(file, site, *gap, verify)?,
                            survivors: vec![mutation],
                            constant_expr: Some(operand),
                        })
                    })
                    .collect();
                SitePlan {
                    constant: merged.constant_value(and).is_some(),
                    cannot_differ: false,
                    redundant_logic_swap: merged.swap_never_changes_value(and)
                        && instrument::is_pure_logic_operand(rhs),
                    gaps,
                    run: logic_plan.run,
                    infected: Box::new(move |bin, m| {
                        tests_where(bin.trace.logic.get(&id), |obs| {
                            plan::logic_infects(and, m, obs)
                        })
                    }),
                    reaching: Box::new(move |bin| {
                        tests_where(bin.trace.logic.get(&id), plan::LogicObs::reached)
                    }),
                }
            }
            SiteKind::Arith { .. }
            | SiteKind::MinMax { .. }
            | SiteKind::SliceEnd { .. }
            | SiteKind::StrAffix { .. }
            | SiteKind::StrReplace { .. }
            | SiteKind::Clamp { .. }
            | SiteKind::Rounding { .. }
            | SiteKind::SaturatingArith { .. }
            | SiteKind::StrTrim { .. }
            | SiteKind::StrCaseEq { .. }
            | SiteKind::Abs { .. }
            | SiteKind::IterLimit { .. }
            | SiteKind::EndianSwap { .. }
            | SiteKind::BitCount { .. } => {
                // `max` / `min` and other value-aware method probes share the 1- or 2-slot
                // `ArithObs` recording protocol: they agree when the original and replacement
                // compute identical values on every observed input.
                let merged = self.merged(|t| t.arith.get(&id), plan::ArithObs::merge);
                let mutations: Vec<(Mutation, plan::ArithObs)> = match &site.kind {
                    SiteKind::MinMax { .. } => vec![(Mutation::MinMax, merged)],
                    SiteKind::SliceEnd { .. } => vec![(Mutation::OtherEnd, merged)],
                    SiteKind::StrAffix { .. } => vec![(Mutation::StrContains, merged)],
                    SiteKind::StrReplace { .. } => {
                        vec![(Mutation::StrReplaceMultiplicity, merged)]
                    }
                    SiteKind::Clamp { .. } => vec![
                        (Mutation::ClampDropLower, merged),
                        (Mutation::ClampDropUpper, merged.second()),
                    ],
                    SiteKind::Rounding { .. } => vec![
                        (Mutation::RoundAlt1, merged),
                        (Mutation::RoundAlt2, merged.second()),
                    ],
                    SiteKind::SaturatingArith { .. } => vec![(Mutation::SaturatingSwap, merged)],
                    SiteKind::StrTrim { op, .. } => {
                        let mut out = vec![(Mutation::TrimAlt1, merged)];
                        if op.alt2().is_some() {
                            out.push((Mutation::TrimAlt2, merged.second()));
                        }
                        out
                    }
                    SiteKind::StrCaseEq { .. } => vec![(Mutation::StrExactEq, merged)],
                    SiteKind::Abs { .. } => vec![(Mutation::DropAbs, merged)],
                    SiteKind::IterLimit { .. } => vec![(Mutation::IterLimitDrop, merged)],
                    SiteKind::EndianSwap { .. } => vec![(Mutation::EndianSwap, merged)],
                    SiteKind::BitCount { .. } => vec![(Mutation::BitCountSwap, merged)],
                    SiteKind::Arith {
                        op,
                        assign,
                        lhs,
                        rhs,
                        gap,
                        local_types,
                        shadowed_prims,
                        ..
                    } if op.second(*assign).is_some() => {
                        let disjoint_or_xor = !*assign
                            && !merged.differs2
                            && matches!(
                                op,
                                instrument::ArithOp::BitOr | instrument::ArithOp::BitXor
                            )
                            && {
                                let mut recorded =
                                    self.binaries.iter().filter_map(|b| b.trace.bounds.get(&id));
                                let bounds = recorded
                                    .next()
                                    .filter(|first| recorded.all(|other| other == *first))
                                    .map(|b| b.lhs);
                                instrument::disjoint_bits(
                                    lhs,
                                    site.start,
                                    rhs,
                                    gap.1,
                                    bounds,
                                    primitive,
                                    local_types,
                                    shadowed_prims,
                                    cast_bounds,
                                )
                            };
                        if disjoint_or_xor {
                            vec![(Mutation::ArithSwap, merged)]
                        } else {
                            vec![
                                (Mutation::ArithSwap, merged),
                                (Mutation::ArithSwap2, merged.second()),
                            ]
                        }
                    }
                    _ => vec![(Mutation::ArithSwap, merged)],
                };
                // A `first()` that did not give the first element of the sequence is a
                // method of another name's making: its `last()` is anyone's guess.
                if matches!(
                    site.kind,
                    SiteKind::SliceEnd { .. }
                        | SiteKind::StrAffix { .. }
                        | SiteKind::StrReplace { .. }
                        | SiteKind::Clamp { .. }
                        | SiteKind::Rounding { .. }
                        | SiteKind::SaturatingArith { .. }
                        | SiteKind::StrTrim { .. }
                        | SiteKind::StrCaseEq { .. }
                        | SiteKind::Abs { .. }
                        | SiteKind::IterLimit { .. }
                        | SiteKind::EndianSwap { .. }
                        | SiteKind::BitCount { .. }
                ) && merged.opaque
                {
                    return Planned::Nothing;
                }
                let (mut gaps, mut run) = (vec![], vec![]);
                for (mutation, seen) in mutations {
                    match plan::plan_arith(&seen) {
                        plan::ArithPlan::Unreached => return Planned::Unreached,
                        // Not numbers (`String + &str`, `Duration + Duration`): nothing to mutate.
                        plan::ArithPlan::Opaque => return Planned::Nothing,
                        plan::ArithPlan::NeverDiffers => {
                            let finding = match mutation {
                                Mutation::MinMax => report::min_max_gap_finding(file, site, verify),
                                Mutation::OtherEnd => {
                                    report::slice_end_gap_finding(file, site, verify)
                                }
                                Mutation::StrContains => {
                                    report::str_affix_gap_finding(file, site, verify)
                                }
                                Mutation::StrReplaceMultiplicity => {
                                    report::str_replace_gap_finding(file, site, verify)
                                }
                                Mutation::ClampDropLower | Mutation::ClampDropUpper => {
                                    report::clamp_gap_finding(file, site, mutation, verify)
                                }
                                Mutation::RoundAlt1 | Mutation::RoundAlt2 => {
                                    report::rounding_gap_finding(file, site, mutation, verify)
                                }
                                Mutation::SaturatingSwap => {
                                    report::saturating_gap_finding(file, site, verify)
                                }
                                Mutation::TrimAlt1 | Mutation::TrimAlt2 => {
                                    report::str_trim_gap_finding(file, site, mutation, verify)
                                }
                                Mutation::StrExactEq => {
                                    report::str_case_eq_gap_finding(file, site, verify)
                                }
                                Mutation::DropAbs => report::abs_gap_finding(file, site, verify),
                                Mutation::IterLimitDrop => {
                                    report::iter_limit_gap_finding(file, site, verify)
                                }
                                Mutation::EndianSwap => {
                                    report::endian_gap_finding(file, site, verify)
                                }
                                Mutation::BitCountSwap => {
                                    report::bit_count_gap_finding(file, site, verify)
                                }
                                _ => report::arith_gap_finding(file, site, mutation, verify),
                            };
                            gaps.extend(finding.map(|finding| PlannedGap {
                                finding,
                                survivors: vec![mutation],
                                constant_expr: None,
                            }));
                        }
                        plan::ArithPlan::Run => run.push(mutation),
                    }
                }
                SitePlan {
                    gaps,
                    constant: false,
                    cannot_differ: false,
                    redundant_logic_swap: false,
                    run,
                    infected: Box::new(move |bin, m| {
                        tests_where(bin.trace.arith.get(&id), |obs| obs.infected_by(m))
                    }),
                    reaching: Box::new(move |bin| {
                        tests_where(bin.trace.arith.get(&id), |obs| {
                            obs.same || obs.differs || obs.same2 || obs.differs2
                        })
                    }),
                }
            }
            SiteKind::Return {
                sole_expr, option, ..
            } => {
                let sole_expr = *sole_expr;
                let is_option = option.is_some();
                let merged = self.merged(|t| t.returns.get(&id), plan::ReturnObs::merge);
                let return_plan = if is_option {
                    plan::plan_option_return(&merged)
                } else {
                    plan::plan_return(&merged)
                };
                if return_plan.unreached {
                    return Planned::Unreached;
                }
                let gaps: Vec<_> = return_plan
                    .always
                    .and_then(|always| {
                        Some(PlannedGap {
                            finding: report::return_gap_finding(file, site, always, verify)?,
                            survivors: vec![Mutation::Const(always)],
                            // A body that is one expression returns that expression's value.
                            constant_expr: sole_expr,
                        })
                    })
                    .into_iter()
                    .collect();
                SitePlan {
                    constant: false,
                    cannot_differ: false,
                    redundant_logic_swap: false,
                    gaps,
                    run: return_plan.run,
                    infected: Box::new(move |bin, m| {
                        tests_where(bin.trace.returns.get(&id), |obs| match m {
                            Mutation::Const(value) => obs.infected_by_const(value),
                            _ => obs.reached(),
                        })
                    }),
                    reaching: Box::new(move |bin| {
                        tests_where(bin.trace.returns.get(&id), plan::ReturnObs::reached)
                    }),
                }
            }
        })
    }

    pub(super) fn job(
        &self,
        site: u32,
        mutation: Mutation,
        tests_of: &dyn Fn(&TestBinary) -> BTreeSet<String>,
    ) -> Job {
        let tests = self
            .binaries
            .iter()
            .enumerate()
            .filter_map(|(index, bin)| {
                let tests = tests_of(bin);
                if tests.is_empty() {
                    return None;
                }
                let filter = match bin.runner {
                    Runner::Exe(_) => test_filter(&tests, &bin.tests),
                    Runner::Custom { .. }
                    | Runner::Doc { .. }
                    | Runner::Isolated { .. }
                    | Runner::Nextest { .. } => None,
                };
                Some((index, filter))
            })
            .collect();
        Job {
            site,
            mutation,
            tests,
        }
    }

    /// How long the runs of a job take: at least, and at most (timeouts aside).
    pub(super) fn job_work(&self, job: &Job) -> progress::Work {
        progress::Work::of_runs(job.tests.iter().filter_map(|(index, filter)| {
            let bin = self.binaries.get(*index)?;
            let selected = filter.as_ref().map_or(bin.tests.len(), Vec::len);
            Some((bin.baseline, selected, bin.tests.len()))
        }))
    }

    /// Only timeouts need to retain the prefix, and only within this campaign.
    pub(super) fn job_runner<'a>(
        &'a self,
        jobs: &'a [Job],
    ) -> impl Fn(usize, Attempt) -> Result<JobResult> + Sync + 'a {
        let resumes = std::sync::Mutex::new(BTreeMap::new());
        move |index, attempt| {
            let mut prefix = if attempt.confirming {
                resumes.lock().unwrap().remove(&index).unwrap_or_default()
            } else {
                Default::default()
            };
            let result = self.run_job(&jobs[index], attempt, &mut prefix)?;
            if (result.timed_out || result.external_kill)
                && attempt.sharing > 1
                && self.serial_timeout_rechecks
            {
                resumes.lock().unwrap().insert(index, prefix);
            }
            Ok(result)
        }
    }

    fn run_job(
        &self,
        job: &Job,
        attempt: Attempt,
        prefix: &mut (usize, Vec<String>),
    ) -> Result<JobResult> {
        let sharing = attempt.sharing;
        let spec = format!("{}:{}", job.site, job.mutation.encode());
        let (start, mut passed) = std::mem::take(prefix);
        // One failure is enough: the quick binaries first.
        let mut tests: Vec<_> = job.tests.iter().collect();
        tests.sort_by_key(|(index, _)| self.binaries[*index].baseline);
        for (position, (index, selected)) in tests.into_iter().enumerate().skip(start) {
            let bin = &self.binaries[*index];
            let mut filter = selected.as_deref();
            let (outcome, limit, used) = loop {
                let Some(limit) = bin.limit_under_mutant(
                    filter,
                    sharing,
                    !attempt.confirming && self.serial_timeout_rechecks,
                )?
                else {
                    filter = None;
                    continue;
                };
                let mut used = RunStats::default();
                let wall_limit = if attempt.confirming && sharing > 1 {
                    limit.saturating_add(limit / 10)
                } else {
                    limit
                };
                let outcome = run_binary_timed(
                    bin,
                    filter,
                    &[("TMT_MUTANT", &spec)],
                    wall_limit,
                    RunOutput::FirstFailure,
                    sharing,
                    &mut used,
                )?;
                if outcome == Outcome::ExternalKill {
                    if sharing > 1 && self.serial_timeout_rechecks {
                        *prefix = (position, passed);
                    }
                    return Ok(JobResult {
                        external_kill: true,
                        ..JobResult::not_evaluated()
                    });
                }
                let final_timeout = outcome == Outcome::Timeout
                    && (attempt.confirming || sharing == 1 || !self.serial_timeout_rechecks);
                if (outcome == Outcome::Fail || final_timeout)
                    && filter.is_some()
                    && bin.check_filter(filter, sharing)?.is_none()
                {
                    filter = None;
                    continue;
                }
                break (outcome, limit, used.usage);
            };
            if outcome != Outcome::Pass {
                if outcome == Outcome::Timeout {
                    *prefix = (position, passed);
                }
                return Ok(JobResult {
                    external_kill: false,
                    first_pass_timeout: false,
                    unconfirmed_timeout: false,
                    survived: None,
                    timed_out: outcome == Outcome::Timeout,
                    unable: outcome == Outcome::Unable,
                    spent: outcome == Outcome::Timeout && {
                        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
                        bin.computed_all_along(attempt, limit, &used, cores)
                    },
                });
            }
            match filter {
                Some(names) => passed.extend(names.iter().cloned()),
                None if matches!(bin.runner, Runner::Isolated { .. }) => {
                    passed.push(bin.name.clone())
                }
                None => passed.push(all_tests_of(&bin.name)),
            }
        }
        Ok(JobResult {
            external_kill: false,
            first_pass_timeout: false,
            unconfirmed_timeout: false,
            survived: Some(passed),
            timed_out: false,
            unable: false,
            spent: false,
        })
    }

    /// Runs a surviving mutant once more with tracing on, and returns what it changed in
    /// the tests compared with the original run, as far as `counts` says that a change is an
    /// effect. The quick tests are run first, and the others only as long as there is no
    /// effect ([`effects::effect_runs`]). The reason instead when no run showed one and the
    /// trace of one could not be compared (not read whole, or the run did not pass): nothing
    /// can then be said of the mutant, not even that it changed nothing.
    #[cfg(test)]
    pub(super) fn trace_job(
        &self,
        job: &Job,
        scratch: &Path,
        sharing: usize,
        counts: &dyn Fn(&Change) -> bool,
    ) -> Result<std::result::Result<effects::Changes, EffectsMissing>> {
        self.trace_job_until(job, scratch, sharing, counts, None)
    }

    pub(super) fn trace_job_until(
        &self,
        job: &Job,
        scratch: &Path,
        sharing: usize,
        counts: &dyn Fn(&Change) -> bool,
        deadline: Option<Instant>,
    ) -> Result<std::result::Result<effects::Changes, EffectsMissing>> {
        let spec = format!("{}:{}", job.site, job.mutation.encode());
        let runs = effects::effect_runs(job, &self.binaries);
        effects::first_effects(&runs, |run| {
            let bin = &self.binaries[run.bin];
            let tests = run
                .tests
                .as_deref()
                .filter(|names| !bin.invalid_filter(Some(names), sharing));
            let path = scratch.join(format!("effects-{}-{}.tsv", job.site, run.bin));
            let _ = fs::remove_file(&path);
            let trace_env = path.to_string_lossy().into_owned();
            let limit = run.limit(bin);
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Ok(Err(EffectsMissing::Budget));
            }
            let outcome = run_binary(
                bin,
                tests,
                &[("TMT_MUTANT", &spec), ("TMT_TRACE", &trace_env)],
                limit,
                RunOutput::Quiet,
                sharing,
            )?;
            let read = fs::read_to_string(&path);
            let _ = fs::remove_file(&path);
            let mutated = match mutated_effects(outcome, read) {
                Ok(mutated) => mutated,
                // Say why rather than guess.
                Err(missing) => return Ok(Err(missing)),
            };
            let ran: Option<BTreeSet<String>> = tests.map(|names| names.iter().cloned().collect());
            let baseline = bin
                .effects_baseline
                .get_or_init(|| propagation::BaselineIndex::new(&bin.trace));
            let mut changes = baseline.changes(&mutated, ran.as_ref(), job.site);
            for found in changes.values_mut() {
                found.retain(counts);
            }
            changes.retain(|_, found| !found.is_empty());
            Ok(Ok(changes))
        })
    }

    /// Runs every job exactly once on `workers` threads (formal/tla/JobPool.tla) and
    /// returns the results in job order.
    /// Runs the mutants, `workers` at a time. A mutant that ran out of time while others
    /// were running may only have been slowed down by them: it gets a second run, and that
    /// one counts ([`recheck_timeouts`]).
    pub(super) fn run_jobs(
        &self,
        jobs: &[Job],
        workers: usize,
        label: &str,
        checkpoint: Option<&Phase<'_>>,
    ) -> Result<Vec<JobResult>> {
        self.run_jobs_with_clock(jobs, workers, label, checkpoint, None)
    }

    pub(super) fn run_jobs_timed(
        &self,
        jobs: &[Job],
        workers: usize,
        label: &str,
        checkpoint: Option<&Phase<'_>>,
        clock: &mut stages::StageClock,
    ) -> Result<Vec<JobResult>> {
        self.run_jobs_with_clock(jobs, workers, label, checkpoint, Some(clock))
    }

    fn run_jobs_with_clock(
        &self,
        jobs: &[Job],
        workers: usize,
        label: &str,
        checkpoint: Option<&Phase<'_>>,
        mut clock: Option<&mut stages::StageClock>,
    ) -> Result<Vec<JobResult>> {
        if self
            .binaries
            .first()
            .is_some_and(|bin| bin.timeout.is_some())
        {
            for (index, filter) in jobs.iter().flat_map(|job| &job.tests) {
                self.binaries[*index].warn_timeout_conflict(filter.as_deref());
            }
        }
        if workers > 1 && !self.serial_timeout_rechecks {
            // Measure unique slow filtered baselines serially for uncached jobs before
            // spawning parallel workers, using the same thread-sharing budget that the
            // parallel pool will use so timings are neither contended nor optimistic.
            let pending: Vec<usize> = (0..jobs.len())
                .filter(|&index| {
                    checkpoint.is_none_or(|phase| {
                        phase
                            .get::<JobResult>(index)
                            .ok()
                            .flatten()
                            .filter(|r| !r.unable)
                            .is_none()
                    })
                })
                .collect();
            if pending.len() > 1 {
                let premeasure_start = Instant::now();
                let parallel_sharing = workers.clamp(1, jobs.len().max(1));
                let interrupted_partial = || -> Result<Vec<JobResult>> {
                    (0..jobs.len())
                        .map(|i| {
                            Ok(checkpoint
                                .map(|phase| {
                                    let res = phase.get::<JobResult>(i)?.filter(|r| !r.unable);
                                    if res
                                        .as_ref()
                                        .is_some_and(|r| !r.unable && !r.unconfirmed_timeout)
                                    {
                                        phase.mark_reused();
                                    }
                                    Ok::<_, anyhow::Error>(res)
                                })
                                .transpose()?
                                .flatten()
                                .unwrap_or_else(JobResult::not_evaluated))
                        })
                        .collect()
                };
                for index in pending {
                    if crate::interrupt::is_interrupted() {
                        if let Some(c) = clock.as_deref_mut() {
                            c.add_mutants_premeasure(premeasure_start.elapsed());
                        }
                        return interrupted_partial();
                    }
                    for (bin_index, filter) in &jobs[index].tests {
                        if crate::interrupt::is_interrupted() {
                            if let Some(c) = clock.as_deref_mut() {
                                c.add_mutants_premeasure(premeasure_start.elapsed());
                            }
                            return interrupted_partial();
                        }
                        if let Err(err) = self.binaries[*bin_index]
                            .filtered_limit(filter.as_deref(), parallel_sharing)
                        {
                            if crate::interrupt::is_interrupted_err(&err) {
                                if let Some(c) = clock.as_deref_mut() {
                                    c.add_mutants_premeasure(premeasure_start.elapsed());
                                }
                                return interrupted_partial();
                            }
                            return Err(err);
                        }
                    }
                }
                if let Some(c) = clock.as_deref_mut() {
                    c.add_mutants_premeasure(premeasure_start.elapsed());
                }
            }
        }
        let run = self.job_runner(jobs);
        evaluate_jobs_with_clock(
            jobs.len(),
            workers,
            self.serial_timeout_rechecks,
            self.progress,
            label,
            checkpoint,
            clock,
            &run,
        )
    }

    /// Evaluates remaining `None` entries in `slots` for `jobs` (up to `max_to_schedule`),
    /// optionally pausing scheduling as soon as a surviving mutant matching
    /// `stop_on_survivor_where` is confirmed so the caller can precheck earlier tests.
    ///
    /// Checkpoint phase completion is left to the caller once all slots finish.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_jobs_resumable(
        &self,
        jobs: &[Job],
        slots: &mut [Option<JobResult>],
        workers: usize,
        max_to_schedule: Option<usize>,
        label: &str,
        checkpoint: Option<&Phase<'_>>,
        stop_on_survivor_where: Option<&(dyn Fn(usize) -> bool + Sync)>,
    ) -> Result<()> {
        debug_assert_eq!(jobs.len(), slots.len());
        let mut todo: Vec<usize> = (0..jobs.len()).filter(|&i| slots[i].is_none()).collect();
        if let Some(limit) = max_to_schedule {
            todo.truncate(limit);
        }
        if todo.is_empty() {
            return Ok(());
        }
        if self
            .binaries
            .first()
            .is_some_and(|bin| bin.timeout.is_some())
        {
            for &index in &todo {
                for (bin_idx, filter) in &jobs[index].tests {
                    self.binaries[*bin_idx].warn_timeout_conflict(filter.as_deref());
                }
            }
        }
        if workers > 1 && !self.serial_timeout_rechecks && stop_on_survivor_where.is_none() {
            let uncached: Vec<usize> = todo
                .iter()
                .copied()
                .filter(|&index| {
                    checkpoint.is_none_or(|phase| {
                        phase
                            .get::<JobResult>(index)
                            .ok()
                            .flatten()
                            .filter(|r| !r.unable)
                            .is_none()
                    })
                })
                .collect();
            if uncached.len() > 1 {
                let parallel_sharing = workers.clamp(1, todo.len().max(1));
                for index in uncached {
                    if crate::interrupt::is_interrupted() {
                        return Ok(());
                    }
                    for (bin_index, filter) in &jobs[index].tests {
                        if crate::interrupt::is_interrupted() {
                            return Ok(());
                        }
                        if let Err(err) = self.binaries[*bin_index]
                            .filtered_limit(filter.as_deref(), parallel_sharing)
                        {
                            if crate::interrupt::is_interrupted_err(&err) {
                                return Ok(());
                            }
                            return Err(err);
                        }
                    }
                }
            }
        }

        let sharing = workers.clamp(1, todo.len().max(1));
        // Set by a survivor where the caller stops, and by a job that fails.
        let stop_flag = std::sync::atomic::AtomicBool::new(false);
        let should_stop_on = |index: usize, r: &JobResult| {
            !r.unable
                && !r.unconfirmed_timeout
                && r.survived.is_some()
                && stop_on_survivor_where.is_some_and(|pred| pred(index))
        };

        let run = self.job_runner(jobs);
        type ResumableOutcome = (usize, Result<(JobResult, bool)>);
        let partial = track_workers(self.progress, label, todo.len(), sharing, |progress| {
            let done = super::runner::pool_until(todo.len(), workers, &stop_flag, |pos| {
                let index = todo[pos];
                if let Some(cached) = checkpoint
                    .map(|phase| phase.get::<JobResult>(index))
                    .transpose()?
                    .flatten()
                    .filter(|r| !r.unable)
                {
                    if !cached.unconfirmed_timeout
                        && let Some(phase) = checkpoint
                    {
                        phase.mark_reused();
                    }
                    progress.complete_cached(cached.progress_outcome());
                    if should_stop_on(index, &cached) {
                        stop_flag.store(true, std::sync::atomic::Ordering::Release);
                    }
                    return Ok((cached, false));
                }
                let mut result = run(index, Attempt::first(sharing))?;
                if sharing > 1 && result.timed_out {
                    result.first_pass_timeout = true;
                    result.unconfirmed_timeout = true;
                }
                let pending = (result.unconfirmed_timeout || (sharing > 1 && result.external_kill))
                    && self.serial_timeout_rechecks;
                if !pending {
                    result.spent = false;
                    if !result.unable
                        && let Some(phase) = checkpoint
                    {
                        phase.record(index, &result)?;
                    }
                    progress.complete(result.progress_outcome());
                    if should_stop_on(index, &result) {
                        stop_flag.store(true, std::sync::atomic::Ordering::Release);
                    }
                }
                Ok((result, pending))
            });
            let mut ordered: Vec<ResumableOutcome> = done
                .into_iter()
                .map(|(pos, outcome)| (todo[pos], outcome))
                .collect();
            ordered.sort_by_key(|(idx, _)| *idx);
            let mut completed = Vec::new();
            for (index, item) in ordered {
                match item {
                    Ok(pair) => completed.push((index, pair)),
                    Err(err) if crate::interrupt::is_interrupted_err(&err) => {}
                    Err(err) => return Err(err),
                }
            }
            Ok::<_, anyhow::Error>(completed)
        })?;

        let mut pending_indices = Vec::new();
        for (index, (result, pending)) in partial {
            let retry = Recheck::new(index, &result);
            slots[index] = Some(result);
            if pending && !crate::interrupt::is_interrupted() {
                pending_indices.push(retry);
            }
        }
        if crate::interrupt::is_interrupted() {
            return Ok(());
        }
        // Always finish the rechecks for candidates that already timed out in the parallel
        // pass so no started candidate is stranded in `None` with an unrecorded first-pass timeout.
        if !pending_indices.is_empty() && self.serial_timeout_rechecks {
            let confirmed = recheck_timeouts(
                &pending_indices,
                workers,
                self.progress,
                label,
                checkpoint,
                &run,
            )?;
            for (index, result) in confirmed {
                slots[index] = Some(result);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn evaluate_jobs(
    count: usize,
    workers: usize,
    serial_rechecks: bool,
    progress_enabled: bool,
    label: &str,
    checkpoint: Option<&Phase<'_>>,
    run: &(impl Fn(usize, Attempt) -> Result<JobResult> + Sync),
) -> Result<Vec<JobResult>> {
    evaluate_jobs_with_clock(
        count,
        workers,
        serial_rechecks,
        progress_enabled,
        label,
        checkpoint,
        None,
        run,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_jobs_with_clock(
    count: usize,
    workers: usize,
    serial_rechecks: bool,
    progress_enabled: bool,
    label: &str,
    checkpoint: Option<&Phase<'_>>,
    mut clock: Option<&mut stages::StageClock>,
    run: &(impl Fn(usize, Attempt) -> Result<JobResult> + Sync),
) -> Result<Vec<JobResult>> {
    let sharing = workers.clamp(1, count.max(1));
    let first_pass_start = Instant::now();
    let mut results = track_workers(progress_enabled, label, count, sharing, |progress| {
        run_pool_partial(count, workers, |index| {
            if let Some(cached) = checkpoint
                .map(|phase| phase.get::<JobResult>(index))
                .transpose()?
                .flatten()
                .filter(|r| !r.unable)
            {
                if !cached.unconfirmed_timeout
                    && let Some(phase) = checkpoint
                {
                    phase.mark_reused();
                }
                progress.complete_cached(cached.progress_outcome());
                return Ok((cached, false));
            }
            let mut result = run(index, Attempt::first(sharing))?;
            if sharing > 1 && result.timed_out {
                result.first_pass_timeout = true;
                result.unconfirmed_timeout = true;
            }
            let pending = (result.unconfirmed_timeout || (sharing > 1 && result.external_kill))
                && serial_rechecks;
            if !pending {
                result.spent = false;
                if !result.unable
                    && let Some(phase) = checkpoint
                {
                    phase.record(index, &result)?;
                }
                progress.complete(result.progress_outcome());
            }
            Ok((result, pending))
        })
    })?;
    if let Some(c) = clock.as_deref_mut() {
        c.add_mutants_first_pass(first_pass_start.elapsed());
    }
    if crate::interrupt::is_interrupted() {
        return Ok(results
            .into_iter()
            .map(|slot| match slot {
                Some((result, _)) => result,
                None => JobResult::not_evaluated(),
            })
            .collect());
    }
    let pending: Vec<_> = results
        .iter()
        .enumerate()
        .filter_map(|(index, slot)| {
            slot.as_ref()
                .and_then(|(result, pending)| pending.then(|| Recheck::new(index, result)))
        })
        .collect();
    if serial_rechecks {
        let recheck_start = Instant::now();
        let confirmed =
            recheck_timeouts(&pending, workers, progress_enabled, label, checkpoint, run)?;
        if let Some(c) = clock
            && !pending.is_empty()
        {
            c.add_mutants_recheck(recheck_start.elapsed());
        }
        for (index, result) in confirmed {
            results[index] = Some((result, false));
        }
        if crate::interrupt::is_interrupted() {
            return Ok(results
                .into_iter()
                .map(|slot| match slot {
                    Some((result, _)) => result,
                    None => JobResult::not_evaluated(),
                })
                .collect());
        }
    } else if !pending.is_empty() && progress_enabled {
        eprintln!(
            "tmt: {label}: {} first-pass timeouts, 0 pending serial rechecks",
            pending.len()
        );
    }
    if let Some(phase) = checkpoint {
        phase.finish_if_complete()?;
    }
    Ok(results
        .into_iter()
        .map(|slot| match slot {
            Some((result, _)) => result,
            None => JobResult::not_evaluated(),
        })
        .collect())
}

pub(super) fn recheck_workers(workers: usize) -> usize {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    recheck_workers_for(workers, cores)
}

/// Leave at least two cores per parallel retry, with at most four retries at once.
pub(super) fn recheck_workers_for(workers: usize, cores: usize) -> usize {
    if workers < 4 || cores < 4 {
        1
    } else {
        (workers / 2).min(cores / 2).clamp(2, 4)
    }
}

#[derive(Clone, Copy)]
struct Recheck {
    index: usize,
    spent: bool,
    first_pass_timeout: bool,
}

impl Recheck {
    fn new(index: usize, result: &JobResult) -> Self {
        Self {
            index,
            spent: result.spent,
            first_pass_timeout: result.first_pass_timeout,
        }
    }
}

/// Runs the mutants that timed out beside others again, each with its whole limit, and
/// returns what that came to; fewer of them if the run is interrupted. `pending` says of
/// each whether it computed whenever it could, without holding much memory
/// (formal/tla/CampaignPhases.tla).
///
/// Those that did are most likely endless loops, and run concurrently where there is room.
/// A timeout there counts only if the mutant computed for the whole limit: it was kept from
/// nothing by the other. Any other timeout can be a wait for something that the other has (a
/// lock, a port), and is settled by a run alone, like all that did not compute in the first
/// place.
fn recheck_timeouts(
    pending: &[Recheck],
    workers: usize,
    progress_enabled: bool,
    label: &str,
    checkpoint: Option<&Phase<'_>>,
    run: &(impl Fn(usize, Attempt) -> Result<JobResult> + Sync),
) -> Result<Vec<(usize, JobResult)>> {
    if pending.is_empty() {
        return Ok(vec![]);
    }
    let together = recheck_workers(workers);
    let (mut paired, mut alone): (Vec<_>, Vec<_>) = pending.iter().partition(|retry| retry.spent);
    if together == 1 || paired.len() < 2 {
        alone = pending.to_vec();
        paired.clear();
    }
    let timeouts = pending.iter().filter(|r| r.first_pass_timeout).count();
    if progress_enabled {
        let how = if paired.is_empty() {
            format!("{} pending serial rechecks", pending.len())
        } else {
            format!(
                "{} pending rechecks ({} of them {together} at a time)",
                pending.len(),
                paired.len()
            )
        };
        eprintln!(
            "tmt: {label}: {timeouts} first-pass timeouts, {} external kills, {how}",
            pending.len() - timeouts
        );
    }
    let kind = if timeouts < pending.len() {
        "mutant rechecks"
    } else if paired.is_empty() {
        "serial timeout rechecks"
    } else {
        "timeout rechecks"
    };
    progress::track_timeout_rechecks(progress_enabled, kind, pending.len(), |progress| {
        let settle = |retry: Recheck, mut confirmed: JobResult| -> Result<(usize, JobResult)> {
            let index = retry.index;
            confirmed.first_pass_timeout = retry.first_pass_timeout;
            confirmed.spent = false;
            if !confirmed.unable
                && let Some(phase) = checkpoint
            {
                phase.record(index, &confirmed)?;
            }
            progress.complete(if confirmed.timed_out {
                progress::Outcome::TimedOut
            } else if confirmed.unable {
                progress::Outcome::Unable
            } else {
                progress::Outcome::Survived
            });
            Ok((index, confirmed))
        };
        let beside = run_pool_partial(paired.len(), together, |nth| {
            let retry = paired[nth];
            let index = retry.index;
            let confirmed = run(index, Attempt::confirming(together))?;
            if confirmed.external_kill || (confirmed.timed_out && !confirmed.spent) {
                return Ok(Err(retry));
            }
            settle(retry, confirmed).map(Ok)
        })?;
        let mut settled = vec![];
        let mut waited = 0;
        for result in beside.into_iter().flatten() {
            match result {
                Ok(result) => settled.push(result),
                Err(retry) => {
                    waited += 1;
                    alone.push(retry);
                }
            }
        }
        if waited > 0 && progress_enabled {
            eprintln!("tmt: {label}: {waited} unresolved parallel rechecks: run alone");
        }
        alone.sort_unstable_by_key(|r| r.index);
        for retry in alone {
            let index = retry.index;
            if crate::interrupt::is_interrupted() {
                break;
            }
            match run(index, Attempt::confirming(1)) {
                Ok(confirmed) => settled.push(settle(retry, confirmed)?),
                Err(err) if crate::interrupt::is_interrupted_err(&err) => break,
                Err(err) => return Err(err),
            }
        }
        Ok(settled)
    })
}

/// Tests that reached a `match` guard (either returning a bool or exiting early).
fn guard_reaching_tests(bin: &TestBinary, id: u32) -> BTreeSet<String> {
    let mut tests = tests_where(bin.trace.returns.get(&id), plan::ReturnObs::reached);
    if let Some(reached) = bin.trace.reach.get(&id) {
        tests.extend(reached.iter().cloned());
    }
    tests
}

/// Strictly side-effect-free guard expression: no calls, no methods, no indexing, no
/// `Deref` (including implicit field `Deref`), and no user-overloaded operators (including
/// `!`). A top-level binary comparison is accepted only when runtime `trace.bounds` proved
/// it compared primitive numbers/chars and both operands are plain literals or paths.
fn is_strictly_pure_guard(expr_text: &str, is_prim_cmp: bool) -> bool {
    fn is_trivial_value(expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::Lit(_) | syn::Expr::Path(_) => true,
            syn::Expr::Paren(e) => is_trivial_value(&e.expr),
            syn::Expr::Group(e) => is_trivial_value(&e.expr),
            _ => false,
        }
    }
    let Ok(expr) = syn::parse_str::<syn::Expr>(expr_text) else {
        return false;
    };
    if is_trivial_value(&expr) {
        return true;
    }
    if is_prim_cmp
        && let syn::Expr::Binary(bin) = &expr
        && is_trivial_value(&bin.left)
        && is_trivial_value(&bin.right)
    {
        return true;
    }
    false
}

impl std::str::FromStr for report::Shard {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let (index, count) = text.split_once('/').context("expected a shard index K/N")?;
        let index: usize = index.parse().context("invalid shard index")?;
        let count: usize = count.parse().context("invalid shard count")?;
        if index >= count {
            bail!("shard index must be less than the shard count");
        }
        Ok(Self {
            index,
            count,
            round_robin: false,
        })
    }
}

impl report::Shard {
    pub(super) fn contains(self, candidate: usize, candidates: usize) -> bool {
        candidate < candidates
            && (if self.round_robin {
                candidate % self.count
            } else {
                candidate / candidates.div_ceil(self.count)
            }) == self.index
    }
}

#[test]
fn unsigned_zero_survival_keeps_the_first_witness_and_finding_id() {
    use plan::CmpOp;
    let lhs = "((x != 0) as u8)";
    let rhs = "0u8";
    let text = format!("{lhs} > {rhs}");
    let site = Site {
        id: 1,
        line: 1,
        column: 1,
        start: 0,
        end: text.len(),
        text,
        kind: SiteKind::Cmp {
            op: CmpOp::Gt,
            lhs: lhs.into(),
            rhs: rhs.into(),
            literal: LiteralSide::Rhs(0),
            gap: (lhs.len(), lhs.len() + 3),
            guarded_ne: false,
            guarded_ne_if_primitive: false,
        },
    };
    let mut obs = Obs::of_d(0);
    obs.merge(&Obs::of_d(1));
    let mut run = plan::plan_cmp(CmpOp::Gt, &obs, Some((0, 255))).run;
    let report_for = |jobs: &[Mutation], survived: bool| {
        let mut at = report::location("lib.rs", &site);
        let names = jobs
            .iter()
            .filter(|&&m| survived && matches!(m, Mutation::Negate | Mutation::Op(CmpOp::Eq)))
            .map(|&m| (report::describe(&site, m), report::describe(&site, m)))
            .collect();
        let shown = report::name_survivors(&mut at, names);
        shown
            .first()
            .map(|first| (report::finding_id("assertion_gap", &at, 0), first.clone()))
    };
    let before = report_for(&run, true);
    assert!(before.is_some());
    let count = run.len();
    assert!(run.contains(&Mutation::Op(CmpOp::Eq)));
    plan::coalesce_unsigned(CmpOp::Gt, lhs, rhs, &mut run);
    assert_eq!(run.len(), count - 1);
    assert!(!run.contains(&Mutation::Op(CmpOp::Eq)));
    assert_eq!(report_for(&run, true), before);
    assert_eq!(report_for(&run, false), None);
}
