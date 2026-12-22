//! Source-level mutant edits for rebuild and audit modes.

use syn::spanned::Spanned;

use crate::plan::CmpOp;

use super::body_values::STD_PATH;
use super::discover::written_bool;
use super::model::{ArmGuard, Site, SiteKind};

/// Whether the operand written to the left of an operator ends in a cast (`i as usize`,
/// `a + i as usize`). After a cast the parser reads a `<` or `<<` as the start of the
/// type's generic arguments, so an operator put there that starts with `<` needs the
/// operand in parentheses.
fn ends_in_cast(left: &str) -> bool {
    fn ends(expr: &syn::Expr) -> bool {
        match expr {
            syn::Expr::Cast(_) => true,
            syn::Expr::Binary(e) => ends(&e.right),
            syn::Expr::Unary(e) => ends(&e.expr),
            syn::Expr::Reference(e) => ends(&e.expr),
            syn::Expr::Range(e) => e.end.as_deref().is_some_and(ends),
            _ => false,
        }
    }
    syn::parse_str::<syn::Expr>(left).is_ok_and(|expr| ends(&expr))
}

/// Whether `to` put right after `left` would be read as something else than an operator.
fn needs_parenthesised_left(left: &str, to: &str) -> bool {
    to.starts_with('<') && ends_in_cast(left)
}

/// The left operand as it is to be written before `to`.
fn left_of(left: &str, to: &str) -> String {
    if needs_parenthesised_left(left, to) {
        format!("({left})")
    } else {
        left.to_string()
    }
}

/// A mutant as a change of the source text: `replacement` in place of `start..end`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SourceMutant {
    pub start: usize,
    pub end: usize,
    pub replacement: String,
    /// What is replaced and by what, in the words of cargo-mutants: (`<`, `==`),
    /// (`-`, ``) for a deleted minus, (`guard`, `true`), (`body`, `0`).
    pub what: String,
    pub into: String,
}

/// The mutants of a site as changes of the source, for the sites that are mutated by
/// building them. The replacements of an operator are those of cargo-mutants. Sites that
/// only exist as probes (a result replaced after the body ran, the other of `min` /
/// `max`) have none.
/// A strict/non-strict boundary replacement for runs without operand observations.
pub(crate) fn source_boundary_mutant(site: &Site) -> Option<SourceMutant> {
    let SiteKind::Cmp { op, gap, .. } = &site.kind else {
        return None;
    };
    let replacement = match op {
        CmpOp::Le => "<",
        CmpOp::Ge => ">",
        _ => return None,
    };
    let left = gap
        .0
        .checked_sub(site.start)
        .and_then(|len| site.text.get(..len))
        .filter(|left| needs_parenthesised_left(left, replacement));
    let (start, replacement_text) = match left {
        Some(left) => (site.start, format!("({left}) {replacement} ")),
        None => (gap.0, format!(" {replacement} ")),
    };
    Some(SourceMutant {
        start,
        end: gap.1,
        replacement: replacement_text,
        what: op.symbol().to_string(),
        into: replacement.to_string(),
    })
}

/// Gives each mutant the line ends of what it replaces: the lines after it are the lines
/// they were, so `line!()` and the place of a panic say the same in the mutant.
pub fn keep_line_ends(source: &str, mutants: &mut [SourceMutant]) {
    for mutant in mutants {
        let Some(replaced) = source.get(mutant.start..mutant.end) else {
            continue;
        };
        let lines = replaced.matches('\n').count();
        let kept = mutant.replacement.matches('\n').count();
        mutant
            .replacement
            .push_str(&"\n".repeat(lines.saturating_sub(kept)));
    }
}

pub fn source_mutants(site: &Site) -> Vec<SourceMutant> {
    source_mutants_in(site, None)
}

/// The same for a crate without the prelude of `std`, which has `Vec` and `Box` at the path
/// `alloc` (see `alloc_path`).
pub(crate) fn source_mutants_in(site: &Site, alloc: Option<&str>) -> Vec<SourceMutant> {
    let change =
        |start: usize, end: usize, replacement: String, what: &str, into: &str| SourceMutant {
            start,
            end,
            replacement,
            what: what.to_string(),
            into: into.to_string(),
        };
    // A replacement that binds otherwise than the original keeps the operands it had:
    // `2 * 3` in `8 - 2 * 3` becomes `(2 + 3)`, and `8 - 2 * 3` becomes `(8) / (2 * 3)`.
    let operator = |gap: &(usize, usize), from: String, to: String, binds: std::cmp::Ordering| {
        // The operands as they are written, on either side of the operator.
        let operands = gap
            .0
            .checked_sub(site.start)
            .zip(gap.1.checked_sub(site.start))
            .and_then(|(left, right)| {
                Some((
                    site.text.get(..left)?.trim_end(),
                    site.text.get(right..)?.trim_start(),
                    // The line ends between the operands stay between them: each
                    // operand is on the lines it was on.
                    "\n".repeat(site.text.get(left..right)?.matches('\n').count()),
                ))
            });
        match (binds, operands) {
            (std::cmp::Ordering::Less, Some((left, right, lines))) => change(
                site.start,
                site.end,
                format!("({} {to} {lines}{right})", left_of(left, &to)),
                &from,
                &to,
            ),
            (std::cmp::Ordering::Greater, Some((left, right, lines))) => change(
                site.start,
                site.end,
                format!("({left}) {to} {lines}({right})"),
                &from,
                &to,
            ),
            // After a cast a `<` would open generic arguments: the left operand, as it is
            // written, goes in parentheses.
            (_, Some((left, _, _))) if needs_parenthesised_left(left, &to) => {
                let written = &site.text[..gap.0 - site.start];
                change(site.start, gap.1, format!("({written}) {to} "), &from, &to)
            }
            _ => change(gap.0, gap.1, format!(" {to} "), &from, &to),
        }
    };
    let same = std::cmp::Ordering::Equal;
    match &site.kind {
        SiteKind::Cmp {
            op,
            gap,
            guarded_ne,
            ..
        } => {
            let others: &[CmpOp] = match (op, *guarded_ne) {
                (CmpOp::Lt, true) => &[CmpOp::Eq, CmpOp::Gt],
                (CmpOp::Gt, true) => &[CmpOp::Eq, CmpOp::Lt],
                (CmpOp::Lt, false) => &[CmpOp::Eq, CmpOp::Gt, CmpOp::Le],
                (CmpOp::Gt, false) => &[CmpOp::Eq, CmpOp::Lt, CmpOp::Ge],
                (CmpOp::Le, _) => &[CmpOp::Gt],
                (CmpOp::Ge, _) => &[CmpOp::Lt],
                (CmpOp::Eq, _) => &[CmpOp::Ne],
                (CmpOp::Ne, _) => &[CmpOp::Eq],
            };
            others
                .iter()
                .map(|other| operator(gap, op.symbol().into(), other.symbol().into(), same))
                .collect()
        }
        SiteKind::Logic { and, gap, .. } => {
            // `&&` binds tighter than `||`.
            let (from, to, binds) = if *and {
                ("&&", "||", std::cmp::Ordering::Less)
            } else {
                ("||", "&&", std::cmp::Ordering::Greater)
            };
            vec![operator(gap, from.into(), to.into(), binds)]
        }
        SiteKind::Arith {
            op, assign, gap, ..
        } => {
            let eq = if *assign { "=" } else { "" };
            [Some(op.swapped()), op.second(*assign)]
                .into_iter()
                .flatten()
                .map(|other| {
                    operator(
                        gap,
                        format!("{}{eq}", op.symbol()),
                        format!("{}{eq}", other.symbol()),
                        // An assignment has nothing around it and its operands to itself.
                        if *assign {
                            same
                        } else {
                            other.binding().cmp(&op.binding())
                        },
                    )
                })
                .collect()
        }
        SiteKind::Not {
            bang, needs_space, ..
        } => vec![change(
            bang.0,
            bang.1,
            if *needs_space { " " } else { "" }.to_string(),
            "!",
            "",
        )],
        SiteKind::Neg {
            minus, needs_space, ..
        } => vec![change(
            minus.0,
            minus.1,
            if *needs_space { " " } else { "" }.to_string(),
            "-",
            "",
        )],
        SiteKind::Body { value, code, .. } => {
            let written = match (alloc, code) {
                (Some(alloc), Some(code)) => code.replace(STD_PATH, alloc),
                _ => value.clone(),
            };
            vec![change(
                site.start,
                site.end,
                format!(" {written} "),
                "body",
                value,
            )]
        }
        SiteKind::Arm {
            pattern,
            guard,
            removal,
        } => vec![match guard {
            ArmGuard::None(_) => change(removal.0, removal.1, String::new(), "arm", pattern),
            ArmGuard::Existing(from, to) => change(*from, *to, "false".into(), "arm", pattern),
        }],
        SiteKind::Guard { can_be_false } => [true, false]
            .into_iter()
            .filter(|value| *value || *can_be_false)
            // Not the value the guard is written as.
            .filter(|value| {
                syn::parse_str::<syn::Expr>(&site.text)
                    .ok()
                    .and_then(|guard| written_bool(&guard))
                    != Some(*value)
            })
            .map(|value| {
                change(
                    site.start,
                    site.end,
                    value.to_string(),
                    "guard",
                    &value.to_string(),
                )
            })
            .collect(),
        SiteKind::Field { name, removal, .. } => {
            vec![change(removal.0, removal.1, String::new(), "field", name)]
        }
        SiteKind::Stmt => vec![change(site.start, site.end, String::new(), "statement", "")],
        // The end taken in or left out: the two dots and the `=` are all that changes.
        SiteKind::Range { inclusive, gap, .. } | SiteKind::RangeContains { inclusive, gap, .. } => {
            let (from, to) = if *inclusive {
                ("..=", "..")
            } else {
                ("..", "..=")
            };
            vec![change(gap.0, gap.1, to.to_string(), from, to)]
        }
        // The other method's name in place of the first: whatever is written around
        // it (a line that ends, a comment) stays.
        SiteKind::SliceEnd { first, method, .. } => {
            let (from, to) = if *first {
                ("first", "last")
            } else {
                ("last", "first")
            };
            vec![change(method.0, method.1, to.to_string(), from, to)]
        }
        SiteKind::StrAffix { starts, method, .. } => {
            let from = if *starts { "starts_with" } else { "ends_with" };
            vec![change(
                method.0,
                method.1,
                "contains".into(),
                from,
                "contains",
            )]
        }
        SiteKind::StrReplace {
            replace_all,
            from,
            to,
            method,
            close,
            ..
        } => {
            // Preserve the original source slice covering `(from, to` so multiline
            // arguments keep their exact line numbers.
            let args_slice = method
                .1
                .checked_sub(site.start)
                .zip(close.0.checked_sub(site.start))
                .and_then(|(s, e)| site.text.get(s..e));
            if *replace_all {
                let replacement = match args_slice {
                    Some(slice) => format!("replacen{slice}, 1)"),
                    None => format!("replacen({from}, {to}, 1)"),
                };
                vec![change(
                    method.0,
                    close.1,
                    replacement,
                    "replace",
                    "replacen(..., 1)",
                )]
            } else {
                let replacement = match args_slice {
                    Some(slice) => format!("replace{slice})"),
                    None => format!("replace({from}, {to})"),
                };
                vec![change(
                    method.0,
                    close.1,
                    replacement,
                    "replacen",
                    "replace",
                )]
            }
        }
        SiteKind::Clamp {
            low,
            high,
            call,
            comma,
            close,
            ..
        } => {
            // Keep surviving argument expressions on their original source lines.
            let drop_lower = call
                .0
                .checked_sub(site.start)
                .zip(comma.1.checked_sub(site.start))
                .and_then(|(s, e)| site.text.get(s..e))
                .map(|dropped| {
                    change(
                        call.0,
                        comma.1,
                        format!(".min({}", "\n".repeat(dropped.matches('\n').count())),
                        "clamp",
                        "min (drop lower)",
                    )
                })
                .unwrap_or_else(|| {
                    change(
                        call.0,
                        close.1,
                        format!(".min({high})"),
                        "clamp",
                        "min (drop lower)",
                    )
                });
            let drop_upper = call
                .0
                .checked_sub(site.start)
                .zip(call.1.checked_sub(site.start))
                .zip(comma.0.checked_sub(site.start))
                .and_then(|((cs, ce), le)| {
                    let before_low = site.text.get(cs..ce)?;
                    let low_slice = site.text.get(ce..le)?;
                    Some(change(
                        call.0,
                        close.1,
                        format!(
                            ".max({}{low_slice})",
                            "\n".repeat(before_low.matches('\n').count())
                        ),
                        "clamp",
                        "max (drop upper)",
                    ))
                })
                .unwrap_or_else(|| {
                    change(
                        call.0,
                        close.1,
                        format!(".max({low})"),
                        "clamp",
                        "max (drop upper)",
                    )
                });
            vec![drop_lower, drop_upper]
        }
        SiteKind::Rounding { op, method, .. } => vec![
            change(
                method.0,
                method.1,
                op.alt1().name().into(),
                op.name(),
                op.alt1().name(),
            ),
            change(
                method.0,
                method.1,
                op.alt2().name().into(),
                op.name(),
                op.alt2().name(),
            ),
        ],
        SiteKind::Quantifier { all, method, .. } => {
            let (from, to) = if *all { ("all", "any") } else { ("any", "all") };
            vec![change(method.0, method.1, to.into(), from, to)]
        }
        SiteKind::Position {
            forward, method, ..
        } => {
            let (from, to) = if *forward {
                ("position", "rposition")
            } else {
                ("rposition", "position")
            };
            vec![change(method.0, method.1, to.into(), from, to)]
        }
        SiteKind::SaturatingArith { op, method, .. } => {
            let to = op.swapped().name();
            vec![change(method.0, method.1, to.into(), op.name(), to)]
        }
        SiteKind::StrTrim { op, method, .. } => {
            let mut out = vec![change(
                method.0,
                method.1,
                op.alt1().name().into(),
                op.name(),
                op.alt1().name(),
            )];
            if let Some(alt2) = op.alt2() {
                out.push(change(
                    method.0,
                    method.1,
                    alt2.name().into(),
                    op.name(),
                    alt2.name(),
                ));
            }
            out
        }
        SiteKind::StrCaseEq { method, .. } => {
            // Method-call `.eq(...)` preserves the same auto-deref/auto-ref resolution as
            // `.eq_ignore_ascii_case(...)` across `&str`, `&String`, `u8` + `&u8`, and `&[u8]`.
            vec![change(
                method.0,
                method.1,
                "eq".into(),
                "eq_ignore_ascii_case",
                "eq",
            )]
        }
        SiteKind::Abs { call, .. } => {
            vec![change(call.0, call.1, String::new(), ".abs()", "")]
        }
        SiteKind::IterLimit {
            take,
            count,
            call,
            close,
            ..
        } => {
            let (from, target) = if *take {
                ("take", "usize::MAX")
            } else {
                ("skip", "0")
            };
            let count_slice = call
                .1
                .checked_sub(site.start)
                .zip(close.0.checked_sub(site.start))
                .and_then(|(s, e)| site.text.get(s..e))
                .unwrap_or(count.as_str());
            let pure_count = syn::parse_str::<syn::Expr>(count_slice)
                .ok()
                .is_some_and(|e| matches!(e, syn::Expr::Lit(_) | syn::Expr::Path(_)));
            let replacement = if pure_count {
                target.to_string()
            } else {
                format!("{{ let _ = ({count_slice}); {target} }}")
            };
            vec![change(call.1, close.0, replacement, from, target)]
        }
        SiteKind::EndianSwap { op, method, .. } => {
            let to = op.swapped().name();
            vec![change(method.0, method.1, to.into(), op.name(), to)]
        }
        SiteKind::BitCount { op, method, .. } => {
            let to = op.swapped().name();
            vec![change(method.0, method.1, to.into(), op.name(), to)]
        }
        SiteKind::LoopCtrl { is_break } => {
            let (from, to) = if *is_break {
                ("break", "continue")
            } else {
                ("continue", "break")
            };
            vec![change(site.start, site.end, to.into(), from, to)]
        }
        SiteKind::LiteralSet { elements, .. } => elements
            .iter()
            .map(|(elem, start, end)| change(*start, *end, String::new(), "literal_set", elem))
            .collect(),
        SiteKind::Return { .. } | SiteKind::MinMax { .. } => vec![],
    }
}

/// Replace only the operator tokens, preserving their surrounding source.
pub(crate) fn literal_operator_mutants(source: &str, site: &Site, mutants: &mut [SourceMutant]) {
    let gap = match &site.kind {
        SiteKind::Cmp { gap, .. } | SiteKind::Logic { gap, .. } | SiteKind::Arith { gap, .. } => {
            gap
        }
        _ => return,
    };
    if let Ok(operator) = syn::parse_str::<syn::BinOp>(&source[gap.0..gap.1]) {
        let span = operator.span().byte_range();
        let left = source.get(site.start..gap.0).unwrap_or_default();
        for mutant in mutants {
            mutant.end = gap.0 + span.end;
            if needs_parenthesised_left(left, &mutant.into) {
                // After a cast a `<` would open generic arguments: the left operand,
                // as it is written, goes in parentheses.
                mutant.start = site.start;
                mutant.replacement = format!(
                    "({left}){}{}",
                    &source[gap.0..gap.0 + span.start],
                    mutant.into
                );
            } else {
                mutant.start = gap.0 + span.start;
                mutant.replacement.clone_from(&mutant.into);
            }
        }
    }
}
